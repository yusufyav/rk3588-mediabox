//! Subtitle files as timelines, and timelines written back as files
//! (`media/subtitles/formats.py`).
//!
//! A file is parsed into its cues *and kept*: a correction rewrites the time
//! stamps of the original text and touches nothing else, which is what keeps
//! an ASS file's styles, positions and karaoke intact.
//!
//! SRT, WebVTT, ASS and SSA are read. The reference's regular expressions are
//! reproduced by hand (the worker has no regex engine), with their
//! backtracking worked out: a run of digits a `\d{1,n}` is followed by a
//! literal in has to be the whole run, and the last field of a pattern takes
//! what it can and leaves the rest of the line.
//!
//! One deliberate difference: Python's `\d` also matches non-ASCII decimal
//! digits (Arabic-Indic, Devanagari ...). Time stamps here are ASCII only.

use super::codepages;
use crate::py;
use flate2::read::MultiGzDecoder;
use std::io::Read;

/// A subtitle is text. Past this it is a fault, not a subtitle.
pub const MAX_SUBTITLE_BYTES: usize = 8 * 1024 * 1024;

/// The bytes are not a subtitle this module can read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleFormatError(pub String);

impl std::fmt::Display for SubtitleFormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn fault(message: &str) -> SubtitleFormatError {
    SubtitleFormatError(message.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cue {
    pub start: f64,
    pub end: f64,
    /// Where the cue's time stamps are, as an index into `Document::lines`.
    pub line: usize,
}

impl Cue {
    pub fn duration(&self) -> f64 {
        self.end - self.start
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    /// "srt", "vtt", "ass" or "ssa".
    pub format: &'static str,
    pub lines: Vec<String>,
    pub cues: Vec<Cue>,
    /// For ASS/SSA: the Dialogue fields of the start, the end, and how many.
    pub ass_fields: Option<(usize, usize, usize)>,
    /// Timed lines that end before they start; not cues.
    pub reversed_cues: usize,
}

impl Document {
    pub fn extension(&self) -> &'static str {
        self.format
    }

    pub fn mime(&self) -> &'static str {
        mime_of(self.format)
    }

    pub fn text(&self) -> String {
        let mut text = self.lines.join("\n");
        text.push('\n');
        text
    }

    /// The same document with every cue's times put through `mapping`;
    /// `None` leaves the cue out. Nothing but the times changes.
    pub fn remap(
        &self,
        mut mapping: impl FnMut(f64, f64) -> Option<(f64, f64)>,
    ) -> Result<Document, SubtitleFormatError> {
        let mut lines = self.lines.clone();
        let mut dropped: Vec<usize> = Vec::new();
        let mut cues = Vec::new();
        for cue in &self.cues {
            let Some((a, b)) = mapping(cue.start, cue.end) else {
                if !dropped.contains(&cue.line) {
                    dropped.push(cue.line);
                }
                continue;
            };
            let start = super::pyfloat::max(0.0, a);
            let mut end = super::pyfloat::max(0.0, b);
            if end <= start {
                end = start + 0.05;
            }
            lines[cue.line] = rewrite(self, &lines[cue.line], start, end);
            cues.push(Cue {
                start,
                end,
                line: cue.line,
            });
        }
        if !dropped.is_empty() {
            let lines = drop_cues(self, &lines, &dropped);
            // Line numbers moved; the cues are re-read from what was written.
            return parse_text(&lines.join("\n"));
        }
        Ok(Document {
            format: self.format,
            lines,
            cues,
            ass_fields: self.ass_fields,
            reversed_cues: 0,
        })
    }
}

pub fn mime_of(format: &str) -> &'static str {
    match format {
        "srt" => "application/x-subrip",
        "vtt" => "text/vtt",
        _ => "text/x-ssa",
    }
}

// ------------------------------------------------------------------ decoding

/// Code pages tried when a file is not UTF-8, by language.
fn legacy_page(code: &str) -> Option<&'static [char; 128]> {
    Some(match code {
        "tr" | "tur" => &codepages::CP1254,
        "ru" | "rus" | "uk" | "ukr" | "bg" | "bul" => &codepages::CP1251,
        "sr" | "srp" | "hr" | "hrv" | "pl" | "pol" | "cs" | "cze" | "ces" | "hu" | "hun" | "ro"
        | "rum" | "ron" | "sl" | "slv" => &codepages::CP1250,
        "el" | "gre" | "ell" => &codepages::CP1253,
        "he" | "heb" => &codepages::CP1255,
        "ar" | "ara" | "fa" | "per" | "fas" => &codepages::CP1256,
        _ => return None,
    })
}

