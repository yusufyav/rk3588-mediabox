//! Policy: what plays, what converts, what is refused, and why
//! (`media/tests/test_policy.py`, test for test).

use crate::common::*;
use mediabox_media_worker::inspector::HdrFormat;
use mediabox_media_worker::policy::reasons as r;
use mediabox_media_worker::policy::{
    AudioAction, CapabilityProfile, PlaybackMode, PreviewMode, VideoVerdict, ac3_target, decide,
    decide_preview, decide_track, decide_video, for_a_player_that_does_its_own_audio, get_profile,
    select_audio,
};

fn profile() -> CapabilityProfile {
    get_profile(None).unwrap()
}

/// A profile whose sink does not take E-AC-3, to exercise the AC-3 path.
fn without_eac3_passthrough() -> CapabilityProfile {
    let mut profile = profile();
    profile.audio.passthrough_codecs = ["ac3".to_string()].into();
    profile
}

// ------------------------------------------------------------------- video

#[test]
fn test_h264_sdr_is_direct() {
    let info = sdr_h264_aac();
    let decision = decide_video(info.primary_video(), &profile(), &[]);
    assert_eq!(decision.verdict, VideoVerdict::Direct);
    assert_eq!(decision.hdr, HdrFormat::Sdr);
}

#[test]
fn test_hevc_main10_hdr10_is_direct() {
    let info = hdr10_hevc_eac3();
    let decision = decide_video(info.primary_video(), &profile(), &[]);
    assert_eq!(decision.verdict, VideoVerdict::Direct);
    assert_eq!(decision.hdr, HdrFormat::Hdr10);
    assert!(codes(&[&decision.reasons]).contains(r::HDR_FORMAT_SUPPORTED));
}

#[test]
fn test_hdr10_plus_plays_as_its_base_layer_and_says_so() {
    let info = hdr10_plus_hevc_ac3();
    let decision = decide_video(info.primary_video(), &profile(), &[]);
    assert_eq!(decision.verdict, VideoVerdict::Direct);
    assert!(codes(&[&decision.reasons]).contains(r::HDR10_PLUS_BASE_LAYER_ONLY));
}

#[test]
fn test_hlg_is_direct() {
    let info = hlg_hevc_aac();
    let decision = decide_video(info.primary_video(), &profile(), &[]);
    assert_eq!(decision.verdict, VideoVerdict::Direct);
    assert_eq!(decision.hdr, HdrFormat::Hlg);
}

#[test]
fn test_twelve_bit_video_is_unsupported() {
    let info = media(vec![
        VideoStream {
            pix_fmt: "yuv420p12le",
            ..Default::default()
        }
        .build(),
        audio_stream(),
    ]);
    let decision = decide_video(info.primary_video(), &profile(), &[]);
    assert_eq!(decision.verdict, VideoVerdict::Unsupported);
    assert!(codes(&[&decision.reasons]).contains(r::VIDEO_BIT_DEPTH_UNSUPPORTED));
}

#[test]
fn test_422_and_444_chroma_are_unsupported() {
    for pix_fmt in ["yuv422p10le", "yuv444p10le"] {
        let info = media(vec![
            VideoStream {
                pix_fmt,
                ..Default::default()
            }
            .build(),
            audio_stream(),
        ]);
        let decision = decide_video(info.primary_video(), &profile(), &[]);
        assert_eq!(decision.verdict, VideoVerdict::Unsupported, "{pix_fmt}");
        assert!(
            codes(&[&decision.reasons]).contains(r::VIDEO_CHROMA_UNSUPPORTED),
            "{pix_fmt}"
        );
    }
}

#[test]
fn test_hevc_range_extension_profile_is_unsupported() {
    let info = media(vec![
        VideoStream {
            profile: Some("Rext"),
            pix_fmt: "yuv422p10le",
            ..Default::default()
        }
        .build(),
        audio_stream(),
    ]);
    assert_eq!(
        decide_video(info.primary_video(), &profile(), &[]).verdict,
        VideoVerdict::Unsupported
    );
}

