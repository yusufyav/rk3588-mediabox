//! Audio decision and audio track selection (`media/policy/audio.py`).
//!
//! The reliable downstream target on this appliance is AC-3, measured: the
//! sink plays AC-3 and E-AC-3 bitstreams, is silent on DTS and on six-channel
//! LPCM though its ELD declares both, and silent on Kodi's own AC-3 encoder
//! (gate MA1). So whatever the sink cannot take as a bitstream, and whatever
//! would arrive as multichannel PCM, becomes AC-3 upstream of Kodi.
//!
//! Selection matters as much: a source with TrueHD and AC-3 needs no encoder,
//! and picking its AC-3 track beats transcoding the TrueHD one.

use super::capabilities::{CapabilityProfile, PlayerAudio};
use super::reasons::{self as r, Reason};
use crate::inspector::AudioTrack;
use crate::language::canonical;
use crate::py::show;
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioAction {
    /// Compressed bitstream handed to the sink untouched.
    Passthrough,
    /// Decoded by the player to PCM within the sink's channel limit.
    DecodeToPcm,
    /// Re-encoded to AC-3 by the worker before the player sees it.
    TranscodeToAc3,
    None,
    Unsupported,
}

impl AudioAction {
    pub fn value(self) -> &'static str {
        match self {
            AudioAction::Passthrough => "Passthrough",
            AudioAction::DecodeToPcm => "DecodeToPCM",
            AudioAction::TranscodeToAc3 => "TranscodeToAC3",
            AudioAction::None => "None",
            AudioAction::Unsupported => "Unsupported",
        }
    }

    /// Cheapest first: a source carrying TrueHD and AC-3 should use the AC-3.
    fn cost(self) -> i64 {
        match self {
            AudioAction::Passthrough => 0,
            AudioAction::DecodeToPcm => 1,
            AudioAction::TranscodeToAc3 => 2,
            AudioAction::Unsupported => 3,
            AudioAction::None => 4,
        }
    }
}

/// Lossless codecs; converting one to AC-3 is a real loss and is reported.
/// `dts` only when its profile says DTS-HD MA.
const LOSSLESS_CODECS: [&str; 11] = [
    "truehd",
    "mlp",
    "flac",
    "alac",
    "pcm_s16le",
    "pcm_s24le",
    "pcm_s32le",
    "pcm_f32le",
    "pcm_bluray",
    "pcm_dvd",
    "dts",
];

/// DTS extensions whose core is lossy but whose full stream is not.
const DTS_LOSSLESS_PROFILES: [&str; 3] =
    ["dts-hd ma", "dts-hd ma + dts:x", "dts-hd ma + dts:x imax"];

/// Codecs the worker can reason about at all; anything else gets an explicit
/// decision rather than an optimistic one.
const KNOWN_CODECS: [&str; 18] = [
    "ac3",
    "eac3",
    "dts",
    "truehd",
    "mlp",
    "aac",
    "mp3",
    "mp2",
    "opus",
    "vorbis",
    "flac",
    "alac",
    "pcm_s16le",
    "pcm_s24le",
    "pcm_s32le",
    "pcm_f32le",
    "pcm_bluray",
    "pcm_dvd",
];

/// AC-3 bitrate by channel count; 640 kbit/s is the format's and the ELD's
/// maximum, so 5.1 uses all of it.
fn ac3_bitrate(channels: i64) -> i64 {
    match channels {
        1 => 192_000,
        2 => 256_000,
        3 => 384_000,
        4 | 5 => 448_000,
        6 => 640_000,
        _ => 640_000,
    }
}

/// What mpv's `lavcac3enc` asks for with `bitrate=auto` (mpv 0.41.0,
/// `default_bit_rate`): 448 kbit/s for 5.1, not 640.
fn mpv_auto_bitrate(channels: i64) -> i64 {
    match channels {
        1 => 96_000,
        2 => 192_000,
        3 => 256_000,
        4 => 384_000,
        5 | 6 => 448_000,
        _ => 448_000,
    }
}

const AC3_SAMPLE_RATES: [i64; 3] = [32000, 44100, 48000];

#[derive(Debug, Clone, PartialEq)]
pub struct AudioDecision {
    pub action: AudioAction,
    pub track: Option<AudioTrack>,
    pub reasons: Vec<Reason>,
    /// Set for a transcode: what the encoder is asked to produce.
    pub target_codec: Option<String>,
    pub target_channels: Option<i64>,
    pub target_bitrate: Option<i64>,
    pub target_sample_rate: Option<i64>,
}

impl AudioDecision {
    fn plain(action: AudioAction, track: Option<AudioTrack>, reasons: Vec<Reason>) -> Self {
        Self {
            action,
            track,
            reasons,
            target_codec: None,
            target_channels: None,
            target_bitrate: None,
            target_sample_rate: None,
        }
    }

