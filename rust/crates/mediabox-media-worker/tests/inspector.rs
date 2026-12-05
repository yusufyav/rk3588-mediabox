//! The inspector: ffprobe invocation, parsing, and what it refuses to guess
//! (`media/tests/test_inspector.py`, test for test).

mod common;

use common::*;
use mediabox_media_worker::inspector::ffprobe::{FFprobeConfig, build_argv, probe, run_ffprobe};
use mediabox_media_worker::inspector::{
    ChromaSubsampling, ColorRange, HdrFormat, ProbeResult, build_media_info, inspect,
};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// ------------------------------------------------------------------ parsing

#[test]
fn test_container_and_tracks_are_normalized() {
    let info = hdr10_hevc_eac3();
    assert_eq!(info.container.format_name.as_deref(), Some("matroska,webm"));
    assert!((info.container.duration_seconds.unwrap() - 6343.52).abs() < 0.005);
    assert_eq!(info.container.bit_rate, Some(15236005));

    let video = info.primary_video().unwrap();
    assert_eq!(video.codec.as_deref(), Some("hevc"));
    assert_eq!(video.profile.as_deref(), Some("Main 10"));
    assert_eq!(video.bit_depth, Some(10));
    assert_eq!(video.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(video.color_range, ColorRange::Limited);
    assert!((video.fps.unwrap() - 23.976).abs() < 0.0005);
    assert_eq!(video.hdr, HdrFormat::Hdr10);

    assert_eq!(info.audio.len(), 1);
    assert_eq!(info.audio[0].codec.as_deref(), Some("eac3"));
    assert_eq!(info.audio[0].channels, Some(6));
    assert_eq!(info.audio[0].language.as_deref(), Some("eng"));
    assert!(info.audio[0].is_default);
}

#[test]
fn test_frame_side_data_supplies_mastering_display_and_light_level() {
    let info = hdr10_hevc_eac3();
    let video = info.primary_video().unwrap();
    let mastering = video.mastering_display.as_ref().unwrap();
    assert_eq!(mastering.max_luminance, Some(1000.0));
    assert_eq!(mastering.min_luminance, Some(0.005));
    assert_eq!(video.max_cll, Some(1000));
    assert_eq!(video.max_fall, Some(400));
}

#[test]
fn test_rationals_and_string_numbers_become_numbers() {
    // The Python test asserts `int`/`float` types; here the types are fixed,
    // so the values decoded from the strings are what is checked.
    let info = sdr_h264_aac();
    assert_eq!(info.audio[0].sample_rate, Some(48000));
    assert_eq!(info.audio[0].bit_rate, Some(128000));
    assert_eq!(info.primary_video().unwrap().fps, Some(24000.0 / 1001.0));
}

#[test]
fn test_subtitles_are_reported_with_flags() {
    let info = media(vec![
        video_stream(),
        audio_stream(),
        subtitle_stream(2, "subrip", "eng", 1, 0),
        subtitle_stream(3, "subrip", "tur", 0, 1),
    ]);
    let languages: Vec<_> = info
        .subtitles
        .iter()
        .map(|s| s.language.as_deref())
        .collect();
    assert_eq!(languages, vec![Some("eng"), Some("tur")]);
    assert!(info.subtitles[0].is_forced);
    assert!(info.subtitles[1].is_default);
}

#[test]
fn test_cover_art_is_not_a_video_track() {
    let mut cover = VideoStream {
        index: 2,
        codec_name: "mjpeg",
        profile: None,
        default: 0,
        ..Default::default()
    }
    .build();
    cover["disposition"]["attached_pic"] = json!(1);
    let info = media(vec![video_stream(), audio_stream(), cover]);
    assert_eq!(info.video.len(), 1);
}

#[test]
fn test_hdr10_plus_is_distinguished_from_hdr10() {
    assert_eq!(
        hdr10_plus_hevc_ac3().primary_video().unwrap().hdr,
        HdrFormat::Hdr10Plus
    );
    assert_eq!(
        hdr10_hevc_eac3().primary_video().unwrap().hdr,
        HdrFormat::Hdr10
    );
}

#[test]
fn test_hlg_is_recognised() {
    assert_eq!(hlg_hevc_aac().primary_video().unwrap().hdr, HdrFormat::Hlg);
}

#[test]
fn test_dolby_vision_configuration_record_is_read() {
    let info = dolby_vision_profile8(1);
    let video = info.primary_video().unwrap();
    assert_eq!(video.hdr, HdrFormat::DolbyVision);
    let dv = video.dolby_vision.as_ref().unwrap();
    assert_eq!(dv.profile, Some(8));
    assert_eq!(dv.bl_signal_compatibility_id, Some(1));
    assert_eq!(dv.rpu_present, Some(true));
}

#[test]
fn test_dolby_vision_codec_tag_without_a_record_is_flagged_not_guessed() {
    let info = media(vec![
        VideoStream {
            codec_tag_string: "dvh1",
            ..Default::default()
        }
        .build(),
        audio_stream(),
    ]);
    let video = info.primary_video().unwrap();
    assert!(video.dolby_vision.is_some());
    assert_eq!(video.dolby_vision.as_ref().unwrap().profile, None);
    assert!(
        info.warnings
            .iter()
            .any(|w| w.contains("configuration record"))
    );
}

#[test]
fn test_contradictory_colour_metadata_is_unknown_not_sdr() {
    let info = conflicting_color_metadata();
    assert_eq!(info.primary_video().unwrap().hdr, HdrFormat::Unknown);
    assert!(info.warnings.iter().any(|w| w.contains("inconsistent")));
}

#[test]
fn test_absent_colour_metadata_is_unknown_not_sdr() {
    assert_eq!(
        unknown_color_metadata().primary_video().unwrap().hdr,
        HdrFormat::Unknown
    );
}

#[test]
fn test_object_audio_is_only_claimed_when_the_profile_says_so() {
    let atmos = hdr10_hevc_truehd_atmos().audio[0].clone();
    assert_eq!(atmos.object_audio, Some(true));
    let plain = media(vec![
        video_stream(),
        AudioStream {
            codec_name: "truehd",
            profile: None,
            ..Default::default()
        }
        .build(),
    ])
    .audio[0]
        .clone();
    assert_eq!(plain.object_audio, None);
    assert!(
        plain
            .object_audio_source
            .unwrap_or_default()
            .contains("not determinable")
    );
}

#[test]
fn test_eight_channel_ac3_is_not_called_atmos() {
    let track = media(vec![
        video_stream(),
        AudioStream {
            codec_name: "ac3",
            channels: 8,
            channel_layout: "7.1",
            ..Default::default()
        }
        .build(),
    ])
    .audio[0]
        .clone();
    assert_eq!(track.object_audio, None);
}

#[test]
fn test_malformed_probe_output_produces_warnings_not_exceptions() {
    let result = ProbeResult {
        format: json!({"duration": "not-a-number", "bit_rate": null})
            .as_object()
            .cloned()
            .unwrap(),
        streams: vec![
            json!({"codec_type": "video", "index": "x", "width": "wide", "r_frame_rate": "1/0"})
                .as_object()
                .cloned()
                .unwrap(),
            json!({"codec_type": "audio", "index": 1, "channels": "many", "sample_rate": ""})
                .as_object()
                .cloned()
                .unwrap(),
        ],
        ..ProbeResult::default()
    };
    let info = build_media_info("https://example.invalid/x", &result);
    assert_eq!(info.container.duration_seconds, None);
    assert_eq!(info.primary_video().unwrap().width, None);
    assert_eq!(info.primary_video().unwrap().fps, None);
    assert_eq!(info.audio[0].channels, None);
}

#[test]
fn test_a_source_without_audio_is_described_and_flagged() {
    let info = media(vec![video_stream()]);
    assert!(info.audio.is_empty());
    assert!(info.warnings.iter().any(|w| w.contains("no audio track")));
}

// --------------------------------------------------------------------- argv

/// `/bin/sh` stands in for the binary: `build_argv` needs one that exists.
fn existing_binary() -> FFprobeConfig {
    FFprobeConfig {
        binary: "/bin/sh".into(),
        ..FFprobeConfig::default()
    }
}

#[test]
fn test_the_source_is_one_argument_after_minus_i() {
    let argv = build_argv("http://host/a b?c=d;rm -rf /", &existing_binary(), false).unwrap();
    assert_eq!(argv[argv.len() - 2], "-i");
    assert_eq!(argv[argv.len() - 1], "http://host/a b?c=d;rm -rf /");
}

#[test]
fn test_reads_are_bounded() {
    let argv = build_argv("http://host/x", &existing_binary(), false).unwrap();
    assert!(argv.iter().any(|a| a == "-probesize"));
    assert!(argv.iter().any(|a| a == "-analyzeduration"));
}

#[test]
fn test_the_frame_pass_reads_an_interval_not_the_file() {
    let argv = build_argv("http://host/x", &existing_binary(), true).unwrap();
    let at = argv.iter().position(|a| a == "-read_intervals").unwrap();
    assert_eq!(argv[at + 1], "%+#2");
}

// ------------------------------------------------------------------ process

/// Writing an executable while another test thread forks leaves the write
/// descriptor in that child until it execs, and running the script then
/// fails with ETXTBSY. Tests that write and run a fake probe take turns.
static PROCESS_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A throwaway directory for one test's fake ffprobe, removed on drop. It
/// holds the turn for as long as it lives.
struct Scratch {
    dir: PathBuf,
    _turn: std::sync::MutexGuard<'static, ()>,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let turn = PROCESS_TESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = std::env::temp_dir().join(format!("mbmw-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir, _turn: turn }
    }

    /// A shell script that behaves like ffprobe for one test.
    fn script(&self, body: &str) -> String {
        let path = self.dir.join("fake-ffprobe");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn config(binary: String, timeout: f64) -> FFprobeConfig {
    FFprobeConfig {
        binary,
        timeout_seconds: timeout,
        ..FFprobeConfig::default()
    }
}

fn read_pid(path: &Path) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse()
        {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "the fake probe never wrote {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Gone, or a zombie waiting for init: either way it no longer runs.
fn has_stopped(pid: i32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                stat.rsplit_once(") ")
                    .map(|(_, rest)| rest.chars().next().unwrap_or('?'))
            });
        match state {
            None | Some('Z') | Some('X') => return true,
            Some(_) if Instant::now() > deadline => return false,
            Some(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

#[test]
fn test_a_hanging_probe_is_killed_and_reaped() {
    let scratch = Scratch::new("hanging");
    let pidfile = scratch.path("pid");
    let script = scratch.script(&format!("echo $$ > '{}'\nsleep 600", pidfile.display()));
    let started = Instant::now();
    let error = run_ffprobe("http://x", &config(script, 1.0), false).unwrap_err();
    assert_eq!(error.code, "PROBE_TIMEOUT");
    assert_eq!(error.status, 504);
    assert_eq!(error.message, "ffprobe exceeded 1s for this source");
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "the deadline was not enforced"
    );
    // Reaped, not left a zombie of this process: its /proc entry is gone.
    let pid = read_pid(&pidfile);
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "the probe left a child behind"
    );
}

#[test]
fn test_a_probe_that_spawns_a_child_takes_it_down_too() {
    let scratch = Scratch::new("spawner");
    let pidfile = scratch.path("child");
    let script = scratch.script(&format!(
        "sleep 600 &\necho $! > '{}'\nsleep 600",
        pidfile.display()
    ));
    let error = run_ffprobe("http://x", &config(script, 1.0), false).unwrap_err();
    assert_eq!(error.code, "PROBE_TIMEOUT");
    let child = read_pid(&pidfile);
    assert!(
        has_stopped(child),
        "the probe's own child survived the kill"
    );
}

#[test]
fn test_a_nonzero_exit_is_an_error_with_the_stderr_kept() {
    let scratch = Scratch::new("nonzero");
    let script = scratch.script("echo 'Invalid data found when processing input' >&2\nexit 1");
    let error = run_ffprobe("http://x", &config(script, 10.0), false).unwrap_err();
    assert_eq!(error.code, "PROBE_FAILED");
    let details = error.details.unwrap();
    assert!(details["stderr"].as_str().unwrap().contains("Invalid data"));
    assert_eq!(details["returncode"], 1);
}

#[test]
fn test_output_that_is_not_json_is_an_error() {
    let scratch = Scratch::new("notjson");
    let script = scratch.script("echo '<html>404 not found</html>'");
    let error = run_ffprobe("http://x", &config(script, 10.0), false).unwrap_err();
    assert_eq!(error.code, "PROBE_FAILED");
    assert_eq!(error.message, "ffprobe produced output that is not JSON");
}

#[test]
fn test_empty_output_is_an_error() {
    let scratch = Scratch::new("empty");
    let script = scratch.script("exit 0");
    let error = run_ffprobe("http://x", &config(script, 10.0), false).unwrap_err();
    assert_eq!(error.code, "PROBE_FAILED");
    assert_eq!(error.message, "ffprobe produced no output");
}

#[test]
fn test_a_flood_of_stderr_does_not_deadlock_the_probe() {
    let scratch = Scratch::new("flood");
    let script = scratch.script(
        "head -c 4194304 /dev/zero | tr '\\0' x >&2\n\
         echo '{\"format\": {\"format_name\": \"matroska,webm\"}, \"streams\": [{\"index\": 0, \"codec_type\": \"video\", \
         \"codec_name\": \"hevc\", \"width\": 1920, \"height\": 1080, \"pix_fmt\": \"yuv420p\", \"r_frame_rate\": \"24/1\"}]}'",
    );
    let (parsed, _) = run_ffprobe("http://x", &config(script, 30.0), false).unwrap();
    assert_eq!(parsed["streams"][0]["codec_name"], "hevc");
}

#[test]
fn test_a_missing_binary_is_reported_not_raised_as_oserror() {
    let error = run_ffprobe(
        "http://x",
        &config("/nonexistent/ffprobe".into(), 5.0),
        false,
    )
    .unwrap_err();
    assert_eq!(error.code, "PROBE_FAILED");
    assert_eq!(
        error.message,
        "ffprobe binary not found: /nonexistent/ffprobe"
    );
    assert_eq!(error.status, 502);
}

#[test]
fn test_probe_refuses_a_source_with_no_streams() {
    let scratch = Scratch::new("nostreams");
    let script =
        scratch.script("echo '{\"format\": {\"format_name\": \"data\"}, \"streams\": []}'");
    let error = probe("http://x", &config(script, 10.0)).unwrap_err();
    assert_eq!(error.code, "PROBE_FAILED");
    assert_eq!(error.message, "the source declares no streams");
}

#[test]
fn test_a_failing_frame_pass_is_a_warning_not_a_failure() {
    let scratch = Scratch::new("framepass");
    let script = scratch.script(
        "case \" $* \" in *' -show_frames '*) echo 'Server returned 403 Forbidden' >&2; exit 1;; esac\n\
         echo '{\"format\": {\"format_name\": \"matroska,webm\", \"duration\": \"10.0\"}, \"streams\": [{\"index\": 0, \
         \"codec_type\": \"video\", \"codec_name\": \"hevc\", \"profile\": \"Main 10\", \"width\": 3840, \"height\": 2160, \
         \"pix_fmt\": \"yuv420p10le\", \"r_frame_rate\": \"24/1\", \"color_transfer\": \"smpte2084\", \"color_primaries\": \"bt2020\"}]}'",
    );
    let info = inspect("http://x", &config(script, 10.0)).unwrap();
    assert_eq!(info.primary_video().unwrap().hdr, HdrFormat::Hdr10);
    assert!(info.warnings.iter().any(|w| w.contains("frame-level")));
}
