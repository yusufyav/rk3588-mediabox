//! The account's "Devam Et", the list every official Stremio client shows
//! (`media/tests/test_continue_watching.py`): 8 of 8, test for test.

use mediabox_media_worker::error::MediaError;
use mediabox_media_worker::stremio::StremioConfig;
use mediabox_media_worker::stremio::adapter::{Account, HeadlessStremio};
use serde_json::{Map, Value, json};
use std::sync::Arc;

fn record(item_id: &str, mtime: &str, offset: i64, duration: i64, overrides: Value) -> Value {
    let mut base = json!({
        "_id": item_id,
        "name": item_id,
        "type": "movie",
        "removed": false,
        "temp": false,
        "_mtime": mtime,
        "state": {"timeOffset": offset, "duration": duration, "lastWatched": mtime},
    });
    for (key, value) in overrides.as_object().cloned().unwrap_or_default() {
        base[key] = value;
    }
    base
}

struct FakeApi(Vec<Map<String, Value>>);

impl Account for FakeApi {
    fn library(&self) -> Result<Vec<Map<String, Value>>, MediaError> {
        Ok(self.0.clone())
    }
}

fn listing(records: Vec<Value>) -> (Vec<String>, Vec<String>) {
    let mut stremio = HeadlessStremio::new(&StremioConfig::default());
    stremio.api = Arc::new(FakeApi(
        records
            .into_iter()
            .map(|r| r.as_object().cloned().unwrap())
            .collect(),
    ));
    let (library, watching) = stremio.library_listing().unwrap();
    let ids = |items: Vec<Value>| {
        items
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_string())
            .collect()
    };
    (ids(library), ids(watching))
}

const NONE: [&str; 0] = [];

#[test]
fn test_a_film_played_without_being_added_is_still_being_watched() {
    let (library, watching) = listing(vec![record(
        "tt1",
        "2026-09-20T13:20:00Z",
        5,
        10,
        json!({"removed": true, "temp": true}),
    )]);
    assert_eq!(library, NONE);
    assert_eq!(watching, ["tt1"]);
}

#[test]
fn test_a_title_removed_from_the_library_is_gone_from_both() {
    let (library, watching) = listing(vec![record(
        "tt1",
        "2026-09-20T13:20:00Z",
        5,
        10,
        json!({"removed": true}),
    )]);
    assert_eq!((library, watching), (vec![], vec![]));
}

#[test]
fn test_a_position_is_enough_and_the_duration_is_not_asked_for() {
    let (_, watching) = listing(vec![record(
        "tt1",
        "2026-09-23T17:46:00Z",
        1000,
        0,
        json!({}),
    )]);
    assert_eq!(watching, ["tt1"]);
}

#[test]
fn test_nearly_finished_is_still_unfinished() {
    let (_, watching) = listing(vec![record(
        "tt1",
        "2026-09-20T13:20:00Z",
        98,
        100,
        json!({}),
    )]);
    assert_eq!(watching, ["tt1"]);
}

#[test]
fn test_nothing_watched_is_not_continued() {
    let (library, watching) = listing(vec![record("tt1", "2026-09-20T13:20:00Z", 0, 0, json!({}))]);
    assert_eq!((library, watching), (vec!["tt1".to_string()], vec![]));
}

#[test]
fn test_live_channels_and_other_are_not_continued() {
    let (_, watching) = listing(vec![
        record("tv1", "2026-09-20T13:20:00Z", 5, 0, json!({"type": "tv"})),
        record(
            "ch1",
            "2026-09-20T13:20:00Z",
            5,
            0,
            json!({"behaviorHints": {"isLive": true}}),
        ),
        record("o1", "2026-09-20T13:20:00Z", 5, 0, json!({"type": "other"})),
    ]);
    assert_eq!(watching, NONE);
}

#[test]
fn test_newest_modification_first() {
    let (_, watching) = listing(vec![
        record("old", "2026-08-28T19:09:00Z", 5, 0, json!({})),
        record(
            "new",
            "2026-09-23T20:37:00Z",
            5,
            0,
            json!({"state": {"timeOffset": 5, "duration": 0, "lastWatched": "2026-01-01T00:00:00Z"}}),
        ),
    ]);
    assert_eq!(watching, ["new", "old"]);
}

#[test]
fn test_cut_to_the_official_preview_size() {
    let records = (0..130)
        .map(|n| {
            record(
                &format!("tt{n:03}"),
                &format!("2026-09-01T00:{:02}:{:02}Z", n / 60, n % 60),
                5,
                0,
                json!({}),
            )
        })
        .collect();
    let (_, watching) = listing(records);
    assert_eq!(watching.len(), 100);
    assert_eq!(watching[0], "tt129");
}
