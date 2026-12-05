//! Whether an external subtitle belongs to this video at all, before timing
//! it (`media/subtitles/eligibility.py`).
//!
//! In order: PARTIAL, WRONG RELEASE, TIMEBASE, ACCEPT; anything that cannot
//! be told apart reliably is INCONCLUSIVE. The model is
//! `t_video = ratio * t_subtitle + offset`, `ratio = F_sub / F_video`.
//!
//! A port: thresholds, reason codes, metric names and the order metrics are
//! written in are the reference's, and so is its float arithmetic
//! (`pyfloat`).

use super::pattern::{self, Tok};
use super::pyfloat::{self as pf, pow2};
use crate::py;
use crate::stremio::models::ProviderDetails;
use serde_json::{Map, Value, json};

/// (time, offset, z) of one window, as `windows` measures them.
type Measure = (f64, f64, f64);

/// Part of every cache key an answer of this module goes into.
pub const VERSION: &str = "mbelig-4";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eligibility {
    AcceptTimelineCompatible,
    RejectPartial,
    RejectTimebaseMismatch,
    RejectWrongRelease,
    RejectDuplicate,
    Inconclusive,
}

impl Eligibility {
    pub fn value(self) -> &'static str {
        match self {
            Self::AcceptTimelineCompatible => "ACCEPT_TIMELINE_COMPATIBLE",
            Self::RejectPartial => "REJECT_PARTIAL",
            Self::RejectTimebaseMismatch => "REJECT_TIMEBASE_MISMATCH",
            Self::RejectWrongRelease => "REJECT_WRONG_RELEASE",
            Self::RejectDuplicate => "REJECT_DUPLICATE",
            Self::Inconclusive => "INCONCLUSIVE",
        }
    }

    /// `Eligibility(value)`: `None` where Python raises `ValueError`.
    pub fn parse(value: &str) -> Option<Self> {
        [
            Self::AcceptTimelineCompatible,
            Self::RejectPartial,
            Self::RejectTimebaseMismatch,
            Self::RejectWrongRelease,
            Self::RejectDuplicate,
            Self::Inconclusive,
        ]
        .into_iter()
        .find(|e| e.value() == value)
    }

    pub fn accepted(self) -> bool {
        self == Self::AcceptTimelineCompatible
    }
}

/// The rates a subtitle's timeline may have been made for.
pub fn canonical_rates() -> [(&'static str, f64); 5] {
    [
        ("23.976", 24000.0 / 1001.0),
        ("24", 24.0),
        ("25", 25.0),
        ("29.97", 30000.0 / 1001.0),
        ("30", 30.0),
    ]
}

/// Every decision boundary of the pre-filter, in one place.
#[derive(Debug, Clone, PartialEq)]
pub struct Thresholds {
    pub rate_snap: f64,
    pub family_span: f64,
    pub grid: f64,
    pub tolerance: f64,
    pub global_reach: f64,
    pub window_reach: f64,
    pub min_coverage: f64,
    pub partial_uncovered: f64,
    pub partial_slack: f64,
    pub partial_tail: f64,
    pub partial_abrupt: f64,
    pub partial_continues: f64,
    pub partial_dominant: f64,
    pub partial_named_uncovered: f64,
    pub partial_named_coverage: f64,
    pub min_global_z: f64,
    pub min_z_margin: f64,
    pub windows: usize,
    pub min_window_points: usize,
    pub window_min_z: f64,
    pub min_reliable_windows: usize,
    pub outside_margin: f64,
    pub max_outside_cues: usize,
    pub max_reversed_cues: usize,
    pub step_min: f64,
    pub step_min_side: usize,
    pub step_fit_advantage: f64,
    pub max_residual_drift: f64,
    pub max_window_rms: f64,
    pub min_reference_events: usize,
    pub min_second_reference_events: usize,
    pub linear_ratio_tolerance: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            rate_snap: 2e-4,
            family_span: 0.10,
            grid: 0.02,
            tolerance: 0.10,
            global_reach: 150.0,
            window_reach: 15.0,
            min_coverage: 0.25,
            partial_uncovered: 0.25,
            partial_slack: 60.0,
            partial_tail: 300.0,
            partial_abrupt: 0.5,
            partial_continues: 0.5,
            partial_dominant: 0.4,
            partial_named_uncovered: 0.15,
            partial_named_coverage: 0.75,
            min_global_z: 8.0,
            min_z_margin: 3.0,
            windows: 12,
            min_window_points: 15,
            window_min_z: 5.0,
            min_reliable_windows: 5,
            outside_margin: 2.0,
            max_outside_cues: 3,
            max_reversed_cues: 2,
            step_min: 1.5,
            step_min_side: 2,
            step_fit_advantage: 0.5,
            max_residual_drift: 1.0,
            max_window_rms: 0.6,
            min_reference_events: 200,
            min_second_reference_events: 60,
            linear_ratio_tolerance: 3e-4,
        }
    }
}

