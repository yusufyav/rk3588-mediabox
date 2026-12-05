//! WP-04's integration checks, beyond the reference's own tests: the
//! subtitle system's children as the operating system sees them (their own
//! process group, a lower priority, no provider credential in their
//! environment, bounded output, a deadline and a cancel kept while they are
//! silent, nothing left behind), a real ffmpeg listening to a real file
//! through the source gateway, the engine's process answering as the
//! in-process engine does, and a cache laid out byte for byte as
//! `media/subtitles/store.py` lays it out.
//!
//! The films here are made by ffmpeg from `lavfi` tones; nothing touches the
//! network.

mod mock;
mod subsynth;

use mediabox_media_worker::api::MediaCore;
use mediabox_media_worker::config::MediaCoreConfig;
use mediabox_media_worker::subtitles::child::{self, Spec, Stopped};
use mediabox_media_worker::subtitles::eligibility::{self, Reference, Thresholds};
use mediabox_media_worker::subtitles::formats::parse;
use mediabox_media_worker::subtitles::runner::{Engine, Facts};
use mediabox_media_worker::subtitles::service::ListenRequest;
use mediabox_media_worker::subtitles::store::{DEFAULT_CEILING_BYTES, SubtitleStore};
use mediabox_media_worker::subtitles::sync::{Interval, Window, frame_rate_ratios};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use subsynth::{Rendition, picture_events, rendition};

fn directory(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("wp04-integration")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn never() -> bool {
    false
}

/// Whether a process of this id still runs (a zombie waiting for a reaper
/// that is not this process does not count as running).
fn running(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => false,
        Ok(stat) => {
            let state = stat
                .rsplit_once(") ")
                .map(|(_, rest)| rest.chars().next().unwrap_or('?'));
            state != Some('Z') && state != Some('X')
        }
    }
}

fn gone_within(pid: i32, limit: Duration) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        if !running(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    !running(pid)
}

/// Field 19 of `/proc/<pid>/stat`: the nice value.
fn niceness(pid: i32) -> Option<i64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(") ")?;
    rest.split(' ').nth(16)?.parse().ok()
}

fn sh(script: &str) -> Vec<String> {
    vec!["/bin/sh".into(), "-c".into(), script.into()]
}

fn spec<'a>(
    argv: Vec<String>,
    timeout: Duration,
    cancelled: &'a (dyn Fn() -> bool + Sync),
) -> Spec<'a> {
    Spec {
        argv,
        stdin: None,
        stdout_limit: 1 << 20,
        stderr_limit: 1 << 16,
        stop_at_stdout_limit: false,
        timeout,
        niceness: None,
        cancelled,
    }
}

// ------------------------------------------------------------ children

#[test]
fn a_silent_child_is_stopped_at_its_deadline_with_its_group() {
    let dir = directory("deadline");
    let pids = dir.join("pids");
    // The leader starts a grandchild in its group, says both ids, and then
    // writes nothing at all.
    let script = format!("sleep 60 & echo $$ $! > {}; wait", pids.display());
    let started = Instant::now();
    let outcome = child::run(spec(sh(&script), Duration::from_millis(400), &never)).unwrap();
    let elapsed = started.elapsed();
    assert_eq!(outcome.stopped, Some(Stopped::TimedOut));
    assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
    let ids: Vec<i32> = std::fs::read_to_string(&pids)
        .unwrap()
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();
    assert_eq!(ids[0] as u32, outcome.pid);
    // The leader was reaped; the grandchild went with the group.
    assert!(!running(ids[0]), "the leader {} is left", ids[0]);
    assert!(
        gone_within(ids[1], Duration::from_secs(3)),
        "the grandchild {} is left",
        ids[1]
    );
}

