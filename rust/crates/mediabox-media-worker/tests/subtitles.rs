//! The subtitle system through the media core's own routes
//! (`media/tests/test_subtitles.py`).
//!
//! A local HTTP server stands in for the subtitle addon's file host and for
//! the streaming server (its `/opensubHash`); the listener is a synthetic
//! film, so a sync's right answer is known. Nothing here touches the network
//! or a player.
//!
//! As in the reference, the stand-in server is "the streaming server". The
//! worker grants the streaming server's origin its media paths only, so the
//! service under test is given the stand-in as a public host instead
//! (`LocalPaths::Any`), as the other ported tests do.

mod mock;
mod subsynth;

use mediabox_media_worker::api::{MediaCore, Response};
use mediabox_media_worker::config::MediaCoreConfig;
use mediabox_media_worker::http::HttpResponse;
use mediabox_media_worker::inspector::{
    AudioTrack, ChromaSubsampling, ColorRange, Container, HdrFormat, MediaInfo, SubtitleTrack,
    VideoTrack,
};
use mediabox_media_worker::security::{LocalPaths, SourcePolicy};
use mediabox_media_worker::stremio::addons::{parse_stream, parse_subtitles, resource_url};
use mediabox_media_worker::stremio::models::{Addon, Subtitle, SubtitleSource};
use mediabox_media_worker::subtitles::audio::{ListenConfig, ffmpeg_argv, has_centre};
use mediabox_media_worker::subtitles::eligibility::{self, Thresholds};
use mediabox_media_worker::subtitles::mkv::{self, ContainerIndex, Track};
use mediabox_media_worker::subtitles::opensubtitles::{
    Call, Credentials, OpenSubtitlesCom, system_clock,
};
use mediabox_media_worker::subtitles::pyfloat as pf;
use mediabox_media_worker::subtitles::runner::Engine;
use mediabox_media_worker::subtitles::service::{
    DEFAULT_MAX_BYTES, ServiceConfig, SubtitleService, opensubtitles_hash, rank,
};
use mediabox_media_worker::subtitles::sync::{self as engine, Interval, frame_rate_ratios};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use subsynth::{
    Rendition, cut, dialogue, film, invert, listen, on_timeline, picture_events, rendition,
};

const BASE: &str = "http://127.0.0.1:8790";

fn sub(id: &str, url: &str, language: &str, addon: Option<&str>) -> Subtitle {
    Subtitle {
        id: id.into(),
        url: url.into(),
        language: Some(language.into()),
        addon_id: addon.map(str::to_string),
        ..Subtitle::default()
    }
}

/// Subtitles as a subtitle addon answers them, credited by its name.
fn addon(entries: Value) -> Vec<Subtitle> {
    parse_subtitles(
        Some(&entries),
        Some("an-addon"),
        SubtitleSource::Addon,
        Some("OpenSubtitles v3"),
    )
}

