//! WP-03-FIX 01/06: ffprobe and ffmpeg read a source only through the
//! controlled source gateway — with real media, real ffprobe and real ffmpeg.
//!
//! The fixtures are made once per run by the host's ffmpeg into the cargo
//! test directory: a small H.264 + DTS 5.1 Matroska file (its Cues sit at
//! the end, so probing it needs a seek), and an AES-128 HLS rendition behind
//! a master playlist. The upstreams are local servers that answer Range
//! requests; a second local server stands for the place a source must never
//! lead to, and counts every connection it gets.

mod mock;

use mediabox_media_worker::api::inspect_through;
use mediabox_media_worker::inspector::FFprobeConfig;
use mediabox_media_worker::policy::{PlaybackMode, decide, get_profile};
use mediabox_media_worker::proxy::ffmpeg::FFmpegConfig;
use mediabox_media_worker::proxy::gateway::{Grant, SourceGateway, rewrite_playlist};
use mediabox_media_worker::proxy::relay::Relay;
use mediabox_media_worker::proxy::session::{SessionManager, SessionManagerConfig, SessionState};
use mediabox_media_worker::security::{LocalPaths, SourcePolicy};
use mock::{MockServer, Request, respond, write_head};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

// ------------------------------------------------------------------ fixtures

fn fixtures() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("wp03-gateway-fixtures");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("hls/variant")).unwrap();
        let ffmpeg = |args: &[&str]| {
            let status = Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-y"])
                .args(args)
                .current_dir(&dir)
                .status()
                .unwrap();
            assert!(status.success(), "ffmpeg {args:?}");
        };
        // 4 s of H.264 with DTS 5.1: audio a TV needs transcoded to AC-3.
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=25:duration=4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=4",
            "-filter_complex",
            "[1:a]pan=5.1|c0=c0|c1=c0|c2=c0|c3=c0|c4=c0|c5=c0[a]",
            "-map",
            "0:v",
            "-map",
            "[a]",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "25",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "dca",
            "-strict",
            "-2",
            "film.mkv",
        ]);
        // The same picture as AES-128 HLS, 1 s segments.
        std::fs::write(dir.join("hls/variant/key.bin"), [7u8; 16]).unwrap();
        std::fs::write(
            dir.join("keyinfo"),
            format!("key.bin\n{}\n", dir.join("hls/variant/key.bin").display()),
        )
        .unwrap();
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=25:duration=4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=4",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "25",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-f",
            "hls",
            "-hls_time",
            "1",
            "-hls_list_size",
            "0",
            "-hls_key_info_file",
            "keyinfo",
            "-hls_segment_filename",
            "hls/variant/seg%d.ts",
            "hls/variant/index.m3u8",
        ]);
        std::fs::write(
            dir.join("hls/master.m3u8"),
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=320x240\nvariant/index.m3u8\n",
        )
        .unwrap();
        dir
    })
}

fn fixture(path: &str) -> Vec<u8> {
    std::fs::read(fixtures().join(path)).unwrap()
}

// ------------------------------------------------------------------ servers

/// Serves `files` by path with Range, 206 and 416, as a CDN does.
/// Paths under `redirects` answer 302 to their target.
fn file_server(files: HashMap<String, Vec<u8>>, redirects: HashMap<String, String>) -> MockServer {
    MockServer::start(Arc::new(
        move |request: &Request, stream: &mut TcpStream| {
            if let Some(target) = redirects.get(request.path()) {
                respond(
                    stream,
                    302,
                    &[("Location", target.clone()), ("Content-Length", "0".into())],
                    b"",
                );
                return;
            }
            let Some(body) = files.get(request.path()) else {
                respond(stream, 404, &[("Content-Length", "0".into())], b"");
                return;
            };
            serve_range(request, stream, body);
        },
    ))
}

