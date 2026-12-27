//! Running ffprobe as a product, not as a shell one-liner
//! (`media/inspector/ffprobe.py`).
//!
//! * an argument vector, never a shell string: the source URL comes from a
//!   third-party addon;
//! * a wall-clock deadline with a kill escalation: a remote probe can block
//!   on a socket that never answers;
//! * its own process group, killed as a group, so nothing it spawned
//!   survives it;
//! * stdout and stderr drained concurrently into capped buffers, so a probe
//!   that floods one pipe cannot deadlock on the other;
//! * `-probesize` / `-analyzeduration`, so a remote probe is a range request
//!   and not a download.

use super::model::ProbeResult;
use crate::error::MediaError;
use crate::process::{self, Spec, Stopped};
use crate::py;
use serde_json::{Map, Value, json};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::time::{Duration, Instant};

/// ffprobe writes one JSON document; past this it is a fault, not information.
pub const MAX_STDOUT_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_STDERR_BYTES: usize = 64 * 1024;

pub const DEFAULT_TIMEOUT_SECONDS: f64 = 25.0;

/// How long the container's own colours are waited for (`container_colours`).
const CONTAINER_COLOURS_SECONDS: f64 = 6.0;

/// How long a terminated probe is given before it is killed outright, and
/// how long a pipe reader is waited for after the probe has gone.
pub const TERMINATE_GRACE_SECONDS: f64 = 3.0;

/// Enough to see the headers, the DOVI record and the first frames' side data
/// of a 4K HEVC stream; small enough that a remote probe is a range request.
pub const DEFAULT_PROBESIZE: &str = "24M";
pub const DEFAULT_ANALYZEDURATION: &str = "15000000";

/// Frames read for side data: mastering display and HDR10+ sit on frames.
pub const FRAME_INTERVAL: &str = "%+#2";

#[derive(Debug, Clone, PartialEq)]
pub struct FFprobeConfig {
    pub binary: String,
    pub timeout_seconds: f64,
    pub probesize: String,
    pub analyzeduration: String,
    /// Sent to servers that require one; some addon CDNs refuse the default.
    pub user_agent: String,
    /// The colours a video's samples leave out are read from its container
    /// (`container_colours`). Off for the default profile, whose decisions
    /// were measured without.
    pub container_colours: bool,
}

impl Default for FFprobeConfig {
    fn default() -> Self {
        Self {
            binary: "ffprobe".into(),
            timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
            probesize: DEFAULT_PROBESIZE.into(),
            analyzeduration: DEFAULT_ANALYZEDURATION.into(),
            user_agent: "MediaBox/2.0".into(),
            container_colours: false,
        }
    }
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    if !path.is_file() {
        return false;
    }
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is a valid NUL-terminated string for the whole call.
    unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
}

