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

/// One request's options; [`Request::default`] is a GET for JSON.
#[derive(Debug, Clone)]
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
                    use std::net::ToSocketAddrs;
                    let result = (name.as_str(), 0)
                        .to_socket_addrs()
                        .map(|addresses| addresses.collect::<Vec<_>>());
                    let _ = sent.send(result);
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

/// One client per timeout and address policy: connect and read deadlines
/// are the client's, as a socket timeout was the reference's. No pool is
/// kept, as urllib kept none, and no proxy is ever used.
/// The client, and how long it took to build when this call built it.
fn client(
    timeout_seconds: f64,
    access: &Access,
) -> Result<(reqwest::Client, Option<Duration>), MediaError> {
    type Clients = HashMap<String, (crate::cancel::Cancel, reqwest::Client)>;
    static CLIENTS: OnceLock<Mutex<Clients>> = OnceLock::new();
    let timeout = Duration::from_secs_f64(timeout_seconds.max(0.001));
    let policy = access.address_policy();
    let cancel = crate::cancel::Cancel::current().root();
    let key = format!(
        "{}|{}|{:?}",
        cancel.root_id(),
        timeout.as_micros(),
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
        .connect_timeout(timeout)
        .read_timeout(timeout)
        .pool_max_idle_per_host(0)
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

/// Performs one request and returns at most `max_bytes` of its body.
///
/// A body longer than that is an error, unless `truncate` says a span was
/// asked for. A compressed body is decoded here, and its decoded size is
/// held to the same ceiling. Every redirect is decided before the next
/// request is sent: https never becomes http; a body, a non-idempotent
/// method or a caller header never goes to another origin; the account and
/// streaming-server roles never leave their origin; the public role never
/// reaches an address its policy refuses.
pub fn request(url: &str, options: &Request) -> Result<HttpResponse, MediaError> {
    let cancel = crate::cancel::Cancel::current();
    if cancel.stopped() {
        return Err(MediaError::shutting_down());
    }
    let mut target = check_scheme(url)?.to_string();
    admit_target(&target, &options.access)?;
    let mut remaining_redirects = if options.allow_redirects {
        MAX_REDIRECTS
    } else {
        0
    };
    let mut method = options.method;
    let mut body = options.body.clone();
    let mut headers_out = options.headers.clone();
    let (client, built_in) = client(options.timeout_seconds, &options.access)?;
    // The first request on a new client, timed: what a cold worker's first
    // call to a provider costs, in parts (the resolver logs its own).
    let first = built_in.map(|build| (build, std::time::Instant::now()));

    loop {
        let mut outgoing = client.request(
            reqwest::Method::from_bytes(method.as_bytes()).map_err(|_| MediaError::internal())?,
            target.as_str(),
        );
        // urllib's `add_header` replaces: a caller's `Accept-Encoding:
        // identity` (a range read of a film) is sent instead of the default,
        // not beside it.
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
        let limit = options.max_bytes;
        let truncate = options.truncate;
        let current = target.clone();
        let may_follow = remaining_redirects > 0;
        let answered = block_on(cancel.race(async move {
            let mut response = outgoing
                .send()
                .await
                .map_err(|error| unreachable(&current, error))?;
            let status = response.status().as_u16();
            let mut headers = HashMap::new();
            for (name, value) in response.headers() {
                headers.insert(
                    name.as_str().to_ascii_lowercase(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                );
            }
            // A redirect's body is skipped only when the redirect is to be
            // followed; otherwise it is the answer, read as any other.
            if matches!(status, 301 | 302 | 303 | 307 | 308)
                && may_follow
                && headers.get("location").is_some_and(|l| !l.is_empty())
            {
                return Ok((status, headers, Vec::new()));
            }
            // One byte past the ceiling is read, so an oversized body is
            // detected rather than cut into malformed JSON.
            let mut raw = Vec::new();
            while raw.len() <= limit {
                match response.chunk().await {
                    Ok(Some(chunk)) => raw.extend_from_slice(&chunk),
                    Ok(None) => break,
                    Err(error) => return Err(unreachable(&current, error)),
                }
            }
            if raw.len() > limit && truncate {
                raw.truncate(limit);
            }
            Ok::<_, MediaError>((status, headers, raw))
        }))
        .ok_or_else(MediaError::shutting_down)??;
        let (status, headers, raw) = answered;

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
        if let Some((build, at)) = first {
            log::info(
                LOGGER,
                &format!(
                    "first request on a new client for {} to {}: client built in {} ms, answered in {} ms",
                    options.access.describe(),
                    redact(&target),
                    build.as_millis(),
                    at.elapsed().as_millis()
                ),
            );
        }
        return Ok(HttpResponse {
            status,
            headers,
            body,
            url: target,
        });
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
            ..Request::default()
        },
    )?;
    if response.status >= 400 {
        return Err(failed_status(url, &response));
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
    if response.status >= 400 {
        return Err(failed_status(url, &response));
    }
    response.json()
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
