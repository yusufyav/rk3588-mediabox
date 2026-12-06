//! The HTTP/1.1 server in front of [`MediaCore`] (`media/server.py`).
//!
//! What the Python `BaseHTTPRequestHandler` did on the wire is kept:
//!
//! * only GET, POST and DELETE reach the core; every other method, HEAD
//!   included, is `501 Unsupported method ('X')` with a text error and
//!   `Connection: close` — no framework answers HEAD on a GET route here;
//! * a Content-Length above 256 KiB is `413 {"error":{"code":"BODY_TOO_LARGE"}}`
//!   before the body is read; a request without one has no body;
//! * `Server: mediabox-media-core/2.0 ` and a `Date` on every answer;
//! * the listen backlog is 5 and the address is reusable at once;
//! * SIGTERM or SIGINT stops accepting, lets open requests finish, and exits.

use crate::api::{MAX_BODY_BYTES, MediaCore, Response, json_response, route_segments};
use crate::cancel::Cancel;
use crate::config::Listen;
use crate::error::MediaError;
use crate::{log, py};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Incoming;
use hyper::body::{Body, Frame, SizeHint};
use hyper::header::{HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use std::collections::VecDeque;
use std::net::{SocketAddr, SocketAddrV6};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::{AbortHandle, JoinSet};

pub const SERVER_VERSION: &str = "mediabox-media-core/2.0 ";
const LOGGER: &str = "media.server";

/// `socketserver.TCPServer.request_queue_size`.
const LISTEN_BACKLOG: u32 = 5;

/// How long open requests are given once a stop has been asked for; the unit
/// gives the whole stop 15 s.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const BODY_TIMEOUT: Duration = Duration::from_secs(15);

// Initial bounded budgets; tune only against measured appliance workloads.
pub const MAX_CONNECTIONS: usize = 64;
pub const MAX_REQUESTS: usize = 12;
const MAX_CONTROL_REQUESTS: usize = 4;
/// Films being opened at once: a pool of their own, so neither the
/// interface's background requests nor openings waiting for a probe can
/// take the places a playing film's stop and status need.
const MAX_OPEN_REQUESTS: usize = 4;
const MAX_STREAMS: usize = 8;
const MAX_PENDING_REQUESTS: usize = 16;

struct Budget {
    requests: Arc<Semaphore>,
    control: Arc<Semaphore>,
    open: Arc<Semaphore>,
    streams: Arc<Semaphore>,
    ordinary_connections: Arc<Semaphore>,
    control_connections: Arc<Semaphore>,
    open_connections: Arc<Semaphore>,
}

/// Which pool a request is served from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lane {
    /// A playing film's stop, release and status.
    Control,
    /// Opening a film.
    Open,
    Ordinary,
}

impl Budget {
    fn new() -> Self {
        Self {
            requests: Arc::new(Semaphore::new(MAX_REQUESTS)),
            control: Arc::new(Semaphore::new(MAX_CONTROL_REQUESTS)),
            open: Arc::new(Semaphore::new(MAX_OPEN_REQUESTS)),
            streams: Arc::new(Semaphore::new(MAX_STREAMS)),
            ordinary_connections: Arc::new(Semaphore::new(
                MAX_CONNECTIONS - MAX_CONTROL_REQUESTS - MAX_OPEN_REQUESTS,
            )),
            control_connections: Arc::new(Semaphore::new(MAX_CONTROL_REQUESTS)),
            open_connections: Arc::new(Semaphore::new(MAX_OPEN_REQUESTS)),
        }
    }

    fn lane(method: &str, path: &str) -> Lane {
        let Some(parts) = route_segments(path) else {
            return Lane::Ordinary;
        };
        let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
        match (method, parts.as_slice()) {
            ("POST", ["session", _, "stop" | "release"])
            | ("DELETE", ["session", _])
            | ("GET", ["session", _, "status"]) => Lane::Control,
            ("POST", ["session"]) => Lane::Open,
            _ => Lane::Ordinary,
        }
    }

