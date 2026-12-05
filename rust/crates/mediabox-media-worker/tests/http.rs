//! The wire contract of `media/server.py` and the dispatcher of
//! `media/api.py`, over a real socket: what Python's `BaseHTTPRequestHandler`
//! answered is what this server answers.

mod common;

use mediabox_media_worker::api::MediaCore;
use mediabox_media_worker::config::{Listen, MediaCoreConfig};
use mediabox_media_worker::policy::get_profile;
use mediabox_media_worker::server;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use tokio::sync::oneshot;

struct Running {
    address: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<Result<(), mediabox_media_worker::error::MediaError>>,
    core: Arc<MediaCore>,
    _dir: Option<Dir>,
}

struct Dir(std::path::PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What `POST /media/inspect` answers a body with no source: the route was
/// reached with the whole body.
const NO_SOURCE: &str = "a url or a stream descriptor is required";

async fn start(name: &str) -> Running {
    start_with(name, |_| {}, |_| {}).await
}

async fn start_with(
    name: &str,
    configure: impl FnOnce(&mut MediaCoreConfig),
    prepare: impl FnOnce(&mut MediaCore),
) -> Running {
    let dir = std::env::temp_dir().join(format!("mbmw-{}-http-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = dir.join("library.json");
    std::fs::write(
        &manifest,
        r#"{"items": [{"id": "ntld-1968", "name": "Night of the Living Dead", "sources": [{"name": "720p", "url": "https://example.org/film.mp4"}]}]}"#,
    )
    .unwrap();
    // The provider's API and streaming server: a local port nothing
    // listens on, so no request of these tests leaves the machine.
    let closed = {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://127.0.0.1:{}", socket.local_addr().unwrap().port())
    };
    let mut config = MediaCoreConfig {
        library_path: Some(manifest.to_string_lossy().into_owned()),
        streaming_server_url: closed.clone(),
        stremio_api_url: closed,
        ..MediaCoreConfig::default()
    };
    configure(&mut config);
    let mut core = MediaCore::new(config).unwrap();
    prepare(&mut core);
    let core = Arc::new(core);
    let listener = server::bind(&Listen {
        address: IpAddr::V4(Ipv4Addr::LOCALHOST),
        scope: None,
        port: 0,
    })
    .unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(server::run(listener, Arc::clone(&core), async move {
        let _ = stopped.await;
    }));
    Running {
        address,
        stop: Some(stop),
        task,
        core,
        _dir: Some(Dir(dir)),
    }
}

struct Reply {
    status_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn status(&self) -> u16 {
        self.status_line.split(' ').nth(1).unwrap().parse().unwrap()
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

/// One raw request; the reply is read until the server closes or the
/// declared length is in.
async fn send(address: SocketAddr, raw: &[u8]) -> Reply {
    let raw = raw.to_vec();
    tokio::task::spawn_blocking(move || exchange(address, &raw))
        .await
        .unwrap()
}

fn exchange(address: SocketAddr, raw: &[u8]) -> Reply {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    stream.write_all(raw).unwrap();
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 65536];
    while let Ok(read) = stream.read(&mut chunk) {
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..end]).to_string();
            let length = head.lines().find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().parse::<usize>().unwrap())
            });
            let head_only = raw.starts_with(b"HEAD ");
            if let Some(length) = length
                && (head_only || buffer.len() >= end + 4 + length)
            {
                break;
            }
        }
    }
    parse_reply(&buffer)
}

/// The first reply in `buffer`, its body as far as the buffer goes.
fn parse_reply(buffer: &[u8]) -> Reply {
    let end = buffer
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a complete head");
    let head = String::from_utf8(buffer[..end].to_vec()).unwrap();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap().to_string();
    let headers = lines
        .map(|line| {
            let (name, value) = line.split_once(':').unwrap();
            // Only the separator's whitespace is the client's to drop.
            (
                name.to_string(),
                value.strip_prefix(' ').unwrap_or(value).to_string(),
            )
        })
        .collect();
    Reply {
        status_line,
        headers,
        body: buffer[end + 4..].to_vec(),
    }
}

