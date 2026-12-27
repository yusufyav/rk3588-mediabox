use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use mediabox_core::{
    ColorFormat, ColorMode, FanPoint, FanProfile, OutputStatus, Request, ResolutionChoice, Response,
    Surface,
};
use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

#[derive(Debug, Parser)]
#[command(version, about = "MediaBox yerel yönetim aracı")]
struct Args {
    #[arg(long, default_value = "/run/mediabox/mediaboxd.sock")]
    socket: PathBuf,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    Status,
    System,
    /// CPU, memory, storage, temperature, DRM, network and encoder state.
    Diagnostics,
    Kodi {
        #[command(subcommand)]
        command: KodiCommand,
    },
    Cec {
        #[command(subcommand)]
        command: CecCommand,
    },
    /// When the panel rests: the screensaver, the display's sleep and why not
    Power {
        #[command(subcommand)]
        command: PowerCommand,
    },
    Media {
        #[command(subcommand)]
        command: MediaCommand,
    },
    Input {
        #[command(subcommand)]
        command: InputCommand,
    },
    /// Which process owns the television.
    Surface {
        #[command(subcommand)]
        command: SurfaceCommand,
    },
    /// Which product owns the television, including after a reboot
    DisplayOwner {
        #[command(subcommand)]
        command: DisplayOwnerCommand,
    },
    /// The display's modes and colour modes, and the one it is driven at
    Display {
        #[command(subcommand)]
        command: DisplayCommand,
    },
    /// The fan as the kernel runs it, and its curve for the next boot
    Fan {
        #[command(subcommand)]
        command: FanCommand,
    },
    /// The wired ports, and an address written by hand on trial
    Ethernet {
        #[command(subcommand)]
        command: EthernetCommand,
    },
    /// Sound: the device, the form, Dolby Digital transcoding and the volume
    Audio {
        #[command(subcommand)]
        command: AudioCommand,
    },
}

