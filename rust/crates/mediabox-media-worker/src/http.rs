//! One bounded HTTP client for every outbound call the media core makes
//! (`media/http.py`).
//!
//! Every provider the media core talks to is somebody else's server: the
//! Stremio API, whatever addons the user installed, the local streaming
//! server. None of them is trusted to be fast, small, or well behaved, so all
//! three are capped here instead of at each call site:
//!
//! * a connect deadline and a per-read deadline on every request,
//! * a hard byte ceiling on every response body, compressed and decoded,
//! * a redirect limit, with the scheme re-checked at each hop.
//!
//! No cookie jar, no proxy (whatever the environment says), no automatic
//! redirect or decompression: each of those is done here, where it is
//! bounded. Certificates are always verified, against the platform's store.
//!
//! The rest of the worker is synchronous, as the reference was; the client is
//! asynchronous, so its calls run on [`runtime`], a small runtime of the
//! worker's own that no caller ever runs inside.

use crate::error::MediaError;
use crate::log;
use crate::py;
use crate::security::{
    SourcePolicy, check_destination, local_grant, streaming_media_path, validate_source_url,
};
use flate2::read::{MultiGzDecoder, ZlibDecoder};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::io::Read;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const LOGGER: &str = "media.http";

/// Provider answers are catalogues and manifests, not media. A megabyte is
/// several thousand catalogue entries; anything past four is a provider
/// fault.
pub const MAX_JSON_BYTES: usize = 4 * 1024 * 1024;
pub const DEFAULT_TIMEOUT_SECONDS: f64 = 15.0;
pub const MAX_REDIRECTS: usize = 5;
/// The addon protocol is plain HTTPS; `http` stays for the loopback
/// streaming server and the local-files addon.
pub const ALLOWED_SCHEMES: [&str; 2] = ["http", "https"];
pub const USER_AGENT: &str = "MediaBox/2.0 (+headless media core)";

/// The worker's own runtime for outbound I/O. Synchronous callers wait on it
/// with [`block_on`]; it is never dropped, so nothing it owns is torn down
/// under a request.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("media-io")
            .enable_all()
            .build()
            .expect("the I/O runtime starts")
    })
}

/// Runs `future` to completion on [`runtime`]. Called only from synchronous
/// code: a request handler's blocking thread or a worker's own thread.
pub fn block_on<F: Future>(future: F) -> F::Output {
    runtime().block_on(future)
}

