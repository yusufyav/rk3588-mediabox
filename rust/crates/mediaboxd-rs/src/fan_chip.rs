//! The fan of a box whose Super I/O chip drives it: Intel, no device tree.
//!
//! The rule is [`crate::fan`]'s: this daemon never sets a duty. The chip has an
//! automatic mode that follows a temperature by itself, and a chosen curve is
//! written into it (`pwmN_auto_*`), so the fan goes on cooling whatever becomes
//! of this process. The mode is never taken out of automatic here.
//!
//! What the firmware had put in those registers is read and kept before the
//! first write, and choosing "BIOS eğrisi" puts exactly that back. Until
//! somebody chooses, a box runs [`FAN_CHIP_DEFAULT`]. The registers do not
//! outlive the power, so the curve is written again at each start; where it
//! cannot be, the firmware's is what is in the chip, and the page says why.
//!
//! The driver is the kernel's own `it87` where that knows this chip (Linux
//! 7.4), and the product's build of it elsewhere. `mediabox-fan-driver.service`
//! loads it, and may have to build it first under a new kernel. So it is waited
//! for, for a while, and where it does not come the page says what that unit
//! said. That unit puts the firmware's curve back when it stops; when it is
//! started again the kernel announces the chip, and the curve is written again.
//!
//! One register is two things: the chip keeps the start duty and the manual
//! duty at the same address, and the driver shows it as both `pwmN` and
//! `pwmN_auto_start`. Read in automatic mode it is the start duty: measured on
//! the EQ14, it stayed as written while the fan sped up under load. So the duty
//! shown is the curve's at the chip's own temperature, and is said to be; only
//! a reading above the start duty that was written would be taken for the duty
//! now.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::fan::{FanError, read_trimmed};
use crate::staged::{read_if_there, stage};
use mediabox_core::{
    FAN_CHIP_BACKEND, FAN_CHIP_DEFAULT, FAN_PWM_MAX, FanBoardFix, FanChip,
    FanChipCurve, FanCurve, FanProfile, FanStatus, fan_chip_resolve, fan_pwm_percent,
};
use mediabox_platform::observer::Uevents;
use serde_json::{Value, json};

/// A box whose fan is known: which chip, and which of its outputs the
/// processor's fan is on. The chip says neither, and the other outputs are
/// never written.
struct Board {
    vendor: &'static str,
    product: &'static str,
    chip: &'static str,
    fan: u32,
}

/// Measured on the EQ14 on 2026-12-27: fan2 turns, fan3 has nothing on it.
const BOARDS: &[Board] = &[Board { vendor: "AZW", product: "EQ", chip: "it8613", fan: 2 }];

/// The automatic mode, in `pwmN_enable`.
const AUTOMATIC: u32 = 2;

/// How long the driver is waited for after a start: a build under a new
/// kernel, with room to spare.
const DRIVER_WAIT: Duration = Duration::from_secs(15 * 60);

/// The driver answers from what it last read, or was last given, for 1.5 s
/// (`HZ + HZ / 2` in it87.c). Only after that does a reading say what the chip
/// took.
const DRIVER_CACHE: Duration = Duration::from_millis(1600);

/// Wait that out, once for each curve written: a second time only where the
/// first was not taken and the one before it goes back. A request is answered
/// on one of the runtime's own threads, which hands its other work on first.
fn outwait_cache() {
    use tokio::runtime::{Handle, RuntimeFlavor};
    let wait = || std::thread::sleep(DRIVER_CACHE);
    match Handle::try_current().map(|runtime| runtime.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(wait),
        _ => wait(),
    }
}

#[derive(Debug, Clone)]
pub struct ChipPaths {
    sys: PathBuf,
    /// What `mediabox-fan-driver.service` says of the driver.
    driver: PathBuf,
    state: PathBuf,
    boot_id: PathBuf,
    /// Why the start of this daemon left the chip without the curve it should
    /// have; none once it has one.
    failed: Arc<Mutex<Option<String>>>,
}

