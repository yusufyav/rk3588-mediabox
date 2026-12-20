//! The relay that hands a remote film to the player: what a seek does when
//! the source stumbles once (`media/tests/test_relay.py`): 17 of 17, test
//! for test.
//!
//! The upstreams are local servers, as in the reference. The reference's
//! relay applied no source policy; this one does, so each test's relay
//! lets its loopback server stand in for a public one
//! (`LocalPaths::Any`) — the policy's own refusals are tested in
//! `integration.rs` and `gateway.rs`.

mod mock;

use mediabox_media_worker::body::{Chunks, collect};
use mediabox_media_worker::error::MediaError;
use mediabox_media_worker::log;
use mediabox_media_worker::proxy::relay::{Relay, RelayTimings};
use mediabox_media_worker::security::{LocalPaths, SourcePolicy};
use mock::{MockServer, film, respond, write_head};
use std::io::Write;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn relay_for(server: &MockServer, timings: RelayTimings) -> Arc<Relay> {
    let mut relay = Relay::new(SourcePolicy {
        allowed_local_origins: [(server.origin(), LocalPaths::Any)].into(),
        ..SourcePolicy::default()
    });
    relay.timings = timings;
    Arc::new(relay)
}

fn quick() -> RelayTimings {
    RelayTimings {
        retry_delays: vec![0.0, 0.0],
        ..RelayTimings::default()
    }
}

type Relayed = (u16, Vec<(String, String)>, Box<dyn Chunks>);

fn relay(
    relay: &Arc<Relay>,
    url: &str,
    range: Option<&str>,
    timeout: f64,
) -> Result<Relayed, MediaError> {
    relay.relay(url, range, timeout)
}

fn warnings(lines: &[String]) -> Vec<&String> {
    lines
        .iter()
        .filter(|line| line.starts_with("WARNING:media.proxy.relay:"))
        .collect()
}

// ------------------------------------------------------------------ Resume

