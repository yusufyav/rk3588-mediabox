//! Architecture proof (`media/tests/test_architecture.py`), for this crate.
//!
//! Crude on purpose, as the reference is: they read the source. The rules
//! that concern the Python package's imports become rules about this crate's
//! manifest and dependency graph.

use mediabox_media_worker::policy::capabilities::rk3588_orangepi5_production as rk3588_production;
use mediabox_media_worker::policy::profiles;
use std::path::{Path, PathBuf};

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn source_files() -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(&crate_root().join("src"), &mut files);
    files.sort();
    assert!(!files.is_empty());
    files
}

fn relative(path: &Path) -> String {
    path.strip_prefix(crate_root())
        .unwrap()
        .display()
        .to_string()
}

/// The file with its comments and string literals removed: prose may name
/// the provider, code may not depend on it.
fn code_only(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut kept = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
        } else if c == 'r'
            && matches!(next, Some('"' | '#'))
            && !chars[..i]
                .last()
                .is_some_and(|p| p.is_alphanumeric() || *p == '_')
        {
            // A raw string: r"..." or r#"..."#.
            let mut hashes = 0;
            let mut j = i + 1;
            while chars.get(j) == Some(&'#') {
                hashes += 1;
                j += 1;
            }
            if chars.get(j) != Some(&'"') {
                kept.push(c);
                i += 1;
                continue;
            }
            j += 1;
            loop {
                if j >= chars.len() {
                    break;
                }
                if chars[j] == '"' && (0..hashes).all(|k| chars.get(j + 1 + k) == Some(&'#')) {
                    j += 1 + hashes;
                    break;
                }
                j += 1;
            }
            kept.push_str("\"\"");
            i = j;
        } else if c == '"' {
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                if chars[i] == '\\' {
                    i += 1;
                }
                i += 1;
            }
            i += 1;
            kept.push_str("\"\"");
        } else if c == '\'' && (chars.get(i + 2) == Some(&'\'') || next == Some('\\')) {
            // A char literal ('"', '\''); a lifetime has no closing quote.
            i += if next == Some('\\') { 2 } else { 1 };
            while i < chars.len() && chars[i] != '\'' {
                i += 1;
            }
            i += 1;
        } else {
            kept.push(c);
            i += 1;
        }
    }
    kept
}

const DOM_MARKERS: &[&str] = &[
    "document.querySelector",
    "querySelectorAll",
    "getElementById",
    "getElementsByClassName",
    "innerHTML",
    "outerHTML",
    "window.core",
    "window.location",
    "addEventListener",
    "HTMLParser",
    "BeautifulSoup",
    "selenium",
    "playwright",
    "webdriver",
    "puppeteer",
    "chromium",
    "headless_browser",
    "<script",
    "<div",
];

const WEB_APP_MARKERS: &[&str] = &[
    "stremio-web",
    "/hlsv2/",
    "shell.js",
    "shell.css",
    "/ui/",
    "CoreProvider",
    "deepLinks",
    "externalPlayer",
];

#[test]
fn no_module_touches_a_dom_or_drives_a_browser() {
    let mut offenders = Vec::new();
    for path in source_files() {
        let text = std::fs::read_to_string(&path).unwrap();
        for marker in DOM_MARKERS {
            if text.contains(marker) {
                offenders.push(format!("{}: {marker:?}", relative(&path)));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "the media core must never read a rendered page: {offenders:?}"
    );
}

#[test]
fn no_module_references_the_stremio_web_application() {
    let mut offenders = Vec::new();
    for path in source_files() {
        let code = code_only(&std::fs::read_to_string(&path).unwrap());
        for marker in WEB_APP_MARKERS {
            if code.contains(marker) {
                offenders.push(format!("{}: {marker:?}", relative(&path)));
            }
        }
    }
    assert!(offenders.is_empty(), "{offenders:?}");
}

/// The `[dependencies]` table of the manifest, by name.
fn dependencies() -> Vec<String> {
    let manifest = std::fs::read_to_string(crate_root().join("Cargo.toml")).unwrap();
    let mut names = Vec::new();
    let mut inside = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            inside = line == "[dependencies]";
            continue;
        }
        if inside
            && let Some((name, _)) = line.split_once('=')
            && !line.starts_with('#')
        {
            names.push(name.trim().to_string());
        }
    }
    names.sort();
    names
}

