//! Which sound card belongs to which display output.
//!
//! This is the one that bit hardest. On the Ultra the only HDMI connector is
//! `HDMI-A-1` and its sound card is `rockchiphdmi1`; on the Plus `HDMI-A-1` is
//! `rockchiphdmi0` and `rockchiphdmi1` is the *second* connector. A product
//! that writes `amixer -c rockchiphdmi1` is therefore correct on one board and
//! silently addressing the wrong television on the other.
//!
//! The link is in the device tree and is exact: an HDMI sound card's node names
//! its codec by phandle, and that phandle is the transmitter. So the question
//! "which card carries the sound for this output" is answered by following one
//! pointer, on any board, with nothing written down.
//!
//! Card *ids* are used everywhere and card *numbers* nowhere: the id comes from
//! the device tree and the number from probe order, and probe order is not a
//! promise.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::drm::Controller;
use crate::dt::DeviceTree;
use crate::roots::{Roots, file_name, read_trimmed, sorted_children};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioEndpoint {
    /// `rockchiphdmi1`. Stable, from the device tree.
    pub card_id: String,
    /// The number ALSA gave it this boot. Reported so a person reading a log
    /// can find it; never used to address anything.
    pub card_index: Option<u32>,
    /// The first playback device on the card, as `hw:CARD=<id>,DEV=<n>`.
    pub pcm: Option<String>,
    /// What ALSA reports as the card's driver — `rockchip-hdmi1`. alsa-lib
    /// keys `/usr/share/alsa/cards/<driver>.conf` off this, which is how the
    /// compressed-audio PCM this product needs comes to exist at all, so the
    /// name has to be the selected output's rather than a fixed one.
    pub driver: Option<String>,
    /// The transmitter this card carries audio for.
    pub controller: String,
    /// Whether the sink published an ELD. Absent ELD is why compressed audio
    /// cannot be packed, which is a state worth reporting rather than a fault.
    pub eld_present: bool,
    /// Which of the card's HDMI PCMs this is, as alsa-lib's `hdmi:CARD=,DEV=`
    /// counts them, on a card that carries more than one output's sound and
    /// analog besides ([`bind_by_eld`]). `None` on a card that is one
    /// output's alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdmi_index: Option<u32>,
    /// The ELD that tied this PCM to its output, on such a card.
    #[serde(skip)]
    pub eld: Option<Vec<u8>>,
}

impl AudioEndpoint {
    /// The number of the card's PCM this endpoint is, from `pcm`.
    pub fn pcm_device(&self) -> Option<u32> {
        self.pcm.as_deref()?.rsplit_once("DEV=")?.1.parse().ok()
    }
}

/// Every sound card on the board, paired with the transmitter it belongs to.
///
/// Cards that are not attached to a display transmitter — the board's own
/// codec, the HDMI receiver's capture card — resolve to no controller and are
/// left out.
pub fn endpoints(roots: &Roots, dt: &DeviceTree, controllers: &[Controller]) -> Vec<AudioEndpoint> {
    let mut found = Vec::new();
    for card in sorted_children(roots.sys("class/sound")) {
        let name = file_name(&card);
        if !name.starts_with("card") || !name[4..].chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Some(card_id) = read_trimmed(card.join("id")) else {
            continue;
        };
        let Some(of_node) = std::fs::canonicalize(card.join("device/of_node")).ok() else {
            continue;
        };

        // The exact link: the sound card's codec phandle is the transmitter.
        let codec = dt.follow(&of_node, "rockchip,codec").map(PathBuf::from);
        // And the one a board without that property leaves: the card's node is
        // named after the alias of the controller it belongs to, so
        // `hdmi1-sound` is the card for whatever `/aliases/hdmi1` points at.
        let by_alias = || -> Option<PathBuf> {
            let node = file_name(&of_node);
            let alias = node.strip_suffix("-sound")?;
            let target = dt.string_property(&dt.base().join("aliases"), alias)?;
            Some(dt.base().join(target.trim_start_matches('/')))
        };
        let Some(controller_node) = codec.or_else(by_alias) else {
            continue;
        };
        let Some(controller) = controllers
            .iter()
            .find(|controller| controller.of_node.as_deref() == Some(controller_node.as_path()))
        else {
            continue;
        };

        found.push(AudioEndpoint {
            card_index: name[4..].parse().ok(),
            driver: dt.string_property(&of_node, "rockchip,card-name"),
            pcm: first_playback_device(&card)
                .map(|device| format!("hw:CARD={card_id},DEV={device}")),
            eld_present: sorted_children(&card)
                .iter()
                .any(|entry| file_name(entry).starts_with("eld")),
            card_id,
            controller: controller.device.clone(),
            hdmi_index: None,
            eld: None,
        });
    }
    found
}

