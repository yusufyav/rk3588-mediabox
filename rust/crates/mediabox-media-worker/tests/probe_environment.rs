//! The provider credentials the worker holds never reach a child. The Python
//! worker guaranteed it by taking `OPENSUBTITLES_*` out of its environment at
//! start; this build does that too (`tests/startup_environment.rs`), and
//! every child it starts — ffprobe, the session's ffmpeg, the subtitle
//! system's ffmpeg and its engine — is started through one filter that
//! withholds `OPENSUBTITLES_*`, `CREDENTIALS_DIRECTORY` and every proxy
//! variable: ffmpeg's HTTP protocol honours `http_proxy`, and a proxy would
//! reach what the source policy refused. Each of the four is checked here.
//!
//! A test binary of its own: it sets variables, and nothing else may run
//! beside it while it does.

mod common;

use mediabox_media_worker::body::collect;
use mediabox_media_worker::inspector::ffprobe::{FFprobeConfig, run_ffprobe};
use mediabox_media_worker::policy::{decide, get_profile};
use mediabox_media_worker::proxy::ffmpeg::FFmpegConfig;
use mediabox_media_worker::proxy::session::{SessionManager, SessionManagerConfig};
use mediabox_media_worker::security::SourcePolicy;
use mediabox_media_worker::subtitles::audio::{self, ListenConfig};
use mediabox_media_worker::subtitles::eligibility::Reference;
use mediabox_media_worker::subtitles::runner::Engine;
use std::os::unix::fs::PermissionsExt;

const WITHHELD: [&str; 8] = [
    "OPENSUBTITLES_API_KEY",
    "OPENSUBTITLES_PASSWORD",
    "OPENSUBTITLES_SOMETHING_NEW",
    "CREDENTIALS_DIRECTORY",
    "HTTP_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "no_proxy",
];

fn script(path: &std::path::Path, body: String) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn assert_withheld(environment: &str) {
    for name in WITHHELD {
        assert!(
            !environment.contains(&format!("{name}=")),
            // The name only: the rest of the environment is the machine's.
            "{name} reached a child"
        );
    }
    assert!(
        !environment.contains("not-for-children"),
        "a withheld value reached a child"
    );
    assert!(environment.contains("PATH="));
}

#[test]
fn a_child_never_inherits_the_provider_credentials_or_a_proxy() {
    let dir = std::env::temp_dir().join(format!("mbmw-{}-environment", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // SAFETY: the only test in this binary; no other thread reads the
    // environment while it is written.
    for name in WITHHELD {
        unsafe { std::env::set_var(name, "http://not-for-children:3128") };
    }

    let probed = dir.join("probe-env");
    let ffprobe = dir.join("fake-ffprobe");
    script(
        &ffprobe,
        format!(
            "#!/bin/sh\nenv > '{}'\necho '{{\"streams\": []}}'\n",
            probed.display()
        ),
    );
    let config = FFprobeConfig {
        binary: ffprobe.to_string_lossy().into_owned(),
        timeout_seconds: 10.0,
        ..Default::default()
    };
    let _ = run_ffprobe("http://x", &config, false);
    assert_withheld(&std::fs::read_to_string(&probed).unwrap());

    // The session's ffmpeg: it writes its environment as its output.
    let ffmpeg = dir.join("fake-ffmpeg");
    script(&ffmpeg, "#!/bin/sh\nenv\n".into());
    let manager = SessionManager::new(SessionManagerConfig {
        source_policy: SourcePolicy {
            resolve_names: false,
            ..SourcePolicy::default()
        },
        ffmpeg: FFmpegConfig {
            binary: ffmpeg.to_string_lossy().into_owned(),
            ..FFmpegConfig::default()
        },
        ..SessionManagerConfig::default()
    });
    let decision = decide(
        &common::hdr10_hevc_truehd_atmos(),
        &get_profile(None).unwrap(),
        None,
    );
    let session = manager
        .create("https://cdn.example.com/a.mkv", &decision, None, None, None)
        .unwrap();
    let output = collect(manager.attach(&session.session_id).unwrap());
    manager.shutdown();
    assert_withheld(&String::from_utf8_lossy(&output));

    // The subtitle system's ffmpeg, listening to a window.
    let heard = dir.join("listen-env");
    let listener = dir.join("fake-listen-ffmpeg");
    script(
        &listener,
        format!("#!/bin/sh\nenv > '{}'\n", heard.display()),
    );
    let config = ListenConfig {
        ffmpeg: listener.to_string_lossy().into_owned(),
        ..ListenConfig::default()
    };
    let _ = audio::listen(
        "http://127.0.0.1:9/a.mkv",
        0.0,
        1.0,
        &config,
        None,
        false,
        &|| false,
    );
    assert_withheld(&std::fs::read_to_string(&heard).unwrap());

    // The isolated sync engine.
    let engine_env = dir.join("engine-env");
    let program = dir.join("fake-engine");
    script(
        &program,
        format!("#!/bin/sh\nenv > '{}'\n", engine_env.display()),
    );
    let reference = Reference::new("text", vec![1.0, 2.0], None);
    let _ = Engine { program }.cross_check(&reference, &reference, None, &|| false);
    assert_withheld(&std::fs::read_to_string(&engine_env).unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}