/// Serves the film by range; the first answer promises the whole range and
/// drops the connection after `cut` bytes of it.
fn cutting(cut: Option<usize>, refuse_resume: bool) -> MockServer {
    let count = Arc::new(AtomicUsize::new(0));
    MockServer::start(Arc::new(move |request, stream| {
        let number = count.fetch_add(1, Ordering::SeqCst) + 1;
        let film = film();
        let wanted = request.header("range").unwrap_or("");
        let start: usize = wanted
            .trim_start_matches("bytes=")
            .split('-')
            .next()
            .filter(|s| !s.is_empty())
            .map_or(0, |s| s.parse().unwrap());
        if number > 1 && refuse_resume {
            // Ignores the range: no good for resuming.
            respond(
                stream,
                200,
                &[("Content-Length", film.len().to_string())],
                &film,
            );
            return;
        }
        let body = &film[start..];
        let _ = write_head(
            stream,
            206,
            &[
                (
                    "Content-Range",
                    format!("bytes {start}-{}/{}", film.len() - 1, film.len()),
                ),
                ("Content-Length", body.len().to_string()),
            ],
        );
        match cut {
            Some(cut) if number == 1 => {
                let _ = stream.write_all(&body[..cut]);
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
            _ => {
                let _ = stream.write_all(body);
            }
        }
    }))
}

#[test]
fn test_a_stream_cut_on_the_way_is_picked_up_where_it_stopped() {
    let server = cutting(Some(300_000), false);
    let relay_ = relay_for(&server, quick());
    let ((status, body), lines) = log::capture(|| {
        let (status, _, chunks) = relay(
            &relay_,
            &server.url("/film.mkv"),
            Some("bytes=100000-"),
            30.0,
        )
        .unwrap();
        (status, collect(chunks))
    });
    assert_eq!(status, 206);
    // Every byte promised, in order, from one reply.
    assert!(body == film()[100_000..], "{} bytes", body.len());
    assert_eq!(server.ranges(), ["bytes=100000-", "bytes=400000-"]);
    assert!(warnings(&lines)[0].contains("resuming"), "{lines:?}");
}

#[test]
fn test_a_whole_file_reply_cut_on_the_way_is_picked_up_too() {
    let server = cutting(Some(500_000), false);
    let relay_ = relay_for(&server, quick());
    let (body, lines) = log::capture(|| {
        let (_, _, chunks) = relay(&relay_, &server.url("/film.mkv"), None, 30.0).unwrap();
        collect(chunks)
    });
    assert!(!warnings(&lines).is_empty());
    assert!(body == film());
    assert_eq!(server.ranges(), ["", "bytes=500000-"]);
}

#[test]
fn test_a_resume_the_source_answers_wrongly_ends_the_reply_as_before() {
    let server = cutting(Some(300_000), true);
    let relay_ = relay_for(&server, quick());
    let (body, lines) = log::capture(|| {
        let (_, _, chunks) =
            relay(&relay_, &server.url("/film.mkv"), Some("bytes=0-"), 30.0).unwrap();
        collect(chunks)
    });
    assert!(!warnings(&lines).is_empty());
    // What arrived before the cut, and nothing made up after it.
    assert!(body == film()[..300_000]);
    assert_eq!(server.seen().len(), 2);
}

#[test]
fn test_an_uncut_stream_is_one_request() {
    let server = cutting(None, false);
    let relay_ = relay_for(&server, quick());
    let (_, _, chunks) = relay(&relay_, &server.url("/film.mkv"), Some("bytes=0-"), 30.0).unwrap();
    assert!(collect(chunks) == film());
    assert_eq!(server.seen().len(), 1);
}

// ------------------------------------------------------------ ContentRange

/// A CDN's answer to a one-byte probe: the range is one byte, the length
/// claims the whole 29 GB file, and the connection is held open after it.
fn bogus(content_range: &'static str) -> MockServer {
    MockServer::start(Arc::new(move |_, stream| {
        let _ = write_head(
            stream,
            206,
            &[
                ("Content-Range", content_range.into()),
                ("Content-Length", "29159331995".into()),
            ],
        );
        let _ = stream.write_all(b"\x1a");
        let _ = stream.flush();
        std::thread::sleep(Duration::from_secs(3));
    }))
}

#[test]
fn test_a_206_is_as_long_as_its_range_whatever_its_length_says() {
    let server = bogus("bytes 0-0/29159331995");
    let relay_ = relay_for(&server, quick());
    let started = Instant::now();
    let ((status, headers, body), lines) = log::capture(|| {
        let (status, headers, chunks) =
            relay(&relay_, &server.url("/film.mkv"), Some("bytes=0-0"), 10.0).unwrap();
        (status, headers, collect(chunks))
    });
    // One byte, complete: no resume, no waiting on 29 GB that never come.
    assert_eq!(status, 206);
    assert_eq!(body, b"\x1a");
    assert_eq!(server.ranges(), ["bytes=0-0"]);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!warnings(&lines).is_empty());
    assert!(!lines.join("").contains("resuming"));
    // The player is told the length the range has.
    let passed: Vec<(String, String)> = headers
        .iter()
        .map(|(n, v)| (n.to_lowercase(), v.clone()))
        .collect();
    let get = |name: &str| {
        passed
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(get("content-length"), Some("1"));
    assert_eq!(get("content-range"), Some("bytes 0-0/29159331995"));
}

#[test]
fn test_a_range_that_cannot_be_read_is_never_resumed() {
    let server = bogus("bytes nonsense");
    let relay_ = relay_for(&server, quick());
    let ((status, headers, body), lines) = log::capture(|| {
        let (status, headers, chunks) =
            relay(&relay_, &server.url("/film.mkv"), Some("bytes=0-0"), 1.0).unwrap();
        (status, headers, collect(chunks))
    });
    assert!(!warnings(&lines).is_empty());
    assert_eq!(status, 206);
    // Nothing made up -- at most the byte that came -- and no second request.
    assert!(body.is_empty() || body == b"\x1a");
    assert_eq!(server.ranges(), ["bytes=0-0"]);
    assert!(
        !headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case("content-length"))
    );
}

// ------------------------------------------------------------------- Stall

#[test]
fn test_an_open_the_source_does_not_answer_is_tried_again_within_the_wait() {
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    let server = MockServer::start(Arc::new(move |_, stream| {
        if seen.fetch_add(1, Ordering::SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(1500));
            return;
        }
        respond(
            stream,
            206,
            &[
                ("Content-Range", "bytes 0-3/1000".into()),
                ("Content-Length", "4".into()),
            ],
            b"film",
        );
    }));
    let relay_ = relay_for(
        &server,
        RelayTimings {
            open_timeout: 0.3,
            retry_delays: vec![0.0, 0.0],
            ..RelayTimings::default()
        },
    );
    let url = server.url("/film.mkv?token=secret");
    let began = Instant::now();
    let ((status, body), lines) = log::capture(|| {
        let (status, _, chunks) = relay(&relay_, &url, Some("bytes=0-"), 30.0).unwrap();
        (status, collect(chunks))
    });
    assert_eq!((status, body.as_slice()), (206, b"film".as_slice()));
    // Tried again at the open's own timeout, not the reading one.
    assert!(
        began.elapsed() < Duration::from_millis(1200),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert!(lines.join("").contains("timed out"), "{lines:?}");
    assert!(!lines.join("").contains("secret"));
}

