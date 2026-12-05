//! Sessions and the ffmpeg commands they run (`media/tests/test_session.py`):
//! 45 of 45, test for test.
//!
//! Two properties matter more than the rest and are asserted from several
//! angles: video is never re-encoded, and no process outlives its session.
//! The reference's fake ffmpeg binaries were Python scripts; these are `sh`
//! scripts doing the same writes and waits.

mod common;

use common::*;
use mediabox_media_worker::body::{Chunks, collect};
use mediabox_media_worker::error::MediaError;
use mediabox_media_worker::policy::{
    CapabilityProfile, PlaybackDecision, PlaybackMode, decide, get_profile,
};
use mediabox_media_worker::proxy::ffmpeg::{
    CONTAINER_FRAGMENTED_MP4, CONTAINER_MATROSKA, FFmpegConfig, assert_video_copy, build_argv,
    build_audio_transcode_argv, build_remux_argv,
};
use mediabox_media_worker::proxy::session::{
    SessionManager, SessionManagerConfig, SessionMode, SessionState,
};
use mediabox_media_worker::security::{
    LocalPaths, SourcePolicy, validate_session_id, validate_source_url, validate_source_url_with,
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

const UPSTREAM: &str = "http://127.0.0.1:11470";

fn profile() -> CapabilityProfile {
    get_profile(None).unwrap()
}

fn policy() -> SourcePolicy {
    SourcePolicy {
        allowed_local_origins: [(UPSTREAM.to_string(), LocalPaths::StreamingMedia)].into(),
        resolve_names: false,
        allowed_file_prefixes: vec!["/tmp/".into()],
        ..SourcePolicy::default()
    }
}

/// The argv tests never run the binary; any existing path names it.
fn config() -> FFmpegConfig {
    FFmpegConfig {
        binary: "/bin/true".into(),
        ..FFmpegConfig::default()
    }
}

fn transcode_decision() -> PlaybackDecision {
    decide(&hdr10_hevc_truehd_atmos(), &profile(), None)
}

fn audio_argv(
    source: &str,
    decision: &PlaybackDecision,
    container: &str,
    start: Option<f64>,
) -> Vec<String> {
    build_audio_transcode_argv(source, decision, &config(), container, start).unwrap()
}

fn after<'a>(argv: &'a [String], flag: &str) -> &'a str {
    let index = argv
        .iter()
        .position(|token| token == flag)
        .unwrap_or_else(|| panic!("{flag} in {argv:?}"));
    &argv[index + 1]
}

fn owned(argv: &[&str]) -> Vec<String> {
    argv.iter().map(|s| s.to_string()).collect()
}

// --------------------------------------------------- VideoCopyInvariantTests

#[test]
fn test_the_audio_transcode_command_copies_video() {
    let argv = audio_argv(
        "https://host/a.mkv",
        &transcode_decision(),
        CONTAINER_MATROSKA,
        None,
    );
    assert_eq!(after(&argv, "-c:v"), "copy");
    assert_eq!(after(&argv, "-c:a"), "ac3");
    assert_eq!(after(&argv, "-ac"), "6");
    assert_eq!(after(&argv, "-b:a"), "640000");
}

#[test]
fn test_track_mapping_uses_the_indexes_the_policy_chose() {
    // The audio sits at absolute index 3, behind a subtitle and a commentary
    // track, which is what a real release looks like.
    let info = media(vec![
        VideoStream {
            index: 0,
            ..VideoStream::default()
        }
        .build(),
        subtitle_stream(1, "subrip", "eng", 0, 0),
        AudioStream {
            index: 2,
            codec_name: "dts",
            channels: 6,
            language: Some("fre"),
            default: 0,
            ..AudioStream::default()
        }
        .build(),
        AudioStream {
            index: 3,
            codec_name: "dts",
            channels: 6,
            language: Some("eng"),
            default: 1,
            ..AudioStream::default()
        }
        .build(),
    ]);
    let decision = decide(&info, &profile(), Some("eng"));
    assert_eq!(decision.audio.track.as_ref().unwrap().stream_index, 3);
    let argv = audio_argv("https://host/a.mkv", &decision, CONTAINER_MATROSKA, None);
    let maps: Vec<&str> = argv
        .iter()
        .enumerate()
        .filter(|(_, token)| *token == "-map")
        .map(|(index, _)| argv[index + 1].as_str())
        .collect();
    assert_eq!(maps, ["0:0", "0:3"]);
}