fn first_chars(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// Bytes as text: gzip undone, a BOM honoured, a legacy code page guessed.
pub fn decode(raw: &[u8], language: Option<&str>) -> Result<String, SubtitleFormatError> {
    let inflated;
    let raw = if raw.starts_with(&[0x1f, 0x8b]) {
        // Bounded: one byte past the ceiling is enough to refuse it.
        let mut out = Vec::new();
        MultiGzDecoder::new(raw)
            .take(MAX_SUBTITLE_BYTES as u64 + 1)
            .read_to_end(&mut out)
            .map_err(|_| fault("the subtitle is a broken gzip file"))?;
        inflated = out;
        &inflated[..]
    } else {
        raw
    };
    if raw.len() > MAX_SUBTITLE_BYTES {
        return Err(fault("the subtitle is larger than a subtitle can be"));
    }
    if let Some(rest) = raw.strip_prefix(b"\xef\xbb\xbf") {
        return Ok(String::from_utf8_lossy(rest).into_owned());
    }
    if raw.starts_with(b"\xff\xfe") || raw.starts_with(b"\xfe\xff") {
        return Ok(decode_utf16(raw));
    }
    if let Ok(text) = std::str::from_utf8(raw) {
        return Ok(text.to_string());
    }
    let code = py::strip(language.unwrap_or("")).to_lowercase();
    let page = legacy_page(&first_chars(&code, 3))
        .or_else(|| legacy_page(&first_chars(&code, 2)))
        .unwrap_or(&codepages::CP1252);
    Ok(raw
        .iter()
        .map(|b| {
            if *b < 0x80 {
                char::from(*b)
            } else {
                page[usize::from(*b - 0x80)]
            }
        })
        .collect())
}

/// `raw.decode("utf-16", errors="replace")`: the BOM says the order and is
/// dropped; a lone surrogate or a trailing odd byte is U+FFFD.
fn decode_utf16(raw: &[u8]) -> String {
    let little = raw.starts_with(b"\xff\xfe");
    let body = &raw[2..];
    let units = body.as_chunks::<2>().0.iter().map(|pair| {
        if little {
            u16::from_le_bytes(*pair)
        } else {
            u16::from_be_bytes(*pair)
        }
    });
    let mut text: String = char::decode_utf16(units)
        .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    if body.len() % 2 == 1 {
        text.push(char::REPLACEMENT_CHARACTER);
    }
    text
}

pub fn parse(raw: &[u8], language: Option<&str>) -> Result<Document, SubtitleFormatError> {
    parse_text(&decode(raw, language)?)
}

pub fn parse_text(text: &str) -> Result<Document, SubtitleFormatError> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let text = text.trim_start_matches('\u{feff}');
    let head = first_chars(text.trim_start_matches(py::is_space), 64);
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    if head.starts_with("WEBVTT") {
        return parse_vtt(lines);
    }
    if head.starts_with("[Script Info]") || text.split('\n').any(|l| l.starts_with("[Events]")) {
        return parse_ass(lines);
    }
    if srt_search(text) {
        return parse_srt(lines);
    }
    Err(fault(
        "not a subtitle format this appliance reads (SRT, WebVTT, ASS, SSA)",
    ))
}

// ------------------------------------------------------------ time patterns

/// A time stamp as its pattern captured it: hours, minutes, seconds and the
/// fraction's digits, when there was one.
#[derive(Debug, Clone, Copy)]
struct Stamp<'a> {
    hours: &'a str,
    minutes: &'a str,
    seconds: &'a str,
    fraction: Option<&'a str>,
}

impl Stamp<'_> {
    /// `_hms`: whole seconds exactly, then the fraction (`int(frac.ljust(3,
    /// "0")[:3]) / 1000.0`) added to them as a float.
    fn seconds(&self) -> f64 {
        hms(self.hours, self.minutes, self.seconds, self.fraction)
    }
}

