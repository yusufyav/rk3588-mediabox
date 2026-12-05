//! When somebody is speaking in one stretch of a film
//! (`media/subtitles/audio.py`).
//!
//! One ffmpeg per window: seek, decode `length` seconds of audio, fold it to
//! 8 kHz mono in the speech band -- from the centre channel alone when the
//! track has one -- and hand back 16-bit samples. Detection is energy with
//! an adaptive floor and hysteresis over 20 ms frames.
//!
//! ffmpeg reads the film through the source gateway, never from the source
//! URL, and runs as `child` runs every subtitle child: its own group, nice
//! +10, one thread, a deadline and a cancel that hold while it is silent.

use super::child::{self, Spec, Stopped};
use super::pyfloat as pf;
use super::sync::{Window, merge};
use std::time::Duration;

pub const RATE: usize = 8000;
/// 20 ms.
pub const FRAME: usize = 160;
pub const MAX_SECONDS: f64 = 120.0;
/// What of ffmpeg's stderr is kept for the error message.
const STDERR_BYTES: usize = 16 * 1024;

/// Layouts with a front-centre channel beside others.
pub const CENTRE_LAYOUTS: [&str; 15] = [
    "3.0",
    "4.0",
    "5.0",
    "5.0(side)",
    "5.1",
    "5.1(side)",
    "6.0",
    "6.1",
    "6.1(back)",
    "7.0",
    "7.1",
    "7.1(wide)",
    "7.1(wide-side)",
    "hexagonal",
    "octagonal",
];

