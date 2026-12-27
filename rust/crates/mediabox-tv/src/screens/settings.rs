//! What the box can be told, from the sofa.
//!
//! Categories down the left, the chosen one's contents on the right, and
//! the same rule as the rest of the interface: the remote is on exactly one
//! place at a time, crossing between the column and the right-hand side is
//! Left and Right, and Back always goes one level up, never a guess.
//!
//! A category's contents are cards and readings. A card does something or
//! leads somewhere — a page of its own on the same right-hand side (an account,
//! the display, the fan curve) or another screen (Wi-Fi, the diagnostics) — and
//! it is the only thing focus ever lands on. A reading only says what is true:
//! that the box is on the network, that CEC found the television, which
//! version this is. This is an appliance and the things worth changing from a
//! television remote are few; what belongs here is being able to *see* the
//! rest, and to act on the handful of things a person actually does.
//!
//! The destructive rows are the reason [`Action::confirms`] exists. Nothing on
//! this screen restarts or shuts down the appliance on one press.

use mediabox_core::{
    CecChange, CecPowerTarget, CecSettings, CecSourceLost, DISPLAY_SLEEP_MINUTES, FanStatus, LedMode,
    LiveReceiverStartupPolicy, LiveSignalTolerance, PowerChange, PowerSettings, SCREENSAVER_MINUTES, ScreensaverStyle,
};
use serde_json::Value;

use crate::appearance::{Curve, Interface, IntroPolicy, IntroSkip, Motion, MotionParam};
use crate::layout::Layout;
use crate::model::DisplayStatus;
use crate::pointer::{Aim, Zone};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Fetch the metered subtitle the "İndirilsin mi?" sheet was opened over
    /// (`NowPlaying::pending_fetch`): the viewer said yes to the download.
    FetchSubtitle,
    /// Put on the kept one of the metered provider's the "kullanılsın mı?"
    /// sheet was opened over (`NowPlaying::pending_fetch`).
    UseSubtitle,
    /// Opens the diagnostics screen.
    OpenDiagnostics,
    /// Opens the Wi-Fi screen, and the Bluetooth one. Both are their own route
    /// for the reason the account form is: a list of networks the size of the
    /// panel, and a letter grid under it, do not belong in the right-hand
    /// column of a two-pane screen.
    OpenWifi,
    OpenBluetooth,
    /// Opens the Stremio sign-in screen. The form lives on its own route
    /// because it needs a letter grid, and a letter grid does not fit in the
    /// right-hand column of a two-pane settings screen.
    OpenAccount,
    /// Disconnect the Stremio account. Somebody's add-ons stop being the ones
    /// this box uses, so it asks first.
    SignOut,
    /// OpenSubtitles.com's form on the account route: the application's
    /// key and an account, saved together.
    OpenSubtitles,
    /// Take the OpenSubtitles.com account away; asked first.
    OpenSubtitlesRemove,
    /// Opens the list of the lights' modes, with the one they are in marked.
    ChooseLeds,
    /// Set the board's indicator lights to this mode: what choosing one in
    /// that list does.
    SetLeds(LedMode),
    /// Opens the two faces of the home screen and these settings.
    ChooseLayout,
    /// Wear this face: what choosing one in that list does. The interface's
    /// own choice, kept by the application (`layout.rs`), applied at once.
    SetLayout(Layout),
    /// CEC: wake the television, or send it to standby. Neither touches this
    /// appliance's own power state — the daemon owns /dev/cec0 and this is a
    /// message to the panel.
    WakeTelevision,
    StandbyTelevision,
    /// Restart Kodi. Playback is somebody else's evening, so this confirms too.
    RestartPlayer,
    /// The appliance itself.
    Restart,
    Shutdown,
    /// Whether a film's frame rate chooses the display's refresh: turned to
    /// the other state.
    SetRefreshMatching(bool),
    /// One HDMI-CEC panel row, changed: the application sends the kept
    /// settings with this change.
    Cec(CecChange),
    /// Opens the list of power-control targets.
    ChooseCecTarget,
    /// Opens the two answers to the television going to another input.
    ChooseCecSourceLost,
    /// One of the power settings, changed: the application sends the kept
    /// settings with this change.
    Power(PowerChange),
    ChooseScreensaverWait,
    ChooseScreensaverStyle,
    ChooseDisplaySleep,
    /// Opens the live receiver's two startup methods.
    ChooseLiveStartup,
    /// Keep this startup method for the next receiver: what choosing one in
    /// that list does. Shown once the daemon has kept it, not before.
    SetLiveStartup(LiveReceiverStartupPolicy),
    /// Opens the three signal-loss tolerances.
    ChooseLiveTolerance,
    /// Keep this tolerance: what choosing one in that list does. Shown once
    /// the daemon has kept it, not before.
    SetLiveTolerance(LiveSignalTolerance),
    // ---- Arayüz ve Hareket: the interface's own, kept by the application
    // (`appearance.rs`) and applied at once.
    /// The opening on or off, at the switch-on.
    SetIntroEnabled(bool),
    ChooseIntroPolicy,
    SetIntroPolicy(IntroPolicy),
    ChooseIntroSkip,
    SetIntroSkip(IntroSkip),
    /// Plays the opening over this screen, now.
    PreviewIntro,
    SetReduced(bool),
    SetIcons(bool),
    /// One of the Motion Lab's parameters: its steps, and one of them, in
    /// hundredths.
    ChooseMotion(MotionParam),
    SetMotion(MotionParam, i32),
    ChooseCurve,
    SetCurve(Curve),
    /// The product's motion again; the opening's choices are left alone.
    ResetMotion,
}

impl Action {
    /// Whether choosing this row opens a confirmation rather than doing it.
    ///
    /// Everything that interrupts what is on the television, and everything
    /// that ends the session, is behind a second press on a sheet whose focus
    /// starts on "Vazgeç".
    pub fn confirms(self) -> bool {
        matches!(
            self,
            Action::RestartPlayer | Action::Restart | Action::Shutdown | Action::SignOut | Action::OpenSubtitlesRemove
        )
    }

    pub fn question(self) -> &'static str {
        match self {
            Action::RestartPlayer => "Oynatıcı yeniden başlatılsın mı?",
            Action::SignOut => "Stremio hesabının bağlantısı kesilsin mi?",
            Action::OpenSubtitlesRemove => "OpenSubtitles.com hesabı kaldırılsın mı?",
            Action::Restart => "Cihaz yeniden başlatılsın mı?",
            Action::Shutdown => "Cihaz kapatılsın mı?",
            _ => "",
        }
    }

    /// Whether this goes somewhere rather than doing something, and so carries
    /// a chevron.
    fn leads_somewhere(self) -> bool {
        matches!(
            self,
            Action::OpenDiagnostics
                | Action::OpenWifi
                | Action::OpenBluetooth
                | Action::OpenAccount
                | Action::OpenSubtitles
                | Action::ChooseLeds
                | Action::ChooseLayout
                | Action::ChooseCecTarget
                | Action::ChooseCecSourceLost
                | Action::ChooseScreensaverWait
                | Action::ChooseScreensaverStyle
                | Action::ChooseDisplaySleep
                | Action::ChooseLiveStartup
                | Action::ChooseLiveTolerance
                | Action::ChooseIntroPolicy
                | Action::ChooseIntroSkip
                | Action::ChooseMotion(_)
                | Action::ChooseCurve
        )
    }
}

/// A page a card opens on the same right-hand side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Playback,
    Account,
    /// The HDMI-CEC panel: a list page, so it sits with the other two.
    Cec,
    /// The display editor.
    Output,
    /// The fan curve editor.
    Cooling,
    /// The sound editor.
    Audio,
    /// One wired port's address. Last, because the list pages index arrays by
    /// their place and this is not one of them.
    Ethernet,
}

impl Page {
    pub fn title(self) -> &'static str {
        match self {
            Page::Playback => "Oynatma",
            Page::Account => "Hesaplar",
            Page::Cec => "HDMI-CEC",
            Page::Output => OUTPUT,
            Page::Cooling => COOLING,
            Page::Audio => AUDIO,
            Page::Ethernet => "Ethernet",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Page::Playback => "Oynatıcının durumu ve yeniden başlatılması",
            Page::Account => "Stremio ve OpenSubtitles.com",
            Page::Cec => "TV kumandası ve güç",
            Page::Output => "Çözünürlük, yenileme hızı ve renk",
            Page::Cooling => "Fan eğrisi ve işlemci sıcaklığı",
            Page::Audio => "Ses çıkışı, biçim ve ses seviyesi",
            Page::Ethernet => "Adres ayarı",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Page::Playback => "play",
            Page::Account => "user",
            Page::Cec => "remote",
            Page::Output => "monitor",
            Page::Cooling => "fan",
            Page::Audio => "speaker",
            Page::Ethernet => "network",
        }
    }

    /// Its own name for the interface's machinery, never shown: the emblem
    /// drawn beside it goes by it (ui/quiet/emblems.slint).
    pub fn id(self) -> &'static str {
        match self {
            Page::Playback => "playback",
            Page::Account => "account",
            Page::Cec => "cec",
            Page::Output => "output",
            Page::Cooling => "cooling",
            Page::Audio => "audio",
            Page::Ethernet => "ethernet",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// How a row is drawn, and whether focus can land on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Header,
    Reading,
    /// A card that leads somewhere.
    Link,
    /// A card that does something.
    Action,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Header => "header",
            Kind::Reading => "reading",
            Kind::Link => "link",
            Kind::Action => "action",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub label: String,
    pub value: String,
    /// "" for a reading, "good" / "warn" / "bad" for one that has a verdict.
    pub tone: String,
    pub header: bool,
    pub action: Option<Action>,
    pub page: Option<Page>,
    /// The wired port an Ethernet card opens.
    pub port: Option<String>,
    /// Drawn, greyed, and never focused or pressed: a setting that is kept
    /// but not in force, as everything under HDMI-CEC is while it is off.
    pub disabled: bool,
    /// An on/off setting, drawn as a switch rather than a word.
    pub toggle: Option<bool>,
}

/// The Wi-Fi door, with what the daemon could tell us without asking the
/// radio: whether the interface is up. Everything else — the network, the
/// signal, the address — is behind the door, because reading it costs a call
/// to `iw` and this row is composed every time the settings screen repaints.
fn wifi_row(diagnostics: Option<&Value>) -> Row {
    let state = text(diagnostics, "/wireless/wifi/state");
    let (value, tone) = match state.as_deref() {
        Some("yok") => ("Bu kartta yok".to_string(), "warn"),
        Some("kapalı") => ("Kapalı".to_string(), "warn"),
        Some("bağlı") => (
            text(diagnostics, "/wireless/wifi/ssid").unwrap_or_else(|| "Bağlı".into()),
            "",
        ),
        Some(_) => ("Bağlı değil".to_string(), ""),
        None => (String::new(), ""),
    };
    Row {
        value,
        tone: tone.into(),
        ..Row::act("Wi-Fi", Action::OpenWifi)
    }
}

fn bluetooth_row(diagnostics: Option<&Value>) -> Row {
    let state = text(diagnostics, "/wireless/bluetooth/state");
    let (value, tone) = match state.as_deref() {
        Some("yok") => ("Bu kartta yok".to_string(), "warn"),
        Some("kapalı") => ("Kapalı".to_string(), "warn"),
        Some("açık") => {
            let paired = text(diagnostics, "/wireless/bluetooth/paired")
                .and_then(|count| count.parse::<u32>().ok())
                .unwrap_or(0);
            // The daemon counts the controller's live links (hci0:N), not
            // its pairings: three paired devices, none on, read "Açık".
            match paired {
                0 => ("Açık".to_string(), ""),
                n => (format!("Açık · {n} aygıt bağlı"), ""),
            }
        }
        Some(_) | None => (String::new(), ""),
    };
    Row {
        value,
        tone: tone.into(),
        ..Row::act("Bluetooth", Action::OpenBluetooth)
    }
}

impl Row {
    fn reading(label: &str, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            tone: String::new(),
            header: false,
            action: None,
            page: None,
            port: None,
            disabled: false,
            toggle: None,
        }
    }

    fn toned(label: &str, value: impl Into<String>, tone: &str) -> Self {
        Self {
            tone: tone.into(),
            ..Row::reading(label, value)
        }
    }

    fn header(label: &str) -> Self {
        Self {
            header: true,
            ..Row::reading(label, "")
        }
    }

    fn act(label: &str, action: Action) -> Self {
        Self {
            action: Some(action),
            ..Row::reading(label, "")
        }
    }

    fn link(page: Page, value: impl Into<String>, tone: &str) -> Self {
        Self {
            page: Some(page),
            tone: tone.into(),
            ..Row::reading(page.title(), value)
        }
    }

    pub fn selectable(&self) -> bool {
        !self.disabled && (self.action.is_some() || self.page.is_some())
    }

    /// A verdict's colour is for a setting in force; a greyed one is drawn
    /// as plain text.
    fn disabled_if(self, disabled: bool) -> Self {
        if !disabled {
            return self;
        }
        Self { disabled, tone: String::new(), ..self }
    }

    pub fn kind(&self) -> Kind {
        if self.header {
            Kind::Header
        } else if self.page.is_some() || self.action.is_some_and(Action::leads_somewhere) {
            Kind::Link
        } else if self.action.is_some() {
            Kind::Action
        } else {
            Kind::Reading
        }
    }
}

pub struct Group {
    /// As `Page::id`: what it is, whatever it is called and wherever it stands.
    pub id: &'static str,
    pub title: String,
    pub blurb: &'static str,
    pub icon: &'static str,
    pub rows: Vec<Row>,
}

/// Where the remote is.
/// What a pointer is over on an editor page, as the page draws it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorTarget {
    Card(usize),
    Action(usize),
    Resolution(usize),
    Rate(usize),
    Colour(usize),
    Chip(usize),
    Cell(usize, usize),
    Picker(usize),
    Pad(usize, usize),
    Confirm(usize),
    /// The sound page's volume bar.
    Volume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    /// The category column.
    Sections,
    /// The chosen category's cards.
    Rows,
    /// A page a card opened.
    Page,
}

const PAGES: usize = 6;

/// Which short list is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChoiceKind {
    Leds,
    CecTarget,
    CecSourceLost,
    ScreensaverWait,
    ScreensaverStyle,
    DisplaySleep,
    LiveStartup,
    LiveTolerance,
    Layout,
    IntroPolicy,
    IntroSkip,
    Motion(MotionParam),
    Curve,
}

const SOURCE_LOST: [CecSourceLost; 2] = [CecSourceLost::StayOn, CecSourceLost::Standby];

/// A short list opened from a card, as the screen draws it.
#[derive(Debug, Clone, PartialEq)]
pub struct ChoiceView {
    pub title: String,
    pub note: String,
    pub focus: usize,
    /// (title, line under it, chosen now)
    pub items: Vec<(String, String, bool)>,
}

const SCREENSAVER_WAIT: &str = "Ekran koruyucu süresi";
const SCREENSAVER_STYLE: &str = "Ekran koruyucu";
const DISPLAY_SLEEP: &str = "Ekranı uykuya al";

const LIVE_STARTUP: &str = "Alıcı başlangıç yöntemi";

/// The card, and the list it opens, that choose the face of the home screen
/// and these settings.
pub const LAYOUT: &str = "Tema";

/// The category of the interface's own looks and motion.
pub const APPEARANCE: &str = "Arayüz ve Hareket";
const INTRO_POLICY: &str = "Oynatılma";
const INTRO_SKIP: &str = "Kumandayla atlama";

/// What each startup method means for the viewer, under its name. Neither
/// cuts the receiver's power, and neither line says so.
fn live_startup_line(policy: LiveReceiverStartupPolicy) -> &'static str {
    match policy {
        LiveReceiverStartupPolicy::FullInit => "Daha uzun açılır; alıcı her seferinde sıfırdan hazırlanır.",
        LiveReceiverStartupPolicy::ResumeIfValid => "Uygunsa hızlı açılır; değilse tam başlatılır.",
    }
}

const LIVE_TOLERANCE: &str = "Sinyal bozulmasına tolerans";

/// What each tolerance means for the viewer, under its name.
fn live_tolerance_line(tolerance: LiveSignalTolerance) -> &'static str {
    match tolerance {
        LiveSignalTolerance::Low => "Sinyal kaybında görüntüyü ve sesi hemen gizler.",
        LiveSignalTolerance::Balanced => "Kısa sinyal dalgalanmalarını ekrana yansıtmadan toparlanmayı bekler.",
        LiveSignalTolerance::High => "Yayın çözülebildiği sürece görüntüyü korur; kısa süreli bozulmalar görülebilir.",
    }
}

/// What each of the lights' modes does, in the list that chooses one.
fn led_line(mode: LedMode) -> &'static str {
    match mode {
        LedMode::Off => "Yeşil ve mavi led söner",
        LedMode::On => "Sürekli yanar",
        LedMode::Heartbeat => "Kalp atışı gibi yanıp söner — kartın kendi ayarı",
    }
}