fn hms(hours: &str, minutes: &str, seconds: &str, fraction: Option<&str>) -> f64 {
    let fraction = match fraction.filter(|f| !f.is_empty()) {
        Some(digits) => {
            let mut three: String = digits.chars().take(3).collect();
            while three.len() < 3 {
                three.push('0');
            }
            three.parse::<u32>().unwrap_or(0) as f64 / 1000.0
        }
        None => 0.0,
    };
    let whole = |digits: &str| digits.parse::<u128>().ok();
    let total = match (whole(hours), whole(minutes), whole(seconds)) {
        (Some(h), Some(m), Some(s)) => h
            .checked_mul(3600)
            .and_then(|h| h.checked_add(m * 60))
            .and_then(|t| t.checked_add(s))
            .map(|t| t as f64),
        _ => None,
    };
    // An hour count past u128 is not a subtitle; Python's arbitrary integer
    // would come out as the same huge float.
    let total = total.unwrap_or_else(|| {
        hours.parse::<f64>().unwrap_or(f64::INFINITY) * 3600.0
            + minutes.parse::<f64>().unwrap_or(0.0) * 60.0
            + seconds.parse::<f64>().unwrap_or(0.0)
    });
    total + fraction
}

/// The ASCII digits starting at byte `at`.
fn digits(text: &str, at: usize) -> usize {
    text.as_bytes()[at..]
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .count()
}

/// `\s*` from `at`: Python's whitespace, newlines included.
fn spaces(text: &str, at: usize) -> usize {
    let mut end = at;
    for c in text[at..].chars() {
        if !py::is_space(c) {
            break;
        }
        end += c.len_utf8();
    }
    end
}

fn byte(text: &str, at: usize) -> Option<u8> {
    text.as_bytes().get(at).copied()
}

/// `\d{1,n}` followed by a literal: the whole run, or no match.
fn whole_run(text: &str, at: usize, most: usize) -> Option<(&str, usize)> {
    let n = digits(text, at);
    (1..=most).contains(&n).then(|| (&text[at..at + n], at + n))
}

/// `\d{1,n}` with nothing after it in the pattern: as many as it may take.
fn greedy_run(text: &str, at: usize, most: usize) -> Option<(&str, usize)> {
    let n = digits(text, at).min(most);
    (n >= 1).then(|| (&text[at..at + n], at + n))
}

/// `(\d{1,3}):(\d{1,2}):(\d{1,2})(?:[,.](\d{1,3}))?` at `at`. `last` is the
/// pattern's last field (nothing after it); otherwise `\s*-->` must follow.
fn srt_time(text: &str, at: usize, last: bool) -> Option<(Stamp<'_>, usize)> {
    let (hours, at) = whole_run(text, at, 3)?;
    (byte(text, at)? == b':').then_some(())?;
    let (minutes, at) = whole_run(text, at + 1, 2)?;
    (byte(text, at)? == b':').then_some(())?;
    if last {
        let (seconds, at) = greedy_run(text, at + 1, 2)?;
        if matches!(byte(text, at), Some(b',' | b'.'))
            && let Some((fraction, end)) = greedy_run(text, at + 1, 3)
        {
            return Some((stamp(hours, minutes, seconds, Some(fraction)), end));
        }
        return Some((stamp(hours, minutes, seconds, None), at));
    }
    let (seconds, at) = whole_run(text, at + 1, 2)?;
    if matches!(byte(text, at), Some(b',' | b'.')) {
        // The fraction is not optional once its separator is there: without
        // it, `\s*-->` would have to match at the separator.
        let (fraction, end) = whole_run(text, at + 1, 3)?;
        return arrow(text, end).then(|| (stamp(hours, minutes, seconds, Some(fraction)), end));
    }
    arrow(text, at).then(|| (stamp(hours, minutes, seconds, None), at))
}

fn stamp<'a>(
    hours: &'a str,
    minutes: &'a str,
    seconds: &'a str,
    fraction: Option<&'a str>,
) -> Stamp<'a> {
    Stamp {
        hours,
        minutes,
        seconds,
        fraction,
    }
}

/// `\s*-->` at `at`.
fn arrow(text: &str, at: usize) -> bool {
    text[spaces(text, at)..].starts_with("-->")
}

