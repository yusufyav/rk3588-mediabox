//! Which mode a film goes up at, over kinds of displays and of films, and
//! what is left when the driver does not take its frame.
//!
//! No rule of a driver's is known here, and none is claimed: the ones below
//! are made up, to refuse. What a real one refuses is asked of it
//! (`mediabox-tv`, `SplitDisplay::film_mode`).

use mediabox_core::{Cadence, FilmModes, OutputModeOffer, OutputOffer, OutputSetting, ResolutionChoice};
use mediabox_platform::output::offer;
use mediabox_platform::source::{I915, RK3588_VENDOR_61};
use mediabox_platform::video::{SourceCaps, Timing};

/// An EDID that declares an HDMI input: how fast it is, up to 340 MHz in the
/// HDMI block and above it in the forum's, and whether it takes HDR10.
fn edid(max_mhz: u32, hdr: bool) -> Vec<u8> {
    let mut base = vec![0u8; 128];
    base[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
    base[8..10].copy_from_slice(&[0x35, 0x54]);
    base[18..21].copy_from_slice(&[1, 3, 0x80]);
    base[126] = 1;
    let mut blocks = vec![0x67, 0x03, 0x0c, 0x00, 0x10, 0x00, if hdr { 0x38 } else { 0 }, (max_mhz.min(340) / 5) as u8];
    if max_mhz > 340 {
        blocks.extend([0x67, 0xd8, 0x5d, 0xc4, 0x01, (max_mhz / 5) as u8, 0x80, 0x00]);
    }
    if hdr {
        // Colorimetry: BT.2020. HDR static metadata: PQ, type 1.
        blocks.extend([0xe3, 0x05, 0xe0, 0x01, 0xe6, 0x06, 0x07, 0x01, 0x60, 0x5a, 0x33]);
    }
    let mut extension = vec![0u8; 128];
    extension[..4].copy_from_slice(&[2, 3, 4 + blocks.len() as u8, 0x70]);
    extension[4..4 + blocks.len()].copy_from_slice(&blocks);
    for block in [&mut base, &mut extension] {
        block[127] = block[..127].iter().fold(0u8, |sum, byte| sum.wrapping_sub(*byte));
    }
    [base, extension].concat()
}

/// width, height, clock kHz, htotal, vtotal; the first is the preferred one.
type Modes = &'static [(u16, u16, u32, u16, u16)];

const UHD_60: Modes = &[
    (3840, 2160, 594_000, 4400, 2250),
    (3840, 2160, 593_407, 4400, 2250),
    (3840, 2160, 594_000, 5280, 2250),
];
const UHD_30: Modes = &[
    (3840, 2160, 297_000, 4400, 2250),
    (3840, 2160, 296_703, 4400, 2250),
    (3840, 2160, 297_000, 5280, 2250),
    (3840, 2160, 297_000, 5500, 2250),
    (3840, 2160, 296_703, 5500, 2250),
];
const HD: Modes = &[
    (1920, 1080, 148_500, 2200, 1125),
    (1920, 1080, 148_352, 2200, 1125),
    (1920, 1080, 148_500, 2640, 1125),
    (1280, 720, 74_250, 1650, 750),
    (1280, 720, 74_250, 1980, 750),
];
const HD_24: Modes = &[(1920, 1080, 74_250, 2750, 1125), (1920, 1080, 74_176, 2750, 1125)];
/// A 2560x1440 monitor of 144 Hz: its EDID's timings, and the 1000/1001 ones
/// the kernel adds to the CTA-861 codes.
const QHD_144: Modes = &[
    (2560, 1440, 583_600, 2720, 1490),
    (2560, 1440, 497_750, 2720, 1525),
    (2560, 1440, 304_250, 2720, 1492),
    (2560, 1440, 241_500, 2720, 1481),
    (2560, 1080, 198_000, 3000, 1100),
    (1920, 1200, 193_250, 2592, 1245),
    (1920, 1080, 297_000, 2200, 1125),
    (1920, 1080, 296_703, 2200, 1125),
    (1920, 1080, 297_000, 2640, 1125),
    (1920, 1080, 148_500, 2200, 1125),
    (1920, 1080, 148_352, 2200, 1125),
    (1600, 900, 108_000, 1800, 1000),
    (1280, 720, 74_250, 1650, 750),
];
const WIDE: Modes = &[
    (3440, 1440, 543_500, 3600, 1510),
    (3440, 1440, 319_750, 3520, 1481),
    (2560, 1080, 198_000, 3000, 1100),
    (1920, 1080, 148_500, 2200, 1125),
];

fn display(max_mhz: u32, hdr: bool, lists: &[Modes], source: &SourceCaps) -> OutputOffer {
    let timings: Vec<Timing> = lists
        .iter()
        .flat_map(|list| list.iter())
        .enumerate()
        .map(|(at, &(width, height, clock, htotal, vtotal))| Timing::new(width, height, clock, htotal, vtotal, false, at == 0))
        .collect();
    offer(&timings, &edid(max_mhz, hdr), "HDMI-A-1", None, source).expect("a whole EDID")
}

#[derive(Clone, Copy)]
struct Film {
    size: (u32, u32),
    fps: f64,
    hdr: bool,
}

/// A made-up driver: whether it takes the film's frame at a mode.
type Driver = fn(Film, &OutputModeOffer) -> bool;

fn anything(_: Film, _: &OutputModeOffer) -> bool {
    true
}

/// How many times smaller the frame is made, in thousandths.
fn smaller(film: Film, mode: &OutputModeOffer) -> u32 {
    (film.size.0 * 1000 / u32::from(mode.width)).max(film.size.1 * 1000 / u32::from(mode.height))
}

/// Not to half its size or less.
fn not_by_half(film: Film, mode: &OutputModeOffer) -> bool {
    smaller(film, mode) < 2000
}

/// Nor made smaller at all at a pixel clock above 300 MHz.
fn nor_fast(film: Film, mode: &OutputModeOffer) -> bool {
    not_by_half(film, mode) && (smaller(film, mode) <= 1000 || mode.pixel_clock_khz <= 300_000)
}

fn list(display: &OutputOffer, setting: &OutputSetting, film: Film) -> Vec<String> {
    let cadence = Cadence::from_fps(film.fps).unwrap();
    // As the daemon matches it (`mediaboxd-rs`, `Output::match_film`).
    let first = if film.hdr { display.hdr_content_mode(setting, Some(cadence)) } else { display.content_mode(setting, cadence) }
        .map(|found| found.timing_key)
        .or_else(|| Some(display.select(setting).filter(|_| !film.hdr)?.timing_key));
    let Some(first) = first else { return Vec::new() };
    display.film_modes(setting, first, cadence, film.hdr).into_iter().map(|mode| mode.label).collect()
}

fn goes_to(display: &OutputOffer, film: Film, driver: Driver) -> String {
    let labels = list(display, &OutputSetting::default(), film);
    let keys = labels.iter().map(|label| display.mode(label).unwrap().timing_key).collect();
    FilmModes::new(keys)
        .pick(|key| driver(film, display.mode_by_key(key).unwrap()))
        .map_or("-".into(), |key| display.mode_by_key(key).unwrap().label.clone())
}

const P010: (u32, u32) = (3840, 2160);
const P010_WIDE: (u32, u32) = (3840, 1600);
const NV12: (u32, u32) = (1920, 1080);

#[test]
fn every_kind_of_display_shows_every_kind_of_film_where_its_driver_takes_it() {
    let i915 = &I915.caps;
    let displays = [
        ("4K60 HDR", display(600, true, &[UHD_60, UHD_30, HD, HD_24], i915)),
        ("4K30 HDR", display(300, true, &[UHD_30, HD, HD_24], i915)),
        ("1080p60 SDR", display(165, false, &[HD], i915)),
        ("1440p144 HDR", display(600, true, &[QHD_144], i915)),
        ("21:9 HDR", display(600, true, &[WIDE], i915)),
    ];
    let films = [("3840x2160 HDR", P010, true), ("3840x1600 HDR", P010_WIDE, true), ("3840x2160 SDR", P010, false), ("1920x1080 SDR", NV12, false)];
    let mut table = String::new();
    for (name, display) in &displays {
        for (what, size, hdr) in films {
            for fps in [23.976, 24.0, 25.0, 50.0, 60.0] {
                let film = Film { size, fps, hdr };
                let [any, half, fast] = [anything as Driver, not_by_half, nor_fast].map(|driver| goes_to(display, film, driver));
                table += &format!("{name} | {what} {fps} | {any} | {half} | {fast}\n");
            }
        }
    }
    assert_eq!(table, include_str!("film_modes.txt"), "\n{table}");
}

#[test]
fn the_match_then_the_displays_size_nearly_fitting_then_what_fits_then_the_nearest() {
    let monitor = display(600, true, &[QHD_144], &I915.caps);
    let auto = OutputSetting::default();
    let film = Film { size: P010_WIDE, fps: 24.0, hdr: true };
    assert_eq!(
        list(&monitor, &auto, film),
        [
            "1920x1080p120", "2560x1440p59.95", "1920x1080p60",
            "2560x1440p74.97",
            "1920x1080p59.94", "1920x1080p100", "1920x1080p119.88",
            "1600x900p60", "1280x720p60",
        ],
        "2560x1440 does not carry HDR above 75 Hz"
    );
    let ntsc = list(&monitor, &auto, Film { fps: 23.976, ..film });
    assert_eq!(ntsc[..3], ["1920x1080p119.88", "2560x1440p59.95", "1920x1080p59.94"]);
    // A size chosen by hand is left only where nothing up to it takes the film.
    let chosen = OutputSetting { resolution: ResolutionChoice::Timing { key: monitor.mode("1920x1080p60").unwrap().timing_key }, ..auto };
    let modes = list(&monitor, &chosen, film);
    let larger = modes.iter().position(|label| label.starts_with("2560x1440")).unwrap();
    assert!(modes[..larger].iter().any(|label| label == "1280x720p60"));
    // One that would leave frames out comes after every other.
    let television = display(600, true, &[UHD_60, UHD_30, HD, HD_24], &I915.caps);
    let modes = list(&television, &OutputSetting::default(), Film { size: P010, fps: 60.0, hdr: false });
    let at = |label: &str| modes.iter().position(|mode| mode == label).unwrap();
    assert_eq!(modes[0], "3840x2160p60");
    assert!(at("3840x2160p50") > at("1280x720p60"));
}

#[test]
fn a_source_whose_driver_is_not_asked_has_no_list() {
    let plus = display(600, true, &[UHD_60, UHD_30, HD], &RK3588_VENDOR_61.caps);
    for hdr in [true, false] {
        let first = plus.mode("3840x2160p24").unwrap().timing_key;
        assert!(plus.film_modes(&OutputSetting::default(), first, Cadence::from_fps(24.0).unwrap(), hdr).is_empty());
    }
}
