//! The media API surface: routing, validation, and what it refuses
//! (`media/tests/test_api.py`): 40 of 40, test for test.
//!
//! The reference swapped in a `_StubStremio`, a `_FakeProbeCore` whose
//! inspector answered from a table, and patched `media.api.relay`. Here the
//! core's `stremio` is a real adapter over a fake account and closed local
//! ports, `inspector` is a table, and `relay` is a closure: nothing these
//! tests do leaves the machine.

mod common;
mod mock;

use common::*;
use mediabox_media_worker::api::{MediaCore, Response};
use mediabox_media_worker::body::{IterChunks, wall};
use mediabox_media_worker::config::MediaCoreConfig;
use mediabox_media_worker::error::MediaError;
use mediabox_media_worker::inspector::MediaInfo;
use mediabox_media_worker::proxy::session::{SessionManager, SessionManagerConfig};
use mediabox_media_worker::stremio::StremioConfig;
use mediabox_media_worker::stremio::adapter::{Account, HeadlessStremio};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Barrier, Mutex};

/// Three installed addons, as the reference's stub reported.
struct StubAccount;

impl Account for StubAccount {
    fn addon_collection(&self) -> Result<Vec<Map<String, Value>>, MediaError> {
        Ok((0..3)
            .map(|n| {
                json!({
                    "transportUrl": format!("https://addon{n}.invalid/manifest.json"),
                    "manifest": {"id": format!("addon{n}"), "name": format!("A{n}"), "resources": [], "types": [], "catalogs": []},
                })
                .as_object()
                .cloned()
                .unwrap()
            })
            .collect())
    }
}

fn config(loopback: &str) -> MediaCoreConfig {
    let closed = mock::closed_origin();
    MediaCoreConfig {
        base_url: "http://box:8790".into(),
        loopback_base_url: loopback.into(),
        streaming_server_url: closed.clone(),
        stremio_api_url: closed,
        ..MediaCoreConfig::default()
    }
}

fn stub_stremio(config: &MediaCoreConfig) -> Arc<HeadlessStremio> {
    let mut stremio = HeadlessStremio::new(&StremioConfig {
        streaming_server_url: config.streaming_server_url.clone(),
        api_url: config.stremio_api_url.clone(),
        ..StremioConfig::default()
    });
    stremio.api = Arc::new(StubAccount);
    Arc::new(stremio)
}

/// `MediaCore` with the stub provider; ends its sessions on drop.
struct Core(MediaCore);

