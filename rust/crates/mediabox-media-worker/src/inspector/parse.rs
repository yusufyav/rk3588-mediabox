//! Raw ffprobe output into [`MediaInfo`] (`media/inspector/parse.py`).
//!
//! ffprobe reports numbers as strings, rationals as `"35400/50000"`, missing
//! values as `"unknown"` or `"N/A"`, and puts some of the most important
//! metadata on frames rather than streams. All of that is absorbed here.

use super::model::{
    AudioTrack, ChromaSubsampling, ColorRange, Container, DolbyVision, HdrFormat, MasteringDisplay,
    MediaInfo, ProbeResult, SubtitleTrack, VideoTrack,
};
use crate::py;
use serde_json::{Map, Value};

/// ffprobe's stand-ins for "there is no value here".
const UNSET: [&str; 6] = ["", "unknown", "N/A", "und", "unspecified", "reserved"];

pub const SIDE_DATA_MASTERING: &str = "Mastering display metadata";
pub const SIDE_DATA_CONTENT_LIGHT: &str = "Content light level metadata";
pub const SIDE_DATA_HDR10_PLUS: &str = "HDR Dynamic Metadata SMPTE2094-40 (HDR10+)";
pub const SIDE_DATA_DOVI: &str = "DOVI configuration record";

/// Pixel formats say both depth and subsampling; ffprobe has no field for
/// either.
const CHROMA_MARKERS: [(&str, ChromaSubsampling); 5] = [
    ("444", ChromaSubsampling::Yuv444),
    ("422", ChromaSubsampling::Yuv422),
    ("440", ChromaSubsampling::Yuv422),
    ("420", ChromaSubsampling::Yuv420),
    ("411", ChromaSubsampling::Yuv420),
];

const PQ_TRANSFERS: [&str; 2] = ["smpte2084", "smpte st 2084"];
const HLG_TRANSFERS: [&str; 2] = ["arib-std-b67", "hlg"];
const WIDE_PRIMARIES: [&str; 5] = ["bt2020", "bt2020nc", "bt2020c", "bt2020-10", "bt2020-12"];

/// Codec profiles that carry object audio. Nothing else is Atmos: a filename
/// is not evidence, and a channel count would call every 7.1 track one.
const OBJECT_AUDIO_PROFILES: [(&str, &str); 4] = [
    ("dolby digital plus + dolby atmos", "eac3-joc"),
    ("dolby truehd + dolby atmos", "truehd-atmos"),
    ("dts-hd ma + dts:x", "dtsx"),
    ("dts-hd ma + dts:x imax", "dtsx-imax"),
];

/// Words a commentary track's title carries when the muxer did not set the
/// disposition flag.
const COMMENTARY_WORDS: [&str; 6] = [
    "commentary",
    "kommentar",
    "commento",
    "commentaire",
    "comentario",
    "yorum",
];

fn text(value: Option<&Value>) -> Option<String> {
    let Some(Value::String(raw)) = value else {
        return None;
    };
    let cleaned = py::strip(raw);
    (!UNSET.contains(&cleaned)).then(|| cleaned.to_string())
}

/// `_int`: integers as they are, floats truncated, strings through `int()`
/// and then `float()`; anything else, booleans included, is `None`.
fn int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64().or_else(|| {
            let float = number.as_f64()?;
            (float.is_finite() && float.abs() < 9.2e18).then_some(float.trunc() as i64)
        }),
        Value::String(raw) => py::parse_int(raw).or_else(|| {
            let float = py::parse_float(raw)?;
            // `int(float("inf"))` raises OverflowError in the reference and
            // `int(float("nan"))` ValueError; neither is a number here.
            (float.is_finite() && float.abs() < 9.2e18).then_some(float.trunc() as i64)
        }),
        _ => None,
    }
}

fn float(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64(),
        Value::String(raw) => py::parse_float(raw),
        _ => None,
    }
}

/// `"a/b"` rationals; a zero denominator means unset.
fn rational(value: Option<&Value>) -> Option<f64> {
    if let Some(Value::Number(number)) = value {
        return number.as_f64();
    }
    py::parse_fraction(&text(value)?)
}

fn flag(disposition: Option<&Value>, key: &str) -> bool {
    matches!(disposition, Some(Value::Object(map)) if map.get(key).is_some_and(py::truthy))
}

fn capitalize(key: &str) -> String {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) => first
            .to_uppercase()
            .chain(chars.flat_map(char::to_lowercase))
            .collect(),
        None => String::new(),
    }
}