#[test]
fn test_the_tries_fit_in_the_televisions_wait_for_a_first_frame() {
    let timings = RelayTimings::default();
    assert!(timings.open_budget + timings.open_timeout - timings.connect_timeout < 25.0);
}

fn listening() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").unwrap()
}

fn refusing_port() -> u16 {
    listening().local_addr().unwrap().port()
}

fn address(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn bare_relay(
    resolve: impl Fn(&str, u16) -> std::io::Result<Vec<SocketAddr>> + Send + Sync + 'static,
) -> Relay {
    let mut relay = Relay::new(SourcePolicy::default());
    relay.resolve =
        Arc::new(move |host: &str, port: u16, _, _: &dyn Fn() -> bool| resolve(host, port));
    relay
}

fn busy() -> std::io::Error {
    std::io::Error::from_raw_os_error(16)
}

#[test]
fn test_every_address_is_given_a_short_connect_and_each_is_said() {
    let open = listening();
    let open_port = open.local_addr().unwrap().port();
    let refusing = refusing_port();
    let both = vec![address(refusing), address(open_port)];
    let relay = bare_relay(move |_, _| Ok(both.clone()));
    let timeout = Duration::from_millis(500);
    // The test addresses are loopback: the policy is the streaming server's.
    relay
        .connect_blocking("film.example", 443, timeout, true)
        .unwrap();
    relay.remember_resolved("film.example", 443, None);
    let only_refusing = bare_relay(move |_, _| Ok(vec![address(refusing)]));
    let error = only_refusing
        .connect_blocking("film.example", 443, timeout, true)
        .unwrap_err()
        .to_string();
    assert!(error.contains("127.0.0.1: "), "{error}");
    assert!(error.to_lowercase().contains("refused"), "{error}");
}

#[test]
fn test_a_seek_does_not_wait_on_the_name_once_it_has_resolved() {
    let open = listening();
    let port = open.local_addr().unwrap().port();
    let broken = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&broken);
    let relay = bare_relay(move |_, _| {
        if flag.load(Ordering::SeqCst) {
            Err(busy())
        } else {
            Ok(vec![address(port)])
        }
    });
    let timeout = Duration::from_millis(500);
    relay
        .connect_blocking("seek.example", 443, timeout, true)
        .unwrap();
    broken.store(true, Ordering::SeqCst);
    relay
        .connect_blocking("seek.example", 443, timeout, true)
        .unwrap();
}

#[test]
fn test_a_host_that_moved_is_resolved_again_and_a_failure_says_where() {
    let open = listening();
    let now = vec![address(open.local_addr().unwrap().port())];
    let broken = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&broken);
    let answer = now.clone();
    let relay = bare_relay(move |_, _| {
        if flag.load(Ordering::SeqCst) {
            Err(busy())
        } else {
            Ok(answer.clone())
        }
    });
    relay.remember_resolved("moved.example", 443, Some(vec![address(refusing_port())]));
    let timeout = Duration::from_millis(500);
    relay
        .connect_blocking("moved.example", 443, timeout, true)
        .unwrap();
    assert_eq!(relay.resolved("moved.example", 443), Some(now));
    relay.remember_resolved("moved.example", 443, None);
    broken.store(true, Ordering::SeqCst);
    let error = relay
        .connect_blocking("moved.example", 443, timeout, true)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("moved.example did not resolve in"),
        "{error}"
    );
}

// ---------------------------------------------------------------- Redirect

/// A debrid addon's link: `/resolve` redirects to the file, `/file` serves
/// it until `expired` is set.
fn resolver(expired: Arc<AtomicBool>) -> MockServer {
    MockServer::start(Arc::new(move |request, stream| {
        if request.path().starts_with("/resolve") {
            expired.store(false, Ordering::SeqCst);
            respond(
                stream,
                302,
                &[("Location", "/file".into()), ("Content-Length", "0".into())],
                b"",
            );
            return;
        }
        if expired.load(Ordering::SeqCst) {
            respond(stream, 403, &[("Content-Length", "0".into())], b"");
            return;
        }
        let range = request.header("range").unwrap_or("bytes=0-");
        let start: usize = range[6..].split('-').next().unwrap().parse().unwrap();
        let film = film();
        let body = &film[start..start + 4];
        respond(
            stream,
            206,
            &[
                (
                    "Content-Range",
                    format!("bytes {start}-{}/{}", start + 3, film.len()),
                ),
                ("Content-Length", body.len().to_string()),
            ],
            body,
        );
    }))
}