#[derive(Debug, Subcommand)]
enum AudioCommand {
    /// Every device, what its receiver declares, the setting and what is playing
    Status,
    /// `auto` (the picture's display) or a device id from the status
    Device { id: String },
    /// `auto`, `pcm` or `passthrough`
    Mode {
        #[arg(value_parser = ["auto", "pcm", "passthrough"])]
        mode: String,
    },
    /// The formats passed through, by hand: `ac3,eac3` (sets passthrough)
    Formats { list: String },
    /// Dolby Digital transcoding of multichannel sound: `on` or `off`
    Transcode {
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// `40` sets it, `+5` and `-5` step it
    #[command(allow_hyphen_values = true)]
    Volume { level: String },
    /// `on`, `off` or `toggle`
    Mute {
        #[arg(value_parser = ["on", "off", "toggle"])]
        state: String,
    },
}

#[derive(Debug, Subcommand)]
enum EthernetCommand {
    /// Every wired port, what it has, what it is set to, and a change waiting
    Status,
    /// Put an address on a port on trial; it is taken back unless kept
    Set {
        /// The port, as `status` names it
        interface: String,
        /// `dhcp`, or an address with its prefix: `192.168.2.80/24`
        #[arg(value_parser = parse_ethernet)]
        address: EthernetAddress,
        /// The default route's gateway, with an address
        #[arg(long)]
        gateway: Option<std::net::Ipv4Addr>,
        /// A name server, with an address; may be given twice
        #[arg(long)]
        dns: Vec<std::net::Ipv4Addr>,
    },
    /// Keep the address on trial
    Keep,
    /// Take the address on trial back now
    Revert,
}

#[derive(Debug, Clone)]
enum EthernetAddress {
    Dhcp,
    Fixed(std::net::Ipv4Addr, u8),
}

fn parse_ethernet(text: &str) -> Result<EthernetAddress, String> {
    if text.eq_ignore_ascii_case("dhcp") {
        return Ok(EthernetAddress::Dhcp);
    }
    let (address, prefix) = text
        .split_once('/')
        .ok_or("`dhcp` ya da `192.168.2.80/24` biçiminde olmalı")?;
    Ok(EthernetAddress::Fixed(
        address.parse().map_err(|_| format!("{address} bir IPv4 adresi değil"))?,
        prefix.parse().map_err(|_| format!("{prefix} bir ağ öneki değil"))?,
    ))
}

#[derive(Debug, Subcommand)]
enum FanCommand {
    /// SoC temperature, PWM duty and carrier, and the curve
    Status,
    /// Save a curve for the next boot. `custom` takes 2-10 --point T:PWM
    Set {
        #[arg(value_enum)]
        profile: FanProfileArg,
        /// One point of a custom curve, e.g. --point 50:50
        #[arg(long = "point", value_parser = parse_fan_point)]
        points: Vec<FanPoint>,
    },
    /// Go back to the product's default curve from the next boot on
    Reset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum FanProfileArg {
    Balanced,
    Cool,
    Custom,
    /// Not a value on the command line but where a chip drives the fan
    /// (`arguments`).
    #[value(skip)]
    Bios,
}

impl From<FanProfileArg> for FanProfile {
    fn from(value: FanProfileArg) -> Self {
        match value {
            FanProfileArg::Balanced => FanProfile::Balanced,
            FanProfileArg::Cool => FanProfile::Cool,
            FanProfileArg::Custom => FanProfile::Custom,
            FanProfileArg::Bios => FanProfile::Board,
        }
    }
}

/// `T:PWM`, both whole numbers. Whether the point is safe is the daemon's
/// question, not this parser's.
fn parse_fan_point(text: &str) -> Result<FanPoint, String> {
    let (temperature, pwm) = text
        .split_once(':')
        .ok_or_else(|| format!("'{text}': SICAKLIK:PWM bekleniyor"))?;
    Ok(FanPoint::new(
        temperature
            .trim()
            .parse()
            .map_err(|_| format!("'{temperature}' sayı değil"))?,
        pwm.trim()
            .parse()
            .map_err(|_| format!("'{pwm}' sayı değil"))?,
    ))
}

#[derive(Debug, Subcommand)]
enum DisplayCommand {
    /// What is on the wire, what was chosen, and a change waiting to be kept
    Status,
    /// Every mode the display lists and what can be sent at each; with a mode,
    /// every colour cell there and why a refused one is refused
    Modes {
        /// `3840x2160p30`, as the list prints it
        mode: Option<String>,
    },
    /// Put a mode on the wire on trial; it is taken back unless kept
    Set {
        /// `auto`, `3840x2160@30`, or a label from the list (`3840x2160p29.97`)
        #[arg(value_parser = parse_mode_name)]
        mode: ModeName,
        /// A colour mode at that mode; left out, `Auto`
        #[arg(long, value_enum)]
        color: Option<ColorFormatArg>,
        /// Bits per component, with --color
        #[arg(long, default_value_t = 8)]
        bits: u8,
    },
    /// Keep the mode on trial
    Keep,
    /// Take the mode on trial back now
    Revert,
    /// Whether a film's frame rate chooses the refresh: `on` or `off`
    Matching {
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
}

/// The formats a person may name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum ColorFormatArg {
    Rgb,
    Ycbcr444,
    Ycbcr422,
    Ycbcr420,
}

impl ColorFormatArg {
    fn mode(self, bits: u8) -> ColorMode {
        let format = match self {
            ColorFormatArg::Rgb => ColorFormat::Rgb,
            ColorFormatArg::Ycbcr444 => ColorFormat::Ycbcr444,
            ColorFormatArg::Ycbcr422 => ColorFormat::Ycbcr422,
            ColorFormatArg::Ycbcr420 => ColorFormat::Ycbcr420,
        };
        ColorMode::new(format, bits)
    }
}

/// A mode as a person types it. It names a mode of the display plugged in
/// only once it is looked up in that display's offer ([`ModeName::resolve`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModeName {
    Auto,
    Rate {
        width: u16,
        height: u16,
        refresh_mhz: u32,
        interlaced: bool,
    },
}

/// `auto`, `WxH@Hz`, or a mode label `WxHp59.94` / `WxHi60`.
fn parse_mode_name(text: &str) -> Result<ModeName, String> {
    if text.eq_ignore_ascii_case("auto") {
        return Ok(ModeName::Auto);
    }
    let bad = || format!("'{text}' bir mod değil: auto, 3840x2160@30 ya da 3840x2160p29.97");
    let (width, rest) = text.split_once('x').ok_or_else(bad)?;
    let at = rest.find(['@', 'p', 'i']).ok_or_else(bad)?;
    let (height, rate) = rest.split_at(at);
    let interlaced = rate.starts_with('i');
    let hz: f64 = rate[1..].trim_end_matches("Hz").parse().map_err(|_| bad())?;
    Ok(ModeName::Rate {
        width: width.parse().map_err(|_| bad())?,
        height: height.parse().map_err(|_| bad())?,
        refresh_mhz: (hz * 1000.0).round() as u32,
        interlaced,
    })
}

impl ModeName {
    /// The one mode of `offer` this names: a rate typed to three decimals
    /// matches the mode's own to within five millihertz. None, or more than
    /// one, is an error that lists what there is.
    fn resolve(self, offer: &mediabox_core::OutputOffer) -> Result<ResolutionChoice, String> {
        let ModeName::Rate {
            width,
            height,
            refresh_mhz,
            interlaced,
        } = self
        else {
            return Ok(ResolutionChoice::Auto);
        };
        let matching: Vec<&mediabox_core::OutputModeOffer> = offer
            .modes()
            .filter(|mode| {
                mode.width == width
                    && mode.height == height
                    && mode.interlaced == interlaced
                    && mode.refresh_mhz.abs_diff(refresh_mhz) <= 5
            })
            .collect();
        match matching.as_slice() {
            [mode] => Ok(mode.choice()),
            [] => Err("bu ekran böyle bir mod listelemiyor (mediaboxctl display modes)".into()),
            several => Err(format!(
                "birden fazla mod uyuyor: {}",
                several.iter().map(|mode| mode.label.as_str()).collect::<Vec<_>>().join(", ")
            )),
        }
    }
}

#[derive(Debug, Subcommand)]
enum DisplayOwnerCommand {
    Status,
    /// Hand the television over and remember the choice
    Set {
        #[arg(value_enum)]
        owner: DisplayOwnerArg,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum DisplayOwnerArg {
    Mediabox,
    Screenbridge,
}

impl DisplayOwnerArg {
    fn as_str(self) -> &'static str {
        match self {
            DisplayOwnerArg::Mediabox => "mediabox",
            DisplayOwnerArg::Screenbridge => "screenbridge",
        }
    }
}

#[derive(Debug, Subcommand)]
enum SurfaceCommand {
    Status,
    /// Hand the display to Kodi, to the product UI, or to nobody.
    Switch {
        #[arg(value_enum)]
        target: SurfaceArg,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum SurfaceArg {
    Kodi,
    Ui,
    Idle,
}

impl From<SurfaceArg> for Surface {
    fn from(value: SurfaceArg) -> Self {
        match value {
            SurfaceArg::Kodi => Surface::Kodi,
            SurfaceArg::Ui => Surface::Ui,
            SurfaceArg::Idle => Surface::Idle,
        }
    }
}

#[derive(Debug, Subcommand)]
enum KodiCommand {
    Status,
    PlayPause,
    Stop,
    Seek {
        // Seeking backwards is `seek -30`, and without this clap reads the
        // leading minus as the start of an option.
        #[arg(allow_hyphen_values = true)]
        seconds: i64,
    },
    Open {
        url: String,
        #[arg(long, default_value_t = 0)]
        resume: u64,
    },
    Restart,
}

#[derive(Debug, Subcommand)]
enum CecCommand {
    Status,
    Devices,
    ActiveSource,
    WakeTv,
    StandbyTv,
    /// Change one HDMI-CEC panel setting; the others stay as kept.
    ///
    /// enabled, remote, wake-on-start, active-source-on-start,
    /// standby-on-shutdown, restore-on-shutdown: on | off.
    /// power-target: tv | tv-audio | all. source-lost: stay-on | standby.
    Set { setting: String, value: String },
}

/// A `cec set` argument pair, as the panel row it is.
fn cec_change(setting: &str, value: &str) -> Result<mediabox_core::CecChange, String> {
    use mediabox_core::{CecChange, CecPowerTarget, CecSourceLost};
    let switch = || match value {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err(format!("'{setting}' için on ya da off: '{value}'")),
    };
    Ok(match setting {
        "enabled" => CecChange::Enabled(switch()?),
        "remote" => CecChange::RemoteControl(switch()?),
        "wake-on-start" => CecChange::WakeTvOnStart(switch()?),
        "active-source-on-start" => CecChange::ActiveSourceOnStart(switch()?),
        "standby-on-shutdown" => CecChange::StandbyTvOnShutdown(switch()?),
        "restore-on-shutdown" => CecChange::RestorePowerOnShutdown(switch()?),
        "power-target" => CecChange::PowerTarget(
            CecPowerTarget::parse(value).ok_or(format!("power-target: tv, tv-audio ya da all: '{value}'"))?,
        ),
        "source-lost" => CecChange::OnActiveSourceLost(
            CecSourceLost::parse(value).ok_or(format!("source-lost: stay-on ya da standby: '{value}'"))?,
        ),
        _ => return Err(format!("bilinmeyen CEC ayarı '{setting}'")),
    })
}

/// The kept settings with the one change, read from the daemon first: the
/// same thing a panel row sends.
async fn cec_request(path: &PathBuf, command: &CecCommand) -> Result<Option<Request>, String> {
    let CecCommand::Set { setting, value } = command else {
        return Ok(None);
    };
    let change = cec_change(setting, value)?;
    let answer = execute(path, Request::CecStatus)
        .await
        .map_err(|error| format!("mediaboxd kullanılamıyor: {error}"))?;
    let status: mediabox_core::CecStatus = answer
        .into_iter()
        .next()
        .and_then(|value| value.get("result").cloned())
        .and_then(|result| serde_json::from_value(result).ok())
        .ok_or("daemon CEC durumunu vermedi")?;
    Ok(Some(Request::CecSettingsSet { settings: status.settings.with(change) }))
}

#[derive(Debug, Subcommand)]
enum PowerCommand {
    Status,
    /// Change one power setting; the others stay as kept.
    ///
    /// screensaver: off | 5 | 10 | 15 | 30 | 60 (minutes), or on.
    /// style: clock | black. sleep: off | 15 | 30 | 60 | 120.
    /// keep-on-while-playing: on | off.
    Set { setting: String, value: String },
}

fn power_change(setting: &str, value: &str) -> Result<mediabox_core::PowerChange, String> {
    use mediabox_core::{DISPLAY_SLEEP_MINUTES, PowerChange, SCREENSAVER_MINUTES, ScreensaverStyle};
    let minutes = |offered: &[u32]| {
        value
            .parse()
            .ok()
            .filter(|minutes| offered.contains(minutes))
            .ok_or_else(|| format!("{setting}: {offered:?} dakikadan biri ya da off: '{value}'"))
    };
    Ok(match (setting, value) {
        ("screensaver", "on") => PowerChange::Screensaver(true),
        ("screensaver", "off") => PowerChange::Screensaver(false),
        ("screensaver", _) => PowerChange::ScreensaverMinutes(minutes(&SCREENSAVER_MINUTES)?),
        ("style", "clock") => PowerChange::ScreensaverStyle(ScreensaverStyle::Clock),
        ("style", "black") => PowerChange::ScreensaverStyle(ScreensaverStyle::Black),
        ("sleep", "off") => PowerChange::DisplaySleepMinutes(0),
        ("sleep", _) => PowerChange::DisplaySleepMinutes(minutes(&DISPLAY_SLEEP_MINUTES)?),
        ("keep-on-while-playing", "on") => PowerChange::KeepOnWhilePlaying(true),
        ("keep-on-while-playing", "off") => PowerChange::KeepOnWhilePlaying(false),
        ("style", _) => return Err(format!("style: clock ya da black: '{value}'")),
        ("keep-on-while-playing", _) => return Err(format!("{setting}: on ya da off: '{value}'")),
        _ => return Err(format!("bilinmeyen güç ayarı '{setting}'")),
    })
}

#[derive(Debug, Subcommand)]
enum InputCommand {
    Monitor,
}

#[derive(Debug, Subcommand)]
enum OpenSubtitlesCommand {
    /// From standard input, a line each: the application's API key (empty:
    /// the one kept), the username unless --username gives it, the password.
    /// All are checked with OpenSubtitles.com before any is kept.
    Setup {
        /// Asked on standard input when not given.
        #[arg(long)]
        username: Option<String>,
    },
    Remove { username: String },
    /// Turn OpenSubtitles.com on, or off with --off; the account kept stays.
    Use {
        #[arg(long)]
        off: bool,
    },
}

/// One line from standard input, without its end. `secret`: at a terminal
/// it is read only with the terminal's echo off -- and not at all if that
/// cannot be done -- and the terminal is put back as it was.
fn input_line(prompt: &str, secret: bool) -> String {
    use std::io::IsTerminal;
    use std::process::{Command, Stdio};
    let terminal = std::io::stdin().is_terminal();
    let stty = |args: &[&str]| {
        Command::new("stty").args(args).stdin(Stdio::inherit()).stderr(Stdio::null()).output().ok().filter(|o| o.status.success())
    };
    let mut restore = None;
    if terminal {
        eprint!("{prompt}");
        if secret {
            let refuse = || -> ! {
                eprintln!();
                eprintln!("mediaboxctl: the terminal's echo could not be turned off; give the secret on standard input instead");
                std::process::exit(2);
            };
            // What to put back first; only then is the echo turned off.
            let Some(before) = stty(&["-g"]).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()) else {
                refuse()
            };
            if stty(&["-echo"]).is_none() {
                let _ = stty(&[before.as_str()]);
                refuse();
            }
            restore = Some(before);
        }
    }
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    if let Some(before) = restore {
        eprintln!();
        if stty(&[before.as_str()]).is_none() && stty(&["echo"]).is_none() {
            eprintln!("mediaboxctl: the terminal could not be put back; run `stty sane`");
        }
    }
    line.trim_end_matches(['\r', '\n']).to_string()
}

#[derive(Debug, Subcommand)]
enum MediaCommand {
    Status,
    Capabilities,
    Home,
    Catalog {
        media_type: String,
        id: String,
        #[arg(long)]
        addon: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
    },
    Meta {
        media_type: String,
        id: String,
    },
    Subtitles {
        media_type: String,
        id: String,
        #[arg(long)]
        video_id: Option<String>,
    },
    Library,
    LibraryItem {
        id: String,
    },
    /// OpenSubtitles.com's settings. A key or a password is read from
    /// standard input, one line, never from the command line.
    Opensubtitles {
        #[command(subcommand)]
        command: OpenSubtitlesCommand,
    },
    /// Create a media session and put it on the television.
    Play {
        url: String,
        #[arg(long, default_value_t = 0)]
        start: u64,
    },
    Search {
        query: String,
    },
    Inspect {
        url: String,
    },
    Streams {
        media_type: String,
        id: String,
        /// The episode, for a series: `tt0903747:2:3`.
        #[arg(long)]
        video_id: Option<String>,
    },
    Policy {
        url: String,
    },
    Sessions,
    SessionStart {
        url: String,
    },
    SessionStop {
        id: String,
    },
    /// Live television in the interface's own player: one DVB service of the
    /// receiver (--frequency-khz, --symbol-rate; the RF, LNB supply and tone
    /// included, is prepared outside MediaBox) or of the appliance's
    /// recording (--recording, no USB access).
    LiveHere {
        service_id: u16,
        #[arg(long, conflicts_with_all = ["frequency_khz", "symbol_rate"], required_unless_present = "frequency_khz")]
        recording: bool,
        #[arg(long, requires = "symbol_rate")]
        frequency_khz: Option<u32>,
        /// kS/s
        #[arg(long)]
        symbol_rate: Option<u32>,
        #[arg(long, value_parser = ["horizontal", "vertical"], default_value = "vertical")]
        polarisation: String,
        #[arg(long)]
        title: Option<String>,
    },
    /// The live channels known (the last multiplex the receiver was on).
    LiveChannels,
    /// The receiver on the bus, and its startup: the policy kept, the one
    /// the receiver up now or last was started with, and what it did.
    LiveReceiver,
    /// Refresh the live channel list from Türksat's broadcast TKGS table.
    LiveTkgsUpdate,
    /// How far the TKGS channel setup has got.
    LiveTkgsProgress,
    /// Call the TKGS channel setup off.
    LiveTkgsCancel,
    /// Choose TKGS's preferred channel ordering.
    LiveTkgsOrder {
        #[arg(value_parser = ["hd", "sd"])]
        first: String,
    },
    /// TKGS on, or off (the channel list is then the manual scans' alone).
    LiveTkgsMode {
        #[arg(value_parser = ["on", "off"])]
        mode: String,
    },
    /// Whether TKGS's categories are the channel list's groups.
    LiveTkgsCategories {
        #[arg(value_parser = ["on", "off"])]
        shown: String,
    },
    /// How the next receiver brings the demodulator up: full-init (reset and
    /// patch every time) or resume-if-valid (a checked, kept patch).
    LiveStartupPolicy {
        #[arg(value_parser = ["full-init", "resume-if-valid"])]
        policy: String,
    },
    /// How long the live screen goes on showing a channel whose receiver
    /// has no signal: low (at once), balanced (1.5 s) or high (3 s).
    LiveSignalTolerance {
        #[arg(value_parser = ["low", "balanced", "high"])]
        tolerance: String,
    },
    /// Manually scan one satellite transponder; what it carries joins the
    /// channel list. Its progress and cancel are live-tkgs-progress/-cancel.
    LiveScan {
        #[arg(long)]
        frequency_khz: u32,
        #[arg(long)]
        symbol_rate: u32,
        #[arg(long, value_parser = ["horizontal", "vertical"], default_value = "vertical")]
        polarisation: String,
        /// Leave scrambled services out.
        #[arg(long)]
        free_only: bool,
        #[arg(long, value_parser = ["all", "television", "radio"], default_value = "all")]
        keep: String,
    },
    /// Scan every carrier the channel list knows; what they carry joins it.
    LiveSatelliteScan {
        #[arg(long)]
        free_only: bool,
    },
    /// The live programme guide from now for `hours` hours.
    LiveGuide {
        #[arg(long, default_value_t = 6)]
        hours: i64,
    },
    /// Stop whatever plays in the interface's own player (Back).
    StopHere,
    /// What the interface's own player is doing, live television included.
    StatusHere,
}

/// The command line. The PC build's fan is on a chip that runs a curve at once,
/// and the help says so there; a board's build has none of it.
fn arguments() -> Args {
    if !cfg!(target_arch = "x86_64") {
        return Args::parse();
    }
    let command = Args::command().mut_subcommand("fan", |fan| {
        fan.about("The fan as its chip runs it, and its curve")
            .mut_subcommand("status", |status| {
                status.about("The chip's temperature, the fan's duty and speed, and the curve")
            })
            .mut_subcommand("set", |set| {
                set.about("Give the chip a curve, live at once. `custom` takes 2 --point T:PWM; \
                           `bios` is the firmware's own")
                    .mut_arg("profile", |profile| {
                        let names = PossibleValuesParser::new(["balanced", "cool", "custom", "bios"]);
                        profile.value_parser(names.map(|name| match name.as_str() {
                            "balanced" => FanProfileArg::Balanced,
                            "cool" => FanProfileArg::Cool,
                            "custom" => FanProfileArg::Custom,
                            _ => FanProfileArg::Bios,
                        }))
                    })
                    .mut_arg("points", |point| {
                        point.help(
                            "The start or the full duty of a custom curve, \
                             e.g. --point 40:50 --point 70:255",
                        )
                    })
            })
            .mut_subcommand("reset", |reset| reset.about("Go back to the product's default curve, balanced, at once"))
    });
    Args::from_arg_matches(&command.get_matches()).unwrap_or_else(|error| error.exit())
}

#[tokio::main]
async fn main() {
    let args = arguments();
    let mut request = to_request(&args.command);
    if let Command::Audio { command } = &args.command {
        match audio_request(&args.socket, command).await {
            Ok(Some(resolved)) => request = resolved,
            Ok(None) => {}
            Err(message) => {
                eprintln!("Hata: {message}");
                std::process::exit(1);
            }
        }
    }
    if let Command::Cec { command } = &args.command {
        match cec_request(&args.socket, command).await {
            Ok(Some(resolved)) => request = resolved,
            Ok(None) => {}
            Err(message) => {
                eprintln!("Hata: {message}");
                std::process::exit(1);
            }
        }
    }
    if let Command::Power { command } = &args.command {
        if let PowerCommand::Set { setting, value } = command {
            match power_change(setting, value) {
                Ok(change) => request = Request::PowerSettingsChange { change },
                Err(message) => {
                    eprintln!("Hata: {message}");
                    std::process::exit(1);
                }
            }
        }
    }
    if let Command::Display { command } = &args.command {
        match display_request(&args.socket, command).await {
            Ok(Some(resolved)) => request = resolved,
            Ok(None) => {}
            Err(message) => {
                eprintln!("Hata: {message}");
                std::process::exit(1);
            }
        }
    }
    let monitor = matches!(request, Request::InputMonitor);
    if monitor {
        if let Err(error) = execute_monitor(&args.socket, args.json).await {
            eprintln!(
                "mediaboxd kullanılamıyor ({}): {error}",
                args.socket.display()
            );
            std::process::exit(2);
        }
        return;
    }
    match execute(&args.socket, request).await {
        Ok(lines) => {
            for response in lines {
                let shown = match &args.command {
                    Command::Display { command } if !args.json => {
                        let detail = match command {
                            DisplayCommand::Modes { mode } => Some(mode.as_deref().unwrap_or("")),
                            _ => None,
                        };
                        Some(print_output(&response, detail))
                    }
                    _ => None,
                };
                if let Some(result) = shown {
                    if let Err(message) = result {
                        eprintln!("Hata: {message}");
                        std::process::exit(1);
                    }
                } else if args.json {
                    println!("{}", serde_json::to_string(&response).expect("JSON"));
                } else if let Err(message) = print_human(&response) {
                    eprintln!("Hata: {message}");
                    std::process::exit(1);
                }
            }
        }
        Err(error) => {
            eprintln!(
                "mediaboxd kullanılamıyor ({}): {error}",
                args.socket.display()
            );
            std::process::exit(2);
        }
    }
}

fn to_request(command: &Command) -> Request {
    match command {
        Command::Status => Request::Status,
        Command::System => Request::System,
        Command::Diagnostics => Request::Diagnostics,
        Command::Kodi { command } => match command {
            KodiCommand::Status => Request::KodiStatus,
            KodiCommand::PlayPause => Request::KodiPlayPause,
            KodiCommand::Stop => Request::KodiStop,
            KodiCommand::Seek { seconds } => Request::KodiSeek { seconds: *seconds },
            KodiCommand::Open { url, resume } => Request::KodiOpen {
                url: url.clone(),
                resume_seconds: *resume,
            },
            KodiCommand::Restart => Request::KodiRestart,
        },
        Command::Cec { command } => match command {
            CecCommand::Status => Request::CecStatus,
            CecCommand::Devices => Request::CecDevices,
            CecCommand::ActiveSource => Request::CecActiveSource,
            CecCommand::WakeTv => Request::CecWakeTv,
            CecCommand::StandbyTv => Request::CecStandbyTv,
            // Resolved against the kept settings (`cec_request`).
            CecCommand::Set { .. } => Request::CecStatus,
        },
        // A change is made of it once its words are read (`power_change`).
        Command::Power { .. } => Request::PowerStatus,
        Command::Surface { command } => match command {
            SurfaceCommand::Status => Request::SurfaceStatus,
            SurfaceCommand::Switch { target } => Request::SurfaceSwitch {
                target: (*target).into(),
            },
        },
        Command::Display { command } => match command {
            // Named against the display's own offer, and a trial by its id:
            // both are read from the daemon first (`display_request`).
            DisplayCommand::Status
            | DisplayCommand::Modes { .. }
            | DisplayCommand::Set { .. }
            | DisplayCommand::Keep
            | DisplayCommand::Revert => Request::OutputStatus,
            DisplayCommand::Matching { state } => Request::OutputContentMatching { enabled: state == "on" },
        },
        Command::Ethernet { command } => match command {
            EthernetCommand::Status => Request::EthernetStatus,
            EthernetCommand::Set { interface, address, gateway, dns } => Request::EthernetTry {
                interface: interface.clone(),
                config: match address {
                    EthernetAddress::Dhcp => mediabox_core::EthernetConfig::Dhcp,
                    EthernetAddress::Fixed(address, prefix) => mediabox_core::EthernetConfig::Static {
                        address: *address,
                        prefix: *prefix,
                        gateway: *gateway,
                        dns: dns.clone(),
                    },
                },
            },
            EthernetCommand::Keep => Request::EthernetKeep,
            EthernetCommand::Revert => Request::EthernetRevert,
        },
        // A change to the setting is made against the kept one, read first
        // (`audio_request`); this is what is asked when nothing needs reading.
        Command::Audio { command } => match command {
            AudioCommand::Volume { level } if level.starts_with(['+', '-']) => Request::AudioVolume {
                volume: None,
                step: level.parse().ok(),
                muted: None,
                toggle_mute: false,
            },
            AudioCommand::Volume { level } => Request::AudioVolume {
                volume: level.parse().ok(),
                step: None,
                muted: None,
                toggle_mute: false,
            },
            AudioCommand::Mute { state } => Request::AudioVolume {
                volume: None,
                step: None,
                muted: (state != "toggle").then(|| state == "on"),
                toggle_mute: state == "toggle",
            },
            _ => Request::AudioStatus,
        },
        Command::Fan { command } => match command {
            FanCommand::Status => Request::FanStatus,
            FanCommand::Set { profile, points } => Request::FanCurveSet {
                profile: (*profile).into(),
                points: (!points.is_empty()).then(|| points.clone()),
            },
            FanCommand::Reset => Request::FanCurveReset,
        },
        Command::DisplayOwner { command } => match command {
            DisplayOwnerCommand::Status => Request::DisplayOwner,
            DisplayOwnerCommand::Set { owner } => Request::DisplayOwnerSet {
                owner: owner.as_str().to_string(),
            },
        },
        Command::Media { command } => match command {
            MediaCommand::Status => Request::MediaStatus,
            MediaCommand::Capabilities => Request::MediaCapabilities,
            MediaCommand::Home => Request::MediaHome,
            MediaCommand::Catalog {
                media_type,
                id,
                addon,
                limit,
            } => Request::MediaCatalog {
                media_type: media_type.clone(),
                id: id.clone(),
                addon_id: addon.clone(),
                limit: *limit,
                extra: Default::default(),
            },
            MediaCommand::Meta { media_type, id } => Request::MediaMeta {
                media_type: media_type.clone(),
                id: id.clone(),
            },
            MediaCommand::Subtitles {
                media_type,
                id,
                video_id,
            } => Request::MediaSubtitles {
                media_type: media_type.clone(),
                id: id.clone(),
                video_id: video_id.clone(),
            },
            MediaCommand::Library => Request::MediaLibrary,
            MediaCommand::LibraryItem { id } => Request::MediaLibraryItem { id: id.clone() },
            MediaCommand::Opensubtitles { command } => match command {
                OpenSubtitlesCommand::Setup { username } => {
                    let api_key = input_line("API anahtarı (boş: kayıtlı olan): ", true);
                    let username = username.clone().unwrap_or_else(|| input_line("Kullanıcı adı: ", false));
                    let password = input_line("Şifre: ", true);
                    Request::OpenSubtitlesSetup { api_key: api_key.into(), username, password: password.into() }
                }
                OpenSubtitlesCommand::Remove { username } => {
                    Request::OpenSubtitlesAccountRemove { username: username.clone() }
                }
                // No account named: the worker keeps the one it has.
                OpenSubtitlesCommand::Use { off } => Request::OpenSubtitlesUse { enabled: !off, account: None },
            },
            MediaCommand::Play { url, start } => Request::MediaPlayOnKodi {
                url: Some(url.clone()),
                stream: None,
                start_seconds: *start,
                watch: None,
            },
            MediaCommand::Search { query } => Request::MediaSearch {
                query: query.clone(),
            },
            MediaCommand::Inspect { url } => Request::MediaInspect { url: url.clone() },
            MediaCommand::Streams {
                media_type,
                id,
                video_id,
            } => Request::MediaStreams {
                media_type: media_type.clone(),
                id: id.clone(),
                video_id: video_id.clone(),
                query: None,
            },
            MediaCommand::Policy { url } => Request::MediaPolicy { url: url.clone() },
            MediaCommand::Sessions => Request::MediaSessions,
            MediaCommand::SessionStart { url } => Request::MediaSessionStart { url: url.clone() },
            MediaCommand::SessionStop { id } => Request::MediaSessionStop { id: id.clone() },
            MediaCommand::LiveHere { service_id, recording, frequency_khz, symbol_rate, polarisation, title } => {
                let source = match (recording, frequency_khz, symbol_rate) {
                    (false, Some(frequency_khz), Some(symbol_rate_ksps)) => mediabox_core::LiveSource::Satellite {
                        frequency_khz: *frequency_khz,
                        symbol_rate_ksps: *symbol_rate_ksps,
                        polarisation: if polarisation == "horizontal" {
                            mediabox_core::SatellitePolarisation::Horizontal
                        } else {
                            mediabox_core::SatellitePolarisation::Vertical
                        },
                    },
                    _ => mediabox_core::LiveSource::Recording,
                };
                Request::LivePlayHere { service_id: *service_id, source, title: title.clone() }
            }
            MediaCommand::StopHere => Request::MediaStopHere,
            MediaCommand::StatusHere => Request::MediaStatusHere,
            MediaCommand::LiveChannels => Request::LiveChannels,
            MediaCommand::LiveReceiver => Request::LiveReceiver,
            MediaCommand::LiveTkgsUpdate => Request::LiveTkgsUpdate,
            MediaCommand::LiveTkgsProgress => Request::LiveTkgsProgress,
            MediaCommand::LiveTkgsCancel => Request::LiveTkgsCancel,
            MediaCommand::LiveTkgsOrder { first } => Request::LiveTkgsOrderingSet { hd_first: first == "hd" },
            MediaCommand::LiveTkgsMode { mode } => Request::LiveTkgsModeSet { off: mode == "off" },
            MediaCommand::LiveTkgsCategories { shown } => Request::LiveTkgsCategoriesSet { shown: shown == "on" },
            MediaCommand::LiveStartupPolicy { policy } => Request::LiveStartupPolicySet {
                policy: mediabox_core::LiveReceiverStartupPolicy::from_arg(policy).unwrap_or_default(),
            },
            MediaCommand::LiveSignalTolerance { tolerance } => Request::LiveSignalToleranceSet {
                // clap allows the three names alone.
                tolerance: mediabox_core::LiveSignalTolerance::from_arg(tolerance).unwrap_or_default(),
            },
            MediaCommand::LiveSatelliteScan { free_only } => Request::LiveSatelliteScan { add_only: false, free_only: *free_only, scrambled_only: false, keep: mediabox_core::LiveScanKeep::All },
            MediaCommand::LiveScan { frequency_khz, symbol_rate, polarisation, free_only, keep } => Request::LiveScan {
                source: mediabox_core::LiveSource::Satellite {
                    frequency_khz: *frequency_khz,
                    symbol_rate_ksps: *symbol_rate,
                    polarisation: if polarisation == "horizontal" {
                        mediabox_core::SatellitePolarisation::Horizontal
                    } else {
                        mediabox_core::SatellitePolarisation::Vertical
                    },
                },
                free_only: *free_only,
                scrambled_only: false,
                keep: match keep.as_str() {
                    "television" => mediabox_core::LiveScanKeep::Television,
                    "radio" => mediabox_core::LiveScanKeep::Radio,
                    _ => mediabox_core::LiveScanKeep::All,
                },
            },
            MediaCommand::LiveGuide { hours } => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64);
                Request::LiveGuide { from: now, to: now + hours * 3600 }
            }
        },
        Command::Input {
            command: InputCommand::Monitor,
        } => Request::InputMonitor,
    }
}

/// A display command that names something of the daemon's -- a mode of the
/// display plugged in, the trial running now -- as the request that names it.
/// A sound setting changed in one respect, made against the kept one.
async fn audio_request(path: &PathBuf, command: &AudioCommand) -> Result<Option<Request>, String> {
    use mediabox_core::{AudioCodec, AudioDeviceChoice, AudioMode, AudioStatus};
    if matches!(command, AudioCommand::Status | AudioCommand::Volume { .. } | AudioCommand::Mute { .. }) {
        return Ok(None);
    }
    let answer = execute(path, Request::AudioStatus)
        .await
        .map_err(|error| format!("mediaboxd kullanılamıyor: {error}"))?;
    let status: AudioStatus = answer
        .into_iter()
        .next()
        .and_then(|value| value.get("result").cloned())
        .and_then(|result| serde_json::from_value(result).ok())
        .ok_or("daemon ses durumunu vermedi")?;
    let mut setting = status.setting;
    match command {
        AudioCommand::Device { id } if id == "auto" => setting.device = AudioDeviceChoice::Auto,
        AudioCommand::Device { id } => setting.device = AudioDeviceChoice::Device { id: id.clone() },
        AudioCommand::Mode { mode } => {
            setting.mode = match mode.as_str() {
                "pcm" => AudioMode::Pcm,
                "passthrough" => AudioMode::Passthrough,
                _ => AudioMode::Auto,
            }
        }
        AudioCommand::Formats { list } => {
            let mut formats = Vec::new();
            for name in list.split(',').map(str::trim).filter(|name| !name.is_empty()) {
                let codec = AudioCodec::ALL
                    .into_iter()
                    .find(|codec| codec.mpv() == name)
                    .ok_or_else(|| format!("bilinmeyen biçim: {name} (ac3, eac3, dts, dts-hd, truehd)"))?;
                formats.push(codec);
            }
            setting.mode = AudioMode::Passthrough;
            setting.formats = Some(formats);
        }
        AudioCommand::Transcode { state } => setting.ac3_transcode = state == "on",
        AudioCommand::Status | AudioCommand::Volume { .. } | AudioCommand::Mute { .. } => {}
    }
    Ok(Some(Request::AudioSet { setting }))
}

/// The panel, line by line, as `mediaboxctl cec status` prints it. A
/// sub-setting under CEC off reads as kept but not in force.
fn cec_settings_lines(settings: &mediabox_core::CecSettings) -> Vec<String> {
    let on = |value: bool| if value { "açık" } else { "kapalı" };
    let kept = if settings.enabled { "" } else { " (CEC kapalı; saklanıyor)" };
    vec![
        format!("HDMI-CEC: {}", on(settings.enabled)),
        format!("  TV kumandası (remote): {}{kept}", on(settings.remote_control)),
        format!("  Açılışta TV'yi uyandır (wake-on-start): {}{kept}", on(settings.wake_tv_on_start)),
        format!(
            "  Açılışta aktif kaynak ol (active-source-on-start): {}{kept}",
            on(settings.active_source_on_start)
        ),
        format!(
            "  Kapanırken TV'yi kapat (standby-on-shutdown): {}{kept}",
            on(settings.standby_tv_on_shutdown)
        ),
        format!(
            "  Kapanırken önceki duruma dön (restore-on-shutdown): {}{kept}",
            on(settings.restore_power_on_shutdown)
        ),
        format!("  Güç hedefi (power-target): {}{kept}", settings.power_target.label()),
        format!("  Aktif kaynak kaybında (source-lost): {}{kept}", settings.on_active_source_lost.label()),
    ]
}

async fn display_request(path: &PathBuf, command: &DisplayCommand) -> Result<Option<Request>, String> {
    if matches!(
        command,
        DisplayCommand::Status | DisplayCommand::Modes { .. } | DisplayCommand::Matching { .. }
    ) {
        return Ok(None);
    }
    let answer = execute(path, Request::OutputStatus)
        .await
        .map_err(|error| format!("mediaboxd kullanılamıyor: {error}"))?;
    let status: OutputStatus = answer
        .into_iter()
        .next()
        .and_then(|value| value.get("result").cloned())
        .and_then(|result| serde_json::from_value(result).ok())
        .ok_or("daemon ekran durumunu vermedi")?;
    let trial = || {
        status
            .trial
            .as_ref()
            .map(|trial| trial.id)
            .ok_or("onay bekleyen bir ayar yok")
    };
    Ok(Some(match command {
        DisplayCommand::Set { mode, color, bits } => {
            let offer = status
                .offer
                .as_ref()
                .ok_or_else(|| status.error.clone().unwrap_or("ekran bilinmiyor".into()))?;
            Request::OutputTry {
                resolution: mode.resolve(offer)?,
                colour: color.map(|format| format.mode(*bits)),
            }
        }
        DisplayCommand::Keep => Request::OutputKeep { trial: trial()? },
        DisplayCommand::Revert => Request::OutputRevert { trial: trial()? },
        DisplayCommand::Status | DisplayCommand::Modes { .. } | DisplayCommand::Matching { .. } => return Ok(None),
    }))
}

async fn execute(
    path: &PathBuf,
    request: Request,
) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let stream = UnixStream::connect(path).await?;
    let (read, mut write) = stream.into_split();
    write
        .write_all(format!("{}\n", serde_json::to_string(&request)?).as_bytes())
        .await?;
    write.shutdown().await?;
    let mut reader = BufReader::new(read).lines();
    let Some(line) = reader.next_line().await? else {
        return Err("daemon yanıt vermeden bağlantıyı kapattı".into());
    };
    Ok(vec![serde_json::from_str(&line)?])
}