/// A tag by its name as written, upper-cased or capitalised: the first
/// spelling present decides, even when its value is unset.
fn tag(stream: &Map<String, Value>, key: &str) -> Option<String> {
    let Some(Value::Object(tags)) = stream.get("tags") else {
        return None;
    };
    for candidate in [key.to_string(), key.to_uppercase(), capitalize(key)] {
        if let Some(value) = tags.get(&candidate) {
            return text(Some(value));
        }
    }
    None
}

/// `[0][0][0][0]` is ffprobe's "no four-character code".
fn codec_tag(stream: &Map<String, Value>) -> Option<String> {
    text(stream.get("codec_tag_string")).filter(|tag| !tag.starts_with("[0]"))
}

fn bit_depth(stream: &Map<String, Value>, pixel_format: Option<&str>) -> Option<i64> {
    if let Some(explicit) = int(stream.get("bits_per_raw_sample"))
        && explicit != 0
        && (1..=16).contains(&explicit)
    {
        return Some(explicit);
    }
    let pixel_format = pixel_format.filter(|format| !format.is_empty())?;
    for depth in [16, 14, 12, 10, 9] {
        if pixel_format.contains(&format!("p{depth}")) || pixel_format.ends_with(&depth.to_string())
        {
            return Some(depth);
        }
    }
    if ["yuv", "gbr", "rgb", "bgr", "gray", "nv"]
        .iter()
        .any(|prefix| pixel_format.starts_with(prefix))
    {
        return Some(8);
    }
    None
}

fn chroma(pixel_format: Option<&str>) -> ChromaSubsampling {
    let Some(pixel_format) = pixel_format.filter(|format| !format.is_empty()) else {
        return ChromaSubsampling::Unknown;
    };
    let lowered = pixel_format.to_lowercase();
    if lowered.starts_with("gray") {
        return ChromaSubsampling::Mono;
    }
    if ["rgb", "bgr", "gbr"]
        .iter()
        .any(|prefix| lowered.starts_with(prefix))
    {
        return ChromaSubsampling::Rgb;
    }
    if let Some((_, value)) = CHROMA_MARKERS
        .iter()
        .find(|(marker, _)| lowered.contains(marker))
    {
        return *value;
    }
    if ["nv12", "nv21", "nv15"]
        .iter()
        .any(|prefix| lowered.starts_with(prefix))
    {
        return ChromaSubsampling::Yuv420;
    }
    if ["nv16", "nv20", "nv24"]
        .iter()
        .any(|prefix| lowered.starts_with(prefix))
    {
        return ChromaSubsampling::Yuv422;
    }
    ChromaSubsampling::Unknown
}

fn color_range(value: Option<&Value>) -> ColorRange {
    match text(value).unwrap_or_default().to_lowercase().as_str() {
        "tv" | "limited" | "mpeg" => ColorRange::Limited,
        "pc" | "full" | "jpeg" => ColorRange::Full,
        _ => ColorRange::Unknown,
    }
}

fn side_data(container: &Map<String, Value>) -> Vec<&Map<String, Value>> {
    match container.get("side_data_list") {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_object).collect(),
        _ => Vec::new(),
    }
}

fn mastering_display(entry: &Map<String, Value>) -> MasteringDisplay {
    let pair = |prefix: &str| -> Option<(f64, f64)> {
        let x = rational(entry.get(&format!("{prefix}_x")))?;
        let y = rational(entry.get(&format!("{prefix}_y")))?;
        Some((x, y))
    };
    MasteringDisplay {
        red: pair("red"),
        green: pair("green"),
        blue: pair("blue"),
        white_point: pair("white_point"),
        min_luminance: rational(entry.get("min_luminance")),
        max_luminance: rational(entry.get("max_luminance")),
    }
}

fn dolby_vision(entry: &Map<String, Value>) -> DolbyVision {
    let bit = |key: &str| int(entry.get(key)).map(|value| value != 0);
    DolbyVision {
        profile: int(entry.get("dv_profile")),
        level: int(entry.get("dv_level")),
        bl_signal_compatibility_id: int(entry.get("dv_bl_signal_compatibility_id")),
        rpu_present: bit("rpu_present_flag"),
        el_present: bit("el_present_flag"),
        bl_present: bit("bl_present_flag"),
    }
}

