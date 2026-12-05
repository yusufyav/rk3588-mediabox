//! The controlled source gateway: how ffprobe and ffmpeg read a source.
//!
//! A probe or a transforming session never gets the source URL. It gets
//! `http://127.0.0.1:{port}/s/{token}`, a loopback address that answers only
//! for as long as the probe or session that registered it holds its
//! [`Grant`], and only with the bytes of that one source, fetched through
//! the [`Relay`]: the address actually connected to is checked, every
//! redirect is validated, https is verified and never downgraded, Range and
//! 206/416 pass both ways. A child process therefore resolves no name and
//! follows no redirect of its own.
//!
//! A source may name other resources. An HLS playlist does (variant
//! playlists, segments, keys, init maps): every playlist that passes through
//! is rewritten so that each URI it names becomes a gateway address bound to
//! the same grant, resolved against the playlist's final URL and checked as
//! a hop of the source's chain when it is fetched. A playlist the rewrite
//! cannot account for completely is refused, as is any other manifest a
//! demuxer could follow (`ffconcat`, XML: DASH, IMF): fail closed. What a
//! reply is follows from its bytes, not its extension or `Content-Type`.
//!
//! The gateway is not an open proxy: a token names one registered source
//! and the resources its playlists named, nothing else.

use super::relay::Relay;
use crate::body::Chunks;
use crate::cancel::Cancel;
use crate::error::MediaError;
use crate::http::redact;
use crate::log;
use crate::security::{SourcePolicy, open_local_file, validate_source_url};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

const LOGGER: &str = "media.proxy.gateway";

/// Registered sources at once: probes and sessions together.
pub const MAX_GRANTS: usize = 256;
/// Resources a grant's playlists may name; the oldest are forgotten first,
/// as a live playlist moves past its segments.
pub const MAX_NESTED: usize = 4096;
/// Connections served at once.
pub const MAX_CONNECTIONS: usize = 64;
/// A playlist is read whole to be rewritten; past this it is refused.
pub const MAX_PLAYLIST_BYTES: usize = 4 * 1024 * 1024;
/// A request head past this is refused.
const MAX_HEAD_BYTES: usize = 16 * 1024;
/// How many leading bytes decide what a reply is.
const SNIFF_BYTES: usize = 64;
/// How long a child may leave its connection unread before it is dropped
/// (it reconnects from where it was, with a Range).
const WRITE_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a request head may take to arrive.
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);

/// The resources one grant's playlists named, by id and by URL.
#[derive(Default)]
struct Nested {
    by_id: HashMap<String, String>,
    by_url: HashMap<String, String>,
    order: VecDeque<String>,
}

struct Entry {
    source: String,
    expires: Option<Instant>,
    nested: Nested,
    cancel: Cancel,
}

/// The loopback gateway. One per worker; [`SourceGateway::start`] binds it.
pub struct SourceGateway {
    port: u16,
    relay: Arc<Relay>,
    /// How long one read of the upstream may wait.
    read_timeout: f64,
    grants: Mutex<HashMap<String, Entry>>,
    connections: Mutex<HashMap<usize, Connection>>,
    connection_changed: std::sync::Condvar,
    handlers: Mutex<Vec<std::thread::JoinHandle<()>>>,
    listener: Mutex<Option<std::thread::JoinHandle<()>>>,
    cancel: Cancel,
    next_connection: AtomicUsize,
    stopping: AtomicBool,
}

struct Connection {
    socket: TcpStream,
    grant: Option<String>,
}

struct ConnectionGuard {
    gateway: Arc<SourceGateway>,
    id: usize,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        lock(&self.gateway.connections).remove(&self.id);
        self.gateway.connection_changed.notify_all();
    }
}

/// The right to read one source through the gateway. Dropping it revokes
/// the address and everything its playlists named.
pub struct Grant {
    gateway: Arc<SourceGateway>,
    token: String,
    url: String,
}

