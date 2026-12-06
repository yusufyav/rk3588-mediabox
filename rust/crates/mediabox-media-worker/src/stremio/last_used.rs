//! The stream last played of each title and episode (stremio-core's
//! `StreamsBucket`, `ctx/update_streams.rs`): kept on this device beside the
//! session file, one account's at a time, reset when the account signs in or
//! out (`reset_streams`). A title's source column marks the stream it names
//! as "Son kullanılan" (`MetaDetails::last_used_stream`) and shows the
//! account's progress on the streams played for its video
//! (stremio-core-web's `serialize_meta_details`).
//!
//! A stream is kept by digests, never by its address: a debrid link carries
//! the account's key.

use std::cmp::Ordering;
use std::path::Path;
use std::sync::Mutex;

use serde_json::{Map, Value, json};

use super::models::{Stream, StreamKind, Video};
use crate::digest::{digest, valid_key};

/// The streams kept, at most: the oldest goes first.
const KEPT: usize = 1000;

/// How many episodes back a series' last stream is looked for
/// (`StreamsBucket::last_stream_item`: `max_index.saturating_sub(30)`).
const EPISODES_BACK: usize = 30;

/// What a stream of the column is, as the bucket compares it: every part a
/// digest (`digest::digest`, 32 hexadecimal characters), whatever the addon
/// wrote -- nothing of an address, a key or a label is kept or carried.
#[derive(Debug, Clone, PartialEq)]
pub struct Key {
    /// The installation of the addon that sent it (`stream_transport_url`).
    pub addon: String,
    /// Its source (`Stream::is_source_match`: `StreamSource` equality,
    /// by the kind's own fields).
    pub source: String,
    /// The whole stream (`resume_streams`: `Stream` equality).
    pub stream: String,
    /// `behaviorHints.bingeGroup` (`Stream::is_binge_match`).
    pub binge: Option<String>,
}

/// A stream's source as stremio-core's `StreamSource` compares it: a URL by
/// its URL, a torrent by its hash, file and trackers, a YouTube video by its
/// id, an external link by its link. A torrent's `fileMustInclude` is not
/// part of it here: the streaming server is asked for the file by its index
/// (`server::torrent_url`), so two that differ only there play the same file.
fn source_of(stream: &Stream) -> String {
    let text = |value: &Option<String>| value.clone().unwrap_or_default();
    match stream.kind {
        StreamKind::Torrent => digest(&[
            "torrent",
            &text(&stream.info_hash),
            &stream.file_idx.map(|i| i.to_string()).unwrap_or_default(),
            &stream.announce.join("\n"),
        ]),
        StreamKind::Url => digest(&["url", &text(&stream.url)]),
        StreamKind::Youtube => digest(&["yt", &text(&stream.yt_id)]),
        _ => digest(&["other", &stream.identity()]),
    }
}

impl Key {
    pub fn of(stream: &Stream) -> Option<Key> {
        let addon = stream
            .addon_key
            .as_deref()
            .filter(|key| !key.is_empty())
            .or(stream.addon_id.as_deref())
            .filter(|id| !id.is_empty())?;
        let source = source_of(stream);
        let whole = json!({
            "kind": stream.kind.value(), "url": stream.url, "infoHash": stream.info_hash,
            "fileIdx": stream.file_idx, "announce": stream.announce, "ytId": stream.yt_id,
            "externalUrl": stream.external_url, "name": stream.name, "title": stream.title,
            "description": stream.description, "behaviorHints": stream.behavior_hints,
            "subtitles": stream.subtitles.iter().map(|subtitle| subtitle.as_wire()).collect::<Vec<_>>(),
        });
        Some(Key {
            addon: digest(&["addon", addon]),
            source,
            stream: digest(&[&whole.to_string()]),
            binge: stream
                .behavior_hints
                .get("bingeGroup")
                .and_then(Value::as_str)
                .filter(|group| !group.is_empty())
                .map(|group| digest(&["binge", group])),
        })
    }

    /// The column's `playedKey`: what is handed back when it is played.
    pub fn as_json(&self) -> Value {
        json!({"addon": self.addon, "source": self.source, "stream": self.stream, "bingeGroup": self.binge})
    }

