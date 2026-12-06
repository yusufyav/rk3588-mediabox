//! WP-03-FIX 03/04/05/08: where an outbound request may go, over real
//! local HTTPS.
//!
//! The HTTPS servers here present certificates from `tests/data/tls/`: a test
//! CA valid until 2126 and a server certificate it signed for 127.0.0.1, and
//! a second, untrusted CA's certificate. The test CA is trusted the way an
//! operator trusts a CA — `SSL_CERT_FILE`, which the platform verifier reads —
//! in this test process only; the production verification path is the one
//! exercised, unchanged. A test binary of its own: it sets that variable
//! before any client exists.

mod mock;

use mediabox_media_worker::body::collect;
use mediabox_media_worker::error::MediaError;
use mediabox_media_worker::http::{self, Access, Request};
use mediabox_media_worker::proxy::relay::{Relay, RelayTimings};
use mediabox_media_worker::security::{LocalPaths, SourcePolicy};
use mediabox_media_worker::stremio::addons::AddonClient;
use mediabox_media_worker::stremio::server::StreamingServer;
use mock::{MockServer, json_reply, respond};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};

fn data(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/tls")
        .join(name)
}

/// Trust the test CA in this process, once, before any client is built.
fn trust_test_ca() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: every test of this binary calls this first, so no other
        // thread of it reads the environment while it is written.
        unsafe { std::env::set_var("SSL_CERT_FILE", data("test-ca.pem")) };
    });
}

#[derive(Debug, Clone, Default)]
struct Seen {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

type Answer = Arc<dyn Fn(&Seen) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync>;

/// A local HTTPS server presenting `cert`; every request it was sent.
struct TlsServer {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl TlsServer {
    fn start(cert: &str, key: &str, answer: Answer) -> Self {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        let certs = vec![CertificateDer::from(std::fs::read(data(cert)).unwrap())];
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(std::fs::read(data(key)).unwrap()));
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for connection in listener.incoming() {
                let Ok(tcp) = connection else { continue };
                let (config, log, answer) =
                    (Arc::clone(&config), Arc::clone(&log), Arc::clone(&answer));
                std::thread::spawn(move || {
                    let _ = tcp.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                    let Ok(session) = rustls::ServerConnection::new(config) else {
                        return;
                    };
                    let mut tls = rustls::StreamOwned::new(session, tcp);
                    let Some(request) = read_request(&mut tls) else {
                        return;
                    };
                    log.lock().unwrap().push(request.clone());
                    let (status, headers, body) = answer(&request);
                    let mut head = format!(
                        "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n",
                        body.len()
                    );
                    for (name, value) in headers {
                        head.push_str(&format!("{name}: {value}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = tls.write_all(head.as_bytes());
                    let _ = tls.write_all(&body);
                    let _ = tls.flush();
                    tls.conn.send_close_notify();
                    let _ = tls.flush();
                });
            }
        });
        Self { port, seen }
    }

    fn origin(&self) -> String {
        format!("https://127.0.0.1:{}", self.port)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin())
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn read_request(stream: &mut impl Read) -> Option<Seen> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = Vec::new();
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).ok()?;
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        let (name, value) = header.split_once(':')?;
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }
    let length = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(Seen {
        method,
        path,
        headers,
        body,
    })
}

fn trusted(answer: Answer) -> TlsServer {
    TlsServer::start("server.crt.der", "server.key.der", answer)
}

fn ok_json() -> Answer {
    Arc::new(|_| {
        (
            200,
            vec![("Content-Type".into(), "application/json".into())],
            br#"{"result": {"ok": true}}"#.to_vec(),
        )
    })
}

fn redirecting(status: u16, location: String) -> Answer {
    Arc::new(move |_| {
        (
            status,
            vec![("Location".into(), location.clone())],
            Vec::new(),
        )
    })
}

/// A public-role policy in which these loopback servers stand in for public
/// ones.
fn stand_in(origins: &[String]) -> SourcePolicy {
    SourcePolicy {
        allowed_local_origins: origins
            .iter()
            .map(|o| (o.clone(), LocalPaths::Any))
            .collect(),
        ..SourcePolicy::default()
    }
}