#[test]
fn a_cancel_stops_a_silent_child() {
    let flag = Arc::new(AtomicBool::new(false));
    let raised = Arc::clone(&flag);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        raised.store(true, Ordering::SeqCst);
    });
    let cancelled = move || flag.load(Ordering::SeqCst);
    let started = Instant::now();
    let outcome = child::run(spec(
        sh("exec sleep 60"),
        Duration::from_secs(60),
        &cancelled,
    ))
    .unwrap();
    assert_eq!(outcome.stopped, Some(Stopped::Cancelled));
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert!(!running(outcome.pid as i32));
}

#[test]
fn output_is_bounded_and_the_child_has_its_own_group_and_priority() {
    // Ten million bytes offered, a mebibyte kept; the rest is drained.
    let outcome = child::run(spec(
        sh("head -c 10000000 /dev/zero"),
        Duration::from_secs(30),
        &never,
    ))
    .unwrap();
    assert_eq!(outcome.stdout.len(), 1 << 20);
    assert!(outcome.stdout_truncated);
    assert!(outcome.status.unwrap().success());

    // Its group and its priority, as it reads them itself.
    // The priority is set just after the start: the child waits a moment
    // before it looks.
    let mut asked = spec(
        sh("sleep 0.3; cat /proc/$$/stat"),
        Duration::from_secs(10),
        &never,
    );
    asked.niceness = Some(10);
    let outcome = child::run(asked).unwrap();
    let stat = String::from_utf8(outcome.stdout).unwrap();
    let fields: Vec<&str> = stat.rsplit_once(") ").unwrap().1.split(' ').collect();
    let (pgrp, nice): (u32, i64) = (fields[2].parse().unwrap(), fields[16].parse().unwrap());
    assert_eq!(pgrp, outcome.pid, "the child leads a group of its own");
    assert_eq!(nice, 10);
}

/// Run by `children_never_see_the_provider_credentials`, in a copy of this
/// test binary started with those variables set; alone it has nothing to do.
#[test]
fn child_environment_probe() {
    if std::env::var_os("MEDIABOX_WP04_ENV_PROBE").is_none() {
        return;
    }
    let outcome = child::run(spec(
        vec!["/usr/bin/env".into()],
        Duration::from_secs(10),
        &never,
    ))
    .unwrap();
    let seen = String::from_utf8(outcome.stdout).unwrap();
    let names: Vec<&str> = seen
        .lines()
        .filter_map(|l| l.split_once('=').map(|(n, _)| n))
        .collect();
    assert!(
        names.contains(&"MEDIABOX_WP04_ENV_PROBE"),
        "the environment is passed on at all"
    );
    for withheld in [
        "OPENSUBTITLES_API_KEY",
        "OPENSUBTITLES_PASSWORD",
        "CREDENTIALS_DIRECTORY",
        "HTTPS_PROXY",
        "http_proxy",
    ] {
        assert!(!names.contains(&withheld), "{withheld} reached a child");
    }
    println!("probe-ok");
}

#[test]
fn children_never_see_the_provider_credentials() {
    // The worker never changes its own environment; the variables are set
    // on a second copy of this binary instead.
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "child_environment_probe",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("MEDIABOX_WP04_ENV_PROBE", "1")
        .env("OPENSUBTITLES_API_KEY", "not-a-real-key")
        .env("OPENSUBTITLES_PASSWORD", "not-a-real-password")
        .env("CREDENTIALS_DIRECTORY", "/nonexistent")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("http_proxy", "http://127.0.0.1:9")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{said}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(said.contains("probe-ok"), "{said}");
}

// -------------------------------------------------------------- engine

fn worker() -> Engine {
    Engine {
        program: PathBuf::from(env!("CARGO_BIN_EXE_mediabox-media-worker")),
    }
}

/// An engine process seen running: its id and its nice value.
type Sighting = (i32, Option<i64>);

/// The worker's children of this process, by the name the kernel gives the
/// worker's binary (`comm` is cut at 15 characters).
fn engine_children() -> Vec<i32> {
    let me = std::process::id().to_string();
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some((head, rest)) = stat.rsplit_once(") ") else {
            continue;
        };
        let parent = rest.split(' ').nth(1).unwrap_or("");
        if head.ends_with("(mediabox-media-") && parent == me {
            found.push(pid);
        }
    }
    found
}

