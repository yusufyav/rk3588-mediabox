//! ffprobe-shaped fixtures (`media/tests/fixtures.py`), field for field.
//!
//! The hard cases — Dolby Vision 5/7/8 with each compatibility id, HDR10+,
//! self-contradicting colour metadata — are written as the JSON ffprobe
//! produces for them, so the policy is tested against the real shape.

#![allow(dead_code)]

use mediabox_media_worker::inspector::{MediaInfo, ProbeResult, build_media_info};
use serde_json::{Map, Value, json};

pub fn disposition(flags: &[(&str, i64)]) -> Value {
    let mut base = json!({"default": 0, "dub": 0, "original": 0, "comment": 0, "forced": 0, "attached_pic": 0});
    for (key, value) in flags {
        base[*key] = json!(value);
    }
    base
}

pub struct VideoStream {
    pub index: i64,
    pub codec_name: &'static str,
    pub profile: Option<&'static str>,
    pub width: i64,
    pub height: i64,
    pub pix_fmt: &'static str,
    pub color_primaries: Option<&'static str>,
    pub color_transfer: Option<&'static str>,
    pub color_space: Option<&'static str>,
    pub color_range: Option<&'static str>,
    pub r_frame_rate: &'static str,
    pub level: i64,
    pub codec_tag_string: &'static str,
    pub side_data_list: Vec<Value>,
    pub default: i64,
}

impl Default for VideoStream {
    fn default() -> Self {
        Self {
            index: 0,
            codec_name: "hevc",
            profile: Some("Main 10"),
            width: 3840,
            height: 2160,
            pix_fmt: "yuv420p10le",
            color_primaries: Some("bt2020"),
            color_transfer: Some("smpte2084"),
            color_space: Some("bt2020nc"),
            color_range: Some("tv"),
            r_frame_rate: "24000/1001",
            level: 150,
            codec_tag_string: "[0][0][0][0]",
            side_data_list: Vec::new(),
            default: 1,
        }
    }
}

impl VideoStream {
    pub fn build(self) -> Value {
        let mut stream = json!({
            "index": self.index,
            "codec_name": self.codec_name,
            "codec_type": "video",
            "codec_tag_string": self.codec_tag_string,
            "width": self.width,
            "height": self.height,
            "pix_fmt": self.pix_fmt,
            "level": self.level,
            "r_frame_rate": self.r_frame_rate,
            "disposition": disposition(&[("default", self.default)]),
        });
        for (key, value) in [
            ("profile", self.profile),
            ("color_primaries", self.color_primaries),
            ("color_transfer", self.color_transfer),
            ("color_space", self.color_space),
            ("color_range", self.color_range),
        ] {
            if let Some(value) = value {
                stream[key] = json!(value);
            }
        }
        if !self.side_data_list.is_empty() {
            stream["side_data_list"] = json!(self.side_data_list);
        }
        stream
    }
}

pub fn video_stream() -> Value {
    VideoStream::default().build()
}

pub struct AudioStream {
    pub index: i64,
    pub codec_name: &'static str,
    pub profile: Option<&'static str>,
    pub channels: i64,
    pub channel_layout: &'static str,
    pub sample_rate: i64,
    pub bit_rate: Option<i64>,
    pub language: Option<&'static str>,
    pub default: i64,
    pub title: Option<&'static str>,
}

impl Default for AudioStream {
    fn default() -> Self {
        Self {
            index: 1,
            codec_name: "ac3",
            profile: None,
            channels: 6,
            channel_layout: "5.1(side)",
            sample_rate: 48000,
            bit_rate: Some(640000),
            language: Some("eng"),
            default: 1,
            title: None,
        }
    }
}

impl AudioStream {
    pub fn build(self) -> Value {
        let mut stream = json!({
            "index": self.index,
            "codec_name": self.codec_name,
            "codec_type": "audio",
            "channels": self.channels,
            "channel_layout": self.channel_layout,
            "sample_rate": self.sample_rate.to_string(),
            "disposition": disposition(&[("default", self.default)]),
        });
        if let Some(profile) = self.profile {
            stream["profile"] = json!(profile);
        }
        if let Some(bit_rate) = self.bit_rate {
            stream["bit_rate"] = json!(bit_rate.to_string());
        }
        let mut tags = Map::new();
        if let Some(language) = self.language.filter(|l| !l.is_empty()) {
            tags.insert("language".into(), json!(language));
        }
        if let Some(title) = self.title.filter(|t| !t.is_empty()) {
            tags.insert("title".into(), json!(title));
        }
        if !tags.is_empty() {
            stream["tags"] = Value::Object(tags);
        }
        stream
    }
}

