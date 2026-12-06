//! The independent reviews' negative tests, kept as
//! regression tests, with the fixes' own (CR-04, CR-07, CR-10).
//! CR-03 calls `get_addon_json`: hedging is opted into by addon requests
//! only (CR-05), and `get_json` no longer hedges.

use mediabox_media_worker::{
    api::MediaCore,
    config::MediaCoreConfig,
    error::MediaError,
    stremio::{
        adapter::{Account, AddonSource, HeadlessStremio, StremioConfig},
        addons::{parse_manifest, parse_stream},
        models::{Addon, Stream},
    },
};
use serde_json::json;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

struct EmptyAccount;
impl Account for EmptyAccount {}
mod regressions {
    use super::*;
    use mediabox_media_worker::{
        http::{self, Access},
        security::{LocalPaths, SourcePolicy},
    };
    use std::{
        io::{BufRead, BufReader, Write},
        net::{TcpListener, TcpStream},
        sync::mpsc,
    };

    /// A connection, or the test fails within four seconds: a mock never
    /// waits without end for a request the client did not make.
    pub(super) fn accept_within(listener: &TcpListener, stage: &str) -> TcpStream {
        let limit = Instant::now() + Duration::from_secs(4);
        listener.set_nonblocking(true).unwrap();
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    return stream;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < limit, "mock timed out waiting for {stage}");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("mock accept failed at {stage}: {e}"),
            }
        }
    }

    fn read_request(connection: &TcpStream) {
        connection
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(connection);
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
        }
    }
    fn respond(mut connection: TcpStream, status: &str, body: &str) {
        let _ = write!(
            connection,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
    fn fixture() -> (TcpListener, String, SourcePolicy) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let source_policy = SourcePolicy {
            allowed_local_origins: [(origin.clone(), LocalPaths::Any)].into_iter().collect(),
            ..SourcePolicy::default()
        };
        (listener, origin, source_policy)
    }

    #[test]
    fn hedge_should_keep_a_viable_original_when_the_duplicate_returns_503() {
        let (listener, origin, policy) = fixture();
        let server = std::thread::spawn(move || {
            let primary = accept_within(&listener, "original");
            read_request(&primary);
            let hedge = accept_within(&listener, "duplicate");
            read_request(&hedge);
            respond(hedge, "503 Service Unavailable", r#"{"error":"busy"}"#);
            std::thread::sleep(Duration::from_millis(250));
            respond(
                primary,
                "200 OK",
                r#"{"metas":[{"id":"tt1","name":"Recovered"}]}"#,
            );
        });
        let answer = http::get_addon_json(
            &format!("{origin}/catalog/movie/top.json"),
            4.0,
            &Access::Public(policy),
        );
        server.join().unwrap();
        assert!(answer.is_ok(), "valid original discarded: {answer:?}");
    }

    #[test]
    fn incomplete_catalogue_should_leave_the_next_request_free_to_recover() {
        let (listener, origin, source_policy) = fixture();
        let (seen, received) = mpsc::channel();
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut count = 0;
            while Instant::now() < deadline {
                if let Ok((connection, _)) = listener.accept() {
                    connection.set_nonblocking(false).unwrap();
                    read_request(&connection);
                    count += 1;
                    if count == 1 {
                        respond(
                            connection,
                            "200 OK",
                            r#"{"error":"temporarily incomplete"}"#,
                        );
                    } else {
                        respond(
                            connection,
                            "200 OK",
                            r#"{"metas":[{"id":"tt1","name":"Recovered","type":"movie"}]}"#,
                        );
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            seen.send(count).unwrap();
        });
        let adapter = HeadlessStremio::new(&StremioConfig {
            source_policy,
            ..StremioConfig::default()
        });
        let manifest = json!({"id":"demo","name":"Demo","types":["movie"],"resources":["catalog"],
            "catalogs":[{"type":"movie","id":"top","name":"Top"}]});
        adapter.set_addons(vec![parse_manifest(
            &format!("{origin}/manifest.json"),
            manifest.as_object().unwrap(),
        )]);
        let first = adapter.catalog("movie", "top", Some("demo"), &[], Some(20));
        let second = adapter.catalog("movie", "top", Some("demo"), &[], None);
        let requests = received.recv().unwrap();
        server.join().unwrap();
        assert!(
            first.is_err() && second.as_ref().is_ok_and(|items| items.len() == 1) && requests == 2,
            "first={first:?}, second={second:?}, real requests={requests}"
        );
    }
}

#[test]
fn previous_accounts_inflight_collection_must_not_replace_the_new_collection() {
    use serde_json::{Map, Value};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Mutex, mpsc};
    struct SwitchingAccount {
        signed_in: AtomicBool,
        started: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl Account for SwitchingAccount {
        fn logout(&self) {
            self.signed_in.store(false, Ordering::SeqCst);
        }
        fn addon_collection(&self) -> Result<Vec<Map<String, Value>>, MediaError> {
            let previous = self.signed_in.load(Ordering::SeqCst);
            if previous {
                self.started.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap();
            }
            let id = if previous { "previous" } else { "current" };
            let addon = json!({"transportUrl":format!("https://{id}.example.invalid/manifest.json"),
                "manifest":{"id":id,"name":id,"types":["movie"],"resources":["catalog"],
                    "catalogs":[{"type":"movie","id":"top"}]}});
            Ok(vec![addon.as_object().unwrap().clone()])
        }
    }
    let (started, waiting) = mpsc::channel();
    let (finish, release) = mpsc::channel();
    let mut adapter = HeadlessStremio::new(&StremioConfig {
        streaming_server_url: "http://127.0.0.1:9".to_string(),
        ..StremioConfig::default()
    });
    adapter.api = Arc::new(SwitchingAccount {
        signed_in: AtomicBool::new(true),
        started,
        release: Mutex::new(release),
    });
    let adapter = Arc::new(adapter);
    let old = adapter.clone();
    let old_query = std::thread::spawn(move || old.addons(false).unwrap());
    waiting.recv_timeout(Duration::from_secs(3)).unwrap();
    adapter.logout().unwrap();
    assert_eq!(adapter.addons(false).unwrap()[0].id, "current");
    finish.send(()).unwrap();
    assert_eq!(old_query.join().unwrap()[0].id, "previous");
    let plan = adapter.home_catalogs(&[]).unwrap();
    // `addonId` names the installation (`id#mark`): its manifest id first.
    assert_eq!(
        addon_base(&plan[0]["addonId"]),
        "current",
        "a completed old collection contaminated the current plan"
    );
}

#[test]
fn a_poll_started_just_before_the_query_deadline_must_stop_at_it() {
    use std::sync::{Condvar, Mutex};
    #[derive(Default)]
    struct Blocking(Mutex<bool>, Condvar);
    impl AddonSource for Blocking {
        fn streams(&self, _: &Addon, _: &str, _: &str) -> Result<Vec<Stream>, MediaError> {
            let guard = self.0.lock().unwrap();
            drop(
                self.1
                    .wait_timeout_while(guard, Duration::from_secs(3), |v| !*v)
                    .unwrap(),
            );
            Ok(Vec::new())
        }
    }
    let shifted = Arc::new(Mutex::new(None::<Instant>));
    let clock = shifted.clone();
    let mut adapter = HeadlessStremio::with_clock(
        &StremioConfig::default(),
        Arc::new(move || {
            clock
                .lock()
                .unwrap()
                .map_or(1000., |instant| 1019.8 + instant.elapsed().as_secs_f64())
        }),
    );
    adapter.timings.stream_first_reply = 0.02;
    adapter.timings.stream_deadline = 0.8;
    adapter.api = Arc::new(EmptyAccount);
    let provider = Arc::new(Blocking::default());
    adapter.addons_client = provider.clone();
    let manifest = json!({"id":"late","name":"Late","types":["movie"],"resources":["stream"]});
    adapter.set_addons(vec![parse_manifest(
        "https://late.example.invalid/manifest.json",
        manifest.as_object().unwrap(),
    )]);
    let initial = adapter
        .stream_query("movie", "tt1", None, Some("query"))
        .unwrap();
    assert_eq!(initial.loading, ["late"]);
    *shifted.lock().unwrap() = Some(Instant::now());
    let reply = adapter
        .stream_query("movie", "tt1", None, Some("query"))
        .unwrap();
    *provider.0.lock().unwrap() = true;
    provider.1.notify_all();
    assert!(reply.complete);
    assert!(
        reply.elapsed < 20.35,
        "worker returned its terminal response at {:.3}s",
        reply.elapsed
    );
}

#[test]
fn local_streaming_subtitle_hash_should_not_hedge() {
    use mediabox_media_worker::stremio::server::StreamingServer;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };
    let listening = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listening.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut primary = regressions::accept_within(&listening, "hash read");
        assert!(read_http_head(&primary).starts_with("GET /opensubHash?"));
        listening.set_nonblocking(true).unwrap();
        let began = Instant::now();
        let mut seen = 1;
        while began.elapsed() < Duration::from_millis(2700) {
            if let Ok((mut second, _)) = listening.accept() {
                second.set_nonblocking(false).unwrap();
                second
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                assert!(read_http_head(&second).starts_with("GET /opensubHash?"));
                seen += 1;
                send_hash(&mut second);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        send_hash(&mut primary);
        seen
    });
    fn read_http_head(stream: &std::net::TcpStream) -> String {
        let mut reader = BufReader::new(stream);
        let mut request = String::new();
        reader.read_line(&mut request).unwrap();
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
        }
        request
    }
    fn send_hash(stream: &mut std::net::TcpStream) {
        let payload = r#"{"result":{"hash":"aabb","size":1234}}"#;
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
    }
    let got = StreamingServer::new(&origin)
        .opensub_hash("https://video.example.invalid/m.mp4")
        .unwrap();
    assert_eq!(got, Some(("aabb".to_owned(), 1234)));
    assert_eq!(server.join().unwrap(), 1, "hash read was requested twice");
}

