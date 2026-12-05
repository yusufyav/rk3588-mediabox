//! A Matroska file's index, read without reading the file
//! (`media/subtitles/mkv.py`).
//!
//! The video track's `DefaultDuration` from `Tracks` at the head and a
//! `CuePoint` per subtitle block from `Cues`, usually at the tail: a few
//! range reads, each for a bounded span under one budget per video. A
//! server's `Content-Length` is never trusted: every read asks for a span,
//! takes at most that many bytes (and one more) and closes.

use super::pattern::{self, Tok};
use crate::error::MediaError;
use crate::http::{self, Access};
use crate::py;
use crate::security::{SourcePolicy, open_local_file};
use std::collections::HashMap;
use std::os::unix::fs::FileExt;

/// The most one video's index may cost, over all of its reads.
pub const INDEX_BUDGET: u64 = 6 * 1024 * 1024;
/// What is read first: EBML header, SeekHead, Info and, nearly always,
/// Tracks.
pub const HEAD_BYTES: u64 = 64 * 1024;
/// The largest element fetched whole.
pub const MAX_ELEMENT_BYTES: u64 = 4 * 1024 * 1024;
pub const READ_TIMEOUT: f64 = 10.0;

pub const EBML: u64 = 0x1A45_DFA3;
pub const SEGMENT: u64 = 0x1853_8067;
pub const SEEK_HEAD: u64 = 0x114D_9B74;
pub const SEEK: u64 = 0x4DBB;
pub const SEEK_ID: u64 = 0x53AB;
pub const SEEK_POSITION: u64 = 0x53AC;
pub const INFO: u64 = 0x1549_A966;
pub const TIMESTAMP_SCALE: u64 = 0x2A_D7B1;
pub const DURATION: u64 = 0x4489;
pub const TRACKS: u64 = 0x1654_AE6B;
pub const TRACK_ENTRY: u64 = 0xAE;
pub const TRACK_NUMBER: u64 = 0xD7;
pub const TRACK_TYPE: u64 = 0x83;
pub const CODEC_ID: u64 = 0x86;
pub const LANGUAGE: u64 = 0x22_B59C;
pub const LANGUAGE_BCP47: u64 = 0x22_B59D;
pub const NAME: u64 = 0x536E;
pub const FLAG_DEFAULT: u64 = 0x88;
pub const FLAG_FORCED: u64 = 0x55AA;
pub const FLAG_HEARING_IMPAIRED: u64 = 0x55AB;
pub const DEFAULT_DURATION: u64 = 0x23_E383;
pub const CUES: u64 = 0x1C53_BB6B;
pub const CUE_POINT: u64 = 0xBB;
pub const CUE_TIME: u64 = 0xB3;
pub const CUE_TRACK_POSITIONS: u64 = 0xB7;
pub const CUE_TRACK: u64 = 0xF7;
pub const CLUSTER: u64 = 0x1F43_B675;

pub const VIDEO: u64 = 1;
pub const AUDIO: u64 = 2;
pub const SUBTITLE: u64 = 17;

/// The index cannot be read within the rules; the reason says which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexUnavailable {
    pub reason: String,
}

impl IndexUnavailable {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }

    pub fn to_media_error(&self) -> MediaError {
        MediaError::new("SUBTITLE_REFERENCE_UNAVAILABLE", self.reason.clone(), 422)
    }
}

type Result<T> = std::result::Result<T, IndexUnavailable>;

/// Bounded reads of one source.
pub trait Ranges {
    fn size(&self) -> u64;
    /// Bytes this reader has cost so far.
    fn spent(&self) -> u64;
    fn read(&mut self, offset: u64, length: u64) -> Result<Vec<u8>>;
}

#[derive(Debug, Clone, Copy)]
struct Budget {
    budget: u64,
    spent: u64,
}

impl Budget {
    fn claim(&self, length: u64) -> Result<()> {
        if length == 0 {
            return Err(IndexUnavailable::new("empty-read"));
        }
        if self.spent.saturating_add(length) > self.budget {
            return Err(IndexUnavailable::new("byte-budget"));
        }
        Ok(())
    }
}

/// `min(length, size - offset)`, which is not positive past the end.
fn span(length: u64, size: u64, offset: u64) -> u64 {
    length.min(size.saturating_sub(offset))
}

/// Range reads of an HTTP source, each capped by the client.
pub struct HttpRanges {
    url: String,
    size: u64,
    budget: Budget,
    timeout: f64,
    access: Access,
}

