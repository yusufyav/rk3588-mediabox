//! Serve a remote source to a local player over plain HTTP
//! (`media/proxy/relay.py`).
//!
//! The appliance's own ffmpeg carries no TLS; the worker does, so it hands
//! the bytes over the loopback. Ranges pass both ways so a player can seek.
//!
//! What the reference left to urllib is done here, where it can be checked:
//!
//! * every address a connection is opened to is checked against the source
//!   policy — the address actually connected to, not the one a validation
//!   resolved earlier — unless the URL's origin is the configured streaming
//!   server, the one loopback origin a source may have;
//! * redirects are followed here, at most ten, each target validated as a
//!   source before it is opened;
//! * certificates are verified against the platform's store, always;
//! * no proxy is used, whatever the environment says;
//! * an encoded body (`Content-Encoding` other than identity) is refused:
//!   the reply carries the source's bytes and its lengths, or nothing.

use crate::body::Chunks;
use crate::cancel::Cancel;
use crate::error::MediaError;
use crate::http::{block_on, redact, runtime};
use crate::log;
use crate::py;
use crate::security::{
    SourcePolicy, check_destination, local_grant, local_reach, open_local_file,
    validate_source_url_with,
};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

const LOGGER: &str = "media.proxy.relay";

/// Read size of a local file.
pub const CHUNK_BYTES: usize = 256 * 1024;
/// Headers worth carrying back to the player.
pub const PASSED_BACK: [&str; 4] = [
    "content-type",
    "content-length",
    "content-range",
    "accept-ranges",
];
pub const TRANSIENT_STATUS: [u16; 7] = [408, 425, 429, 500, 502, 503, 504];
/// How often one reply is picked up again after its connection ended early.
pub const MAX_RESUMES: usize = 5;
/// urllib's `HTTPRedirectHandler.max_redirections`.
pub const MAX_REDIRECTS: usize = 10;
/// Redirect targets remembered, by the address the session was given.
pub const ARRIVED_KEPT: usize = 64;
pub const USER_AGENT: &str = "MediaBox/1.0";

/// The waits of an open (see the reference for the measurements behind
/// each), per relay so a test can shorten them.
#[derive(Debug, Clone, PartialEq)]
pub struct RelayTimings {
    pub retry_delays: Vec<f64>,
    /// How long one try waits for the upstream to answer.
    pub open_timeout: f64,
    /// How long one address is given to accept the connection.
    pub connect_timeout: f64,
    /// All the tries of one open together.
    pub open_budget: f64,
    /// An open slower than this is logged, with the host only.
    pub slow_open: f64,
}

impl Default for RelayTimings {
    fn default() -> Self {
        Self {
            retry_delays: vec![0.5, 1.5],
            open_timeout: 7.0,
            connect_timeout: 3.0,
            open_budget: 20.0,
            slow_open: 2.0,
        }
    }
}

/// Resolves `host`; the open's deadline, when there is one, and whether the
/// caller still waits for the answer bound a resolver that would ask twice.
pub type Resolve = Arc<
    dyn Fn(&str, u16, Option<Instant>, &dyn Fn() -> bool) -> io::Result<Vec<SocketAddr>>
        + Send
        + Sync,
>;

/// `getaddrinfo(host, port, SOCK_STREAM)` (`crate::dns`).
pub fn system_resolve(
    host: &str,
    port: u16,
    deadline: Option<Instant>,
    still_wanted: &dyn Fn() -> bool,
) -> io::Result<Vec<SocketAddr>> {
    crate::dns::lookup_until(host, port, deadline, still_wanted)
}

fn tls_config() -> Result<Arc<rustls::ClientConfig>, MediaError> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            use rustls_platform_verifier::BuilderVerifierExt;
            let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            let mut config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|error| error.to_string())?
                .with_platform_verifier()
                .map_err(|error| error.to_string())?
                .with_no_client_auth();
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            Ok(Arc::new(config))
        })
        .clone()
        .map_err(|error| {
            log::error(
                LOGGER,
                &format!("The relay's TLS could not be set up: {error}"),
            );
            MediaError::internal()
        })
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// Why one try failed.
enum Failure {
    /// The upstream answered with a status that is not 2xx.
    Status(u16),
    /// A connection or protocol failure: worth another try.
    Transport(String),
    /// Refused before anything was sent: not worth another try.
    Refused(MediaError),
}

/// One opened upstream reply.
pub struct Opened {
    pub status: u16,
    /// Lower-cased names, in the order the reply grouped them.
    pub headers: Vec<(String, String)>,
    body: Incoming,
    // The driver owns the actual upstream socket; abort on every drop path.
    _driver: Driver,
    pub final_url: String,
}

struct Driver(Option<tokio::task::JoinHandle<()>>);

impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
            // Synchronous stream owners close the upstream before returning.
            // During redirect handling we're already inside the runtime;
            // the tracked task is instead awaited at worker shutdown.
            if tokio::runtime::Handle::try_current().is_err() {
                let _ = block_on(task);
            }
        }
    }
}

impl Opened {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// The relay: its policy, its waits, and the two things it remembers between
/// requests — what each host resolved to, and where each source led.
pub struct Relay {
    pub policy: SourcePolicy,
    pub timings: RelayTimings,
    pub resolve: Resolve,
    resolved: Mutex<HashMap<(String, u16), Vec<SocketAddr>>>,
    arrived: Mutex<Vec<(String, String)>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `bytes=START-END`, either end allowed to be absent.
fn parse_range(header: &str) -> Option<(Option<u64>, Option<u64>)> {
    let spec = header.strip_prefix("bytes=")?;
    let (first, last) = spec.split_once('-')?;
    let number = |text: &str| -> Option<Option<u64>> {
        if text.is_empty() {
            Some(None)
        } else if text.bytes().all(|b| b.is_ascii_digit()) {
            text.parse().ok().map(Some)
        } else {
            None
        }
    };
    Some((number(first)?, number(last)?))
}

/// Where a `bytes=START-END` range starts, and its END part ("" if open).
fn start_of(range_header: Option<&str>) -> (u64, String) {
    match range_header.map(py::strip).and_then(parse_range) {
        Some((Some(first), last)) => (first, last.map(|l| l.to_string()).unwrap_or_default()),
        _ => (0, String::new()),
    }
}

/// (start, length) from a 206's `Content-Range: bytes START-END/TOTAL`.
fn range_length(content_range: Option<&str>) -> Option<(u64, u64)> {
    let text = py::strip(content_range?);
    let spec = text.strip_prefix("bytes ")?;
    let (span, total) = spec.split_once('/')?;
    let (start, end) = span.split_once('-')?;
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    if !digits(start) || !digits(end) || !(total == "*" || digits(total)) {
        return None;
    }
    let (start, end): (u64, u64) = (start.parse().ok()?, end.parse().ok()?);
    if end < start {
        return None;
    }
    if total != "*" && end >= total.parse::<u64>().ok()? {
        return None;
    }
    Some((start, end - start + 1))
}

/// `str.title()` for a header name.
fn title(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut upper = true;
    for character in name.chars() {
        if character.is_alphabetic() {
            if upper {
                out.extend(character.to_uppercase());
            } else {
                out.extend(character.to_lowercase());
            }
            upper = false;
        } else {
            out.push(character);
            upper = true;
        }
    }
    out
}

/// The types a local file is served as (`mimetypes.guess_type`, for the
/// containers and subtitles an appliance plays).
fn guess_type(path: &str) -> &'static str {
    let extension = path
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "mkv" | "mk3d" => "video/x-matroska",
        "mka" => "audio/x-matroska",
        "webm" => "video/webm",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "ts" | "m2ts" | "mts" => "video/mp2t",
        "mpg" | "mpeg" => "video/mpeg",
        "ogv" => "video/ogg",
        "flv" => "video/x-flv",
        "wmv" => "video/x-ms-wmv",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "srt" => "application/x-subrip",
        "vtt" => "text/vtt",
        _ => "application/octet-stream",
    }
}

/// A local file's bytes, `length` of them from `start`.
struct FileChunks {
    file: std::fs::File,
    remaining: u64,
}

impl Chunks for FileChunks {
    fn next_chunk(&mut self) -> Option<Vec<u8>> {
        use std::io::Read;
        if self.remaining == 0 {
            return None;
        }
        let wanted = (CHUNK_BYTES as u64).min(self.remaining) as usize;
        let mut block = vec![0; wanted];
        match self.file.read(&mut block) {
            Ok(0) | Err(_) => None,
            Ok(read) => {
                block.truncate(read);
                self.remaining -= read as u64;
                Some(block)
            }
        }
    }
}

pub type Relayed = (u16, Vec<(String, String)>, Box<dyn Chunks>);

