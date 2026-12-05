//! Ranking: which rendition of one title the appliance should actually play
//! (`media/tests/test_ranking.py`, test for test).

use crate::common::*;
use mediabox_media_worker::inspector::MediaInfo;
use mediabox_media_worker::policy::{
    PlaybackMode, RankTier, RankedSource, get_profile, rank_sources,
};

fn hdr10_4k_ac3() -> MediaInfo {
    media_with(
        vec![
            video_stream(),
            AudioStream {
                codec_name: "ac3",
                ..Default::default()
            }
            .build(),
        ],
        Probe {
            source: "https://example.invalid/hdr10-4k.mkv",
            frames: hdr_frames(),
            ..Default::default()
        },
    )
}

fn dv_p5_4k() -> MediaInfo {
    media_with(
        vec![
            VideoStream {
                side_data_list: vec![dovi(5, 0, 0, 1)],
                ..Default::default()
            }
            .build(),
            AudioStream {
                codec_name: "eac3",
                ..Default::default()
            }
            .build(),
        ],
        Probe {
            source: "https://example.invalid/dv-p5-4k.mkv",
            ..Default::default()
        },
    )
}

fn hdr10_4k_truehd() -> MediaInfo {
    media_with(
        vec![
            video_stream(),
            AudioStream {
                codec_name: "truehd",
                profile: Some("Dolby TrueHD + Dolby Atmos"),
                channels: 8,
                ..Default::default()
            }
            .build(),
        ],
        Probe {
            source: "https://example.invalid/hdr10-4k-truehd.mkv",
            frames: hdr_frames(),
            ..Default::default()
        },
    )
}

fn sdr_1080_ac3() -> MediaInfo {
    media_with(
        vec![
            VideoStream {
                width: 1920,
                height: 1080,
                pix_fmt: "yuv420p",
                profile: Some("Main"),
                color_primaries: Some("bt709"),
                color_transfer: Some("bt709"),
                color_space: Some("bt709"),
                ..Default::default()
            }
            .build(),
            AudioStream {
                codec_name: "ac3",
                ..Default::default()
            }
            .build(),
        ],
        Probe {
            source: "https://example.invalid/sdr-1080.mkv",
            bit_rate: "8000000",
            ..Default::default()
        },
    )
}

fn unsupported_444() -> MediaInfo {
    media_with(
        vec![
            VideoStream {
                pix_fmt: "yuv444p12le",
                ..Default::default()
            }
            .build(),
            AudioStream {
                codec_name: "ac3",
                ..Default::default()
            }
            .build(),
        ],
        Probe {
            source: "https://example.invalid/broken.mkv",
            ..Default::default()
        },
    )
}

fn remux_needed() -> MediaInfo {
    media_with(
        vec![
            video_stream(),
            AudioStream {
                codec_name: "ac3",
                ..Default::default()
            }
            .build(),
        ],
        Probe {
            source: "https://example.invalid/raw.bin",
            format_name: "rawvideo",
            frames: hdr_frames(),
            ..Default::default()
        },
    )
}

fn rank(sources: Vec<MediaInfo>) -> Vec<RankedSource> {
    rank_sources(
        sources
            .into_iter()
            .map(|info| (info.source_url.clone(), info))
            .collect(),
        &get_profile(None).unwrap(),
        None,
    )
}

#[test]
fn test_a_safe_4k_hdr10_source_beats_a_risky_4k_dolby_vision_one() {
    let ranked = rank(vec![dv_p5_4k(), hdr10_4k_ac3()]);
    assert_eq!(
        ranked[0].info.source_url,
        "https://example.invalid/hdr10-4k.mkv"
    );
    assert_eq!(ranked[0].tier, RankTier::SafeDirect);
    assert_eq!(ranked.last().unwrap().tier, RankTier::Risky);
}

/// The DV source is 4K and the safe one is 1080p; safety still wins.
#[test]
fn test_resolution_alone_does_not_win() {
    let ranked = rank(vec![dv_p5_4k(), sdr_1080_ac3()]);
    assert_eq!(
        ranked[0].info.source_url,
        "https://example.invalid/sdr-1080.mkv"
    );
}

#[test]
fn test_audio_that_needs_no_encoder_beats_audio_that_does() {
    let ranked = rank(vec![hdr10_4k_truehd(), hdr10_4k_ac3()]);
    assert_eq!(
        ranked[0].info.source_url,
        "https://example.invalid/hdr10-4k.mkv"
    );
    assert_eq!(ranked[0].tier, RankTier::SafeDirect);
    assert_eq!(ranked[1].tier, RankTier::SafeAudioTranscode);
}

#[test]
fn test_an_sdr_rendition_loses_to_an_hdr_one_of_the_same_title() {
    let ranked = rank(vec![sdr_1080_ac3(), hdr10_4k_ac3()]);
    assert_eq!(ranked[0].tier, RankTier::SafeDirect);
    assert_eq!(ranked[1].tier, RankTier::SafeSdrAlternative);
}

#[test]
fn test_an_sdr_rendition_is_a_first_class_choice_when_it_is_the_only_one() {
    assert_eq!(rank(vec![sdr_1080_ac3()])[0].tier, RankTier::SafeDirect);
}

#[test]
fn test_the_full_tier_order_is_the_documented_one() {
    let ranked = rank(vec![
        unsupported_444(),
        dv_p5_4k(),
        remux_needed(),
        sdr_1080_ac3(),
        hdr10_4k_truehd(),
        hdr10_4k_ac3(),
    ]);
    let tiers: Vec<RankTier> = ranked.iter().map(|item| item.tier).collect();
    assert_eq!(
        tiers,
        vec![
            RankTier::SafeDirect,
            RankTier::SafeAudioTranscode,
            RankTier::SafeSdrAlternative,
            RankTier::SafeRemux,
            RankTier::Risky,
            RankTier::Unsupported,
        ]
    );
}

#[test]
fn test_ranking_is_deterministic_regardless_of_input_order() {
    let sources = || {
        vec![
            unsupported_444(),
            dv_p5_4k(),
            sdr_1080_ac3(),
            hdr10_4k_truehd(),
            hdr10_4k_ac3(),
        ]
    };
    let forward: Vec<String> = rank(sources())
        .into_iter()
        .map(|item| item.identity)
        .collect();
    let backward: Vec<String> = rank(sources().into_iter().rev().collect())
        .into_iter()
        .map(|item| item.identity)
        .collect();
    assert_eq!(forward, backward);
}

#[test]
fn test_identical_renditions_still_order_totally() {
    let a = media_with(
        vec![video_stream(), audio_stream()],
        Probe {
            source: "https://example.invalid/a.mkv",
            ..Default::default()
        },
    );
    let b = media_with(
        vec![video_stream(), audio_stream()],
        Probe {
            source: "https://example.invalid/b.mkv",
            ..Default::default()
        },
    );
    let identities: Vec<String> = rank(vec![b, a])
        .into_iter()
        .map(|item| item.identity)
        .collect();
    assert_eq!(
        identities,
        vec![
            "https://example.invalid/a.mkv",
            "https://example.invalid/b.mkv"
        ]
    );
}

#[test]
fn test_a_risky_source_is_still_offered_when_it_is_all_there_is() {
    let ranked = rank(vec![dv_p5_4k()]);
    assert_eq!(ranked.len(), 1);
    assert_eq!(
        ranked[0].decision.mode,
        PlaybackMode::FallbackSourcePreferred
    );
}

#[test]
fn test_ranking_nothing_is_an_empty_list() {
    assert!(rank(Vec::new()).is_empty());
}