fn srt(cues: &[Interval]) -> Vec<u8> {
    let stamp = |t: f64| {
        // `int(round(t * 1000))`: Python's round, half to even.
        let ms = pf::round(t * 1000.0, 0) as i64;
        format!(
            "{:02}:{:02}:{:02},{:03}",
            ms / 3_600_000,
            ms / 60000 % 60,
            ms / 1000 % 60,
            ms % 1000
        )
    };
    cues.iter()
        .enumerate()
        .map(|(i, (a, b))| {
            format!(
                "{}\n{} --> {}\nsatır {}\n",
                i + 1,
                stamp(*a),
                stamp(*b),
                i + 1
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes()
}

fn replace(haystack: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < haystack.len() {
        if haystack[i..].starts_with(from) {
            out.extend_from_slice(to);
            i += from.len();
        } else {
            out.push(haystack[i]);
            i += 1;
        }
    }
    out
}

type Files = Arc<Mutex<HashMap<String, Vec<u8>>>>;

/// The addon's file host and the streaming server's `/opensubHash`.
fn files_server(files: &Files) -> mock::MockServer {
    let files = Arc::clone(files);
    mock::MockServer::start(Arc::new(move |request, stream| {
        let body = if request.path().starts_with("/opensubHash") {
            serde_json::to_vec(&json!({"result": {"hash": "00ff00ff00ff00ff", "size": 123456789}}))
                .unwrap()
        } else if let Some(body) = files.lock().unwrap().get(request.path()) {
            body.clone()
        } else {
            mock::respond(stream, 404, &[], b"");
            return;
        };
        mock::respond(
            stream,
            200,
            &[("Content-Length", body.len().to_string())],
            &body,
        );
    }))
}

#[derive(Debug, Clone)]
struct AddonCall {
    video_id: Option<String>,
    extra: Vec<(String, String)>,
}

struct Reply {
    status: u16,
    json: Value,
    body: Vec<u8>,
}

struct Harness {
    server: mock::MockServer,
    origin: String,
    files: Files,
    core: MediaCore,
    service: Arc<SubtitleService>,
    addon_subtitles: Arc<Mutex<Vec<Subtitle>>>,
    addon_calls: Arc<Mutex<Vec<AddonCall>>>,
    film: Arc<subsynth::Film>,
    heard_calls: Arc<Mutex<Vec<Interval>>>,
    heard_centre: Arc<Mutex<Vec<bool>>>,
}

fn directory(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("wp04-subtitles")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn engine_program() -> Engine {
    Engine {
        program: PathBuf::from(env!("CARGO_BIN_EXE_mediabox-media-worker")),
    }
}

impl Harness {
    fn new(name: &str) -> Self {
        let files: Files = Arc::default();
        let server = files_server(&files);
        let origin = server.origin();
        let cache = directory(name);
        let cache_dir = cache.to_string_lossy().into_owned();
        let mut core = MediaCore::new(MediaCoreConfig {
            streaming_server_url: origin.clone(),
            base_url: BASE.into(),
            subtitle_cache_dir: Some(cache_dir.clone()),
            stremio_api_url: mock::closed_origin(),
            ..MediaCoreConfig::default()
        })
        .unwrap();
        let policy = SourcePolicy {
            allowed_local_origins: [(origin.clone(), LocalPaths::Any)].into_iter().collect(),
            resolve_names: false,
            ..SourcePolicy::default()
        };
        let service = Arc::new(
            SubtitleService::new(
                ServiceConfig {
                    root: Some(cache_dir),
                    base_url: BASE.into(),
                    streaming_server_url: origin.clone(),
                    ffmpeg: "ffmpeg".into(),
                    max_bytes: DEFAULT_MAX_BYTES,
                    policy,
                    gateway: None,
                    engine: engine_program(),
                    opensubtitles: Some(Arc::new(OpenSubtitlesCom::networked(
                        Credentials::default(),
                        Some(cache.as_path()),
                    ))),
                },
                Some(Arc::clone(&core.stremio)),
                Arc::new(|_| true),
            )
            .unwrap(),
        );
        core.subtitles = Arc::clone(&service);

        let addon_subtitles: Arc<Mutex<Vec<Subtitle>>> = Arc::default();
        let addon_calls: Arc<Mutex<Vec<AddonCall>>> = Arc::default();
        let film = Arc::new(film(1));
        let heard_calls: Arc<Mutex<Vec<Interval>>> = Arc::default();
        let heard_centre: Arc<Mutex<Vec<bool>>> = Arc::default();
        let (offered, asked) = (Arc::clone(&addon_subtitles), Arc::clone(&addon_calls));
        let (heard, centres, played) = (
            Arc::clone(&heard_calls),
            Arc::clone(&heard_centre),
            Arc::clone(&film),
        );
        service.set_hooks(|hooks| {
            hooks.addon_subtitles = Arc::new(move |_, _, video_id, extra| {
                asked.lock().unwrap().push(AddonCall {
                    video_id: video_id.map(str::to_string),
                    extra: extra.to_vec(),
                });
                Ok(offered.lock().unwrap().clone())
            });
            hooks.listen = Arc::new(move |request| {
                let span = (request.start, request.start + request.length);
                heard.lock().unwrap().push(span);
                centres.lock().unwrap().push(request.centre);
                Ok((listen(&played.heard, &[span]).remove(0), 0))
            });
            hooks.align = Arc::new(|cues, windows, duration, ratios, _| {
                Ok(engine::align(cues, windows, None, Some(duration), ratios))
            });
            // No real media session behind these: the film is always "playing".
            hooks.alive = Arc::new(|_| true);
        });
        Self {
            server,
            origin,
            files,
            core,
            service,
            addon_subtitles,
            addon_calls,
            film,
            heard_calls,
            heard_centre,
        }
    }

    fn call(&self, method: &str, path: &str, body: Option<Value>) -> Reply {
        let raw = body.map(|b| serde_json::to_vec(&b).unwrap());
        let response: Response = self.core.handle(method, path, raw.as_deref());
        let json = if response.headers[0].1.starts_with("application/json") {
            response.json()
        } else {
            Value::Null
        };
        Reply {
            status: response.status,
            json,
            body: response.body,
        }
    }

    fn register(
        &self,
        session: &str,
        stream: Option<&Value>,
        source: Option<&str>,
        info: Option<&MediaInfo>,
    ) {
        let source = source.map_or_else(
            || format!("{}/{}/0", self.origin, "a".repeat(40)),
            str::to_string,
        );
        self.service
            .register(session, &source, info, stream.and_then(Value::as_object))
            .unwrap();
    }

    fn file(&self, path: &str, body: Vec<u8>) {
        self.files.lock().unwrap().insert(path.into(), body);
    }

    fn offer(&self, subtitles: Vec<Subtitle>) {
        *self.addon_subtitles.lock().unwrap() = subtitles;
    }

    fn wait(&self, job: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(120);
        while Instant::now() < deadline {
            let reply = self.call("GET", &format!("/media/subtitles/sync/{job}"), None);
            assert_eq!(reply.status, 200);
            if reply.json["state"] != "running" {
                return reply.json;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the sync did not finish");
    }

    fn heard(&self) -> Vec<Interval> {
        self.heard_calls.lock().unwrap().clone()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.core.shutdown();
        let _ = &self.server;
    }
}

fn path_of(url: &Value) -> String {
    url.as_str().unwrap()[BASE.len()..].to_string()
}

fn close(actual: &Value, expected: f64, delta: f64) {
    let actual = actual
        .as_f64()
        .unwrap_or_else(|| panic!("not a number: {actual}"));
    assert!(
        (actual - expected).abs() <= delta,
        "{actual} is not {expected} ± {delta}"
    );
}

// ---------------------------------------------------- StreamBoundSubtitles

fn descriptor() -> Value {
    json!({
        "name": "Torrentio",
        "infoHash": "A".repeat(40),
        "fileIdx": 2,
        "behaviorHints": {"filename": "Film.2012.1080p.BluRay.x264-GRP.mkv"},
        "subtitles": [
            {"id": "s1", "url": "https://example.org/tr.srt", "lang": "tur", "label": "BluRay GRP"},
            {"id": "s2", "url": "https://example.org/en.vtt", "lang": "eng"},
            {"lang": "eng"},
        ],
    })
}

#[test]
fn they_survive_parsing() {
    let stream = parse_stream(descriptor().as_object().unwrap(), Some("torrentio"));
    let ids: Vec<&str> = stream.subtitles.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["s1", "s2"]);
    assert_eq!(stream.subtitles[0].language.as_deref(), Some("tur"));
    assert_eq!(stream.subtitles[0].label.as_deref(), Some("BluRay GRP"));
    assert_eq!(stream.subtitles[0].source, SubtitleSource::Stream);
}

#[test]
fn they_survive_the_round_trip_through_a_client() {
    let stream = parse_stream(descriptor().as_object().unwrap(), Some("torrentio"));
    let again = parse_stream(stream.as_json().as_object().unwrap(), Some("torrentio"));
    assert_eq!(again.subtitles, stream.subtitles);
}

#[test]
fn a_stream_without_them_has_none() {
    let stream = parse_stream(json!({"url": "https://x/y.mkv"}).as_object().unwrap(), None);
    assert!(stream.subtitles.is_empty());
}

// --------------------------------------------------------- AddonSubtitles

#[test]
fn labels_and_hash_matches_are_read_not_guessed() {
    let found = parse_subtitles(
        Some(&json!([
            {"id": "1", "url": "https://s/1", "lang": "tur", "m": "h"},
            {"id": "2", "url": "https://s/2", "language": "eng", "name": "WEB-DL"},
            {"id": "3", "url": "https://s/3", "lang": "eng", "m": "i"},
        ])),
        Some("opensubtitles"),
        SubtitleSource::Addon,
        None,
    );
    let seen: Vec<(bool, Option<&str>)> = found
        .iter()
        .map(|s| (s.hash_match, s.label.as_deref()))
        .collect();
    assert_eq!(seen, [(true, None), (false, Some("WEB-DL")), (false, None)]);
    assert!(found.iter().all(|s| s.source == SubtitleSource::Addon));
}

/// The reference replaced `get_json` to see the address; here the address
/// `AddonClient::subtitles` asks is built by `resource_url`, and is looked
/// at directly.
#[test]
fn the_request_carries_the_file() {
    let addon = Addon {
        transport_url: "https://a/manifest.json".into(),
        base_url: "https://a".into(),
        id: "a".into(),
        name: "a".into(),
        resources: vec!["subtitles".into()],
        ..Addon::default()
    };
    let extra = [
        ("videoHash".to_string(), "abc".to_string()),
        ("videoSize".to_string(), "42".to_string()),
        ("filename".to_string(), "F.mkv".to_string()),
    ];
    assert_eq!(
        resource_url(&addon, "subtitles", "movie", "tt1", &extra),
        "https://a/subtitles/movie/tt1/filename=F.mkv&videoHash=abc&videoSize=42.json"
    );
}

// ---------------------------------------------------------------- Ranking

#[test]
fn the_files_own_first_then_language_then_hash() {
    let mut c = sub("c", "u3", "tur", None);
    c.hash_match = true;
    let mut d = sub("d", "u4", "eng", None);
    d.source = SubtitleSource::Stream;
    let mut e = sub("e", "u5", "tur", None);
    e.label = Some("Film 2012 BluRay GRP".into());
    let subtitles = vec![
        sub("a", "u1", "eng", None),
        sub("b", "u2", "tur", None),
        c,
        d,
        e,
    ];
    let order: Vec<String> = rank(
        &subtitles,
        &["tr".to_string(), "en".to_string()],
        Some("Film.2012.1080p.BluRay.x264-GRP.mkv"),
        None,
        &[],
    )
    .into_iter()
    .map(|s| s.id)
    .collect();
    assert_eq!(order, ["d", "c", "e", "b", "a"]);
}

#[test]
fn test_opensubtitles_hash() {
    let first: Vec<u8> = (0..256).flat_map(|_| 0..=255u8).collect();
    let last: Vec<u8> = (0..256).flat_map(|_| (0..=255u8).rev()).collect();
    let size: u64 = 10_000_000;
    // `struct.iter_unpack("<Q", block)`, summed modulo 2**64.
    let mut expected = size;
    for block in [&first, &last] {
        for word in block.chunks(8) {
            expected = expected.wrapping_add(u64::from_le_bytes(word.try_into().unwrap()));
        }
    }
    assert_eq!(
        opensubtitles_hash(&first, &last, size as i64),
        format!("{expected:016x}")
    );
}

// ---------------------------------------------------------------- Prepare

#[test]
fn stream_and_addon_subtitles_in_one_ranked_list() {
    let h = Harness::new("prepare-ranked");
    let mut stream = descriptor();
    stream["subtitles"] =
        json!([{"id": "s1", "url": format!("{}/stream.srt", h.origin), "lang": "eng"}]);
    let session = "s".repeat(32);
    h.register(&session, Some(&stream), None, None);
    let mut hashed = sub(
        "o3",
        &format!("{}/tr-hash.srt", h.origin),
        "tur",
        Some("opensubtitles"),
    );
    hashed.hash_match = true;
    h.offer(vec![
        sub(
            "o1",
            &format!("{}/en.srt", h.origin),
            "eng",
            Some("opensubtitles"),
        ),
        sub(
            "o2",
            &format!("{}/tr.srt", h.origin),
            "tur",
            Some("opensubtitles"),
        ),
        hashed,
    ]);
    let reply = h.call(
        "POST",
        "/media/subtitles/prepare",
        Some(json!({"sessionId": session, "type": "series", "id": "tt1", "videoId": "tt1:1:2", "languages": ["tur"]})),
    );
    assert_eq!(reply.status, 200, "{}", reply.json);
    let sources: Vec<(String, String, bool)> = reply.json["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["source"].as_str().unwrap().to_string(),
                c["language"].as_str().unwrap().to_string(),
                c["hashMatch"].as_bool().unwrap(),
            )
        })
        .collect();
    let expected = [
        ("stream_external", "en", false),
        ("addon_external", "tr", true),
        ("addon_external", "tr", false),
        ("addon_external", "en", false),
    ];
    assert_eq!(
        sources,
        expected
            .map(|(s, l, m)| (s.to_string(), l.to_string(), m))
            .to_vec()
    );
    // The addon was asked about the episode, with what is known of the file.
    let call = h.addon_calls.lock().unwrap()[0].clone();
    assert_eq!(call.video_id.as_deref(), Some("tt1:1:2"));
    assert_eq!(
        call.extra,
        [
            ("videoHash".to_string(), "00ff00ff00ff00ff".to_string()),
            ("videoSize".to_string(), "123456789".to_string()),
            (
                "filename".to_string(),
                "Film.2012.1080p.BluRay.x264-GRP.mkv".to_string()
            ),
        ]
    );
    assert_eq!(
        reply.json["video"]["identity"],
        "osh:00ff00ff00ff00ff:123456789"
    );
}

#[test]
fn unknown_values_are_not_invented() {
    let h = Harness::new("prepare-unknown");
    let session = "t".repeat(32);
    h.register(
        &session,
        None,
        Some(&format!("{}/{}/0", h.origin, "b".repeat(40))),
        None,
    );
    h.service
        .set_hooks(|hooks| hooks.opensub_hash = Arc::new(|_| Ok(None)));
    let reply = h.call(
        "POST",
        "/media/subtitles/prepare",
        Some(json!({"sessionId": session, "type": "movie", "id": "tt2"})),
    );
    assert_eq!(reply.status, 200);
    assert!(h.addon_calls.lock().unwrap()[0].extra.is_empty());
    assert!(reply.json["video"]["videoHash"].is_null());
}

#[test]
fn an_unknown_session() {
    let h = Harness::new("prepare-unknown-session");
    let reply = h.call(
        "POST",
        "/media/subtitles/prepare",
        Some(json!({"sessionId": "u".repeat(32)})),
    );
    assert_eq!(reply.status, 404);
}

// ----------------------------------------------------------- CleanInstall

/// A clean installation: no OpenSubtitles.com credentials anywhere. The
/// credential-free v3 addon is the list; OpenSubtitles.com says it is not
/// configured instead of being silently missing.
#[test]
fn without_credentials_v3_answers_and_the_direct_provider_says_why_it_is_absent() {
    let h = Harness::new("clean-install");
    assert!(!h.service.opensubtitles().unwrap().configured());
    h.offer(addon(
        json!([{"id": "v1", "url": format!("{}/v3.srt", h.origin), "lang": "tur"}]),
    ));
    let session = "c".repeat(32);
    h.register(&session, None, None, None);
    let reply = h.call(
        "POST",
        "/media/subtitles/prepare",
        Some(
            json!({"sessionId": session, "type": "movie", "id": "tt0780504", "languages": ["tur"]}),
        ),
    );
    assert_eq!(reply.status, 200, "{}", reply.json);
    let named: Vec<(Value, Value)> = reply.json["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["provider"].clone(), c["providerName"].clone()))
        .collect();
    assert_eq!(
        named,
        [(json!("opensubtitles_v3"), json!("OpenSubtitles v3"))]
    );
    let direct = &reply.json["providers"]["opensubtitles_com"];
    assert_eq!(
        (&direct["state"], &direct["configured"]),
        (&json!("not-configured"), &json!(false))
    );
    // Nothing secret in what the interface is given.
    let shown = reply.json["providers"]
        .to_string()
        .to_lowercase()
        .replace("monkey", "");
    assert!(!shown.contains("key"), "{shown}");
    assert!(reply.json.get("sources").is_some());
}

// ------------------------------------------------------------ LoadAndSync

const FILM: &str = "file:///srv/films/Film.2012.1080p.BluRay.x264-GRP.mkv";

fn d_session() -> String {
    "d".repeat(32)
}

impl Harness {
    fn prepared(
        &self,
        body: Vec<u8>,
        language: &str,
        session: &str,
        source: &str,
        info: Option<&MediaInfo>,
    ) -> Value {
        self.file("/sub.srt", body);
        self.offer(vec![sub(
            "x",
            &format!("{}/sub.srt", self.origin),
            language,
            Some("opensubtitles"),
        )]);
        self.register(session, None, Some(source), info);
        let answer = self.call(
            "POST",
            "/media/subtitles/prepare",
            Some(json!({"sessionId": session, "type": "movie", "id": "tt3"})),
        );
        let loaded = self.call(
            "POST",
            "/media/subtitles/load",
            Some(json!({"sessionId": session, "candidate": answer.json["candidates"][0]["id"]})),
        );
        assert_eq!(loaded.status, 200, "{}", loaded.json);
        loaded.json
    }

    fn prepared_film(&self, body: Vec<u8>) -> Value {
        self.prepared(body, "tur", &d_session(), FILM, None)
    }

    fn sync(&self, key: &Value, session: &str, position: Option<f64>) -> Value {
        let reply = self.call(
            "POST",
            "/media/subtitles/sync",
            Some(json!({"sessionId": session, "key": key, "duration": self.film.duration, "position": position})),
        );
        assert_eq!(reply.status, 202, "{}", reply.json);
        self.wait(reply.json["job"].as_str().unwrap())
    }
}

#[test]
fn an_addon_subtitle_reaches_the_player_on_the_loopback() {
    let h = Harness::new("load-loopback");
    let body = replace(
        &srt(&[(1.0, 2.0), (3.0, 4.0), (5.0, 6.0)]),
        "satır".as_bytes(),
        "ğüşİ".as_bytes(),
    );
    let loaded = h.prepared_film(body);
    let url = loaded["url"].as_str().unwrap();
    assert!(
        url.starts_with("http://127.0.0.1:8790/media/subtitles/file/"),
        "{url}"
    );
    assert!(url.ends_with(".srt"));
    assert_eq!(loaded["format"], "srt");
    let reply = h.call("GET", &path_of(&loaded["url"]), None);
    assert_eq!(reply.status, 200);
    assert!(String::from_utf8(reply.body).unwrap().contains("ğüşİ"));
}

#[test]
fn a_loaded_subtitle_says_where_its_last_line_ends() {
    // The control plane tells two timings of one text apart by it.
    let h = Harness::new("load-last-cue");
    let loaded = h.prepared_film(srt(&[(1.0, 2.0), (6051.5, 6053.25), (3.0, 4.0)]));
    assert_eq!(loaded["lastCue"], json!(6053.25));
}

#[test]
fn a_legacy_code_page_is_given_to_the_player_as_utf8() {
    let h = Harness::new("load-cp1254");
    // "İyi günler" in cp1254: İ is 0xDD, ü is 0xFC.
    let loaded = h.prepared_film(b"1\n00:00:01,000 --> 00:00:02,000\n\xDDyi g\xFCnler\n".to_vec());
    let reply = h.call("GET", &path_of(&loaded["url"]), None);
    assert!(
        String::from_utf8(reply.body)
            .unwrap()
            .contains("İyi günler")
    );
}

#[test]
fn something_that_is_not_a_subtitle_is_refused() {
    let h = Harness::new("load-not-a-subtitle");
    h.file("/sub.srt", b"<html>not found</html>".to_vec());
    h.offer(vec![sub(
        "x",
        &format!("{}/sub.srt", h.origin),
        "tur",
        None,
    )]);
    h.register(&d_session(), None, None, None);
    let answer = h.call(
        "POST",
        "/media/subtitles/prepare",
        Some(json!({"sessionId": d_session(), "type": "movie", "id": "tt3"})),
    );
    let error = h.call(
        "POST",
        "/media/subtitles/load",
        Some(json!({"sessionId": d_session(), "candidate": answer.json["candidates"][0]["id"]})),
    );
    assert_eq!(error.status, 422);
    assert_eq!(error.json["error"]["code"], "SUBTITLE_UNREADABLE");
}

#[test]
fn an_offset_is_found_applied_as_properties_and_kept() {
    let h = Harness::new("sync-offset");
    let cues = invert(&h.film.reference, |v| Some(v - 4.2));
    let loaded = h.prepared_film(srt(&cues));
    let answer = h.sync(&loaded["key"], &d_session(), None);
    assert_eq!(answer["state"], "done", "{answer}");
    assert_eq!(answer["cache"], "miss");
    assert_eq!(answer["result"]["decision"], "apply");
    assert_eq!(answer["apply"]["kind"], "properties");
    close(&answer["apply"]["subDelay"], 4.2, 0.3);
    close(&answer["apply"]["subSpeed"], 1.0, 1e-4);
    let heard = h.heard().len();
    assert!(heard > 0);

    // The same film and subtitle again, in a new session: nothing is
    // listened to, the answer is the kept one.
    let session = "e".repeat(32);
    let again_loaded = h.prepared(srt(&cues), "tur", &session, FILM, None);
    assert_eq!(again_loaded["key"], loaded["key"]);
    let again = h.sync(&again_loaded["key"], &session, None);
    assert_eq!(again["cache"], "hit");
    assert_eq!(again["apply"], answer["apply"]);
    assert_eq!(h.heard().len(), heard);
}

#[test]
fn speech_heard_for_one_subtitle_serves_the_next() {
    let h = Harness::new("sync-speech-reuse");
    let first = h.prepared_film(srt(&invert(&h.film.reference, |v| Some(v - 4.2))));
    h.sync(&first["key"], &d_session(), None);
    let heard = h.heard().len();
    let session = "f".repeat(32);
    let second = h.prepared(
        srt(&invert(&h.film.reference, |v| Some(v + 2.0))),
        "tur",
        &session,
        FILM,
        None,
    );
    let answer = h.sync(&second["key"], &session, None);
    assert_eq!(answer["cache"], "miss");
    close(&answer["apply"]["subDelay"], -2.0, 0.3);
    // Whatever the first sync heard was not listened to again.
    let all = h.heard();
    let repeated: Vec<&Interval> = all[heard..]
        .iter()
        .filter(|span| all[..heard].contains(span))
        .collect();
    assert!(repeated.is_empty(), "{repeated:?}");
}

#[test]
fn a_different_cut_is_refused_not_remapped() {
    let h = Harness::new("sync-different-cut");
    let loaded = h.prepared_film(srt(&cut(&h.film.reference, &[(1837.0, 45.0)])));
    let original = h.call("GET", &path_of(&loaded["url"]), None).body;
    let answer = h.sync(&loaded["key"], &d_session(), None);
    assert_eq!(
        answer["eligibility"]["result"], "REJECT_WRONG_RELEASE",
        "{answer}"
    );
    assert_eq!(answer["result"]["decision"], "reject");
    assert!(answer["apply"].is_null());
    let still = h.call("GET", &path_of(&loaded["url"]), None).body;
    assert_eq!(still, original);
}

#[test]
fn a_subtitle_for_another_film_is_not_corrected() {
    let h = Harness::new("sync-another-film");
    let loaded = h.prepared_film(srt(&film(1001).reference));
    let answer = h.sync(&loaded["key"], &d_session(), None);
    assert_eq!(answer["state"], "done");
    assert_ne!(answer["result"]["decision"], "apply");
    assert!(answer["apply"].is_null());
}

#[test]
fn a_subtitle_that_ends_early_is_refused_without_listening() {
    let h = Harness::new("sync-ends-early");
    let trailer: Vec<Interval> = h
        .film
        .reference
        .iter()
        .copied()
        .filter(|cue| cue.1 <= 0.1 * h.film.duration)
        .collect();
    let loaded = h.prepared_film(srt(&trailer));
    let answer = h.sync(&loaded["key"], &d_session(), None);
    assert_eq!(answer["state"], "done");
    assert_eq!(answer["result"]["decision"], "reject");
    assert_eq!(answer["result"]["reason"], "does-not-cover-film");
    assert!(answer["apply"].is_null());
    assert!(h.heard().is_empty());
}

fn info(channels: Option<i64>, layout: Option<&str>) -> MediaInfo {
    MediaInfo {
        source_url: String::new(),
        container: Container::default(),
        video: Vec::new(),
        audio: vec![AudioTrack {
            stream_index: 1,
            codec: None,
            profile: None,
            channels,
            channel_layout: layout.map(str::to_string),
            sample_rate: None,
            bit_rate: None,
            language: None,
            title: None,
            is_default: true,
            is_forced: false,
            is_commentary: false,
            object_audio: None,
            object_audio_source: None,
        }],
        subtitles: Vec::new(),
        warnings: Vec::new(),
        probe_duration_seconds: None,
    }
}

#[test]
fn five_one_is_heard_from_its_centre_and_kept_apart() {
    let h = Harness::new("sync-five-one");
    let body = srt(&invert(&h.film.reference, |v| Some(v - 4.2)));
    let loaded = h.prepared(
        body.clone(),
        "tur",
        &d_session(),
        FILM,
        Some(&info(Some(6), Some("5.1(side)"))),
    );
    assert_eq!(
        h.sync(&loaded["key"], &d_session(), None)["result"]["decision"],
        "apply"
    );
    {
        let centres = h.heard_centre.lock().unwrap();
        assert!(!centres.is_empty() && centres.iter().all(|c| *c));
    }
    let centre = h.heard().len();

    // The same film probed as stereo: nothing heard from the centre is
    // served to it, and it is not heard from a centre it does not have. The
    // reference stubbed the kept answers out; here they are removed.
    for entry in std::fs::read_dir(h.service.store.root().join("sync")).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    let session = "e".repeat(32);
    let loaded = h.prepared(
        body,
        "tur",
        &session,
        FILM,
        Some(&info(Some(2), Some("stereo"))),
    );
    h.sync(&loaded["key"], &session, None);
    assert!(h.heard().len() > centre);
    assert!(!h.heard_centre.lock().unwrap()[centre..].iter().any(|c| *c));
}

#[test]
fn a_torrent_is_only_listened_to_behind_the_film() {
    let h = Harness::new("sync-torrent");
    let cues = invert(&h.film.reference, |v| Some(v - 4.2));
    let source = format!("{}/{}/0", h.origin, "c".repeat(40));
    let loaded = h.prepared(srt(&cues), "tur", &d_session(), &source, None);
    let answer = h.sync(&loaded["key"], &d_session(), Some(400.0));
    let heard = h.heard();
    assert!(!heard.is_empty());
    assert!(heard.iter().all(|(_, end)| *end <= 400.0), "{heard:?}");
    assert!(
        matches!(answer["state"].as_str(), Some("waiting" | "done")),
        "{answer}"
    );
}

#[test]
fn stopping_the_session_stops_the_sync() {
    let h = Harness::new("sync-stop");
    let loaded = h.prepared_film(srt(&invert(&h.film.reference, |v| Some(v - 4.2))));
    let gate = Arc::new(AtomicBool::new(false));
    let original = h.service.hooks().listen;
    let opened = Arc::clone(&gate);
    h.service.set_hooks(|hooks| {
        hooks.listen = Arc::new(move |request| {
            let until = Instant::now() + Duration::from_secs(5);
            while !opened.load(Ordering::SeqCst) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            original(request)
        });
    });
    let job = h.call(
        "POST",
        "/media/subtitles/sync",
        Some(json!({"sessionId": d_session(), "key": loaded["key"], "duration": h.film.duration})),
    );
    h.service.forget(&d_session());
    gate.store(true, Ordering::SeqCst);
    let answer = h.wait(job.json["job"].as_str().unwrap());
    assert_eq!(answer["state"], "cancelled");
}

#[test]
fn the_engine_runs_in_its_own_process() {
    let f = film(1);
    let cues = invert(&f.reference, |v| Some(v - 4.2));
    let spans: Vec<Interval> = (0..16)
        .map(|k| (300.0 + 300.0 * k as f64, 330.0 + 300.0 * k as f64))
        .collect();
    let windows = listen(&f.heard, &spans);
    let isolated = engine_program()
        .align(
            &cues,
            &windows,
            Some(f.duration),
            &frame_rate_ratios(),
            &|| false,
        )
        .unwrap();
    let local = engine::align(
        &cues,
        &windows,
        None,
        Some(f.duration),
        &frame_rate_ratios(),
    );
    assert_eq!(isolated.decision, local.decision);
    // `assertAlmostEqual(places=2)`.
    assert_eq!(pf::round(isolated.offset - local.offset, 2), 0.0);
}

// -------------------------------------------------------------- Listening

#[test]
fn dialogue_is_taken_from_the_centre_when_there_is_one() {
    assert!(has_centre(Some(6), Some("5.1")));
    assert!(has_centre(Some(8), Some("7.1")));
    assert!(has_centre(Some(6), None));
    assert!(!has_centre(Some(2), Some("stereo")));
    assert!(!has_centre(Some(4), Some("quad")));
    assert!(!has_centre(None, None));
}

#[test]
fn the_argument_vector() {
    let after = |argv: &[String], flag: &str| {
        argv[argv.iter().position(|a| a == flag).unwrap() + 1].clone()
    };
    let centre = ffmpeg_argv(
        "https://x/f.mkv",
        600.0,
        30.0,
        &ListenConfig::default(),
        None,
        true,
    );
    assert!(!centre.iter().any(|a| a == "-ac"));
    assert_eq!(
        after(&centre, "-af"),
        "pan=mono|c0=FC,highpass=f=200,lowpass=f=3400"
    );
    let mixed = ffmpeg_argv(
        "https://x/f.mkv",
        600.0,
        30.0,
        &ListenConfig::default(),
        None,
        false,
    );
    assert_eq!(after(&mixed, "-ac"), "1");
    assert_eq!(after(&mixed, "-af"), "highpass=f=200,lowpass=f=3400");
    for argv in [&centre, &mixed] {
        for (flag, value) in [
            ("-ss", "600.000"),
            ("-t", "30.000"),
            ("-ar", "8000"),
            ("-f", "s16le"),
            ("-threads", "1"),
        ] {
            assert_eq!(after(argv, flag), value);
        }
        for flag in ["-vn", "-sn", "-dn"] {
            assert!(argv.iter().any(|a| a == flag));
        }
    }
}

// --------------------------------------------------------------- Eligible

/// The pre-filter in front of the sound: an embedded track of the file (a
/// Hungarian PGS, say) is the timing reference, read from its index.
struct Eligible {
    h: Harness,
    turkish: Vec<Interval>,
    index_reads: Arc<AtomicUsize>,
    evaluations: Arc<AtomicUsize>,
    audio_ratios: Arc<Mutex<Vec<Vec<f64>>>>,
}

const G_SESSION: &str = "gggggggggggggggggggggggggggggggg";

impl Eligible {
    /// `commentary`: a commentary track, busier than the dialogue.
    /// `outlier`: three dialogue tracks, the busiest of them off on its own.
    fn new(name: &str, commentary: bool, outlier: bool) -> Self {
        let h = Harness::new(name);
        let truth = h.film.reference.clone();
        let duration = h.film.duration;
        let pgs = picture_events(&rendition(&truth, 11, Rendition::default()));
        // The Turkish subtitle as another author wrote the same dialogue.
        let turkish = rendition(
            &truth,
            12,
            Rendition {
                jitter: 0.08,
                lag: 0.2,
                scene_lag: 0.2,
                ..Rendition::default()
            },
        );
        let mut chatter = picture_events(&dialogue(77, duration, 240.0));
        let shifted: Vec<f64> = chatter.iter().map(|t| t + 0.7).collect();
        chatter.extend(shifted);
        let second = picture_events(&rendition(&truth, 13, Rendition::default()));
        let mut off = picture_events(&on_timeline(
            &rendition(&truth, 14, Rendition::default()),
            25.0 / 24.0,
            0.0,
        ));
        let shifted: Vec<f64> = off.iter().map(|t| t + 0.7).collect();
        off.extend(shifted);
        let off = pf::sorted(off);
        let chatter = pf::sorted(chatter);

        let index_reads = Arc::new(AtomicUsize::new(0));
        let evaluations = Arc::new(AtomicUsize::new(0));
        let audio_ratios: Arc<Mutex<Vec<Vec<f64>>>> = Arc::default();
        let reads = Arc::clone(&index_reads);
        let counted = Arc::clone(&evaluations);
        let ratios_seen = Arc::clone(&audio_ratios);
        let align_before = h.service.hooks().align;
        h.service.set_hooks(move |hooks| {
            hooks.index = Some(Arc::new(move |_| {
                reads.fetch_add(1, Ordering::SeqCst);
                let keyframes: Vec<f64> = (0..(duration / 2.0) as i64)
                    .map(|k| pf::round(k as f64 * 2.0, 3))
                    .collect();
                let track = |number: u64,
                             kind: u64,
                             codec: &str,
                             language: Option<&str>,
                             name: Option<&str>| Track {
                    codec: codec.into(),
                    language: language.map(str::to_string),
                    name: name.map(str::to_string),
                    ..Track::new(number, kind)
                };
                let mut video = track(1, mkv::VIDEO, "V_MPEG4/ISO/AVC", None, None);
                video.default_duration_ns = Some(41666666);
                let mut tracks = vec![
                    video,
                    track(5, mkv::SUBTITLE, "S_HDMV/PGS", Some("hun"), None),
                ];
                let mut cues = vec![(1u64, keyframes), (5, pgs.clone())];
                if commentary {
                    tracks.push(track(
                        22,
                        mkv::SUBTITLE,
                        "S_HDMV/PGS",
                        Some("jpn"),
                        Some("Japanese (Commentary #2)"),
                    ));
                    cues.push((22, chatter.clone()));
                }
                if outlier {
                    tracks.push(track(6, mkv::SUBTITLE, "S_HDMV/PGS", Some("eng"), None));
                    tracks.push(track(7, mkv::SUBTITLE, "S_HDMV/PGS", Some("ger"), None));
                    cues.push((6, second.clone()));
                    cues.push((7, off.clone()));
                }
                Ok(ContainerIndex {
                    duration: Some(duration),
                    tracks,
                    cues,
                    bytes_read: 123_456,
                })
            }));
            hooks.evaluate =
                Arc::new(move |cues, reference, rate, duration, reversed, names, _| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Ok(eligibility::evaluate(
                        cues,
                        reference,
                        rate,
                        duration,
                        reversed,
                        names,
                        &Thresholds::default(),
                    ))
                });
            hooks.align = Arc::new(move |cues, windows, duration, ratios, cancelled| {
                ratios_seen.lock().unwrap().push(ratios.to_vec());
                align_before(cues, windows, duration, ratios, cancelled)
            });
        });
        Self {
            h,
            turkish,
            index_reads,
            evaluations,
            audio_ratios,
        }
    }

    fn probed() -> MediaInfo {
        MediaInfo {
            source_url: String::new(),
            container: Container {
                format_name: Some("matroska,webm".into()),
                ..Container::default()
            },
            video: vec![VideoTrack {
                fps: Some(24.0),
                ..video_track()
            }],
            audio: Vec::new(),
            subtitles: vec![SubtitleTrack {
                stream_index: 2,
                codec: Some("hdmv_pgs_subtitle".into()),
                language: None,
                title: None,
                is_default: false,
                is_forced: false,
            }],
            warnings: Vec::new(),
            probe_duration_seconds: None,
        }
    }

    /// Candidates for one session, loaded; their answers in order.
    fn loaded(&self, subtitles: &[(&str, Vec<u8>)], session: &str) -> Vec<Value> {
        let mut offered = Vec::new();
        for (index, (name, body)) in subtitles.iter().enumerate() {
            self.h.file(&format!("/{name}.srt"), body.clone());
            offered.push(sub(
                &format!("x{index}"),
                &format!("{}/{name}.srt", self.h.origin),
                "tur",
                Some("opensubtitles"),
            ));
        }
        self.h.offer(offered);
        self.h
            .register(session, None, Some(FILM), Some(&Self::probed()));
        let answer = self.h.call(
            "POST",
            "/media/subtitles/prepare",
            Some(json!({"sessionId": session, "type": "movie", "id": "tt9"})),
        );
        answer.json["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|candidate| {
                let reply = self.h.call(
                    "POST",
                    "/media/subtitles/load",
                    Some(json!({"sessionId": session, "candidate": candidate["id"]})),
                );
                assert_eq!(reply.status, 200, "{}", reply.json);
                reply.json
            })
            .collect()
    }

    fn sync(&self, key: &Value, session: &str) -> Value {
        let reply = self.h.call(
            "POST",
            "/media/subtitles/sync",
            Some(json!({"sessionId": session, "key": key, "duration": self.h.film.duration})),
        );
        assert_eq!(reply.status, 202, "{}", reply.json);
        self.h.wait(reply.json["job"].as_str().unwrap())
    }

    fn counts(&self) -> (usize, usize) {
        (
            self.index_reads.load(Ordering::SeqCst),
            self.evaluations.load(Ordering::SeqCst),
        )
    }
}

fn video_track() -> VideoTrack {
    VideoTrack {
        stream_index: 0,
        codec: None,
        profile: None,
        level: None,
        width: None,
        height: None,
        fps: None,
        pixel_format: None,
        bit_depth: None,
        chroma: ChromaSubsampling::Unknown,
        color_range: ColorRange::Unknown,
        color_matrix: None,
        color_primaries: None,
        color_transfer: None,
        mastering_display: None,
        max_cll: None,
        max_fall: None,
        hdr: HdrFormat::Unknown,
        dolby_vision: None,
        codec_tag: None,
        is_default: true,
    }
}

#[test]
fn an_accepted_subtitle_is_timed_by_the_reference_without_listening() {
    let e = Eligible::new("eligible-accepted", false, false);
    let body = srt(&invert(&e.turkish, |v| Some(v - 4.2)));
    let found = e.loaded(&[("tr", body)], G_SESSION);
    let answer = e.sync(&found[0]["key"], G_SESSION);
    let verdict = &answer["eligibility"];
    assert_eq!(verdict["result"], "ACCEPT_TIMELINE_COMPATIBLE", "{verdict}");
    assert_eq!(verdict["reference"], "embedded-picture");
    assert_eq!(verdict["ratioLabel"], "1");
    // The offset is the reference's own; nothing of the film is heard.
    assert!(e.h.heard().is_empty());
    assert!(e.audio_ratios.lock().unwrap().is_empty());
    assert_eq!(answer["result"]["decision"], "apply");
    assert_eq!(answer["apply"]["kind"], "properties");
    close(&answer["apply"]["subDelay"], 4.2, 0.3);
    assert_eq!(answer["apply"]["subSpeed"], json!(1.0));
}

#[test]
fn a_commentary_track_is_never_the_reference() {
    // Drive: the busiest subtitle track was the director's commentary, and
    // matched against it no subtitle fitted.
    let e = Eligible::new("eligible-commentary", true, false);
    let found = e.loaded(
        &[("tr", srt(&invert(&e.turkish, |v| Some(v - 4.2))))],
        G_SESSION,
    );
    let answer = e.sync(&found[0]["key"], G_SESSION);
    assert_eq!(
        answer["eligibility"]["result"], "ACCEPT_TIMELINE_COMPATIBLE",
        "{}",
        answer["eligibility"]
    );
    close(&answer["apply"]["subDelay"], 4.2, 0.3);
}

#[test]
fn two_tracks_that_agree_outvote_a_busier_one_that_is_off() {
    // A (the busiest) is off; B and C are the film's. Paired every way, B
    // and C confirm each other. The pairs are checked by the engine's own
    // process, as the reference's were.
    let e = Eligible::new("eligible-outlier", false, true);
    let found = e.loaded(
        &[("tr", srt(&invert(&e.turkish, |v| Some(v - 4.2))))],
        G_SESSION,
    );
    let answer = e.sync(&found[0]["key"], G_SESSION);
    let verdict = &answer["eligibility"];
    assert_eq!(verdict["result"], "ACCEPT_TIMELINE_COMPATIBLE", "{verdict}");
    assert_eq!(verdict["metrics"]["referenceQuality"], "confirmed");
    close(&answer["apply"]["subDelay"], 4.2, 0.3);
    assert!(e.h.heard().is_empty());
    let context = e.h.service.context_of(G_SESSION).unwrap();
    let info = e.h.service.reference(&context, &|| false).unwrap();
    assert!(matches!(info.reference.unwrap().track, Some(5 | 6)));
}

#[test]
fn b_a_wrong_timebase_is_refused_without_listening() {
    let e = Eligible::new("eligible-timebase", false, false);
    let body = srt(&invert(&e.turkish, |v| Some((v - 0.3) / (25.0 / 24.0))));
    let found = e.loaded(&[("tr", body)], G_SESSION);
    let answer = e.sync(&found[0]["key"], G_SESSION);
    assert_eq!(
        answer["eligibility"]["result"], "REJECT_TIMEBASE_MISMATCH",
        "{}",
        answer["eligibility"]
    );
    assert_eq!(answer["eligibility"]["ratioLabel"], "25/24");
    assert_eq!(answer["result"]["decision"], "reject");
    assert!(answer["apply"].is_null());
    assert!(e.h.heard().is_empty());
}

#[test]
fn d_half_a_film_is_refused_without_listening() {
    let e = Eligible::new("eligible-half", false, false);
    let half: Vec<Interval> = e
        .turkish
        .iter()
        .copied()
        .filter(|cue| cue.1 < 0.49 * e.h.film.duration)
        .collect();
    let found = e.loaded(&[("tr", srt(&half))], G_SESSION);
    let answer = e.sync(&found[0]["key"], G_SESSION);
    assert_eq!(
        answer["eligibility"]["result"], "REJECT_PARTIAL",
        "{}",
        answer["eligibility"]
    );
    assert!(answer["apply"].is_null());
    assert!(e.h.heard().is_empty());
}

#[test]
fn g_the_same_file_is_analysed_once() {
    let e = Eligible::new("eligible-once", false, false);
    let body = srt(&invert(&e.h.film.reference, |v| Some(v - 4.2)));
    // The same file offered by two addons, under two ids.
    let found = e.loaded(&[("a", body.clone()), ("b", body.clone())], G_SESSION);
    let (first, second) = (&found[0], &found[1]);
    assert_eq!(first["key"], second["key"]);
    assert!(second.get("duplicateOf").is_some());
    let answer = e.sync(&first["key"], G_SESSION);
    assert!(!answer["apply"].is_null(), "{answer}");
    let heard = e.h.heard().len();
    assert_eq!(heard, 0);
    assert_eq!(e.counts(), (1, 1));
    // The twin in the same film: the same job, nothing worked out again.
    let again = e.sync(&second["key"], G_SESSION);
    assert_eq!(again["job"], answer["job"]);
    // The next time the film is played, in a new session: kept answers.
    let session = "h".repeat(32);
    let third = e.loaded(&[("c", body)], &session);
    let later = e.sync(&third[0]["key"], &session);
    assert_eq!(later["cache"], "hit");
    assert_eq!(later["eligibility"], answer["eligibility"]);
    assert_eq!(later["apply"], answer["apply"]);
    assert_eq!(e.counts(), (1, 1));
    assert_eq!(e.h.heard().len(), heard);
}

#[test]
fn the_index_is_read_once_per_video_whichever_subtitle_asks() {
    let e = Eligible::new("eligible-index-once", false, false);
    let right = srt(&invert(&e.turkish, |v| Some(v - 4.2)));
    let wrong = srt(&invert(&e.turkish, |v| Some((v - 0.3) / (25.0 / 24.0))));
    let found = e.loaded(&[("r", right), ("w", wrong)], G_SESSION);
    e.sync(&found[0]["key"], G_SESSION);
    e.sync(&found[1]["key"], G_SESSION);
    assert_eq!(e.counts().0, 1);
    assert_eq!(e.counts().1, 2);
}

// ----------------------------------------------------------- TwoProviders

fn result_with(file_id: i64, language: &str, hash_match: Option<bool>, extra: Value) -> Value {
    let mut attributes = json!({
        "subtitle_id": "9000001",
        "language": language,
        "release": "Film.2012.1080p.BluRay.x264-GRP",
        "fps": 23.976,
        "nb_cd": 1,
        "files": [{"file_id": file_id, "cd_number": 1, "file_name": "film.srt"}],
    });
    for (key, value) in extra.as_object().unwrap() {
        attributes[key] = value.clone();
    }
    if let Some(flag) = hash_match {
        attributes["moviehash_match"] = json!(flag);
    }
    json!({"id": "9000001", "type": "subtitle", "attributes": attributes})
}

fn hashed(file_id: i64) -> Value {
    result_with(file_id, "tr", Some(true), json!({}))
}

#[derive(Debug, Clone)]
struct Seen {
    path: String,
    params: Map<String, Value>,
    body: Option<Value>,
}

struct ApiState {
    calls: Vec<Seen>,
    search: Vec<Vec<Value>>,
    download: Value,
    download_status: u16,
}

/// The stand-in API (`test_opensubtitles.Api`): answers by path, keeps
/// every request. No account is configured here, so no login is asked.
#[derive(Clone)]
struct Api(Arc<Mutex<ApiState>>);

impl Api {
    fn new(link: &str) -> Self {
        Api(Arc::new(Mutex::new(ApiState {
            calls: Vec::new(),
            search: Vec::new(),
            download: json!({"link": link, "remaining": 17, "requests": 3,
                             "reset_time_utc": "2099-01-01T00:00:00.000Z", "file_name": "f.srt",
                             "message": "", "reset_time": ""}),
            download_status: 200,
        })))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ApiState> {
        self.0.lock().unwrap()
    }

    fn answer(status: u16, payload: &Value) -> HttpResponse {
        HttpResponse {
            status,
            headers: [("content-type".to_string(), "application/json".to_string())]
                .into_iter()
                .collect(),
            body: serde_json::to_vec(payload).unwrap(),
            url: String::new(),
        }
    }

    fn handle(&self, call: &Call) -> HttpResponse {
        let parsed = url::Url::parse(&call.url).unwrap();
        let path = parsed.path().to_string();
        let mut state = self.state();
        state.calls.push(Seen {
            path: path.clone(),
            params: parsed
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), json!(v.into_owned())))
                .collect(),
            body: call
                .body
                .as_ref()
                .map(|b| serde_json::from_slice(b).unwrap()),
        });
        if path.ends_with("/subtitles") {
            let data = if state.search.is_empty() {
                Vec::new()
            } else {
                state.search.remove(0)
            };
            return Self::answer(200, &json!({"total_count": data.len(), "data": data}));
        }
        if path.ends_with("/download") {
            return Self::answer(state.download_status, &state.download.clone());
        }
        Self::answer(404, &json!({}))
    }

    fn calls(&self) -> Vec<Seen> {
        self.state().calls.clone()
    }

    fn paths(&self) -> Vec<String> {
        self.calls()
            .iter()
            .map(|c| c.path.rsplit('/').next().unwrap().to_string())
            .collect()
    }

    fn searches(&self, batches: Vec<Vec<Value>>) {
        self.state().search = batches;
    }
}