/// Serve a `file://` source the way an HTTP one is served, ranges included.
/// The file is opened once, beneath its allowed root ([`open_local_file`]);
/// what is read is that descriptor, never the path again.
fn relay_file(
    url: &str,
    range_header: Option<&str>,
    policy: &SourcePolicy,
) -> Result<Relayed, MediaError> {
    use std::io::{Seek, SeekFrom};
    let (mut file, local) = open_local_file(url, policy)?;
    let path = local.path().to_string_lossy().into_owned();
    let unreachable =
        || MediaError::new("SOURCE_UNREACHABLE", "the local file is unreachable", 502);
    let size = file.metadata().map_err(|_| unreachable())?.len();
    let (mut start, mut end) = (0u64, size.wrapping_sub(1));
    let mut partial = false;
    if let Some(header) = range_header.filter(|h| !h.is_empty()) {
        let Some((first, last)) = parse_range(py::strip(header)) else {
            return Err(MediaError::new(
                "SOURCE_REFUSED",
                "the range is not one this source takes",
                416,
            ));
        };
        match (first, last) {
            (Some(first), last) => {
                start = first;
                if let Some(last) = last {
                    end = last.min(size.wrapping_sub(1));
                }
            }
            // A suffix range: the last N bytes.
            (None, Some(last)) => start = size.saturating_sub(last),
            (None, None) => {}
        }
        if size == 0 || start >= size || start > end {
            return Err(MediaError::new(
                "SOURCE_REFUSED",
                "the source refused the request (416)",
                416,
            ));
        }
        partial = true;
    }
    let length = if size == 0 { 0 } else { end - start + 1 };
    let mut headers = vec![
        ("Content-Type".to_string(), guess_type(&path).to_string()),
        ("Content-Length".into(), length.to_string()),
        ("Accept-Ranges".into(), "bytes".into()),
        ("Cache-Control".into(), "no-store".into()),
        ("Connection".into(), "close".into()),
    ];
    if partial {
        headers.push((
            "Content-Range".into(),
            format!("bytes {start}-{end}/{size}"),
        ));
    }
    file.seek(SeekFrom::Start(start))
        .map_err(|_| unreachable())?;
    Ok((
        if partial { 206 } else { 200 },
        headers,
        Box::new(FileChunks {
            file,
            remaining: length,
        }),
    ))
}

impl Relay {
    pub fn new(policy: SourcePolicy) -> Self {
        Self {
            policy,
            timings: RelayTimings::default(),
            resolve: Arc::new(system_resolve),
            resolved: Mutex::default(),
            arrived: Mutex::default(),
        }
    }

    /// What `host` last resolved to, as the relay keeps it.
    pub fn resolved(&self, host: &str, port: u16) -> Option<Vec<SocketAddr>> {
        lock(&self.resolved).get(&(host.to_string(), port)).cloned()
    }

    pub fn remember_resolved(&self, host: &str, port: u16, addresses: Option<Vec<SocketAddr>>) {
        let key = (host.to_string(), port);
        match addresses {
            Some(addresses) => lock(&self.resolved).insert(key, addresses),
            None => lock(&self.resolved).remove(&key),
        };
    }

    /// Where `url` last led, if it led anywhere else.
    pub fn arrived(&self, url: &str) -> Option<String> {
        lock(&self.arrived)
            .iter()
            .find(|(from, _)| from == url)
            .map(|(_, to)| to.clone())
    }

    fn forget_arrived(&self, url: &str) {
        lock(&self.arrived).retain(|(from, _)| from != url);
    }

    fn remember_arrived(&self, url: &str, final_url: &str) {
        let mut arrived = lock(&self.arrived);
        arrived.retain(|(from, _)| from != url);
        if arrived.len() >= ARRIVED_KEPT {
            arrived.remove(0);
        }
        arrived.push((url.to_string(), final_url.to_string()));
    }

    /// The first address in `addresses` that the policy allows and that
    /// takes a connection within `timeout`.
    async fn connect_any(
        &self,
        addresses: &[SocketAddr],
        timeout: Duration,
        allowed_local: bool,
        tried: &mut Vec<String>,
    ) -> Option<TcpStream> {
        for address in addresses {
            if !allowed_local
                && let Err(error) = check_destination(&address.ip(), false, &self.policy)
            {
                tried.push(format!("{}: {}", address.ip(), error.message));
                continue;
            }
            match tokio::time::timeout(timeout, TcpStream::connect(address)).await {
                Ok(Ok(stream)) => return Some(stream),
                Ok(Err(error)) => tried.push(format!("{}: {}", address.ip(), strerror(&error))),
                Err(_) => tried.push(format!("{}: timed out", address.ip())),
            }
        }
        None
    }