impl Drop for Core {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

impl std::ops::Deref for Core {
    type Target = MediaCore;
    fn deref(&self) -> &MediaCore {
        &self.0
    }
}

impl std::ops::DerefMut for Core {
    fn deref_mut(&mut self) -> &mut MediaCore {
        &mut self.0
    }
}

fn routing_core() -> Core {
    let config = config("");
    let mut core = MediaCore::new(config.clone()).unwrap();
    core.stremio = stub_stremio(&config);
    Core(core)
}

type Table = Arc<Mutex<HashMap<String, MediaInfo>>>;

/// A core whose inspector answers from a table instead of from ffprobe.
fn probe_core(table: &Table, loopback: &str) -> Core {
    let config = config(loopback);
    let mut core = MediaCore::new(config.clone()).unwrap();
    core.stremio = stub_stremio(&config);
    let table = Arc::clone(table);
    core.inspector = Arc::new(move |url| {
        let mut info = table
            .lock()
            .unwrap()
            .get(url)
            .cloned()
            .ok_or_else(|| MediaError::probe(format!("no fixture for {url}")))?;
        info.source_url = url.to_string();
        Ok(info)
    });
    Core(core)
}

fn table() -> Table {
    Arc::new(Mutex::new(HashMap::from([
        (
            "https://cdn.example/hdr10.mkv".to_string(),
            hdr10_hevc_eac3(),
        ),
        (
            "https://cdn.example/atmos.mkv".to_string(),
            hdr10_hevc_truehd_atmos(),
        ),
        (
            "https://cdn.example/dv5.mkv".to_string(),
            dolby_vision_profile5(),
        ),
        ("https://cdn.example/sdr.mp4".to_string(), sdr_h264_aac()),
    ])))
}

fn bytes(payload: &Value) -> Vec<u8> {
    serde_json::to_vec(payload).unwrap()
}

fn post(core: &MediaCore, path: &str, payload: Value) -> Response {
    core.handle("POST", path, Some(&bytes(&payload)))
}

fn post_json(core: &MediaCore, path: &str, payload: Value) -> Value {
    post(core, path, payload).json()
}

// -------------------------------------------------------------- RoutingTests

#[test]
fn test_the_core_owns_only_its_mount() {
    let core = routing_core();
    assert!(core.owns("/media"));
    assert!(core.owns("/media/status"));
    assert!(!core.owns("/mediaxyz"));
    assert!(!core.owns("/api/v1/health"));
    assert!(!core.owns("/ui/"));
}

#[test]
fn test_a_path_outside_the_mount_is_not_found() {
    assert_eq!(
        routing_core().handle("GET", "/api/v1/health", None).status,
        404
    );
}

#[test]
fn test_an_unknown_endpoint_is_not_found() {
    assert_eq!(
        routing_core().handle("GET", "/media/nonsense", None).status,
        404
    );
}

#[test]
fn test_the_capability_profile_is_served() {
    let payload = routing_core()
        .handle("GET", "/media/capabilities", None)
        .json();
    assert_eq!(payload["name"], "rk3588_orangepi5_production");
    assert_eq!(payload["video"]["dolbyVisionPipeline"], false);
    assert_eq!(payload["audio"]["transcodeTarget"], "ac3");
}

#[test]
fn test_status_reports_the_provider_without_naming_its_internals() {
    let payload = routing_core().handle("GET", "/media/status", None).json();
    assert!(payload.get("provider").is_some());
    assert_eq!(payload["capabilityProfile"], "rk3588_orangepi5_production");
    assert_eq!(payload["available"], true);
    assert_eq!(payload["torrentNetwork"]["status"], "UNKNOWN");
    assert_eq!(payload["torrentNetwork"]["directHttpAvailable"], true);
    assert_eq!(payload["sessions"], 0);
}

#[test]
fn test_a_search_without_a_query_is_a_bad_request() {
    assert_eq!(
        routing_core().handle("GET", "/media/search", None).status,
        400
    );
}

#[test]
fn test_an_unsupported_method_is_refused() {
    assert_eq!(
        routing_core().handle("PUT", "/media/status", None).status,
        405
    );
}

#[test]
fn test_a_body_that_is_not_json_is_a_bad_request() {
    assert_eq!(
        routing_core()
            .handle("POST", "/media/inspect", Some(b"<html>"))
            .status,
        400
    );
}

#[test]
fn test_a_body_that_is_not_an_object_is_a_bad_request() {
    assert_eq!(
        routing_core()
            .handle("POST", "/media/inspect", Some(b"[1,2,3]"))
            .status,
        400
    );
}

#[test]
fn test_an_oversized_body_is_refused() {
    let body = vec![b'x'; 300 * 1024];
    assert_eq!(
        routing_core()
            .handle("POST", "/media/inspect", Some(&body))
            .status,
        400
    );
}

#[test]
fn test_inspect_without_a_source_is_a_bad_request() {
    assert_eq!(
        routing_core()
            .handle("POST", "/media/inspect", Some(b"{}"))
            .status,
        400
    );
}

#[test]
fn test_a_magnet_source_is_refused_by_the_api() {
    let response = post(
        &routing_core(),
        "/media/inspect",
        json!({"url": format!("magnet:?xt=urn:btih:{}", "a".repeat(40))}),
    );
    assert_eq!(response.status, 400);
    assert_eq!(response.json()["error"]["code"], "INVALID_REQUEST");
}

#[test]
fn test_a_loopback_source_that_is_not_the_streaming_server_is_refused() {
    let response = post(
        &routing_core(),
        "/media/inspect",
        json!({"url": "http://127.0.0.1:8080/jsonrpc"}),
    );
    assert_eq!(response.status, 400);
}

#[test]
fn test_rank_needs_sources() {
    assert_eq!(
        routing_core()
            .handle("POST", "/media/rank", Some(b"{}"))
            .status,
        400
    );
}

#[test]
fn test_rank_refuses_more_sources_than_it_will_probe() {
    let sources: Vec<String> = (0..50).map(|i| format!("https://h/{i}.mkv")).collect();
    assert_eq!(
        post(&routing_core(), "/media/rank", json!({"sources": sources})).status,
        400
    );
}

#[test]
fn test_a_malformed_session_id_never_reaches_the_manager() {
    let response = routing_core().handle("GET", "/media/session/..%2F..%2Fetc%2Fpasswd", None);
    assert!([400, 404].contains(&response.status), "{}", response.status);
}

#[test]
fn test_an_unknown_session_is_not_found() {
    let path = format!("/media/session/{}", "a".repeat(32));
    assert_eq!(routing_core().handle("GET", &path, None).status, 404);
}

#[test]
fn test_every_json_response_forbids_sniffing_and_caching() {
    let core = routing_core();
    for path in ["/media/status", "/media/capabilities"] {
        let response = core.handle("GET", path, None);
        assert_eq!(
            response.header("X-Content-Type-Options"),
            Some("nosniff"),
            "{path}"
        );
        assert_eq!(response.header("Cache-Control"), Some("no-store"), "{path}");
    }
}

#[test]
fn test_the_api_emits_no_cors_header() {
    let core = routing_core();
    for path in ["/media/status", "/media/capabilities"] {
        let response = core.handle("GET", path, None);
        assert!(
            !response
                .headers
                .iter()
                .any(|(name, _)| name.to_lowercase().starts_with("access-control-"))
        );
    }
}

// --------------------------------------------------------- PlanAndRankTests

fn audio_of(core: &MediaCore, body: Value) -> Value {
    post_json(core, "/media/plan", body)["playback"]["audio"].clone()
}

#[test]
fn test_plan_answers_media_playback_and_preview_at_once() {
    let core = probe_core(&table(), "");
    let payload = post_json(
        &core,
        "/media/plan",
        json!({"url": "https://cdn.example/hdr10.mkv"}),
    );
    assert_eq!(payload["media"]["video"][0]["hdr"], "HDR10");
    assert_eq!(payload["playback"]["mode"], "Direct");
    assert_eq!(payload["preview"]["mode"], "Unsupported");
    assert_eq!(payload["playback"]["videoCopied"], true);
}

#[test]
fn test_plan_on_an_atmos_source_states_the_audio_conversion() {
    let core = probe_core(&table(), "");
    let payload = post_json(
        &core,
        "/media/plan",
        json!({"url": "https://cdn.example/atmos.mkv"}),
    );
    assert_eq!(payload["playback"]["mode"], "DirectWithAudioTranscode");
    assert_eq!(payload["playback"]["audio"]["target"]["codec"], "ac3");
    assert_eq!(payload["playback"]["audio"]["target"]["channels"], 6);
    let codes: Vec<&Value> = payload["playback"]["audio"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["code"])
        .collect();
    assert!(
        codes.contains(&&json!("AUDIO_OBJECT_METADATA_LOST")),
        "{codes:?}"
    );
}

#[test]
fn test_plan_chooses_the_track_by_what_the_player_passes_through() {
    let table = table();
    let url = "https://cdn.example/remux.mkv";
    table
        .lock()
        .unwrap()
        .insert(url.into(), remux_truehd_atmos_with_native_tracks());
    let core = probe_core(&table, "");
    let chosen = |passthrough: Option<Value>| {
        let mut body = json!({"url": url});
        if let Some(passthrough) = passthrough {
            body["passthrough"] = passthrough;
            body["ac3Encode"] = json!({"minChannels": 3});
        }
        let audio = audio_of(&core, body);
        (
            audio["action"].clone(),
            audio["track"]["streamIndex"].clone(),
        )
    };
    // The board's own profile, and a player that says the same.
    assert_eq!(chosen(None), (json!("Passthrough"), json!(2)));
    assert_eq!(
        chosen(Some(json!(["ac3"]))),
        (json!("Passthrough"), json!(2))
    );
    // A receiver that takes TrueHD is given the Atmos track as it is.
    assert_eq!(
        chosen(Some(json!(["ac3", "eac3", "truehd"]))),
        (json!("Passthrough"), json!(1))
    );
    // Nothing passed through: the film's fullest mix, encoded by the player.
    assert_eq!(chosen(Some(json!([]))), (json!("TranscodeToAC3"), json!(1)));
}

#[test]
fn test_a_format_the_sound_setting_turned_off_is_never_passed_through() {
    // The Plus's television declares E-AC-3 and DTS; its sound setting
    // passes AC-3 alone, on purpose. The plan keeps to the setting.
    let table = table();
    {
        let mut table = table.lock().unwrap();
        let one = |codec| {
            AudioStream {
                index: 1,
                codec_name: codec,
                ..AudioStream::default()
            }
            .build()
        };
        table.insert(
            "https://cdn.example/ddp.mkv".into(),
            media(vec![video_stream(), one("eac3")]),
        );
        table.insert(
            "https://cdn.example/dts.mkv".into(),
            media(vec![video_stream(), one("dts")]),
        );
        table.insert(
            "https://cdn.example/ddp-and-ac3.mkv".into(),
            media(vec![
                video_stream(),
                AudioStream {
                    index: 1,
                    codec_name: "eac3",
                    default: 1,
                    ..AudioStream::default()
                }
                .build(),
                AudioStream {
                    index: 2,
                    codec_name: "ac3",
                    default: 0,
                    ..AudioStream::default()
                }
                .build(),
            ]),
        );
    }
    let core = probe_core(&table, "");
    let chosen = |name: &str, passthrough: &[&str]| {
        let audio = audio_of(
            &core,
            json!({
                "url": format!("https://cdn.example/{name}.mkv"),
                "passthrough": passthrough,
                "ac3Encode": {"minChannels": 3},
            }),
        );
        (
            audio["action"].as_str().unwrap().to_string(),
            audio["track"]["codec"].as_str().unwrap().to_string(),
        )
    };
    let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
    let only_ac3 = ["ac3"];
    assert_eq!(chosen("ddp", &only_ac3), pair("TranscodeToAC3", "eac3"));
    assert_eq!(chosen("dts", &only_ac3), pair("TranscodeToAC3", "dts"));
    assert_eq!(chosen("ddp-and-ac3", &only_ac3), pair("Passthrough", "ac3"));
    // Turned back on, they pass through as they are.
    let all_three = ["ac3", "eac3", "dts"];
    assert_eq!(chosen("ddp", &all_three), pair("Passthrough", "eac3"));
    assert_eq!(chosen("dts", &all_three), pair("Passthrough", "dts"));
    assert_eq!(
        chosen("ddp-and-ac3", &all_three),
        pair("Passthrough", "eac3")
    );
}

#[test]
fn test_the_plan_says_what_the_player_does_with_the_sound() {
    let table = table();
    {
        let mut table = table.lock().unwrap();
        table.insert(
            "https://cdn.example/tenebrae.mkv".into(),
            remux_with_a_flagged_commentary(),
        );
        table.insert(
            "https://cdn.example/remux.mkv".into(),
            remux_truehd_atmos_with_native_tracks(),
        );
        table.insert(
            "https://cdn.example/truehd.mkv".into(),
            truehd_with_only_a_stereo_commentary_in_ac3(),
        );
    }
    let core = probe_core(&table, "");
    let audio = |name: &str, encode: Option<Value>| {
        let mut body = json!({"url": format!("https://cdn.example/{name}.mkv"), "passthrough": ["ac3"], "language": "en"});
        if let Some(encode) = encode {
            body["ac3Encode"] = encode;
        }
        audio_of(&core, body)
    };
    let on = || Some(json!({"minChannels": 3}));
    // Tenebrae: stereo DTS is decoded to PCM, never "converted to AC-3".
    let tenebrae = audio("tenebrae", on());
    assert_eq!(
        (&tenebrae["action"], &tenebrae["track"]["streamIndex"]),
        (&json!("DecodeToPCM"), &json!(1))
    );
    assert_eq!(tenebrae["target"], Value::Null);
    // 7.1 TrueHD with the encoder on: AC-3 5.1 at lavcac3enc's own 448 kbit/s.
    let truehd = audio("truehd", on());
    assert_eq!(truehd["action"], "TranscodeToAC3");
    assert_eq!(
        (&truehd["target"]["channels"], &truehd["target"]["bitRate"]),
        (&json!(6), &json!(448_000))
    );
    // ... at the rate the setting names, when it names one.
    let named = audio("truehd", Some(json!({"minChannels": 3, "kbps": 640})));
    assert_eq!(named["target"]["bitRate"], 640_000);
    // The encoder off: PCM, whatever the channels.
    assert_eq!(audio("truehd", Some(Value::Null))["action"], "DecodeToPCM");
    // The board's own profile, for a caller that is not the player.
    let board = audio_of(&core, json!({"url": "https://cdn.example/truehd.mkv"}));
    assert_eq!(board["target"]["bitRate"], 640_000);
    for bad in [
        json!({"minChannels": 1}),
        json!({"minChannels": 3, "kbps": 900}),
        json!("on"),
    ] {
        let response = post(
            &core,
            "/media/plan",
            json!({"url": "https://cdn.example/truehd.mkv", "passthrough": [], "ac3Encode": bad}),
        );
        assert_eq!(response.status, 400, "{bad}");
    }
}

#[test]
fn test_a_malformed_passthrough_list_is_refused() {
    let core = probe_core(&table(), "");
    let response = post(
        &core,
        "/media/plan",
        json!({"url": "https://cdn.example/hdr10.mkv", "passthrough": "ac3"}),
    );
    assert_eq!(response.status, 400);
}

/// mediabox-tv and mediabox-ui parse this file in their own tests; a plan
/// they could not read once reached the television because nothing tied the
/// two together. The file is the repository's, read where it lives.
#[test]
fn test_the_clients_fixture_is_still_what_plan_answers() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../media/tests/data/plan-truehd-atmos.json");
    let wanted: Value = serde_json::from_str(&std::fs::read_to_string(fixture).unwrap()).unwrap();
    let core = probe_core(&table(), "");
    assert_eq!(
        post_json(
            &core,
            "/media/plan",
            json!({"url": "https://cdn.example/atmos.mkv"})
        ),
        wanted
    );
}

