//! OpenSubtitles.com, asked directly over its REST API
//! (`media/subtitles/opensubtitles.py`).
//!
//! Search (`GET /subtitles`) is free; download (`POST /download`) is what
//! the quota counts and is asked only for a subtitle somebody needs, one at
//! a time, never again for a file already kept. The rules followed are the
//! reference's: `Api-Key` and `User-Agent` on every request, one login per
//! token lifetime and none after a 401, the server's own quota numbers,
//! sorted lowercase search parameters, requests spaced a quarter second.
//!
//! Its access role is narrower than any other of the worker's: https only,
//! to `opensubtitles.com` or a real subdomain of it, on the default port,
//! with no userinfo, on every hop (at most three redirects, followed here by
//! hand), each connection held to the public address rules. The key, the
//! account and its token go nowhere else. The download link the API answers
//! is fetched by the caller on the public path, with none of them.
//!
//! Credentials are read once, before the worker's runtime starts, from its
//! environment or its systemd credentials; they are never logged, answered
//! or written anywhere but the session file (a token, 0600). The variables
//! and the credentials-directory pointer are then taken out of the worker's
//! environment ([`consume_startup_environment`]), and no child of the worker
//! inherits them (`withheld_from_children`).

use crate::error::MediaError;
use crate::http::{self, Access, HttpResponse};
use crate::language::canonical;
use crate::py;
use crate::security::SourcePolicy;
use crate::stremio::models::{ProviderDetails, Subtitle, SubtitleSource};
use base64::Engine;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const PROVIDER: &str = "opensubtitles_com";
pub const PROVIDER_NAME: &str = "OpenSubtitles.com";
pub const DEFAULT_HOST: &str = "api.opensubtitles.com";
pub const API_PATH: &str = "/api/v1";
pub const DEFAULT_USER_AGENT: &str = "MediaBox v2.0";
/// A candidate's address inside the media core: not fetchable.
pub const URL_PREFIX: &str = "opensubtitles-com:file/";
pub const TOKEN_LIFETIME: f64 = 24.0 * 3600.0;
pub const TOKEN_MARGIN: f64 = 600.0;
pub const LOGIN_BACKOFF: f64 = 300.0;
pub const RATE_BACKOFF: f64 = 10.0;
pub const REQUEST_SPACING: f64 = 0.25;
pub const MAX_REDIRECTS: usize = 3;
const MAX_ANSWER_BYTES: usize = 2 * 1024 * 1024;
const TIMEOUT_SECONDS: f64 = 10.0;

/// The variables, and the systemd credential files, the values come from.
pub const ENVIRONMENT: [(&str, &str); 4] = [
    ("api_key", "OPENSUBTITLES_API_KEY"),
    ("username", "OPENSUBTITLES_USERNAME"),
    ("password", "OPENSUBTITLES_PASSWORD"),
    ("user_agent", "OPENSUBTITLES_USER_AGENT"),
];
pub const CREDENTIAL_FILES: [(&str, &str); 3] = [
    ("api_key", "opensubtitles_api_key"),
    ("username", "opensubtitles_username"),
    ("password", "opensubtitles_password"),
];

pub fn quota_exhausted(reset: Option<&str>) -> MediaError {
    MediaError::new(
        "SUBTITLE_QUOTA_EXHAUSTED",
        "the subtitle provider's download quota is used up",
        429,
    )
    .with_details(json!({"provider": PROVIDER, "resetTimeUtc": reset}))
}

pub fn provider_unavailable(reason: &str) -> MediaError {
    MediaError::new(
        "SUBTITLE_PROVIDER_UNAVAILABLE",
        format!("{PROVIDER_NAME}: {reason}"),
        502,
    )
    .with_details(json!({"provider": PROVIDER}))
}

/// What OpenSubtitles.com said of credentials set from the settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Good,
    KeyRefused,
    AccountRefused,
    RateLimited,
    Unreachable,
}

// ------------------------------------------------------------ credentials

/// The application's key and, optionally, an account. Never printed.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Credentials {
    pub api_key: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub user_agent: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("configured", &self.configured())
            .field("account", &self.account())
            .field("user_agent", &self.user_agent)
            .finish()
    }
}

impl Credentials {
    pub fn new(api_key: Option<&str>, username: Option<&str>, password: Option<&str>) -> Self {
        Self {
            api_key: api_key.map(str::to_string),
            username: username.map(str::to_string),
            password: password.map(str::to_string),
            user_agent: DEFAULT_USER_AGENT.into(),
        }
    }

    pub fn configured(&self) -> bool {
        self.api_key.as_deref().is_some_and(|k| !k.is_empty())
    }

    pub fn account(&self) -> bool {
        self.username.as_deref().is_some_and(|u| !u.is_empty())
            && self.password.as_deref().is_some_and(|p| !p.is_empty())
    }

    /// From `OPENSUBTITLES_*` in `environment`, else from
    /// `$CREDENTIALS_DIRECTORY`. With `consume`, the variables are taken out
    /// of `environment`.
    ///
    /// `environment` is a copy: the worker's own environment is consumed by
    /// [`consume_startup_environment`], which reads through this.
    pub fn from_environment(environment: &mut BTreeMap<String, String>, consume: bool) -> Self {
        let directory = environment.get("CREDENTIALS_DIRECTORY").cloned();
        let mut values: BTreeMap<&str, Option<String>> = BTreeMap::new();
        for (name, variable) in ENVIRONMENT {
            let taken = if consume {
                environment.remove(variable)
            } else {
                environment.get(variable).cloned()
            };
            let mut value = taken.filter(|v| !v.is_empty());
            if value.is_none()
                && let Some(directory) = directory.as_deref().filter(|d| !d.is_empty())
                && let Some((_, file)) = CREDENTIAL_FILES.iter().find(|(n, _)| *n == name)
            {
                value = std::fs::read(Path::new(directory).join(file))
                    .ok()
                    .and_then(|raw| String::from_utf8(raw).ok())
                    .map(|text| py::strip(&text).to_string())
                    .filter(|text| !text.is_empty());
            }
            values.insert(name, value.map(|v| py::strip(&v).to_string()));
        }
        let mut take = |name: &str| values.remove(name).flatten();
        Self {
            api_key: take("api_key"),
            username: take("username"),
            password: take("password"),
            user_agent: take("user_agent")
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| DEFAULT_USER_AGENT.into()),
        }
    }
}