/// Whether a track's dialogue can be heard from its centre channel.
pub fn has_centre(channels: Option<i64>, layout: Option<&str>) -> bool {
    match layout {
        Some(layout) if !layout.is_empty() => CENTRE_LAYOUTS.contains(&layout),
        _ => matches!(channels, Some(6 | 8)),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ListenConfig {
    pub ffmpeg: String,
    /// Past this a window is abandoned rather than waited for.
    pub timeout_seconds: f64,
    pub user_agent: String,
    /// Below the player, always.
    pub niceness: i32,
}

impl Default for ListenConfig {
    fn default() -> Self {
        Self {
            ffmpeg: "ffmpeg".into(),
            timeout_seconds: 90.0,
            user_agent: "MediaBox/2.0".into(),
            niceness: 10,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenError(pub String);

impl std::fmt::Display for ListenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

pub fn ffmpeg_argv(
    url: &str,
    start: f64,
    length: f64,
    config: &ListenConfig,
    audio_index: Option<i64>,
    centre: bool,
) -> Vec<String> {
    let mut argv: Vec<String> = [
        config.ffmpeg.as_str(),
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-threads",
        "1",
    ]
    .map(String::from)
    .to_vec();
    if url.starts_with("http://") || url.starts_with("https://") {
        argv.extend(
            ["-user_agent", &config.user_agent, "-rw_timeout", "20000000"].map(String::from),
        );
    }
    if url.starts_with("http://") {
        // The gateway's loopback address is the only input this child is
        // given; nothing but plain http reaches it (WP-03).
        argv.extend(crate::proxy::ffmpeg::CONFINED_PROTOCOLS.map(String::from));
    }
    argv.extend([
        "-ss".into(),
        format!("{:.3}", pf::max(0.0, start)),
        "-i".into(),
        url.to_string(),
        "-t".into(),
        format!("{:.3}", pf::min(length, MAX_SECONDS)),
        "-map".into(),
        match audio_index {
            Some(index) => format!("0:a:{index}"),
            None => "0:a:0?".into(),
        },
        "-vn".into(),
        "-sn".into(),
        "-dn".into(),
    ]);
    if centre {
        argv.extend(["-af", "pan=mono|c0=FC,highpass=f=200,lowpass=f=3400"].map(String::from));
    } else {
        argv.extend(["-ac", "1", "-af", "highpass=f=200,lowpass=f=3400"].map(String::from));
    }
    argv.extend([
        "-ar".into(),
        RATE.to_string(),
        "-f".into(),
        "s16le".into(),
        "-".into(),
    ]);
    argv
}

/// The speech in [start, start + length), and how many audio bytes were
/// read.
pub fn listen(
    url: &str,
    start: f64,
    length: f64,
    config: &ListenConfig,
    audio_index: Option<i64>,
    centre: bool,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(Window, usize), ListenError> {
    let argv = ffmpeg_argv(url, start, length, config, audio_index, centre);
    let limit = (RATE as f64 * 2.0 * (pf::min(length, MAX_SECONDS) + 1.0)) as usize;
    let outcome = child::run(Spec {
        argv,
        stdin: None,
        stdout_limit: limit,
        stderr_limit: STDERR_BYTES,
        stop_at_stdout_limit: true,
        timeout: Duration::try_from_secs_f64(config.timeout_seconds.max(0.0))
            .unwrap_or(Duration::MAX),
        niceness: Some(config.niceness),
        cancelled,
    })
    .map_err(|error| ListenError(format!("ffmpeg could not be started: {error}")))?;
    match outcome.stopped {
        Some(Stopped::Cancelled) => return Err(ListenError("cancelled".into())),
        Some(Stopped::TimedOut) => return Err(ListenError("timed out".into())),
        None => {}
    }
    let mut raw = outcome.stdout;
    raw.truncate(limit);
    if raw.is_empty() {
        let text = String::from_utf8_lossy(&outcome.stderr).into_owned();
        let last = crate::py::strip(&text)
            .lines()
            .last()
            .map(str::to_string)
            .filter(|line| !line.is_empty());
        return Err(ListenError(
            last.unwrap_or_else(|| "no audio in that stretch".into()),
        ));
    }
    let even = raw.len() - raw.len() % 2;
    let samples: Vec<i16> = raw[..even]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| i16::from_le_bytes(*pair))
        .collect();
    let heard = samples.len() as f64 / RATE as f64;
    let speech = detect(&samples)
        .into_iter()
        .map(|(a, b)| (start + a, start + b))
        .collect();
    Ok((Window::new(start, start + heard, speech), raw.len()))
}

/// Energy of each 20 ms frame, in dB.
pub fn frame_levels(samples: &[i16]) -> Vec<f64> {
    samples
        .as_chunks::<FRAME>()
        .0
        .iter()
        .map(|chunk| {
            // An exact integer, as `math.sumprod` of ints is.
            let energy: i64 = chunk.iter().map(|x| i64::from(*x) * i64::from(*x)).sum();
            10.0 * (energy as f64 / FRAME as f64 + 1.0).log10()
        })
        .collect()
}

/// Speech as intervals in seconds from the start of `samples`.
pub fn detect(samples: &[i16]) -> Vec<(f64, f64)> {
    let levels = frame_levels(samples);
    if levels.len() < 10 {
        return Vec::new();
    }
    let ordered = pf::sorted(levels.iter().copied());
    let floor = ordered[(ordered.len() as f64 * 0.15) as usize];
    let peak = ordered[(ordered.len() as f64 * 0.97) as usize];
    if peak - floor < 6.0 {
        return Vec::new();
    }
    let on = floor + 0.45 * (peak - floor);
    let off = floor + 0.30 * (peak - floor);
    let step = FRAME as f64 / RATE as f64;
    let mut found: Vec<(f64, f64)> = Vec::new();
    let mut active: Option<f64> = None;
    for (index, level) in levels.iter().enumerate() {
        let t = index as f64 * step;
        match active {
            None if *level >= on => active = Some(t),
            Some(since) if *level < off => {
                found.push((since, t));
                active = None;
            }
            _ => {}
        }
    }
    if let Some(since) = active {
        found.push((since, levels.len() as f64 * step));
    }
    merge(found, 0.25)
        .into_iter()
        .filter(|(a, b)| b - a >= 0.25)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_argument_vector_is_the_references_and_confined() {
        let argv = ffmpeg_argv(
            "http://127.0.0.1:9/t",
            12.0,
            30.0,
            &ListenConfig::default(),
            Some(1),
            true,
        );
        assert_eq!(
            argv,
            [
                "ffmpeg",
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-threads",
                "1",
                "-user_agent",
                "MediaBox/2.0",
                "-rw_timeout",
                "20000000",
                "-protocol_whitelist",
                "http,tcp,crypto",
                "-ss",
                "12.000",
                "-i",
                "http://127.0.0.1:9/t",
                "-t",
                "30.000",
                "-map",
                "0:a:1",
                "-vn",
                "-sn",
                "-dn",
                "-af",
                "pan=mono|c0=FC,highpass=f=200,lowpass=f=3400",
                "-ar",
                "8000",
                "-f",
                "s16le",
                "-",
            ]
        );
        let argv = ffmpeg_argv(
            "/films/a.mkv",
            -3.0,
            500.0,
            &ListenConfig::default(),
            None,
            false,
        );
        assert!(argv.contains(&"0.000".to_string()));
        assert!(argv.contains(&"120.000".to_string()));
        assert!(argv.contains(&"0:a:0?".to_string()));
        assert!(!argv.contains(&"-user_agent".to_string()));
    }

    #[test]
    fn centre_channels() {
        assert!(has_centre(Some(2), Some("5.1(side)")));
        assert!(!has_centre(Some(6), Some("stereo")));
        assert!(has_centre(Some(8), None));
        assert!(!has_centre(Some(2), None));
    }

    #[test]
    fn speech_is_what_stands_out_of_the_window() {
        // One second of quiet, half a second of tone, one of quiet.
        let mut samples = vec![10i16; RATE];
        samples.extend((0..RATE / 2).map(|i| if i % 2 == 0 { 8000 } else { -8000 }));
        samples.extend(vec![10i16; RATE]);
        let found = detect(&samples);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            (found[0].0 - 1.0).abs() < 0.03 && (found[0].1 - 1.5).abs() < 0.03,
            "{found:?}"
        );
        assert!(detect(&vec![0i16; RATE * 3]).is_empty());
    }
}