impl ChipPaths {
    /// On a box with no device tree whose fan is known; none on any other,
    /// where the fan is [`crate::fan`]'s to look for as it always was.
    pub fn system() -> Option<Self> {
        if Path::new("/proc/device-tree").exists() {
            return None;
        }
        let paths = Self::under("/");
        paths.board().is_some().then_some(paths)
    }

    pub fn under(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref();
        Self {
            sys: root.join("sys"),
            driver: root.join("run/mediabox-fan/driver"),
            state: root.join("var/lib/mediabox/fan-chip.json"),
            boot_id: root.join("proc/sys/kernel/random/boot_id"),
            failed: Arc::default(),
        }
    }

    fn board(&self) -> Option<&'static Board> {
        let word = |name: &str| read_trimmed(&self.sys.join("class/dmi/id").join(name));
        let (vendor, product) = (word("sys_vendor")?, word("product_name")?);
        BOARDS.iter().find(|board| board.vendor == vendor && board.product == product)
    }

    /// The chip's hwmon device, whatever number it was given.
    fn fan(&self) -> Option<Fan> {
        let board = self.board()?;
        let hwmon = fs::read_dir(self.sys.join("class/hwmon"))
            .ok()?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| read_trimmed(&path.join("name")).as_deref() == Some(board.chip))?;
        Some(Fan { hwmon, number: board.fan })
    }

    fn failed(&self) -> Option<String> {
        self.failed.lock().expect("fan reason mutex").clone()
    }

    fn set_failed(&self, why: Option<String>) {
        *self.failed.lock().expect("fan reason mutex") = why;
    }

    fn no_driver(&self) -> String {
        let why = read_trimmed(&self.driver)
            .filter(|why| !why.is_empty())
            .unwrap_or_else(|| "it87 sürücüsü yüklü değil".into());
        format!("{why}. Fan BIOS'un eğrisiyle çalışıyor")
    }
}

struct Fan {
    hwmon: PathBuf,
    number: u32,
}

/// The registers of one output, read together.
#[derive(Debug, Clone, Copy)]
struct Registers {
    mode: u32,
    curve: FanChipCurve,
}

impl Fan {
    fn number(&self, name: &str) -> Option<u32> {
        read_trimmed(&self.hwmon.join(name))?.parse().ok()
    }

    /// `off_c` and so on by the names the driver gives them, in the driver's
    /// units.
    fn attributes(&self, curve: &FanChipCurve) -> [(String, u32); 5] {
        let name = |what: &str| format!("pwm{}_auto_{what}", self.number);
        [
            (name("point1_temp"), curve.off_c * 1000),
            (name("point2_temp"), curve.start_c * 1000),
            (name("point3_temp"), curve.full_c * 1000),
            (name("slope"), curve.slope),
            (name("start"), curve.start_pwm),
        ]
    }

    /// The number of the temperature the chip follows. The product's `it87`
    /// gives the number, the kernel's own a bit for each (`show_pwm_temp_map`
    /// in both); only the product's has a version (`MODULE_VERSION`).
    fn channel(&self, sys: &Path) -> Option<u32> {
        let value = self.number(&format!("pwm{}_auto_channels_temp", self.number))?;
        let bits = !sys.join("module/it87/version").exists() && value.is_power_of_two();
        Some(if bits { value.trailing_zeros() + 1 } else { value })
    }

    fn read(&self) -> Option<Registers> {
        let auto = |what: &str| self.number(&format!("pwm{}_auto_{what}", self.number));
        Some(Registers {
            mode: self.number(&format!("pwm{}_enable", self.number))?,
            curve: FanChipCurve {
                off_c: auto("point1_temp")? / 1000,
                start_c: auto("point2_temp")? / 1000,
                full_c: auto("point3_temp")? / 1000,
                slope: auto("slope")?,
                start_pwm: auto("start")?,
            },
        })
    }