impl std::fmt::Debug for Grant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The token is a capability: it is never printed.
        f.debug_struct("Grant").finish_non_exhaustive()
    }
}

impl Grant {
    /// The loopback address the child is given.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// `text` with the grant's token replaced: what a child wrote about its
    /// input may be shown, the address may not.
    pub fn scrub(&self, text: &str) -> String {
        scrub(text, &self.token)
    }

    pub fn token(&self) -> &str {
        &self.token
    }
}

impl Drop for Grant {
    fn drop(&mut self) {
        self.gateway.revoke(&self.token);
    }
}

/// `text` with every occurrence of `token` replaced.
pub fn scrub(text: &str, token: &str) -> String {
    if token.is_empty() {
        return text.to_string();
    }
    text.replace(token, "[source]")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 128 bits from the kernel's random source, as hex.
fn random_token() -> String {
    let mut bytes = [0u8; 16];
    // SAFETY: `bytes` is writable for its whole length.
    let filled = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
    assert_eq!(
        filled,
        bytes.len() as isize,
        "the kernel's random source answers"
    );
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl SourceGateway {
    /// Binds a loopback port and starts serving. The accept loop holds the
    /// gateway weakly: it ends when the gateway is dropped or shut down.
    pub fn start(relay: Arc<Relay>, read_timeout: f64) -> Result<Arc<Self>, MediaError> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|error| {
            log::error(
                LOGGER,
                &format!("The source gateway could not bind: {error}"),
            );
            MediaError::internal()
        })?;
        listener
            .set_nonblocking(true)
            .map_err(|_| MediaError::internal())?;
        let port = listener
            .local_addr()
            .map_err(|_| MediaError::internal())?
            .port();
        let gateway = Arc::new(Self {
            port,
            relay,
            read_timeout,
            grants: Mutex::default(),
            connections: Mutex::default(),
            connection_changed: std::sync::Condvar::new(),
            handlers: Mutex::default(),
            listener: Mutex::default(),
            cancel: Cancel::default(),
            next_connection: AtomicUsize::new(0),
            stopping: AtomicBool::new(false),
        });
        let weak: Weak<Self> = Arc::downgrade(&gateway);
        let acceptor = std::thread::Builder::new()
            .name("media-gateway".into())
            .spawn(move || {
                loop {
                    use std::os::fd::AsRawFd;
                    let mut descriptor = libc::pollfd {
                        fd: listener.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: the acceptor owns the live listener descriptor.
                    let _ = unsafe { libc::poll(&mut descriptor, 1, 100) };
                    let Some(gateway) = weak.upgrade() else {
                        return;
                    };
                    if gateway.stopping.load(Ordering::SeqCst) {
                        return;
                    }
                    gateway.expire_grants();
                    match listener.accept() {
                        Ok((stream, _)) => gateway.accept(stream),
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(error) => {
                            log::error(LOGGER, &format!("gateway accept failed: {error}"));
                            return;
                        }
                    }
                }
            })
            .map_err(|_| MediaError::internal())?;
        *lock(&gateway.listener) = Some(acceptor);
        Ok(gateway)
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn policy(&self) -> &SourcePolicy {
        &self.relay.policy
    }

    /// How many sources are registered now.
    pub fn grants(&self) -> usize {
        lock(&self.grants).len()
    }

    /// Register `source` for one probe or session. It is validated as a
    /// source first; `ttl` bounds a grant whose holder could be lost.
    pub fn register(
        self: &Arc<Self>,
        source: &str,
        ttl: Option<Duration>,
    ) -> Result<Grant, MediaError> {
        if source.starts_with("file:") {
            // Opened by the kernel beneath its directory now, so an escape is
            // refused before a token exists; each read opens it the same way.
            open_local_file(source, &self.relay.policy)?;
        } else {
            validate_source_url(source, &self.relay.policy)?;
        }
        let token = random_token();
        self.expire_grants();
        {
            let mut grants = lock(&self.grants);
            if self.stopping.load(Ordering::Acquire) {
                return Err(MediaError::shutting_down());
            }
            let now = Instant::now();
            if grants.len() >= MAX_GRANTS {
                return Err(MediaError::new(
                    "SOURCE_GATEWAY_BUSY",
                    "too many sources are being read at once",
                    503,
                ));
            }
            grants.insert(
                token.clone(),
                Entry {
                    source: source.to_string(),
                    expires: ttl.map(|ttl| now + ttl),
                    nested: Nested::default(),
                    cancel: self.cancel.child(),
                },
            );
        }
        Ok(Grant {
            gateway: Arc::clone(self),
            url: format!("http://127.0.0.1:{}/s/{token}", self.port),
            token,
        })
    }

    /// Expiry must affect already-open bodies, not just future lookups.
    /// Stop the token and close its downstream sockets under the same
    /// grants -> connections lock order as lookup.
    fn expire_grants(&self) {
        let mut grants = lock(&self.grants);
        let now = Instant::now();
        let connections = lock(&self.connections);
        grants.retain(|token, entry| {
            if entry.expires.is_none_or(|at| at > now) {
                return true;
            }
            entry.cancel.stop();
            for connection in connections.values() {
                if connection.grant.as_deref() == Some(token.as_str()) {
                    let _ = connection.socket.shutdown(Shutdown::Both);
                }
            }
            false
        });
    }

    fn revoke(&self, token: &str) {
        if let Some(entry) = lock(&self.grants).remove(token) {
            entry.cancel.stop();
        }
        let connections = lock(&self.connections);
        for connection in connections.values() {
            if connection.grant.as_deref() == Some(token) {
                let _ = connection.socket.shutdown(Shutdown::Both);
            }
        }
        // lookup associates the connection while holding the grants lock.
        // No new handler can acquire this token after its removal.
        drop(
            self.connection_changed
                .wait_while(connections, |connections| {
                    connections
                        .values()
                        .any(|connection| connection.grant.as_deref() == Some(token))
                })
                .unwrap_or_else(|e| e.into_inner()),
        );
    }

    /// Revoke every grant and stop accepting.
    pub fn shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.cancel.stop();
        lock(&self.grants).clear();
        for connection in lock(&self.connections).values() {
            let _ = connection.socket.shutdown(Shutdown::Both);
        }
        if let Some(listener) = lock(&self.listener).take() {
            let _ = listener.join();
        }
        let handlers = std::mem::take(&mut *lock(&self.handlers));
        for handler in handlers {
            let _ = handler.join();
        }
        self.cancel.wait_for_tasks();
    }

    /// The gateway address of a resource `token`'s playlists name.
    fn nest(&self, token: &str, url: &str) -> Result<String, MediaError> {
        let mut grants = lock(&self.grants);
        let Some(entry) = grants.get_mut(token) else {
            return Err(MediaError::not_found("the grant has ended"));
        };
        let nested = &mut entry.nested;
        let id = match nested.by_url.get(url) {
            Some(id) => id.clone(),
            None => {
                if nested.order.len() >= MAX_NESTED
                    && let Some(oldest) = nested.order.pop_front()
                    && let Some(old_url) = nested.by_id.remove(&oldest)
                {
                    nested.by_url.remove(&old_url);
                }
                let id = random_token();
                nested.by_id.insert(id.clone(), url.to_string());
                nested.by_url.insert(url.to_string(), id.clone());
                nested.order.push_back(id.clone());
                id
            }
        };
        // The resource's extension rides along: the HLS demuxer opens a
        // segment only if its URL ends in one it allows. It names nothing;
        // the id alone does.
        Ok(format!(
            "http://127.0.0.1:{}/s/{token}/n/{id}{}",
            self.port,
            extension_of(url)
        ))
    }

    /// The (source, url) a gateway path names, if its grant is live.
    fn lookup(&self, id: usize, path: &str) -> Option<(String, String, String, Cancel)> {
        let rest = path.strip_prefix("/s/")?;
        let (token, nested) = match rest.split_once('/') {
            None => (rest, None),
            Some((token, tail)) => (token, Some(tail.strip_prefix("n/")?)),
        };
        let grants = lock(&self.grants);
        let entry = grants.get(token)?;
        if entry.expires.is_some_and(|at| at <= Instant::now()) {
            return None;
        }
        let url = match nested {
            None => entry.source.clone(),
            Some(id) => {
                let id = id.split_once('.').map_or(id, |(id, _)| id);
                entry.nested.by_id.get(id)?.clone()
            }
        };
        lock(&self.connections).get_mut(&id)?.grant = Some(token.to_string());
        Some((
            token.to_string(),
            entry.source.clone(),
            url,
            entry.cancel.clone(),
        ))
    }

    fn accept(self: &Arc<Self>, stream: TcpStream) {
        if !stream.peer_addr().is_ok_and(|peer| peer.ip().is_loopback()) {
            return;
        }
        let id = self.next_connection.fetch_add(1, Ordering::Relaxed);
        {
            let mut connections = lock(&self.connections);
            if self.stopping.load(Ordering::Acquire) {
                return;
            }
            if connections.len() >= MAX_CONNECTIONS {
                let mut stream = stream;
                let _ = stream.set_nonblocking(true);
                drop(connections);
                let _ = write_status(&mut stream, 503);
                return;
            }
            let Ok(copy) = stream.try_clone() else {
                return;
            };
            connections.insert(
                id,
                Connection {
                    socket: copy,
                    grant: None,
                },
            );
        }
        let gateway = Arc::clone(self);
        let guard = ConnectionGuard {
            gateway: Arc::clone(self),
            id,
        };
        // If spawning fails, dropping the closure drops the guard too.
        let spawned = std::thread::Builder::new()
            .name("media-gateway-conn".into())
            .spawn(move || {
                let _guard = guard;
                gateway.serve(id, stream);
            });
        let mut handlers = lock(&self.handlers);
        let mut index = 0;
        while index < handlers.len() {
            if handlers[index].is_finished() {
                let _ = handlers.swap_remove(index).join();
            } else {
                index += 1;
            }
        }
        if let Ok(handler) = spawned {
            handlers.push(handler);
        }
    }

    fn serve(self: &Arc<Self>, id: usize, mut stream: TcpStream) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(HEAD_TIMEOUT));
        let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
        let Some((method, path, range)) = read_head(&stream) else {
            let _ = write_status(&mut stream, 400);
            return;
        };
        if method != "GET" {
            let _ = write_status(&mut stream, 405);
            return;
        }
        let Some((token, source, url, cancel)) = self.lookup(id, &path) else {
            let _ = write_status(&mut stream, 404);
            return;
        };
        if cancel.stopped() {
            return;
        }
        cancel.scope(|| self.serve_grant(stream, &token, &source, &url, range.as_deref()));
    }

    fn serve_grant(
        &self,
        mut stream: TcpStream,
        token: &str,
        source: &str,
        url: &str,
        range: Option<&str>,
    ) {
        let relayed = self
            .relay
            .relay_within(source, url, range, self.read_timeout);
        let ((status, headers, mut chunks), final_url) = match relayed {
            Ok(relayed) => relayed,
            Err(error) => {
                let status = match error.status {
                    404 | 416 => error.status,
                    _ => 502,
                };
                let _ = write_status(&mut stream, status);
                return;
            }
        };
        let header = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        // What a reply is follows from its first bytes; only a reply that
        // starts at the first byte can be something a demuxer probes.
        let from_start = status == 200
            || (status == 206
                && header("content-range").is_some_and(|r| r.starts_with("bytes 0-")));
        let mut head = Vec::new();
        if from_start {
            while head.len() < SNIFF_BYTES {
                match chunks.next_chunk() {
                    Some(block) => head.extend_from_slice(&block),
                    None => break,
                }
            }
        }
        match if from_start {
            classify(&head)
        } else {
            Kind::Media
        } {
            Kind::Media => {
                let _ = write_reply(&mut stream, status, &headers, &head, chunks.as_mut());
            }
            Kind::Refused(what) => {
                log::warning(
                    LOGGER,
                    &format!(
                        "a {what} from {} is not opened: the gateway cannot account for what it names",
                        redact(url)
                    ),
                );
                let _ = write_status(&mut stream, 502);
            }
            Kind::Playlist => {
                let whole = status == 200
                    || header("content-range").is_some_and(|range| {
                        range
                            .strip_prefix("bytes 0-")
                            .and_then(|r| r.split_once('/'))
                            .is_some_and(|(end, total)| {
                                end.parse::<u64>().ok().map(|e| e + 1).as_ref()
                                    == total.parse::<u64>().ok().as_ref()
                            })
                    });
                let rewritten = if whole {
                    read_bounded(head, chunks.as_mut()).and_then(|text| {
                        rewrite_playlist(&text, &final_url, |resolved| self.nest(token, resolved))
                    })
                } else {
                    Err(MediaError::upstream("a playlist was answered in part"))
                };
                match rewritten {
                    Ok(text) => {
                        let reply = [
                            (
                                "Content-Type".to_string(),
                                "application/vnd.apple.mpegurl".to_string(),
                            ),
                            ("Content-Length".into(), text.len().to_string()),
                            ("Cache-Control".into(), "no-store".into()),
                        ];
                        let _ = write_reply(
                            &mut stream,
                            200,
                            &reply,
                            text.as_bytes(),
                            &mut crate::body::IterChunks(std::iter::empty()),
                        );
                    }
                    Err(error) => {
                        log::warning(
                            LOGGER,
                            &format!(
                                "a playlist from {} is not opened: {}",
                                redact(url),
                                error.message
                            ),
                        );
                        let _ = write_status(&mut stream, 502);
                    }
                }
            }
        }
        let _ = stream.shutdown(Shutdown::Both);
    }
}

