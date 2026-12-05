//! Where a subtitle's lines belong in the film, worked out from the sound
//! (`media/subtitles/sync.py`).
//!
//! `video_time = f(subtitle_time)` is one of: an offset, a line (a
//! frame-rate conversion), a piecewise offset (a different cut), or
//! rejected. Per sampled window, the score of a shift is the Pearson
//! correlation of the speech indicator and the shifted cue indicator,
//! accumulated exactly on a grid from the overlap trapezoids' corners.
//!
//! A port, not a rewrite: every threshold, every order of iteration and
//! every float operation is the reference's, including the ones where
//! Python's arithmetic is not the obvious Rust one (`pyfloat`).

use super::pyfloat::{self as pf, pow2};
use crate::py;
use serde_json::{Map, Value, json};

/// Changes whenever a change here could change an answer.
pub const ALGORITHM: &str = "mbsync-3";

/// Timing bases a whole frame-rate conversion away from the video's.
pub fn frame_rate_ratios() -> Vec<f64> {
    let ntsc = 24000.0 / 1001.0;
    vec![
        1.0,
        25.0 / ntsc,
        ntsc / 25.0,
        24.0 / ntsc,
        ntsc / 24.0,
        25.0 / 24.0,
        24.0 / 25.0,
    ]
}

pub type Interval = (f64, f64);
/// (first point, end point, centre offset) of one run of `segment_runs`.
type Run = (usize, usize, f64);

/// One sampled stretch of the film and where speech was heard in it.
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub start: f64,
    pub end: f64,
    pub speech: Vec<Interval>,
}

impl Window {
    pub fn new(start: f64, end: f64, speech: Vec<Interval>) -> Self {
        Self { start, end, speech }
    }

    pub fn length(&self) -> f64 {
        self.end - self.start
    }

    pub fn center(&self) -> f64 {
        (self.start + self.end) / 2.0
    }

    pub fn speech_fraction(&self) -> f64 {
        if self.length() <= 0.0 {
            return 0.0;
        }
        pf::sum(self.speech.iter().map(|(a, b)| b - a)) / self.length()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Params {
    pub search_range: f64,
    pub grid: f64,
    pub fine_grid: f64,
    pub inlier_tolerance: f64,
    pub speech_fraction_range: (f64, f64),
    pub min_cues_in_window: usize,
    pub min_speech_segments: usize,
    pub min_peak: f64,
    pub min_prominence: f64,
    pub rival_gap: f64,
    pub min_inliers: usize,
    pub min_windows_to_reject: usize,
    pub max_residual_slope: f64,
    pub strong_prominence: f64,
    pub full_significance: f64,
    pub edge_reach: f64,
    pub edge_margin: f64,
    pub max_unsupported: f64,
    pub min_segment_significance: f64,
    pub apply_threshold: f64,
    pub reject_threshold: f64,
    pub scale_windows: usize,
    pub rate_preference: f64,
    pub max_segments: usize,
    pub min_drift: f64,
    pub min_coverage: f64,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            search_range: 150.0,
            grid: 0.05,
            fine_grid: 0.01,
            inlier_tolerance: 0.35,
            speech_fraction_range: (0.04, 0.92),
            min_cues_in_window: 3,
            min_speech_segments: 3,
            min_peak: 0.18,
            min_prominence: 0.04,
            rival_gap: 1.5,
            min_inliers: 3,
            min_windows_to_reject: 12,
            max_residual_slope: 5e-4,
            strong_prominence: 0.10,
            full_significance: 8.0,
            edge_reach: 150.0,
            edge_margin: 0.03,
            max_unsupported: 0.20,
            min_segment_significance: 4.0,
            apply_threshold: 0.70,
            reject_threshold: 0.45,
            scale_windows: 16,
            rate_preference: 0.9,
            max_segments: 5,
            min_drift: 0.25,
            min_coverage: 0.25,
        }
    }
}

/// One region of the subtitle's own timeline and where it goes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Segment {
    pub source_start: f64,
    pub source_end: f64,
    pub scale: f64,
    pub offset: f64,
}

impl Segment {
    pub fn apply(&self, t: f64) -> f64 {
        self.scale * t + self.offset
    }