#[test]
fn test_rank_puts_the_safe_hdr10_source_ahead_of_the_dolby_vision_one() {
    let core = probe_core(&table(), "");
    let payload = post_json(
        &core,
        "/media/rank",
        json!({"sources": ["https://cdn.example/dv5.mkv", "https://cdn.example/hdr10.mkv"]}),
    );
    assert_eq!(payload["best"]["identity"], "https://cdn.example/hdr10.mkv");
    assert_eq!(
        payload["ranked"].as_array().unwrap().last().unwrap()["tierName"],
        "RISKY"
    );
}

#[test]
fn test_a_source_that_cannot_be_probed_is_reported_not_dropped() {
    let core = probe_core(&table(), "");
    let payload = post_json(
        &core,
        "/media/rank",
        json!({"sources": ["https://cdn.example/hdr10.mkv", "https://cdn.example/missing.mkv"]}),
    );
    assert_eq!(payload["ranked"].as_array().unwrap().len(), 1);
    assert_eq!(payload["unprobed"].as_array().unwrap().len(), 1);
    assert_eq!(payload["unprobed"][0]["error"]["code"], "PROBE_FAILED");
}

#[test]
fn test_a_direct_source_produces_a_session_with_no_process() {
    let core = probe_core(&table(), "");
    let payload = post_json(
        &core,
        "/media/session",
        json!({"url": "https://cdn.example/hdr10.mkv"}),
    );
    assert_eq!(payload["mode"], "Direct");
    assert_eq!(payload["pid"], Value::Null);
    assert_eq!(payload["playbackUrl"], "https://cdn.example/hdr10.mkv");
}