/// The threads of this process, as the kernel counts them; `None` when it
/// cannot be told.
fn threads_of_this_process() -> Option<usize> {
    std::fs::read_dir("/proc/self/task")
        .ok()
        .map(Iterator::count)
}

/// `Credentials.from_environment(consume=True)` on the worker's own
/// environment, called by `main` first thing, before anything starts a
/// thread (the runtime, the gateway, a resolver).
///
/// The credentials are read as [`Credentials::from_environment`] reads them
/// (the variables, else the files under `$CREDENTIALS_DIRECTORY`); then
/// every `OPENSUBTITLES_*` variable and the `CREDENTIALS_DIRECTORY` pointer
/// are removed from the process environment, so nothing later — a child
/// started without the filter, a library reading the environment — finds
/// them there.
///
/// Removing a variable does not erase the copy of the initial environment
/// the kernel shows in `/proc/<pid>/environ`, nor any copy in this process's
/// memory; it changes what the environment holds from now on.
///
/// The removal is done only when the kernel says this process has exactly
/// one thread; otherwise the environment is left as it is, which is said in
/// the log, and the children are still kept from the variables by
/// `withheld_from_children`.
pub fn consume_startup_environment() -> Credentials {
    let mut snapshot: BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    let credentials = Credentials::from_environment(&mut snapshot, true);
    let names: Vec<std::ffi::OsString> = std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| crate::process::is_credential_variable(&name.to_string_lossy()))
        .collect();
    if names.is_empty() {
        return credentials;
    }
    match threads_of_this_process() {
        Some(1) => {
            for name in names {
                // SAFETY: edition 2024 makes `remove_var` unsafe because
                // another thread may read the environment at the same time.
                // The kernel has just counted this process's threads: there
                // is one, this one, so nothing else reads it; and only `main`
                // calls this, before it starts any thread.
                unsafe { std::env::remove_var(&name) };
            }
        }
        found => crate::log::warning(
            "media.subtitles.opensubtitles",
            &format!(
                "the credential variables are left in the environment: the process has {} threads at start",
                found.map_or("an unknown number of".to_string(), |n| n.to_string())
            ),
        ),
    }
    credentials
}

// ------------------------------------------------------------------ target

/// What is known of the video, in the API's terms.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Target {
    pub moviehash: Option<String>,
    pub imdb_id: Option<i64>,
    pub tmdb_id: Option<i64>,
    pub parent_imdb_id: Option<i64>,
    pub parent_tmdb_id: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub filename: Option<String>,
    pub title: Option<String>,
    pub year: Option<i64>,
}

pub type Params = Vec<(String, Value)>;

fn nonzero(value: Option<i64>) -> Option<i64> {
    value.filter(|v| *v != 0)
}

impl Target {
    /// The most exact identity there is, as search parameters.
    pub fn ids(&self) -> Params {
        if let (Some(season), Some(episode)) = (self.season, self.episode)
            && (nonzero(self.parent_imdb_id).is_some() || nonzero(self.parent_tmdb_id).is_some())
        {
            let mut found: Params = vec![
                ("season_number".into(), json!(season)),
                ("episode_number".into(), json!(episode)),
            ];
            match nonzero(self.parent_imdb_id) {
                Some(id) => found.push(("parent_imdb_id".into(), json!(id))),
                None => found.push(("parent_tmdb_id".into(), json!(self.parent_tmdb_id))),
            }
            return found;
        }
        if let Some(id) = nonzero(self.imdb_id) {
            return vec![("imdb_id".into(), json!(id))];
        }
        if let Some(id) = nonzero(self.tmdb_id) {
            return vec![("tmdb_id".into(), json!(id))];
        }
        Vec::new()
    }

    /// The last resort: a name, narrowed by what else is known.
    pub fn text(&self) -> Params {
        let name = self
            .filename
            .as_deref()
            .filter(|n| !n.is_empty())
            .or(self.title.as_deref().filter(|t| !t.is_empty()));
        let Some(name) = name else {
            return Vec::new();
        };
        let mut found: Params = vec![("query".into(), json!(name.to_lowercase()))];
        if let (Some(season), Some(episode)) = (self.season, self.episode) {
            found.push(("season_number".into(), json!(season)));
            found.push(("episode_number".into(), json!(episode)));
        }
        if let Some(year) = nonzero(self.year) {
            found.push(("year".into(), json!(year)));
        }
        found
    }
}

/// `str.isdigit()` for the ASCII digits these ids are written in.
fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// `tt0133093` -> 133093, `tmdb:603` -> 603.
fn external_id(value: &str) -> Option<i64> {
    let rest = value
        .strip_prefix("tt")
        .or_else(|| value.strip_prefix("tmdb:"))
        .unwrap_or_default();
    if !digits(rest) {
        return None;
    }
    rest.parse::<i64>().ok().filter(|n| *n > 0)
}

/// A Stremio id (`tt1859650`, `tt10986410:1:1`, `tmdb:603`) as a Target.
pub fn target_for(
    type_name: Option<&str>,
    item_id: Option<&str>,
    video_id: Option<&str>,
    moviehash: Option<&str>,
    filename: Option<&str>,
    title: Option<&str>,
) -> Target {
    let hash = py::strip(moviehash.unwrap_or("")).to_lowercase();
    let hash_ok =
        hash.chars().count() == 16 && hash.chars().all(|c| "0123456789abcdef".contains(c));
    let mut target = Target {
        moviehash: hash_ok.then_some(hash),
        filename: filename.map(str::to_string),
        title: title.map(str::to_string),
        ..Target::default()
    };
    let ident = video_id
        .filter(|v| !v.is_empty())
        .or(item_id.filter(|v| !v.is_empty()))
        .unwrap_or("");
    let mut parts: Vec<String> = ident.split(':').map(str::to_string).collect();
    if parts.first().is_some_and(|p| p == "tmdb") && parts.len() > 1 {
        let joined = format!("tmdb:{}", parts[1]);
        parts = std::iter::once(joined)
            .chain(parts[2..].iter().cloned())
            .collect();
    }
    let head = parts.first().cloned().unwrap_or_default();
    let number = external_id(&head);
    if parts.len() == 3 && digits(&parts[1]) && digits(&parts[2]) && number.is_some() {
        target.season = parts[1].parse().ok();
        target.episode = parts[2].parse().ok();
        if head.starts_with("tmdb:") {
            target.parent_tmdb_id = number;
        } else {
            target.parent_imdb_id = number;
        }
    } else if parts.len() == 1 && number.is_some() && type_name != Some("series") {
        if head.starts_with("tmdb:") {
            target.tmdb_id = number;
        } else {
            target.imdb_id = number;
        }
    }
    target
}

