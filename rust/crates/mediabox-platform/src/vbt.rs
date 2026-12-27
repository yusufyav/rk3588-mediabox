//! The HDMI signal level in the firmware's Video BIOS Table, 4 made 5.
//!
//! On the one box measured, a Beelink EQ14, level 4 (2.3 dB of pre-emphasis)
//! gave a faulty 4K60 link at two mode changes in five, under two kernels, and
//! level 5 at none of 70. i915 takes the level from the VBT and nowhere else;
//! it can be given another VBT by name (`i915.vbt_firmware`). The box's own is
//! what goes in here, and nothing of it is in the product.
//!
//! The level means what was measured with this one table only, so it is the
//! table that says whether it applies, and not the name of the BIOS: Beelink's
//! TWEQF001, TWEQF003 and TWEQF005 have the same one, byte for byte. Every
//! field on the way to the two bytes is held against what it has
//! (`intel_vbt_defs.h`), which says what is otherwise, and then the whole of it
//! against its sum.
//!
//! Built for a PC only; which box it is, is asked by the caller,
//! `packaging/intel/mediabox-hdmi-level`.

const HEADER: usize = 48;
const BDB_HEADER: usize = 22;
const CHECKSUM: usize = 26;
const GENERAL_DEFINITIONS: u8 = 2;
/// What is before the child devices in that block, the size of one last.
const DEFINITIONS: usize = 5;
const CHILD: usize = 40;
const LEVEL: usize = 7;
const DVO_PORT: usize = 16;
/// `DVO_PORT_HDMIA` and `DVO_PORT_HDMIB`.
const PORTS: [(u8, &str); 2] = [(0, "HDMI-A"), (1, "HDMI-B")];
const MEASURED: u8 = 4;
const WANTED: u8 = 5;
/// The SHA-256 of the measured table, as long as it says it is: i915 shows it
/// with zeros after it.
const TABLE: &str = "89fa3e3e1695be49849c6e903234337b95415c362933150e94c3627be7cc8e1d";

fn u16_at(bytes: &[u8], at: usize) -> usize {
    usize::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]))
}

fn same(what: &str, found: usize, expected: usize) -> Result<(), String> {
    if found == expected {
        return Ok(());
    }
    Err(format!("VBT'de {what} {found}, beklenen {expected}"))
}

/// The table with level 5 on both HDMI outputs, or why not.
pub fn level5(original: &[u8]) -> Result<Vec<u8>, String> {
    if original.len() < HEADER + BDB_HEADER {
        return Err(format!("VBT kısa ({} bayt)", original.len()));
    }
    if &original[..20] != b"$VBT ALDERLAKE-P    " {
        return Err("VBT imzası bilinmiyor".into());
    }
    same("sürüm", u16_at(original, 20), 100)?;
    same("başlık boyu", u16_at(original, 22), HEADER)?;
    let size = u16_at(original, 24);
    if size > original.len() || size < HEADER + BDB_HEADER {
        return Err(format!("VBT eksik ({} bayt, kendi dediği {size})", original.len()));
    }
    let sum = |bytes: &[u8]| bytes[..size].iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
    same("sağlama toplamı", sum(original).into(), 0)?;
    same("BDB yeri", u16_at(original, 28) | u16_at(original, 30) << 16, HEADER)?;

    if &original[HEADER..HEADER + 16] != b"BIOS_DATA_BLOCK " {
        return Err("BDB imzası bilinmiyor".into());
    }
    same("BDB sürümü", u16_at(original, HEADER + 16), 256)?;
    same("BDB başlık boyu", u16_at(original, HEADER + 18), BDB_HEADER)?;
    let end = HEADER + u16_at(original, HEADER + 20);
    same("BDB sonu", end, size - 1)?;

    // The blocks: an id, a size, and that many bytes. This box's last one ends
    // where the VBT does, a byte after the BDB's own end; the kernel leaves that
    // one out, and it is not the one looked for.
    let mut definitions = None;
    let mut at = HEADER + BDB_HEADER;
    while at < end {
        if at + 3 > size || at + 3 + u16_at(original, at + 1) > size {
            return Err("VBT blokları VBT'nin dışına taşıyor".into());
        }
        let block = at + 3..at + 3 + u16_at(original, at + 1);
        at = block.end;
        if original[block.start - 3] == GENERAL_DEFINITIONS && definitions.replace(block).is_some() {
            return Err("VBT'de aygıt bloğu birden çok".into());
        }
    }
    same("blokların sonu", at, size)?;
    let block = definitions.ok_or("VBT'de aygıt bloğu yok")?;
    same("aygıt bloğu boyu", block.len(), DEFINITIONS + 10 * CHILD)?;
    same("aygıt kaydı boyu", original[block.start + DEFINITIONS - 1].into(), CHILD)?;

    let mut levels = [None; PORTS.len()];
    for child in (block.start + DEFINITIONS..block.end).step_by(CHILD) {
        // One without a type is an empty place, to the kernel too.
        let kind = u16_at(original, child + 2);
        let Some(port) = PORTS.iter().position(|(port, _)| *port == original[child + DVO_PORT]) else {
            continue;
        };
        if kind == 0 {
            continue;
        }
        let name = PORTS[port].1;
        // TMDS signalling, and not DVI alone.
        if kind & 1 << 4 == 0 || kind & 1 << 11 != 0 {
            return Err(format!("VBT'de {name} bir HDMI çıkışı değil ({kind:#06x})"));
        }
        if levels[port].replace(child + LEVEL).is_some() {
            return Err(format!("VBT'de {name} birden çok"));
        }
        same(&format!("{name} seviyesi"), (original[child + LEVEL] & 0x1f).into(), MEASURED.into())?;
    }

    let digest = crate::edid::sha256_hex(&original[..size]).0;
    if digest != TABLE {
        return Err(format!("VBT ölçülen tablo değil (özet {})", &digest[..12]));
    }

    let mut table = original.to_vec();
    for (level, (_, name)) in levels.iter().zip(PORTS) {
        let level = level.ok_or_else(|| format!("VBT'de {name} yok"))?;
        // The three bits above are the output's highest data rate.
        table[level] = table[level] & 0xe0 | WANTED;
    }
    table[CHECKSUM] = table[CHECKSUM].wrapping_sub(sum(&table));
    Ok(table)
}
