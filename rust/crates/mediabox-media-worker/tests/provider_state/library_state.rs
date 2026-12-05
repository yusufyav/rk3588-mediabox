//! Watching a title changes the account's record the way stremio-core
//! changes it (`media/tests/test_library_state.py`): 19 of 19, test for test.

use mediabox_media_worker::error::MediaError;
use mediabox_media_worker::stremio::StremioConfig;
use mediabox_media_worker::stremio::adapter::{Account, HeadlessStremio};
use mediabox_media_worker::stremio::clock::{Moment, parse_iso};
use mediabox_media_worker::stremio::library_state as ls;
use mediabox_media_worker::stremio::models::{Meta, Video};
use mediabox_media_worker::stremio::watched::{WatchedBitField, ordered_video_ids};
use serde_json::{Map, Value, json};
use std::sync::{Arc, Mutex};

const MINUTE: i64 = 60_000;

fn now() -> Moment {
    parse_iso("2026-09-26T12:00:00+00:00").unwrap()
}

fn video(id: &str, season: i64, episode: i64, released: Option<&str>) -> Video {
    Video {
        id: id.into(),
        season: Some(season),
        episode: Some(episode),
        released: released.map(str::to_string),
        ..Video::default()
    }
}

fn series_meta() -> Meta {
    Meta {
        id: "tt1".into(),
        kind: "series".into(),
        name: "Show".into(),
        videos: vec![
            video("tt1:1:1", 1, 1, Some("2020-01-01T00:00:00.000Z")),
            video("tt1:1:2", 1, 2, Some("2020-01-08T00:00:00.000Z")),
            video("tt1:2:1", 2, 1, Some("2021-01-01T00:00:00.000Z")),
            video("tt1:2:2", 2, 2, Some("2099-01-01T00:00:00.000Z")),
            video("tt1:0:1", 0, 1, Some("2020-06-01T00:00:00.000Z")),
        ],
        ..Meta::default()
    }
}

fn watched_ids(record: &ls::Record, meta: &Meta) -> Vec<String> {
    WatchedBitField::parse(
        record["state"].get("watched").and_then(Value::as_str),
        ordered_video_ids(&meta.videos),
    )
    .watched_ids()
}

fn film() -> ls::Record {
    ls::new_record("tt9", "movie", "Film", None, now())
}

fn play(record: &mut ls::Record, meta: Option<&Meta>, video: &str, minutes: i64) {
    for minute in 1..=minutes {
        ls::progress(
            record,
            meta,
            video,
            minute * MINUTE,
            40 * MINUTE,
            false,
            now(),
        );
    }
}

fn truthy(value: &Value) -> bool {
    value.as_bool().unwrap_or(false)
}

// ------------------------------------------------------------ ProgressTest

#[test]
fn test_a_new_title_gets_a_temporary_removed_record() {
    let record = film();
    assert!(truthy(&record["removed"]) && truthy(&record["temp"]));
    assert_eq!(record["state"]["lastWatched"], "2026-09-26T12:00:00.000Z");
}

#[test]
fn test_the_position_is_where_playback_got_to() {
    let mut record = film();
    play(&mut record, None, "tt9", 10);
    assert_eq!(record["state"]["timeOffset"], 10 * MINUTE);
    assert_eq!(record["state"]["duration"], 40 * MINUTE);
    assert_eq!(record["state"]["timeWatched"], 10 * MINUTE);
    // Still temporary and removed: in "Devam Et", not in the library.
    assert!(truthy(&record["removed"]) && truthy(&record["temp"]));
}

#[test]
fn test_watched_is_time_spent_watching_not_where_the_position_is() {
    let mut record = film();
    // Skipping to the end is a seek; it moves the position, not the time.
    ls::progress(
        &mut record,
        None,
        "tt9",
        39 * MINUTE,
        40 * MINUTE,
        true,
        now(),
    );
    assert_eq!(record["state"]["flaggedWatched"], 0);
    let mut record2 = film();
    play(&mut record2, None, "tt9", 29);
    assert_eq!(
        record2["state"]["timesWatched"], 1,
        "29 of 40 minutes is past 70%"
    );
    assert_eq!(record2["state"]["flaggedWatched"], 1);
    assert!(!(truthy(&record2["removed"]) && !truthy(&record2["temp"])));
}

#[test]
fn test_an_episode_past_the_threshold_is_marked_in_the_bitfield() {
    let meta = series_meta();
    let mut record = ls::new_record("tt1", "series", "Show", None, now());
    play(&mut record, Some(&meta), "tt1:1:1", 30);
    assert_eq!(watched_ids(&record, &meta), ["tt1:1:1"]);
    assert_eq!(record["state"]["video_id"], "tt1:1:1");
}