    /// A connection to the first address of `host` that takes one within
    /// `timeout`, saying what each one did when none does. The addresses
    /// the host last resolved to are tried first; the name is resolved again
    /// only when none of them takes the connection. With `allowed_local`
    /// false, an address the policy refuses is never connected to. A
    /// `deadline` bounds a second ask of the name.
    pub async fn connect(
        &self,
        host: &str,
        port: u16,
        timeout: Duration,
        allowed_local: bool,
        deadline: Option<Instant>,
    ) -> io::Result<TcpStream> {
        let mut tried = Vec::new();
        if let Some(known) = self.resolved(host, port)
            && let Some(stream) = self
                .connect_any(&known, timeout, allowed_local, &mut tried)
                .await
        {
            return Ok(stream);
        }
        let fresh = {
            let name = host.to_string();
            // The resolver blocks; it runs where blocking is allowed.
            let resolver = Arc::clone(&self.resolve);
            let began = Instant::now();
            let (sent, received) = tokio::sync::oneshot::channel();
            let cancel = Cancel::current();
            cancel.spawn(
                std::thread::Builder::new().name("media-relay-dns".into()),
                move || {
                    // The open's budget drops the receiver when it is spent.
                    let found = resolver(&name, port, deadline, &|| !sent.is_closed());
                    let _ = sent.send(found);
                },
            )?;
            let found = received
                .await
                .map_err(|error| io::Error::other(error.to_string()))?;
            match found {
                Ok(found) => {
                    let took = began.elapsed().as_secs_f64();
                    if took > self.timings.slow_open {
                        log::warning(LOGGER, &format!("relay resolved {host} in {took:.1} s"));
                    }
                    self.remember_resolved(host, port, Some(found.clone()));
                    found
                }
                Err(error) => {
                    // The kind stays: a name with no address is not retried.
                    return Err(io::Error::new(
                        error.kind(),
                        format!(
                            "{host} did not resolve in {:.1} s: {error}",
                            began.elapsed().as_secs_f64()
                        ),
                    ));
                }
            }
        };
        if let Some(stream) = self
            .connect_any(&fresh, timeout, allowed_local, &mut tried)
            .await
        {
            return Ok(stream);
        }
        Err(io::Error::other(format!(
            "no address of the host took the connection ({})",
            tried.join("; ")
        )))
    }

    /// Blocking form of [`Self::connect`], for callers outside the runtime.
    pub fn connect_blocking(
        &self,
        host: &str,
        port: u16,
        timeout: Duration,
        allowed_local: bool,
    ) -> io::Result<TcpStream> {
        block_on(self.connect(host, port, timeout, allowed_local, None))
    }

    /// Keep blocking libc/NSS validation outside the I/O future. The
    /// cancellation root tracks the resolver until it really returns.
    /// The lookup it makes is bounded like the connection's: by the open's
    /// `deadline` and by the open still waiting for it.
    async fn validate_hop(
        &self,
        root: &str,
        target: &str,
        deadline: Instant,
    ) -> Result<(), MediaError> {
        let policy = self.hop_policy(root, target);
        let target = target.to_string();
        let (sent, received) = tokio::sync::oneshot::channel();
        Cancel::current()
            .spawn(
                std::thread::Builder::new().name("media-relay-validate".into()),
                move || {
                    let wanted = || !sent.is_closed();
                    let resolve = |host: &str| {
                        crate::dns::lookup_until(host, 0, Some(deadline), &wanted)
                            .map(|found| found.into_iter().map(|address| address.ip()).collect())
                    };
                    let checked = validate_source_url_with(&target, &policy, &resolve).map(|_| ());
                    let _ = sent.send(checked);
                },
            )
            .map_err(|_| MediaError::shutting_down())?;
        received.await.map_err(|_| MediaError::internal())?
    }