impl Drop for SourceGateway {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
    }
}

/// `.ext` of the last path segment of `url`, when it is a plain short one.
fn extension_of(url: &str) -> String {
    let path = url::Url::parse(url)
        .map(|u| u.path().to_string())
        .unwrap_or_default();
    let last = path.rsplit('/').next().unwrap_or("");
    match last.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty()
                && (1..=8).contains(&ext.len())
                && ext.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            format!(".{}", ext.to_ascii_lowercase())
        }
        _ => String::new(),
    }
}

/// What a reply is, from its leading bytes.
#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Media,
    Playlist,
    Refused(&'static str),
}

fn classify(head: &[u8]) -> Kind {
    let head = head
        .strip_prefix(b"\xef\xbb\xbf".as_slice())
        .unwrap_or(head);
    let start = head
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(head.len());
    let head = &head[start..];
    if head.starts_with(b"#EXTM3U") {
        Kind::Playlist
    } else if head.starts_with(b"ffconcat") {
        Kind::Refused("concat script")
    } else if head.starts_with(b"<") {
        Kind::Refused("markup manifest")
    } else {
        Kind::Media
    }
}

/// The request line's method and path, and the Range header.
fn read_head(stream: &TcpStream) -> Option<(String, String, Option<String>)> {
    let mut reader = BufReader::new(stream.try_clone().ok()?).take(MAX_HEAD_BYTES as u64);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut range = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 {
            return None;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.trim().eq_ignore_ascii_case("range")
        {
            range = Some(value.trim().to_string());
        }
    }
    Some((method, path, range))
}