#[test]
fn cr04_an_answer_after_the_budget_stays_a_timeout() {
    use std::sync::Mutex;
    let now = Arc::new(Mutex::new(1000.0f64));
    let clock = now.clone();
    let mut adapter = HeadlessStremio::with_clock(
        &StremioConfig::default(),
        Arc::new(move || *clock.lock().unwrap()),
    );
    adapter.timings.stream_first_reply = 0.02;
    adapter.timings.stream_deadline = 0.02;
    adapter.api = Arc::new(EmptyAccount);
    struct Slow(Arc<Mutex<f64>>);
    impl AddonSource for Slow {
        fn streams(&self, addon: &Addon, _: &str, _: &str) -> Result<Vec<Stream>, MediaError> {
            // Answers after the query's budget has run out.
            std::thread::sleep(Duration::from_millis(100));
            *self.0.lock().unwrap() = 1025.0;
            let stream = json!({"name": "x", "url": "https://cdn.example.invalid/x.mkv"});
            Ok(vec![parse_stream(
                stream.as_object().unwrap(),
                Some(&addon.id),
            )])
        }
    }
    adapter.addons_client = Arc::new(Slow(now.clone()));
    let manifest = json!({"id":"late","name":"Late","types":["movie"],"resources":["stream"]});
    adapter.set_addons(vec![parse_manifest(
        "https://late.example.invalid/manifest.json",
        manifest.as_object().unwrap(),
    )]);
    let first = adapter
        .stream_query("movie", "tt1", None, Some("q"))
        .unwrap();
    assert_eq!(first.loading, ["late"]);
    std::thread::sleep(Duration::from_millis(300));
    let after = adapter
        .stream_query("movie", "tt1", None, Some("q"))
        .unwrap();
    assert!(after.complete);
    assert!(
        after.streams.is_empty(),
        "an answer past the budget is not taken back"
    );
    assert_eq!(after.addons[0]["state"], "timeout");
}

