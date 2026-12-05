//! The sync engine against films whose right answer is known
//! (`media/tests/test_subtitle_sync.py`, every case, same seeds).
//!
//! A case passes on the answer, not on the model's name: nine lines in ten
//! have to land within half a second of where they belong; and nothing wrong
//! is ever applied.

mod subsynth;

use mediabox_media_worker::subtitles::pyfloat as pf;
use mediabox_media_worker::subtitles::sync::{
    self, Interval, Mapping, Params, Plan, Segment, SyncResult, Window, align, merge, next_windows,
    plan_windows,
};
use subsynth::{Film, FilmOptions, cut, film, film_with, invert, listen};

const NTSC: f64 = 24000.0 / 1001.0;

fn ratios() -> Vec<f64> {
    sync::frame_rate_ratios()
}

fn synchronise(
    sub: &[Interval],
    f: &Film,
    seekable: bool,
    available_until: Option<f64>,
) -> (SyncResult, Vec<Interval>) {
    let mut spans: Vec<Interval> = Vec::new();
    let mut result: Option<SyncResult> = None;
    loop {
        let more = next_windows(
            result.as_ref(),
            f.duration,
            &spans,
            seekable,
            available_until,
            Plan::default(),
        );
        if more.is_empty() {
            break;
        }
        spans.extend(more);
        spans.sort_by(|x, y| pf::order(&x.0, &y.0).then_with(|| pf::order(&x.1, &y.1)));
        result = Some(align(
            sub,
            &listen(&f.heard, &spans),
            None,
            Some(f.duration),
            &ratios(),
        ));
    }
    (result.expect("at least one round"), spans)
}

fn p90_error(result: &SyncResult, pairs: &[(f64, f64)]) -> f64 {
    let mapping = result.mapping();
    let errors = pf::sorted(pairs.iter().map(|(s, v)| (mapping.map(*s) - v).abs()));
    errors[(errors.len() as f64 * 0.9) as usize]
}

fn shifted(f: &Film, offset: f64, scale: f64) -> (Vec<Interval>, Vec<(f64, f64)>) {
    let sub = invert(&f.reference, |v| Some((v - offset) / scale));
    let pairs = sub.iter().map(|(s, _)| (*s, scale * s + offset)).collect();
    (sub, pairs)
}

fn cut_pairs(f: &Film, edits: &[(f64, f64)]) -> Vec<(f64, f64)> {
    f.reference
        .iter()
        .filter(|(v, _)| {
            !edits
                .iter()
                .any(|(at, s)| *s < 0.0 && at <= v && *v < at - s)
        })
        .map(|(v, _)| {
            (
                v + pf::sum(edits.iter().filter(|(at, _)| v >= at).map(|(_, s)| *s)),
                *v,
            )
        })
        .collect()
}

fn described(result: &SyncResult) -> String {
    result.as_json().to_string()
}

// ------------------------------------------------------- ConstantOffset

fn assert_corrected(seed: u64, offset: f64) -> SyncResult {
    let f = film(seed);
    let (sub, pairs) = shifted(&f, offset, 1.0);
    let (result, _) = synchronise(&sub, &f, true, None);
    assert_eq!(result.decision, "apply", "{}", described(&result));
    assert!(["offset", "linear"].contains(&result.model.as_str()));
    assert!((result.scale - 1.0).abs() < 1e-4);
    assert!(
        (result.offset - offset).abs() < 0.3,
        "{}",
        described(&result)
    );
    assert!(p90_error(&result, &pairs) < 0.5);
    assert!(result.confidence >= Params::default().apply_threshold);
    result
}

#[test]
fn perfect_alignment_is_left_where_it_is() {
    let result = assert_corrected(3, 0.0);
    assert!(result.offset.abs() < 0.3);
}

#[test]
fn a_late_subtitle_is_brought_forward() {
    assert_corrected(1, 4.2);
}

#[test]
fn an_early_subtitle_is_held_back() {
    assert_corrected(9, -7.3);
}

#[test]
fn a_large_offset_is_found() {
    assert_corrected(5, 96.0);
}

// -------------------------------------------------------- FrameRateDrift

fn assert_linear(seed: u64, scale: f64, offset: f64) {
    let f = film(seed);
    let (sub, pairs) = shifted(&f, offset, scale);
    let (result, _) = synchronise(&sub, &f, true, None);
    assert_eq!(result.decision, "apply", "{}", described(&result));
    assert_eq!(result.model, "linear");
    assert!((result.scale - scale).abs() < 2e-4);
    assert!(p90_error(&result, &pairs) < 0.5);
}