#[test]
fn test_h264_high10_is_outside_the_hardware_decoder() {
    let info = media(vec![
        VideoStream {
            codec_name: "h264",
            profile: Some("High 10"),
            pix_fmt: "yuv420p10le",
            ..Default::default()
        }
        .build(),
        audio_stream(),
    ]);
    let decision = decide_video(info.primary_video(), &profile(), &[]);
    assert_eq!(decision.verdict, VideoVerdict::Unsupported);
    assert!(codes(&[&decision.reasons]).contains(r::VIDEO_PROFILE_UNSUPPORTED));
}

#[test]
fn test_beyond_4k_is_unsupported() {
    let info = media(vec![
        VideoStream {
            width: 7680,
            height: 4320,
            ..Default::default()
        }
        .build(),
        audio_stream(),
    ]);
    assert_eq!(
        decide_video(info.primary_video(), &profile(), &[]).verdict,
        VideoVerdict::Unsupported
    );
}

#[test]
fn test_full_range_is_a_warning_not_a_refusal() {
    let info = media(vec![
        VideoStream {
            color_range: Some("pc"),
            ..Default::default()
        }
        .build(),
        audio_stream(),
    ]);
    let decision = decide_video(info.primary_video(), &profile(), &[]);
    assert_eq!(decision.verdict, VideoVerdict::Direct);
    assert!(codes(&[&decision.reasons]).contains(r::VIDEO_COLOR_RANGE_FULL));
}

#[test]
fn test_unknown_colour_metadata_plays_but_is_flagged() {
    let info = unknown_color_metadata();
    let decision = decide_video(info.primary_video(), &profile(), &[]);
    assert_eq!(decision.verdict, VideoVerdict::Direct);
    assert!(codes(&[&decision.reasons]).contains(r::COLOR_METADATA_INCOMPLETE));
}

#[test]
fn test_contradictory_colour_metadata_is_reported_as_a_conflict() {
    let info = conflicting_color_metadata();
    let decision = decide_video(info.primary_video(), &profile(), &info.warnings);
    assert!(codes(&[&decision.reasons]).contains(r::COLOR_METADATA_CONFLICT));
}

#[test]
fn test_a_source_with_no_video_track_is_unsupported() {
    assert_eq!(
        decide_video(None, &profile(), &[]).verdict,
        VideoVerdict::Unsupported
    );
}

// ------------------------------------------------------------ dolby vision

#[test]
fn test_profile5_is_never_direct_on_a_device_without_a_dv_pipeline() {
    let info = dolby_vision_profile5();
    let decision = decide_video(info.primary_video(), &profile(), &[]);
    assert_ne!(decision.verdict, VideoVerdict::Direct);
    assert!(decision.prefer_alternative);
    assert!(codes(&[&decision.reasons]).contains(r::DV_PROFILE5_NO_BASE_LAYER));
}

#[test]
fn test_profile5_never_becomes_a_playable_session() {
    let decision = decide(&dolby_vision_profile5(), &profile(), None);
    assert_eq!(decision.mode, PlaybackMode::FallbackSourcePreferred);
    assert!(codes(&[&decision.reasons]).contains(r::SAFER_ALTERNATIVE_EXPECTED));
}

#[test]
fn test_profile7_plays_as_hdr10_from_its_base_layer() {
    let info = dolby_vision_profile7();
    let decision = decide_video(info.primary_video(), &profile(), &[]);
    assert_eq!(decision.verdict, VideoVerdict::Direct);
    assert_eq!(decision.hdr, HdrFormat::Hdr10);
    let found = codes(&[&decision.reasons]);
    assert!(found.contains(r::DV_PROFILE7_BASE_LAYER_HDR10));
    assert!(found.contains(r::DV_DYNAMIC_METADATA_LOST));
}

#[test]
fn test_profile8_hdr10_compatible_plays_as_hdr10() {
    let info = dolby_vision_profile8(1);
    let decision = decide_video(info.primary_video(), &profile(), &[]);
    assert_eq!(decision.verdict, VideoVerdict::Direct);
    assert_eq!(decision.hdr, HdrFormat::Hdr10);
    assert!(codes(&[&decision.reasons]).contains(r::DV_BASE_LAYER_COMPATIBLE));
}