fn serve_range(request: &Request, stream: &mut TcpStream, body: &[u8]) {
    let total = body.len();
    let Some(range) = request
        .header("range")
        .and_then(|r| r.strip_prefix("bytes="))
    else {
        respond(
            stream,
            200,
            &[
                ("Content-Length", total.to_string()),
                ("Accept-Ranges", "bytes".into()),
            ],
            body,
        );
        return;
    };
    let (start, end) = range.split_once('-').unwrap();
    let start: usize = start.parse().unwrap_or(0);
    let end: usize = end
        .parse()
        .map_or(total.saturating_sub(1), |e: usize| e.min(total - 1));
    if start >= total {
        respond(
            stream,
            416,
            &[
                ("Content-Range", format!("bytes */{total}")),
                ("Content-Length", "0".into()),
            ],
            b"",
        );
        return;
    }
    let part = &body[start..=end];
    respond(
        stream,
        206,
        &[
            ("Content-Range", format!("bytes {start}-{end}/{total}")),
            ("Content-Length", part.len().to_string()),
            ("Accept-Ranges", "bytes".into()),
        ],
        part,
    );
}

/// A server that must never be reached: it counts connections, not just
/// requests, and answers anything.
struct Forbidden {
    server: MockServer,
    connections: Arc<AtomicUsize>,
}

fn forbidden() -> Forbidden {
    let connections = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&connections);
    let server = MockServer::start(Arc::new(move |_, stream| {
        count.fetch_add(1, Ordering::SeqCst);
        respond(stream, 200, &[("Content-Length", "6".into())], b"SECRET");
    }));
    Forbidden {
        server,
        connections,
    }
}

impl Forbidden {
    fn hits(&self) -> usize {
        self.connections.load(Ordering::SeqCst) + self.server.seen().len()
    }
}

// ------------------------------------------------------------------ gateway

/// The policy under test: `public` loopback servers stand in for public
/// hosts; nothing else local is allowed.
fn policy(public: &[&MockServer]) -> SourcePolicy {
    SourcePolicy {
        allowed_local_origins: public
            .iter()
            .map(|s| (s.origin(), LocalPaths::Any))
            .collect(),
        resolve_names: false,
        ..SourcePolicy::default()
    }
}

fn gateway(public: &[&MockServer]) -> Arc<SourceGateway> {
    SourceGateway::start(Arc::new(Relay::new(policy(public))), 10.0).unwrap()
}