    fn slots(&self, method: &str, path: &str) -> &Arc<Semaphore> {
        match Self::lane(method, path) {
            Lane::Control => &self.control,
            Lane::Open => &self.open,
            Lane::Ordinary => &self.requests,
        }
    }

    fn connections(&self, method: &str, path: &str) -> &Arc<Semaphore> {
        match Self::lane(method, path) {
            Lane::Control => &self.control_connections,
            Lane::Open => &self.open_connections,
            Lane::Ordinary => &self.ordinary_connections,
        }
    }

    /// A place to run the request in, waited for: a request beyond the
    /// pool waits its turn rather than being refused -- the Python worker
    /// refused none, and the interface's background plans must not turn
    /// the viewer's own requests away. A client that hangs up stops waiting.
    async fn admit(&self, method: &str, path: &str) -> Option<OwnedSemaphorePermit> {
        Arc::clone(self.slots(method, path))
            .acquire_owned()
            .await
            .ok()
    }

    #[cfg(test)]
    fn admit_now(&self, method: &str, path: &str) -> Option<OwnedSemaphorePermit> {
        Arc::clone(self.slots(method, path))
            .try_acquire_owned()
            .ok()
    }
}

fn busy() -> Response {
    let error = MediaError::new("WORKER_BUSY", "too many media requests", 503);
    let mut response = json_response(error.status, &error.as_json());
    response.headers.push(("Connection".into(), "close".into()));
    response
}

/// `send_error(501, "Unsupported method ('X')")`.
fn unsupported_method(method: &str) -> (Response, String) {
    let message = format!("Unsupported method ('{method}')");
    let body = format!("{message}\n").into_bytes();
    let response = Response {
        status: 501,
        headers: vec![
            ("Connection".into(), "close".into()),
            ("Content-Type".into(), "text/plain; charset=utf-8".into()),
            ("Content-Length".into(), body.len().to_string()),
        ],
        body,
        stream: None,
    };
    (response, message)
}

/// The body went over 256 KiB. What is left of it is never read, so the
/// connection cannot carry another request: it is closed after this.
fn body_too_large() -> Response {
    let body = br#"{"error":{"code":"BODY_TOO_LARGE"}}"#.to_vec();
    Response {
        status: 413,
        headers: vec![
            ("Content-Type".into(), "application/json".into()),
            ("Content-Length".into(), body.len().to_string()),
            ("Connection".into(), "close".into()),
        ],
        body,
        stream: None,
    }
}

/// The body did not arrive whole: the client stopped mid-body, or its
/// chunked framing is broken. Nothing of it reaches the dispatcher, and the
/// connection, no longer in step, is closed.
fn body_unreadable() -> Response {
    let mut response = json_response(
        400,
        &MediaError::invalid_request("request body could not be read").as_json(),
    );
    response.headers.push(("Connection".into(), "close".into()));
    response
}

struct RequestGuard(Cancel);
impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.0.stop();
    }
}