use std::io::Read;

fn write_status(stream: &mut TcpStream, status: u16) -> std::io::Result<()> {
    stream.write_all(
        format!(
            "HTTP/1.1 {status} {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            reason(status)
        )
        .as_bytes(),
    )
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        416 => "Range Not Satisfiable",
        503 => "Service Unavailable",
        _ => "Bad Gateway",
    }
}

/// The relayed head, then `first`, then the rest of `chunks` as they come:
/// nothing is held beyond the chunk in hand.
fn write_reply(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(String, String)],
    first: &[u8],
    chunks: &mut dyn Chunks,
) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {}\r\n", reason(status));
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("connection") {
            continue;
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    if !first.is_empty() {
        stream.write_all(first)?;
    }
    while let Some(block) = chunks.next_chunk() {
        stream.write_all(&block)?;
    }
    stream.flush()
}

/// The rest of a playlist, bounded, as text.
fn read_bounded(mut text: Vec<u8>, chunks: &mut dyn Chunks) -> Result<String, MediaError> {
    while let Some(block) = chunks.next_chunk() {
        text.extend_from_slice(&block);
        if text.len() > MAX_PLAYLIST_BYTES {
            return Err(MediaError::upstream(
                "the playlist is larger than the gateway reads",
            ));
        }
    }
    String::from_utf8(text).map_err(|_| MediaError::upstream("the playlist is not UTF-8"))
}

