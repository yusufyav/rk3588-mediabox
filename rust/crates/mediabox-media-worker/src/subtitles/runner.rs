//! The sync engine in a process of its own (`media/subtitles/runner.py`).
//!
//! The worker relays films to the player; a second or two of alignment per
//! round must not take a core the relay or the player needs, and has to be
//! killable. So the arithmetic runs in a child: this same binary, started
//! with [`SUBCOMMAND`], reading one JSON request on stdin and writing one
//! JSON answer on stdout. The child renices itself by 10, as the reference
//! did, sees none of the worker's provider credentials or proxy settings,
//! and does no network access: it has nothing to reach and no client.
//!
//! ```text
//! stdin   {"cues": [[s, e], ...], "windows": [...], "duration": s|null, "ratios": [...]|null}
//! stdout  {"result": SyncResult.as_dict(), "evidence": [...]}
//! stdin   {"task": "eligibility", "cues": [...], "reference": {...}, "videoRate": f|null,
//!          "duration": s|null, "reversedCues": n, "names": [...]}
//! stdout  {"verdict": Verdict.as_dict()}
//! stdin   {"task": "cross_check", "references": [{...}, {...}], "videoRate": f|null}
//! stdout  {"quality": "...", "offset": f|null}
//! ```

use super::child::{self, Spec, Stopped};
use super::eligibility::{self, Reference, Thresholds, Verdict};
use super::sync::{self, Interval, SyncResult, Window, align};
use crate::py;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

/// The first argument that makes the worker binary the engine.
pub const SUBCOMMAND: &str = "__mediabox-subtitle-engine";
pub const ALIGN_TIMEOUT: Duration = Duration::from_secs(180);
pub const EVALUATE_TIMEOUT: Duration = Duration::from_secs(120);
/// The most a request may be: a film's cues and forty windows are a few
/// hundred kilobytes.
pub const MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;
/// The most an answer may be.
pub const MAX_ANSWER_BYTES: usize = 8 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;

// ------------------------------------------------------------ the child

/// The engine's `main`: one request, one answer, exit status 0; anything
/// else is exit status 1 and one line on stderr.
pub fn main() -> std::process::ExitCode {
    // SAFETY: `nice` changes this process's own priority and nothing else.
    unsafe {
        libc::nice(10);
    }
    let mut raw = Vec::new();
    let read = std::io::stdin()
        .take(MAX_REQUEST_BYTES as u64 + 1)
        .read_to_end(&mut raw);
    let answer = match read {
        Ok(_) if raw.len() > MAX_REQUEST_BYTES => Err("the request is too large".to_string()),
        Ok(_) => serde_json::from_slice::<Value>(&raw)
            .map_err(|error| format!("the request is not JSON: {error}"))
            .and_then(|request| answer(&request)),
        Err(error) => Err(format!("the request could not be read: {error}")),
    };
    match answer {
        Ok(answer) => {
            let mut stdout = std::io::stdout().lock();
            if stdout
                .write_all(&py::json_dumps(&answer))
                .and_then(|()| stdout.flush())
                .is_err()
            {
                return std::process::ExitCode::FAILURE;
            }
            std::process::ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("{message}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn bad(what: &str) -> String {
    format!("malformed request: {what}")
}

fn float(value: &Value, what: &str) -> Result<f64, String> {
    py::float_of(value).ok_or_else(|| bad(what))
}

fn optional_float(value: Option<&Value>, what: &str) -> Result<Option<f64>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => float(value, what).map(Some),
    }
}

fn pairs(value: Option<&Value>, what: &str) -> Result<Vec<Interval>, String> {
    value
        .and_then(Value::as_array)
        .ok_or_else(|| bad(what))?
        .iter()
        .map(|pair| match pair.as_array().map(Vec::as_slice) {
            Some([a, b]) => Ok((float(a, what)?, float(b, what)?)),
            _ => Err(bad(what)),
        })
        .collect()
}

fn reference_of(payload: &Value) -> Result<Reference, String> {
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("reference.kind"))?;
    let times = payload
        .get("times")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("reference.times"))?
        .iter()
        .map(|t| float(t, "reference.times"))
        .collect::<Result<Vec<_>, _>>()?;
    let text = |key: &str| payload.get(key).and_then(Value::as_str).map(str::to_string);
    Ok(Reference {
        kind: kind.to_string(),
        times,
        track: payload.get("track").and_then(Value::as_i64),
        language: text("language"),
        codec: text("codec"),
        quality: text("quality").unwrap_or_else(|| "single".into()),
    })
}