/// OpenSubtitles v3 (the addon) and OpenSubtitles.com (asked directly) in
/// one list, each still saying where it came from.
struct TwoProviders {
    h: Harness,
    api: Api,
}

const P_SESSION: &str = "pppppppppppppppppppppppppppppppp";

impl TwoProviders {
    fn new(name: &str) -> Self {
        let h = Harness::new(name);
        let api = Api::new(&format!("{}/com.srt", h.origin));
        let transport = api.clone();
        h.service
            .set_opensubtitles(Some(Arc::new(OpenSubtitlesCom::new(
                Credentials::new(Some("an-application-key"), None, None),
                None,
                Arc::new(move |call: &Call| Ok(transport.handle(call))),
                system_clock(),
                Arc::new(|_| {}),
            ))));
        h.file(
            "/com.srt",
            srt(&(1..300)
                .map(|n| (10.0 * n as f64, 10.0 * n as f64 + 2.0))
                .collect::<Vec<_>>()),
        );
        h.file(
            "/v3.srt",
            srt(&(1..300)
                .map(|n| (11.0 * n as f64, 11.0 * n as f64 + 2.0))
                .collect::<Vec<_>>()),
        );
        Self { h, api }
    }

    fn v3(&self) {
        self.h.offer(addon(
            json!([{"id": "v1", "url": format!("{}/v3.srt", self.h.origin), "lang": "tur"}]),
        ));
    }