pub struct Settings {
    pub groups: Vec<Group>,
    pub section: usize,
    pub pane: Pane,
    positions: Vec<usize>,
    /// The page open on the right-hand side while `pane` is `Page`.
    page: Option<Page>,
    /// The rows of the pages that are lists, composed with everything else.
    page_rows: [Vec<Row>; PAGES],
    page_positions: [usize; PAGES],
    /// The mode the lights are in, when the board has lights anybody can set.
    leds: Option<LedMode>,
    /// A short list, open, with the remote on this option.
    choice: Option<usize>,
    choice_kind: ChoiceKind,
    /// The HDMI-CEC panel as the daemon last reported it.
    cec: Option<CecSettings>,
    /// The power settings, as the daemon last kept them.
    power: Option<PowerSettings>,
    /// The live receiver's startup method, as the daemon last kept it.
    live_startup: Option<LiveReceiverStartupPolicy>,
    /// The signal-loss tolerance, as the daemon last kept it.
    live_tolerance: Option<LiveSignalTolerance>,
    /// The face the home screen and these settings wear.
    layout: Layout,
    /// The motion and the opening, as the application keeps them.
    appearance: Interface,
    /// The fan curve editor, which is the whole of the "Soğutma" page: a
    /// graph and a list of points rather than rows of readings.
    pub cooling: super::cooling::Cooling,
    /// The display editor, which is the whole of the "Ekran" page.
    pub output: super::output::Output,
    /// One wired port's address editor: the "Ethernet" pages.
    pub ethernet: super::ethernet::Ethernet,
    /// The sound editor, the whole of the "Ses" page.
    pub audio: super::audio::Audio,
    /// A press the sound editor made while moving -- Left and Right on the
    /// volume -- for the application to send.
    audio_press: Option<super::audio::Press>,
}

impl Settings {
    pub fn new() -> Self {
        let mut settings = Self {
            groups: Vec::new(),
            section: 0,
            pane: Pane::Sections,
            positions: Vec::new(),
            page: None,
            page_rows: Default::default(),
            page_positions: [0; PAGES],
            leds: None,
            choice: None,
            choice_kind: ChoiceKind::Leds,
            cec: None,
            power: None,
            live_startup: None,
            live_tolerance: None,
            layout: Layout::Classic,
            appearance: Interface::default(),
            cooling: super::cooling::Cooling::new(),
            output: super::output::Output::new(),
            ethernet: super::ethernet::Ethernet::new(),
            audio: super::audio::Audio::new(),
            audio_press: None,
        };
        settings.compose(None, None, None);
        settings
    }

    /// The page on screen, if one is.
    pub fn page(&self) -> Option<Page> {
        if self.pane == Pane::Page { self.page } else { None }
    }

    /// Whether the rows on the right are a list page's rather than the
    /// category's.
    fn in_list_page(&self) -> bool {
        matches!(self.page(), Some(Page::Playback | Page::Account | Page::Cec))
    }

    pub fn row_index(&self) -> usize {
        match self.page() {
            Some(page) if self.in_list_page() => self.page_positions[page.index()],
            _ => self.positions.get(self.section).copied().unwrap_or(0),
        }
    }

    /// The rows on the right-hand side: a list page's, or the category's.
    pub fn rows(&self) -> &[Row] {
        match self.page() {
            Some(page) if self.in_list_page() => &self.page_rows[page.index()],
            _ => self
                .groups
                .get(self.section)
                .map(|g| g.rows.as_slice())
                .unwrap_or(&[]),
        }
    }

    pub fn focused(&self) -> Option<&Row> {
        self.rows().get(self.row_index())
    }

    /// The page's name in the column: its own, or the port's.
    pub fn page_label(&self) -> String {
        match self.page() {
            Some(Page::Ethernet) => self.ethernet.title().to_string(),
            Some(page) => page.title().to_string(),
            None => String::new(),
        }
    }