fn get(url: &str, range: Option<&str>) -> (u16, Vec<u8>) {
    let parsed = url::Url::parse(url).unwrap();
    let mut stream = TcpStream::connect(("127.0.0.1", parsed.port().unwrap())).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut head = format!("GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\n", parsed.path());
    if let Some(range) = range {
        head.push_str(&format!("Range: {range}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    let mut reply = Vec::new();
    let _ = stream.read_to_end(&mut reply);
    let split = reply.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let status = std::str::from_utf8(&reply[9..12]).unwrap().parse().unwrap();
    (status, reply[split + 4..].to_vec())
}

fn ffprobe() -> FFprobeConfig {
    FFprobeConfig {
        timeout_seconds: 20.0,
        ..FFprobeConfig::default()
    }
}

fn film_server() -> MockServer {
    file_server(
        [("/film.mkv".to_string(), fixture("film.mkv"))].into(),
        [("/go".to_string(), "/film.mkv".to_string())].into(),
    )
}

/// Every request an upstream saw came from the relay, never from a child.
fn all_from_the_relay(server: &MockServer) {
    for request in server.seen() {
        assert_eq!(
            request.header("user-agent"),
            Some("MediaBox/1.0"),
            "{request:?}"
        );
    }
}

// ---------------------------------------------------------------- the probe

#[test]
fn ffprobe_reads_a_real_film_through_the_gateway_and_seeks_its_end_index() {
    let upstream = film_server();
    let gateway = gateway(&[&upstream]);
    let source = upstream.url("/film.mkv?token=keep-me");
    let info = inspect_through(&gateway, &source, &ffprobe()).unwrap();
    // The answer is about the source, not the address the probe was given.
    assert_eq!(info.source_url, source);
    assert_eq!(info.video[0].codec.as_deref(), Some("h264"));
    assert_eq!(
        (info.audio[0].codec.as_deref(), info.audio[0].channels),
        (Some("dts"), Some(6))
    );
    let json = info.as_json().to_string();
    assert!(
        !json.contains("/s/") && !json.contains(&format!(":{}", gateway.port())),
        "{json}"
    );
    // Through the relay only.
    all_from_the_relay(&upstream);
    // The grant ended with the probe.
    assert_eq!(gateway.grants(), 0);
}

#[test]
fn a_redirect_is_followed_by_the_relay_and_its_target_must_be_allowed() {
    let upstream = film_server();
    let gateway = gateway(&[&upstream]);
    assert!(inspect_through(&gateway, &upstream.url("/go"), &ffprobe()).is_ok());

    // A public source that redirects to an internal address.
    let inside = forbidden();
    let traitor = file_server(
        HashMap::new(),
        [("/go".to_string(), inside.server.url("/secret"))].into(),
    );
    let gateway = self::gateway(&[&traitor]);
    let error = inspect_through(&gateway, &traitor.url("/go"), &ffprobe()).unwrap_err();
    assert!(
        !error.message.contains(&format!(":{}/s/", gateway.port())),
        "{}",
        error.message
    );
    assert_eq!(inside.hits(), 0, "the internal target was connected to");
    assert_eq!(gateway.grants(), 0);
}

#[test]
fn a_name_that_resolves_inside_at_connect_time_is_never_connected_to() {
    // The name passes validation (it does not resolve when checked); when
    // the relay connects, it resolves to an internal address.
    let inside = forbidden();
    let port = inside.server.port;
    let calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&calls);
    let mut relay = Relay::new(SourcePolicy {
        resolve_names: false,
        ..SourcePolicy::default()
    });
    relay.resolve = Arc::new(move |_, _, _, _: &dyn Fn() -> bool| {
        count.fetch_add(1, Ordering::SeqCst);
        Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
    });
    let gateway = SourceGateway::start(Arc::new(relay), 5.0).unwrap();
    let grant = gateway
        .register(&format!("http://rebind.example:{port}/film.mkv"), None)
        .unwrap();
    assert_eq!(get(grant.url(), None).0, 502);
    assert!(
        calls.load(Ordering::SeqCst) >= 1,
        "the connect-time resolution ran"
    );
    assert_eq!(inside.hits(), 0);
}

#[test]
fn range_and_416_pass_through_the_gateway() {
    let upstream = film_server();
    let gateway = gateway(&[&upstream]);
    let grant = gateway.register(&upstream.url("/film.mkv"), None).unwrap();
    let film = fixture("film.mkv");
    let (status, body) = get(grant.url(), Some("bytes=100-199"));
    assert_eq!((status, body.as_slice()), (206, &film[100..200]));
    let (status, body) = get(grant.url(), Some(&format!("bytes={}-", film.len() - 10)));
    assert_eq!((status, body.as_slice()), (206, &film[film.len() - 10..]));
    assert_eq!(
        get(grant.url(), Some(&format!("bytes={}-", film.len() + 5))).0,
        416
    );
}

// ---------------------------------------------------------- what a token is

#[test]
fn a_token_answers_only_while_its_grant_lives_and_names_nothing_else() {
    let upstream = film_server();
    let gateway = gateway(&[&upstream]);
    let grant = gateway.register(&upstream.url("/film.mkv"), None).unwrap();
    let url = grant.url().to_string();
    assert_eq!(get(&url, Some("bytes=0-0")).0, 206);
    // Not an open proxy: nothing but registered tokens answers.
    let base = format!("http://127.0.0.1:{}", gateway.port());
    for path in [
        "/",
        "/s/",
        "/s/00000000000000000000000000000000",
        "/http://127.0.0.1/",
        &format!("{}/n/0", url.trim_start_matches(&base)),
    ] {
        assert_eq!(get(&format!("{base}{path}"), None).0, 404, "{path}");
    }
    // Revoked when dropped.
    drop(grant);
    assert_eq!(get(&url, None).0, 404);
    assert_eq!(gateway.grants(), 0);

    // A probe's grant also expires on its own.
    let short = gateway
        .register(&upstream.url("/film.mkv"), Some(Duration::from_millis(50)))
        .unwrap();
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(get(short.url(), None).0, 404);
    assert_eq!(gateway.grants(), 0);
    drop(short);

    // Registration is the source policy's: a source that would be refused
    // gets no token.
    let inside = forbidden();
    assert!(gateway.register(&inside.server.url("/x"), None).is_err());
    assert!(gateway.register("ftp://example.com/x", None).is_err());
    // Bounded.
    let held: Vec<Grant> = (0..mediabox_media_worker::proxy::gateway::MAX_GRANTS)
        .map(|_| gateway.register(&upstream.url("/film.mkv"), None).unwrap())
        .collect();
    assert_eq!(
        gateway
            .register(&upstream.url("/film.mkv"), None)
            .unwrap_err()
            .status,
        503
    );
    drop(held);
    assert_eq!(gateway.grants(), 0);
}

#[test]
fn a_probe_that_times_out_leaves_no_grant() {
    // An upstream that answers its head and then never sends a byte.
    let stall = MockServer::start(Arc::new(|_, stream| {
        let _ = write_head(stream, 200, &[("Content-Length", "1000000".into())]);
        std::thread::sleep(Duration::from_secs(4));
    }));
    let gateway = gateway(&[&stall]);
    let began = Instant::now();
    let config = FFprobeConfig {
        timeout_seconds: 1.0,
        ..FFprobeConfig::default()
    };
    assert!(inspect_through(&gateway, &stall.url("/film.mkv"), &config).is_err());
    assert!(
        began.elapsed() < Duration::from_secs(4),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(gateway.grants(), 0);
}

// ---------------------------------------------------------------------- HLS

fn hls_server(extra: &[(&str, &str)]) -> MockServer {
    let mut files: HashMap<String, Vec<u8>> = HashMap::new();
    for entry in std::fs::read_dir(fixtures().join("hls/variant")).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        files.insert(
            format!("/cdn/hls/variant/{name}"),
            fixture(&format!("hls/variant/{name}")),
        );
    }
    files.insert("/cdn/hls/master.m3u8".into(), fixture("hls/master.m3u8"));
    for (path, body) in extra {
        files.insert(path.to_string(), body.as_bytes().to_vec());
    }
    file_server(
        files,
        [("/watch".to_string(), "/cdn/hls/master.m3u8".to_string())].into(),
    )
}

#[test]
fn an_encrypted_hls_stream_is_probed_with_every_resource_through_the_gateway() {
    let upstream = hls_server(&[]);
    let gateway = gateway(&[&upstream]);
    // Through a redirect: relative URIs resolve against where the playlist
    // finally came from.
    let info = inspect_through(&gateway, &upstream.url("/watch"), &ffprobe()).unwrap();
    assert_eq!(info.video[0].codec.as_deref(), Some("h264"));
    assert_eq!(info.audio[0].codec.as_deref(), Some("aac"));
    let paths: Vec<String> = upstream
        .seen()
        .iter()
        .map(|r| r.path().to_string())
        .collect();
    for wanted in [
        "/cdn/hls/master.m3u8",
        "/cdn/hls/variant/index.m3u8",
        "/cdn/hls/variant/key.bin",
        "/cdn/hls/variant/seg0.ts",
    ] {
        assert!(paths.iter().any(|p| p == wanted), "{wanted} in {paths:?}");
    }
    all_from_the_relay(&upstream);
    assert_eq!(gateway.grants(), 0);
}

#[test]
fn an_hls_resource_the_gateway_cannot_vouch_for_is_never_opened() {
    let inside = forbidden();
    let secret = inside.server.url("/seg.ts");
    let cases = [
        format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\n{secret}\n#EXT-X-ENDLIST\n"),
        format!(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"{}\"\n#EXTINF:1,\nseg0.ts\n#EXT-X-ENDLIST\n",
            inside.server.url("/key")
        ),
        format!(
            "#EXTM3U\n#EXT-X-MAP:URI=\"{}\"\n#EXTINF:1,\nseg0.ts\n#EXT-X-ENDLIST\n",
            inside.server.url("/init.mp4")
        ),
        format!(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\n{}\n",
            inside.server.url("/v.m3u8")
        ),
        "#EXTM3U\n#EXTINF:1,\nfile:///etc/passwd\n#EXT-X-ENDLIST\n".to_string(),
        "#EXTM3U\n#EXTINF:1,\ndata:video/mp2t;base64,R0dHRw==\n#EXT-X-ENDLIST\n".to_string(),
        "ffconcat version 1.0\nfile '/etc/passwd'\n".to_string(),
        "<?xml version=\"1.0\"?><MPD><BaseURL>http://127.0.0.1/</BaseURL></MPD>".to_string(),
    ];
    for (index, body) in cases.iter().enumerate() {
        let path = format!("/cdn/bad{index}.m3u8");
        let upstream = hls_server(&[(&path, body)]);
        let gateway = gateway(&[&upstream]);
        assert!(
            inspect_through(&gateway, &upstream.url(&path), &ffprobe()).is_err(),
            "{body}"
        );
        assert_eq!(gateway.grants(), 0);
    }
    assert_eq!(inside.hits(), 0, "an internal address was connected to");
}

#[test]
fn a_playlist_is_bounded_and_rewritten_whole() {
    let base = "http://cdn.example/a/index.m3u8";
    let mut named = Vec::new();
    let out = rewrite_playlist("#EXTM3U\r\n#EXTINF:1,\r\n../b/seg.ts?x=1\r\n", base, |u| {
        named.push(u.to_string());
        Ok("http://127.0.0.1:1/s/t/n/i.ts".into())
    })
    .unwrap();
    assert_eq!(named, ["http://cdn.example/b/seg.ts?x=1"]);
    assert!(!out.contains("cdn.example"));
    // Larger than the gateway reads: refused, not truncated.
    let huge = format!("#EXTM3U\n{}", "#EXTINF:1,\nseg.ts\n".repeat(400_000));
    let upstream = hls_server(&[("/cdn/huge.m3u8", &huge)]);
    let gateway = gateway(&[&upstream]);
    let grant = gateway
        .register(&upstream.url("/cdn/huge.m3u8"), None)
        .unwrap();
    assert_eq!(get(grant.url(), None).0, 502);
}

// ------------------------------------------------------------- the sessions

fn manager(
    gateway: &Arc<SourceGateway>,
    policy: SourcePolicy,
    start_timeout: f64,
    binary: &str,
) -> SessionManager {
    SessionManager::new(SessionManagerConfig {
        source_policy: policy,
        ffmpeg: FFmpegConfig {
            binary: binary.into(),
            start_timeout_seconds: start_timeout,
            ..FFmpegConfig::default()
        },
        gateway: Some(Arc::clone(gateway)),
        ..SessionManagerConfig::default()
    })
}

fn drain(mut chunks: Box<dyn mediabox_media_worker::body::Chunks>) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(block) = chunks.next_chunk() {
        out.extend_from_slice(&block);
    }
    out
}

fn probe_bytes(bytes: &[u8]) -> String {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("wp03-gateway-out");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(format!(
        "out-{}.mkv",
        std::process::id() as u64 * 1000 + bytes.len() as u64 % 997
    ));
    std::fs::write(&file, bytes).unwrap();
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,channels",
            "-of",
            "csv=p=0",
        ])
        .arg(&file)
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&file);
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn a_real_ffmpeg_remuxes_and_transcodes_through_the_gateway() {
    let upstream = film_server();
    let gateway = gateway(&[&upstream]);
    let source = upstream.url("/film.mkv");
    let info = inspect_through(&gateway, &source, &ffprobe()).unwrap();
    let profile = get_profile(None).unwrap();
    let transcode = decide(&info, &profile, None);
    assert_eq!(
        transcode.mode,
        PlaybackMode::DirectWithAudioTranscode,
        "{:?}",
        transcode.reasons
    );
    let mut remux = transcode.clone();
    remux.mode = PlaybackMode::Remux;
    remux.audio.track = None;

    let sessions = manager(&gateway, policy(&[&upstream]), 45.0, "ffmpeg");
    for (decision, wanted) in [(&transcode, "ac3,6"), (&remux, "h264")] {
        let session = sessions
            .create(&source, decision, None, None, None)
            .unwrap();
        // The public view is the source's; the child was given the gateway.
        assert_eq!(session.source, source);
        let output = drain(sessions.attach(&session.session_id).unwrap());
        let streams = probe_bytes(&output);
        let stderr =
            String::from_utf8_lossy(&sessions.get(&session.session_id).unwrap().stderr).to_string();
        assert!(
            streams.contains("h264"),
            "{streams} ({} bytes) {stderr}",
            output.len()
        );
        assert!(streams.contains(wanted), "{streams}");
        let pid = sessions.get(&session.session_id).unwrap().pid;
        assert!(pid.is_some());
        sessions.stop(&session.session_id, "test");
        let view = sessions.get(&session.session_id).unwrap();
        assert!(!String::from_utf8_lossy(&view.stderr).contains("/s/"));
        assert!(
            !view
                .as_json()
                .to_string()
                .contains(&format!("127.0.0.1:{}", gateway.port()))
        );
    }
    // A session that starts part-way in seeks through the Cues at the end of
    // the file: a Range request past its middle, served through the gateway.
    let total = fixture("film.mkv").len();
    let before = upstream.seen().len();
    let session = sessions
        .create(&source, &remux, Some(2.0), None, None)
        .unwrap();
    let output = drain(sessions.attach(&session.session_id).unwrap());
    assert!(probe_bytes(&output).contains("h264"));
    sessions.stop(&session.session_id, "test");
    let seeks: Vec<usize> = upstream.seen()[before..]
        .iter()
        .filter_map(|r| {
            r.header("range")?
                .strip_prefix("bytes=")?
                .split('-')
                .next()?
                .parse()
                .ok()
        })
        .collect();
    assert!(
        seeks.iter().any(|start| *start > total / 2),
        "{seeks:?} of {total}"
    );
    all_from_the_relay(&upstream);
    assert_eq!(gateway.grants(), 0, "a stopped session holds no grant");
    sessions.shutdown();
}