#[test]
fn test_a_dolby_vision_profile5_source_is_played_when_it_is_chosen() {
    // Stremio opens it, green and magenta as it then is; the risk is for
    // ranking, not a refusal.
    let core = probe_core(&table(), "");
    let payload = post_json(
        &core,
        "/media/session",
        json!({"url": "https://cdn.example/dv5.mkv"}),
    );
    assert_eq!(payload["mode"], "Direct");
    assert_eq!(payload["playbackUrl"], "https://cdn.example/dv5.mkv");
}

#[test]
fn test_a_session_carries_everything_a_handoff_needs() {
    let core = probe_core(&table(), "");
    let payload = post_json(
        &core,
        "/media/session",
        json!({"url": "https://cdn.example/atmos.mkv"}),
    );
    let handoff = &payload["handoff"];
    assert_eq!(handoff["sourceIdentity"], "https://cdn.example/atmos.mkv");
    assert_eq!(handoff["kodiMode"], "DirectWithAudioTranscode");
    assert_eq!(handoff["previewMode"], "Unsupported");
    assert_eq!(handoff["selectedTracks"]["video"]["action"], "copy");
    assert_eq!(handoff["selectedTracks"]["audio"]["target"]["codec"], "ac3");
    assert!(
        handoff["playbackUrl"]
            .as_str()
            .unwrap()
            .starts_with("http://box:8790/media/session/")
    );
    assert!(!handoff["reasons"].as_array().unwrap().is_empty());
}

#[test]
fn test_the_kodi_url_is_rewritten_to_loopback_when_one_is_configured() {
    let core = probe_core(&table(), "http://127.0.0.1:8790");
    let payload = post_json(
        &core,
        "/media/session",
        json!({"url": "https://cdn.example/atmos.mkv"}),
    );
    assert!(
        payload["handoff"]["kodiPlaybackUrl"]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:8790/media/session/"),
        "{}",
        payload["handoff"]
    );
}

/// The reference's stub recorded the descriptor it was asked to resolve.
/// Here the real adapter resolves it — a direct URL needs no streaming
/// server, so nothing is asked of the network — and the session's source is
/// the descriptor's URL.
#[test]
fn test_a_session_for_a_resolved_stream_descriptor_works() {
    let core = probe_core(&table(), "");
    let payload = post_json(
        &core,
        "/media/session",
        json!({"stream": {"url": "https://cdn.example/hdr10.mkv"}}),
    );
    assert_eq!(payload["source"], "https://cdn.example/hdr10.mkv");
}

#[test]
fn test_stopping_a_session_is_reported_and_idempotent() {
    let core = probe_core(&table(), "");
    let created = post_json(
        &core,
        "/media/session",
        json!({"url": "https://cdn.example/hdr10.mkv"}),
    );
    let path = format!("/media/session/{}", created["sessionId"].as_str().unwrap());
    let first = core.handle("DELETE", &path, None).json();
    let second = core.handle("DELETE", &path, None).json();
    assert_eq!(first["stopped"], true);
    assert_eq!(second["stopped"], false);
}

type Asked = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// A source that answers every range with a body that has not ended.
fn upstream(core: &mut MediaCore, asked: &Asked, chunks: &'static [&'static [u8]]) {
    let asked = Arc::clone(asked);
    core.relay = Arc::new(move |url, range| {
        asked
            .lock()
            .unwrap()
            .push((url.to_string(), range.map(str::to_string)));
        Ok((
            206,
            vec![("Content-Type".to_string(), "video/x-matroska".to_string())],
            Box::new(IterChunks(chunks.iter().map(|c| c.to_vec()))),
        ))
    });
}

fn get_range(core: &MediaCore, session_id: &str, at: &str) -> Response {
    core.handle_request(
        "GET",
        &format!("/media/session/{session_id}"),
        "",
        None,
        &[("range".to_string(), format!("bytes={at}-"))],
    )
}

/// A direct session used to answer 409 and name the source. The player
/// MediaBox owns is built against the appliance's Rockchip ffmpeg, which has
/// no TLS, so the bytes come through here, with the range passed upstream.
#[test]
fn test_reading_a_direct_session_relays_the_source_over_loopback() {
    let mut core = probe_core(&table(), "");
    let created = post_json(
        &core,
        "/media/session",
        json!({"url": "https://cdn.example/hdr10.mkv"}),
    );
    let asked: Asked = Arc::default();
    upstream(&mut core, &asked, &[b"bytes"]);
    let response = get_range(&core, created["sessionId"].as_str().unwrap(), "100");
    assert_eq!(response.status, 206);
    assert_eq!(
        asked.lock().unwrap()[0],
        (
            "https://cdn.example/hdr10.mkv".to_string(),
            Some("bytes=100-".to_string())
        )
    );
    assert_eq!(
        mediabox_media_worker::body::collect(response.stream.unwrap()),
        b"bytes"
    );
}

// ------------------------------------------------------ SessionLifetimeTests
//
// The film that closed itself on a seek, 2026-09-27: the reaper measured a
// direct session's idleness from its creation and stopped it two minutes
// into the film; ten minutes later the viewer seeked and got a 404. A
// session is kept while the player it was opened for holds it, or while
// anybody is reading it; only one that nobody holds or reads expires.

