//! The appliance's own library: what it accepts, and what it refuses to show
//! (`media/tests/test_library.py`): all 14 of its tests, test for test.
//! The two route tests that read `/media/library` and `/media/status` were
//! deferred in WP-02 and carry the reference assertions since WP-03.

use mediabox_media_worker::api::MediaCore;
use mediabox_media_worker::config::MediaCoreConfig;
use mediabox_media_worker::library::{LIBRARY_ADDON_ID, Library};
use serde_json::{Value, json};
use std::path::PathBuf;

fn manifest(items: Vec<Value>) -> Value {
    json!({"items": items})
}

fn entry(overrides: Value) -> Value {
    let mut base = json!({
        "id": "ntld-1968",
        "type": "movie",
        "name": "Night of the Living Dead",
        "releaseInfo": "1968",
        "genres": ["Horror"],
        "sources": [{"name": "720p", "url": "https://example.org/film.mp4"}],
    });
    for (key, value) in overrides.as_object().cloned().unwrap_or_default() {
        base[key] = value;
    }
    base
}

/// A directory of its own per test, removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("mbmw-{}-library-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> PathBuf {
        self.0.join("library.json")
    }

    fn path_str(&self) -> String {
        self.path().to_string_lossy().into_owned()
    }

    /// `json.dumps(document)` written as the manifest. Python's separators
    /// are kept so sizes compare as they would there.
    fn write(&self, document: &Value) -> Library {
        std::fs::write(self.path(), mediabox_media_worker::py::json_dumps(document)).unwrap();
        Library::new(Some(&self.path_str()))
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ids(library: &Library) -> Vec<String> {
    library
        .items()
        .unwrap()
        .into_iter()
        .map(|item| item.id)
        .collect()
}

#[test]
fn test_an_unconfigured_library_is_empty_rather_than_an_error() {
    let library = Library::new(None);
    assert!(!library.configured());
    assert!(library.items().unwrap().is_empty());
    assert_eq!(library.as_row().unwrap()["items"], json!([]));
}

#[test]
fn test_a_missing_manifest_is_empty_rather_than_an_error() {
    let dir = Dir::new("missing");
    let library = Library::new(Some(&dir.path_str()));
    assert!(library.configured());
    assert!(library.items().unwrap().is_empty());
}

#[test]
fn test_an_entry_becomes_a_preview_and_a_stream() {
    let dir = Dir::new("entry");
    let library = dir.write(&manifest(vec![entry(json!({}))]));
    let items = library.items().unwrap();
    assert_eq!(items.len(), 1);
    let preview = items[0].as_preview();
    assert_eq!(preview["id"], "ntld-1968");
    assert_eq!(preview["name"], "Night of the Living Dead");
    assert_eq!(preview["addonId"], LIBRARY_ADDON_ID);
    let stream = items[0].sources[0].as_stream();
    assert_eq!(stream["playable"], true);
    assert_eq!(stream["url"], "https://example.org/film.mp4");
    assert_eq!(stream["identity"], "library:ntld-1968:0");
}

#[test]
fn test_an_entry_with_no_playable_source_is_dropped() {
    let dir = Dir::new("nosource");
    assert!(
        dir.write(&manifest(vec![entry(json!({"sources": []}))]))
            .items()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn test_a_source_scheme_the_appliance_cannot_play_is_refused() {
    let dir = Dir::new("scheme");
    let library = dir.write(&manifest(vec![entry(
        json!({"sources": [{"name": "x", "url": "magnet:?xt=urn:btih:abc"}]}),
    )]));
    assert!(library.items().unwrap().is_empty());
}

#[test]
fn test_an_entry_without_an_id_or_a_name_is_dropped() {
    let dir = Dir::new("noid");
    let library = dir.write(&manifest(vec![
        entry(json!({"id": ""})),
        entry(json!({"name": ""})),
        entry(json!({})),
    ]));
    assert_eq!(ids(&library), vec!["ntld-1968"]);
}

#[test]
fn test_a_duplicate_id_keeps_the_first_declaration() {
    let dir = Dir::new("duplicate");
    let library = dir.write(&manifest(vec![
        entry(json!({"name": "First"})),
        entry(json!({"name": "Second"})),
    ]));
    let names: Vec<String> = library
        .items()
        .unwrap()
        .into_iter()
        .map(|item| item.name)
        .collect();
    assert_eq!(names, vec!["First"]);
}

#[test]
fn test_a_manifest_that_is_not_json_is_empty_rather_than_fatal() {
    let dir = Dir::new("notjson");
    std::fs::write(dir.path(), "{not json").unwrap();
    assert!(
        Library::new(Some(&dir.path_str()))
            .items()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn test_a_changed_manifest_is_picked_up_without_a_restart() {
    let dir = Dir::new("changed");
    let library = dir.write(&manifest(vec![entry(json!({}))]));
    assert_eq!(library.items().unwrap().len(), 1);
    // The stamp is (mtime_ns, size) and the second document is longer, so
    // the change is visible even if the clock granularity hides the mtime.
    dir.write(&manifest(vec![
        entry(json!({})),
        entry(json!({"id": "other", "name": "Other"})),
    ]));
    assert_eq!(library.items().unwrap().len(), 2);
}

#[test]
fn test_the_row_shape_matches_a_catalogue_row() {
    let dir = Dir::new("row");
    let row = dir
        .write(&manifest(vec![entry(json!({}))]))
        .as_row()
        .unwrap();
    let mut keys: Vec<&String> = row.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(
        keys,
        vec!["addonId", "addonName", "catalogId", "items", "name", "type"]
    );
}

// ------------------------------------------------------------------ routes

fn core(dir: &Dir) -> MediaCore {
    dir.write(&manifest(vec![entry(json!({}))]));
    // The provider's API and streaming server: a local port nothing listens
    // on. The reference's core reached api.strem.io here; this one does not
    // leave the machine, and the provider's half of each answer is its
    // "unreachable" half.
    let closed = {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://127.0.0.1:{}", socket.local_addr().unwrap().port())
    };
    MediaCore::new(MediaCoreConfig {
        library_path: Some(dir.path_str()),
        streaming_server_url: closed.clone(),
        stremio_api_url: closed,
        ..MediaCoreConfig::default()
    })
    .unwrap()
}

#[test]
fn test_library_listing_is_served() {
    let dir = Dir::new("listing");
    let response = core(&dir).handle("GET", "/media/library", None);
    assert_eq!(response.status, 200);
    let payload = response.json();
    assert_eq!(payload["configured"], true);
    assert_eq!(payload["items"][0]["id"], "ntld-1968");
}

#[test]
fn test_one_library_item_carries_its_sources() {
    let dir = Dir::new("item");
    let response = core(&dir).handle("GET", "/media/library/ntld-1968", None);
    assert_eq!(response.status, 200);
    let payload = response.json();
    assert_eq!(payload["meta"]["name"], "Night of the Living Dead");
    assert_eq!(payload["playable"], 1);
    assert_eq!(payload["streams"][0]["kind"], "http");
}

#[test]
fn test_an_unknown_library_item_is_a_404() {
    let dir = Dir::new("unknown");
    assert_eq!(
        core(&dir).handle("GET", "/media/library/nope", None).status,
        404
    );
}

#[test]
fn test_status_reports_the_library() {
    let dir = Dir::new("status");
    let response = core(&dir).handle("GET", "/media/status", None);
    let payload = response.json();
    assert_eq!(payload["library"], json!({"configured": true, "items": 1}));
}