    /// A key handed back: every part a digest, or it is no key.
    pub fn from_json(value: &Value) -> Option<Key> {
        let part = |key: &str| value.get(key).and_then(Value::as_str).filter(|v| valid_key(v)).map(str::to_string);
        let binge = match value.get("bingeGroup") {
            None | Some(Value::Null) => None,
            Some(_) => Some(part("bingeGroup")?),
        };
        Some(Key { addon: part("addon")?, source: part("source")?, stream: part("stream")?, binge })
    }
}

/// One stream played for one title's video (`StreamsItem`).
#[derive(Debug, Clone, PartialEq)]
pub struct Used {
    pub meta_id: String,
    pub video_id: String,
    pub key: Key,
    /// The control plane's run it was accepted in (counted up from one run
    /// to the next) and that run's number for it: its place in the order
    /// plays were accepted.
    pub run: u64,
    pub film: u64,
    pub mtime: f64,
}

impl Used {
    fn as_json(&self) -> Value {
        let mut value = self.key.as_json();
        value["metaId"] = json!(self.meta_id);
        value["videoId"] = json!(self.video_id);
        value["run"] = json!(self.run);
        value["film"] = json!(self.film);
        value["mtime"] = json!(self.mtime);
        value
    }

    fn from_json(value: &Value) -> Option<Used> {
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
        Some(Used {
            meta_id: text("metaId")?,
            video_id: text("videoId")?,
            key: Key::from_json(value)?,
            run: value.get("run").and_then(Value::as_u64).unwrap_or(0),
            film: value.get("film").and_then(Value::as_u64).unwrap_or(0),
            mtime: value.get("mtime").and_then(Value::as_f64).unwrap_or(0.0),
        })
    }
}

/// Whose streams these are, the sign-in they belong to, and the streams.
#[derive(Debug, Default)]
struct Book {
    uid: Option<String>,
    /// Drawn anew at every sign-in and sign-out, kept across restarts: a
    /// play begun under one is not kept under the next, even of the same
    /// account (`HeadlessStremio::account_token`).
    epoch: String,
    items: Vec<Used>,
}

#[derive(Debug)]
pub struct LastUsed {
    path: Option<String>,
    book: Mutex<Book>,
}

/// A sign-in's mark: not the same twice.
fn new_epoch() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    static DRAWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let drawn = DRAWN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    digest(&["epoch", &std::process::id().to_string(), &nanos.to_string(), &drawn.to_string()])
}

impl LastUsed {
    pub fn new(path: Option<String>) -> LastUsed {
        let mut book = path.as_deref().map(Self::load).unwrap_or_default();
        if book.epoch.is_empty() {
            book.epoch = new_epoch();
        }
        LastUsed { path, book: Mutex::new(book) }
    }