    /// The curve, and automatic mode if somebody has left it. Every mixture of
    /// two curves that are each allowed is full by the later of their full
    /// temperatures, so there is no order that is not safe. Where the fan may
    /// be off goes first towards a curve that never lets it be and last towards
    /// one that does: cut short, neither can be taken for a firmware's
    /// (`firmware_changed`). `mediabox-fan-driver` does the same.
    fn write(&self, curve: &FanChipCurve) -> io::Result<()> {
        let mut registers = self.attributes(curve);
        if curve.off_c > 0 {
            registers.rotate_left(1);
        }
        for (name, value) in registers {
            self.put(&name, value)?;
        }
        let enable = format!("pwm{}_enable", self.number);
        if self.number(&enable) != Some(AUTOMATIC) {
            self.put(&enable, AUTOMATIC)?;
        }
        outwait_cache();
        match self.read() {
            Some(now) if now.mode == AUTOMATIC && same(&now.curve, curve) => Ok(()),
            _ => Err(io::Error::other("çip yazılan eğriyi geri vermedi")),
        }
    }

    fn put(&self, name: &str, value: u32) -> io::Result<()> {
        OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(self.hwmon.join(name))
            .and_then(|mut file| file.write_all(value.to_string().as_bytes()))
            .map_err(|error| io::Error::new(error.kind(), format!("{name}: {error}")))
    }
}

/// Whether the registers hold `curve`. A start duty read higher than the one
/// written is the duty of the moment (see the module).
fn same(registers: &FanChipCurve, curve: &FanChipCurve) -> bool {
    registers.start_pwm >= curve.start_pwm
        && FanChipCurve { start_pwm: curve.start_pwm, ..*registers } == *curve
}

/// What is kept: the firmware's curve, and the one chosen.
#[derive(Debug, Clone, PartialEq)]
struct Kept {
    firmware: FanChipCurve,
    /// The boot `firmware` was last held against the chip in: once in each.
    boot_id: Option<String>,
    /// The start duty the firmware's curve was found with in that boot, where
    /// it was above `firmware`'s: a new firmware's, or a duty somebody left in
    /// the register. It is not known which, so `firmware` stays as it is, and
    /// in that boot no curve may ask for less.
    raised_start: Option<u32>,
    /// The one chosen, the default once it has been given; the firmware's own
    /// is [`FanProfile::Board`], without points. None: nobody has chosen.
    curve: Option<FanCurve>,
    /// The registers last written, or about to be. None: the chip has the
    /// firmware's, and nothing of the product's is there to be taken back.
    written: Option<FanChipCurve>,
}

impl Kept {
    /// The firmware's curve as it counts in this boot.
    fn this_boots(&self) -> FanChipCurve {
        let start_pwm = self.raised_start.map_or(self.firmware.start_pwm, |raised| raised.max(self.firmware.start_pwm));
        FanChipCurve { start_pwm, ..self.firmware }
    }
}

/// The kept state. The firmware's registers are under the driver's own names,
/// one to a line: `mediabox-fan-driver` puts them back from there, where
/// `written` is something and `raised_start` is not.
fn save(paths: &ChipPaths, fan: &Fan, kept: &Kept) -> io::Result<()> {
    if let Some(parent) = paths.state.parent() {
        fs::create_dir_all(parent)?;
    }
    let firmware: serde_json::Map<String, Value> = fan
        .attributes(&kept.firmware)
        .into_iter()
        .map(|(name, value)| (name, value.into()))
        .collect();
    let record = json!({
        "firmware": firmware,
        "boot_id": kept.boot_id,
        "raised_start": kept.raised_start,
        "curve": kept.curve,
        "written": kept.written,
    });
    stage(&paths.state, "next", 0o644, format!("{record:#}\n").as_bytes())?.replace()
}