/// `_SRT_TIMING` matched at `at`: both stamps and where the match ends.
fn srt_timing(text: &str, at: usize) -> Option<(Stamp<'_>, Stamp<'_>, usize)> {
    let at = spaces(text, at);
    let (start, at) = srt_time(text, at, false)?;
    let at = spaces(text, at) + 3;
    let at = spaces(text, at);
    let (end, at) = srt_time(text, at, true)?;
    Some((start, end, at))
}

/// `_SRT_TIMING.search(text)` with `re.MULTILINE`: at the start of any line.
fn srt_search(text: &str) -> bool {
    std::iter::once(0)
        .chain(text.match_indices('\n').map(|(at, _)| at + 1))
        .any(|at| srt_timing(text, at).is_some())
}

/// `(?:(\d{1,3}):)?(\d{1,2}):(\d{1,2})[.,](\d{1,3})`, the hours tried
/// first, as the optional group is greedy.
fn vtt_time(text: &str, at: usize, last: bool) -> Option<(Stamp<'_>, usize)> {
    fn rest<'a>(
        text: &'a str,
        last: bool,
        hours: &'a str,
        at: usize,
    ) -> Option<(Stamp<'a>, usize)> {
        let (minutes, at) = whole_run(text, at, 2)?;
        (byte(text, at)? == b':').then_some(())?;
        let (seconds, at) = whole_run(text, at + 1, 2)?;
        matches!(byte(text, at), Some(b'.' | b',')).then_some(())?;
        if last {
            let (fraction, end) = greedy_run(text, at + 1, 3)?;
            return Some((stamp_owned(text, hours, minutes, seconds, fraction), end));
        }
        let (fraction, end) = whole_run(text, at + 1, 3)?;
        arrow(text, end).then(|| (stamp_owned(text, hours, minutes, seconds, fraction), end))
    }
    if let Some((hours, after)) = whole_run(text, at, 3)
        && byte(text, after) == Some(b':')
        && let Some(found) = rest(text, last, hours, after + 1)
    {
        return Some(found);
    }
    rest(text, last, "", at)
}

fn stamp_owned<'a>(
    _text: &'a str,
    hours: &'a str,
    minutes: &'a str,
    seconds: &'a str,
    fraction: &'a str,
) -> Stamp<'a> {
    Stamp {
        hours: if hours.is_empty() { "0" } else { hours },
        minutes,
        seconds,
        fraction: Some(fraction),
    }
}

/// `_VTT_TIMING.match(line)`: both stamps and the cue settings after them.
fn vtt_timing(line: &str) -> Option<(Stamp<'_>, Stamp<'_>, &str)> {
    let at = spaces(line, 0);
    let (start, at) = vtt_time(line, at, false)?;
    let at = spaces(line, at) + 3;
    let at = spaces(line, at);
    let (end, at) = vtt_time(line, at, true)?;
    Some((start, end, &line[at..]))
}

/// `_ASS_STAMP`: `^\s*(\d+):(\d{1,2}):(\d{1,2})(?:\.(\d{1,3}))?\s*$`.
fn ass_seconds(value: &str) -> Option<f64> {
    let at = spaces(value, 0);
    let n = digits(value, at);
    (n >= 1).then_some(())?;
    let hours = &value[at..at + n];
    let at = at + n;
    (byte(value, at)? == b':').then_some(())?;
    let (minutes, at) = whole_run(value, at + 1, 2)?;
    (byte(value, at)? == b':').then_some(())?;
    let (seconds, mut at) = whole_run(value, at + 1, 2)?;
    let mut fraction = "0";
    if byte(value, at) == Some(b'.') {
        let (found, end) = whole_run(value, at + 1, 3)?;
        fraction = found;
        at = end;
    }
    (spaces(value, at) == value.len()).then_some(())?;
    // Centiseconds: two digits of the fraction, read as thousandths.
    let mut centis: String = fraction.chars().take(2).collect();
    while centis.len() < 2 {
        centis.push('0');
    }
    centis.push('0');
    Some(hms(hours, minutes, seconds, Some(&centis)))
}

// --------------------------------------------------------------------- SRT