#[test]
fn test_profile8_whose_base_layer_is_tagged_sdr_plays_as_sdr() {
    let info = dolby_vision_profile8_tagged_sdr();
    let decision = decide_video(info.primary_video(), &profile(), &[]);
    assert_eq!(decision.verdict, VideoVerdict::Direct);
    assert_eq!(decision.hdr, HdrFormat::Sdr);
    let found = codes(&[&decision.reasons]);
    assert!(found.contains(r::DV_BASE_LAYER_SIGNALLED_SDR));
    assert!(!found.contains(r::DV_BASE_LAYER_COMPATIBLE));
}

#[test]
fn test_profile8_sdr_compatible_plays_as_sdr() {
    let info = dolby_vision_profile8(2);
    let decision = decide_video(info.primary_video(), &profile(), &[]);
    assert_eq!(decision.verdict, VideoVerdict::Direct);
    assert_eq!(decision.hdr, HdrFormat::Sdr);
}

#[test]
fn test_profile8_hlg_compatible_plays_as_hlg() {
    let info = dolby_vision_profile8(4);
    assert_eq!(
        decide_video(info.primary_video(), &profile(), &[]).hdr,
        HdrFormat::Hlg
    );
}

#[test]
fn test_profile8_with_no_compatible_base_layer_is_risky() {
    let info = dolby_vision_profile8(0);
    let decision = decide_video(info.primary_video(), &profile(), &[]);
    assert_eq!(decision.verdict, VideoVerdict::Risky);
    assert!(decision.prefer_alternative);
}

#[test]
fn test_an_unrecognised_compatibility_id_is_not_invented_into_support() {
    let info = dolby_vision_profile8(99);
    let decision = decide_video(info.primary_video(), &profile(), &[]);
    assert_eq!(decision.verdict, VideoVerdict::Risky);
    assert!(codes(&[&decision.reasons]).contains(r::DV_PROFILE_UNKNOWN));
}

#[test]
fn test_dolby_vision_without_a_profile_is_risky() {
    let info = media(vec![
        VideoStream {
            codec_tag_string: "dvhe",
            ..Default::default()
        }
        .build(),
        audio_stream(),
    ]);
    let decision = decide_video(info.primary_video(), &profile(), &[]);
    assert_eq!(decision.verdict, VideoVerdict::Risky);
    assert!(codes(&[&decision.reasons]).contains(r::DV_PROFILE_UNKNOWN));
}

#[test]
fn test_a_device_with_a_dv_pipeline_would_play_profile5_directly() {
    let mut capable = profile();
    capable.name = "hypothetical_dv".into();
    capable.video.dolby_vision_pipeline = true;
    let info = dolby_vision_profile5();
    assert_eq!(
        decide_video(info.primary_video(), &capable, &[]).verdict,
        VideoVerdict::Direct
    );
}

// ------------------------------------------------------------------- audio

#[test]
fn test_ac3_is_passed_through() {
    let decision = decide_track(&hdr10_plus_hevc_ac3().audio[0], &profile());
    assert_eq!(decision.action, AudioAction::Passthrough);
    assert!(codes(&[&decision.reasons]).contains(r::AUDIO_PASSTHROUGH));
}

#[test]
fn test_stereo_aac_is_decoded_by_the_player() {
    assert_eq!(
        decide_track(&sdr_h264_aac().audio[0], &profile()).action,
        AudioAction::DecodeToPcm
    );
}

#[test]
fn test_multichannel_aac_becomes_ac3_because_the_sink_is_silent_on_6ch_pcm() {
    let info = media(vec![
        video_stream(),
        AudioStream {
            codec_name: "aac",
            profile: Some("LC"),
            channels: 6,
            ..Default::default()
        }
        .build(),
    ]);
    let decision = decide_track(&info.audio[0], &profile());
    assert_eq!(decision.action, AudioAction::TranscodeToAc3);
    assert!(codes(&[&decision.reasons]).contains(r::AUDIO_CHANNELS_REDUCED));
}

#[test]
fn test_eac3_is_passed_through_on_this_sink() {
    assert_eq!(
        decide_track(&hdr10_hevc_eac3().audio[0], &profile()).action,
        AudioAction::Passthrough
    );
}

