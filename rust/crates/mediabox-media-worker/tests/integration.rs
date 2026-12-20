//! WP-03 integration: the provider's API, addons, the HTTP client, the relay
//! and the worker's own server against local mock upstreams. No request of
//! this file leaves the machine; no real account is used.

mod common;
mod mock;

use common::*;
use flate2::Compression;
use flate2::write::GzEncoder;
use mediabox_media_worker::api::MediaCore;
use mediabox_media_worker::body::collect;
use mediabox_media_worker::config::{Listen, MediaCoreConfig};
use mediabox_media_worker::error::MediaError;
use mediabox_media_worker::http::Access;
use mediabox_media_worker::http::{self, Request};
use mediabox_media_worker::log;
use mediabox_media_worker::proxy::ffmpeg::FFmpegConfig;
use mediabox_media_worker::proxy::relay::{Relay, RelayTimings};
use mediabox_media_worker::security::{LocalPaths, SourcePolicy};
use mediabox_media_worker::server;
use mediabox_media_worker::stremio::addons::AddonClient;
use mediabox_media_worker::stremio::api::{SessionStore, StremioApi};
use mock::{MockServer, film, json_reply, respond, write_head};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const PASSWORD: &str = "pw-never-logged-7f3a";
const AUTH_KEY: &str = "ak-never-logged-91c2";

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("mbmw-{}-integration-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ------------------------------------------------------- the provider's API

/// The account API's three calls this test makes, answered as the real one
/// answers them.
fn account_api() -> MockServer {
    MockServer::start(Arc::new(|request, stream| {
        let body = request.json();
        match request.path() {
            "/login" if body["password"] == PASSWORD => json_reply(
                stream,
                200,
                &json!({"result": {"authKey": AUTH_KEY, "user": {"_id": "u1", "email": "viewer@example.invalid"}}}),
            ),
            "/login" => json_reply(
                stream,
                200,
                &json!({"error": {"message": "Wrong password", "code": 2}}),
            ),
            "/datastorePut" | "/logout" if body["authKey"] == AUTH_KEY => {
                json_reply(stream, 200, &json!({"result": {"success": true}}))
            }
            _ => json_reply(
                stream,
                200,
                &json!({"error": {"message": "session does not exist", "code": 1}}),
            ),
        }
    }))
}

/// Signed in where nothing can be written: the session holds until this
/// process ends, and the store says so.
#[test]
fn a_session_that_cannot_be_written_is_told() {
    let api = account_api();
    let dir = Dir::new("unwritable");
    let path = dir.0.join("stremio-session.json");
    let client = StremioApi::new(&api.origin(), SessionStore::new(Some(path.to_str().unwrap())));
    assert!(client.store.saved());
    // Where the file is to be renamed to is a directory with something in it.
    std::fs::create_dir_all(path.join("taken")).unwrap();
    log::capture(|| {
        client
            .login(Some(&json!("viewer@example.invalid")), Some(&json!(PASSWORD)))
            .unwrap()
    });
    assert_eq!(client.store.get().auth_key.as_deref(), Some(AUTH_KEY), "in force");
    assert!(!client.store.saved());
    std::fs::remove_dir_all(&path).unwrap();
    log::capture(|| client.logout());
    assert!(client.store.saved(), "nobody signed in, and no file that says otherwise");
}

#[test]
fn login_writes_a_0600_session_file_and_logout_removes_it() {
    let api = account_api();
    let dir = Dir::new("login");
    let path = dir.0.join("stremio-session.json");
    let client = StremioApi::new(
        &api.origin(),
        SessionStore::new(Some(path.to_str().unwrap())),
    );
    let (session, lines) = log::capture(|| {
        client
            .login(
                Some(&json!("viewer@example.invalid")),
                Some(&json!(PASSWORD)),
            )
            .unwrap()
    });
    assert_eq!(session.auth_key.as_deref(), Some(AUTH_KEY));
    let written = std::fs::read(&path).unwrap();
    // The reference's fields, as `json.dumps` wrote them.
    assert_eq!(
        String::from_utf8(written).unwrap(),
        format!(
            r#"{{"authKey": "{AUTH_KEY}", "userId": "u1", "email": "viewer@example.invalid"}}"#
        )
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(
        !dir.0.join("stremio-session.tmp").exists(),
        "the atomic write's sibling is renamed away"
    );
    // A new store reads the same session back.
    assert_eq!(
        SessionStore::new(Some(path.to_str().unwrap()))
            .get()
            .auth_key
            .as_deref(),
        Some(AUTH_KEY)
    );

    client.datastore_put(vec![json!({"_id": "tt1"})]).unwrap();
    let put = api
        .seen()
        .into_iter()
        .find(|r| r.path() == "/datastorePut")
        .unwrap();
    assert_eq!(put.json()["changes"], json!([{"_id": "tt1"}]));
    assert_eq!(put.json()["collection"], "libraryItem");

    let ((), logout_lines) = log::capture(|| client.logout());
    assert!(!path.exists(), "logout removes the session file");
    assert_eq!(client.store.get().auth_key, None);
    assert_eq!(api.seen().last().unwrap().path(), "/logout");
    for line in lines.iter().chain(&logout_lines) {
        assert!(
            !line.contains(PASSWORD) && !line.contains(AUTH_KEY),
            "{line}"
        );
    }
}

#[test]
fn a_refused_login_names_neither_the_password_nor_a_key() {
    let api = account_api();
    let client = StremioApi::new(&api.origin(), SessionStore::new(None));
    let (answer, lines) = log::capture(|| {
        client.login(
            Some(&json!("viewer@example.invalid")),
            Some(&json!("wrong-pw-5521")),
        )
    });
    let error = answer.unwrap_err();
    let text = format!("{} {}", error.message, error.as_json());
    assert!(!text.contains("wrong-pw-5521"), "{text}");
    assert!(!lines.join("\n").contains("wrong-pw-5521"));
    assert_eq!(client.store.get().auth_key, None);
}

#[test]
fn the_login_route_never_echoes_the_password() {
    let api = account_api();
    let dir = Dir::new("route");
    let core = MediaCore::new(MediaCoreConfig {
        stremio_api_url: api.origin(),
        streaming_server_url: mock::closed_origin(),
        session_state_path: Some(dir.0.join("s.json").to_string_lossy().into_owned()),
        ..MediaCoreConfig::default()
    })
    .unwrap();
    for password in [PASSWORD, "wrong-pw-5521"] {
        let body =
            serde_json::to_vec(&json!({"email": "viewer@example.invalid", "password": password}))
                .unwrap();
        let (response, lines) = log::capture(|| core.handle("POST", "/media/login", Some(&body)));
        let text = String::from_utf8_lossy(&response.body).into_owned();
        assert!(
            !text.contains(password) && !text.contains(AUTH_KEY),
            "{text}"
        );
        assert!(!lines.join("\n").contains(password));
    }
    core.shutdown();
}

// --------------------------------------------------------------- addons

fn addon_server() -> MockServer {
    MockServer::start(Arc::new(|request, stream| match request.path() {
        "/manifest.json" => json_reply(
            stream,
            200,
            &json!({"id": "org.mock", "name": "Mock", "resources": ["catalog", "meta", "stream"],
                    "types": ["movie"], "idPrefixes": ["tt"],
                    "catalogs": [{"type": "movie", "id": "top", "extra": [{"name": "search"}]}]}),
        ),
        "/catalog/movie/top/search=dune.json" => json_reply(
            stream,
            200,
            &json!({"metas": [{"id": "tt1", "type": "movie", "name": "Dune"}, {"type": "movie"}]}),
        ),
        "/meta/movie/tt1.json" => json_reply(
            stream,
            200,
            &json!({"meta": {"id": "tt1", "type": "movie", "name": "Dune"}}),
        ),
        "/stream/movie/tt1.json" => json_reply(
            stream,
            200,
            &json!({"streams": [{"url": "https://cdn.invalid/a.mkv", "name": "1080p"}, {"infoHash": "a".repeat(40)}]}),
        ),
        "/stream/movie/slow.json" => std::thread::sleep(Duration::from_secs(3)),
        _ => respond(stream, 404, &[("Content-Length", "0".into())], b""),
    }))
}

#[test]
fn an_addon_is_read_over_the_protocol() {
    let server = addon_server();
    let client = AddonClient {
        timeout_seconds: 5.0,
        policy: stand_in(&server),
    };
    let addon = client.manifest(&server.url("/manifest.json")).unwrap();
    assert_eq!(addon.id, "org.mock");
    let found = client
        .catalog(&addon, "movie", "top", &[("search".into(), "dune".into())])
        .unwrap();
    assert_eq!(
        found.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["tt1"]
    );
    assert_eq!(
        client.meta(&addon, "movie", "tt1").unwrap().unwrap().name,
        "Dune"
    );
    assert_eq!(client.streams(&addon, "movie", "tt1").unwrap().len(), 2);
    let missing = client.meta(&addon, "movie", "tt404").unwrap_err();
    assert_eq!(missing.code, "UPSTREAM_FAILED");
    assert_eq!(missing.details.as_ref().unwrap()["status"], 404);
}

#[test]
fn a_silent_addon_times_out_as_an_upstream_failure() {
    let server = addon_server();
    let client = AddonClient {
        timeout_seconds: 0.3,
        policy: stand_in(&server),
    };
    let addon = client.manifest(&server.url("/manifest.json")).unwrap();
    let began = Instant::now();
    let error = client.streams(&addon, "movie", "slow").unwrap_err();
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(
        (error.code.as_str(), error.status),
        ("UPSTREAM_FAILED", 502)
    );
}

// ---------------------------------------------------------- the HTTP client

#[test]
fn error_messages_carry_the_origin_not_the_query() {
    let server = MockServer::start(Arc::new(|_, stream| {
        respond(stream, 500, &[("Content-Length", "0".into())], b"");
    }));
    let error = http::get_json(
        &server.url("/x?token=secret-q-1&authKey=secret-q-2"),
        5.0,
        &public(&server),
    )
    .unwrap_err();
    let text = format!("{} {}", error.message, error.as_json());
    assert!(!text.contains("secret-q"), "{text}");
    assert!(
        text.contains("http://127.0.0.1 returned HTTP 500"),
        "{text}"
    );
}

#[test]
fn a_compressed_body_is_held_to_the_decoded_ceiling() {
    // 8 MiB of zeros, a few kilobytes on the wire: past the 4 MiB ceiling
    // only once decoded.
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&vec![b' '; 8 * 1024 * 1024]).unwrap();
    let bomb = Arc::new(encoder.finish().unwrap());
    assert!(bomb.len() < 64 * 1024);
    let small = {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(br#"{"ok": true}"#).unwrap();
        Arc::new(encoder.finish().unwrap())
    };
    let server = MockServer::start(Arc::new(move |request, stream| {
        let body = if request.path() == "/bomb" {
            &bomb
        } else {
            &small
        };
        respond(
            stream,
            200,
            &[
                ("Content-Encoding", "gzip".into()),
                ("Content-Length", body.len().to_string()),
            ],
            body,
        );
    }));
    assert_eq!(
        http::get_json(&server.url("/small"), 5.0, &public(&server)).unwrap(),
        json!({"ok": true})
    );
    let error = http::get_json(&server.url("/bomb"), 5.0, &public(&server)).unwrap_err();
    assert_eq!(error.code, "UPSTREAM_FAILED");
    assert_eq!(
        error.details.as_ref().unwrap()["limit"],
        http::MAX_JSON_BYTES
    );
}

#[test]
fn redirects_are_followed_by_hand_and_bounded() {
    let server = MockServer::start(Arc::new(|request, stream| {
        let path = request.path().to_string();
        let to = |location: String| {
            (
                302u16,
                vec![("Location", location), ("Content-Length", "0".to_string())],
            )
        };
        let (status, headers) = match path.as_str() {
            "/hop" => to("/end".into()),
            "/ftp" => to("ftp://127.0.0.1/x".into()),
            "/end" => return json_reply(stream, 200, &json!({"arrived": true})),
            other => {
                let n: usize = other.trim_start_matches("/loop").parse().unwrap_or(0);
                to(format!("/loop{}", n + 1))
            }
        };
        respond(stream, status, &headers, b"");
    }));
    assert_eq!(
        http::get_json(&server.url("/hop"), 5.0, &public(&server)).unwrap(),
        json!({"arrived": true})
    );
    assert_eq!(
        http::get_json(&server.url("/ftp"), 5.0, &public(&server))
            .unwrap_err()
            .code,
        "INVALID_REQUEST"
    );
    assert!(http::get_json(&server.url("/loop0"), 5.0, &public(&server)).is_err());
    // The first request and MAX_REDIRECTS hops, then no more.
    let loops = server
        .seen()
        .iter()
        .filter(|r| r.path().starts_with("/loop"))
        .count();
    assert_eq!(loops, http::MAX_REDIRECTS + 1);
    // Not following is the caller's choice: the 302 itself is the answer.
    let unfollowed = http::request(
        &server.url("/hop"),
        &Request {
            allow_redirects: false,
            access: public(&server),
            ..Request::default()
        },
    )
    .unwrap();
    assert_eq!(unfollowed.status, 302);
}

/// TLS is attempted wherever the scheme says so: a plain-HTTP listener
/// behind an `https://` URL is a handshake failure, never a fallback.
#[test]
fn https_is_never_downgraded() {
    let server = MockServer::start(Arc::new(|_, stream| json_reply(stream, 200, &json!({}))));
    let url = format!("https://127.0.0.1:{}/x", server.port);
    assert_eq!(
        http::get_json(
            &url,
            3.0,
            &Access::Public(SourcePolicy {
                allowed_local_origins: [(
                    format!("https://127.0.0.1:{}", server.port),
                    LocalPaths::Any
                )]
                .into(),
                ..SourcePolicy::default()
            })
        )
        .unwrap_err()
        .code,
        "UPSTREAM_FAILED"
    );
}

/// No code path turns certificate verification off: the source names none
/// of the switches reqwest and rustls have for it.
#[test]
fn no_source_file_disables_certificate_verification() {
    fn walk(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    for path in files {
        let text = std::fs::read_to_string(&path).unwrap();
        for switch in [
            "danger_accept_invalid_certs",
            "danger_accept_invalid_hostnames",
            "dangerous()",
            "ServerCertVerifier",
            "tls_built_in_root_certs(false)",
        ] {
            assert!(!text.contains(switch), "{}: {switch}", path.display());
        }
    }
}

// ------------------------------------------------------------- the relay

fn relay_allowing(origin: &str) -> Arc<Relay> {
    let mut relay = Relay::new(SourcePolicy {
        allowed_local_origins: [(origin.to_string(), LocalPaths::Any)].into(),
        resolve_names: false,
        ..SourcePolicy::default()
    });
    relay.timings = RelayTimings {
        retry_delays: vec![0.0, 0.0],
        ..RelayTimings::default()
    };
    Arc::new(relay)
}

fn redirecting(location: String) -> MockServer {
    MockServer::start(Arc::new(move |_, stream| {
        respond(
            stream,
            302,
            &[
                ("Location", location.clone()),
                ("Content-Length", "0".into()),
            ],
            b"",
        );
    }))
}

#[test]
fn a_redirect_into_the_appliance_or_the_metadata_service_is_refused() {
    let elsewhere = MockServer::start(Arc::new(|_, stream| {
        respond(stream, 206, &[("Content-Length", "4".into())], b"leak");
    }));
    for location in [
        "http://169.254.169.254/latest/meta-data/".to_string(),
        elsewhere.url("/secret"),
        "file:///etc/passwd".to_string(),
    ] {
        let source = redirecting(location.clone());
        let relay = relay_allowing(&source.origin());
        let (answer, lines) =
            log::capture(|| relay.relay(&source.url("/film.mkv"), Some("bytes=0-"), 5.0));
        let error = answer.err().unwrap();
        // To the player the source is unreachable; why is in the log, and a
        // refusal is not tried again.
        assert_eq!(
            (error.code.as_str(), error.status),
            ("SOURCE_UNREACHABLE", 502),
            "{location}"
        );
        assert_eq!(source.seen().len(), 1, "{location}");
        if location.starts_with("http") {
            assert!(
                lines.join("\n").contains("which the source policy refuses"),
                "{lines:?}"
            );
        }
    }
    assert!(elsewhere.seen().is_empty(), "a refused hop was still asked");
}

/// A name that validated as public and connects to the loopback: the
/// address actually connected to is checked, not only the one validated.
#[test]
fn a_name_that_rebinds_to_loopback_is_refused_at_connect() {
    let target = MockServer::start(Arc::new(|_, stream| {
        respond(stream, 206, &[("Content-Length", "4".into())], b"leak");
    }));
    let port = target.port;
    let mut relay = Relay::new(SourcePolicy {
        resolve_names: false,
        ..SourcePolicy::default()
    });
    relay.resolve = Arc::new(move |_, _, _, _: &dyn Fn() -> bool| Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]));
    relay.timings = RelayTimings {
        retry_delays: vec![0.0, 0.0],
        ..RelayTimings::default()
    };
    let relay = Arc::new(relay);
    let (answer, lines) =
        log::capture(|| relay.relay(&format!("http://rebind.invalid:{port}/film.mkv"), None, 5.0));
    let error = answer.err().unwrap();
    assert_eq!(error.code, "SOURCE_UNREACHABLE");
    assert!(
        lines
            .join("\n")
            .contains("127.0.0.1: loopback sources are only allowed"),
        "{lines:?}"
    );
    assert!(target.seen().is_empty());
}

/// Serves `film()` by range, as a CDN does.
fn film_server() -> MockServer {
    MockServer::start(Arc::new(|request, stream| {
        let film = film();
        let Some(range) = request.header("range") else {
            respond(
                stream,
                200,
                &[
                    ("Content-Length", film.len().to_string()),
                    ("Accept-Ranges", "bytes".into()),
                ],
                &film,
            );
            return;
        };
        let (start, end) = range.trim_start_matches("bytes=").split_once('-').unwrap();
        let start: usize = start.parse().unwrap();
        let end: usize = if end.is_empty() {
            film.len() - 1
        } else {
            end.parse::<usize>().unwrap().min(film.len() - 1)
        };
        respond(
            stream,
            206,
            &[
                (
                    "Content-Range",
                    format!("bytes {start}-{end}/{}", film.len()),
                ),
                ("Content-Length", (end + 1 - start).to_string()),
            ],
            &film[start..=end],
        );
    }))
}

// -------------------------------------------------- the worker's own server

struct Running {
    address: SocketAddr,
    core: Arc<MediaCore>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<Result<(), mediabox_media_worker::error::MediaError>>,
}

async fn serve(core: MediaCore) -> Running {
    let core = Arc::new(core);
    let listener = server::bind(&Listen {
        address: IpAddr::V4(Ipv4Addr::LOCALHOST),
        scope: None,
        port: 0,
    })
    .unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(server::run(listener, Arc::clone(&core), async move {
        let _ = stopped.await;
    }));
    Running {
        address,
        core,
        stop: Some(stop),
        task,
    }
}

impl Running {
    async fn stop(mut self) {
        self.stop.take().unwrap().send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(15), &mut self.task)
            .await
            .expect("worker shutdown timed out")
            .expect("server task failed")
            .expect("server shutdown failed");
    }
}