async fn execute_monitor(path: &PathBuf, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let stream = UnixStream::connect(path).await?;
    let (read, mut write) = stream.into_split();
    write
        .write_all(format!("{}\n", serde_json::to_string(&Request::InputMonitor)?).as_bytes())
        .await?;
    write.shutdown().await?;
    let mut lines = BufReader::new(read).lines();
    while let Some(line) = lines.next_line().await? {
        let value: Value = serde_json::from_str(&line)?;
        if json {
            println!("{}", serde_json::to_string(&value)?);
        } else {
            print_human(&value).map_err(std::io::Error::other)?;
        }
    }
    Ok(())
}

/// The display, as a person reads it. `detail` is `None` for the summary,
/// `Some("")` for every mode, `Some(label)` for one mode's every cell.
fn print_output(value: &Value, detail: Option<&str>) -> Result<(), String> {
    let response: Response = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
    if !response.ok {
        return Err(response
            .error
            .map(|e| e.message)
            .unwrap_or_else(|| "bilinmeyen daemon hatası".into()));
    }
    let status: OutputStatus =
        serde_json::from_value(response.result.unwrap_or(Value::Null)).map_err(|e| e.to_string())?;
    let Some(offer) = &status.offer else {
        println!("Ekran: {}", status.error.as_deref().unwrap_or("bilinmiyor"));
        return Ok(());
    };
    let link = &offer.link;
    println!(
        "Ekran: {} · {} · {} MHz{}",
        offer.sink_name.as_deref().unwrap_or("?"),
        offer.connector,
        link.max_character_rate_khz / 1000,
        if link.declared_by.is_empty() {
            " (bildirilmedi)".to_string()
        } else {
            format!(" ({})", link.declared_by)
        }
    );
    // What the driver reports, and only that, as "now": a value somebody
    // asked for is not the wire.
    if let Some(observed) = &status.observed {
        let known = |value: &mediabox_core::Observed<String>| match value {
            mediabox_core::Observed::Known(value) => value.clone(),
            mediabox_core::Observed::Unknown(_) => "bilinmiyor".into(),
        };
        println!(
            "Sürücü: {} · {}{}",
            known(&observed.mode),
            match observed.colour {
                Some(mode) => mode.label(),
                None if observed.format_not_reported() => "renk biçimini sürücü bildirmiyor".into(),
                None => known(&observed.bus_format),
            },
            match &observed.phy_clock_khz {
                mediabox_core::Observed::Known(khz) => format!(" · PHY {} kHz", khz),
                mediabox_core::Observed::Unknown(_) => String::new(),
            }
        );
    }
    if let Some(applied) = &status.applied {
        println!(
            "Uygulanan (DRM): {} · {}{}",
            applied.label,
            applied.colour.map(|mode| mode.label()).unwrap_or_else(|| "sürücünün seçimi".into()),
            if applied.hdr { " · HDR10" } else { "" }
        );
    }
    if let Some(display) = &status.display {
        println!(
            "Ses: {} · CEC: {}",
            display.audio.device.as_deref().or(display.audio.refused.as_deref()).unwrap_or("-"),
            display.cec.device.as_deref().or(display.cec.refused.as_deref()).unwrap_or("-")
        );
    }
    for note in &status.notes {
        println!("Not: {note}");
    }
    let resolved = offer.resolve(status.setting.resolution);
    println!(
        "Seçim: {}{}",
        match status.setting.resolution {
            ResolutionChoice::Auto => "Otomatik".to_string(),
            _ => resolved.map(|mode| mode.label.clone()).unwrap_or_default(),
        },
        match resolved.and_then(|mode| status.setting.colours.get(&mode.timing_key)) {
            Some(colour) => format!(" · {}", colour.label()),
            None => " · renk otomatik".into(),
        }
    );
    if let Some(trial) = &status.trial {
        println!(
            "Deneme {}: {} sn içinde onaylanmazsa geri alınır{} (mediaboxctl display keep | revert)",
            trial.id,
            trial.seconds_left,
            if trial.applied { "" } else { "; ekran henüz uygulamadı" }
        );
    }
    let Some(detail) = detail else { return Ok(()) };
    if !detail.is_empty() {
        let mode = offer
            .mode(detail)
            .ok_or_else(|| format!("{detail} bu ekranın listesinde yok"))?;
        for cell in &mode.cells {
            match cell.refused {
                None => println!(
                    "  {:<16} {:>4} MHz  gönderilebilir{}",
                    cell.mode.label(),
                    cell.rate_khz / 1000,
                    if cell.hdr10 { " · HDR10" } else { "" }
                ),
                Some(refusal) => println!(
                    "  {:<16} {:>4} MHz  olmaz: {}",
                    cell.mode.label(),
                    cell.rate_khz / 1000,
                    refusal.text(cell.mode.format)
                ),
            }
        }
        return Ok(());
    }
    for group in &offer.groups {
        println!(
            "{}x{}{}{}",
            group.width,
            group.height,
            if group.name.is_empty() { String::new() } else { format!(" · {}", group.name) },
            if group.computer { " · bilgisayar modu" } else { "" }
        );
        for mode in &group.modes {
            let allowed: Vec<String> = mode.allowed().map(|mode| mode.label()).collect();
            println!(
                "  {:<18} {}{}{}",
                mode.label,
                if allowed.is_empty() { "sığmaz".to_string() } else { allowed.join(", ") },
                if mode.hdr10() { " · HDR10" } else { "" },
                if mode.label == offer.auto { " · otomatik" } else { "" }
            );
        }
    }
    Ok(())
}