impl HttpRanges {
    pub fn new(url: &str, size: u64, access: Access) -> Self {
        Self::with_budget(url, size, access, INDEX_BUDGET)
    }

    pub fn with_budget(url: &str, size: u64, access: Access, budget: u64) -> Self {
        Self {
            url: url.to_string(),
            size,
            budget: Budget { budget, spent: 0 },
            timeout: READ_TIMEOUT,
            access,
        }
    }
}

fn range_request(range: String, max_bytes: usize, timeout: f64, access: &Access) -> http::Request {
    http::Request {
        headers: vec![
            ("Range".into(), range),
            ("Accept-Encoding".into(), "identity".into()),
        ],
        timeout_seconds: timeout,
        max_bytes,
        truncate: true,
        access: access.clone(),
        ..http::Request::default()
    }
}

impl Ranges for HttpRanges {
    fn size(&self) -> u64 {
        self.size
    }

    fn spent(&self) -> u64 {
        self.budget.spent
    }

    fn read(&mut self, offset: u64, length: u64) -> Result<Vec<u8>> {
        let length = span(length, self.size, offset);
        self.budget.claim(length)?;
        let options = range_request(
            format!("bytes={offset}-{}", offset + length - 1),
            length as usize,
            self.timeout,
            &self.access,
        );
        let response = match http::request(&self.url, &options) {
            Ok(response) => response,
            Err(error) => {
                self.budget.spent += length + 1;
                return Err(IndexUnavailable::new(format!(
                    "read-failed: {}",
                    error.message
                )));
            }
        };
        self.budget.spent += response.body.len() as u64 + 1;
        if response.status != 206 {
            return Err(IndexUnavailable::new(format!(
                "no-range-support: HTTP {}",
                response.status
            )));
        }
        let answered = response.header("content-range").unwrap_or("");
        if !answered.starts_with(&format!("bytes {offset}-")) {
            return Err(IndexUnavailable::new("range-mismatch"));
        }
        if response.body.len() as u64 != length {
            return Err(IndexUnavailable::new("short-read"));
        }
        Ok(response.body)
    }
}

/// A remote file's size, from a one-byte range read's `Content-Range`: one
/// byte asked for and at most one read, whatever `Content-Length` says.
pub fn remote_size(url: &str, access: &Access) -> Result<u64> {
    let options = range_request("bytes=0-0".into(), 1, READ_TIMEOUT, access);
    let response = http::request(url, &options)
        .map_err(|error| IndexUnavailable::new(format!("read-failed: {}", error.message)))?;
    let header = response.header("content-range").unwrap_or("");
    let total = py::strip(header.rsplit_once('/').map_or(header, |(_, total)| total));
    let parsed = (!total.is_empty() && total.bytes().all(|b| b.is_ascii_digit()))
        .then(|| total.parse::<u64>().ok())
        .flatten();
    match parsed {
        Some(total) if response.status == 206 => Ok(total),
        _ => Err(IndexUnavailable::new(format!(
            "no-range-support: HTTP {}",
            response.status
        ))),
    }
}

/// Reads of a local file, opened once beneath its allowed root.
pub struct FileRanges {
    file: std::fs::File,
    size: u64,
    budget: Budget,
}

impl FileRanges {
    /// `url` is the source's `file:` URL; it is opened as the policy allows
    /// a local source to be, never by its path text alone.
    pub fn open(url: &str, policy: &SourcePolicy) -> std::result::Result<Self, MediaError> {
        Self::open_with_budget(url, policy, INDEX_BUDGET)
    }

    pub fn open_with_budget(
        url: &str,
        policy: &SourcePolicy,
        budget: u64,
    ) -> std::result::Result<Self, MediaError> {
        let (file, _) = open_local_file(url, policy)?;
        Ok(Self::from_file(file, budget))
    }

    pub fn from_file(file: std::fs::File, budget: u64) -> Self {
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        Self {
            file,
            size,
            budget: Budget { budget, spent: 0 },
        }
    }
}

impl Ranges for FileRanges {
    fn size(&self) -> u64 {
        self.size
    }

    fn spent(&self) -> u64 {
        self.budget.spent
    }

    fn read(&mut self, offset: u64, length: u64) -> Result<Vec<u8>> {
        let length = span(length, self.size, offset);
        self.budget.claim(length)?;
        let mut data = vec![0u8; length as usize];
        let mut filled = 0usize;
        while filled < data.len() {
            match self
                .file
                .read_at(&mut data[filled..], offset + filled as u64)
            {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(IndexUnavailable::new(format!("read-failed: {error}"))),
            }
        }
        data.truncate(filled);
        self.budget.spent += filled as u64;
        Ok(data)
    }
}