/// A core whose streaming server is `upstream` (the one local origin its
/// relay may reach) and whose inspector answers `hdr10_hevc_eac3`, a source
/// played directly.
fn core_over(
    upstream: &str,
    ffmpeg: Option<String>,
    info: fn() -> mediabox_media_worker::inspector::MediaInfo,
) -> MediaCore {
    let mut core = MediaCore::new(MediaCoreConfig {
        streaming_server_url: upstream.to_string(),
        stremio_api_url: mock::closed_origin(),
        base_url: "http://box:8790".into(),
        ffmpeg: FFmpegConfig {
            binary: ffmpeg.unwrap_or_else(|| "/bin/true".into()),
            ..FFmpegConfig::default()
        },
        ..MediaCoreConfig::default()
    })
    .unwrap();
    core.inspector = Arc::new(move |url| {
        let mut found = info();
        found.source_url = url.to_string();
        Ok(found)
    });
    core
}

/// One request; the reply's head, and its body to the end.
fn exchange(address: SocketAddr, raw: String) -> (String, Vec<u8>) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(raw.as_bytes()).unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).unwrap();
    let end = reply.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    (
        String::from_utf8_lossy(&reply[..end]).into_owned(),
        reply[end + 4..].to_vec(),
    )
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.trim().eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}

