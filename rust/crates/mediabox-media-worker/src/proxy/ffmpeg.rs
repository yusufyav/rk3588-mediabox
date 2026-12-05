//! The ffmpeg command for a media session (`media/proxy/ffmpeg.py`).
//!
//! **The video is copied.** [`assert_video_copy`] inspects every finished
//! argument vector and refuses anything that would start a video encoder.
//!
//! **It is an argument vector.** Source URLs come from third-party addons;
//! each is one `execve` argument, never part of a shell string.

use crate::error::MediaError;
use crate::inspector::ffprobe::which;
use crate::policy::{AudioAction, PlaybackDecision, PlaybackMode};
use std::path::Path;

pub const CONTAINER_MATROSKA: &str = "matroska";
pub const CONTAINER_FRAGMENTED_MP4: &str = "mp4";

const VIDEO_ENCODE_FLAGS: [&str; 4] = ["-c:v", "-codec:v", "-vcodec", "-c:V"];
const VIDEO_FILTER_FLAGS: [&str; 4] = ["-vf", "-filter:v", "-filter_complex", "-lavfi"];

fn violation(message: String) -> MediaError {
    MediaError::new("VIDEO_COPY_VIOLATION", message, 500)
}

/// Refuse any argument vector that could start a video encoder.
pub fn assert_video_copy(argv: Vec<String>) -> Result<Vec<String>, MediaError> {
    for (index, token) in argv.iter().enumerate() {
        let value = argv.get(index + 1).map_or("", String::as_str);
        if VIDEO_FILTER_FLAGS.contains(&token.as_str()) {
            return Err(violation(format!(
                "{token} would decode and re-encode the video"
            )));
        }
        if VIDEO_ENCODE_FLAGS.contains(&token.as_str()) && value != "copy" {
            return Err(violation(format!(
                "{token} {} would re-encode the video; only 'copy' is allowed",
                crate::py::repr_str(value)
            )));
        }
        if (token == "-c" || token == "-codec") && value != "copy" {
            return Err(violation(format!(
                "{token} {} sets every stream's codec, including video",
                crate::py::repr_str(value)
            )));
        }
    }
    if !argv
        .iter()
        .any(|token| VIDEO_ENCODE_FLAGS.contains(&token.as_str()))
    {
        return Err(violation(
            "the command does not state that video is copied".into(),
        ));
    }
    Ok(argv)
}

#[derive(Debug, Clone, PartialEq)]
pub struct FFmpegConfig {
    pub binary: String,
    /// Threads for the audio encoder.
    pub threads: i64,
    /// How long ffmpeg may spend before producing its first output byte.
    pub start_timeout_seconds: f64,
    pub user_agent: String,
}

impl Default for FFmpegConfig {
    fn default() -> Self {
        Self {
            binary: "ffmpeg".into(),
            threads: 2,
            start_timeout_seconds: 45.0,
            user_agent: "MediaBox/2.0".into(),
        }
    }
}

pub fn resolve_binary(config: &FFmpegConfig) -> Result<String, MediaError> {
    let found = if config.binary.contains('/') {
        Some(config.binary.clone())
    } else {
        which(&config.binary)
    };
    match found {
        Some(found) if Path::new(&found).exists() => Ok(found),
        _ => Err(MediaError::new(
            "FFMPEG_MISSING",
            format!("ffmpeg binary not found: {}", config.binary),
            500,
        )),
    }
}

/// Protocol options only for the protocol that defines them: ffmpeg refuses
/// `-user_agent` on a `file:` URL.
fn input_options(source: &str, config: &FFmpegConfig) -> Vec<String> {
    let scheme = source.split(':').next().unwrap_or("").to_lowercase();
    if scheme == "http" || scheme == "https" {
        [
            "-user_agent",
            &config.user_agent,
            "-reconnect",
            "1",
            "-reconnect_streamed",
            "1",
            "-reconnect_delay_max",
            "5",
        ]
        .map(String::from)
        .into_iter()
        // The gateway's address is plain http; it is the only input a
        // session runs with.
        .chain(
            CONFINED_PROTOCOLS
                .map(String::from)
                .into_iter()
                .filter(|_| scheme == "http"),
        )
        .collect()
    } else {
        Vec::new()
    }
}

/// What every network input of a child is held to, on top of the gateway it
/// reads through: plain http to the loopback (and `crypto`, the local
/// decryption an HLS key needs), nothing else — no tls, no file, no udp or
/// rtp, no concat or subfile protocol. Nested demuxers inherit it. A second
/// line of defence: the gateway decides where bytes come from.
pub const CONFINED_PROTOCOLS: [&str; 2] = ["-protocol_whitelist", "http,tcp,crypto"];