#[test]
fn test_eac3_becomes_ac3_when_the_sink_cannot_take_it() {
    let decision = decide_track(&hdr10_hevc_eac3().audio[0], &without_eac3_passthrough());
    assert_eq!(decision.action, AudioAction::TranscodeToAc3);
    assert_eq!(decision.target_codec.as_deref(), Some("ac3"));
    assert_eq!(decision.target_channels, Some(6));
}

#[test]
fn test_dts_becomes_ac3() {
    let info = media(vec![
        video_stream(),
        AudioStream {
            codec_name: "dts",
            profile: Some("DTS"),
            ..Default::default()
        }
        .build(),
    ]);
    let decision = decide_track(&info.audio[0], &profile());
    assert_eq!(decision.action, AudioAction::TranscodeToAc3);
    assert_eq!(decision.target_bitrate, Some(640_000));
}

#[test]
fn test_dts_hd_ma_becomes_ac3_and_the_loss_is_stated() {
    let info = media(vec![
        video_stream(),
        AudioStream {
            codec_name: "dts",
            profile: Some("DTS-HD MA"),
            channels: 8,
            ..Default::default()
        }
        .build(),
    ]);
    let decision = decide_track(&info.audio[0], &profile());
    assert_eq!(decision.action, AudioAction::TranscodeToAc3);
    let found = codes(&[&decision.reasons]);
    assert!(found.contains(r::AUDIO_LOSSLESS_TO_LOSSY));
    assert!(found.contains(r::AUDIO_CHANNELS_REDUCED));
}

#[test]
fn test_truehd_becomes_ac3() {
    let info = media(vec![
        video_stream(),
        AudioStream {
            codec_name: "truehd",
            channels: 6,
            ..Default::default()
        }
        .build(),
    ]);
    assert_eq!(
        decide_track(&info.audio[0], &profile()).action,
        AudioAction::TranscodeToAc3
    );
}

#[test]
fn test_truehd_atmos_loses_its_objects_and_the_decision_says_so() {
    let decision = decide_track(&hdr10_hevc_truehd_atmos().audio[0], &profile());
    assert_eq!(decision.action, AudioAction::TranscodeToAc3);
    let found = codes(&[&decision.reasons]);
    assert!(found.contains(r::AUDIO_OBJECT_METADATA_LOST));
    assert!(found.contains(r::AUDIO_LOSSLESS_TO_LOSSY));
    assert_eq!(decision.target_channels, Some(6));
}

#[test]
fn test_multichannel_flac_becomes_ac3() {
    let info = media(vec![
        video_stream(),
        AudioStream {
            codec_name: "flac",
            channels: 6,
            bit_rate: None,
            ..Default::default()
        }
        .build(),
    ]);
    assert_eq!(
        decide_track(&info.audio[0], &profile()).action,
        AudioAction::TranscodeToAc3
    );
}

#[test]
fn test_multichannel_pcm_becomes_ac3() {
    let info = media(vec![
        video_stream(),
        AudioStream {
            codec_name: "pcm_s24le",
            channels: 6,
            ..Default::default()
        }
        .build(),
    ]);
    assert_eq!(
        decide_track(&info.audio[0], &profile()).action,
        AudioAction::TranscodeToAc3
    );
}

#[test]
fn test_an_unknown_codec_gets_an_explicit_decision() {
    let info = media(vec![
        video_stream(),
        AudioStream {
            codec_name: "some_new_codec",
            channels: 6,
            ..Default::default()
        }
        .build(),
    ]);
    let decision = decide_track(&info.audio[0], &profile());
    assert_eq!(decision.action, AudioAction::TranscodeToAc3);
    assert!(codes(&[&decision.reasons]).contains(r::AUDIO_CODEC_UNKNOWN));
}

#[test]
fn test_a_track_with_no_codec_is_unsupported() {
    let info = media(vec![
        video_stream(),
        AudioStream {
            codec_name: "",
            ..Default::default()
        }
        .build(),
    ]);
    assert_eq!(
        decide_track(&info.audio[0], &profile()).action,
        AudioAction::Unsupported
    );
}

#[test]
fn test_ac3_bitrate_follows_the_channel_count() {
    for (channels, expected) in [(2, 256_000), (6, 640_000), (8, 640_000)] {
        let info = media(vec![
            video_stream(),
            AudioStream {
                codec_name: "dts",
                channels,
                ..Default::default()
            }
            .build(),
        ]);
        let (_, bitrate, _) = ac3_target(&info.audio[0], &profile());
        assert_eq!(bitrate, expected, "{channels} channels");
    }
}