/// The API's code for a canonical one: its Portuguese and Chinese are
/// regional.
pub fn api_language(code: &str) -> String {
    match code {
        "pt" => "pt-pt".into(),
        "zh" => "zh-cn".into(),
        other => other.into(),
    }
}

// --------------------------------------------------------------- transport

/// One request as the provider makes it.
#[derive(Clone)]
pub struct Call {
    pub method: &'static str,
    pub url: String,
    pub body: Option<Vec<u8>>,
    pub headers: Vec<(String, String)>,
}

/// The key, the token and a login's body are never in a `{:?}`.
impl std::fmt::Debug for Call {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Call")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("body_bytes", &self.body.as_ref().map(Vec::len))
            .field("headers", &crate::http::masked_headers(&self.headers))
            .finish()
    }
}

/// How a request is sent: over the narrow role, or a test's stand-in API.
pub type Transport = Arc<dyn Fn(&Call) -> Result<HttpResponse, MediaError> + Send + Sync>;

/// The provider's own access role: https to one of its hosts, on the
/// default port, no userinfo; every connection to a public address.
pub fn provider_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    if parsed.port().is_some_and(|p| p != 443) {
        return None;
    }
    let host = match parsed.host()? {
        url::Host::Domain(domain) => domain.to_string(),
        _ => return None,
    };
    own_host(&host)?;
    Some(parsed.to_string())
}

/// The transport the worker uses: `http::request`, never following a
/// redirect itself, held to the public address rules.
pub fn network_transport() -> Transport {
    Arc::new(|call: &Call| {
        let url = provider_url(&call.url)
            .ok_or_else(|| MediaError::upstream("not the provider's address"))?;
        http::request(
            &url,
            &http::Request {
                method: call.method,
                body: call.body.clone(),
                headers: call.headers.clone(),
                timeout_seconds: TIMEOUT_SECONDS,
                max_bytes: MAX_ANSWER_BYTES,
                allow_redirects: false,
                truncate: false,
                access: Access::Public(SourcePolicy::default()),
                hedge: false,
            },
        )
    })
}

// ---------------------------------------------------------------- provider

pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;
pub type Sleep = Arc<dyn Fn(f64) + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    })
}

pub fn system_sleep() -> Sleep {
    Arc::new(|seconds| {
        if let Ok(wait) = std::time::Duration::try_from_secs_f64(seconds) {
            crate::cancel::Cancel::current().sleep(wait);
        }
    })
}