    fn prepare(&self, session: &str) -> Value {
        self.h.register(session, None, None, None);
        let reply = self.h.call(
            "POST",
            "/media/subtitles/prepare",
            Some(json!({"sessionId": session, "type": "movie", "id": "tt1859650", "languages": ["tur"]})),
        );
        assert_eq!(reply.status, 200, "{}", reply.json);
        reply.json
    }

    /// The viewer's yes given: a download of the day's quota is asked
    /// about first, and these are what happens after it.
    fn load(&self, session: &str, candidate: &Value) -> Reply {
        self.h.call(
            "POST",
            "/media/subtitles/load",
            Some(json!({"sessionId": session, "candidate": candidate["id"], "confirmed": true})),
        )
    }
}

fn candidates(answer: &Value) -> Vec<Value> {
    answer["candidates"].as_array().unwrap().clone()
}

#[test]
fn both_providers_share_one_list_and_keep_their_names() {
    let t = TwoProviders::new("two-providers-names");
    t.v3();
    t.api.searches(vec![vec![hashed(501)]]);
    let answer = t.prepare(P_SESSION);
    let found: Vec<Value> = candidates(&answer)
        .iter()
        .map(|c| json!([c["language"], c["provider"], c["providerName"], c["source"]]))
        .collect();
    assert_eq!(
        found,
        [
            json!([
                "tr",
                "opensubtitles_v3",
                "OpenSubtitles v3",
                "addon_external"
            ]),
            json!([
                "tr",
                "opensubtitles_com",
                "OpenSubtitles.com",
                "provider_external"
            ]),
        ]
    );
    // The list was made from searches alone: the quota is untouched.
    assert!(!t.api.paths().contains(&"download".to_string()));
    assert_eq!(
        Value::Object(t.api.calls()[0].params.clone()),
        json!({"languages": "tr", "moviehash": "00ff00ff00ff00ff"})
    );
    assert_eq!(
        answer["providers"]["opensubtitles_com"]["requests"]["download"],
        0
    );
}