    /// What is on screen, by its own id: the page, or the category.
    pub fn scene(&self) -> &'static str {
        match self.page() {
            Some(page) => page.id(),
            None => self.groups.get(self.section).map_or("", |group| group.id),
        }
    }

    /// What the right-hand side is headed with.
    pub fn heading(&self) -> (String, String) {
        match self.page() {
            Some(Page::Output) if self.output.advanced() => {
                ("Gelişmiş ekran ayarları".into(), self.output.sink_line())
            }
            Some(Page::Ethernet) => (
                self.ethernet.title().to_string(),
                format!("Adres ayarı · {}", self.ethernet.port()),
            ),
            Some(page) => (page.title().into(), page.blurb().into()),
            None => self
                .groups
                .get(self.section)
                .map(|g| (g.title.clone(), g.blurb.to_string()))
                .unwrap_or_default(),
        }
    }

    fn set_row_index(&mut self, at: usize) {
        match self.page() {
            Some(page) if self.in_list_page() => self.page_positions[page.index()] = at,
            _ => {
                if let Some(slot) = self.positions.get_mut(self.section) {
                    *slot = at;
                }
            }
        }
    }

    /// The category a pointer is over: the remote on it in the column, as
    /// Up and Down would put it there. Only while the column lists the
    /// categories -- not inside a page, nor under an open list.
    pub fn point_section(&mut self, index: usize) -> Aim {
        if self.choice.is_some() || self.pane == Pane::Page || index >= self.groups.len() {
            return Aim::Refused;
        }
        let mut place = (self.pane, self.section);
        let aim = Aim::set(&mut place, (Pane::Sections, index), true);
        (self.pane, self.section) = place;
        aim
    }

    /// The card a pointer is over: the remote on it, as Right and Down would
    /// put it there. A line that cannot be pressed, an editor's page and the
    /// rows under an open list take nothing.
    pub fn point_row(&mut self, index: usize) -> Aim {
        if self.choice.is_some()
            || (self.pane == Pane::Page && !self.in_list_page())
            || !self.rows().get(index).is_some_and(Row::selectable)
        {
            return Aim::Refused;
        }
        let before = (self.pane, self.row_index());
        if self.pane == Pane::Sections {
            self.pane = Pane::Rows;
        }
        self.set_row_index(index);
        if before == (self.pane, self.row_index()) {
            Aim::Here
        } else {
            Aim::Moved
        }
    }

    /// The option of an open list a pointer is over.
    pub fn point_choice(&mut self, index: usize) -> Aim {
        let count = self.choice_len();
        match self.choice.as_mut() {
            Some(at) => Aim::set(at, index, index < count),
            None => Aim::Refused,
        }
    }

    /// The open editor page's own focus onto what a pointer is over.
    pub fn point_editor(&mut self, target: EditorTarget) -> Aim {
        match self.page() {
            Some(Page::Audio) => self.audio.point(target),
            Some(Page::Ethernet) => self.ethernet.point(target),
            Some(Page::Output) => self.output.point(target),
            Some(Page::Cooling) => self.cooling.point(target),
            _ => Aim::Refused,
        }
    }

    /// Whether something is over the page -- a list opened from a card, or
    /// an editor's own list, pad or question -- and is all a pointer reaches.
    pub fn modal(&self) -> bool {
        self.choice.is_some()
            || match self.page() {
                Some(Page::Audio) => self.audio.modal(),
                Some(Page::Ethernet) => self.ethernet.modal(),
                Some(Page::Output) => self.output.modal(),
                Some(Page::Cooling) => self.cooling.modal(),
                _ => false,
            }
    }

    /// Whether a list opened from a card holds the remote.
    pub fn choosing(&self) -> bool {
        self.choice.is_some()
    }

    /// Opens the lights' list on the mode they are in now. Nothing changes
    /// until one is chosen.
    pub fn open_choice(&mut self) -> bool {
        let Some(mode) = self.leds else { return false };
        self.choice = Some(LedMode::ALL.iter().position(|m| *m == mode).unwrap_or(0));
        self.choice_kind = ChoiceKind::Leds;
        true
    }

    /// Opens the power-control targets on the one kept. Not with CEC off:
    /// the row is not pressable then, and this is the second lock.
    pub fn open_cec_choice(&mut self) -> bool {
        let Some(settings) = self.cec.filter(|settings| settings.enabled) else { return false };
        self.choice = Some(
            CecPowerTarget::ALL.iter().position(|t| *t == settings.power_target).unwrap_or(0),
        );
        self.choice_kind = ChoiceKind::CecTarget;
        true
    }

    /// Opens what to do when the television goes to another input.
    pub fn open_cec_source_lost(&mut self) -> bool {
        let Some(settings) = self.cec.filter(|settings| settings.enabled) else { return false };
        self.choice = Some(
            SOURCE_LOST.iter().position(|lost| *lost == settings.on_active_source_lost).unwrap_or(0),
        );
        self.choice_kind = ChoiceKind::CecSourceLost;
        true
    }

    fn open_power(&mut self, kind: ChoiceKind, at: impl FnOnce(&PowerSettings) -> Option<usize>) -> bool {
        let Some(settings) = self.power else { return false };
        self.choice = Some(at(&settings).unwrap_or(0));
        self.choice_kind = kind;
        true
    }

    /// Opens the screensaver's waits, "Kapalı" last, on the one in force.
    pub fn open_screensaver_wait(&mut self) -> bool {
        self.open_power(ChoiceKind::ScreensaverWait, |settings| {
            if !settings.screensaver {
                return Some(SCREENSAVER_MINUTES.len());
            }
            SCREENSAVER_MINUTES.iter().position(|wait| *wait == settings.screensaver_minutes)
        })
    }

    pub fn open_screensaver_style(&mut self) -> bool {
        self.open_power(ChoiceKind::ScreensaverStyle, |settings| {
            ScreensaverStyle::ALL.iter().position(|style| *style == settings.screensaver_style)
        })
    }

    pub fn open_display_sleep(&mut self) -> bool {
        self.open_power(ChoiceKind::DisplaySleep, |settings| {
            DISPLAY_SLEEP_MINUTES.iter().position(|wait| *wait == settings.display_sleep_minutes)
        })
    }

    /// Opens the startup methods on the one the daemon keeps. Nothing
    /// changes until one is chosen and the daemon has kept it.
    pub fn open_live_startup(&mut self) -> bool {
        let Some(policy) = self.live_startup else { return false };
        self.choice = Some(LiveReceiverStartupPolicy::ALL.iter().position(|p| *p == policy).unwrap_or(0));
        self.choice_kind = ChoiceKind::LiveStartup;
        true
    }

    /// Opens the tolerances on the one the daemon keeps.
    pub fn open_live_tolerance(&mut self) -> bool {
        let Some(tolerance) = self.live_tolerance else { return false };
        self.choice = Some(LiveSignalTolerance::ALL.iter().position(|t| *t == tolerance).unwrap_or(0));
        self.choice_kind = ChoiceKind::LiveTolerance;
        true
    }

    /// The face in use, shown on its card. The application keeps it; this
    /// only draws it and offers the other.
    pub fn set_layout(&mut self, layout: Layout) {
        self.layout = layout;
        for row in self.groups.iter_mut().flat_map(|group| group.rows.iter_mut()) {
            if row.action == Some(Action::ChooseLayout) {
                row.value = layout.label().into();
            }
        }
    }

    /// The motion and the opening in force, drawn on their cards.
    pub fn set_appearance(&mut self, appearance: Interface) {
        self.appearance = appearance;
        if let Some(group) = self.groups.iter_mut().find(|group| group.id == "motion") {
            group.rows = appearance_rows(&appearance);
        }
        self.set_layout(self.layout);
        if self.pane == Pane::Rows && self.groups.get(self.section).is_some_and(|g| g.id == "motion") {
            self.settle(1);
        }
    }

    pub fn open_intro_policy(&mut self) -> bool {
        self.choice = Some(IntroPolicy::ALL.iter().position(|p| *p == self.appearance.intro.policy).unwrap_or(0));
        self.choice_kind = ChoiceKind::IntroPolicy;
        true
    }

    pub fn open_intro_skip(&mut self) -> bool {
        self.choice = Some(IntroSkip::ALL.iter().position(|p| *p == self.appearance.intro.skip).unwrap_or(0));
        self.choice_kind = ChoiceKind::IntroSkip;
        true
    }

    pub fn open_motion(&mut self, param: MotionParam) -> bool {
        self.choice = Some(param.nearest(&self.appearance.motion));
        self.choice_kind = ChoiceKind::Motion(param);
        true
    }

    pub fn open_curve(&mut self) -> bool {
        self.choice = Some(Curve::ALL.iter().position(|c| *c == self.appearance.motion.curve).unwrap_or(0));
        self.choice_kind = ChoiceKind::Curve;
        true
    }

    /// Opens the two faces on the one in use.
    pub fn open_layout_choice(&mut self) -> bool {
        self.choice = Some(Layout::ALL.iter().position(|l| *l == self.layout).unwrap_or(0));
        self.choice_kind = ChoiceKind::Layout;
        true
    }

    fn choice_len(&self) -> usize {
        match self.choice_kind {
            ChoiceKind::Layout => Layout::ALL.len(),
            ChoiceKind::IntroPolicy => IntroPolicy::ALL.len(),
            ChoiceKind::IntroSkip => IntroSkip::ALL.len(),
            ChoiceKind::Motion(param) => param.steps().len(),
            ChoiceKind::Curve => Curve::ALL.len(),
            ChoiceKind::ScreensaverWait => SCREENSAVER_MINUTES.len() + 1,
            ChoiceKind::ScreensaverStyle => ScreensaverStyle::ALL.len(),
            ChoiceKind::DisplaySleep => DISPLAY_SLEEP_MINUTES.len(),
            ChoiceKind::LiveTolerance => LiveSignalTolerance::ALL.len(),
            ChoiceKind::LiveStartup => LiveReceiverStartupPolicy::ALL.len(),
            ChoiceKind::Leds => LedMode::ALL.len(),
            ChoiceKind::CecTarget => CecPowerTarget::ALL.len(),
            ChoiceKind::CecSourceLost => SOURCE_LOST.len(),
        }
    }

    /// Ok in the list: the option under the focus, to be set. The list closes.
    pub fn choose(&mut self) -> Option<Action> {
        let at = self.choice.take()?;
        match self.choice_kind {
            ChoiceKind::Layout => {
                let layout = Layout::ALL.get(at).copied()?;
                (self.layout != layout).then_some(Action::SetLayout(layout))
            }
            ChoiceKind::IntroPolicy => {
                let policy = IntroPolicy::ALL.get(at).copied()?;
                (self.appearance.intro.policy != policy).then_some(Action::SetIntroPolicy(policy))
            }
            ChoiceKind::IntroSkip => {
                let skip = IntroSkip::ALL.get(at).copied()?;
                (self.appearance.intro.skip != skip).then_some(Action::SetIntroSkip(skip))
            }
            ChoiceKind::Motion(param) => {
                let step = param.steps().get(at).copied()?;
                let now = (param.get(&self.appearance.motion) * 100.0).round() as i32;
                (now != step).then_some(Action::SetMotion(param, step))
            }
            ChoiceKind::Curve => {
                let curve = Curve::ALL.get(at).copied()?;
                (self.appearance.motion.curve != curve).then_some(Action::SetCurve(curve))
            }
            ChoiceKind::ScreensaverWait | ChoiceKind::ScreensaverStyle | ChoiceKind::DisplaySleep => {
                let change = match self.choice_kind {
                    ChoiceKind::ScreensaverWait => SCREENSAVER_MINUTES
                        .get(at)
                        .map_or(PowerChange::Screensaver(false), |wait| PowerChange::ScreensaverMinutes(*wait)),
                    ChoiceKind::ScreensaverStyle => {
                        PowerChange::ScreensaverStyle(ScreensaverStyle::ALL.get(at).copied()?)
                    }
                    _ => PowerChange::DisplaySleepMinutes(DISPLAY_SLEEP_MINUTES.get(at).copied()?),
                };
                let kept = self.power?;
                (kept.with(change) != kept).then_some(Action::Power(change))
            }
            ChoiceKind::LiveStartup => {
                let policy = LiveReceiverStartupPolicy::ALL.get(at).copied()?;
                (self.live_startup? != policy).then_some(Action::SetLiveStartup(policy))
            }
            ChoiceKind::LiveTolerance => {
                let tolerance = LiveSignalTolerance::ALL.get(at).copied()?;
                (self.live_tolerance? != tolerance).then_some(Action::SetLiveTolerance(tolerance))
            }
            ChoiceKind::Leds => {
                let mode = LedMode::ALL.get(at).copied()?;
                (self.leds != Some(mode)).then_some(Action::SetLeds(mode))
            }
            ChoiceKind::CecTarget => {
                let target = CecPowerTarget::ALL.get(at).copied()?;
                let settings = self.cec.filter(|settings| settings.enabled)?;
                (settings.power_target != target).then_some(Action::Cec(CecChange::PowerTarget(target)))
            }
            ChoiceKind::CecSourceLost => {
                let lost = SOURCE_LOST.get(at).copied()?;
                let settings = self.cec.filter(|settings| settings.enabled)?;
                (settings.on_active_source_lost != lost)
                    .then_some(Action::Cec(CecChange::OnActiveSourceLost(lost)))
            }
        }
    }

    pub fn choice_view(&self) -> Option<ChoiceView> {
        let focus = self.choice?;
        let intro = self.appearance.intro;
        let motion = self.appearance.motion;
        match self.choice_kind {
            ChoiceKind::IntroPolicy => {
                return Some(ChoiceView {
                    title: INTRO_POLICY.into(),
                    note: "Cihaz açılırken oynatılır.".into(),
                    focus,
                    items: IntroPolicy::ALL
                        .iter()
                        .map(|p| (p.label().to_string(), p.line().to_string(), intro.policy == *p))
                        .collect(),
                });
            }
            ChoiceKind::IntroSkip => {
                return Some(ChoiceView {
                    title: INTRO_SKIP.into(),
                    note: String::new(),
                    focus,
                    items: IntroSkip::ALL
                        .iter()
                        .map(|k| (k.label().to_string(), k.line().to_string(), intro.skip == *k))
                        .collect(),
                });
            }
            ChoiceKind::Motion(param) => {
                let now = (param.get(&motion) * 100.0).round() as i32;
                return Some(ChoiceView {
                    title: param.label().into(),
                    note: param.line().into(),
                    focus,
                    items: param
                        .steps()
                        .iter()
                        .map(|&step| {
                            let line = if step == 100 { "Ürünün değeri" } else { "" };
                            (crate::appearance::times(step as f32 / 100.0), line.to_string(), now == step)
                        })
                        .collect(),
                });
            }
            ChoiceKind::Curve => {
                return Some(ChoiceView {
                    title: "Eğri".into(),
                    note: String::new(),
                    focus,
                    items: Curve::ALL
                        .iter()
                        .map(|c| (c.label().to_string(), String::new(), motion.curve == *c))
                        .collect(),
                });
            }
            ChoiceKind::ScreensaverWait | ChoiceKind::ScreensaverStyle | ChoiceKind::DisplaySleep => {
                use mediabox_core::power::minutes_label;
                let kept = self.power?;
                let item = |title: String, chosen: bool| (title, String::new(), chosen);
                let (title, items) = match self.choice_kind {
                    ChoiceKind::ScreensaverWait => (
                        SCREENSAVER_WAIT,
                        SCREENSAVER_MINUTES
                            .iter()
                            .map(|wait| {
                                item(minutes_label(*wait), kept.screensaver && kept.screensaver_minutes == *wait)
                            })
                            .chain(std::iter::once(item("Kapalı".into(), !kept.screensaver)))
                            .collect(),
                    ),
                    ChoiceKind::ScreensaverStyle => (
                        SCREENSAVER_STYLE,
                        ScreensaverStyle::ALL
                            .iter()
                            .map(|style| item(style.label().into(), kept.screensaver_style == *style))
                            .collect(),
                    ),
                    _ => (
                        DISPLAY_SLEEP,
                        DISPLAY_SLEEP_MINUTES
                            .iter()
                            .map(|wait| item(minutes_label(*wait), kept.display_sleep_minutes == *wait))
                            .collect::<Vec<_>>(),
                    ),
                };
                return Some(ChoiceView { title: title.into(), note: String::new(), focus, items });
            }
            _ => {}
        }
        if self.choice_kind == ChoiceKind::Layout {
            return Some(ChoiceView {
                title: LAYOUT.into(),
                note: String::new(),
                focus,
                items: Layout::ALL
                    .iter()
                    .map(|layout| (layout.label().to_string(), String::new(), self.layout == *layout))
                    .collect(),
            });
        }
        if self.choice_kind == ChoiceKind::LiveStartup {
            return Some(ChoiceView {
                title: LIVE_STARTUP.into(),
                note: String::new(),
                focus,
                items: LiveReceiverStartupPolicy::ALL
                    .iter()
                    .map(|policy| {
                        (policy.label().to_string(), live_startup_line(*policy).to_string(), self.live_startup == Some(*policy))
                    })
                    .collect(),
            });
        }
        if self.choice_kind == ChoiceKind::LiveTolerance {
            return Some(ChoiceView {
                title: LIVE_TOLERANCE.into(),
                note: String::new(),
                focus,
                items: LiveSignalTolerance::ALL
                    .iter()
                    .map(|t| (t.label().to_string(), live_tolerance_line(*t).to_string(), self.live_tolerance == Some(*t)))
                    .collect(),
            });
        }
        if self.choice_kind == ChoiceKind::CecSourceLost {
            let kept = self.cec.map(|settings| settings.on_active_source_lost);
            return Some(ChoiceView {
                title: "Başka girişe geçilince".into(),
                note: String::new(),
                focus,
                items: SOURCE_LOST
                    .iter()
                    .map(|lost| (lost.label().to_string(), String::new(), kept == Some(*lost)))
                    .collect(),
            });
        }
        if self.choice_kind == ChoiceKind::CecTarget {
            let kept = self.cec.map(|settings| settings.power_target);
            return Some(ChoiceView {
                title: "Kapatma hedefi".into(),
                note: String::new(),
                focus,
                items: CecPowerTarget::ALL
                    .iter()
                    .map(|target| (target.label().to_string(), String::new(), kept == Some(*target)))
                    .collect(),
            });
        }
        Some(ChoiceView {
            title: "Yeşil ve mavi led".into(),
            note: "Kırmızı led donanımdan yanar; bu seçim onu etkilemez.".into(),
            focus,
            items: LedMode::ALL
                .iter()
                .map(|mode| (mode.label().to_string(), led_line(*mode).to_string(), self.leds == Some(*mode)))
                .collect(),
        })
    }

    pub fn step(&mut self, dx: i32, dy: i32) -> bool {
        if let Some(at) = self.choice {
            if dy == 0 {
                return false;
            }
            let next = (at as i32 + dy).clamp(0, self.choice_len() as i32 - 1) as usize;
            self.choice = Some(next);
            return next != at;
        }
        match self.pane {
            Pane::Page => match self.page {
                // The editors have their own lists and buttons; this only
                // hands the remote over and takes it back.
                Some(Page::Output) => match self.output.step(dx, dy) {
                    super::output::Nav::Moved => true,
                    super::output::Nav::Unchanged => false,
                    super::output::Nav::Leave => {
                        self.close_page();
                        true
                    }
                },
                Some(Page::Ethernet) => match self.ethernet.step(dx, dy) {
                    super::ethernet::Nav::Moved => true,
                    super::ethernet::Nav::Unchanged => false,
                    super::ethernet::Nav::Leave => {
                        self.close_page();
                        true
                    }
                },
                Some(Page::Audio) => match self.audio.step(dx, dy) {
                    super::audio::Nav::Moved => true,
                    super::audio::Nav::Unchanged => false,
                    super::audio::Nav::Leave => {
                        self.close_page();
                        true
                    }
                    super::audio::Nav::Send(press) => {
                        self.audio_press = Some(press);
                        false
                    }
                },
                Some(Page::Cooling) => match self.cooling.step(dx, dy) {
                    super::cooling::Nav::Moved => true,
                    super::cooling::Nav::Unchanged => false,
                    super::cooling::Nav::Leave => {
                        self.close_page();
                        true
                    }
                },
                Some(_) => {
                    if dx < 0 {
                        self.close_page();
                        return true;
                    }
                    self.move_rows(dy)
                }
                None => false,
            },
            Pane::Rows => {
                if dx < 0 {
                    self.pane = Pane::Sections;
                    return true;
                }
                self.move_rows(dy)
            }
            Pane::Sections => {
                if dx > 0 {
                    return self.enter_rows();
                }
                if dx < 0 || dy == 0 {
                    return false;
                }
                let next =
                    (self.section as i32 + dy).clamp(0, self.groups.len() as i32 - 1) as usize;
                if next == self.section {
                    return false;
                }
                self.section = next;
                true
            }
        }
    }

    /// From the column onto the category's first card, or where the remote
    /// was last time. A category with nothing to press keeps the remote on the
    /// column: focus sitting on a line that does nothing is focus a viewer
    /// cannot trust.
    fn enter_rows(&mut self) -> bool {
        let rows = self.groups.get(self.section).map_or(&[][..], |g| g.rows.as_slice());
        if !rows.iter().any(Row::selectable) {
            return false;
        }
        self.pane = Pane::Rows;
        self.settle(1);
        true
    }

    /// The list Up and Down walk now, by its targets' zone: the short list a
    /// card opened, the rows (which the column leads into), or what the open
    /// editor says. None where they walk no list -- a number pad, a question,
    /// the fan's table.
    pub fn list(&self) -> Option<Zone> {
        if self.choice.is_some() {
            return Some(Zone::SettingsChoice);
        }
        match self.page() {
            Some(Page::Audio) => Some(self.audio.list()),
            Some(Page::Ethernet) => self.ethernet.list(),
            Some(Page::Output) => self.output.list(),
            Some(Page::Cooling) => None,
            Some(Page::Playback | Page::Account | Page::Cec) | None => Some(Zone::SettingsRows),
        }
    }

    /// Quiet OS's wheel over the rows: the focus walks them a row a step, as
    /// Down and Up do. From the column the first step goes into the rows.
    /// Not under an open list, nor on an editor's page, which has its own.
    pub fn wheel_rows(&mut self, steps: i32) -> bool {
        if steps == 0 || self.choice.is_some() || (self.pane == Pane::Page && !self.in_list_page()) {
            return false;
        }
        let mut left = steps.unsigned_abs();
        let mut moved = false;
        if self.pane == Pane::Sections {
            if !self.enter_rows() {
                return false;
            }
            moved = true;
            left -= 1;
        }
        for _ in 0..left {
            moved |= self.move_rows(steps.signum());
        }
        moved
    }

    fn move_rows(&mut self, dy: i32) -> bool {
        if dy == 0 {
            return false;
        }
        let before = self.row_index();
        if let Some(at) = next_selectable(self.rows(), before as i32 + dy, dy) {
            self.set_row_index(at);
        }
        self.row_index() != before
    }

    /// Lands on the nearest row that can actually be chosen.
    ///
    /// A settings screen is mostly readings, and rows that are only
    /// information are stepped over.
    fn settle(&mut self, direction: i32) {
        let start = self.row_index() as i32;
        let found = next_selectable(self.rows(), start, direction)
            .or_else(|| next_selectable(self.rows(), start, -direction));
        if let Some(at) = found {
            self.set_row_index(at);
        }
    }

    /// Opens the page a card leads to. An editor with nothing to edit does
    /// not open: its card is a reading that says why in the first place.
    pub fn open(&mut self, page: Page) -> bool {
        match page {
            Page::Output => {
                if !self.output.available() {
                    return false;
                }
                self.output.enter();
            }
            Page::Cooling => {
                if !self.cooling.available() {
                    return false;
                }
                self.cooling.enter();
            }
            Page::Audio => {
                if !self.audio.available() {
                    return false;
                }
                self.audio.enter();
            }
            Page::Ethernet => {
                let Some(row) = self.focused().filter(|row| row.page == Some(Page::Ethernet)) else {
                    return false;
                };
                let (port, title) = (row.port.clone().unwrap_or_default(), row.label.clone());
                if !self.ethernet.open(&port, &title) {
                    return false;
                }
            }
            Page::Playback | Page::Account | Page::Cec => {}
        }
        self.page = Some(page);
        self.pane = Pane::Page;
        if self.in_list_page() {
            self.settle(1);
        }
        true
    }

    fn close_page(&mut self) {
        self.pane = Pane::Rows;
        self.page = None;
    }

    /// Back, once the editor on screen has had its say: one level up. False
    /// on the column itself, where Back leaves the screen.
    pub fn back(&mut self) -> bool {
        if self.choice.take().is_some() {
            return true;
        }
        match self.pane {
            Pane::Page => {
                self.close_page();
                true
            }
            Pane::Rows => {
                self.pane = Pane::Sections;
                true
            }
            Pane::Sections => false,
        }
    }

    /// Rebuilt from whatever the control plane last answered. Keeps the pane,
    /// the page and every position, because this runs on a timer.
    pub fn compose(
        &mut self,
        status: Option<&Value>,
        diagnostics: Option<&Value>,
        display: Option<&DisplayStatus>,
    ) {
        self.cooling.load(fan_status(status));
        self.output.load(output_status(status));
        self.ethernet.load(ethernet_status(status));
        self.audio.load(audio_status(status));
        self.leds = led_mode(status);
        self.cec = cec_status(status).map(|cec| cec.settings);
        self.power = power_status(status).map(|power| power.settings);
        self.live_startup = live_startup(status);
        self.live_tolerance = live_receiver(status).map(|settings| settings.signal_tolerance);
        // Lights that stopped answering have nothing left to choose, and a
        // CEC turned off has no target to choose.
        match self.choice_kind {
            ChoiceKind::Leds if self.leds.is_none() => self.choice = None,
            ChoiceKind::ScreensaverWait | ChoiceKind::ScreensaverStyle | ChoiceKind::DisplaySleep
                if self.power.is_none() =>
            {
                self.choice = None
            }
            ChoiceKind::LiveStartup if self.live_startup.is_none() => self.choice = None,
            ChoiceKind::LiveTolerance if self.live_tolerance.is_none() => self.choice = None,
            ChoiceKind::CecTarget | ChoiceKind::CecSourceLost
                if !self.cec.is_some_and(|settings| settings.enabled) =>
            {
                self.choice = None
            }
            _ => {}
        }
        // The right-hand side is names and values, as a television's own
        // settings are: no mark on every row, no sentence under it.
        let groups = compose(status, diagnostics, display, &self.appearance);
        let changed = self.groups.len() != groups.len();
        self.groups = groups;
        self.set_layout(self.layout);
        if changed || self.positions.len() != self.groups.len() {
            self.positions = vec![0; self.groups.len()];
        }
        self.section = self.section.min(self.groups.len().saturating_sub(1));
        for (index, group) in self.groups.iter().enumerate() {
            let slot = self.positions[index].min(group.rows.len().saturating_sub(1));
            self.positions[index] = slot;
        }
        for page in [Page::Playback, Page::Account, Page::Cec] {
            let rows = page_rows(page, status, display);
            let slot = self.page_positions[page.index()].min(rows.len().saturating_sub(1));
            self.page_rows[page.index()] = rows;
            self.page_positions[page.index()] = slot;
        }
        // An editor whose display or fan went away while it was open has
        // nothing left to edit; its category says why.
        match self.page() {
            Some(Page::Output) if !self.output.available() => self.close_page(),
            Some(Page::Cooling) if !self.cooling.available() => self.close_page(),
            Some(Page::Audio) if !self.audio.available() => self.close_page(),
            Some(Page::Ethernet) if !self.ethernet.available() => self.close_page(),
            _ => {}
        }
        if self.pane == Pane::Rows && !self.rows().iter().any(Row::selectable) {
            self.pane = Pane::Sections;
        }
        if self.pane != Pane::Sections {
            self.settle(1);
        }
    }
}

/// The first row from `start` that can be chosen, walking in `direction`.
fn next_selectable(rows: &[Row], start: i32, direction: i32) -> Option<usize> {
    let direction = if direction == 0 { 1 } else { direction.signum() };
    let mut at = start;
    while at >= 0 && (at as usize) < rows.len() {
        if rows[at as usize].selectable() {
            return Some(at as usize);
        }
        at += direction;
    }
    None
}

fn cec_status(status: Option<&Value>) -> Option<mediabox_core::CecStatus> {
    serde_json::from_value(status?.get("cec")?.clone()).ok()
}

/// The kept HDMI-CEC panel, for the application to change one row of.
pub fn cec_settings(status: Option<&Value>) -> Option<CecSettings> {
    cec_status(status).map(|cec| cec.settings)
}

fn power_status(status: Option<&Value>) -> Option<mediabox_core::PowerStatus> {
    serde_json::from_value(status?.get("power")?.clone()).ok()
}

/// The kept power settings, for the application to change one of.
pub fn power_settings(status: Option<&Value>) -> Option<PowerSettings> {
    power_status(status).map(|power| power.settings)
}

