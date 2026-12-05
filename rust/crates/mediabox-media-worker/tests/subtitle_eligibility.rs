//! The subtitle pre-filter (`media/tests/test_subtitle_eligibility.py`):
//! the same synthetic film, renditions and seeds, and the same verdicts.

mod subsynth;

use mediabox_media_worker::subtitles::eligibility::{
    self as e, Eligibility, Reference, Thresholds, Verdict, canonical_ratios, snap_rate,
};
use serde_json::{Value, json};
use std::sync::OnceLock;
use subsynth::{
    Line, Rendition, dialogue, on_timeline, picture_events, rendition, text_events, with_step,
};

const NTSC: f64 = 24000.0 / 1001.0;
const DURATION: f64 = 6700.0;

/// One film, its embedded tracks, and a Turkish rendition.
struct Fixture {
    truth: Vec<Line>,
    picture: Reference,
    text: Reference,
    turkish: Vec<Line>,
}

fn fixture() -> &'static Fixture {
    static FIXTURE: OnceLock<Fixture> = OnceLock::new();
    FIXTURE.get_or_init(|| {
        let seed = 7;
        let truth = dialogue(seed, DURATION, 240.0);
        let picture = Reference::new(
            "picture",
            picture_events(&rendition(&truth, seed + 1, Rendition::default())),
            None,
        );
        let text = Reference::new(
            "text",
            text_events(&rendition(&truth, seed + 1, Rendition::default())),
            None,
        );
        let turkish = rendition(
            &truth,
            seed + 2,
            Rendition {
                jitter: 0.08,
                lag: 0.25,
                scene_lag: 0.25,
                ..Rendition::default()
            },
        );
        Fixture {
            truth,
            picture,
            text,
            turkish,
        }
    })
}

fn verdict(cues: &[Line], reference: &Reference, rate: Option<f64>) -> Verdict {
    e::evaluate(
        cues,
        reference,
        rate,
        Some(DURATION),
        0,
        &[],
        &Thresholds::default(),
    )
}

fn metrics(found: &Verdict) -> String {
    Value::Object(found.metrics.clone()).to_string()
}

fn number(found: &Verdict, key: &str) -> f64 {
    found.metrics[key]
        .as_f64()
        .unwrap_or_else(|| panic!("{key}: {}", metrics(found)))
}

fn almost(actual: Option<f64>, expected: f64, delta: f64) {
    let actual = actual.expect("a value");
    assert!((actual - expected).abs() <= delta, "{actual} vs {expected}");
}

// ---------------------------------------------------- TimelineCompatible

#[test]
fn social_network_like() {
    let f = fixture();
    let found = verdict(&on_timeline(&f.turkish, 1.0, -1.2), &f.text, Some(NTSC));
    assert_eq!(
        found.result,
        Eligibility::AcceptTimelineCompatible,
        "{}",
        metrics(&found)
    );
    assert_eq!(found.ratio, Some(1.0));
    almost(found.offset, -1.2, 0.3);
    assert_eq!(found.reference, "embedded-text");
    assert!(number(&found, "windowRms") > 0.1);
    assert!(number(&found, "residualDrift").abs() < Thresholds::default().max_residual_drift);
}

#[test]
fn a_large_constant_offset_against_a_picture_track() {
    let f = fixture();
    let found = verdict(&on_timeline(&f.turkish, 1.0, 13.76), &f.picture, Some(24.0));
    assert_eq!(
        found.result,
        Eligibility::AcceptTimelineCompatible,
        "{}",
        metrics(&found)
    );
    almost(found.offset, 13.76, 0.3);
}

#[test]
fn a_subtitle_that_stops_at_the_credits_is_whole() {
    let f = fixture();
    let found = verdict(&on_timeline(&f.turkish, 1.0, 0.0), &f.picture, Some(24.0));
    assert_eq!(
        found.result,
        Eligibility::AcceptTimelineCompatible,
        "{}",
        metrics(&found)
    );
}

// --------------------------------------------------------- WrongTimebase

#[test]
fn b_25_on_a_24_video() {
    let f = fixture();
    let found = verdict(
        &on_timeline(&f.turkish, 25.0 / 24.0, 0.4),
        &f.picture,
        Some(24.0),
    );
    assert_eq!(
        found.result,
        Eligibility::RejectTimebaseMismatch,
        "{}",
        metrics(&found)
    );
    assert_eq!(found.ratio_label.as_deref(), Some("25/24"));
}

#[test]
fn c_23976_on_a_24_video() {
    let f = fixture();
    let found = verdict(
        &on_timeline(&f.turkish, NTSC / 24.0, -0.2),
        &f.picture,
        Some(24.0),
    );
    assert_eq!(
        found.result,
        Eligibility::RejectTimebaseMismatch,
        "{}",
        metrics(&found)
    );
    assert_eq!(found.ratio_label.as_deref(), Some("23.976/24"));
}

#[test]
fn only_ratios_anchored_to_the_video_are_tried() {
    let th = Thresholds::default();
    let for_24 = canonical_ratios(Some(24.0), &th);
    let mut labels: Vec<&str> = for_24.iter().map(|(l, _)| l.as_str()).collect();
    labels.sort_unstable();
    assert_eq!(labels, ["1", "23.976/24", "25/24"]);
    let ratio = for_24.iter().find(|(l, _)| l == "25/24").unwrap().1;
    // `assertAlmostEqual`: equal to seven places.
    assert_eq!(((ratio - 25.0 / 24.0) * 1e7).round_ties_even(), 0.0);
    assert!(!for_24.iter().any(|(_, r)| *r == 25.0 / NTSC));
    let mut labels: Vec<String> = canonical_ratios(Some(NTSC), &th)
        .into_iter()
        .map(|(l, _)| l)
        .collect();
    labels.sort_unstable();
    assert_eq!(labels, ["1", "24/23.976", "25/23.976"]);
    assert_eq!(canonical_ratios(None, &th), [("1".to_string(), 1.0)]);
}