/// The reference imported nothing from the control plane; this crate has no
/// path or git dependency on anything in the repository.
#[test]
fn the_media_core_imports_nothing_from_the_control_plane() {
    let manifest = std::fs::read_to_string(crate_root().join("Cargo.toml")).unwrap();
    assert!(
        !manifest.contains("path = \"..") && !manifest.contains("git ="),
        "{manifest}"
    );
    for path in source_files() {
        let code = code_only(&std::fs::read_to_string(&path).unwrap());
        for forbidden in ["mediaboxd", "mediabox_tv", "mediabox_ui", "webui"] {
            assert!(
                !code.contains(forbidden),
                "{}: {forbidden}",
                relative(&path)
            );
        }
    }
}

/// The reference ran on stock Python with nothing installed. Here the
/// equivalent is a closed list of direct dependencies. Since WP-03 the worker
/// speaks HTTPS itself (the provider API, addons, the relay), so its one TLS
/// stack is rustls with the platform's certificate store; OpenSSL and
/// native-tls stay out of the graph.
#[test]
fn the_media_core_has_no_dependency_beyond_the_agreed_set() {
    let allowed = [
        "base64",
        "bytes",
        "clap",
        "flate2",
        "http-body-util",
        "hyper",
        "hyper-util",
        "libc",
        "reqwest",
        "rustls",
        "rustls-platform-verifier",
        "serde",
        "serde_json",
        "sha2",
        "thiserror",
        "tokio",
        "tokio-rustls",
        "unicode-normalization",
        "url",
    ];
    assert_eq!(dependencies(), allowed);
    let lock = std::fs::read_to_string(crate_root().join("Cargo.lock")).unwrap();
    for other in ["openssl", "openssl-sys", "native-tls"] {
        assert!(
            !lock.contains(&format!("name = \"{other}\"\n")),
            "Cargo.lock carries {other}"
        );
    }
}

/// The reference's rule: only `media/stremio/` names the provider's host.
#[test]
fn only_the_stremio_package_knows_the_stremio_api_host() {
    for path in source_files() {
        if relative(&path).starts_with("src/stremio/") {
            continue;
        }
        assert!(
            !std::fs::read_to_string(&path).unwrap().contains("strem.io"),
            "{}",
            relative(&path)
        );
    }
}

#[test]
fn the_policy_layer_has_no_code_dependency_on_the_provider() {
    for path in source_files() {
        let name = relative(&path);
        if name.starts_with("src/policy/")
            || name.starts_with("src/inspector/")
            || name.starts_with("src/proxy/")
            || name == "src/security.rs"
        {
            let code = code_only(&std::fs::read_to_string(&path).unwrap()).to_lowercase();
            assert!(!code.contains("stremio"), "{name}");
        }
    }
}

/// The routes this build answers or refuses are the matches in `api.rs`;
/// none of their names names the provider.
#[test]
fn the_public_api_route_names_do_not_name_the_provider() {
    let api = std::fs::read_to_string(crate_root().join("src/api.rs")).unwrap();
    let routes: Vec<&str> = api
        .lines()
        .filter(|line| line.trim_start().starts_with("(\"") || line.contains("Some(\""))
        .collect();
    assert!(!routes.is_empty(), "the dispatcher should name its routes");
    for route in routes {
        assert!(
            !route.to_lowercase().contains("stremio"),
            "route names the provider: {route}"
        );
    }
}

/// A stray `codec == "hevc"` is how a policy stops being reviewable.
#[test]
fn codec_names_are_not_hard_coded_outside_the_profile() {
    let mut offenders = Vec::new();
    for name in ["decide.rs", "ranking.rs", "video.rs"] {
        let text = std::fs::read_to_string(crate_root().join("src/policy").join(name)).unwrap();
        for (number, line) in text.lines().enumerate() {
            let stripped = line.trim();
            if stripped.starts_with("//") {
                continue;
            }
            for codec in ["\"hevc\"", "\"h264\"", "\"av1\"", "\"vp9\""] {
                if stripped.contains(codec) {
                    offenders.push(format!("{name}:{}: {stripped}", number + 1));
                }
            }
        }
    }
    assert!(offenders.is_empty(), "{offenders:?}");
}

#[test]
fn every_capability_claim_names_its_evidence() {
    for profile in profiles() {
        assert!(
            !profile.evidence.is_empty(),
            "{}: a profile with no evidence is a guess",
            profile.name
        );
        for reference in &profile.evidence {
            assert!(
                reference.starts_with("results/"),
                "{}: {reference}",
                profile.name
            );
        }
    }
}

#[test]
fn dolby_vision_is_not_claimed_on_the_production_profile() {
    assert!(!rk3588_production().video.dolby_vision_pipeline);
}

#[test]
fn code_only_drops_comments_and_strings() {
    assert_eq!(
        code_only("a // stremio\nb \"stremio\" r#\"x\"# '\"' c"),
        "a \nb \"\" \"\"  c"
    );
}