/// A URL as it may appear in a message or a log line: scheme and host only.
/// Addon transport URLs and stream links carry account tokens in their paths
/// and queries; none of that leaves this process in an error.
pub fn redact(url: &str) -> String {
    match py::urlsplit(url) {
        Ok(split) => match split.hostname() {
            Some(host) if !split.scheme.is_empty() => format!("{}://{host}", split.scheme),
            Some(host) => host,
            None => "the source".to_string(),
        },
        Err(_) => "the source".to_string(),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HttpResponse {
    pub status: u16,
    /// Lower-cased names; a repeated header keeps its last value.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub url: String,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// The body as JSON. A UTF-8 byte order mark is read past, as
    /// `json.loads` does on bytes.
    pub fn json(&self) -> Result<Value, MediaError> {
        let body = self
            .body
            .strip_prefix(b"\xef\xbb\xbf".as_slice())
            .unwrap_or(&self.body);
        serde_json::from_slice(body).map_err(|_| {
            MediaError::upstream(format!("{} did not return JSON", redact(&self.url)))
                .with_details(json!({"status": self.status}))
        })
    }
}

/// Anything that is not a plain http(s) URL with a host is refused.
pub fn check_scheme(url: &str) -> Result<&str, MediaError> {
    if url.is_empty() {
        return Err(MediaError::invalid_request(
            "url must be a non-empty string",
        ));
    }
    if url.contains(['\r', '\n', '\0']) {
        return Err(MediaError::invalid_request(
            "url contains forbidden control characters",
        ));
    }
    // A URL `urlsplit` refuses is the reference's ValueError: a 500.
    let parsed = py::urlsplit(url).map_err(|_| MediaError::internal())?;
    if !ALLOWED_SCHEMES.contains(&parsed.scheme.as_str()) {
        return Err(MediaError::invalid_request(
            "url scheme must be one of ('http', 'https')",
        ));
    }
    if parsed.hostname().is_none() {
        return Err(MediaError::invalid_request("url must include a host"));
    }
    Ok(url)
}

/// Who an outbound request is made for, which decides where it may go.
///
/// Every role is held to the same redirect rules (no https→http, no body or
/// caller header carried to another origin); they differ in which origins
/// and addresses they may reach.
#[derive(Debug, Clone)]
pub enum Access {
    /// The account API: only its configured origin, on every hop. Its
    /// addresses are held to the public rules unless the origin is an IP
    /// literal the operator configured.
    Account { origin: String },
    /// The local streaming server's own API (settings, torrent stats): only
    /// its configured origin, the one place it is trusted to be local.
    StreamingServer { origin: String },
    /// A film the streaming server serves: only its configured origin, and
    /// only its media paths (`security::streaming_media_path`), on every hop.
    /// Given only to a URL the source policy grants that origin's media
    /// paths to; never its settings or any other part of its API.
    StreamingMedia { origin: String },
    /// Everything else — addons, catalogues, feeds: the source policy's
    /// public rules, checked on the address actually connected to. No local
    /// origin, whatever origin an addon URL names.
    Public(SourcePolicy),
}

impl Default for Access {
    fn default() -> Self {
        Access::Public(SourcePolicy::default())
    }
}

impl Access {
    /// The origin every hop must keep, for the roles that have one.
    fn pinned_origin(&self) -> Option<&str> {
        match self {
            Access::Account { origin }
            | Access::StreamingServer { origin }
            | Access::StreamingMedia { origin } => Some(origin),
            Access::Public(_) => None,
        }
    }

    /// The policy the addresses a name resolves to are held to; none for a
    /// configured local server.
    fn address_policy(&self) -> Option<SourcePolicy> {
        match self {
            Access::Account { .. } => Some(SourcePolicy::default().public_only()),
            Access::StreamingServer { .. } | Access::StreamingMedia { .. } => None,
            Access::Public(policy) => Some(policy.public_only()),
        }
    }

    fn describe(&self) -> &'static str {
        match self {
            Access::Account { .. } => "the account API",
            Access::StreamingServer { .. } => "the streaming server",
            Access::StreamingMedia { .. } => "the streaming server's media",
            Access::Public(_) => "a public source",
        }
    }
}

/// Headers whose value is a credential: never in a `{:?}`.
pub fn secret_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization" | "proxy-authorization" | "api-key" | "x-api-key" | "cookie" | "set-cookie"
    )
}

/// Headers as `{:?}` may show them: a credential's value replaced.
pub fn masked_headers(headers: &[(String, String)]) -> Vec<(&str, &str)> {
    headers
        .iter()
        .map(|(name, value)| (name.as_str(), if secret_header(name) { "…" } else { value.as_str() }))
        .collect()
}

/// One request's options; [`Request::default`] is a GET for JSON.
#[derive(Clone)]
pub struct Request {
    pub method: &'static str,
    pub body: Option<Vec<u8>>,
    pub headers: Vec<(String, String)>,
    pub timeout_seconds: f64,
    pub max_bytes: usize,
    pub allow_redirects: bool,
    /// The caller asked for a span of something larger: the first
    /// `max_bytes` are returned and the rest is not read.
    pub truncate: bool,
    pub access: Access,
    /// A small, repeatable GET -- an addon's catalogue, record or source
    /// list: if no answer has begun after `HEDGE_AFTER`, it is asked again
    /// on a new connection and the first answer is taken (`request`).
    pub hedge: bool,
}

/// Never the body (a login carries a password in it) nor a credential's
/// header: only their shape.
impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("body_bytes", &self.body.as_ref().map(Vec::len))
            .field("headers", &masked_headers(&self.headers))
            .field("timeout_seconds", &self.timeout_seconds)
            .field("max_bytes", &self.max_bytes)
            .field("allow_redirects", &self.allow_redirects)
            .field("truncate", &self.truncate)
            .field("access", &self.access)
            .field("hedge", &self.hedge)
            .finish()
    }
}

impl Default for Request {
    fn default() -> Self {
        Self {
            method: "GET",
            body: None,
            headers: Vec::new(),
            timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
            max_bytes: MAX_JSON_BYTES,
            allow_redirects: true,
            truncate: false,
            access: Access::default(),
            hedge: false,
        }
    }
}

/// Caller headers that may follow a request to another origin. Everything
/// else a caller set — `Authorization`, `Cookie`, an API key — stays with
/// the origin it was meant for. `Range` and `Accept-Encoding` describe the
/// read, not who asks: a debrid source is an add-on's address redirected to
/// the file's host, and a range read that arrives there without its range
/// is answered with the whole file (the reference sent them on, too).
const CROSS_ORIGIN_HEADERS: [&str; 4] = ["accept", "accept-language", "range", "accept-encoding"];