/// The "Güç" category: when the panel rests. What would keep the display from
/// sleeping is said beside its wait, and only then: a display this box cannot
/// put to sleep is greyed with why, one it cannot now has the reason after its
/// minutes. What the last attempt came to follows, if it failed.
fn power(status: Option<&Value>) -> Vec<Row> {
    use mediabox_core::power::minutes_label;
    let Some(power) = power_status(status) else {
        return vec![Row::reading("Otomatik ekran koruması", "Okunuyor…")];
    };
    let kept = power.settings;
    let switch = |label: &str, on: bool, change: fn(bool) -> PowerChange| Row {
        toggle: Some(on),
        ..Row::act(label, Action::Power(change(!on)))
    };
    let choice = |label: &str, value: String, action: Action| Row { value, ..Row::act(label, action) };
    // Off, and not merely "not now": a television on another input can be
    // put to sleep once it is back on this one.
    let sleeps = power.display_sleep.supported || power.display_sleep.possible;
    let wait = minutes_label(kept.display_sleep_minutes);
    let sleep_value = match (sleeps, power.display_sleep.reason) {
        (true, None) => wait,
        (true, Some(reason)) if kept.display_sleep_minutes > 0 => format!("{wait} · {reason}"),
        (true, Some(_)) => wait,
        (false, reason) => reason.unwrap_or_else(|| "Desteklenmiyor".into()),
    };
    let mut rows = vec![
        switch("Otomatik ekran koruması", kept.screensaver, PowerChange::Screensaver),
        choice(
            SCREENSAVER_WAIT,
            minutes_label(if kept.screensaver { kept.screensaver_minutes } else { 0 }),
            Action::ChooseScreensaverWait,
        ),
        choice(SCREENSAVER_STYLE, kept.screensaver_style.label().into(), Action::ChooseScreensaverStyle)
            .disabled_if(!kept.screensaver),
        choice(DISPLAY_SLEEP, sleep_value, Action::ChooseDisplaySleep).disabled_if(!sleeps),
        switch("Oynatma sırasında ekranı açık tut", kept.keep_on_while_playing, PowerChange::KeepOnWhilePlaying),
    ];
    if let Some(error) = power.error {
        rows.push(Row::toned("Son deneme", error, "bad"));
    }
    rows
}

fn fan_status(status: Option<&Value>) -> Option<FanStatus> {
    serde_json::from_value(status?.get("fan")?.clone()).ok()
}

fn output_status(status: Option<&Value>) -> Option<mediabox_core::OutputStatus> {
    serde_json::from_value(status?.get("output")?.clone()).ok()
}

fn audio_status(status: Option<&Value>) -> Option<mediabox_core::AudioStatus> {
    serde_json::from_value(status?.get("audio")?.clone()).ok()
}

fn ethernet_status(status: Option<&Value>) -> Option<mediabox_core::EthernetStatus> {
    serde_json::from_value(status?.get("ethernet")?.clone()).ok()
}

impl Settings {
    /// Whether keys belong to the fan editor: its page, open.
    pub fn typing_cooling(&self) -> bool {
        self.is_cooling()
    }

    /// Whether the page on screen is the fan editor, which draws and moves by
    /// its own rules.
    pub fn is_cooling(&self) -> bool {
        self.page() == Some(Page::Cooling)
    }

    /// Whether the page on screen is the display editor.
    pub fn is_output(&self) -> bool {
        self.page() == Some(Page::Output)
    }

    /// Whether the remote belongs to the display editor.
    pub fn in_output(&self) -> bool {
        self.is_output()
    }

    /// Whether the page on screen is the sound editor.
    pub fn is_audio(&self) -> bool {
        self.page() == Some(Page::Audio)
    }

    /// The press the sound editor made while moving, once.
    pub fn take_audio_press(&mut self) -> Option<super::audio::Press> {
        self.audio_press.take()
    }

    /// Whether the page on screen is a wired port's address.
    pub fn is_ethernet(&self) -> bool {
        self.page() == Some(Page::Ethernet)
    }

    /// Whether keys typed on a keyboard belong to the port's number pad.
    pub fn typing_ethernet(&self) -> bool {
        self.is_ethernet() && self.ethernet.typing()
    }
}

/// A card per wired port, to set its address: as many as the daemon found,
/// named as the "Ağ" rows name them.
fn ethernet_cards(status: Option<&Value>) -> Vec<Row> {
    let Some(ethernet) = ethernet_status(status) else {
        return Vec::new();
    };
    let mut ports = ethernet.ports;
    ports.sort_by(|a, b| a.name.cmp(&b.name));
    let many = ports.len() > 1;
    ports
        .iter()
        .enumerate()
        .map(|(index, port)| {
            let label = if many { format!("Ethernet {}", index + 1) } else { "Ethernet".into() };
            let on_trial = ethernet.trial.as_ref().is_some_and(|trial| trial.interface == port.name);
            Row {
                label,
                value: if on_trial { "Onay bekliyor".into() } else { port.config.label() },
                tone: if on_trial { "warn".into() } else { String::new() },
                page: Some(Page::Ethernet),
                port: Some(port.name.clone()),
                ..Row::reading("", "")
            }
        })
        .collect()
}

/// One network card, as the daemon found it on this board.
struct Link {
    name: String,
    address: Option<String>,
    up: bool,
    wireless: bool,
}

fn links(diagnostics: Option<&Value>) -> Option<Vec<Link>> {
    let list = diagnostics?.pointer("/network/interfaces")?.as_array()?;
    Some(
        list.iter()
            .filter_map(|entry| {
                Some(Link {
                    name: entry.get("name")?.as_str()?.to_string(),
                    address: entry
                        .get("address")
                        .and_then(Value::as_str)
                        .filter(|address| !address.is_empty())
                        .map(str::to_string),
                    up: entry.get("state").and_then(Value::as_str) == Some("up"),
                    wireless: entry.get("wireless").and_then(Value::as_bool).unwrap_or(false),
                })
            })
            .collect(),
    )
}

/// A radio's strength in words, with the figure beside them: four steps, the
/// same ones the Wi-Fi screen and the home screen's bars use.
fn signal(dbm: i64) -> (String, &'static str) {
    let (word, tone) = match crate::vitals::signal_bars(dbm) {
        4 => ("Çok iyi", "good"),
        3 => ("İyi", "good"),
        2 => ("Orta", "warn"),
        _ => ("Zayıf", "bad"),
    };
    (format!("{word} · {dbm} dBm"), tone)
}

/// The "Ağ" heading and what is under it: the Wi-Fi network and its signal,
/// then every network card on its own line with its own address.
///
/// The cards are whatever the daemon found on this board — one wired port on
/// an Ultra, two on a Plus — so nothing here counts them in advance. With more
/// than one wired port each is numbered and named by its interface, since the
/// two sockets are otherwise indistinguishable on the screen.
fn network(diagnostics: Option<&Value>) -> Vec<Row> {
    let dash = || "—".to_string();
    let mut rows = vec![Row::header("Ağ")];
    let Some(links) = links(diagnostics) else {
        rows.push(Row::reading("Durum", "Okunuyor…"));
        return rows;
    };
    let default = text(diagnostics, "/network/default/interface");

    let mut wired: Vec<&Link> = links.iter().filter(|link| !link.wireless).collect();
    wired.sort_by(|a, b| a.name.cmp(&b.name));
    let wired_label = |index: usize| {
        if wired.len() > 1 { format!("Ethernet {}", index + 1) } else { "Ethernet".to_string() }
    };
    let label_of = |name: &str| -> String {
        if let Some(index) = wired.iter().position(|link| link.name == name) {
            wired_label(index)
        } else if links.iter().any(|link| link.wireless && link.name == name) {
            "Wi-Fi".into()
        } else {
            name.to_string()
        }
    };

    // The radio.
    let radio = links.iter().find(|link| link.wireless);
    let state = text(diagnostics, "/wireless/wifi/state");
    if radio.is_some() || matches!(state.as_deref(), Some(s) if s != "yok") {
        if state.as_deref() == Some("bağlı") {
            rows.push(Row::toned(
                "Wi-Fi ağı",
                text(diagnostics, "/wireless/wifi/ssid").unwrap_or_else(dash),
                "good",
            ));
            if let Some(dbm) = diagnostics
                .and_then(|value| value.pointer("/wireless/wifi/signal"))
                .and_then(Value::as_i64)
            {
                let (value, tone) = signal(dbm);
                rows.push(Row::toned("Wi-Fi sinyali", value, tone));
            }
            let address = text(diagnostics, "/wireless/wifi/address")
                .or_else(|| radio.and_then(|link| link.address.clone()));
            rows.push(Row::reading(
                "Wi-Fi adresi",
                match (address, radio) {
                    (Some(address), Some(link)) => format!("{address} · {}", link.name),
                    (Some(address), None) => address,
                    (None, _) => "Adres bekleniyor".into(),
                },
            ));
        } else {
            rows.push(Row::reading(
                "Wi-Fi ağı",
                if state.as_deref() == Some("kapalı") { "Kapalı" } else { "Bağlı değil" },
            ));
        }
    }

    // The wires, each on its own line.
    for (index, link) in wired.iter().enumerate() {
        let (value, tone) = match (&link.address, link.up) {
            (Some(address), _) => (format!("{address} · {}", link.name), "good"),
            (None, true) => (format!("Bağlı, adres bekleniyor · {}", link.name), "warn"),
            (None, false) => (format!("Kablo takılı değil · {}", link.name), ""),
        };
        rows.push(Row::toned(&wired_label(index), value, tone));
    }
    if wired.is_empty() {
        rows.push(Row::reading("Ethernet", "Bu kartta yok"));
    }

    // Which of them carries the traffic, and through where.
    rows.push(Row::reading(
        "Varsayılan bağlantı",
        default.as_deref().map(label_of).unwrap_or_else(|| "Yok".into()),
    ));
    rows.push(Row::reading(
        "Ağ geçidi",
        text(diagnostics, "/network/default/gateway").unwrap_or_else(dash),
    ));
    rows
}

/// The display editor's page.
pub const OUTPUT: &str = "Ekran";

/// The card that opens the display editor, or — when there is no display to
/// set — a reading that says why.
fn output(status: Option<&Value>) -> Row {
    match output_status(status) {
        Some(output) if output.offer.is_some() => {
            let now = output
                .offer
                .as_ref()
                .zip(output.wire_mode())
                .and_then(|(offer, wire)| offer.mode(&wire))
                .map(super::output::label)
                .unwrap_or_default();
            Row::link(Page::Output, now, "")
        }
        Some(output) => Row::toned(
            OUTPUT,
            output.error.unwrap_or_else(|| "Ekran okunamadı".into()),
            "warn",
        ),
        None => Row::reading(OUTPUT, "Okunuyor…"),
    }
}

/// The fan editor's page.
pub const AUDIO: &str = "Ses";

/// The refresh a film is shown at: its own frame rate's, or the kept mode's.
fn refresh_matching(status: Option<&Value>) -> Row {
    // Not answered yet: neither on nor off, and nothing to turn over.
    let Some(output) = output_status(status) else {
        return Row::act("Yenileme hızını içeriğe eşle", Action::SetRefreshMatching(true)).disabled_if(true);
    };
    let on = output.content_matching;
    Row {
        toggle: Some(on),
        ..Row::act("Yenileme hızını içeriğe eşle", Action::SetRefreshMatching(!on))
    }
}

/// The sound card: the device and the form, or why there is no page.
fn audio(status: Option<&Value>) -> Row {
    match audio_status(status) {
        Some(audio) => {
            let plan = audio.plan.clone().unwrap_or_else(|| mediabox_core::audio::plan(&audio.setting, &audio.devices));
            // A headset is named, and said to take PCM: nothing reaches it as
            // a bitstream whatever the kept mode is.
            let headset = plan
                .device
                .as_ref()
                .filter(|device| device.kind == mediabox_core::AudioKind::Bluetooth);
            let device = plan
                .device
                .as_ref()
                .map(|device| match headset {
                    Some(headset) => headset.label.clone(),
                    None => device.connector.clone().unwrap_or_else(|| device.kind.label().to_string()),
                })
                .unwrap_or_else(|| "Yok".into());
            let now = format!(
                "{} · {}{}",
                device,
                if headset.is_some() { mediabox_core::AudioMode::Pcm.label() } else { audio.setting.mode.label() },
                if audio.setting.muted { " · sessiz" } else { "" }
            );
            Row::link(Page::Audio, now, if plan.device.is_none() { "warn" } else { "" })
        }
        None => Row::reading(AUDIO, "Okunuyor…"),
    }
}

pub const COOLING: &str = "Soğutma";

/// The board is one the product's device tree describes: a fan, lights or a
/// CEC adapter that is not found there is a fault with a reason. On any other
/// machine it is a part the machine does not have.
fn described_board() -> bool {
    crate::platform::stack().device_tree
}

/// The card that opens the fan editor, or a reading that says why there is no
/// fan to edit.
fn cooling(status: Option<&Value>) -> Row {
    match fan_status(status) {
        Some(fan) if fan.available => {
            let now = match (fan.temperature_c, fan.pwm_percent) {
                (Some(celsius), Some(duty)) => format!("{celsius:.0} °C · fan %{duty:.0}"),
                (Some(celsius), None) => format!("{celsius:.0} °C"),
                _ => String::new(),
            };
            Row::link(Page::Cooling, now, "")
        }
        Some(fan) if !described_board() && fan.control_backend != mediabox_core::FAN_CHIP_BACKEND => {
            Row::reading("Fan", "Yok")
        }
        Some(fan) => Row::toned(
            "Fan",
            fan.error.unwrap_or_else(|| "Fan okunamadı".into()),
            "warn",
        ),
        None => Row::reading("Fan", "Fan okunuyor…"),
    }
}

fn text(root: Option<&Value>, pointer: &str) -> Option<String> {
    let value = root?.pointer(pointer)?;
    match value {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b { "evet".into() } else { "hayır".into() }),
        _ => None,
    }
}

fn flag(root: Option<&Value>, pointer: &str) -> Option<bool> {
    root?.pointer(pointer)?.as_bool()
}

fn duration(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3600;
    let minutes = (seconds % 3600) / 60;
    if days > 0 {
        format!("{days} gün {hours} saat")
    } else if hours > 0 {
        format!("{hours} saat {minutes} dakika")
    } else {
        format!("{minutes} dakika")
    }
}

/// The live receiver's startup method the daemon keeps; none before it has
/// answered. A value this build does not know reads as the default, as the
/// daemon itself reads it.
fn live_startup(status: Option<&Value>) -> Option<LiveReceiverStartupPolicy> {
    live_receiver(status).map(|settings| settings.startup_policy)
}

/// The live receiver's kept settings; none before the daemon has answered.
pub fn live_receiver(status: Option<&Value>) -> Option<mediabox_core::LiveReceiverSettings> {
    let settings = status?.get("live_receiver")?;
    Some(serde_json::from_value::<mediabox_core::LiveReceiverSettings>(settings.clone()).unwrap_or_default())
}

/// The tolerance the daemon says it kept, from its answer to the change.
pub fn kept_live_tolerance(answer: &Value) -> Result<LiveSignalTolerance, String> {
    answer
        .get("signal_tolerance")
        .and_then(|tolerance| serde_json::from_value(tolerance.clone()).ok())
        .ok_or_else(|| "denetim düzleminin yanıtı okunamadı".to_string())
}

/// The method the daemon says it kept, from its answer to the change.
pub fn kept_live_startup(answer: &Value) -> Result<LiveReceiverStartupPolicy, String> {
    answer
        .get("configured_startup_policy")
        .and_then(|policy| serde_json::from_value(policy.clone()).ok())
        .ok_or_else(|| "denetim düzleminin yanıtı okunamadı".to_string())
}

/// The "Canlı TV" category: the receiver's startup method and the
/// signal-loss tolerance, each a card that opens its answers.
fn live_tv(status: Option<&Value>) -> Vec<Row> {
    match live_receiver(status) {
        Some(settings) => vec![
            Row { value: settings.startup_policy.label().into(), ..Row::act(LIVE_STARTUP, Action::ChooseLiveStartup) },
            Row { value: settings.signal_tolerance.label().into(), ..Row::act(LIVE_TOLERANCE, Action::ChooseLiveTolerance) },
        ],
        None => vec![Row::reading(LIVE_STARTUP, "Okunuyor…"), Row::reading(LIVE_TOLERANCE, "Okunuyor…")],
    }
}

/// The mode the lights are in, when the board has lights anybody can set.
fn led_mode(status: Option<&Value>) -> Option<LedMode> {
    if flag(status, "/leds/available") != Some(true) {
        return None;
    }
    Some(match text(status, "/leds/mode").as_deref() {
        Some("off") => LedMode::Off,
        Some("on") => LedMode::On,
        _ => LedMode::Heartbeat,
    })
}

/// The board's indicator lights: the card, and the readings that go under
/// the "Işıklar" heading.
///
/// Three lights, and only two of them are anybody's to change. The red one is
/// wired to the supply and appears nowhere in the device tree, so it is a
/// reading here that says as much — a person who has just turned the other two
/// off and can still see a light needs to be told why, on the screen, rather
/// than left to wonder whether the setting worked.
///
/// The card says where the lights are now and opens the list of the three
/// modes, as the display's cards do. It used to step round the ring on each
/// press, and two presses of Ok — one meant, one not — left the lights in a
/// mode nobody had picked.
fn leds(status: Option<&Value>) -> (Option<Row>, Vec<Row>) {
    let red = Row::reading("Kırmızı led", "Kapatılamaz");

    if flag(status, "/leds/available") != Some(true) {
        if !described_board() {
            return (None, vec![Row::reading("Kart ledleri", "Yok")]);
        }
        // Either the daemon has not answered yet, or this is not a board whose
        // lights are on gpio-leds. Either way there is nothing to press.
        let reason =
            text(status, "/leds/error").unwrap_or_else(|| "Denetlenebilir led bulunamadı".into());
        return (None, vec![Row::reading("Yeşil ve mavi led", reason), red]);
    }

    let mode = led_mode(status).unwrap_or_default();

    (
        Some(Row {
            value: mode.label().into(),
            ..Row::act("Yeşil ve mavi led", Action::ChooseLeds)
        }),
        vec![red],
    )
}