const SECRETS: [&str; 2] = ["pw-integration-71", "ak-integration-55"];

fn leaked(seen: &[Seen]) -> Vec<String> {
    let mut found = Vec::new();
    for request in seen {
        let text = format!(
            "{} {:?} {}",
            request.path,
            request.headers,
            String::from_utf8_lossy(&request.body)
        );
        for secret in SECRETS {
            if text.contains(secret) {
                found.push(secret.to_string());
            }
        }
    }
    found
}

// ------------------------------------------------------------- TLS itself

#[test]
fn a_certificate_the_platform_trusts_is_accepted_and_an_untrusted_one_refused() {
    trust_test_ca();
    let good = trusted(ok_json());
    let account = Access::Account {
        origin: good.origin(),
    };
    assert_eq!(
        http::get_json(&good.url("/x"), 5.0, &account).unwrap()["result"]["ok"],
        true
    );
    let rogue = TlsServer::start("rogue.crt.der", "rogue.key.der", ok_json());
    let refused = http::get_json(
        &rogue.url("/x"),
        5.0,
        &Access::Account {
            origin: rogue.origin(),
        },
    )
    .unwrap_err();
    assert_eq!(refused.code, "UPSTREAM_FAILED");
    let reason = refused.details.as_ref().unwrap()["reason"]
        .as_str()
        .unwrap()
        .to_lowercase();
    assert!(reason.contains("certificate"), "{reason}");
    assert!(
        rogue.seen().is_empty(),
        "nothing was sent over the unverified connection"
    );

    // The relay verifies the same way.
    let relay = Arc::new(Relay::new(stand_in(&[good.origin(), rogue.origin()])));
    assert!(relay.relay(&good.url("/film"), None, 5.0).is_ok());
    assert!(relay.relay(&rogue.url("/film"), None, 5.0).is_err());
    assert!(rogue.seen().is_empty());
}

// --------------------------------------------------------- redirect matrix

/// The spellings of `https` a URL may arrive in: the scheme is
/// case-insensitive, and the parser canonicalises it.
const HTTPS_SPELLINGS: [&str; 4] = ["https", "HTTPS", "Https", "hTtPs"];

/// `url` (an `https://` URL of a test server) with its scheme spelled `scheme`.
fn spelled(scheme: &str, url: &str) -> String {
    format!("{scheme}{}", url.strip_prefix("https").unwrap())
}

const DOWNGRADE: &str = "https is never followed to plain http";

#[test]
fn https_is_never_followed_to_plain_http_on_either_transport() {
    trust_test_ca();
    let plain = MockServer::start(Arc::new(|_, s| json_reply(s, 200, &json!({"result": {}}))));
    for status in [301, 302, 303, 307, 308] {
        let api = trusted(redirecting(status, plain.url("/downgraded")));
        for scheme in HTTPS_SPELLINGS {
            let start = spelled(scheme, &api.url("/x"));
            // The public role allows both origins: the only policy that can
            // refuse the hop is the downgrade rule itself.
            let roles = [
                Access::Public(stand_in(&[api.origin(), plain.origin()])),
                Access::Account {
                    origin: api.origin(),
                },
            ];
            for access in roles {
                let error = http::get_json(&start, 5.0, &access).unwrap_err();
                assert!(
                    error.message.contains(DOWNGRADE),
                    "{status} {scheme} {:?}: {}",
                    access,
                    error.message
                );
                assert_eq!(error.details.as_ref().unwrap()["status"], status);
            }
            let relay = Arc::new(Relay::new(stand_in(&[api.origin(), plain.origin()])));
            assert!(
                relay
                    .relay(&spelled(scheme, &api.url("/film")), None, 5.0)
                    .is_err(),
                "{status} {scheme}"
            );
        }
        // Every spelling reached the HTTPS server; none went further.
        assert_eq!(api.seen().len(), HTTPS_SPELLINGS.len() * 3, "{status}");
    }
    assert!(plain.seen().is_empty(), "the plain-http target was reached");
}

