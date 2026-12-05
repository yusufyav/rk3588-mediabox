//! CPython's `urllib.parse._checknetloc`: a non-ASCII netloc whose NFKC form
//! gains `/`, `?`, `#`, `@` or `:` is a `ValueError`, raised by `urlsplit`
//! before anything reads a host out of it.
//!
//! Expected values are CPython's message and the Unicode compatibility
//! mappings (NormalizationTest.txt, NFKC column), not this crate's output:
//! U+FF0F→`/`, U+FF1F→`?`, U+FF03→`#`, U+FF20→`@`, U+FF1A→`:`,
//! U+2100→`a/c`, U+FE56→`?`, U+FE5F→`#`, U+FE6B→`@`, U+FE55→`:`;
//! U+FF45→`e`, U+FF18→`8` and `ü` gain no separator.

use mediabox_media_worker::api::MediaCore;
use mediabox_media_worker::config::MediaCoreConfig;
use mediabox_media_worker::library::Library;
use mediabox_media_worker::py::urlsplit;
use mediabox_media_worker::security::{SourcePolicy, validate_source_url};

/// The review's three, then one per separator class and source of it.
const REFUSED: &[(&str, &str)] = &[
    ("http://user\u{FF20}127.0.0.1/x", "user\u{FF20}127.0.0.1"),
    (
        "http://example.com\u{FF0F}@127.0.0.1/x",
        "example.com\u{FF0F}@127.0.0.1",
    ),
    ("http://example.com\u{FF1A}80/x", "example.com\u{FF1A}80"),
    ("http://example.com\u{FF1F}x/", "example.com\u{FF1F}x"),
    ("http://example.com\u{FF03}x/", "example.com\u{FF03}x"),
    ("http://\u{2100}.example/", "\u{2100}.example"),
    ("http://example.com\u{FE56}x/", "example.com\u{FE56}x"),
    ("http://example.com\u{FE5F}x/", "example.com\u{FE5F}x"),
    ("http://user\u{FE6B}example.com/", "user\u{FE6B}example.com"),
    ("http://example.com\u{FE55}80/", "example.com\u{FE55}80"),
    // A separator already present in ASCII does not excuse a new one.
    (
        "http://user:pw@b\u{FC}cher\u{FF0F}x/",
        "user:pw@b\u{FC}cher\u{FF0F}x",
    ),
    ("https://example.com\u{FF0F}/x", "example.com\u{FF0F}"),
];

/// Non-ASCII netlocs CPython keeps: no new separator appears, and the ASCII
/// ones already there are taken out before normalising.
const KEPT: &[(&str, &str)] = &[
    ("http://b\u{FC}cher.example/film.mp4", "b\u{FC}cher.example"),
    ("http://\u{FF45}xample.com/x", "\u{FF45}xample.com"),
    (
        "http://\u{FC}ser:pw@b\u{FC}cher.example:8080/x",
        "\u{FC}ser:pw@b\u{FC}cher.example:8080",
    ),
    (
        "http://b\u{FC}cher.example:\u{FF18}0/x",
        "b\u{FC}cher.example:\u{FF18}0",
    ),
    (
        "http://user:pass@example.com:8080/x",
        "user:pass@example.com:8080",
    ),
    ("http://[::1]:8080/x", "[::1]:8080"),
    ("http://[fe80::1%25eth0]/x", "[fe80::1%25eth0]"),
];

fn message(netloc: &str) -> String {
    format!("netloc '{netloc}' contains invalid characters under NFKC normalization")
}

#[test]
fn urlsplit_refuses_a_netloc_that_gains_a_separator() {
    for (url, netloc) in REFUSED {
        let error = urlsplit(url).expect_err(url);
        assert_eq!(error.to_string(), message(netloc), "{url}");
    }
}

#[test]
fn urlsplit_keeps_unicode_hosts_userinfo_ports_and_ipv6() {
    for (url, netloc) in KEPT {
        let split = urlsplit(url).unwrap_or_else(|error| panic!("{url}: {error}"));
        assert_eq!(split.netloc, *netloc, "{url}");
    }
    // Nothing is rewritten: the netloc is the one written.
    assert_eq!(
        urlsplit("http://\u{FF45}xample.com/x")
            .unwrap()
            .hostname()
            .as_deref(),
        Some("\u{FF45}xample.com")
    );
}

fn offline() -> SourcePolicy {
    SourcePolicy {
        resolve_names: false,
        ..SourcePolicy::default()
    }
}

/// `validate_source_url` calls `urlsplit` uncaught, so the `ValueError` is a
/// 500 there, before any host is read or resolved: none of these reaches
/// the loopback refusal its host after `@` would otherwise get.
#[test]
fn validate_source_url_fails_before_reading_a_host() {
    for (url, _) in REFUSED {
        let error = validate_source_url(url, &offline()).expect_err(url);
        assert_eq!(
            (error.status, error.code.as_str()),
            (500, "INTERNAL_ERROR"),
            "{url}"
        );
        let error = validate_source_url(url, &SourcePolicy::default()).expect_err(url);
        assert_eq!(
            (error.status, error.code.as_str()),
            (500, "INTERNAL_ERROR"),
            "{url}"
        );
    }
    for url in [
        "http://b\u{FC}cher.example/film.mp4",
        "http://\u{FF45}xample.com/x",
        "http://user:pass@example.com:8080/x",
    ] {
        assert_eq!(validate_source_url(url, &offline()).unwrap(), url);
    }
}

struct Manifest(std::path::PathBuf);

impl Manifest {
    fn with_source(name: &str, url: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("mbmw-{}-nfkc-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let document = serde_json::json!({"items": [{
            "id": "film", "name": "Film", "sources": [{"name": "x", "url": url}],
        }]});
        std::fs::write(
            dir.join("library.json"),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();
        Self(dir)
    }

    fn path(&self) -> String {
        self.0.join("library.json").to_string_lossy().into_owned()
    }
}

impl Drop for Manifest {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `library._parse_source` calls `urlsplit` outside the manifest's
/// try/except: the load fails, and the request asking for it is a 500.
#[test]
fn a_manifest_source_that_gains_a_separator_fails_the_load() {
    for (index, (url, netloc)) in REFUSED.iter().enumerate() {
        let manifest = Manifest::with_source(&format!("refused-{index}"), url);
        let fault = Library::new(Some(&manifest.path())).items().expect_err(url);
        assert_eq!(fault.to_string(), message(netloc), "{url}");
        let core = MediaCore::new(MediaCoreConfig {
            library_path: Some(manifest.path()),
            ..MediaCoreConfig::default()
        })
        .unwrap();
        let response = core.handle("GET", "/media/library/film", None);
        assert_eq!(response.status, 500, "{url}");
        assert_eq!(response.json()["error"]["code"], "INTERNAL_ERROR", "{url}");
    }
    for (index, (url, _)) in KEPT.iter().enumerate() {
        let manifest = Manifest::with_source(&format!("kept-{index}"), url);
        let items = Library::new(Some(&manifest.path()))
            .items()
            .unwrap_or_else(|fault| panic!("{url}: {fault}"));
        assert_eq!(items[0].sources[0].url, *url);
    }
}