/// What the video signals, and what about it was contradictory.
///
/// Dolby Vision outranks everything else because a DV stream's own transfer
/// characteristics describe the base layer, not the presentation. After that
/// the transfer function decides: it is the only field that changes how a
/// decoder must interpret the samples.
pub fn classify_hdr(
    transfer: Option<&str>,
    primaries: Option<&str>,
    dolby_vision: Option<&DolbyVision>,
    hdr10_plus: bool,
    bit_depth: Option<i64>,
    mastering: Option<&MasteringDisplay>,
) -> (HdrFormat, Vec<String>) {
    let mut notes = Vec::new();
    let transfer = transfer
        .map(str::to_lowercase)
        .filter(|value| !value.is_empty());
    let primaries = primaries
        .map(str::to_lowercase)
        .filter(|value| !value.is_empty());
    let wide = primaries
        .as_deref()
        .is_some_and(|value| WIDE_PRIMARIES.contains(&value));

    if dolby_vision.is_some_and(|dv| dv.profile.is_some()) {
        return (HdrFormat::DolbyVision, notes);
    }

    if transfer
        .as_deref()
        .is_some_and(|value| PQ_TRANSFERS.contains(&value))
    {
        if let Some(depth) = bit_depth
            && depth < 10
        {
            notes.push(format!(
                "PQ transfer signalled on an {depth}-bit stream, which PQ does not define"
            ));
        }
        if let Some(primaries) = &primaries
            && !wide
        {
            notes.push(format!(
                "PQ transfer with {primaries} primaries; HDR10 expects BT.2020 primaries"
            ));
        }
        if hdr10_plus {
            return (HdrFormat::Hdr10Plus, notes);
        }
        if mastering.is_none() {
            notes.push("PQ transfer without ST 2086 mastering display metadata".into());
        }
        return (HdrFormat::Hdr10, notes);
    }

    if transfer
        .as_deref()
        .is_some_and(|value| HLG_TRANSFERS.contains(&value))
    {
        if let Some(primaries) = &primaries
            && !wide
        {
            notes.push(format!(
                "HLG transfer with {primaries} primaries; HLG expects BT.2020"
            ));
        }
        return (HdrFormat::Hlg, notes);
    }

    if hdr10_plus {
        notes.push("HDR10+ dynamic metadata present without a PQ transfer function".into());
        return (HdrFormat::Unknown, notes);
    }

    let Some(transfer) = transfer else {
        if mastering.is_some() {
            // ST 2086 is only defined for PQ mastering, so it is evidence —
            // but evidence is not a signalled transfer function, and a
            // display told nothing switches to nothing.
            notes.push(
                "ST 2086 mastering display metadata present without a signalled transfer function; \
                 the stream does not say it is PQ"
                    .into(),
            );
            return (HdrFormat::Unknown, notes);
        }
        if wide || bit_depth.is_some_and(|depth| depth >= 10) {
            notes.push(
                "no transfer characteristics signalled on a wide-gamut or 10-bit stream".into(),
            );
            return (HdrFormat::Unknown, notes);
        }
        return (HdrFormat::Sdr, notes);
    };

    if wide && ["bt709", "bt470bg", "smpte170m"].contains(&transfer.as_str()) {
        notes.push(format!(
            "BT.2020 primaries with an SDR transfer ({transfer}); colour metadata is inconsistent"
        ));
        return (HdrFormat::Unknown, notes);
    }

    (HdrFormat::Sdr, notes)
}