#[test]
fn test_the_remux_command_copies_both_streams() {
    let info = media_with(
        vec![video_stream(), audio_stream()],
        Probe {
            format_name: "rawvideo",
            ..Probe::default()
        },
    );
    let decision = decide(&info, &profile(), None);
    assert_eq!(decision.mode, PlaybackMode::Remux);
    let argv = build_remux_argv(
        "https://host/a.bin",
        &decision,
        &config(),
        CONTAINER_MATROSKA,
        None,
    )
    .unwrap();
    assert_eq!(after(&argv, "-c:v"), "copy");
    assert_eq!(after(&argv, "-c:a"), "copy");
}

#[test]
fn test_a_command_that_would_encode_video_is_refused() {
    for argv in [
        owned(&[
            "ffmpeg", "-i", "x", "-c:v", "libx264", "-f", "mp4", "pipe:1",
        ]),
        owned(&[
            "ffmpeg",
            "-i",
            "x",
            "-vcodec",
            "h264_v4l2m2m",
            "-f",
            "mp4",
            "pipe:1",
        ]),
        owned(&["ffmpeg", "-i", "x", "-c", "libx265", "-f", "mp4", "pipe:1"]),
        owned(&[
            "ffmpeg",
            "-i",
            "x",
            "-c:v",
            "copy",
            "-vf",
            "scale=1280:720",
            "-f",
            "mp4",
            "pipe:1",
        ]),
        owned(&[
            "ffmpeg",
            "-i",
            "x",
            "-c:v",
            "copy",
            "-filter_complex",
            "[0:v]null",
            "pipe:1",
        ]),
    ] {
        let what = argv[3].clone();
        assert_eq!(
            assert_video_copy(argv).unwrap_err().code,
            "VIDEO_COPY_VIOLATION",
            "{what}"
        );
    }
}

#[test]
fn test_a_command_that_never_mentions_the_video_codec_is_refused() {
    let argv = owned(&["ffmpeg", "-i", "x", "-c:a", "ac3", "-f", "mp4", "pipe:1"]);
    assert_eq!(
        assert_video_copy(argv).unwrap_err().code,
        "VIDEO_COPY_VIOLATION"
    );
}

#[test]
fn test_build_argv_refuses_a_decision_that_needs_no_process() {
    let decision = decide(&hdr10_hevc_eac3(), &profile(), None);
    assert_eq!(decision.mode, PlaybackMode::Direct);
    assert!(build_argv("https://host/a.mkv", &decision, &config(), None, None).is_err());
}

#[test]
fn test_a_fragmented_mp4_output_is_still_a_copy() {
    let argv = audio_argv(
        "https://host/a.mkv",
        &transcode_decision(),
        CONTAINER_FRAGMENTED_MP4,
        None,
    );
    assert!(argv.iter().any(|token| token == "-movflags"));
    assert_eq!(after(&argv, "-c:v"), "copy");
}

#[test]
fn test_protocol_options_are_only_sent_for_the_protocol_that_has_them() {
    let decision = transcode_decision();
    let http = audio_argv("https://host/a.mkv", &decision, CONTAINER_MATROSKA, None);
    let local = audio_argv("file:///tmp/a.mkv", &decision, CONTAINER_MATROSKA, None);
    assert!(http.iter().any(|t| t == "-reconnect"));
    assert!(!local.iter().any(|t| t == "-reconnect"));
    assert!(!local.iter().any(|t| t == "-user_agent"));
}

#[test]
fn test_the_source_is_never_interpolated_into_a_string() {
    let hostile = "https://host/a.mkv?x=`id`;rm -rf /&y=$(whoami)";
    let argv = audio_argv(hostile, &transcode_decision(), CONTAINER_MATROSKA, None);
    assert_eq!(after(&argv, "-i"), hostile);
    assert_eq!(argv.iter().filter(|token| *token == hostile).count(), 1);
}

#[test]
fn test_a_start_offset_seeks_the_input() {
    let argv = audio_argv(
        "https://host/a.mkv",
        &transcode_decision(),
        CONTAINER_MATROSKA,
        Some(30.25),
    );
    let at = |flag: &str| argv.iter().position(|t| t == flag).unwrap();
    assert!(at("-ss") < at("-i"));
    assert_eq!(after(&argv, "-ss"), "30.250");
}

// ------------------------------------------------------------- SecurityTests