    fn transcode(track: &AudioTrack, profile: &CapabilityProfile, reasons: Vec<Reason>) -> Self {
        let (channels, bitrate, rate) = ac3_target(track, profile);
        Self {
            action: AudioAction::TranscodeToAc3,
            track: Some(track.clone()),
            reasons,
            target_codec: Some(profile.audio.transcode_target.clone()),
            target_channels: Some(channels),
            target_bitrate: Some(bitrate),
            target_sample_rate: Some(rate),
        }
    }

    pub fn requires_encoder(&self) -> bool {
        self.action == AudioAction::TranscodeToAc3
    }

    pub fn as_json(&self) -> Value {
        json!({
            "action": self.action.value(),
            "track": self.track.as_ref().map(AudioTrack::as_json),
            "target": self.target_codec.as_ref().map(|codec| json!({
                "codec": codec,
                "channels": self.target_channels,
                "bitRate": self.target_bitrate,
                "sampleRate": self.target_sample_rate,
            })),
            "reasons": self.reasons.iter().map(Reason::as_json).collect::<Vec<_>>(),
        })
    }
}

fn lower(value: &Option<String>) -> String {
    value.as_deref().unwrap_or("").to_lowercase()
}

pub fn is_lossless(track: &AudioTrack) -> bool {
    let codec = lower(&track.codec);
    if codec == "dts" {
        return DTS_LOSSLESS_PROFILES.contains(&lower(&track.profile).as_str());
    }
    LOSSLESS_CODECS.contains(&codec.as_str())
}

/// Channels, bitrate and sample rate of the AC-3 the encoder must produce.
pub fn ac3_target(track: &AudioTrack, profile: &CapabilityProfile) -> (i64, i64, i64) {
    let source_channels = track.channels.filter(|c| *c != 0).unwrap_or(2);
    let channels = source_channels
        .min(profile.audio.transcode_max_channels)
        .max(1);
    let bitrate = match profile.audio.player {
        Some(PlayerAudio {
            encode_kbps: Some(kbps),
            ..
        }) => kbps * 1000,
        Some(_) => mpv_auto_bitrate(channels),
        None => ac3_bitrate(channels),
    };
    let rate = track.sample_rate.filter(|r| *r != 0).unwrap_or(48000);
    let sample_rate = if AC3_SAMPLE_RATES.contains(&rate) {
        rate
    } else {
        48000
    };
    (channels, bitrate, sample_rate)
}

fn transcode_reasons(track: &AudioTrack, profile: &CapabilityProfile, why: Reason) -> Vec<Reason> {
    let (channels, bitrate, _) = ac3_target(track, profile);
    let mut notes = vec![why];
    notes.push(r::info(
        r::AUDIO_TRANSCODE_AC3,
        format!(
            "{} is converted to AC-3 {channels}ch at {} kbit/s; the video is copied",
            show(track.codec.as_deref()),
            bitrate.div_euclid(1000)
        ),
        vec![
            ("fromCodec", json!(track.codec)),
            ("channels", json!(channels)),
            ("bitRate", json!(bitrate)),
        ],
    ));
    if track.object_audio == Some(true) {
        notes.push(r::warning(
            r::AUDIO_OBJECT_METADATA_LOST,
            "object audio metadata is discarded by the conversion; the bed is rendered to channels",
            vec![("source", json!(track.object_audio_source))],
        ));
    }
    if is_lossless(track) {
        notes.push(r::warning(
            r::AUDIO_LOSSLESS_TO_LOSSY,
            format!(
                "{} is lossless and AC-3 is not; this conversion loses information that cannot be recovered",
                show(track.codec.as_deref())
            ),
            vec![],
        ));
    }
    if track.channels.unwrap_or(0) > channels {
        notes.push(r::warning(
            r::AUDIO_CHANNELS_REDUCED,
            format!(
                "{} channels are downmixed to {channels}",
                show(track.channels)
            ),
            vec![
                ("fromChannels", json!(track.channels)),
                ("toChannels", json!(channels)),
            ],
        ));
    }
    notes
}

/// `f"{codec} {layout or ''}".strip()`.
fn codec_and_layout(track: &AudioTrack) -> String {
    crate::py::strip(&format!(
        "{} {}",
        show(track.codec.as_deref()),
        track.channel_layout.as_deref().unwrap_or("")
    ))
    .to_string()
}