#[test]
fn cr07_two_first_polls_of_one_query_share_one_request_per_addon() {
    #[derive(Default)]
    struct Counting(AtomicUsize);
    impl AddonSource for Counting {
        fn streams(&self, addon: &Addon, _: &str, _: &str) -> Result<Vec<Stream>, MediaError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(30));
            let stream = json!({"name": "x", "url": "https://cdn.example.invalid/x.mkv"});
            Ok(vec![parse_stream(
                stream.as_object().unwrap(),
                Some(&addon.id),
            )])
        }
    }
    let mut adapter = HeadlessStremio::new(&StremioConfig::default());
    adapter.api = Arc::new(EmptyAccount);
    let provider = Arc::new(Counting::default());
    adapter.addons_client = provider.clone();
    let manifest = json!({"id":"a","name":"A","types":["movie"],"resources":["stream"]});
    adapter.set_addons(vec![parse_manifest(
        "https://a.example.invalid/manifest.json",
        manifest.as_object().unwrap(),
    )]);
    let adapter = Arc::new(adapter);
    let polls: Vec<_> = (0..8)
        .map(|_| {
            let adapter = adapter.clone();
            std::thread::spawn(move || {
                adapter
                    .stream_query("movie", "tt1", None, Some("q"))
                    .unwrap()
            })
        })
        .collect();
    for poll in polls {
        let listing = poll.join().unwrap();
        assert!(listing.loading.is_empty() || listing.streams.is_empty());
    }
    let last = adapter
        .stream_query("movie", "tt1", None, Some("q"))
        .unwrap();
    assert_eq!(last.streams.len(), 1);
    assert_eq!(
        provider.0.load(Ordering::SeqCst),
        1,
        "one request for the addon"
    );
}