    pub fn as_json(&self) -> Value {
        let bound = |v: f64| {
            if v.is_infinite() {
                Value::Null
            } else {
                json!(pf::round(v, 3))
            }
        };
        json!({
            "sourceStart": bound(self.source_start),
            "sourceEnd": bound(self.source_end),
            "scale": pf::round(self.scale, 7),
            "offset": pf::round(self.offset, 3),
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Mapping {
    pub segments: Vec<Segment>,
}

impl Mapping {
    pub fn segment_for(&self, t: f64) -> &Segment {
        self.segments
            .iter()
            .find(|segment| t < segment.source_end)
            .unwrap_or_else(|| self.segments.last().expect("a mapping has a segment"))
    }

    pub fn map(&self, t: f64) -> f64 {
        self.segment_for(t).apply(t)
    }

    /// A `Document::remap` function: lines of a scene the video lost map on
    /// top of the lines after it and are dropped.
    pub fn cue_mapper(&self, cue_starts: &[f64]) -> impl Fn(f64, f64) -> Option<(f64, f64)> + '_ {
        let firsts: Vec<f64> = self.segments[1..]
            .iter()
            .map(|segment| {
                let inside: Vec<f64> = cue_starts
                    .iter()
                    .copied()
                    .filter(|t| segment.source_start <= *t && *t < segment.source_end)
                    .collect();
                if inside.is_empty() {
                    segment.apply(segment.source_start)
                } else {
                    segment.apply(inside.iter().copied().fold(inside[0], pf::min))
                }
            })
            .collect();
        move |start, end| {
            let index = self
                .segments
                .iter()
                .position(|segment| start < segment.source_end)
                .unwrap_or(self.segments.len() - 1);
            let segment = self.segments[index];
            let new_start = segment.apply(start);
            let mut new_end = segment.apply(end);
            for later in &firsts[index..] {
                if new_start >= later - 0.05 {
                    return None;
                }
                new_end = pf::min(new_end, later - 0.05);
            }
            Some((new_start, new_end))
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SyncResult {
    pub model: String,
    pub decision: String,
    pub confidence: f64,
    pub offset: f64,
    pub scale: f64,
    pub segments: Vec<Segment>,
    pub windows: i64,
    pub inliers: i64,
    pub reason: String,
    pub uncertain: Vec<Interval>,
    pub contested: Vec<Interval>,
    /// One entry per window with evidence; for the log and the tests.
    pub evidence: Vec<Value>,
}

impl SyncResult {
    pub fn new(model: &str, decision: &str, confidence: f64) -> Self {
        Self {
            model: model.into(),
            decision: decision.into(),
            confidence,
            offset: 0.0,
            scale: 1.0,
            segments: Vec::new(),
            windows: 0,
            inliers: 0,
            reason: String::new(),
            uncertain: Vec::new(),
            contested: Vec::new(),
            evidence: Vec::new(),
        }
    }

    pub fn rejected(decision: &str, reason: &str) -> Self {
        let mut result = Self::new("rejected", decision, 0.0);
        result.reason = reason.into();
        result
    }

    pub fn mapping(&self) -> Mapping {
        if !self.segments.is_empty() {
            return Mapping {
                segments: self.segments.clone(),
            };
        }
        Mapping {
            segments: vec![Segment {
                source_start: f64::NEG_INFINITY,
                source_end: f64::INFINITY,
                scale: self.scale,
                offset: self.offset,
            }],
        }
    }

    pub fn as_json(&self) -> Value {
        let spans = |spans: &[Interval]| -> Value {
            Value::Array(
                spans
                    .iter()
                    .map(|(a, b)| json!([pf::round(*a, 1), pf::round(*b, 1)]))
                    .collect(),
            )
        };
        json!({
            "algorithm": ALGORITHM,
            "model": self.model,
            "decision": self.decision,
            "confidence": pf::round(self.confidence, 3),
            "offset": pf::round(self.offset, 3),
            "scale": pf::round(self.scale, 7),
            "segments": self.segments.iter().map(Segment::as_json).collect::<Vec<_>>(),
            "windows": self.windows,
            "inliers": self.inliers,
            "reason": self.reason,
            "uncertain": spans(&self.uncertain),
            "contested": spans(&self.contested),
        })
    }

    /// `SyncResult.from_dict`: what a kept or isolated answer said.
    pub fn from_json(answer: &Value) -> Option<Self> {
        let float = |value: Option<&Value>, default: f64| -> Option<f64> {
            match value {
                None | Some(Value::Null) => Some(default),
                Some(v) => py::float_of(v),
            }
        };
        // `float(answer.get(key, default))`: a null that is there raises.
        let present = |value: Option<&Value>, default: f64| -> Option<f64> {
            value.map_or(Some(default), py::float_of)
        };
        let pairs = |value: Option<&Value>| -> Option<Vec<Interval>> {
            match value {
                None => Some(Vec::new()),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|pair| {
                        let pair = pair.as_array()?;
                        (pair.len() == 2)
                            .then(|| Some((py::float_of(&pair[0])?, py::float_of(&pair[1])?)))?
                    })
                    .collect(),
                Some(_) => None,
            }
        };
        let segments = match answer.get("segments") {
            None => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|s| {
                    Some(Segment {
                        source_start: float(s.get("sourceStart"), f64::NEG_INFINITY)?,
                        source_end: float(s.get("sourceEnd"), f64::INFINITY)?,
                        scale: py::float_of(s.get("scale")?)?,
                        offset: py::float_of(s.get("offset")?)?,
                    })
                })
                .collect::<Option<Vec<_>>>()?,
            Some(_) => return None,
        };
        Some(Self {
            model: py::py_str(answer.get("model")?),
            decision: py::py_str(answer.get("decision")?),
            confidence: py::float_of(answer.get("confidence")?)?,
            offset: present(answer.get("offset"), 0.0)?,
            scale: present(answer.get("scale"), 1.0)?,
            segments,
            windows: answer.get("windows").map_or(Some(0), py::int_of)?,
            inliers: answer.get("inliers").map_or(Some(0), py::int_of)?,
            reason: answer.get("reason").map(py::py_str).unwrap_or_default(),
            uncertain: pairs(answer.get("uncertain"))?,
            contested: pairs(answer.get("contested"))?,
            evidence: match answer.get("evidence") {
                Some(Value::Array(items)) => items.clone(),
                _ => Vec::new(),
            },
        })
    }
}

// ------------------------------------------------------------- intervals

fn sort_pairs(pairs: &mut [Interval]) {
    pairs.sort_by(|x, y| pf::order(&x.0, &y.0).then_with(|| pf::order(&x.1, &y.1)));
}

/// Sorted, disjoint union of `intervals`; neighbours closer than `gap` join.
pub fn merge(intervals: impl IntoIterator<Item = Interval>, gap: f64) -> Vec<Interval> {
    let mut all: Vec<Interval> = intervals.into_iter().collect();
    sort_pairs(&mut all);
    let mut merged: Vec<Interval> = Vec::new();
    for (start, end) in all {
        if end <= start {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && start <= last.1 + gap
        {
            last.1 = pf::max(last.1, end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

fn bisect_left(sorted: &[f64], x: f64) -> usize {
    sorted.partition_point(|v| *v < x)
}

fn bisect_right(sorted: &[f64], x: f64) -> usize {
    sorted.partition_point(|v| *v <= x)
}

// -------------------------------------------------------------- scoring

/// A piecewise-linear function on a uniform grid, built from its corners:
/// f(x) = sum c * max(0, x - t).
struct Grid {
    x0: f64,
    h: f64,
    a: Vec<f64>,
    b: Vec<f64>,
}

impl Grid {
    fn new(x0: f64, h: f64, n: usize) -> Self {
        Self {
            x0,
            h,
            a: vec![0.0; n],
            b: vec![0.0; n],
        }
    }

    fn ramp(&mut self, t: f64, c: f64) {
        let k = ((t - self.x0) / self.h - 1e-9).ceil();
        if k >= self.a.len() as f64 {
            return;
        }
        let k = if k < 0.0 { 0 } else { k as usize };
        self.a[k] += c;
        self.b[k] += c * (self.x0 - t);
    }

    /// Add |fixed ∩ (moving + d)| as a function of d.
    fn trapezoid(&mut self, fixed: Interval, moving: Interval) {
        let (p0, p1) = fixed;
        let (q0, q1) = moving;
        let m = pf::min(p1 - p0, q1 - q0);
        let t1 = p0 - q1;
        let t4 = p1 - q0;
        self.ramp(t1, 1.0);
        self.ramp(t1 + m, -1.0);
        self.ramp(t4 - m, -1.0);
        self.ramp(t4, 1.0);
    }

    /// `itertools.accumulate` is plain left-to-right addition.
    fn values(&self) -> Vec<f64> {
        let mut slope = 0.0;
        let mut base = 0.0;
        let mut out = Vec::with_capacity(self.a.len());
        for k in 0..self.a.len() {
            slope = if k == 0 { self.a[0] } else { slope + self.a[k] };
            base = if k == 0 { self.b[0] } else { base + self.b[k] };
            out.push(slope * k as f64 * self.h + base);
        }
        out
    }
}

/// Pearson correlation of speech and shifted cues over one window, per shift.
fn window_curve(
    window: &Window,
    cues: &[Interval],
    starts: &[f64],
    x0: f64,
    h: f64,
    n: usize,
    reach: f64,
) -> Option<Vec<f64>> {
    let lo = bisect_left(starts, window.start - reach - 60.0);
    let near: Vec<Interval> = cues[lo..]
        .iter()
        .take_while(|cue| cue.0 <= window.end + reach)
        .filter(|cue| cue.1 >= window.start - reach)
        .copied()
        .collect();
    if near.is_empty() {
        return None;
    }
    let mut overlap = Grid::new(x0, h, n);
    let mut coverage = Grid::new(x0, h, n);
    let frame = (window.start, window.end);
    for cue in &near {
        coverage.trapezoid(frame, *cue);
        for speech in &window.speech {
            overlap.trapezoid(*speech, *cue);
        }
    }
    let length = window.length();
    let px = pf::sum(window.speech.iter().map(|(a, b)| b - a)) / length;
    let vx = px * (1.0 - px);
    if vx <= 1e-9 {
        return None;
    }
    Some(
        overlap
            .values()
            .into_iter()
            .zip(coverage.values())
            .map(|(o, c)| {
                let py_ = c / length;
                let vy = py_ * (1.0 - py_);
                if vy <= 1e-6 {
                    0.0
                } else {
                    (o / length - px * py_) / (vx * vy).sqrt()
                }
            })
            .collect(),
    )
}

/// Best shift, its score, and the best score more than `rival_gap` away.
fn peak(curve: &[f64], x0: f64, h: f64, rival_gap: f64) -> (f64, f64, f64) {
    let best = pf::argmax(curve);
    let gap = pf::round_i64(rival_gap / h);
    let mut rival: Option<f64> = None;
    for (index, value) in curve.iter().enumerate() {
        if (index as i64 - best as i64).abs() > gap && rival.is_none_or(|r| *value > r) {
            rival = Some(*value);
        }
    }
    (x0 + best as f64 * h, curve[best], rival.unwrap_or(-1.0))
}

#[derive(Debug, Clone)]
struct Evidence {
    window: Window,
    curve: Vec<f64>,
    peak: f64,
    score: f64,
    rival: f64,
}

impl Evidence {
    fn prominence(&self) -> f64 {
        self.score - self.rival
    }
}

fn scaled_cues(cues: &[Interval], scale: f64) -> (Vec<Interval>, Vec<f64>) {
    let scaled = merge(cues.iter().map(|(a, b)| (scale * a, scale * b)), 0.0);
    let starts = scaled.iter().map(|(a, _)| *a).collect();
    (scaled, starts)
}

fn evidence_of(
    windows: &[Window],
    cues: &[Interval],
    scale: f64,
    params: &Params,
) -> Vec<Evidence> {
    let (scaled, starts) = scaled_cues(cues, scale);
    let reach = params.search_range;
    let h = params.grid;
    let n = (pf::round_i64(2.0 * reach / h) + 1) as usize;
    let x0 = -reach;
    let (low, high) = params.speech_fraction_range;
    let mut found = Vec::new();
    for window in windows {
        let fraction = window.speech_fraction();
        if window.length() <= 0.0 || !(low <= fraction && fraction <= high) {
            continue;
        }
        if window.speech.iter().filter(|(a, b)| b - a >= 0.3).count() < params.min_speech_segments {
            continue;
        }
        let in_reach = bisect_right(&starts, window.end + reach) as i64
            - bisect_left(&starts, window.start - reach) as i64;
        if in_reach < params.min_cues_in_window as i64 {
            continue;
        }
        let Some(curve) = window_curve(window, &scaled, &starts, x0, h, n, reach) else {
            continue;
        };
        let (at, score, rival) = peak(&curve, x0, h, params.rival_gap);
        found.push(Evidence {
            window: window.clone(),
            curve,
            peak: at,
            score,
            rival,
        });
    }
    found
}

/// The best shift near `around`, on the fine grid.
fn refine(evidence: &Evidence, cues: &[Interval], scale: f64, around: f64, params: &Params) -> f64 {
    let (scaled, starts) = scaled_cues(cues, scale);
    let span = params.grid * 3.0;
    let h = params.fine_grid;
    let n = (pf::round_i64(2.0 * span / h) + 1) as usize;
    let Some(curve) = window_curve(
        &evidence.window,
        &scaled,
        &starts,
        around - span,
        h,
        n,
        around.abs() + span + 1.0,
    ) else {
        return around;
    };
    around - span + pf::argmax(&curve) as f64 * h
}

fn good(evidence: &Evidence, params: &Params) -> bool {
    evidence.score >= params.min_peak && evidence.prominence() >= params.min_prominence
}

// -------------------------------------------------------------- fitting

/// -log10 of the chance that `agreeing` of `windows` agree this well.
fn significance(agreeing: usize, windows: usize, band: f64, reach: f64, freedom: f64) -> f64 {
    if agreeing < 2 || windows < agreeing {
        return 0.0;
    }
    let chance = pf::log10_comb(windows as u64, agreeing as u64)
        + (agreeing - 1) as f64 * pf::min(1.0, band / (2.0 * reach)).log10()
        + pf::max(1.0, freedom).log10();
    pf::max(0.0, -chance)
}

/// The constant shift most windows agree on, and which windows those are.
fn cluster(points: &[(f64, f64)], tolerance: f64) -> (f64, Vec<usize>) {
    let mut best: Option<(usize, f64, f64, Vec<usize>)> = None;
    for (_, anchor) in points {
        let members: Vec<f64> = points
            .iter()
            .map(|(_, p)| *p)
            .filter(|p| (p - anchor).abs() <= tolerance)
            .collect();
        let center = pf::median(&members);
        let inliers: Vec<usize> = (0..points.len())
            .filter(|&i| (points[i].1 - center).abs() <= tolerance)
            .collect();
        let spread = pf::sum(inliers.iter().map(|&i| (points[i].1 - center).abs()));
        let better = match &best {
            None => true,
            Some((count, _, best_spread, _)) => {
                inliers.len() > *count || (inliers.len() == *count && -spread > -best_spread)
            }
        };
        if better {
            best = Some((inliers.len(), center, spread, inliers));
        }
    }
    let (_, center, _, inliers) = best.expect("a cluster of at least one point");
    (center, inliers)
}

/// Slope, intercept and inliers of the line most shifts agree with.
fn fit_line(points: &[(f64, f64)], tolerance: f64, max_slope: f64) -> (f64, f64, Vec<usize>) {
    let mut best: Option<(usize, f64, f64, f64)> = None;
    for i in 0..points.len() {
        for j in i + 1..points.len() {
            let (ti, pi) = points[i];
            let (tj, pj) = points[j];
            if (tj - ti).abs() < 1.0 {
                continue;
            }
            let slope = (pj - pi) / (tj - ti);
            if slope.abs() > max_slope {
                continue;
            }
            let intercept = pi - slope * ti;
            let residuals: Vec<f64> = points
                .iter()
                .map(|(t, p)| (p - (slope * t + intercept)).abs())
                .collect();
            let count = residuals.iter().filter(|r| **r <= tolerance).count();
            let error = pf::sum(residuals.iter().map(|r| pf::min(*r, tolerance)));
            let better = match best {
                None => true,
                Some((c, _, _, e)) => count > c || (count == c && -error > -e),
            };
            if better {
                best = Some((count, slope, intercept, error));
            }
        }
    }
    let Some((_, mut slope, mut intercept, _)) = best else {
        let shifts: Vec<f64> = points.iter().map(|(_, p)| *p).collect();
        return (0.0, pf::median(&shifts), Vec::new());
    };
    let within = |slope: f64, intercept: f64| -> Vec<usize> {
        (0..points.len())
            .filter(|&i| (points[i].1 - (slope * points[i].0 + intercept)).abs() <= tolerance)
            .collect()
    };
    let mut inliers = within(slope, intercept);
    if inliers.len() >= 2 {
        let xs: Vec<f64> = inliers.iter().map(|&i| points[i].0).collect();
        let ys: Vec<f64> = inliers.iter().map(|&i| points[i].1).collect();
        let mx = pf::sum(xs.iter().copied()) / xs.len() as f64;
        let my = pf::sum(ys.iter().copied()) / ys.len() as f64;
        let sxx = pf::sum(xs.iter().map(|x| pow2(x - mx)));
        if sxx > 1e-6 {
            let fitted = pf::sum(xs.iter().zip(&ys).map(|(x, y)| (x - mx) * (y - my))) / sxx;
            if fitted.abs() <= max_slope {
                slope = fitted;
                intercept = my - fitted * mx;
            }
        }
        inliers = within(slope, intercept);
    }
    (slope, intercept, inliers)
}

/// Time-ordered shifts split into runs of constant offset.
fn segment_runs(
    points: &[(f64, f64)],
    tolerance: f64,
    max_segments: usize,
) -> Vec<(usize, usize, f64)> {
    let n = points.len();
    let cap = pow2(4.0 * tolerance);
    let penalty = 1.5 * cap;
    let cost = |i: usize, j: usize| -> (f64, f64) {
        let values: Vec<f64> = points[i..j].iter().map(|(_, p)| *p).collect();
        let center = pf::median(&values);
        (
            pf::sum(values.iter().map(|v| pf::min(pow2(v - center), cap))),
            center,
        )
    };
    let mut best: Vec<Option<(f64, Vec<Run>)>> = vec![None; n + 1];
    best[0] = Some((0.0, Vec::new()));
    for j in 2..=n {
        for i in 0..j - 1 {
            let Some((previous_total, previous_runs)) = best[i].clone() else {
                continue;
            };
            if previous_runs.len() >= max_segments {
                continue;
            }
            let (run_cost, center) = cost(i, j);
            let total = previous_total
                + run_cost
                + if previous_runs.is_empty() {
                    0.0
                } else {
                    penalty
                };
            if best[j].as_ref().is_none_or(|(t, _)| total < *t) {
                let mut runs = previous_runs;
                runs.push((i, j, center));
                best[j] = Some((total, runs));
            }
        }
    }
    match best[n].take() {
        Some((_, runs)) => runs,
        None => {
            let shifts: Vec<f64> = points.iter().map(|(_, p)| *p).collect();
            vec![(0, n, pf::median(&shifts))]
        }
    }
}

// -------------------------------------------------------------- the answer

/// Cues as they relate to speech: the reading-time tail trimmed.
fn trim(cues: &[Interval]) -> Vec<Interval> {
    cues.iter()
        .filter(|(start, end)| end > start)
        .map(|(start, end)| (*start, pf::max(start + 0.5 * (end - start), end - 0.4)))
        .collect()
}

/// Whether the subtitle reaches far enough into the film to be the film's.
pub fn covers(cues: &[Interval], duration: f64, params: &Params) -> bool {
    let last = cues
        .iter()
        .map(|(_, end)| *end)
        .fold(None, |best: Option<f64>, end| {
            Some(best.map_or(end, |b| pf::max(b, end)))
        });
    last.unwrap_or(0.0) >= params.min_coverage * duration
}

fn agreement(found: &[Evidence]) -> f64 {
    if found.is_empty() {
        return -1.0;
    }
    let total = column_sums(found);
    total.iter().copied().fold(total[0], pf::max) / found.len() as f64
}

/// `[sum(curve) for curve in zip(*(e.curve for e in evidence))]`.
fn column_sums(found: &[Evidence]) -> Vec<f64> {
    let n = found.iter().map(|e| e.curve.len()).min().unwrap_or(0);
    (0..n)
        .map(|k| pf::sum(found.iter().map(|e| e.curve[k])))
        .collect()
}

/// How the subtitle's timeline maps onto the film, and how sure that is.
pub fn align(
    cues: &[Interval],
    windows: &[Window],
    params: Option<&Params>,
    duration: Option<f64>,
    ratios: &[f64],
) -> SyncResult {
    let default = Params::default();
    let params = params.unwrap_or(&default);
    let ratios: Vec<f64> = if ratios.is_empty() {
        vec![1.0]
    } else {
        ratios.to_vec()
    };
    let original: Vec<Interval> = cues.iter().copied().filter(|(s, e)| e > s).collect();
    if original.len() < 2 * params.min_cues_in_window {
        return SyncResult::rejected("reject", "too-few-cues");
    }
    let duration = duration.filter(|d| *d != 0.0);
    if let Some(duration) = duration
        && !covers(&original, duration, params)
    {
        return SyncResult::rejected("reject", "does-not-cover-film");
    }
    let cues = trim(&original);

    let mut ordered = windows.to_vec();
    ordered.sort_by(|a, b| pf::order(&a.start, &b.start));
    let step = 1.max(ordered.len().div_ceil(params.scale_windows));
    let sample: Vec<Window> = ordered.iter().step_by(step).cloned().collect();
    let mut values: Vec<(f64, f64)> = Vec::new();
    for scale in &ratios {
        let evidence = evidence_of(&sample, &cues, *scale, params);
        if evidence.is_empty() {
            continue;
        }
        let total = column_sums(&evidence);
        let value = total.iter().copied().fold(total[0], pf::max) / evidence.len() as f64;
        match values.iter_mut().find(|(s, _)| s == scale) {
            Some(entry) => entry.1 = value,
            None => values.push((*scale, value)),
        }
    }
    if values.is_empty() {
        return SyncResult::rejected("gather", "no-evidence");
    }
    let mut scale = values[0].0;
    let mut best_value = values[0].1;
    for (s, v) in &values[1..] {
        if *v > best_value {
            scale = *s;
            best_value = *v;
        }
    }
    let mut evidence = evidence_of(&ordered, &cues, scale, params);
    if scale != 1.0 && sample.len() < ordered.len() {
        let native = evidence_of(&ordered, &cues, 1.0, params);
        if agreement(&native) >= params.rate_preference * agreement(&evidence) {
            scale = 1.0;
            evidence = native;
        }
    } else if scale != 1.0 {
        let native = values
            .iter()
            .find(|(s, _)| *s == 1.0)
            .map_or(-1.0, |(_, v)| *v);
        if native >= params.rate_preference * best_value {
            scale = 1.0;
            evidence = evidence_of(&ordered, &cues, 1.0, params);
        }
    }

    let log: Vec<Value> = evidence
        .iter()
        .map(|e| {
            let mut entry = Map::new();
            entry.insert("at".into(), json!(pf::round(e.window.center(), 1)));
            entry.insert("shift".into(), json!(pf::round(e.peak, 3)));
            entry.insert("score".into(), json!(pf::round(e.score, 3)));
            entry.insert("prominence".into(), json!(pf::round(e.prominence(), 3)));
            Value::Object(entry)
        })
        .collect();
    let mut good_ones: Vec<Evidence> = evidence
        .iter()
        .filter(|e| good(e, params))
        .cloned()
        .collect();
    let enough = good_ones.len() >= params.min_windows_to_reject;
    if good_ones.len() < params.min_inliers {
        let mut result =
            SyncResult::rejected(if enough { "reject" } else { "gather" }, "weak-evidence");
        result.windows = evidence.len() as i64;
        result.evidence = log;
        return result;
    }

    for e in &mut good_ones {
        e.peak = refine(e, &cues, scale, e.peak, params);
    }
    let mut points: Vec<(f64, f64)> = good_ones
        .iter()
        .map(|e| (e.window.center(), e.peak))
        .collect();
    sort_pairs(&mut points);
    let n = points.len();
    let tolerance = params.inlier_tolerance;
    let band = 2.0 * tolerance;
    let reach = params.search_range;
    let scales = ratios.len() as f64;
    let span = points[n - 1].0 - points[0].0;

    let (_, offset_inliers) = cluster(&points, tolerance);
    let offset_sig = significance(offset_inliers.len(), n, band, reach, scales);

    let (slope, intercept, line_inliers) = fit_line(&points, tolerance, params.max_residual_slope);
    let freedom = scales * pf::max(1.0, params.max_residual_slope * span / tolerance);
    let line_sig = significance(line_inliers.len(), n, band, reach, freedom);

    let runs = if n >= 4 {
        segment_runs(&points, tolerance, params.max_segments)
    } else {
        Vec::new()
    };
    let mut piece_sig = 0.0;
    let mut piece_inliers: Vec<usize> = Vec::new();
    let mut weakest = 0.0;
    if runs.len() > 1 {
        let mut sigs = Vec::new();
        for (i, j, run_center) in &runs {
            let members: Vec<usize> = (*i..*j)
                .filter(|&k| (points[k].1 - run_center).abs() <= tolerance)
                .collect();
            sigs.push(significance(members.len(), j - i, band, reach, 1.0));
            piece_inliers.extend(members);
        }
        weakest = sigs.iter().copied().fold(sigs[0], pf::min);
        piece_sig = pf::max(
            0.0,
            pf::sum(sigs.iter().copied())
                - pf::log10_comb(n as u64 - 1, runs.len() as u64 - 1)
                - scales.log10(),
        );
    }

    let single_sig = pf::max(offset_sig, line_sig);
    let largest_single = if line_inliers.len() > offset_inliers.len() {
        line_inliers.len()
    } else {
        offset_inliers.len()
    };
    let use_piecewise = runs.len() > 1
        && weakest >= params.min_segment_significance
        && piece_inliers.len() >= largest_single + 2
        && piece_sig > single_sig;
    let use_line = !use_piecewise
        && line_sig > offset_sig + 1.0
        && line_inliers.len() >= offset_inliers.len() + 2;
    let (inliers, significance_of_model) = if use_piecewise {
        let mut sorted = piece_inliers.clone();
        sorted.sort_unstable();
        (sorted, piece_sig)
    } else if use_line {
        (line_inliers.clone(), line_sig)
    } else {
        (offset_inliers.clone(), offset_sig)
    };

    // `{e.window.center: e for e in good}`: the last of equal centres wins.
    let by_center = |center: f64| -> &Evidence {
        good_ones
            .iter()
            .rev()
            .find(|e| e.window.center() == center)
            .expect("every point is a good window's")
    };
    let explained: Vec<f64> = inliers.iter().map(|&i| points[i].0).collect();
    let unexplained = good_ones
        .iter()
        .filter(|e| e.prominence() >= params.strong_prominence)
        .filter(|e| !explained.contains(&e.window.center()))
        .count();
    let dominance = inliers.len() as f64 / (inliers.len() + unexplained) as f64;
    let confidence = pf::min(1.0, significance_of_model / params.full_significance) * dominance;
    let inside = |k: usize| inliers.contains(&k);
    let outliers: Vec<usize> = (0..n).filter(|&k| !inside(k)).collect();
    let mut structure = false;
    'pairs: for (x, &a) in outliers.iter().enumerate() {
        for &b in &outliers[x + 1..] {
            if (points[a].1 - points[b].1).abs() <= 2.0 * tolerance && !(a + 1..b).any(inside) {
                structure = true;
                break 'pairs;
            }
        }
    }
    let lengths: Vec<f64> = evidence.iter().map(|e| e.window.length()).collect();
    let length = pf::median(&lengths);
    let end = match duration {
        Some(duration) => duration,
        None => original
            .iter()
            .map(|(_, b)| *b)
            .fold(original[0].1, pf::max),
    };
    let (low, high) = (end * params.edge_margin, end * (1.0 - params.edge_margin));
    let mut contested: Vec<Interval> = Vec::new();
    for &k in &outliers {
        if by_center(points[k].0).prominence() < params.strong_prominence {
            continue;
        }
        let before = inliers.iter().any(|&i| i < k);
        let after = inliers.iter().any(|&i| i > k);
        if before && after {
            continue;
        }
        let t = points[k].0;
        let region = if after {
            (
                pf::max(low, t - length / 2.0 - params.edge_reach),
                t - length / 2.0,
            )
        } else {
            (
                t + length / 2.0,
                pf::min(high, t + length / 2.0 + params.edge_reach),
            )
        };
        if region.1 - region.0 >= length {
            contested.push(region);
        }
    }
    // `[points[i][0] for i in set(inliers)]`, in the set's own order.
    let supported: Vec<f64> = pf::int_set_order(&inliers)
        .into_iter()
        .map(|i| points[i].0)
        .collect();
    if !supported.is_empty() {
        if supported[0] - length / 2.0 - low > params.max_unsupported * end {
            contested.push((low, supported[0] - length / 2.0));
        }
        let last = supported[supported.len() - 1];
        if high - last - length / 2.0 > params.max_unsupported * end {
            contested.push((last + length / 2.0, high));
        }
        for pair in supported.windows(2) {
            let (before, after) = (pair[0], pair[1]);
            if after - before <= params.max_unsupported * end {
                continue;
            }
            let between = outliers
                .iter()
                .filter(|&&k| before < points[k].0 && points[k].0 < after)
                .count();
            if between >= 2 {
                contested.push((before + length / 2.0, after - length / 2.0));
            }
        }
    }

    let mut result = SyncResult::new("rejected", "reject", confidence);
    result.windows = evidence.len() as i64;
    result.inliers = inliers.len() as i64;
    result.evidence = log;

    if use_piecewise {
        result.model = "piecewise".into();
        let (segments, uncertain) = piecewise_segments(&points, &runs, &inliers, scale, &original);
        result.offset = segments[0].offset;
        result.scale = segments[0].scale;
        result.segments = segments;
        result.uncertain = uncertain;
    } else if use_line && slope.abs() * span >= params.min_drift {
        result.offset = intercept / (1.0 - slope);
        result.scale = scale / (1.0 - slope);
        result.model = "linear".into();
    } else {
        let shifts: Vec<f64> = inliers.iter().map(|&i| points[i].1).collect();
        result.offset = pf::median(&shifts);
        result.scale = scale;
        result.model = if (scale - 1.0).abs() < 1e-9 {
            "offset"
        } else {
            "linear"
        }
        .into();
    }

    let reject = |result: &mut SyncResult, reason: &str| {
        result.decision = "reject".into();
        result.model = "rejected".into();
        result.reason = reason.into();
    };
    let gather = |result: &mut SyncResult, reason: &str| {
        result.decision = "gather".into();
        result.reason = reason.into();
    };
    let any_contested = !contested.is_empty();
    result.contested = contested;
    if structure && !enough {
        gather(&mut result, "unexplained-region");
    } else if structure {
        reject(&mut result, "unexplained-region");
    } else if confidence < params.reject_threshold {
        if enough {
            reject(&mut result, "low-confidence");
        } else {
            gather(&mut result, "needs-more-evidence");
        }
    } else if any_contested {
        gather(&mut result, "unsupported-edge");
    } else if inliers.len() >= params.min_inliers && confidence >= params.apply_threshold {
        result.decision = "apply".into();
        result.reason = "confident".into();
    } else {
        gather(&mut result, "needs-more-evidence");
    }
    result
}

/// Runs of shifts in video time as regions of the subtitle's own time.
fn piecewise_segments(
    points: &[(f64, f64)],
    runs: &[(usize, usize, f64)],
    inliers: &[usize],
    scale: f64,
    cues: &[Interval],
) -> (Vec<Segment>, Vec<Interval>) {
    let starts = pf::sorted(cues.iter().map(|(a, _)| *a));
    let mut segments = Vec::new();
    let mut uncertain = Vec::new();
    let mut source_start = f64::NEG_INFINITY;
    for (index, &(i, j, center)) in runs.iter().enumerate() {
        if index == runs.len() - 1 {
            segments.push(Segment {
                source_start,
                source_end: f64::INFINITY,
                scale,
                offset: center,
            });
            break;
        }
        let (next_start, next_end, next_center) = runs[index + 1];
        let mut mine: Vec<usize> = (i..j).filter(|k| inliers.contains(k)).collect();
        if mine.is_empty() {
            mine = vec![j - 1];
        }
        let mut theirs: Vec<usize> = (next_start..next_end)
            .filter(|k| inliers.contains(k))
            .collect();
        if theirs.is_empty() {
            theirs = vec![next_start];
        }
        let last_video = points[*mine.last().expect("not empty")].0;
        let first_video = points[theirs[0]].0;
        uncertain.push((last_video, first_video));
        let lo = (last_video - center) / scale;
        let hi = (first_video - next_center) / scale;
        let (a, b) = (pf::min(lo, hi), pf::max(lo, hi));
        let inside: Vec<f64> = starts
            .iter()
            .copied()
            .filter(|t| a <= *t && *t <= b)
            .collect();
        let mut boundary = (a + b) / 2.0;
        if inside.len() >= 2 {
            // `max((gap, k))`: the widest pause, the later one of equals.
            let mut best = 0;
            for k in 1..inside.len() - 1 {
                let gap = inside[k + 1] - inside[k];
                let best_gap = inside[best + 1] - inside[best];
                if gap >= best_gap {
                    best = k;
                }
            }
            boundary = (inside[best] + inside[best + 1]) / 2.0;
        }
        segments.push(Segment {
            source_start,
            source_end: boundary,
            scale,
            offset: center,
        });
        source_start = boundary;
    }
    (segments, uncertain)
}

// ------------------------------------------------------------- listening

fn free_of(start: f64, length: f64, blocked: &[Interval]) -> bool {
    blocked
        .iter()
        .all(|(a, b)| start + length <= *a || start >= *b)
}

/// Where to listen next.
pub fn plan_windows(
    duration: f64,
    count: usize,
    length: f64,
    taken: &[Interval],
    seekable: bool,
    available_until: Option<f64>,
    margin: f64,
) -> Vec<Interval> {
    if duration <= 0.0 || count == 0 || length <= 0.0 {
        return Vec::new();
    }
    let begin = duration * margin;
    let mut finish = duration * (1.0 - margin);
    if !seekable {
        finish = pf::min(finish, available_until.unwrap_or(0.0));
    }
    if finish - begin < length {
        return Vec::new();
    }
    let taken = merge(taken.iter().copied(), 0.0);
    let mut chosen: Vec<Interval> = Vec::new();
    if seekable {
        for _ in 0..count {
            let mut spans: Vec<Interval> = Vec::new();
            let blocked = merge(taken.iter().copied().chain(chosen.iter().copied()), 0.0);
            let mut cursor = begin;
            for (a, b) in blocked {
                if a > cursor {
                    spans.push((cursor, pf::min(a, finish)));
                }
                cursor = pf::max(cursor, b);
            }
            if cursor < finish {
                spans.push((cursor, finish));
            }
            spans.retain(|(a, b)| b - a >= length);
            if spans.is_empty() {
                break;
            }
            let mut widest = spans[0];
            for span in &spans[1..] {
                if span.1 - span.0 > widest.1 - widest.0 {
                    widest = *span;
                }
            }
            let start = (widest.0 + widest.1) / 2.0 - length / 2.0;
            chosen.push((start, start + length));
        }
        sort_pairs(&mut chosen);
        return chosen;
    }
    let mut start = finish - length;
    let spacing = pf::max(length * 3.0, 60.0);
    while start >= begin && chosen.len() < count {
        if free_of(start, length, &taken) {
            chosen.push((start, start + length));
            start -= spacing;
        } else {
            start -= length;
        }
    }
    sort_pairs(&mut chosen);
    chosen
}

/// One more window inside each boundary stretch that is still wide.
pub fn refine_windows(uncertain: &[Interval], length: f64, taken: &[Interval]) -> Vec<Interval> {
    let mut chosen: Vec<Interval> = Vec::new();
    let taken = merge(taken.iter().copied(), 0.0);
    for (a, b) in uncertain {
        if b - a < 3.0 * length {
            continue;
        }
        for fraction in [0.5, 0.25, 0.75, 0.125, 0.375, 0.625, 0.875] {
            let start = a + (b - a) * fraction - length / 2.0;
            let blocked: Vec<Interval> = taken.iter().chain(chosen.iter()).copied().collect();
            if free_of(start, length, &blocked) {
                chosen.push((start, start + length));
                break;
            }
        }
    }
    chosen
}

/// The first free window in each contested stretch.
pub fn contest_windows(regions: &[Interval], length: f64, taken: &[Interval]) -> Vec<Interval> {
    let mut chosen: Vec<Interval> = Vec::new();
    let blocked = merge(taken.iter().copied(), 0.0);
    for (a, b) in regions {
        let anchors: Vec<f64> = if b - a >= 4.0 * length {
            vec![*a, (a + b) / 2.0 - length / 2.0]
        } else {
            vec![*a]
        };
        for anchor in anchors {
            let mut start = anchor;
            while start + length <= b + 1e-6 {
                let all: Vec<Interval> = blocked.iter().chain(chosen.iter()).copied().collect();
                if free_of(start, length, &all) {
                    chosen.push((start, start + length));
                    break;
                }
                start += length / 2.0;
            }
        }
    }
    chosen
}

/// The staged listening plan's knobs.
#[derive(Debug, Clone, Copy)]
pub struct Plan {
    pub length: f64,
    pub first: usize,
    pub more: usize,
    pub most: usize,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            length: 30.0,
            first: 16,
            more: 8,
            most: 40,
        }
    }
}

/// What to listen to after `result`, or nothing when listening is done.
pub fn next_windows(
    result: Option<&SyncResult>,
    duration: f64,
    taken: &[Interval],
    seekable: bool,
    available_until: Option<f64>,
    plan: Plan,
) -> Vec<Interval> {
    let budget = plan.most as i64 - taken.len() as i64;
    if budget <= 0 {
        return Vec::new();
    }
    let budget = budget as usize;
    let Some(result) = result else {
        return plan_windows(
            duration,
            plan.first.min(budget),
            plan.length,
            taken,
            seekable,
            available_until,
            0.03,
        );
    };
    if result.decision == "reject" {
        return Vec::new();
    }
    let limit = available_until.unwrap_or(0.0);
    if !result.contested.is_empty() && result.decision != "apply" {
        let mut beyond = contest_windows(&result.contested, plan.length, taken);
        if !seekable {
            beyond.retain(|span| span.1 <= limit);
        }
        if !beyond.is_empty() {
            beyond.truncate(budget);
            return beyond;
        }
    }
    if !result.uncertain.is_empty() {
        let mut refined = refine_windows(&result.uncertain, plan.length, taken);
        if !seekable {
            refined.retain(|span| span.1 <= limit);
        }
        refined.truncate(budget);
        if !refined.is_empty() || result.decision == "apply" {
            return refined;
        }
    }
    if result.decision == "apply" {
        return Vec::new();
    }
    plan_windows(
        duration,
        plan.more.min(budget),
        plan.length,
        taken,
        seekable,
        available_until,
        0.03,
    )
}