fn passthrough(track: &AudioTrack) -> AudioDecision {
    AudioDecision::plain(
        AudioAction::Passthrough,
        Some(track.clone()),
        vec![r::info(
            r::AUDIO_PASSTHROUGH,
            codec_and_layout(track) + " is passed through to the sink as a bitstream",
            vec![
                ("codec", json!(track.codec)),
                ("channels", json!(track.channels)),
            ],
        )],
    )
}

/// What happens to one audio track.
pub fn decide_track(track: &AudioTrack, profile: &CapabilityProfile) -> AudioDecision {
    let caps = &profile.audio;
    let codec = lower(&track.codec);
    let channels = track.channels.unwrap_or(0);

    if codec.is_empty() {
        return AudioDecision::plain(
            AudioAction::Unsupported,
            Some(track.clone()),
            vec![r::blocking(
                r::AUDIO_CODEC_UNKNOWN,
                "the audio track declares no codec",
                vec![],
            )],
        );
    }

    if let Some(player) = caps.player {
        return decide_for_the_player(track, profile, player);
    }

    if !KNOWN_CODECS.contains(&codec.as_str()) {
        // An unknown codec gets a decision, not an assumption: ffmpeg either
        // decodes it into AC-3 or fails loudly instead of playing silence.
        let why = r::warning(
            r::AUDIO_CODEC_UNKNOWN,
            format!(
                "'{}' is not a codec this profile classifies; it is converted to AC-3 rather than assumed playable",
                show(track.codec.as_deref())
            ),
            vec![("codec", json!(track.codec))],
        );
        return AudioDecision::transcode(track, profile, transcode_reasons(track, profile, why));
    }

    if caps.passthrough_codecs.contains(&codec) {
        if channels != 0 && channels > caps.max_passthrough_channels {
            let why = r::warning(
                r::AUDIO_CHANNELS_REDUCED,
                format!(
                    "{channels} channels exceed the {} the passthrough carrier accepts",
                    caps.max_passthrough_channels
                ),
                vec![],
            );
            return AudioDecision::transcode(
                track,
                profile,
                transcode_reasons(track, profile, why),
            );
        }
        return passthrough(track);
    }

    if caps.decode_codecs.contains(&codec) {
        if channels != 0 && channels > caps.max_pcm_channels {
            let why = r::warning(
                r::AUDIO_CHANNELS_REDUCED,
                format!(
                    "{channels}-channel PCM is not reproduced by this sink (verified silent above {} channels); \
                     the mix is carried as AC-3 instead of being downmixed to stereo",
                    caps.max_pcm_channels
                ),
                vec![
                    ("channels", json!(channels)),
                    ("maxPcmChannels", json!(caps.max_pcm_channels)),
                ],
            );
            return AudioDecision::transcode(
                track,
                profile,
                transcode_reasons(track, profile, why),
            );
        }
        if let Some(rate) = track.sample_rate
            && !caps.supported_sample_rates.contains(&rate)
        {
            let why = r::warning(
                r::AUDIO_SAMPLE_RATE_UNSUPPORTED,
                format!("{rate} Hz is outside the sink's rates"),
                vec![("sampleRate", json!(rate))],
            );
            return AudioDecision::transcode(
                track,
                profile,
                transcode_reasons(track, profile, why),
            );
        }
        return AudioDecision::plain(
            AudioAction::DecodeToPcm,
            Some(track.clone()),
            vec![r::info(
                r::AUDIO_DECODE_PCM,
                format!(
                    "{} is decoded to PCM by the player",
                    show(track.codec.as_deref())
                ),
                vec![
                    ("codec", json!(track.codec)),
                    ("channels", json!(track.channels)),
                ],
            )],
        );
    }

    let why = r::info(
        r::AUDIO_TRANSCODE_AC3,
        format!(
            "{} is neither passed through nor decoded to PCM by this profile",
            show(track.codec.as_deref())
        ),
        vec![("codec", json!(track.codec))],
    );
    AudioDecision::transcode(track, profile, transcode_reasons(track, profile, why))
}

/// What mpv does with the track under the appliance's sound setting: pass it
/// through, encode it to AC-3, or decode it to PCM — and nothing it does not.
fn decide_for_the_player(
    track: &AudioTrack,
    profile: &CapabilityProfile,
    player: PlayerAudio,
) -> AudioDecision {
    let codec = lower(&track.codec);
    let channels = track.channels.unwrap_or(0);
    let caps = &profile.audio;
    if caps.passthrough_codecs.contains(&codec)
        && !(channels != 0 && channels > caps.max_passthrough_channels)
    {
        return passthrough(track);
    }
    if let Some(minimum) = player.encode_min_channels
        && channels >= minimum
    {
        let why = r::info(
            r::AUDIO_HANDLED_BY_PLAYER,
            format!(
                "the player encodes sound of {minimum} channels or more to Dolby Digital (Dolby Digital dönüştürme)"
            ),
            vec![("minChannels", json!(minimum))],
        );
        return AudioDecision::transcode(track, profile, transcode_reasons(track, profile, why));
    }
    let off = if player.encode_min_channels.is_some() {
        ""
    } else {
        "; Dolby Digital dönüştürme is off"
    };
    AudioDecision::plain(
        AudioAction::DecodeToPcm,
        Some(track.clone()),
        vec![r::info(
            r::AUDIO_DECODE_PCM,
            codec_and_layout(track) + " is decoded to PCM by the player" + off,
            vec![
                ("codec", json!(track.codec)),
                ("channels", json!(track.channels)),
            ],
        )],
    )
}