#[test]
fn rates_snap_or_are_unknown() {
    let th = Thresholds::default();
    assert_eq!(snap_rate(Some(1e9 / 41_708_333.0), &th), Some(NTSC));
    assert_eq!(snap_rate(Some(1e9 / 41_666_666.0), &th), Some(24.0));
    assert_eq!(snap_rate(Some(24000.0 / 1001.0), &th), Some(NTSC));
    assert_eq!(snap_rate(Some(23.5), &th), None);
    assert_eq!(snap_rate(None, &th), None);
}

// ---------------------------------------------------------------- Partial

#[test]
fn d_cd1() {
    let f = fixture();
    let half: Vec<Line> = f
        .turkish
        .iter()
        .copied()
        .filter(|l| l.1 < 0.49 * DURATION)
        .collect();
    let found = verdict(&on_timeline(&half, 1.0, 0.0), &f.picture, Some(24.0));
    assert_eq!(
        found.result,
        Eligibility::RejectPartial,
        "{}",
        metrics(&found)
    );
    assert_eq!(found.reason, "reference-continues");
    assert!(number(&found, "uncoveredReference") > 0.4);
}

#[test]
fn a_first_part_name_is_evidence_with_its_coverage() {
    let f = fixture();
    let most: Vec<Line> = f
        .turkish
        .iter()
        .copied()
        .filter(|l| l.1 < 0.7 * DURATION)
        .collect();
    let cues = on_timeline(&most, 1.0, 0.0);
    let unnamed = verdict(&cues, &f.picture, Some(24.0));
    assert_ne!(
        unnamed.result,
        Eligibility::RejectPartial,
        "{}",
        metrics(&unnamed)
    );
    let named = e::evaluate(
        &cues,
        &f.picture,
        Some(24.0),
        Some(DURATION),
        0,
        &[Some("To.Rome.With.Love.2012.CD1")],
        &Thresholds::default(),
    );
    assert_eq!(
        named.result,
        Eligibility::RejectPartial,
        "{}",
        metrics(&named)
    );
    assert_eq!(named.reason, "first-part-name");
    assert!(e::first_part_named(&[Some("Film 1of2")]));
    assert!(e::first_part_named(&[Some("film.part1.srt")]));
    assert!(!e::first_part_named(&[Some("Film 2012 1080p")]));
}

#[test]
fn a_trailers_lines_without_any_reference() {
    let trailer: Vec<Line> = (0..40)
        .map(|i| (10.0 + f64::from(i), 11.0 + f64::from(i)))
        .collect();
    let found = e::partial(
        &trailer,
        Some(DURATION),
        None,
        &[("1".to_string(), 1.0)],
        &[],
        &Thresholds::default(),
    )
    .expect("partial");
    assert_eq!(found.0, "does-not-cover-film");
}

// ----------------------------------------------------------- WrongRelease

#[test]
fn e_a_step_at_ratio_1() {
    let f = fixture();
    let cues = on_timeline(&with_step(&f.turkish, 0.7 * DURATION, 3.5), 1.0, 0.0);
    let found = verdict(&cues, &f.text, Some(NTSC));
    assert_eq!(
        found.result,
        Eligibility::RejectWrongRelease,
        "{}",
        metrics(&found)
    );
    assert_eq!(found.reason, "offset-step");
    let jump = found.metrics["step"]["jump"].as_f64().unwrap();
    assert!((jump.abs() - 3.5).abs() <= 0.5, "{jump}");
}

#[test]
fn a_step_is_not_hidden_behind_the_ratio_it_also_fits() {
    let f = fixture();
    let cues = on_timeline(
        &with_step(&f.turkish, 0.6 * DURATION, 3.4),
        24.0 / NTSC,
        -81.7,
    );
    let found = verdict(&cues, &f.text, Some(NTSC));
    assert_eq!(
        found.result,
        Eligibility::RejectWrongRelease,
        "{}",
        metrics(&found)
    );
}

#[test]
fn an_opening_the_video_does_not_have() {
    let f = fixture();
    let mut opening: Vec<Line> = (0..12)
        .map(|i| (-60.0 + 4.0 * f64::from(i), -58.0 + 4.0 * f64::from(i)))
        .collect();
    opening.extend_from_slice(&f.turkish);
    let cues = on_timeline(&opening, 1.0, -81.7);
    let found = verdict(&cues, &f.picture, Some(24.0));
    assert_eq!(
        found.result,
        Eligibility::RejectWrongRelease,
        "{}",
        metrics(&found)
    );
    assert_eq!(found.reason, "cues-outside-video");
}

#[test]
fn reversed_timings() {
    let f = fixture();
    let found = e::evaluate(
        &on_timeline(&f.turkish, 1.0, 0.0),
        &f.picture,
        Some(24.0),
        Some(DURATION),
        2,
        &[],
        &Thresholds::default(),
    );
    assert_eq!(found.result, Eligibility::RejectWrongRelease);
    assert_eq!(found.reason, "reversed-cues");
}

// ----------------------------------------------------------- Inconclusive