pub fn audio_stream() -> Value {
    AudioStream::default().build()
}

pub fn subtitle_stream(
    index: i64,
    codec_name: &str,
    language: &str,
    forced: i64,
    default: i64,
) -> Value {
    json!({
        "index": index,
        "codec_name": codec_name,
        "codec_type": "subtitle",
        "disposition": disposition(&[("default", default), ("forced", forced)]),
        "tags": {"language": language},
    })
}

pub fn mastering_display() -> Value {
    json!({
        "side_data_type": "Mastering display metadata",
        "red_x": "35400/50000",
        "red_y": "14600/50000",
        "green_x": "8500/50000",
        "green_y": "39850/50000",
        "blue_x": "6550/50000",
        "blue_y": "2300/50000",
        "white_point_x": "15635/50000",
        "white_point_y": "16450/50000",
        "min_luminance": "50/10000",
        "max_luminance": "10000000/10000",
    })
}

pub fn content_light() -> Value {
    json!({"side_data_type": "Content light level metadata", "max_content": 1000, "max_average": 400})
}

pub fn hdr10_plus() -> Value {
    json!({"side_data_type": "HDR Dynamic Metadata SMPTE2094-40 (HDR10+)"})
}

pub fn dovi(profile: i64, compatibility_id: i64, el: i64, bl: i64) -> Value {
    json!({
        "side_data_type": "DOVI configuration record",
        "dv_version_major": 1,
        "dv_version_minor": 0,
        "dv_profile": profile,
        "dv_level": 6,
        "rpu_present_flag": 1,
        "el_present_flag": el,
        "bl_present_flag": bl,
        "dv_bl_signal_compatibility_id": compatibility_id,
    })
}

/// `frames=[{"side_data_list": [...]}]`.
pub fn frame(side_data: Vec<Value>) -> Value {
    json!({"side_data_list": side_data})
}

pub struct Probe {
    pub source: &'static str,
    pub format_name: &'static str,
    pub duration: &'static str,
    pub bit_rate: &'static str,
    pub size: &'static str,
    pub frames: Vec<Value>,
    pub warnings: Vec<String>,
}

impl Default for Probe {
    fn default() -> Self {
        Self {
            source: "https://example.invalid/title.mkv",
            format_name: "matroska,webm",
            duration: "6343.520000",
            bit_rate: "15236005",
            size: "12081238172",
            frames: Vec::new(),
            warnings: Vec::new(),
        }
    }
}

fn objects(values: Vec<Value>) -> Vec<Map<String, Value>> {
    values
        .into_iter()
        .map(|value| value.as_object().cloned().expect("an object"))
        .collect()
}

pub fn probe_result(streams: Vec<Value>, probe: &Probe) -> ProbeResult {
    ProbeResult {
        format: json!({
            "format_name": probe.format_name,
            "format_long_name": "Matroska / WebM",
            "duration": probe.duration,
            "bit_rate": probe.bit_rate,
            "size": probe.size,
        })
        .as_object()
        .cloned()
        .expect("an object"),
        streams: objects(streams),
        frames: objects(probe.frames.clone()),
        warnings: probe.warnings.clone(),
        duration_seconds: Some(0.1),
    }
}

pub fn media_with(streams: Vec<Value>, probe: Probe) -> MediaInfo {
    build_media_info(probe.source, &probe_result(streams, &probe))
}

pub fn media(streams: Vec<Value>) -> MediaInfo {
    media_with(streams, Probe::default())
}

pub fn hdr_frames() -> Vec<Value> {
    vec![frame(vec![mastering_display(), content_light()])]
}

// ----------------------------------------------------------------- named sources

/// The canonical appliance asset: 4K HEVC Main10 HDR10 with E-AC-3 5.1.
pub fn hdr10_hevc_eac3() -> MediaInfo {
    media_with(
        vec![
            video_stream(),
            AudioStream {
                codec_name: "eac3",
                bit_rate: Some(640000),
                ..Default::default()
            }
            .build(),
        ],
        Probe {
            frames: hdr_frames(),
            ..Default::default()
        },
    )
}

