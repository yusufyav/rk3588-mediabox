//! Deterministic playback policy for the accepted RK3588 media plane
//! (`media/policy/`).

pub mod audio;
pub mod capabilities;
pub mod decide;
pub mod preview;
pub mod ranking;
pub mod reasons;
pub mod video;

pub use audio::{AudioAction, AudioDecision, ac3_target, decide_track, select_audio};
pub use capabilities::{
    CapabilityProfile, DEFAULT_PROFILE_NAME, PlayerAudio, for_the_appliance_player, get_profile, with_display,
    profiles,
};
pub use decide::{
    PlaybackDecision, PlaybackMode, decide, for_a_player_that_does_its_own_audio, mode_when_chosen,
};
pub use preview::{PreviewDecision, PreviewMode, decide_preview};
pub use ranking::{RankTier, RankedSource, rank_sources};
pub use reasons::{Reason, Severity};
pub use video::{VideoDecision, VideoVerdict, decide_video};