fn print_human(value: &Value) -> Result<(), String> {
    let mut out = Vec::new();
    render(value, &mut out)?;
    std::io::stdout()
        .write_all(&out)
        .map_err(|error| error.to_string())
}

/// Render one daemon response as text.
///
/// Dispatch is on fields that identify a payload uniquely. `available` does not:
/// the CEC adapter and the media worker both report it, which is how
/// `media status` used to come out as an empty CEC adapter listing. Every arm
/// below keys on something only its own payload has.
fn render(value: &Value, out: &mut impl Write) -> Result<(), String> {
    let write = |out: &mut dyn Write, line: String| -> Result<(), String> {
        writeln!(out, "{line}").map_err(|error| error.to_string())
    };

    if value.get("ok").is_none() {
        return write(
            out,
            format!(
                "Input: {} {} ({})",
                value.get("action").and_then(Value::as_str).unwrap_or("?"),
                if value.get("pressed").and_then(Value::as_bool) == Some(true) {
                    "basıldı"
                } else {
                    "bırakıldı"
                },
                value.get("source").and_then(Value::as_str).unwrap_or("?")
            ),
        );
    }

    let response: Response = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
    if !response.ok {
        return Err(response
            .error
            .map(|e| format!("{}: {}", e.code, e.message))
            .unwrap_or_else(|| "bilinmeyen daemon hatası".into()));
    }
    let result = response.result.unwrap_or(Value::Null);

    if let Some(hostname) = result.get("hostname").and_then(Value::as_str) {
        write(
            out,
            format!(
                "Sistem: {hostname} ({})",
                result
                    .get("architecture")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
            ),
        )?;
        if let Some(uptime) = result.get("uptime_seconds").and_then(Value::as_u64) {
            write(out, format!("Çalışma süresi: {uptime} saniye"))?;
        }
        if let Some(kodi) = result.get("kodi") {
            write(
                out,
                format!(
                    "Kodi: {}",
                    kodi.get("state")
                        .and_then(Value::as_str)
                        .unwrap_or("bilinmiyor")
                ),
            )?;
        }
        if let Some(cec) = result.get("cec") {
            write(
                out,
                format!(
                    "CEC: {}",
                    if cec.get("available").and_then(Value::as_bool) == Some(true) {
                        "hazır"
                    } else {
                        "kullanılamıyor"
                    }
                ),
            )?;
        }
        if let Some(media) = result.get("media") {
            render_media_status(media, out, &write)?;
        }
        if let Some(surface) = result.get("surface") {
            render_surface(surface, out, &write)?;
        }
        return Ok(());
    }

    // The media worker's own status document. `CecStatus` always serializes
    // `logical_addresses`, so its absence next to `available` is what tells the
    // two apart — including the bare {available:false, error} the daemon
    // synthesizes when the worker is down.
    if result.get("provider").is_some()
        || result.get("capabilityProfile").is_some()
        || (result.get("available").is_some() && result.get("logical_addresses").is_none())
    {
        return render_media_status(&result, out, &write);
    }

    if result.get("active").is_some() && result.get("kodi_active").is_some() {
        return render_surface(&result, out, &write);
    }

    // Which product the board comes up as. `owner` beside the file it was read
    // from is the shape nothing else has.
    if let (Some(owner), Some(file)) = (
        result.get("owner").and_then(Value::as_str),
        result.get("file").and_then(Value::as_str),
    ) {
        write(
            out,
            format!(
                "Ekran sahibi: {}",
                match owner {
                    "mediabox" => "MediaBox",
                    "screenbridge" => "ScreenBridge",
                    other => other,
                }
            ),
        )?;
        write(out, format!("  tercih: {file}"))?;
        write(
            out,
            format!(
                "  şu an: MediaBox {}, ScreenBridge {}",
                if result.get("mediabox_on_display").and_then(Value::as_bool) == Some(true) {
                    "ekranda"
                } else {
                    "ekranda değil"
                },
                if result.get("screenbridge_active").and_then(Value::as_bool) == Some(true) {
                    "çalışıyor"
                } else {
                    "durmuş"
                }
            ),
        )?;
        return Ok(());
    }

    // The CEC adapter: `logical_addresses` is the field nothing else carries.
    if result.get("logical_addresses").is_some() {
        write(
            out,
            format!(
                "CEC adaptörü: {}",
                result
                    .get("adapter")
                    .and_then(Value::as_str)
                    .unwrap_or("yok")
            ),
        )?;
        write(
            out,
            format!(
                "Fiziksel adres: {}",
                result
                    .get("physical_address")
                    .and_then(Value::as_str)
                    .unwrap_or("yok")
            ),
        )?;
        write(
            out,
            format!(
                "Mantıksal adresler: {}",
                result.get("logical_addresses").unwrap_or(&Value::Null)
            ),
        )?;
        if let Some(error) = result.get("error").and_then(Value::as_str) {
            write(out, format!("CEC hatası: {error}"))?;
        }
        if let Some(settings) = result
            .get("settings")
            .and_then(|value| serde_json::from_value::<mediabox_core::CecSettings>(value.clone()).ok())
        {
            for line in cec_settings_lines(&settings) {
                write(out, line)?;
            }
        }
        if let Some(session) = result
            .get("session")
            .and_then(|value| serde_json::from_value::<mediabox_core::CecSession>(value.clone()).ok())
        {
            write(
                out,
                format!(
                    "Oturum: TV başlangıçta {}, MediaBox uyandırdı: {}, aktif kaynak: {:?}",
                    session.tv_power_at_start.label().to_lowercase(),
                    if session.woke_tv { "evet" } else { "hayır" },
                    session.active_source
                ),
            )?;
        }
        return Ok(());
    }

    if result.get("state").is_some() && result.get("jsonrpc_reachable").is_some() {
        return write(
            out,
            format!(
                "Kodi: {} (JSON-RPC: {})",
                result.get("state").and_then(Value::as_str).unwrap_or("?"),
                if result.get("jsonrpc_reachable").and_then(Value::as_bool) == Some(true) {
                    "erişilebilir"
                } else {
                    "erişilemiyor"
                }
            ),
        );
    }

    if let Some(entries) = result.as_array() {
        if entries.is_empty() {
            return write(out, "Cihaz bulunamadı.".into());
        }
        for item in entries {
            write(
                out,
                format!(
                    "CEC {}: fiziksel={} tür={}",
                    item.get("logical_address").unwrap_or(&Value::Null),
                    item.get("physical_address")
                        .and_then(Value::as_str)
                        .unwrap_or("?"),
                    item.get("device_type")
                        .and_then(Value::as_str)
                        .unwrap_or("?")
                ),
            )?;
        }
        return Ok(());
    }

    write(
        out,
        serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?,
    )
}