/// The answer to one request, as the reference's `main` computed it.
pub fn answer(request: &Value) -> Result<Value, String> {
    let task = request.get("task").and_then(Value::as_str);
    let video_rate = optional_float(request.get("videoRate"), "videoRate")?;
    let th = Thresholds::default();
    if task == Some("cross_check") {
        let references = request
            .get("references")
            .and_then(Value::as_array)
            .filter(|r| r.len() == 2)
            .ok_or_else(|| bad("references"))?;
        let first = reference_of(&references[0])?;
        let second = reference_of(&references[1])?;
        let (quality, offset) = eligibility::cross_check_offset(&first, &second, video_rate, &th);
        return Ok(json!({"quality": quality, "offset": offset}));
    }
    if task == Some("eligibility") {
        let cues = pairs(request.get("cues"), "cues")?;
        let reference = reference_of(request.get("reference").ok_or_else(|| bad("reference"))?)?;
        let duration = optional_float(request.get("duration"), "duration")?;
        let reversed = match request.get("reversedCues") {
            Some(value) if py::truthy(value) => {
                py::int_of(value).ok_or_else(|| bad("reversedCues"))?
            }
            _ => 0,
        };
        let names: Vec<String> = match request.get("names") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        };
        let names: Vec<Option<&str>> = names.iter().map(|n| Some(n.as_str())).collect();
        let verdict = eligibility::evaluate(
            &cues,
            &reference,
            video_rate,
            duration,
            reversed.max(0) as usize,
            &names,
            &th,
        );
        return Ok(json!({"verdict": verdict.as_json()}));
    }
    let windows = request
        .get("windows")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("windows"))?
        .iter()
        .map(|w| {
            Ok(Window::new(
                float(
                    w.get("start").ok_or_else(|| bad("windows.start"))?,
                    "windows.start",
                )?,
                float(
                    w.get("end").ok_or_else(|| bad("windows.end"))?,
                    "windows.end",
                )?,
                pairs(w.get("speech"), "windows.speech")?,
            ))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let cues = pairs(request.get("cues"), "cues")?;
    let ratios = match request.get("ratios") {
        Some(Value::Array(items)) if !items.is_empty() => items
            .iter()
            .map(|r| float(r, "ratios"))
            .collect::<Result<Vec<_>, _>>()?,
        _ => sync::frame_rate_ratios(),
    };
    let duration = optional_float(request.get("duration"), "duration")?;
    let result = align(&cues, &windows, None, duration, &ratios);
    Ok(json!({"result": result.as_json(), "evidence": result.evidence}))
}

// ----------------------------------------------------------- the parent

/// How the engine is started: the worker's own binary unless a caller (a
/// test, whose own executable is not the worker) names it.
/// What `eligibility.evaluate` is told besides the cues and the reference.
#[derive(Debug, Clone, Copy)]
pub struct Facts<'a> {
    pub video_rate: Option<f64>,
    pub duration: Option<f64>,
    pub reversed_cues: usize,
    /// What the subtitle was called where it was found.
    pub names: &'a [Option<&'a str>],
}

#[derive(Debug, Clone)]
pub struct Engine {
    pub program: PathBuf,
}

impl Engine {
    pub fn current() -> std::io::Result<Self> {
        Ok(Self {
            program: std::env::current_exe()?,
        })
    }