struct Lifetime {
    core: Core,
    clock: Arc<Mutex<f64>>,
    asked: Asked,
}

fn lifetime() -> Lifetime {
    let table: Table = Arc::new(Mutex::new(HashMap::from([(
        "https://cdn.example/hdr10.mkv".to_string(),
        hdr10_hevc_eac3(),
    )])));
    let mut core = probe_core(&table, "");
    core.sessions.shutdown();
    let clock = Arc::new(Mutex::new(1000.0));
    let ticks = Arc::clone(&clock);
    core.sessions = SessionManager::new(SessionManagerConfig {
        source_policy: core.source_policy.clone(),
        idle_timeout_seconds: 45.0,
        base_url: "http://box:8790".into(),
        clock: Arc::new(move || *ticks.lock().unwrap()),
        ..SessionManagerConfig::default()
    });
    let asked: Asked = Arc::default();
    upstream(&mut core, &asked, &[b"a", b"b", b"c"]);
    Lifetime { core, clock, asked }
}

impl Lifetime {
    fn create(&self, extra: Value) -> String {
        let mut body = json!({"url": "https://cdn.example/hdr10.mkv"});
        for (key, value) in extra.as_object().cloned().unwrap_or_default() {
            body[key] = value;
        }
        let response = post(&self.core, "/media/session", body);
        assert_eq!(response.status, 201);
        response.json()["sessionId"].as_str().unwrap().to_string()
    }

    fn advance(&self, seconds: f64) {
        *self.clock.lock().unwrap() += seconds;
    }
}

#[test]
fn test_a_held_direct_session_still_seeks_after_ten_minutes() {
    let lab = lifetime();
    let id = lab.create(json!({"owner": "player"}));
    let mut first = get_range(&lab.core, &id, "0");
    assert_eq!(first.status, 206);
    first.stream.as_mut().unwrap().next_chunk();
    // The player's cache is full; it reads nothing for a while.
    drop(first);
    lab.advance(11.0 * 60.0);
    assert_eq!(lab.core.sessions.reap_once(), Vec::<String>::new());
    let seek = get_range(&lab.core, &id, "5820343187");
    assert_eq!(seek.status, 206);
    assert_eq!(
        lab.asked.lock().unwrap().last().unwrap().1.as_deref(),
        Some("bytes=5820343187-")
    );
}

#[test]
fn test_a_session_being_read_is_kept_whoever_opened_it() {
    let lab = lifetime();
    let id = lab.create(json!({}));
    let mut reading = get_range(&lab.core, &id, "0");
    reading.stream.as_mut().unwrap().next_chunk();
    lab.advance(11.0 * 60.0);
    assert_eq!(lab.core.sessions.reap_once(), Vec::<String>::new());
    drop(reading);
    assert_eq!(get_range(&lab.core, &id, "100").status, 206);
}

#[test]
fn test_a_released_session_nobody_reads_is_cleaned_up_after_its_ttl() {
    let lab = lifetime();
    let id = lab.create(json!({"owner": "player"}));
    let released = lab
        .core
        .handle("POST", &format!("/media/session/{id}/release"), Some(b"{}"));
    assert_eq!(released.status, 200);
    lab.advance(45.0 * 4.0 - 1.0);
    assert_eq!(lab.core.sessions.reap_once(), Vec::<String>::new());
    lab.advance(2.0);
    assert_eq!(lab.core.sessions.reap_once(), std::slice::from_ref(&id));
    let gone = get_range(&lab.core, &id, "100");
    assert_eq!(gone.status, 410);
    assert_eq!(gone.json()["error"]["code"], "SESSION_STOPPED");
}

#[test]
fn test_no_held_session_is_made_for_a_caller_that_gave_up() {
    // The Plus, 2026-10-16: the control plane's request timed out while
    // ffprobe went on; the session was made after it, held by the player
    // under an id nobody had, and never reaped.
    let lab = lifetime();
    for owner in ["player", "kodi"] {
        let late = post(
            &lab.core,
            "/media/session",
            json!({"url": "https://cdn.example/hdr10.mkv", "owner": owner, "answerBy": wall() - 1.0}),
        );
        assert_eq!(late.status, 504);
        assert_eq!(late.json()["error"]["code"], "CALLER_GAVE_UP");
    }
    assert!(lab.core.sessions.list().is_empty());
    // In time, or with no deadline at all, the session is made as before
    // (the same source twice is the same session).
    let made = lab.create(json!({"owner": "player", "answerBy": wall() + 30.0}));
    let reused = post(
        &lab.core,
        "/media/session",
        json!({"url": "https://cdn.example/hdr10.mkv", "owner": "kodi"}),
    );
    assert_eq!(reused.status, 200);
    assert_eq!(reused.json()["sessionId"], made);
    let listed: Vec<Value> = lab
        .core
        .sessions
        .list()
        .iter()
        .map(|s| s["sessionId"].clone())
        .collect();
    assert_eq!(listed, [json!(made)]);
}

#[test]
fn test_an_owner_is_a_short_name() {
    let lab = lifetime();
    let response = post(
        &lab.core,
        "/media/session",
        json!({"url": "https://cdn.example/hdr10.mkv", "owner": "x".repeat(200)}),
    );
    assert_eq!(response.status, 400);
}

// ------------------------------------ WP04-01: subtitle context admission

/// `probe_core`, counting the probes it is asked for.
fn counted_core(probes: &Arc<Mutex<usize>>) -> Core {
    let config = config("");
    let mut core = MediaCore::new(config.clone()).unwrap();
    core.stremio = stub_stremio(&config);
    let (table, probes) = (table(), Arc::clone(probes));
    core.inspector = Arc::new(move |url| {
        *probes.lock().unwrap() += 1;
        let mut info = table
            .lock()
            .unwrap()
            .get(url)
            .cloned()
            .ok_or_else(|| MediaError::probe(format!("no fixture for {url}")))?;
        info.source_url = url.to_string();
        Ok(info)
    });
    Core(core)
}

fn fill_contexts(core: &MediaCore, count: usize) {
    // These stand for sessions playing elsewhere: alive, all of them.
    core.subtitles
        .set_hooks(|hooks| hooks.alive = Arc::new(|_| true));
    for n in 0..count {
        core.subtitles
            .register(
                &format!("{n:032x}"),
                "https://cdn.example/other.mkv",
                None,
                None,
            )
            .unwrap();
    }
}