#[test]
fn test_an_odd_sample_rate_is_resampled_to_48k() {
    let info = media(vec![
        video_stream(),
        AudioStream {
            codec_name: "dts",
            sample_rate: 96000,
            ..Default::default()
        }
        .build(),
    ]);
    let (_, _, rate) = ac3_target(&info.audio[0], &profile());
    assert_eq!(rate, 48000);
}

// --------------------------------------------------------- audio selection

#[test]
fn test_a_native_ac3_track_is_used_instead_of_transcoding_truehd() {
    let info = hdr10_hevc_truehd_and_ac3();
    let decision = select_audio(&info.audio, &profile(), None);
    assert_eq!(decision.action, AudioAction::Passthrough);
    assert_eq!(
        decision.track.as_ref().unwrap().codec.as_deref(),
        Some("ac3")
    );
    assert!(codes(&[&decision.reasons]).contains(r::AUDIO_NATIVE_TRACK_PREFERRED));
}

#[test]
fn test_the_remuxs_own_ac3_mix_is_chosen_over_converting_its_truehd() {
    let decision = select_audio(
        &remux_truehd_atmos_with_native_tracks().audio,
        &profile(),
        None,
    );
    assert_eq!(decision.action, AudioAction::Passthrough);
    assert_eq!(decision.track.as_ref().unwrap().stream_index, 2);
    assert!(codes(&[&decision.reasons]).contains(r::AUDIO_NATIVE_TRACK_PREFERRED));
}

#[test]
fn test_a_stereo_commentary_is_not_chosen_over_the_films_mix() {
    let decision = select_audio(
        &truehd_with_only_a_stereo_commentary_in_ac3().audio,
        &profile(),
        None,
    );
    assert_eq!(decision.action, AudioAction::TranscodeToAc3);
    assert_eq!(
        decision.track.as_ref().unwrap().codec.as_deref(),
        Some("truehd")
    );
    assert!(!codes(&[&decision.reasons]).contains(r::AUDIO_NATIVE_TRACK_PREFERRED));
}

#[test]
fn test_with_no_language_asked_for_the_film_stays_in_its_default_tracks_language() {
    let info = media(vec![
        video_stream(),
        AudioStream {
            index: 1,
            codec_name: "truehd",
            channels: 8,
            channel_layout: "7.1",
            bit_rate: None,
            language: Some("eng"),
            default: 1,
            ..Default::default()
        }
        .build(),
        AudioStream {
            index: 2,
            codec_name: "ac3",
            language: Some("tur"),
            default: 0,
            ..Default::default()
        }
        .build(),
    ]);
    let decision = select_audio(&info.audio, &profile(), None);
    assert_eq!(
        decision.track.as_ref().unwrap().language.as_deref(),
        Some("eng")
    );
    assert_eq!(decision.action, AudioAction::TranscodeToAc3);
    // Asked for, the dub is chosen, whichever way the code is written.
    for asked in ["tur", "tr", "TUR"] {
        let chosen = select_audio(&info.audio, &profile(), Some(asked));
        assert_eq!(
            chosen.track.unwrap().language.as_deref(),
            Some("tur"),
            "{asked}"
        );
    }
    // Asked for a language the file does not have: the default's language.
    let chosen = select_audio(&info.audio, &profile(), Some("de"));
    assert_eq!(chosen.track.unwrap().language.as_deref(), Some("eng"));
}