#[test]
fn a_pal_subtitle_on_an_ntsc_film() {
    assert_linear(4, 25.0 / NTSC, 0.0);
}

#[test]
fn an_ntsc_subtitle_on_a_pal_film() {
    assert_linear(5, NTSC / 25.0, 0.0);
}

#[test]
fn drift_and_an_offset_together() {
    assert_linear(7, 25.0 / NTSC, -12.5);
}

// ---------------------------------------------------------- DifferentCut

#[test]
fn one_scene_missing_from_this_video() {
    let f = film(1);
    let edits = [(1837.0, 45.0)];
    let sub = cut(&f.reference, &edits);
    let (result, _) = synchronise(&sub, &f, true, None);
    assert_eq!(result.decision, "apply", "{}", described(&result));
    assert_eq!(result.model, "piecewise");
    assert_eq!(result.segments.len(), 2);
    assert!(result.segments[0].offset.abs() < 0.3);
    assert!((result.segments[1].offset + 45.0).abs() < 0.3);
    assert!(p90_error(&result, &cut_pairs(&f, &edits)) < 0.5);
    assert!((result.segments[0].source_end - 1837.0).abs() < 400.0);
}

#[test]
fn two_cuts() {
    let f = film_with(
        0,
        FilmOptions {
            miss_rate: 0.05,
            false_rate: 1.0 / 60.0,
            ..FilmOptions::default()
        },
    );
    let edits = [(1500.0, -30.0), (3600.0, 20.0)];
    let sub = cut(&f.reference, &edits);
    let (result, _) = synchronise(&sub, &f, true, None);
    assert_eq!(result.decision, "apply", "{}", described(&result));
    assert_eq!(result.model, "piecewise");
    let offsets: Vec<f64> = result
        .segments
        .iter()
        .map(|s| pf::round_int(s.offset))
        .collect();
    assert_eq!(offsets, [0.0, 30.0, 10.0]);
    assert!(p90_error(&result, &cut_pairs(&f, &edits)) < 0.5);
}

#[test]
fn lines_of_a_missing_scene_are_dropped_from_the_corrected_timeline() {
    let mapping = Mapping {
        segments: vec![
            Segment {
                source_start: f64::NEG_INFINITY,
                source_end: 100.0,
                scale: 1.0,
                offset: 0.0,
            },
            Segment {
                source_start: 100.0,
                source_end: f64::INFINITY,
                scale: 1.0,
                offset: -30.0,
            },
        ],
    };
    let starts = [10.0, 95.0, 101.0, 135.0, 150.0];
    let mapper = mapping.cue_mapper(&starts);
    assert_eq!(mapper(10.0, 12.0), Some((10.0, 12.0)));
    assert_eq!(mapper(95.0, 97.0), None);
    assert_eq!(mapper(135.0, 137.0), Some((105.0, 107.0)));
}

// --------------------------------------------------------- WrongSubtitle

#[test]
fn a_subtitle_for_another_film_is_rejected() {
    for seed in 0..4 {
        let f = film(seed);
        let other = film(seed + 1000);
        let (result, _) = synchronise(&other.reference, &f, true, None);
        assert_ne!(result.decision, "apply", "seed {seed}");
        assert_eq!(result.model, "rejected", "seed {seed}");
        assert!(
            result.confidence < Params::default().reject_threshold,
            "seed {seed}"
        );
    }
}

fn sixteen(f: &Film) -> Vec<Interval> {
    plan_windows(f.duration, 16, 30.0, &[], true, None, 0.03)
}

#[test]
fn a_short_subtitle_is_not_trusted() {
    let f = film(1);
    let result = align(
        &f.reference[..4],
        &listen(&f.heard, &sixteen(&f)),
        None,
        None,
        &ratios(),
    );
    assert_eq!(result.decision, "reject");
    assert_eq!(result.reason, "too-few-cues");
}

#[test]
fn a_trailers_subtitle_is_not_the_films() {
    let f = film(1);
    let trailer: Vec<Interval> = f
        .reference
        .iter()
        .copied()
        .filter(|cue| cue.1 <= 0.1 * f.duration)
        .collect();
    assert!(trailer.len() > 2 * Params::default().min_cues_in_window);
    let windows = listen(&f.heard, &sixteen(&f));
    let result = align(&trailer, &windows, None, Some(f.duration), &ratios());
    assert_eq!(result.decision, "reject");
    assert_eq!(result.reason, "does-not-cover-film");
    assert_ne!(
        align(&f.reference, &windows, None, Some(f.duration), &ratios()).reason,
        "does-not-cover-film"
    );
}