fn sessions(core: &MediaCore) -> usize {
    core.handle("GET", "/media/session", None).json()["sessions"]
        .as_array()
        .unwrap()
        .len()
}

#[test]
fn a_session_past_the_subtitle_limit_is_refused_before_anything_starts() {
    let probes = Arc::new(Mutex::new(0));
    let core = counted_core(&probes);
    fill_contexts(&core, 32);
    let refused = post(
        &core,
        "/media/session",
        json!({"url": "https://cdn.example/hdr10.mkv"}),
    );
    assert_eq!(refused.status, 429);
    assert_eq!(refused.json()["error"]["code"], "SUBTITLE_CONTEXT_BUSY");
    // No probe, no grant, no session, no process.
    assert_eq!(*probes.lock().unwrap(), 0);
    assert_eq!(core.gateway.grants(), 0);
    assert_eq!(sessions(&core), 0);
    assert_eq!(core.subtitles.contexts_in_use(), 32);
}

#[test]
fn a_session_that_is_not_made_gives_its_place_back() {
    let probes = Arc::new(Mutex::new(0));
    let core = counted_core(&probes);
    fill_contexts(&core, 31);
    // The probe fails.
    let failed = post(
        &core,
        "/media/session",
        json!({"url": "https://cdn.example/missing.mkv"}),
    );
    assert_ne!(failed.status, 200);
    assert_ne!(failed.json()["error"]["code"], "SUBTITLE_CONTEXT_BUSY");
    assert_eq!(core.subtitles.contexts_in_use(), 31);
    // The caller gave up after the probe.
    let late = post(
        &core,
        "/media/session",
        json!({"url": "https://cdn.example/hdr10.mkv", "answerBy": 1.0}),
    );
    assert_eq!(late.json()["error"]["code"], "CALLER_GAVE_UP");
    // Its deadline had passed before it was asked: no probe at all.
    assert_eq!(*probes.lock().unwrap(), 1);
    assert_eq!(core.subtitles.contexts_in_use(), 31);
    assert_eq!(core.gateway.grants(), 0);
    assert_eq!(sessions(&core), 0);
    // The place is there for a session that is made.
    let made = post_json(
        &core,
        "/media/session",
        json!({"url": "https://cdn.example/hdr10.mkv"}),
    );
    let id = made["sessionId"].as_str().unwrap();
    assert!(core.subtitles.context_of(id).is_ok());
    assert_eq!(core.subtitles.contexts_in_use(), 32);
}

#[test]
fn a_released_session_keeps_its_context_and_a_stopped_one_frees_it() {
    let probes = Arc::new(Mutex::new(0));
    let core = counted_core(&probes);
    let made = post_json(
        &core,
        "/media/session",
        json!({"url": "https://cdn.example/hdr10.mkv"}),
    );
    let id = made["sessionId"].as_str().unwrap().to_string();
    let released = post(&core, &format!("/media/session/{id}/release"), json!({}));
    assert_eq!(released.status, 200);
    // Released, not ended: a reader may come back to it.
    assert!(core.subtitles.context_of(&id).is_ok());
    assert_eq!(core.subtitles.contexts_in_use(), 1);
    let stopped = post(&core, &format!("/media/session/{id}/stop"), json!({}));
    assert_eq!(stopped.status, 200);
    assert!(core.subtitles.context_of(&id).is_err());
    assert_eq!(core.subtitles.contexts_in_use(), 0);
}

#[test]
fn a_full_context_table_reuses_the_live_session_atomically() {
    let config = config("");
    let mut core = MediaCore::new(config.clone()).unwrap();
    core.stremio = stub_stremio(&config);
    core.inspector = Arc::new(|url| {
        let mut info = hdr10_hevc_eac3();
        info.source_url = url.to_string();
        Ok(info)
    });
    let core = Core(core);
    let source = |n: usize| format!("https://cdn.example/session-{n}.mkv");

    let mut ids = Vec::new();
    for n in 0..32 {
        let url = source(n);
        let mut body = json!({"url": url, "owner": format!("owner-{n}")});
        if n == 0 {
            body["stream"] = json!({
                "url": source(0),
                "subtitles": [{"id": "kept", "url": "https://subs.example/kept.srt", "lang": "eng"}],
            });
        }
        let response = post(&core, "/media/session", body);
        assert_eq!(response.status, 201, "{}", response.json());
        ids.push(response.json()["sessionId"].as_str().unwrap().to_string());
    }
    assert_eq!(sessions(&core), 32);
    assert_eq!(core.subtitles.contexts_in_use(), 32);

    let first = ids[0].clone();
    let prepared = post(
        &core,
        "/media/subtitles/prepare",
        json!({"sessionId": first, "type": "movie", "id": "tt1", "languages": ["eng"]}),
    );
    assert_eq!(prepared.status, 200, "{}", prepared.json());
    let before = core.subtitles.context_of(&first).unwrap();
    assert_eq!(before.candidates.len(), 1);

    let document = mediabox_media_worker::subtitles::formats::parse(
        b"1\n00:00:01,000 --> 00:00:02,000\nkept\n",
        Some("eng"),
    )
    .unwrap();
    let key = core.subtitles.store.put(&document).unwrap();
    let started = post(
        &core,
        "/media/subtitles/sync",
        json!({"sessionId": first, "key": key, "duration": 120.0}),
    );
    assert_eq!(started.status, 202, "{}", started.json());
    let job = started.json()["job"].as_str().unwrap().to_string();

    let reused = post(
        &core,
        "/media/session",
        json!({"url": source(0), "owner": "second-owner"}),
    );
    assert_eq!(reused.status, 200, "{}", reused.json());
    assert_eq!(reused.json()["sessionId"], first);
    assert_eq!(
        core.sessions.get(&first).unwrap().owner.as_deref(),
        Some("second-owner")
    );
    let after = core.subtitles.context_of(&first).unwrap();
    assert_eq!(after.identity, before.identity);
    assert_eq!(after.candidates, before.candidates);
    assert_eq!(after.loaded, before.loaded);
    assert!(core.subtitles.store.get(&key).is_some());
    assert!(core.subtitles.job(&job).is_ok());

    let released = post(&core, &format!("/media/session/{first}/release"), json!({}));
    assert_eq!(released.status, 200);
    let reconnected = post(
        &core,
        "/media/session",
        json!({"url": source(0), "owner": "reconnected"}),
    );
    assert_eq!(reconnected.status, 200, "{}", reconnected.json());
    assert_eq!(reconnected.json()["sessionId"], first);
    assert_eq!(
        core.sessions.get(&first).unwrap().owner.as_deref(),
        Some("reconnected")
    );

    let start = Barrier::new(16);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..16)
            .map(|n| {
                let start = &start;
                let core = &core;
                let url = if n % 2 == 0 {
                    source(0)
                } else {
                    source(32 + n)
                };
                scope.spawn(move || {
                    start.wait();
                    post(
                        core,
                        "/media/session",
                        json!({"url": url, "owner": format!("race-{n}")}),
                    )
                })
            })
            .collect();
        for (n, handle) in handles.into_iter().enumerate() {
            let response = handle.join().unwrap();
            if n % 2 == 0 {
                assert_eq!(response.status, 200, "{}", response.json());
                assert_eq!(response.json()["sessionId"], first);
            } else {
                assert_eq!(response.status, 429, "{}", response.json());
                assert_eq!(response.json()["error"]["code"], "SUBTITLE_CONTEXT_BUSY");
            }
        }
    });
    assert_eq!(sessions(&core), 32);
    assert_eq!(core.subtitles.contexts_in_use(), 32);

    let different = post(
        &core,
        "/media/session",
        json!({"url": source(99), "owner": "new"}),
    );
    assert_eq!(different.status, 429);
    assert_eq!(different.json()["error"]["code"], "SUBTITLE_CONTEXT_BUSY");
}