/// `_FIRST_PART`: CD1, CD 1, Disc1, Part 1, Pt.1, 1of2, 1/2.
const FIRST_PART: &[&[Tok]] = &[
    &[
        Tok::NotAfterAlnum,
        Tok::Text("cd"),
        Tok::Run(" ._-"),
        Tok::OptSet("0"),
        Tok::Text("1"),
        Tok::NotBeforeDigit,
    ],
    &[
        Tok::NotAfterAlnum,
        Tok::Text("disc"),
        Tok::Run(" ._-"),
        Tok::OptSet("0"),
        Tok::Text("1"),
        Tok::NotBeforeDigit,
    ],
    &[
        Tok::NotAfterAlnum,
        Tok::Text("disk"),
        Tok::Run(" ._-"),
        Tok::OptSet("0"),
        Tok::Text("1"),
        Tok::NotBeforeDigit,
    ],
    &[
        Tok::NotAfterAlnum,
        Tok::Text("part"),
        Tok::Run(" ._-"),
        Tok::OptSet("0"),
        Tok::Text("1"),
        Tok::NotBeforeDigit,
    ],
    &[
        Tok::NotAfterAlnum,
        Tok::Text("pt"),
        Tok::Run(" ._-"),
        Tok::OptSet("0"),
        Tok::Text("1"),
        Tok::NotBeforeDigit,
    ],
    &[
        Tok::NotAfterDigit,
        Tok::Text("1"),
        Tok::Run(" ._-"),
        Tok::Text("of"),
        Tok::Run(" ._-"),
        Tok::Set("2-9"),
        Tok::NotBeforeDigit,
    ],
    &[
        Tok::NotAfterDigit,
        Tok::Text("1"),
        Tok::Run(" ._-"),
        Tok::Text("/"),
        Tok::Run(" ._-"),
        Tok::Set("2-9"),
        Tok::NotBeforeDigit,
    ],
];

// ----------------------------------------------------------------- inputs

/// An embedded track's activity: when its events are, in video time.
#[derive(Debug, Clone, PartialEq)]
pub struct Reference {
    /// "picture" (a show and a clear packet per line) or "text".
    pub kind: String,
    pub times: Vec<f64>,
    pub track: Option<i64>,
    pub language: Option<String>,
    pub codec: Option<String>,
    /// "confirmed", "single" or "ambiguous".
    pub quality: String,
}

impl Reference {
    pub fn new(kind: &str, times: Vec<f64>, track: Option<i64>) -> Self {
        Self {
            kind: kind.into(),
            times,
            track,
            language: None,
            codec: None,
            quality: "single".into(),
        }
    }

    pub fn label(&self) -> String {
        format!("embedded-{}", self.kind)
    }