#[test]
fn cr10_concurrent_misses_of_one_page_make_one_request_and_an_empty_extra_is_no_extra() {
    use mediabox_media_worker::stremio::models::MetaPreview;
    #[derive(Default)]
    struct Pages(AtomicUsize);
    impl AddonSource for Pages {
        fn catalog(
            &self,
            _: &Addon,
            _: &str,
            _: &str,
            _: &[(String, String)],
        ) -> Result<Vec<MetaPreview>, MediaError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(50));
            Ok(vec![MetaPreview {
                id: "tt1".into(),
                ..MetaPreview::default()
            }])
        }
    }
    let mut adapter = HeadlessStremio::new(&StremioConfig::default());
    adapter.api = Arc::new(EmptyAccount);
    let provider = Arc::new(Pages::default());
    adapter.addons_client = provider.clone();
    let manifest = json!({"id":"demo","name":"Demo","types":["movie"],"resources":["catalog"],
        "catalogs":[{"type":"movie","id":"top","name":"Top"}]});
    adapter.set_addons(vec![parse_manifest(
        "https://demo.example.invalid/manifest.json",
        manifest.as_object().unwrap(),
    )]);
    let adapter = Arc::new(adapter);
    let askers: Vec<_> = (0..6)
        .map(|_| {
            let adapter = adapter.clone();
            std::thread::spawn(move || {
                adapter
                    .catalog("movie", "top", Some("demo"), &[], None)
                    .unwrap()
            })
        })
        .collect();
    for asker in askers {
        assert_eq!(asker.join().unwrap().len(), 1);
    }
    assert_eq!(
        provider.0.load(Ordering::SeqCst),
        1,
        "one request for six askers"
    );
    let empty = [("genre".to_string(), String::new())];
    adapter
        .catalog("movie", "top", Some("demo"), &empty, None)
        .unwrap();
    assert_eq!(
        provider.0.load(Ordering::SeqCst),
        1,
        "an empty extra is the same page"
    );
}

#[test]
fn cr01_signing_out_drops_the_previous_accounts_catalogue_pages() {
    use mediabox_media_worker::stremio::models::MetaPreview;
    #[derive(Default)]
    struct Pages(AtomicUsize);
    impl AddonSource for Pages {
        fn catalog(
            &self,
            _: &Addon,
            _: &str,
            _: &str,
            _: &[(String, String)],
        ) -> Result<Vec<MetaPreview>, MediaError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(vec![MetaPreview {
                id: "tt1".into(),
                ..MetaPreview::default()
            }])
        }
    }
    let mut adapter = HeadlessStremio::new(&StremioConfig::default());
    adapter.api = Arc::new(EmptyAccount);
    let provider = Arc::new(Pages::default());
    adapter.addons_client = provider.clone();
    let manifest = json!({"id":"demo","name":"Demo","types":["movie"],"resources":["catalog"],
        "catalogs":[{"type":"movie","id":"top","name":"Top"}]});
    let install = |adapter: &HeadlessStremio| {
        adapter.set_addons(vec![parse_manifest(
            "https://demo.example.invalid/manifest.json",
            manifest.as_object().unwrap(),
        )])
    };
    install(&adapter);
    adapter
        .catalog("movie", "top", Some("demo"), &[], None)
        .unwrap();
    adapter.invalidate_addons();
    install(&adapter);
    adapter
        .catalog("movie", "top", Some("demo"), &[], None)
        .unwrap();
    assert_eq!(
        provider.0.load(Ordering::SeqCst),
        2,
        "the new account's page is asked afresh"
    );
}

// The independent closing review's tests (CR-01, CR-03, CR-05). The
// active-connection mock answers requests as they come and counts the most
// held at once: a bounded client never has six live at a time.
mod final_contract {
    use super::*;
    use mediabox_media_worker::{
        http::{self, Access},
        security::{LocalPaths, SourcePolicy},
    };
    use std::{
        io::{BufRead, BufReader, Write},
        net::{TcpListener, TcpStream},
    };