struct State {
    host: String,
    token: Option<String>,
    expires: f64,
    last_request: f64,
    quiet_until: f64,
    login_after: f64,
    login_refused: bool,
    /// The last login was turned away with 429 (not refused, not lost).
    login_limited: bool,
    state: &'static str,
    /// allowedDownloads, remainingDownloads, vip, resetTimeUtc, level.
    quota: Map<String, Value>,
    exhausted_until: f64,
    counts: [(&'static str, i64); 3],
}

impl State {
    fn count(&mut self, name: &str) {
        if let Some(entry) = self.counts.iter_mut().find(|(n, _)| *n == name) {
            entry.1 += 1;
        }
    }
}

/// One API request: what is asked, and which answers are not a failure.
#[derive(Clone, Copy)]
struct Ask<'a> {
    method: &'static str,
    path: &'a str,
    params: Option<&'a Params>,
    body: Option<&'a Value>,
    expected: &'a [u16],
}

impl<'a> Ask<'a> {
    fn new(
        method: &'static str,
        path: &'a str,
        params: Option<&'a Params>,
        body: Option<&'a Value>,
        expected: &'a [u16],
    ) -> Self {
        Self {
            method,
            path,
            params,
            body,
            expected,
        }
    }
}

/// Whose token a request carries.
#[derive(Clone)]
enum Bearer {
    /// The account's, logging in if need be.
    Account,
    /// None: the login itself.
    Anonymous,
    /// This one: the login's own follow-up.
    Given(String),
}

/// The provider. One per worker; shared between threads.
pub struct OpenSubtitlesCom {
    pub credentials: Credentials,
    transport: Transport,
    clock: Clock,
    sleep: Sleep,
    session_file: Option<PathBuf>,
    state: Mutex<State>,
    /// One login at a time across every provider the settings build:
    /// shared with the ones made from this one.
    login: Arc<Mutex<()>>,
    /// When the last `POST /login` of any of them went out, taken just
    /// before one is sent: the documented limit is one a second.
    login_sent: Arc<Mutex<f64>>,
    /// The session file: written, removed and given up under this one lock,
    /// shared with them too.
    files: Arc<Mutex<()>>,
    /// Put out of use by the settings: it starts no request and touches the
    /// session file no more.
    retired: std::sync::atomic::AtomicBool,
}

impl OpenSubtitlesCom {
    pub fn new(
        credentials: Credentials,
        state_dir: Option<&Path>,
        transport: Transport,
        clock: Clock,
        sleep: Sleep,
    ) -> Self {
        let mut quota = Map::new();
        for key in [
            "allowedDownloads",
            "remainingDownloads",
            "vip",
            "resetTimeUtc",
            "level",
        ] {
            quota.insert(key.into(), Value::Null);
        }
        let state = if credentials.configured() {
            "ready"
        } else {
            "not-configured"
        };
        Self {
            session_file: state_dir.map(|d| d.join("opensubtitles-session.json")),
            credentials,
            transport,
            clock,
            sleep,
            state: Mutex::new(State {
                host: DEFAULT_HOST.into(),
                token: None,
                expires: 0.0,
                last_request: 0.0,
                quiet_until: 0.0,
                login_after: 0.0,
                login_refused: false,
                login_limited: false,
                state,
                quota,
                exhausted_until: 0.0,
                counts: [("search", 0), ("download", 0), ("login", 0)],
            }),
            login: Arc::new(Mutex::new(())),
            login_sent: Arc::new(Mutex::new(f64::NEG_INFINITY)),
            files: Arc::new(Mutex::new(())),
            retired: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The worker's provider: the network transport, the system clock.
    pub fn networked(credentials: Credentials, state_dir: Option<&Path>) -> Self {
        Self::new(
            credentials,
            state_dir,
            network_transport(),
            system_clock(),
            system_sleep(),
        )
    }

    /// The same provider -- its transport, clock and sleep -- with other
    /// credentials: what a change from the settings is checked with, and
    /// then put in place of this one. The User-Agent stays this one's.
    pub fn with_credentials(&self, mut credentials: Credentials, state_dir: Option<&Path>) -> Self {
        credentials.user_agent = self.credentials.user_agent.clone();
        let mut next = Self::new(credentials, state_dir, self.transport.clone(), self.clock.clone(), self.sleep.clone());
        next.login = self.login.clone();
        next.login_sent = self.login_sent.clone();
        next.files = self.files.clone();
        next
    }

    pub fn is_retired(&self) -> bool {
        self.retired.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The session another provider with the same account signed in to --
    /// the one the settings checked -- taken over and kept, so the check's
    /// login is the one used and the session file is written only once the
    /// settings are.
    pub fn adopt(&self, checked: &Self) {
        if self.credentials.username != checked.credentials.username || !self.credentials.account() {
            return;
        }
        {
            let from = checked.locked();
            let mut state = self.locked();
            state.token = from.token.clone();
            state.host = from.host.clone();
            state.expires = from.expires;
            state.quota = from.quota.clone();
            state.exhausted_until = from.exhausted_until;
            if from.state != "ready" {
                state.state = from.state;
            }
        }
        if self.locked().token.is_some() {
            self.keep_session();
        }
    }

    /// Put out of use by the settings: whatever it is still doing, it no
    /// longer writes the session file.
    pub fn retire(&self) {
        // Under the file lock: a write that already checked finishes before
        // the one replacing it starts.
        let _files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        self.retired.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The kept session, gone: its account was taken away.
    pub fn forget_session(&self) {
        self.forget_token();
    }

    fn locked(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn configured(&self) -> bool {
        self.credentials.configured()
    }

    /// What the diagnostics show. No credential, token or link in it.
    pub fn status(&self) -> Value {
        let now = (self.clock)();
        let state = self.locked();
        let mut shown = state.state;
        if shown == "quota-exhausted" && now >= state.exhausted_until {
            shown = "ready";
        }
        let mut answer = Map::new();
        answer.insert("provider".into(), json!(PROVIDER));
        answer.insert("name".into(), json!(PROVIDER_NAME));
        answer.insert("configured".into(), json!(self.credentials.configured()));
        answer.insert("account".into(), json!(self.credentials.account()));
        answer.insert(
            "authenticated".into(),
            json!(state.token.is_some() && now < state.expires),
        );
        answer.insert("state".into(), json!(shown));
        for (key, value) in &state.quota {
            answer.insert(key.clone(), value.clone());
        }
        let mut requests = Map::new();
        for (name, count) in state.counts {
            requests.insert(name.into(), json!(count));
        }
        answer.insert("requests".into(), Value::Object(requests));
        Value::Object(answer)
    }

    pub fn exhausted(&self) -> bool {
        let now = (self.clock)();
        now < self.locked().exhausted_until
    }

    /// Nothing can be downloaded before the quota resets: used up by a
    /// download here, or said to be at zero by the account (spent from
    /// another device) until its reset time passes.
    pub fn spent(&self) -> bool {
        if self.exhausted() {
            return true;
        }
        let now = (self.clock)();
        let state = self.locked();
        let zero = state.quota.get("remainingDownloads").and_then(Value::as_f64).is_some_and(|left| left <= 0.0);
        let reset = state.quota.get("resetTimeUtc").and_then(utc_seconds);
        zero && reset.is_some_and(|reset| now < reset)
    }

    /// Whether OpenSubtitles.com takes the key, and the account if there is
    /// one, asked now for the settings: `GET /infos/formats` for the key
    /// (free, counts no download), then the provider's own login -- one
    /// `POST /login` whose token is kept and after which today's quota is
    /// read (`GET /infos/user`), so the settings show what is left at once
    /// and the first search does not log in a second time.
    pub fn verify(&self) -> Verdict {
        if !self.credentials.configured() {
            return Verdict::KeyRefused;
        }
        let key = self.call(
            &Ask::new("GET", "/infos/formats", None, None, &[200, 401, 403, 429]),
            Bearer::Anonymous,
            false,
        );
        match key {
            Err(_) => return Verdict::Unreachable,
            Ok(answer) if answer.status == 429 => return Verdict::RateLimited,
            Ok(answer) if answer.status == 401 || answer.status == 403 => return Verdict::KeyRefused,
            Ok(_) => {}
        }
        if !self.credentials.account() {
            return Verdict::Good;
        }
        let _login = self.login.lock().unwrap_or_else(|e| e.into_inner());
        let now = (self.clock)();
        if self.log_in(now).is_some() {
            return Verdict::Good;
        }
        let state = self.locked();
        if state.login_refused {
            Verdict::AccountRefused
        } else if state.login_limited {
            Verdict::RateLimited
        } else {
            Verdict::Unreachable
        }
    }

    // ------------------------------------------------------------- search

    /// Candidates for the video, most exact identity first. Nothing is
    /// downloaded.
    pub fn search(&self, target: &Target, languages: &[String]) -> Vec<Subtitle> {
        if !self.credentials.configured() {
            return Vec::new();
        }
        // `{api: code}`, in first-seen order.
        let mut wanted: Vec<(String, String)> = Vec::new();
        for code in languages {
            if !code.is_empty() && !wanted.iter().any(|(_, c)| c == code) {
                let api = api_language(code);
                match wanted.iter_mut().find(|(a, _)| *a == api) {
                    Some(entry) => entry.1 = code.clone(),
                    None => wanted.push((api, code.clone())),
                }
            }
        }
        let mut steps: Vec<(&str, Params)> = Vec::new();
        if let Some(hash) = &target.moviehash {
            steps.push(("hash", vec![("moviehash".into(), json!(hash))]));
        }
        let ids = target.ids();
        if !ids.is_empty() {
            steps.push(("id", ids));
        } else if !target.text().is_empty() {
            steps.push(("text", target.text()));
        }
        let mut found: Vec<Subtitle> = Vec::new();
        let mut seen: Vec<Option<i64>> = Vec::new();
        let mut missing = wanted.clone();
        for (stage, mut params) in steps {
            if !wanted.is_empty() && missing.is_empty() {
                break;
            }
            if wanted.is_empty() && !found.is_empty() {
                break;
            }
            if !missing.is_empty() {
                let mut names: Vec<&str> = missing.iter().map(|(a, _)| a.as_str()).collect();
                names.sort_unstable();
                params.retain(|(k, _)| k != "languages");
                params.push(("languages".into(), json!(names.join(","))));
            }
            let results = match self.search_once(&params) {
                Ok(results) => results,
                Err(error) => {
                    crate::log::info(
                        "media.subtitles.opensubtitles",
                        &format!(
                            "{PROVIDER_NAME} search ({stage}) unavailable: {}",
                            error.message
                        ),
                    );
                    break;
                }
            };
            // Against what earlier stages found; one answer listing a file twice
            // keeps both, as the reference did.
            let added: Vec<Subtitle> = results
                .into_iter()
                .filter(|s| {
                    s.details
                        .as_ref()
                        .is_some_and(|d| !seen.contains(&d.file_id))
                })
                .collect();
            seen.extend(
                added
                    .iter()
                    .filter_map(|s| s.details.as_ref().map(|d| d.file_id)),
            );
            let covered: Vec<Option<String>> = added
                .iter()
                .map(|s| canonical(s.language.as_deref()))
                .collect();
            missing.retain(|(_, code)| !covered.contains(&Some(code.clone())));
            crate::log::info(
                "media.subtitles.opensubtitles",
                &format!("{PROVIDER_NAME} search {stage}: {} result(s)", added.len()),
            );
            found.extend(added);
        }
        found
    }

    fn search_once(&self, params: &Params) -> Result<Vec<Subtitle>, MediaError> {
        self.locked().count("search");
        let answer = self.call(
            &Ask::new("GET", "/subtitles", Some(params), None, &[200]),
            Bearer::Account,
            false,
        )?;
        let payload = answer_json(&answer)?;
        let Some(Value::Array(data)) = payload.get("data") else {
            return Ok(Vec::new());
        };
        Ok(data.iter().filter_map(parse_result).collect())
    }

    // ----------------------------------------------------------- download

    /// The temporary link for one file. This is what the quota counts.
    pub fn download(&self, file_id: i64) -> Result<String, MediaError> {
        if !self.credentials.configured() {
            return Err(provider_unavailable("not configured"));
        }
        {
            let now = (self.clock)();
            let mut state = self.locked();
            if now < state.exhausted_until {
                return Err(quota_exhausted(
                    state.quota.get("resetTimeUtc").and_then(Value::as_str),
                ));
            }
            state.count("download");
        }
        let body = json!({"file_id": file_id});
        let answer = self.call(
            &Ask::new("POST", "/download", None, Some(&body), &[200, 406]),
            Bearer::Account,
            false,
        )?;
        let payload = match answer_json(&answer) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        };
        self.read_quota(&payload);
        let remaining = payload
            .get("remaining")
            .filter(|v| v.is_number())
            .and_then(Value::as_f64);
        let link = payload.get("link").filter(|v| py::truthy(v));
        let spent = answer.status == 406 || remaining.is_some_and(|r| r < 0.0);
        if spent || link.is_none() {
            if spent {
                self.exhaust(&payload);
                return Err(quota_exhausted(
                    self.locked()
                        .quota
                        .get("resetTimeUtc")
                        .and_then(Value::as_str),
                ));
            }
            return Err(provider_unavailable("the download answered no link"));
        }
        if remaining.is_some_and(|r| r <= 0.0) {
            // This one was the last: the next is refused before it is asked.
            self.exhaust(&payload);
        }
        Ok(py::py_str(link.expect("checked above")))
    }

    fn read_quota(&self, payload: &Map<String, Value>) {
        let mut state = self.locked();
        if let Some(remaining) = payload.get("remaining").filter(|v| v.is_number())
            && let Some(number) = remaining.as_f64()
        {
            // `max(0, int(remaining))`.
            state.quota.insert(
                "remainingDownloads".into(),
                json!(0i64.max(number.trunc() as i64)),
            );
        }
        if let Some(Value::String(reset)) = payload.get("reset_time_utc") {
            state.quota.insert("resetTimeUtc".into(), json!(reset));
        }
    }

    fn exhaust(&self, payload: &Map<String, Value>) {
        let until = payload.get("reset_time_utc").and_then(utc_seconds);
        let now = (self.clock)();
        let reset = {
            let mut state = self.locked();
            // Without a time from the server, it is asked again in an hour.
            state.exhausted_until = match until {
                Some(until) if until > now => until,
                _ => now + 3600.0,
            };
            state.state = "quota-exhausted";
            state.quota.insert("remainingDownloads".into(), json!(0));
            state
                .quota
                .get("resetTimeUtc")
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        crate::log::warning(
            "media.subtitles.opensubtitles",
            &format!(
                "{PROVIDER_NAME} download quota used up; resets {}",
                reset
                    .as_deref()
                    .filter(|r| !r.is_empty())
                    .unwrap_or("later")
            ),
        );
    }

    // -------------------------------------------------------------- login

    /// The account's session now -- the kept one if it is still good, else
    /// a login -- and today's quota read with it, so the settings show what
    /// is left before the first search. Nothing without an account.
    pub fn sign_in(&self) {
        let _ = self.bearer();
    }

    /// A user token when there is an account and it lets us in; `None` is
    /// the application's own (anonymous) quota.
    fn bearer(&self) -> Option<String> {
        if !self.credentials.account() {
            return None;
        }
        if self.is_retired() {
            return None;
        }
        let _login = self.login.lock().unwrap_or_else(|e| e.into_inner());
        let now = (self.clock)();
        {
            let state = self.locked();
            if let Some(token) = &state.token
                && now < state.expires
            {
                return Some(token.clone());
            }
            if state.login_refused || now < state.login_after {
                return None;
            }
        }
        if self.restore(now) {
            let token = self.locked().token.clone();
            // The kept session carries no quota: what is left today is read
            // as after a login.
            if let Some(token) = token.as_deref() {
                self.read_account_quota(token, now);
            }
            return token;
        }
        self.log_in(now)
    }

    /// Called with `login` held. The one-a-second limit is kept in `send`,
    /// right before the request goes out.
    fn log_in(&self, now: f64) -> Option<String> {
        {
            let mut state = self.locked();
            state.count("login");
            state.login_limited = false;
        }
        let body = json!({
            "username": self.credentials.username,
            "password": self.credentials.password,
        });
        let answer = match self.call(
            &Ask::new("POST", "/login", None, Some(&body), &[200, 401, 429]),
            Bearer::Anonymous,
            false,
        ) {
            Ok(answer) => answer,
            Err(error) => {
                self.locked().login_after = now + LOGIN_BACKOFF;
                crate::log::info(
                    "media.subtitles.opensubtitles",
                    &format!("{PROVIDER_NAME} login unavailable: {}", error.message),
                );
                return None;
            }
        };
        if answer.status == 401 {
            // The documentation's rule: stop sending those credentials.
            let mut state = self.locked();
            state.login_refused = true;
            state.state = "login-refused";
            drop(state);
            crate::log::warning(
                "media.subtitles.opensubtitles",
                &format!(
                    "{PROVIDER_NAME} refused the account; downloads continue on the application's quota"
                ),
            );
            return None;
        }
        if answer.status == 429 {
            let mut state = self.locked();
            state.login_after = now + LOGIN_BACKOFF;
            state.login_limited = true;
            return None;
        }
        let payload = match answer_json(&answer) {
            Ok(Value::Object(map)) => map,
            _ => {
                self.locked().login_after = now + LOGIN_BACKOFF;
                return None;
            }
        };
        let Some(token) = payload
            .get("token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        else {
            self.locked().login_after = now + LOGIN_BACKOFF;
            return None;
        };
        let host = payload
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_HOST);
        {
            let mut state = self.locked();
            state.token = Some(token.to_string());
            state.host = own_host(host).unwrap_or_else(|| DEFAULT_HOST.into());
            state.expires = token_expiry(token, now);
            if let Some(Value::Object(user)) = payload.get("user") {
                read_user(&mut state, user);
            }
            if state.state == "login-refused" {
                state.state = "ready";
            }
        }
        self.keep_session();
        self.read_account_quota(token, now);
        Some(token.to_string())
    }

    /// What is left of today's downloads, which is not in the login's
    /// answer nor in a kept session.
    fn read_account_quota(&self, token: &str, now: f64) {
        if let Ok(info) = self.call(
            &Ask::new("GET", "/infos/user", None, None, &[200]),
            Bearer::Given(token.to_string()),
            false,
        ) && let Ok(Value::Object(info)) = answer_json(&info)
            && let Some(Value::Object(data)) = info.get("data")
        {
            read_user(&mut self.locked(), data);
        }
        // Spent already, from another device: nothing is offered until it
        // resets, or -- with no time said -- until it is tried again in an
        // hour, as a used-up download leaves it.
        {
            let mut state = self.locked();
            let zero = state.quota.get("remainingDownloads").and_then(Value::as_f64).is_some_and(|left| left <= 0.0);
            if zero && now >= state.exhausted_until {
                let reset = state.quota.get("resetTimeUtc").and_then(utc_seconds);
                state.exhausted_until = match reset {
                    Some(reset) if reset > now => reset,
                    _ => now + 3600.0,
                };
                state.state = "quota-exhausted";
            }
        }
    }

    fn account_key(&self) -> String {
        let text = format!(
            "{}\u{1f}{}",
            self.credentials.username.as_deref().map_or("None", |u| u),
            self.credentials.password.as_deref().map_or("None", |p| p),
        );
        let hash = Sha256::digest(text.as_bytes());
        let mut hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        hex.truncate(24);
        hex
    }

    /// A token kept from an earlier run of the worker, for this account.
    fn restore(&self, now: f64) -> bool {
        let Some(path) = &self.session_file else {
            return false;
        };
        let Some(kept) = std::fs::read(path)
            .ok()
            .and_then(|raw| String::from_utf8(raw).ok())
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        else {
            return false;
        };
        let Value::Object(kept) = kept else {
            return false;
        };
        if kept.get("account").and_then(Value::as_str) != Some(self.account_key().as_str()) {
            return false;
        }
        let (Some(Value::String(token)), Some(expires)) = (
            kept.get("token"),
            kept.get("expires")
                .filter(|e| e.is_number())
                .and_then(Value::as_f64),
        ) else {
            return false;
        };
        if now >= expires {
            return false;
        }
        let host = kept.get("host").map(py::py_str).unwrap_or_default();
        let mut state = self.locked();
        state.token = Some(token.clone());
        state.expires = expires;
        state.host = own_host(&host).unwrap_or_else(|| DEFAULT_HOST.into());
        true
    }

    fn keep_session(&self) {
        let Some(path) = &self.session_file else {
            return;
        };
        let _files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_retired() {
            return;
        }
        let payload = {
            let state = self.locked();
            json!({
                "account": self.account_key(),
                "token": state.token,
                "expires": state.expires,
                "host": state.host,
            })
        };
        let temporary = path.with_file_name(format!(
            "{}.part",
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        ));
        let written = (|| -> std::io::Result<()> {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&py::json_dumps_ascii(&payload))?;
            std::fs::rename(&temporary, path)
        })();
        if let Err(error) = written {
            crate::log::info(
                "media.subtitles.opensubtitles",
                &format!("{PROVIDER_NAME} session not kept: {:?}", error.kind()),
            );
        }
    }

    fn forget_token(&self) {
        {
            let mut state = self.locked();
            state.token = None;
            state.expires = 0.0;
        }
        let _files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_retired() {
            return;
        }
        if let Some(path) = &self.session_file {
            let _ = std::fs::remove_file(path);
        }
    }

    // ------------------------------------------------------------ plumbing

    fn call(
        &self,
        ask: &Ask<'_>,
        bearer: Bearer,
        retried: bool,
    ) -> Result<HttpResponse, MediaError> {
        let Ask {
            method,
            path,
            params,
            body,
            expected,
        } = *ask;
        if self.is_retired() {
            return Err(provider_unavailable("off"));
        }
        {
            let now = (self.clock)();
            if now < self.locked().quiet_until {
                return Err(provider_unavailable("rate limited"));
            }
        }
        let token = match &bearer {
            Bearer::Account => self.bearer(),
            Bearer::Anonymous => None,
            Bearer::Given(token) => Some(token.clone()),
        };
        let mut headers: Vec<(String, String)> = vec![
            (
                "Api-Key".into(),
                self.credentials.api_key.clone().unwrap_or_default(),
            ),
            ("User-Agent".into(), self.credentials.user_agent.clone()),
            ("Accept".into(), "application/json".into()),
        ];
        if let Some(token) = &token {
            headers.push(("Authorization".into(), format!("Bearer {token}")));
        }
        let data = body.map(py::json_dumps_ascii);
        if data.is_some() {
            headers.push(("Content-Type".into(), "application/json".into()));
        }
        let host = self.locked().host.clone();
        let mut url = format!("https://{host}{API_PATH}{path}");
        if let Some(params) = params.filter(|p| !p.is_empty()) {
            let mut pairs: Vec<(String, String)> = params
                .iter()
                .map(|(k, v)| (k.clone(), py::py_str(v).to_lowercase()))
                .collect();
            pairs.sort();
            let borrowed: Vec<(&str, &str)> = pairs
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            url.push('?');
            url.push_str(&py::urlencode(&borrowed));
        }
        let answer = self.send(method, url, data, headers)?;
        // Only an account token is renewed here: the login's own follow-up
        // (`Given`) runs inside the login and answers as it is.
        if answer.status == 401 && token.is_some() && !retried && matches!(bearer, Bearer::Account)
        {
            // The token went stale before its time: once more with a new one.
            self.forget_token();
            return self.call(ask, Bearer::Account, true);
        }
        if answer.status == 429 && !expected.contains(&429) {
            let now = (self.clock)();
            let mut state = self.locked();
            state.quiet_until = now + RATE_BACKOFF;
            state.state = "rate-limited";
            return Err(provider_unavailable("rate limited"));
        }
        if !expected.contains(&answer.status) {
            if answer.status == 403 {
                // A wrong key or User-Agent: an operator's fault.
                self.locked().state = "refused";
            }
            return Err(provider_unavailable(&format!("HTTP {}", answer.status)));
        }
        let mut state = self.locked();
        if matches!(state.state, "rate-limited" | "refused" | "unavailable") {
            state.state = "ready";
        }
        Ok(answer)
    }

    /// One request, spaced from the last, redirects followed by hand and
    /// only within the API's own hosts.
    fn send(
        &self,
        method: &'static str,
        mut url: String,
        data: Option<Vec<u8>>,
        headers: Vec<(String, String)>,
    ) -> Result<HttpResponse, MediaError> {
        // A login stays one across its redirects, whatever path they name.
        let logging_in = method == "POST" && url.split('?').next().is_some_and(|path| path.ends_with("/login"));
        for _ in 0..=MAX_REDIRECTS {
            let wait = {
                let now = (self.clock)();
                let mut state = self.locked();
                let wait = state.last_request + REQUEST_SPACING - now;
                state.last_request = now.max(state.last_request + REQUEST_SPACING);
                wait
            };
            if wait > 0.0 {
                (self.sleep)(wait);
            }
            if self.is_retired() {
                return Err(provider_unavailable("off"));
            }
            let call = Call {
                method,
                url: url.clone(),
                body: data.clone(),
                headers: headers.clone(),
            };
            // A login, one a second across every provider, counted from
            // when it really goes out -- after every other wait.
            let _sent = logging_in.then(|| {
                let mut last = self.login_sent.lock().unwrap_or_else(|e| e.into_inner());
                let wait = 1.0 - ((self.clock)() - *last);
                if wait > 0.0 {
                    (self.sleep)(wait);
                }
                *last = (self.clock)();
                last
            });
            // Once more after the wait: put out of use meanwhile, it sends
            // nothing.
            if self.is_retired() {
                return Err(provider_unavailable("off"));
            }
            let answer = match (self.transport)(&call) {
                Ok(answer) => answer,
                Err(_) => {
                    self.locked().state = "unavailable";
                    // The URL is the API's own; still, only the reason is said.
                    return Err(provider_unavailable("unreachable"));
                }
            };
            if matches!(answer.status, 301 | 302 | 307 | 308) {
                let next = answer
                    .header("location")
                    .filter(|l| !l.is_empty())
                    .and_then(|location| url::Url::parse(&url).ok()?.join(location).ok())
                    .map(|joined| joined.to_string());
                match next.as_deref().and_then(provider_url) {
                    Some(next) => {
                        url = next;
                        continue;
                    }
                    None => return Err(provider_unavailable("redirected away from the API")),
                }
            }
            return Ok(answer);
        }
        Err(provider_unavailable("too many redirects"))
    }
}

fn answer_json(answer: &HttpResponse) -> Result<Value, MediaError> {
    serde_json::from_slice(&answer.body).map_err(|_| {
        MediaError::upstream(format!(
            "{PROVIDER_NAME} answered something that is not JSON"
        ))
    })
}

fn read_user(state: &mut State, user: &Map<String, Value>) {
    for (source, target) in [
        ("allowed_downloads", "allowedDownloads"),
        ("remaining_downloads", "remainingDownloads"),
        ("vip", "vip"),
        ("level", "level"),
    ] {
        if let Some(value) = user.get(source).filter(|v| !v.is_null()) {
            state.quota.insert(target.into(), value.clone());
        }
    }
}

/// A JSON integer that is not a bool: `isinstance(v, int) and not
/// isinstance(v, bool)`.
fn integer(value: Option<&Value>) -> Option<i64> {
    value
        .filter(|v| v.is_i64() || v.is_u64())
        .and_then(Value::as_i64)
}

fn text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) if !py::strip(s).is_empty() => Some(py::strip(s).to_string()),
        Value::Number(n) if n.is_i64() || n.is_u64() => Some(n.to_string()),
        _ => None,
    }
}

/// One `/subtitles` result as a candidate: its first file, and what the
/// result says about all of them.
pub fn parse_result(item: &Value) -> Option<Subtitle> {
    let attributes = item.get("attributes")?.as_object()?;
    let files: Vec<&Map<String, Value>> = match attributes.get("files") {
        Some(Value::Array(entries)) => entries
            .iter()
            .filter_map(Value::as_object)
            .filter(|entry| integer(entry.get("file_id")).is_some())
            .collect(),
        _ => Vec::new(),
    };
    let first = files
        .iter()
        .min_by_key(|entry| integer(entry.get("cd_number")).unwrap_or(1))
        .copied()?;
    let file_id = integer(first.get("file_id"))?;
    let release = text(attributes.get("release")).or_else(|| text(first.get("file_name")));
    let fps = attributes
        .get("fps")
        .filter(|v| v.is_number())
        .and_then(Value::as_f64)
        .filter(|f| *f > 0.0);
    let flag = |key: &str| attributes.get(key) == Some(&Value::Bool(true));
    let details = ProviderDetails {
        subtitle_id: text(attributes.get("subtitle_id")).or_else(|| text(item.get("id"))),
        file_id: Some(file_id),
        release: release.clone(),
        fps,
        nb_cd: integer(attributes.get("nb_cd")),
        files: files.len() as i64,
        hearing_impaired: flag("hearing_impaired"),
        foreign_parts_only: flag("foreign_parts_only"),
        from_trusted: flag("from_trusted"),
        ratings: attributes
            .get("ratings")
            .filter(|v| v.is_number())
            .and_then(Value::as_f64),
        download_count: integer(attributes.get("download_count")),
        ai_translated: flag("ai_translated"),
        machine_translated: flag("machine_translated"),
    };
    Some(Subtitle {
        id: format!("{PROVIDER}:{file_id}"),
        url: format!("{URL_PREFIX}{file_id}"),
        language: text(attributes.get("language")),
        addon_id: None,
        source: SubtitleSource::Provider,
        label: release,
        hash_match: flag("moviehash_match"),
        provider: Some(PROVIDER.into()),
        provider_name: Some(PROVIDER_NAME.into()),
        details: Some(details),
    })
}

pub fn file_id_of(subtitle: &Subtitle) -> Option<i64> {
    if subtitle.provider.as_deref() != Some(PROVIDER) {
        return None;
    }
    subtitle.details.as_ref()?.file_id
}

/// `host` if it is one of the API's.
pub fn own_host(host: &str) -> Option<String> {
    let host = py::strip(host).to_lowercase();
    let host = host.trim_end_matches('.');
    (host == "opensubtitles.com" || host.ends_with(".opensubtitles.com")).then(|| host.to_string())
}

/// When the token stops working: its own `exp`, else the documented day.
pub fn token_expiry(token: &str, now: f64) -> f64 {
    let claims = token.split('.').nth(1).and_then(|segment| {
        // `urlsafe_b64decode(segment + "===")`, which skips what is not of
        // the alphabet and tolerates any padding.
        let cleaned: String = segment
            .chars()
            .map(|c| match c {
                '+' => '-',
                '/' => '_',
                other => other,
            })
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        let engine = base64::engine::GeneralPurpose::new(
            &base64::alphabet::URL_SAFE,
            base64::engine::GeneralPurposeConfig::new()
                .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
                .with_decode_allow_trailing_bits(true),
        );
        let raw = engine.decode(cleaned).ok()?;
        serde_json::from_slice::<Value>(&raw).ok()
    });
    if let Some(expires) = claims
        .as_ref()
        .and_then(|c| c.get("exp"))
        .and_then(py::float_of)
        && expires > now
    {
        return expires - TOKEN_MARGIN;
    }
    now + TOKEN_LIFETIME - TOKEN_MARGIN
}

/// `datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp()`.
///
/// A time without an offset is read as UTC; Python would have read it in
/// the board's local zone, which on the appliance is UTC.
pub fn utc_seconds(value: &Value) -> Option<f64> {
    let text = value
        .as_str()
        .filter(|t| !t.is_empty())?
        .replace('Z', "+00:00");
    let (date, rest) = text.split_at(text.len().min(10));
    let mut fields = date.split('-');
    let (year, month, day) = (
        fields.next()?.parse::<i64>().ok()?,
        fields.next()?.parse::<i64>().ok()?,
        fields.next()?.parse::<i64>().ok()?,
    );
    if date.len() != 10 || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut seconds_of_day = 0.0;
    let mut offset = 0.0;
    if !rest.is_empty() {
        let rest = rest.strip_prefix('T').or_else(|| rest.strip_prefix(' '))?;
        let split = rest.find(['+', '-']).unwrap_or(rest.len());
        let (clock, zone) = rest.split_at(split);
        let mut parts = clock.split(':');
        let hours: f64 = parts.next()?.parse().ok()?;
        let minutes: f64 = parts.next().map_or(Some(0.0), |m| m.parse().ok())?;
        let seconds: f64 = parts.next().map_or(Some(0.0), |s| s.parse().ok())?;
        if parts.next().is_some() || hours > 23.0 || minutes > 59.0 || seconds >= 60.0 {
            return None;
        }
        seconds_of_day = hours * 3600.0 + minutes * 60.0 + seconds;
        if !zone.is_empty() {
            let sign = if zone.starts_with('-') { -1.0 } else { 1.0 };
            let digits: String = zone[1..].chars().filter(|c| *c != ':').collect();
            if digits.len() < 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let h: f64 = digits[..2].parse().ok()?;
            let m: f64 = digits[2..4].parse().ok()?;
            let s: f64 = if digits.len() >= 6 {
                digits[4..6].parse().ok()?
            } else {
                0.0
            };
            offset = sign * (h * 3600.0 + m * 60.0 + s);
        }
    }
    // Days since 1970-01-01, proleptic Gregorian.
    let (y, m) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days as f64 * 86400.0 + seconds_of_day - offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_role_is_https_to_the_providers_hosts_only() {
        assert!(provider_url("https://api.opensubtitles.com/api/v1/subtitles?x=1").is_some());
        assert!(provider_url("https://vip-api.opensubtitles.com/api/v1/login").is_some());
        assert!(provider_url("https://API.OpenSubtitles.com./api/v1").is_some());
        for refused in [
            "http://api.opensubtitles.com/api/v1",
            "https://opensubtitles.com.evil.example/api",
            "https://evilopensubtitles.com/api",
            "https://user:pw@api.opensubtitles.com/api",
            "https://api.opensubtitles.com:8443/api",
            "https://127.0.0.1/api",
        ] {
            assert!(provider_url(refused).is_none(), "{refused}");
        }
    }

    #[test]
    fn iso_times() {
        assert_eq!(utc_seconds(&json!("1970-01-01T00:00:00Z")), Some(0.0));
        assert_eq!(
            utc_seconds(&json!("2099-01-01T00:00:00.000Z")),
            Some(4_070_908_800.0)
        );
        assert_eq!(
            utc_seconds(&json!("2000-03-01T01:00:00+01:00")),
            Some(951_868_800.0)
        );
        assert_eq!(utc_seconds(&json!("yesterday")), None);
    }
}