/// The resolver every client uses: what a name resolves to is checked
/// against the policy here, and only the addresses it allows are handed to
/// the connector — no second resolution follows.
struct CheckedResolver {
    policy: Option<SourcePolicy>,
    cancel: crate::cancel::Cancel,
}

impl reqwest::dns::Resolve for CheckedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let policy = self.policy.clone();
        let host = name.as_str().to_string();
        let cancel = self.cancel.clone();
        Box::pin(async move {
            // libc/NSS resolution is not forcibly cancellable. Track its
            // thread until it returns, even if the HTTP future is dropped.
            let (sent, received) = tokio::sync::oneshot::channel();
            let name = host.clone();
            let asked = std::time::Instant::now();
            cancel.spawn(
                std::thread::Builder::new().name("media-dns".into()),
                move || {
                    // reqwest's resolver is handed no deadline: what bounds a
                    // second ask here is the request itself — a dropped one
                    // (timeout, another address won) closes `sent`, and the
                    // lookup does not ask again for it.
                    let found = crate::dns::lookup_until(&name, 0, None, &|| !sent.is_closed());
                    let _ = sent.send(found);
                },
            )?;
            let found = received.await??;
            let took = asked.elapsed();
            if took >= Duration::from_millis(50) {
                log::info(
                    LOGGER,
                    &format!("{host} resolved in {} ms", took.as_millis()),
                );
            }
            let Some(policy) = policy else {
                return Ok(Box::new(found.into_iter()) as reqwest::dns::Addrs);
            };
            if policy.extra_denied_hosts.contains(&host.to_lowercase()) {
                return Err("this host is not an allowed source".into());
            }
            let (allowed, refused) = admit(&found, &policy);
            if allowed.is_empty() {
                log::warning(
                    LOGGER,
                    &format!(
                        "{host} resolved only to addresses the source policy refuses ({})",
                        refused.join("; ")
                    ),
                );
                return Err(format!("{host} resolves only to refused addresses").into());
            }
            Ok(Box::new(allowed.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// The addresses `policy` allows, and why each other one was refused.
pub fn admit(
    addresses: &[std::net::SocketAddr],
    policy: &SourcePolicy,
) -> (Vec<std::net::SocketAddr>, Vec<String>) {
    let mut allowed = Vec::new();
    let mut refused = Vec::new();
    for address in addresses {
        match check_destination(&address.ip(), false, policy) {
            Ok(()) => allowed.push(*address),
            Err(error) => refused.push(format!("{}: {}", address.ip(), error.message)),
        }
    }
    (allowed, refused)
}

/// Idle connections kept per origin: the board asks one provider for up to
/// four catalogues at once.
const POOL_IDLE_PER_HOST: usize = 4;
/// How long an idle connection is kept: past a board, a title and Discover.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a new connection is given before a second one is opened beside
/// it. The kernel resends a lost SYN after 1 s, then 3 s, then 7 s, on the
/// same flow; on the appliance's network an opening that lost its SYN lost
/// the resends too (6-7 s in `SYN-SENT`) while openings on other ports went
/// through at once. A fresh connection, on a fresh port, is what gets
/// through: once, after this long, with the request's whole deadline.
const FIRST_CONNECT: Duration = Duration::from_millis(1500);
/// How long a hedged request waits for its answer to begin before it is
/// asked again on a new connection. A connection that is open can stall the
/// same way an opening does: on the appliance a catalogue request sent on a
/// pooled connection went unacknowledged for 8.6 s, resent by the kernel at
/// 0.26, 0.5, 1.1, 2.1, 4.2 and 8.5 s, while nine other connections to the
/// same provider answered. Providers answer these in 0.05-0.5 s.
const HEDGE_AFTER: Duration = Duration::from_millis(2000);

/// One client per timeout and address policy: connect and read deadlines
/// are the client's, as a socket timeout was the reference's. No proxy is
/// ever used.
///
/// Connections are kept for reuse, a few per origin and briefly. The
/// reference kept none (urllib), and every request then opened its own TCP
/// and TLS connection: on the appliance's network one opening in a few dozen
/// lost its SYN and waited out the kernel's retransmissions -- 1, 3, 7 s --
/// which is how Discover's first page took 7.8 s while the provider answered
/// in 0.35 s. A browser reuses its connection; this does too. A pooled
/// connection is per origin and per client, and a client is per address
/// policy, so reuse never carries a request past the policy that admitted
/// its connection; a client whose cancel root stops is dropped with its pool.
/// The client, and how long it took to build when this call built it.
fn client(
    timeout_seconds: f64,
    access: &Access,
    first_connect: bool,
    pooled: bool,
) -> Result<(reqwest::Client, Option<Duration>), MediaError> {
    type Clients = HashMap<String, (crate::cancel::Cancel, reqwest::Client)>;
    static CLIENTS: OnceLock<Mutex<Clients>> = OnceLock::new();
    let timeout = Duration::from_secs_f64(timeout_seconds.max(0.001));
    let connect = if first_connect {
        timeout.min(FIRST_CONNECT)
    } else {
        timeout
    };
    let policy = access.address_policy();
    let cancel = crate::cancel::Cancel::current().root();
    let key = format!(
        "{}|{}|{}|{pooled}|{:?}",
        cancel.root_id(),
        timeout.as_micros(),
        connect.as_micros(),
        policy
            .as_ref()
            .map(|p| (p.allow_private, &p.extra_denied_hosts))
    );
    let mut clients = CLIENTS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    clients.retain(|_, (cancel, _)| !cancel.stopped());
    if let Some((_, existing)) = clients.get(&key) {
        return Ok((existing.clone(), None));
    }
    let building = std::time::Instant::now();
    if clients.len() >= 64 {
        clients.clear();
    }
    let built = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(CheckedResolver {
            policy,
            cancel: cancel.clone(),
        })
        .connect_timeout(connect)
        .read_timeout(timeout)
        .pool_max_idle_per_host(if pooled { POOL_IDLE_PER_HOST } else { 0 })
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
        .build()
        .map_err(|error| {
            log::error(
                LOGGER,
                &format!("The HTTP client could not be built: {error}"),
            );
            MediaError::internal()
        })?;
    clients.insert(key, (cancel, built.clone()));
    Ok((built, Some(building.elapsed())))
}

/// What went wrong, without the URL reqwest would otherwise print.
fn reason(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut text = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

fn unreachable(target: &str, error: reqwest::Error) -> MediaError {
    MediaError::upstream(format!("{} is unreachable", redact(target)))
        .with_details(json!({"reason": reason(error)}))
}

/// `urljoin(base, location)`, as the reference resolved a redirect.
fn join(base: &str, location: &str) -> Result<String, MediaError> {
    let base = url::Url::parse(base).map_err(|_| MediaError::internal())?;
    base.join(location)
        .map(String::from)
        .map_err(|_| MediaError::invalid_request("url must include a host"))
}

/// The origin of `url` as the URL parser canonicalises it (lower-cased
/// host, IDNA, default port dropped), which is what is connected to.
fn origin_of(url: &str) -> Result<String, MediaError> {
    url::Url::parse(url)
        .map(|parsed| parsed.origin().ascii_serialization())
        .map_err(|_| MediaError::invalid_request("url must include a host"))
}

/// Whether `access` may send a request to `url` at all: the pinned origin
/// for the roles that have one; for the public role the policy's rules on
/// the canonical host — a literal address is checked here, since no
/// resolver sees it, and a name is checked by [`CheckedResolver`].
fn admit_target(url: &str, access: &Access) -> Result<(), MediaError> {
    if let Some(origin) = access.pinned_origin() {
        let pinned = origin_of(origin)?;
        if origin_of(url)? != pinned {
            return Err(MediaError::upstream(format!(
                "{} may only be reached at its configured origin; {} is refused",
                access.describe(),
                redact(url)
            )));
        }
        if matches!(access, Access::StreamingMedia { .. })
            && !py::urlsplit(url).is_ok_and(|parts| streaming_media_path(&parts.path))
        {
            return Err(MediaError::upstream(format!(
                "{} serves only its media paths; {} is refused",
                access.describe(),
                redact(url)
            )));
        }
        return Ok(());
    }
    let Some(policy) = access.address_policy() else {
        return Ok(());
    };
    let offline = SourcePolicy {
        resolve_names: false,
        ..policy.clone()
    };
    validate_source_url(url, &offline)?;
    let parsed =
        url::Url::parse(url).map_err(|_| MediaError::invalid_request("url must include a host"))?;
    let literal = match parsed.host() {
        Some(url::Host::Ipv4(v4)) => Some(std::net::IpAddr::V4(v4)),
        Some(url::Host::Ipv6(v6)) => Some(std::net::IpAddr::V6(v6)),
        _ => None,
    };
    if let Some(address) = literal
        && local_grant(url, &policy).is_none()
    {
        check_destination(&address, false, &policy)?;
    }
    Ok(())
}

/// Requests under way to one origin at a time: each attempt -- the first
/// connection, its replacement, a hedge, every redirect hop -- holds a place
/// from sending its request until its answer has been read or dropped. The
/// pool keeps at most as many idle connections (`POOL_IDLE_PER_HOST`); this is
/// the bound on live ones.
const ACTIVE_PER_ORIGIN: usize = 4;

/// The places for requests to `origin`, shared by every request in the
/// worker. A gate nobody holds or waits on is forgotten.
fn origin_gate(origin: &str) -> std::sync::Arc<tokio::sync::Semaphore> {
    use std::sync::Arc;
    static GATES: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>> = OnceLock::new();
    let mut gates = GATES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    gates.retain(|_, gate| Arc::strong_count(gate) > 1);
    Arc::clone(
        gates
            .entry(origin.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(ACTIVE_PER_ORIGIN))),
    )
}

/// A place to send one request to `target`, within `wait`.
async fn place_for(
    target: &str,
    wait: Duration,
) -> Result<tokio::sync::OwnedSemaphorePermit, MediaError> {
    let origin = origin_of(target)?;
    let asked = std::time::Instant::now();
    match tokio::time::timeout(wait, origin_gate(&origin).acquire_owned()).await {
        Ok(Ok(place)) => {
            let took = asked.elapsed();
            if took >= Duration::from_millis(50) {
                log::info(
                    LOGGER,
                    &format!(
                        "{} waited {} ms behind {ACTIVE_PER_ORIGIN} requests under way",
                        redact(target),
                        took.as_millis()
                    ),
                );
            }
            Ok(place)
        }
        Ok(Err(_)) => Err(MediaError::internal()),
        Err(_) => Err(MediaError::upstream(format!(
            "{} had {ACTIVE_PER_ORIGIN} requests under way for {:.1} s",
            redact(target),
            wait.as_secs_f64()
        ))),
    }
}

/// An answer's status, headers and body, read whole up to one byte past
/// `limit`, so an oversized body is detected rather than cut into malformed
/// JSON. A redirect that is to be followed is answered without its body.
type Answer = Result<(u16, HashMap<String, String>, Vec<u8>), MediaError>;

async fn read_answer(
    mut response: reqwest::Response,
    limit: usize,
    truncate: bool,
    may_follow: bool,
    current: &str,
) -> Answer {
    let status = response.status().as_u16();
    let mut headers = HashMap::new();
    for (name, value) in response.headers() {
        headers.insert(
            name.as_str().to_ascii_lowercase(),
            String::from_utf8_lossy(value.as_bytes()).into_owned(),
        );
    }
    if matches!(status, 301 | 302 | 303 | 307 | 308)
        && may_follow
        && headers.get("location").is_some_and(|l| !l.is_empty())
    {
        return Ok((status, headers, Vec::new()));
    }
    let mut raw = Vec::new();
    while raw.len() <= limit {
        match response.chunk().await {
            Ok(Some(chunk)) => raw.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(error) => return Err(unreachable(current, error)),
        }
    }
    if raw.len() > limit && truncate {
        raw.truncate(limit);
    }
    Ok((status, headers, raw))
}

fn out_of_time(target: &str, left: Duration) -> MediaError {
    MediaError::upstream(format!(
        "{} did not answer within {:.1} s",
        redact(target),
        left.as_secs_f64()
    ))
}

/// The connections one attempt is made on: `first` for every hop, and
/// `fallback` for a hop whose connection did not open within
/// `FIRST_CONNECT`.
struct Attempt<'a> {
    first: &'a reqwest::Client,
    fallback: Option<&'a reqwest::Client>,
}

/// One attempt at a request, to its end: every redirect decided and followed,
/// the body read, its size held to the ceiling and decoded. What it returns is
/// what `request` returns.
///
/// Every redirect is decided before the next request is sent: https never
/// becomes http; a body, a non-idempotent method or a caller header never goes
/// to another origin; the account and streaming-server roles never leave their
/// origin; the public role never reaches an address its policy refuses.
async fn attempt(
    url: &str,
    options: &Request,
    on: Attempt<'_>,
) -> Result<HttpResponse, MediaError> {
    let mut target = check_scheme(url)?.to_string();
    let mut remaining_redirects = if options.allow_redirects {
        MAX_REDIRECTS
    } else {
        0
    };
    let mut method = options.method;
    let mut body = options.body.clone();
    let mut headers_out = options.headers.clone();
    let wait = Duration::from_secs_f64(options.timeout_seconds.max(0.001));
    loop {
        let verb =
            reqwest::Method::from_bytes(method.as_bytes()).map_err(|_| MediaError::internal())?;
        let build = |client: &reqwest::Client| {
            let mut outgoing = client.request(verb.clone(), target.as_str());
            // urllib's `add_header` replaces: a caller's `Accept-Encoding:
            // identity` (a range read of a film) is sent instead of the
            // default, not beside it.
            for (name, value) in [
                ("User-Agent", USER_AGENT),
                ("Accept-Encoding", "gzip, deflate"),
            ] {
                if !headers_out
                    .iter()
                    .any(|(given, _)| given.eq_ignore_ascii_case(name))
                {
                    outgoing = outgoing.header(name, value);
                }
            }
            for (name, value) in &headers_out {
                outgoing = outgoing.header(name.as_str(), value.as_str());
            }
            if let Some(payload) = &body {
                outgoing = outgoing.body(payload.clone());
            }
            outgoing
        };
        let may_follow = remaining_redirects > 0;
        let answer = {
            let _place = place_for(&target, wait).await?;
            match build(on.first).send().await {
                Ok(response) => {
                    read_answer(
                        response,
                        options.max_bytes,
                        options.truncate,
                        may_follow,
                        &target,
                    )
                    .await
                }
                // No connection within FIRST_CONNECT: nothing was sent, so
                // asking again on a new connection repeats nothing.
                Err(error) if error.is_connect() && error.is_timeout() && on.fallback.is_some() => {
                    log::info(
                        LOGGER,
                        &format!(
                            "{} did not connect within {} ms; opening another connection",
                            redact(&target),
                            FIRST_CONNECT.as_millis()
                        ),
                    );
                    match build(on.fallback.expect("checked above")).send().await {
                        Ok(response) => {
                            read_answer(
                                response,
                                options.max_bytes,
                                options.truncate,
                                may_follow,
                                &target,
                            )
                            .await
                        }
                        Err(error) => Err(unreachable(&target, error)),
                    }
                }
                Err(error) => Err(unreachable(&target, error)),
            }
        };
        let (status, headers, raw) = answer?;

        if matches!(status, 301 | 302 | 303 | 307 | 308)
            && remaining_redirects > 0
            && let Some(location) = headers.get("location").filter(|l| !l.is_empty())
        {
            remaining_redirects -= 1;
            let next = check_scheme(&join(&target, location)?)?.to_string();
            let refuse = |why: &str| {
                log::warning(
                    LOGGER,
                    &format!(
                        "{} redirected {} to {}: {why}; not followed",
                        options.access.describe(),
                        redact(&target),
                        redact(&next)
                    ),
                );
                MediaError::upstream(format!(
                    "{} redirected to {}, which is refused: {why}",
                    redact(&target),
                    redact(&next)
                ))
                .with_details(json!({"status": status}))
            };
            // Schemes as the URL parser canonicalises them: `HTTPS://` is
            // https however it is spelled. A URL that does not parse is
            // never followed.
            let (Ok(from), Ok(to)) = (url::Url::parse(&target), url::Url::parse(&next)) else {
                return Err(refuse("the redirect's scheme cannot be determined"));
            };
            if from.scheme() == "https" && to.scheme() != "https" {
                return Err(refuse("https is never followed to plain http"));
            }
            if status == 303 || (status == 302 && method == "POST") {
                method = "GET";
                body = None;
            }
            if origin_of(&next)? != origin_of(&target)? {
                if body.is_some() || !matches!(method, "GET" | "HEAD") {
                    return Err(refuse(
                        "a request with a body is not sent to another origin",
                    ));
                }
                headers_out.retain(|(name, _)| {
                    CROSS_ORIGIN_HEADERS.contains(&name.to_ascii_lowercase().as_str())
                });
            }
            if let Err(error) = admit_target(&next, &options.access) {
                return Err(refuse(&error.message));
            }
            target = next;
            continue;
        }
        if raw.len() > options.max_bytes {
            return Err(MediaError::upstream(format!(
                "{} returned more than {} bytes",
                redact(&target),
                options.max_bytes
            ))
            .with_details(json!({"limit": options.max_bytes})));
        }
        let body = decode(raw, &headers, options.max_bytes, &target)?;
        return Ok(HttpResponse {
            status,
            headers,
            body,
            url: target,
        });
    }
}

/// Performs one request and returns at most `max_bytes` of its body.
///
/// A body longer than that is an error, unless `truncate` says a span was
/// asked for. A compressed body is decoded here, and its decoded size is
/// held to the same ceiling. Redirects are decided as `attempt` says.
///
/// A request that is not hedged is bounded as the reference bounded it: a
/// connect deadline and a deadline on each read, so a large answer that keeps
/// coming is read to its end. A hedged one (`Request::hedge`, an addon's
/// JSON) has one deadline for everything it does -- its first connection,
/// the one that replaces it, the hedge, every redirect -- and is settled by
/// the first attempt whose whole answer `json_answer` takes.
pub fn request(url: &str, options: &Request) -> Result<HttpResponse, MediaError> {
    let cancel = crate::cancel::Cancel::current();
    if cancel.stopped() {
        return Err(MediaError::shutting_down());
    }
    let target = check_scheme(url)?.to_string();
    admit_target(&target, &options.access)?;
    let (again, _) = client(options.timeout_seconds, &options.access, false, true)?;
    // A hedge is a connection of its own, never one from the pool: the
    // pooled one is what may be stalled.
    let hedged = options.hedge && options.method == "GET" && options.body.is_none();
    let fresh = if hedged {
        Some(client(options.timeout_seconds, &options.access, false, false)?.0)
    } else {
        None
    };
    let (client, built_in) = client(options.timeout_seconds, &options.access, true, true)?;
    // The first request on a new client, timed: what a cold worker's first
    // call to a provider costs, in parts (the resolver logs its own).
    let first = built_in.map(|build| (build, std::time::Instant::now()));
    let primary = attempt(
        &target,
        options,
        Attempt {
            first: &client,
            fallback: Some(&again),
        },
    );

    let answered = match &fresh {
        None => block_on(cancel.race(primary)),
        Some(fresh) => {
            let left = Duration::from_secs_f64(options.timeout_seconds.max(0.001));
            let duplicate = attempt(
                &target,
                options,
                Attempt {
                    first: fresh,
                    fallback: None,
                },
            );
            block_on(cancel.race(async {
                tokio::time::timeout(left, hedge(&target, primary, duplicate))
                    .await
                    .unwrap_or_else(|_| Err(out_of_time(&target, left)))
            }))
        }
    }
    .ok_or_else(MediaError::shutting_down)??;

    if let Some((build, at)) = first {
        log::info(
            LOGGER,
            &format!(
                "first request on a new client for {} to {}: client built in {} ms, answered in {} ms",
                options.access.describe(),
                redact(&answered.url),
                build.as_millis(),
                at.elapsed().as_millis()
            ),
        );
    }
    Ok(answered)
}

/// The race of a hedged request: `primary` alone until it has ended or
/// `HEDGE_AFTER` has passed, then `duplicate` beside it. An original that
/// ended in time is the answer, whatever it was: a refused connection, a
/// certificate the provider does not have or an error status is final, as
/// it is to stremio-web, which never asks twice (asked again, a provider
/// with a bad certificate held a title's sources for 2-3 s). Once raced, the
/// first attempt whose whole answer `json_answer` takes settles it, and the
/// other is dropped with its connection. When neither does, the original's
/// answer is the one returned, as it would have been without a hedge.
async fn hedge(
    target: &str,
    primary: impl Future<Output = Result<HttpResponse, MediaError>>,
    duplicate: impl Future<Output = Result<HttpResponse, MediaError>>,
) -> Result<HttpResponse, MediaError> {
    let settles = |answer: &Result<HttpResponse, MediaError>| {
        answer
            .as_ref()
            .is_ok_and(|response| json_answer(target, response).is_ok())
    };
    tokio::pin!(primary);
    tokio::select! {
        answered = &mut primary => return answered,
        () = tokio::time::sleep(HEDGE_AFTER) => {}
    }
    log::info(
        LOGGER,
        &format!(
            "{} had not answered within {} ms; asked again on a new connection",
            redact(target),
            HEDGE_AFTER.as_millis()
        ),
    );
    tokio::pin!(duplicate);
    let (mut first_answer, mut second_answer) = (None, None);
    loop {
        tokio::select! {
            answered = &mut primary, if first_answer.is_none() => {
                if settles(&answered) {
                    return answered;
                }
                first_answer = Some(answered);
            }
            answered = &mut duplicate, if second_answer.is_none() => {
                if settles(&answered) {
                    return answered;
                }
                second_answer = Some(answered);
            }
        }
        if second_answer.is_some()
            && let Some(first) = first_answer.take()
        {
            return first;
        }
    }
}

/// A `gzip` or `deflate` body decoded, to at most `limit` bytes. A body that
/// does not decode is used as it came, as the reference used it.
fn decode(
    raw: Vec<u8>,
    headers: &HashMap<String, String>,
    limit: usize,
    target: &str,
) -> Result<Vec<u8>, MediaError> {
    let encoding = headers
        .get("content-encoding")
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_default();
    let mut decoded = Vec::new();
    let read = {
        let reader: Box<dyn Read + '_> = match encoding.as_str() {
            "gzip" => Box::new(MultiGzDecoder::new(raw.as_slice())),
            "deflate" => Box::new(ZlibDecoder::new(raw.as_slice())),
            _ => return Ok(raw),
        };
        reader.take(limit as u64 + 1).read_to_end(&mut decoded)
    };
    match read {
        Ok(_) if decoded.len() > limit => Err(MediaError::upstream(format!(
            "{} returned more than {limit} bytes",
            redact(target)
        ))
        .with_details(json!({"limit": limit}))),
        Ok(_) => Ok(decoded),
        Err(_) => {
            log::warning(
                LOGGER,
                &format!("Could not decode a {encoding} response body; using it verbatim"),
            );
            Ok(raw)
        }
    }
}

fn failed_status(url: &str, response: &HttpResponse) -> MediaError {
    MediaError::upstream(format!("{} returned HTTP {}", redact(url), response.status))
        .with_details(json!({"status": response.status}))
}

pub fn get_json(url: &str, timeout_seconds: f64, access: &Access) -> Result<Value, MediaError> {
    let response = request(
        url,
        &Request {
            timeout_seconds,
            access: access.clone(),
            hedge: false,
            ..Request::default()
        },
    )?;
    json_answer(url, &response)
}

/// An addon's JSON -- manifest, catalogue, record, source or subtitle list:
/// small, repeatable GETs, the only requests that are hedged (`Request::hedge`).
/// The streaming server's hash, settings and statistics are read with
/// `get_json` and never sent twice.
pub fn get_addon_json(
    url: &str,
    timeout_seconds: f64,
    access: &Access,
) -> Result<Value, MediaError> {
    let response = request(
        url,
        &Request {
            timeout_seconds,
            access: access.clone(),
            hedge: true,
            ..Request::default()
        },
    )?;
    json_answer(url, &response)
}

/// The JSON contract's success: a 2xx answer whose body is JSON. A redirect
/// that ended the request -- not followed (no `Location`, too many) -- is not
/// one, nor is any other status, whatever its body parses as. The one rule a
/// hedged request is settled by and every JSON answer is returned by.
fn json_answer(url: &str, response: &HttpResponse) -> Result<Value, MediaError> {
    if !(200..300).contains(&response.status) {
        return Err(failed_status(url, response));
    }
    response.json()
}

pub fn post_json(
    url: &str,
    payload: &Value,
    timeout_seconds: f64,
    access: &Access,
) -> Result<Value, MediaError> {
    let response = request(
        url,
        &Request {
            method: "POST",
            body: Some(py::json_dumps_ascii(payload)),
            headers: vec![("Content-Type".into(), "application/json".into())],
            timeout_seconds,
            access: access.clone(),
            ..Request::default()
        },
    )?;
    json_answer(url, &response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_in_a_message_is_its_scheme_and_host() {
        assert_eq!(
            redact("https://torrentio.strem.fun/realdebrid=SECRET/manifest.json?x=1"),
            "https://torrentio.strem.fun"
        );
        assert_eq!(redact("not a url"), "the source");
    }

    #[test]
    fn only_http_urls_with_a_host_pass() {
        assert!(check_scheme("https://h/x").is_ok());
        assert_eq!(check_scheme("").unwrap_err().status, 400);
        assert_eq!(check_scheme("ftp://h/x").unwrap_err().status, 400);
        assert_eq!(check_scheme("http:///x").unwrap_err().status, 400);
        assert_eq!(check_scheme("http://h/\r\n").unwrap_err().status, 400);
    }

    #[test]
    fn a_decoded_body_is_held_to_the_ceiling() {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&vec![b'a'; 10_000]).unwrap();
        let gz = encoder.finish().unwrap();
        let headers: HashMap<String, String> =
            [("content-encoding".to_string(), "gzip".to_string())].into();
        assert_eq!(
            decode(gz.clone(), &headers, 10_000, "http://h")
                .unwrap()
                .len(),
            10_000
        );
        let error = decode(gz, &headers, 9_999, "http://h").unwrap_err();
        assert_eq!(error.code, "UPSTREAM_FAILED");
        // Not gzip at all: used as it came.
        assert_eq!(
            decode(b"plain".to_vec(), &headers, 100, "http://h").unwrap(),
            b"plain"
        );
    }
}
