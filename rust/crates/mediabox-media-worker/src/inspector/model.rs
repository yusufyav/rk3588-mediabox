//! The normalized description of one playable source
//! (`media/inspector/model.py`).
//!
//! Nothing downstream of the inspector reads ffprobe output. Policy, ranking
//! and sessions read these types, so ffprobe's quirks — string numbers,
//! `"unknown"` sentinels, side data that only appears on frames — are
//! absorbed in exactly one place.

use serde_json::{Map, Value, json};

/// What the video actually signals, not what the filename claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HdrFormat {
    Sdr,
    Hdr10,
    Hdr10Plus,
    Hlg,
    DolbyVision,
    /// Colour metadata is absent or self-contradictory: deliberately distinct
    /// from SDR, because "it is SDR" and "we do not know" decide differently.
    Unknown,
}

impl HdrFormat {
    pub fn value(self) -> &'static str {
        match self {
            HdrFormat::Sdr => "SDR",
            HdrFormat::Hdr10 => "HDR10",
            HdrFormat::Hdr10Plus => "HDR10+",
            HdrFormat::Hlg => "HLG",
            HdrFormat::DolbyVision => "DolbyVision",
            HdrFormat::Unknown => "Unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ChromaSubsampling {
    Yuv420,
    Yuv422,
    Yuv444,
    Mono,
    Rgb,
    Unknown,
}

impl ChromaSubsampling {
    pub fn value(self) -> &'static str {
        match self {
            ChromaSubsampling::Yuv420 => "4:2:0",
            ChromaSubsampling::Yuv422 => "4:2:2",
            ChromaSubsampling::Yuv444 => "4:4:4",
            ChromaSubsampling::Mono => "mono",
            ChromaSubsampling::Rgb => "rgb",
            ChromaSubsampling::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorRange {
    Limited,
    Full,
    Unknown,
}

impl ColorRange {
    pub fn value(self) -> &'static str {
        match self {
            ColorRange::Limited => "limited",
            ColorRange::Full => "full",
            ColorRange::Unknown => "unknown",
        }
    }
}

fn pair(value: Option<(f64, f64)>) -> Value {
    value.map_or(Value::Null, |(x, y)| json!([x, y]))
}

/// SMPTE ST 2086 mastering display colour volume, in nits and CIE xy.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MasteringDisplay {
    pub red: Option<(f64, f64)>,
    pub green: Option<(f64, f64)>,
    pub blue: Option<(f64, f64)>,
    pub white_point: Option<(f64, f64)>,
    pub min_luminance: Option<f64>,
    pub max_luminance: Option<f64>,
}

impl MasteringDisplay {
    pub fn as_json(&self) -> Value {
        json!({
            "red": pair(self.red),
            "green": pair(self.green),
            "blue": pair(self.blue),
            "whitePoint": pair(self.white_point),
            "minLuminance": self.min_luminance,
            "maxLuminance": self.max_luminance,
        })
    }
}

/// The DOVI configuration record, as carried in the container.
///
/// `bl_signal_compatibility_id` decides whether a non-DV decoder can use the
/// base layer, and it — not the profile number — is what the policy keys on
/// wherever the profile leaves it open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DolbyVision {
    pub profile: Option<i64>,
    pub level: Option<i64>,
    pub bl_signal_compatibility_id: Option<i64>,
    pub rpu_present: Option<bool>,
    pub el_present: Option<bool>,
    pub bl_present: Option<bool>,
}