fn signed_in(status: Option<&Value>) -> bool {
    flag(status, "/media/provider/authenticated").unwrap_or(false)
}

/// The Stremio account.
///
/// The same three readings the web interface shows, from the same place in the
/// status, and one card to press. Connected, it offers the way out; not
/// connected, it offers the way in — there is never both, because a screen that
/// shows a sign-out button to somebody who is not signed in is a screen that
/// has not read its own state.
fn account(status: Option<&Value>) -> Vec<Row> {
    let mut rows = stremio_account(status);
    rows.extend(opensubtitles_account(status));
    rows
}

/// OpenSubtitles.com, laid out as Stremio's section above it: the way in
/// (the one form: key, username, password), then what is set up, read, and
/// the way out of the account on a row of its own, asked first.
fn opensubtitles_account(status: Option<&Value>) -> Vec<Row> {
    let setup = status.and_then(|v| v.pointer("/media/opensubtitles"));
    let read = |path: &str| setup.and_then(|v| v.pointer(path));
    let key_set = read("/keySet").and_then(Value::as_bool).unwrap_or(false);
    let enabled = read("/enabled").and_then(Value::as_bool).unwrap_or(true);
    let active = read("/active").and_then(Value::as_str);
    let signed = read("/provider/authenticated").and_then(Value::as_bool).unwrap_or(false);
    let left = read("/provider/remainingDownloads").and_then(Value::as_i64);
    let allowed = read("/provider/allowedDownloads").and_then(Value::as_i64);
    let refused = read("/provider/state").and_then(Value::as_str) == Some("login-refused");
    let (state, tone) = if !key_set {
        ("API anahtarı yok", "warn")
    } else if active.is_none() {
        ("Hesap yok", "warn")
    } else if !enabled {
        ("Kapalı", "")
    } else if refused {
        ("Hesap reddedildi", "warn")
    } else if signed {
        ("Bağlı", "good")
    } else {
        ("Bağlanıyor…", "")
    };
    let mut rows = vec![
        Row::header("OpenSubtitles.com"),
        Row::act(if active.is_some() { "Hesabı değiştir" } else { "Giriş yap" }, Action::OpenSubtitles),
        Row::toned("Durum", state, tone),
        Row::reading("Hesap", active.unwrap_or("—")),
        Row::reading(
            "Kalan indirme hakkı",
            match (left, allowed) {
                (Some(left), Some(allowed)) => format!("{left} / {allowed}"),
                (Some(left), None) => left.to_string(),
                _ => "—".into(),
            },
        ),
        Row::reading("API anahtarı", if key_set { "Kayıtlı" } else { "Yok" }),
    ];
    if active.is_some() {
        rows.push(Row::act("Hesabı kaldır", Action::OpenSubtitlesRemove));
    }
    rows
}

fn stremio_account(status: Option<&Value>) -> Vec<Row> {
    let mut rows = vec![Row::header("Stremio")];
    rows.extend(stremio_rows(status));
    rows
}

fn stremio_rows(status: Option<&Value>) -> Vec<Row> {
    let signed_in = signed_in(status);
    let note = Row::reading(
        "Eklentiler",
        if signed_in {
            "Hesabınızın eklentileri kullanılıyor"
        } else {
            "Varsayılan koleksiyon — çoğu başlıkta akış gelmez"
        },
    );

    if !signed_in {
        return vec![
            Row::act("Giriş yap", Action::OpenAccount,
            ),
            Row::header("Durum"),
            Row::toned("Durum", "Bağlı değil", "warn"),
            note,
        ];
    }

    vec![
        Row::act("Çıkış yap", Action::SignOut),
        Row::header("Durum"),
        Row::toned("Durum", "Bağlı", "good"),
        Row::reading(
            "Hesap",
            text(status, "/media/provider/email").unwrap_or_else(|| "—".into()),
        ),
        Row::reading(
            "Eklenti sayısı",
            status
                .and_then(|value| value.pointer("/media/provider/addonCount"))
                .and_then(Value::as_u64)
                .map_or_else(|| "—".into(), |count| count.to_string()),
        ),
        note,
    ]
}

fn kodi_running(status: Option<&Value>) -> bool {
    flag(status, "/kodi/running").unwrap_or(false)
}

/// The player: what it is doing, and the one thing to do about it.
fn playback(status: Option<&Value>, display: Option<&DisplayStatus>) -> Vec<Row> {
    let owner = display
        .and_then(|d| d.owner.clone())
        .map(|id| match id.as_str() {
            "mediabox" => "MediaBox".to_string(),
            "kodi" => "Oynatıcı".to_string(),
            "browser" => "Tarayıcı".to_string(),
            other => other.to_string(),
        })
        .unwrap_or_else(|| "Boşta".into());
    let running = kodi_running(status);
    vec![
        Row::act("Oynatıcıyı yeniden başlat", Action::RestartPlayer,
        ),
        Row::header("Durum"),
        Row::toned(
            "Oynatıcı",
            if running { "Çalışıyor" } else { "Kapalı" },
            if running { "good" } else { "" },
        ),
        Row::reading("Ekranı tutan", owner),
        Row::reading("Görüntü", "Kopyalanır — yeniden kodlanmaz"),
        Row::reading("Ses", "Gerekirse AC-3'e çevrilir"),
    ]
}

fn on_off(on: bool) -> &'static str {
    if on { "Açık" } else { "Kapalı" }
}

/// A switch on the HDMI-CEC panel: drawn as a switch, and the change a
/// press sends.
fn cec_switch(label: &str, on: bool, change: fn(bool) -> CecChange) -> Row {
    Row {
        toggle: Some(on),
        ..Row::act(label, Action::Cec(change(!on)))
    }
}

/// What the adapter is, in words: ready, off by choice, or why not.
fn cec_state(cec: &mediabox_core::CecStatus) -> (String, &'static str) {
    if !cec.settings.enabled {
        return ("Kapalı".into(), "");
    }
    if cec.available {
        return ("Hazır".into(), "good");
    }
    (cec.error.clone().unwrap_or_else(|| "CEC bağdaştırıcısı kullanılamıyor".into()), "warn")
}

/// The "TV ve Kumanda" category: the door to the HDMI-CEC panel, the two
/// things a person does to the television by hand, and the adapter.
fn tv_and_remote(status: Option<&Value>, diagnostics: Option<&Value>) -> Vec<Row> {
    let dash = || "—".to_string();
    let cec = cec_status(status);
    if !described_board() && cec.as_ref().is_some_and(|cec| !cec.available) {
        return vec![
            Row::reading("HDMI-CEC", "Yok"),
            Row::header("Telefon kumandası"),
            Row::reading("Uzaktan kumanda", remote_address(diagnostics)),
        ];
    }
    let enabled = cec.as_ref().is_some_and(|cec| cec.settings.enabled);
    let (state, tone) = cec.as_ref().map(cec_state).unwrap_or_else(|| ("Okunuyor…".into(), ""));
    vec![
        Row::link(Page::Cec, on_off(enabled), ""),
        Row::act("TV'yi aç", Action::WakeTelevision).disabled_if(!enabled),
        Row::act("TV'yi kapat", Action::StandbyTelevision).disabled_if(!enabled),
        Row::header("HDMI-CEC"),
        Row::toned("CEC", state, tone),
        Row::reading("Bağdaştırıcı", text(status, "/cec/adapter").unwrap_or_else(dash)),
        Row::reading("Fiziksel adres", text(status, "/cec/physical_address").unwrap_or_else(dash)),
        Row::header("Telefon kumandası"),
        Row::reading("Uzaktan kumanda", remote_address(diagnostics)),
    ]
}

/// Where a phone on the same network finds the remote: the address this box
/// has on the interface its traffic leaves by, or on the first that has one.
fn remote_address(diagnostics: Option<&Value>) -> String {
    let Some(links) = links(diagnostics) else {
        return "Okunuyor…".into();
    };
    let default = text(diagnostics, "/network/default/interface");
    let held = |link: &&Link| link.up && link.address.is_some();
    links
        .iter()
        .filter(held)
        .find(|link| Some(&link.name) == default.as_ref())
        .or_else(|| links.iter().find(held))
        .and_then(|link| link.address.as_deref())
        // Some answers carry the prefix length with it.
        .map(|address| address.split('/').next().unwrap_or(address))
        .map_or_else(|| "Ağ bağlantısı yok".into(), |address| format!("http://{address}:8788"))
}

/// The HDMI-CEC panel.
///
/// The master switch first; every row under it is greyed and out of the
/// remote's reach while it is off, and keeps its value, so turning it back
/// on shows -- and puts into effect -- exactly what was there. The daemon
/// refuses the same rows' commands with CEC off; this only draws that.
fn cec_panel(status: Option<&Value>) -> Vec<Row> {
    let Some(cec) = cec_status(status) else {
        return vec![Row::reading("HDMI-CEC", "Okunuyor…")];
    };
    let s = cec.settings;
    let off = !s.enabled;
    let choice = |label: &str, value: &str, action: Action| Row {
        value: value.into(),
        ..Row::act(label, action)
    };
    let mut rows = vec![
        cec_switch("HDMI-CEC", s.enabled, CecChange::Enabled),
        cec_switch("TV kumandası", s.remote_control, CecChange::RemoteControl).disabled_if(off),
        cec_switch("Açılışta TV'yi aç", s.wake_tv_on_start, CecChange::WakeTvOnStart).disabled_if(off),
        cec_switch("Açılışta TV girişini seç", s.active_source_on_start, CecChange::ActiveSourceOnStart)
            .disabled_if(off),
        cec_switch("Kapanışta TV'yi kapat", s.standby_tv_on_shutdown, CecChange::StandbyTvOnShutdown)
            .disabled_if(off),
        cec_switch("Kapanışta önceki duruma dön", s.restore_power_on_shutdown, CecChange::RestorePowerOnShutdown)
            .disabled_if(off),
        choice("Kapatma hedefi", s.power_target.label(), Action::ChooseCecTarget).disabled_if(off),
        choice("Başka girişe geçilince", s.on_active_source_lost.label(), Action::ChooseCecSourceLost)
            .disabled_if(off),
        Row::header("Durum"),
    ];
    let (state, tone) = cec_state(&cec);
    rows.push(Row::toned("Bağlantı", state, tone));
    if s.enabled {
        rows.push(Row::reading("Televizyon", cec.session.tv_power.label()));
    }
    rows
}

fn page_rows(page: Page, status: Option<&Value>, display: Option<&DisplayStatus>) -> Vec<Row> {
    match page {
        Page::Playback => playback(status, display),
        Page::Account => account(status),
        Page::Cec => cec_panel(status),
        Page::Output | Page::Cooling | Page::Audio | Page::Ethernet => Vec::new(),
    }
}

/// "Arayüz ve Hareket": the face, the opening and the motion. Its values are
/// the application's (`appearance.rs`), drawn here; the face's card is
/// labelled by `Settings::set_layout`.
fn appearance_rows(appearance: &Interface) -> Vec<Row> {
    let intro = appearance.intro;
    let motion = appearance.motion;
    let switch = |label: &str, on: bool, action: Action| Row { toggle: Some(on), ..Row::act(label, action) };
    let mut rows = vec![
        Row::act(LAYOUT, Action::ChooseLayout),
        Row::header("Açılış"),
        switch("Açılış animasyonu", intro.enabled, Action::SetIntroEnabled(!intro.enabled)),
        Row { value: intro.policy.label().into(), ..Row::act(INTRO_POLICY, Action::ChooseIntroPolicy) }
            .disabled_if(!intro.enabled),
        Row { value: intro.skip.label().into(), ..Row::act(INTRO_SKIP, Action::ChooseIntroSkip) },
        Row::act("Açılışı önizle", Action::PreviewIntro),
        Row::header("Hareket"),
        switch("Azaltılmış hareket", motion.reduced, Action::SetReduced(!motion.reduced)),
        switch("İkon animasyonu", motion.icons, Action::SetIcons(!motion.icons)).disabled_if(motion.reduced),
        Row::header("Motion Lab"),
    ];
    rows.extend(MotionParam::ALL.iter().map(|&param| Row {
        value: crate::appearance::times(param.get(&motion)),
        ..Row::act(param.label(), Action::ChooseMotion(param))
    }));
    rows.push(Row { value: motion.curve.label().into(), ..Row::act("Eğri", Action::ChooseCurve) });
    rows.push(Row::act("Varsayılan hareket ayarlarına dön", Action::ResetMotion).disabled_if(motion == Motion::default()));
    rows
}