#[test]
fn f_noncanonical_ratio() {
    let f = fixture();
    let found = verdict(
        &on_timeline(&f.turkish, 1.042625, 0.0),
        &f.picture,
        Some(24.0),
    );
    assert_eq!(
        found.result,
        Eligibility::Inconclusive,
        "{}",
        metrics(&found)
    );
}

#[test]
fn the_residual_drift_gate() {
    let f = fixture();
    let cues = on_timeline(&f.turkish, 1.00012, 0.0);
    let strict = Thresholds {
        max_residual_drift: 0.3,
        ..Thresholds::default()
    };
    let found = e::evaluate(
        &cues,
        &f.picture,
        Some(24.0),
        Some(DURATION),
        0,
        &[],
        &strict,
    );
    assert_eq!(
        found.result,
        Eligibility::Inconclusive,
        "{}",
        metrics(&found)
    );
    assert_eq!(found.reason, "residual-drift");
}

#[test]
fn another_films_subtitle() {
    let f = fixture();
    let other = rendition(
        &dialogue(99, DURATION, 240.0),
        3,
        Rendition {
            jitter: 0.08,
            lag: 0.25,
            ..Rendition::default()
        },
    );
    let found = verdict(&other, &f.picture, Some(24.0));
    assert_eq!(
        found.result,
        Eligibility::Inconclusive,
        "{}",
        metrics(&found)
    );
    assert_eq!(found.reason, "no-timeline-match");
}