impl DolbyVision {
    pub fn as_json(&self) -> Value {
        json!({
            "profile": self.profile,
            "level": self.level,
            "blSignalCompatibilityId": self.bl_signal_compatibility_id,
            "rpuPresent": self.rpu_present,
            "elPresent": self.el_present,
            "blPresent": self.bl_present,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Container {
    pub format_name: Option<String>,
    pub format_long_name: Option<String>,
    pub duration_seconds: Option<f64>,
    pub bit_rate: Option<i64>,
    pub size_bytes: Option<i64>,
}

impl Container {
    pub fn as_json(&self) -> Value {
        json!({
            "format": self.format_name,
            "formatLongName": self.format_long_name,
            "durationSeconds": self.duration_seconds,
            "bitRate": self.bit_rate,
            "sizeBytes": self.size_bytes,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoTrack {
    pub stream_index: i64,
    pub codec: Option<String>,
    pub profile: Option<String>,
    pub level: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub fps: Option<f64>,
    pub pixel_format: Option<String>,
    pub bit_depth: Option<i64>,
    pub chroma: ChromaSubsampling,
    pub color_range: ColorRange,
    pub color_matrix: Option<String>,
    pub color_primaries: Option<String>,
    pub color_transfer: Option<String>,
    pub mastering_display: Option<MasteringDisplay>,
    pub max_cll: Option<i64>,
    pub max_fall: Option<i64>,
    pub hdr: HdrFormat,
    pub dolby_vision: Option<DolbyVision>,
    pub codec_tag: Option<String>,
    pub is_default: bool,
}

impl VideoTrack {
    pub fn as_json(&self) -> Value {
        json!({
            "streamIndex": self.stream_index,
            "codec": self.codec,
            "profile": self.profile,
            "level": self.level,
            "width": self.width,
            "height": self.height,
            "fps": self.fps,
            "pixelFormat": self.pixel_format,
            "bitDepth": self.bit_depth,
            "chroma": self.chroma.value(),
            "colorRange": self.color_range.value(),
            "colorMatrix": self.color_matrix,
            "colorPrimaries": self.color_primaries,
            "colorTransfer": self.color_transfer,
            "masteringDisplay": self.mastering_display.as_ref().map(MasteringDisplay::as_json),
            "maxCLL": self.max_cll,
            "maxFALL": self.max_fall,
            "hdr": self.hdr.value(),
            "dolbyVision": self.dolby_vision.as_ref().map(DolbyVision::as_json),
            "codecTag": self.codec_tag,
            "default": self.is_default,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioTrack {
    pub stream_index: i64,
    pub codec: Option<String>,
    pub profile: Option<String>,
    pub channels: Option<i64>,
    pub channel_layout: Option<String>,
    pub sample_rate: Option<i64>,
    pub bit_rate: Option<i64>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub is_default: bool,
    pub is_forced: bool,
    /// A commentary or an audio description: a track about the film rather
    /// than the film's own sound. Never chosen while its language has another.
    /// Not part of the track's JSON.
    pub is_commentary: bool,
    /// True only when an object-audio substream is actually signalled. `None`
    /// is "not determinable from this probe", never reported as "no Atmos".
    pub object_audio: Option<bool>,
    pub object_audio_source: Option<String>,
}

impl AudioTrack {
    pub fn as_json(&self) -> Value {
        json!({
            "streamIndex": self.stream_index,
            "codec": self.codec,
            "profile": self.profile,
            "channels": self.channels,
            "channelLayout": self.channel_layout,
            "sampleRate": self.sample_rate,
            "bitRate": self.bit_rate,
            "language": self.language,
            "title": self.title,
            "default": self.is_default,
            "forced": self.is_forced,
            "objectAudio": self.object_audio,
            "objectAudioSource": self.object_audio_source,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleTrack {
    pub stream_index: i64,
    pub codec: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub is_default: bool,
    pub is_forced: bool,
}

impl SubtitleTrack {
    pub fn as_json(&self) -> Value {
        json!({
            "streamIndex": self.stream_index,
            "codec": self.codec,
            "language": self.language,
            "title": self.title,
            "default": self.is_default,
            "forced": self.is_forced,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaInfo {
    pub source_url: String,
    pub container: Container,
    pub video: Vec<VideoTrack>,
    pub audio: Vec<AudioTrack>,
    pub subtitles: Vec<SubtitleTrack>,
    /// Everything the probe could not settle. Empty is the normal case.
    pub warnings: Vec<String>,
    pub probe_duration_seconds: Option<f64>,
}

impl MediaInfo {
    /// The default video track, else the first.
    pub fn primary_video(&self) -> Option<&VideoTrack> {
        self.video
            .iter()
            .find(|track| track.is_default)
            .or_else(|| self.video.first())
    }

    pub fn as_json(&self) -> Value {
        json!({
            "source": self.source_url,
            "container": self.container.as_json(),
            "video": self.video.iter().map(VideoTrack::as_json).collect::<Vec<_>>(),
            "audio": self.audio.iter().map(AudioTrack::as_json).collect::<Vec<_>>(),
            "subtitles": self.subtitles.iter().map(SubtitleTrack::as_json).collect::<Vec<_>>(),
            "warnings": self.warnings,
            "probeDurationSeconds": self.probe_duration_seconds,
        })
    }
}

/// Raw ffprobe output plus how it was obtained; parsing happens elsewhere.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeResult {
    pub format: Map<String, Value>,
    pub streams: Vec<Map<String, Value>>,
    pub frames: Vec<Map<String, Value>>,
    pub warnings: Vec<String>,
    pub duration_seconds: Option<f64>,
}