fn film_references() -> (Vec<Interval>, Reference, Reference) {
    let f = subsynth::film(1);
    let truth = f.reference.clone();
    let pgs = Reference::new(
        "picture",
        picture_events(&rendition(&truth, 11, Rendition::default())),
        Some(5),
    );
    let second = Reference::new(
        "picture",
        picture_events(&rendition(&truth, 13, Rendition::default())),
        Some(6),
    );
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
    let cues: Vec<Interval> = turkish.iter().map(|(a, b)| (a - 4.2, b - 4.2)).collect();
    (cues, pgs, second)
}

/// The engine is this binary, in a process of its own ten steps nicer than
/// the worker (`os.nice(10)` in the reference: relative, so a worker that
/// already runs at -4, as this desktop runs its tools, gets 6); a cancel
/// stops it whatever it is doing; and what it answers is what the engine
/// answers in this process. One test, so no other engine of this process
/// is running while it counts them.
#[test]
fn the_engine_is_a_lower_priority_process_that_answers_as_the_engine_does() {
    let (cues, pgs, second) = film_references();
    let f = subsynth::film(1);
    let windows: Vec<Window> = subsynth::listen(
        &f.heard,
        &(0..80)
            .map(|k| (30.0 + 75.0 * k as f64, 60.0 + 75.0 * k as f64))
            .collect::<Vec<_>>(),
    );
    // How long the engine takes when it is let finish, for the record.
    let timed = Instant::now();
    let whole = worker().align(
        &cues,
        &windows,
        Some(f.duration),
        &frame_rate_ratios(),
        &never,
    );
    eprintln!(
        "engine align, uncancelled: {:?} ({})",
        timed.elapsed(),
        whole.map(|r| r.decision).unwrap_or_default()
    );

    // Watched while it runs: its priority is read, then it is cancelled.
    let expected = (niceness(std::process::id() as i32).unwrap() + 10).min(19);
    let seen: Arc<Mutex<Option<Sighting>>> = Arc::default();
    let watch = Arc::clone(&seen);
    let until = Instant::now() + Duration::from_secs(5);
    let cancelled = move || {
        if let Some(pid) = engine_children().first().copied() {
            let nice = niceness(pid);
            if nice == Some(expected) || Instant::now() > until {
                *watch.lock().unwrap() = Some((pid, nice));
                return true;
            }
        }
        Instant::now() > until
    };
    let started = Instant::now();
    let stopped = worker().align(
        &cues,
        &windows,
        Some(f.duration),
        &frame_rate_ratios(),
        &cancelled,
    );
    let (pid, nice) = seen.lock().unwrap().expect("the engine was seen running");
    assert_eq!(nice, Some(expected));
    assert!(stopped.is_err(), "a cancelled engine has no answer");
    assert!(started.elapsed() < Duration::from_secs(8));
    assert!(!running(pid), "the engine {pid} is left");
    assert!(engine_children().is_empty());

    // What it answers, task by task, is the in-process answer.
    let th = Thresholds::default();
    let names: [Option<&str>; 0] = [];
    let isolated = worker()
        .evaluate(
            &cues,
            &pgs,
            &Facts {
                video_rate: Some(24.0),
                duration: Some(f.duration),
                reversed_cues: 0,
                names: &names,
            },
            &never,
        )
        .unwrap();
    let local = eligibility::evaluate(&cues, &pgs, Some(24.0), Some(f.duration), 0, &names, &th);
    assert_eq!(isolated.as_json(), local.as_json());
    let isolated = worker()
        .cross_check(&pgs, &second, Some(24.0), &never)
        .unwrap();
    let local = eligibility::cross_check_offset(&pgs, &second, Some(24.0), &th);
    assert_eq!(isolated, local);
    assert!(engine_children().is_empty());
}