#[test]
fn https_to_https_redirects_still_work_in_every_spelling() {
    trust_test_ca();
    let target = trusted(ok_json());
    for status in [301, 302, 303, 307, 308] {
        let api = trusted(redirecting(status, target.url("/next")));
        for scheme in HTTPS_SPELLINGS {
            let access = Access::Public(stand_in(&[api.origin(), target.origin()]));
            let answer = http::get_json(&spelled(scheme, &api.url("/x")), 5.0, &access).unwrap();
            assert_eq!(answer["result"]["ok"], true, "{status} {scheme}");
        }
    }
    assert_eq!(target.seen().len(), 5 * HTTPS_SPELLINGS.len());
}

#[test]
fn the_account_api_never_leaves_its_origin_and_its_secrets_stay_there() {
    trust_test_ca();
    let other = trusted(ok_json());
    for status in [301, 302, 303, 307, 308] {
        let api = trusted(redirecting(status, other.url("/steal")));
        let access = Access::Account {
            origin: api.origin(),
        };
        let login = json!({"type": "Login", "password": SECRETS[0], "authKey": SECRETS[1]});
        let error = http::post_json(&api.url("/login"), &login, 5.0, &access).unwrap_err();
        assert_eq!(error.code, "UPSTREAM_FAILED", "{status}");
        assert!(!error.message.contains(SECRETS[0]) && !error.message.contains(SECRETS[1]));
        // The API itself got the request; nothing went further.
        assert_eq!(api.seen().len(), 1);
    }
    assert!(
        other.seen().is_empty(),
        "another origin was reached: {:?}",
        other.seen()
    );
}