fn to_hyper(
    mut response: Response,
    reason: Option<String>,
    head: bool,
    stream_permit: Option<Arc<OwnedSemaphorePermit>>,
    guard: Option<RequestGuard>,
) -> hyper::Response<Reply> {
    let body = match response.stream.take() {
        Some(stream) if !head => match (stream_permit, guard) {
            (Some(permit), Some(guard)) => Reply::streamed(stream, permit, guard),
            _ => {
                response = busy();
                Reply::Whole(Full::new(Bytes::from(std::mem::take(&mut response.body))))
            }
        },
        _ if head => Reply::Whole(Full::new(Bytes::new())),
        _ => Reply::Whole(Full::new(Bytes::from(response.body))),
    };
    let mut out = hyper::Response::new(body);
    *out.status_mut() =
        StatusCode::from_u16(response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let headers = out.headers_mut();
    headers.insert(
        hyper::header::SERVER,
        HeaderValue::from_static(SERVER_VERSION),
    );
    for (name, value) in response.headers {
        if let (Ok(name), Ok(value)) = (HeaderName::try_from(name), HeaderValue::try_from(value)) {
            headers.append(name, value);
        }
    }
    if let Some(reason) = reason
        && let Ok(phrase) = hyper::ext::ReasonPhrase::try_from(reason.into_bytes())
    {
        out.extensions_mut().insert(phrase);
    }
    out
}

/// One request, start to answer. The core is synchronous, as the reference's
/// handler threads were, so it runs on the blocking pool.
async fn serve(
    core: Arc<MediaCore>,
    peer: SocketAddr,
    request: Request<Incoming>,
    budget: Arc<Budget>,
    classify: impl FnOnce(&str, &str) -> bool,
) -> hyper::Response<Reply> {
    let method = request.method().as_str().to_string();
    let target = request
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".into());
    let version = format!("{:?}", request.version());
    let request_line = format!("{method} {target} {version}");
    // How long the request took, at the end of its access line: a catalogue
    // that took ten seconds was otherwise only a time stamp.
    let began = std::time::Instant::now();

    if !matches!(method.as_str(), "GET" | "POST" | "DELETE") {
        let (response, message) = unsupported_method(&method);
        log::info(
            LOGGER,
            &format!("{} code 501, message {message}", peer.ip()),
        );
        log::info(LOGGER, &format!("{} \"{request_line}\" 501 -", peer.ip()));
        return to_hyper(response, Some(message), method == "HEAD", None, None);
    }
    let guard = RequestGuard(core.request_cancel());
    let cancel = guard.0.clone();
    if cancel.stopped() {
        let error = MediaError::shutting_down();
        return to_hyper(
            json_response(error.status, &error.as_json()),
            None,
            false,
            None,
            None,
        );
    }
    // Until the entire body is collected, this connection remains in the
    // bounded, evictable pending pool. It owns no control or stream slot.
    let input = match read_body(request).await {
        Ok(input) => input,
        Err(response) => {
            log::info(
                LOGGER,
                &format!("{} \"{request_line}\" {} -", peer.ip(), response.status),
            );
            return to_hyper(response, None, false, None, None);
        }
    };
    let path = py::urlsplit(&target).map(|s| s.path).unwrap_or_default();
    if !classify(&method, &path) {
        return to_hyper(busy(), None, false, None, None);
    }
    let parts = route_segments(&path).unwrap_or_default();
    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    // Reserve stream capacity before upstream connection or FFmpeg startup.
    let wants_stream = method == "GET" && matches!(parts.as_slice(), ["session", _]);
    let stream_permit = if wants_stream {
        // Waited for, as a request's place is: a player's read is not
        // refused while another read is finishing.
        match Arc::clone(&budget.streams).acquire_owned().await {
            Ok(permit) => Some(Arc::new(permit)),
            Err(_) => {
                log::info(LOGGER, &format!("{} \"{request_line}\" 503 -", peer.ip()));
                return to_hyper(busy(), None, false, None, None);
            }
        }
    } else {
        None
    };
    let response = handle(
        core,
        input,
        &method,
        &target,
        &budget,
        cancel,
        stream_permit.clone(),
    )
    .await;
    let response = to_hyper(response, None, false, stream_permit, Some(guard));
    log::info(
        LOGGER,
        &format!(
            "{} \"{request_line}\" {} - {} ms",
            peer.ip(),
            response.status().as_u16(),
            began.elapsed().as_millis()
        ),
    );
    response
}

type RequestInput = (hyper::HeaderMap, Option<Bytes>);

async fn read_body(request: Request<Incoming>) -> Result<RequestInput, Response> {
    let headers = request.headers().clone();
    let length = headers.get(hyper::header::CONTENT_LENGTH).map(|value| {
        // An unreadable length is read as none at all.
        value.to_str().ok().and_then(py::parse_int).unwrap_or(0)
    });
    // A declared length over the limit is refused before a byte is read.
    if length.is_some_and(|size| size > MAX_BODY_BYTES as i64) {
        return Err(body_too_large());
    }
    // A request with neither header has no body, as in the reference. One
    // with either is read, and counted frame by frame whatever its framing:
    // a chunked body declares no length to refuse up front.
    let framed = length.is_some() || headers.contains_key(hyper::header::TRANSFER_ENCODING);
    let body = if framed {
        match tokio::time::timeout(
            BODY_TIMEOUT,
            Limited::new(request.into_body(), MAX_BODY_BYTES).collect(),
        )
        .await
        {
            Ok(Ok(collected)) => Some(collected.to_bytes()),
            Ok(Err(error)) if error.is::<LengthLimitError>() => return Err(body_too_large()),
            _ => return Err(body_unreadable()),
        }
    } else {
        None
    };
    Ok((headers, body))
}

async fn handle(
    core: Arc<MediaCore>,
    input: RequestInput,
    method: &str,
    target: &str,
    budget: &Budget,
    cancel: Cancel,
    stream_permit: Option<Arc<OwnedSemaphorePermit>>,
) -> Response {
    if core.is_stopping() || cancel.stopped() {
        let error = MediaError::shutting_down();
        return json_response(error.status, &error.as_json());
    }
    let (headers, body) = input;
    let (path, query) = match py::urlsplit(target) {
        Ok(split) => (split.path, split.query),
        Err(_) => return json_response(500, &MediaError::internal().as_json()),
    };
    // `self.headers` as the handler read it: names lower-cased, the last
    // of a repeated header kept.
    let mut lowered: Vec<(String, String)> = Vec::new();
    for (name, value) in &headers {
        let name = name.as_str().to_ascii_lowercase();
        let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
        lowered.retain(|(known, _)| *known != name);
        lowered.push((name, value));
    }
    if core.is_stopping() || cancel.stopped() {
        let error = MediaError::shutting_down();
        return json_response(error.status, &error.as_json());
    }
    let Some(permit) = budget.admit(method, &path).await else {
        return busy();
    };
    if core.is_stopping() || cancel.stopped() {
        let error = MediaError::shutting_down();
        return json_response(error.status, &error.as_json());
    }
    let method = method.to_string();
    let answered = tokio::task::spawn_blocking(move || {
        // Keep the slot until the synchronous operation actually returns.
        let _permit = permit;
        let response =
            cancel.scope(|| core.handle_request(&method, &path, &query, body.as_deref(), &lowered));
        (response, stream_permit)
    })
    .await;
    match answered {
        Ok((response, _stream_permit)) => response,
        Err(_) => {
            log::error(LOGGER, "Unhandled media-core failure");
            json_response(500, &MediaError::internal().as_json())
        }
    }
}

fn interface_index(scope: &str) -> Result<u32, String> {
    if let Ok(index) = scope.parse() {
        return Ok(index);
    }
    let name = std::ffi::CString::new(scope).map_err(|_| format!("invalid zone {scope:?}"))?;
    // SAFETY: `name` is NUL-terminated and outlives the call.
    match unsafe { libc::if_nametoindex(name.as_ptr()) } {
        0 => Err(format!("no interface {scope:?}")),
        index => Ok(index),
    }
}

/// The listening socket: reusable address, backlog 5.
pub fn bind(listen: &Listen) -> Result<TcpListener, String> {
    let address = match (listen.address, &listen.scope) {
        (std::net::IpAddr::V6(v6), Some(scope)) => SocketAddr::V6(SocketAddrV6::new(
            v6,
            listen.port,
            0,
            interface_index(scope)?,
        )),
        (address, _) => SocketAddr::new(address, listen.port),
    };
    let socket = if address.is_ipv6() {
        TcpSocket::new_v6()
    } else {
        TcpSocket::new_v4()
    }
    .map_err(|error| error.to_string())?;
    socket
        .set_reuseaddr(true)
        .map_err(|error| error.to_string())?;
    socket
        .bind(address)
        .map_err(|error| format!("{address}: {error}"))?;
    socket
        .listen(LISTEN_BACKLOG)
        .map_err(|error| error.to_string())
}

/// Serve until `stop` resolves; then refuse new connections, let open ones
/// finish their request, and return.
pub async fn run(
    listener: TcpListener,
    core: Arc<MediaCore>,
    stop: impl std::future::Future<Output = ()>,
) -> Result<(), MediaError> {
    let (closing, closed) = watch::channel(false);
    // Incomplete heads and bodies share an evictable pending pool;
    // neither can occupy the classified control or ordinary pool.
    let slots = Arc::new(Semaphore::new(MAX_PENDING_REQUESTS));
    let mut pending: VecDeque<(Arc<AtomicBool>, AbortHandle)> = VecDeque::new();
    let budget = Arc::new(Budget::new());
    let mut connections = JoinSet::new();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            () = &mut stop => break,
            accepted = listener.accept() => {
                let Ok((stream, peer)) = accepted else { continue };
                pending.retain(|(waiting, task)| {
                    waiting.load(Ordering::Acquire) && !task.is_finished()
                });
                let permit = match Arc::clone(&slots).try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => {
                        while let Some((waiting, task)) = pending.pop_front() {
                            if waiting.swap(false, Ordering::AcqRel) {
                                task.abort();
                                break;
                            }
                        }
                        // Only incomplete requests own this permit. An
                        // evicted task cannot dispatch blocking work.
                        match Arc::clone(&slots).acquire_owned().await {
                            Ok(permit) => permit,
                            Err(_) => break,
                        }
                    }
                };
                let waiting = Arc::new(AtomicBool::new(true));
                let request_waiting = Arc::clone(&waiting);
                let core = Arc::clone(&core);
                let budget = Arc::clone(&budget);
                let mut closed = closed.clone();
                let task = connections.spawn(async move {
                    let pending_slot = Arc::new(std::sync::Mutex::new(Some(permit)));
                    let classified = Arc::new(std::sync::Mutex::new(None));
                    let connection_slot = Arc::clone(&classified);
                    let service = service_fn(move |request: Request<Incoming>| {
                        let core = Arc::clone(&core);
                        let budget = Arc::clone(&budget);
                        let connection_slot = Arc::clone(&connection_slot);
                        let pending_slot = Arc::clone(&pending_slot);
                        let waiting = Arc::clone(&request_waiting);
                        async move {
                            let classify = |method: &str, path: &str| {
                                let pool = budget.connections(method, path);
                                let Ok(classified) = Arc::clone(pool).try_acquire_owned() else {
                                    return false;
                                };
                                if !waiting.swap(false, Ordering::AcqRel) {
                                    return false;
                                }
                                *connection_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(classified);
                                drop(pending_slot.lock().unwrap_or_else(|e| e.into_inner()).take());
                                true
                            };
                            Ok::<_, std::convert::Infallible>(
                                serve(core, peer, request, Arc::clone(&budget), classify).await,
                            )
                        }
                    });
                    let connection = http1::Builder::new()
                        .timer(hyper_util::rt::TokioTimer::new())
                        .header_read_timeout(HEAD_TIMEOUT)
                        .keep_alive(false)
                        .serve_connection(TokioIo::new(stream), service);
                    // Keep the classified slot until its response body ends.
                    let _classified = classified;
                    tokio::pin!(connection);
                    tokio::select! {
                        _ = connection.as_mut() => {}
                        _ = closed.changed() => {
                            connection.as_mut().graceful_shutdown();
                            let _ = connection.await;
                        }
                    }
                });
                pending.push_back((waiting, task));
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    core.begin_shutdown();
    drop(listener);
    let _ = closing.send(true);
    let shutting_down = Arc::clone(&core);
    let cleanup = tokio::task::spawn_blocking(move || shutting_down.shutdown());
    let drained = tokio::time::timeout(SHUTDOWN_GRACE, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        connections.abort_all();
        while connections.join_next().await.is_some() {}
    }
    let cleanup_result = cleanup.await;
    // A permit lives in the blocking operation, not its HTTP future.
    // Wait for actual request/producer completion, including abandoned calls.
    let _requests = budget.requests.acquire_many(MAX_REQUESTS as u32).await;
    let _control = budget
        .control
        .acquire_many(MAX_CONTROL_REQUESTS as u32)
        .await;
    let _open = budget.open.acquire_many(MAX_OPEN_REQUESTS as u32).await;
    let _streams = budget.streams.acquire_many(MAX_STREAMS as u32).await;
    let background = tokio::task::spawn_blocking(move || {
        core.wait_for_background();
        core.sessions.has_cleanup_failure()
    });
    let background_result = background.await;
    match cleanup_result.and(background_result) {
        Ok(false) => Ok(()),
        Ok(true) => Err(MediaError::session(
            "SESSION_CLEANUP_FAILED",
            "at least one playback process-group cleanup could not be verified",
            Some(500),
        )),
        Err(error) => {
            log::error(LOGGER, &format!("media shutdown failed: {error}"));
            Err(MediaError::internal())
        }
    }
}

/// SIGTERM or SIGINT, whichever comes first.
pub async fn termination() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        std::future::pending::<()>().await;
        return;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

/// How many chunks of a streamed body may wait for the client. The producer
/// blocks past this, so a slow client slows the source rather than filling
/// memory: at most this many chunks (64-256 KiB each) are held.
const STREAM_BUFFER_CHUNKS: usize = 4;

/// A response body: whole, or pulled from a [`crate::body::Chunks`] on a
/// blocking thread and handed over through a bounded channel. When the
/// client goes away the channel closes, the producer stops at its next
/// chunk, and the stream is dropped there, which releases what it holds.
pub enum Reply {
    Whole(Full<Bytes>),
    Streamed(StreamReply),
}

pub struct StreamReply {
    // Field drop order matters: cancel before releasing the receiver.
    _guard: RequestGuard,
    receiver: tokio::sync::mpsc::Receiver<Bytes>,
}

impl Reply {
    fn streamed(
        mut stream: Box<dyn crate::body::Chunks>,
        permit: Arc<OwnedSemaphorePermit>,
        guard: RequestGuard,
    ) -> Self {
        let (sender, receiver) = tokio::sync::mpsc::channel(STREAM_BUFFER_CHUNKS);
        let cancel = guard.0.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            cancel.scope(|| {
                while !sender.is_closed() && !cancel.stopped() {
                    let Some(chunk) = stream.next_chunk() else {
                        break;
                    };
                    if chunk.is_empty() {
                        continue;
                    }
                    if sender.blocking_send(Bytes::from(chunk)).is_err() {
                        cancel.stop();
                        break;
                    }
                }
                if sender.is_closed() {
                    cancel.stop();
                }
                drop(stream);
            });
        });
        Reply::Streamed(StreamReply {
            _guard: guard,
            receiver,
        })
    }
}