/// None where nothing is kept yet. What is there and cannot be read is an
/// error: it is where the firmware's curve is. A curve in it that would not
/// cool (`FanChipCurve::unfit`) is not one: whoever writes looks at that.
fn load(paths: &ChipPaths, fan: &Fan) -> Result<Option<Kept>, FanError> {
    let broken = |why: String| {
        FanError::Write(format!("{} okunamadı: {why}", paths.state.display()))
    };
    let Some(bytes) = read_if_there(&paths.state).map_err(|error| broken(error.to_string()))? else {
        return Ok(None);
    };
    let value: Value = serde_json::from_slice(&bytes).map_err(|error| broken(error.to_string()))?;
    let register = |what: &str| {
        let name = format!("pwm{}_auto_{what}", fan.number);
        value["firmware"][&name]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| broken(format!("{name} yok")))
    };
    let boot_id = value["boot_id"].as_str().map(str::to_owned);
    // Of the boot it was found in, and no other.
    let raised_start = value["raised_start"]
        .as_u64()
        .and_then(|start| u32::try_from(start).ok())
        .filter(|_| boot_id == read_trimmed(&paths.boot_id));
    Ok(Some(Kept {
        firmware: FanChipCurve {
            off_c: register("point1_temp")? / 1000,
            start_c: register("point2_temp")? / 1000,
            full_c: register("point3_temp")? / 1000,
            slope: register("slope")?,
            start_pwm: register("start")?,
        },
        boot_id,
        raised_start,
        curve: serde_json::from_value(value["curve"].clone()).unwrap_or_default(),
        written: serde_json::from_value(value["written"].clone()).unwrap_or_default(),
    }))
}

/// Whether what is in the chip at the first look of a boot is a new curve of
/// the firmware's: something in it that neither its old one nor the one last
/// written had. In the place of a kept one that would not cool, any that would.
///
/// Never one that does not turn the fan off: the product's do not, whole or cut
/// short (`Fan::write`), and what is in the chip need not be what the record
/// names. A new firmware's that does not either is not told from those, and the
/// kept one stays.
fn firmware_changed(now: &FanChipCurve, kept: &Kept) -> bool {
    let known: Vec<&FanChipCurve> =
        std::iter::once(&kept.firmware).chain(kept.written.as_ref()).collect();
    let new = |field: fn(&FanChipCurve) -> u32| known.iter().all(|curve| field(curve) != field(now));
    now.off_c > 0
        && now.unfit().is_none()
        && (kept.firmware.unfit().is_some() || new(|c| c.off_c) || new(|c| c.start_c) || new(|c| c.full_c) || new(|c| c.slope))
}

/// Whether the chip holds the kept curve of the firmware's, whatever its start
/// duty.
fn holds_firmwares(now: &FanChipCurve, kept: &Kept) -> bool {
    FanChipCurve { start_pwm: kept.firmware.start_pwm, ..*now } == kept.firmware
}