// ------------------------------------------------------------------ EBML

/// An EBML variable-length number, or `None` where the reference's
/// `IndexError`/`ValueError` ended the walk.
fn vint(data: &[u8], at: usize, keep_marker: bool) -> Option<(u64, usize)> {
    let first = *data.get(at)?;
    let mut length = 1usize;
    let mut mask: u8 = 0x80;
    while length <= 8 && first & mask == 0 {
        length += 1;
        mask >>= 1;
    }
    if length > 8 {
        return None;
    }
    let mut value = if keep_marker {
        u64::from(first)
    } else {
        u64::from(first & mask.wrapping_sub(1))
    };
    for k in 1..length {
        value = (value << 8) | u64::from(*data.get(at + k)?);
    }
    Some((value, length))
}

/// (id, data start, data size or None if unknown) of each child.
fn elements(data: &[u8], start: usize, end: u64) -> Vec<(u64, usize, Option<u64>)> {
    let mut found = Vec::new();
    let mut at = start as u64;
    while at < end {
        let Ok(position) = usize::try_from(at) else {
            break;
        };
        let Some((eid, a)) = vint(data, position, true) else {
            break;
        };
        let Some((size, b)) = vint(data, position + a, false) else {
            break;
        };
        let unknown = size == (1u64 << (7 * b)) - 1;
        let begin = position + a + b;
        found.push((eid, begin, (!unknown).then_some(size)));
        if unknown {
            break;
        }
        at = (begin as u64).saturating_add(size);
    }
    found
}

fn slice(data: &[u8], at: usize, size: u64) -> &[u8] {
    let start = at.min(data.len());
    let end = (at as u64).saturating_add(size).min(data.len() as u64) as usize;
    &data[start..end.max(start)]
}

/// `int.from_bytes(..., "big")`, saturating where Python's has no ceiling.
fn uint(data: &[u8], at: usize, size: u64) -> u64 {
    let bytes = slice(data, at, size);
    let significant = bytes.iter().skip_while(|b| **b == 0).count();
    if significant > 8 {
        return u64::MAX;
    }
    bytes
        .iter()
        .fold(0u64, |value, byte| (value << 8) | u64::from(*byte))
}

/// A big-endian IEEE float of 4 or 8 bytes.
fn float(data: &[u8], at: usize, size: u64) -> Result<f64> {
    let bytes = slice(data, at, size);
    match bytes.len() {
        4 => Ok(f64::from(f32::from_be_bytes(
            bytes.try_into().expect("four bytes"),
        ))),
        8 => Ok(f64::from_be_bytes(bytes.try_into().expect("eight bytes"))),
        // The reference's `array` raised ValueError here, outside its own
        // error type; it is the index's fault either way.
        _ => Err(IndexUnavailable::new("malformed")),
    }
}

fn text(data: &[u8], at: usize, size: u64) -> String {
    let bytes = slice(data, at, size);
    let end = bytes.iter().rposition(|b| *b != 0).map_or(0, |p| p + 1);
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

// ----------------------------------------------------------------- index

#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub number: u64,
    pub kind: u64,
    pub codec: String,
    pub language: Option<String>,
    pub name: Option<String>,
    pub default: bool,
    pub forced: bool,
    pub hearing_impaired: bool,
    pub default_duration_ns: Option<u64>,
}

