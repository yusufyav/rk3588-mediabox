//! The account's record of watched episodes, read and written as
//! stremio-core does (`media/tests/test_watched.py`): 10 of 10, test for
//! test. The vectors are the stremio-watched-bitfield crate's own.

use mediabox_media_worker::stremio::adapter::watch_state_of;
use mediabox_media_worker::stremio::models::{Meta, Video};
use mediabox_media_worker::stremio::watched::{WatchedBitField, ordered_video_ids};
use serde_json::{Map, Value, json};

fn nine() -> Vec<String> {
    (1..10).map(|n| format!("tt2934286:1:{n}")).collect()
}

const EXAMPLE: &str = "tt2934286:1:5:5:eJyTZwAAAEAAIA==";

#[test]
fn test_the_crates_own_example_reads_and_writes_back_unchanged() {
    let mut field = WatchedBitField::parse(Some(EXAMPLE), nine());
    assert!(field.get_video("tt2934286:1:5"));
    assert!(!field.get_video("tt2934286:1:6"));
    assert_eq!(field.watched_ids(), nine()[..5].to_vec());
    assert_eq!(field.serialize(), EXAMPLE);
    field.set_video("tt2934286:1:6", true);
    assert!(field.get_video("tt2934286:1:6"));
}

#[test]
fn test_an_empty_field_is_the_crates_empty_field() {
    assert_eq!(
        WatchedBitField::empty(Vec::new()).serialize(),
        "undefined:1:eJwDAAAAAAE="
    );
}

#[test]
fn test_half_set_survives_a_round_trip() {
    let ids: Vec<String> = (1..500).map(|n| format!("tt1:1:{n}")).collect();
    let mut field = WatchedBitField::empty(ids.clone());
    for index in 0..ids.len() {
        field.set(index, index % 2 == 0);
    }
    let again = WatchedBitField::parse(Some(&field.serialize()), ids.clone());
    let read: Vec<bool> = (0..ids.len()).map(|i| again.get(i)).collect();
    let wanted: Vec<bool> = (0..ids.len()).map(|i| i % 2 == 0).collect();
    assert_eq!(read, wanted);
}

#[test]
fn test_an_episode_added_in_front_shifts_the_bits_with_it() {
    let field = WatchedBitField::parse(Some(EXAMPLE), nine());
    // A special appears before the first episode: every index moves by one.
    let mut grown = vec!["tt2934286:0:1".to_string()];
    grown.extend(nine());
    let realigned = WatchedBitField::parse(Some(&field.serialize()), grown);
    assert_eq!(realigned.watched_ids(), nine()[..5].to_vec());
}

#[test]
fn test_an_unreadable_field_is_nothing_watched() {
    for broken in [
        None,
        Some(""),
        Some("tt1"),
        Some("tt1:x:abc"),
        Some("tt2934286:1:5:5:not-base64!"),
    ] {
        assert_eq!(
            WatchedBitField::parse(broken, nine()).watched_ids(),
            Vec::<String>::new(),
            "{broken:?}"
        );
    }
}

#[test]
fn test_the_anchor_missing_from_the_list_is_nothing_watched() {
    assert_eq!(
        WatchedBitField::parse(Some("tt9:1:1:5:eJyTZwAAAEAAIA=="), nine()).watched_ids(),
        Vec::<String>::new()
    );
}

fn video(id: &str, season: Option<i64>, episode: Option<i64>) -> Video {
    Video {
        id: id.into(),
        season,
        episode,
        ..Video::default()
    }
}

#[test]
fn test_bits_follow_season_then_episode_then_release() {
    let videos = vec![
        video("s2e1", Some(2), Some(1)),
        video("s0e1", Some(0), Some(1)),
        video("s1e2", Some(1), Some(2)),
        video("s1e1", Some(1), Some(1)),
        video("loose", None, None),
    ];
    assert_eq!(
        ordered_video_ids(&videos),
        ["loose", "s0e1", "s1e1", "s1e2", "s2e1"]
    );
}

fn object(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap()
}

#[test]
fn test_a_series_record_names_its_watched_episodes_and_where_it_stopped() {
    let meta = Meta {
        id: "tt2934286".into(),
        kind: "series".into(),
        name: "S".into(),
        videos: nine()
            .iter()
            .enumerate()
            .map(|(n, id)| video(id, Some(1), Some(n as i64 + 1)))
            .collect(),
        ..Meta::default()
    };
    let record = object(json!({
        "_id": "tt2934286",
        "removed": false,
        "temp": false,
        "state": {
            "video_id": "tt2934286:1:6",
            "timeOffset": 600000,
            "duration": 2400000,
            "watched": EXAMPLE,
        },
    }));
    let state = watch_state_of(Some(&record), Some(&meta));
    assert_eq!(state["inLibrary"], true);
    assert_eq!(state["videoId"], "tt2934286:1:6");
    assert_eq!(state["timeOffset"], 600000);
    assert_eq!(state["watched"], json!(nine()[..5]));
}

#[test]
fn test_no_record_is_nothing_watched_and_not_in_the_library() {
    let state = watch_state_of(None, None);
    assert_eq!(state["known"], false);
    assert_eq!(state["inLibrary"], false);
    assert_eq!(state["watched"], json!([]));
}

#[test]
fn test_a_temporary_record_is_not_in_the_library() {
    let record = object(json!({"_id": "tt1", "removed": true, "temp": true, "state": {}}));
    let state = watch_state_of(Some(&record), None);
    assert_eq!(state["known"], true);
    assert_eq!(state["inLibrary"], false);
}