async fn get(address: SocketAddr, target: &str) -> Reply {
    send(
        address,
        format!("GET {target} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .await
}

async fn post(address: SocketAddr, target: &str, body: &[u8]) -> Reply {
    let mut raw = format!(
        "POST {target} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    raw.extend_from_slice(body);
    send(address, &raw).await
}

async fn stop(mut running: Running) {
    running.stop.take().unwrap().send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(15), running.task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_mount_and_the_profile_are_answered_with_the_reference_headers() {
    let running = start("mount").await;
    let reply = get(running.address, "/media").await;
    assert_eq!(reply.status_line, "HTTP/1.1 200 OK");
    assert_eq!(
        reply.json(),
        json!({"mount": "/media", "profile": "rk3588_orangepi5_production"})
    );
    // `server_version` with an empty `sys_version`: a trailing space.
    assert_eq!(reply.header("Server"), Some("mediabox-media-core/2.0 "));
    assert!(reply.header("Date").is_some());
    assert_eq!(
        reply.header("Content-Type"),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(reply.header("X-Content-Type-Options"), Some("nosniff"));
    assert_eq!(reply.header("Cache-Control"), Some("no-store"));
    assert_eq!(
        reply.header("Content-Length"),
        Some(reply.body.len().to_string().as_str())
    );

    let capabilities = get(running.address, "/media/capabilities?ignored=1").await;
    assert_eq!(capabilities.status(), 200);
    assert_eq!(capabilities.json(), get_profile(None).unwrap().as_json());
    stop(running).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn head_is_not_answered_as_a_get() {
    let running = start("head").await;
    let reply = send(running.address, b"HEAD /media HTTP/1.1\r\nHost: x\r\n\r\n").await;
    assert_eq!(
        reply.status_line,
        "HTTP/1.1 501 Unsupported method ('HEAD')"
    );
    assert_eq!(reply.header("Connection"), Some("close"));
    assert_eq!(
        reply.header("Content-Type"),
        Some("text/plain; charset=utf-8")
    );
    assert!(reply.body.is_empty());
    let declared: usize = reply.header("Content-Length").unwrap().parse().unwrap();
    assert!(declared > 0, "the length of the page a GET would have had");
    stop(running).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn any_other_method_returns_501() {
    let running = start("put").await;
    let reply = send(
        running.address,
        b"PUT /media HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
    )
    .await;
    assert_eq!(reply.status_line, "HTTP/1.1 501 Unsupported method ('PUT')");
    let page = String::from_utf8(reply.body.clone()).unwrap();
    assert_eq!(page, "Unsupported method ('PUT')\n");
    assert_eq!(
        reply.header("Content-Length").unwrap(),
        page.len().to_string()
    );
    stop(running).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_body_over_256_kib_is_refused_before_it_is_read() {
    let running = start("large").await;
    let raw = b"POST /media/inspect HTTP/1.1\r\nHost: x\r\nContent-Length: 262145\r\n\r\n";
    let reply = send(running.address, raw).await;
    assert_eq!(reply.status(), 413);
    assert_eq!(reply.header("Content-Type"), Some("application/json"));
    assert_eq!(reply.body, br#"{"error":{"code":"BODY_TOO_LARGE"}}"#);
    // Exactly the limit is read and reaches the dispatcher.
    let mut padded = b"{}".to_vec();
    padded.resize(262144, b' ');
    let at_limit = post(running.address, "/media/inspect", &padded).await;
    assert_eq!(at_limit.status(), 400);
    assert_eq!(at_limit.json()["error"]["message"], NO_SOURCE);
    stop(running).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_post_body_is_checked_before_the_route() {
    let running = start("body").await;
    let not_json = post(running.address, "/media/nowhere", b"{nope").await;
    assert_eq!(not_json.status(), 400);
    assert_eq!(
        not_json.json(),
        json!({"error": {"code": "INVALID_REQUEST", "message": "request body must be JSON"}})
    );
    let array = post(running.address, "/media/inspect", b"[1]").await;
    assert_eq!(
        array.json()["error"]["message"],
        "request body must be a JSON object"
    );
    let bom = post(running.address, "/media/nowhere", b"\xef\xbb\xbf{}").await;
    assert_eq!(bom.status(), 404);
    assert_eq!(
        bom.json()["error"]["message"],
        "no such media-core endpoint"
    );
    stop(running).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn paths_are_owned_then_routed() {
    let running = start("paths").await;
    for (target, status, message) in [
        ("/", 404, "not a media-core path"),
        ("/mediax", 404, "not a media-core path"),
        ("/media/nope", 404, "no such media-core endpoint"),
        ("/media/library/a/b", 404, "no such media-core endpoint"),
        ("/media/library/nope", 404, "no such library item"),
    ] {
        let reply = get(running.address, target).await;
        assert_eq!(reply.status(), status, "{target}");
        assert_eq!(reply.json()["error"]["code"], "NOT_FOUND", "{target}");
        assert_eq!(reply.json()["error"]["message"], message, "{target}");
    }
    // Path parts are unquoted after the split.
    let item = get(running.address, "/media/library/ntld%2D1968").await;
    assert_eq!(item.status(), 200);
    assert_eq!(item.json()["meta"]["id"], "ntld-1968");
    assert_eq!(item.json()["streams"][0]["identity"], "library:ntld-1968:0");
    stop(running).await;
}

/// Every subtitle route is the subtitle service's: none is refused as
/// unimplemented, and each answers by the service's own rule.
#[tokio::test(flavor = "multi_thread")]
async fn subtitle_routes_are_answered_by_the_subtitle_service() {
    let running = start("subtitles").await;
    for (target, status, code) in [
        ("/media/subtitles/sync/job", 404, Some("NOT_FOUND")),
        ("/media/subtitles/file/key.srt", 404, Some("NOT_FOUND")),
        ("/media/subtitles/providers", 200, None),
    ] {
        let reply = get(running.address, target).await;
        assert_eq!(reply.status(), status, "{target}");
        assert_eq!(reply.json()["error"]["code"].as_str(), code, "{target}");
    }
    // Unconfigured, it is listed and says so; no credential is in it.
    let providers = get(running.address, "/media/subtitles/providers")
        .await
        .json();
    assert_eq!(
        providers["providers"]["opensubtitles_com"]["configured"],
        false
    );
    // The addons are asked; none is installed, so none answers.
    let listed = get(running.address, "/media/subtitles/movie/tt1").await;
    assert_ne!(listed.json()["error"]["code"], "NOT_IMPLEMENTED");
    for (target, status, code) in [
        ("/media/subtitles/prepare", 400, "INVALID_REQUEST"),
        ("/media/subtitles/load", 404, "NOT_FOUND"),
        ("/media/subtitles/sync", 404, "NOT_FOUND"),
    ] {
        let reply = post(running.address, target, b"{}").await;
        assert_eq!(reply.status(), status, "{target}");
        assert_eq!(reply.json()["error"]["code"], code, "{target}");
    }
    stop(running).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_closes_the_listener_and_returns() {
    let running = start("stop").await;
    let address = running.address;
    assert_eq!(get(address, "/media").await.status(), 200);
    stop(running).await;
    assert!(
        TcpStream::connect(address).is_err(),
        "the port still accepts after a stop"
    );
}

// ------------------------------------------------- body limit, every framing
//
// The 256 KiB limit holds however the body is framed: a declared
// Content-Length above it is refused before a byte is read, and a chunked
// body is counted frame by frame as it arrives. A body over the limit, or one
// that never arrives whole, does not reach the dispatcher, and the
// connection it came on is closed.

const LIMIT: usize = 262_144;

/// Everything the server writes on one connection until it closes it.
/// `half_close` ends the request side after `raw`, as a client that gives up
/// mid-body does.
async fn exchange_to_close(address: SocketAddr, raw: Vec<u8>, half_close: bool) -> Vec<u8> {
    tokio::task::spawn_blocking(move || {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        // The server may stop reading and close while this is still being
        // written; what it answered is what is checked.
        let _ = stream.write_all(&raw);
        if half_close {
            let _ = stream.shutdown(std::net::Shutdown::Write);
        }
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 65536];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    panic!("the server kept the connection open: {buffer:?}")
                }
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                    panic!("the server kept the connection open: {buffer:?}")
                }
                Err(_) => break,
            }
        }
        buffer
    })
    .await
    .unwrap()
}

fn replies_in(buffer: &[u8]) -> usize {
    buffer.windows(9).filter(|w| w == b"HTTP/1.1 ").count()
}

/// `body` as chunked transfer coding, `size` bytes to a chunk.
fn chunked(body: &[u8], size: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for part in body.chunks(size.max(1)) {
        out.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
        out.extend_from_slice(part);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

fn chunked_request(target: &str, body: &[u8], size: usize) -> Vec<u8> {
    let mut raw =
        format!("POST {target} HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n")
            .into_bytes();
    raw.extend_from_slice(&chunked(body, size));
    raw
}

fn length_request(target: &str, body: &[u8]) -> Vec<u8> {
    let mut raw = format!(
        "POST {target} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    raw.extend_from_slice(body);
    raw
}

/// A JSON object of exactly `size` bytes that is only valid whole: cut short
/// anywhere, it stops being JSON.
fn object_of(size: usize) -> Vec<u8> {
    let mut body = br#"{"pad": ""#.to_vec();
    body.resize(size - 2, b'x');
    body.extend_from_slice(br#""}"#);
    assert_eq!(body.len(), size);
    body
}

/// A JSON array of exactly `size` bytes, equally fragile: whole, it is JSON
/// but not an object.
fn array_of(size: usize) -> Vec<u8> {
    let mut body = br#"[""#.to_vec();
    body.resize(size - 2, b'x');
    body.extend_from_slice(br#""]"#);
    body
}

fn assert_too_large(buffer: &[u8], what: &str) {
    let reply = parse_reply(buffer);
    assert_eq!(reply.status(), 413, "{what}");
    assert_eq!(
        reply.header("Content-Type"),
        Some("application/json"),
        "{what}"
    );
    assert_eq!(reply.header("Connection"), Some("close"), "{what}");
    assert_eq!(
        reply.body, br#"{"error":{"code":"BODY_TOO_LARGE"}}"#,
        "{what}"
    );
    assert_eq!(
        replies_in(buffer),
        1,
        "{what}: one answer, then the connection closes"
    );
}

/// The dispatcher saw the whole body: the at-limit object parses (any byte
/// short and it would be "must be JSON") and is routed; the at-limit array
/// parses and is refused for its type.
fn assert_delivered_whole(object: &[u8], array: &[u8], what: &str) {
    let routed = parse_reply(object);
    assert_eq!(routed.status(), 400, "{what}");
    assert_eq!(routed.json()["error"]["message"], NO_SOURCE, "{what}");
    let typed = parse_reply(array);
    assert_eq!(typed.status(), 400, "{what}");
    assert_eq!(
        typed.json()["error"]["message"],
        "request body must be a JSON object",
        "{what}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_content_length_body_at_the_limit_reaches_the_dispatcher_whole() {
    let running = start("cl-limit").await;
    let object = exchange_to_close(
        running.address,
        with_close(length_request("/media/inspect", &object_of(LIMIT))),
        false,
    )
    .await;
    let array = exchange_to_close(
        running.address,
        with_close(length_request("/media/inspect", &array_of(LIMIT))),
        false,
    )
    .await;
    assert_delivered_whole(&object, &array, "Content-Length");
    stop(running).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chunked_body_at_the_limit_reaches_the_dispatcher_whole() {
    let running = start("chunked-limit").await;
    for size in [LIMIT, 4096, 100] {
        let object = exchange_to_close(
            running.address,
            with_close(chunked_request("/media/inspect", &object_of(LIMIT), size)),
            false,
        )
        .await;
        let array = exchange_to_close(
            running.address,
            with_close(chunked_request("/media/inspect", &array_of(LIMIT), size)),
            false,
        )
        .await;
        assert_delivered_whole(&object, &array, &format!("chunks of {size}"));
    }
    stop(running).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_content_length_body_one_byte_over_is_refused() {
    let running = start("cl-over").await;
    let buffer = exchange_to_close(
        running.address,
        length_request("/media/inspect", &object_of(LIMIT + 1)),
        false,
    )
    .await;
    assert_too_large(&buffer, "Content-Length 262145");
    stop(running).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chunked_body_one_byte_over_is_refused() {
    let running = start("chunked-over").await;
    let buffer = exchange_to_close(
        running.address,
        chunked_request("/media/inspect", &object_of(LIMIT + 1), LIMIT + 1),
        false,
    )
    .await;
    assert_too_large(&buffer, "one chunk of 262145");
    stop(running).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn many_small_chunks_over_the_limit_are_refused() {
    let running = start("chunked-many").await;
    let buffer = exchange_to_close(
        running.address,
        chunked_request("/media/inspect", &object_of(LIMIT + 100), 100),
        false,
    )
    .await;
    assert_too_large(&buffer, "2622 chunks of 100");
    stop(running).await;
}

/// What follows a refused body on the same connection is never read as a
/// request: not the rest of the body, not a pipelined request after it.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_on_the_connection_is_served_after_a_refused_body() {
    let running = start("pipelined").await;
    let next = b"GET /media HTTP/1.1\r\nHost: x\r\n\r\n";
    let mut chunked_then_next = chunked_request("/media/inspect", &object_of(LIMIT + 1), 8192);
    chunked_then_next.extend_from_slice(next);
    let buffer = exchange_to_close(running.address, chunked_then_next, false).await;
    assert_too_large(&buffer, "chunked, then a GET");
    assert!(!String::from_utf8_lossy(&buffer).contains("rk3588_orangepi5_production"));

    let mut length_then_next = length_request("/media/inspect", &object_of(LIMIT + 1));
    length_then_next.extend_from_slice(next);
    let buffer = exchange_to_close(running.address, length_then_next, false).await;
    assert_too_large(&buffer, "Content-Length, then a GET");
    assert!(!String::from_utf8_lossy(&buffer).contains("rk3588_orangepi5_production"));
    stop(running).await;
}

/// Normal bodies, whatever their framing, are what the dispatcher reads.
#[tokio::test(flavor = "multi_thread")]
async fn a_small_chunked_body_is_what_the_dispatcher_reads() {
    let running = start("chunked-small").await;
    let array = exchange_to_close(
        running.address,
        with_close(chunked_request("/media/inspect", b"[1, 2]", 1)),
        false,
    )
    .await;
    assert_eq!(
        parse_reply(&array).json()["error"]["message"],
        "request body must be a JSON object"
    );
    let broken = exchange_to_close(
        running.address,
        with_close(chunked_request("/media/inspect", b"{nope", 2)),
        false,
    )
    .await;
    assert_eq!(
        parse_reply(&broken).json()["error"]["message"],
        "request body must be JSON"
    );
    let object = exchange_to_close(
        running.address,
        with_close(chunked_request("/media/nowhere", b"{\"a\": 1}", 3)),
        false,
    )
    .await;
    assert_eq!(
        parse_reply(&object).json()["error"]["message"],
        "no such media-core endpoint"
    );
    stop(running).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_missing_and_unreadable_bodies() {
    let running = start("empty").await;
    // Empty, however framed, and absent altogether: `{}`, then the route.
    for raw in [
        b"POST /media/inspect HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_vec(),
        b"POST /media/inspect HTTP/1.1\r\nHost: x\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n".to_vec(),
        b"POST /media/inspect HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n".to_vec(),
    ] {
        let reply = parse_reply(&exchange_to_close(running.address, raw.clone(), false).await);
        assert_eq!(reply.status(), 400, "{}", String::from_utf8_lossy(&raw));
        assert_eq!(reply.json()["error"]["message"], NO_SOURCE);
    }
    // Not JSON: the dispatcher's own answer.
    let invalid = parse_reply(
        &exchange_to_close(
            running.address,
            with_close(length_request("/media/inspect", b"{nope")),
            false,
        )
        .await,
    );
    assert_eq!(
        invalid.json()["error"]["message"],
        "request body must be JSON"
    );

    // A body that never arrives whole is not handed on, cut short or not.
    let unreadable =
        json!({"error": {"code": "INVALID_REQUEST", "message": "request body could not be read"}});
    let cut = parse_reply(
        &exchange_to_close(
            running.address,
            b"POST /media/inspect HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\n{\"a\": 1}"
                .to_vec(),
            true,
        )
        .await,
    );
    assert_eq!(cut.status(), 400);
    assert_eq!(cut.json(), unreadable);
    assert_eq!(cut.header("Connection"), Some("close"));
    let cut_chunked = parse_reply(&exchange_to_close(
        running.address,
        b"POST /media/inspect HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n8\r\n{\"a\": 1}\r\n".to_vec(),
        true,
    )
    .await);
    assert_eq!(cut_chunked.status(), 400);
    assert_eq!(cut_chunked.json(), unreadable);
    let malformed = parse_reply(&exchange_to_close(
        running.address,
        b"POST /media/inspect HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n{}\r\n0\r\n\r\n".to_vec(),
        false,
    )
    .await);
    assert_eq!(malformed.status(), 400);
    assert_eq!(malformed.json(), unreadable);
    stop(running).await;
}

/// `Connection: close` added to a request, so a reply is the last thing
/// on its connection.
fn with_close(raw: Vec<u8>) -> Vec<u8> {
    let text_end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let mut out = raw[..text_end].to_vec();
    out.extend_from_slice(b"\r\nConnection: close");
    out.extend_from_slice(&raw[text_end..]);
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn server_shutdown_also_shuts_down_the_core() {
    let running = start("core-shutdown").await;
    let core = Arc::clone(&running.core);
    assert!(!core.is_stopping());
    stop(running).await;
    assert!(core.is_stopping());
    assert_eq!(core.gateway.grants(), 0);
    let reply = core.handle("GET", "/media", None);
    assert_eq!(reply.status, 503);
    assert_eq!(reply.json()["error"]["code"], "WORKER_STOPPING");
}

#[tokio::test(flavor = "multi_thread")]
async fn stalled_relay_is_closed_when_the_server_stops() {
    use std::time::Duration;
    let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", upstream.local_addr().unwrap());
    upstream.set_nonblocking(true).unwrap();
    let upstream_worker = std::thread::spawn(move || {
        let began = std::time::Instant::now();
        let mut socket = loop {
            match upstream.accept() {
                Ok((socket, _)) => break socket,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        began.elapsed() < Duration::from_secs(10),
                        "no relay request"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("{error}"),
            }
        };
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut request = Vec::new();
        let mut block = [0; 1024];
        while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            let n = socket.read(&mut block).unwrap();
            assert!(n > 0);
            request.extend_from_slice(&block[..n]);
        }
        socket.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 4096\r\nConnection: close\r\n\r\nx"
        ).unwrap();
        // Never finish the declared body. Cancellation must close this socket
        // rather than wait for the relay's ordinary 30 second read deadline.
        match socket.read(&mut block) {
            Ok(0) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            other => panic!("upstream remained open: {other:?}"),
        }
    });
    let running = start_with(
        "stalled-relay",
        |config| config.streaming_server_url = origin.clone(),
        |core| {
            core.inspector = Arc::new(|url| {
                let mut info = common::sdr_h264_aac();
                info.source_url = url.into();
                Ok(info)
            });
        },
    )
    .await;
    let source = format!("{origin}/abcdef/0");
    let response = post(
        running.address,
        "/media/session",
        &serde_json::to_vec(&json!({"url": source})).unwrap(),
    )
    .await;
    assert_eq!(response.status(), 201);
    let id = response.json()["sessionId"].as_str().unwrap().to_string();
    let address = running.address;
    let (first_sent, first) = oneshot::channel();
    let client = tokio::task::spawn_blocking(move || {
        let mut socket = TcpStream::connect(address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        write!(
            socket,
            "GET /media/session/{id} HTTP/1.1\r\nHost: local\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut bytes = Vec::new();
        let mut byte = [0; 1];
        while !bytes.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).unwrap();
            bytes.push(byte[0]);
        }
        socket.read_exact(&mut byte).unwrap();
        assert_eq!(byte[0], b'x');
        first_sent.send(()).unwrap();
        let _ = socket.read_to_end(&mut bytes);
    });
    tokio::time::timeout(Duration::from_secs(10), first)
        .await
        .unwrap()
        .unwrap();
    let began = std::time::Instant::now();
    stop(running).await;
    assert!(began.elapsed() < Duration::from_secs(10));
    client.await.unwrap();
    upstream_worker.join().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn stream_capacity_is_reserved_before_relay_open() {
    use mediabox_media_worker::body::Chunks;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    struct Stalled {
        released: Arc<AtomicBool>,
        began: Instant,
        first: bool,
    }

    impl Chunks for Stalled {
        fn next_chunk(&mut self) -> Option<Vec<u8>> {
            if self.first {
                self.first = false;
                return Some(vec![b'x']);
            }
            while !self.released.load(Ordering::Acquire)
                && self.began.elapsed() < Duration::from_secs(10)
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            None
        }
    }

    let released = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let running = start_with(
        "stream-capacity",
        |_| {},
        |core| {
            core.inspector = Arc::new(|url| {
                let mut info = common::sdr_h264_aac();
                info.source_url = url.into();
                Ok(info)
            });
            let calls = Arc::clone(&calls);
            let released = Arc::clone(&released);
            core.relay = Arc::new(move |_, _| {
                calls.fetch_add(1, Ordering::AcqRel);
                Ok((
                    200,
                    vec![("Content-Type".into(), "video/mp4".into())],
                    Box::new(Stalled {
                        released: Arc::clone(&released),
                        began: Instant::now(),
                        first: true,
                    }),
                ))
            });
        },
    )
    .await;
    let source = format!("{}/abcdef/0", running.core.config.streaming_server_url);
    let response = post(
        running.address,
        "/media/session",
        &serde_json::to_vec(&json!({"url": source})).unwrap(),
    )
    .await;
    assert_eq!(response.status(), 201);
    let id = response.json()["sessionId"].as_str().unwrap().to_owned();
    let target = format!("/media/session/{id}");
    let mut clients = Vec::new();
    for _ in 0..8 {
        let target = target.clone();
        let address = running.address;
        clients.push(tokio::task::spawn_blocking(move || {
            let mut socket = TcpStream::connect(address).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(12)))
                .unwrap();
            write!(
                socket,
                "GET {target} HTTP/1.1\r\nHost: local\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut bytes = Vec::new();
            let _ = socket.read_to_end(&mut bytes);
        }));
    }
    let began = Instant::now();
    while calls.load(Ordering::Acquire) < 8 {
        assert!(began.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let status = get(running.address, &format!("/media//session/{id}/%73tatus")).await;
    assert_eq!(status.status(), 200);
    // A ninth read waits for a place instead of being refused, and opens
    // no origin while it waits.
    let ninth = {
        let target = target.clone();
        let address = running.address;
        tokio::task::spawn_blocking(move || {
            let mut socket = TcpStream::connect(address).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            write!(
                socket,
                "GET {target} HTTP/1.1\r\nHost: local\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut head = [0u8; 12];
            socket.read_exact(&mut head).unwrap();
            String::from_utf8_lossy(&head).into_owned()
        })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    let count = calls.load(Ordering::Acquire);
    assert_eq!(count, 8, "a waiting read must not open another origin");
    released.store(true, Ordering::Release);
    assert_eq!(ninth.await.unwrap(), "HTTP/1.1 200");
    for client in clients {
        client.await.unwrap();
    }
    stop(running).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn incomplete_headers_do_not_exhaust_control_admission() {
    use std::time::Duration;
    let running = start("pending-headers").await;
    let address = running.address;
    let sockets = tokio::task::spawn_blocking(move || {
        // More sockets than the entire previous shared connection budget.
        (0..server::MAX_CONNECTIONS + 12)
            .map(|_| TcpStream::connect(address).unwrap())
            .collect::<Vec<_>>()
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let target = format!("/media//session/{}/%73tatus", "f".repeat(32));
    let response = get(address, &target).await;
    assert_eq!(response.status(), 404);
    drop(sockets);
    stop(running).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn incomplete_control_bodies_cannot_block_a_ready_stop() {
    use std::time::Duration;
    let running = start_with(
        "pending-control-bodies",
        |_| {},
        |core| {
            core.inspector = Arc::new(|url| {
                let mut info = common::sdr_h264_aac();
                info.source_url = url.into();
                Ok(info)
            });
        },
    )
    .await;
    let source = format!("{}/abcdef/0", running.core.config.streaming_server_url);
    let response = post(
        running.address,
        "/media/session",
        &serde_json::to_vec(&json!({"url": source})).unwrap(),
    )
    .await;
    assert_eq!(response.status(), 201);
    let id = response.json()["sessionId"].as_str().unwrap().to_owned();
    let address = running.address;
    let target = format!("/media/session/{id}/stop");
    let held_target = target.clone();
    let held = tokio::task::spawn_blocking(move || {
        (0..16)
            .map(|_| {
                let mut socket = TcpStream::connect(address).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                write!(
                    socket,
                    "POST {held_target} HTTP/1.1\r\nHost: local\r\nContent-Length: 2\r\nExpect: 100-continue\r\n\r\n"
                )
                .unwrap();
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") {
                    socket.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                assert!(head.starts_with(b"HTTP/1.1 100"));
                socket
            })
            .collect::<Vec<_>>()
    })
    .await
    .unwrap();
    let status = get(address, &format!("/media/session/{id}/status")).await;
    assert_eq!(status.status(), 200);
    assert_eq!(status.json()["state"], "running");
    let stopped = post(address, &target, b"{}").await;
    assert_eq!(stopped.status(), 200);
    assert_eq!(stopped.json()["stopped"], true);
    drop(held);
    stop(running).await;
}

/// Every ordinary request place taken by plans whose probes are slow -- what
/// the interface leaves behind while someone moves between films -- and then
/// a film opened: it is admitted as stopping one is, not answered 503.
#[tokio::test(flavor = "multi_thread")]
async fn a_film_is_opened_when_plans_hold_every_ordinary_request_place() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    let probing = Arc::new(AtomicUsize::new(0));
    let running = start_with("open-under-plans", |_| {}, {
        let probing = Arc::clone(&probing);
        move |core| {
            core.inspector = Arc::new(move |url| {
                probing.fetch_add(1, Ordering::AcqRel);
                std::thread::sleep(Duration::from_millis(1500));
                let mut info = common::sdr_h264_aac();
                info.source_url = url.into();
                Ok(info)
            });
        }
    })
    .await;
    let source = format!("{}/abcdef/0", running.core.config.streaming_server_url);
    let plans: Vec<_> = (0..server::MAX_REQUESTS)
        .map(|_| {
            let body = serde_json::to_vec(&json!({"url": source})).unwrap();
            let address = running.address;
            tokio::spawn(async move { post(address, "/media/plan", &body).await.status() })
        })
        .collect();
    let began = Instant::now();
    while probing.load(Ordering::Acquire) < 2 {
        assert!(began.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let opened = post(
        running.address,
        "/media/session",
        &serde_json::to_vec(&json!({"url": source})).unwrap(),
    )
    .await;
    assert_eq!(opened.status(), 201, "{}", opened.json());
    for plan in plans {
        assert_eq!(plan.await.unwrap(), 200);
    }
    stop(running).await;
}

/// Four films being opened, each waiting on a slow probe, and a film already
/// playing: its stop and status are answered, not refused for want of a
/// place the openings hold.
#[tokio::test(flavor = "multi_thread")]
async fn openings_waiting_on_probes_leave_a_playing_film_its_stop_and_status() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    let slow = Arc::new(AtomicBool::new(false));
    let running = start_with("open-and-stop", |_| {}, {
        let slow = Arc::clone(&slow);
        move |core| {
            core.inspector = Arc::new(move |url| {
                if slow.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1200));
                }
                let mut info = common::sdr_h264_aac();
                info.source_url = url.into();
                Ok(info)
            });
        }
    })
    .await;
    let source = format!("{}/abcdef/0", running.core.config.streaming_server_url);
    let body = serde_json::to_vec(&json!({"url": source})).unwrap();
    let playing = post(running.address, "/media/session", &body).await;
    assert_eq!(playing.status(), 201);
    let id = playing.json()["sessionId"].as_str().unwrap().to_owned();
    slow.store(true, Ordering::Release);
    let openings: Vec<_> = (0..4)
        .map(|n| {
            let body = serde_json::to_vec(&json!({"url": format!("{source}{n}")})).unwrap();
            let address = running.address;
            tokio::spawn(async move { post(address, "/media/session", &body).await.status() })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let status = get(running.address, &format!("/media/session/{id}/status")).await;
    assert_eq!(status.status(), 200, "{}", status.json());
    let stopped = post(running.address, &format!("/media/session/{id}/stop"), b"{}").await;
    assert_eq!(stopped.status(), 200, "{}", stopped.json());
    for opening in openings {
        assert_ne!(opening.await.unwrap(), 503);
    }
    stop(running).await;
}