impl Track {
    pub fn new(number: u64, kind: u64) -> Self {
        Self {
            number,
            kind,
            codec: String::new(),
            language: Some("eng".into()),
            name: None,
            default: true,
            forced: false,
            hearing_impaired: false,
            default_duration_ns: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContainerIndex {
    pub duration: Option<f64>,
    pub tracks: Vec<Track>,
    /// CuePoint times per track number, in seconds, sorted; in the order the
    /// track numbers first appeared.
    pub cues: Vec<(u64, Vec<f64>)>,
    pub bytes_read: u64,
}

impl ContainerIndex {
    pub fn cues_of(&self, number: u64) -> &[f64] {
        self.cues
            .iter()
            .find(|(n, _)| *n == number)
            .map_or(&[], |(_, times)| times.as_slice())
    }
}

pub fn read_index(ranges: &mut dyn Ranges) -> Result<ContainerIndex> {
    let head = ranges.read(0, HEAD_BYTES.min(ranges.size()))?;
    let length = head.len() as u64;
    let top = elements(&head, 0, length);
    if top.first().is_none_or(|e| e.0 != EBML) {
        return Err(IndexUnavailable::new("not-matroska"));
    }
    let Some(&(_, seg, _)) = top.iter().find(|e| e.0 == SEGMENT) else {
        return Err(IndexUnavailable::new("no-segment"));
    };
    let mut seek: HashMap<u64, u64> = HashMap::new();
    let mut scale: u64 = 1_000_000;
    let mut duration_ticks: Option<f64> = None;
    let mut tracks: Option<Vec<Track>> = None;
    for (eid, begin, size) in elements(&head, seg, length) {
        let Some(size) = size else { break };
        if (begin as u64).saturating_add(size) > length {
            break;
        }
        match eid {
            SEEK_HEAD => read_seek_head(&head, begin, size, seg as u64, &mut seek),
            INFO => (scale, duration_ticks) = read_info(&head, begin, size)?,
            TRACKS => tracks = Some(read_tracks(&head, begin, size)),
            CLUSTER => break,
            _ => {}
        }
    }
    if let Some(&position) = seek.get(&SEEK_HEAD)
        && position >= length
    {
        let (data, begin, size) = element(ranges, position, SEEK_HEAD)?;
        read_seek_head(&data, begin, size, seg as u64, &mut seek);
    }
    let tracks = match tracks {
        Some(tracks) => tracks,
        None => {
            let Some(&position) = seek.get(&TRACKS) else {
                return Err(IndexUnavailable::new("no-tracks"));
            };
            let (data, begin, size) = element(ranges, position, TRACKS)?;
            read_tracks(&data, begin, size)
        }
    };
    if duration_ticks.is_none()
        && let Some(&position) = seek.get(&INFO)
    {
        let (data, begin, size) = element(ranges, position, INFO)?;
        (scale, duration_ticks) = read_info(&data, begin, size)?;
    }
    let Some(&position) = seek.get(&CUES) else {
        return Err(IndexUnavailable::new("no-cues"));
    };
    let (data, begin, size) = element(ranges, position, CUES)?;
    let mut cues: Vec<(u64, Vec<f64>)> = Vec::new();
    for (eid, point, length) in elements(&data, begin, (begin as u64).saturating_add(size)) {
        let Some(length) = length.filter(|_| eid == CUE_POINT) else {
            continue;
        };
        let mut time: Option<u64> = None;
        let mut numbers: Vec<u64> = Vec::new();
        for (child, at, n) in elements(&data, point, (point as u64).saturating_add(length)) {
            let Some(n) = n.filter(|n| *n != 0) else {
                continue;
            };
            if child == CUE_TIME {
                time = Some(uint(&data, at, n));
            } else if child == CUE_TRACK_POSITIONS {
                for (c, a, m) in elements(&data, at, (at as u64).saturating_add(n)) {
                    if c == CUE_TRACK
                        && let Some(m) = m.filter(|m| *m != 0)
                    {
                        numbers.push(uint(&data, a, m));
                    }
                }
            }
        }
        let Some(time) = time else { continue };
        // `time * scale / 1e9`: the exact product, then one rounding.
        let seconds = (u128::from(time) * u128::from(scale)) as f64 / 1e9;
        for number in numbers {
            match cues.iter_mut().find(|(n, _)| *n == number) {
                Some(entry) => entry.1.push(seconds),
                None => cues.push((number, vec![seconds])),
            }
        }
    }
    for (_, times) in &mut cues {
        times.sort_by(super::pyfloat::order);
    }
    let duration = duration_ticks
        .filter(|ticks| *ticks != 0.0)
        .map(|ticks| ticks * scale as f64 / 1e9);
    Ok(ContainerIndex {
        duration,
        tracks,
        cues,
        bytes_read: ranges.spent(),
    })
}

/// The element at `position`, read whole, if it is the expected one and not
/// larger than `MAX_ELEMENT_BYTES`.
fn element(ranges: &mut dyn Ranges, position: u64, expected: u64) -> Result<(Vec<u8>, usize, u64)> {
    if position >= ranges.size() {
        return Err(IndexUnavailable::new("seek-outside-file"));
    }
    let header = ranges.read(position, 16.min(ranges.size() - position))?;
    let found = elements(&header, 0, header.len() as u64);
    let Some(&(eid, begin, Some(size))) = found.first() else {
        return Err(IndexUnavailable::new("seek-mismatch"));
    };
    if eid != expected {
        return Err(IndexUnavailable::new("seek-mismatch"));
    }
    let whole = (begin as u64).saturating_add(size);
    if whole > MAX_ELEMENT_BYTES {
        return Err(IndexUnavailable::new("element-too-large"));
    }
    let data = ranges.read(position, whole)?;
    Ok((data, begin, size))
}

fn read_seek_head(
    data: &[u8],
    begin: usize,
    size: u64,
    segment: u64,
    into: &mut HashMap<u64, u64>,
) {
    for (eid, at, n) in elements(data, begin, (begin as u64).saturating_add(size)) {
        let Some(n) = n.filter(|_| eid == SEEK) else {
            continue;
        };
        let mut sid = None;
        let mut position = None;
        for (child, a, m) in elements(data, at, (at as u64).saturating_add(n)) {
            let Some(m) = m.filter(|m| *m != 0) else {
                continue;
            };
            if child == SEEK_ID {
                sid = Some(uint(data, a, m));
            } else if child == SEEK_POSITION {
                position = Some(uint(data, a, m));
            }
        }
        if let (Some(sid), Some(position)) = (sid, position) {
            into.entry(sid).or_insert(segment.saturating_add(position));
        }
    }
}

fn read_info(data: &[u8], begin: usize, size: u64) -> Result<(u64, Option<f64>)> {
    let mut scale = 1_000_000;
    let mut duration = None;
    for (eid, at, n) in elements(data, begin, (begin as u64).saturating_add(size)) {
        match (eid, n) {
            (TIMESTAMP_SCALE, Some(n)) if n != 0 => scale = uint(data, at, n),
            (DURATION, Some(n @ (4 | 8))) => duration = Some(float(data, at, n)?),
            _ => {}
        }
    }
    Ok((scale, duration))
}

fn read_tracks(data: &[u8], begin: usize, size: u64) -> Vec<Track> {
    let mut found = Vec::new();
    for (eid, at, n) in elements(data, begin, (begin as u64).saturating_add(size)) {
        let Some(n) = n.filter(|_| eid == TRACK_ENTRY) else {
            continue;
        };
        let mut track = Track::new(0, 0);
        for (child, a, m) in elements(data, at, (at as u64).saturating_add(n)) {
            let Some(m) = m else { continue };
            match child {
                TRACK_NUMBER => track.number = uint(data, a, m),
                TRACK_TYPE => track.kind = uint(data, a, m),
                CODEC_ID => track.codec = text(data, a, m),
                LANGUAGE => track.language = Some(text(data, a, m)),
                LANGUAGE_BCP47 => {
                    let language = text(data, a, m);
                    if !language.is_empty() {
                        track.language = Some(language);
                    }
                }
                NAME => track.name = Some(text(data, a, m)),
                FLAG_DEFAULT => track.default = uint(data, a, m) != 0,
                FLAG_FORCED => track.forced = uint(data, a, m) != 0,
                FLAG_HEARING_IMPAIRED => track.hearing_impaired = uint(data, a, m) != 0,
                DEFAULT_DURATION => track.default_duration_ns = Some(uint(data, a, m)),
                _ => {}
            }
        }
        found.push(track);
    }
    found
}

// ------------------------------------------------------------- readings

/// The share of the video's indexed keyframes that have to sit on a rate's
/// frame grid for that rate to be believed.
pub const GRID_AGREEMENT: f64 = 0.95;

/// The video's frame rate: its `DefaultDuration`, confirmed by the frame
/// grid its indexed keyframes sit on; or the grid alone.
pub fn video_rate(index: &ContainerIndex, candidates: &[f64]) -> Option<f64> {
    let video = index.tracks.iter().find(|t| t.kind == VIDEO)?;
    let keyframes = index.cues_of(video.number);
    let on_grid = |rate: f64| -> f64 {
        if keyframes.len() < 20 {
            return 0.0;
        }
        let frame = 1.0 / rate;
        let near = keyframes
            .iter()
            .filter(|t| (*t - (*t / frame).round_ties_even() * frame).abs() <= 0.0006)
            .count();
        near as f64 / keyframes.len() as f64
    };
    let mut declared = None;
    if let Some(ns) = video.default_duration_ns.filter(|ns| *ns != 0) {
        let measured = 1e9 / ns as f64;
        let distance = |rate: f64| (rate / measured - 1.0).abs();
        let mut best = candidates[0];
        for rate in &candidates[1..] {
            if distance(*rate) < distance(best) {
                best = *rate;
            }
        }
        if distance(best) <= 2e-4 {
            declared = Some(best);
        }
    }
    if let Some(declared) = declared {
        if keyframes.is_empty() || on_grid(declared) >= GRID_AGREEMENT {
            return Some(declared);
        }
        return None;
    }
    let fitting: Vec<f64> = candidates
        .iter()
        .copied()
        .filter(|rate| on_grid(*rate) >= GRID_AGREEMENT)
        .collect();
    (fitting.len() == 1).then(|| fitting[0])
}

/// Codec ids that are subtitles, and what their blocks mark.
pub const PICTURE_CODECS: [&str; 3] = ["S_HDMV/PGS", "S_VOBSUB", "S_DVBSUB"];
pub const TEXT_CODECS: [&str; 3] = ["S_TEXT/", "S_ASS", "S_SSA"];

/// `_NOT_DIALOGUE`: commentaries, forced-only tracks, signs and songs.
const NOT_DIALOGUE: &[&[Tok]] = &[
    &[Tok::Text("comment")],
    &[Tok::Text("kommentar")],
    &[Tok::Text("commentaire")],
    &[Tok::Text("commento")],
    &[Tok::Text("comentario")],
    &[Tok::Text("coment"), Tok::Set("aá"), Tok::Text("rio")],
    &[Tok::Text("forced")],
    &[Tok::Text("forc"), Tok::Set("ée")],
    &[Tok::Text("zorunlu")],
    &[Tok::Text("sign"), Tok::OptSet("s"), Tok::Boundary],
    &[Tok::Text("song"), Tok::OptSet("s"), Tok::Boundary],
];

/// `_DESCRIBED`: tracks for the deaf and hard of hearing.
const DESCRIBED: &[&[Tok]] = &[
    &[Tok::Boundary, Tok::Text("sdh"), Tok::Boundary],
    &[Tok::Boundary, Tok::Text("hoh"), Tok::Boundary],
    &[Tok::Boundary, Tok::Text("cc"), Tok::Boundary],
    &[Tok::Boundary, Tok::Text("sme"), Tok::Boundary],
    &[Tok::Text("hearing")],
    &[Tok::Text("closed"), Tok::OptAny, Tok::Text("caption")],
    &[Tok::Text("işitme")],
    &[Tok::Text("sağır")],
    &[Tok::Text("malentendant")],
    &[Tok::Text("sourds")],
    &[Tok::Text("hörgeschädigt")],
    &[Tok::Text("gehörlos")],
    &[Tok::Text("non"), Tok::OptAny, Tok::Text("udenti")],
    &[Tok::Text("sordos")],
];

/// Whether a subtitle track carries the film's dialogue and only that, as
/// far as its flags and name say.
pub fn is_dialogue(track: &Track) -> bool {
    if track.forced || track.hearing_impaired {
        return false;
    }
    match track.name.as_deref() {
        Some(name) if !name.is_empty() => {
            !(pattern::search(NOT_DIALOGUE, name) || pattern::search(DESCRIBED, name))
        }
        _ => true,
    }
}

pub fn subtitle_kind(codec: &str) -> Option<&'static str> {
    if PICTURE_CODECS.iter().any(|p| codec.starts_with(p)) {
        return Some("picture");
    }
    if TEXT_CODECS.iter().any(|p| codec.starts_with(p)) {
        return Some("text");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &str) -> Track {
        Track {
            name: Some(name.into()),
            ..Track::new(3, SUBTITLE)
        }
    }

    #[test]
    fn names_that_are_not_the_dialogue() {
        for name in [
            "Japanese (Commentary #2)",
            "Signs & Songs",
            "SIGNS",
            "Forcé",
            "Türkçe (Zorunlu)",
            "English SDH",
            "English [CC]",
            "Closed-Captions",
            "Türkçe İşitme Engelli",
            "SAĞIR",
            "non udenti",
        ] {
            assert!(!is_dialogue(&named(name)), "{name}");
        }
        for name in ["English", "Signsfoo", "Türkçe", "accc", "Songbird"] {
            assert!(is_dialogue(&named(name)), "{name}");
        }
    }

    #[test]
    fn a_vint_and_its_marker() {
        assert_eq!(
            vint(&[0x1A, 0x45, 0xDF, 0xA3], 0, true),
            Some((0x1A45_DFA3, 4))
        );
        assert_eq!(vint(&[0x81], 0, false), Some((1, 1)));
        assert_eq!(vint(&[0x00], 0, false), None);
        assert_eq!(
            vint(&[0x40], 0, false),
            None,
            "a second byte that is not there"
        );
    }
}
