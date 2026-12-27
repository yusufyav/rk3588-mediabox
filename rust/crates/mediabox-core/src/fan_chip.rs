//! The curve a Super I/O chip runs by itself, and what of a [`FanCurve`] it can
//! be given.
//!
//! An Intel box has no device tree and no `pwm-fan`: its fan hangs on an ITE
//! chip whose automatic mode follows a temperature with no software at all.
//! That mode is five numbers, not a list of points: off below one temperature,
//! a start duty from a second one, a straight rise of so many eighths of a PWM
//! step per degree, and full duty from a third. So a curve here is two points,
//! where the fan's rise begins and where it is full, and the line between them.
//! Anything else is refused with the reason rather than approximated.
//!
//! What is safe is measured against the one curve known to be right for the
//! box: its firmware's. A curve that anywhere asks for less than the firmware
//! would is refused. That holds whatever the chip's sensor is fastened to,
//! since both curves are read against the same one.

use crate::{FAN_PWM_MAX, FAN_PWM_MIN_RUNNING, FAN_TEMP_MAX_C, FanCurve, FanPoint, FanProfile};
use serde::{Deserialize, Serialize};

/// [`crate::FanStatus::control_backend`] where the chip drives the fan.
pub const FAN_CHIP_BACKEND: &str = "it8613-auto";

/// The steepest rise the chip holds, in eighths of a PWM step per degree.
pub const FAN_CHIP_SLOPE_MAX: u32 = 127;

/// The latest a curve that is not the product's own may be full, °C: past the
/// EQ14's firmware (90), short of where the processor holds itself back (105).
pub const FAN_CHIP_FULL_MAX_C: u32 = 95;

/// The latest such a curve may leave the fan off, °C: where the product's
/// "Serin" is already full. The EQ14's firmware stops it below 35, and the
/// product's own curves never do.
pub const FAN_CHIP_OFF_MAX_C: u32 = 60;

/// The chip's automatic mode, as its registers hold it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanChipCurve {
    /// Below this the fan is off (`auto_point1_temp`), °C.
    pub off_c: u32,
    /// The rise begins here (`auto_point2_temp`), °C.
    pub start_c: u32,
    /// Full duty from here on (`auto_point3_temp`), °C.
    pub full_c: u32,
    /// The duty the rise begins at (`auto_start`), 0..=255.
    pub start_pwm: u32,
    /// Eighths of a PWM step per degree (`auto_slope`).
    pub slope: u32,
}

/// Why the chip is not given a curve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FanChipError {
    PointCount(usize),
    Preset(FanProfile),
    MissingPoints,
    Temperatures,
    NotFull,
    Stalls { pwm: u32 },
    TooSteep { degrees: u32 },
    BelowFirmware { celsius: u32, pwm: u32, firmware: u32 },
}

impl std::fmt::Display for FanChipError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let percent = |pwm: u32| (pwm * 100 + FAN_PWM_MAX / 2) / FAN_PWM_MAX;
        match *self {
            Self::PointCount(count) => write!(
                f,
                "bu kutunun fan çipi iki noktalı eğri çalıştırır (başlangıç ve tam güç), {count} geldi"
            ),
            Self::Preset(_) => write!(
                f,
                "bu kutunun hazır eğrileri Dengeli ve Serin'dir, noktaları sabittir; \
                 başka noktaları özel eğri olarak gönderin"
            ),
            Self::MissingPoints => write!(f, "özel eğri için nokta gönderilmedi"),
            Self::Temperatures => write!(
                f,
                "tam güç sıcaklığı başlangıçtan yüksek ve en fazla {FAN_TEMP_MAX_C} °C olmalı"
            ),
            Self::NotFull => write!(f, "son nokta tam güç (%100) olmalı"),
            Self::Stalls { pwm } => write!(
                f,
                "%{} fanı durdurabilir; en az %{} olmalı",
                percent(pwm),
                percent(FAN_PWM_MIN_RUNNING)
            ),
            Self::TooSteep { degrees } => write!(
                f,
                "eğri çok dik: başlangıç ile tam güç arasında en az {degrees} °C olmalı"
            ),
            Self::BelowFirmware { celsius, pwm, firmware } => write!(
                f,
                "BIOS eğrisinden zayıf: {celsius} °C'de PWM {pwm}, BIOS'unki {firmware}"
            ),
        }
    }
}

impl std::error::Error for FanChipError {}