#[test]
fn a_session_grant_lives_exactly_as_long_as_the_session() {
    let upstream = film_server();
    let gateway = gateway(&[&upstream]);
    let source = upstream.url("/film.mkv");
    let info = inspect_through(&gateway, &source, &ffprobe()).unwrap();
    let decision = decide(&info, &get_profile(None).unwrap(), None);
    let sessions = manager(&gateway, policy(&[&upstream]), 45.0, "ffmpeg");
    let id = sessions
        .create(&source, &decision, None, None, None)
        .unwrap()
        .session_id;
    assert_eq!(gateway.grants(), 1);
    sessions.stop(&id, "test");
    assert_eq!(gateway.grants(), 0);
    let _again = sessions
        .create(&source, &decision, None, None, None)
        .unwrap();
    assert_eq!(gateway.grants(), 1);
    sessions.shutdown();
    assert_eq!(gateway.grants(), 0, "shutdown revokes every grant");
}

// ---------------------------------------------- the first byte (finding 06)

/// A fake ffmpeg that writes nothing, and leaves a grandchild that writes
/// nothing either; both record their pid.
fn silent_ffmpeg(dir: &Path) -> String {
    let script = dir.join("silent-ffmpeg");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nsleep 300 &\necho $! > {0}/grandchild\necho $$ > {0}/child\nwait\n",
            dir.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    script.display().to_string()
}