fn refused(url: &str, policy: &SourcePolicy) -> bool {
    validate_source_url(url, policy).is_err_and(|error| error.code == "INVALID_REQUEST")
}

#[test]
fn test_only_http_and_https_reach_a_session() {
    let a40 = format!("magnet:?xt=urn:btih:{}", "a".repeat(40));
    for url in [
        a40.as_str(),
        "data:video/mp4;base64,AAAA",
        "gopher://host/x",
        "ftp://host/x.mkv",
        "javascript:alert(1)",
    ] {
        assert!(refused(url, &policy()), "{url}");
    }
}

#[test]
fn test_a_url_with_control_characters_is_refused() {
    assert!(refused("https://host/a.mkv\r\nX-Injected: 1", &policy()));
}

#[test]
fn test_loopback_is_refused_except_for_the_streaming_server() {
    validate_source_url(&format!("{UPSTREAM}/abcdef/0"), &policy()).unwrap();
    assert!(refused("http://127.0.0.1:8080/jsonrpc", &policy()));
}

#[test]
fn test_the_metadata_service_is_refused() {
    assert!(refused(
        "http://169.254.169.254/latest/meta-data/",
        &policy()
    ));
}

#[test]
fn test_link_local_is_refused() {
    assert!(refused("http://169.254.10.10/x.mkv", &policy()));
}

#[test]
fn test_file_sources_are_off_unless_a_directory_is_allowed() {
    let offline = SourcePolicy {
        resolve_names: false,
        ..SourcePolicy::default()
    };
    assert!(refused("file:///etc/passwd", &offline));
    validate_source_url("file:///tmp/clip.mkv", &policy()).unwrap();
}

#[test]
fn test_a_file_url_cannot_traverse_out_of_its_directory() {
    assert!(refused("file:///tmp/../etc/passwd", &policy()));
}

#[test]
fn test_a_file_url_cannot_name_a_remote_host() {
    assert!(refused("file://evil.example/tmp/x.mkv", &policy()));
}

#[test]
fn test_session_ids_are_fixed_shape() {
    validate_session_id(&"0".repeat(32)).unwrap();
    // `None` has no counterpart: the Rust signature takes a `&str`.
    for bad in [
        String::new(),
        "../../etc/passwd".into(),
        "0".repeat(31),
        "G".repeat(32),
        "0".repeat(33),
    ] {
        assert_eq!(
            validate_session_id(&bad).unwrap_err().code,
            "INVALID_REQUEST",
            "{bad}"
        );
    }
}

#[test]
fn test_a_public_host_is_allowed() {
    validate_source_url("https://cdn.example.com/a.mkv", &policy()).unwrap();
}

/// The reference patched `socket.getaddrinfo` to raise `gaierror` and
/// `OSError(EBUSY)`. This asks the system resolver for a reserved name that
/// never resolves (RFC 6761 `.invalid`): the gaierror case. The EBUSY case,
/// with the exact input, is the next test.
#[test]
fn test_a_resolver_failure_does_not_refuse_the_source() {
    let resolving = SourcePolicy {
        allowed_local_origins: [(UPSTREAM.to_string(), LocalPaths::StreamingMedia)].into(),
        ..SourcePolicy::default()
    };
    assert_eq!(
        validate_source_url("https://cdn.example.invalid/a.mkv", &resolving).unwrap(),
        "https://cdn.example.invalid/a.mkv"
    );
}

/// `OSError(EBUSY)` from the resolver, through the production validator
/// with its resolver injected: the source is not refused for it.
#[test]
fn test_a_busy_resolver_does_not_refuse_the_source() {
    let resolving = SourcePolicy {
        allowed_local_origins: [(UPSTREAM.to_string(), LocalPaths::StreamingMedia)].into(),
        ..SourcePolicy::default()
    };
    let asked = std::cell::Cell::new(0);
    let busy = |host: &str| {
        assert_eq!(host, "cdn.example.com");
        asked.set(asked.get() + 1);
        Err(std::io::Error::from_raw_os_error(libc::EBUSY))
    };
    assert_eq!(
        validate_source_url_with("https://cdn.example.com/a.mkv", &resolving, &busy).unwrap(),
        "https://cdn.example.com/a.mkv"
    );
    assert_eq!(asked.get(), 1);
}

// ----------------------------------------------------- SessionLifecycleTests