#[test]
fn test_a_commentary_is_never_chosen_over_the_films_own_sound() {
    let info = remux_with_a_flagged_commentary();
    assert!(info.audio[1].is_commentary);
    let decision = select_audio(&info.audio, &profile(), Some("en"));
    let track = decision.track.unwrap();
    assert_eq!(
        (track.stream_index, track.codec.as_deref()),
        (1, Some("dts"))
    );
    // Unflagged, its title says it ("Commentary by ..."), and that is enough.
    let unflagged = media(vec![
        video_stream(),
        AudioStream {
            index: 1,
            codec_name: "dts",
            channels: 2,
            channel_layout: "stereo",
            ..Default::default()
        }
        .build(),
        AudioStream {
            index: 2,
            codec_name: "ac3",
            channels: 2,
            channel_layout: "stereo",
            default: 0,
            title: Some("Commentary by Director Nicolas Winding Refn"),
            ..Default::default()
        }
        .build(),
    ]);
    assert_eq!(
        select_audio(&unflagged.audio, &profile(), None)
            .track
            .unwrap()
            .stream_index,
        1
    );
    // A language whose only track is a commentary still plays it.
    let only = media(vec![
        video_stream(),
        AudioStream {
            index: 1,
            codec_name: "ac3",
            title: Some("Commentary"),
            ..Default::default()
        }
        .build(),
    ]);
    assert_eq!(
        select_audio(&only.audio, &profile(), None)
            .track
            .unwrap()
            .stream_index,
        1
    );
}

#[test]
fn test_selection_is_deterministic_across_track_order() {
    let info = hdr10_hevc_truehd_and_ac3();
    let forward = select_audio(&info.audio, &profile(), None);
    let reversed: Vec<_> = info.audio.iter().rev().cloned().collect();
    let backward = select_audio(&reversed, &profile(), None);
    assert_eq!(
        forward.track.unwrap().stream_index,
        backward.track.unwrap().stream_index
    );
}

#[test]
fn test_a_requested_language_wins_over_a_cheaper_track() {
    let info = media(vec![
        video_stream(),
        AudioStream {
            index: 1,
            codec_name: "ac3",
            language: Some("eng"),
            default: 1,
            ..Default::default()
        }
        .build(),
        AudioStream {
            index: 2,
            codec_name: "dts",
            language: Some("tur"),
            default: 0,
            ..Default::default()
        }
        .build(),
    ]);
    let decision = select_audio(&info.audio, &profile(), Some("tur"));
    assert_eq!(
        decision.track.as_ref().unwrap().language.as_deref(),
        Some("tur")
    );
    assert_eq!(decision.action, AudioAction::TranscodeToAc3);
}

#[test]
fn test_an_absent_language_falls_back_to_every_track() {
    let info = hdr10_hevc_truehd_and_ac3();
    assert!(
        select_audio(&info.audio, &profile(), Some("jpn"))
            .track
            .is_some()
    );
}

#[test]
fn test_no_audio_is_an_answer_not_a_crash() {
    let decision = select_audio(&[], &profile(), None);
    assert_eq!(decision.action, AudioAction::None);
    assert!(codes(&[&decision.reasons]).contains(r::AUDIO_TRACK_MISSING));
}

// ---------------------------------------------------------------- decision

#[test]
fn test_hdr10_with_passthrough_audio_is_direct_and_needs_no_session() {
    let decision = decide(&hdr10_hevc_eac3(), &profile(), None);
    assert_eq!(decision.mode, PlaybackMode::Direct);
    assert!(!decision.needs_session);
    assert!(decision.video_is_copied());
}

#[test]
fn test_hdr10_with_truehd_is_direct_video_plus_audio_transcode() {
    let decision = decide(&hdr10_hevc_truehd_atmos(), &profile(), None);
    assert_eq!(decision.mode, PlaybackMode::DirectWithAudioTranscode);
    assert!(decision.needs_session);
    assert!(decision.video_is_copied());
    assert_eq!(decision.video.verdict, VideoVerdict::Direct);
}

#[test]
fn test_the_appliance_s_own_player_is_given_the_sound_as_it_is() {
    // The player encodes to Dolby Digital itself when the viewer asks, and
    // passes through what the receiver declares; the core does neither.
    let decision =
        for_a_player_that_does_its_own_audio(decide(&hdr10_hevc_truehd_atmos(), &profile(), None));
    assert_eq!(decision.mode, PlaybackMode::Direct);
    assert!(!decision.needs_session);
    assert!(codes(&[&decision.reasons]).contains(r::AUDIO_HANDLED_BY_PLAYER));
    // A container that still needs remuxing is remuxed, sound copied.
    let info = media_with(
        vec![
            video_stream(),
            AudioStream {
                codec_name: "dts",
                channels: 6,
                channel_layout: "5.1",
                ..Default::default()
            }
            .build(),
        ],
        Probe {
            format_name: "rawvideo",
            ..Default::default()
        },
    );
    let decision = for_a_player_that_does_its_own_audio(decide(&info, &profile(), None));
    assert_eq!(decision.mode, PlaybackMode::Remux);
    assert!(decision.needs_session);
    // Nothing to change for a source that needed no encoder (the reference
    // returns the very same object).
    let plain = decide(&hdr10_hevc_eac3(), &profile(), None);
    assert_eq!(for_a_player_that_does_its_own_audio(plain.clone()), plain);
}

