//! When the panel rests: the settings, what the daemon says about them, and
//! what it tells the television's interface to draw.
//!
//! Two different things, and never one called the other. The screensaver is a
//! picture the interface draws over itself: the panel is as powered as ever.
//! Display sleep is the television itself in standby, asked over HDMI-CEC; an
//! output that cannot be put to sleep says so and is left alone.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The screensaver's waits, in minutes.
pub const SCREENSAVER_MINUTES: [u32; 5] = [5, 10, 15, 30, 60];
/// The display's, 0 being never.
pub const DISPLAY_SLEEP_MINUTES: [u32; 5] = [0, 15, 30, 60, 120];

pub const POWER_SETTINGS_SCHEMA: u32 = 1;

/// What the screensaver draws.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreensaverStyle {
    /// The time, dim, in another place every minute.
    #[default]
    Clock,
    /// Nothing at all.
    Black,
}

impl ScreensaverStyle {
    pub const ALL: [ScreensaverStyle; 2] = [ScreensaverStyle::Clock, ScreensaverStyle::Black];

    pub fn label(self) -> &'static str {
        match self {
            ScreensaverStyle::Clock => "Saat",
            ScreensaverStyle::Black => "Siyah ekran",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerSettings {
    pub schema: u32,
    pub screensaver: bool,
    pub screensaver_minutes: u32,
    pub screensaver_style: ScreensaverStyle,
    /// 0 is never.
    pub display_sleep_minutes: u32,
    /// Off, a film no longer keeps the display from going to sleep. Nothing
    /// is ever drawn over one that is playing, whatever this says.
    pub keep_on_while_playing: bool,
}

impl Default for PowerSettings {
    fn default() -> Self {
        Self {
            schema: POWER_SETTINGS_SCHEMA,
            screensaver: true,
            screensaver_minutes: 15,
            screensaver_style: ScreensaverStyle::Clock,
            display_sleep_minutes: 30,
            keep_on_while_playing: true,
        }
    }
}

/// One setting, changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerChange {
    Screensaver(bool),
    /// A wait; it also turns the screensaver on.
    ScreensaverMinutes(u32),
    ScreensaverStyle(ScreensaverStyle),
    DisplaySleepMinutes(u32),
    KeepOnWhilePlaying(bool),
}

impl PowerSettings {
    /// The settings with one of them changed, and the other wait moved when
    /// the two would contradict: the display does not go to sleep before the
    /// screensaver that comes first.
    pub fn with(mut self, change: PowerChange) -> Self {
        match change {
            PowerChange::Screensaver(on) => {
                self.screensaver = on;
                if on {
                    self.raise_sleep();
                }
            }
            PowerChange::ScreensaverMinutes(minutes) => {
                self.screensaver = true;
                self.screensaver_minutes = minutes;
                self.raise_sleep();
            }
            PowerChange::ScreensaverStyle(style) => self.screensaver_style = style,
            PowerChange::DisplaySleepMinutes(minutes) => {
                self.display_sleep_minutes = minutes;
                if !self.consistent() {
                    self.screensaver_minutes = SCREENSAVER_MINUTES
                        .into_iter()
                        .filter(|wait| *wait <= minutes)
                        .max()
                        .unwrap_or(SCREENSAVER_MINUTES[0]);
                }
            }
            PowerChange::KeepOnWhilePlaying(on) => self.keep_on_while_playing = on,
        }
        self
    }

    fn raise_sleep(&mut self) {
        if !self.consistent() {
            self.display_sleep_minutes = DISPLAY_SLEEP_MINUTES
                .into_iter()
                .filter(|wait| *wait >= self.screensaver_minutes)
                .min()
                .unwrap_or(0);
        }
    }

    fn consistent(&self) -> bool {
        !self.screensaver
            || self.display_sleep_minutes == 0
            || self.display_sleep_minutes >= self.screensaver_minutes
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if !SCREENSAVER_MINUTES.contains(&self.screensaver_minutes) {
            return Err("ekran koruyucu süresi 5, 10, 15, 30 ya da 60 dakika olabilir");
        }
        if !DISPLAY_SLEEP_MINUTES.contains(&self.display_sleep_minutes) {
            return Err("ekran uykusu kapalı, 15, 30, 60 ya da 120 dakika olabilir");
        }
        if !self.consistent() {
            return Err("ekran, ekran koruyucudan önce uykuya alınamaz");
        }
        Ok(())
    }

