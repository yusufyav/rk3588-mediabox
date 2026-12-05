//! WP-03-FIX 02: a `file:` source is opened once, beneath an allowed
//! directory, by the kernel (`openat2` with `RESOLVE_BENEATH |
//! RESOLVE_NO_MAGICLINKS`), and what is relayed or probed is that opened
//! file. The tree is made in the cargo test directory.

use mediabox_media_worker::api::inspect_through;
use mediabox_media_worker::body::collect;
use mediabox_media_worker::inspector::FFprobeConfig;
use mediabox_media_worker::proxy::gateway::SourceGateway;
use mediabox_media_worker::proxy::relay::Relay;
use mediabox_media_worker::security::{SourcePolicy, open_beneath, open_local_file};
use std::io::Read;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

/// `<tmp>/wp03-local/`:
/// * `media/` — the allowed directory: `film.bin`, `Film Ağır ğ.mkv` (a real
///   film), `sub/`, a symlink out, a symlink in, a fifo;
/// * `media-private/secret` — beside it, sharing its name as a prefix;
/// * `secret` — above it.
fn tree() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("wp03-local");
        let _ = std::fs::remove_dir_all(&dir);
        let media = dir.join("media");
        std::fs::create_dir_all(media.join("sub")).unwrap();
        std::fs::create_dir_all(dir.join("media-private")).unwrap();
        std::fs::write(dir.join("secret"), "SECRET").unwrap();
        std::fs::write(dir.join("media-private/secret"), "SIBLING").unwrap();
        std::fs::write(media.join("film.bin"), b"0123456789abcdef").unwrap();
        std::fs::write(media.join("sub/inner.bin"), b"INNER").unwrap();
        std::fs::write(media.join("%2e%2e"), b"LITERAL").unwrap();
        std::fs::create_dir_all(media.join("nested")).unwrap();
        std::fs::create_dir_all(media.join("nested-other")).unwrap();
        std::fs::write(media.join("nested/film"), b"NESTED").unwrap();
        std::fs::write(media.join("nested-other/film"), b"OTHER").unwrap();
        symlink("../film.bin", media.join("nested/out")).unwrap();
        symlink("../secret", media.join("out-relative")).unwrap();
        symlink(dir.join("secret"), media.join("out-absolute")).unwrap();
        symlink("sub/inner.bin", media.join("in")).unwrap();
        let fifo = std::ffi::CString::new(media.join("fifo").to_str().unwrap()).unwrap();
        // SAFETY: a valid C string; mkfifo only creates the node.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let status = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
            ])
            .arg("testsrc=size=160x120:rate=25:duration=1")
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(media.join("Film Ağır ğ.mkv"))
            .status()
            .unwrap();
        assert!(status.success());
        dir
    })
}

fn media() -> String {
    tree().join("media").display().to_string()
}

fn policy() -> SourcePolicy {
    SourcePolicy {
        allowed_file_prefixes: vec![media()],
        resolve_names: false,
        ..SourcePolicy::default()
    }
}

fn read(url: &str) -> Result<String, String> {
    match open_local_file(url, &policy()) {
        Ok((mut file, _)) => {
            let mut text = String::new();
            file.read_to_string(&mut text).map_err(|e| e.to_string())?;
            Ok(text)
        }
        Err(error) => Err(error.message),
    }
}

fn url(path: &str) -> String {
    format!("file://{}{path}", media())
}

#[test]
fn a_file_beneath_the_allowed_directory_is_opened() {
    assert_eq!(read(&url("/film.bin")).unwrap(), "0123456789abcdef");
    assert_eq!(read(&url("/sub/inner.bin")).unwrap(), "INNER");
    // A link that stays beneath is followed.
    assert_eq!(read(&url("/in")).unwrap(), "INNER");
    // Decoded once: `%252e%252e` is the file literally named `%2e%2e`.
    assert_eq!(read(&url("/%252e%252e")).unwrap(), "LITERAL");
}

#[test]
fn nothing_outside_the_allowed_directory_is_opened() {
    let root = tree().display().to_string();
    for (case, path) in [
        ("traversal", url("/../secret")),
        ("encoded traversal", url("/%2e%2e/secret")),
        ("encoded slash", url("/sub%2f..%2f..%2fsecret")),
        (
            "sibling prefix",
            format!("file://{root}/media-private/secret"),
        ),
        ("relative link out", url("/out-relative")),
        ("absolute link out", url("/out-absolute")),
        ("nul", url("/film.bin%00.mkv")),
        (
            "authority",
            format!("file://evil.example{}/film.bin", media()),
        ),
        ("the directory itself", url("")),
        ("a directory", url("/sub")),
        ("a fifo", url("/fifo")),
    ] {
        let refused = read(&path);
        assert!(refused.is_err(), "{case}: {path} gave {refused:?}");
        let error = refused.unwrap_err();
        assert!(
            !error.contains("SECRET") && !error.contains("SIBLING"),
            "{case}: {error}"
        );
    }
}