/// Tags whose `URI` attribute names a resource a demuxer opens.
const URI_TAGS: [&str; 9] = [
    "#EXT-X-KEY:",
    "#EXT-X-SESSION-KEY:",
    "#EXT-X-MAP:",
    "#EXT-X-MEDIA:",
    "#EXT-X-I-FRAME-STREAM-INF:",
    "#EXT-X-PART:",
    "#EXT-X-PRELOAD-HINT:",
    "#EXT-X-RENDITION-REPORT:",
    "#EXT-X-SESSION-DATA:",
];

/// `text` with every URI it names replaced by `nest(resolved)`; resolved
/// against `base`, the URL the playlist finally came from.
///
/// Fail closed: a URI that does not resolve to http(s) (or, for a local
/// playlist, to a file), variable substitution (`#EXT-X-DEFINE`, `{$...}`),
/// and any tag line still naming an absolute URL after its `URI` attributes
/// are rewritten all refuse the whole playlist.
pub fn rewrite_playlist(
    text: &str,
    base: &str,
    mut nest: impl FnMut(&str) -> Result<String, MediaError>,
) -> Result<String, MediaError> {
    let base_url =
        url::Url::parse(base).map_err(|_| MediaError::upstream("the playlist has no base URL"))?;
    let local = base_url.scheme() == "file";
    let mut resolve = |uri: &str| -> Result<String, MediaError> {
        let resolved = base_url
            .join(uri.trim())
            .map_err(|_| MediaError::upstream("a playlist URI does not resolve"))?;
        match resolved.scheme() {
            "http" | "https" => {}
            "file" if local => {}
            scheme => {
                return Err(MediaError::upstream(format!(
                    "a playlist names a {scheme}: resource"
                )));
            }
        }
        nest(resolved.as_str())
    };
    let mut out = String::with_capacity(text.len());
    for raw in text.split('\n') {
        let line = raw.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.contains("{$") || trimmed.starts_with("#EXT-X-DEFINE") {
            return Err(MediaError::upstream(
                "the playlist uses variable substitution",
            ));
        }
        // Date ranges (ad and chapter markers) name URLs nobody here opens:
        // the demuxer ignores them, so they are left out rather than
        // refusing the stream.
        if trimmed.starts_with("#EXT-X-DATERANGE:") {
            continue;
        }
        let rewritten = if trimmed.is_empty() {
            String::new()
        } else if let Some(tag) = trimmed.strip_prefix('#') {
            let _ = tag;
            let mut line = trimmed.to_string();
            if trimmed.contains("URI=") {
                if !URI_TAGS.iter().any(|known| trimmed.starts_with(known)) {
                    return Err(MediaError::upstream(
                        "the playlist names a resource in a tag the gateway does not know",
                    ));
                }
                line = rewrite_uri_attributes(trimmed, &mut resolve)?;
            }
            if line.contains("://") && !line.contains("://127.0.0.1:") {
                return Err(MediaError::upstream(
                    "the playlist names a resource outside a URI",
                ));
            }
            line
        } else {
            resolve(trimmed)?
        };
        out.push_str(&rewritten);
        out.push('\n');
    }
    Ok(out)
}