    fn load(path: &str) -> Book {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Book::default();
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            return Book::default();
        };
        let items: Vec<Used> = value
            .get("items")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Used::from_json).collect())
            .unwrap_or_default();
        Book {
            uid: value.get("uid").and_then(Value::as_str).map(str::to_string),
            epoch: value.get("epoch").and_then(Value::as_str).unwrap_or_default().to_string(),
            items,
        }
    }

    fn book(&self) -> std::sync::MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn save(&self, book: &Book) {
        let Some(path) = self.path.as_deref() else { return };
        let text = json!({
            "uid": book.uid,
            "epoch": book.epoch,
            "items": book.items.iter().map(Used::as_json).collect::<Vec<_>>(),
        })
        .to_string();
        let partial = format!("{path}.tmp");
        let _ = std::fs::write(&partial, text).and_then(|()| std::fs::rename(&partial, Path::new(path)));
    }

    /// The account signed in or out (`reset_streams`): nothing of the one
    /// before is kept, in memory or on disk, and plays begun before it are
    /// not kept after it (a new `epoch`).
    pub fn reset(&self, uid: Option<&str>) {
        let mut book = self.book();
        *book = Book { uid: uid.map(str::to_string), epoch: new_epoch(), items: Vec::new() };
        self.save(&book);
    }

    /// The account signed in when the worker starts: a book of another is
    /// emptied (`reset`); a book of nobody, with nothing in it -- the first
    /// run, or the first after a sign-out -- is this one's, its epoch kept.
    pub fn adopt(&self, uid: Option<&str>) {
        {
            let mut book = self.book();
            if book.uid.as_deref() == uid {
                return;
            }
            if book.uid.is_none() && book.items.is_empty() {
                book.uid = uid.map(str::to_string);
                self.save(&book);
                return;
            }
        }
        self.reset(uid);
    }

    /// The sign-in plays are begun under now.
    pub fn epoch(&self) -> String {
        self.book().epoch.clone()
    }

    /// A stream played (`Internal::StreamLoaded`): it is the one of its
    /// title's video now, unless one accepted after it already is
    /// (`run`, `film`).
    /// Another account's streams go.
    pub fn record(&self, uid: Option<&str>, used: Used) {
        let mut book = self.book();
        if book.uid.as_deref() != uid {
            if book.uid.is_none() && book.items.is_empty() {
                // Nobody's yet: this account's, the same sign-in.
                book.uid = uid.map(str::to_string);
            } else {
                *book = Book { uid: uid.map(str::to_string), epoch: new_epoch(), items: Vec::new() };
            }
        }
        let place = |held: &Used| (held.run, held.film);
        // A play accepted after this one is already its video's.
        if book
            .items
            .iter()
            .any(|held| held.meta_id == used.meta_id && held.video_id == used.video_id && place(held) > place(&used))
        {
            return;
        }
        book.items.retain(|held| !(held.meta_id == used.meta_id && held.video_id == used.video_id));
        book.items.push(used);
        if book.items.len() > KEPT {
            book.items.sort_by(|a, b| a.mtime.total_cmp(&b.mtime));
            let over = book.items.len() - KEPT;
            book.items.drain(..over);
        }
        self.save(&book);
    }

    /// The account's streams of a title, as they are at one moment: what
    /// one answer of the column is worked out from, whatever is played
    /// meanwhile.
    pub fn of_title(&self, uid: Option<&str>, meta_id: &str) -> Vec<Used> {
        let book = self.book();
        if book.uid.as_deref() != uid {
            return Vec::new();
        }
        book.items.iter().filter(|held| held.meta_id == meta_id).cloned().collect()
    }
}

/// The video's own stream in a title's streams (`of_title`).
pub fn own(title: &[Used], video_id: &str) -> Option<Used> {
    title.iter().find(|held| held.video_id == video_id).cloned()
}

/// The stream last played of this video (`StreamsBucket::last_stream_item`):
/// for a video of the record's `videos` (in `sort_videos` order), the latest
/// of the thirty before it and itself that has one; otherwise its own.
pub fn last_for(title: &[Used], video_id: &str, videos: &[String]) -> Option<Used> {
    match videos.iter().position(|video| video == video_id) {
        None => own(title, video_id),
        Some(at) => videos[at.saturating_sub(EPISODES_BACK)..=at].iter().rev().find_map(|video| own(title, video)),
    }
}

/// The videos each stream of the column was last played for, by the whole
/// stream (`resume_streams`).
pub fn used_for(title: &[Used], keys: &[Option<Key>]) -> Vec<Vec<String>> {
    keys.iter()
        .map(|key| match key {
            Some(key) => title.iter().filter(|held| held.key.stream == key.stream).map(|held| held.video_id.clone()).collect(),
            None => Vec::new(),
        })
        .collect()
}

/// Which stream of the column is the one last played
/// (`last_used_stream_update`): of the same addon, the same source, or else
/// the first of the same binge group.
pub fn mark(keys: &[Option<Key>], used: &Used) -> Option<usize> {
    let same_addon = |key: &Key| key.addon == used.key.addon;
    keys.iter()
        .position(|key| key.as_ref().is_some_and(|key| same_addon(key) && key.source == used.key.source))
        .or_else(|| {
            let binge = used.key.binge.as_deref()?;
            keys.iter().position(|key| {
                key.as_ref().is_some_and(|key| same_addon(key) && key.binge.as_deref() == Some(binge))
            })
        })
}