#[test]
fn test_a_new_episode_restarts_the_per_episode_count() {
    let meta = series_meta();
    let mut record = ls::new_record("tt1", "series", "Show", None, now());
    play(&mut record, Some(&meta), "tt1:1:1", 30);
    ls::progress(
        &mut record,
        Some(&meta),
        "tt1:1:2",
        MINUTE,
        40 * MINUTE,
        false,
        now(),
    );
    let state = &record["state"];
    assert_eq!(
        (&state["video_id"], &state["flaggedWatched"]),
        (&json!("tt1:1:2"), &json!(0))
    );
    assert_eq!(
        state["timeWatched"], MINUTE,
        "counted from the new episode's start"
    );
}

#[test]
fn test_a_backwards_seek_moves_the_position_back() {
    let mut record = film();
    play(&mut record, None, "tt9", 20);
    ls::progress(
        &mut record,
        None,
        "tt9",
        5 * MINUTE,
        40 * MINUTE,
        true,
        now(),
    );
    assert_eq!(record["state"]["timeOffset"], 5 * MINUTE);
}

// ------------------------------------------------------------- ClosingTest

#[test]
fn test_closing_past_the_credits_moves_a_series_on() {
    let meta = series_meta();
    let mut record = ls::new_record("tt1", "series", "Show", None, now());
    ls::progress(
        &mut record,
        Some(&meta),
        "tt1:1:2",
        37 * MINUTE,
        40 * MINUTE,
        true,
        now(),
    );
    ls::closed(&mut record, Some(&meta), now());
    // The next episode, one millisecond in: still in "Devam Et".
    assert_eq!(record["state"]["video_id"], "tt1:2:1");
    assert_eq!(record["state"]["timeOffset"], 1);
}

#[test]
fn test_closing_before_the_credits_keeps_the_position() {
    let mut record = film();
    ls::progress(
        &mut record,
        None,
        "tt9",
        20 * MINUTE,
        40 * MINUTE,
        true,
        now(),
    );
    ls::closed(&mut record, None, now());
    assert_eq!(record["state"]["timeOffset"], 20 * MINUTE);
}

#[test]
fn test_a_finished_film_leaves_devam_et() {
    let mut record = film();
    ls::progress(
        &mut record,
        None,
        "tt9",
        39 * MINUTE,
        40 * MINUTE,
        true,
        now(),
    );
    ls::closed(&mut record, None, now());
    assert_eq!(record["state"]["timeOffset"], 0);
}

#[test]
fn test_an_unreleased_episode_is_not_moved_onto() {
    let meta = series_meta();
    let mut record = ls::new_record("tt1", "series", "Show", None, now());
    ls::progress(
        &mut record,
        Some(&meta),
        "tt1:2:1",
        39 * MINUTE,
        40 * MINUTE,
        true,
        now(),
    );
    ls::closed(&mut record, Some(&meta), now());
    assert_eq!(record["state"]["video_id"], "tt1:2:1");
    assert_eq!(record["state"]["timeOffset"], 0);
}

#[test]
fn test_the_specials_are_not_the_next_episode() {
    let meta = Meta {
        id: "tt1".into(),
        kind: "series".into(),
        name: "S".into(),
        videos: vec![video("a", 1, 1, None), video("sp", 0, 1, None)],
        ..Meta::default()
    };
    assert!(ls::next_video(Some(&meta), "a", now()).is_none());
}

// ------------------------------------------------------------- MarkingTest

#[test]
fn test_marking_a_film_watched_clears_its_position() {
    let mut record = film();
    record["state"]["timeOffset"] = json!(5 * MINUTE);
    ls::mark_title_watched(&mut record, true, now());
    assert_eq!(
        (
            &record["state"]["timesWatched"],
            &record["state"]["timeOffset"]
        ),
        (&json!(1), &json!(0))
    );
    ls::mark_title_watched(&mut record, false, now());
    assert_eq!(record["state"]["timesWatched"], 0);
}

#[test]
fn test_marking_the_devam_et_episode_moves_it_on() {
    let meta = series_meta();
    let mut record = ls::new_record("tt1", "series", "Show", None, now());
    record["state"]["video_id"] = json!("tt1:1:1");
    record["state"]["timeOffset"] = json!(5 * MINUTE);
    ls::mark_videos_watched(&mut record, &meta, &meta.videos[..1], true, now(), None);
    assert_eq!(watched_ids(&record, &meta), ["tt1:1:1"]);
    assert_eq!(
        (&record["state"]["video_id"], &record["state"]["timeOffset"]),
        (&json!("tt1:1:2"), &json!(1))
    );
}