/// Every `URI=` attribute of one tag line, quoted or not, rewritten.
fn rewrite_uri_attributes(
    line: &str,
    resolve: &mut impl FnMut(&str) -> Result<String, MediaError>,
) -> Result<String, MediaError> {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find("URI=") {
        // `URI=` as an attribute name, not the tail of another one.
        let boundary = at == 0 || matches!(rest.as_bytes()[at - 1], b':' | b',');
        out.push_str(&rest[..at + 4]);
        rest = &rest[at + 4..];
        if !boundary {
            continue;
        }
        if let Some(quoted) = rest.strip_prefix('"') {
            let end = quoted
                .find('"')
                .ok_or_else(|| MediaError::upstream("a playlist URI is not closed"))?;
            out.push('"');
            out.push_str(&resolve(&quoted[..end])?);
            out.push('"');
            rest = &quoted[end + 1..];
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            out.push_str(&resolve(&rest[..end])?);
            rest = &rest[end..];
        }
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_nest(url: &str) -> Result<String, MediaError> {
        Ok(format!("http://127.0.0.1:1/s/t/n/{}", url.len()))
    }

    #[test]
    fn every_uri_of_a_playlist_is_rewritten_against_its_final_url() {
        let text = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x1\n#EXT-X-MAP:URI=init.mp4\n#EXT-X-DATERANGE:ID=\"ad\",START-DATE=\"2026-01-01T00:00:00Z\",X-ASSET-URI=\"https://ads.example/x\"\n#EXTINF:4,\nseg0.ts\n#EXTINF:4,\n/abs/seg1.ts\nhttps://cdn.example/seg2.ts\n";
        let mut seen = Vec::new();
        let out = rewrite_playlist(text, "https://cdn.example/a/b/index.m3u8?t=1", |url| {
            seen.push(url.to_string());
            fake_nest(url)
        })
        .unwrap();
        assert_eq!(
            seen,
            [
                "https://cdn.example/a/b/key.bin",
                "https://cdn.example/a/b/init.mp4",
                "https://cdn.example/a/b/seg0.ts",
                "https://cdn.example/abs/seg1.ts",
                "https://cdn.example/seg2.ts",
            ]
        );
        assert!(!out.contains("cdn.example"), "{out}");
        assert!(!out.contains("ads.example"), "{out}");
        assert!(out.contains("URI=\"http://127.0.0.1:1/s/t/n/"));
    }

    #[test]
    fn what_the_rewrite_cannot_account_for_refuses_the_playlist() {
        for text in [
            "#EXTM3U\nfile:///etc/passwd\n",
            "#EXTM3U\ndata:video/mp2t;base64,AAAA\n",
            "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://key\"\n",
            "#EXTM3U\n#EXT-X-DEFINE:NAME=\"h\",VALUE=\"http://127.0.0.1\"\n{$h}/x.ts\n",
            "#EXTM3U\n#EXT-X-FUTURE:URI=\"x.ts\"\n",
            "#EXTM3U\n#EXT-X-STREAM-INF:X-URL=http://evil/x\nv.m3u8\n",
        ] {
            assert!(
                rewrite_playlist(text, "https://cdn.example/index.m3u8", fake_nest).is_err(),
                "{text}"
            );
        }
    }

    #[test]
    fn a_reply_is_what_its_bytes_say() {
        assert_eq!(classify(b"\xef\xbb\xbf  #EXTM3U\n"), Kind::Playlist);
        assert_eq!(
            classify(b"ffconcat version 1.0\n"),
            Kind::Refused("concat script")
        );
        assert_eq!(
            classify(b"<?xml version=\"1.0\"?><MPD"),
            Kind::Refused("markup manifest")
        );
        assert_eq!(classify(b"\x1a\x45\xdf\xa3matroska"), Kind::Media);
    }
}