    /// The settings a file holds, field by field: one that is missing, of
    /// another version or not a value this build offers is the default's,
    /// and the rest are kept.
    pub fn read(value: &Value) -> Self {
        let base = Self::default();
        let flag = |name: &str, or: bool| value.get(name).and_then(Value::as_bool).unwrap_or(or);
        let wait = |name: &str, offered: &[u32], or: u32| {
            value
                .get(name)
                .and_then(Value::as_u64)
                .and_then(|minutes| u32::try_from(minutes).ok())
                .filter(|minutes| offered.contains(minutes))
                .unwrap_or(or)
        };
        let mut settings = Self {
            schema: POWER_SETTINGS_SCHEMA,
            screensaver: flag("screensaver", base.screensaver),
            screensaver_minutes: wait("screensaver_minutes", &SCREENSAVER_MINUTES, base.screensaver_minutes),
            screensaver_style: value
                .get("screensaver_style")
                .and_then(|style| serde_json::from_value(style.clone()).ok())
                .unwrap_or_default(),
            display_sleep_minutes: wait("display_sleep_minutes", &DISPLAY_SLEEP_MINUTES, base.display_sleep_minutes),
            keep_on_while_playing: flag("keep_on_while_playing", base.keep_on_while_playing),
        };
        settings.raise_sleep();
        settings
    }
}

/// "15 dakika", "1 saat"; 0 is "Kapalı".
pub fn minutes_label(minutes: u32) -> String {
    match minutes {
        0 => "Kapalı".into(),
        minutes if minutes % 60 == 0 => format!("{} saat", minutes / 60),
        minutes => format!("{minutes} dakika"),
    }
}

/// Where the panel stands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerState {
    /// Somebody is using the box.
    Active,
    /// Nobody is, and the waits are running.
    Idle,
    /// Something is playing: the waits are not running.
    Inhibited,
    Screensaver,
    DisplaySleep,
    /// What is on the panel could not be read. Treated as if it were playing.
    #[default]
    Unknown,
}

impl PowerState {
    pub fn label(self) -> &'static str {
        match self {
            PowerState::Active => "Kullanımda",
            PowerState::Idle => "Boşta",
            PowerState::Inhibited => "Oynatma sürüyor",
            PowerState::Screensaver => "Ekran koruyucu",
            PowerState::DisplaySleep => "Ekran uykuda",
            PowerState::Unknown => "Bilinmiyor, ekran açık kalır",
        }
    }
}

/// Whether the display can be put to sleep.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplaySleepSupport {
    /// It can, now.
    pub supported: bool,
    /// It can, once the television shows this box again.
    #[serde(default)]
    pub possible: bool,
    /// Why not; or, when it is supported, what keeps it from being used now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PowerStatus {
    pub settings: PowerSettings,
    pub state: PowerState,
    pub display_sleep: DisplaySleepSupport,
    /// The last time the display was asked to sleep or to wake and did not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Seconds without anybody using the box, while the waits are running.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_seconds: Option<u64>,
}

/// What the interface on the television draws over itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "power", rename_all = "snake_case")]
pub enum PowerEvent {
    /// Draw this. Nobody should have touched the interface for `after_ms`; if
    /// somebody has, it says so instead of covering itself. `asleep`: the
    /// display is too, and the cover stays until it is back.
    Cover {
        style: ScreensaverStyle,
        after_ms: u64,
        #[serde(default)]
        asleep: bool,
    },
    /// Draw the interface again.
    Uncover,
    /// The daemon's answer changed.
    Changed,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_defaults_are_the_products() {
        let settings = PowerSettings::default();
        assert!(settings.screensaver && settings.keep_on_while_playing);
        assert_eq!((settings.screensaver_minutes, settings.display_sleep_minutes), (15, 30));
        assert!(settings.validate().is_ok());
    }

    #[test]
    fn a_file_this_build_does_not_know_reads_as_the_defaults_field_by_field() {
        for odd in [json!(null), json!([]), json!("x"), json!({"schema": 9, "screensaver": "evet", "screensaver_minutes": -3})] {
            assert_eq!(PowerSettings::read(&odd), PowerSettings::default(), "{odd}");
        }
        let kept = PowerSettings::read(&json!({
            "screensaver": false, "screensaver_minutes": 7, "display_sleep_minutes": 120,
            "screensaver_style": "flying_toasters", "keep_on_while_playing": false,
        }));
        assert!(!kept.screensaver && !kept.keep_on_while_playing);
        assert_eq!((kept.screensaver_minutes, kept.display_sleep_minutes), (15, 120));
        assert_eq!(kept.screensaver_style, ScreensaverStyle::Clock);
        // A pair that contradicts itself comes out as one that does not.
        let pair = PowerSettings::read(&json!({"screensaver_minutes": 60, "display_sleep_minutes": 15}));
        assert_eq!((pair.screensaver_minutes, pair.display_sleep_minutes), (60, 60));
        let round = PowerSettings::read(&serde_json::to_value(kept).unwrap());
        assert_eq!(round, kept);
    }

    #[test]
    fn no_change_leaves_the_two_waits_contradicting_each_other() {
        for start in SCREENSAVER_MINUTES {
            for sleep in DISPLAY_SLEEP_MINUTES {
                let chosen = PowerSettings::default().with(PowerChange::ScreensaverMinutes(start));
                let slept = chosen.with(PowerChange::DisplaySleepMinutes(sleep));
                assert!(slept.validate().is_ok(), "{start} then {sleep}");
                assert_eq!(slept.display_sleep_minutes, sleep, "what was chosen is kept");
                let back = slept.with(PowerChange::ScreensaverMinutes(start));
                assert!(back.validate().is_ok());
                assert_eq!(back.screensaver_minutes, start);
                let off = PowerSettings { screensaver_minutes: 60, ..PowerSettings::default() }
                    .with(PowerChange::Screensaver(false))
                    .with(PowerChange::DisplaySleepMinutes(sleep));
                assert_eq!(off.screensaver_minutes, 60, "off, it contradicts nothing");
                assert!(off.with(PowerChange::Screensaver(true)).validate().is_ok());
            }
        }
        assert!(PowerSettings { screensaver_minutes: 60, ..PowerSettings::default() }.validate().is_err());
    }
}