#[test]
fn only_the_chosen_one_is_downloaded_and_only_once() {
    let t = TwoProviders::new("two-providers-once");
    t.api
        .searches(vec![vec![hashed(601), hashed(602), hashed(603)]]);
    let answer = t.prepare(P_SESSION);
    let chosen = candidates(&answer)[1].clone();
    let loaded = t.load(P_SESSION, &chosen);
    assert_eq!(loaded.status, 200, "{}", loaded.json);
    let downloads: Vec<Option<Value>> = t
        .api
        .calls()
        .into_iter()
        .filter(|c| c.path.ends_with("/download"))
        .map(|c| c.body)
        .collect();
    assert_eq!(
        downloads,
        [Some(json!({"file_id": chosen["details"]["fileId"]}))]
    );
    // The same film another night: the kept file, not another download.
    t.api.searches(vec![vec![hashed(601), hashed(602)]]);
    let session = "q".repeat(32);
    let again = t.prepare(&session);
    let same = candidates(&again)
        .into_iter()
        .find(|c| c["details"]["fileId"] == chosen["details"]["fileId"])
        .unwrap();
    let reloaded = t.load(&session, &same);
    assert_eq!(reloaded.status, 200, "{}", reloaded.json);
    assert_eq!(reloaded.json["key"], loaded.json["key"]);
    assert_eq!(t.api.paths().iter().filter(|p| *p == "download").count(), 1);
}