/// `shutil.which(name)`: the first executable file of that name on `PATH`,
/// which is how the system ffprobe takes precedence over the product's own.
pub(crate) fn which(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH").unwrap_or_else(|| ":/bin:/usr/bin".into());
    for directory in std::env::split_paths(&path) {
        let directory = if directory.as_os_str().is_empty() {
            Path::new(".").to_path_buf()
        } else {
            directory
        };
        let candidate = directory.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

/// A bare name is looked up on `PATH`; a path is taken as it is, if it exists.
pub fn resolve_binary(config: &FFprobeConfig) -> Result<String, MediaError> {
    let found = if config.binary.contains('/') {
        Some(config.binary.clone())
    } else {
        which(&config.binary)
    };
    match found {
        Some(found) if Path::new(&found).exists() => Ok(found),
        _ => Err(MediaError::probe(format!(
            "ffprobe binary not found: {}",
            config.binary
        ))),
    }
}

/// The exact argument vector. Never joined into a string.
pub fn build_argv(
    source: &str,
    config: &FFprobeConfig,
    frames: bool,
) -> Result<Vec<String>, MediaError> {
    let mut argv = vec![
        resolve_binary(config)?,
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-probesize".into(),
        config.probesize.clone(),
        "-analyzeduration".into(),
        config.analyzeduration.clone(),
        "-user_agent".into(),
        config.user_agent.clone(),
        "-of".into(),
        "json".into(),
    ];
    if source.starts_with("http://") {
        argv.extend(crate::proxy::ffmpeg::CONFINED_INPUT.map(String::from));
    }
    if frames {
        argv.extend(
            [
                "-select_streams",
                "v:0",
                "-read_intervals",
                FRAME_INTERVAL,
                "-show_frames",
                "-show_entries",
                "frame=pkt_pts_time:frame_side_data_list",
            ]
            .map(String::from),
        );
    } else {
        argv.extend(["-show_format", "-show_streams"].map(String::from));
    }
    // ffprobe has no end-of-options marker; `-i` binds the next token as the
    // input unambiguously.
    argv.extend(["-i".to_string(), source.to_string()]);
    Ok(argv)
}

fn seconds(value: f64) -> Duration {
    Duration::try_from_secs_f64(value.max(0.0)).unwrap_or(Duration::MAX)
}

/// The return code as Python reports it: negative for a signal.
fn returncode(status: ExitStatus) -> i64 {
    match (status.code(), status.signal()) {
        (Some(code), _) => i64::from(code),
        (None, Some(signal)) => -i64::from(signal),
        (None, None) => -1,
    }
}

fn first_chars(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

/// One probe: the parsed JSON object and the stderr text.
///
/// `PROBE_TIMEOUT` when the deadline passes, `PROBE_FAILED` when ffprobe
/// cannot start, fails, or writes something unusable.
pub fn run_ffprobe(
    source: &str,
    config: &FFprobeConfig,
    frames: bool,
) -> Result<(Map<String, Value>, String), MediaError> {
    run_ffprobe_cancellable(source, config, frames, &|| false)
}

fn run_ffprobe_cancellable(
    source: &str,
    config: &FFprobeConfig,
    frames: bool,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(Map<String, Value>, String), MediaError> {
    if cancelled() {
        return Err(MediaError::shutting_down());
    }
    run_argv(build_argv(source, config, frames)?, config, cancelled)
}

fn run_argv(
    argv: Vec<String>,
    config: &FFprobeConfig,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(Map<String, Value>, String), MediaError> {
    let outcome = process::run_with_grace(
        Spec {
            argv,
            stdin: None,
            stdout_limit: MAX_STDOUT_BYTES,
            stderr_limit: MAX_STDERR_BYTES,
            stop_at_stdout_limit: false,
            timeout: seconds(config.timeout_seconds),
            niceness: None,
            cancelled,
        },
        seconds(TERMINATE_GRACE_SECONDS),
    )
    .map_err(|error| MediaError::probe(format!("ffprobe process failed: {error}")))?;
    let stderr_text = py::strip(&String::from_utf8_lossy(&outcome.stderr)).to_string();
    match outcome.stopped {
        Some(Stopped::Cancelled) => return Err(MediaError::shutting_down()),
        Some(Stopped::TimedOut) => {
            return Err(MediaError::probe_timeout(format!(
                "ffprobe exceeded {}s for this source",
                py::format_g(config.timeout_seconds)
            )));
        }
        None => {}
    }
    let status = outcome
        .status
        .ok_or_else(|| MediaError::probe("ffprobe could not be waited for"))?;
    let code = returncode(status);
    if code != 0 {
        return Err(MediaError::probe("ffprobe failed")
            .with_details(json!({"returncode": code, "stderr": first_chars(&stderr_text, 2000)})));
    }
    let raw = outcome.stdout;
    if outcome.stdout_truncated {
        return Err(MediaError::probe(
            "ffprobe produced more output than the media core accepts",
        ));
    }
    if raw.iter().all(|b| b.is_ascii_whitespace() || *b == 0x0b) {
        return Err(MediaError::probe("ffprobe produced no output")
            .with_details(json!({"stderr": first_chars(&stderr_text, 2000)})));
    }
    let body = raw.strip_prefix(b"\xef\xbb\xbf".as_slice()).unwrap_or(&raw);
    let parsed: Value = serde_json::from_slice(body).map_err(|_| {
        MediaError::probe("ffprobe produced output that is not JSON")
            .with_details(json!({"stderr": first_chars(&stderr_text, 2000)}))
    })?;
    match parsed {
        Value::Object(map) => Ok((map, stderr_text)),
        _ => Err(MediaError::probe(
            "ffprobe produced a JSON value that is not an object",
        )),
    }
}

fn objects(value: Option<&Value>) -> Vec<Map<String, Value>> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_object().cloned())
            .collect(),
        _ => Vec::new(),
    }
}

/// The colours the container names for a video whose samples name none, put
/// where ffprobe puts the samples' own.
///
/// ffprobe opens the decoder to fill in what a container leaves out, and up to
/// FFmpeg 7.1 the decoder's "not specified" replaces the container's word as
/// well: an MP4 with its PQ in `colr` alone reads as untagged (Debian 13's
/// 7.1.6, measured 2026-12-27; 9.1 keeps it). Read without the decoder, the
/// same ffprobe gives the container's own, from its headers alone.
///
/// Only at more than eight bits a sample: neither PQ nor HLG is sent in fewer.
fn container_colours(
    source: &str,
    config: &FFprobeConfig,
    streams: &mut [Map<String, Value>],
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(), MediaError> {
    fn word<'a>(stream: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
        stream.get(key).and_then(Value::as_str).filter(|word| !matches!(*word, "" | "unknown" | "unspecified" | "reserved"))
    }
    let deep = |stream: &Map<String, Value>| {
        word(stream, "pix_fmt").is_some_and(|format| ["p10", "p12", "p010", "p012"].iter().any(|depth| format.contains(depth)))
    };
    let untagged = |stream: &Map<String, Value>| {
        word(stream, "codec_type") == Some("video") && word(stream, "color_transfer").is_none() && deep(stream)
    };
    if !streams.iter().any(untagged) {
        return Ok(());
    }
    let argv = [
        &build_argv(source, config, false)?[..1],
        &["-nofind_stream_info".to_string()],
        &build_argv(source, config, false)?[1..],
    ]
    .concat();
    // Best effort, and out of the time a slow source has to open in.
    let config = FFprobeConfig {
        timeout_seconds: config.timeout_seconds.min(CONTAINER_COLOURS_SECONDS),
        ..config.clone()
    };
    let (header, _) = run_argv(argv, &config, cancelled)?;
    let named = objects(header.get("streams"));
    for stream in streams.iter_mut().filter(|stream| untagged(stream)) {
        let Some(container) = named.iter().find(|named| named.get("index") == stream.get("index")) else {
            continue;
        };
        for key in ["color_transfer", "color_primaries", "color_space"] {
            if word(stream, key).is_none()
                && let Some(value) = word(container, key)
            {
                stream.insert(key.into(), value.into());
            }
        }
    }
    Ok(())
}

/// Headers first, then a bounded look at frames.
///
/// The frame pass is best effort: it is where HDR10+ and the mastering display
/// live, but a source that refuses a second range request is still
/// describable, and the result says so in `warnings` rather than pretending
/// the metadata is absent.
pub fn probe(source: &str, config: &FFprobeConfig) -> Result<ProbeResult, MediaError> {
    probe_cancellable(source, config, &|| false)
}

pub(crate) fn probe_cancellable(
    source: &str,
    config: &FFprobeConfig,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<ProbeResult, MediaError> {
    let started = Instant::now();
    let (header, header_stderr) = run_ffprobe_cancellable(source, config, false, cancelled)?;

    let mut result = ProbeResult {
        format: header
            .get("format")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        streams: objects(header.get("streams")),
        ..ProbeResult::default()
    };
    if !header_stderr.is_empty() {
        result
            .warnings
            .push(format!("ffprobe: {}", first_chars(&header_stderr, 300)));
    }
    if result.streams.is_empty() {
        return Err(MediaError::probe("the source declares no streams"));
    }

    let has_video = result
        .streams
        .iter()
        .any(|stream| stream.get("codec_type").and_then(Value::as_str) == Some("video"));
    if config.container_colours
        && let Err(error) = container_colours(source, config, &mut result.streams, cancelled)
    {
        if error.code == "WORKER_STOPPING" {
            return Err(error);
        }
        result.warnings.push("the container's colour tags could not be read".into());
    }
    if has_video {
        match run_ffprobe_cancellable(source, config, true, cancelled) {
            Ok((frames, _)) => result.frames = objects(frames.get("frames")),
            Err(error) if error.code == "WORKER_STOPPING" => return Err(error),
            Err(error) => {
                crate::log::info(
                    "media.inspector.ffprobe",
                    // The input may be a gateway address: never logged.
                    &format!(
                        "Frame-level probe unavailable for this source: {}",
                        error.message.replace(source, "[source]")
                    ),
                );
                result.warnings.push(
                    "frame-level side data unavailable; dynamic HDR metadata was not inspected"
                        .into(),
                );
            }
        }
    }
    result.duration_seconds = Some((started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0);
    Ok(result)
}