/// Ties each connected output to its sound on a machine whose device tree
/// says nothing about it: an HD Audio card, one card for every output and the
/// analog jacks.
///
/// The link is the ELD. The display driver writes it from the sink's EDID and
/// the card publishes it on the `ELD` control of the PCM the sound has to go
/// to, so the PCM whose ELD names this connector's sink -- EDID bytes 8 to 11,
/// manufacturer and product, at ELD bytes 16 to 19 -- is this connector's.
/// Measured per output, never the card's first PCM: that one is analog.
///
/// Two outputs with the same model of sink cannot be told apart this way;
/// both are left without sound, and it is said.
///
/// The ELD is gone while a mode is set -- 75 ms of each change, measured on
/// an N150 -- but the PCM is not given to another output: the kernel puts the
/// sink back on the one it had (`hdmi_attach_hda_pcm`, `prev_pcm_idx`). So
/// what the observer measured in this boot ([`remember`]) stands for the same
/// sink on the same connector, unless another output's ELD is on that PCM.
pub fn bind_by_eld(
    roots: &Roots,
    kms: &crate::drm::DrmNode,
    outputs: &mut [crate::Output],
    warnings: &mut Vec<String>,
) {
    let mut pins: Vec<Pin> = Vec::new();
    for card in sorted_children(roots.sys("class/sound")) {
        let name = file_name(&card);
        let Some(card_index) = name.strip_prefix("card").and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let Some(card_id) = read_trimmed(card.join("id")) else {
            continue;
        };
        for device in playback_devices(&card) {
            if let Some(eld) = crate::sound::read_eld(roots, card_index, device) {
                pins.push(Pin {
                    card_id: card_id.clone(),
                    card_index,
                    device,
                    eld,
                });
            }
        }
    }
    let sinks: Vec<Option<Vec<u8>>> = outputs
        .iter()
        .map(|output| {
            let edid = std::fs::read(output.connector.sysfs.join("edid")).ok()?;
            (output.connector.connected && edid.len() >= 128).then_some(edid)
        })
        .collect();
    let model = |edid: &Vec<u8>| edid[8..12].to_vec();
    let known = remembered(roots);
    for (output, edid) in outputs.iter_mut().zip(&sinks) {
        let Some(edid) = edid else { continue };
        let own: Vec<&Pin> = pins.iter().filter(|pin| pin.eld[16..20] == edid[8..12]).collect();
        let alike = sinks.iter().flatten().filter(|other| model(other) == model(edid)).count();
        let (pin, evidence) = match own.as_slice() {
            [pin] if alike == 1 => (*pin, "names"),
            [] if alike == 1 => {
                let sink = crate::edid::sha256_hex(edid).0;
                let before = known.iter().find(|(connector, edid, pin)| {
                    *connector == output.connector.name
                        && *edid == sink
                        && !pins.iter().any(|other| other.card_id == pin.card_id && other.device == pin.device)
                });
                let Some((_, _, pin)) = before else { continue };
                (pin, "named, before the mode now being set,")
            }
            [] => continue,
            _ => {
                output.binding = crate::Confidence::Ambiguous;
                warnings.push(format!(
                    "{}: more than one HDMI sound output or connector has this model of sink; \
                     audio is not being tied to an output",
                    output.connector.name
                ));
                continue;
            }
        };
        let controller = format!("{}/{}", kms.parent.as_deref().unwrap_or(&kms.name), output.connector.name);
        output.evidence.push(format!(
            "the ELD of {} PCM {} {evidence} {}'s sink",
            pin.card_id, pin.device, output.connector.name
        ));
        output.binding = crate::Confidence::Measured;
        output.audio = Some(AudioEndpoint {
            card_id: pin.card_id.clone(),
            card_index: Some(pin.card_index),
            pcm: Some(format!("hw:CARD={},DEV={}", pin.card_id, pin.device)),
            driver: crate::sound::card_driver(roots, pin.card_index),
            controller: controller.clone(),
            eld_present: true,
            hdmi_index: hdmi_index(pin.device),
            eld: Some(pin.eld.clone()),
        });
        output.controller = Some(controller);
    }
}