/// Writing a script and running it while another test's fork still holds
/// its write descriptor fails with ETXTBSY: tests that run a fake ffmpeg
/// take turns, as `tests/inspector.rs` does.
static PROCESS_TESTS: Mutex<()> = Mutex::new(());

/// A child that emits a first block and then stays alive. Anything waiting
/// on a producer that has written nothing would simply block, which is a
/// property of pipes rather than anything these tests are about.
const SLOW_PRODUCER: &str = "head -c 4096 /dev/zero | tr '\\0' x\nexec sleep 600\n";

const HEADER_THEN_FOREVER: &str =
    "printf HEADER\nwhile :; do head -c 4096 /dev/zero | tr '\\0' x; sleep 0.05; done\n";

/// The fake binaries and the managers of one test; everything is ended and
/// removed on drop, the reference's `tearDown`.
struct Lab {
    dir: PathBuf,
    managers: Vec<SessionManager>,
    _turn: MutexGuard<'static, ()>,
}

impl Lab {
    fn new(name: &str) -> Self {
        let turn = PROCESS_TESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = std::env::temp_dir().join(format!("mbmw-{}-session-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self {
            dir,
            managers: Vec::new(),
            _turn: turn,
        }
    }

    fn binary(&self, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = self.dir.join("fake-ffmpeg");
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn manager_with(
        &mut self,
        binary: String,
        idle: Option<f64>,
        clock: Option<Clock>,
    ) -> SessionManager {
        let mut config = SessionManagerConfig {
            source_policy: policy(),
            ffmpeg: FFmpegConfig {
                binary,
                ..FFmpegConfig::default()
            },
            ..SessionManagerConfig::default()
        };
        if let Some(idle) = idle {
            config.idle_timeout_seconds = idle;
        }
        if let Some(clock) = clock {
            config.clock = Arc::new(move || *clock.lock().unwrap());
        }
        let manager = SessionManager::new(config);
        self.managers.push(manager.clone());
        manager
    }

    fn manager(&mut self, body: &str) -> SessionManager {
        let binary = self.binary(body);
        self.manager_with(binary, None, None)
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        for manager in &self.managers {
            manager.shutdown();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A monotonic clock the test moves by hand, so TTLs need no sleeping.
type Clock = Arc<Mutex<f64>>;

fn clock() -> Clock {
    Arc::new(Mutex::new(1000.0))
}

fn advance(clock: &Clock, seconds: f64) {
    *clock.lock().unwrap() += seconds;
}

fn alive(pid: Option<u32>) -> bool {
    let Some(pid) = pid else { return false };
    // SAFETY: signal 0 only asks whether the process exists.
    if unsafe { libc::kill(pid as i32, 0) } != 0 {
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    }
    // A reaped child is gone; an unreaped one would still answer signal 0,
    // so the process state is checked too.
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

const A: &str = "https://cdn.example.com/a.mkv";

fn create(
    manager: &SessionManager,
    source: &str,
    decision: &PlaybackDecision,
) -> Result<String, MediaError> {
    manager
        .create(source, decision, None, None, None)
        .map(|session| session.session_id)
}

fn pid(manager: &SessionManager, id: &str) -> Option<u32> {
    manager.get(id).unwrap().pid
}

fn first_chunk(stream: &mut Box<dyn Chunks>) -> Vec<u8> {
    stream.next_chunk().expect("a first chunk")
}

#[test]
fn test_a_direct_decision_starts_no_process() {
    let mut lab = Lab::new("direct");
    let manager = lab.manager(":");
    let session = manager
        .create(
            A,
            &decide(&hdr10_hevc_eac3(), &profile(), None),
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(session.mode, SessionMode::Direct);
    assert_eq!(session.pid, None);
    assert_eq!(session.playback_url.as_deref(), Some(A));
}

#[test]
fn test_a_direct_session_has_nothing_to_relay() {
    let mut lab = Lab::new("direct-relay");
    let manager = lab.manager(":");
    let id = create(&manager, A, &decide(&hdr10_hevc_eac3(), &profile(), None)).unwrap();
    assert_eq!(manager.attach(&id).err().unwrap().code, "SESSION_IS_DIRECT");
}

#[test]
fn test_asking_twice_for_the_same_source_returns_one_session() {
    let mut lab = Lab::new("twice");
    let manager = lab.manager(SLOW_PRODUCER);
    let first = create(&manager, A, &transcode_decision()).unwrap();
    let second = create(&manager, A, &transcode_decision()).unwrap();
    assert_eq!(first, second);
    assert_eq!(manager.active().len(), 1);
}

#[test]
fn test_a_different_source_gets_its_own_session() {
    let mut lab = Lab::new("different");
    let manager = lab.manager(SLOW_PRODUCER);
    let first = create(&manager, A, &transcode_decision()).unwrap();
    let second = create(
        &manager,
        "https://cdn.example.com/b.mkv",
        &transcode_decision(),
    )
    .unwrap();
    assert_ne!(first, second);
}

#[test]
fn test_the_child_starts_on_attach_and_its_output_is_relayed() {
    let mut lab = Lab::new("relayed");
    let manager = lab.manager("i=0\nwhile [ $i -lt 1024 ]; do printf MEDIABOX; i=$((i+1)); done\n");
    let id = create(&manager, A, &transcode_decision()).unwrap();
    assert_eq!(pid(&manager, &id), None);
    let body = collect(manager.attach(&id).unwrap());
    assert!(body == b"MEDIABOX".repeat(1024), "{} bytes", body.len());
    let session = manager.get(&id).unwrap();
    assert!(session.pid.is_some());
    assert_eq!(session.clients, 0);
}

/// Kodi opens a URL three times before it plays it. The reader that ends up
/// playing is the last one, and on a transformed session it used to attach
/// to a pipe the earlier ones had already moved along -- so it never saw the
/// container's header.
#[test]
fn test_a_reader_that_arrives_alone_gets_the_stream_from_the_start() {
    let mut lab = Lab::new("alone");
    let manager = lab.manager(HEADER_THEN_FOREVER);
    let id = create(&manager, A, &transcode_decision()).unwrap();
    let mut first = manager.attach(&id).unwrap();
    assert!(first_chunk(&mut first).starts_with(b"HEADER"));
    let was = pid(&manager, &id);
    drop(first);
    let mut second = manager.attach(&id).unwrap();
    assert!(
        first_chunk(&mut second).starts_with(b"HEADER"),
        "a reader that arrives on its own must be given the header"
    );
    assert_ne!(
        pid(&manager, &id),
        was,
        "it is a new child, not the old pipe"
    );
}

#[test]
fn test_a_reader_that_arrives_beside_another_does_not_rewind_it() {
    let mut lab = Lab::new("beside");
    let manager = lab.manager(HEADER_THEN_FOREVER);
    let id = create(&manager, A, &transcode_decision()).unwrap();
    let mut first = manager.attach(&id).unwrap();
    first_chunk(&mut first);
    let was = pid(&manager, &id);
    let mut second = manager.attach(&id).unwrap();
    first_chunk(&mut second);
    assert_eq!(pid(&manager, &id), was);
}

fn read_a_little(manager: &SessionManager, id: &str) {
    let mut stream = manager.attach(id).unwrap();
    let _ = stream.next_chunk();
}

#[test]
fn test_stop_is_idempotent() {
    let mut lab = Lab::new("idempotent");
    let manager = lab.manager(SLOW_PRODUCER);
    let id = create(&manager, A, &transcode_decision()).unwrap();
    read_a_little(&manager, &id);
    let first = manager.stop(&id, "requested");
    let second = manager.stop(&id, "requested");
    assert_eq!(first["stopped"], true);
    assert_eq!(second["stopped"], false);
    assert_eq!(manager.get(&id).unwrap().state, SessionState::Stopped);
}

#[test]
fn test_stopping_a_session_that_never_existed_is_harmless() {
    let mut lab = Lab::new("never");
    let manager = lab.manager(":");
    assert_eq!(manager.stop(&"f".repeat(32), "requested")["stopped"], false);
}

#[test]
fn test_stop_kills_the_child_and_reaps_it() {
    let mut lab = Lab::new("kills");
    let manager = lab.manager(SLOW_PRODUCER);
    let id = create(&manager, A, &transcode_decision()).unwrap();
    let mut stream = manager.attach(&id).unwrap();
    first_chunk(&mut stream);
    let child = pid(&manager, &id);
    assert!(alive(child));
    manager.stop(&id, "test");
    drop(stream);
    assert!(!alive(child), "the child survived stop()");
    assert!(manager.get(&id).unwrap().exit_code.is_some());
}

#[test]
fn test_a_child_that_ignores_sigterm_is_killed() {
    let mut lab = Lab::new("sigterm");
    let manager = lab.manager(&format!("trap '' TERM\n{SLOW_PRODUCER}"));
    let id = create(&manager, A, &transcode_decision()).unwrap();
    let mut stream = manager.attach(&id).unwrap();
    first_chunk(&mut stream);
    let child = pid(&manager, &id);
    manager.stop(&id, "test");
    drop(stream);
    assert!(!alive(child));
}

#[test]
fn test_a_grandchild_is_taken_down_with_the_session() {
    let mut lab = Lab::new("grandchild");
    let marker = format!("mediabox-session-grandchild-{}", std::process::id());
    let manager = lab.manager(&format!(
        "sh -c 'sleep 600; true' {marker} &\n{SLOW_PRODUCER}"
    ));
    let id = create(&manager, A, &transcode_decision()).unwrap();
    let mut stream = manager.attach(&id).unwrap();
    first_chunk(&mut stream);
    manager.stop(&id, "test");
    drop(stream);
    std::thread::sleep(Duration::from_millis(300));
    let survivors = std::process::Command::new("pgrep")
        .args(["-f", &marker])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&survivors.stdout).trim(),
        "",
        "the session's grandchild survived"
    );
}

#[test]
fn test_an_abandoned_session_is_reaped_after_its_ttl() {
    let mut lab = Lab::new("abandoned");
    let time = clock();
    let binary = lab.binary(SLOW_PRODUCER);
    let manager = lab.manager_with(binary, Some(45.0), Some(Arc::clone(&time)));
    let id = create(&manager, A, &transcode_decision()).unwrap();
    let mut stream = manager.attach(&id).unwrap();
    let _ = stream.next_chunk();
    manager.detach(&id);
    let child = pid(&manager, &id);
    assert_eq!(manager.reap_once(), Vec::<String>::new());
    advance(&time, 46.0);
    assert_eq!(manager.reap_once(), std::slice::from_ref(&id));
    drop(stream);
    assert_eq!(manager.get(&id).unwrap().state, SessionState::Stopped);
    assert!(!alive(child));
}

#[test]
fn test_a_session_with_a_reader_is_not_reaped() {
    let mut lab = Lab::new("reader");
    let time = clock();
    let binary = lab.binary("while :; do head -c 4096 /dev/zero | tr '\\0' x; sleep 0.05; done\n");
    let manager = lab.manager_with(binary, Some(1.0), Some(Arc::clone(&time)));
    let id = create(&manager, A, &transcode_decision()).unwrap();
    let mut stream = manager.attach(&id).unwrap();
    first_chunk(&mut stream);
    advance(&time, 100.0);
    assert_eq!(manager.reap_once(), Vec::<String>::new());
    manager.stop(&id, "requested");
}

#[test]
fn test_a_child_that_exits_on_its_own_ends_the_session() {
    let mut lab = Lab::new("exits");
    let manager = lab.manager("exit 0\n");
    let id = create(&manager, A, &transcode_decision()).unwrap();
    collect(manager.attach(&id).unwrap());
    // The relay ended. The pipe reaches its end when the child closes it on
    // the way out, a moment before the kernel marks it exited; the reference
    // polled in that moment too, and failed in it about one run in six here.
    // The child is waited for (a zombie, until the session reaps it), then
    // the reaper notices the exited child.
    let child = pid(&manager, &id).unwrap();
    let began = std::time::Instant::now();
    while std::fs::read_to_string(format!("/proc/{child}/stat"))
        .ok()
        .and_then(|s| {
            s.rsplit_once(')')
                .map(|(_, rest)| rest.split_whitespace().next() == Some("Z"))
        })
        != Some(true)
    {
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "the child never exited"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(manager.reap_once(), std::slice::from_ref(&id));
    assert_eq!(manager.get(&id).unwrap().state, SessionState::Stopped);
}

#[test]
fn test_shutdown_ends_every_session() {
    let mut lab = Lab::new("shutdown");
    let manager = lab.manager(SLOW_PRODUCER);
    let mut streams = Vec::new();
    let mut pids = Vec::new();
    for name in ["a", "b", "c"] {
        let id = create(
            &manager,
            &format!("https://cdn.example.com/{name}.mkv"),
            &transcode_decision(),
        )
        .unwrap();
        let mut stream = manager.attach(&id).unwrap();
        let _ = stream.next_chunk();
        pids.push(pid(&manager, &id));
        streams.push(stream);
    }
    manager.shutdown();
    drop(streams);
    for child in pids {
        assert!(!alive(child), "pid {child:?} survived shutdown");
    }
}

#[test]
fn test_an_unsupported_source_cannot_become_a_session() {
    let mut lab = Lab::new("unsupported");
    let manager = lab.manager(":");
    let info = media(vec![
        VideoStream {
            pix_fmt: "yuv444p12le",
            ..VideoStream::default()
        }
        .build(),
        audio_stream(),
    ]);
    let error = create(&manager, A, &decide(&info, &profile(), None)).unwrap_err();
    assert_eq!(error.code, "SOURCE_UNSUPPORTED");
}

#[test]
fn test_a_risky_source_the_viewer_chose_is_played_not_refused() {
    // As Stremio plays it: the risk ranks the source last, and a chosen one
    // is opened the way it would have been had nothing been risky.
    let mut lab = Lab::new("risky");
    let manager = lab.manager(":");
    let session = manager
        .create(
            "https://cdn.example.com/dv.mkv",
            &decide(&dolby_vision_profile5(), &profile(), None),
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(session.mode, SessionMode::Direct);
}

#[test]
fn test_an_unknown_session_id_is_not_found() {
    let mut lab = Lab::new("unknown");
    let manager = lab.manager(":");
    assert_eq!(manager.get(&"a".repeat(32)).unwrap_err().code, "NOT_FOUND");
}

#[test]
fn test_a_malformed_session_id_is_rejected_before_any_lookup() {
    let mut lab = Lab::new("malformed");
    let manager = lab.manager(":");
    assert_eq!(
        manager.get("../../etc/passwd").unwrap_err().code,
        "INVALID_REQUEST"
    );
}

#[test]
fn test_a_session_cannot_be_created_for_a_refused_source() {
    let mut lab = Lab::new("refused");
    let manager = lab.manager(":");
    let magnet = format!("magnet:?xt=urn:btih:{}", "a".repeat(40));
    assert_eq!(
        create(&manager, &magnet, &transcode_decision())
            .unwrap_err()
            .code,
        "INVALID_REQUEST"
    );
}

#[test]
fn test_a_failing_binary_reports_instead_of_leaking() {
    let mut lab = Lab::new("missing");
    let manager = lab.manager_with("/nonexistent/ffmpeg".into(), None, None);
    assert_eq!(
        create(&manager, A, &transcode_decision()).unwrap_err().code,
        "FFMPEG_MISSING"
    );
    assert!(manager.list().is_empty());
}

#[test]
fn test_stopped_session_records_are_forgotten_eventually() {
    let mut lab = Lab::new("forgotten");
    let time = clock();
    let binary = lab.binary("exit 0\n");
    let manager = lab.manager_with(binary, None, Some(Arc::clone(&time)));
    let id = create(&manager, A, &transcode_decision()).unwrap();
    manager.stop(&id, "requested");
    advance(&time, 301.0);
    // The reference's default `older_than_seconds`.
    assert_eq!(manager.forget_stopped(300.0), 1);
    assert!(manager.list().is_empty());
}

#[test]
fn test_a_session_reports_the_tracks_it_selected() {
    let mut lab = Lab::new("tracks");
    let manager = lab.manager(":");
    let session = manager
        .create(A, &transcode_decision(), None, None, None)
        .unwrap();
    let tracks = session.selected_tracks();
    assert_eq!(tracks["video"]["action"], "copy");
    assert_eq!(tracks["audio"]["target"]["codec"], "ac3");
    assert_eq!(tracks["audio"]["target"]["channels"], 6);
}

#[test]
fn a_new_session_is_not_published_before_its_admission() {
    let mut lab = Lab::new("publish");
    let manager = lab.manager(":");
    let decision = decide(&hdr10_hevc_eac3(), &profile(), None);
    let (entered, ready) = std::sync::mpsc::channel();
    let (release, proceed) = std::sync::mpsc::channel();
    let creating = manager.clone();
    let first_decision = decision.clone();
    let first = std::thread::spawn(move || {
        creating
            .create_admitted(A, &first_decision, None, None, None, |_| {
                entered.send(()).unwrap();
                proceed.recv().unwrap();
                Ok(())
            })
            .unwrap()
    });
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    let reusing = manager.clone();
    let (finished, result) = std::sync::mpsc::channel();
    let second = std::thread::spawn(move || {
        let reused = reusing
            .create_admitted(A, &decision, None, None, None, |_| {
                panic!("reuse must not admit a second context")
            })
            .unwrap();
        finished.send(reused).unwrap();
    });
    let premature = result.recv_timeout(Duration::from_millis(100));
    release.send(()).unwrap();
    let (created, is_new) = first.join().unwrap();
    assert!(is_new);
    assert!(matches!(
        premature,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    let (reused, is_new) = result.recv_timeout(Duration::from_secs(5)).unwrap();
    second.join().unwrap();
    assert!(!is_new);
    assert_eq!(created.session_id, reused.session_id);
}

#[test]
fn failed_session_records_and_grants_are_reclaimed() {
    let mut lab = Lab::new("failed-prune");
    let time = clock();
    let binary = lab.binary("exit 0\n");
    let manager = lab.manager_with(binary.clone(), None, Some(Arc::clone(&time)));
    let id = create(&manager, A, &transcode_decision()).unwrap();
    // Creation checked the executable path, but exec itself now fails.
    std::fs::write(binary, b"#!/nonexistent/mediabox-test-interpreter\n").unwrap();
    assert!(manager.attach(&id).is_err());
    assert_eq!(manager.get(&id).unwrap().state, SessionState::Failed);
    advance(&time, 301.0);
    assert_eq!(manager.forget_stopped(300.0), 1);
    assert!(manager.list().is_empty());
}

#[test]
fn a_shutdown_manager_cannot_create_another_session() {
    let mut lab = Lab::new("closed-manager");
    let manager = lab.manager(":");
    manager.shutdown();
    assert_eq!(
        create(&manager, A, &transcode_decision()).unwrap_err().code,
        "WORKER_STOPPING"
    );
    assert!(manager.list().is_empty());
}

#[test]
fn reaping_an_exited_leader_also_ends_its_remaining_group() {
    let mut lab = Lab::new("leader-exited");
    let manager =
        lab.manager("(trap '' TERM; while :; do sleep 1; done) &\nprintf '%s\\n' \"$!\"\nexit 0\n");
    let id = create(&manager, A, &transcode_decision()).unwrap();
    let mut stream = manager.attach(&id).unwrap();
    let descendant: u32 = String::from_utf8(first_chunk(&mut stream))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let began = std::time::Instant::now();
    while matches!(
        manager.get(&id).unwrap().state,
        SessionState::Created | SessionState::Running
    ) {
        manager.reap_once();
        assert!(began.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(stream);
    let began = std::time::Instant::now();
    while alive(Some(descendant)) {
        assert!(began.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(manager.get(&id).unwrap().state, SessionState::Stopped);
}

#[test]
fn rewinding_one_child_does_not_block_other_sessions() {
    let mut lab = Lab::new("rewind-unrelated-status");
    let marker = lab.dir.join("terminating");
    let release = lab.dir.join("release");
    let script = format!(
        "trap 'touch \"{}\"; while [ ! -e \"{}\" ]; do sleep 0.02; done; exit 0' TERM\nprintf HEADER\nwhile :; do sleep 0.05; done\n",
        marker.display(),
        release.display()
    );
    let manager = lab.manager(&script);
    let id = create(&manager, A, &transcode_decision()).unwrap();
    let other = create(
        &manager,
        "https://cdn.example.com/other.mkv",
        &decide(&hdr10_hevc_eac3(), &profile(), None),
    )
    .unwrap();
    let mut reader = manager.attach(&id).unwrap();
    assert_eq!(first_chunk(&mut reader), b"HEADER");
    drop(reader);
    let rewinding = manager.clone();
    let rewind_id = id.clone();
    let rewind = std::thread::spawn(move || rewinding.attach(&rewind_id));
    let began = std::time::Instant::now();
    while !marker.exists() && began.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let entered = marker.exists();
    let reading = manager.clone();
    let (sent, received) = std::sync::mpsc::channel();
    let status = std::thread::spawn(move || {
        let _ = sent.send(reading.get(&other));
    });
    let answer = received.recv_timeout(Duration::from_millis(500));
    // Always release the old child before asserting.
    std::fs::write(&release, b"").unwrap();
    status.join().unwrap();
    drop(rewind.join().unwrap().unwrap());
    assert!(entered, "old child must be in TERM handling");
    assert!(
        answer.unwrap().is_ok(),
        "unrelated status must not wait for rewind"
    );
    manager.stop(&id, "requested");
}
