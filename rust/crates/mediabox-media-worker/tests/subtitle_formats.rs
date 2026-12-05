//! Subtitle files in and out: the times change, nothing else does
//! (`media/tests/test_subtitle_formats.py`, every case).

use flate2::Compression;
use flate2::write::GzEncoder;
use mediabox_media_worker::subtitles::codepages::CP1254;
use mediabox_media_worker::subtitles::formats::{Document, parse, parse_text};
use std::io::Write;

const SRT: &str = "1
00:00:01,000 --> 00:00:03,500
Merhaba.

2
00:00:05,250 --> 00:00:07,000
<i>İki satır,</i>
ikinci satır.

3
00:01:00,000 --> 00:01:02,000
Üç.
";

const VTT: &str = "WEBVTT

intro
00:01.000 --> 00:03.500 align:start position:10%
Hello

00:00:05.250 --> 00:00:07.000
World
";

const ASS: &str = "[Script Info]
ScriptType: v4.00+
PlayResX: 1920

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour
Style: Default,Arial,48,&H00FFFFFF

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.50,Default,,0,0,0,,{\\pos(960,1000)}Merhaba, dünya
Comment: 0,0:00:02.00,0:00:04.00,Default,,0,0,0,,not a line
Dialogue: 0,0:00:05.25,0:00:07.00,Default,,0,0,0,,{\\an8}İkinci
";

fn times(document: &Document) -> Vec<(f64, f64)> {
    document.cues.iter().map(|c| (c.start, c.end)).collect()
}

/// `text.encode("cp1254")`, from the code page's own table.
fn cp1254(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| {
            if (c as u32) < 0x80 {
                c as u8
            } else {
                0x80 + CP1254.iter().position(|t| *t == c).expect("in cp1254") as u8
            }
        })
        .collect()
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

// ---------------------------------------------------------------- Reading

#[test]
fn srt() {
    let document = parse_text(SRT).unwrap();
    assert_eq!(document.format, "srt");
    assert_eq!(times(&document), [(1.0, 3.5), (5.25, 7.0), (60.0, 62.0)]);
}

#[test]
fn webvtt_with_and_without_hours() {
    let document = parse_text(VTT).unwrap();
    assert_eq!(document.format, "vtt");
    assert_eq!(times(&document), [(1.0, 3.5), (5.25, 7.0)]);
}

#[test]
fn ass_reads_dialogue_not_comments() {
    let document = parse_text(ASS).unwrap();
    assert_eq!(document.format, "ass");
    assert_eq!(times(&document), [(1.0, 3.5), (5.25, 7.0)]);
}

#[test]
fn ssa_is_told_apart() {
    let document = parse_text(&ASS.replace("v4.00+", "v4.00")).unwrap();
    assert_eq!(document.format, "ssa");
}

#[test]
fn a_turkish_subtitle_in_its_old_code_page() {
    let document = parse(&cp1254(SRT), Some("tur")).unwrap();
    assert!(document.text().contains("İki satır,"));
    assert!(document.text().contains("Üç."));
}

#[test]
fn bom_and_gzip() {
    let raw = gzip(&[b"\xef\xbb\xbf".as_slice(), SRT.as_bytes()].concat());
    assert_eq!(parse(&raw, None).unwrap().cues.len(), 3);
}

#[test]
fn crlf() {
    assert_eq!(
        parse_text(&SRT.replace('\n', "\r\n")).unwrap().cues.len(),
        3
    );
}

// -------------------------------------------------------------- Malformed

#[test]
fn not_a_subtitle() {
    for text in [
        "",
        "hello world",
        "<html><body>404</body></html>",
        "{1}{50}MicroDVD line",
    ] {
        assert!(parse_text(text).is_err(), "{text}");
    }
}

#[test]
fn times_that_run_backwards_are_skipped() {
    let document = parse_text(
        "1\n00:00:05,000 --> 00:00:04,000\nbad\n\n2\n00:00:06,000 --> 00:00:07,000\ngood\n",
    )
    .unwrap();
    assert_eq!(document.cues.len(), 1);
}

#[test]
fn an_ass_file_without_events() {
    assert!(parse_text("[Script Info]\nScriptType: v4.00+\n").is_err());
}

#[test]
fn a_broken_gzip() {
    assert!(parse(b"\x1f\x8b\x08\x00garbage", None).is_err());
}

// ---------------------------------------------------------------- Writing

#[test]
fn srt_times_move_and_text_stays() {
    let document = parse_text(SRT)
        .unwrap()
        .remap(|s, e| Some((s * 1.5 + 2.0, e * 1.5 + 2.0)))
        .unwrap();
    assert_eq!(times(&document), [(3.5, 7.25), (9.875, 12.5), (92.0, 95.0)]);
    let text = document.text();
    assert!(text.contains("00:00:03,500 --> 00:00:07,250"));
    assert!(text.contains("<i>İki satır,</i>\nikinci satır."));
}

#[test]
fn vtt_settings_survive() {
    let text = parse_text(VTT)
        .unwrap()
        .remap(|s, e| Some((s + 1.0, e + 1.0)))
        .unwrap()
        .text();
    assert!(text.contains("00:00:02.000 --> 00:00:04.500 align:start position:10%"));
    assert!(text.starts_with("WEBVTT"));
}

#[test]
fn ass_styles_and_tags_survive() {
    let document = parse_text(ASS)
        .unwrap()
        .remap(|s, e| Some((s + 10.0, e + 10.0)))
        .unwrap();
    let text = document.text();
    assert!(text.contains("Style: Default,Arial,48,&H00FFFFFF"));
    assert!(text.contains(
        "Dialogue: 0,0:00:11.00,0:00:13.50,Default,,0,0,0,,{\\pos(960,1000)}Merhaba, dünya"
    ));
    assert!(text.contains("Comment: 0,0:00:02.00,0:00:04.00"));
    assert_eq!(parse_text(&text).unwrap().cues[1].start, 15.25);
}

#[test]
fn dropped_lines_leave_no_orphans() {
    let document = parse_text(SRT)
        .unwrap()
        .remap(|s, e| if s == 5.25 { None } else { Some((s, e)) })
        .unwrap();
    assert_eq!(document.cues.len(), 2);
    assert!(!document.text().contains("ikinci satır"));
    assert!(!document.text().contains("\n2\n"));
    let ass = parse_text(ASS)
        .unwrap()
        .remap(|s, e| if s == 1.0 { None } else { Some((s, e)) })
        .unwrap();
    assert!(!ass.text().contains("Merhaba"));
    assert!(ass.text().contains("İkinci"));
}

#[test]
fn the_original_is_not_touched() {
    let original = parse_text(SRT).unwrap();
    let before = original.text();
    let _ = original.remap(|s, e| Some((s + 5.0, e + 5.0))).unwrap();
    assert_eq!(original.text(), before);
}