impl Body for Reply {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        match self.get_mut() {
            Reply::Whole(full) => Pin::new(full).poll_frame(context),
            Reply::Streamed(stream) => stream
                .receiver
                .poll_recv(context)
                .map(|chunk| chunk.map(|data| Ok(Frame::data(data)))),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Reply::Whole(full) => full.is_end_stream(),
            Reply::Streamed(_) => false,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Reply::Whole(full) => full.size_hint(),
            Reply::Streamed(_) => SizeHint::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_limits_keep_control_slots_available() {
        let budget = Budget::new();
        let requests: Vec<_> = (0..MAX_REQUESTS)
            .map(|_| budget.admit_now("POST", "/media/inspect").unwrap())
            .collect();
        assert!(budget.admit_now("POST", "/media/inspect").is_none());
        let stop = budget.admit_now("POST", "/media/session/id/stop");
        assert!(stop.is_some());
        assert!(
            budget
                .admit_now("POST", "/media//session/id/%73top")
                .is_some()
        );
        drop(requests);
        assert!(budget.admit_now("POST", "/media/inspect").is_some());
    }

    #[test]
    fn stream_limit_releases_a_slot_on_drop() {
        let budget = Budget::new();
        let streams: Vec<_> = (0..MAX_STREAMS)
            .map(|_| Arc::clone(&budget.streams).try_acquire_owned().unwrap())
            .collect();
        assert!(Arc::clone(&budget.streams).try_acquire_owned().is_err());
        drop(streams);
        assert!(Arc::clone(&budget.streams).try_acquire_owned().is_ok());
    }
}
