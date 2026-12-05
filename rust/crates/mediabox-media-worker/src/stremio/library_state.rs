//! What watching does to the account's record of a title
//! (`media/stremio/library_state.py`).
//!
//! stremio-core's rules, transcribed, so a title watched here reads the same
//! on every other client: `Player` time updates and close, `MetaDetails`
//! marking, and `Ctx` library and rewind. A record is the account's own JSON
//! object, changed in place: fields this module does not know are written
//! back untouched. Times are milliseconds.

use super::clock::{self, Moment};
use super::models::{Meta, Video};
use super::watched::{WatchedBitField, ordered_video_ids};
use crate::py;
use serde_json::{Map, Value, json};

pub const WATCHED_THRESHOLD_COEF: f64 = 0.7;
pub const CREDITS_THRESHOLD_COEF: f64 = 0.9;

pub type Record = Map<String, Value>;

/// `max(0, int(value))`, 0 where `int()` raises.
fn int(value: Option<&Value>) -> i64 {
    value.and_then(py::int_of).unwrap_or(0).max(0)
}

fn truthy(value: Option<&Value>) -> bool {
    value.is_some_and(py::truthy)
}

/// stremio-core's `LibraryItem::from(meta preview)`: temporary, and removed.
pub fn new_record(
    item_id: &str,
    type_name: &str,
    name: &str,
    poster: Option<&str>,
    now: Moment,
) -> Record {
    let stamp = clock::iso(now);
    let Value::Object(record) = json!({
        "_id": item_id,
        "name": name,
        "type": type_name,
        "poster": poster,
        "posterShape": "poster",
        "removed": true,
        "temp": true,
        "_ctime": stamp,
        "_mtime": stamp,
        "state": {
            "lastWatched": stamp,
            "timeWatched": 0,
            "timeOffset": 0,
            "overallTimeWatched": 0,
            "timesWatched": 0,
            "flaggedWatched": 0,
            "duration": 0,
            "video_id": null,
            "watched": null,
            "noNotif": false,
        },
        "behaviorHints": {"defaultVideoId": null, "featuredVideoId": null, "hasScheduledVideos": false},
    }) else {
        unreachable!("a JSON object literal")
    };
    record
}

/// The record's `state`, made an object if it is not one.
pub fn state_of(record: &mut Record) -> &mut Map<String, Value> {
    if !record.get("state").is_some_and(Value::is_object) {
        record.insert("state".into(), Value::Object(Map::new()));
    }
    match record.get_mut("state") {
        Some(Value::Object(state)) => state,
        _ => unreachable!("state was just made an object"),
    }
}

pub fn touched(record: &mut Record, now: Moment) {
    record.insert("_mtime".into(), Value::String(clock::iso(now)));
}

fn released(video: &Video) -> Option<Moment> {
    video
        .released
        .as_deref()
        .filter(|r| !r.is_empty())
        .and_then(|r| clock::parse_iso(&r.replace('Z', "+00:00")))
}

/// `MetaItem::next_video`: the next in the list, released, and not a special
/// unless the current one is.
pub fn next_video<'a>(meta: Option<&'a Meta>, video_id: &str, now: Moment) -> Option<&'a Video> {
    let videos = &meta?.videos;
    let position = videos.iter().position(|video| video.id == video_id)?;
    let current = &videos[position];
    let following = videos.get(position + 1)?;
    let season = |video: &Video| video.season.unwrap_or(0);
    let out = season(following) != 0 || season(current) == season(following);
    let released = released(following);
    (out && released.is_none_or(|at| at <= now)).then_some(following)
}

fn bitfield(record: &mut Record, meta: Option<&Meta>) -> Option<WatchedBitField> {
    let meta = meta.filter(|meta| !meta.videos.is_empty())?;
    let state = state_of(record);
    Some(WatchedBitField::parse(
        state.get("watched").and_then(Value::as_str),
        ordered_video_ids(&meta.videos),
    ))
}

/// `LibraryItem::advance_to_video`.
fn advance_to(state: &mut Map<String, Value>, video_id: &str) {
    let overall = int(state.get("overallTimeWatched")) + int(state.get("timeWatched"));
    state.insert("video_id".into(), json!(video_id));
    state.insert("overallTimeWatched".into(), json!(overall));
    state.insert("timeWatched".into(), json!(0));
    state.insert("flaggedWatched".into(), json!(0));
    state.insert("timeOffset".into(), json!(1));
}

fn later_of(last_watched: Option<&Value>, released: Option<Moment>) -> Value {
    let kept = last_watched.cloned().unwrap_or(Value::Null);
    let Some(released) = released else {
        return kept;
    };
    if !truthy(last_watched) {
        return Value::String(clock::iso(released));
    }
    let text = match &kept {
        Value::String(text) => text.clone(),
        other => String::from_utf8_lossy(&py::json_dumps(other)).into_owned(),
    };
    match clock::parse_iso(&text.replace('Z', "+00:00")) {
        Some(current) if current < released => Value::String(clock::iso(released)),
        _ => kept,
    }
}