/// The chip and what is kept of it, the firmware's curve read first where it
/// is not kept yet. Called with the writing lock held.
fn open(paths: &ChipPaths) -> Result<(Fan, Registers, Kept), FanError> {
    let fan = paths.fan().ok_or_else(|| FanError::Unavailable(paths.no_driver()))?;
    let now = fan
        .read()
        .ok_or_else(|| FanError::Unavailable("fan çipinin eğrisi okunamadı".into()))?;
    let boot_id = read_trimmed(&paths.boot_id);
    let unkept = |error: io::Error| FanError::Write(format!("BIOS eğrisi saklanamadı: {error}"));
    let kept = match load(paths, &fan)? {
        Some(mut kept) => {
            if kept.boot_id != boot_id {
                let raised = now.curve.start_pwm;
                if now.mode == AUTOMATIC && firmware_changed(&now.curve, &kept) {
                    eprintln!("mediaboxd.fan the firmware's curve has changed: {:?}", now.curve);
                    kept.firmware = now.curve;
                } else if now.mode == AUTOMATIC
                    && holds_firmwares(&now.curve, &kept)
                    && raised > kept.firmware.start_pwm
                {
                    eprintln!("mediaboxd.fan the firmware's curve starts at {raised} in this boot: no less is written");
                    kept.raised_start = Some(raised);
                }
                kept.boot_id = boot_id;
                save(paths, &fan, &kept).map_err(unkept)?;
            }
            kept
        }
        None => {
            if now.mode != AUTOMATIC {
                return Err(FanError::Unavailable(
                    "BIOS fanı otomatik kipte bırakmamış; eğrisi bilinmeden değiştirilmez".into(),
                ));
            }
            // One that would not cool is kept as what was found, and is never
            // put back (`set`); the product's curves can still be chosen.
            let kept = Kept { firmware: now.curve, boot_id, raised_start: None, curve: None, written: None };
            save(paths, &fan, &kept).map_err(unkept)?;
            eprintln!("mediaboxd.fan the firmware's curve is kept: {:?}", kept.firmware);
            kept
        }
    };
    Ok((fan, now, kept))
}

/// Give the chip a curve from now on; [`FanProfile::Board`] is the firmware's.
///
/// The record goes first: cut short between the two, the next start writes the
/// curve it names. Going back to the firmware's, `written` stays until the chip
/// has it, so that what is cut short there is finished too. If the chip does
/// not take the curve, both are as they were.
pub(crate) fn set(paths: &ChipPaths, curve: FanCurve) -> Result<FanStatus, FanError> {
    let (fan, now, kept) = open(paths)?;
    let firmwares = curve.profile == FanProfile::Board;
    let firmware = kept.this_boots();
    let registers = if firmwares {
        if let Some(why) = firmware.unfit() {
            return Err(FanError::Unavailable(format!("kayıttaki BIOS eğrisi geri yazılmaz: {why}")));
        }
        firmware
    } else {
        FanChipCurve::from_curve(&curve, &firmware).map_err(FanError::Chip)?
    };
    let mut next = Kept {
        written: if firmwares { kept.written } else { Some(registers) },
        curve: Some(curve),
        ..kept.clone()
    };
    let unsaved = |error: io::Error| FanError::Write(format!("fan eğrisi kaydedilemedi: {error}"));
    if next != kept {
        save(paths, &fan, &next).map_err(unsaved)?;
    }
    if now.mode != AUTOMATIC || !same(&now.curve, &registers) {
        if let Err(error) = fan.write(&registers) {
            // What was in force, by the record: a start duty read back may be
            // the moment's. What the chip had, where that is another curve or
            // the record's would not cool.
            let named = kept.written.unwrap_or(firmware);
            let by_record = named.unfit().is_none()
                && (same(&now.curve, &named) || now.curve.unfit().is_some());
            let undone = fan
                .write(if by_record { &named } else { &now.curve })
                .and_then(|()| save(paths, &fan, &kept));
            return Err(FanError::Write(match undone {
                Ok(()) => format!("{error}; önceki eğri sürüyor"),
                Err(undo) => format!(
                    "eğri fan çipine yazılamadı ({error}) ve önceki eğri geri konamadı ({undo})"
                ),
            }));
        }
        eprintln!("mediaboxd.fan curve written to the chip: {registers:?}");
    }
    if firmwares && next.written.take().is_some() {
        // Left as it was, the next start only writes the same again.
        if let Err(error) = save(paths, &fan, &next) {
            eprintln!("mediaboxd.fan the record still names the curve taken back: {error}");
        }
    }
    paths.set_failed(None);
    Ok(status(paths))
}