    /// One request to `url`, redirects followed and each validated, the
    /// reply's head within `open_timeout`.
    async fn try_once(
        &self,
        root: &str,
        url: &str,
        range_header: Option<&str>,
        open_timeout: Duration,
        deadline: Instant,
    ) -> Result<Opened, Failure> {
        // A local origin is reached only by a chain that started there, on
        // the paths its grant covers: never from a public source.
        if url != root
            && let Err(error) = self.validate_hop(root, url, deadline).await
        {
            log::warning(
                LOGGER,
                &format!(
                    "relay from {} named {}, which the source policy refuses: {}",
                    redact(root),
                    redact(url),
                    error.message
                ),
            );
            return Err(Failure::Refused(MediaError::new(
                "SOURCE_UNREACHABLE",
                format!("{} is unreachable", redact(url)),
                502,
            )));
        }
        let mut target = url.to_string();
        for hop in 0..=MAX_REDIRECTS {
            let parsed =
                url::Url::parse(&target).map_err(|error| Failure::Transport(error.to_string()))?;
            let tls = match parsed.scheme() {
                "http" => false,
                "https" => true,
                _ => {
                    return Err(Failure::Refused(MediaError::new(
                        "SOURCE_UNREACHABLE",
                        format!("{} is unreachable", redact(url)),
                        502,
                    )));
                }
            };
            let host = match parsed.host() {
                Some(url::Host::Domain(name)) => name.to_string(),
                Some(url::Host::Ipv4(v4)) => v4.to_string(),
                Some(url::Host::Ipv6(v6)) => v6.to_string(),
                None => return Err(Failure::Transport("the URL names no host".into())),
            };
            let port = parsed
                .port_or_known_default()
                .unwrap_or(if tls { 443 } else { 80 });
            let allowed_local = local_reach(root, &target, &self.policy);

            let tcp = self
                .connect(
                    &host,
                    port,
                    Duration::from_secs_f64(self.timings.connect_timeout),
                    allowed_local,
                    Some(deadline),
                )
                .await
                .map_err(|error| {
                    if error.kind() == io::ErrorKind::NotFound {
                        // The name has no address: asking again changes nothing.
                        Failure::Refused(MediaError::new(
                            "SOURCE_UNREACHABLE",
                            format!("{host} has no address"),
                            502,
                        ))
                    } else {
                        Failure::Transport(error.to_string())
                    }
                })?;
            let _ = tcp.set_nodelay(true);
            let head = async {
                let stream: Box<dyn Stream> = if tls {
                    let config = tls_config()
                        .map_err(|_| Failure::Transport("TLS is unavailable".into()))?;
                    let name = match parsed.host() {
                        Some(url::Host::Domain(name)) => {
                            rustls::pki_types::ServerName::try_from(name.to_string())
                                .map_err(|error| Failure::Transport(error.to_string()))?
                        }
                        Some(url::Host::Ipv4(v4)) => {
                            rustls::pki_types::ServerName::IpAddress(IpAddr::V4(v4).into())
                        }
                        Some(url::Host::Ipv6(v6)) => {
                            rustls::pki_types::ServerName::IpAddress(IpAddr::V6(v6).into())
                        }
                        None => return Err(Failure::Transport("the URL names no host".into())),
                    };
                    let connector = tokio_rustls::TlsConnector::from(config);
                    Box::new(
                        connector
                            .connect(name, tcp)
                            .await
                            .map_err(|error| Failure::Transport(format!("TLS: {error}")))?,
                    )
                } else {
                    Box::new(tcp)
                };
                let (mut sender, connection) =
                    hyper::client::conn::http1::handshake(TokioIo::new(stream))
                        .await
                        .map_err(|error| Failure::Transport(error.to_string()))?;
                let cancel = Cancel::current();
                let task = cancel
                    .track()
                    .map_err(|_| Failure::Refused(MediaError::shutting_down()))?;
                let driver = Driver(Some(runtime().spawn(async move {
                    let _task = task;
                    let _ = cancel.race(connection).await;
                })));
                let path = match parsed.query() {
                    Some(query) => format!("{}?{query}", parsed.path()),
                    None => parsed.path().to_string(),
                };
                let host_header = match parsed.port() {
                    Some(port) => format!("{}:{port}", parsed.host_str().unwrap_or_default()),
                    None => parsed.host_str().unwrap_or_default().to_string(),
                };
                let mut request = hyper::Request::get(path)
                    .header("Host", host_header)
                    .header("User-Agent", USER_AGENT)
                    .header("Accept-Encoding", "identity")
                    .header("Connection", "close");
                if let Some(range) = range_header.filter(|r| !r.is_empty()) {
                    request = request.header("Range", range);
                }
                let request = request
                    .body(Empty::<Bytes>::new())
                    .map_err(|error| Failure::Transport(error.to_string()))?;
                let response = sender
                    .send_request(request)
                    .await
                    .map_err(|error| Failure::Transport(error.to_string()))?;
                Ok::<_, Failure>((response, driver))
            };
            let (response, driver) = tokio::time::timeout(open_timeout, head)
                .await
                .map_err(|_| Failure::Transport("timed out".into()))??;
            let status = response.status().as_u16();
            let headers: Vec<(String, String)> = response
                .headers()
                .iter()
                .map(|(name, value)| {
                    (
                        name.as_str().to_ascii_lowercase(),
                        String::from_utf8_lossy(value.as_bytes()).into_owned(),
                    )
                })
                .collect();
            let location = headers
                .iter()
                .find(|(name, _)| name == "location")
                .map(|(_, value)| value.clone());
            if matches!(status, 301 | 302 | 303 | 307 | 308)
                && let Some(location) = location
            {
                if hop == MAX_REDIRECTS {
                    return Err(Failure::Status(status));
                }
                let next = parsed
                    .join(&location)
                    .map_err(|error| Failure::Transport(error.to_string()))?
                    .to_string();
                if !matches!(
                    url::Url::parse(&next)
                        .map(|u| u.scheme().to_string())
                        .as_deref(),
                    Ok("http" | "https")
                ) {
                    return Err(Failure::Refused(MediaError::new(
                        "SOURCE_UNREACHABLE",
                        format!("{} is unreachable", redact(url)),
                        502,
                    )));
                }
                if tls && next.starts_with("http:") {
                    log::warning(
                        LOGGER,
                        &format!(
                            "relay from {} was redirected from https to plain http ({}); refused",
                            redact(&target),
                            redact(&next)
                        ),
                    );
                    return Err(Failure::Refused(MediaError::new(
                        "SOURCE_UNREACHABLE",
                        format!("{} is unreachable", redact(url)),
                        502,
                    )));
                }
                if let Err(error) = self.validate_hop(root, &next, deadline).await {
                    log::warning(
                        LOGGER,
                        &format!(
                            "relay from {} was redirected to {}, which the source policy refuses: {}",
                            redact(&target),
                            redact(&next),
                            error.message
                        ),
                    );
                    return Err(Failure::Refused(MediaError::new(
                        "SOURCE_UNREACHABLE",
                        format!("{} is unreachable", redact(url)),
                        502,
                    )));
                }
                target = next;
                continue;
            }
            if !(200..300).contains(&status) {
                return Err(Failure::Status(status));
            }
            return Ok(Opened {
                status,
                headers,
                body: response.into_body(),
                _driver: driver,
                final_url: target,
            });
        }
        Err(Failure::Transport("too many redirects".into()))
    }