#[test]
fn what_the_metadata_rules_out_is_said_and_ranked_last() {
    let t = TwoProviders::new("two-providers-metadata");
    t.api.searches(vec![vec![
        result_with(701, "tr", Some(true), json!({"nb_cd": 2})),
        result_with(702, "tr", None, json!({})),
    ]]);
    let answer = t.prepare(P_SESSION);
    let ids: Vec<Value> = candidates(&answer)
        .iter()
        .map(|c| c["details"]["fileId"].clone())
        .collect();
    assert_eq!(ids, [json!(702), json!(701)]);
    let refused = &candidates(&answer)[1]["eligibility"];
    assert_eq!(
        (&refused["result"], &refused["stage"]),
        (&json!("REJECT_PARTIAL"), &json!("metadata"))
    );
    assert!(candidates(&answer)[0]["eligibility"].is_null());
    assert!(!t.api.paths().contains(&"download".to_string()));
}

#[test]
fn the_evidence_orders_them_not_the_provider() {
    let t = TwoProviders::new("two-providers-evidence");
    t.v3();
    t.api.searches(vec![
        vec![],
        vec![result_with(801, "tr", None, json!({"fps": null}))],
    ]);
    let first = t.prepare(P_SESSION);
    let providers = |answer: &Value| -> Vec<Value> {
        candidates(answer)
            .iter()
            .map(|c| c["provider"].clone())
            .collect()
    };
    assert_eq!(
        providers(&first),
        [json!("opensubtitles_v3"), json!("opensubtitles_com")]
    );
    t.v3();
    t.api.searches(vec![vec![hashed(802)]]);
    let second = t.prepare(&"r".repeat(32));
    // Even hash-matched, the one that costs a download comes after the free
    // one of its language: OpenSubtitles v3 is the one tried first.
    assert_eq!(
        providers(&second),
        [json!("opensubtitles_v3"), json!("opensubtitles_com")]
    );
}