impl FanChipCurve {
    /// Why this is no curve to cool a processor by, wherever it was read:
    /// `None` for one that may be written to the chip. `mediabox-fan-driver`
    /// (`cools`) holds the kept firmware's to the same.
    pub fn unfit(&self) -> Option<String> {
        if self.off_c > self.start_c || self.start_c >= self.full_c {
            return Some(format!("sıcaklıkları sırasız ({}/{}/{} °C)", self.off_c, self.start_c, self.full_c));
        }
        if self.off_c > FAN_CHIP_OFF_MAX_C {
            return Some(format!("fan {} °C'ye kadar kapalı, en çok {FAN_CHIP_OFF_MAX_C} °C olmalı", self.off_c));
        }
        // By where every curve chosen here is full (`from_curve`).
        if self.start_c > FAN_TEMP_MAX_C {
            return Some(format!("hızlanma {} °C'de başlıyor, en geç {FAN_TEMP_MAX_C} °C olmalı", self.start_c));
        }
        if self.full_c > FAN_CHIP_FULL_MAX_C {
            return Some(format!("tam güç {} °C'de, en geç {FAN_CHIP_FULL_MAX_C} °C olmalı", self.full_c));
        }
        if !(FAN_PWM_MIN_RUNNING..=FAN_PWM_MAX).contains(&self.start_pwm) {
            return Some(format!(
                "başlangıç gücü {}/{FAN_PWM_MAX}, en az {FAN_PWM_MIN_RUNNING} olmalı",
                self.start_pwm
            ));
        }
        // One that starts full has nowhere to rise to.
        if self.slope > FAN_CHIP_SLOPE_MAX || (self.slope == 0 && self.start_pwm < FAN_PWM_MAX) {
            return Some(format!("eğimi {}, 1 ile {FAN_CHIP_SLOPE_MAX} arasında olmalı", self.slope));
        }
        None
    }

    /// The duty the chip gives at a temperature.
    pub fn duty_at(&self, celsius: f64) -> u32 {
        if celsius >= f64::from(self.full_c) {
            return FAN_PWM_MAX;
        }
        if celsius < f64::from(self.off_c) {
            return 0;
        }
        let above = (celsius - f64::from(self.start_c)).max(0.0);
        let pwm = f64::from(self.start_pwm) + above * f64::from(self.slope) / 8.0;
        (pwm as u32).min(FAN_PWM_MAX)
    }

    /// A curve as the chip is given it, if it can run it and `firmware`'s own
    /// is nowhere above it. A firmware's that is [`Self::unfit`] says nothing
    /// of what is safe, and is not held against it: the other rules stand.
    ///
    /// The rise is rounded up to the chip's step, so the fan is never given
    /// less than the line drawn. It is never told to stop: "off" is put at
    /// 0 °C, and below the first point the start duty holds.
    pub fn from_curve(curve: &FanCurve, firmware: &Self) -> Result<Self, FanChipError> {
        let &[start, full] = curve.points.as_slice() else {
            return Err(FanChipError::PointCount(curve.points.len()));
        };
        if full.temperature_c > FAN_TEMP_MAX_C || full.temperature_c <= start.temperature_c {
            return Err(FanChipError::Temperatures);
        }
        if full.pwm != FAN_PWM_MAX || start.pwm > FAN_PWM_MAX {
            return Err(FanChipError::NotFull);
        }
        if start.pwm < FAN_PWM_MIN_RUNNING {
            return Err(FanChipError::Stalls { pwm: start.pwm });
        }
        let rise = (FAN_PWM_MAX - start.pwm) * 8;
        let slope = rise.div_ceil(full.temperature_c - start.temperature_c);
        if slope > FAN_CHIP_SLOPE_MAX {
            return Err(FanChipError::TooSteep {
                degrees: rise.div_ceil(FAN_CHIP_SLOPE_MAX),
            });
        }
        let chip = Self {
            off_c: 0,
            start_c: start.temperature_c,
            full_c: full.temperature_c,
            start_pwm: start.pwm,
            slope,
        };
        if firmware.unfit().is_some() {
            return Ok(chip);
        }
        // Named by where it is furthest below.
        let below = (0..=full.temperature_c)
            .map(|celsius| {
                let at = f64::from(celsius);
                (celsius, chip.duty_at(at), firmware.duty_at(at))
            })
            .filter(|(_, pwm, least)| pwm < least)
            .max_by_key(|(_, pwm, least)| least - pwm);
        match below {
            Some((celsius, pwm, firmware)) => {
                Err(FanChipError::BelowFirmware { celsius, pwm, firmware })
            }
            None => Ok(chip),
        }
    }