#[test]
fn an_unknown_video_rate_tries_ratio_1_only() {
    let f = fixture();
    let found = verdict(&on_timeline(&f.turkish, 25.0 / 24.0, 0.0), &f.picture, None);
    assert_ne!(found.result, Eligibility::AcceptTimelineCompatible);
    let keys: Vec<&String> = found.metrics["ratios"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    assert_eq!(keys, ["1"]);
}

// -------------------------------------------------------- SecondReference

#[test]
fn two_renditions_of_the_same_dialogue_confirm_each_other() {
    let f = fixture();
    let other = Reference::new(
        "picture",
        picture_events(&rendition(&f.truth, 31, Rendition::default())),
        None,
    );
    assert_eq!(
        e::cross_check(&f.picture, &other, Some(24.0), &Thresholds::default()),
        "confirmed"
    );
}

#[test]
fn a_track_on_another_timebase_makes_the_reference_ambiguous() {
    let f = fixture();
    let shifted = on_timeline(
        &rendition(&f.truth, 31, Rendition::default()),
        25.0 / 24.0,
        0.0,
    );
    let other = Reference::new("picture", picture_events(&shifted), None);
    assert_eq!(
        e::cross_check(&f.picture, &other, Some(24.0), &Thresholds::default()),
        "ambiguous"
    );
}

#[test]
fn a_handful_of_events_says_nothing() {
    let f = fixture();
    let few = Reference::new("picture", f.picture.times[..20].to_vec(), None);
    assert_eq!(
        e::cross_check(&f.picture, &few, Some(24.0), &Thresholds::default()),
        "single"
    );
}

// ------------------------------------------------------------ FromTheSound

fn answer(fields: Value) -> Verdict {
    let mut base = json!({"model": "offset", "decision": "apply", "offset": 1.5, "scale": 1.0, "reason": "confident"});
    for (key, value) in fields.as_object().unwrap() {
        base[key] = value.clone();
    }
    e::from_audio(&base, Some(24.0), &Thresholds::default())
}

#[test]
fn an_offset_is_accepted() {
    let found = answer(json!({}));
    assert_eq!(found.result, Eligibility::AcceptTimelineCompatible);
    assert_eq!(found.reference, "audio");
}

#[test]
fn a_canonical_scale_is_a_timebase_mismatch() {
    let found = answer(json!({"model": "linear", "scale": 25.0 / 24.0}));
    assert_eq!(found.result, Eligibility::RejectTimebaseMismatch);
    assert_eq!(found.ratio_label.as_deref(), Some("25/24"));
}

#[test]
fn any_other_scale_is_inconclusive() {
    assert_eq!(
        answer(json!({"model": "linear", "scale": 1.0004})).result,
        Eligibility::Inconclusive
    );
}

#[test]
fn a_cut_is_a_wrong_release() {
    assert_eq!(
        answer(json!({"model": "piecewise"})).result,
        Eligibility::RejectWrongRelease
    );
    let rejected = answer(
        json!({"model": "rejected", "decision": "reject", "reason": "unresolved-unexplained-region"}),
    );
    assert_eq!(rejected.result, Eligibility::RejectWrongRelease);
}

#[test]
fn a_short_subtitle_is_partial_and_doubt_is_inconclusive() {
    let partial =
        answer(json!({"model": "rejected", "decision": "reject", "reason": "does-not-cover-film"}));
    assert_eq!(partial.result, Eligibility::RejectPartial);
    let low =
        answer(json!({"model": "rejected", "decision": "reject", "reason": "low-confidence"}));
    assert_eq!(low.result, Eligibility::Inconclusive);
}

// -------------------------------------------------------------- the index

mod mock;

use mediabox_media_worker::http::Access;
use mediabox_media_worker::security::{LocalPaths, SourcePolicy};
use mediabox_media_worker::subtitles::mkv;
use mediabox_media_worker::subtitles::pyfloat as pf;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

fn id_bytes(value: u64) -> Vec<u8> {
    let length = (64 - value.leading_zeros()).div_ceil(8) as usize;
    value.to_be_bytes()[8 - length..].to_vec()
}

/// An 8-byte EBML size.
fn size_bytes(n: usize) -> Vec<u8> {
    ((1u64 << 56) | n as u64).to_be_bytes().to_vec()
}

fn element(eid: u64, payload: &[u8]) -> Vec<u8> {
    [id_bytes(eid), size_bytes(payload.len()), payload.to_vec()].concat()
}

fn uint(eid: u64, value: u64) -> Vec<u8> {
    let length = ((64 - value.leading_zeros()).div_ceil(8) as usize).max(1);
    element(eid, &value.to_be_bytes()[8 - length..])
}

/// A small, valid Matroska file: head, one filler cluster, Cues last.
fn make_mkv(
    video_ns: u64,
    keyframes: &[f64],
    subtitle_times: &[(u64, Vec<f64>)],
    filler: usize,
) -> Vec<u8> {
    let info = element(
        mkv::INFO,
        &[
            uint(mkv::TIMESTAMP_SCALE, 1_000_000),
            element(mkv::DURATION, &(DURATION * 1000.0).to_be_bytes()),
        ]
        .concat(),
    );
    let entry = |parts: Vec<Vec<u8>>| element(mkv::TRACK_ENTRY, &parts.concat());
    let tracks = element(
        mkv::TRACKS,
        &[
            entry(vec![
                uint(mkv::TRACK_NUMBER, 1),
                uint(mkv::TRACK_TYPE, 1),
                element(mkv::CODEC_ID, b"V_MPEG4/ISO/AVC"),
                uint(mkv::DEFAULT_DURATION, video_ns),
            ]),
            entry(vec![
                uint(mkv::TRACK_NUMBER, 5),
                uint(mkv::TRACK_TYPE, 17),
                element(mkv::CODEC_ID, b"S_HDMV/PGS"),
                element(mkv::LANGUAGE, b"hun"),
            ]),
            entry(vec![
                uint(mkv::TRACK_NUMBER, 6),
                uint(mkv::TRACK_TYPE, 17),
                element(mkv::CODEC_ID, b"S_TEXT/UTF8"),
                element(mkv::LANGUAGE, b"eng"),
            ]),
        ]
        .concat(),
    );
    let cluster = element(mkv::CLUSTER, &vec![0u8; filler]);
    let mut sorted_subtitles = subtitle_times.to_vec();
    sorted_subtitles.sort_by_key(|(n, _)| *n);
    let mut points: Vec<(i64, u64)> = Vec::new();
    for (number, times) in std::iter::once((1u64, keyframes.to_vec())).chain(sorted_subtitles) {
        for t in times {
            points.push((pf::round_i64(t * 1000.0), number));
        }
    }
    points.sort_unstable();
    let cues = element(
        mkv::CUES,
        &points
            .iter()
            .map(|(ms, n)| {
                element(
                    mkv::CUE_POINT,
                    &[
                        uint(mkv::CUE_TIME, *ms as u64),
                        element(mkv::CUE_TRACK_POSITIONS, &uint(mkv::CUE_TRACK, *n)),
                    ]
                    .concat(),
                )
            })
            .collect::<Vec<_>>()
            .concat(),
    );
    let eight = |eid: u64, value: u64| element(eid, &value.to_be_bytes());
    let seek_head8 = |positions: &[(u64, u64)]| {
        element(
            mkv::SEEK_HEAD,
            &positions
                .iter()
                .map(|(k, v)| {
                    element(
                        mkv::SEEK,
                        &[
                            element(mkv::SEEK_ID, &id_bytes(*k)),
                            eight(mkv::SEEK_POSITION, *v),
                        ]
                        .concat(),
                    )
                })
                .collect::<Vec<_>>()
                .concat(),
        )
    };
    let placeholder = seek_head8(&[(mkv::INFO, 0), (mkv::TRACKS, 0), (mkv::CUES, 0)]);
    let body_start = placeholder.len() as u64;
    let positions = [
        (mkv::INFO, body_start),
        (mkv::TRACKS, body_start + info.len() as u64),
        (
            mkv::CUES,
            body_start + (info.len() + tracks.len() + cluster.len()) as u64,
        ),
    ];
    let segment_body = [seek_head8(&positions), info, tracks, cluster, cues].concat();
    let header = element(0x1A45_DFA3, &element(0x4282, b"matroska"));
    [header, element(mkv::SEGMENT, &segment_body)].concat()
}

fn keyframes(rate: f64) -> Vec<f64> {
    (0..400)
        .map(|k| pf::round(f64::from(k * 48) / rate, 3))
        .collect()
}

fn rates() -> Vec<f64> {
    e::canonical_rates().iter().map(|(_, r)| *r).collect()
}

/// A directory of its own per test, in the cargo test directory.
fn directory(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("wp04-index")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn local_policy(dir: &std::path::Path) -> SourcePolicy {
    SourcePolicy {
        allowed_file_prefixes: vec![dir.display().to_string()],
        resolve_names: false,
        ..SourcePolicy::default()
    }
}

struct Local {
    dir: PathBuf,
    data: Vec<u8>,
    pgs: Vec<f64>,
}

fn local(name: &str) -> Local {
    let f = fixture();
    let dir = directory(name);
    let pgs = f.picture.times.clone();
    let data = make_mkv(
        41_666_666,
        &keyframes(24.0),
        &[(5, pgs.clone()), (6, f.text.times.clone())],
        300_000,
    );
    std::fs::write(dir.join("film.mkv"), &data).unwrap();
    Local { dir, data, pgs }
}

fn open(dir: &std::path::Path, name: &str, budget: u64) -> mkv::FileRanges {
    let url = format!("file://{}/{name}", dir.display());
    mkv::FileRanges::open_with_budget(&url, &local_policy(dir), budget).unwrap()
}

#[test]
fn the_index_of_a_local_file() {
    let fixture = local("local");
    let mut ranges = open(&fixture.dir, "film.mkv", mkv::INDEX_BUDGET);
    let index = mkv::read_index(&mut ranges).unwrap();
    assert!((index.duration.unwrap() - DURATION).abs() < 1e-7);
    let kinds: Vec<(u64, Option<&str>)> = index
        .tracks
        .iter()
        .filter(|t| t.kind == mkv::SUBTITLE)
        .map(|t| (t.number, mkv::subtitle_kind(&t.codec)))
        .collect();
    assert_eq!(kinds, [(5, Some("picture")), (6, Some("text"))]);
    assert_eq!(index.cues_of(5).len(), fixture.pgs.len());
    assert!((index.cues_of(5)[10] - fixture.pgs[10]).abs() <= 0.001);
    assert!((index.bytes_read as usize) < fixture.data.len() - 200_000);
}

#[test]
fn the_video_rate_is_the_declared_one_on_its_grid() {
    let fixture = local("grid");
    let index = mkv::read_index(&mut open(&fixture.dir, "film.mkv", mkv::INDEX_BUDGET)).unwrap();
    assert_eq!(mkv::video_rate(&index, &rates()), Some(24.0));
    let contradicted = make_mkv(
        41_666_666,
        &keyframes(NTSC),
        &[(5, fixture.pgs.clone())],
        300_000,
    );
    std::fs::write(fixture.dir.join("contradicted.mkv"), contradicted).unwrap();
    let index = mkv::read_index(&mut open(
        &fixture.dir,
        "contradicted.mkv",
        mkv::INDEX_BUDGET,
    ))
    .unwrap();
    assert_eq!(mkv::video_rate(&index, &rates()), None);
}

#[test]
fn the_budget_is_the_budget() {
    let fixture = local("budget");
    let caught = mkv::read_index(&mut open(&fixture.dir, "film.mkv", 70_000)).unwrap_err();
    assert_eq!(caught.reason, "byte-budget");
}

#[test]
fn a_file_that_is_not_matroska() {
    let dir = directory("mp4");
    let mut data = b"\0\0\0\x18ftypmp42".to_vec();
    data.extend(vec![0u8; 1000]);
    std::fs::write(dir.join("film.mp4"), data).unwrap();
    let caught = mkv::read_index(&mut open(&dir, "film.mp4", mkv::INDEX_BUDGET)).unwrap_err();
    assert_eq!(caught.reason, "not-matroska");
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Honest,
    Lying,
    IgnoresRange,
}

/// One file served three ways: honestly, as the CDN that said it would send
/// 29 GB for `bytes=0-0`, and ignoring Range altogether.
fn serve(mode: Mode) -> (mock::MockServer, Arc<Vec<u8>>) {
    let data = Arc::new(make_mkv(
        41_708_333,
        &keyframes(NTSC),
        &[(5, fixture().picture.times.clone())],
        4_000_000,
    ));
    let served = Arc::clone(&data);
    let server = mock::MockServer::start(Arc::new(move |request, stream| {
        let total = served.len();
        let wanted = request.header("range").unwrap_or("");
        let (start, end) = wanted
            .trim_start_matches("bytes=")
            .split_once('-')
            .unwrap_or(("", ""));
        let start: usize = start.parse().unwrap_or(0);
        let end: usize = end.parse().unwrap_or(total - 1);
        let (status, length, content_range, body) = match mode {
            Mode::IgnoresRange => (200, total, None, &served[..]),
            Mode::Lying => (
                206,
                total - start,
                Some(format!("bytes {start}-{end}/{total}")),
                &served[start..],
            ),
            Mode::Honest => {
                let body = &served[start..=end.min(total - 1)];
                (
                    206,
                    body.len(),
                    Some(format!("bytes {start}-{end}/{total}")),
                    body,
                )
            }
        };
        let mut headers = vec![("Content-Length", length.to_string())];
        if let Some(range) = content_range {
            headers.push(("Content-Range", range));
        }
        if mock::write_head(stream, status, &headers).is_err() {
            return;
        }
        for chunk in body.chunks(16384) {
            if stream.write_all(chunk).is_err() {
                break;
            }
        }
    }));
    (server, data)
}

/// The test server is on the loopback, as every test server is; it stands in
/// for a public one (`LocalPaths::Any`).
fn public(server: &mock::MockServer) -> Access {
    Access::Public(SourcePolicy {
        allowed_local_origins: [(server.origin(), LocalPaths::Any)].into_iter().collect(),
        resolve_names: false,
        ..SourcePolicy::default()
    })
}

#[test]
fn honest_ranges() {
    let (server, data) = serve(Mode::Honest);
    let url = server.url("/film.mkv");
    let size = mkv::remote_size(&url, &public(&server)).unwrap();
    assert_eq!(size as usize, data.len());
    let mut ranges = mkv::HttpRanges::new(&url, size, public(&server));
    let index = mkv::read_index(&mut ranges).unwrap();
    assert_eq!(mkv::video_rate(&index, &rates()), Some(NTSC));
    assert!(mkv::Ranges::spent(&ranges) < 400_000);
}

#[test]
fn a_server_promising_the_whole_file_is_read_no_further_than_asked() {
    let (server, data) = serve(Mode::Lying);
    let url = server.url("/film.mkv");
    let size = mkv::remote_size(&url, &public(&server)).unwrap();
    assert_eq!(size as usize, data.len());
    let mut ranges = mkv::HttpRanges::new(&url, size, public(&server));
    let index = mkv::read_index(&mut ranges).unwrap();
    assert!(!index.cues_of(5).is_empty());
    assert!(mkv::Ranges::spent(&ranges) < 400_000);
}

#[test]
fn a_server_that_ignores_range_is_refused_after_one_bounded_read() {
    let (server, data) = serve(Mode::IgnoresRange);
    let url = server.url("/film.mkv");
    assert!(mkv::remote_size(&url, &public(&server)).is_err());
    let mut ranges = mkv::HttpRanges::new(&url, data.len() as u64, public(&server));
    assert!(mkv::read_index(&mut ranges).is_err());
    assert!(mkv::Ranges::spent(&ranges) <= mkv::HEAD_BYTES + 1);
}

/// The service's own index reader, with nothing replaced: the reference of
/// a film streamed over HTTP comes from its Cues, read in ranges under the
/// budget, kept on disk, and read once for that film whichever subtitle
/// asks.
#[test]
fn the_service_reads_the_reference_from_the_files_own_cues() {
    use mediabox_media_worker::subtitles::runner::Engine;
    use mediabox_media_worker::subtitles::service::{
        DEFAULT_MAX_BYTES, REFERENCE_VERSION, ServiceConfig, SubtitleService, VideoContext,
    };
    let (server, _) = serve(Mode::Honest);
    let cache =
        std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("wp04-eligibility-service");
    let _ = std::fs::remove_dir_all(&cache);
    let policy = SourcePolicy {
        allowed_local_origins: [(server.origin(), LocalPaths::Any)].into_iter().collect(),
        resolve_names: false,
        ..SourcePolicy::default()
    };
    let service = SubtitleService::new(
        ServiceConfig {
            root: Some(cache.to_string_lossy().into_owned()),
            base_url: "http://127.0.0.1:8790".into(),
            streaming_server_url: mock::closed_origin(),
            ffmpeg: "ffmpeg".into(),
            max_bytes: DEFAULT_MAX_BYTES,
            policy,
            gateway: None,
            engine: Engine {
                program: env!("CARGO_BIN_EXE_mediabox-media-worker").into(),
            },
            opensubtitles: None,
        },
        None,
        std::sync::Arc::new(|_| true),
    )
    .unwrap();
    let context = VideoContext {
        session_id: "x".repeat(32),
        source_url: server.url("/film.mkv"),
        kind: "http".into(),
        identity: "url:cues".into(),
        container: Some("matroska,webm".into()),
        embedded_subtitles: Some(1),
        ..VideoContext::default()
    };
    let info = service.reference(&context, &|| false).unwrap();
    let reference = info.reference.as_ref().expect("the Cues are the reference");
    assert_eq!(info.reason, "");
    assert_eq!(reference.track, Some(5));
    assert_eq!(reference.kind, "picture");
    assert_eq!(info.video_rate, Some(NTSC));
    assert!(
        info.bytes > 0 && info.bytes < mkv::INDEX_BUDGET as i64,
        "{}",
        info.bytes
    );
    let expected: Vec<f64> = fixture()
        .picture
        .times
        .iter()
        .copied()
        .filter(|t| *t > 0.5)
        .collect();
    assert_eq!(reference.times.len(), expected.len());
    // Kept, and not read again.
    let asked = server.seen().len();
    assert_eq!(service.reference(&context, &|| false).unwrap(), info);
    assert_eq!(server.seen().len(), asked);
    let kept = service
        .store
        .reference("url:cues", REFERENCE_VERSION)
        .unwrap();
    assert_eq!(kept["reference"]["track"], 5);
}

// ------------------------------------ WP04-02: the torrent's own Cues

const TORRENT: &str = "0123456789abcdef0123456789abcdef01234567";
const TO_SETTINGS: &str = "1111111111111111111111111111111111111111";
const OFF_ORIGIN: &str = "2222222222222222222222222222222222222222";

/// The streaming server as the worker meets it in production: `/opensubHash`,
/// the film at its media path in honest ranges, a media path that redirects
/// to `/settings`, one that redirects to another origin, and `/settings`.
fn streaming_server(elsewhere: &str) -> (mock::MockServer, Arc<Vec<u8>>) {
    let data = Arc::new(make_mkv(
        41_708_333,
        &keyframes(NTSC),
        &[(5, fixture().picture.times.clone())],
        4_000_000,
    ));
    let served = Arc::clone(&data);
    let elsewhere = elsewhere.to_string();
    let server = mock::MockServer::start(Arc::new(move |request, stream| {
        let path = request.path().to_string();
        if path == "/opensubHash" {
            let body = serde_json::to_vec(
                &json!({"result": {"hash": "00ff00ff00ff00ff", "size": served.len()}}),
            )
            .unwrap();
            mock::respond(
                stream,
                200,
                &[("Content-Length", body.len().to_string())],
                &body,
            );
        } else if path == format!("/{TO_SETTINGS}/0") {
            mock::respond(
                stream,
                302,
                &[
                    ("Location", "/settings".to_string()),
                    ("Content-Length", "0".into()),
                ],
                b"",
            );
        } else if path == format!("/{OFF_ORIGIN}/0") {
            mock::respond(
                stream,
                302,
                &[
                    ("Location", format!("{elsewhere}/{TORRENT}/0")),
                    ("Content-Length", "0".into()),
                ],
                b"",
            );
        } else if path == format!("/{TORRENT}/0") {
            let total = served.len();
            let wanted = request.header("range").unwrap_or("");
            let (start, end) = wanted
                .trim_start_matches("bytes=")
                .split_once('-')
                .unwrap_or(("", ""));
            let start: usize = start.parse().unwrap_or(0);
            let end: usize = end.parse::<usize>().unwrap_or(total - 1).min(total - 1);
            let body = &served[start..=end];
            let headers = vec![
                ("Content-Length", body.len().to_string()),
                ("Content-Range", format!("bytes {start}-{end}/{total}")),
            ];
            if mock::write_head(stream, 206, &headers).is_ok() {
                let _ = stream.write_all(body);
            }
        } else {
            mock::respond(stream, 404, &[("Content-Length", "0".into())], b"");
        }
    }));
    (server, data)
}

/// Anything at all; it must never be asked.
fn counting_server() -> mock::MockServer {
    mock::MockServer::start(Arc::new(|_, stream| {
        mock::respond(stream, 404, &[("Content-Length", "0".into())], b"");
    }))
}

fn torrent_core(server: &mock::MockServer, name: &str) -> mediabox_media_worker::api::MediaCore {
    let cache = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("wp04-fix-torrent")
        .join(name);
    let _ = std::fs::remove_dir_all(&cache);
    let core = mediabox_media_worker::api::MediaCore::new(
        mediabox_media_worker::config::MediaCoreConfig {
            streaming_server_url: server.origin(),
            stremio_api_url: mock::closed_origin(),
            subtitle_cache_dir: Some(cache.to_string_lossy().into_owned()),
            subtitle_engine: Some(env!("CARGO_BIN_EXE_mediabox-media-worker").into()),
            ..Default::default()
        },
    )
    .unwrap();
    // No media session stands behind these contexts: the film is "playing".
    core.subtitles
        .set_hooks(|hooks| hooks.alive = Arc::new(|_| true));
    core
}

fn matroska() -> mediabox_media_worker::inspector::MediaInfo {
    use mediabox_media_worker::inspector::{Container, MediaInfo, SubtitleTrack};
    MediaInfo {
        source_url: String::new(),
        container: Container {
            format_name: Some("matroska,webm".into()),
            ..Container::default()
        },
        video: Vec::new(),
        audio: Vec::new(),
        subtitles: vec![SubtitleTrack {
            stream_index: 2,
            codec: Some("hdmv_pgs_subtitle".into()),
            language: Some("hun".into()),
            title: None,
            is_default: false,
            is_forced: false,
        }],
        warnings: Vec::new(),
        probe_duration_seconds: None,
    }
}

fn srt(cues: &[Line]) -> Vec<u8> {
    let stamp = |t: f64| {
        let ms = pf::round(t * 1000.0, 0) as i64;
        format!(
            "{:02}:{:02}:{:02},{:03}",
            ms / 3_600_000,
            ms / 60000 % 60,
            ms / 1000 % 60,
            ms % 1000
        )
    };
    cues.iter()
        .enumerate()
        .map(|(i, (a, b))| {
            format!(
                "{}\n{} --> {}\nline {}\n",
                i + 1,
                stamp(*a),
                stamp(*b),
                i + 1
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes()
}

fn paths_asked(server: &mock::MockServer) -> Vec<String> {
    server.seen().iter().map(|r| r.path().to_string()).collect()
}

/// The production policy (`LocalPaths::StreamingMedia` for the streaming
/// server): a torrent's Matroska Cues are read in ranges from its media
/// path, the embedded track is the reference, and the sync's eligibility
/// stage uses it.
#[test]
fn a_torrents_cues_are_read_from_its_media_path_under_the_production_policy() {
    let (server, data) = streaming_server(&mock::closed_origin());
    let core = torrent_core(&server, "positive");
    let session = "t".repeat(32);
    let source = server.url(&format!("/{TORRENT}/0"));
    let _ = core
        .subtitles
        .register(&session, &source, Some(&matroska()), None);
    // The video's identity comes from `/opensubHash`, as before.
    let prepared = core.handle(
        "POST",
        "/media/subtitles/prepare",
        Some(br#"{"sessionId": "tttttttttttttttttttttttttttttttt"}"#),
    );
    assert_eq!(prepared.status, 200);
    assert_eq!(
        prepared.json()["video"]["identity"],
        format!("osh:00ff00ff00ff00ff:{}", data.len())
    );

    let context = core.subtitles.context_of(&session).unwrap();
    assert_eq!(context.kind, "torrent");
    let info = core.subtitles.reference(&context, &|| false).unwrap();
    assert_eq!(info.reason, "", "{info:?}");
    let reference = info.reference.as_ref().expect("the Cues are the reference");
    assert_eq!(
        (reference.track, reference.kind.as_str()),
        (Some(5), "picture")
    );
    assert_eq!(info.video_rate, Some(NTSC));
    assert!(
        info.bytes > 0 && info.bytes < mkv::INDEX_BUDGET as i64,
        "{}",
        info.bytes
    );
    let asked = paths_asked(&server);
    assert!(asked.iter().any(|p| *p == format!("/{TORRENT}/0")));
    assert!(
        asked
            .iter()
            .all(|p| p == "/opensubHash" || *p == format!("/{TORRENT}/0")),
        "{asked:?}"
    );
    assert!(
        server
            .seen()
            .iter()
            .filter(|r| r.path() != "/opensubHash")
            .all(|r| r.header("range").is_some())
    );

    // The eligibility stage of a sync is timed by that reference.
    let document = mediabox_media_worker::subtitles::formats::parse(
        &srt(&on_timeline(&fixture().turkish, 1.0, 13.76)),
        Some("tur"),
    )
    .unwrap();
    let key = core.subtitles.store.put(&document).unwrap();
    let body = serde_json::to_vec(&json!({"sessionId": session, "key": key, "duration": DURATION}))
        .unwrap();
    let started = core.handle("POST", "/media/subtitles/sync", Some(&body));
    assert_eq!(started.status, 202, "{}", started.json());
    let job = started.json()["job"].as_str().unwrap().to_string();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let answer = loop {
        let answer = core
            .handle("GET", &format!("/media/subtitles/sync/{job}"), None)
            .json();
        if answer["state"] != "running" || std::time::Instant::now() > deadline {
            break answer;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(
        answer["eligibility"]["result"], "ACCEPT_TIMELINE_COMPATIBLE",
        "{answer}"
    );
    assert_eq!(answer["eligibility"]["reference"], "embedded-picture");
    assert_eq!(answer["result"]["reason"], "embedded-reference");
    almost(answer["apply"]["subDelay"].as_f64(), 13.76, 0.3);
    core.shutdown();
}

fn refused_reference(
    core: &mediabox_media_worker::api::MediaCore,
    source: &str,
    kind_expected: &str,
) -> String {
    let session = "n".repeat(32);
    let _ = core
        .subtitles
        .register(&session, source, Some(&matroska()), None);
    let mut context = core.subtitles.context_of(&session).unwrap();
    assert_eq!(context.kind, kind_expected);
    context.identity = format!("url:{source}");
    context.size = Some(4_200_000);
    let info = core.subtitles.reference(&context, &|| false).unwrap();
    assert!(info.reference.is_none(), "{info:?}");
    info.reason
}

#[test]
fn a_torrent_media_path_redirected_to_settings_is_not_followed() {
    let (server, _) = streaming_server(&mock::closed_origin());
    let core = torrent_core(&server, "to-settings");
    let reason = refused_reference(&core, &server.url(&format!("/{TO_SETTINGS}/0")), "torrent");
    assert!(reason.contains("refused"), "{reason}");
    let asked = paths_asked(&server);
    // The media path was asked; the redirect it answered was not followed.
    assert!(asked.contains(&format!("/{TO_SETTINGS}/0")), "{asked:?}");
    assert!(!asked.iter().any(|p| p == "/settings"), "{asked:?}");
    core.shutdown();
}

#[test]
fn a_torrent_media_path_redirected_off_its_origin_is_not_followed() {
    let elsewhere = counting_server();
    let (server, _) = streaming_server(&elsewhere.origin());
    let core = torrent_core(&server, "off-origin");
    let reason = refused_reference(&core, &server.url(&format!("/{OFF_ORIGIN}/0")), "torrent");
    assert!(reason.contains("refused"), "{reason}");
    assert!(paths_asked(&server).contains(&format!("/{OFF_ORIGIN}/0")));
    assert!(elsewhere.seen().is_empty(), "{:?}", paths_asked(&elsewhere));
    core.shutdown();
}

#[test]
fn a_streaming_server_path_that_is_not_media_is_never_asked() {
    let (server, _) = streaming_server(&mock::closed_origin());
    let core = torrent_core(&server, "not-media");
    for path in [
        "/settings",
        "/stats.json",
        &format!("/{TORRENT}/0/../../settings"),
        "/yt/a/b",
    ] {
        refused_reference(&core, &server.url(path), "torrent");
    }
    assert!(server.seen().is_empty(), "{:?}", paths_asked(&server));
    core.shutdown();
}

#[test]
fn a_public_source_never_gains_the_streaming_servers_grant() {
    // A public source (here a loopback stand-in for one) that redirects to
    // the streaming server's media path: the public role refuses the local
    // origin, so the streaming server is never asked.
    let (server, _) = streaming_server(&mock::closed_origin());
    let target = server.url(&format!("/{TORRENT}/0"));
    let public = mock::MockServer::start(Arc::new(move |_, stream| {
        mock::respond(
            stream,
            302,
            &[("Location", target.clone()), ("Content-Length", "0".into())],
            b"",
        );
    }));
    let core = torrent_core(&server, "public-to-local");
    // With the production policy a loopback public source is refused at
    // once; the public role is what is tried, and nothing local is reached.
    refused_reference(&core, &public.url("/film.mkv"), "http");
    assert!(server.seen().is_empty(), "{:?}", paths_asked(&server));
    // And through `Access::Public` directly, the loopback stand-in allowed
    // as a public host: its redirect to the streaming server is refused.
    let policy = SourcePolicy {
        allowed_local_origins: [
            (public.origin(), LocalPaths::Any),
            (server.origin(), LocalPaths::StreamingMedia),
        ]
        .into_iter()
        .collect(),
        resolve_names: false,
        ..SourcePolicy::default()
    };
    let refused = mkv::remote_size(&public.url("/film.mkv"), &Access::Public(policy));
    assert!(refused.is_err());
    assert_eq!(public.seen().len(), 1);
    assert!(server.seen().is_empty(), "{:?}", paths_asked(&server));
    core.shutdown();
}