    fn mock() -> (TcpListener, String, SourcePolicy) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let policy = SourcePolicy {
            allowed_local_origins: [(origin.clone(), LocalPaths::Any)].into_iter().collect(),
            ..SourcePolicy::default()
        };
        (listener, origin, policy)
    }

    fn request_head(listener: &TcpListener, stage: &str) -> (TcpStream, String) {
        let stream = super::regressions::accept_within(listener, stage);
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        let mut head = String::new();
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            head.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        drop(reader);
        (stream, head)
    }

    fn race(duplicate: &str) -> Result<serde_json::Value, MediaError> {
        let (listener, origin, policy) = mock();
        let duplicate = duplicate.to_string();
        let server = std::thread::spawn(move || {
            let (mut primary, _) = request_head(&listener, "original");
            let (mut hedge, _) = request_head(&listener, "duplicate");
            hedge.write_all(duplicate.as_bytes()).unwrap();
            drop(hedge);
            std::thread::sleep(Duration::from_millis(220));
            let body = r#"{"metas":[{"id":"tt1","name":"Ready"}]}"#;
            let _ = write!(
                primary,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        });
        let result = http::get_addon_json(
            &format!("{origin}/catalog/movie/top.json"),
            4.0,
            &Access::Public(policy),
        );
        server.join().unwrap();
        result
    }

    #[test]
    fn http_404_with_json_must_not_defeat_200() {
        let answer =
            race("HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
        assert_eq!(answer.unwrap()["metas"][0]["id"], "tt1");
    }
    #[test]
    fn empty_redirect_without_location_must_not_defeat_200() {
        let answer = race("HTTP/1.1 302 Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        assert_eq!(answer.unwrap()["metas"][0]["id"], "tt1");
    }
    /// An ended redirect is no success whatever its body parses as, and no
    /// status but 2xx is one either.
    #[test]
    fn no_ended_redirect_or_answer_without_json_defeats_200() {
        for duplicate in [
            "HTTP/1.1 302 Found\r\nContent-Length: 30\r\nConnection: close\r\n\r\n{\"error\":\"No redirect target\"}",
            "HTTP/1.1 301 Moved Permanently\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            "HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
        ] {
            let answer = race(duplicate);
            assert_eq!(answer.unwrap()["metas"][0]["id"], "tt1", "{duplicate}");
        }
    }

    /// The same rule ends an unhedged JSON read: a redirect it could not
    /// follow is an error carrying its status, not the redirect's body.
    #[test]
    fn a_terminal_redirect_is_not_a_json_answer() {
        let (listener, origin, policy) = mock();
        let server = std::thread::spawn(move || {
            let (mut only, _) = request_head(&listener, "only");
            only.write_all(
                b"HTTP/1.1 302 Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            )
            .unwrap();
        });
        let answer = http::get_json(&format!("{origin}/settings"), 4.0, &Access::Public(policy));
        server.join().unwrap();
        let error = answer.unwrap_err();
        assert_eq!(
            error.details.as_ref().and_then(|d| d["status"].as_u64()),
            Some(302),
            "{error:?}"
        );
    }

    #[test]
    fn malformed_json_does_not_defeat_200() {
        let answer = race("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{");
        assert_eq!(answer.unwrap()["metas"][0]["id"], "tt1");
    }
    #[test]
    fn truncated_body_does_not_defeat_200() {
        let answer = race("HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\n{}");
        assert_eq!(answer.unwrap()["metas"][0]["id"], "tt1");
    }
    #[test]
    fn active_connections_to_one_origin_must_be_bounded() {
        let (listener, origin, policy) = mock();
        let answerers = std::thread::spawn(move || {
            // Hold every request that arrives until none has arrived for
            // 500 ms; then answer the held ones. The most held at once is
            // the number of live requests the client had to the origin.
            // (Adapted: the original waited for six at once, which a bounded
            // client never sends, so its accept timed out and panicked.)
            listener.set_nonblocking(true).unwrap();
            let limit = Instant::now() + Duration::from_secs(10);
            let (mut held, mut served, mut active) = (Vec::new(), 0, 0);
            let mut quiet = Instant::now();
            while served < 6 {
                assert!(
                    Instant::now() < limit,
                    "mock timed out with {served} answered"
                );
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut reader = BufReader::new(&stream);
                        loop {
                            let mut line = String::new();
                            assert!(reader.read_line(&mut line).unwrap() > 0);
                            if line == "\r\n" {
                                break;
                            }
                        }
                        drop(reader);
                        held.push(stream);
                        active = active.max(held.len());
                        quiet = Instant::now();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if !held.is_empty() && quiet.elapsed() > Duration::from_millis(500) {
                            for mut s in held.drain(..) {
                                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
                                served += 1;
                            }
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("mock accept failed: {e}"),
                }
            }
            active
        });
        let clients: Vec<_> = (0..6)
            .map(|_| {
                let url = format!("{origin}/settings");
                let policy = policy.clone();
                std::thread::spawn(move || http::get_json(&url, 5.0, &Access::Public(policy)))
            })
            .collect();
        let active = answerers.join().unwrap();
        for client in clients {
            assert!(client.join().unwrap().is_ok());
        }
        assert!(
            active <= 4,
            "{active} concurrent requests on live connections to one origin"
        );
    }

    #[test]
    fn progressing_subtitle_hash_range_retains_the_hash() {
        use mediabox_media_worker::subtitles::{
            runner::Engine,
            service::{ServiceConfig, SubtitleService},
        };
        let (listener, origin, policy) = mock();
        let sender = std::thread::spawn(move || {
            let (mut first, head) = request_head(&listener, "subtitle first range");
            assert!(head.to_ascii_lowercase().contains("range: bytes=0-65535"));
            first.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-65535/131072\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n").unwrap();
            first.write_all(&vec![0; 65536]).unwrap();
            drop(first);
            let (mut last, head) = request_head(&listener, "subtitle last range");
            assert!(
                head.to_ascii_lowercase()
                    .contains("range: bytes=65536-131071")
            );
            last.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 65536-131071/131072\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n").unwrap();
            for i in 0..8 {
                if i > 0 {
                    std::thread::sleep(Duration::from_secs(1));
                }
                if last.write_all(&vec![0; 8192]).is_err() {
                    break;
                }
            }
        });
        let service = SubtitleService::new(
            ServiceConfig {
                root: None,
                base_url: String::new(),
                streaming_server_url: "http://127.0.0.1:9".into(),
                ffmpeg: "/bin/false".into(),
                max_bytes: 1_000_000,
                policy,
                gateway: None,
                engine: Engine {
                    program: "/bin/false".into(),
                },
                opensubtitles: None,
            },
            None,
            Arc::new(|_| true),
        )
        .unwrap();
        let session = "a".repeat(32);
        service
            .register(&session, &format!("{origin}/sample.mkv"), None, None)
            .unwrap();
        let info = service
            .prepare(json!({"sessionId":session}).as_object().unwrap())
            .unwrap();
        sender.join().unwrap();
        assert_eq!(
            info["video"]["videoHash"], "0000000000020000",
            "the progressing 206 range lost its hash"
        );
    }

    /// Neither attempt answers usably: the original's own failure is the
    /// answer, as it would have been without a hedge.
    #[test]
    fn both_attempts_failing_end_with_the_originals_error() {
        let (listener, origin, policy) = mock();
        let server = std::thread::spawn(move || {
            let (mut primary, _) = request_head(&listener, "original");
            let (mut hedge, _) = request_head(&listener, "duplicate");
            hedge
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                )
                .unwrap();
            drop(hedge);
            std::thread::sleep(Duration::from_millis(100));
            primary.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
        });
        let answer = http::get_addon_json(
            &format!("{origin}/catalog/movie/top.json"),
            4.0,
            &Access::Public(policy),
        );
        server.join().unwrap();
        let error = answer.unwrap_err();
        assert_eq!(
            error.details.as_ref().and_then(|d| d["status"].as_u64()),
            Some(503),
            "{error:?}"
        );
    }
}

#[test]
fn previous_account_plan_must_not_survive_the_worker_http_route() {
    use serde_json::{Map, Value};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Mutex, mpsc};
    struct SwitchingAccount {
        signed_in: AtomicBool,
        started: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl Account for SwitchingAccount {
        fn logout(&self) {
            self.signed_in.store(false, Ordering::SeqCst);
        }
        fn addon_collection(&self) -> Result<Vec<Map<String, Value>>, MediaError> {
            let previous = self.signed_in.load(Ordering::SeqCst);
            if previous {
                self.started.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap();
            }
            let id = if previous { "previous" } else { "current" };
            let addon = json!({"transportUrl":format!("https://{id}.example.invalid/manifest.json"),
                "manifest":{"id":id,"name":id,"types":["movie"],"resources":["catalog"],
                    "catalogs":[{"type":"movie","id":"top"}]}});
            Ok(vec![addon.as_object().unwrap().clone()])
        }
    }
    let (started, waiting) = mpsc::channel();
    let (finish, release) = mpsc::channel();
    let mut adapter = HeadlessStremio::new(&StremioConfig {
        streaming_server_url: "http://127.0.0.1:9".to_string(),
        ..StremioConfig::default()
    });
    adapter.api = Arc::new(SwitchingAccount {
        signed_in: AtomicBool::new(true),
        started,
        release: Mutex::new(release),
    });
    let mut core = MediaCore::new(MediaCoreConfig::default()).unwrap();
    let adapter = Arc::new(adapter);
    core.stremio = adapter.clone();
    let old = Arc::new(core);
    let old_query = std::thread::spawn(move || old.handle("GET", "/media/home/catalogs", None));
    waiting.recv_timeout(Duration::from_secs(3)).unwrap();
    adapter.logout().unwrap();
    assert_eq!(adapter.addons(false).unwrap()[0].id, "current");
    finish.send(()).unwrap();
    let old_response = old_query.join().unwrap();
    let plan = adapter.home_catalogs(&[]).unwrap();
    assert_eq!(addon_base(&plan[0]["addonId"]), "current");
    assert_ne!(
        addon_base(&old_response.json()["catalogs"][0]["addonId"]),
        "previous",
        "the delayed worker HTTP reply delivered the prior account's catalogue"
    );
}

/// CR-01: a subtitle search begun for the account before is not answered
/// once another is signed in, and leaves nothing of it behind.
#[test]
fn a_subtitle_search_of_the_previous_account_is_not_answered() {
    use mediabox_media_worker::stremio::{
        addons::parse_subtitle,
        models::{Subtitle, SubtitleSource},
    };
    use serde_json::{Map, Value};
    use std::sync::{Mutex, atomic::AtomicBool, mpsc};
    struct Switching {
        old: AtomicBool,
        entered: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl Account for Switching {
        fn logout(&self) {
            self.old.store(false, Ordering::SeqCst);
        }
        fn addon_collection(&self) -> Result<Vec<Map<String, Value>>, MediaError> {
            let old = self.old.load(Ordering::SeqCst);
            if old {
                self.entered.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap();
            }
            let id = if old { "previous" } else { "current" };
            let entry = json!({"transportUrl": format!("https://{id}.example.invalid/manifest.json"),
                "manifest": {"id": id, "name": id, "types": ["movie"], "resources": ["subtitles"]}});
            Ok(vec![entry.as_object().unwrap().clone()])
        }
    }
    struct Subs;
    impl AddonSource for Subs {
        fn subtitles(
            &self,
            addon: &Addon,
            _: &str,
            _: &str,
            _: &[(String, String)],
        ) -> Result<Vec<Subtitle>, MediaError> {
            let data = json!({"id": addon.id, "url": format!("https://fixture.example.invalid/{}.srt", addon.id), "lang": "en"});
            Ok(vec![
                parse_subtitle(
                    &data,
                    Some(&addon.id),
                    SubtitleSource::Addon,
                    Some(&addon.name),
                )
                .unwrap(),
            ])
        }
    }
    let (entered, waiting) = mpsc::channel();
    let (finish, release) = mpsc::channel();
    let mut adapter = HeadlessStremio::new(&StremioConfig {
        streaming_server_url: "http://127.0.0.1:9".into(),
        ..StremioConfig::default()
    });
    adapter.api = Arc::new(Switching {
        old: true.into(),
        entered,
        release: Mutex::new(release),
    });
    adapter.addons_client = Arc::new(Subs);
    let adapter = Arc::new(adapter);
    let mut core = MediaCore::new(MediaCoreConfig::default()).unwrap();
    core.stremio = adapter.clone();
    let core = Arc::new(core);
    let old = core.clone();
    let answer = std::thread::spawn(move || old.handle("GET", "/media/subtitles/movie/tt1", None));
    waiting.recv_timeout(Duration::from_secs(3)).unwrap();
    adapter.logout().unwrap();
    finish.send(()).unwrap();
    let old = answer.join().unwrap();
    assert_eq!(
        old.status,
        409,
        "the previous account's subtitles: {:?}",
        old.json()
    );
    assert!(adapter.subtitle_sources().is_empty());
    let current = core.handle("GET", "/media/subtitles/movie/tt1", None);
    assert_eq!(current.status, 200);
    assert_eq!(current.json()["subtitles"][0]["addonId"], "current");
}

/// CR-01: while a sign-out is under way no cache of the account is read or
/// written -- addons, catalogue pages, metadata, subtitle state -- and no
/// source discovery is begun; afterwards the next reads go to the providers
/// again. Each read below would be served from a cache if one were kept.
#[test]
fn nothing_of_the_account_is_cached_while_it_changes() {
    use mediabox_media_worker::stremio::{
        addons::{meta_preview, parse_meta, parse_subtitle},
        models::{Meta, MetaPreview, Subtitle, SubtitleSource},
    };
    use serde_json::{Map, Value};
    use std::sync::{Mutex, atomic::AtomicBool, mpsc};
    struct Changing {
        signed_in: AtomicBool,
        collections: AtomicUsize,
        inside: mpsc::Sender<()>,
        finish: Mutex<mpsc::Receiver<()>>,
    }
    impl Account for Changing {
        fn logout(&self) {
            self.signed_in.store(false, Ordering::SeqCst);
            self.inside.send(()).unwrap();
            self.finish
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }
        fn addon_collection(&self) -> Result<Vec<Map<String, Value>>, MediaError> {
            self.collections.fetch_add(1, Ordering::SeqCst);
            let entry = json!({"transportUrl": "https://fixture.example.invalid/manifest.json",
                "manifest": {"id": "fixture", "name": "Fixture", "types": ["movie"],
                    "resources": ["catalog", "meta", "stream", "subtitles"],
                    "catalogs": [{"type": "movie", "id": "top"}]}});
            Ok(vec![entry.as_object().unwrap().clone()])
        }
    }
    #[derive(Default)]
    struct Counted {
        catalog: AtomicUsize,
        meta: AtomicUsize,
        subtitles: AtomicUsize,
    }
    impl AddonSource for Counted {
        fn catalog(
            &self,
            _: &Addon,
            _: &str,
            _: &str,
            _: &[(String, String)],
        ) -> Result<Vec<MetaPreview>, MediaError> {
            self.catalog.fetch_add(1, Ordering::SeqCst);
            let entry = json!({"id": "tt1", "type": "movie", "name": "One"});
            Ok(vec![
                meta_preview(entry.as_object().unwrap(), Some("fixture")).unwrap(),
            ])
        }
        fn meta(&self, _: &Addon, _: &str, _: &str) -> Result<Option<Meta>, MediaError> {
            self.meta.fetch_add(1, Ordering::SeqCst);
            let entry = json!({"id": "tt1", "type": "movie", "name": "One"});
            Ok(parse_meta(entry.as_object().unwrap(), Some("fixture")))
        }
        fn subtitles(
            &self,
            addon: &Addon,
            _: &str,
            _: &str,
            _: &[(String, String)],
        ) -> Result<Vec<Subtitle>, MediaError> {
            self.subtitles.fetch_add(1, Ordering::SeqCst);
            let data =
                json!({"id": "s1", "url": "https://fixture.example.invalid/s1.srt", "lang": "en"});
            Ok(vec![
                parse_subtitle(
                    &data,
                    Some(&addon.id),
                    SubtitleSource::Addon,
                    Some(&addon.name),
                )
                .unwrap(),
            ])
        }
    }
    let (inside, entered) = mpsc::channel();
    let (finish, finished) = mpsc::channel();
    let account = Arc::new(Changing {
        signed_in: true.into(),
        collections: 0.into(),
        inside,
        finish: Mutex::new(finished),
    });
    let counted = Arc::new(Counted::default());
    let mut adapter = HeadlessStremio::new(&StremioConfig {
        streaming_server_url: "http://127.0.0.1:9".into(),
        ..StremioConfig::default()
    });
    adapter.api = account.clone();
    adapter.addons_client = counted.clone();
    let adapter = Arc::new(adapter);

    // Settled: the second read of each comes from the cache.
    for _ in 0..2 {
        adapter.catalog("movie", "top", None, &[], None).unwrap();
        adapter.meta("movie", "tt1").unwrap();
    }
    adapter.subtitles("movie", "tt1", None, &[]).unwrap();
    assert_eq!(account.collections.load(Ordering::SeqCst), 1);
    assert_eq!(counted.catalog.load(Ordering::SeqCst), 1);
    assert_eq!(counted.meta.load(Ordering::SeqCst), 1);
    assert!(!adapter.subtitle_sources().is_empty());

    // During the sign-out every read goes to the providers, and nothing
    // stays behind.
    let signing_out = {
        let adapter = adapter.clone();
        std::thread::spawn(move || adapter.logout().map(|_| ()))
    };
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    for _ in 0..2 {
        adapter.catalog("movie", "top", None, &[], None).unwrap();
        adapter.meta("movie", "tt1").unwrap();
    }
    adapter.subtitles("movie", "tt1", None, &[]).unwrap();
    assert_eq!(account.collections.load(Ordering::SeqCst), 1 + 4 + 1);
    assert_eq!(counted.catalog.load(Ordering::SeqCst), 1 + 2);
    assert_eq!(counted.meta.load(Ordering::SeqCst), 1 + 2);
    assert!(
        adapter.subtitle_sources().is_empty(),
        "subtitle state kept mid-change"
    );
    let discovery = adapter.stream_query("movie", "tt1", None, Some("q"));
    assert_eq!(discovery.unwrap_err().code, "ACCOUNT_CHANGED");
    finish.send(()).unwrap();
    signing_out.join().unwrap().unwrap();

    // After it: asked afresh, and kept again.
    let (catalogs, metas) = (
        counted.catalog.load(Ordering::SeqCst),
        counted.meta.load(Ordering::SeqCst),
    );
    adapter.catalog("movie", "top", None, &[], None).unwrap();
    adapter.meta("movie", "tt1").unwrap();
    adapter.catalog("movie", "top", None, &[], None).unwrap();
    adapter.meta("movie", "tt1").unwrap();
    assert_eq!(counted.catalog.load(Ordering::SeqCst), catalogs + 1);
    assert_eq!(counted.meta.load(Ordering::SeqCst), metas + 1);
}

/// A row's `addonId` (`id#mark`, the installation) without its mark.
fn addon_base(addon_id: &serde_json::Value) -> &str {
    let text = addon_id.as_str().unwrap_or_default();
    text.split_once('#').map_or(text, |(id, _)| id)
}