    pub fn as_json(&self) -> Value {
        json!({
            "kind": self.kind,
            "track": self.track,
            "language": self.language,
            "codec": self.codec,
            "events": self.times.len(),
            "quality": self.quality,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub result: Eligibility,
    pub reason: String,
    pub reference: String,
    pub ratio: Option<f64>,
    pub ratio_label: Option<String>,
    pub offset: Option<f64>,
    pub video_rate: Option<f64>,
    pub metrics: Map<String, Value>,
}

impl Verdict {
    pub fn new(
        result: Eligibility,
        reason: &str,
        reference: &str,
        video_rate: Option<f64>,
    ) -> Self {
        Self {
            result,
            reason: reason.into(),
            reference: reference.into(),
            ratio: None,
            ratio_label: None,
            offset: None,
            video_rate,
            metrics: Map::new(),
        }
    }

    pub fn as_json(&self) -> Value {
        json!({
            "result": self.result.value(),
            "reason": self.reason,
            "reference": self.reference,
            "ratio": self.ratio.map(|r| pf::round(r, 7)),
            "ratioLabel": self.ratio_label,
            "offset": self.offset.map(|o| pf::round(o, 3)),
            "videoRate": self.video_rate.map(|v| pf::round(v, 5)),
            "version": VERSION,
            "metrics": self.metrics,
        })
    }

    /// `Verdict.from_dict`; `None` where Python raises.
    pub fn from_json(answer: &Value) -> Option<Self> {
        let number = |key: &str| -> Option<Option<f64>> {
            match answer.get(key) {
                None | Some(Value::Null) => Some(None),
                Some(value @ Value::Number(_)) => Some(py::float_of(value)),
                // Python keeps whatever is there and fails on it later, in
                // `as_dict`'s `round`; no answer of this code carries one.
                Some(_) => None,
            }
        };
        let text = |key: &str| -> Option<Option<String>> {
            match answer.get(key) {
                None | Some(Value::Null) => Some(None),
                Some(Value::String(text)) => Some(Some(text.clone())),
                Some(_) => None,
            }
        };
        let result = match answer.get("result")? {
            Value::String(value) => Eligibility::parse(value)?,
            _ => return None,
        };
        let metrics = match answer.get("metrics") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(other) if !py::truthy(other) => Map::new(),
            Some(_) => return None,
        };
        Some(Self {
            result,
            reason: answer.get("reason").map(py::py_str).unwrap_or_default(),
            reference: answer
                .get("reference")
                .map(py::py_str)
                .unwrap_or_else(|| "none".into()),
            ratio: number("ratio")?,
            ratio_label: text("ratioLabel")?,
            offset: number("offset")?,
            video_rate: number("videoRate")?,
            metrics,
        })
    }
}

// ------------------------------------------------------------------ rates

/// The canonical rate a measured one is, or None.
pub fn snap_rate(fps: Option<f64>, th: &Thresholds) -> Option<f64> {
    let fps = fps?;
    if fps == 0.0 || fps <= 0.0 || fps.is_nan() {
        return None;
    }
    canonical_rates()
        .into_iter()
        .map(|(_, rate)| rate)
        .find(|rate| (fps / rate - 1.0).abs() <= th.rate_snap)
}

/// `f"{rate:.3f}"` unless the rate is a canonical one.
pub fn rate_label(rate: f64) -> String {
    canonical_rates()
        .into_iter()
        .find(|(_, value)| *value == rate)
        .map(|(label, _)| label.to_string())
        .unwrap_or_else(|| format!("{rate:.3}"))
}

/// The timebase hypotheses that mean something for this video, ratio 1
/// first.
pub fn canonical_ratios(video_rate: Option<f64>, th: &Thresholds) -> Vec<(String, f64)> {
    let mut found = vec![("1".to_string(), 1.0)];
    let Some(video_rate) = video_rate else {
        return found;
    };
    for (label, rate) in canonical_rates() {
        if rate == video_rate || (rate / video_rate - 1.0).abs() > th.family_span {
            continue;
        }
        found.push((
            format!("{label}/{}", rate_label(video_rate)),
            rate / video_rate,
        ));
    }
    found
}

// ------------------------------------------------------------- matching

#[derive(Debug, Clone, Copy, PartialEq)]
struct Peak {
    offset: f64,
    z: f64,
    count: i64,
}

fn bisect_left(sorted: &[f64], x: f64) -> usize {
    sorted.partition_point(|v| *v < x)
}

fn bisect_right(sorted: &[f64], x: f64) -> usize {
    sorted.partition_point(|v| *v <= x)
}

/// Where `points`, mapped by `ratio`, meet `reference`, and how far that
/// stands above the rest of the search.
fn peak(
    reference: &[f64],
    points: &[f64],
    ratio: f64,
    center: f64,
    reach: f64,
    th: &Thresholds,
) -> Peak {
    let bins = (pf::round_i64(2.0 * reach / th.grid) + 1) as usize;
    let mut counts = vec![0i64; bins];
    for t in points {
        let mapped = ratio * t + center;
        let lo = bisect_left(reference, mapped - reach);
        let hi = bisect_right(reference, mapped + reach);
        for p in &reference[lo..hi.max(lo)] {
            let index = pf::round_i64((p - mapped + reach) / th.grid);
            // Python indexes a list from its end for a negative index; the
            // bounds above keep the index within [-0, bins - 1] but for the
            // last bit of a rounding.
            let index = if index < 0 {
                bins as i64 + index
            } else {
                index
            };
            if let Some(count) = counts.get_mut(index as usize) {
                *count += 1;
            }
        }
    }
    let half = 1.max(pf::round_i64(th.tolerance / th.grid)) as usize;
    let mut prefix = vec![0i64];
    for c in &counts {
        prefix.push(prefix[prefix.len() - 1] + c);
    }
    let smooth: Vec<i64> = (0..bins)
        .map(|i| prefix[bins.min(i + half + 1)] - prefix[i.saturating_sub(half)])
        .collect();
    let mut best = 0;
    for (index, value) in smooth.iter().enumerate().skip(1) {
        if *value > smooth[best] {
            best = index;
        }
    }
    // `sum(smooth) / bins`: an exact integer, divided once.
    let mean = smooth.iter().sum::<i64>() as f64 / bins as f64;
    let spread = (pf::sum(smooth.iter().map(|v| pow2(*v as f64 - mean))) / bins as f64).sqrt();
    let spread = if spread == 0.0 { 1.0 } else { spread };
    Peak {
        offset: center + best as f64 * th.grid - reach,
        z: (smooth[best] as f64 - mean) / spread,
        count: smooth[best],
    }
}

fn line(xs: &[f64], ys: &[f64]) -> (f64, f64) {
    let n = xs.len() as f64;
    let mx = pf::sum(xs.iter().copied()) / n;
    let my = pf::sum(ys.iter().copied()) / n;
    let sxx = pf::sum(xs.iter().map(|x| pow2(x - mx)));
    let sxx = if sxx == 0.0 { 1.0 } else { sxx };
    let slope = pf::sum(xs.iter().zip(ys).map(|(x, y)| (x - mx) * (y - my))) / sxx;
    (slope, my - slope * mx)
}

fn rms(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    (pf::sum(values.iter().map(|v| v * v)) / values.len() as f64).sqrt()
}

struct Step {
    rms_rounded: f64,
    value: Value,
}

/// Plateaus -- two, else three -- if the window offsets are that rather
/// than one line.
fn step(times: &[f64], offsets: &[f64], th: &Thresholds) -> Option<Value> {
    let n = offsets.len();
    if n < 2 * th.step_min_side {
        return None;
    }
    let (slope, intercept) = line(times, offsets);
    let line_residuals: Vec<f64> = times
        .iter()
        .zip(offsets)
        .map(|(t, o)| o - (slope * t + intercept))
        .collect();
    let line_rms = rms(&line_residuals);

    let fit = |cuts: &[usize]| -> Option<Step> {
        let mut bounds = vec![0];
        bounds.extend_from_slice(cuts);
        bounds.push(n);
        let parts: Vec<&[f64]> = bounds.windows(2).map(|w| &offsets[w[0]..w[1]]).collect();
        if parts.iter().any(|part| part.len() < th.step_min_side) {
            return None;
        }
        let levels: Vec<f64> = parts.iter().map(|part| pf::median(part)).collect();
        let jumps: Vec<f64> = levels.windows(2).map(|w| w[1] - w[0]).collect();
        if jumps.iter().any(|jump| jump.abs() < th.step_min) {
            return None;
        }
        let residuals: Vec<f64> = parts
            .iter()
            .zip(&levels)
            .flat_map(|(part, level)| part.iter().map(move |o| o - level))
            .collect();
        let fitted = rms(&residuals);
        if line_rms > 0.0 && fitted > th.step_fit_advantage * line_rms {
            return None;
        }
        let at: Vec<f64> = cuts
            .iter()
            .map(|&k| pf::round((times[k - 1] + times[k]) / 2.0, 1))
            .collect();
        let rounded = pf::round(fitted, 3);
        let mut value = Map::new();
        value.insert("at".into(), json!(at[0]));
        value.insert("jump".into(), json!(pf::round(jumps[0], 3)));
        value.insert("rms".into(), json!(rounded));
        value.insert("lineRms".into(), json!(pf::round(line_rms, 3)));
        value.insert(
            "steps".into(),
            Value::Array(
                at.iter()
                    .zip(&jumps)
                    .map(|(a, j)| json!([a, pf::round(*j, 3)]))
                    .collect(),
            ),
        );
        Some(Step {
            rms_rounded: rounded,
            value: Value::Object(value),
        })
    };

    for count in [1, 2] {
        let cuts_list: Vec<Vec<usize>> = if count == 1 {
            (1..n).map(|k| vec![k]).collect()
        } else {
            (1..n)
                .flat_map(|i| (i + 1..n).map(move |j| vec![i, j]))
                .collect()
        };
        let mut best: Option<Step> = None;
        for cuts in cuts_list {
            if let Some(found) = fit(&cuts)
                && best
                    .as_ref()
                    .is_none_or(|b| found.rms_rounded < b.rms_rounded)
            {
                best = Some(found);
            }
        }
        if let Some(best) = best {
            return Some(best.value);
        }
    }
    None
}

/// (centre, offset, z) of each window of the subtitle's own time that has
/// enough in it and lies where the reference has events.
fn windows(
    reference: &[f64],
    cues: &[(f64, f64)],
    points: &[f64],
    ratio: f64,
    offset: f64,
    th: &Thresholds,
) -> Vec<(f64, f64, f64)> {
    let lo = cues[0].0;
    let hi = cues[cues.len() - 1].0;
    let step = if hi > lo {
        (hi - lo) / th.windows as f64
    } else {
        0.0
    };
    let ref_lo = reference[0] - th.window_reach;
    let ref_hi = reference[reference.len() - 1] + th.window_reach;
    let mut found = Vec::new();
    for k in 0..th.windows {
        let a = lo + k as f64 * step;
        let b = if k < th.windows - 1 {
            lo + (k + 1) as f64 * step
        } else {
            hi + 1e-6
        };
        let inside: Vec<f64> = points
            .iter()
            .copied()
            .filter(|t| a <= *t && *t < b)
            .collect();
        if inside.len() < th.min_window_points {
            continue;
        }
        let centre = pf::sum(inside.iter().copied()) / inside.len() as f64;
        let mapped = ratio * centre + offset;
        if !(ref_lo <= mapped && mapped <= ref_hi) {
            continue;
        }
        let local = peak(reference, &inside, ratio, offset, th.window_reach, th);
        found.push((centre, local.offset, local.z));
    }
    found
}

// ------------------------------------------------------------------ gates

pub fn first_part_named(names: &[Option<&str>]) -> bool {
    names
        .iter()
        .flatten()
        .any(|name| !name.is_empty() && pattern::search(FIRST_PART, name))
}

/// Why this subtitle covers only part of the film, or None.
pub fn partial(
    cues: &[(f64, f64)],
    duration: Option<f64>,
    reference: Option<&Reference>,
    ratios: &[(String, f64)],
    names: &[Option<&str>],
    th: &Thresholds,
) -> Option<(String, Map<String, Value>)> {
    if cues.is_empty() {
        return Some(("no-cues".into(), Map::new()));
    }
    let last = cues.iter().map(|(_, e)| *e).fold(cues[0].1, pf::max);
    let first = cues.iter().map(|(s, _)| *s).fold(cues[0].0, pf::min);
    let named = first_part_named(names);
    let mut metrics = Map::new();
    metrics.insert("lastCue".into(), json!(pf::round(last, 1)));
    metrics.insert("named".into(), json!(named));
    let duration = duration.filter(|d| *d != 0.0);
    if let Some(duration) = duration {
        metrics.insert("coverage".into(), json!(pf::round(last / duration, 3)));
        if last < th.min_coverage * duration {
            return Some(("does-not-cover-film".into(), metrics));
        }
    }
    let reference = reference.filter(|r| !r.times.is_empty());
    let Some(reference) = reference else {
        if named && duration.is_some_and(|d| last < th.partial_named_coverage * d) {
            return Some(("first-part-name".into(), metrics));
        }
        return None;
    };
    let times = &reference.times;
    let stretch = ratios.iter().map(|(_, r)| *r).fold(ratios[0].1, pf::max);
    let end = stretch * last + th.partial_slack;
    let uncovered = times.len() - bisect_right(times, end);
    let share = uncovered as f64 / times.len() as f64;
    let span = pf::max(1.0, last - first);
    let tail = cues
        .iter()
        .filter(|(s, _)| *s >= last - th.partial_tail)
        .count();
    let own_density = cues.len() as f64 / span;
    let tail_density = tail as f64 / pf::min(th.partial_tail, span);
    let ref_span = pf::max(1.0, times[times.len() - 1] - times[0]);
    let after = (bisect_left(times, end + th.partial_tail) - bisect_left(times, end)) as f64;
    let ref_density = times.len() as f64 / ref_span;
    metrics.insert("uncoveredReference".into(), json!(pf::round(share, 3)));
    metrics.insert(
        "tailDensity".into(),
        json!(if own_density != 0.0 {
            pf::round(tail_density / own_density, 3)
        } else {
            0.0
        }),
    );
    metrics.insert(
        "referenceAfter".into(),
        json!(if ref_density != 0.0 {
            pf::round(after / th.partial_tail / ref_density, 3)
        } else {
            0.0
        }),
    );
    let abrupt = own_density > 0.0 && tail_density >= th.partial_abrupt * own_density;
    let continues =
        ref_density > 0.0 && after / th.partial_tail >= th.partial_continues * ref_density;
    if share >= th.partial_uncovered && abrupt && (continues || share >= th.partial_dominant) {
        return Some(("reference-continues".into(), metrics));
    }
    if named && share >= th.partial_named_uncovered {
        return Some(("first-part-name".into(), metrics));
    }
    None
}

/// The pre-filter against an embedded reference.
pub fn evaluate(
    cues: &[(f64, f64)],
    reference: &Reference,
    video_rate: Option<f64>,
    duration: Option<f64>,
    reversed_cues: usize,
    names: &[Option<&str>],
    th: &Thresholds,
) -> Verdict {
    let ratios = canonical_ratios(video_rate, th);
    let mut verdict = Verdict::new(
        Eligibility::Inconclusive,
        "",
        &reference.label(),
        video_rate,
    );
    let mut good: Vec<(f64, f64)> = cues.iter().copied().filter(|(a, b)| b > a).collect();
    good.sort_by(|x, y| pf::order(&x.0, &y.0).then_with(|| pf::order(&x.1, &y.1)));
    if good.len() < 2 * th.min_window_points {
        verdict.reason = "too-few-cues".into();
        return verdict;
    }

    // 1. partial
    if let Some((reason, metrics)) = partial(&good, duration, Some(reference), &ratios, names, th) {
        verdict.result = Eligibility::RejectPartial;
        verdict.reason = reason;
        verdict.metrics = metrics;
        return verdict;
    }

    let mut points: Vec<f64> = good.iter().map(|(a, _)| *a).collect();
    if reference.kind == "picture" {
        points.extend(good.iter().map(|(_, b)| *b));
    }
    points.sort_by(pf::order);
    let times = &reference.times;

    let mut scored: Vec<(f64, String, f64, Peak)> = ratios
        .iter()
        .map(|(label, ratio)| {
            let found = peak(times, &points, *ratio, 0.0, th.global_reach, th);
            (found.z, label.clone(), *ratio, found)
        })
        .collect();
    // `sort(key=z, reverse=True)`: stable, equals keep their order.
    scored.sort_by(|x, y| pf::order(&y.0, &x.0));
    let (z, label, ratio, _) = scored[0].clone();
    let runner_up = if scored.len() > 1 { scored[1].0 } else { 0.0 };
    let mut by_ratio = Map::new();
    for item in &scored {
        by_ratio.insert(item.1.clone(), json!(pf::round(item.0, 2)));
    }
    verdict
        .metrics
        .insert("ratios".into(), Value::Object(by_ratio));
    verdict
        .metrics
        .insert("globalZ".into(), json!(pf::round(z, 2)));
    verdict
        .metrics
        .insert("margin".into(), json!(pf::round(z - runner_up, 2)));

    // 2. structure, before any ratio is believed.
    if reversed_cues >= th.max_reversed_cues {
        verdict.result = Eligibility::RejectWrongRelease;
        verdict.reason = "reversed-cues".into();
        verdict
            .metrics
            .insert("reversedCues".into(), json!(reversed_cues));
        return verdict;
    }
    if z < th.min_global_z {
        verdict.reason = "no-timeline-match".into();
        return verdict;
    }
    let strong: Vec<(f64, String, f64, Peak)> = scored
        .iter()
        .filter(|item| item.0 >= th.min_global_z)
        .cloned()
        .collect();
    let mut measured: Vec<(String, Vec<Measure>)> = Vec::new();
    let duration = duration.filter(|d| *d != 0.0);
    for (_, candidate_label, candidate_ratio, candidate_peak) in &strong {
        if let Some(duration) = duration {
            let outside = good
                .iter()
                .filter(|(a, b)| {
                    candidate_ratio * a + candidate_peak.offset < -th.outside_margin
                        || candidate_ratio * b + candidate_peak.offset
                            > duration + th.outside_margin
                })
                .count();
            let entry = verdict
                .metrics
                .entry("outsideCues")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(map) = entry {
                map.insert(candidate_label.clone(), json!(outside));
            }
            if outside >= th.max_outside_cues {
                verdict.result = Eligibility::RejectWrongRelease;
                verdict.reason = "cues-outside-video".into();
                verdict.ratio = Some(*candidate_ratio);
                verdict.ratio_label = Some(candidate_label.clone());
                verdict.offset = Some(candidate_peak.offset);
                return verdict;
            }
        }
        let found = windows(
            times,
            &good,
            &points,
            *candidate_ratio,
            candidate_peak.offset,
            th,
        );
        let reliable: Vec<(f64, f64)> = found
            .iter()
            .filter(|(_, _, wz)| *wz >= th.window_min_z)
            .map(|(t, o, _)| (*t, *o))
            .collect();
        match measured.iter_mut().find(|(l, _)| l == candidate_label) {
            Some(entry) => entry.1 = found,
            None => measured.push((candidate_label.clone(), found)),
        }
        let ts: Vec<f64> = reliable.iter().map(|(t, _)| *t).collect();
        let os: Vec<f64> = reliable.iter().map(|(_, o)| *o).collect();
        if let Some(found_step) = step(&ts, &os, th) {
            verdict.result = Eligibility::RejectWrongRelease;
            verdict.reason = "offset-step".into();
            verdict.ratio = Some(*candidate_ratio);
            verdict.ratio_label = Some(candidate_label.clone());
            verdict.metrics.insert("step".into(), found_step);
            return verdict;
        }
    }

    if z - runner_up < th.min_z_margin {
        verdict.reason = "ambiguous-ratio".into();
        return verdict;
    }

    // 3. the timebase: the best ratio's windows, one line through them.
    let found = measured
        .iter()
        .find(|(l, _)| *l == label)
        .map(|(_, w)| w.clone())
        .expect("the best ratio is strong and was measured");
    let reliable: Vec<(f64, f64)> = found
        .iter()
        .filter(|(_, _, wz)| *wz >= th.window_min_z)
        .map(|(t, o, _)| (*t, *o))
        .collect();
    verdict.metrics.insert(
        "windows".into(),
        Value::Array(
            found
                .iter()
                .map(|(t, o, wz)| json!([pf::round(*t, 1), pf::round(*o, 3), pf::round(*wz, 1)]))
                .collect(),
        ),
    );
    verdict
        .metrics
        .insert("reliableWindows".into(), json!(reliable.len()));
    verdict.ratio = Some(ratio);
    verdict.ratio_label = Some(label);
    if reliable.len() < th.min_reliable_windows {
        verdict.reason = "too-few-reliable-windows".into();
        return verdict;
    }
    let times: Vec<f64> = reliable.iter().map(|(t, _)| *t).collect();
    let offsets: Vec<f64> = reliable.iter().map(|(_, o)| *o).collect();

    let (slope, intercept) = line(&times, &offsets);
    let residual: Vec<f64> = times
        .iter()
        .zip(&offsets)
        .map(|(t, o)| o - (slope * t + intercept))
        .collect();
    let first_t = times[0];
    let last_t = times[times.len() - 1];
    let drift = slope * (last_t - first_t);
    let max_residual = residual
        .iter()
        .map(|r| r.abs())
        .fold(residual[0].abs(), pf::max);
    verdict.metrics.insert(
        "regressionSlope".into(),
        json!(pf::round(slope * 1000.0, 4)),
    );
    verdict.metrics.insert(
        "rawSlope".into(),
        json!(if last_t > first_t {
            pf::round(
                (offsets[offsets.len() - 1] - offsets[0]) / (last_t - first_t) * 1000.0,
                4,
            )
        } else {
            0.0
        }),
    );
    verdict
        .metrics
        .insert("residualDrift".into(), json!(pf::round(drift, 3)));
    verdict
        .metrics
        .insert("windowRms".into(), json!(pf::round(rms(&residual), 3)));
    verdict
        .metrics
        .insert("windowMax".into(), json!(pf::round(max_residual, 3)));
    verdict.offset = Some(pf::median(&offsets));
    if ratio != 1.0 {
        verdict.result = Eligibility::RejectTimebaseMismatch;
        verdict.reason = "canonical-timebase".into();
        return verdict;
    }
    verdict.offset = None;
    if drift.abs() > th.max_residual_drift {
        verdict.reason = "residual-drift".into();
        return verdict;
    }
    if rms(&residual) > th.max_window_rms {
        verdict.reason = "unstable-timeline".into();
        return verdict;
    }
    verdict.offset = Some(pf::median(&offsets));
    verdict.result = Eligibility::AcceptTimelineCompatible;
    verdict.reason = "timeline-compatible".into();
    verdict
}

/// Whether a second embedded track tells the same timeline.
pub fn cross_check(
    first: &Reference,
    second: &Reference,
    video_rate: Option<f64>,
    th: &Thresholds,
) -> String {
    cross_check_offset(first, second, video_rate, th).0
}

/// `cross_check`, with the offset a confirmed pair sits apart by.
pub fn cross_check_offset(
    first: &Reference,
    second: &Reference,
    video_rate: Option<f64>,
    th: &Thresholds,
) -> (String, Option<f64>) {
    if second.times.len() < th.min_second_reference_events {
        return ("single".into(), None);
    }
    let pseudo: Vec<(f64, f64)> = second.times.iter().map(|t| (*t, t + 0.001)).collect();
    let against = Reference::new(&first.kind, first.times.clone(), first.track);
    let verdict = evaluate(
        &pseudo,
        &against,
        video_rate,
        None,
        0,
        &[],
        &second_thresholds(th, second.times.len()),
    );
    if verdict.result.accepted() {
        return ("confirmed".into(), verdict.offset);
    }
    if matches!(
        verdict.result,
        Eligibility::RejectTimebaseMismatch | Eligibility::RejectWrongRelease
    ) {
        return ("ambiguous".into(), None);
    }
    ("single".into(), None)
}

fn second_thresholds(th: &Thresholds, events: usize) -> Thresholds {
    Thresholds {
        min_window_points: 3.max(th.min_window_points.min(events / (2 * th.windows))),
        min_reliable_windows: 2,
        partial_uncovered: 1.1,
        partial_named_uncovered: 1.1,
        min_coverage: 0.0,
        ..th.clone()
    }
}

/// How far uploader metadata's frame rate has to be from the video's to be
/// believed at all.
pub const METADATA_MIN_RATE_GAP: f64 = 0.03;

/// What a provider's search metadata alone says against a subtitle.
pub fn from_metadata(
    details: Option<&ProviderDetails>,
    video_rate: Option<f64>,
    hash_match: bool,
) -> Option<Verdict> {
    let details = details?;
    if details.foreign_parts_only {
        return Some(Verdict::new(
            Eligibility::RejectPartial,
            "metadata-foreign-parts-only",
            "metadata",
            video_rate,
        ));
    }
    let nb_cd = details.nb_cd.filter(|n| *n != 0).unwrap_or(1);
    let files = if details.files == 0 { 1 } else { details.files };
    let parts = nb_cd.max(files);
    if parts > 1 {
        let mut verdict = Verdict::new(
            Eligibility::RejectPartial,
            "metadata-multi-part",
            "metadata",
            video_rate,
        );
        verdict.metrics.insert("parts".into(), json!(parts));
        return Some(verdict);
    }
    let fps = details.fps.filter(|f| *f != 0.0);
    let (Some(fps), Some(video)) = (fps, video_rate) else {
        return None;
    };
    if hash_match {
        return None;
    }
    let th = Thresholds::default();
    let labelled = snap_rate(Some(fps), &th)?;
    if (labelled / video - 1.0).abs() < METADATA_MIN_RATE_GAP {
        return None;
    }
    let (label, ratio) = canonical_ratios(Some(video), &th)
        .into_iter()
        .find(|(_, r)| (r - labelled / video).abs() < 1e-9)?;
    let mut verdict = Verdict::new(
        Eligibility::RejectTimebaseMismatch,
        "metadata-fps",
        "metadata",
        Some(video),
    );
    verdict.ratio = Some(ratio);
    verdict.ratio_label = Some(label);
    verdict.metrics.insert("fps".into(), json!(fps));
    Some(verdict)
}

/// The same question answered by the sound, read under the same rules.
pub fn from_audio(result: &Value, video_rate: Option<f64>, th: &Thresholds) -> Verdict {
    let text = |key: &str| result.get(key).map(py::py_str).unwrap_or_default();
    let model = text("model");
    let decision = text("decision");
    let reason = text("reason");
    // `float(result.get("scale") or 1.0)`.
    let or_float = |key: &str, default: f64| -> f64 {
        match result.get(key) {
            Some(value) if py::truthy(value) => py::float_of(value).unwrap_or(default),
            _ => default,
        }
    };
    let scale = or_float("scale", 1.0);
    let mut verdict = Verdict::new(
        Eligibility::Inconclusive,
        if reason.is_empty() { "audio" } else { &reason },
        "audio",
        video_rate,
    );
    let raw = |key: &str| result.get(key).cloned().unwrap_or(Value::Null);
    verdict.metrics.insert("model".into(), json!(model));
    verdict.metrics.insert("decision".into(), json!(decision));
    verdict
        .metrics
        .insert("confidence".into(), raw("confidence"));
    verdict.metrics.insert("windows".into(), raw("windows"));
    verdict.metrics.insert("inliers".into(), raw("inliers"));
    if reason == "does-not-cover-film" {
        verdict.result = Eligibility::RejectPartial;
        return verdict;
    }
    if (decision == "apply" && model == "piecewise") || reason.ends_with("unexplained-region") {
        verdict.result = Eligibility::RejectWrongRelease;
        verdict.reason = if reason.is_empty() {
            "piecewise".into()
        } else {
            reason
        };
        return verdict;
    }
    if decision != "apply" {
        return verdict;
    }
    verdict.offset = Some(or_float("offset", 0.0));
    if model == "offset" && (scale - 1.0).abs() < 1e-9 {
        verdict.result = Eligibility::AcceptTimelineCompatible;
        verdict.reason = "timeline-compatible".into();
        verdict.ratio = Some(1.0);
        verdict.ratio_label = Some("1".into());
        return verdict;
    }
    for (label, ratio) in canonical_ratios(video_rate, th).into_iter().skip(1) {
        if (scale - ratio).abs() <= th.linear_ratio_tolerance {
            verdict.result = Eligibility::RejectTimebaseMismatch;
            verdict.reason = "canonical-timebase".into();
            verdict.ratio = Some(ratio);
            verdict.ratio_label = Some(label);
            return verdict;
        }
    }
    verdict.reason = "noncanonical-drift".into();
    verdict.ratio = Some(scale);
    verdict
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_part_names() {
        for name in [
            "Movie.CD1.srt",
            "cd 01",
            "Disc1",
            "Part 1",
            "Pt.1",
            "1of2",
            "1 / 2",
            "PART_1",
        ] {
            assert!(first_part_named(&[Some(name)]), "{name}");
        }
        for name in [
            "CD2", "cd10", "abcd1", "11of2", "1of10", "Part 12", "x1/2y0",
        ] {
            let expected = name == "x1/2y0";
            assert_eq!(first_part_named(&[Some(name)]), expected, "{name}");
        }
    }
}