fn parse_srt(lines: Vec<String>) -> Result<Document, SubtitleFormatError> {
    let mut cues = Vec::new();
    let mut reversed = 0;
    for (index, line) in lines.iter().enumerate() {
        let Some((start, end, _)) = srt_timing(line, 0) else {
            continue;
        };
        let (start, end) = (start.seconds(), end.seconds());
        if end > start {
            cues.push(Cue {
                start,
                end,
                line: index,
            });
        } else if end < start {
            reversed += 1;
        }
    }
    if cues.is_empty() {
        return Err(fault("the SRT file has no cue with a valid time"));
    }
    Ok(Document {
        format: "srt",
        lines,
        cues,
        ass_fields: None,
        reversed_cues: reversed,
    })
}

/// `HH:MM:SS,mmm`: the time rounded to the millisecond, half to even.
fn srt_stamp(seconds: f64, separator: char) -> String {
    let millis = super::pyfloat::round_i64(super::pyfloat::max(0.0, seconds) * 1000.0);
    let (h, rest) = (millis / 3_600_000, millis % 3_600_000);
    let (m, rest) = (rest / 60_000, rest % 60_000);
    let (s, ms) = (rest / 1000, rest % 1000);
    format!("{h:02}:{m:02}:{s:02}{separator}{ms:03}")
}

// ------------------------------------------------------------------ WebVTT

fn parse_vtt(lines: Vec<String>) -> Result<Document, SubtitleFormatError> {
    let mut cues = Vec::new();
    let mut reversed = 0;
    for (index, line) in lines.iter().enumerate() {
        let Some((start, end, _)) = vtt_timing(line) else {
            continue;
        };
        let (start, end) = (start.seconds(), end.seconds());
        if end > start {
            cues.push(Cue {
                start,
                end,
                line: index,
            });
        } else if end < start {
            reversed += 1;
        }
    }
    if cues.is_empty() {
        return Err(fault("the WebVTT file has no cue with a valid time"));
    }
    Ok(Document {
        format: "vtt",
        lines,
        cues,
        ass_fields: None,
        reversed_cues: reversed,
    })
}

// ----------------------------------------------------------------- ASS/SSA

fn parse_ass(lines: Vec<String>) -> Result<Document, SubtitleFormatError> {
    let mut format = "ssa";
    let mut fields: Option<(usize, usize, usize)> = None;
    let mut in_events = false;
    let mut cues = Vec::new();
    let mut reversed = 0;
    for (index, line) in lines.iter().enumerate() {
        let stripped = py::strip(line);
        let lower = stripped.to_lowercase();
        if lower.starts_with("scripttype:") && stripped.contains('+') {
            format = "ass";
        }
        if stripped.starts_with('[') {
            in_events = lower == "[events]";
            continue;
        }
        if !in_events {
            continue;
        }
        if lower.starts_with("format:") {
            let names: Vec<String> = stripped
                .split_once(':')
                .map_or("", |(_, rest)| rest)
                .split(',')
                .map(|name| py::strip(name).to_lowercase())
                .collect();
            let start = names.iter().position(|n| n == "start");
            let end = names.iter().position(|n| n == "end");
            if let (Some(start), Some(end)) = (start, end) {
                fields = Some((start, end, names.len()));
            }
            continue;
        }
        let Some((start_at, end_at, count)) = fields else {
            continue;
        };
        if !stripped.starts_with("Dialogue:") {
            continue;
        }
        let body = stripped.split_once(':').map_or("", |(_, rest)| rest);
        let parts: Vec<&str> = body.splitn(count.max(1), ',').collect();
        if parts.len() < count {
            continue;
        }
        let (start, end) = (ass_seconds(parts[start_at]), ass_seconds(parts[end_at]));
        match (start, end) {
            (Some(start), Some(end)) if end > start => cues.push(Cue {
                start,
                end,
                line: index,
            }),
            (Some(start), Some(end)) if end < start => reversed += 1,
            _ => {}
        }
    }
    if fields.is_none() {
        return Err(fault("the ASS/SSA file has no [Events] Format line"));
    }
    if cues.is_empty() {
        return Err(fault("the ASS/SSA file has no dialogue with a valid time"));
    }
    Ok(Document {
        format,
        lines,
        cues,
        ass_fields: fields,
        reversed_cues: reversed,
    })
}