#[test]
fn a_same_origin_redirect_of_the_account_api_keeps_its_post() {
    trust_test_ca();
    let calls = Arc::new(Mutex::new(0));
    let count = Arc::clone(&calls);
    let api = trusted(Arc::new(move |request| {
        *count.lock().unwrap() += 1;
        if request.path == "/old/login" {
            (
                308,
                vec![("Location".into(), "/new/login".into())],
                Vec::new(),
            )
        } else {
            (200, vec![], br#"{"result": {"ok": true}}"#.to_vec())
        }
    }));
    let access = Access::Account {
        origin: api.origin(),
    };
    let answer = http::post_json(
        &api.url("/old/login"),
        &json!({"password": SECRETS[0]}),
        5.0,
        &access,
    )
    .unwrap();
    assert_eq!(answer["result"]["ok"], true);
    let second = &api.seen()[1];
    assert_eq!(
        (second.method.as_str(), second.path.as_str()),
        ("POST", "/new/login")
    );
    assert!(String::from_utf8_lossy(&second.body).contains(SECRETS[0]));
}

#[test]
fn a_public_request_carries_no_body_or_caller_header_to_another_origin() {
    trust_test_ca();
    let other = trusted(ok_json());
    for status in [301, 302, 303, 307, 308] {
        let source = trusted(redirecting(status, other.url("/next")));
        let access = Access::Public(stand_in(&[source.origin(), other.origin()]));
        let sensitive = vec![
            (
                "Authorization".to_string(),
                format!("Bearer {}", SECRETS[1]),
            ),
            ("Cookie".to_string(), format!("k={}", SECRETS[1])),
            (
                "Proxy-Authorization".to_string(),
                format!("Basic {}", SECRETS[1]),
            ),
            ("Api-Key".to_string(), SECRETS[1].to_string()),
            ("Accept".to_string(), "application/json".to_string()),
        ];
        // A GET with credentials: followed, the credentials left behind.
        let got = http::request(
            &source.url("/start"),
            &Request {
                headers: sensitive.clone(),
                access: access.clone(),
                ..Request::default()
            },
        )
        .unwrap();
        assert_eq!(got.status, 200, "{status}");
        // A POST with a body: followed only where it becomes a GET without one.
        let posted = http::request(
            &source.url("/start"),
            &Request {
                method: "POST",
                body: Some(format!(r#"{{"password": "{}"}}"#, SECRETS[0]).into_bytes()),
                headers: sensitive,
                access,
                ..Request::default()
            },
        );
        match status {
            302 | 303 => assert_eq!(posted.unwrap().status, 200, "{status}"),
            _ => assert!(posted.unwrap_err().message.contains("refused"), "{status}"),
        }
    }
    let seen = other.seen();
    assert!(leaked(&seen).is_empty(), "{seen:?}");
    for request in &seen {
        assert_eq!(request.method, "GET", "{request:?}");
        assert!(request.body.is_empty());
        assert_eq!(request.header("accept"), Some("application/json"));
    }
    // GET for each of the five; the POST only for 302 and 303.
    assert_eq!(seen.len(), 7);
}

// ------------------------------------------------- where a public URL goes

fn counting() -> (MockServer, Arc<Mutex<usize>>) {
    let hits = Arc::new(Mutex::new(0));
    let count = Arc::clone(&hits);
    let server = MockServer::start(Arc::new(move |_, s| {
        *count.lock().unwrap() += 1;
        json_reply(
            s,
            200,
            &json!({"id": "x", "name": "x", "resources": [], "types": [], "catalogs": []}),
        )
    }));
    (server, hits)
}

fn production_addons() -> AddonClient {
    AddonClient {
        timeout_seconds: 3.0,
        policy: SourcePolicy::default(),
    }
}

#[test]
fn an_addon_never_reaches_the_appliance_or_the_metadata_service() {
    trust_test_ca();
    let (internal, hits) = counting();
    let client = production_addons();
    for url in [
        internal.url("/manifest.json"),
        format!("http://localhost:{}/manifest.json", internal.port),
        "http://169.254.169.254/latest/meta-data/manifest.json".to_string(),
        "http://[::1]:9/manifest.json".to_string(),
        "http://0x7f.1/manifest.json".to_string(),
    ] {
        assert!(client.manifest(&url).is_err(), "{url}");
    }
    assert_eq!(
        *hits.lock().unwrap(),
        0,
        "an internal address was connected to"
    );
}

#[test]
fn an_addon_redirect_into_the_appliance_is_refused_before_it_is_sent() {
    trust_test_ca();
    let (internal, hits) = counting();
    let streaming = MockServer::start(Arc::new(|_, s| {
        json_reply(s, 200, &json!({"settings": true}))
    }));
    for target in [
        internal.url("/manifest.json"),
        "http://169.254.169.254/latest/meta-data/".to_string(),
        // The streaming server is local for its own role only.
        streaming.url("/settings"),
        streaming.url(&format!("/{}/0", "a".repeat(40))),
    ] {
        let addon = trusted(redirecting(302, target.clone()));
        let client = AddonClient {
            timeout_seconds: 3.0,
            policy: SourcePolicy {
                allowed_local_origins: [
                    (addon.origin(), LocalPaths::Any),
                    (streaming.origin(), LocalPaths::StreamingMedia),
                ]
                .into(),
                ..SourcePolicy::default()
            },
        };
        let error = client.manifest(&addon.url("/manifest.json")).unwrap_err();
        assert!(
            error.message.contains("refused"),
            "{target}: {}",
            error.message
        );
    }
    assert_eq!(*hits.lock().unwrap(), 0);
    assert!(
        streaming.seen().is_empty(),
        "the streaming server was reached through an addon"
    );
}

// ---------------------------------------- the streaming server's own roles

#[test]
fn the_streaming_server_is_reached_for_its_api_and_its_media_paths_only() {
    trust_test_ca();
    let film = b"FILM-BYTES".to_vec();
    let served = film.clone();
    let streaming = MockServer::start(Arc::new(move |request, s| match request.path() {
        "/settings" => json_reply(s, 200, &json!({"values": {"ok": true}})),
        "/elsewhere" => respond(
            s,
            302,
            &[
                ("Location", "http://169.254.169.254/".into()),
                ("Content-Length", "0".into()),
            ],
            b"",
        ),
        _ => respond(
            s,
            200,
            &[("Content-Length", served.len().to_string())],
            &served,
        ),
    }));
    let server = StreamingServer::new(&streaming.origin());
    // Its own API, in its own role.
    assert_eq!(server.settings().unwrap()["values"]["ok"], true);
    // Its media, as the worker builds the URLs.
    let mut relay = Relay::new(SourcePolicy {
        allowed_local_origins: [(streaming.origin(), LocalPaths::StreamingMedia)].into(),
        ..SourcePolicy::default()
    });
    relay.timings = RelayTimings {
        retry_delays: vec![0.0, 0.0],
        ..RelayTimings::default()
    };
    let relay = Arc::new(relay);
    for url in [
        server
            .torrent_url(&"b".repeat(40), Some(2), &["udp://t:80".into()])
            .unwrap(),
        server.youtube_url("dQw4w9WgXcQ").unwrap(),
    ] {
        let (_, _, chunks) = relay.relay(&url, None, 5.0).unwrap();
        assert_eq!(collect(chunks), film, "{url}");
    }
    // Not its settings, as media.
    let before = streaming.seen().len();
    let refused: Result<_, MediaError> = relay.relay(&streaming.url("/settings"), None, 5.0);
    assert!(refused.is_err());
    assert_eq!(
        streaming.seen().len(),
        before,
        "a non-media path was connected to"
    );
    // Its API never follows a redirect away from it.
    let error = mediabox_media_worker::http::get_json(
        &streaming.url("/elsewhere"),
        3.0,
        &Access::StreamingServer {
            origin: streaming.origin(),
        },
    )
    .unwrap_err();
    assert!(error.message.contains("refused"), "{}", error.message);
}

// --------------------------------------------------------- 3xx bodies (08)

#[test]
fn a_redirect_that_is_not_followed_is_answered_with_its_body() {
    trust_test_ca();
    use flate2::write::GzEncoder;
    let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(br#"{"moved": true}"#).unwrap();
    let gz = Arc::new(encoder.finish().unwrap());
    let server = MockServer::start(Arc::new(move |request, s| {
        let n: usize = request
            .path()
            .trim_start_matches("/loop")
            .parse()
            .unwrap_or(0);
        match request.path() {
            "/plain" => respond(
                s,
                302,
                &[("Location", "/x".into()), ("Content-Length", "10".into())],
                b"moved-body",
            ),
            "/gz" => respond(
                s,
                301,
                &[
                    ("Location", "/x".into()),
                    ("Content-Encoding", "gzip".into()),
                    ("Content-Length", gz.len().to_string()),
                ],
                &gz,
            ),
            "/big" => respond(
                s,
                302,
                &[("Location", "/x".into()), ("Content-Length", "100".into())],
                &[b'a'; 100],
            ),
            _ => {
                let body = format!("hop {n}");
                respond(
                    s,
                    307,
                    &[
                        ("Location", format!("/loop{}", n + 1)),
                        ("Content-Length", body.len().to_string()),
                    ],
                    body.as_bytes(),
                )
            }
        }
    }));
    let access = Access::Public(stand_in(&[server.origin()]));
    let unfollowed = |path: &str, max_bytes: usize| {
        http::request(
            &server.url(path),
            &Request {
                allow_redirects: false,
                max_bytes,
                access: access.clone(),
                ..Request::default()
            },
        )
    };
    let plain = unfollowed("/plain", 4096).unwrap();
    assert_eq!(
        (plain.status, plain.body.as_slice()),
        (302, b"moved-body".as_slice())
    );
    let decoded = unfollowed("/gz", 4096).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&decoded.body).unwrap(),
        json!({"moved": true})
    );
    // The same bounds as any body.
    assert_eq!(
        unfollowed("/big", 50).unwrap_err().details.unwrap()["limit"],
        50
    );
    // Followed until the limit: the last redirect is the answer, with its body.
    let exhausted = http::request(
        &server.url("/loop0"),
        &Request {
            access,
            ..Request::default()
        },
    )
    .unwrap();
    assert_eq!(exhausted.status, 307);
    assert_eq!(
        exhausted.body,
        format!("hop {}", http::MAX_REDIRECTS).as_bytes()
    );
}

// ------------------------------------- a film's range read through a redirect

/// A debrid source as the add-ons give it: their own address, redirected to
/// the file's host. The subtitle reference reads the film by range; the
/// range has to arrive where the file is -- it is no credential -- or the
/// host answers the whole file with 200 and no reference is ever read
/// (Drive and Barry Lyndon on the appliance: "no-range-support: HTTP 200").
#[test]
fn a_range_read_keeps_its_range_across_a_redirect_to_another_origin() {
    use mediabox_media_worker::subtitles::mkv::{self, HttpRanges, Ranges};
    trust_test_ca();
    let file: Answer = Arc::new(|seen: &Seen| match seen.header("range") {
        Some("bytes=0-0") => (
            206,
            vec![("Content-Range".into(), "bytes 0-0/4096".into())],
            b"x".to_vec(),
        ),
        Some("bytes=100-103") => (
            206,
            vec![("Content-Range".into(), "bytes 100-103/4096".into())],
            b"abcd".to_vec(),
        ),
        _ => (200, Vec::new(), vec![b'x'; 4096]),
    });
    let host = trusted(file);
    for status in [301, 302, 303, 307, 308] {
        let addon = trusted(redirecting(status, host.url("/film.mkv")));
        let access = Access::Public(stand_in(&[addon.origin(), host.origin()]));
        let url = addon.url("/playback/abc");
        assert_eq!(mkv::remote_size(&url, &access).unwrap(), 4096, "{status}");
        let mut ranges = HttpRanges::new(&url, 4096, access);
        assert_eq!(ranges.read(100, 4).unwrap(), b"abcd", "{status}");
    }
    let seen = host.seen();
    assert!(seen.iter().all(|s| s.header("range").is_some()), "{seen:?}");
    assert!(
        seen.iter()
            .all(|s| s.header("accept-encoding") == Some("identity")),
        "{seen:?}"
    );
}

// ------------------------------------------------- connection reuse (catalogue)

/// Discover's first page took 7.8 s on the appliance while the provider
/// answered in 0.35 s: every request opened its own connection, and an
/// opening whose SYN was lost waited out the kernel's retransmissions. A
/// provider asked again soon is asked over the connection already open.
#[test]
fn a_provider_asked_again_is_asked_over_the_open_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let opened = Arc::new(Mutex::new(0usize));
    let counted = Arc::clone(&opened);
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            let Ok(stream) = connection else { continue };
            *counted.lock().unwrap() += 1;
            std::thread::spawn(move || {
                // HTTP/1.1 keep-alive: answer every request on this
                // connection until the client closes it.
                let mut writer = stream.try_clone().unwrap();
                let mut reader = BufReader::new(stream);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    loop {
                        let mut header = String::new();
                        if reader.read_line(&mut header).unwrap_or(0) == 0 {
                            return;
                        }
                        if header.trim_end().is_empty() {
                            break;
                        }
                    }
                    let body = br#"{"metas": []}"#;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    if writer.write_all(head.as_bytes()).is_err() || writer.write_all(body).is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    let access = Access::Public(stand_in(std::slice::from_ref(&origin)));
    for page in ["top", "top?skip=50", "imdbRating"] {
        let answer = http::request(
            &format!("{origin}/catalog/movie/{page}.json"),
            &Request {
                access: access.clone(),
                ..Request::default()
            },
        )
        .unwrap();
        assert_eq!(answer.status, 200);
    }
    assert_eq!(
        *opened.lock().unwrap(),
        1,
        "three requests to one provider open one connection"
    );
}

/// A connection that does not open is replaced rather than waited out. On
/// the appliance's network an opening that lost its SYN lost the kernel's
/// resends on the same flow too (6-7 s in `SYN-SENT`) while openings on
/// other ports went through at once. Here the first connection to the
/// provider never completes its handshake, as such a flow never does; every
/// later one is put through to the provider.
#[test]
fn a_connection_that_does_not_open_is_replaced_rather_than_waited_out() {
    trust_test_ca();
    let provider = trusted(ok_json());
    let upstream = format!("127.0.0.1:{}", provider.port);
    let front = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("https://127.0.0.1:{}", front.local_addr().unwrap().port());
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for (index, connection) in front.incoming().enumerate() {
            let Ok(client) = connection else { continue };
            if index == 0 {
                // The flow that never opens: nothing is ever answered on it.
                held.push(client);
                continue;
            }
            let server = std::net::TcpStream::connect(&upstream).unwrap();
            let (mut client_in, mut server_out) =
                (client.try_clone().unwrap(), server.try_clone().unwrap());
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut client_in, &mut server_out);
            });
            let (mut server_in, mut client_out) = (server, client);
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut server_in, &mut client_out);
            });
        }
    });
    let began = std::time::Instant::now();
    let answer = http::get_json(
        &format!("{origin}/x"),
        10.0,
        &Access::Account {
            origin: origin.clone(),
        },
    )
    .unwrap();
    let took = began.elapsed();
    assert_eq!(answer["result"]["ok"], true);
    assert!(
        took < std::time::Duration::from_secs(4),
        "answered in {took:?}: the connection that did not open was waited out"
    );
}