#[test]
fn an_engine_that_never_answers_is_stopped_with_its_group() {
    // A stand-in engine (a shell script, as the reference's fake binaries
    // were): it says its id and its child's, and then nothing.
    let dir = directory("silent-engine");
    let pids = dir.join("pids");
    let program = dir.join("engine.sh");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\nsleep 60 &\necho $$ $! > {}\nwait\n",
            pids.display()
        ),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&program).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    std::fs::set_permissions(&program, permissions).unwrap();

    let flag = Arc::new(AtomicBool::new(false));
    let raised = Arc::clone(&flag);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        raised.store(true, Ordering::SeqCst);
    });
    let cancelled = move || flag.load(Ordering::SeqCst);
    let started = Instant::now();
    let answer = Engine { program }.cross_check(
        &Reference::new("text", vec![1.0, 2.0], None),
        &Reference::new("text", vec![1.0, 2.0], None),
        None,
        &cancelled,
    );
    let message = answer.unwrap_err();
    assert!(message.contains("sync engine"), "{message}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    let ids: Vec<i32> = std::fs::read_to_string(&pids)
        .unwrap()
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();
    assert!(!running(ids[0]), "the engine {} is left", ids[0]);
    assert!(
        gone_within(ids[1], Duration::from_secs(3)),
        "its child {} is left",
        ids[1]
    );
}

// --------------------------------------------------------------- sound

fn ffmpeg(args: &[&str]) {
    let status = Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "ffmpeg {args:?}");
}

/// Bursts of a 1 kHz tone where the "lines" are, silence between.
const BURSTS: &str = "between(t,10,12)+between(t,40,43)+between(t,61,62.5)";

fn films(dir: &Path) -> (PathBuf, PathBuf) {
    let stereo = dir.join("stereo.mkv");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=1000:sample_rate=48000:duration=90",
        "-af",
        &format!("volume='if({BURSTS},0.5,0)':eval=frame,aformat=channel_layouts=stereo"),
        "-c:a",
        "pcm_s16le",
        stereo.to_str().unwrap(),
    ]);
    // 5.1: the bursts on the centre alone; the fronts carry a steady tone
    // as loud, which a downmix would hear everywhere.
    let surround = dir.join("surround.mkv");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=1000:sample_rate=48000:duration=90",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=300:sample_rate=48000:duration=90",
        "-filter_complex",
        &format!(
            "[0:a]volume='if({BURSTS},0.5,0)':eval=frame[b];[1:a]volume=0.5[s];\
             [b][s]amerge=inputs=2,pan=5.1(side)|FL=c1|FR=c1|FC=c0|LFE=0*c0|SL=0*c0|SR=0*c0[out]"
        ),
        // FLAC keeps the channel layout in Matroska; PCM there loses it.
        "-map",
        "[out]",
        "-t",
        "90",
        "-c:a",
        "flac",
        surround.to_str().unwrap(),
    ]);
    (stereo, surround)
}

fn close_spans(heard: &[Interval], expected: &[Interval], tolerance: f64) {
    assert_eq!(heard.len(), expected.len(), "{heard:?} is not {expected:?}");
    for ((a, b), (x, y)) in heard.iter().zip(expected) {
        assert!(
            (a - x).abs() <= tolerance && (b - y).abs() <= tolerance,
            "{heard:?} is not {expected:?}"
        );
    }
}