#[test]
fn a_magic_link_is_never_followed() {
    // `/proc/self/root` and `/proc/self/cwd` are magic links: allowed as a
    // directory, `/proc/self` still does not lead through them.
    let policy = SourcePolicy {
        allowed_file_prefixes: vec!["/proc/self".into()],
        resolve_names: false,
        ..SourcePolicy::default()
    };
    for path in [
        "file:///proc/self/root/etc/hostname",
        "file:///proc/self/cwd/Cargo.toml",
    ] {
        let refused = open_local_file(path, &policy).map(|_| ()).unwrap_err();
        assert_eq!(
            refused.message, "file url leads outside the allowed directories",
            "{path}"
        );
    }
}

fn denied(url: &str) -> (u16, String) {
    let error = open_local_file(url, &policy()).map(|_| ()).unwrap_err();
    (error.status, error.message)
}

#[test]
fn a_kernel_that_refuses_openat2_is_refused_not_worked_around() {
    // What systemd's RestrictSUIDSGID= does: openat2 answers ENOSYS.
    fn enosys(
        _: std::os::fd::BorrowedFd<'_>,
        _: &std::ffi::CStr,
        _: &libc::open_how,
    ) -> std::io::Result<std::os::fd::OwnedFd> {
        Err(std::io::Error::from_raw_os_error(libc::ENOSYS))
    }
    let error = open_beneath(&tree().join("media"), Path::new("film.bin"), enosys).unwrap_err();
    assert_eq!(error.status, 502);
    assert!(error.message.contains("need openat2"), "{}", error.message);
}

#[test]
fn only_a_regular_file_is_opened_and_nothing_else_is_opened_at_all() {
    // A fifo with no writer would block a readable open; it is found by
    // O_PATH, refused by its type, and never opened.
    let started = std::time::Instant::now();
    let (status, message) = denied(&url("/fifo"));
    assert_eq!(
        (status, message.as_str()),
        (400, "file url does not name a regular file")
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    assert_eq!(
        denied(&url("/sub")).1,
        "file url does not name a regular file"
    );
    // A character device.
    let devices = SourcePolicy {
        allowed_file_prefixes: vec!["/dev".into()],
        resolve_names: false,
        ..SourcePolicy::default()
    };
    let error = open_local_file("file:///dev/null", &devices)
        .map(|_| ())
        .unwrap_err();
    assert_eq!(error.message, "file url does not name a regular file");
}

#[test]
fn a_trailing_slash_or_dot_means_what_it_means_to_the_kernel() {
    for path in ["/film.bin/", "/film.bin/.", "/sub/", "/sub/.", "/in/"] {
        assert!(read(&url(path)).is_err(), "{path} was opened");
    }
    assert_eq!(read(&url("/sub/./inner.bin")).unwrap(), "INNER");
    assert_eq!(read(&url("/sub//inner.bin")).unwrap(), "INNER");
    assert_eq!(read(&url("//film.bin")).unwrap(), "0123456789abcdef");
}

#[test]
fn the_allowed_directory_is_matched_by_its_components_however_it_is_spelled() {
    let nested = SourcePolicy {
        allowed_file_prefixes: vec![format!("{}/nested", media())],
        resolve_names: false,
        ..SourcePolicy::default()
    };
    let read = |path: &str| -> Result<String, String> {
        let url = format!("file://{}{path}", media());
        match open_local_file(&url, &nested) {
            Ok((mut file, _)) => {
                let mut text = String::new();
                file.read_to_string(&mut text).map_err(|e| e.to_string())?;
                Ok(text)
            }
            Err(error) => Err(error.message),
        }
    };
    for path in [
        "/nested/film",
        "//nested/film",
        "/./nested/film",
        "/nested//./film",
    ] {
        assert_eq!(read(path).as_deref(), Ok("NESTED"), "{path}");
    }
    for path in [
        "/nested/film/",
        "/nested/film/.",
        "/nested-other/film",
        "/nested/out",
        "/nested/../film.bin",
        "/nested/%2e%2e/film.bin",
        "/nested",
        "/nested/",
        "/nested/.",
        "/film.bin",
    ] {
        assert!(read(path).is_err(), "{path} was opened");
    }
}

#[test]
fn the_file_opened_is_the_inode_that_was_resolved() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("wp05-inode");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("media")).unwrap();
    std::fs::write(dir.join("secret"), "SECRET").unwrap();
    std::fs::write(dir.join("media/film"), "FIRST").unwrap();
    let policy = SourcePolicy {
        allowed_file_prefixes: vec![dir.join("media").display().to_string()],
        resolve_names: false,
        ..SourcePolicy::default()
    };
    let link = format!("file://{}/film", dir.join("media").display());
    let (mut opened, _) = open_local_file(&link, &policy).unwrap();
    // The name now names another inode, then a link out: the open file is
    // still the one resolved.
    std::fs::write(dir.join("media/other"), "SECOND").unwrap();
    std::fs::rename(dir.join("media/other"), dir.join("media/film")).unwrap();
    std::fs::remove_file(dir.join("media/film")).unwrap();
    symlink("../secret", dir.join("media/film")).unwrap();
    let mut text = String::new();
    opened.read_to_string(&mut text).unwrap();
    assert_eq!(text, "FIRST");
    // And the substituted link is refused when opened afresh.
    let error = open_local_file(&link, &policy).map(|_| ()).unwrap_err();
    assert_eq!(
        error.message,
        "file url leads outside the allowed directories"
    );
    // Close-on-exec, owned by the File.
    use std::os::fd::AsRawFd;
    // SAFETY: F_GETFD on a live descriptor.
    let flags = unsafe { libc::fcntl(opened.as_raw_fd(), libc::F_GETFD) };
    assert!(flags & libc::FD_CLOEXEC != 0);
}