    /// The upstream reply for `range_header`, tried again on a failure that
    /// is the host's rather than the request's, within the open budget.
    pub fn open(
        &self,
        root: &str,
        url: &str,
        range_header: Option<&str>,
    ) -> Result<Opened, MediaError> {
        let host = py::urlsplit(url)
            .ok()
            .and_then(|s| s.hostname())
            .unwrap_or_else(|| "?".into());
        let cancel = Cancel::current();
        let range_shown = py::show(range_header);
        let began_open = Instant::now();
        let budget = Duration::from_secs_f64(self.timings.open_budget.max(0.0));
        let deadline = began_open + budget;
        let delays = self.timings.retry_delays.clone();
        let unreachable = || {
            MediaError::new(
                "SOURCE_UNREACHABLE",
                format!("{} is unreachable", redact(url)),
                502,
            )
        };
        for attempt in 0..=delays.len() {
            let left = self.timings.open_budget - began_open.elapsed().as_secs_f64();
            // The budget bounds the whole open, name lookup included: no try
            // begins once it is spent, and the one under way ends with it.
            if left <= 0.0 {
                return Err(unreachable());
            }
            let last =
                attempt == delays.len() || left <= delays[attempt] + self.timings.connect_timeout;
            let began = Instant::now();
            let wait = Duration::from_secs_f64(self.timings.open_timeout.min(left.max(1.0)));
            let bounded = async {
                tokio::time::timeout(
                    deadline.saturating_duration_since(Instant::now()),
                    self.try_once(root, url, range_header, wait, deadline),
                )
                .await
                .unwrap_or_else(|_| Err(Failure::Transport("the open budget was spent".into())))
            };
            let attempted = block_on(cancel.race(bounded)).ok_or_else(MediaError::shutting_down)?;
            match attempted {
                Ok(opened) => {
                    let took = began.elapsed().as_secs_f64();
                    if took > self.timings.slow_open {
                        log::warning(
                            LOGGER,
                            &format!(
                                "relay from {host} range={range_shown} answered in {took:.1} s (try {})",
                                attempt + 1
                            ),
                        );
                    }
                    return Ok(opened);
                }
                Err(Failure::Status(code)) => {
                    if code == 404 || code == 416 {
                        return Err(MediaError::new(
                            "SOURCE_REFUSED",
                            format!("the source refused the request ({code})"),
                            code,
                        ));
                    }
                    // The URL carries an account token: only its host is logged.
                    log::warning(
                        LOGGER,
                        &format!(
                            "relay from {host} range={range_shown} answered {code} (try {})",
                            attempt + 1
                        ),
                    );
                    if last || !TRANSIENT_STATUS.contains(&code) {
                        return Err(MediaError::new(
                            "SOURCE_UNAVAILABLE",
                            format!("the source answered {code}"),
                            502,
                        ));
                    }
                }
                Err(Failure::Refused(error)) => return Err(error),
                Err(Failure::Transport(cause)) => {
                    log::warning(
                        LOGGER,
                        &format!(
                            "relay from {host} range={range_shown} failed: {cause} (try {})",
                            attempt + 1
                        ),
                    );
                    if last || began_open.elapsed().as_secs_f64() >= self.timings.open_budget {
                        return Err(unreachable());
                    }
                }
            }
            // A pause the budget cannot hold ends the open now rather than
            // after it.
            let pause = Duration::from_secs_f64(delays[attempt].max(0.0));
            if Instant::now() + pause >= deadline {
                return Err(unreachable());
            }
            cancel.sleep(pause);
            if cancel.stopped() {
                return Err(MediaError::shutting_down());
            }
        }
        Err(MediaError::internal())
    }

