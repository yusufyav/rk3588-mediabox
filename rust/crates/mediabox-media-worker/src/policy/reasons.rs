//! Reason codes (`media/policy/reasons.py`).
//!
//! Every decision carries reasons, and every reason has a stable code. The
//! code is the contract: an interface, a log line and a test all key on it;
//! only the message may change wording.

use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Info,
    /// Playable, but something is lost or uncertain.
    Warning,
    /// Playable only in a way this appliance has not verified; what makes a
    /// source lose to a safe alternative in ranking.
    Risk,
    Blocking,
}

impl Severity {
    pub fn value(self) -> &'static str {
        match self {
            Severity::Info => "info",
            Severity::Warning => "warning",
            Severity::Risk => "risk",
            Severity::Blocking => "blocking",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reason {
    pub code: &'static str,
    pub severity: Severity,
    pub message: String,
    /// In the order the reference wrote them. Empty is no details at all.
    pub details: Map<String, Value>,
}

impl Reason {
    pub fn as_json(&self) -> Value {
        let mut payload = json!({
            "code": self.code,
            "severity": self.severity.value(),
            "message": self.message,
        });
        if !self.details.is_empty() {
            payload["details"] = Value::Object(self.details.clone());
        }
        payload
    }
}

fn reason(
    code: &'static str,
    severity: Severity,
    message: impl Into<String>,
    details: Vec<(&str, Value)>,
) -> Reason {
    Reason {
        code,
        severity,
        message: message.into(),
        details: details
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
    }
}

pub fn info(code: &'static str, message: impl Into<String>, details: Vec<(&str, Value)>) -> Reason {
    reason(code, Severity::Info, message, details)
}

pub fn warning(
    code: &'static str,
    message: impl Into<String>,
    details: Vec<(&str, Value)>,
) -> Reason {
    reason(code, Severity::Warning, message, details)
}

pub fn risk(code: &'static str, message: impl Into<String>, details: Vec<(&str, Value)>) -> Reason {
    reason(code, Severity::Risk, message, details)
}

pub fn blocking(
    code: &'static str,
    message: impl Into<String>,
    details: Vec<(&str, Value)>,
) -> Reason {
    reason(code, Severity::Blocking, message, details)
}

// -- video / colour -----------------------------------------------------------
pub const VIDEO_CODEC_SUPPORTED: &str = "VIDEO_CODEC_SUPPORTED";
pub const VIDEO_CODEC_UNSUPPORTED: &str = "VIDEO_CODEC_UNSUPPORTED";
pub const VIDEO_PROFILE_UNSUPPORTED: &str = "VIDEO_PROFILE_UNSUPPORTED";
pub const VIDEO_BIT_DEPTH_UNSUPPORTED: &str = "VIDEO_BIT_DEPTH_UNSUPPORTED";
pub const VIDEO_CHROMA_UNSUPPORTED: &str = "VIDEO_CHROMA_UNSUPPORTED";
pub const VIDEO_RESOLUTION_UNSUPPORTED: &str = "VIDEO_RESOLUTION_UNSUPPORTED";
pub const VIDEO_FRAMERATE_UNSUPPORTED: &str = "VIDEO_FRAMERATE_UNSUPPORTED";
pub const VIDEO_TRACK_MISSING: &str = "VIDEO_TRACK_MISSING";
pub const VIDEO_COLOR_RANGE_FULL: &str = "VIDEO_COLOR_RANGE_FULL";
pub const VIDEO_SOFTWARE_DECODE: &str = "VIDEO_SOFTWARE_DECODE";

pub const HDR_FORMAT_SUPPORTED: &str = "HDR_FORMAT_SUPPORTED";
pub const HDR10_PLUS_BASE_LAYER_ONLY: &str = "HDR10_PLUS_BASE_LAYER_ONLY";
pub const HDR_FORMAT_UNSUPPORTED: &str = "HDR_FORMAT_UNSUPPORTED";
pub const COLOR_METADATA_INCOMPLETE: &str = "COLOR_METADATA_INCOMPLETE";
pub const COLOR_METADATA_CONFLICT: &str = "COLOR_METADATA_CONFLICT";

pub const DV_UNSUPPORTED_PIPELINE: &str = "DV_UNSUPPORTED_PIPELINE";
pub const DV_PROFILE5_NO_BASE_LAYER: &str = "DV_PROFILE5_NO_BASE_LAYER";
pub const DV_PROFILE7_BASE_LAYER_HDR10: &str = "DV_PROFILE7_BASE_LAYER_HDR10";
pub const DV_BASE_LAYER_COMPATIBLE: &str = "DV_BASE_LAYER_COMPATIBLE";
pub const DV_BASE_LAYER_SIGNALLED_SDR: &str = "DV_BASE_LAYER_SIGNALLED_SDR";
pub const DV_PROFILE_UNKNOWN: &str = "DV_PROFILE_UNKNOWN";
pub const DV_DYNAMIC_METADATA_LOST: &str = "DV_DYNAMIC_METADATA_LOST";

// -- audio --------------------------------------------------------------------
pub const AUDIO_PASSTHROUGH: &str = "AUDIO_PASSTHROUGH";
pub const AUDIO_DECODE_PCM: &str = "AUDIO_DECODE_PCM";
pub const AUDIO_TRANSCODE_AC3: &str = "AUDIO_TRANSCODE_AC3";
pub const AUDIO_NATIVE_TRACK_PREFERRED: &str = "AUDIO_NATIVE_TRACK_PREFERRED";
pub const AUDIO_OBJECT_METADATA_LOST: &str = "AUDIO_OBJECT_METADATA_LOST";
pub const AUDIO_LOSSLESS_TO_LOSSY: &str = "AUDIO_LOSSLESS_TO_LOSSY";
pub const AUDIO_CHANNELS_REDUCED: &str = "AUDIO_CHANNELS_REDUCED";
pub const AUDIO_CODEC_UNKNOWN: &str = "AUDIO_CODEC_UNKNOWN";
pub const AUDIO_TRACK_MISSING: &str = "AUDIO_TRACK_MISSING";
pub const AUDIO_SAMPLE_RATE_UNSUPPORTED: &str = "AUDIO_SAMPLE_RATE_UNSUPPORTED";
/// The player decodes, passes through or encodes the sound itself, by the
/// appliance's sound setting; the worker copies it.
pub const AUDIO_HANDLED_BY_PLAYER: &str = "AUDIO_HANDLED_BY_PLAYER";

// -- container / delivery -----------------------------------------------------
pub const CONTAINER_SUPPORTED: &str = "CONTAINER_SUPPORTED";
pub const CONTAINER_REMUX_REQUIRED: &str = "CONTAINER_REMUX_REQUIRED";
pub const SOURCE_UNRESOLVED: &str = "SOURCE_UNRESOLVED";
pub const SAFER_ALTERNATIVE_EXPECTED: &str = "SAFER_ALTERNATIVE_EXPECTED";

// -- preview ------------------------------------------------------------------
pub const PREVIEW_BROWSER_DIRECT: &str = "PREVIEW_BROWSER_DIRECT";
pub const PREVIEW_BROWSER_REMUX: &str = "PREVIEW_BROWSER_REMUX";
pub const PREVIEW_UNSUPPORTED: &str = "PREVIEW_UNSUPPORTED";
pub const PREVIEW_SOFTWARE_TRANSCODE_REFUSED: &str = "PREVIEW_SOFTWARE_TRANSCODE_REFUSED";