    /// `align`, run in the engine. `Err` is the reference's `RuntimeError`.
    pub fn align(
        &self,
        cues: &[Interval],
        windows: &[Window],
        duration: Option<f64>,
        ratios: &[f64],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<SyncResult, String> {
        let request = json!({
            "cues": cues.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
            "windows": windows.iter().map(|w| json!({
                "start": w.start,
                "end": w.end,
                "speech": w.speech.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "duration": duration,
            "ratios": ratios,
        });
        let answer = self.run(&request, ALIGN_TIMEOUT, cancelled)?;
        let mut result = answer
            .get("result")
            .and_then(SyncResult::from_json)
            .ok_or_else(|| "the sync engine failed: an unreadable answer".to_string())?;
        result.evidence = match answer.get("evidence") {
            Some(Value::Array(items)) => items.clone(),
            _ => Vec::new(),
        };
        Ok(result)
    }

    /// `eligibility.evaluate`, run in the engine.
    pub fn evaluate(
        &self,
        cues: &[Interval],
        reference: &Reference,
        facts: &Facts<'_>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Verdict, String> {
        let request = json!({
            "task": "eligibility",
            "cues": cues.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
            "reference": reference_payload(reference),
            "videoRate": facts.video_rate,
            "duration": facts.duration,
            "reversedCues": facts.reversed_cues,
            "names": facts.names.iter().flatten().filter(|n| !n.is_empty()).collect::<Vec<_>>(),
        });
        let answer = self.run(&request, EVALUATE_TIMEOUT, cancelled)?;
        answer
            .get("verdict")
            .and_then(Verdict::from_json)
            .ok_or_else(|| "the sync engine failed: an unreadable answer".to_string())
    }

    /// `eligibility.cross_check_offset`, run in the engine.
    pub fn cross_check(
        &self,
        first: &Reference,
        second: &Reference,
        video_rate: Option<f64>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(String, Option<f64>), String> {
        let request = json!({
            "task": "cross_check",
            "references": [reference_payload(first), reference_payload(second)],
            "videoRate": video_rate,
        });
        let answer = self.run(&request, EVALUATE_TIMEOUT, cancelled)?;
        let quality = answer
            .get("quality")
            .map(py::py_str)
            .ok_or_else(|| "the sync engine failed: an unreadable answer".to_string())?;
        let offset = answer.get("offset").and_then(|o| match o {
            Value::Number(n) => n.as_f64(),
            _ => None,
        });
        Ok((quality, offset))
    }

    fn run(
        &self,
        request: &Value,
        timeout: Duration,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Value, String> {
        let payload = serde_json::to_vec(request)
            .map_err(|e| format!("the sync engine did not answer: {e}"))?;
        if payload.len() > MAX_REQUEST_BYTES {
            return Err("the sync engine did not answer: the request is too large".into());
        }
        let outcome = child::run(Spec {
            argv: vec![self.program.display().to_string(), SUBCOMMAND.to_string()],
            stdin: Some(payload),
            stdout_limit: MAX_ANSWER_BYTES,
            stderr_limit: MAX_STDERR_BYTES,
            stop_at_stdout_limit: false,
            timeout,
            // The engine renices itself.
            niceness: None,
            cancelled,
        })
        .map_err(|error| format!("the sync engine did not answer: {error}"))?;
        match outcome.stopped {
            Some(Stopped::TimedOut) => {
                return Err(format!(
                    "the sync engine did not answer: timed out after {} seconds",
                    timeout.as_secs()
                ));
            }
            Some(Stopped::Cancelled) => {
                return Err("the sync engine did not answer: cancelled".into());
            }
            None => {}
        }
        let succeeded = outcome.status.is_some_and(|status| status.success());
        if !succeeded {
            let text = String::from_utf8_lossy(&outcome.stderr).into_owned();
            let tail = py::strip(&text).lines().last().unwrap_or("").to_string();
            let tail = if tail.is_empty() {
                "no output".to_string()
            } else {
                tail
            };
            return Err(format!("the sync engine failed: {tail}"));
        }
        if outcome.stdout_truncated {
            return Err("the sync engine failed: the answer is too large".into());
        }
        serde_json::from_slice(&outcome.stdout)
            .map_err(|_| "the sync engine failed: an unreadable answer".to_string())
    }
}

fn reference_payload(reference: &Reference) -> Value {
    json!({
        "kind": reference.kind,
        "times": reference.times,
        "track": reference.track,
        "language": reference.language,
        "codec": reference.codec,
        "quality": reference.quality,
    })
}