    /// As [`Self::open`], against where `url` last led; `url` itself again
    /// when that no longer answers (a debrid link expires).
    pub fn open_source(
        &self,
        root: &str,
        url: &str,
        range_header: Option<&str>,
    ) -> Result<Opened, MediaError> {
        if let Some(arrived) = self.arrived(url) {
            match self.open(root, &arrived, range_header) {
                Ok(opened) => return Ok(opened),
                Err(error) if error.status == 416 || error.code == "WORKER_STOPPING" => {
                    return Err(error);
                }
                Err(error) => {
                    log::warning(
                        LOGGER,
                        &format!(
                            "relay: {} no longer answers ({}); asking {} again",
                            py::urlsplit(&arrived)
                                .ok()
                                .and_then(|s| s.hostname())
                                .unwrap_or_default(),
                            error.code,
                            py::urlsplit(url)
                                .ok()
                                .and_then(|s| s.hostname())
                                .unwrap_or_default()
                        ),
                    );
                    self.forget_arrived(url);
                }
            }
        }
        let opened = self.open(root, url, range_header)?;
        if opened.final_url != url {
            self.remember_arrived(url, &opened.final_url);
        }
        Ok(opened)
    }

    /// Open `url` and return `(status, headers, chunks)` for a local reply.
    ///
    /// The chunks own the upstream connection and close it when dropped —
    /// which is what a seek does. A connection that ends before the body it
    /// promised is asked again from where it stopped, up to five times.
    pub fn relay(
        self: &Arc<Self>,
        url: &str,
        range_header: Option<&str>,
        timeout: f64,
    ) -> Result<Relayed, MediaError> {
        self.relay_within(url, url, range_header, timeout)
            .map(|(relayed, _)| relayed)
    }

    /// The policy a hop from `root` to `next` is held to: the whole policy
    /// while the chain stays on the local origin it started at, the public
    /// one as soon as it leaves it.
    fn hop_policy(&self, root: &str, next: &str) -> SourcePolicy {
        let next_origin = py::urlsplit(next).map(|s| s.origin()).ok();
        match local_grant(root, &self.policy) {
            Some(origin) if Some(&origin) == next_origin.as_ref() => self.policy.clone(),
            _ => self.policy.public_only(),
        }
    }

    /// As [`Self::relay`], for `url` reached from `root` (a resource a
    /// playlist at `root` names): `url` is judged as a hop of `root`'s chain.
    /// Also returns where the reply finally came from, which is what a
    /// playlist's relative URIs are resolved against.
    pub fn relay_within(
        self: &Arc<Self>,
        root: &str,
        url: &str,
        range_header: Option<&str>,
        timeout: f64,
    ) -> Result<(Relayed, String), MediaError> {
        if py::urlsplit(url)
            .map(|s| s.scheme == "file")
            .unwrap_or(false)
        {
            return relay_file(url, range_header, &self.policy)
                .map(|relayed| (relayed, url.to_string()));
        }
        let response = self.open_source(root, url, range_header)?;
        let final_url = response.final_url.clone();
        if let Some(encoding) = response.header("content-encoding")
            && !encoding.trim().eq_ignore_ascii_case("identity")
        {
            log::warning(
                LOGGER,
                &format!(
                    "relay from {} answered with a {encoding} body; it is not passed on",
                    redact(url)
                ),
            );
            return Err(MediaError::new(
                "SOURCE_UNAVAILABLE",
                "the source answered with an encoded body",
                502,
            ));
        }
        let mut headers: Vec<(String, String)> = response
            .headers
            .iter()
            .filter(|(name, _)| PASSED_BACK.contains(&name.as_str()))
            .map(|(name, value)| (title(name), value.clone()))
            .collect();
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("accept-ranges"))
        {
            headers.push(("Accept-Ranges".into(), "bytes".into()));
        }
        headers.push(("Cache-Control".into(), "no-store".into()));
        // One request per connection: a seek abandons the reply.
        headers.push(("Connection".into(), "close".into()));

        let declared = response
            .header("content-length")
            .filter(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|l| l.parse::<u64>().ok());
        let host = py::urlsplit(url)
            .ok()
            .and_then(|s| s.hostname())
            .unwrap_or_else(|| "?".into());
        let (expected, first, last) = if response.status == 206 {
            // A 206's body is what its Content-Range says.
            let span = range_length(response.header("content-range"));
            let expected = span.map(|(_, length)| length);
            if span.is_none() || declared != expected {
                if declared.is_some() {
                    log::warning(
                        LOGGER,
                        &format!(
                            "relay from {host}: Content-Length {} disagrees with Content-Range {}; the range is believed",
                            py::show(declared),
                            py::repr_str(response.header("content-range").unwrap_or("None"))
                        ),
                    );
                }
                headers.retain(|(name, _)| !name.eq_ignore_ascii_case("content-length"));
                if let Some(expected) = expected {
                    headers.push(("Content-Length".into(), expected.to_string()));
                }
            }
            match span {
                Some((start, _)) => (expected, start, start_of(range_header).1),
                None => (None, 0, String::new()),
            }
        } else {
            (declared, 0, String::new())
        };
        let status = response.status;
        Ok((
            (
                status,
                headers,
                Box::new(RelayChunks {
                    relay: Arc::clone(self),
                    root: root.to_string(),
                    url: url.to_string(),
                    host,
                    current: Some(response),
                    cancel: Cancel::current(),
                    timeout: Duration::from_secs_f64(timeout.max(0.001)),
                    expected,
                    first,
                    last,
                    sent: 0,
                    resumes: 0,
                    pending: None,
                }),
            ),
            final_url,
        ))
    }
}