#[test]
fn no_evidence_is_not_a_correction() {
    let f = film(1);
    let silent: Vec<Window> = sixteen(&f)
        .into_iter()
        .map(|(a, b)| Window::new(a, b, Vec::new()))
        .collect();
    let result = align(&f.reference, &silent, None, None, &ratios());
    assert_ne!(result.decision, "apply");
}

// -------------------------------------------------------- SparseDialogue

#[test]
fn a_quiet_film_is_corrected_when_it_can_be_and_left_alone_when_not() {
    let mut applied = 0;
    for seed in 0..6 {
        let f = film_with(
            seed,
            FilmOptions {
                mean_gap: 14.0,
                quiet_scenes: 30,
                ..FilmOptions::default()
            },
        );
        let (sub, pairs) = shifted(&f, 3.0, 1.0);
        let (result, _) = synchronise(&sub, &f, true, None);
        if result.decision == "apply" {
            applied += 1;
            assert!(p90_error(&result, &pairs) < 0.5, "seed {seed}");
        }
    }
    assert!(applied >= 2, "{applied}");
}

// -------------------------------------------------------- TorrentSampling

#[test]
fn only_what_has_been_played_is_listened_to() {
    let f = film(1);
    let (sub, _) = shifted(&f, 2.0, 1.0);
    let (result, spans) = synchronise(&sub, &f, false, Some(1500.0));
    assert!(!spans.is_empty());
    assert!(spans.iter().all(|(_, end)| *end <= 1500.0), "{spans:?}");
    assert!(["apply", "gather"].contains(&result.decision.as_str()));
    if result.decision == "apply" {
        assert!((result.offset - 2.0).abs() < 0.3);
    }
}

#[test]
fn nothing_is_listened_to_before_anything_has_played() {
    let f = film(1);
    assert_eq!(
        next_windows(None, f.duration, &[], false, Some(20.0), Plan::default()),
        Vec::<Interval>::new()
    );
}

// --------------------------------------------------------------- Plumbing

#[test]
fn merge_joins_close_neighbours() {
    assert_eq!(
        merge([(0.0, 1.0), (1.1, 2.0), (5.0, 6.0)], 0.2),
        [(0.0, 2.0), (5.0, 6.0)]
    );
}

#[test]
fn windows_are_spread_and_fill_in_between() {
    let first = plan_windows(6000.0, 4, 30.0, &[], true, None, 0.03);
    assert_eq!(first.len(), 4);
    let more = plan_windows(6000.0, 4, 30.0, &first, true, None, 0.03);
    let mut everything: Vec<Interval> = first.iter().chain(&more).copied().collect();
    everything.sort_by(|x, y| pf::order(&x.0, &y.0));
    for pair in everything.windows(2) {
        assert!(pair[1].0 >= pair[0].1);
    }
}

#[test]
fn the_answer_describes_itself() {
    let f = film(1);
    let (sub, _) = shifted(&f, 4.2, 1.0);
    let (result, _) = synchronise(&sub, &f, true, None);
    let answer = result.as_json();
    assert_eq!(answer["algorithm"], sync::ALGORITHM);
    for key in [
        "model",
        "decision",
        "confidence",
        "offset",
        "scale",
        "windows",
        "inliers",
        "reason",
    ] {
        assert!(answer.get(key).is_some(), "{key}");
    }
}

// ------------------------------------------------------------ Calibration

/// (applied right, applied wrong, result, windows heard) of one subtitle.
type Row = (bool, bool, SyncResult, usize);
/// (name, subtitle cues, the true (subtitle, film) pairs if any).
type Case = (String, Vec<Interval>, Option<Vec<(f64, f64)>>);