#[test]
fn test_an_unopenable_container_is_remuxed_not_re_encoded() {
    let info = media_with(
        vec![
            video_stream(),
            AudioStream {
                codec_name: "ac3",
                ..Default::default()
            }
            .build(),
        ],
        Probe {
            format_name: "rawvideo",
            ..Default::default()
        },
    );
    let decision = decide(&info, &profile(), None);
    assert_eq!(decision.mode, PlaybackMode::Remux);
    assert!(decision.video_is_copied());
    assert!(codes(&[&decision.reasons]).contains(r::CONTAINER_REMUX_REQUIRED));
}

#[test]
fn test_unsupported_video_makes_the_whole_decision_unsupported() {
    let info = media(vec![
        VideoStream {
            pix_fmt: "yuv444p12le",
            ..Default::default()
        }
        .build(),
        audio_stream(),
    ]);
    let decision = decide(&info, &profile(), None);
    assert_eq!(decision.mode, PlaybackMode::Unsupported);
    assert!(!decision.video_is_copied());
}

#[test]
fn test_every_playable_mode_copies_video() {
    for info in [
        hdr10_hevc_eac3(),
        hdr10_hevc_truehd_atmos(),
        sdr_h264_aac(),
        hdr10_plus_hevc_ac3(),
        hlg_hevc_aac(),
        dolby_vision_profile7(),
    ] {
        let decision = decide(&info, &profile(), None);
        assert_ne!(
            decision.mode,
            PlaybackMode::Unsupported,
            "{:?}",
            info.primary_video().unwrap().codec
        );
        assert!(decision.video_is_copied());
    }
}

// ----------------------------------------------------------------- preview

#[test]
fn test_h264_sdr_mp4_previews_directly_in_a_browser() {
    assert_eq!(
        decide_preview(&sdr_h264_aac(), &profile()).mode,
        PreviewMode::BrowserDirect
    );
}

#[test]
fn test_4k_hevc_hdr10_is_not_previewed_rather_than_software_encoded() {
    let preview = decide_preview(&hdr10_hevc_eac3(), &profile());
    assert_eq!(preview.mode, PreviewMode::Unsupported);
    let found = codes(&[&preview.reasons]);
    assert!(found.contains(r::PREVIEW_SOFTWARE_TRANSCODE_REFUSED));
    assert!(found.contains(r::PREVIEW_UNSUPPORTED));
}

#[test]
fn test_preview_and_kodi_are_decided_independently() {
    let info = hdr10_hevc_eac3();
    assert_eq!(decide(&info, &profile(), None).mode, PlaybackMode::Direct);
    assert_eq!(
        decide_preview(&info, &profile()).mode,
        PreviewMode::Unsupported
    );
}

#[test]
fn test_a_browser_codec_in_an_unopenable_container_is_remuxed_not_encoded() {
    let info = media_with(
        vec![
            VideoStream {
                codec_name: "h264",
                profile: Some("High"),
                pix_fmt: "yuv420p",
                color_primaries: Some("bt709"),
                color_transfer: Some("bt709"),
                color_space: Some("bt709"),
                ..Default::default()
            }
            .build(),
            AudioStream {
                codec_name: "aac",
                profile: Some("LC"),
                channels: 2,
                ..Default::default()
            }
            .build(),
        ],
        Probe {
            format_name: "mpegts",
            ..Default::default()
        },
    );
    assert_eq!(
        decide_preview(&info, &profile()).mode,
        PreviewMode::BrowserRemux
    );
}

#[test]
fn test_the_profile_never_permits_a_software_video_transcode_for_preview() {
    assert!(!profile().browser.allow_software_video_transcode);
}