#[test]
fn a_used_up_quota_leaves_the_addon_working() {
    let t = TwoProviders::new("two-providers-quota");
    t.v3();
    t.api.searches(vec![vec![hashed(901)]]);
    {
        let mut state = t.api.state();
        state.download_status = 406;
        state.download =
            json!({"remaining": -1, "requests": 21, "reset_time_utc": "2099-01-01T00:00:00.000Z"});
    }
    let answer = t.prepare(P_SESSION);
    let by_provider = |answer: &Value, name: &str| {
        candidates(answer)
            .into_iter()
            .find(|c| c["provider"] == name)
            .unwrap()
    };
    let refused = t.load(P_SESSION, &by_provider(&answer, "opensubtitles_com"));
    assert_eq!(refused.status, 429);
    assert_eq!(refused.json["error"]["code"], "SUBTITLE_QUOTA_EXHAUSTED");
    let loaded = t.load(P_SESSION, &by_provider(&answer, "opensubtitles_v3"));
    assert_eq!(loaded.status, 200, "{}", loaded.json);
    // The next list says so, before anybody tries.
    t.api.searches(vec![vec![hashed(901)]]);
    let again = t.prepare(&"s".repeat(32));
    let marked: Vec<Value> = candidates(&again)
        .iter()
        .map(|c| json!([c["provider"], c["unavailable"]]))
        .collect();
    assert_eq!(marked.len(), 2);
    assert!(marked.contains(&json!(["opensubtitles_com", "quota-exhausted"])));
    assert!(marked.contains(&json!(["opensubtitles_v3", null])));
    let providers = t.h.call("GET", "/media/subtitles/providers", None);
    assert_eq!(
        providers.json["providers"]["opensubtitles_com"]["state"],
        "quota-exhausted"
    );
}