/// ffprobe also states that MP4 external data references stay off (the
/// mov demuxer's default). ffmpeg 9 refuses a demuxer's private option on
/// an input whose format is not yet known, so a session relies on that
/// default — and on `file` being outside its protocols.
pub const CONFINED_INPUT: [&str; 4] = [
    "-protocol_whitelist",
    "http,tcp,crypto",
    "-enable_drefs",
    "0",
];

fn video_index(decision: &PlaybackDecision) -> Result<i64, MediaError> {
    decision.video.stream_index().ok_or_else(|| {
        MediaError::new(
            "SESSION_MODE_MISMATCH",
            "the decision names no video stream to copy",
            500,
        )
    })
}

fn head(config: &FFmpegConfig, start_seconds: Option<f64>) -> Result<Vec<String>, MediaError> {
    let mut argv: Vec<String> = vec![
        resolve_binary(config)?,
        "-hide_banner".into(),
        "-nostdin".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    if let Some(start) = start_seconds.filter(|s| *s != 0.0) {
        // Before -i so ffmpeg seeks the input rather than decoding to it.
        argv.push("-ss".into());
        argv.push(format!("{:.3}", start.max(0.0)));
    }
    Ok(argv)
}

fn tail(argv: &mut Vec<String>, container: &str) {
    argv.extend(
        [
            "-map_metadata",
            "-1",
            "-map_chapters",
            "-1",
            "-f",
            container,
        ]
        .map(String::from),
    );
    if container == CONTAINER_FRAGMENTED_MP4 {
        argv.extend(["-movflags", "frag_keyframe+empty_moov+default_base_moof"].map(String::from));
    }
    argv.push("pipe:1".into());
}

/// Video copy, audio to AC-3, mapped by the indexes the policy chose.
pub fn build_audio_transcode_argv(
    source: &str,
    decision: &PlaybackDecision,
    config: &FFmpegConfig,
    container: &str,
    start_seconds: Option<f64>,
) -> Result<Vec<String>, MediaError> {
    let audio = &decision.audio;
    let Some(track) = audio
        .track
        .as_ref()
        .filter(|_| audio.action == AudioAction::TranscodeToAc3)
    else {
        return Err(MediaError::new(
            "SESSION_MODE_MISMATCH",
            "an audio transcode was requested for a decision that does not need one",
            500,
        ));
    };
    let video = video_index(decision)?;
    let mut argv = head(config, start_seconds)?;
    argv.extend(input_options(source, config));
    argv.extend([
        "-i".to_string(),
        source.to_string(),
        "-map".into(),
        format!("0:{video}"),
        "-map".into(),
        format!("0:{}", track.stream_index),
        "-c:v".into(),
        "copy".into(),
        "-c:a".into(),
        audio
            .target_codec
            .clone()
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| "ac3".into()),
        "-ac".into(),
        audio
            .target_channels
            .filter(|n| *n != 0)
            .unwrap_or(6)
            .to_string(),
        "-b:a".into(),
        audio
            .target_bitrate
            .filter(|n| *n != 0)
            .unwrap_or(640_000)
            .to_string(),
        "-ar".into(),
        audio
            .target_sample_rate
            .filter(|n| *n != 0)
            .unwrap_or(48_000)
            .to_string(),
        "-threads".into(),
        config.threads.to_string(),
    ]);
    tail(&mut argv, container);
    assert_video_copy(argv)
}

/// Every selected stream copied into another container. No encoder at all.
pub fn build_remux_argv(
    source: &str,
    decision: &PlaybackDecision,
    config: &FFmpegConfig,
    container: &str,
    start_seconds: Option<f64>,
) -> Result<Vec<String>, MediaError> {
    let video = video_index(decision)?;
    let mut argv = head(config, start_seconds)?;
    argv.extend(input_options(source, config));
    argv.extend([
        "-i".to_string(),
        source.to_string(),
        "-map".into(),
        format!("0:{video}"),
    ]);
    if let Some(track) = &decision.audio.track {
        argv.extend(["-map".to_string(), format!("0:{}", track.stream_index)]);
    }
    argv.extend(["-c:v", "copy", "-c:a", "copy"].map(String::from));
    tail(&mut argv, container);
    assert_video_copy(argv)
}

/// The command for a decision that needs a process.
pub fn build_argv(
    source: &str,
    decision: &PlaybackDecision,
    config: &FFmpegConfig,
    container: Option<&str>,
    start_seconds: Option<f64>,
) -> Result<Vec<String>, MediaError> {
    let container = container.unwrap_or(CONTAINER_MATROSKA);
    match decision.mode {
        PlaybackMode::DirectWithAudioTranscode => {
            build_audio_transcode_argv(source, decision, config, container, start_seconds)
        }
        PlaybackMode::Remux => build_remux_argv(source, decision, config, container, start_seconds),
        mode => Err(MediaError::new(
            "SESSION_MODE_MISMATCH",
            format!("{} does not need a media-core process", mode.value()),
            400,
        )),
    }
}