#[test]
fn the_core_refuses_new_work_after_shutdown() {
    let core = probe_core(&table(), "");
    let response = post(
        &core,
        "/media/session",
        json!({"url": "https://cdn.example/sdr.mp4"}),
    );
    assert_eq!(response.status, 201);
    let id = response.json()["sessionId"].as_str().unwrap().to_owned();
    assert!(core.subtitles.context_of(&id).is_ok());
    core.shutdown();
    assert_eq!(
        core.sessions.get(&id).unwrap().state,
        mediabox_media_worker::proxy::session::SessionState::Stopped
    );
    assert!(core.subtitles.context_of(&id).is_err());
    assert_eq!(core.gateway.grants(), 0);
    let refused = post(
        &core,
        "/media/session",
        json!({"url": "https://cdn.example/sdr.mp4"}),
    );
    assert_eq!(refused.status, 503);
    assert_eq!(refused.json()["error"]["code"], "WORKER_STOPPING");
}

#[test]
fn shutdown_waits_for_a_direct_public_probe_to_reap_its_child() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let dir = std::env::temp_dir().join(format!("mbmw-{}-direct-probe", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let binary = dir.join("ffprobe");
    let ready = dir.join("pid");
    let terminating = dir.join("terminating");
    let release = dir.join("release");
    std::fs::write(
        &binary,
        format!(
            "#!/bin/sh\ntrap 'touch \"{}\"; while [ ! -e \"{}\" ]; do sleep 0.02; done; exit 0' TERM\necho $$ > '{}'\nwhile :; do sleep 0.05; done\n",
            terminating.display(),
            release.display(),
            ready.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = config("");
    cfg.ffprobe.binary = binary.to_string_lossy().into_owned();
    let url = format!("{}/abcdef/0", cfg.streaming_server_url);
    let core = Arc::new(MediaCore::new(cfg).unwrap());
    let probing = Arc::clone(&core);
    let probe = std::thread::spawn(move || probing.inspect_url(&url));
    let began = Instant::now();
    let pid = loop {
        if let Ok(raw) = std::fs::read_to_string(&ready)
            && let Ok(pid) = raw.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(began.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    };
    let stopping = Arc::clone(&core);
    let (sent, received) = std::sync::mpsc::channel();
    let shutdown = std::thread::spawn(move || {
        stopping.shutdown();
        sent.send(()).unwrap();
    });
    let began = Instant::now();
    while !terminating.exists() && began.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let entered = terminating.exists();
    let premature = received.recv_timeout(Duration::from_millis(300));
    std::fs::write(&release, b"").unwrap();
    shutdown.join().unwrap();
    let result = probe.join().unwrap();
    let reaped = !std::path::Path::new(&format!("/proc/{pid}")).exists();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(entered, "probe must be in TERM cleanup");
    assert!(matches!(
        premature,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    assert!(matches!(result, Err(error) if error.code == "WORKER_STOPPING"));
    assert!(reaped);
}

// ------------------------- probes in the background and a film being opened

/// What the interface does on a film's page: a plan for every source the
/// selection passes over, none of them taken back, and then OK on one. The
/// film opens at once, ahead of the plans, and no plan is refused either --
/// on the appliance the old limit answered both with 503 PROBE_BUSY.
#[test]
fn a_film_opened_while_plans_probe_is_not_refused_and_does_not_wait_for_them() {
    use std::time::{Duration, Instant};
    const PROBE: Duration = Duration::from_millis(400);
    let config = config("");
    let mut core = MediaCore::new(config.clone()).unwrap();
    core.stremio = stub_stremio(&config);
    let table = table();
    core.inspector = Arc::new(move |url| {
        std::thread::sleep(PROBE);
        let mut info = table
            .lock()
            .unwrap()
            .get(url)
            .cloned()
            .ok_or_else(|| MediaError::probe(format!("no fixture for {url}")))?;
        info.source_url = url.to_string();
        Ok(info)
    });
    let core = Core(core);
    std::thread::scope(|scope| {
        let plans: Vec<_> = (0..5)
            .map(|_| {
                scope.spawn(|| {
                    post(
                        &core,
                        "/media/plan",
                        json!({"url": "https://cdn.example/hdr10.mkv"}),
                    )
                    .status
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        let opened = post(
            &core,
            "/media/session",
            json!({"url": "https://cdn.example/sdr.mp4"}),
        );
        let took = started.elapsed();
        assert_eq!(opened.status, 201, "{}", opened.json());
        // Its own probe, not five plans' worth of them before it.
        assert!(
            took < PROBE * 2,
            "the film waited {took:?} behind the plans"
        );
        for plan in plans {
            assert_eq!(plan.join().unwrap(), 200);
        }
    });
}

/// An opening waiting behind another's probe whose caller's deadline
/// passes meanwhile: answered at its deadline, never probed, so it does not
/// hold up the openings behind it.
#[test]
fn an_opening_whose_caller_gives_up_while_it_waits_is_never_probed() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    let config = config("");
    let mut core = MediaCore::new(config.clone()).unwrap();
    core.stremio = stub_stremio(&config);
    let probed = Arc::new(AtomicUsize::new(0));
    let table = table();
    core.inspector = Arc::new({
        let probed = Arc::clone(&probed);
        move |url| {
            probed.fetch_add(1, Ordering::AcqRel);
            std::thread::sleep(Duration::from_millis(1500));
            let mut info = table.lock().unwrap().get(url).cloned().unwrap();
            info.source_url = url.to_string();
            Ok(info)
        }
    });
    let core = Core(core);
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
    };
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            post(
                &core,
                "/media/session",
                json!({"url": "https://cdn.example/sdr.mp4"}),
            )
            .status
        });
        while probed.load(Ordering::Acquire) == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let began = Instant::now();
        let late = post(
            &core,
            "/media/session",
            json!({"url": "https://cdn.example/hdr10.mkv", "answerBy": now() + 0.3}),
        );
        assert_eq!(late.json()["error"]["code"], "CALLER_GAVE_UP");
        assert!(
            began.elapsed() < Duration::from_millis(1000),
            "{:?}",
            began.elapsed()
        );
        assert_eq!(first.join().unwrap(), 201);
    });
    assert_eq!(probed.load(Ordering::Acquire), 1);
}

/// A caller already gone when its opening arrives: the torrent it names is
/// not resolved -- nothing is sent to the streaming server -- and no probe
/// runs. The same request with no deadline does reach the server, so the
/// fixture is one a resolution would use.
#[test]
fn an_opening_past_its_deadline_resolves_nothing() {
    let server = mock::MockServer::start(Arc::new(|_, stream| {
        mock::json_reply(stream, 500, &json!({"error": "fixture"}))
    }));
    let mut config = config("");
    config.streaming_server_url = server.origin();
    let probes = Arc::new(Mutex::new(0));
    let mut core = MediaCore::new(config.clone()).unwrap();
    core.stremio = stub_stremio(&config);
    core.inspector = Arc::new({
        let probes = Arc::clone(&probes);
        move |_| {
            *probes.lock().unwrap() += 1;
            Err(MediaError::probe("not reached"))
        }
    });
    let core = Core(core);
    let stream = json!({"infoHash": "0123456789abcdef0123456789abcdef01234567", "fileIdx": 0});
    let late = post(
        &core,
        "/media/session",
        json!({"stream": stream, "answerBy": 1.0}),
    );
    assert_eq!(late.json()["error"]["code"], "CALLER_GAVE_UP");
    assert!(server.seen().is_empty(), "{:?}", server.seen().len());
    assert_eq!(*probes.lock().unwrap(), 0);
    let _ = post(&core, "/media/session", json!({"stream": stream}));
    assert!(!server.seen().is_empty(), "the fixture is never asked");
}

/// The real inspector, its ffprobe slow: an opening whose caller's deadline
/// passes during its probe is answered then and its ffprobe ended, and the
/// opening queued behind it starts its probe at once rather than after it.
#[test]
fn a_probe_running_past_its_callers_deadline_is_ended_and_frees_its_place() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};
    let dir = std::env::temp_dir().join(format!("mbmw-{}-api-deadline", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let started = dir.join("started");
    let ffprobe = dir.join("slow-ffprobe");
    std::fs::write(
        &ffprobe,
        format!(
            "#!/bin/sh\ndate +%s.%N >> '{}'\nexec sleep 30\n",
            started.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ffprobe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let film = dir.join("film.mkv");
    std::fs::write(&film, b"not a film").unwrap();
    let mut config = config("");
    config.ffprobe.binary = ffprobe.display().to_string();
    config.allowed_file_prefixes = vec![dir.display().to_string()];
    let mut core = MediaCore::new(config.clone()).unwrap();
    core.stremio = stub_stremio(&config);
    let core = Core(core);
    let url = format!("file://{}", film.display());
    let probes = || std::fs::read_to_string(&started).map_or(0, |s| s.lines().count());
    let began = Instant::now();
    std::thread::scope(|scope| {
        let late = scope.spawn(|| {
            let answer = post(
                &core,
                "/media/session",
                json!({"url": url, "answerBy": wall() + 0.5}),
            );
            (answer.json()["error"]["code"].clone(), began.elapsed())
        });
        while probes() == 0 {
            assert!(began.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        let next = scope.spawn(|| {
            post(
                &core,
                "/media/session",
                json!({"url": url, "answerBy": wall() + 3.0}),
            )
        });
        let (code, took) = late.join().unwrap();
        assert_eq!(code, "CALLER_GAVE_UP");
        assert!(
            took < Duration::from_millis(1500),
            "answered after {took:?}"
        );
        while probes() < 2 {
            assert!(
                began.elapsed() < Duration::from_millis(1500),
                "the next probe waited behind a caller that had gone"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            next.join().unwrap().json()["error"]["code"],
            "CALLER_GAVE_UP"
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// The streaming server slow to create a torrent and the caller's deadline
/// passing meanwhile: the request in flight is given up at the deadline and
/// nothing more is asked of the server (no stats request after it).
#[test]
fn a_torrent_being_resolved_when_its_callers_deadline_passes_is_given_up() {
    use std::time::{Duration, Instant};
    let server = mock::MockServer::start(Arc::new(|_, stream| {
        std::thread::sleep(Duration::from_millis(800));
        mock::json_reply(stream, 200, &json!({}))
    }));
    let mut config = config("");
    config.streaming_server_url = server.origin();
    let mut core = MediaCore::new(config.clone()).unwrap();
    core.stremio = stub_stremio(&config);
    core.inspector = Arc::new(|_| Err(MediaError::probe("not reached")));
    let core = Core(core);
    let stream = json!({"infoHash": "0123456789abcdef0123456789abcdef01234567", "fileIdx": 0});
    let began = Instant::now();
    let late = post(
        &core,
        "/media/session",
        json!({"stream": stream, "answerBy": wall() + 0.3}),
    );
    let took = began.elapsed();
    assert_eq!(late.json()["error"]["code"], "CALLER_GAVE_UP");
    assert!(took < Duration::from_millis(650), "answered after {took:?}");
    std::thread::sleep(Duration::from_millis(1200));
    let paths: Vec<String> = server.seen().iter().map(|r| r.path().to_string()).collect();
    assert_eq!(paths.len(), 1, "{paths:?}");
}