// ------------------------------------------------- WP04-01: admission

fn live_id(n: usize) -> String {
    format!("{n:032x}")
}

const A_FILM: &str = "file:///srv/films/a.mkv";

/// Sessions marked dead here are dead to the service; all others live.
fn dead_set(h: &Harness) -> Arc<Mutex<Vec<String>>> {
    let dead: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = Arc::clone(&dead);
    h.service.set_hooks(move |hooks| {
        hooks.alive = Arc::new(move |id| !seen.lock().unwrap().iter().any(|d| d == id));
    });
    dead
}

#[test]
fn thirty_two_live_contexts_are_all_kept_when_a_thirty_third_comes() {
    let h = Harness::new("admission-live");
    for n in 0..32 {
        h.service.register(&live_id(n), A_FILM, None, None).unwrap();
    }
    let refused = h
        .service
        .register(&live_id(32), A_FILM, None, None)
        .unwrap_err();
    assert_eq!(
        (refused.code.as_str(), refused.status),
        ("SUBTITLE_CONTEXT_BUSY", 429)
    );
    for n in 0..32 {
        assert!(
            h.service.context_of(&live_id(n)).is_ok(),
            "the live context {n} was dropped"
        );
    }
    assert!(h.service.context_of(&live_id(32)).is_err());
    assert_eq!(h.service.contexts_in_use(), 32);
}

#[test]
fn a_dead_sessions_place_is_given_to_the_next() {
    let h = Harness::new("admission-dead");
    let dead = dead_set(&h);
    for n in 0..32 {
        h.service.register(&live_id(n), A_FILM, None, None).unwrap();
    }
    assert!(
        h.service
            .register(&live_id(32), A_FILM, None, None)
            .is_err()
    );
    dead.lock().unwrap().push(live_id(7));
    h.service
        .register(&live_id(32), A_FILM, None, None)
        .unwrap();
    assert!(
        h.service.context_of(&live_id(7)).is_err(),
        "the dead one went"
    );
    for n in (0..33).filter(|n| *n != 7) {
        assert!(h.service.context_of(&live_id(n)).is_ok(), "{n}");
    }
    // A stopped session's place (`forget`) is free at once.
    h.service.forget(&live_id(0));
    h.service
        .register(&live_id(33), A_FILM, None, None)
        .unwrap();
    // And the worker going frees them all.
    h.service.shutdown();
    assert_eq!(h.service.contexts_in_use(), 0);
    assert_eq!(
        h.service
            .register(&live_id(34), A_FILM, None, None)
            .unwrap_err()
            .code,
        "WORKER_STOPPING"
    );
}

#[test]
fn sessions_made_together_never_exceed_the_limit() {
    let h = Harness::new("admission-race");
    let service = Arc::clone(&h.service);
    let start = Arc::new(std::sync::Barrier::new(64));
    let admitted: Vec<bool> = (0..64)
        .map(|n| {
            let (service, start) = (Arc::clone(&service), Arc::clone(&start));
            std::thread::spawn(move || {
                start.wait();
                service.register(&live_id(n), A_FILM, None, None).is_ok()
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect();
    assert_eq!(admitted.iter().filter(|a| **a).count(), 32);
    assert_eq!(service.contexts_in_use(), 32);
    for (n, admitted) in admitted.iter().enumerate() {
        assert_eq!(service.context_of(&live_id(n)).is_ok(), *admitted, "{n}");
    }
}

#[test]
fn a_reservation_not_committed_is_given_back() {
    let h = Harness::new("admission-reservation");
    for n in 0..31 {
        h.service.register(&live_id(n), A_FILM, None, None).unwrap();
    }
    {
        let held = h.service.reserve_context().unwrap();
        assert_eq!(h.service.contexts_in_use(), 32);
        assert!(
            h.service
                .register(&live_id(99), A_FILM, None, None)
                .is_err()
        );
        drop(held);
    }
    assert_eq!(h.service.contexts_in_use(), 31);
    h.service
        .reserve_context()
        .unwrap()
        .commit(&live_id(31), A_FILM, None, None)
        .unwrap();
    assert!(h.service.context_of(&live_id(31)).is_ok());
    assert_eq!(h.service.contexts_in_use(), 32);
}

// --------------------------------------------- the running-sync boundary

#[test]
fn a_seventeenth_running_sync_is_refused_and_a_cancelled_ones_slot_is_reused() {
    let h = Harness::new("sync-busy");
    let gate = Arc::new(AtomicBool::new(false));
    let opened = Arc::clone(&gate);
    // The listener holds every sync at its first window until the gate
    // opens or the sync is cancelled.
    h.service.set_hooks(|hooks| {
        hooks.listen = Arc::new(move |request| {
            while !opened.load(Ordering::SeqCst) {
                if (request.cancelled)() {
                    return Err(mediabox_media_worker::subtitles::audio::ListenError(
                        "cancelled".into(),
                    ));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok((
                mediabox_media_worker::subtitles::sync::Window::new(
                    request.start,
                    request.start + request.length,
                    Vec::new(),
                ),
                0,
            ))
        });
    });
    let document = mediabox_media_worker::subtitles::formats::parse(
        &srt(&invert(&h.film.reference, |v| Some(v - 4.2))),
        Some("tur"),
    )
    .unwrap();
    let key = h.service.store.put(&document).unwrap();
    let sync = |n: usize| {
        h.call(
            "POST",
            "/media/subtitles/sync",
            Some(json!({"sessionId": live_id(n), "key": key, "duration": h.film.duration})),
        )
    };
    for n in 0..18 {
        h.register(&live_id(n), None, Some(A_FILM), None);
    }
    for n in 0..16 {
        let started = sync(n);
        assert_eq!(started.status, 202, "{}", started.json);
        assert_eq!(started.json["state"], "running");
    }
    let refused = sync(16);
    assert_eq!(refused.status, 429);
    assert_eq!(refused.json["error"]["code"], "SUBTITLE_SYNC_BUSY");

    // One is cancelled (its session stopped): once it has stopped, its slot
    // is taken by the next.
    let first = sync(0).json["job"].as_str().unwrap().to_string();
    h.service.forget(&live_id(0));
    assert_eq!(h.wait(&first)["state"], "cancelled");
    let admitted = sync(16);
    assert_eq!(admitted.status, 202, "{}", admitted.json);
    assert_eq!(sync(17).status, 429);
    gate.store(true, Ordering::SeqCst);
}