/// One time update from the player. `seek` is a jump the viewer made.
pub fn progress(
    record: &mut Record,
    meta: Option<&Meta>,
    video_id: &str,
    time_ms: i64,
    duration_ms: i64,
    seek: bool,
    now: Moment,
) {
    let state = state_of(record);
    state.insert("lastWatched".into(), Value::String(clock::iso(now)));
    if state.get("video_id").and_then(Value::as_str) != Some(video_id) {
        // `Load` of a different video: the per-episode count starts again.
        let overall = int(state.get("overallTimeWatched")) + int(state.get("timeWatched"));
        state.insert("video_id".into(), json!(video_id));
        state.insert("overallTimeWatched".into(), json!(overall));
        state.insert("timeWatched".into(), json!(0));
        state.insert("flaggedWatched".into(), json!(0));
        state.insert("timeOffset".into(), json!(0));
    }
    if seek {
        state.insert("timeOffset".into(), json!(time_ms));
        state.insert("duration".into(), json!(duration_ms));
    } else {
        let offset = int(state.get("timeOffset"));
        let elapsed = (time_ms - offset).max(0);
        let watched = int(state.get("timeWatched")) + elapsed;
        let overall = int(state.get("overallTimeWatched")) + elapsed;
        state.insert("timeWatched".into(), json!(watched));
        state.insert("overallTimeWatched".into(), json!(overall));
        if time_ms > offset {
            state.insert("timeOffset".into(), json!(time_ms));
            state.insert("duration".into(), json!(duration_ms));
        }
    }

    let duration = int(state.get("duration"));
    if int(state.get("flaggedWatched")) == 0
        && duration > 0
        && int(state.get("timeWatched")) as f64 > duration as f64 * WATCHED_THRESHOLD_COEF
    {
        let times = int(state.get("timesWatched")) + 1;
        state.insert("flaggedWatched".into(), json!(1));
        state.insert("timesWatched".into(), json!(times));
        if let Some(mut watched) = bitfield(record, meta) {
            watched.set_video(video_id, true);
            state_of(record).insert("watched".into(), Value::String(watched.serialize()));
        }
    }

    let times_watched = int(state_of(record).get("timesWatched"));
    if truthy(record.get("temp")) && times_watched == 0 {
        record.insert("removed".into(), Value::Bool(true));
    }
    if truthy(record.get("removed")) {
        record.insert("temp".into(), Value::Bool(true));
    }
}

/// Playback closed: past the credits the position is cleared and a series
/// moves on to its next episode.
pub fn closed(record: &mut Record, meta: Option<&Meta>, now: Moment) {
    let state = state_of(record);
    let duration = int(state.get("duration"));
    if duration <= 0
        || int(state.get("timeOffset")) as f64 <= duration as f64 * CREDITS_THRESHOLD_COEF
    {
        return;
    }
    state.insert("timeOffset".into(), json!(0));
    let current = state
        .get("video_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(following) = current.and_then(|current| next_video(meta, &current, now)) {
        advance_to(state, &following.id);
    }
}

/// `LibraryItem::mark_as_watched`: a film, or a title as a whole.
pub fn mark_title_watched(record: &mut Record, watched: bool, now: Moment) {
    let state = state_of(record);
    if watched {
        let times = int(state.get("timesWatched")) + 1;
        state.insert("timesWatched".into(), json!(times));
        state.insert("lastWatched".into(), Value::String(clock::iso(now)));
        state.insert("timeOffset".into(), json!(0));
    } else {
        state.insert("timesWatched".into(), json!(0));
    }
}

/// One episode, or a season: `MarkVideoAsWatched` and `MarkSeasonAsWatched`.
pub fn mark_videos_watched(
    record: &mut Record,
    meta: &Meta,
    videos: &[Video],
    watched: bool,
    now: Moment,
    season: Option<i64>,
) {
    let Some(mut field) = bitfield(record, Some(meta)) else {
        return;
    };
    let (Some(first), Some(last)) = (videos.first(), videos.last()) else {
        return;
    };
    for video in videos {
        field.set_video(&video.id, watched);
    }
    let state = state_of(record);
    state.insert("watched".into(), Value::String(field.serialize()));
    if !watched {
        return;
    }
    let later = later_of(state.get("lastWatched"), released(last));
    state.insert("lastWatched".into(), later);

    let current = state
        .get("video_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let Some(season) = season else {
        // A single episode: if it is the one "Devam Et" points at, move on.
        if current.as_deref() == Some(first.id.as_str()) {
            match next_video(Some(meta), &first.id, now) {
                Some(following) => advance_to(state, &following.id),
                None => {
                    state.insert("timeOffset".into(), json!(0));
                }
            }
        }
        return;
    };

    // `reconcile_series_resume_after_watched_change`.
    let Some(mut current) = current.filter(|current| field.get_video(current)) else {
        return;
    };
    if !meta
        .videos
        .iter()
        .any(|v| v.id == current && v.season == Some(season))
    {
        return;
    }
    loop {
        let Some(following) = next_video(Some(meta), &current, now) else {
            state.insert("timeOffset".into(), json!(0));
            return;
        };
        if field.get_video(&following.id) {
            current = following.id.clone();
            continue;
        }
        advance_to(state, &following.id);
        return;
    }
}

/// `AddToLibrary` / `RemoveFromLibrary`.
pub fn set_in_library(record: &mut Record, in_library: bool) {
    record.insert("removed".into(), Value::Bool(!in_library));
    record.insert("temp".into(), Value::Bool(false));
}

/// `RewindLibraryItem`: out of "Devam Et", nothing else forgotten.
pub fn rewind(record: &mut Record) {
    state_of(record).insert("timeOffset".into(), json!(0));
}