/// An addon request on a connection that is open but has stopped carrying
/// anything -- on the appliance, a pooled connection whose request went
/// unacknowledged for 8.6 s while the provider's other connections answered
/// -- is asked again on a new connection, and the first answer is taken.
#[test]
fn an_addon_request_whose_connection_stalls_is_asked_again_on_a_new_one() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let opened = Arc::new(Mutex::new(0usize));
    let counted = Arc::clone(&opened);
    let (closed_tx, closed_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for connection in listener.incoming() {
            let Ok(stream) = connection else { continue };
            let index = {
                let mut opened = counted.lock().unwrap();
                *opened += 1;
                *opened
            };
            if index == 1 {
                // The stalled connection: the request is taken, nothing
                // ever comes back. Whether the loser is let go is watched.
                let closed = closed_tx.clone();
                held.push(std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut buffer = [0u8; 4096];
                    while matches!(std::io::Read::read(&mut stream, &mut buffer), Ok(n) if n > 0) {}
                    let _ = closed.send(std::time::Instant::now());
                }));
                continue;
            }
            std::thread::spawn(move || {
                let mut writer = stream.try_clone().unwrap();
                let mut reader = BufReader::new(stream);
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 {
                        return;
                    }
                    if header.trim_end().is_empty() {
                        break;
                    }
                }
                let body = br#"{"metas": [{"id": "tt0117107"}]}"#;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                let _ = writer.write_all(head.as_bytes());
                let _ = writer.write_all(body);
            });
        }
    });
    let began = std::time::Instant::now();
    let answer = http::get_addon_json(
        &format!("{origin}/catalog/movie/top.json"),
        10.0,
        &Access::Public(stand_in(std::slice::from_ref(&origin))),
    )
    .unwrap();
    let took = began.elapsed();
    assert_eq!(answer["metas"][0]["id"], "tt0117107");
    assert!(
        took < std::time::Duration::from_secs(4),
        "answered in {took:?}: the stalled connection was waited out"
    );
    assert_eq!(*opened.lock().unwrap(), 2, "one more connection, not more");
    // The attempt that lost is dropped: its connection is closed, not left
    // open for the read timeout.
    let closed = closed_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("the stalled connection was closed once the hedge answered");
    assert!(closed.duration_since(began) < std::time::Duration::from_secs(5));
}

/// A provider that answers at once, gzip-compressed, is asked once: the
/// hedge judges the body as the request does, decompressed within its limit.
#[test]
fn a_compressed_answer_that_comes_at_once_is_not_asked_again() {
    use flate2::write::GzEncoder;
    let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder
        .write_all(br#"{"metas": [{"id": "tt1", "name": "x"}]}"#)
        .unwrap();
    let gz = Arc::new(encoder.finish().unwrap());
    let server = MockServer::start(Arc::new(move |_, s| {
        respond(
            s,
            200,
            &[
                ("Content-Type", "application/json".into()),
                ("Content-Encoding", "gzip".into()),
                ("Content-Length", gz.len().to_string()),
            ],
            &gz,
        )
    }));
    let access = Access::Public(stand_in(std::slice::from_ref(&server.origin())));
    let answer =
        http::get_addon_json(&server.url("/catalog/movie/top.json"), 5.0, &access).unwrap();
    assert_eq!(answer["metas"][0]["id"], "tt1");
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(server.seen().len(), 1, "asked once");
}
