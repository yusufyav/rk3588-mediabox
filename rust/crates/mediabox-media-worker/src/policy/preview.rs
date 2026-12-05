//! Preview eligibility, decided apart from television playback
//! (`media/policy/preview.py`).
//!
//! A browser and the television are different decoders. The streaming
//! server, finding no hardware encode profile on this board, falls back to a
//! software encode of whatever the browser cannot decode — a 4K HEVC software
//! decode into an H.264 software encode is refused here rather than started.
//! "Unsupported" is a normal answer: watch it on the television.

use super::capabilities::CapabilityProfile;
use super::reasons::{self as r, Reason};
use crate::inspector::{HdrFormat, MediaInfo};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewMode {
    /// The browser opens the source itself.
    BrowserDirect,
    /// Streams copied into a container the browser opens. No encoder.
    BrowserRemux,
    Unsupported,
}

impl PreviewMode {
    pub fn value(self) -> &'static str {
        match self {
            PreviewMode::BrowserDirect => "BrowserDirect",
            PreviewMode::BrowserRemux => "BrowserRemux",
            PreviewMode::Unsupported => "Unsupported",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreviewDecision {
    pub mode: PreviewMode,
    pub reasons: Vec<Reason>,
}

impl PreviewDecision {
    pub fn as_json(&self) -> Value {
        json!({
            "mode": self.mode.value(),
            "reasons": self.reasons.iter().map(Reason::as_json).collect::<Vec<_>>(),
        })
    }
}

pub fn decide_preview(info: &MediaInfo, profile: &CapabilityProfile) -> PreviewDecision {
    let caps = &profile.browser;
    let Some(video) = info.primary_video() else {
        return PreviewDecision {
            mode: PreviewMode::Unsupported,
            reasons: vec![r::blocking(
                r::PREVIEW_UNSUPPORTED,
                "the source has no video track to preview",
                vec![],
            )],
        };
    };

    let codec = video.codec.as_deref().unwrap_or("").to_lowercase();
    let mut blockers = Vec::new();
    if !caps.video_codecs.contains(&codec) {
        blockers.push(r::blocking(
            r::PREVIEW_SOFTWARE_TRANSCODE_REFUSED,
            format!(
                "{} is not decoded by the browser, and re-encoding it would be a software video transcode on a \
                 board with no hardware encoder",
                video.codec.as_deref().unwrap_or("this video codec")
            ),
            vec![("codec", json!(video.codec))],
        ));
    }
    if let Some(depth) = video.bit_depth
        && depth > caps.max_bit_depth
    {
        blockers.push(r::blocking(
            r::PREVIEW_SOFTWARE_TRANSCODE_REFUSED,
            format!(
                "{depth}-bit video would have to be converted to {}-bit in software",
                caps.max_bit_depth
            ),
            vec![("bitDepth", json!(depth))],
        ));
    }
    if !caps.hdr_formats.contains(&video.hdr) && video.hdr != HdrFormat::Unknown {
        blockers.push(r::blocking(
            r::PREVIEW_SOFTWARE_TRANSCODE_REFUSED,
            format!(
                "{} would have to be tone mapped in software for a browser",
                video.hdr.value()
            ),
            vec![("hdr", json!(video.hdr.value()))],
        ));
    }

    if !blockers.is_empty() {
        blockers.push(r::info(
            r::PREVIEW_UNSUPPORTED,
            "this source cannot be previewed in a browser; it is still playable on the television",
            vec![],
        ));
        return PreviewDecision {
            mode: PreviewMode::Unsupported,
            reasons: blockers,
        };
    }

    let container = info
        .container
        .format_name
        .as_deref()
        .unwrap_or("")
        .to_lowercase();
    let container_ok = caps.containers.contains(&container)
        || container
            .split(',')
            .any(|part| caps.containers.contains(part));
    let audio_ok = info.audio.iter().any(|track| {
        caps.audio_codecs
            .contains(&track.codec.as_deref().unwrap_or("").to_lowercase())
    });

    if container_ok && (audio_ok || info.audio.is_empty()) {
        return PreviewDecision {
            mode: PreviewMode::BrowserDirect,
            reasons: vec![r::info(
                r::PREVIEW_BROWSER_DIRECT,
                "the browser opens this source directly",
                vec![],
            )],
        };
    }

    PreviewDecision {
        mode: PreviewMode::BrowserRemux,
        reasons: vec![r::info(
            r::PREVIEW_BROWSER_REMUX,
            "the streams are copied into a browser-openable container; no video encoder runs",
            vec![("container", json!(info.container.format_name))],
        )],
    }
}