#[test]
fn a_directory_renamed_or_swapped_for_a_link_during_the_walk_never_leads_out() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("wp05-race");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("media/d")).unwrap();
    std::fs::create_dir_all(dir.join("outside")).unwrap();
    std::fs::write(dir.join("media/d/f"), "IN").unwrap();
    std::fs::write(dir.join("outside/f"), "SECRET").unwrap();
    let policy = SourcePolicy {
        allowed_file_prefixes: vec![dir.join("media").display().to_string()],
        resolve_names: false,
        ..SourcePolicy::default()
    };
    let link = format!("file://{}/d/f", dir.join("media").display());
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let swapper = {
        let (stop, dir) = (std::sync::Arc::clone(&stop), dir.clone());
        std::thread::spawn(move || {
            let (d, away) = (dir.join("media/d"), dir.join("media/d.away"));
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                // The directory swapped for a link out, then moved out of the
                // root altogether, then put back.
                std::fs::rename(&d, &away).unwrap();
                symlink("../outside", &d).unwrap();
                std::fs::remove_file(&d).unwrap();
                std::fs::rename(&away, dir.join("outside/moved")).unwrap();
                std::fs::rename(dir.join("outside/moved"), &d).unwrap();
            }
        })
    };
    let mut opened = 0;
    for _ in 0..3000 {
        if let Ok((mut file, _)) = open_local_file(&link, &policy) {
            let mut text = String::new();
            file.read_to_string(&mut text).unwrap();
            assert_eq!(text, "IN");
            opened += 1;
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    swapper.join().unwrap();
    assert!(opened > 0, "the race left no successful open to check");
}

#[test]
fn a_unicode_name_with_spaces_is_relayed_by_range_and_probed() {
    let name = "/Film%20A%C4%9F%C4%B1r%20%C4%9F.mkv";
    let film = std::fs::read(tree().join("media/Film Ağır ğ.mkv")).unwrap();
    let relay = Arc::new(Relay::new(policy()));
    let (status, headers, chunks) = relay.relay(&url(name), Some("bytes=10-19"), 5.0).unwrap();
    assert_eq!(status, 206);
    assert!(
        headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("content-range")
                && v == &format!("bytes 10-19/{}", film.len()))
    );
    assert_eq!(collect(chunks), film[10..20]);
    // ffprobe reads it through the gateway, not by its path.
    let gateway = SourceGateway::start(Arc::clone(&relay), 5.0).unwrap();
    let info = inspect_through(&gateway, &url(name), &FFprobeConfig::default()).unwrap();
    assert_eq!(info.video[0].codec.as_deref(), Some("h264"));
    assert_eq!(info.source_url, url(name));
    // A refused file gets no grant at all.
    assert!(gateway.register(&url("/out-relative"), None).is_err());
    assert_eq!(gateway.grants(), 0);
}