fn compose(
    status: Option<&Value>,
    diagnostics: Option<&Value>,
    _display: Option<&DisplayStatus>,
    appearance: &Interface,
) -> Vec<Group> {
    let dash = || "—".to_string();

    let running = kodi_running(status);
    let signed_in = signed_in(status);
    let (led_card, led_readings) = leds(status);

    let mut device = Vec::new();
    device.extend(led_card);
    device.push(cooling(status));
    device.push(Row::header("Led"));
    device.extend(led_readings);

    vec![
        Group {
            id: "media",
            title: "Medya".into(),
            blurb: "Oynatma ve hesap ile ilgili ayarlar",
            icon: "play",
            rows: vec![
                Row::link(Page::Playback, if running { "Çalışıyor" } else { "Kapalı" }, ""),
                Row::link(
                    Page::Account,
                    if signed_in { "Bağlı" } else { "Bağlı değil" },
                    if signed_in { "" } else { "warn" },
                ),
            ],
        },
        Group {
            id: "picture",
            title: "Görüntü ve Ses".into(),
            blurb: "Ekran çözünürlüğü, renk ve ses çıkışı",
            icon: "monitor",
            rows: vec![
                output(status),
                refresh_matching(status),
                audio(status),
            ],
        },
        Group {
            id: "links",
            title: "Bağlantılar".into(),
            blurb: "Ağ ve kablosuz bağlantılar",
            icon: "wifi",
            rows: vec![
                wifi_row(diagnostics),
                bluetooth_row(diagnostics),
            ]
            .into_iter()
            .chain(ethernet_cards(status))
            .chain(network(diagnostics))
            .collect(),
        },
        Group {
            id: "remote",
            title: "TV ve Kumanda".into(),
            blurb: "Televizyonu HDMI-CEC ile yönetin",
            icon: "remote",
            rows: tv_and_remote(status, diagnostics),
        },
        Group {
            id: "live",
            title: "Canlı TV".into(),
            blurb: "Uydu alıcısının açılışı ve sinyal kaybı",
            icon: "tv",
            rows: live_tv(status),
        },
        Group {
            id: "device",
            title: "Cihaz".into(),
            blurb: "Led ve soğutma",
            icon: "chip",
            rows: device,
        },
        Group {
            id: "motion",
            title: APPEARANCE.into(),
            blurb: "Tema, açılış animasyonu ve hareket",
            icon: "frame",
            rows: appearance_rows(appearance),
        },
        Group {
            id: "power",
            title: "Güç".into(),
            blurb: "Ekran koruyucu ve ekran uykusu",
            icon: "power",
            rows: power(status),
        },
        Group {
            id: "system",
            title: "Sistem".into(),
            blurb: "Sürüm, yeniden başlatma ve kapatma",
            icon: "info",
            rows: vec![
                Row::act("Yeniden başlat", Action::Restart),
                Row::act("Kapat", Action::Shutdown),
                Row::header("Sürüm"),
                Row::reading("Sürüm", text(status, "/version").unwrap_or_else(dash)),
                Row::reading("Makine", text(status, "/hostname").unwrap_or_else(dash)),
                Row::reading(
                    "Açık kalma",
                    status
                        .and_then(|s| s.pointer("/uptime_seconds"))
                        .and_then(Value::as_u64)
                        .map(duration)
                        .unwrap_or_else(dash),
                ),
            ],
        },
        Group {
            id: "diagnostics",
            title: "Tanılama".into(),
            blurb: "İşlemci, bellek, sıcaklık, ekran ve servisler",
            icon: "bars",
            rows: vec![Row::act("Tanılamayı aç", Action::OpenDiagnostics,
            )],
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(settings: &mut Settings, title: &str) {
        settings.section = settings
            .groups
            .iter()
            .position(|g| g.title == title)
            .unwrap_or_else(|| panic!("no {title} section"));
    }

    /// Every card on every category and list page, with what it does.
    fn reachable(settings: &Settings) -> (Vec<Action>, Vec<Page>) {
        let mut actions = Vec::new();
        let mut pages = Vec::new();
        let rows = settings
            .groups
            .iter()
            .flat_map(|g| g.rows.iter())
            .chain(settings.page_rows.iter().flatten());
        for row in rows {
            actions.extend(row.action);
            pages.extend(row.page);
        }
        (actions, pages)
    }

    /// Back -- the right button, or a modal's ground -- goes up one level at
    /// a time: an open list, a page, the cards, and on the column it is not
    /// the settings' (`false`): the application takes it out to the home
    /// screen, as it does the remote's.
    #[test]
    fn back_from_anywhere_in_the_settings_goes_up_one_level_at_a_time() {
        let mut settings = Settings::new();
        settings.compose(Some(&live_status("full_init")), None, None);
        open_live_tv(&mut settings);
        assert!(settings.open_live_startup());
        assert!(settings.back(), "the list closes");
        assert!(!settings.modal());
        assert_eq!(settings.pane, Pane::Rows);
        assert!(settings.back(), "the cards to the column");
        assert_eq!(settings.pane, Pane::Sections);
        assert!(!settings.back(), "out of the settings is the application's");
    }

    #[test]
    fn focus_lands_on_something_that_can_be_pressed() {
        let mut settings = Settings::new();
        assert!(settings.step(1, 0));
        assert!(
            settings
                .focused()
                .map(|row| row.selectable())
                .unwrap_or(false)
        );
    }

    /// A pointer moves the same focus the remote does: over a category it
    /// is on that category in the column, over a card on that card, and a
    /// line that cannot be pressed takes nothing.
    #[test]
    fn a_pointer_moves_the_remote_s_focus_through_the_settings() {
        let mut settings = Settings::new();
        let last = settings.groups.len() - 1;
        assert_eq!(settings.point_section(last), Aim::Moved);
        assert_eq!((settings.pane, settings.section), (Pane::Sections, last));
        assert_eq!(settings.point_section(last), Aim::Here);
        assert_eq!(settings.point_section(last + 1), Aim::Refused);
        let card = settings
            .rows()
            .iter()
            .position(Row::selectable)
            .expect("a card");
        assert_eq!(settings.point_row(card), Aim::Moved);
        assert_eq!((settings.pane, settings.row_index()), (Pane::Rows, card));
        if let Some(line) = settings.rows().iter().position(|row| !row.selectable()) {
            assert_eq!(
                settings.point_row(line),
                Aim::Refused,
                "a heading or a reading"
            );
            assert_eq!(settings.row_index(), card);
        }
        // And back on the column, from the cards.
        assert_eq!(settings.point_section(0), Aim::Moved);
        assert_eq!(settings.pane, Pane::Sections);
        // No editor is open: nothing on an editor's page is there to point at.
        assert_eq!(settings.point_editor(EditorTarget::Card(0)), Aim::Refused);
        assert!(!settings.modal());
    }

    /// An open list is the only thing a pointer reaches; the cards and the
    /// column under it are not moved.
    #[test]
    fn under_an_open_list_only_the_list_takes_the_pointer() {
        let mut settings = Settings::new();
        settings.compose(Some(&live_status("full_init")), None, None);
        open_live_tv(&mut settings);
        let (section, row) = (settings.section, settings.row_index());
        assert_eq!(settings.point_choice(1), Aim::Refused, "no list open");
        assert!(settings.open_live_startup());
        assert!(settings.modal());
        assert_eq!(settings.point_choice(1), Aim::Moved);
        assert_eq!(settings.point_choice(1), Aim::Here);
        assert_eq!(settings.point_choice(9), Aim::Refused);
        assert_eq!(settings.point_section(0), Aim::Refused);
        assert_eq!(settings.point_row(0), Aim::Refused);
        assert_eq!((settings.section, settings.row_index()), (section, row));
        assert_eq!(
            settings.choose(),
            Some(Action::SetLiveStartup(
                LiveReceiverStartupPolicy::ResumeIfValid
            ))
        );
    }

    #[test]
    fn every_section_has_at_least_one_row() {
        let settings = Settings::new();
        assert!(!settings.groups.is_empty());
        for group in &settings.groups {
            assert!(!group.rows.is_empty(), "{} is empty", group.title);
        }
    }

    fn live_status(policy: &str) -> Value {
        serde_json::json!({"live_receiver": {"startup_policy": policy}})
    }

    fn open_live_tv(settings: &mut Settings) {
        section(settings, "Canlı TV");
        settings.pane = Pane::Rows;
    }

    #[test]
    fn the_startup_method_is_one_card_under_live_tv_with_two_answers() {
        let mut settings = Settings::new();
        settings.compose(Some(&live_status("full_init")), None, None);
        open_live_tv(&mut settings);
        let row = settings.focused().cloned().unwrap();
        assert_eq!((row.label.as_str(), row.value.as_str()), ("Alıcı başlangıç yöntemi", "Tam başlatma"));
        assert_eq!(row.action, Some(Action::ChooseLiveStartup));
        assert_eq!(row.kind(), Kind::Link);
        assert!(!Action::ChooseLiveStartup.confirms());
        assert!(settings.open_live_startup());
        let view = settings.choice_view().unwrap();
        assert_eq!(view.title, "Alıcı başlangıç yöntemi");
        assert_eq!(view.focus, 0, "on the method kept");
        assert_eq!(
            view.items,
            [
                ("Tam başlatma".to_string(), "Daha uzun açılır; alıcı her seferinde sıfırdan hazırlanır.".to_string(), true),
                (
                    "Hızlı devam".to_string(),
                    "Uygunsa hızlı açılır; değilse tam başlatılır.".to_string(),
                    false,
                ),
            ]
        );
        // Nothing on it claims a saving or a power-off the receiver does not do.
        for (title, line, _) in &view.items {
            for word in ["tasarruf", "enerji", "kapan", "kapalı", "güç"] {
                assert!(!title.to_lowercase().contains(word) && !line.to_lowercase().contains(word), "{word}: {title} / {line}");
            }
        }
        // Ok on the one kept changes nothing.
        assert_eq!(settings.choose(), None);
        assert!(settings.open_live_startup());
        assert!(settings.step(0, 1));
        assert_eq!(settings.choose(), Some(Action::SetLiveStartup(LiveReceiverStartupPolicy::ResumeIfValid)));
    }

    #[test]
    fn the_method_shown_is_the_one_the_daemon_kept() {
        let mut settings = Settings::new();
        settings.compose(Some(&live_status("resume_if_valid")), None, None);
        open_live_tv(&mut settings);
        assert_eq!(settings.focused().unwrap().value, "Hızlı devam");
        assert!(settings.open_live_startup());
        assert_eq!(settings.choice_view().unwrap().focus, 1);
        assert!(settings.step(0, -1));
        assert_eq!(settings.choose(), Some(Action::SetLiveStartup(LiveReceiverStartupPolicy::FullInit)));
        // Chosen and not yet kept, or refused: the status is still the
        // daemon's, and so is the row.
        settings.compose(Some(&live_status("resume_if_valid")), None, None);
        assert_eq!(settings.focused().unwrap().value, "Hızlı devam");
        assert!(kept_live_startup(&serde_json::json!({"configured_startup_policy": "full_init"}))
            .is_ok_and(|policy| policy == LiveReceiverStartupPolicy::FullInit));
        assert!(kept_live_startup(&serde_json::json!({})).is_err());
        assert!(kept_live_startup(&serde_json::json!({"configured_startup_policy": "standby"})).is_err());
        // Before the daemon has answered there is nothing to choose.
        let mut unanswered = Settings::new();
        unanswered.compose(Some(&serde_json::json!({})), None, None);
        open_live_tv(&mut unanswered);
        assert!(!unanswered.open_live_startup());
        let row = &unanswered.groups[unanswered.section].rows[0];
        assert_eq!((row.label.as_str(), row.action), ("Alıcı başlangıç yöntemi", None));
        // One this build does not know reads as the default, as the daemon reads it.
        unanswered.compose(Some(&live_status("standby")), None, None);
        assert_eq!(unanswered.groups[unanswered.section].rows[0].value, "Tam başlatma");
    }

    #[test]
    fn the_tolerance_is_the_second_card_under_live_tv_with_three_answers() {
        let mut settings = Settings::new();
        let status = serde_json::json!({"live_receiver": {"startup_policy": "resume_if_valid", "signal_tolerance": "balanced"}});
        settings.compose(Some(&status), None, None);
        open_live_tv(&mut settings);
        let rows: Vec<(String, String)> =
            settings.groups[settings.section].rows.iter().map(|row| (row.label.clone(), row.value.clone())).collect();
        assert_eq!(
            rows,
            [
                ("Alıcı başlangıç yöntemi".to_string(), "Hızlı devam".to_string()),
                ("Sinyal bozulmasına tolerans".to_string(), "Dengeli".to_string()),
            ]
        );
        assert!(settings.step(0, 1), "down to the second row");
        let row = settings.focused().cloned().unwrap();
        assert_eq!(row.action, Some(Action::ChooseLiveTolerance));
        assert_eq!(row.kind(), Kind::Link);
        assert!(!Action::ChooseLiveTolerance.confirms());
        assert!(settings.open_live_tolerance());
        let view = settings.choice_view().unwrap();
        assert_eq!(view.title, "Sinyal bozulmasına tolerans");
        assert_eq!(view.focus, 1, "on the tolerance kept");
        assert_eq!(
            view.items,
            [
                ("Düşük".to_string(), "Sinyal kaybında görüntüyü ve sesi hemen gizler.".to_string(), false),
                ("Dengeli".to_string(), "Kısa sinyal dalgalanmalarını ekrana yansıtmadan toparlanmayı bekler.".to_string(), true),
                (
                    "Yüksek".to_string(),
                    "Yayın çözülebildiği sürece görüntüyü korur; kısa süreli bozulmalar görülebilir.".to_string(),
                    false,
                ),
            ]
        );
        // Ok on the one kept changes nothing; another is asked for.
        assert_eq!(settings.choose(), None);
        assert!(settings.open_live_tolerance());
        assert!(settings.step(0, 1));
        assert_eq!(settings.choose(), Some(Action::SetLiveTolerance(LiveSignalTolerance::High)));
        // Until the daemon keeps it, the row is the daemon's.
        settings.compose(Some(&status), None, None);
        assert_eq!(settings.focused().unwrap().value, "Dengeli");
        assert!(kept_live_tolerance(&serde_json::json!({"signal_tolerance": "high"}))
            .is_ok_and(|tolerance| tolerance == LiveSignalTolerance::High));
        assert!(kept_live_tolerance(&serde_json::json!({"signal_tolerance": "max"})).is_err());
        // An old status, the startup method alone, is today's behaviour.
        settings.compose(Some(&live_status("full_init")), None, None);
        assert_eq!(settings.groups[settings.section].rows[1].value, "Düşük");
        // Before the daemon has answered there is nothing to choose.
        let mut unanswered = Settings::new();
        unanswered.compose(Some(&serde_json::json!({})), None, None);
        assert!(!unanswered.open_live_tolerance());
    }

    /// The categories of the design, in its order.
    #[test]
    fn the_categories_are_the_design_s() {
        let settings = Settings::new();
        let titles: Vec<&str> = settings.groups.iter().map(|g| g.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Medya",
                "Görüntü ve Ses",
                "Bağlantılar",
                "TV ve Kumanda",
                "Canlı TV",
                "Cihaz",
                "Arayüz ve Hareket",
                "Güç",
                "Sistem",
                "Tanılama"
            ]
        );
        for group in &settings.groups {
            assert!(!group.icon.is_empty() && !group.blurb.is_empty(), "{}", group.title);
        }
    }

    /// The move to seven categories must not lose anything the old sections
    /// could do: every action and every editor is still one card away.
    #[test]
    fn nothing_the_old_sections_could_do_is_lost() {
        let status = serde_json::json!({
            "leds": {"available": true, "mode": "off", "leds": []},
            "fan": fan_answer()["fan"],
            "output": output_answer(),
            "audio": serde_json::to_value(mediabox_core::AudioStatus::default()).unwrap(),
        });
        let mut settings = Settings::new();
        settings.compose(Some(&status), Some(&plus_like(true)), None);
        let (actions, pages) = reachable(&settings);
        for wanted in [
            Action::OpenDiagnostics,
            Action::OpenWifi,
            Action::OpenBluetooth,
            Action::OpenAccount,
            Action::WakeTelevision,
            Action::StandbyTelevision,
            Action::RestartPlayer,
            Action::Restart,
            Action::Shutdown,
            Action::ChooseLeds,
        ] {
            assert!(actions.contains(&wanted), "{wanted:?} is not reachable");
        }
        for wanted in [Page::Playback, Page::Account, Page::Output, Page::Cooling, Page::Audio] {
            assert!(pages.contains(&wanted), "{wanted:?} is not reachable");
        }
        // And the readings the old sections showed are still somewhere. The
        // sound's two -- a fixed "HDMI" and a fixed codec list -- were never
        // readings of anything; the "Ses" page says what is true instead.
        let labels: Vec<&str> = settings
            .groups
            .iter()
            .flat_map(|g| g.rows.iter())
            .chain(settings.page_rows.iter().flatten())
            .map(|row| row.label.as_str())
            .collect();
        for wanted in [
            "Oynatıcı", "Ekranı tutan", "Ağ geçidi", "Uzaktan kumanda", "CEC",
            "Bağdaştırıcı", "Fiziksel adres", "Ses", "Kırmızı led",
            "Sürüm", "Makine", "Açık kalma",
        ] {
            assert!(labels.contains(&wanted), "{wanted} is gone");
        }
    }

    #[test]
    fn crossing_panes_is_left_and_right_only() {
        let mut settings = Settings::new();
        assert_eq!(settings.pane, Pane::Sections);
        assert!(!settings.step(-1, 0));
        assert!(settings.step(1, 0));
        assert_eq!(settings.pane, Pane::Rows);
        assert!(settings.step(-1, 0));
        assert_eq!(settings.pane, Pane::Sections);
    }

    /// Up and down on the column change the category; the right-hand side
    /// follows, and nothing is entered.
    #[test]
    fn the_column_walks_the_categories() {
        let mut settings = Settings::new();
        assert!(!settings.step(0, -1), "already at the top");
        assert!(settings.step(0, 1));
        assert_eq!(settings.section, 1);
        assert_eq!(settings.pane, Pane::Sections);
        for _ in 0..20 {
            settings.step(0, 1);
        }
        assert_eq!(settings.section, settings.groups.len() - 1);
    }

    #[test]
    fn readings_and_headings_are_stepped_over() {
        let mut settings = Settings::new();
        section(&mut settings, "Sistem");
        assert!(settings.step(1, 0));
        assert_eq!(
            settings.focused().and_then(|r| r.action),
            Some(Action::Restart)
        );
        assert!(settings.step(0, 1));
        assert_eq!(
            settings.focused().and_then(|r| r.action),
            Some(Action::Shutdown)
        );
        // Below are only a heading and readings: the remote stays.
        assert!(!settings.step(0, 1));
        assert_eq!(
            settings.focused().and_then(|r| r.action),
            Some(Action::Shutdown)
        );
    }

    /// Each category keeps the card the remote was on.
    #[test]
    fn each_category_remembers_its_row() {
        let mut settings = Settings::new();
        section(&mut settings, "Sistem");
        settings.step(1, 0);
        settings.step(0, 1);
        settings.step(0, 1);
        settings.step(-1, 0);
        settings.step(0, -1); // Arayüz ve Hareket
        settings.step(0, 1); // Sistem again
        settings.step(1, 0);
        assert_eq!(
            settings.focused().and_then(|r| r.action),
            Some(Action::Shutdown)
        );
    }

    /// A list page opens on its first card, Left and Back both come back up
    /// to the card that opened it.
    #[test]
    fn a_page_opens_and_back_or_left_comes_back_to_its_card() {
        let mut settings = Settings::new();
        settings.step(1, 0);
        assert_eq!(settings.focused().and_then(|r| r.page), Some(Page::Playback));
        assert!(settings.open(Page::Playback));
        assert_eq!(settings.page(), Some(Page::Playback));
        assert_eq!(settings.heading().0, "Oynatma");
        assert_eq!(
            settings.focused().and_then(|r| r.action),
            Some(Action::RestartPlayer)
        );
        assert!(settings.step(-1, 0));
        assert_eq!(settings.pane, Pane::Rows);
        assert_eq!(settings.focused().and_then(|r| r.page), Some(Page::Playback));
        settings.open(Page::Playback);
        assert!(settings.back());
        assert_eq!(settings.pane, Pane::Rows);
        assert!(settings.back());
        assert_eq!(settings.pane, Pane::Sections);
        assert!(!settings.back(), "the column is where Back leaves the screen");
    }

    /// A poll while a page is open keeps the page and the position.
    #[test]
    fn a_poll_keeps_the_page_open() {
        let mut settings = Settings::new();
        settings.step(1, 0);
        settings.step(0, 1);
        settings.open(Page::Account);
        settings.compose(Some(&provider(true)), None, None);
        assert_eq!(settings.page(), Some(Page::Account));
        assert_eq!(settings.focused().and_then(|r| r.action), Some(Action::SignOut));
    }

    /// The whole point of the settings screen's power rows.
    #[test]
    fn every_destructive_row_asks_first() {
        let settings = Settings::new();
        let (actions, _) = reachable(&settings);
        for action in actions {
            if matches!(
                action,
                Action::Restart | Action::Shutdown | Action::RestartPlayer | Action::SignOut
            ) {
                assert!(action.confirms(), "{:?} does not confirm", action);
                assert!(!action.question().is_empty());
            }
        }
    }

    #[test]
    fn nothing_harmless_drags_a_confirmation_along() {
        assert!(!Action::OpenDiagnostics.confirms());
        assert!(!Action::WakeTelevision.confirms());
        assert!(!Action::StandbyTelevision.confirms());
        assert!(!Action::ChooseLeds.confirms());
        // An indicator light is not somebody's evening.
        for mode in LedMode::ALL {
            assert!(!Action::SetLeds(mode).confirms());
            assert!(Action::SetLeds(mode).question().is_empty());
        }
    }

    /// Cards that go somewhere carry a chevron; cards that do something do
    /// not; readings and headings are neither.
    #[test]
    fn a_row_is_drawn_as_what_it_does() {
        let settings = Settings::new();
        for row in settings.groups.iter().flat_map(|g| g.rows.iter()) {
            match row.kind() {
                Kind::Link => assert!(
                    row.page.is_some() || row.action.is_some_and(Action::leads_somewhere),
                    "{}",
                    row.label
                ),
                Kind::Action => assert!(row.action.is_some() && row.page.is_none()),
                Kind::Header | Kind::Reading => assert!(!row.selectable(), "{}", row.label),
            }
        }
    }

    // ------------------------------------------------------------ the account

    fn provider(authenticated: bool) -> serde_json::Value {
        serde_json::json!({"media": {"provider": {
            "authenticated": authenticated,
            "email": "someone@example.com",
            "addonCount": 7,
        }}})
    }

    fn account_rows(status: Option<&Value>) -> Vec<Row> {
        page_rows(Page::Account, status, None)
    }

    fn value_of<'a>(rows: &'a [Row], label: &str) -> &'a str {
        &rows
            .iter()
            .find(|row| row.label == label && !row.header)
            .unwrap_or_else(|| panic!("no {label} row"))
            .value
    }

    /// The web interface has had this since the beginning; the native shell is
    /// where a person actually sits.
    #[test]
    fn the_settings_screen_has_an_account_page() {
        let settings = Settings::new();
        let (_, pages) = reachable(&settings);
        assert!(pages.contains(&Page::Account));
    }

    #[test]
    fn a_box_with_no_account_offers_the_way_in() {
        let status = provider(false);
        let rows = account_rows(Some(&status));
        assert_eq!(value_of(&rows, "Durum"), "Bağlı değil");
        let actions: Vec<Action> = rows.iter().filter_map(|row| row.action).collect();
        // Stremio's way in, then OpenSubtitles.com's key (none kept yet).
        assert_eq!(actions, [Action::OpenAccount, Action::OpenSubtitles]);
        // A sign-out button in front of somebody who is not signed in is a
        // screen that has not read its own state.
        assert!(!actions.contains(&Action::SignOut));
    }

    #[test]
    fn a_connected_box_shows_the_account_and_offers_the_way_out() {
        let status = provider(true);
        let rows = account_rows(Some(&status));
        assert_eq!(value_of(&rows, "Durum"), "Bağlı");
        assert!(rows.iter().any(|row| row.value == "someone@example.com"));
        assert!(rows.iter().any(|row| row.value == "7"));
        let actions: Vec<Action> = rows.iter().filter_map(|row| row.action).collect();
        assert_eq!(actions, [Action::SignOut, Action::OpenSubtitles]);
    }

    /// The card on the category says the same thing the page does.
    #[test]
    fn the_account_card_tells_whether_it_is_connected() {
        for (authenticated, value) in [(true, "Bağlı"), (false, "Bağlı değil")] {
            let status = provider(authenticated);
            let groups = compose(Some(&status), None, None, &Interface::default());
            let card = groups[0]
                .rows
                .iter()
                .find(|row| row.page == Some(Page::Account))
                .expect("account card");
            assert_eq!(card.value, value);
        }
    }

    /// An unanswered status is a box that is not signed in, which is also what
    /// a box that has never been asked looks like.
    #[test]
    fn an_unanswered_status_does_not_claim_an_account() {
        let rows = account_rows(None);
        assert_eq!(value_of(&rows, "Durum"), "Bağlı değil");
        assert_eq!(
            rows.iter().filter_map(|row| row.action).collect::<Vec<_>>(),
            [Action::OpenAccount, Action::OpenSubtitles]
        );
    }

    /// Somebody's add-ons stop being the ones this box uses, so it asks first.
    #[test]
    fn signing_out_asks_first_and_signing_in_does_not() {
        assert!(Action::SignOut.confirms());
        assert!(!Action::SignOut.question().is_empty());
        assert!(!Action::OpenAccount.confirms());
        assert!(Action::OpenAccount.question().is_empty());
    }

    /// Nothing about the account may put a secret on the panel. The rows are
    /// built from the status, and the status has no password in it — this
    /// holds the screen to that even if one ever appeared.
    #[test]
    fn no_account_row_can_carry_a_secret() {
        let mut status = provider(true);
        status["media"]["provider"]["password"] = "hunter2".into();
        status["media"]["provider"]["authKey"] = "sekritkey".into();
        let groups = compose(Some(&status), None, None, &Interface::default());
        let rows = account_rows(Some(&status))
            .into_iter()
            .chain(groups.into_iter().flat_map(|g| g.rows));
        for row in rows {
            for field in [&row.label, &row.value] {
                assert!(!field.contains("hunter2"), "{field}");
                assert!(!field.contains("sekritkey"), "{field}");
            }
        }
    }

    // ------------------------------------------------------------- the lights

    fn answered(available: bool, mode: &str) -> serde_json::Value {
        serde_json::json!({
            "leds": {
                "available": available,
                "mode": mode,
                "leds": ["blue_led", "green_led"],
                "error": if available { serde_json::Value::Null } else { "test".into() },
            }
        })
    }

    fn device(status: Option<&Value>) -> Vec<Row> {
        compose(status, None, None, &Interface::default())
            .into_iter()
            .find(|group| group.title == "Cihaz")
            .expect("device section")
            .rows
    }

    fn lights(available: bool, mode: &str) -> Vec<Row> {
        device(Some(&answered(available, mode)))
    }

    fn lights_card(rows: &[Row]) -> Option<&Row> {
        rows.iter().find(|row| row.action == Some(Action::ChooseLeds))
    }

    /// The card says where the lights are, and a press opens the list rather
    /// than changing anything.
    #[test]
    fn the_lights_card_shows_the_mode_and_opens_a_list() {
        for (now, mode) in [("off", LedMode::Off), ("on", LedMode::On), ("heartbeat", LedMode::Heartbeat)] {
            let rows = lights(true, now);
            let card = lights_card(&rows).expect("a lights card");
            assert_eq!(card.value, mode.label(), "from {now}");
            assert_eq!(card.kind(), Kind::Link, "it opens something");
        }
    }

    fn lit(mode: &str) -> Settings {
        let mut settings = Settings::new();
        settings.compose(Some(&answered(true, mode)), None, None);
        section(&mut settings, "Cihaz");
        assert!(settings.step(1, 0));
        assert_eq!(settings.focused().and_then(|r| r.action), Some(Action::ChooseLeds));
        settings
    }

    /// The list opens on the mode the lights are in, marked as chosen.
    #[test]
    fn the_list_opens_on_the_current_mode() {
        let mut settings = lit("on");
        assert!(settings.open_choice());
        let view = settings.choice_view().expect("an open list");
        assert_eq!(view.focus, 1);
        let chosen: Vec<&str> = view
            .items
            .iter()
            .filter(|(_, _, now)| *now)
            .map(|(title, _, _)| title.as_str())
            .collect();
        assert_eq!(chosen, [LedMode::On.label()]);
        assert_eq!(view.items.len(), LedMode::ALL.len());
    }

    /// Moving never sets anything; Ok sets the one under the focus and closes.
    #[test]
    fn ok_sets_the_mode_under_the_focus() {
        let mut settings = lit("heartbeat");
        settings.open_choice();
        assert!(settings.step(0, -1));
        assert!(settings.step(0, -1));
        assert!(!settings.step(0, -1), "Kapalı is the top");
        assert!(!settings.step(1, 0), "sideways does nothing in a list");
        assert_eq!(settings.choose(), Some(Action::SetLeds(LedMode::Off)));
        assert!(!settings.choosing());
    }

    /// Choosing the mode the lights are already in changes nothing.
    #[test]
    fn choosing_the_current_mode_asks_for_nothing() {
        let mut settings = lit("off");
        settings.open_choice();
        assert_eq!(settings.choose(), None);
        assert!(!settings.choosing());
    }

    /// Back closes the list and leaves the remote on the card.
    #[test]
    fn back_closes_the_list_without_setting_anything() {
        let mut settings = lit("on");
        settings.open_choice();
        settings.step(0, 1);
        assert!(settings.back());
        assert!(!settings.choosing());
        assert_eq!(settings.pane, Pane::Rows);
        assert_eq!(settings.focused().and_then(|r| r.action), Some(Action::ChooseLeds));
    }

    /// No lights to set, no list — even if one was open when they went away.
    #[test]
    fn lights_that_go_away_close_the_list() {
        let mut settings = lit("on");
        settings.open_choice();
        settings.compose(Some(&answered(false, "off")), None, None);
        assert!(!settings.choosing());
        assert!(!settings.open_choice());
    }

    /// The question that started this: the lights were turned off and one was
    /// still lit. The screen has to answer it without anybody measuring a pin.
    #[test]
    fn the_red_light_is_explained_rather_than_offered() {
        for available in [true, false] {
            let rows = lights(available, "off");
            let red = rows
                .iter()
                .find(|row| row.label.contains("Kırmızı"))
                .unwrap_or_else(|| panic!("no red row, available={available}"));
            assert!(!red.selectable(), "the red light must not look changeable");
            assert!(red.value.contains("Kapatılamaz"));
        }
    }

    /// Every board that is not this one. A row that would do nothing is worse
    /// than a reading that says why.
    #[test]
    fn a_board_with_no_controllable_lights_offers_nothing_to_press() {
        let rows = lights(false, "off");
        assert!(lights_card(&rows).is_none());
    }

    /// Before the daemon has answered, the screen must not claim a mode.
    #[test]
    fn an_unanswered_status_does_not_invent_a_mode() {
        let rows = device(None);
        assert!(lights_card(&rows).is_none());
        assert!(rows.iter().any(|row| row.label == "Yeşil ve mavi led"));
    }

    // --------------------------------------------------------------- the fan

    fn fan_answer() -> serde_json::Value {
        serde_json::json!({"fan": {
            "available": true,
            "temperature_c": 52.4,
            "pwm": 50,
            "pwm_percent": 19.6,
            "rpm_available": false,
            "control_backend": "kernel-pwm-fan",
            "curve": mediabox_core::FanCurve::balanced(),
            "pending_reboot": false,
            "board_fix": "active",
            "boot_config_ready": true,
        }})
    }

    fn output_answer() -> serde_json::Value {
        serde_json::to_value(super::super::output::tests::status_for_tests()).unwrap()
    }

    /// The fan card opens the editor, Left from its first button comes back
    /// to the card, and neither changes the curve.
    #[test]
    fn the_cooling_card_hands_the_remote_to_the_editor_and_back() {
        let mut settings = Settings::new();
        settings.compose(Some(&fan_answer()), None, None);
        section(&mut settings, "Cihaz");
        let before = settings.cooling.draft().cloned();
        assert!(settings.step(1, 0));
        let card = settings
            .rows()
            .iter()
            .find(|row| row.page == Some(Page::Cooling))
            .expect("a cooling card")
            .clone();
        assert!(card.value.contains("52 °C"), "{}", card.value);
        assert!(settings.open(Page::Cooling));
        assert!(settings.is_cooling());
        assert_eq!(settings.heading().0, "Soğutma");
        assert!(settings.step(0, 1));
        assert!(settings.step(-1, 0));
        assert_eq!(settings.pane, Pane::Rows);
        assert!(!settings.is_cooling());
        assert_eq!(settings.cooling.draft().cloned(), before);
    }

    /// No fan, no editor: the category says why and nothing opens.
    #[test]
    fn a_board_with_no_fan_does_not_open_the_editor() {
        let mut settings = Settings::new();
        let status = serde_json::json!({"fan": {
            "available": false, "rpm_available": false, "control_backend": "kernel-pwm-fan",
            "pending_reboot": false, "board_fix": "not_needed", "boot_config_ready": false,
            "error": "bu kartta pwm-fan denetimli bir fan bulunamadı",
        }});
        settings.compose(Some(&status), None, None);
        let rows = device(Some(&status));
        let fan = rows.iter().find(|row| row.label == "Fan").expect("a fan reading");
        assert!(!fan.selectable());
        assert!(fan.value.contains("pwm-fan"));
        assert!(!settings.open(Page::Cooling));
        assert_eq!(settings.pane, Pane::Sections);
    }

    // ------------------------------------------------------------ the network

    fn connections(diagnostics: &Value) -> Vec<Row> {
        compose(None, Some(diagnostics), None, &Interface::default())
            .into_iter()
            .find(|group| group.title == "Bağlantılar")
            .expect("connections")
            .rows
    }

    fn plus_like(wired_up: bool) -> Value {
        serde_json::json!({
            "network": {
                "default": {"interface": if wired_up { "end1" } else { "wlan0" }, "gateway": "192.0.2.1"},
                "interfaces": [
                    {"name": "wlan0", "address": "192.0.2.74", "state": "up", "wireless": true},
                    {"name": "end1", "address": if wired_up { Value::from("192.0.2.80") } else { Value::Null },
                     "state": if wired_up { "up" } else { "down" }, "wireless": false},
                    {"name": "end0", "address": null, "state": "down", "wireless": false},
                ],
            },
            "wireless": {"wifi": {"state": "bağlı", "ssid": "Ev Ağı", "signal": -72,
                                  "address": "192.0.2.74", "interface": "wlan0"}},
        })
    }

    /// A phone is told where to go: the address the box's traffic leaves by.
    #[test]
    fn the_phone_remote_has_the_boxs_own_address() {
        assert_eq!(remote_address(None), "Okunuyor…");
        assert_eq!(remote_address(Some(&plus_like(true))), "http://192.0.2.80:8788");
        let nowhere = serde_json::json!({"network": {"interfaces": [{"name": "end0", "address": null, "state": "down"}]}});
        assert_eq!(remote_address(Some(&nowhere)), "Ağ bağlantısı yok");
    }

    /// What the display's matching is has not been said: no state is drawn,
    /// and there is nothing to turn over.
    #[test]
    fn refresh_matching_waits_for_the_daemon() {
        let row = refresh_matching(None);
        assert!(row.toggle.is_none() && row.disabled);
    }

    /// A Plus has two wired ports: both are listed, numbered, each with its
    /// own address — and the radio's address is its own line.
    #[test]
    fn every_wired_port_is_listed_with_its_own_address() {
        let rows = connections(&plus_like(true));
        assert_eq!(value_of(&rows, "Ethernet 1"), "Kablo takılı değil · end0");
        assert_eq!(value_of(&rows, "Ethernet 2"), "192.0.2.80 · end1");
        assert_eq!(value_of(&rows, "Wi-Fi adresi"), "192.0.2.74 · wlan0");
        assert_eq!(value_of(&rows, "Varsayılan bağlantı"), "Ethernet 2");
        assert!(rows.iter().all(|row| row.label != "Ethernet"), "numbered when there are two");
    }

    /// An Ultra has one: it is simply "Ethernet".
    #[test]
    fn a_single_wired_port_is_not_numbered() {
        let diagnostics = serde_json::json!({"network": {
            "default": {"interface": "end0", "gateway": "192.0.2.1"},
            "interfaces": [{"name": "end0", "address": "192.0.2.9", "state": "up", "wireless": false}],
        }});
        let rows = connections(&diagnostics);
        assert_eq!(value_of(&rows, "Ethernet"), "192.0.2.9 · end0");
        assert_eq!(value_of(&rows, "Varsayılan bağlantı"), "Ethernet");
        assert!(
            rows.iter().all(|row| !["Wi-Fi ağı", "Wi-Fi sinyali", "Wi-Fi adresi"].contains(&row.label.as_str())),
            "no radio, no radio rows"
        );
    }

    /// The network the radio is on, and how strong it is, in words and dBm.
    #[test]
    fn the_radio_says_its_network_and_its_signal() {
        let rows = connections(&plus_like(false));
        assert_eq!(value_of(&rows, "Wi-Fi ağı"), "Ev Ağı");
        let signal = rows.iter().find(|row| row.label == "Wi-Fi sinyali").expect("a signal row");
        assert_eq!(signal.value, "Orta · -72 dBm");
        assert_eq!(signal.tone, "warn", "a verdict, and a word beside the colour");
        assert_eq!(value_of(&rows, "Varsayılan bağlantı"), "Wi-Fi");
    }

    /// Nothing about the network is claimed before the daemon has answered.
    #[test]
    fn an_unanswered_network_claims_nothing() {
        let rows = compose(None, None, None, &Interface::default())
            .into_iter()
            .find(|group| group.title == "Bağlantılar")
            .unwrap()
            .rows;
        assert_eq!(value_of(&rows, "Durum"), "Okunuyor…");
        assert!(rows.iter().all(|row| !row.label.starts_with("Ethernet")));
    }

    fn two_ports() -> Value {
        serde_json::json!({"ethernet": {"ports": [
            {"name": "end1", "carrier": false, "config": {"mode": "dhcp"}},
            {"name": "end0", "carrier": true, "addresses": ["192.0.2.50/24"],
             "config": {"mode": "static", "address": "192.0.2.50", "prefix": 24}},
        ]}})
    }

    /// A card per wired port the daemon found, numbered as the "Ağ" rows
    /// number them, each saying how it takes its address.
    #[test]
    fn every_wired_port_has_a_card() {
        let groups = compose(Some(&two_ports()), None, None, &Interface::default());
        let rows = &groups.iter().find(|g| g.title == "Bağlantılar").unwrap().rows;
        let cards: Vec<(&str, &str, Option<&str>)> = rows
            .iter()
            .filter(|row| row.page == Some(Page::Ethernet))
            .map(|row| (row.label.as_str(), row.value.as_str(), row.port.as_deref()))
            .collect();
        assert_eq!(
            cards,
            [
                ("Ethernet 1", "Elle · 192.0.2.50/24", Some("end0")),
                ("Ethernet 2", "Otomatik (DHCP)", Some("end1")),
            ]
        );
        // A daemon that says nothing about ports: no cards, nothing invented.
        let groups = compose(None, None, None, &Interface::default());
        let rows = &groups.iter().find(|g| g.title == "Bağlantılar").unwrap().rows;
        assert!(rows.iter().all(|row| row.page != Some(Page::Ethernet)));
    }

    /// The card opens its own port's page, headed with its own name, and Left
    /// comes back to it.
    #[test]
    fn a_port_card_opens_that_port() {
        let mut settings = Settings::new();
        settings.compose(Some(&two_ports()), None, None);
        section(&mut settings, "Bağlantılar");
        assert!(settings.step(1, 0)); // Wi-Fi
        settings.step(0, 1); // Bluetooth
        settings.step(0, 1); // Ethernet 1
        settings.step(0, 1); // Ethernet 2
        assert_eq!(settings.focused().and_then(|r| r.port.clone()).as_deref(), Some("end1"));
        assert!(settings.open(Page::Ethernet));
        assert!(settings.is_ethernet());
        assert_eq!(settings.page_label(), "Ethernet 2");
        assert_eq!(settings.heading(), ("Ethernet 2".into(), "Adres ayarı · end1".into()));
        assert!(settings.step(-1, 0));
        assert_eq!(settings.pane, Pane::Rows);
        assert_eq!(settings.focused().and_then(|r| r.port.clone()).as_deref(), Some("end1"));
    }

    // ------------------------------------------------------------ the display

    /// The display card says what is on the wire, opens the simple face, and
    /// the advanced face is named in the heading.
    #[test]
    fn the_display_card_opens_the_editor() {
        let mut settings = Settings::new();
        let status = serde_json::json!({"output": output_answer()});
        settings.compose(Some(&status), None, None);
        section(&mut settings, "Görüntü ve Ses");
        assert!(settings.step(1, 0));
        let card = settings.focused().expect("the display card").clone();
        assert_eq!(card.page, Some(Page::Output));
        assert_eq!(card.value, "3840×2160 · 60 Hz");
        assert!(settings.open(Page::Output));
        assert!(settings.in_output());
        assert_eq!(settings.heading().0, "Ekran");
        // Left from the simple face comes back to the card.
        assert!(settings.step(-1, 0));
        assert_eq!(settings.pane, Pane::Rows);
    }

    /// No display to set: a reading that says why, not a card that does
    /// nothing.
    #[test]
    fn no_display_is_a_reading() {
        let status = serde_json::json!({"output": {"setting": {}, "error": "EDID okunamadı"}});
        let groups = compose(Some(&status), None, None, &Interface::default());
        let row = &groups[1].rows[0];
        assert!(!row.selectable());
        assert_eq!(row.value, "EDID okunamadı");
    }

    // ------------------------------------------------------------- HDMI-CEC

    fn cec_answer(settings: CecSettings, available: bool) -> Value {
        serde_json::json!({"cec": {
            "available": available,
            "adapter": "/dev/cec1 (dw_hdmi_qp)",
            "driver": "dw_hdmi_qp",
            "capabilities": [],
            "physical_address": "4.0.0.0",
            "logical_addresses": [4],
            "known_devices": [],
            "last_rx": null,
            "last_tx": null,
            "errors": {"receive": 0, "transmit": 0, "arbitration_lost": 0, "nack": 0, "low_drive": 0},
            "error": if available { Value::Null } else { Value::String("HDMI-CEC ayarlardan kapatıldı".into()) },
            "settings": settings,
            "session": {"tv_power": "standby"},
        }})
    }

    fn cec_page(settings: CecSettings) -> Settings {
        let mut screen = Settings::new();
        let status = cec_answer(settings, settings.enabled);
        screen.compose(Some(&status), None, None);
        section(&mut screen, "TV ve Kumanda");
        assert!(screen.step(1, 0));
        assert_eq!(screen.focused().and_then(|row| row.page), Some(Page::Cec));
        assert!(screen.open(Page::Cec));
        screen
    }

    /// Every row's action the remote can reach on the page, walking it.
    fn walk(screen: &mut Settings) -> Vec<Action> {
        let mut seen = vec![];
        seen.extend(screen.focused().and_then(|row| row.action));
        while screen.step(0, 1) {
            seen.extend(screen.focused().and_then(|row| row.action));
        }
        seen
    }

    #[test]
    fn the_cec_panel_has_every_row_and_all_of_them_reach() {
        let mut screen = cec_page(CecSettings::default());
        let labels: Vec<String> = screen.rows().iter().map(|row| row.label.clone()).collect();
        for wanted in [
            "HDMI-CEC",
            "TV kumandası",
            "Açılışta TV'yi aç",
            "Açılışta TV girişini seç",
            "Kapanışta TV'yi kapat",
            "Kapanışta önceki duruma dön",
            "Kapatma hedefi",
            "Başka girişe geçilince",
        ] {
            assert!(labels.iter().any(|label| label == wanted), "{wanted} missing: {labels:?}");
        }
        let actions = walk(&mut screen);
        assert_eq!(actions.len(), 8, "{actions:?}");
        assert_eq!(actions[0], Action::Cec(CecChange::Enabled(false)));
        assert!(actions.contains(&Action::ChooseCecTarget));
        assert!(actions.contains(&Action::ChooseCecSourceLost));
        // Every switch is a switch, and no row carries an icon.
        let switches = screen.rows().iter().filter(|row| row.toggle.is_some()).count();
        assert_eq!(switches, 6);
        assert!(screen.open_cec_source_lost());
        assert!(screen.step(0, 1));
        assert_eq!(screen.choose(), Some(Action::Cec(CecChange::OnActiveSourceLost(CecSourceLost::Standby))));
    }

    #[test]
    fn with_cec_off_only_the_master_switch_can_be_reached() {
        let kept = CecSettings {
            wake_tv_on_start: true,
            remote_control: false,
            power_target: CecPowerTarget::Broadcast,
            ..Default::default()
        };
        let mut screen = cec_page(kept.with(CecChange::Enabled(false)));
        // Drawn, greyed, with their kept values.
        let sub: Vec<&Row> = screen.rows().iter().filter(|row| row.action.is_some()).skip(1).collect();
        assert_eq!(sub.len(), 7);
        assert!(sub.iter().all(|row| row.disabled && !row.selectable()));
        assert!(sub.iter().any(|row| row.label == "Açılışta TV'yi aç" && row.toggle == Some(true)));
        assert!(sub.iter().any(|row| row.label == "Kapatma hedefi" && row.value == "Tüm cihazlar"));
        // The remote reaches the master switch and nothing else.
        assert_eq!(walk(&mut screen), [Action::Cec(CecChange::Enabled(true))]);
        // And the target list does not open.
        assert!(!screen.open_cec_choice());
        // The category's own CEC commands are greyed too.
        section(&mut screen, "TV ve Kumanda");
        let group = &screen.groups[screen.section].rows;
        for action in [Action::WakeTelevision, Action::StandbyTelevision] {
            let row = group.iter().find(|row| row.action == Some(action)).unwrap();
            assert!(!row.selectable(), "{action:?}");
        }
    }

    #[test]
    fn turning_cec_back_on_shows_every_kept_choice() {
        let kept = CecSettings {
            wake_tv_on_start: true,
            restore_power_on_shutdown: true,
            on_active_source_lost: CecSourceLost::Standby,
            ..Default::default()
        };
        let off = cec_page(kept.with(CecChange::Enabled(false)));
        let on = cec_page(kept);
        let values = |screen: &Settings| -> Vec<(String, String)> {
            screen.rows().iter().filter(|row| row.action.is_some()).skip(1).map(|row| (row.label.clone(), format!("{}{:?}", row.value, row.toggle))).collect()
        };
        assert_eq!(values(&off), values(&on));
        assert!(on.rows().iter().filter(|row| row.action.is_some()).all(Row::selectable));
    }

    #[test]
    fn the_power_target_is_chosen_from_a_list_not_stepped() {
        let mut screen = cec_page(CecSettings::default());
        assert!(screen.open_cec_choice());
        let view = screen.choice_view().unwrap();
        assert_eq!(view.items.len(), 3);
        assert!(view.items[0].2, "the kept one is marked");
        // Ok on the kept one changes nothing.
        assert_eq!(screen.choose(), None);
        assert!(screen.open_cec_choice());
        assert!(screen.step(0, 1));
        assert!(screen.step(0, 1));
        assert!(!screen.step(0, 1), "three options");
        assert_eq!(screen.choose(), Some(Action::Cec(CecChange::PowerTarget(CecPowerTarget::Broadcast))));
        assert!(!screen.choosing());
    }

    #[test]
    fn an_adapter_that_cannot_be_used_says_why() {
        let mut screen = Settings::new();
        let mut status = cec_answer(CecSettings::default(), false);
        status["cec"]["error"] = "/dev/cec1: fiziksel adres yok (f.f.f.f); televizyon bu soketi görmüyor".into();
        screen.compose(Some(&status), None, None);
        let rows = page_rows(Page::Cec, Some(&status), None);
        let state = rows.iter().find(|row| row.label == "Bağlantı").unwrap();
        assert!(state.value.contains("f.f.f.f") && state.tone == "warn", "{state:?}");
        // The panel itself stays usable: it is a setting, not a command.
        assert!(rows.iter().filter(|row| row.action.is_some()).all(Row::selectable));
    }

    #[test]
    fn the_power_category_shows_and_changes_what_the_daemon_kept() {
        let of = |power: mediabox_core::PowerStatus| serde_json::json!({ "power": power });
        let ready = mediabox_core::DisplaySleepSupport { supported: true, possible: true, reason: None };
        let mut status = mediabox_core::PowerStatus { display_sleep: ready.clone(), ..Default::default() };
        let mut settings = Settings::new();
        settings.compose(Some(&of(status.clone())), None, None);
        section(&mut settings, "Güç");
        settings.pane = Pane::Rows;
        let shown = |settings: &Settings| -> Vec<(String, String, Option<bool>, bool)> {
            settings.groups[settings.section]
                .rows
                .iter()
                .take(5)
                .map(|row| (row.label.clone(), row.value.clone(), row.toggle, row.disabled))
                .collect()
        };
        let row = |label: &str, value: &str, toggle, disabled| (label.to_string(), value.to_string(), toggle, disabled);
        assert_eq!(
            shown(&settings),
            [
                row("Otomatik ekran koruması", "", Some(true), false),
                row("Ekran koruyucu süresi", "15 dakika", None, false),
                row("Ekran koruyucu", "Saat", None, false),
                row("Ekranı uykuya al", "30 dakika", None, false),
                row("Oynatma sırasında ekranı açık tut", "", Some(true), false),
            ]
        );
        assert!(settings.open_screensaver_wait());
        let view = settings.choice_view().unwrap();
        assert_eq!((view.focus, view.items.len()), (2, 6));
        assert_eq!(settings.choose(), None, "the one kept changes nothing");
        assert!(settings.open_screensaver_wait());
        settings.step(0, 2);
        assert_eq!(settings.choose(), Some(Action::Power(PowerChange::ScreensaverMinutes(60))));
        assert!(settings.open_screensaver_wait());
        settings.step(0, 3);
        assert_eq!(settings.choose(), Some(Action::Power(PowerChange::Screensaver(false))));
        // Off: the wait says so and opens on it, and its look is not in force.
        status.settings = status.settings.with(PowerChange::Screensaver(false));
        // And a display that cannot sleep says that, and why.
        status.display_sleep = mediabox_core::DisplaySleepSupport {
            supported: false,
            possible: false,
            reason: Some("HDMI-CEC kullanılamıyor".into()),
        };
        settings.compose(Some(&of(status)), None, None);
        let rows = shown(&settings);
        assert_eq!(rows[1].1, "Kapalı");
        assert!(rows[2].3);
        assert_eq!((rows[3].1.as_str(), rows[3].3), ("HDMI-CEC kullanılamıyor", true));
        assert_eq!(settings.groups[settings.section].rows.len(), 5, "no rows of state");
        assert!(settings.open_screensaver_wait());
        assert_eq!(settings.choice_view().unwrap().focus, 5);
        // Every way the daemon says it, beside the wait (power.rs, `status`).
        let support = |supported, possible, reason: Option<&str>| mediabox_core::DisplaySleepSupport {
            supported,
            possible,
            reason: reason.map(Into::into),
        };
        let with = |display_sleep, minutes, error: Option<&str>| {
            let mut status = mediabox_core::PowerStatus { display_sleep, ..Default::default() };
            status.settings.display_sleep_minutes = minutes;
            status.error = error.map(Into::into);
            of(status)
        };
        for (display_sleep, minutes, value, disabled) in [
            (support(true, true, None), 30, "30 dakika", false),
            (support(true, true, None), 0, "Kapalı", false),
            (support(false, true, Some("TV başka girişte")), 30, "30 dakika · TV başka girişte", false),
            (support(false, true, Some("TV başka girişte")), 0, "Kapalı", false),
            (support(false, false, None), 30, "Desteklenmiyor", true),
            (support(false, false, Some("HDMI-CEC kapalı")), 0, "HDMI-CEC kapalı", true),
        ] {
            settings.compose(Some(&with(display_sleep, minutes, None)), None, None);
            let rows = shown(&settings);
            assert_eq!((rows[3].1.as_str(), rows[3].3), (value, disabled), "{minutes}: {value}");
        }
        // The chooser opens on the wait kept, whatever is said beside it.
        settings.compose(Some(&with(support(false, true, Some("TV girişi bilinmiyor")), 60, None)), None, None);
        assert!(settings.open_display_sleep());
        let view = settings.choice_view().unwrap();
        assert_eq!(DISPLAY_SLEEP_MINUTES[view.focus], 60);
        assert_eq!(settings.choose(), None, "the one kept changes nothing");
        // A focus on the wait stays on it as what is said changes, and as a
        // failure comes and goes after it.
        settings.compose(Some(&with(ready.clone(), 30, None)), None, None);
        while settings.focused().map(|row| row.label.as_str()) != Some(DISPLAY_SLEEP) {
            assert!(settings.step(0, 1), "down to the wait");
        }
        for (display_sleep, error) in [
            (support(false, true, Some("TV başka girişte")), None),
            (ready.clone(), Some("Televizyon bekleme komutuna uymadı")),
            (ready.clone(), None),
        ] {
            settings.compose(Some(&with(display_sleep, 30, error)), None, None);
            assert_eq!(settings.focused().map(|row| row.label.as_str()), Some(DISPLAY_SLEEP));
            let last = settings.groups[settings.section].rows.last().unwrap();
            assert_eq!(last.label == "Son deneme", error.is_some());
            if error.is_some() {
                assert_eq!(last.tone, "bad");
            }
        }
    }
}