fn render_media_status(
    media: &Value,
    out: &mut impl Write,
    write: &impl Fn(&mut dyn Write, String) -> Result<(), String>,
) -> Result<(), String> {
    write(
        out,
        format!(
            "Medya: {}",
            if media.get("available").and_then(Value::as_bool) == Some(false) {
                "kullanılamıyor"
            } else {
                "hazır"
            }
        ),
    )?;
    if let Some(profile) = media.get("capabilityProfile").and_then(Value::as_str) {
        write(out, format!("Yetenek profili: {profile}"))?;
    }
    if let Some(provider) = media.get("provider") {
        write(
            out,
            format!(
                "Sağlayıcı: {} eklenti, oturum {}, akış sunucusu {}",
                provider
                    .get("addonCount")
                    .and_then(Value::as_u64)
                    .map_or_else(|| "?".into(), |count| count.to_string()),
                if provider.get("authenticated").and_then(Value::as_bool) == Some(true) {
                    "açık"
                } else {
                    "yok"
                },
                if provider
                    .pointer("/streamingServer/reachable")
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    "erişilebilir"
                } else {
                    "erişilemiyor"
                }
            ),
        )?;
    }
    if let Some(sessions) = media.get("sessions").and_then(Value::as_u64) {
        write(out, format!("Etkin oturum: {sessions}"))?;
    }
    if let Some(torrent) = media
        .pointer("/torrentNetwork/status")
        .and_then(Value::as_str)
    {
        write(out, format!("Torrent ağı: {torrent}"))?;
    }
    if let Some(error) = media.pointer("/error/message").and_then(Value::as_str) {
        write(out, format!("Medya hatası: {error}"))?;
    }
    Ok(())
}

