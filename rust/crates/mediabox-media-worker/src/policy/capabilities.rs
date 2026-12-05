//! What this appliance can actually play, in one place
//! (`media/policy/capabilities.py`).
//!
//! Every capability below is a measured result from an earlier gate or an
//! explicit "not verified"; nothing is here because it seemed likely.
//!
//! * `results/orangepi5-ultra-vendor/real-hdr10-playback-mp1b-2026-09-09.md`
//!   — 4K23.976 HEVC Main10, NV15, HDR10, BT.2020, 10-bit output over HDMI.
//! * `results/orangepi5-ultra-vendor/ma1-hdmi-passthrough-2026-09-11.md`
//!   — AC-3 and E-AC-3 passthrough audible; DTS declared by the ELD but
//!   silent; 6-channel LPCM declared but silent; TrueHD and DTS-HD absent
//!   from the ELD; Kodi's own AC-3 encode silent on this sink.
//!
//! That last finding is why the worker encodes AC-3 itself, upstream of Kodi.

use crate::inspector::{ChromaSubsampling, HdrFormat};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

fn names(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoCapabilities {
    /// Decoder codecs, keyed by ffprobe's `codec_name`.
    pub codecs: BTreeSet<String>,
    /// Per-codec profile allowlist. A codec absent here accepts any profile.
    pub profiles: BTreeMap<String, BTreeSet<String>>,
    pub bit_depths: BTreeSet<i64>,
    pub chroma: BTreeSet<ChromaSubsampling>,
    pub max_width: i64,
    pub max_height: i64,
    pub max_fps: f64,
    /// HDR signalling the display pipeline is known to carry end to end.
    pub hdr_formats: BTreeSet<HdrFormat>,
    /// True only when a Dolby Vision pipeline has been verified on the device.
    /// False means the RPU is not applied — which is exactly what makes a
    /// profile without a compatible base layer unsafe.
    pub dolby_vision_pipeline: bool,
}

/// The appliance's own player (mpv) as its sound setting runs it: what is not
/// passed through it encodes to AC-3 itself from `encode_min_channels`
/// channels up, and decodes to PCM below that — or always, encoder off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayerAudio {
    /// Fewer channels than this stay PCM. `None`: the encoder is off.
    pub encode_min_channels: Option<i64>,
    /// kbit/s asked of the encoder. `None`: `bitrate=auto`.
    pub encode_kbps: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioCapabilities {
    /// Codecs handed to the sink as a compressed bitstream, bit exact.
    pub passthrough_codecs: BTreeSet<String>,
    /// Codecs the player may decode to PCM for this sink.
    pub decode_codecs: BTreeSet<String>,
    /// PCM channels the sink actually reproduces (2: it plays none of six).
    pub max_pcm_channels: i64,
    pub max_passthrough_channels: i64,
    pub supported_sample_rates: BTreeSet<i64>,
    /// The codec every non-playable track is converted to.
    pub transcode_target: String,
    pub transcode_max_channels: i64,
    /// Set when the plan is for the appliance's own player.
    pub player: Option<PlayerAudio>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContainerCapabilities {
    /// Containers the player opens directly over HTTP.
    pub direct: BTreeSet<String>,
    pub remux_target: String,
}

/// What a plain browser on the appliance's network can preview. Narrow on
/// purpose: anything outside it would be a software encode on a board with
/// no usable hardware encoder.
#[derive(Debug, Clone, PartialEq)]
pub struct BrowserCapabilities {
    pub video_codecs: BTreeSet<String>,
    pub audio_codecs: BTreeSet<String>,
    pub max_bit_depth: i64,
    pub hdr_formats: BTreeSet<HdrFormat>,
    pub containers: BTreeSet<String>,
    pub allow_software_video_transcode: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CapabilityProfile {
    pub name: String,
    pub description: String,
    pub video: VideoCapabilities,
    pub audio: AudioCapabilities,
    pub container: ContainerCapabilities,
    pub browser: BrowserCapabilities,
    pub evidence: Vec<String>,
}

fn sorted_values<T>(values: &BTreeSet<T>, value: impl Fn(&T) -> &'static str) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = values.iter().map(value).collect();
    out.sort_unstable();
    out
}

impl CapabilityProfile {
    pub fn as_json(&self) -> Value {
        let profiles: Map<String, Value> = self
            .video
            .profiles
            .iter()
            .map(|(codec, names)| (codec.clone(), json!(names)))
            .collect();
        json!({
            "name": self.name,
            "description": self.description,
            "video": {
                "codecs": self.video.codecs,
                "profiles": profiles,
                "bitDepths": self.video.bit_depths,
                "chroma": sorted_values(&self.video.chroma, |c| c.value()),
                "maxWidth": self.video.max_width,
                "maxHeight": self.video.max_height,
                "maxFps": self.video.max_fps,
                "hdrFormats": sorted_values(&self.video.hdr_formats, |h| h.value()),
                "dolbyVisionPipeline": self.video.dolby_vision_pipeline,
            },
            "audio": {
                "passthroughCodecs": self.audio.passthrough_codecs,
                "decodeCodecs": self.audio.decode_codecs,
                "maxPcmChannels": self.audio.max_pcm_channels,
                "maxPassthroughChannels": self.audio.max_passthrough_channels,
                "sampleRates": self.audio.supported_sample_rates,
                "transcodeTarget": self.audio.transcode_target,
                "transcodeMaxChannels": self.audio.transcode_max_channels,
            },
            "container": {
                "direct": self.container.direct,
                "remuxTarget": self.container.remux_target,
            },
            "browser": {
                "videoCodecs": self.browser.video_codecs,
                "audioCodecs": self.browser.audio_codecs,
                "maxBitDepth": self.browser.max_bit_depth,
                "hdrFormats": sorted_values(&self.browser.hdr_formats, |h| h.value()),
                "containers": self.browser.containers,
                "allowSoftwareVideoTranscode": self.browser.allow_software_video_transcode,
            },
            "evidence": self.evidence,
        })
    }
}

pub const DEFAULT_PROFILE_NAME: &str = "rk3588_orangepi5_production";

/// Orange Pi 5 / RK3588 as gates MP1a/MP1b and MA1 accepted it.
pub fn rk3588_orangepi5_production() -> CapabilityProfile {
    CapabilityProfile {
        name: DEFAULT_PROFILE_NAME.into(),
        description: "Orange Pi 5 Ultra / RK3588, Kodi -> RKMPP -> DRM PRIME -> VOP2 -> HDMI, \
                      as accepted by gates MP1a/MP1b and MA1."
            .into(),
        video: VideoCapabilities {
            codecs: names(&["hevc", "h264", "vp9", "av1", "mpeg2video", "vc1", "mpeg4"]),
            profiles: BTreeMap::from([
                // RKMPP's HEVC decoder covers Main and Main 10. Range
                // extensions (4:2:2 / 4:4:4 / 12-bit) are not.
                (
                    "hevc".to_string(),
                    names(&["Main", "Main 10", "Main Still Picture"]),
                ),
                // The H.264 hardware path is 8-bit 4:2:0 only; High 10 is not.
                (
                    "h264".to_string(),
                    names(&["Baseline", "Constrained Baseline", "Main", "High"]),
                ),
            ]),
            bit_depths: BTreeSet::from([8, 10]),
            chroma: BTreeSet::from([ChromaSubsampling::Yuv420]),
            max_width: 3840,
            max_height: 2160,
            max_fps: 60.0,
            // An HDR10+ stream is a valid HDR10 stream with dynamic metadata
            // the pipeline ignores; the base layer is what plays.
            hdr_formats: BTreeSet::from([
                HdrFormat::Sdr,
                HdrFormat::Hdr10,
                HdrFormat::Hlg,
                HdrFormat::Hdr10Plus,
            ]),
            dolby_vision_pipeline: false,
        },
        audio: AudioCapabilities {
            passthrough_codecs: names(&["ac3", "eac3"]),
            decode_codecs: names(&[
                "aac",
                "mp3",
                "mp2",
                "opus",
                "vorbis",
                "flac",
                "alac",
                "pcm_s16le",
                "pcm_s24le",
                "pcm_s32le",
                "pcm_f32le",
            ]),
            max_pcm_channels: 2,
            max_passthrough_channels: 8,
            supported_sample_rates: BTreeSet::from([
                32000, 44100, 48000, 88200, 96000, 176400, 192000,
            ]),
            transcode_target: "ac3".into(),
            transcode_max_channels: 6,
            player: None,
        },
        container: ContainerCapabilities {
            direct: names(&[
                "matroska",
                "webm",
                "matroska,webm",
                "mov,mp4,m4a,3gp,3g2,mj2",
                "mpegts",
                "hls",
                "mpegts,hls",
                "avi",
                "flv",
                "asf",
                "ogg",
            ]),
            remux_target: "matroska".into(),
        },
        browser: BrowserCapabilities {
            video_codecs: names(&["h264", "vp8", "vp9", "av1"]),
            audio_codecs: names(&["aac", "mp3", "opus", "vorbis", "flac"]),
            max_bit_depth: 8,
            hdr_formats: BTreeSet::from([HdrFormat::Sdr]),
            containers: names(&["mov,mp4,m4a,3gp,3g2,mj2", "matroska,webm", "webm"]),
            allow_software_video_transcode: false,
        },
        evidence: vec![
            "results/orangepi5-ultra-vendor/real-hdr10-playback-mp1b-2026-09-09.md".into(),
            "results/orangepi5-ultra-vendor/ma1-hdmi-passthrough-2026-09-11.md".into(),
            "results/mediabox-platform/m2-regression-fix-cpu-input-2026-09-11.md".into(),
        ],
    }
}

/// Every profile the worker knows, by name.
pub fn profiles() -> Vec<CapabilityProfile> {
    vec![rk3588_orangepi5_production()]
}

/// The named profile, or the default one when no name is given. An unknown
/// name is `None` (the reference raises `KeyError`).
pub fn get_profile(name: Option<&str>) -> Option<CapabilityProfile> {
    let name = name.unwrap_or(DEFAULT_PROFILE_NAME);
    profiles().into_iter().find(|profile| profile.name == name)
}