/// The start of the daemon: wait for the driver, keep the firmware's curve,
/// and write the chosen one, or the default where nobody has chosen. `locked`
/// runs a step with the writing lock held.
pub(crate) fn start(paths: &ChipPaths, locked: impl Fn(&dyn Fn())) {
    let step = Duration::from_secs(2);
    let mut waited = Duration::ZERO;
    while paths.fan().is_none() {
        if waited >= DRIVER_WAIT {
            eprintln!("mediaboxd.fan no driver for the fan's chip: {}", paths.no_driver());
            paths.set_failed(Some("fan sürücüsü 15 dakika içinde gelmedi".into()));
            return;
        }
        std::thread::sleep(step);
        waited += step;
    }
    locked(&|| put_back(paths));
}

/// Each time the kernel announces the chip again (its driver was taken out and
/// loaded, `mediabox-fan-driver.service` restarted), what [`start`] writes is
/// written again. Nothing is asked of the chip in between.
pub(crate) fn follow(paths: &ChipPaths, events: &Uevents, locked: impl Fn(&dyn Fn())) {
    let mut message = [0u8; 8192];
    loop {
        let announced = match events.next(&mut message) {
            Ok(length) => paths.fan().is_some_and(|fan| announces(&message[..length], &fan.hwmon)),
            // Messages were lost, and one of them may have been this.
            Err(error) if error.raw_os_error() == Some(libc::ENOBUFS) => paths.fan().is_some(),
            Err(error) => {
                eprintln!("mediaboxd.fan a driver loaded again will not be noticed: {error}");
                return;
            }
        };
        if announced {
            locked(&|| put_back(paths));
        }
    }
}

/// Whether a uevent says that `hwmon` has come.
fn announces(message: &[u8], hwmon: &Path) -> bool {
    let has = |wanted: &[u8]| message.split(|byte| *byte == 0).any(|field| field == wanted);
    let name = hwmon.file_name().unwrap_or_default().as_encoded_bytes();
    has(b"ACTION=add")
        && has(b"SUBSYSTEM=hwmon")
        && message
            .split(|byte| *byte == 0)
            .filter_map(|field| field.strip_prefix(b"DEVPATH="))
            .any(|path| path.rsplit(|byte| *byte == b'/').next() == Some(name))
}

/// The curve that was chosen, or the default, into the chip. Called with the
/// writing lock held.
fn put_back(paths: &ChipPaths) {
    let done = open(paths).and_then(|(_, _, kept)| match (kept.curve, kept.written) {
        // The firmware's, and it is what is there: nothing is written.
        (Some(curve), None) if curve.profile == FanProfile::Board => Ok(()),
        (Some(curve), _) => set(paths, curve).map(|_| ()),
        (None, _) => fan_chip_resolve(FAN_CHIP_DEFAULT, None)
            .map_err(FanError::Chip)
            .and_then(|curve| set(paths, curve))
            .map(|_| ()),
    });
    if let Err(error) = done {
        eprintln!("mediaboxd.fan the curve is not in the chip: {error}");
        paths.set_failed(Some(error.to_string()));
    }
}

/// The processor's own temperature.
fn cpu_c(paths: &ChipPaths) -> Option<f64> {
    fs::read_dir(paths.sys.join("class/thermal"))
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|zone| read_trimmed(&zone.join("type")).as_deref() == Some("x86_pkg_temp"))
        .and_then(|zone| read_trimmed(&zone.join("temp"))?.parse::<f64>().ok())
        .map(|milli| milli / 1000.0)
}