/// An HD Audio card's HDMI PCM with a sink's ELD on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pin {
    card_id: String,
    card_index: u32,
    device: u32,
    eld: Vec<u8>,
}

/// In the observer's runtime directory: which PCM each output's sink was
/// measured on in this boot -- the connector, the SHA-256 of the sink's EDID,
/// the PCM.
const HDMI_SOUND: &str = "hdmi-sound.json";

fn remembered(roots: &Roots) -> Vec<(String, String, Pin)> {
    let path = roots.run(crate::observer::RUNTIME).join(HDMI_SOUND);
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Keeps what [`bind_by_eld`] found, for the moments the ELD is not there to
/// be read. The observer's to do: it alone writes its runtime directory.
/// Nothing is written on a machine whose outputs have a card each.
pub fn remember(runtime: &std::path::Path, outputs: &[crate::Output]) {
    let found: Vec<(String, String, Pin)> = outputs
        .iter()
        .filter_map(|output| {
            let endpoint = output.audio.as_ref()?;
            let pin = Pin {
                card_id: endpoint.card_id.clone(),
                card_index: endpoint.card_index?,
                device: endpoint.pcm_device()?,
                eld: endpoint.eld.clone()?,
            };
            let edid = std::fs::read(output.connector.sysfs.join("edid")).ok()?;
            Some((output.connector.name.clone(), crate::edid::sha256_hex(&edid).0, pin))
        })
        .collect();
    if found.is_empty() {
        return;
    }
    let text = serde_json::to_string(&found).unwrap_or_default();
    let path = runtime.join(HDMI_SOUND);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(&text) {
        let _ = crate::observer::write_atomic(&path, &text);
    }
}

/// alsa-lib's number for an HD Audio card's HDMI PCM: `hdmi:` 0 is device 3,
/// and 1 and up are 7 and up (/usr/share/alsa/cards/HDA-Intel.conf).
fn hdmi_index(device: u32) -> Option<u32> {
    match device {
        3 => Some(0),
        7.. => Some(device - 6),
        _ => None,
    }
}

/// The number of the card's first playback PCM.
fn first_playback_device(card: &std::path::Path) -> Option<u32> {
    playback_devices(card).into_iter().next()
}

/// The numbers of the card's playback PCMs, from `pcmC<card>D<device>p`.
fn playback_devices(card: &std::path::Path) -> Vec<u32> {
    let mut devices: Vec<u32> = sorted_children(card)
        .iter()
        .filter_map(|entry| {
            let name = file_name(entry);
            let rest = name.strip_prefix("pcmC")?;
            let (_, rest) = rest.split_once('D')?;
            rest.strip_suffix('p')?.parse().ok()
        })
        .collect();
    devices.sort_unstable();
    devices
}
