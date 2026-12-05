//! Which episodes of a series have been watched, as the account records it
//! (`media/stremio/watched.py`).
//!
//! The account keeps this per title in `state.watched`, in the format
//! stremio-core's `stremio-watched-bitfield` crate writes:
//!
//! ```text
//! {anchor video id}:{anchor length}:{base64 of the zlib-compressed bits}
//! ```
//!
//! Bit `i` is episode `i` of the title's videos ordered by season, episode,
//! then release date. The anchor is the last watched episode and how long
//! the list was up to it, so a list that has grown or shifted since is
//! realigned rather than misread.

use super::clock;
use super::models::Video;
use crate::py;
use base64::Engine;
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use std::io::{Read, Write};

/// The most a field is decoded to. A title has at most a few thousand
/// episodes, a few hundred bytes of bits; anything past this is not a field.
pub const MAX_FIELD_BYTES: u64 = 1024 * 1024;

fn released_millis(video: &Video) -> f64 {
    video
        .released
        .as_deref()
        .filter(|released| !released.is_empty())
        .and_then(|released| clock::parse_iso(&released.replace('Z', "+00:00")))
        .map_or(f64::NEG_INFINITY, |moment| moment as f64 / 1000.0)
}

/// The order the bits are in: season, episode, release date (stable).
pub fn ordered_video_ids(videos: &[Video]) -> Vec<String> {
    let key = |video: &Video| {
        (
            video.season.map_or(f64::NEG_INFINITY, |s| s as f64),
            video.episode.map_or(f64::NEG_INFINITY, |e| e as f64),
            released_millis(video),
        )
    };
    let mut keyed: Vec<_> = videos
        .iter()
        .map(|video| (key(video), video.id.clone()))
        .collect();
    keyed.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    keyed.into_iter().map(|(_, id)| id).collect()
}

/// `base64.b64decode(text)`, not validating: characters outside the
/// alphabet are skipped, a complete pad ends the input, and a length that
/// does not come out whole is an error.
pub fn b64decode_lenient(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0;
    let mut position = 0;
    let mut pads = 0;
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                pads += 1;
                if position >= 2 && position + pads >= 4 {
                    return Some(out);
                }
                continue;
            }
            _ => continue,
        };
        pads = 0;
        buffer = ((buffer << 6) | u32::from(value)) & 0xfff;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
        position = (position + 1) % 4;
        if position == 0 {
            bits = 0;
        }
    }
    (position == 0).then_some(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedBitField {
    pub values: Vec<u8>,
    pub video_ids: Vec<String>,
}

impl WatchedBitField {
    pub fn empty(video_ids: Vec<String>) -> Self {
        Self {
            values: vec![0; video_ids.len().div_ceil(8)],
            video_ids,
        }
    }

    /// The account's field realigned to `video_ids`; nothing watched if it
    /// cannot be read.
    pub fn parse(serialized: Option<&str>, video_ids: Vec<String>) -> Self {
        let Some(serialized) = serialized else {
            return Self::empty(video_ids);
        };
        let mut parts: Vec<&str> = serialized.split(':').collect();
        if parts.len() < 3 {
            return Self::empty(video_ids);
        }
        let encoded = parts.pop().unwrap_or_default();
        let Some(anchor_length) = parts.pop().and_then(py::parse_int) else {
            return Self::empty(video_ids);
        };
        let Some(values) = b64decode_lenient(encoded).and_then(|compressed| {
            let mut values = Vec::new();
            ZlibDecoder::new(compressed.as_slice())
                .take(MAX_FIELD_BYTES + 1)
                .read_to_end(&mut values)
                .ok()
                .filter(|_| values.len() as u64 <= MAX_FIELD_BYTES)
                .map(|_| values)
        }) else {
            return Self::empty(video_ids);
        };
        let anchor_video = parts.join(":");
        let Some(anchor_index) = video_ids.iter().position(|id| *id == anchor_video) else {
            return Self::empty(video_ids);
        };
        let offset = anchor_length.saturating_sub(anchor_index as i64 + 1);
        let mut stored = Self { values, video_ids };
        if offset == 0 {
            let needed = stored.video_ids.len().div_ceil(8);
            if stored.values.len() < needed {
                stored.values.resize(needed, 0);
            }
            return stored;
        }
        let mut realigned = Self::empty(stored.video_ids.clone());
        let stored_length = stored.values.len() as i64 * 8;
        for index in 0..stored.video_ids.len() {
            let previous = (index as i64).saturating_add(offset);
            if (0..stored_length).contains(&previous) {
                realigned.set(index, stored.get(previous as usize));
            }
        }
        stored.values.clear();
        realigned
    }

    pub fn get(&self, index: usize) -> bool {
        self.values
            .get(index / 8)
            .is_some_and(|byte| (byte >> (index % 8)) & 1 == 1)
    }

    pub fn set(&mut self, index: usize, watched: bool) {
        let byte = index / 8;
        if byte >= self.values.len() {
            self.values.resize(byte + 1, 0);
        }
        let mask = 1u8 << (index % 8);
        if watched {
            self.values[byte] |= mask;
        } else {
            self.values[byte] &= !mask;
        }
    }

    pub fn get_video(&self, video_id: &str) -> bool {
        self.video_ids
            .iter()
            .position(|id| id == video_id)
            .is_some_and(|index| self.get(index))
    }

    pub fn set_video(&mut self, video_id: &str, watched: bool) {
        if let Some(index) = self.video_ids.iter().position(|id| id == video_id) {
            self.set(index, watched);
        }
    }

    pub fn watched_ids(&self) -> Vec<String> {
        self.video_ids
            .iter()
            .enumerate()
            .filter(|(index, _)| self.get(*index))
            .map(|(_, id)| id.clone())
            .collect()
    }

    /// The account's format, anchored on the last watched episode.
    pub fn serialize(&self) -> String {
        let last = (0..self.video_ids.len())
            .rev()
            .find(|index| self.get(*index))
            .unwrap_or(0);
        let anchor = self.video_ids.get(last).map_or("undefined", String::as_str);
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(6));
        encoder
            .write_all(&self.values)
            .expect("writing to memory cannot fail");
        let compressed = encoder.finish().expect("writing to memory cannot fail");
        let packed = base64::engine::general_purpose::STANDARD.encode(compressed);
        format!("{anchor}:{}:{packed}", last + 1)
    }
}