pub fn hdr10_hevc_truehd_atmos() -> MediaInfo {
    media_with(
        vec![
            video_stream(),
            AudioStream {
                codec_name: "truehd",
                profile: Some("Dolby TrueHD + Dolby Atmos"),
                channels: 8,
                channel_layout: "7.1",
                bit_rate: Some(4000000),
                ..Default::default()
            }
            .build(),
        ],
        Probe {
            frames: hdr_frames(),
            ..Default::default()
        },
    )
}

pub fn hdr10_hevc_truehd_and_ac3() -> MediaInfo {
    media_with(
        vec![
            video_stream(),
            AudioStream {
                index: 1,
                codec_name: "truehd",
                profile: Some("Dolby TrueHD + Dolby Atmos"),
                channels: 8,
                channel_layout: "7.1",
                bit_rate: Some(4000000),
                default: 1,
                ..Default::default()
            }
            .build(),
            AudioStream {
                index: 2,
                codec_name: "ac3",
                channels: 6,
                bit_rate: Some(640000),
                default: 0,
                ..Default::default()
            }
            .build(),
        ],
        Probe {
            frames: hdr_frames(),
            ..Default::default()
        },
    )
}

pub fn sdr_h264_aac() -> MediaInfo {
    media_with(
        vec![
            VideoStream {
                codec_name: "h264",
                profile: Some("High"),
                width: 1920,
                height: 1080,
                pix_fmt: "yuv420p",
                color_primaries: Some("bt709"),
                color_transfer: Some("bt709"),
                color_space: Some("bt709"),
                r_frame_rate: "24000/1001",
                ..Default::default()
            }
            .build(),
            AudioStream {
                codec_name: "aac",
                profile: Some("LC"),
                channels: 2,
                channel_layout: "stereo",
                bit_rate: Some(128000),
                ..Default::default()
            }
            .build(),
        ],
        Probe {
            format_name: "mov,mp4,m4a,3gp,3g2,mj2",
            bit_rate: "4500000",
            ..Default::default()
        },
    )
}

pub fn hdr10_plus_hevc_ac3() -> MediaInfo {
    media_with(
        vec![
            video_stream(),
            AudioStream {
                codec_name: "ac3",
                ..Default::default()
            }
            .build(),
        ],
        Probe {
            frames: vec![frame(vec![
                mastering_display(),
                content_light(),
                hdr10_plus(),
            ])],
            ..Default::default()
        },
    )
}

pub fn hlg_hevc_aac() -> MediaInfo {
    media(vec![
        VideoStream {
            color_transfer: Some("arib-std-b67"),
            ..Default::default()
        }
        .build(),
        AudioStream {
            codec_name: "aac",
            profile: Some("LC"),
            channels: 2,
            channel_layout: "stereo",
            ..Default::default()
        }
        .build(),
    ])
}

pub fn dolby_vision_profile5() -> MediaInfo {
    media(vec![
        VideoStream {
            codec_tag_string: "dvhe",
            side_data_list: vec![dovi(5, 0, 0, 1)],
            ..Default::default()
        }
        .build(),
        AudioStream {
            codec_name: "eac3",
            ..Default::default()
        }
        .build(),
    ])
}

pub fn dolby_vision_profile7() -> MediaInfo {
    media_with(
        vec![
            VideoStream {
                side_data_list: vec![dovi(7, 0, 1, 1)],
                ..Default::default()
            }
            .build(),
            AudioStream {
                codec_name: "truehd",
                profile: Some("Dolby TrueHD + Dolby Atmos"),
                channels: 8,
                ..Default::default()
            }
            .build(),
        ],
        Probe {
            frames: hdr_frames(),
            ..Default::default()
        },
    )
}

pub fn dolby_vision_profile8(compatibility_id: i64) -> MediaInfo {
    media_with(
        vec![
            VideoStream {
                side_data_list: vec![dovi(8, compatibility_id, 0, 1)],
                ..Default::default()
            }
            .build(),
            AudioStream {
                codec_name: "eac3",
                ..Default::default()
            }
            .build(),
        ],
        Probe {
            frames: hdr_frames(),
            ..Default::default()
        },
    )
}

/// A re-encode that kept the HDR source's DOVI record but tags its samples
/// BT.709 (seen 2026-10-17: a 2160p x265 WEB release, P8 compat 1, bt709).
pub fn dolby_vision_profile8_tagged_sdr() -> MediaInfo {
    media(vec![
        VideoStream {
            color_primaries: Some("bt709"),
            color_transfer: Some("bt709"),
            color_space: Some("bt709"),
            side_data_list: vec![dovi(8, 1, 0, 1)],
            ..Default::default()
        }
        .build(),
        AudioStream {
            codec_name: "aac",
            channels: 6,
            channel_layout: "5.1",
            ..Default::default()
        }
        .build(),
    ])
}

