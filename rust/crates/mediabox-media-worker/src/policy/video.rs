//! Video, colour and HDR decision for one track (`media/policy/video.py`).
//!
//! Narrow on purpose: can the accepted RK3588 decode and display path carry
//! these samples unchanged? It never proposes re-encoding video. If the
//! answer is no, the source loses to a better one.

use super::capabilities::CapabilityProfile;
use super::reasons::{self as r, Reason, Severity};
use crate::inspector::{ChromaSubsampling, ColorRange, HdrFormat, VideoTrack};
use crate::py::{format_g, show};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoVerdict {
    /// Samples are handed to the decoder untouched.
    Direct,
    /// Decodable, but something about the presentation is unverified:
    /// playable, and beaten by any direct alternative in ranking.
    Risky,
    Unsupported,
}

impl VideoVerdict {
    pub fn value(self) -> &'static str {
        match self {
            VideoVerdict::Direct => "Direct",
            VideoVerdict::Risky => "Risky",
            VideoVerdict::Unsupported => "Unsupported",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoDecision {
    pub verdict: VideoVerdict,
    pub reasons: Vec<Reason>,
    pub hdr: HdrFormat,
    /// The track judged, carried so a session maps the stream the policy
    /// actually judged.
    pub track: Option<VideoTrack>,
    /// Set when the source should be avoided in favour of another rendition.
    pub prefer_alternative: bool,
}

impl VideoDecision {
    pub fn stream_index(&self) -> Option<i64> {
        self.track.as_ref().map(|track| track.stream_index)
    }

    pub fn as_json(&self) -> Value {
        json!({
            "verdict": self.verdict.value(),
            "hdr": self.hdr.value(),
            "streamIndex": self.stream_index(),
            "preferAlternative": self.prefer_alternative,
            "track": self.track.as_ref().map(VideoTrack::as_json),
            "reasons": self.reasons.iter().map(Reason::as_json).collect::<Vec<_>>(),
        })
    }
}

/// Dolby Vision base-layer compatibility ids from the DOVI record: what says
/// whether a decoder with no RPU support may use the base layer as it stands.
pub const DV_COMPAT_NONE: i64 = 0;
pub const DV_COMPAT_HDR10: i64 = 1;
pub const DV_COMPAT_SDR: i64 = 2;
pub const DV_COMPAT_HLG: i64 = 4;
pub const DV_COMPAT_BLURAY: i64 = 6;

fn dv_compat_format(compat: Option<i64>) -> Option<HdrFormat> {
    match compat? {
        DV_COMPAT_HDR10 | DV_COMPAT_BLURAY => Some(HdrFormat::Hdr10),
        DV_COMPAT_SDR => Some(HdrFormat::Sdr),
        DV_COMPAT_HLG => Some(HdrFormat::Hlg),
        _ => None,
    }
}

/// SDR transfers: a base layer tagged with one is shown as SDR by the player,
/// whatever the DOVI record claims.
const SDR_TRANSFERS: [&str; 6] = [
    "bt709",
    "smpte170m",
    "bt470bg",
    "bt470m",
    "bt2020-10",
    "bt2020-12",
];

/// The format whose samples the panel would be shown, where the profile does
/// not carry it: the picture is in the wrong colours, and nothing here maps
/// it, so it is no risk to rank low but a source this profile cannot play.
fn base_layer_unsupported(base: HdrFormat, facts: Vec<(&'static str, serde_json::Value)>) -> Reason {
    r::blocking(
        r::HDR_FORMAT_UNSUPPORTED,
        format!("the base layer is {}, which this profile does not carry", base.value()),
        facts,
    )
}

struct DvOutcome {
    verdict: VideoVerdict,
    notes: Vec<Reason>,
    hdr: HdrFormat,
    prefer_alternative: bool,
}

/// What a Dolby Vision stream is worth on a device with no DV path.
///
/// The failure guarded against is the green-and-magenta picture: Profile 5's
/// base layer is IPTPQc2 that only a DV decoder undoes, so it is never Direct
/// here. Profile 7's base layer is HDR10 by definition; Profile 8 states what
/// its base layer is compatible with. Where the stream says nothing, nothing
/// is assumed.
fn dolby_vision_decision(track: &VideoTrack, profile: &CapabilityProfile) -> DvOutcome {
    let dv = track.dolby_vision.clone().unwrap_or_default();
    let mut notes = Vec::new();
    // Nothing to show it by for certain. What its samples are is still known
    // for Profile 5 (PQ) and where the base layer is tagged; a profile that
    // carries no such picture shows it wrong in any case.
    let transfer = track.color_transfer.as_deref().unwrap_or("").to_lowercase();
    let samples = match transfer.as_str() {
        _ if dv.profile == Some(5) => Some(HdrFormat::Hdr10),
        "smpte2084" => Some(HdrFormat::Hdr10),
        "arib-std-b67" => Some(HdrFormat::Hlg),
        _ => None,
    };
    let risky = |mut notes: Vec<Reason>| {
        let refused = samples.filter(|format| !profile.video.hdr_formats.contains(format));
        if let Some(format) = refused {
            notes.insert(0, base_layer_unsupported(format, vec![("dvProfile", json!(dv.profile))]));
        }
        // No base layer any format here shows, or none known: wrong colours,
        // or a guess at them.
        let unsupported = refused.is_some() || profile.video.refuse_dv_without_base;
        DvOutcome {
            verdict: if unsupported { VideoVerdict::Unsupported } else { VideoVerdict::Risky },
            notes,
            hdr: HdrFormat::DolbyVision,
            prefer_alternative: !unsupported,
        }
    };

    if profile.video.dolby_vision_pipeline {
        notes.push(r::info(
            r::HDR_FORMAT_SUPPORTED,
            "Dolby Vision is carried end to end by this profile",
            vec![("dvProfile", json!(dv.profile))],
        ));
        return DvOutcome {
            verdict: VideoVerdict::Direct,
            notes,
            hdr: HdrFormat::DolbyVision,
            prefer_alternative: false,
        };
    }

    notes.push(r::info(
        r::DV_UNSUPPORTED_PIPELINE,
        "this device has no verified Dolby Vision pipeline; only the base layer can be played",
        vec![("capabilityProfile", json!(profile.name))],
    ));

    let Some(dv_profile) = dv.profile else {
        notes.push(r::risk(
            r::DV_PROFILE_UNKNOWN,
            "the stream signals Dolby Vision but not which profile; the base layer cannot be shown to be viewable",
            vec![],
        ));
        return risky(notes);
    };

    let compat = dv.bl_signal_compatibility_id;
    // Id 4 has two forms: samples tagged HLG, and DVB's, tagged BT.2020 with
    // HLG named in an SEI message ffprobe may not apply (Dolby Vision Profiles
    // and Levels 1.3.2, the compatibility id's VUI table). Both are HLG.
    let samples = if profile.video.refuse_dv_without_base && compat == Some(DV_COMPAT_HLG) && transfer == "bt2020-10" {
        Some(HdrFormat::Hlg)
    } else {
        samples
    };

    if dv_profile == 5 {
        notes.push(r::risk(
            r::DV_PROFILE5_NO_BASE_LAYER,
            "Dolby Vision Profile 5 has no backward-compatible base layer: its IPTPQc2 samples decoded \
             without an RPU produce the known green/magenta picture",
            vec![("dvProfile", json!(5)), ("blSignalCompatibilityId", json!(compat))],
        ));
        return risky(notes);
    }

    if dv_profile == 7 {
        // Dual-layer with an HDR10 base layer by definition. Only the
        // enhancement layer and RPU are lost, which this device could not use.
        if dv.bl_present == Some(false) {
            notes.push(r::risk(
                r::DV_PROFILE5_NO_BASE_LAYER,
                "Profile 7 stream that does not carry its base layer",
                vec![("dvProfile", json!(7))],
            ));
            return risky(notes);
        }
        // Samples tagged with something else are that. With no tag they are
        // what the profile says, and the control plane has the player show
        // them so (`mediaboxd_rs::held_film`).
        let base = match samples {
            Some(tagged) if profile.video.refuse_dv_without_base => tagged,
            None if profile.video.refuse_dv_without_base && SDR_TRANSFERS.contains(&transfer.as_str()) => HdrFormat::Sdr,
            _ => HdrFormat::Hdr10,
        };
        if !profile.video.hdr_formats.contains(&base) {
            notes.insert(0, base_layer_unsupported(base, vec![("dvProfile", json!(7))]));
            return DvOutcome {
                verdict: VideoVerdict::Unsupported,
                notes,
                hdr: base,
                prefer_alternative: false,
            };
        }
        if base != HdrFormat::Hdr10 {
            notes.push(r::warning(
                r::DV_BASE_LAYER_COMPATIBLE,
                format!("the Dolby Vision base layer is tagged {transfer} and plays as {}", base.value()),
                vec![("dvProfile", json!(7)), ("colorTransfer", json!(track.color_transfer))],
            ));
            return DvOutcome { verdict: VideoVerdict::Direct, notes, hdr: base, prefer_alternative: false };
        }
        notes.push(r::warning(
            r::DV_PROFILE7_BASE_LAYER_HDR10,
            "Dolby Vision Profile 7 carries an HDR10 base layer; it plays as HDR10 with the enhancement \
             layer and RPU dropped",
            vec![("dvProfile", json!(7))],
        ));
        notes.push(r::warning(
            r::DV_DYNAMIC_METADATA_LOST,
            "Dolby Vision dynamic metadata is not applied",
            vec![],
        ));
        return DvOutcome {
            verdict: VideoVerdict::Direct,
            notes,
            hdr: HdrFormat::Hdr10,
            prefer_alternative: false,
        };
    }

    if let Some(fallback) = dv_compat_format(compat) {
        if fallback != HdrFormat::Sdr && samples.is_none() && SDR_TRANSFERS.contains(&transfer.as_str()) {
            // Re-encodes that keep an HDR source's DOVI record but tag their
            // own samples SDR: the player follows the tag.
            notes.push(r::warning(
                r::DV_BASE_LAYER_SIGNALLED_SDR,
                format!(
                    "the Dolby Vision record calls the base layer {} compatible, but the base layer itself \
                     is tagged {transfer}; it plays as SDR",
                    fallback.value()
                ),
                vec![
                    ("dvProfile", json!(dv_profile)),
                    ("blSignalCompatibilityId", json!(compat)),
                    ("colorTransfer", json!(track.color_transfer)),
                ],
            ));
            return DvOutcome {
                verdict: VideoVerdict::Direct,
                notes,
                hdr: HdrFormat::Sdr,
                prefer_alternative: false,
            };
        }
        if fallback == HdrFormat::Sdr && samples.is_some_and(|format| !profile.video.hdr_formats.contains(&format)) {
            // The other way round: an SDR record over samples tagged HDR.
            return risky(notes);
        }
        // The same, tagged with a format that is carried: the samples are what
        // their tag says. With no tag they are what the record says.
        let fallback = match samples {
            Some(tagged) if profile.video.refuse_dv_without_base => tagged,
            _ => fallback,
        };
        if !profile.video.hdr_formats.contains(&fallback) {
            notes.insert(
                0,
                base_layer_unsupported(
                    fallback,
                    vec![
                        ("dvProfile", json!(dv_profile)),
                        ("blSignalCompatibilityId", json!(compat)),
                    ],
                ),
            );
            return DvOutcome {
                verdict: VideoVerdict::Unsupported,
                notes,
                hdr: fallback,
                prefer_alternative: false,
            };
        }
        notes.push(r::warning(
            r::DV_BASE_LAYER_COMPATIBLE,
            format!(
                "the Dolby Vision base layer is signalled {0} compatible and plays as {0}",
                fallback.value()
            ),
            vec![
                ("dvProfile", json!(dv_profile)),
                ("blSignalCompatibilityId", json!(compat)),
            ],
        ));
        notes.push(r::warning(
            r::DV_DYNAMIC_METADATA_LOST,
            "Dolby Vision dynamic metadata is not applied",
            vec![],
        ));
        return DvOutcome {
            verdict: VideoVerdict::Direct,
            notes,
            hdr: fallback,
            prefer_alternative: false,
        };
    }

    let suffix = match compat {
        None => String::new(),
        Some(compat) => format!(" (bl_signal_compatibility_id={compat})"),
    };
    notes.push(r::risk(
        if compat == Some(DV_COMPAT_NONE) { r::DV_PROFILE5_NO_BASE_LAYER } else { r::DV_PROFILE_UNKNOWN },
        format!(
            "the Dolby Vision base layer is not signalled compatible with any format this device displays{suffix}"
        ),
        vec![("dvProfile", json!(dv_profile)), ("blSignalCompatibilityId", json!(compat))],
    ));
    risky(notes)
}

pub fn decide_video(
    track: Option<&VideoTrack>,
    profile: &CapabilityProfile,
    source_warnings: &[String],
) -> VideoDecision {
    let Some(track) = track else {
        return VideoDecision {
            verdict: VideoVerdict::Unsupported,
            reasons: vec![r::blocking(
                r::VIDEO_TRACK_MISSING,
                "the source has no video track",
                vec![],
            )],
            hdr: HdrFormat::Unknown,
            track: None,
            prefer_alternative: false,
        };
    };

    let caps = &profile.video;
    let mut notes: Vec<Reason> = Vec::new();
    let mut blocking: Vec<Reason> = Vec::new();
    // What the hardware does not decode: refused, or -- for a player that
    // decodes the rest in software -- played and ranked behind what it does.
    let mut software: Vec<Reason> = Vec::new();
    let mut outside_hardware = |reason: Reason| {
        if caps.software_decode {
            software.push(Reason {
                severity: Severity::Risk,
                ..reason
            });
        } else {
            blocking.push(reason);
        }
    };

    let codec = track.codec.as_deref().unwrap_or("").to_lowercase();
    if !caps.codecs.contains(&codec) {
        outside_hardware(r::blocking(
            r::VIDEO_CODEC_UNSUPPORTED,
            format!(
                "{} is not decoded by this profile",
                track.codec.as_deref().unwrap_or("unknown")
            ),
            vec![("codec", json!(track.codec))],
        ));
    } else {
        let allowed = caps.profiles.get(&codec);
        match (allowed, &track.profile) {
            (Some(allowed), Some(name)) if !allowed.contains(name) => outside_hardware(r::blocking(
                r::VIDEO_PROFILE_UNSUPPORTED,
                format!(
                    "{} profile '{name}' is outside the hardware decoder's profiles",
                    show(track.codec.as_deref())
                ),
                vec![
                    ("codec", json!(track.codec)),
                    ("profile", json!(track.profile)),
                ],
            )),
            _ => notes.push(r::info(
                r::VIDEO_CODEC_SUPPORTED,
                crate::py::strip(&format!(
                    "{} {}",
                    show(track.codec.as_deref()),
                    track.profile.as_deref().unwrap_or("")
                ))
                .to_string()
                    + " is hardware decoded",
                vec![
                    ("codec", json!(track.codec)),
                    ("profile", json!(track.profile)),
                ],
            )),
        }
    }

    if let Some(depth) = track.bit_depth
        && !caps.codec_bit_depths.get(&codec).unwrap_or(&caps.bit_depths).contains(&depth)
    {
        outside_hardware(r::blocking(
            r::VIDEO_BIT_DEPTH_UNSUPPORTED,
            format!("{depth}-bit video is not supported by this profile"),
            vec![("bitDepth", json!(depth))],
        ));
    }

    if track.chroma == ChromaSubsampling::Unknown {
        notes.push(r::warning(
            r::COLOR_METADATA_INCOMPLETE,
            "the chroma subsampling could not be determined from the pixel format",
            vec![("pixelFormat", json!(track.pixel_format))],
        ));
    } else if !caps.codec_chroma.get(&codec).unwrap_or(&caps.chroma).contains(&track.chroma) {
        outside_hardware(r::blocking(
            r::VIDEO_CHROMA_UNSUPPORTED,
            format!(
                "{} chroma subsampling is not decoded by this profile",
                track.chroma.value()
            ),
            vec![("chroma", json!(track.chroma.value()))],
        ));
    }

    if !software.is_empty() {
        software.push(r::risk(
            r::VIDEO_SOFTWARE_DECODE,
            "decoded in software and shown on the video plane; a hardware-decoded source is preferred",
            vec![("codec", json!(track.codec)), ("profile", json!(track.profile))],
        ));
    }

    if track.width.unwrap_or(0) > caps.max_width || track.height.unwrap_or(0) > caps.max_height {
        blocking.push(r::blocking(
            r::VIDEO_RESOLUTION_UNSUPPORTED,
            format!(
                "{}x{} exceeds {}x{}",
                show(track.width),
                show(track.height),
                caps.max_width,
                caps.max_height
            ),
            vec![
                ("width", json!(track.width)),
                ("height", json!(track.height)),
            ],
        ));
    }

    if let Some(fps) = track.fps
        && fps > caps.max_fps + 0.5
    {
        blocking.push(r::blocking(
            r::VIDEO_FRAMERATE_UNSUPPORTED,
            format!("{fps:.3} fps exceeds {} fps", format_g(caps.max_fps)),
            vec![("fps", json!(fps))],
        ));
    }

    if track.color_range == ColorRange::Full {
        notes.push(r::warning(
            r::VIDEO_COLOR_RANGE_FULL,
            "the stream signals full-range samples; the HDMI output path is limited range and the driver \
             must convert",
            vec![],
        ));
    }

    // Dolby Vision replaces the plain HDR branch entirely.
    if track.dolby_vision.is_some() {
        let outcome = dolby_vision_decision(track, profile);
        notes.extend(outcome.notes);
        if !blocking.is_empty() {
            blocking.extend(software);
            blocking.extend(notes);
            return VideoDecision {
                verdict: VideoVerdict::Unsupported,
                reasons: blocking,
                hdr: outcome.hdr,
                track: Some(track.clone()),
                prefer_alternative: false,
            };
        }
        // Decoded in software, a Dolby Vision base layer is at best Risky.
        let soft = !software.is_empty();
        software.extend(notes);
        return VideoDecision {
            verdict: if soft && outcome.verdict == VideoVerdict::Direct { VideoVerdict::Risky } else { outcome.verdict },
            reasons: software,
            hdr: outcome.hdr,
            track: Some(track.clone()),
            prefer_alternative: outcome.prefer_alternative || soft,
        };
    }

    let hdr = track.hdr;
    match hdr {
        HdrFormat::Unknown => {
            let conflict = source_warnings.iter().any(|text| {
                text.contains("inconsistent")
                    || text.contains("does not define")
                    || text.contains("expects")
            });
            notes.push(r::warning(
                if conflict { r::COLOR_METADATA_CONFLICT } else { r::COLOR_METADATA_INCOMPLETE },
                format!(
                    "the colour metadata is {}; the samples decode, but the display may not be driven in the \
                     intended colour volume",
                    if conflict { "self-contradictory" } else { "incomplete" }
                ),
                vec![
                    ("colorPrimaries", json!(track.color_primaries)),
                    ("colorTransfer", json!(track.color_transfer)),
                    ("colorMatrix", json!(track.color_matrix)),
                ],
            ));
        }
        HdrFormat::Hdr10Plus if !caps.hdr_formats.contains(&HdrFormat::Hdr10) => {
            blocking.push(base_layer_unsupported(HdrFormat::Hdr10, vec![("hdr", json!(hdr.value()))]));
        }
        HdrFormat::Hdr10Plus => notes.push(r::warning(
            r::HDR10_PLUS_BASE_LAYER_ONLY,
            "HDR10+ dynamic metadata is not applied; the HDR10 base layer plays",
            vec![],
        )),
        _ if !caps.hdr_formats.contains(&hdr) => blocking.push(r::blocking(
            r::HDR_FORMAT_UNSUPPORTED,
            format!("{} is not carried by this display pipeline", hdr.value()),
            vec![("hdr", json!(hdr.value()))],
        )),
        _ => notes.push(r::info(
            r::HDR_FORMAT_SUPPORTED,
            format!("{} is carried end to end", hdr.value()),
            vec![("hdr", json!(hdr.value()))],
        )),
    }

    if !blocking.is_empty() {
        blocking.extend(software);
        blocking.extend(notes);
        return VideoDecision {
            verdict: VideoVerdict::Unsupported,
            reasons: blocking,
            hdr,
            track: Some(track.clone()),
            prefer_alternative: false,
        };
    }
    if !software.is_empty() {
        software.extend(notes);
        return VideoDecision {
            verdict: VideoVerdict::Risky,
            reasons: software,
            hdr,
            track: Some(track.clone()),
            prefer_alternative: true,
        };
    }
    VideoDecision {
        verdict: VideoVerdict::Direct,
        reasons: notes,
        hdr,
        track: Some(track.clone()),
        prefer_alternative: false,
    }
}