fn render_surface(
    surface: &Value,
    out: &mut impl Write,
    write: &impl Fn(&mut dyn Write, String) -> Result<(), String>,
) -> Result<(), String> {
    write(
        out,
        format!(
            "Ekran: {}",
            match surface.get("active").and_then(Value::as_str) {
                Some("kodi") => "Kodi",
                Some("ui") => "MediaBox arayüzü",
                Some("idle") => "boşta",
                _ => "bilinmiyor",
            }
        ),
    )?;
    if surface.get("ui_installed").and_then(Value::as_bool) == Some(false) {
        write(out, "TV-local arayüz bu cihazda kurulu değil.".into())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ModeName, parse_mode_name};

    #[test]
    fn a_mode_is_named_the_way_the_list_prints_it_or_as_a_rate() {
        let uhd = |refresh_mhz, interlaced| ModeName::Rate {
            width: 3840,
            height: 2160,
            refresh_mhz,
            interlaced,
        };
        assert_eq!(parse_mode_name("auto"), Ok(ModeName::Auto));
        assert_eq!(parse_mode_name("3840x2160@30"), Ok(uhd(30_000, false)));
        assert_eq!(parse_mode_name("3840x2160p29.97"), Ok(uhd(29_970, false)));
        assert_eq!(parse_mode_name("3840x2160p23.976"), Ok(uhd(23_976, false)));
        assert_eq!(parse_mode_name("3840x2160i60"), Ok(uhd(60_000, true)));
        assert!(parse_mode_name("4k").is_err());
    }

    use super::*;

    #[test]
    fn the_signal_tolerance_takes_its_three_names_and_refuses_the_rest() {
        use clap::Parser;
        use mediabox_core::LiveSignalTolerance;
        for tolerance in LiveSignalTolerance::ALL {
            let args = Args::try_parse_from(["mediaboxctl", "media", "live-signal-tolerance", tolerance.arg()]).unwrap();
            assert_eq!(to_request(&args.command), Request::LiveSignalToleranceSet { tolerance });
        }
        for unknown in ["max", "Low", "dengeli", ""] {
            assert!(Args::try_parse_from(["mediaboxctl", "media", "live-signal-tolerance", unknown]).is_err(), "{unknown:?}");
        }
    }

    #[test]
    fn cec_set_names_every_panel_row_and_refuses_the_rest() {
        use mediabox_core::{CecChange, CecPowerTarget, CecSourceLost};
        assert_eq!(cec_change("enabled", "off"), Ok(CecChange::Enabled(false)));
        assert_eq!(cec_change("remote", "on"), Ok(CecChange::RemoteControl(true)));
        assert_eq!(cec_change("restore-on-shutdown", "on"), Ok(CecChange::RestorePowerOnShutdown(true)));
        assert_eq!(cec_change("power-target", "tv-audio"), Ok(CecChange::PowerTarget(CecPowerTarget::TvAndAudioSystem)));
        assert_eq!(cec_change("power-target", "all"), Ok(CecChange::PowerTarget(CecPowerTarget::Broadcast)));
        assert_eq!(cec_change("source-lost", "standby"), Ok(CecChange::OnActiveSourceLost(CecSourceLost::Standby)));
        assert!(cec_change("enabled", "yes").is_err());
        assert!(cec_change("volume", "on").is_err());
    }

    #[test]
    fn cec_status_marks_kept_settings_while_off() {
        let off = mediabox_core::CecSettings { enabled: false, ..Default::default() };
        let lines = cec_settings_lines(&off);
        assert_eq!(lines[0], "HDMI-CEC: kapalı");
        assert!(lines[1..].iter().all(|line| line.contains("saklanıyor")));
        let on = cec_settings_lines(&mediabox_core::CecSettings::default());
        assert!(on.iter().all(|line| !line.contains("saklanıyor")));
    }
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn json_mode_is_machine_readable() {
        let response = Response::success(serde_json::json!({"value":1}));
        let text = serde_json::to_string(&response).unwrap();
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["ok"], true);
    }

    #[tokio::test]
    async fn unavailable_daemon_is_explicit_error() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = PathBuf::from(format!("/tmp/mediaboxctl-missing-{nonce}.sock"));
        let error = execute(&path, Request::Status)
            .await
            .unwrap_err()
            .to_string();
        assert!(!error.is_empty());
    }

    fn rendered(value: &Value) -> String {
        let mut out = Vec::new();
        render(value, &mut out).expect("render");
        String::from_utf8(out).expect("utf-8")
    }

    #[test]
    fn media_status_is_not_rendered_as_a_cec_adapter() {
        // The regression: this payload carries `available`, which used to be
        // enough to send it down the CEC branch and print an empty adapter.
        let response = Response::success(serde_json::json!({
            "available": true,
            "provider": {
                "authenticated": false,
                "addonCount": 7,
                "streamingServer": {"reachable": true, "version": "4.21.0"}
            },
            "capabilityProfile": "rk3588_orangepi5_production",
            "sessions": 0,
            "torrentNetwork": {"status": "TORRENT_NETWORK_BLOCKED"}
        }));
        let text = rendered(&serde_json::to_value(&response).unwrap());
        assert!(text.contains("Medya: hazır"), "{text}");
        assert!(text.contains("rk3588_orangepi5_production"), "{text}");
        assert!(text.contains("7 eklenti"), "{text}");
        assert!(text.contains("TORRENT_NETWORK_BLOCKED"), "{text}");
        assert!(!text.contains("CEC adaptörü"), "{text}");
        assert!(!text.contains("Fiziksel adres"), "{text}");
    }

    #[test]
    fn cec_status_still_renders_as_a_cec_adapter() {
        let response = Response::success(serde_json::json!({
            "available": true,
            "adapter": "/dev/cec0",
            "physical_address": "2.0.0.0",
            "logical_addresses": [4],
            "known_devices": [],
        }));
        let text = rendered(&serde_json::to_value(&response).unwrap());
        assert!(text.contains("CEC adaptörü: /dev/cec0"), "{text}");
        assert!(text.contains("Fiziksel adres: 2.0.0.0"), "{text}");
        assert!(!text.contains("Medya:"), "{text}");
    }

    #[test]
    fn an_unavailable_media_worker_says_so() {
        let response = Response::success(serde_json::json!({
            "available": false,
            "error": {"code": "MEDIA_WORKER_UNAVAILABLE", "message": "bağlantı yok"}
        }));
        let text = rendered(&serde_json::to_value(&response).unwrap());
        assert!(text.contains("Medya: kullanılamıyor"), "{text}");
        assert!(text.contains("bağlantı yok"), "{text}");
    }

    #[test]
    fn surface_status_names_the_owner_of_the_display() {
        let response = Response::success(serde_json::json!({
            "active": "ui",
            "kodi_active": false,
            "ui_active": true,
            "ui_installed": true,
        }));
        let text = rendered(&serde_json::to_value(&response).unwrap());
        assert!(text.contains("Ekran: MediaBox arayüzü"), "{text}");
    }

    #[test]
    fn json_output_is_unchanged_by_the_formatter_fix() {
        // `--json` prints the response verbatim; the human renderer never runs.
        let response = Response::success(serde_json::json!({"available": true, "provider": {}}));
        let text = serde_json::to_string(&response).unwrap();
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["result"]["available"], true);
        assert!(parsed["result"].get("provider").is_some());
    }

    #[test]
    fn cli_maps_only_typed_commands() {
        assert_eq!(to_request(&Command::Status), Request::Status);
        assert_eq!(
            to_request(&Command::Kodi {
                command: KodiCommand::Seek { seconds: 30 }
            }),
            Request::KodiSeek { seconds: 30 }
        );
        assert_eq!(
            to_request(&Command::Media {
                command: MediaCommand::Search {
                    query: "Dune".into()
                }
            }),
            Request::MediaSearch {
                query: "Dune".into()
            }
        );
    }
}