/// A record's videos in stremio-core's order (`MetaItem::sort_videos`,
/// `VideoSortedVecAdapter`): by season -- the specials, season 0, last --
/// and episode where both have them, those before the ones without; else by
/// release, oldest first for a series and newest first otherwise.
pub fn sorted_video_ids(videos: &[Video]) -> Vec<String> {
    let is_series = videos.iter().any(|video| video.season.is_some() && video.episode.is_some());
    let info = |video: &Video| match (video.season, video.episode) {
        (Some(season), Some(episode)) => Some((if season == 0 { i64::MAX } else { season }, episode)),
        _ => None,
    };
    // One video an id (`MetaItem.videos` is a `UniqueVec`): the first.
    let mut seen = std::collections::HashSet::new();
    let mut sorted: Vec<&Video> = videos.iter().filter(|video| seen.insert(video.id.as_str())).collect();
    sorted.sort_by(|a, b| match (info(a), info(b)) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => match (a.released.as_deref(), b.released.as_deref()) {
            (Some(x), Some(y)) if is_series => x.cmp(y),
            (Some(x), Some(y)) => y.cmp(x),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        },
    });
    sorted.into_iter().map(|video| video.id.clone()).collect()
}

/// A `played` body's mark, and the title's video it was played for.
pub fn played(
    meta_id: &str,
    video_id: &str,
    played: &Map<String, Value>,
    (run, film): (u64, u64),
    mtime: f64,
) -> Option<Used> {
    Some(Used {
        meta_id: meta_id.to_string(),
        video_id: video_id.to_string(),
        key: Key::from_json(&Value::Object(played.clone()))?,
        run,
        film,
        mtime,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(addon: &str, url: &str, binge: Option<&str>) -> Stream {
        let mut hints = Map::new();
        if let Some(binge) = binge {
            hints.insert("bingeGroup".into(), Value::String(binge.into()));
        }
        Stream {
            kind: super::super::models::StreamKind::Url,
            addon_id: Some("com.addon".into()),
            addon_key: Some(addon.into()),
            url: Some(url.into()),
            behavior_hints: hints,
            ..Stream::default()
        }
    }

    fn used(meta: &str, video: &str, stream: &Stream) -> Used {
        Used { meta_id: meta.into(), video_id: video.into(), key: Key::of(stream).unwrap(), run: 1, film: 2, mtime: 1.0 }
    }

    fn column_of(stream: &Stream) -> Stream {
        Stream { url: Some("https://x/other.mkv".into()), ..stream.clone() }
    }

    fn keys(streams: &[Stream]) -> Vec<Option<Key>> {
        streams.iter().map(Key::of).collect()
    }

    /// The same source of the same addon is the one; failing that, the
    /// first of its binge group; another addon's same source is not. The
    /// progress goes by the whole stream: a renamed one is not it.
    #[test]
    fn the_last_used_stream_is_its_source_or_else_its_binge_group() {
        let played = stream("a#1", "https://x/1080.mkv", Some("hdr"));
        let column = vec![
            stream("b#2", "https://x/1080.mkv", Some("hdr")),
            stream("a#1", "https://x/720.mkv", Some("hdr")),
            stream("a#1", "https://x/1080.mkv", Some("hdr")),
        ];
        assert_eq!(mark(&keys(&column), &used("tt1", "tt1", &played)), Some(2));
        let renewed = vec![column[0].clone(), column[1].clone(), stream("a#1", "https://x/new.mkv", Some("hdr"))];
        assert_eq!(mark(&keys(&renewed), &used("tt1", "tt1", &played)), Some(1), "the binge group's first");
        let other = vec![stream("b#2", "https://x/1080.mkv", Some("hdr"))];
        assert_eq!(mark(&keys(&other), &used("tt1", "tt1", &played)), None);

        let book = LastUsed::new(None);
        book.record(Some("u"), used("tt1", "tt1", &played));
        let mut renamed = played.clone();
        renamed.name = Some("another name".into());
        assert_eq!(
            used_for(&book.of_title(Some("u"), "tt1"), &keys(&[played.clone(), renamed])),
            vec![vec!["tt1".to_string()], Vec::new()]
        );
        // A URL is its URL, whatever trackers it lists.
        let mut listed = played.clone();
        listed.announce = vec!["udp://tracker".into()];
        assert_eq!(Key::of(&played).unwrap().source, Key::of(&listed).unwrap().source);
        // An earlier play told late does not take the later one's place.
        let earlier = Used { film: 1, ..used("tt1", "tt1", &column[1]) };
        book.record(Some("u"), earlier);
        assert_eq!(own(&book.of_title(Some("u"), "tt1"), "tt1").unwrap().key, Key::of(&played).unwrap());
        // Every part a digest; a label handed back as one is no key.
        let key = Key::of(&played).unwrap();
        assert!(Key::from_json(&key.as_json()).is_some());
        let mut forged = key.as_json();
        forged["bingeGroup"] = json!("https://x/?token=SECRET");
        assert!(Key::from_json(&forged).is_none());
        // The same torrent with other trackers is another source.
        let mut torrent = Stream { kind: super::super::models::StreamKind::Torrent, ..played.clone() };
        torrent.info_hash = Some("abc".into());
        let mut tracked = torrent.clone();
        tracked.announce = vec!["udp://tracker".into()];
        assert_ne!(Key::of(&torrent).unwrap().source, Key::of(&tracked).unwrap().source);
    }

    /// Kept on disk by digests, one account's; a series' episode finds the
    /// stream of the latest episode before it within thirty; another account
    /// sees nothing; a sign-in or sign-out empties it on disk too.
    #[test]
    fn streams_are_kept_per_account_and_found_back_through_the_episodes() {
        let dir = std::env::temp_dir().join(format!("mediabox-last-used-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("streams.json").display().to_string();
        let _ = std::fs::remove_file(&path);
        let played = stream("a#1", "https://debrid/KEY/e1.mkv", None);
        let book = LastUsed::new(Some(path.clone()));
        book.record(Some("u1"), used("tt9", "tt9:1:1", &played));
        assert!(!std::fs::read_to_string(&path).unwrap().contains("KEY"), "no address on disk");
        let again = LastUsed::new(Some(path.clone()));
        let videos: Vec<String> = (1..=40).map(|n| format!("tt9:1:{n}")).collect();
        let title = again.of_title(Some("u1"), "tt9");
        let found = last_for(&title, "tt9:1:5", &videos).expect("episode 1's stream");
        assert_eq!(found.video_id, "tt9:1:1");
        assert!(last_for(&title, "tt9:1:40", &videos).is_none(), "more than thirty back");
        assert!(again.of_title(Some("u2"), "tt9").is_empty());
        // A first book of nobody is the signed-in account's, its epoch kept.
        let fresh = LastUsed::new(None);
        let before = fresh.epoch();
        fresh.adopt(Some("u3"));
        assert_eq!(fresh.epoch(), before);
        fresh.record(Some("u3"), used("tt7", "tt7", &played));
        assert_eq!(fresh.epoch(), before, "the first play keeps the sign-in");
        // A later run's play is later, whatever its number; an earlier
        // run's, told late, is not.
        let later = Used { run: 2, film: 1, ..used("tt9", "tt9:1:1", &column_of(&played)) };
        again.record(Some("u1"), later.clone());
        let stale = Used { run: 1, film: 99, ..used("tt9", "tt9:1:1", &played) };
        again.record(Some("u1"), stale);
        assert_eq!(own(&again.of_title(Some("u1"), "tt9"), "tt9:1:1").unwrap().run, 2);
        // The same sign-in across a restart; a sign-out draws a new epoch.
        let epoch = again.epoch();
        let restarted = LastUsed::new(Some(path.clone()));
        assert_eq!(restarted.epoch(), epoch, "the same sign-in across a restart");
        restarted.reset(None);
        assert_ne!(restarted.epoch(), epoch);
        assert!(LastUsed::new(Some(path.clone())).of_title(Some("u1"), "tt9").is_empty(), "signed out");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// stremio-core's order: specials after the seasons, episodes in order.
    #[test]
    fn a_series_videos_go_in_stremio_cores_order() {
        let video = |id: &str, season: i64, episode: i64| Video {
            id: id.into(),
            season: Some(season),
            episode: Some(episode),
            ..Video::default()
        };
        let videos = vec![video("s0e1", 0, 1), video("s1e2", 1, 2), video("s2e1", 2, 1), video("s1e1", 1, 1)];
        assert_eq!(sorted_video_ids(&videos), ["s1e1", "s1e2", "s2e1", "s0e1"]);
    }
}