fn gone(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            stat.rsplit_once(')')
                .and_then(|(_, r)| r.split_whitespace().next())
                == Some("Z")
        }
        Err(_) => true,
    }
}

fn read_pid(path: PathBuf) -> i32 {
    for _ in 0..100 {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(pid) = text.trim().parse()
        {
            return pid;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("{path:?}");
}

fn silent_lab(
    name: &str,
) -> (
    PathBuf,
    MockServer,
    Arc<SourceGateway>,
    mediabox_media_worker::policy::PlaybackDecision,
) {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("wp03-silent-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let upstream = film_server();
    let gateway = gateway(&[&upstream]);
    let info = inspect_through(&gateway, &upstream.url("/film.mkv"), &ffprobe()).unwrap();
    let decision = decide(&info, &get_profile(None).unwrap(), None);
    (dir, upstream, gateway, decision)
}

#[test]
fn a_child_that_never_writes_is_ended_at_its_start_deadline() {
    let (dir, upstream, gateway, decision) = silent_lab("deadline");
    let sessions = manager(&gateway, policy(&[&upstream]), 0.8, &silent_ffmpeg(&dir));
    let id = sessions
        .create(&upstream.url("/film.mkv"), &decision, None, None, None)
        .unwrap()
        .session_id;
    let began = Instant::now();
    let error = sessions
        .attach(&id)
        .err()
        .expect("no stream from a silent child");
    let waited = began.elapsed();
    assert_eq!(
        (error.code.as_str(), error.status),
        ("SESSION_START_TIMEOUT", 504)
    );
    assert!(
        waited >= Duration::from_millis(700) && waited < Duration::from_secs(4),
        "{waited:?}"
    );
    let view = sessions.get(&id).unwrap();
    assert_eq!(view.state, SessionState::Failed);
    assert_eq!(view.clients, 0);
    // The child and the grandchild it left are both gone; the grant too.
    assert!(gone(read_pid(dir.join("child"))));
    let grandchild = read_pid(dir.join("grandchild"));
    for _ in 0..50 {
        if gone(grandchild) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(gone(grandchild), "the grandchild outlived its session");
    assert_eq!(gateway.grants(), 0);
    sessions.shutdown();
}

#[test]
fn a_stop_ends_the_wait_for_the_first_byte_at_once() {
    let (dir, upstream, gateway, decision) = silent_lab("stop");
    let sessions = manager(&gateway, policy(&[&upstream]), 45.0, &silent_ffmpeg(&dir));
    let id = sessions
        .create(&upstream.url("/film.mkv"), &decision, None, None, None)
        .unwrap()
        .session_id;
    let waiter = {
        let (sessions, id) = (sessions.clone(), id.clone());
        std::thread::spawn(move || {
            let began = Instant::now();
            let attached = sessions.attach(&id).map(drain);
            (attached, began.elapsed())
        })
    };
    read_pid(dir.join("child"));
    std::thread::sleep(Duration::from_millis(200));
    let began = Instant::now();
    sessions.stop(&id, "viewer left");
    let (attached, waited) = waiter.join().unwrap();
    assert!(
        began.elapsed() < Duration::from_secs(7),
        "stop waited {:?}",
        began.elapsed()
    );
    assert!(waited < Duration::from_secs(10), "attach waited {waited:?}");
    // Ended without a byte: an empty stream, never a hang.
    assert!(attached.map(|bytes| bytes.is_empty()).unwrap_or(true));
    assert_eq!(sessions.get(&id).unwrap().state, SessionState::Stopped);
    assert_eq!(gateway.grants(), 0);
    let _ = Mutex::new(());
    sessions.shutdown();
}

#[test]
fn the_first_byte_is_kept_and_a_slow_start_within_the_deadline_plays() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("wp03-slow-start");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("slow-ffmpeg");
    std::fs::write(
        &script,
        "#!/bin/sh\nsleep 0.4\nprintf FIRST\nsleep 0.3\nprintf REST\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let upstream = film_server();
    let gateway = gateway(&[&upstream]);
    let info = inspect_through(&gateway, &upstream.url("/film.mkv"), &ffprobe()).unwrap();
    let decision = decide(&info, &get_profile(None).unwrap(), None);
    let sessions = manager(
        &gateway,
        policy(&[&upstream]),
        3.0,
        &script.display().to_string(),
    );
    let id = sessions
        .create(&upstream.url("/film.mkv"), &decision, None, None, None)
        .unwrap()
        .session_id;
    assert_eq!(drain(sessions.attach(&id).unwrap()), b"FIRSTREST");
    sessions.shutdown();
}

#[test]
fn active_gateway_bodies_close_on_revocation_and_expiry() {
    for ttl in [None, Some(Duration::from_secs(2))] {
        let (closed, observed) = std::sync::mpsc::channel();
        let upstream = MockServer::start(Arc::new(move |_, stream| {
            write_head(
                stream,
                206,
                &[
                    ("Content-Range", "bytes 100-199/1000".into()),
                    ("Content-Length", "100".into()),
                ],
            )
            .unwrap();
            stream.write_all(b"x").unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut byte = [0];
            let eof = match stream.read(&mut byte) {
                Ok(0) => true,
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => true,
                _ => false,
            };
            let _ = closed.send(eof);
        }));
        let gateway = gateway(&[&upstream]);
        let grant = gateway.register(&upstream.url("/film"), ttl).unwrap();
        let parsed = url::Url::parse(grant.url()).unwrap();
        let mut client = TcpStream::connect(("127.0.0.1", gateway.port())).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        write!(
            client,
            "GET {} HTTP/1.1\r\nHost: localhost\r\nRange: bytes=100-199\r\n\r\n",
            parsed.path()
        )
        .unwrap();
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") {
            client.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        assert!(head.starts_with(b"HTTP/1.1 206"));
        client.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"x");
        let held = if ttl.is_none() {
            drop(grant);
            None
        } else {
            Some(grant)
        };
        match client.read(&mut byte) {
            Ok(0) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            result => panic!("downstream did not close: {result:?}"),
        }
        assert!(observed.recv_timeout(Duration::from_secs(3)).unwrap());
        assert_eq!(gateway.grants(), 0);
        assert_eq!(upstream.seen().len(), 1, "cancel must not resume a body");
        drop(held);
        gateway.shutdown();
    }
}