    /// The registers as points to draw and list: where the rise begins and
    /// where the fan is full, and between them the last degree before it when
    /// the rise has not got there by then -- a firmware's curve jumps.
    pub fn as_curve(&self, profile: FanProfile) -> FanCurve {
        let mut points = vec![FanPoint::new(self.start_c, self.start_pwm)];
        let before = self.full_c.saturating_sub(1);
        let reached = f64::from(self.start_pwm)
            + f64::from(self.full_c.saturating_sub(self.start_c) * self.slope) / 8.0;
        if reached < f64::from(FAN_PWM_MAX) && before > self.start_c {
            points.push(FanPoint::new(before, self.duty_at(f64::from(before))));
        }
        points.push(FanPoint::new(self.full_c, FAN_PWM_MAX));
        FanCurve { profile, points }
    }

    /// The curve as a graph draws it, from 0 °C to `until`.
    pub fn polyline(&self, until: f64) -> Vec<(f64, f64)> {
        let start = f64::from(self.start_pwm);
        let off = f64::from(self.off_c);
        let mut corners = Vec::new();
        if self.off_c > 0 {
            corners.extend([(0.0, 0.0), (off, 0.0)]);
        }
        corners.push((off, start));
        corners.extend(
            self.as_curve(FanProfile::Custom)
                .points
                .iter()
                .map(|point| (f64::from(point.temperature_c), f64::from(point.pwm))),
        );
        corners.push((until, f64::from(FAN_PWM_MAX)));
        corners.dedup();
        corners
    }
}

/// The ready-made curves of a box whose chip drives the fan. Full at the
/// temperatures the RK3588's are, and from the duty and the temperature this
/// box's firmware starts its own rise at, or below it.
pub fn fan_chip_preset(profile: FanProfile) -> Option<FanCurve> {
    let full_c = match profile {
        FanProfile::Balanced => 70,
        FanProfile::Cool => 60,
        FanProfile::Custom | FanProfile::Board => return None,
    };
    Some(FanCurve {
        profile,
        points: vec![
            FanPoint::new(40, FAN_PWM_MIN_RUNNING),
            FanPoint::new(full_c, FAN_PWM_MAX),
        ],
    })
}

/// What such a box runs until somebody chooses, and what "Varsayılana dön"
/// goes back to. The firmware's own curve is another choice,
/// [`FanProfile::Board`].
pub const FAN_CHIP_DEFAULT: FanProfile = FanProfile::Balanced;

/// What a `fan_curve_set` asks of such a box. As [`FanCurve::resolve`]: a
/// preset is named, and points sent with it have to be its own. Whether the
/// chip can run the curve is [`FanChipCurve::from_curve`]'s to say. The
/// firmware's curve is named too, and has no points here: they are in the
/// record the daemon keeps.
pub fn fan_chip_resolve(
    profile: FanProfile,
    points: Option<Vec<FanPoint>>,
) -> Result<FanCurve, FanChipError> {
    match (fan_chip_preset(profile), points) {
        (Some(preset), None) => Ok(preset),
        (Some(preset), Some(points)) if points == preset.points => Ok(preset),
        (None, None) if profile == FanProfile::Board => Ok(FanCurve { profile, points: Vec::new() }),
        (None, Some(points)) if profile == FanProfile::Custom => Ok(FanCurve { profile, points }),
        (None, None) if profile == FanProfile::Custom => Err(FanChipError::MissingPoints),
        _ => Err(FanChipError::Preset(profile)),
    }
}

/// What a box whose chip drives the fan says beside [`crate::FanStatus`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FanChip {
    /// The curve in the chip's registers now.
    pub running: FanChipCurve,
    /// The firmware's own, kept from before anything was written.
    pub firmware: FanChipCurve,
    /// Which of the chip's temperatures the fan follows. The one
    /// `temperature_c` is.
    pub channel: u32,
    /// The processor's own sensor, to hold it against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_c: Option<f64>,
    /// `pwm` is the curve's duty at `temperature_c`, not a reading: in
    /// automatic mode the chip gives back the start duty.
    pub duty_from_curve: bool,
}