#[test]
fn test_marking_a_season_skips_to_the_first_unwatched_released_episode() {
    let meta = series_meta();
    let mut record = ls::new_record("tt1", "series", "Show", None, now());
    record["state"]["video_id"] = json!("tt1:1:1");
    let season: Vec<Video> = meta
        .videos
        .iter()
        .filter(|v| v.season == Some(1))
        .cloned()
        .collect();
    ls::mark_videos_watched(&mut record, &meta, &season, true, now(), Some(1));
    let mut watched = watched_ids(&record, &meta);
    watched.sort();
    assert_eq!(watched, ["tt1:1:1", "tt1:1:2"]);
    assert_eq!(record["state"]["video_id"], "tt1:2:1");
}

#[test]
fn test_unmarking_leaves_the_pointer_alone() {
    let meta = series_meta();
    let mut record = ls::new_record("tt1", "series", "Show", None, now());
    ls::mark_videos_watched(&mut record, &meta, &meta.videos[..1], true, now(), None);
    record["state"]["video_id"] = json!("tt1:1:1");
    ls::mark_videos_watched(&mut record, &meta, &meta.videos[..1], false, now(), None);
    assert_eq!(watched_ids(&record, &meta), Vec::<String>::new());
    assert_eq!(record["state"]["video_id"], "tt1:1:1");
}

#[test]
fn test_library_and_rewind() {
    let mut record = film();
    ls::set_in_library(&mut record, true);
    assert_eq!(
        (&record["removed"], &record["temp"]),
        (&json!(false), &json!(false))
    );
    record["state"]["timeOffset"] = json!(5 * MINUTE);
    ls::rewind(&mut record);
    assert_eq!(record["state"]["timeOffset"], 0);
    ls::set_in_library(&mut record, false);
    assert_eq!(
        (&record["removed"], &record["temp"]),
        (&json!(true), &json!(false))
    );
}

// -------------------------------------------------------- AdapterWriteTest

/// The account's records in memory, and what was written back.
struct FakeAccount {
    records: Vec<Map<String, Value>>,
    written: Mutex<Vec<Value>>,
}

impl Account for FakeAccount {
    fn library_item(&self, item_id: &str) -> Result<Option<Map<String, Value>>, MediaError> {
        Ok(self.records.iter().find(|r| r["_id"] == item_id).cloned())
    }
    fn datastore_put(&self, changes: Vec<Value>) -> Result<(), MediaError> {
        self.written.lock().unwrap().extend(changes);
        Ok(())
    }
}

fn adapter(records: Vec<Value>) -> (HeadlessStremio, Arc<FakeAccount>) {
    let mut adapter = HeadlessStremio::new(&StremioConfig::default());
    let account = Arc::new(FakeAccount {
        records: records
            .into_iter()
            .map(|r| r.as_object().cloned().unwrap())
            .collect(),
        written: Mutex::default(),
    });
    adapter.api = account.clone();
    (adapter, account)
}

#[test]
fn test_a_position_is_written_back_with_the_accounts_other_fields_intact() {
    let (adapter, account) = adapter(vec![json!({
        "_id": "tt9", "type": "movie", "name": "Film", "removed": false, "temp": false,
        "someField": {"kept": true}, "state": {"timeOffset": 0, "duration": 0},
    })]);
    let state = adapter
        .record_progress(
            "movie",
            "tt9",
            None,
            MINUTE,
            40 * MINUTE,
            false,
            false,
            "",
            None,
        )
        .unwrap();
    let written = account.written.lock().unwrap().last().cloned().unwrap();
    assert_eq!(written["someField"], json!({"kept": true}));
    assert_eq!(written["state"]["timeOffset"], MINUTE);
    assert_eq!(written["state"]["video_id"], "tt9");
    assert_eq!(state["inLibrary"], true);
    assert_eq!(state["timeOffset"], MINUTE);
}

#[test]
fn test_a_title_the_account_has_never_seen_is_created_temporary() {
    let (adapter, account) = adapter(vec![]);
    adapter
        .record_progress(
            "movie",
            "tt9",
            None,
            MINUTE,
            40 * MINUTE,
            false,
            false,
            "Film",
            Some("https://p"),
        )
        .unwrap();
    let written = account.written.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        (&written["_id"], &written["name"], &written["poster"]),
        (&json!("tt9"), &json!("Film"), &json!("https://p"))
    );
    assert!(truthy(&written["removed"]) && truthy(&written["temp"]));
}

#[test]
fn test_rewinding_a_title_with_no_record_writes_nothing() {
    let (adapter, account) = adapter(vec![]);
    assert!(adapter.rewind("movie", "tt9").is_err());
    assert!(account.written.lock().unwrap().is_empty());
}