#[test]
fn a_real_window_is_heard_through_the_gateway_from_where_it_starts() {
    let dir = directory("sound");
    let (stereo, surround) = films(&dir);
    let core = MediaCore::new(MediaCoreConfig {
        allowed_file_prefixes: vec![dir.to_string_lossy().into_owned()],
        subtitle_cache_dir: Some(dir.join("cache").to_string_lossy().into_owned()),
        streaming_server_url: mock::closed_origin(),
        stremio_api_url: mock::closed_origin(),
        ..MediaCoreConfig::default()
    })
    .unwrap();
    // The worker's own listener: ffmpeg is handed a gateway address.
    let listen = core.subtitles.hooks().listen;
    let source = format!("file://{}", stereo.display());
    let (window, bytes) = listen(&ListenRequest {
        source_url: &source,
        start: 35.0,
        length: 30.0,
        audio_index: None,
        centre: false,
        cancelled: &never,
    })
    .unwrap();
    assert_eq!(bytes, 30 * 8000 * 2, "30 s of 8 kHz mono, 16-bit");
    assert_eq!((window.start, window.end), (35.0, 65.0));
    close_spans(&window.speech, &[(40.0, 43.0), (61.0, 62.5)], 0.1);

    // From the centre of a 5.1 film, the lines alone.
    let source = format!("file://{}", surround.display());
    let (window, _) = listen(&ListenRequest {
        source_url: &source,
        start: 0.0,
        length: 30.0,
        audio_index: Some(0),
        centre: true,
        cancelled: &never,
    })
    .unwrap();
    close_spans(&window.speech, &[(10.0, 12.0)], 0.1);
    core.shutdown();
}

#[test]
fn a_window_whose_source_stalls_is_given_up_on_cancel() {
    let dir = directory("stall");
    // The streaming server's media path: headers, then nothing.
    let server = mock::MockServer::start(Arc::new(|_, stream| {
        if mock::write_head(stream, 200, &[("Content-Length", "100000000".to_string())]).is_ok() {
            std::thread::sleep(Duration::from_secs(20));
        }
    }));
    let core = MediaCore::new(MediaCoreConfig {
        subtitle_cache_dir: Some(dir.join("cache").to_string_lossy().into_owned()),
        streaming_server_url: server.origin(),
        stremio_api_url: mock::closed_origin(),
        ..MediaCoreConfig::default()
    })
    .unwrap();
    let listen = core.subtitles.hooks().listen;
    let source = format!("{}/{}/0", server.origin(), "a".repeat(40));
    let flag = Arc::new(AtomicBool::new(false));
    let raised = Arc::clone(&flag);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(800));
        raised.store(true, Ordering::SeqCst);
    });
    let cancelled = move || flag.load(Ordering::SeqCst);
    let started = Instant::now();
    let heard = listen(&ListenRequest {
        source_url: &source,
        start: 600.0,
        length: 30.0,
        audio_index: None,
        centre: false,
        cancelled: &cancelled,
    });
    let error = heard.expect_err("nothing is heard from a stalled source");
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );
    // What it says names neither the gateway's address nor its grant.
    assert!(!error.0.contains("127.0.0.1"), "{}", error.0);
    core.shutdown();
}

// --------------------------------------------------------------- cache

/// `media/subtitles/store.py`'s `digest`, written out from its definition:
/// `sha256("\x1f".join(parts))`, its first 32 hex digits.
fn python_digest(parts: &[&str]) -> String {
    let digest = Sha256::digest(parts.join("\x1f").as_bytes());
    digest
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()[..32]
        .to_string()
}