fn video_track(
    stream: &Map<String, Value>,
    frames: &[Map<String, Value>],
    warnings: &mut Vec<String>,
) -> VideoTrack {
    let pixel_format = text(stream.get("pix_fmt"));
    let depth = bit_depth(stream, pixel_format.as_deref());

    let mut mastering: Option<MasteringDisplay> = None;
    let mut max_cll: Option<i64> = None;
    let mut max_fall: Option<i64> = None;
    let mut dv: Option<DolbyVision> = None;
    let mut hdr10_plus = false;

    // Stream-level side data carries the DOVI record; frame-level side data
    // the mastering display, content light level and HDR10+.
    for entry in side_data(stream) {
        match entry.get("side_data_type").and_then(Value::as_str) {
            Some(SIDE_DATA_DOVI) => dv = Some(dolby_vision(entry)),
            Some(SIDE_DATA_MASTERING) => mastering = Some(mastering_display(entry)),
            Some(SIDE_DATA_CONTENT_LIGHT) => {
                max_cll = int(entry.get("max_content"));
                max_fall = int(entry.get("max_average"));
            }
            Some(SIDE_DATA_HDR10_PLUS) => hdr10_plus = true,
            _ => {}
        }
    }
    for frame in frames {
        for entry in side_data(frame) {
            match entry.get("side_data_type").and_then(Value::as_str) {
                Some(SIDE_DATA_MASTERING) if mastering.is_none() => {
                    mastering = Some(mastering_display(entry))
                }
                Some(SIDE_DATA_CONTENT_LIGHT) if max_cll.is_none() => {
                    max_cll = int(entry.get("max_content"));
                    max_fall = int(entry.get("max_average"));
                }
                Some(SIDE_DATA_HDR10_PLUS) => hdr10_plus = true,
                Some(SIDE_DATA_DOVI) if dv.is_none() => dv = Some(dolby_vision(entry)),
                _ => {}
            }
        }
    }

    let tag = codec_tag(stream);
    if dv.is_none()
        && let Some(tag) = &tag
        && ["dvh1", "dvhe", "dav1"].contains(&tag.to_lowercase().as_str())
    {
        // The container says Dolby Vision but the record is missing: exactly
        // where guessing is dangerous, so it is a DV stream of unknown profile.
        dv = Some(DolbyVision::default());
        warnings.push(format!(
            "codec tag {tag} signals Dolby Vision but no configuration record was found"
        ));
    }

    let transfer = text(stream.get("color_transfer"));
    let primaries = text(stream.get("color_primaries"));
    let (hdr, notes) = classify_hdr(
        transfer.as_deref(),
        primaries.as_deref(),
        dv.as_ref(),
        hdr10_plus,
        depth,
        mastering.as_ref(),
    );
    warnings.extend(notes);

    VideoTrack {
        stream_index: int(stream.get("index")).unwrap_or(0),
        codec: text(stream.get("codec_name")),
        profile: text(stream.get("profile")),
        level: int(stream.get("level")),
        width: int(stream.get("width")),
        height: int(stream.get("height")),
        fps: rational(stream.get("r_frame_rate")),
        chroma: chroma(pixel_format.as_deref()),
        pixel_format,
        bit_depth: depth,
        color_range: color_range(stream.get("color_range")),
        color_matrix: text(stream.get("color_space")),
        color_primaries: primaries,
        color_transfer: transfer,
        mastering_display: mastering,
        max_cll,
        max_fall,
        hdr,
        dolby_vision: dv,
        codec_tag: tag,
        is_default: flag(stream.get("disposition"), "default"),
    }
}

fn is_commentary(stream: &Map<String, Value>) -> bool {
    let disposition = stream.get("disposition");
    let flagged = ["comment", "visual_impaired", "descriptions"]
        .iter()
        .any(|key| flag(disposition, key));
    let title = tag(stream, "title").unwrap_or_default().to_lowercase();
    flagged || COMMENTARY_WORDS.iter().any(|word| title.contains(word))
}

fn audio_track(stream: &Map<String, Value>) -> AudioTrack {
    let profile = text(stream.get("profile"));
    let codec = text(stream.get("codec_name"));
    let mut object_audio = None;
    let mut object_source = None;
    if let Some(profile) = &profile {
        let lowered = profile.to_lowercase();
        if OBJECT_AUDIO_PROFILES
            .iter()
            .any(|(name, _)| *name == lowered)
        {
            object_audio = Some(true);
            object_source = Some(format!("codec profile: {profile}"));
        }
    }
    if object_audio.is_none()
        && codec
            .as_deref()
            .is_some_and(|codec| ["truehd", "eac3", "dts"].contains(&codec))
    {
        // These codecs can carry objects and ffprobe only reports it when it
        // parsed the substream. Unknown stays unknown.
        object_source = Some("not determinable from a header-only probe".into());
    }
    let bit_rate = int(stream.get("bit_rate"))
        .filter(|rate| *rate != 0)
        .or_else(|| int(tag(stream, "BPS").map(Value::String).as_ref()));

    AudioTrack {
        stream_index: int(stream.get("index")).unwrap_or(0),
        codec,
        profile,
        channels: int(stream.get("channels")),
        channel_layout: text(stream.get("channel_layout")),
        sample_rate: int(stream.get("sample_rate")),
        bit_rate,
        language: tag(stream, "language"),
        title: tag(stream, "title"),
        is_default: flag(stream.get("disposition"), "default"),
        is_forced: flag(stream.get("disposition"), "forced"),
        is_commentary: is_commentary(stream),
        object_audio,
        object_audio_source: object_source,
    }
}

fn subtitle_track(stream: &Map<String, Value>) -> SubtitleTrack {
    SubtitleTrack {
        stream_index: int(stream.get("index")).unwrap_or(0),
        codec: text(stream.get("codec_name")),
        language: tag(stream, "language"),
        title: tag(stream, "title"),
        is_default: flag(stream.get("disposition"), "default"),
        is_forced: flag(stream.get("disposition"), "forced"),
    }
}