fn read(relay_: &Arc<Relay>, url: &str, start: usize) -> Vec<u8> {
    let (status, _, chunks) = relay(
        relay_,
        url,
        Some(&format!("bytes={start}-{}", start + 3)),
        30.0,
    )
    .unwrap();
    assert_eq!(status, 206);
    collect(chunks)
}

fn hits(server: &MockServer) -> Vec<String> {
    server.seen().iter().map(|r| r.path().to_string()).collect()
}

#[test]
fn test_a_seek_goes_where_the_link_led_not_through_the_resolver_again() {
    let server = resolver(Arc::default());
    let relay_ = relay_for(&server, quick());
    let url = server.url("/resolve?token=secret");
    assert_eq!(read(&relay_, &url, 0), film()[0..4]);
    assert_eq!(read(&relay_, &url, 5000), film()[5000..5004]);
    assert_eq!(read(&relay_, &url, 9000), film()[9000..9004]);
    assert_eq!(hits(&server), ["/resolve", "/file", "/file", "/file"]);
}

#[test]
fn test_an_expired_link_is_asked_for_again_once() {
    let expired = Arc::new(AtomicBool::new(false));
    let server = resolver(Arc::clone(&expired));
    let relay_ = relay_for(&server, quick());
    let url = server.url("/resolve?token=secret");
    read(&relay_, &url, 0);
    expired.store(true, Ordering::SeqCst);
    let (body, lines) = log::capture(|| read(&relay_, &url, 7000));
    assert_eq!(body, film()[7000..7004]);
    assert!(!warnings(&lines).is_empty());
    assert_eq!(
        hits(&server),
        ["/resolve", "/file", "/file", "/resolve", "/file"]
    );
    assert!(!lines.join("").contains("secret"));
}

// ------------------------------------------------------------------- Relay

/// Answers the status codes in `failures` first, then 206.
fn source(failures: Vec<u16>) -> MockServer {
    let failures = Arc::new(Mutex::new(failures));
    MockServer::start(Arc::new(move |_, stream| {
        let next = {
            let mut failures = failures.lock().unwrap();
            (!failures.is_empty()).then(|| failures.remove(0))
        };
        if let Some(code) = next {
            respond(stream, code, &[("Content-Length", "0".into())], b"");
            return;
        }
        respond(
            stream,
            206,
            &[
                ("Content-Range", "bytes 100-103/1000".into()),
                ("Content-Length", "4".into()),
            ],
            b"film",
        );
    }))
}

#[test]
fn test_a_seek_the_source_fails_once_is_answered_by_the_next_try() {
    let server = source(vec![503]);
    let relay_ = relay_for(&server, quick());
    let url = server.url("/film.mkv?token=secret");
    let ((status, body), lines) = log::capture(|| {
        let (status, _, chunks) = relay(&relay_, &url, Some("bytes=100-"), 30.0).unwrap();
        (status, collect(chunks))
    });
    assert_eq!(status, 206);
    assert_eq!(body, b"film");
    assert_eq!(server.ranges(), ["bytes=100-", "bytes=100-"]);
    // Why it stumbled is said, and the account token is not.
    assert!(warnings(&lines)[0].contains("503"));
    assert!(!lines.join("").contains("secret"));
}

#[test]
fn test_a_source_that_stays_down_is_a_502_after_the_retries() {
    let server = source(vec![503, 502, 504]);
    let relay_ = relay_for(&server, quick());
    let (answer, lines) = log::capture(|| {
        relay(
            &relay_,
            &server.url("/film.mkv?token=secret"),
            Some("bytes=100-"),
            30.0,
        )
    });
    assert!(!warnings(&lines).is_empty());
    let error = answer.err().unwrap();
    assert_eq!(error.status, 502);
    assert!(!error.message.contains("secret"), "{}", error.message);
    assert_eq!(server.seen().len(), 3);
}

#[test]
fn test_the_sources_own_refusal_is_passed_on_without_retrying() {
    let server = source(vec![416]);
    let relay_ = relay_for(&server, quick());
    let error = relay(
        &relay_,
        &server.url("/film.mkv?token=secret"),
        Some("bytes=5000-"),
        30.0,
    )
    .err()
    .unwrap();
    assert_eq!(error.status, 416);
    assert_eq!(server.seen().len(), 1);
}

#[test]
fn test_a_wrong_request_is_not_retried() {
    let server = source(vec![403]);
    let relay_ = relay_for(&server, quick());
    let (answer, lines) = log::capture(|| {
        relay(
            &relay_,
            &server.url("/film.mkv?token=secret"),
            Some("bytes=100-"),
            30.0,
        )
    });
    assert!(!warnings(&lines).is_empty());
    assert_eq!(answer.err().unwrap().status, 502);
    assert_eq!(server.seen().len(), 1);
}
