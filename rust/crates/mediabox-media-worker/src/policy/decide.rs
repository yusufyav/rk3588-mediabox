//! The one playback decision, combining video, audio and container
//! (`media/policy/decide.py`).

use super::audio::{AudioAction, AudioDecision, select_audio};
use super::capabilities::CapabilityProfile;
use super::reasons::{self as r, Reason};
use super::video::{VideoDecision, VideoVerdict, decide_video};
use crate::inspector::MediaInfo;
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackMode {
    /// The player opens the source; the worker is not in the path.
    Direct,
    /// Video copied, audio re-encoded to AC-3 by the worker.
    DirectWithAudioTranscode,
    /// Streams copied into a container the player can open.
    Remux,
    /// Playable in principle, but another rendition should be used instead.
    /// Never returned when nothing about the source is risky.
    FallbackSourcePreferred,
    Unsupported,
}

impl PlaybackMode {
    pub fn value(self) -> &'static str {
        match self {
            PlaybackMode::Direct => "Direct",
            PlaybackMode::DirectWithAudioTranscode => "DirectWithAudioTranscode",
            PlaybackMode::Remux => "Remux",
            PlaybackMode::FallbackSourcePreferred => "FallbackSourcePreferred",
            PlaybackMode::Unsupported => "Unsupported",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackDecision {
    pub mode: PlaybackMode,
    pub profile_name: String,
    pub video: VideoDecision,
    pub audio: AudioDecision,
    pub reasons: Vec<Reason>,
    pub source_url: String,
    /// True whenever the worker must own a process for this playback.
    pub needs_session: bool,
}

impl PlaybackDecision {
    /// The invariant: video samples are never re-encoded by the worker.
    pub fn video_is_copied(&self) -> bool {
        self.mode != PlaybackMode::Unsupported
    }

    pub fn as_json(&self) -> Value {
        json!({
            "source": self.source_url,
            "mode": self.mode.value(),
            "capabilityProfile": self.profile_name,
            "needsSession": self.needs_session,
            "videoCopied": self.video_is_copied(),
            "video": self.video.as_json(),
            "audio": self.audio.as_json(),
            "reasons": self.reasons.iter().map(Reason::as_json).collect::<Vec<_>>(),
        })
    }

    pub fn summary(&self) -> String {
        format!(
            "{} [{}]  video={}/{}  audio={}",
            self.mode.value(),
            self.profile_name,
            self.video.verdict.value(),
            self.video.hdr.value(),
            self.audio.action.value()
        )
    }

    fn remux_required(&self) -> bool {
        self.reasons
            .iter()
            .any(|note| note.code == r::CONTAINER_REMUX_REQUIRED)
    }
}

fn container_supported(info: &MediaInfo, profile: &CapabilityProfile) -> bool {
    let name = info
        .container
        .format_name
        .as_deref()
        .unwrap_or("")
        .to_lowercase();
    if name.is_empty() {
        return false;
    }
    let direct = &profile.container.direct;
    // ffprobe reports comma-joined demuxer families; any member is enough.
    direct.contains(&name) || name.split(',').any(|part| direct.contains(part))
}

/// How a source is played once the viewer has chosen it.
///
/// `FallbackSourcePreferred` is advice for ranking, not a refusal: the choice
/// is played the way it would have been had nothing about it been risky.
pub fn mode_when_chosen(decision: &PlaybackDecision) -> PlaybackMode {
    if decision.mode != PlaybackMode::FallbackSourcePreferred {
        return decision.mode;
    }
    if decision.audio.requires_encoder() {
        return PlaybackMode::DirectWithAudioTranscode;
    }
    if decision.remux_required() {
        return PlaybackMode::Remux;
    }
    PlaybackMode::Direct
}

/// The decision for the appliance's own player, which handles sound itself:
/// it passes through what the receiver declares, encodes to Dolby Digital
/// when the viewer turned that on, and decodes the rest. An AC-3 encode here
/// would decide for it, so the sound is copied: the transform becomes a remux
/// when the container still needs one, and nothing when it does not.
pub fn for_a_player_that_does_its_own_audio(decision: PlaybackDecision) -> PlaybackDecision {
    if mode_when_chosen(&decision) != PlaybackMode::DirectWithAudioTranscode {
        return decision;
    }
    let remux = decision.remux_required();
    let mut reasons = decision.reasons.clone();
    reasons.push(r::info(
        r::AUDIO_HANDLED_BY_PLAYER,
        "the player handles the sound by the appliance's sound setting; it is copied",
        vec![],
    ));
    PlaybackDecision {
        mode: if remux {
            PlaybackMode::Remux
        } else {
            PlaybackMode::Direct
        },
        needs_session: remux,
        reasons,
        ..decision
    }
}

pub fn decide(
    info: &MediaInfo,
    profile: &CapabilityProfile,
    preferred_language: Option<&str>,
) -> PlaybackDecision {
    let video = decide_video(info.primary_video(), profile, &info.warnings);
    let audio = select_audio(&info.audio, profile, preferred_language);

    let mut notes = Vec::new();
    let container_ok = container_supported(info, profile);
    let format_name = &info.container.format_name;
    if container_ok {
        notes.push(r::info(
            r::CONTAINER_SUPPORTED,
            format!(
                "{} is opened directly",
                crate::py::show(format_name.as_deref())
            ),
            vec![("container", json!(format_name))],
        ));
    } else {
        notes.push(r::warning(
            r::CONTAINER_REMUX_REQUIRED,
            format!(
                "{} is not opened directly; the streams are remuxed into {}",
                format_name.as_deref().unwrap_or("the source container"),
                profile.container.remux_target
            ),
            vec![("container", json!(format_name))],
        ));
    }

    let decision = |mode, reasons, needs_session| PlaybackDecision {
        mode,
        profile_name: profile.name.clone(),
        video: video.clone(),
        audio: audio.clone(),
        reasons,
        source_url: info.source_url.clone(),
        needs_session,
    };

    if video.verdict == VideoVerdict::Unsupported || audio.action == AudioAction::Unsupported {
        return decision(PlaybackMode::Unsupported, notes, false);
    }

    if video.verdict == VideoVerdict::Risky || video.prefer_alternative {
        notes.push(r::risk(
            r::SAFER_ALTERNATIVE_EXPECTED,
            "this rendition should be played only when no safe alternative of the same title exists",
            vec![],
        ));
        return decision(PlaybackMode::FallbackSourcePreferred, notes, false);
    }

    if audio.requires_encoder() {
        decision(PlaybackMode::DirectWithAudioTranscode, notes, true)
    } else if !container_ok {
        decision(PlaybackMode::Remux, notes, true)
    } else {
        decision(PlaybackMode::Direct, notes, false)
    }
}