/// A UHD Blu-ray remux played on the Plus on 2026-10-17: TrueHD Atmos 7.1 by
/// default, then AC-3 5.1, DTS-HD MA 5.1 and two stereo AC-3 commentaries.
pub fn remux_truehd_atmos_with_native_tracks() -> MediaInfo {
    media(vec![
        video_stream(),
        AudioStream {
            index: 1,
            codec_name: "truehd",
            profile: Some("Dolby TrueHD + Dolby Atmos"),
            channels: 8,
            channel_layout: "7.1",
            bit_rate: None,
            default: 1,
            ..Default::default()
        }
        .build(),
        AudioStream {
            index: 2,
            codec_name: "ac3",
            default: 0,
            ..Default::default()
        }
        .build(),
        AudioStream {
            index: 3,
            codec_name: "dts",
            profile: Some("DTS-HD MA"),
            bit_rate: None,
            default: 0,
            ..Default::default()
        }
        .build(),
        AudioStream {
            index: 4,
            codec_name: "ac3",
            channels: 2,
            channel_layout: "stereo",
            bit_rate: Some(192000),
            default: 0,
            title: Some("Commentary"),
            ..Default::default()
        }
        .build(),
        AudioStream {
            index: 5,
            codec_name: "ac3",
            channels: 2,
            channel_layout: "stereo",
            bit_rate: Some(192000),
            default: 0,
            title: Some("Commentary"),
            ..Default::default()
        }
        .build(),
    ])
}

/// Tenebrae's tracks on the Plus on 2026-10-17: English DTS 2.0, an English
/// AC-3 2.0 commentary flagged `comment`, and the Italian DTS 2.0 default.
pub fn remux_with_a_flagged_commentary() -> MediaInfo {
    let mut commentary = AudioStream {
        index: 2,
        codec_name: "ac3",
        channels: 2,
        channel_layout: "stereo",
        bit_rate: Some(192000),
        default: 0,
        title: Some("Commentary"),
        ..Default::default()
    }
    .build();
    commentary["disposition"] = disposition(&[("comment", 1)]);
    media(vec![
        video_stream(),
        AudioStream {
            index: 1,
            codec_name: "dts",
            channels: 2,
            channel_layout: "stereo",
            default: 0,
            ..Default::default()
        }
        .build(),
        commentary,
        AudioStream {
            index: 3,
            codec_name: "dts",
            channels: 2,
            channel_layout: "stereo",
            language: Some("ita"),
            default: 1,
            ..Default::default()
        }
        .build(),
    ])
}

pub fn truehd_with_only_a_stereo_commentary_in_ac3() -> MediaInfo {
    media(vec![
        video_stream(),
        AudioStream {
            index: 1,
            codec_name: "truehd",
            channels: 8,
            channel_layout: "7.1",
            bit_rate: None,
            default: 1,
            ..Default::default()
        }
        .build(),
        AudioStream {
            index: 2,
            codec_name: "ac3",
            channels: 2,
            channel_layout: "stereo",
            bit_rate: Some(192000),
            default: 0,
            title: Some("Commentary"),
            ..Default::default()
        }
        .build(),
    ])
}

/// BT.2020 primaries with a BT.709 transfer: the file contradicts itself.
pub fn conflicting_color_metadata() -> MediaInfo {
    media(vec![
        VideoStream {
            color_primaries: Some("bt2020"),
            color_transfer: Some("bt709"),
            color_space: Some("bt2020nc"),
            ..Default::default()
        }
        .build(),
        AudioStream {
            codec_name: "ac3",
            ..Default::default()
        }
        .build(),
    ])
}

pub fn unknown_color_metadata() -> MediaInfo {
    media(vec![
        VideoStream {
            color_primaries: None,
            color_transfer: None,
            color_space: None,
            ..Default::default()
        }
        .build(),
        AudioStream {
            codec_name: "ac3",
            ..Default::default()
        }
        .build(),
    ])
}

/// The reason codes of any number of reason lists.
pub fn codes<'a>(
    groups: &[&'a [mediabox_media_worker::policy::Reason]],
) -> std::collections::BTreeSet<&'a str> {
    groups
        .iter()
        .flat_map(|group| group.iter().map(|reason| reason.code))
        .collect()
}