/// `media/tests/subtitle_calibration.py`: one film per seed and five
/// subtitles for it, through the staged plan.
pub fn calibrate(seeds: impl IntoIterator<Item = u64>) -> Vec<(String, Vec<Row>)> {
    let mut table: Vec<(String, Vec<Row>)> = Vec::new();
    for seed in seeds {
        let f = film(seed);
        let offset = [2.5, -7.3, 41.0, 0.0, -1.2][(seed % 5) as usize];
        let scale = if seed % 2 == 1 {
            25.0 / NTSC
        } else {
            NTSC / 25.0
        };
        let drift_offset = [1.0, -3.0, 12.0][(seed % 3) as usize];
        let edits: [(&str, Vec<(f64, f64)>); 2] = [
            ("cut", vec![(1800.0 + ((seed * 37) % 600) as f64, 45.0)]),
            ("cuts", vec![(1500.0, -30.0), (3600.0, 20.0)]),
        ];
        let mut cases: Vec<Case> = Vec::new();
        let sub = invert(&f.reference, |v| Some(v - offset));
        let pairs = sub.iter().map(|(s, _)| (*s, s + offset)).collect();
        cases.push(("offset".into(), sub, Some(pairs)));
        let sub = invert(&f.reference, |v| Some((v - drift_offset) / scale));
        let pairs = sub
            .iter()
            .map(|(s, _)| (*s, scale * s + drift_offset))
            .collect();
        cases.push(("linear".into(), sub, Some(pairs)));
        for (kind, edit) in &edits {
            cases.push((
                (*kind).into(),
                cut(&f.reference, edit),
                Some(cut_pairs(&f, edit)),
            ));
        }
        cases.push(("unrelated".into(), film(seed + 1000).reference, None));
        for (kind, sub, pairs) in cases {
            let (result, spans) = synchronise(&sub, &f, true, None);
            let (mut right, mut wrong) = (false, false);
            if result.decision == "apply" {
                let mapping = result.mapping();
                let errors = pairs.as_ref().map(|pairs| {
                    pf::sorted(pairs.iter().map(|(s, v)| (mapping.map(*s) - v).abs()))
                });
                match errors {
                    Some(errors)
                        if !errors.is_empty()
                            && errors[(errors.len() as f64 * 0.9) as usize] < 0.5 =>
                    {
                        right = true
                    }
                    _ => wrong = true,
                }
            }
            let row = (right, wrong, result, spans.len());
            match table.iter_mut().find(|(k, _)| *k == kind) {
                Some(entry) => entry.1.push(row),
                None => table.push((kind, vec![row])),
            }
        }
    }
    table
}

/// The calibration table as the reference tool prints it, but the cpu
/// column (a timing, not an answer).
fn calibration_lines(seeds: impl IntoIterator<Item = u64>) -> Vec<String> {
    calibrate(seeds)
        .iter()
        .map(|(kind, rows)| {
            let right = rows.iter().filter(|r| r.0).count();
            let wrong = rows.iter().filter(|r| r.1).count();
            // `statistics.mean` of ints is the exact fraction, rounded once.
            let windows = rows.iter().map(|r| r.3).sum::<usize>() as f64 / rows.len() as f64;
            format!(
                "{kind:<10} applied-right={right:>3}/{} applied-WRONG={wrong} mean-windows={windows:>5.1}",
                rows.len()
            )
        })
        .collect()
}

#[test]
fn nothing_wrong_is_ever_applied() {
    let slow = std::env::var("MEDIABOX_SLOW_TESTS").as_deref() == Ok("1");
    let seeds: Vec<u64> = if slow {
        (0..40).collect()
    } else {
        vec![10, 11]
    };
    let table = calibrate(seeds);
    let wrong: Vec<String> = table
        .iter()
        .flat_map(|(kind, rows)| {
            rows.iter()
                .filter(|r| r.1)
                .map(move |r| format!("{kind}: {}", described(&r.2)))
        })
        .collect();
    assert!(wrong.is_empty(), "{wrong:?}");
    let offset = &table
        .iter()
        .find(|(k, _)| k == "offset")
        .expect("offset rows")
        .1;
    assert!(offset.iter().any(|r| r.0));
}

/// The reference tool's own output, taken from
/// `python3 -m media.tests.subtitle_calibration`, compared line for line.
/// `MEDIABOX_CALIBRATION_SEEDS` picks how many seeds (default 4, the file
/// holding the reference's answer for that count).
#[test]
fn the_calibration_table_is_the_references() {
    let count: u64 = std::env::var("MEDIABOX_CALIBRATION_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);
    let path = format!(
        "{}/tests/data/subtitles/calibration-{count}.txt",
        env!("CARGO_MANIFEST_DIR")
    );
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let expected: Vec<String> = expected
        .lines()
        .filter(|line| line.contains("applied-right="))
        .map(|line| line.split(" mean-cpu=").next().unwrap_or(line).to_string())
        .collect();
    let actual = calibration_lines(0..count);
    for line in &actual {
        println!("{line}");
    }
    assert_eq!(actual, expected);
}
