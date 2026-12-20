//! Deterministic ranking of the renditions of one title
//! (`media/policy/ranking.py`).
//!
//! Resolution is not the first criterion. A 4K Dolby Vision Profile 5 file on
//! a device with no DV pipeline is a green-and-magenta picture; a 1080p HDR10
//! file is a picture. Safety first, then the work playback costs, then how
//! good the rendition is. The order is total: the identity breaks every tie.

use super::audio::AudioAction;
use super::capabilities::CapabilityProfile;
use super::decide::{PlaybackDecision, PlaybackMode, decide};
use crate::inspector::{HdrFormat, MediaInfo};
use serde_json::{Value, json};

/// Lower is better.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RankTier {
    /// Safe video, and audio that needs no encoder.
    SafeDirect = 1,
    /// Safe video, audio converted to AC-3.
    SafeAudioTranscode = 2,
    /// Safe, but SDR where an HDR rendition of the same title exists.
    SafeSdrAlternative = 3,
    /// Safe, but the container has to be remuxed.
    SafeRemux = 4,
    /// Playable only as a risk.
    Risky = 5,
    Unsupported = 6,
}

impl RankTier {
    pub fn name(self) -> &'static str {
        match self {
            RankTier::SafeDirect => "SAFE_DIRECT",
            RankTier::SafeAudioTranscode => "SAFE_AUDIO_TRANSCODE",
            RankTier::SafeSdrAlternative => "SAFE_SDR_ALTERNATIVE",
            RankTier::SafeRemux => "SAFE_REMUX",
            RankTier::Risky => "RISKY",
            RankTier::Unsupported => "UNSUPPORTED",
        }
    }
}

/// What an HDR format is worth when everything else is equal. HDR10+ and
/// HDR10 tie: this pipeline plays the same base layer either way.
fn hdr_value(hdr: HdrFormat) -> i64 {
    match hdr {
        HdrFormat::Hdr10Plus | HdrFormat::Hdr10 => 3,
        HdrFormat::Hlg | HdrFormat::DolbyVision => 2,
        HdrFormat::Sdr => 1,
        HdrFormat::Unknown => 0,
    }
}

/// The full sort key, exposed so a report can show why one won.
/// Tier, then decoded in software (1) or not (0), pixels, HDR, channels,
/// bit rate, identity. Software decoding is a risk of its own, but a source
/// can be in the same tier for another one: within the tier, the hardware
/// decodes first.
pub type SortKey = (i64, i64, i64, i64, i64, i64, String);

#[derive(Debug, Clone, PartialEq)]
pub struct RankedSource {
    pub identity: String,
    pub info: MediaInfo,
    pub decision: PlaybackDecision,
    pub tier: RankTier,
    pub key: SortKey,
}

impl RankedSource {
    pub fn as_json(&self) -> Value {
        let (tier, software, pixels, hdr, channels, bitrate, identity) = &self.key;
        json!({
            "identity": self.identity,
            "tier": self.tier as i64,
            "tierName": self.tier.name(),
            "decision": self.decision.as_json(),
            // The published key keeps its six places; the software rank,
            // second in the order, is named on its own.
            "sortKey": [tier, pixels, hdr, channels, bitrate, identity],
            "softwareDecode": *software == 1,
        })
    }
}

fn tier(decision: &PlaybackDecision, hdr_alternative_exists: bool) -> RankTier {
    match decision.mode {
        PlaybackMode::Unsupported => RankTier::Unsupported,
        PlaybackMode::FallbackSourcePreferred => RankTier::Risky,
        PlaybackMode::Remux => RankTier::SafeRemux,
        _ if decision.video.hdr == HdrFormat::Sdr && hdr_alternative_exists => {
            RankTier::SafeSdrAlternative
        }
        _ if decision.audio.action == AudioAction::TranscodeToAc3 => RankTier::SafeAudioTranscode,
        _ => RankTier::SafeDirect,
    }
}

fn sort_key(
    identity: &str,
    info: &MediaInfo,
    decision: &PlaybackDecision,
    tier: RankTier,
) -> SortKey {
    let pixels = info.primary_video().map_or(0, |video| {
        video
            .width
            .unwrap_or(0)
            .saturating_mul(video.height.unwrap_or(0))
    });
    let channels = decision
        .audio
        .track
        .as_ref()
        .and_then(|track| track.channels)
        .unwrap_or(0);
    let bitrate = info.container.bit_rate.unwrap_or(0);
    // Negated so "more is better" still sorts ascending.
    let software = decision
        .video
        .reasons
        .iter()
        .any(|reason| reason.code == crate::policy::reasons::VIDEO_SOFTWARE_DECODE);
    (
        tier as i64,
        i64::from(software),
        -pixels,
        -hdr_value(decision.video.hdr),
        -channels,
        -bitrate,
        identity.to_string(),
    )
}

/// Renditions of one title, best first.
pub fn rank_sources(
    sources: Vec<(String, MediaInfo)>,
    profile: &CapabilityProfile,
    preferred_language: Option<&str>,
) -> Vec<RankedSource> {
    let prepared: Vec<(String, MediaInfo, PlaybackDecision)> = sources
        .into_iter()
        .map(|(identity, info)| {
            let decision = decide(&info, profile, preferred_language);
            (identity, info, decision)
        })
        .collect();

    // "Is there an HDR rendition to lose to?" is a property of the set.
    let hdr_alternative_exists = prepared.iter().any(|(_, _, decision)| {
        matches!(
            decision.mode,
            PlaybackMode::Direct | PlaybackMode::DirectWithAudioTranscode | PlaybackMode::Remux
        ) && matches!(
            decision.video.hdr,
            HdrFormat::Hdr10 | HdrFormat::Hdr10Plus | HdrFormat::Hlg
        )
    });

    let mut ranked: Vec<RankedSource> = prepared
        .into_iter()
        .map(|(identity, info, decision)| {
            let tier = tier(&decision, hdr_alternative_exists);
            let key = sort_key(&identity, &info, &decision, tier);
            RankedSource {
                identity,
                info,
                decision,
                tier,
                key,
            }
        })
        .collect();
    ranked.sort_by(|a, b| a.key.cmp(&b.key));
    ranked
}