/// The track that needs the least work, and what to do with it.
///
/// Language filters first when one is asked for: the wrong language played
/// perfectly is still the wrong track. Within a language, a track that needs
/// no encoder beats one that does — which is what stops a TrueHD Atmos track
/// being transcoded while a native AC-3 track sits unused in the same file.
pub fn select_audio(
    tracks: &[AudioTrack],
    profile: &CapabilityProfile,
    preferred_language: Option<&str>,
) -> AudioDecision {
    if tracks.is_empty() {
        return AudioDecision::plain(
            AudioAction::None,
            None,
            vec![r::warning(
                r::AUDIO_TRACK_MISSING,
                "the source has no audio track",
                vec![],
            )],
        );
    }

    let mut candidates: Vec<&AudioTrack> = tracks.iter().collect();
    let wanted = canonical(preferred_language);
    let matching: Vec<&AudioTrack> = match &wanted {
        Some(wanted) => candidates
            .iter()
            .copied()
            .filter(|track| canonical(track.language.as_deref()).as_ref() == Some(wanted))
            .collect(),
        None => Vec::new(),
    };
    if !matching.is_empty() {
        candidates = matching;
    } else {
        // No language asked for, or none of the file's: the default track
        // says which language the film is in, and the cheaper track is looked
        // for in that language only.
        let default = candidates
            .iter()
            .copied()
            .find(|track| track.is_default)
            .unwrap_or(candidates[0]);
        if let Some(language) = canonical(default.language.as_deref()) {
            candidates.retain(|track| {
                canonical(track.language.as_deref()).as_deref() == Some(language.as_str())
            });
        }
    }
    // A commentary is about the film, not the film: in a language that has the
    // film's own sound it is never the choice, however cheap.
    let films_own: Vec<&AudioTrack> = candidates
        .iter()
        .copied()
        .filter(|track| !track.is_commentary)
        .collect();
    if !films_own.is_empty() {
        candidates = films_own;
    }

    let mut decisions: Vec<(&AudioTrack, AudioDecision)> = candidates
        .into_iter()
        .map(|track| (track, decide_track(track, profile)))
        .collect();
    decisions.sort_by_key(|(track, decision)| {
        (
            decision.action.cost(),
            -track.channels.unwrap_or(0),
            if track.is_default { 0 } else { 1 },
            track.stream_index,
        )
    });
    let (mut best_track, mut best) = (decisions[0].0, decisions[0].1.clone());

    // A native track is preferred only when it carries what the conversion
    // would: a stereo AC-3 commentary is no substitute for a 7.1 mix that
    // still arrives as 5.1 once converted.
    if !best.requires_encoder()
        && let Some((track, decision)) = decisions[1..].iter().find(|(track, decision)| {
            decision.requires_encoder()
                && track
                    .channels
                    .unwrap_or(0)
                    .min(profile.audio.transcode_max_channels)
                    > best_track.channels.unwrap_or(0)
        })
    {
        best_track = track;
        best = decision.clone();
    }

    if decisions.len() > 1 && !best.requires_encoder() {
        let would_encode: Vec<&AudioDecision> = decisions[1..]
            .iter()
            .map(|(_, decision)| decision)
            .filter(|d| d.requires_encoder())
            .collect();
        if let Some(avoided) = would_encode.first() {
            let avoided_codec = avoided.track.as_ref().and_then(|track| track.codec.clone());
            let avoided_name = match &avoided.track {
                Some(track) => show(track.codec.as_deref()),
                None => "another track".into(),
            };
            best.reasons.insert(
                0,
                r::info(
                    r::AUDIO_NATIVE_TRACK_PREFERRED,
                    format!(
                        "a native {} track is used instead of converting {avoided_name}",
                        show(best_track.codec.as_deref())
                    ),
                    vec![
                        ("selectedIndex", json!(best_track.stream_index)),
                        ("selectedCodec", json!(best_track.codec)),
                        ("avoidedCodec", json!(avoided_codec)),
                    ],
                ),
            );
        }
    }
    best
}