fn create_session(running: &Running, url: &str) -> String {
    let body = serde_json::to_vec(&json!({"url": url})).unwrap();
    let response = running.core.handle("POST", "/media/session", Some(&body));
    assert_eq!(response.status, 201, "{:?}", response.json());
    response.json()["sessionId"].as_str().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_range_over_the_worker_is_byte_exact_and_says_its_length() {
    let upstream = film_server();
    let running = serve(core_over(&upstream.origin(), None, hdr10_hevc_eac3)).await;
    let id = create_session(&running, &upstream.url(&format!("{FILM}?token=x")));
    let address = running.address;
    for (range, start, end) in [
        ("bytes=1000-1999", 1000usize, 1999usize),
        ("bytes=1023000-", 1_023_000, 1_023_999),
    ] {
        let raw = format!(
            "GET /media/session/{id} HTTP/1.1\r\nHost: x\r\nRange: {range}\r\nConnection: close\r\n\r\n"
        );
        let (head, body) = tokio::task::spawn_blocking(move || exchange(address, raw))
            .await
            .unwrap();
        assert!(head.starts_with("HTTP/1.1 206"), "{head}");
        assert!(body == film()[start..=end], "{range}: {} bytes", body.len());
        // The relayed length reaches the player as the framing: no chunking.
        assert_eq!(header(&head, "transfer-encoding"), None, "{head}");
        assert_eq!(
            header(&head, "content-length").map(|l| l.parse::<usize>().unwrap()),
            Some(body.len()),
            "{head}"
        );
        assert_eq!(
            header(&head, "content-range"),
            Some(format!("bytes {start}-{end}/1024000").as_str()),
            "{head}"
        );
        assert_eq!(header(&head, "content-encoding"), None, "{head}");
    }
    assert_eq!(upstream.ranges(), ["bytes=1000-1999", "bytes=1023000-"]);
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_leaves_mid_film_is_no_longer_counted() {
    let upstream = film_server();
    let running = serve(core_over(&upstream.origin(), None, hdr10_hevc_eac3)).await;
    let id = create_session(&running, &upstream.url(FILM));
    let address = running.address;
    let path = format!("/media/session/{id}");
    tokio::task::spawn_blocking(move || {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .write_all(
                format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes(),
            )
            .unwrap();
        let mut some = [0u8; 4096];
        let read = stream.read(&mut some).unwrap();
        assert!(read > 0);
        // Gone, a megabyte early.
    })
    .await
    .unwrap();
    let began = Instant::now();
    while running.core.sessions.get(&id).unwrap().clients != 0 {
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "the reader was never let go"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    running.stop().await;
}

fn alive(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(status) => {
            status
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                != Some("Z")
        }
        Err(_) => false,
    }
}

/// A transformed session whose reader leaves: the endless producer is held
/// back by the bounded buffer, not read into memory, and is gone with its
/// pipe once the session is stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_transformed_session_leaves_no_process_behind() {
    let dir = Dir::new("ffmpeg");
    let binary = dir.0.join("fake-ffmpeg");
    std::fs::write(&binary, "#!/bin/sh\nexec cat /dev/zero\n").unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let upstream = film_server();
    let running = serve(core_over(
        &upstream.origin(),
        Some(binary.to_string_lossy().into_owned()),
        hdr10_hevc_truehd_atmos,
    ))
    .await;
    let id = create_session(&running, &upstream.url(FILM));
    let address = running.address;
    let path = format!("/media/session/{id}");
    let delivered = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&delivered);
    tokio::task::spawn_blocking(move || {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .write_all(
                format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes(),
            )
            .unwrap();
        let mut buffer = vec![0u8; 64 * 1024];
        for _ in 0..8 {
            counted.fetch_add(stream.read(&mut buffer).unwrap(), Ordering::SeqCst);
        }
        // A slow client: it stops reading and holds the connection.
        std::thread::sleep(Duration::from_millis(500));
    })
    .await
    .unwrap();
    assert!(delivered.load(Ordering::SeqCst) > 0);
    let pid = running.core.sessions.get(&id).unwrap().pid.unwrap();
    assert!(alive(pid));
    let stopped = running
        .core
        .handle("DELETE", &format!("/media/session/{id}"), None)
        .json();
    assert_eq!(stopped["stopped"], true);
    assert!(!alive(pid), "the producer outlived its session");
    let again = running
        .core
        .handle("DELETE", &format!("/media/session/{id}"), None)
        .json();
    assert_eq!(again["stopped"], false);
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn status_and_plan_over_http() {
    let upstream = film_server();
    let running = serve(core_over(&upstream.origin(), None, hdr10_hevc_truehd_atmos)).await;
    let address = running.address;
    let (head, body) = tokio::task::spawn_blocking(move || {
        exchange(
            address,
            "GET /media/status HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n".into(),
        )
    })
    .await
    .unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let status: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status["provider"]["apiReachable"], false);
    assert_eq!(status["library"], json!({"configured": false, "items": 0}));
    let url = upstream.url(FILM);
    let payload = format!(r#"{{"url": "{url}"}}"#);
    let request = format!(
        "POST /media/plan HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len(),
    );
    let (head, body) = tokio::task::spawn_blocking(move || exchange(address, request))
        .await
        .unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let plan: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(plan["playback"]["mode"], "DirectWithAudioTranscode");
    running.stop().await;
}

/// What the relay sends upstream: an identity encoding, so the bytes it
/// passes on are the bytes the Range named.
#[test]
fn the_relay_asks_for_identity_and_refuses_an_encoded_body() {
    let server = MockServer::start(Arc::new(|request, stream| {
        if request.path() == "/encoded" {
            let _ = write_head(
                stream,
                200,
                &[
                    ("Content-Encoding", "gzip".into()),
                    ("Content-Length", "4".into()),
                ],
            );
            let _ = stream.write_all(b"abcd");
            return;
        }
        respond(stream, 200, &[("Content-Length", "4".into())], b"film");
    }));
    let relay = relay_allowing(&server.origin());
    let (_, _, chunks) = relay.relay(&server.url("/plain"), None, 5.0).unwrap();
    assert_eq!(collect(chunks), b"film");
    assert_eq!(server.seen()[0].header("accept-encoding"), Some("identity"));
    let error: MediaError = relay
        .relay(&server.url("/encoded"), None, 5.0)
        .err()
        .unwrap();
    assert_eq!(error.code, "SOURCE_UNAVAILABLE");
}

/// A policy in which the test's loopback server stands in for a public one.
fn stand_in(server: &MockServer) -> SourcePolicy {
    SourcePolicy {
        allowed_local_origins: [(server.origin(), LocalPaths::Any)].into(),
        ..SourcePolicy::default()
    }
}

fn public(server: &MockServer) -> Access {
    Access::Public(stand_in(server))
}

/// A film on the streaming server: the shape the worker builds for a
/// torrent's file, the one path of that origin a source may name.
const FILM: &str = "/5d640678eae57c72c0d096904fd7d7405ece6653/0";