fn strerror(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::ConnectionRefused => "Connection refused".into(),
        io::ErrorKind::NetworkUnreachable => "Network is unreachable".into(),
        io::ErrorKind::HostUnreachable => "No route to host".into(),
        _ => error.to_string(),
    }
}

/// The body of one relayed reply.
struct RelayChunks {
    relay: Arc<Relay>,
    root: String,
    url: String,
    host: String,
    current: Option<Opened>,
    cancel: Cancel,
    timeout: Duration,
    expected: Option<u64>,
    first: u64,
    last: String,
    sent: u64,
    resumes: usize,
    /// What arrived of a frame past the chunk size, given next.
    pending: Option<Bytes>,
}

impl RelayChunks {
    /// The next data of the current reply: `Ok(None)` at its end.
    fn read(&mut self) -> Result<Option<Bytes>, String> {
        if let Some(pending) = self.pending.take() {
            return Ok(Some(pending));
        }
        let Some(current) = self.current.as_mut() else {
            return Ok(None);
        };
        let timeout = self.timeout;
        let body = &mut current.body;
        block_on(self.cancel.race(async {
            loop {
                match tokio::time::timeout(timeout, body.frame()).await {
                    Err(_) => return Err("timed out".to_string()),
                    Ok(None) => return Ok(None),
                    Ok(Some(Err(error))) => return Err(error.to_string()),
                    Ok(Some(Ok(frame))) => {
                        if let Ok(data) = frame.into_data() {
                            if data.is_empty() {
                                continue;
                            }
                            return Ok(Some(data));
                        }
                    }
                }
            }
        }))
        .unwrap_or_else(|| Err("cancelled".into()))
    }
}

impl Chunks for RelayChunks {
    fn next_chunk(&mut self) -> Option<Vec<u8>> {
        loop {
            if self.cancel.stopped() || Cancel::current().stopped() {
                self.current = None;
                return None;
            }
            if let Some(expected) = self.expected
                && self.sent >= expected
            {
                // All the range promised: nothing more is waited for.
                self.current = None;
                return None;
            }
            let (block, cause) = match self.read() {
                Ok(Some(block)) => (Some(block), String::new()),
                Ok(None) => (None, "ended early".to_string()),
                Err(cause) => (None, cause),
            };
            if let Some(mut block) = block {
                if block.len() > CHUNK_BYTES {
                    self.pending = Some(block.split_off(CHUNK_BYTES));
                }
                if let Some(expected) = self.expected {
                    let room = expected - self.sent;
                    if block.len() as u64 > room {
                        block.truncate(room as usize);
                        self.pending = None;
                    }
                }
                self.sent += block.len() as u64;
                return Some(block.to_vec());
            }
            let Some(expected) = self.expected.filter(|expected| self.sent < *expected) else {
                self.current = None;
                return None;
            };
            if self.resumes >= MAX_RESUMES {
                log::warning(
                    LOGGER,
                    &format!(
                        "relay from {} gave up after {} resumes at {} of {expected}",
                        self.host, self.resumes, self.sent
                    ),
                );
                self.current = None;
                return None;
            }
            self.resumes += 1;
            log::warning(
                LOGGER,
                &format!(
                    "relay from {} {cause} at {} of {}; resuming ({})",
                    self.host,
                    self.first + self.sent,
                    self.first + expected,
                    self.resumes
                ),
            );
            self.current = None;
            let range = format!("bytes={}-{}", self.first + self.sent, self.last);
            if self.cancel.stopped() || Cancel::current().stopped() {
                return None;
            }
            let reopened = match self
                .cancel
                .scope(|| self.relay.open_source(&self.root, &self.url, Some(&range)))
            {
                Ok(reopened) => reopened,
                Err(error) => {
                    log::warning(
                        LOGGER,
                        &format!(
                            "relay from {} could not resume: {}",
                            self.host, error.message
                        ),
                    );
                    return None;
                }
            };
            let answered = reopened.header("content-range").unwrap_or("").to_string();
            if reopened.status != 206
                || !answered.starts_with(&format!("bytes {}-", self.first + self.sent))
            {
                log::warning(
                    LOGGER,
                    &format!(
                        "relay from {} resumed at the wrong place ({})",
                        self.host,
                        if answered.is_empty() {
                            reopened.status.to_string()
                        } else {
                            answered
                        }
                    ),
                );
                return None;
            }
            self.current = Some(reopened);
        }
    }
}