/// What the reference wrote and reads: the same paths, `json.dumps` with
/// its default separators and `ensure_ascii=False`, floats as Python
/// prints them. The expected texts are written from that format by hand;
/// none is taken from what this crate writes.
#[test]
fn the_cache_is_laid_out_as_the_reference_lays_it_out() {
    let dir = directory("cache");
    let store = SubtitleStore::new(Some(&dir), DEFAULT_CEILING_BYTES).unwrap();
    let video = "osh:00ff00ff00ff00ff:123456789";

    // A subtitle: its key is the digest of its text, its file that text.
    let document = parse(
        b"1\n00:00:01,000 --> 00:00:02,500\n\xc4\x9e\xc3\xbc\xc5\x9f\n",
        Some("tur"),
    )
    .unwrap();
    let key = store.put(&document).unwrap();
    let kept = std::fs::read_to_string(dir.join("files").join(format!("{key}.srt"))).unwrap();
    assert_eq!(key, python_digest(&["subtitle", &kept]));
    assert!(kept.contains("Ğüş"));

    // Written: byte for byte what `json.dumps(payload, ensure_ascii=False)` gives.
    let written = |folder: &str, parts: &[&str]| {
        std::fs::read_to_string(
            dir.join(folder)
                .join(format!("{}.json", python_digest(parts))),
        )
        .unwrap()
    };
    store
        .keep_speech(
            video,
            &[Window::new(10.0, 40.0, vec![(12.0, 13.5), (20.25, 21.0)])],
            "centre",
        )
        .unwrap();
    assert_eq!(
        written("speech", &["speech", video, "centre"]),
        format!(
            r#"{{"video": "{video}", "windows": [{{"start": 10.0, "end": 40.0, "speech": [[12.0, 13.5], [20.25, 21.0]]}}]}}"#
        )
    );
    store
        .keep_result(video, &key, "algo", &json!({"result": {"decision": "apply", "offset": 4.2, "scale": 1.0, "reason": "çok iyi"}}))
        .unwrap();
    assert_eq!(
        written("sync", &[video, &key, "algo"]),
        r#"{"result": {"decision": "apply", "offset": 4.2, "scale": 1.0, "reason": "çok iyi"}}"#
    );
    store
        .keep_provider_file("opensubtitles_com", "601", &key)
        .unwrap();
    assert_eq!(
        written("provider", &["provider", "opensubtitles_com", "601"]),
        format!(r#"{{"key": "{key}"}}"#)
    );

    // Read: files as the reference left them.
    let place = |folder: &str, parts: &[&str], text: &str| {
        std::fs::write(
            dir.join(folder)
                .join(format!("{}.json", python_digest(parts))),
            text,
        )
        .unwrap();
    };
    place(
        "speech",
        &["speech", "url:old"],
        r#"{"video": "url:old", "windows": [{"start": 300.0, "end": 330.0, "speech": [[301.5, 303.0]]}, {"start": 600, "end": 630, "speech": []}]}"#,
    );
    let heard = store.speech("url:old", "");
    assert_eq!(heard.len(), 2);
    assert_eq!(
        (heard[0].start, heard[0].end, heard[0].speech.clone()),
        (300.0, 330.0, vec![(301.5, 303.0)])
    );
    assert_eq!((heard[1].start, heard[1].end), (600.0, 630.0));
    assert!(
        store.speech("url:old", "centre").is_empty(),
        "the downmix is not the centre"
    );
    place(
        "reference",
        &["reference", "url:old", "mbidx-4"],
        r#"{"version": "mbidx-4", "videoRate": 23.976, "reason": "", "bytes": 123456, "reference": {"kind": "picture", "times": [1.5, 2.0], "track": 5}}"#,
    );
    let reference = store.reference("url:old", "mbidx-4").unwrap();
    assert_eq!(reference["bytes"], 123456);
    place(
        "sync",
        &["url:old", &key, "algo"],
        r#"{"result": {"decision": "reject", "model": "rejected"}}"#,
    );
    assert_eq!(
        store.result("url:old", &key, "algo").unwrap(),
        json!({"result": {"decision": "reject", "model": "rejected"}})
    );
    place(
        "provider",
        &["provider", "opensubtitles_com", "602"],
        &format!(r#"{{"key": "{key}"}}"#),
    );
    assert_eq!(
        store.provider_file("opensubtitles_com", "602").as_deref(),
        Some(key.as_str())
    );
    // A key whose file is gone is no key.
    place(
        "provider",
        &["provider", "opensubtitles_com", "603"],
        &format!(r#"{{"key": "{}"}}"#, "0".repeat(32)),
    );
    assert_eq!(store.provider_file("opensubtitles_com", "603"), None);
}