pub fn build_media_info(source_url: &str, result: &ProbeResult) -> MediaInfo {
    let mut warnings = result.warnings.clone();
    let container = Container {
        format_name: text(result.format.get("format_name")),
        format_long_name: text(result.format.get("format_long_name")),
        duration_seconds: float(result.format.get("duration")),
        bit_rate: int(result.format.get("bit_rate")),
        size_bytes: int(result.format.get("size")),
    };

    let mut video = Vec::new();
    let mut audio = Vec::new();
    let mut subtitles = Vec::new();
    for stream in &result.streams {
        match stream.get("codec_type").and_then(Value::as_str) {
            Some("video") => {
                let cover = text(stream.get("codec_name"))
                    .is_some_and(|codec| ["mjpeg", "png", "bmp", "gif"].contains(&codec.as_str()))
                    && flag(stream.get("disposition"), "attached_pic");
                if cover {
                    continue;
                }
                // Frame side data belongs to the first video track only.
                let frames: &[Map<String, Value>] = if video.is_empty() {
                    &result.frames
                } else {
                    &[]
                };
                video.push(video_track(stream, frames, &mut warnings));
            }
            Some("audio") => audio.push(audio_track(stream)),
            Some("subtitle") => subtitles.push(subtitle_track(stream)),
            _ => {}
        }
    }

    if video.is_empty() {
        warnings.push("the source has no video track".into());
    }
    if audio.is_empty() {
        warnings.push("the source has no audio track".into());
    }

    // The same inconsistency can be reported once per probe pass; keep the
    // first of each, in order.
    let mut unique: Vec<String> = Vec::with_capacity(warnings.len());
    for warning in warnings {
        if !unique.contains(&warning) {
            unique.push(warning);
        }
    }

    MediaInfo {
        source_url: source_url.to_string(),
        container,
        video,
        audio,
        subtitles,
        warnings: unique,
        probe_duration_seconds: result.duration_seconds,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_convert_as_the_reference_converts_them() {
        assert_eq!(int(Some(&json!("12"))), Some(12));
        assert_eq!(int(Some(&json!("12.9"))), Some(12));
        assert_eq!(int(Some(&json!(12.9))), Some(12));
        assert_eq!(int(Some(&json!(true))), None);
        assert_eq!(int(Some(&json!("inf"))), None);
        assert_eq!(int(Some(&json!("many"))), None);
        assert_eq!(float(Some(&json!(false))), None);
        assert_eq!(rational(Some(&json!(30))), Some(30.0));
        assert_eq!(rational(Some(&json!("N/A"))), None);
        assert_eq!(text(Some(&json!(" und "))), None);
        assert_eq!(text(Some(&json!(5))), None);
    }

    #[test]
    fn a_tag_spelling_that_is_present_decides_even_when_unset() {
        let stream = json!({"tags": {"language": "und", "LANGUAGE": "eng"}});
        assert_eq!(tag(stream.as_object().unwrap(), "language"), None);
        let stream = json!({"tags": {"Language": "tur"}});
        assert_eq!(
            tag(stream.as_object().unwrap(), "language").as_deref(),
            Some("tur")
        );
        let stream = json!({"tags": {"BPS": "640000"}});
        assert_eq!(
            tag(stream.as_object().unwrap(), "BPS").as_deref(),
            Some("640000")
        );
    }

    #[test]
    fn bit_depth_and_chroma_come_from_the_pixel_format() {
        let empty = Map::new();
        assert_eq!(bit_depth(&empty, Some("yuv420p10le")), Some(10));
        assert_eq!(bit_depth(&empty, Some("yuv420p")), Some(8));
        assert_eq!(bit_depth(&empty, Some("p010le")), None);
        assert_eq!(bit_depth(&empty, Some("nv15")), Some(8));
        assert_eq!(chroma(Some("nv15")), ChromaSubsampling::Yuv420);
        assert_eq!(chroma(Some("yuv440p")), ChromaSubsampling::Yuv422);
        assert_eq!(chroma(Some("gbrp10le")), ChromaSubsampling::Rgb);
        assert_eq!(chroma(Some("gray")), ChromaSubsampling::Mono);
        assert_eq!(chroma(None), ChromaSubsampling::Unknown);
        let explicit = json!({"bits_per_raw_sample": "12"});
        assert_eq!(
            bit_depth(explicit.as_object().unwrap(), Some("yuv420p")),
            Some(12)
        );
    }
}