/// `H:MM:SS.cc`.
fn ass_stamp(seconds: f64) -> String {
    let centis = super::pyfloat::round_i64(super::pyfloat::max(0.0, seconds) * 100.0);
    let (h, rest) = (centis / 360_000, centis % 360_000);
    let (m, rest) = (rest / 6000, rest % 6000);
    let (s, cs) = (rest / 100, rest % 100);
    format!("{h}:{m:02}:{s:02}.{cs:02}")
}

// ----------------------------------------------------------------- writing

fn rewrite(document: &Document, line: &str, start: f64, end: f64) -> String {
    match document.format {
        "srt" => {
            let rest = srt_timing(line, 0).map_or("", |(_, _, at)| &line[at..]);
            format!(
                "{} --> {}{rest}",
                srt_stamp(start, ','),
                srt_stamp(end, ',')
            )
        }
        "vtt" => {
            let settings = vtt_timing(line).map_or("", |(_, _, settings)| settings);
            format!(
                "{} --> {}{settings}",
                srt_stamp(start, '.'),
                srt_stamp(end, '.')
            )
        }
        _ => {
            let (start_at, end_at, count) = document.ass_fields.unwrap_or((1, 2, 10));
            let (prefix, body) = line.split_once(':').unwrap_or((line, ""));
            let trimmed = body.trim_start_matches(py::is_space);
            let leading = &body[..body.len() - trimmed.len()];
            let mut parts: Vec<String> = trimmed
                .splitn(count.max(1), ',')
                .map(str::to_string)
                .collect();
            if start_at < parts.len() {
                parts[start_at] = ass_stamp(start);
            }
            if end_at < parts.len() {
                parts[end_at] = ass_stamp(end);
            }
            format!("{prefix}:{leading}{}", parts.join(","))
        }
    }
}

/// Remove whole cues: the timing line and, for SRT/VTT, its block.
fn drop_cues(document: &Document, lines: &[String], dropped: &[usize]) -> Vec<String> {
    if matches!(document.format, "ass" | "ssa") {
        return lines
            .iter()
            .enumerate()
            .filter(|(index, _)| !dropped.contains(index))
            .map(|(_, line)| line.clone())
            .collect();
    }
    let mut keep = vec![true; lines.len()];
    for &index in dropped {
        // From the line before the timing (an SRT counter or a VTT
        // identifier, when there is one) to the next blank line.
        let mut begin = index;
        if index > 0
            && !py::strip(&lines[index - 1]).is_empty()
            && srt_timing(&lines[index - 1], 0).is_none()
        {
            begin = index - 1;
        }
        let mut stop = index + 1;
        while stop < lines.len() && !py::strip(&lines[stop]).is_empty() {
            stop += 1;
        }
        for flag in keep
            .iter_mut()
            .take((stop + 1).min(lines.len()))
            .skip(begin)
        {
            *flag = false;
        }
    }
    lines
        .iter()
        .zip(keep)
        .filter(|(_, keep)| *keep)
        .map(|(line, _)| line.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_field_of_a_pattern_takes_what_it_can() {
        // `_SRT_TIMING` has nothing after the end stamp: "0005" gives "000"
        // and leaves "5" to the rest of the line.
        let (_, end, at) = srt_timing("00:00:01,000 --> 00:00:02,0005 x", 0).unwrap();
        assert_eq!(end.fraction, Some("000"));
        assert_eq!(&"00:00:01,000 --> 00:00:02,0005 x"[at..], "5 x");
        // A start stamp's fraction is followed by `-->`: all or nothing.
        assert!(srt_timing("00:00:01,0001 --> 00:00:02,000", 0).is_none());
        assert!(srt_timing("1234:00:01,000 --> 00:00:02,000", 0).is_none());
    }

    #[test]
    fn vtt_tries_the_hours_first() {
        let (start, end, settings) = vtt_timing("01:02.500 --> 00:01:03.000 line:0").unwrap();
        assert_eq!(start.seconds(), 62.5);
        assert_eq!(end.seconds(), 63.0);
        assert_eq!(settings, " line:0");
    }

    #[test]
    fn ass_stamps() {
        assert_eq!(ass_seconds("0:00:01.5"), Some(1.5));
        assert_eq!(ass_seconds(" 1:02:03.456 "), Some(3723.45));
        assert_eq!(ass_seconds("0:00:01.5x"), None);
        assert_eq!(ass_stamp(3723.45), "1:02:03.45");
    }
}
