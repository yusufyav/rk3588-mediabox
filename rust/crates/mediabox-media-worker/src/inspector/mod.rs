//! Normalized inspection of a playable source (`media/inspector/`).

pub mod ffprobe;
pub mod model;
pub mod parse;

pub use ffprobe::{FFprobeConfig, probe};
pub use model::{
    AudioTrack, ChromaSubsampling, ColorRange, Container, DolbyVision, HdrFormat, MasteringDisplay,
    MediaInfo, ProbeResult, SubtitleTrack, VideoTrack,
};
pub use parse::{build_media_info, classify_hdr};

use crate::error::MediaError;

/// Probe one source and return its normalized description.
pub fn inspect(source_url: &str, config: &FFprobeConfig) -> Result<MediaInfo, MediaError> {
    Ok(build_media_info(source_url, &probe(source_url, config)?))
}

pub(crate) fn inspect_cancellable(
    source_url: &str,
    config: &FFprobeConfig,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<MediaInfo, MediaError> {
    Ok(build_media_info(
        source_url,
        &ffprobe::probe_cancellable(source_url, config, cancelled)?,
    ))
}