/// The fan as the chip is running it now. Writes nothing.
pub(crate) fn status(paths: &ChipPaths) -> FanStatus {
    let board = paths.board().map(|board| format!("{} {}", board.vendor, board.product));
    let cpu_c = cpu_c(paths);
    let without = |error: String| FanStatus {
        board: board.clone(),
        temperature_c: cpu_c,
        control_backend: FAN_CHIP_BACKEND.into(),
        error: Some(error),
        ..Default::default()
    };
    let Some(fan) = paths.fan() else {
        return without(paths.no_driver());
    };
    let Some(now) = fan.read() else {
        return without("fan çipinin eğrisi okunamadı".into());
    };
    let n = fan.number;
    let channel = fan.channel(&paths.sys).unwrap_or(0);
    let temperature_c = read_trimmed(&fan.hwmon.join(format!("temp{channel}_input")))
        .and_then(|milli| milli.parse::<f64>().ok())
        .map(|milli| milli / 1000.0);
    let (kept, unread) = match load(paths, &fan) {
        Ok(kept) => (kept, None),
        Err(error) => (None, Some(error.to_string())),
    };
    let written = kept.as_ref().and_then(|kept| kept.written);
    let firmware = kept.as_ref().map(Kept::this_boots);
    // The curve in the chip, by the one of the two it is.
    let running = [written, firmware]
        .into_iter()
        .flatten()
        .find(|curve| same(&now.curve, curve))
        .unwrap_or(now.curve);
    let configured = kept.and_then(|kept| kept.curve).map(|curve| match firmware {
        Some(firmware) if curve.profile == FanProfile::Board => firmware.as_curve(FanProfile::Board),
        _ => curve,
    });
    let is_configured = configured.as_ref().is_some_and(|configured| {
        let meant = if configured.profile == FanProfile::Board { firmware } else { written };
        meant == Some(running)
    });
    let curve = match &configured {
        Some(configured) if is_configured => configured.clone(),
        _ if firmware.is_none_or(|firmware| firmware == running) => running.as_curve(FanProfile::Board),
        _ => running.as_curve(FanProfile::Custom),
    };

    let raw = now.curve.start_pwm;
    let automatic = now.mode == AUTOMATIC;
    let (pwm, duty_from_curve) = match (automatic, temperature_c) {
        (true, Some(celsius)) if raw == running.start_pwm => (Some(running.duty_at(celsius)), true),
        (true, None) if raw == running.start_pwm => (None, true),
        (true, _) => (Some(raw), false),
        (false, _) if now.mode == 0 => (Some(FAN_PWM_MAX), false),
        (false, _) => (Some(raw), false),
    };
    let rpm_file = fan.hwmon.join(format!("fan{n}_input"));
    let rpm_available = rpm_file.is_file();
    let rpm: Option<u32> = read_trimmed(&rpm_file).and_then(|value| value.parse().ok());

    let mut warnings: Vec<String> = unread.into_iter().collect();
    if !automatic {
        warnings.push("fan otomatik kipte değil; çip sıcaklığı izlemiyor".into());
    }
    let failed = paths.failed();
    match &configured {
        Some(_) if is_configured => {}
        Some(_) => {
            let why = failed.map_or_else(String::new, |why| format!(": {why}"));
            warnings.push(format!("kaydedilen eğri fan çipinde değil{why}"));
        }
        None => warnings.extend(failed.map(|why| {
            format!("{} yazılamadı: {why}", FAN_CHIP_DEFAULT.label())
        })),
    }
    if rpm == Some(0) && pwm.is_some_and(|pwm| pwm > 0) {
        warnings.push("fan dönmüyor".into());
    }

    FanStatus {
        available: true,
        board,
        temperature_c,
        pwm,
        pwm_percent: pwm.map(fan_pwm_percent),
        pwm_enable: Some(now.mode),
        pwm_frequency_hz: fan.number(&format!("pwm{n}_freq")).map(f64::from),
        rpm_available,
        rpm,
        control_backend: FAN_CHIP_BACKEND.into(),
        curve: Some(curve),
        configured,
        board_fix: FanBoardFix::NotNeeded,
        boot_config_ready: true,
        warning: (!warnings.is_empty()).then(|| warnings.join("; ")),
        chip: Some(FanChip {
            running,
            firmware: firmware.unwrap_or(running),
            channel,
            cpu_c,
            duty_from_curve,
        }),
        ..Default::default()
    }
}
