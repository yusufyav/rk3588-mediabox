//! The television's interface.
//!
//! It is a client of mediaboxd-rs and of nothing else. The control plane owns
//! which application holds the display, the media core owns what is playable
//! and how, and Kodi owns playback; this process draws, listens to the remote,
//! and asks.
//!
//! Everything a press can mean is in `actions.rs`, everything a screen's focus
//! can do is in `screens/`, and both are plain data with tests. What is left
//! here is the wiring: which screen is on the panel, what a chosen intent does
//! about it, and how an answer from the control plane reaches the right one.

mod textfit;
mod actions;
mod appearance;
mod board_gate;
mod cover;
mod curve;
mod detail;
mod fdstore;
mod gamepad;
#[cfg(feature = "gl-count")]
mod glcount;
#[cfg(test)]
mod hit;
mod images;
mod input;
mod keyboard;
mod layout;
mod metrics;
mod model;
mod motion_lab;
mod opening;
mod monitor;
mod platform;
mod pointer;
mod prefs;
mod route;
mod rpc;
mod screens;
mod session;
mod spotlight;
mod spatial;
mod state;
mod video;
mod vitals;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use mediabox_core::{InputAction, InputEvent, PowerAction};
use serde_json::Value;
use slint::ComponentHandle;

use actions::{Intent, Transport};
use route::Route;
use screens::power::{Press, Sheet};
use screens::settings::Action;

slint::include_modules!();

/// Where the daemon publishes normalised input. The television asks for `tv=1`
/// because navigation actions are only sent to the client that says it is the
/// one in the living room — without it a phone on the network moves in lockstep
/// with whoever holds the remote.
const EVENTS_URL: &str = "http://127.0.0.1:8787/v1/events?tv=1";

const CACHE_DIR: &str = "/var/lib/mediabox-ui/tv-imgcache";
const STATE_FILE: &str = "/var/lib/mediabox-ui/tv-state.json";
const SNAPSHOT_DIR: &str = "/var/lib/mediabox-ui/snapshots";

/// How long after the last keystroke the search box asks for suggestions:
/// stremio-web's own 250 ms. The search itself is never sent while typing.
const SUGGEST_DEBOUNCE: Duration = Duration::from_millis(250);

/// How long the remote rests on a poster before its full record is asked for.
const HERO_DWELL: Duration = Duration::from_millis(350);

/// The appliance is the only place this runs in earnest, and there the defaults
/// above are right. The overrides exist so the interface can be driven against
/// a forwarded socket from a developer's machine — which is how a shelf layout
/// gets looked at without a deploy.
fn socket_path() -> String {
    std::env::var("MEDIABOX_TV_SOCKET").unwrap_or_else(|_| rpc::DEFAULT_SOCKET.to_string())
}

fn events_url() -> String {
    std::env::var("MEDIABOX_TV_EVENTS").unwrap_or_else(|_| EVENTS_URL.to_string())
}

fn cache_dir() -> String {
    std::env::var("MEDIABOX_TV_CACHE").unwrap_or_else(|_| CACHE_DIR.to_string())
}

/// Where this interface notes, when it hands a film to Kodi, which title the
/// film was, for the interface Kodi hands the television back to. Beside the
/// session file, because the runtime directory goes when the unit stops.
fn kodi_return_file() -> std::path::PathBuf {
    std::path::Path::new(&state_file()).with_file_name("handed-to-kodi")
}

fn boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|id| id.trim().to_string())
        .unwrap_or_default()
}

fn mark_kodi_return(kind: &str, id: &str) {
    let _ = std::fs::write(kodi_return_file(), format!("{}\n{kind}\n{id}\n", boot_id()));
}

/// The title handed to Kodi in this boot, once: read and removed. A note
/// from an earlier boot is removed and ignored -- starting the box is
/// always the home screen.
fn take_kodi_return() -> Option<(String, String)> {
    let path = kodi_return_file();
    let text = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    parse_kodi_return(&text, &boot_id())
}

fn parse_kodi_return(text: &str, boot: &str) -> Option<(String, String)> {
    let mut lines = text.lines();
    let (written, kind, id) = (lines.next()?, lines.next()?, lines.next()?);
    (!boot.is_empty() && written == boot && !kind.is_empty() && !id.is_empty())
        .then(|| (kind.to_string(), id.to_string()))
}

fn state_file() -> String {
    std::env::var("MEDIABOX_TV_STATE").unwrap_or_else(|_| STATE_FILE.to_string())
}

/// What "Filmler ve Diziler > Ayarlar" keeps for itself (`prefs.rs`),
/// beside the session file.
fn prefs_file() -> std::path::PathBuf {
    match std::env::var_os("MEDIABOX_TV_PREFERENCES") {
        Some(path) => path.into(),
        None => std::path::Path::new(&state_file()).with_file_name("media-preferences.json"),
    }
}

/// An episode's still as stremio-web hides it (`Video.less`, `.blurred`):
/// `filter: blur(0.5rem)` -- 7.5px on the still's 8rem of 120px at 1920 --
/// kept per picture in `kept`.
fn spoiler_art(
    kept: &mut std::collections::HashMap<String, slint::Image>,
    url: &str,
    art: &slint::Image,
) -> slint::Image {
    if let Some(blurred) = kept.get(url) {
        return blurred.clone();
    }
    let Some(buffer) = art.to_rgba8() else {
        return art.clone();
    };
    let blurred = slint::Image::from_rgba8(images::blurred(&buffer, 0.5 * 15.0, 8.0 * 15.0));
    if kept.len() >= 128 {
        kept.clear();
    }
    kept.insert(url.to_string(), blurred.clone());
    blurred
}

/// The catalogue's "Arayüz" settings, beside its other preferences.
fn interface_prefs_file() -> std::path::PathBuf {
    prefs_file().with_file_name("media-interface.json")
}

/// Which face the home screen and the settings wear (`layout.rs`), beside
/// the session file and apart from any application's own preferences.
fn interface_file() -> std::path::PathBuf {
    match std::env::var_os("MEDIABOX_TV_INTERFACE") {
        Some(path) => path.into(),
        None => std::path::Path::new(&state_file()).with_file_name("interface-preferences.json"),
    }
}

/// Where the switch-on is recorded, beside the session file.
fn opening_switch_file() -> std::path::PathBuf {
    std::path::Path::new(&state_file()).with_file_name("opening-switch.json")
}

fn snapshot_dir() -> String {
    std::env::var("MEDIABOX_TV_SNAPSHOTS").unwrap_or_else(|_| SNAPSHOT_DIR.to_string())
}

thread_local! {
    /// How the background threads reach the interface. They post a closure to
    /// the event loop and it finds everything here, because nothing the
    /// interface owns is safe to send across a thread.
    static APP: RefCell<Option<Rc<RefCell<App>>>> = const { RefCell::new(None) };
}

/// A test's load on the interface, never the product's:
/// `MEDIABOX_TV_UI_LOAD=hz=10,monitor=1` draws the interface ten times a
/// second whether anything changed or not -- each a commit at the next
/// vblank, as many as a busy screen makes, at a known rate -- and opens live
/// television with its monitor (key M) up. No input device, no remote: the
/// heavy-interface gate's commits are the same every run. Unset, nothing.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(feature = "ui-test-load"), allow(dead_code))]
struct UiLoad {
    hz: f64,
    monitor: bool,
}

/// Only in a build with the `ui-test-load` feature: the product's binary has
/// neither the variable nor the load.
#[cfg(not(feature = "ui-test-load"))]
fn ui_load() -> Option<UiLoad> {
    None
}

#[cfg(feature = "ui-test-load")]
fn ui_load() -> Option<UiLoad> {
    static LOAD: std::sync::OnceLock<Option<UiLoad>> = std::sync::OnceLock::new();
    *LOAD.get_or_init(|| {
        let spec = std::env::var("MEDIABOX_TV_UI_LOAD").ok()?;
        let get = |key: &str| spec.split(',').find_map(|part| part.strip_prefix(key));
        let load = UiLoad {
            hz: get("hz=").and_then(|v| v.parse().ok()).filter(|hz: &f64| *hz > 0.0 && *hz <= 120.0)?,
            monitor: get("monitor=") == Some("1"),
        };
        eprintln!(
            "mediabox-tv: TEST YÜKÜ: arayüz saniyede {} kez çiziliyor, canlı monitör {}",
            load.hz,
            if load.monitor { "açık" } else { "kapalı" }
        );
        Some(load)
    })
}

fn with_app(f: impl FnOnce(&mut App)) {
    let app = APP.with(|slot| slot.borrow().clone());
    if let Some(app) = app {
        f(&mut app.borrow_mut());
    }
}

/// The player's picture subtitle came on, changed, moved or went.
pub(crate) fn picture_subtitle_changed() {
    with_app(|app| app.show_picture_caption());
}

/// How long the volume indicator stays up after the last change.
const VOLUME_OSD_LINGER: Duration = Duration::from_millis(2200);

#[derive(Clone, Copy)]
struct VolumeOsd {
    until: Instant,
    level: u8,
    muted: bool,
    bitstream: bool,
}

struct App {
    window: slint::Weak<MediaBoxWindow>,
    stack: route::Stack,

    home: state::Home,
    /// A pointer, wherever `pointer::policy` allows one: where it is and
    /// whether its arrow is drawn.
    pointer: pointer::Pointer,
    /// What the pointer's policy was last decided from; a change forgets
    /// what the pointer was over and pressing.
    pointer_context: Option<pointer::Context>,
    /// A wheel's part-detents and a touchpad's part-steps.
    scroller: pointer::Scroller,
    /// The button and the hand: a press, a drag, a scrub, a coast, a wheel
    /// (`pointer::Gesture`), one at a time.
    gesture: pointer::Gesture,
    /// Runs a coast's frames while one lasts, and nothing after.
    coast_timer: slint::Timer,
    /// The target the arrow is over and lit, and the surface's ground it is
    /// over where it has no target: what a wheel moves.
    pointer_lit: Option<(pointer::Zone, usize)>,
    pointer_area: Option<pointer::Lanes>,
    /// The target the arrow is over, lit or not: a hand that moved a surface
    /// lights nothing, and the arrow may still be over the same target when
    /// the wheel comes.
    pointer_over: Option<(pointer::Zone, usize)>,
    /// What the main button went down on, by what it is rather than where
    /// (`pointer_identity`): a release or a hold over a place that a load
    /// has given to another title since is no click and no hold.
    pointer_pressed_on: Option<String>,
    /// Where a list drawn as a window of rows starts while a pointer is in
    /// use, apart from the remote's focus.
    windows: pointer::Windows,
    /// What the surfaces a pointer moved show: where artwork is wanted.
    views: pointer::Views,
    /// The first row of each column of the film's panel that is drawn, as
    /// last painted: a pointer names a row by its place in what is drawn.
    np_menu_window: (usize, usize),
    /// The subtitle column's rows drawn, each its place among the tracks of
    /// the language or none for a heading; empty where there are none.
    np_track_rows: Vec<Option<usize>>,
    /// The first option of the catalogue settings' open list that is drawn,
    /// as last painted: a pointer names an option by its place in it.
    ms_picker_window: usize,
    /// The panel has been given to another application, which reads its own
    /// input. Cleared if it could not be started.
    handed_over: bool,
    /// Everything the media core last answered with, for the catalogue, the
    /// library and "Devam Et". Asked for each time "Filmler ve Diziler" is
    /// opened, and never by the home screen.
    shelves: Vec<state::Shelf>,
    /// A loader is out asking; opening the catalogue again does not send a
    /// second one.
    loading: bool,
    media: screens::media::Media,
    search: screens::search::Search,
    discover: screens::discover::Discover,
    library: screens::library::Library,
    settings: screens::settings::Settings,
    /// "Filmler ve Diziler > Ayarlar".
    media_settings: screens::media_settings::MediaSettings,
    /// What that screen keeps for itself: the player a source opens in,
    /// where a film left part-way starts, how the subtitle looks.
    prefs: prefs::MediaPreferences,
    /// The catalogue's "Arayüz" page (`prefs::InterfacePreferences`).
    ui_prefs: prefs::InterfacePreferences,
    /// A spoiler-blurred episode still, by its picture's address.
    spoilers: std::collections::HashMap<String, slint::Image>,
    /// The spotlight's backdrops as `.art` shows them, by address and size,
    /// and its logos cut to their ink.
    spot_art: std::collections::HashMap<(String, u32, u32), slint::Image>,
    spot_logos: std::collections::HashMap<String, (slint::Image, slint::Image, f32)>,
    /// Titles whose account record the spotlight has asked for.
    spot_asked: std::collections::HashSet<String>,
    /// The spotlight's catalogue picker, while it is open over "Arayüz".
    spot_picker: Option<screens::spot_picker::SpotPicker>,
    /// "Ayarlar > İçerik": the account's content settings as the media core
    /// last listed them, and where the remote is on the page.
    content: Option<screens::content::Listing>,
    content_page: screens::content::ContentPage,
    /// A change sent and not answered yet: no other is sent meanwhile.
    content_busy: bool,
    /// The list's lines, one model for as long as the interface runs, so a
    /// line that moves glides; and whether its lines glide on this paint.
    content_items: Rc<slint::VecModel<CtItem>>,
    content_items_bound: bool,
    content_glide: bool,
    /// The state of the settings shown (`Listing::instance`, `revision`).
    content_instance: Option<String>,
    content_revision: u64,
    /// What is shown came from another run of the media core than the one
    /// before it: the number of the read asked since, whose answer (or a
    /// later one's) says what the running one holds.
    content_unsure: Option<u64>,
    /// What was shown when a dropped line was sent: the drop's own move is
    /// made at its end only if nothing newer has been shown since.
    content_drop_shown: (Option<String>, u64),
    /// The listing as it was when the change under way was sent, and which
    /// state it was: put back if the change is not known to be kept and
    /// nothing newer has been shown since.
    content_before: Option<(screens::content::Listing, (Option<String>, u64))>,
    /// Whether the change a drop sent has been answered since the drop.
    content_drop_answered: bool,
    /// The detail's source lines, one model for as long as the interface
    /// runs: a line under a pressed button keeps its `TouchArea`, so the
    /// release reaches it, as later addons' sources come in.
    detail_source_rows: Rc<slint::VecModel<SourceRow>>,
    detail_source_rows_bound: bool,
    /// Which source each of those lines is (the stream as the media core
    /// sent it): a line may look the same and be another addon's.
    detail_source_ids: Vec<Value>,
    /// Its tray's status said louder, and whether for the last catalogue
    /// (`nudge`, 2.4s).
    spot_nudge: Option<(bool, Instant)>,
    spot_nudge_timer: slint::Timer,
    /// The face of the home screen and the settings, and where it is kept.
    layout: layout::Layout,
    interface: std::path::PathBuf,
    /// The rest of that file: Quiet OS's motion and the opening
    /// (`appearance.rs`). `layout` above is its face.
    appearance: appearance::Interface,
    /// Ends the opening's preview when it has played.
    intro_timer: slint::Timer,
    /// The switch-on's logo (opening.rs): its clock, whether the opening
    /// follows it, frames drawn, when its mode went on the wire, when it began.
    opening_timer: slint::Timer,
    opening_intro: bool,
    opening_drawn: u32,
    opening_committed: Option<Instant>,
    opening_at: Option<Instant>,
    account: screens::account::Account,
    /// The OpenSubtitles.com account "Hesabı kaldır" was asked about: the
    /// one taken away on yes, and only if it is still the one in use.
    opensubtitles_removing: Option<String>,
    wifi: screens::wireless::Wifi,
    bt: screens::wireless::Bluetooth,
    diagnostics: screens::diagnostics::Diagnostics,
    now: screens::now_playing::NowPlaying,

    detail: Option<detail::Detail>,
    /// The power sheet, or a confirmation, over anything.
    sheet: Option<Sheet>,

    images: images::ImageManager,
    meter: metrics::Metrics,
    dispatcher: input::Dispatcher,
    store: session::Store,

    /// The last answers from the control plane, kept so the settings and
    /// diagnostics screens can be composed without asking again.
    status: Option<Value>,
    diag: Option<Value>,
    display: Option<model::DisplayStatus>,

    /// The indicator-light mode the viewer just chose, until the daemon has
    /// confirmed it.
    ///
    /// The machine poll runs every ten seconds, so a row drawn only from its
    /// answer sits on the old value for up to ten seconds after a press. That
    /// is not a slow daemon — it writes sysfs in about a millisecond — it is a
    /// row waiting for a timer it has no reason to wait for. So the press
    /// changes the row on the same frame, the daemon's answer replaces it, and
    /// a poll that was already in flight when the press happened is ignored
    /// for this one field: it cannot know about a choice made after it left.
    leds_drawn: Drawn,
    /// A CEC panel change on its way: the drawn value is the one pressed, and
    /// the machine poll does not put the old one back meanwhile.
    cec_drawn: Drawn,
    power_drawn: Drawn,
    /// What covers the interface while nobody is using the box.
    cover: cover::Cover,
    cover_timer: slint::Timer,
    /// The seconds last drawn on the display question, and whether its
    /// buttons were taking Ok yet, so it is redrawn when either changes and
    /// not four times a second.
    output_seconds: (u32, bool),
    /// The same for the wired port's question.
    ethernet_seconds: Option<(u32, bool)>,
    /// A fan curve save or reset is in flight. The same guard as the two
    /// above: a poll that left before it cannot know the curve was saved.
    fan_pending: bool,

    /// Whether the film's controls were up when the key being acted on was
    /// pressed. Read only by Back; see there.
    controls_were_open: bool,

    /// Whether a handover to Kodi is in flight.
    ///
    /// The player takes a moment to let go of the plane, and for that moment
    /// the watcher below sees a picture with no film state behind it and
    /// adopts it — which would put the interface back on the now-playing
    /// screen in the middle of handing the television to Kodi.
    handing_over: bool,
    /// When a film on our own player was last closed from here. The plane
    /// can still show its last frame for a moment after, and that frame is
    /// not a film someone else started.
    left_film: Option<Instant>,
    /// The subtitle line drawn over the film now.
    caption: String,
    /// How many times a subtitle setting the control plane keeps was changed
    /// here, so an answer read before the last change cannot put it back.
    subtitle_generation: u64,
    /// Ok held down where a hold means something of its own, and not yet
    /// let go.
    ok_hold: Option<OkHold>,
    /// Space is down on a film: the keyboard repeats it while held, and one
    /// press is one pause.
    space_down: bool,
    /// Backspace is down: what it erased last was the end of the text, and
    /// only a press of its own is Back.
    backspace_down: bool,
    /// The keyboard's key that the opening took, while it is down.
    opening_key: Option<String>,

    /// The film this interface started on its own video plane, if there is
    /// one.
    ///
    /// Which player a transport key reaches is decided by this and nothing
    /// else: the two are never both running, and asking the control plane what
    /// is playing would answer a frame too late.
    here: Option<Playing>,
    /// Live television, while its screen is open (`screens::live`).
    live: Option<screens::live::Live>,
    /// What live television keeps between sessions.
    live_kept: LiveKept,
    /// When the channels and the guide were last asked for.
    live_asked: Option<Instant>,
    /// When the channel setup's progress was last asked for.
    live_setup_asked: Option<Instant>,
    /// The manual scan form's signal reading: last asked, and the carrier it
    /// is of while one is on.
    live_signal_asked: Option<Instant>,
    live_signal_of: Option<mediabox_core::LiveSource>,
    /// The channel the player was last asked to play.
    live_tuned: Option<u16>,
    /// When the receiver's link was last asked for (`live_receiver_arrived`),
    /// and whether live television is waiting for it: a channel is opened
    /// again once it can carry one.
    live_receiver_asked: Option<Instant>,
    live_receiver_lost: bool,
    /// The receiver's state as the control plane last reported it
    /// (`film_moved`): what a stalled channel says.
    live_receiver_state: Option<String>,
    /// The live monitor is on the screen (key M on live television).
    live_monitor: bool,
    live_monitor_painted: Option<Instant>,
    live_reports: monitor::PlayerReports,
    /// The channel last opened again because its player ended without a
    /// reason, and when: once, not over and over (`film_finished`).
    live_reopened: Option<(u16, Instant)>,
    /// Full records of titles the remote has rested on in a grid, so the
    /// record beside it can say what a title is without opening it. An entry
    /// from the account's library carries a name and a poster and little else.
    hero_meta: std::collections::HashMap<String, model::Meta>,
    /// And the account's record of those titles, for Discover's library and
    /// watched buttons.
    hero_state: std::collections::HashMap<String, model::TitleState>,
    /// The spotlight title whose library button was pressed before the
    /// account's word on it came.
    spot_library_pending: Option<String>,
    /// "Günün Seçimi"'s slides, kept from paint to paint.
    spot_model: std::rc::Rc<slint::VecModel<SpotSlide>>,
    spot_model_bound: bool,
    /// The account's library as the media core last listed it, all of it: the
    /// library screen is built from this, not from the shelves, which carry
    /// only the first few titles of it.
    library_listing: Option<model::LibraryListing>,
    /// The board's catalogues in the order they are shown, with what each
    /// last answered, and the load they belong to (`spawn_loader`).
    board: Vec<model::CatalogRow>,
    board_load: u64,
    /// The load whose plan of catalogues has come, and the one whose library
    /// has answered or failed: "not yet" is not "empty".
    board_planned_load: u64,
    library_done_load: u64,
    /// The board asked for from the home screen and not on the panel yet:
    /// since when (`board_settle`). The keys pressed meanwhile are the
    /// board's, played on it once it is up.
    board_gate: board_gate::Gate,
    board_wait_timer: slint::Timer,
    /// When the board last went up from the home screen: its first second
    /// is on the timeline (`board-tiles`).
    board_up_at: Option<Instant>,
    /// The board was loaded once the home screen was up.
    board_prewarmed: bool,
    /// How each of `board` has answered in this load.
    board_answered: Vec<spotlight::Answer>,
    /// The (load, row) whose page "Günün Seçimi" has asked for since.
    spot_widened: std::collections::HashSet<(u64, usize)>,
    /// The board's load is under way: catalogues that have not answered
    /// keep their empty place (`state::shelves_from`).
    board_pending: bool,

    detail_backdrop: Option<String>,
    /// The title's logo cut to its ink (`images::ink`), and the address it
    /// was cut from: cut once, not on every paint.
    detail_logo: Option<(String, slint::Image)>,
    /// When the line along the bottom stops being true. See `say`.
    notice_until: Option<Instant>,
    /// When the Bluetooth glyph goes away.
    device_toast_until: Option<Instant>,
    /// The Bluetooth links the kernel has open (`/sys/class/bluetooth`,
    /// `hci0:<handle>`), as last looked at; `None` before the first look.
    bt_links: Option<Vec<String>>,
    /// The devices bluez says are connected, for Quiet OS's home bar and its
    /// card when one comes or goes (`peripherals_read`).
    peripherals: Vec<Peripheral>,
    /// Whether there has been a look to compare the next one with: what the
    /// first finds was there already, and is not said.
    peripherals_known: bool,
    /// A look at them asked of the daemon and not answered; and whether the
    /// links changed again meanwhile.
    peripherals_reading: bool,
    peripherals_again: bool,
    /// Moves on when the face changes: an answer asked before that is not
    /// this watch's (`forget_peripherals`).
    peripherals_era: u32,
    /// Moves on with each of Quiet OS's device cards, and the ones waiting
    /// for the card on the panel to go: one look can find several devices
    /// gone (the radio switched off), and each is said.
    device_toast_seq: i32,
    device_cards: std::collections::VecDeque<(Peripheral, bool)>,
    /// When bluez is next asked again without a link changing, and how many
    /// of the near follow-ups after a change are left: a device can be
    /// missing from bluez's first answer after its link is up, its battery
    /// nearly always is, and it drains while the device stays
    /// (`watch_links`).
    peripherals_due: Option<Instant>,
    peripherals_follow_ups: u8,
    /// The volume indicator: until when it is up, and what it shows.
    volume_osd: Option<VolumeOsd>,
    /// The level and the mute before the keys not answered yet: what the
    /// daemon last kept, and what a refusal goes back to.
    volume_kept: Option<(u8, bool)>,
    /// What asks for the subtitle line (`App::watch_captions`).
    caption_timer: slint::Timer,
    detail_fade: f32,
    /// A title was opened and its page has not been on the panel yet: the
    /// next frame drawn lets its entrance run (`detail-entered`).
    detail_entering: bool,
    /// Bumped every time a detail screen is opened, so an answer for a title
    /// the viewer has already left is dropped instead of overwriting the one
    /// they are looking at.
    epoch: u64,
    /// What to restore once the shelves land, read from disk at startup.
    resume: Option<session::Snapshot>,
    /// Where the remote is on the account mark at the top right: 0 not on
    /// it, 1 the mark, 2 the button in its menu.
    account_focus: i32,
    /// The Wi-Fi screen's status poll is scheduled.
    wifi_polling: bool,
    /// The Bluetooth screen's.
    bt_polling: bool,
    /// Quiet OS's Motion Lab, inert unless MEDIABOX_TV_MOTION_LAB is set.
    lab: motion_lab::Lab,
}

/// A view painted again with what it already shows is not a change: each
/// model of `next` whose rows are those of the one on the panel is that one,
/// so `next == now` and nothing is set. (Slint compares models by identity; a
/// new model of the same rows is a change, and every animated binding on the
/// view is evaluated again and animates -- to where it already is.)
macro_rules! keep_models {
    ($now:expr, $next:expr, $($field:ident),+ $(,)?) => {
        $(
            if same_rows(&$now.$field, &$next.$field) {
                $next.$field = $now.$field.clone();
            }
        )+
    };
}

impl App {
    fn route(&self) -> Route {
        self.stack.current()
    }

    fn modal(&self) -> bool {
        self.sheet.is_some()
    }

    // ------------------------------------------------------------------ input

    /// A press that survived the dispatcher.
    fn act(&mut self, action: InputAction) {
        self.meter.key_accepted();
        // Live television reads its keys before the routing table: the
        // channel keys, the number pad and the guide are only its. Home,
        // Power and the volume stay the box's.
        if self.route() == Route::Live
            && self.live.is_some()
            && self.sheet.is_none()
            && !matches!(
                action,
                InputAction::Home | InputAction::Power | InputAction::VolumeUp | InputAction::VolumeDown | InputAction::Mute
            )
        {
            self.act_on_live(action);
            return;
        }
        // The board asked for and not up yet: its keys wait for it, Back
        // stays here, anything else is no longer waiting for it.
        let waiting = self.board_gate.waiting();
        match self.board_gate.press(action) {
            board_gate::Press::Held => {
                mediabox_core::timeline!("board-key", "held={action:?}");
                return;
            }
            board_gate::Press::Cancelled => {
                self.board_wait_timer.stop();
                eprintln!("mediabox-tv.board opening cancelled");
                // Back a second time from a title's page: past the board that
                // was coming, as it would be from the board itself.
                if self.route() == Route::Detail {
                    self.stack.pop();
                    self.step_back();
                }
                return;
            }
            board_gate::Press::Pass => {
                if waiting && !self.board_gate.waiting() {
                    self.board_wait_timer.stop();
                    eprintln!("mediabox-tv.board opening cancelled");
                }
            }
        }
        let intent = actions::intent_for(self.route(), self.modal(), action);

        // A film is watched, not operated: the controls are down until somebody
        // presses something, and then they are up for a few seconds. Any key
        // does it, including the one that is about to be acted on — pressing
        // Right on a film that shows nothing must both reveal the controls and
        // move the focus, or the second press is the one that appears to work.
        self.controls_were_open = self.controls_open();
        if self.here.is_some() && !matches!(intent, Intent::Ignore) {
            self.open_controls();
        }

        if self.sheet.is_some() {
            self.act_on_sheet(intent);
            return;
        }
        if self.act_on_account_mark(intent) {
            return;
        }
        match intent {
            // Home is out of the film, as on every television: the film is
            // closed -- its place kept on the account -- and the home screen
            // is what is on the panel. It used to reset the screens under a
            // film that went on playing, and every key after it went to a
            // home screen nobody could see.
            Intent::GoHome => {
                if self.live.is_some() {
                    self.leave_live();
                } else if self.here.is_some() {
                    self.transport(Transport::Stop);
                }
                self.go_home();
            }
            Intent::OfferPower => {
                let television = screens::settings::cec_settings(self.status.as_ref())
                    .is_some_and(|settings| settings.enabled);
                self.open_sheet(Sheet::power_with(television, self.layout == layout::Layout::Quiet))
            }
            Intent::Options => self.options(),
            Intent::Transport(transport) => self.transport(transport),
            Intent::Ignore => {}
            // While a film is on the panel the panel is the film and its
            // controls, whatever screen is under it: that is where the keys go.
            _ if self.here.is_some() => self.act_on_now_playing(intent),
            _ => match self.route() {
                Route::Home | Route::Boot => self.act_on_home(intent),
                Route::Media => self.act_on_media(intent),
                Route::Search => self.act_on_search(intent),
                Route::Discover => self.act_on_discover(intent),
                Route::Library => self.act_on_library(intent),
                Route::Detail => self.act_on_detail(intent),
                Route::NowPlaying => self.act_on_now_playing(intent),
                Route::Settings => self.act_on_settings(intent),
                Route::MediaSettings => self.act_on_media_settings(intent),
                Route::Account => self.act_on_account(intent),
                Route::Diagnostics => self.act_on_diagnostics(intent),
                Route::Wifi => self.act_on_wifi(intent),
                Route::Bluetooth => self.act_on_bluetooth(intent),
                Route::Live => {}
            },
        }
    }

    /// Whether the remote is on the search box of a page that draws the
    /// reference's frame: the one place the account mark is reached from.
    fn on_search_box(&self) -> bool {
        match self.route() {
            Route::Media => self.media.zone == screens::media::Zone::Search,
            Route::Discover => self.discover.zone == screens::discover::Zone::Search,
            Route::Library => self.library.zone == screens::library::Zone::Search,
            Route::Search => {
                self.search.pane == screens::search::Pane::Box && !self.search.editing
            }
            _ => false,
        }
    }

    /// The account mark at the top right, right of the search box. Returns
    /// whether the press was its.
    fn act_on_account_mark(&mut self, intent: Intent) -> bool {
        if !self.on_search_box() {
            self.account_focus = 0;
            return false;
        }
        match (self.account_focus, intent) {
            (0, Intent::Move(1, 0)) => self.account_focus = 1,
            (0, _) => return false,
            (1, Intent::Move(-1, 0)) | (_, Intent::Dismiss) => self.account_focus = 0,
            (1, Intent::Move(0, 1)) | (1, Intent::Select) => self.account_focus = 2,
            (2, Intent::Move(0, -1)) => self.account_focus = 1,
            // Down off the menu is the page under it, as it is from the box.
            (2, Intent::Move(0, 1)) => {
                self.account_focus = 0;
                return false;
            }
            (2, Intent::Select) => {
                let signed = screens::account::Session::from_status(self.status.as_ref()).authenticated;
                self.account_focus = 0;
                if signed {
                    self.say("Oturum kapatılıyor…".into());
                    spawn_media_logout();
                } else {
                    self.account.open(self.status.as_ref());
                    self.open(Route::Account);
                    return true;
                }
            }
            _ => {}
        }
        self.paint();
        true
    }

    /// Backspace, which is a deletion on a screen that holds text and the way
    /// out everywhere else.
    ///
    /// One rule for every field: a letter off while there is one, and Back
    /// when there is nothing left to take -- on a press of its own. Held
    /// down, it empties the field and stops there: the repeat that finds it
    /// empty does not close the screen under the hand.
    fn backspace(&mut self) {
        let held = std::mem::replace(&mut self.backspace_down, true);
        if self.modal() {
            self.act(InputAction::Back);
            return;
        }
        let erased = match self.route() {
            Route::Search => {
                let edited = self.search.typed('\u{8}') == screens::search::Press::Edited;
                if edited {
                    self.suggest_soon();
                }
                edited
            }
            // With the caret at the start of what is written nothing comes
            // off, and nothing is left either: the form stays.
            Route::Account => self.account.typed('\u{8}') || self.account.holds_text(),
            Route::Wifi if self.wifi.typing() => self.wifi.typed('\u{8}'),
            // A letter off a field of "İçerik".
            Route::MediaSettings if self.content_typing() => self.content_page.typed('\u{8}'),
            // A letter off the spotlight picker's search.
            Route::MediaSettings if self.spot_picker.as_ref().is_some_and(|picker| picker.editing) => {
                self.spot_picker.as_mut().is_some_and(|picker| picker.typed('\u{8}'))
            }
            // A digit off a wired port's number pad.
            Route::Settings if self.settings.typing_ethernet() => self.settings.ethernet.backspace(),
            // A digit typed into a fan curve cell, then the edit itself.
            Route::Settings if self.settings.typing_cooling() => self.settings.cooling.backspace(),
            _ => {
                self.act(InputAction::Back);
                return;
            }
        };
        if erased {
            self.paint();
        } else if !held {
            self.act(InputAction::Back);
        }
    }

    /// Text from a real keyboard.
    ///
    /// Two screens have somewhere to put it — the search box and the account
    /// form — and on both it types without moving the focus, so a person who
    /// starts on the keyboard and then reaches for the remote finds it where
    /// they left it. Everywhere else a letter is not a command and is dropped.
    fn typed(&mut self, c: char) {
        if self.modal() {
            return;
        }
        match self.route() {
            // A field of "İçerik": Enter is the field's own -- a name kept,
            // a tag added.
            Route::MediaSettings if self.content_typing() => {
                if c == '\r' || c == '\n' {
                    if let Some(listing) = self.content.clone() {
                        let act = self.content_page.select(&listing);
                        self.content_act(act);
                    }
                } else if self.content_page.typed(c) {
                    self.paint();
                }
            }
            // The spotlight picker's search: Enter is done typing.
            Route::MediaSettings if self.spot_picker.as_ref().is_some_and(|picker| picker.editing) => {
                let picker = self.spot_picker.as_mut().expect("open");
                if c == '\r' || c == '\n' {
                    picker.editing = false;
                    self.paint();
                } else if picker.typed(c) {
                    self.paint();
                }
            }
            Route::Search => {
                if self.search.typed(c) == screens::search::Press::Edited {
                    self.suggest_soon();
                    self.paint();
                }
            }
            Route::Account => {
                if c == '\r' || c == '\n' {
                    match self.account.typed_enter() {
                        screens::account::Press::SignIn => self.sign_in(),
                        screens::account::Press::Changed => self.paint(),
                        screens::account::Press::Nothing => {}
                    }
                } else if self.account.typed(c) {
                    self.paint();
                }
            }
            // The Wi-Fi password. A viewer with a keyboard plugged in should
            // never have to walk a letter grid to type one.
            Route::Wifi => {
                if c == '\r' || c == '\n' {
                    if self.wifi.typed_enter() == screens::wireless::Press::Join {
                        self.join_wifi();
                    } else {
                        self.paint();
                    }
                } else if self.wifi.typed(c) {
                    self.paint();
                }
            }
            // Digits into the fan curve table: a temperature or a percent,
            // without walking a value up one step at a time.
            Route::Settings if self.settings.typing_ethernet() => {
                if self.settings.ethernet.typed(c) {
                    self.paint();
                }
            }
            Route::Settings if self.settings.typing_cooling() => {
                if self.settings.cooling.typed(c) {
                    self.paint();
                }
            }
            // A keyboard on live television: its digits are the number pad,
            // G the guide, I the banner and M the live monitor.
            Route::Live => {
                if c == 'm' || c == 'M' {
                    self.live_monitor = !self.live_monitor;
                    self.live_monitor_painted = None;
                    if self.live_monitor {
                        self.live_reports.read();
                    }
                    self.paint();
                    return;
                }
                let action = match c {
                    '0'..='9' => InputAction::of_digit(c as u8 - b'0'),
                    'g' | 'G' => Some(InputAction::Guide),
                    'i' | 'I' => Some(InputAction::Info),
                    _ => None,
                };
                if let Some(action) = action {
                    self.act(action);
                }
            }
            _ => {}
        }
    }

    // ----------------------------------------------------------------- sheets

    fn open_sheet(&mut self, sheet: Sheet) {
        // An Ok still down went down on what is now under the sheet: it is
        // spent, and neither its repeats nor its release press the sheet.
        if let Some(hold) = self.ok_hold.as_mut() {
            hold.fired = true;
        }
        self.sheet = Some(sheet);
        self.paint();
    }

    fn close_sheet(&mut self) {
        self.sheet = None;
        // A download asked about and not said yes to is forgotten with the
        // question.
        self.now.pending_fetch = None;
        self.paint();
    }

    fn act_on_sheet(&mut self, intent: Intent) {
        // The box's volume, whatever is asked over the screen; the rest of
        // the transport stays out of a sheet (`actions::intent_for`).
        if let Intent::Transport(transport) = intent {
            self.transport(transport);
            return;
        }
        let Some(sheet) = self.sheet.as_mut() else {
            return;
        };
        match intent {
            Intent::Move(dx, dy) => {
                if sheet.step(dx, dy) {
                    self.paint();
                }
            }
            Intent::Dismiss => self.close_sheet(),
            Intent::Select => match sheet.press() {
                Press::Close => self.close_sheet(),
                Press::Ask(action, question) => {
                    self.sheet = Some(Sheet::confirm(action, &question));
                    self.paint();
                }
                Press::Do(action) => {
                    // The subtitle the question was over, before closing it
                    // forgets which.
                    let pending = self.now.pending_fetch.take();
                    self.close_sheet();
                    self.now.pending_fetch = pending;
                    self.run(action);
                }
                // Where it starts is answered; which player is next.
                Press::Play(start) => {
                    self.close_sheet();
                    self.choose_player(start);
                }
                Press::PlayHere(start) => {
                    self.close_sheet();
                    self.start_here(start);
                }
                Press::PlayKodi(start) => {
                    self.close_sheet();
                    self.start_on_kodi(start);
                }
                Press::AskPeer(op, question) => {
                    self.sheet = Some(Sheet::ConfirmPeer { question, op, yes: false });
                    self.paint();
                }
                Press::Peer(op) => {
                    self.close_sheet();
                    self.peer(op);
                }
                Press::Stay => {}
            },
            _ => {}
        }
    }

    // --------------------------------------------------------------- the home

    fn go_home(&mut self) {
        self.stack.reset(Route::Home);
        self.detail = None;
        self.paint();
        self.remember();
    }

    fn act_on_home(&mut self, intent: Intent) {
        if self.lab_open()
            && let Some(window) = self.window.upgrade()
        {
            self.lab.act(&window, intent);
            // The lab turns the same values the settings do: kept the same way.
            let turned = appearance::Motion::read(&window.global::<QuietMotion>());
            if turned != self.appearance.motion {
                self.appearance.motion = turned;
                self.keep_appearance();
            }
            self.paint();
            return;
        }
        match intent {
            // The classic launcher is a row; Quiet OS's is a column, and
            // either arrow along it walks the same list.
            Intent::Move(dx, dy) => {
                let along = match self.layout {
                    layout::Layout::Classic => dx,
                    layout::Layout::Quiet => if dy != 0 { dy } else { dx },
                };
                if self.home.step(along as isize) {
                    self.paint();
                }
            }
            Intent::Select => self.launch(),
            // There is no screen behind this one -- the television was turned on
            // here -- so Back does nothing, on purpose: a home screen that
            // reacts to Back by changing is a home screen nobody can tell they
            // have reached.
            _ => {}
        }
    }

    // ------------------------------------------------------------ the pointer

    /// What the pointer's policy is decided from (`pointer::policy`).
    fn pointer_context(&self) -> pointer::Context {
        let route = self.route();
        // A film this interface plays is its player, over whatever route it
        // was started from; live television plays through the same player
        // and is its own route.
        let film = self.here.is_some() && self.live.is_none();
        pointer::Context {
            route,
            layer: if self.sheet.is_some() {
                pointer::Layer::Sheet
            } else if film {
                if self.now.menu == screens::now_playing::Menu::None {
                    pointer::Layer::Screen
                } else {
                    pointer::Layer::Choice
                }
            } else if match route {
                Route::Settings => self.settings.modal(),
                Route::Media => self.media.modal(),
                Route::Discover => self.discover.modal(),
                Route::Library => self.library.modal(),
                // A control's list, or the spotlight's catalogue picker.
                Route::MediaSettings => self.media_settings.modal() || self.spot_picker.is_some(),
                Route::Detail => self
                    .detail
                    .as_ref()
                    .is_some_and(|detail| detail.filter_open),
                Route::Search => self.search.editing,
                Route::Live => self
                    .live
                    .as_ref()
                    .is_some_and(|live| live.layer != screens::live::Layer::None),
                Route::Home => self.lab_open(),
                _ => false,
            } || (self.on_search_box() && self.account_focus > 0)
            {
                pointer::Layer::Choice
            } else {
                pointer::Layer::Screen
            },
            film,
            handed_over: self.handed_over,
        }
    }

    /// Quiet OS's Motion Lab is over the home screen.
    fn lab_open(&self) -> bool {
        self.layout == layout::Layout::Quiet && self.window.upgrade().is_some_and(|window| self.lab.is_open(&window))
    }

    fn pointer_policy(&self) -> pointer::Policy {
        pointer::policy(self.pointer_context())
    }

    /// Called with every paint: where what is on the panel changed -- a
    /// screen, a sheet, a list over it, a film -- what the pointer was over
    /// and pressing is forgotten, and where the pointer is now disabled the
    /// arrow goes.
    fn pointer_sync(&mut self) {
        let context = self.pointer_context();
        let before = self.pointer_context.replace(context);
        // Another screen draws other surfaces: what the last one's showed
        // is nothing to load artwork for. A list over the same screen leaves
        // the screen where it was, and its artwork with it.
        if before.map(|b| (b.route, b.film, b.handed_over))
            != Some((context.route, context.film, context.handed_over))
        {
            self.views.clear();
        }
        let change = pointer::transition(before, context);
        if change != pointer::Transition::Keep {
            self.scroller.reset();
            self.pointer_drop_drag();
            self.pointer_end_gesture();
            self.pointer_unlight();
            self.pointer_area = None;
            self.pointer_over = None;
            // A list over the screen drawn as a window of rows is another
            // list once the screen, or the list, is another.
            self.windows.clear();
        }
        match change {
            pointer::Transition::Keep => {}
            pointer::Transition::Forget => {
                platform::to_slint(slint::platform::WindowEvent::PointerExited)
            }
            pointer::Transition::Hide => self.hide_pointer(),
        }
    }

    /// The panel's size in the window's logical pixels.
    fn logical_size(&self) -> Option<slint::LogicalSize> {
        let window = self.window.upgrade()?;
        Some(
            window
                .window()
                .size()
                .to_logical(window.window().scale_factor()),
        )
    }

    /// A pointer moved, by everything it said since the loop last asked: the
    /// platform hands over one motion per pass, however fast it reports, and
    /// a move under a whole pixel sets nothing and draws nothing. Where the
    /// pointer is disabled it means nothing.
    pub fn pointer_motion(&mut self, motion: pointer::Motion) {
        self.pointer_sync();
        if !self.pointer_policy().enabled() {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let Some(size) = self.logical_size() else {
            return;
        };
        let changed = self.pointer.apply(motion, size.width, size.height);
        // The gesture follows the hand to the fraction, drawn or not.
        if let Some(at) = self.pointer.exact() {
            let step = self.gesture.motion(at, Instant::now());
            self.pointer_step(step);
        }
        if !changed {
            return;
        }
        let Some((x, y)) = self.pointer.at() else {
            return;
        };
        window.set_pointer_x(x);
        window.set_pointer_y(y);
        window.set_pointer_shown(true);
        window.global::<PointerHub>().set_shown(true);
        window.global::<PointerPan>().set_pinned(true);
        // A film shows nothing until somebody reaches for it: a pointer
        // that moves over it brings its controls up, as any key does.
        // Already up, they are only kept up: nothing new to draw.
        if self.pointer_context().film && self.now.menu == screens::now_playing::Menu::None {
            if self.controls_open() {
                if let Some(playing) = self.here.as_mut() {
                    playing.controls_until = Some(std::time::Instant::now() + CONTROLS_LINGER);
                }
            } else {
                self.open_controls();
            }
        }
        platform::to_slint(slint::platform::WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(x, y),
        });
    }

    /// A wheel is a pointer in use, as a motion is: the arrow comes back
    /// where it was, if it was put away and the pointer is allowed here.
    /// What is under it is Slint's to say, once the motion it queued is
    /// delivered (`platform::hand_scroll`).
    pub fn pointer_wake(&mut self) {
        self.pointer_sync();
        if self.pointer_policy().enabled() && !self.pointer.shown() {
            self.pointer_motion(pointer::Motion::Relative(0.0, 0.0));
        }
    }

    /// The pointer's main button. Down starts a gesture where the arrow is
    /// and hands the press to Slint's hit testing, which says what it went
    /// down on (`pointer_press`, `pointer_press_area`, `pointer_scrub`); up
    /// ends a drag -- coasting if the hand was still moving -- and hands the
    /// release over, which is a click only on the target it went down on.
    /// Where the pointer is disabled, or its arrow is not up, the button
    /// does nothing -- it is never turned into Ok.
    pub fn pointer_button(&mut self, pressed: bool) {
        self.pointer_sync();
        if !self.pointer_policy().enabled() {
            return;
        }
        let Some((x, y)) = self.pointer.at() else {
            return;
        };
        let button = slint::platform::PointerEventButton::Left;
        let position = slint::LogicalPosition::new(x, y);
        if pressed {
            let at = self.pointer.exact().unwrap_or((x, y));
            let height = self.logical_size().map_or(720.0, |size| size.height);
            self.coast_timer.stop();
            self.gesture.press(at, self.pointer_context(), height);
            platform::to_slint(slint::platform::WindowEvent::PointerPressed { position, button });
        } else {
            self.gesture.release(Instant::now());
            if self.gesture.coasting() {
                self.pointer_coast_start();
            }
            platform::to_slint(slint::platform::WindowEvent::PointerReleased { position, button });
        }
    }

    /// A wheel's turn or a touchpad's fingers: the surface under the arrow
    /// scrolls, and the remote's focus stays where it is. Where nothing
    /// scrolls under the arrow, a wheel is the arrows, as it always was --
    /// along the one row of a screen that is one row -- through the
    /// dispatcher, so a fast wheel steps at the remote's own rate. Over a
    /// modal only the modal moves: nothing under it is under the arrow.
    pub fn pointer_scroll(&mut self, scroll: pointer::Scroll) {
        self.pointer_sync();
        if !self.pointer_policy().enabled() {
            return;
        }
        // The platform has already put the arrow back and let Slint say what
        // is under it (`platform::hand_scroll`); this is only for a scroll
        // that came another way, which then reaches what was last said.
        self.pointer_wake();
        let height = self.logical_size().map_or(720.0, |size| size.height);
        let scrolled = self.scroller.add(scroll, pointer::detent(height));
        // The end of a finger or continuous scroll moves nothing itself:
        // fingers lifted while moving leave the surface coasting, as a drag
        // let go while moving does; anything else stops where it is.
        if let pointer::Scroll::Ended { fingers, stopped } = scroll {
            if self.gesture.lift(stopped, fingers, height, Instant::now()) {
                self.coast_timer.stop();
                self.pointer_coast_start();
            }
            return;
        }
        let lanes = self
            .pointer_lit
            .map(|(zone, index)| zone.lanes(index))
            .or(self.pointer_area)
            .unwrap_or_default();
        let elsewhere = pointer::wheel_elsewhere(self.route());
        let context = self.pointer_context();
        let mut fallback = (0, 0);
        for (axis, pixels, steps) in [
            (pointer::Axis::Vertical, scrolled.pixels.1, scrolled.steps.1),
            (
                pointer::Axis::Horizontal,
                scrolled.pixels.0,
                scrolled.steps.0,
            ),
        ] {
            if pixels == 0.0 && steps == 0 {
                continue;
            }
            // Quiet OS's settings family: a detent walks the list's focus,
            // a row each; part of one waits for the rest.
            if axis == pointer::Axis::Vertical
                && scrolled.eased
                && let Some(list) = self.wheel_list(lanes)
            {
                self.wheel_walk(list, steps);
                continue;
            }
            // Up and down on what scrolls up and down; on a single row that
            // only scrolls along, along it.
            let lane = lanes
                .on(axis)
                .or(if lanes.vertical.is_none() {
                    lanes.horizontal
                } else {
                    None
                })
                .or(match elsewhere {
                    // Off every surface, a catalogue's wheel scrolls its
                    // page, up and down, where the page is on top.
                    pointer::WheelElsewhere::Page(page) if lanes.is_empty() => page
                        .filter(|page| page.axis == axis)
                        .filter(|page| pointer::accepts(context, page.zone)),
                    _ => None,
                });
            match lane {
                // A window of rows Rust keeps moves a row a detent; fingers
                // are counted in rows by the list itself (`PanState`).
                Some(lane) if lane.stepped() && scrolled.eased => {
                    if steps != 0 {
                        self.pointer_shift(lane, steps);
                    }
                }
                Some(lane) => {
                    if let Some(window) = self.window.upgrade() {
                        window.global::<PointerPan>().set_eased(scrolled.eased);
                    }
                    let step = self.gesture.wheel(lane, pixels, Instant::now());
                    self.coast_timer.stop();
                    self.pointer_step(step);
                }
                // A catalogue's wheel moves nothing else, and never the
                // focus.
                None if elsewhere != pointer::WheelElsewhere::Arrows => {}
                None => match axis {
                    pointer::Axis::Vertical => fallback.1 = steps,
                    pointer::Axis::Horizontal => fallback.0 = steps,
                },
            }
        }
        let (mut dx, mut dy) = fallback;
        if (dx, dy) == (0, 0) {
            return;
        }
        // The lab's rows are a column, whatever the launcher under it is.
        if pointer::wheel_is_along(self.route()) && !self.lab_open() {
            (dx, dy) = (dx + dy, 0);
        }
        let steps = [
            (dx, InputAction::Right, InputAction::Left),
            (dy, InputAction::Down, InputAction::Up),
        ];
        for (count, forward, back) in steps {
            let action = if count > 0 { forward } else { back };
            for _ in 0..count.unsigned_abs() {
                if let Some(action) = self.dispatcher.accept(action, input::Origin::Keyboard) {
                    self.act(action);
                }
            }
        }
    }

    /// What a step of the gesture asks for: a surface moved, or a click.
    fn pointer_step(&mut self, step: pointer::Step) {
        match step {
            pointer::Step::Nothing => {}
            pointer::Step::Pan {
                lane,
                gesture,
                total,
            } => {
                let Some(window) = self.window.upgrade() else {
                    return;
                };
                // A hand on a surface lights nothing.
                self.pointer_unlight();
                let pan = window.global::<PointerPan>();
                if !matches!(self.gesture.phase(), pointer::Phase::Wheeling { .. }) {
                    pan.set_eased(false);
                }
                pan.set_surface(pointer::zone_name(lane.zone).into());
                pan.set_lane(lane.lane);
                let (dx, dy) = match lane.axis {
                    pointer::Axis::Vertical => (0.0, total),
                    pointer::Axis::Horizontal => (total, 0.0),
                };
                pan.set_dx(dx);
                pan.set_dy(dy);
                pan.set_gesture(gesture);
            }
            pointer::Step::Click(zone, index) => self.pointer_click(zone, index),
        }
    }

    /// A coast's frames, at the panel's pace, while it lasts.
    fn pointer_coast_start(&mut self) {
        let mut last = Instant::now();
        self.coast_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(16),
            move || {
                let now = Instant::now();
                let dt = now.duration_since(last).as_secs_f32();
                last = now;
                with_app(|app| app.pointer_coast(dt));
            },
        );
    }

    fn pointer_coast(&mut self, dt: f32) {
        let step = self.gesture.coast(dt);
        self.pointer_step(step);
        if !self.gesture.coasting() {
            self.coast_timer.stop();
        }
    }

    /// A surface ran into its end: a coast moving it stops there.
    pub fn pointer_edge(&mut self, surface: &str, lane: i32) {
        let Some(zone) = pointer::Zone::parse(surface) else {
            return;
        };
        if let pointer::Phase::Coasting { lane: moving, .. } = self.gesture.phase()
            && moving.zone == zone
            && moving.lane == lane
        {
            self.gesture.edge(moving);
            self.coast_timer.stop();
        }
    }

    /// A surface a pointer moved shows `first` onwards (-1: it is the
    /// focus's again). Artwork is wanted around it, and a catalogue grid
    /// moved near its end asks for its next page, as the remote's focus
    /// arriving there does.
    pub fn pointer_view(&mut self, surface: &str, lane: i32, first: i32) {
        let Some(zone) = pointer::Zone::parse(surface) else {
            return;
        };
        if !self.views.set(zone, lane, first) {
            return;
        }
        match (self.route(), zone) {
            (Route::Media, pointer::Zone::Shelves) => {
                self.media.sync_artwork(&mut self.images, &self.views);
            }
            (Route::Search, pointer::Zone::Shelves) => self.sync_search_artwork(),
            (Route::Discover, pointer::Zone::Grid) => {
                if let Ok(row) = usize::try_from(first)
                    && let Some(page) = self.discover.more_near(row * self.discover.columns, 4)
                {
                    spawn_discover_page(page);
                }
                self.paint();
            }
            (Route::Library | Route::Detail, _) => self.paint(),
            _ => {}
        }
    }

    fn sync_search_artwork(&mut self) {
        search_artwork(&mut self.search, &mut self.images, &self.views);
    }

    /// The focus a grid's artwork is wanted around: the remote's, or the
    /// row after the first a pointer left shown (three rows fit).
    fn grid_anchor(&self, focus: usize, columns: usize) -> usize {
        self.views
            .first(pointer::Zone::Grid, -1)
            .map_or(focus, |row| (row + 1) * columns)
    }

    /// A list drawn as a window of rows moved by whole rows, by the hand or
    /// the wheel -- the window only, never the remote's focus.
    pub fn pointer_rows(&mut self, surface: &str, lane: i32, rows: i32) {
        let Some(zone) = self.pointer_zone(surface) else {
            return;
        };
        let lanes = zone.lanes(0);
        if let Some(found) = lanes.vertical.filter(|found| found.lane == lane) {
            self.pointer_shift(found, rows);
        }
    }

    /// The vertical list of Quiet OS's settings family that the remote's Up
    /// and Down walk now, by its targets' zone. None on the classic face, on
    /// any other screen, under the box's sheet, and where they walk no list:
    /// a network's page, the password, a number pad, a question.
    fn focus_list(&self) -> Option<pointer::Zone> {
        if self.layout != layout::Layout::Quiet || self.sheet.is_some() || self.here.is_some() {
            return None;
        }
        match self.route() {
            Route::Settings => self.settings.list(),
            Route::Wifi => self.wifi.walks().then_some(pointer::Zone::WifiRows),
            Route::Bluetooth => Some(pointer::Zone::BtRows),
            _ => None,
        }
    }

    /// The list a wheel walks: the one under the arrow, where it is the one
    /// with the focus. A list with no surface of its own (an editor's cards)
    /// is known by its target.
    fn wheel_list(&self, lanes: pointer::Lanes) -> Option<pointer::Zone> {
        let under = lanes
            .vertical
            .map(|lane| lane.zone)
            .or(self.pointer_over.map(|(zone, index)| {
                let lanes = zone.lanes(index);
                lanes.vertical.map_or(zone, |lane| lane.zone)
            }))?;
        (self.focus_list() == Some(under) && pointer::accepts(self.pointer_context(), under))
            .then_some(under)
    }

    /// The one rule of those lists: what a hand left running stops, the list
    /// is the focus's again, and each detent is the remote's Up or Down on
    /// the list's own focus -- so the focused row is always in view. A hand
    /// keeps the list while the button is down, as `Gesture::wheel` has it.
    fn wheel_walk(&mut self, list: pointer::Zone, steps: i32) {
        if steps == 0 || !self.gesture.idle() {
            return;
        }
        self.pointer_end_gesture();
        self.pointer_release_named(pointer::zone_name(list), -1);
        match list {
            // From the column the first step goes into the rows.
            pointer::Zone::SettingsRows => {
                if self.settings.wheel_rows(steps) {
                    self.paint();
                }
            }
            // Not through the dispatcher, whose pace is for a held key: a
            // report's detents are each a row.
            _ => {
                let key = if steps > 0 { InputAction::Down } else { InputAction::Up };
                for _ in 0..steps.unsigned_abs() {
                    self.act(key);
                }
            }
        }
    }

    fn pointer_shift(&mut self, lane: pointer::Lane, rows: i32) {
        if rows == 0 || !pointer::accepts(self.pointer_context(), lane.zone) {
            return;
        }
        match lane.zone {
            pointer::Zone::LiveGuide | pointer::Zone::LivePanel => {
                let (at, now) = (Instant::now(), screens::live::utc_now());
                if self
                    .live
                    .as_mut()
                    .is_some_and(|live| live.scroll_view(rows, at, now))
                {
                    self.paint();
                }
            }
            zone => {
                self.windows.step(zone, rows);
                self.paint();
            }
        }
    }

    /// Whatever the button and the hand were doing is let go of: nothing
    /// clicks, nothing coasts, and a move a surface has not been told of yet
    /// is none: `PanState` would hear of it and of a release together, in no
    /// order. A surface stays where the hand left it.
    fn pointer_end_gesture(&mut self) {
        self.gesture.cancel();
        self.coast_timer.stop();
        if let Some(window) = self.window.upgrade() {
            window.global::<PointerPan>().set_gesture(-1);
        }
    }

    /// The remote is picked up again, or the pointer is gone: every surface
    /// a pointer moved goes back to where the remote's focus keeps it, so
    /// the focus is in view again.
    fn pointer_release_views(&mut self) {
        self.pointer_end_gesture();
        self.windows.clear();
        self.views.clear();
        if let Some(live) = self.live.as_mut() {
            live.reveal_focus();
        }
        if let Some(window) = self.window.upgrade() {
            window.global::<PointerPan>().set_pinned(false);
        }
    }

    /// One surface given back to the remote's focus: a poster's menu is
    /// placed by the focus, so its shelf goes back under it.
    fn pointer_release_lane(&mut self, lane: pointer::Lane) {
        self.pointer_release_named(pointer::zone_name(lane.zone), lane.lane);
    }

    /// Every surface given back to the remote's focus, the pointer still in
    /// use: a pointer's Back is the remote's Back, and the page scrolls to
    /// where it puts the focus, as it does for a key. The next drag or
    /// wheel moves them again.
    fn pointer_return_to_focus(&mut self) {
        self.windows.clear();
        self.views.clear();
        if let Some(live) = self.live.as_mut() {
            live.reveal_focus();
        }
        self.pointer_release_named("*", -1);
    }

    fn pointer_release_named(&mut self, surface: &str, lane: i32) {
        if let Some(window) = self.window.upgrade() {
            let pan = window.global::<PointerPan>();
            pan.set_release_surface(surface.into());
            pan.set_release_lane(lane);
            pan.set_release(pan.get_release().wrapping_add(1));
        }
    }

    /// Nothing lit any more.
    fn pointer_unlight(&mut self) {
        if self.pointer_lit.take().is_some()
            && let Some(window) = self.window.upgrade()
        {
            let hub = window.global::<PointerHub>();
            hub.set_lit_zone("".into());
            hub.set_lit_index(-1);
        }
    }

    /// The remote's focus onto a target, through the screen's own focus
    /// model: what a click does before its Select.
    fn pointer_point(&mut self, zone: pointer::Zone, index: usize) -> pointer::Aim {
        use pointer::Zone;
        use screens::settings::EditorTarget;
        let (row, col) = pointer::cell_in(zone, index);
        match zone {
            Zone::HomeApps | Zone::QuietHome => self.home.point_at(index),
            // Quiet OS keeps the categories on screen under a page; a click
            // on one leaves the page the way Back does (each editor's own
            // Back first: an open cell, a trial), and only once the page is
            // gone does the category take the focus. The classic face draws
            // no categories under a page.
            Zone::SettingsSections => {
                // From a radio, a page of "Bağlantılar": its own Back first
                // (a network's page, the password), then out to the
                // settings, where the category takes the focus.
                for _ in 0..4 {
                    match self.route() {
                        Route::Wifi => self.act_on_wifi(Intent::Dismiss),
                        Route::Bluetooth => self.act_on_bluetooth(Intent::Dismiss),
                        _ => break,
                    }
                }
                if self.route() != Route::Settings {
                    return pointer::Aim::Refused;
                }
                if self.layout == layout::Layout::Quiet
                    && self.settings.page().is_some()
                    && !self.settings.modal()
                {
                    self.act_on_settings(Intent::Dismiss);
                    if self.settings.page().is_some() {
                        return pointer::Aim::Refused;
                    }
                }
                self.settings.point_section(index)
            }
            // A way back is no focus: a click on it is Back (or, out of a
            // film, Stop).
            Zone::Back | Zone::GoHome | Zone::PlayerExit => pointer::Aim::Here,
            Zone::SettingsRows => self.settings.point_row(index),
            Zone::SettingsChoice => self.settings.point_choice(index),
            Zone::EditorCards => self.settings.point_editor(EditorTarget::Card(index)),
            Zone::EditorActions => self.settings.point_editor(EditorTarget::Action(index)),
            Zone::OutputResolutions => self.settings.point_editor(EditorTarget::Resolution(index)),
            Zone::OutputRates => self.settings.point_editor(EditorTarget::Rate(index)),
            Zone::OutputColours => self.settings.point_editor(EditorTarget::Colour(index)),
            Zone::CoolingChips => self.settings.point_editor(EditorTarget::Chip(index)),
            Zone::CoolingCells => self.settings.point_editor(EditorTarget::Cell(row, col)),
            Zone::EditorPicker => self.settings.point_editor(EditorTarget::Picker(index)),
            Zone::EditorPad => self.settings.point_editor(EditorTarget::Pad(row, col)),
            Zone::EditorConfirm => self.settings.point_editor(EditorTarget::Confirm(index)),
            Zone::DiagnosticsGroups => self.diagnostics.point(index),
            Zone::FramePlaces => self.catalog_point(screens::CatalogTarget::Place(index)),
            Zone::FrameSearch => self.catalog_point(screens::CatalogTarget::SearchBox),
            Zone::Shelves => self.catalog_point(screens::CatalogTarget::Shelf(row, col)),
            Zone::Grid => self.catalog_point(screens::CatalogTarget::Item(index)),
            Zone::SearchKeys => {
                self.search
                    .point(screens::CatalogTarget::SearchBox, Some((row, col)), None)
            }
            Zone::SearchList => {
                self.search
                    .point(screens::CatalogTarget::SearchBox, None, Some(index))
            }
            // The stop's row comes forward; the click takes the stop.
            Zone::MsStops => {
                use screens::media_settings::MsTarget;
                let category = self.media_settings.current();
                let rows = self
                    .with_media_context(|context| screens::media_settings::rows(category, context));
                self.media_settings.point(MsTarget::Control(index / 10), &rows)
            }
            // The picker's targets are where the remote goes; the click is
            // its Ok.
            Zone::SpotPicker => {
                use screens::spot_picker::Target;
                let (entries, picks, _) = self.spot_entries();
                let Some(picker) = self.spot_picker.as_mut() else {
                    return pointer::Aim::Refused;
                };
                let wanted = match index {
                    0 => Target::Reset,
                    1 => Target::Close,
                    2 => Target::Search,
                    100..=999 => Target::Remove(index - 100),
                    _ => Target::Card(index.saturating_sub(1000)),
                };
                let rows = picker.rows(&entries, picks.len());
                let Some((row, column)) = rows.iter().enumerate().find_map(|(r, line)| {
                    line.iter().position(|t| *t == wanted).map(|c| (r, c))
                }) else {
                    return pointer::Aim::Refused;
                };
                if picker.editing && wanted != Target::Search {
                    picker.editing = false;
                }
                if (picker.row, picker.column) == (row, column) {
                    pointer::Aim::Here
                } else {
                    picker.row = row;
                    picker.column = column;
                    pointer::Aim::Moved
                }
            }
            Zone::MsCategories | Zone::MsControls | Zone::MsOptions => {
                use screens::media_settings::MsTarget;
                let category = self.media_settings.current();
                let rows = self
                    .with_media_context(|context| screens::media_settings::rows(category, context));
                let target = match zone {
                    Zone::MsCategories => MsTarget::Category(index),
                    Zone::MsControls => MsTarget::Control(index),
                    // The list draws a window of its options; the target is
                    // its place in that window.
                    _ => MsTarget::Option(self.ms_picker_window + index),
                };
                self.media_settings.point(target, &rows)
            }
            Zone::DetailActions
            | Zone::DetailSources
            | Zone::DetailEpisodes
            | Zone::DetailFilter
            | Zone::DetailProviders
            | Zone::DetailSeasons
            | Zone::DetailMarks => {
                let target = match zone {
                    Zone::DetailActions => detail::DetailTarget::Action(index),
                    Zone::DetailSources => detail::DetailTarget::Source(index),
                    Zone::DetailEpisodes => detail::DetailTarget::Episode(index),
                    Zone::DetailFilter => detail::DetailTarget::Filter,
                    Zone::DetailProviders => detail::DetailTarget::Provider(index),
                    Zone::DetailSeasons => detail::DetailTarget::Season(index),
                    _ => detail::DetailTarget::Mark(index),
                };
                self.detail
                    .as_mut()
                    .map_or(pointer::Aim::Refused, |detail| detail.point(target))
            }
            // The modal's ground takes no focus; its click is Back.
            Zone::Shield => pointer::Aim::Here,
            Zone::MediaMenu => self.media.point_menu(index),
            Zone::MsContent => self.content_point(index),
            Zone::SpotButtons => {
                use screens::media::SpotButton;
                let button = match index {
                    0 => SpotButton::Title,
                    1 => SpotButton::Watch,
                    2 => SpotButton::Library,
                    3 => SpotButton::Trailer,
                    4 => SpotButton::Previous,
                    5 => SpotButton::Next,
                    6 => SpotButton::Pause,
                    slide => SpotButton::Segment(slide.saturating_sub(100)),
                };
                self.media.point_spot(button)
            }
            Zone::PosterDismiss | Zone::PosterMenu => {
                self.catalog_point(screens::CatalogTarget::Shelf(row, col))
            }
            Zone::DiscoverFilters => self.discover.point_filter(index),
            Zone::DiscoverOptions => self.discover.point_option(index),
            // As the buttons are drawn: the trailer only with one, the
            // library and watched marks only once the account knows the title.
            Zone::DiscoverPanel => {
                if self.pointer_enabled(zone, index) {
                    self.discover.point_button(index)
                } else {
                    pointer::Aim::Refused
                }
            }
            Zone::LibraryFilters => self.library.point_filter(index),
            Zone::LibraryOptions => self.library.point_option(index),
            Zone::LibraryMenu => self.library.point_menu(index),
            Zone::LibraryMark => self.catalog_point(screens::CatalogTarget::Item(index)),
            // The mark is reached from the search box, as the remote reaches
            // it with Right; a click on it is the remote's Ok there, which
            // drops the menu onto its button.
            Zone::FrameAccount => {
                if !self
                    .catalog_point(screens::CatalogTarget::SearchBox)
                    .taken()
                {
                    return pointer::Aim::Refused;
                }
                let mut focus = self.account_focus;
                let aim = pointer::Aim::set(&mut focus, 1, true);
                self.account_focus = focus;
                aim
            }
            Zone::FrameAccountMenu => {
                let mut focus = self.account_focus;
                let aim = pointer::Aim::set(&mut focus, 2, self.account_focus > 0);
                self.account_focus = focus;
                aim
            }
            Zone::EditorVolume => self.settings.point_editor(EditorTarget::Volume),
            Zone::Sheet => self
                .sheet
                .as_mut()
                .map_or(pointer::Aim::Refused, |sheet| sheet.point(index)),
            Zone::AccountForm | Zone::AccountKeys => {
                use screens::account::{AccountTarget, Field};
                let target = match (zone, index) {
                    (Zone::AccountKeys, _) => AccountTarget::Key(row, col),
                    (_, 0) => AccountTarget::Field(Field::Email),
                    (_, 1) => AccountTarget::Field(Field::Password),
                    (_, 2) => AccountTarget::Show,
                    (_, 3) => AccountTarget::Submit,
                    (_, 4) => AccountTarget::Field(Field::Key),
                    _ => return pointer::Aim::Refused,
                };
                self.account.point(target)
            }
            Zone::WifiRows
            | Zone::WifiInfo
            | Zone::WifiButtons
            | Zone::WifiForm
            | Zone::WifiKeys => {
                use screens::wireless::{PasswordFocus, WifiTarget};
                let target = match zone {
                    Zone::WifiRows => WifiTarget::Row(index),
                    Zone::WifiInfo => WifiTarget::Info(index),
                    Zone::WifiButtons => WifiTarget::Button(index),
                    Zone::WifiKeys => WifiTarget::Key(row, col),
                    _ => WifiTarget::Form(match index {
                        0 => PasswordFocus::Ssid,
                        1 => PasswordFocus::Security,
                        2 => PasswordFocus::Field,
                        3 => PasswordFocus::Show,
                        4 => PasswordFocus::Join,
                        _ => return pointer::Aim::Refused,
                    }),
                };
                self.wifi.point(target)
            }
            Zone::BtRows => self.bt.point(index),
            Zone::NpControls | Zone::PlayerButtons => self.now.point_control(index),
            Zone::PlayerBar => self.now.point_bar(),
            Zone::PlayerMenu | Zone::PlayerTracks | Zone::PlayerSide => {
                use screens::now_playing::MenuTarget;
                // A panel's columns draw a window of their rows; the target
                // is its place in that window.
                let (first, track_first) = self.np_menu_window;
                self.now.point_menu(match zone {
                    Zone::PlayerMenu => MenuTarget::Row(first + index),
                    // A heading is no row to take.
                    Zone::PlayerTracks if !self.np_track_rows.is_empty() => {
                        match self.np_track_rows.get(track_first + index).copied().flatten() {
                            Some(at) => MenuTarget::Track(at),
                            None => return pointer::Aim::Refused,
                        }
                    }
                    Zone::PlayerTracks => MenuTarget::Track(track_first + index),
                    _ => MenuTarget::Delay,
                })
            }
            Zone::LiveSurface
            | Zone::LiveMenu
            | Zone::LiveGuide
            | Zone::LivePanel
            | Zone::LiveKeypad
            | Zone::LiveSetup
            | Zone::LiveEntry
            | Zone::LiveActions => {
                use screens::live::LiveTarget;
                let target = match zone {
                    Zone::LiveSurface => LiveTarget::Surface,
                    Zone::LiveMenu => LiveTarget::Menu(row, col),
                    Zone::LiveGuide => LiveTarget::Guide(row, col),
                    Zone::LivePanel => LiveTarget::Panel(index),
                    Zone::LiveKeypad => LiveTarget::Keypad(index),
                    Zone::LiveSetup => LiveTarget::Setup(index),
                    Zone::LiveEntry => LiveTarget::Entry(row, col),
                    _ => LiveTarget::Action(index),
                };
                let (at, now) = (Instant::now(), screens::live::utc_now());
                self.live
                    .as_mut()
                    .map_or(pointer::Aim::Refused, |live| live.point(target, at, now))
            }
        }
    }

    /// A drag along the film's bar (`PointerScrub`): down picks the place
    /// under the arrow, a move follows it, up goes there through the
    /// remote's own road (`Transport::SeekTo`), and a press taken away goes
    /// nowhere. The controls stay up while it lasts. Only where the policy
    /// is `Full` -- the player -- and the bar is on top. The bar has the
    /// gesture: nothing else is dragged or clicked meanwhile.
    pub fn pointer_scrub(&mut self, zone: &str, phase: i32, at: f32) {
        let Some(zone) = self.pointer_zone(zone) else {
            // Taken away, or never this bar's: nothing is left held.
            self.pointer_drop_drag();
            return;
        };
        if zone != pointer::Zone::PlayerBar || self.pointer_policy() != pointer::Policy::Full {
            return;
        }
        match phase {
            0 | 1 => {
                if phase == 0 {
                    // Only the press the platform said went down.
                    if !matches!(
                        self.gesture.phase(),
                        pointer::Phase::Pressed { hit: None, .. }
                    ) {
                        return;
                    }
                    self.gesture.scrub();
                } else if !self.now.dragging || self.gesture.phase() != pointer::Phase::Scrub {
                    return;
                }
                self.now.drag_to(at);
                self.open_controls();
            }
            2 => {
                if self.gesture.phase() != pointer::Phase::Scrub {
                    self.pointer_drop_drag();
                    return;
                }
                self.gesture.cancel();
                if let Some(seconds) = self.now.drag_end() {
                    self.transport(Transport::SeekTo(seconds));
                }
                self.open_controls();
            }
            _ => {
                if self.gesture.phase() == pointer::Phase::Scrub {
                    self.gesture.cancel();
                }
                self.pointer_drop_drag();
            }
        }
    }

    /// A drag along the film's bar that will not end in a release: the bar
    /// is the film's again and nothing is gone to.
    fn pointer_drop_drag(&mut self) {
        if self.gesture.phase() == pointer::Phase::Scrub {
            self.gesture.cancel();
        }
        if self.now.drag_cancel() {
            self.paint();
        }
    }

    /// The catalogue's shared parts -- its frame, its shelves, its grids --
    /// on whichever of its screens is up.
    fn catalog_point(&mut self, target: screens::CatalogTarget) -> pointer::Aim {
        match self.route() {
            Route::Media => self.media.point(target),
            Route::Discover => self.discover.point(target),
            Route::Library => self.library.point(target),
            Route::Search => self.search.point(target, None, None),
            Route::MediaSettings => match target {
                screens::CatalogTarget::Place(at) => {
                    let category = self.media_settings.current();
                    let rows = self.with_media_context(|context| {
                        screens::media_settings::rows(category, context)
                    });
                    self.media_settings
                        .point(screens::media_settings::MsTarget::Place(at), &rows)
                }
                _ => pointer::Aim::Refused,
            },
            _ => pointer::Aim::Refused,
        }
    }

    /// Which zone a target names, if it is one the pointer may reach now.
    fn pointer_zone(&self, zone: &str) -> Option<pointer::Zone> {
        let zone = pointer::Zone::parse(zone)?;
        (self.pointer.shown() && pointer::accepts(self.pointer_context(), zone)).then_some(zone)
    }

    /// Whether a target the interface draws may be taken, where only Rust
    /// knows: the record's buttons that are drawn but take nothing.
    fn pointer_enabled(&self, zone: pointer::Zone, index: usize) -> bool {
        match zone {
            pointer::Zone::DiscoverPanel => {
                let item = self.discover.items.get(self.discover.index);
                match index {
                    0 => item.is_some_and(|item| item.trailer.is_some()),
                    1 | 2 => item.is_some_and(|item| self.hero_state.contains_key(&item.id)),
                    _ => true,
                }
            }
            _ => true,
        }
    }

    /// The arrow came over a target (`over`) or left it. Over one the
    /// pointer may reach, it is lit -- a look, never the remote's focus,
    /// which only a click moves -- and is what a wheel scrolls. Nothing is
    /// lit while the button is down or a hand moves a surface.
    pub fn pointer_hover(&mut self, zone: &str, index: i32, over: bool) {
        let (Some(zone), Ok(index)) = (pointer::Zone::parse(zone), usize::try_from(index)) else {
            return;
        };
        if !over {
            if self.pointer_lit == Some((zone, index)) {
                self.pointer_unlight();
            }
            if self.pointer_over == Some((zone, index)) {
                self.pointer_over = None;
            }
            return;
        }
        self.pointer_over = Some((zone, index));
        if self.pointer_zone(pointer::zone_name(zone)).is_none()
            || !zone.lights()
            || !self.pointer_enabled(zone, index)
            || !self.gesture.idle()
        {
            self.pointer_unlight();
            return;
        }
        self.pointer_area = None;
        if self.pointer_lit == Some((zone, index)) {
            return;
        }
        self.pointer_lit = Some((zone, index));
        if let Some(window) = self.window.upgrade() {
            let hub = window.global::<PointerHub>();
            hub.set_lit_zone(pointer::zone_name(zone).into());
            hub.set_lit_index(index as i32);
        }
    }

    /// The arrow over a surface's ground, or off it: what a wheel scrolls
    /// where no target is under the arrow.
    pub fn pointer_over_area(&mut self, surface: &str, lane: i32, over: bool) {
        let lanes = pointer::Lanes::of_area(surface, lane);
        if !over {
            if self.pointer_area == Some(lanes) {
                self.pointer_area = None;
            }
            return;
        }
        self.pointer_area = lanes.taken(self.pointer_context()).then_some(lanes);
    }

    /// The main button on a target (`down`) or its release there. Down only
    /// says what the gesture went down on; up is a click when the hand has
    /// stayed where it went down -- the target's focus, then its Select,
    /// once (`pointer_click`). A drag, a cancel or a release elsewhere is
    /// no click. A press held still on what a long Ok means something for
    /// is that long Ok.
    pub fn pointer_press(&mut self, zone: &str, index: i32, down: bool) {
        let context = self.pointer_context();
        let (Some(zone), Ok(index)) = (self.pointer_zone(zone), usize::try_from(index)) else {
            // A target the pointer may not reach is no click, nor a drag of
            // what is under it.
            if down {
                self.gesture.cancel();
            }
            return;
        };
        if !down {
            let mut step = self.gesture.target_up(zone, index, context);
            let pressed_on = self.pointer_pressed_on.take();
            if matches!(step, pointer::Step::Click(..)) && self.pointer_identity(zone, index) != pressed_on {
                step = pointer::Step::Nothing;
            }
            self.pointer_step(step);
            return;
        }
        self.pointer_pressed_on = self.pointer_identity(zone, index);
        let step = self.gesture.hit(pointer::Hit::Target(zone, index), context);
        self.pointer_step(step);
        if zone.holds() {
            let id = self.gesture.id();
            slint::Timer::single_shot(OK_HOLD, move || with_app(|app| app.pointer_held(id)));
        }
    }

    /// The button went down on a surface's ground: a drag of the surface
    /// if the hand moves, nothing if it does not.
    pub fn pointer_press_area(&mut self, surface: &str, lane: i32) {
        let lanes = pointer::Lanes::of_area(surface, lane);
        let context = self.pointer_context();
        let hit = pointer::Hit::Area(if lanes.taken(context) {
            lanes
        } else {
            pointer::Lanes::default()
        });
        let step = self.gesture.hit(hit, context);
        self.pointer_step(step);
    }

    /// A press still held, unmoved, on a target where a long Ok means
    /// something: the remote's focus goes onto it, and its menu opens as a
    /// held Ok opens it. Where a hold means nothing there, the release is
    /// the click it always was.
    fn pointer_held(&mut self, id: i32) {
        let Some((zone, index)) = self.gesture.holding(id) else {
            return;
        };
        // The place went to another title while it was held: no hold, and
        // its release is no click.
        if self.pointer_identity(zone, index) != self.pointer_pressed_on {
            self.gesture.cancel();
            return;
        }
        // Where it can be told from the target alone, a hold that would mean
        // nothing moves no focus either: the press stays a candidate for a
        // click or a drag, which must leave the focus where it is.
        let (row, col) = pointer::cell_in(zone, index);
        let means = match (self.route(), zone) {
            _ if self.here.is_some() => false,
            (Route::Media, pointer::Zone::Shelves) => {
                self.media.menu.is_none()
                    && self
                        .media
                        .item_at(row, col)
                        .is_some_and(|item| item.continuing)
            }
            (Route::Library, pointer::Zone::Grid) => self.library.item_at(index).is_some(),
            // A radio's row: whether it has a menu is the row's own once the
            // focus is on it (`wants_ok_hold`).
            (Route::Wifi, pointer::Zone::WifiRows) => !self.wifi.busy,
            (Route::Bluetooth, pointer::Zone::BtRows) => !self.bt.busy,
            _ => false,
        };
        if !means {
            return;
        }
        match self.pointer_point(zone, index) {
            pointer::Aim::Refused => return,
            pointer::Aim::Moved => self.paint(),
            pointer::Aim::Here => {}
        }
        if self.wants_ok_hold() {
            self.gesture.held();
            self.pointer_menu_lane(zone, index);
            self.open_hold_menu();
        }
    }

    /// What a target is, where a load can give its place to another while a
    /// press is on it: a board shelf's title (or its "Tümünü Gör"), a
    /// library title, a network or a Bluetooth device. Elsewhere a place is
    /// what it is, and this is nothing.
    fn pointer_identity(&self, zone: pointer::Zone, index: usize) -> Option<String> {
        match (self.route(), zone) {
            (Route::Media, pointer::Zone::Shelves | pointer::Zone::PosterDismiss | pointer::Zone::PosterMenu) => {
                let (row, column) = pointer::cell_in(zone, index);
                self.media.identity(row, column)
            }
            (Route::Library, pointer::Zone::Grid) => self.library.item_at(index).map(|item| item.id.clone()),
            // A scan puts networks and devices in as it finds them.
            (Route::Wifi, pointer::Zone::WifiRows) => self.wifi.target_is(screens::wireless::WifiTarget::Row(index)),
            (Route::Wifi, pointer::Zone::WifiInfo) => self.wifi.target_is(screens::wireless::WifiTarget::Info(index)),
            (Route::Wifi, pointer::Zone::WifiButtons) => {
                self.wifi.target_is(screens::wireless::WifiTarget::Button(index))
            }
            (Route::Bluetooth, pointer::Zone::BtRows) => self.bt.target_is(index),
            _ => None,
        }
    }

    /// A poster's menu is placed by the focus: the shelf it opens over goes
    /// back to where the focus keeps it.
    fn pointer_menu_lane(&mut self, zone: pointer::Zone, index: usize) {
        if self.route() == Route::Media
            && let Some(lane) = zone.lanes(index).horizontal
        {
            self.pointer_release_lane(lane);
        }
    }

    /// A click: the remote's focus onto the target through the screen's own
    /// focus model, then the target's own activation -- the remote's key
    /// through the dispatcher and the screen's own Select, once. A target
    /// that cannot take the focus is not pressed, and neither is whatever
    /// had the focus.
    fn pointer_click(&mut self, zone: pointer::Zone, index: usize) {
        // The board asked for and not up yet: a click is on the screen it
        // lands on, not a key kept for the board. The wait ends here, so
        // what the click activates is its own target, and only that. The way
        // back is the remote's Back, which ends the wait itself (`act`).
        if zone != pointer::Zone::Back && self.board_gate.cancel() {
            self.board_wait_timer.stop();
            eprintln!("mediabox-tv.board opening cancelled");
        }
        match self.pointer_point(zone, index) {
            pointer::Aim::Refused => return,
            // Discover's poster that was not the selected one is selected:
            // its record comes up beside the grid, and the next click on it
            // opens it, as Stremio's Discover does.
            pointer::Aim::Moved if pointer::click_selects_first(self.route(), zone) => {
                self.want_hero();
                self.paint();
                return;
            }
            pointer::Aim::Moved => self.paint(),
            pointer::Aim::Here => {}
        }
        match zone.activation(index) {
            pointer::Activation::Key(key) => {
                // A way back is the remote's Back, and the page scrolls to
                // where it puts the focus, as for a key. (A modal's ground
                // closes the modal and leaves the page as it was.)
                if zone == pointer::Zone::Back {
                    self.pointer_return_to_focus();
                }
                // A click is a press and its release at once: never a hold.
                self.ok_hold = None;
                if let Some(action) = self.dispatcher.accept(key, input::Origin::Keyboard) {
                    self.act(action);
                }
            }
            // What a held Ok opens on this poster: its menu.
            pointer::Activation::OpenMenu => {
                self.pointer_menu_lane(zone, index);
                let opened = match self.route() {
                    Route::Media => self.media.open_menu(),
                    Route::Library => self.library.open_menu(),
                    _ => false,
                };
                if opened {
                    self.paint();
                }
            }
            // The menu's "Vazgeç", through the menu itself.
            pointer::Activation::DismissPoster => {
                let line = screens::media::MENU
                    .iter()
                    .position(|act| *act == screens::media::MenuAct::Dismiss);
                if let Some(line) = line.filter(|_| self.media.open_menu()) {
                    self.media.point_menu(line);
                    if let Some(action) = self
                        .dispatcher
                        .accept(InputAction::Ok, input::Origin::Keyboard)
                    {
                        self.act(action);
                    }
                }
            }
            pointer::Activation::Stop => {
                let category = self.media_settings.current();
                let rows = self
                    .with_media_context(|context| screens::media_settings::rows(category, context));
                if let Some(row) = rows.get(index / 10) {
                    let stop = index % 10;
                    if stop < row.choices.len() && stop != row.selected {
                        self.pick_media_setting(row.control, stop);
                    }
                }
            }
            pointer::Activation::Nothing => {}
        }
    }

    /// Slint has seen every pointer event queued for it
    /// (`platform::deliver_pointer`): a press it found nothing under, now
    /// let go of, was nothing -- hover and the wheel are free again.
    pub fn pointer_settle(&mut self) {
        self.gesture.settle();
    }

    /// The press was taken away before the button came up: nothing fires,
    /// nothing is dragged on.
    pub fn pointer_cancel(&mut self) {
        if matches!(
            self.gesture.phase(),
            pointer::Phase::Pressed { .. } | pointer::Phase::Panning { .. }
        ) {
            self.gesture.cancel();
        }
    }

    /// A pointer's own Back -- its right button, or the thumb button a mouse
    /// calls back -- where a pointer is allowed: the remote's Back.
    pub fn pointer_back(&mut self, pressed: bool) {
        self.pointer_sync();
        if !self.pointer_policy().enabled() {
            return;
        }
        if pressed {
            self.pointer_end_gesture();
            self.pointer_return_to_focus();
        }
        self.press(InputAction::Back, pressed, input::Origin::Keyboard);
    }

    /// The arrow off the panel: a key was pressed, so the remote is the thing
    /// in use, or the pointer is disabled here. What it was over and pressing
    /// is forgotten, nothing is lit, and every surface it scrolled goes back
    /// to the remote's focus. The next allowed motion puts it back.
    fn hide_pointer(&mut self) {
        if !self.pointer.hide() {
            return;
        }
        self.pointer_unlight();
        self.pointer_area = None;
        self.pointer_over = None;
        self.scroller.reset();
        self.pointer_release_views();
        if let Some(window) = self.window.upgrade() {
            window.set_pointer_shown(false);
            window.global::<PointerHub>().set_shown(false);
        }
        self.pointer_drop_drag();
        platform::to_slint(slint::platform::WindowEvent::PointerExited);
    }

    /// One of this interface's own screens, from wherever it was chosen.
    fn open_screen(&mut self, nav: state::Nav) {
        match nav {
            state::Nav::Discover => {
                self.discover.arrive();
                self.open(Route::Discover);
                // The catalogues are asked for every time, as the catalogue
                // screen's are; what is shown stays until they answer.
                spawn_discover_catalogs();
            }
            state::Nav::Search => {
                // The index the box suggests from is fetched by the media core
                // on first use; asking for nothing now means it is there by the
                // first letter.
                spawn_suggest(self.search.suggest_generation, String::new());
                // Coming from a search box, the letters are what is wanted.
                self.search.open_editing();
                self.open(Route::Search);
            }
            state::Nav::Library => self.open_library(),
            state::Nav::Settings => self.open(Route::Settings),
        }
    }

    /// Ok on the launcher.
    fn launch(&mut self) {
        let Some(tile) = self.home.focused_app() else {
            return;
        };
        let (action, name, ready) = (tile.action.clone(), tile.name.clone(), tile.ready);

        if !ready {
            self.say(format!("{name} henüz yok"));
            return;
        }

        match action {
            // The catalogue is not on this screen. It is what this tile is
            // for.
            state::AppAction::Shelves => self.open_media_from_home(),
            state::AppAction::Screen(nav) => self.open_screen(nav),
            state::AppAction::LiveTv => self.open_live(),
            // The control plane stops this unit as part of starting the other
            // one, so nothing after this call is guaranteed to run.
            state::AppAction::Launch(id) => {
                // The panel is the other application's from here, and so is
                // its input: no arrow of ours over it, nothing pressed.
                self.handed_over = true;
                self.pointer_sync();
                self.say(format!("{name} açılıyor…"));
                self.remember();
                self.store.flush();
                spawn_launch(id, name);
            }
        }
    }

    /// One line along the bottom of the home screen. The interface has nowhere
    /// else to say anything, and taking the screen away for a message about a
    /// tile would be worse than the message.
    /// Put one line along the bottom of the panel, for a few seconds.
    ///
    /// **The only way to set that line.** `window.set_notice` is called here
    /// and in `clear_notice` and nowhere else, and `tests/run-host-tests.sh`
    /// holds it to exactly those two: a caller that writes to the window
    /// directly gets a line with no lifetime, which then sits on the panel
    /// until something else happens to replace it. That is how a failed
    /// source left "Kaynak açılamadı" up over a film that was playing fine.
    fn say(&mut self, message: String) {
        if let Some(window) = self.window.upgrade() {
            window.set_notice(message.into());
        }
        self.notice_until = Some(Instant::now() + NOTICE_LIFETIME);
    }

    /// Takes the line away once it has been up long enough to read.
    ///
    /// A line that never leaves is worse than no line: the appliance said
    /// "Televizyon uyandırılıyor…" and then stood there saying it, over
    /// whatever the viewer did next, until something happened to replace it.
    /// Called from the same quarter-second tick that watches the film.
    /// Put the volume indicator up, over whatever is on screen, for a moment.
    fn show_volume(&mut self, level: u8, muted: bool, bitstream: bool) {
        self.volume_osd = Some(VolumeOsd {
            until: Instant::now() + VOLUME_OSD_LINGER,
            level,
            muted,
            bitstream,
        });
        self.paint_volume();
    }

    /// The volume moved from somewhere else -- a Bluetooth headset's own
    /// buttons: kept as the level now, and shown as a key on the remote
    /// would show it.
    fn audio_event(&mut self, event: mediabox_core::AudioEvent) {
        let mediabox_core::AudioEvent::Volume { volume, muted } = event;
        if let Some(status) = self.status.as_mut().and_then(|status| status.get_mut("audio"))
            && let Some(setting) = status.get_mut("setting")
        {
            setting["volume"] = volume.into();
            setting["muted"] = muted.into();
        }
        self.show_volume(volume, muted, false);
    }

    /// A volume key: the indicator moves at once, from the level last known,
    /// and the daemon's answer puts the level it kept on it.
    fn volume_key(&mut self, transport: Transport) {
        let (step, toggle_mute) = match transport {
            Transport::VolumeUp => (Some(screens::audio::VOLUME_STEP), false),
            Transport::VolumeDown => (Some(-screens::audio::VOLUME_STEP), false),
            _ => (None, true),
        };
        if let Some(audio) = self.audio_status() {
            let mut level = audio.setting.volume;
            let mut muted = audio.setting.muted;
            self.volume_kept.get_or_insert((level, muted));
            match step {
                Some(step) => {
                    level = (i16::from(level) + step).clamp(0, 100) as u8;
                    if step > 0 {
                        muted = false;
                    }
                }
                None => muted = !muted,
            }
            let bitstream = audio.stream.as_ref().is_some_and(|stream| stream.bitstream);
            // Kept here too, so a second press before the answer steps on.
            if let Some(status) = self.status.as_mut().and_then(|status| status.get_mut("audio"))
                && let Some(setting) = status.get_mut("setting")
            {
                setting["volume"] = level.into();
                setting["muted"] = muted.into();
            }
            self.show_volume(level, muted, bitstream);
        }
        spawn_audio(mediabox_core::Request::AudioVolume { volume: None, step, muted: None, toggle_mute });
    }

    fn paint_volume(&self) {
        let Some(window) = self.window.upgrade() else { return };
        match self.volume_osd {
            Some(osd) => {
                window.set_volume_level(i32::from(osd.level));
                window.set_volume_muted(osd.muted);
                window.set_volume_bitstream(osd.bitstream);
                window.set_volume_shown(true);
            }
            None => window.set_volume_shown(false),
        }
    }

    fn expire_volume(&mut self) {
        if self.volume_osd.is_some_and(|osd| osd.until <= Instant::now()) {
            self.volume_osd = None;
            self.paint_volume();
        }
    }

    fn expire_notice(&mut self) {
        if self
            .notice_until
            .is_some_and(|until| until <= Instant::now())
        {
            self.clear_notice();
        }
        if self.device_toast_until.is_some_and(|until| until <= Instant::now()) {
            self.device_toast_until = None;
            // Only the flag: the card slides out with its words still on it.
            if let Some(window) = self.window.upgrade() {
                platform::keep_drawing(Duration::from_millis(300));
                window.set_device_toast_shown(false);
            }
            self.next_device_card();
        }
    }

    /// A Bluetooth device connected or went away: the Bluetooth mark and the
    /// device's name come up in the top right corner, over whatever is on it,
    /// and go on their own.
    pub fn device_changed(&mut self, name: &str, connected: bool) {
        // Quiet OS says it from bluez, with what the device is
        // (`watch_links`): a headset as well as a keyboard.
        if self.layout == layout::Layout::Quiet {
            return;
        }
        let Some(window) = self.window.upgrade() else { return };
        window.set_device_toast_title(name.into());
        window.set_device_toast_connected(connected);
        platform::keep_drawing(Duration::from_millis(300));
        window.set_device_toast_shown(true);
        self.device_toast_until = Some(Instant::now() + DEVICE_TOAST_LIFETIME);
    }

    /// Whether the Bluetooth links the kernel has open have changed: one
    /// directory listed, four times a second, no process started. The
    /// kernel adds `hci0:<handle>` under `/sys/class/bluetooth` for each
    /// connection, classic or LE, the moment it is up, and takes it away
    /// when it goes (net/bluetooth/hci_sysfs.c) -- a headset as soon as a
    /// keyboard. What is on the other end is then asked of bluez.
    ///
    /// Only Quiet OS shows it: the classic face asks nothing, and the devices
    /// are looked at afresh when Quiet OS is worn again.
    fn watch_links(&mut self) {
        if self.layout != layout::Layout::Quiet {
            return;
        }
        // One that could not be read says nothing: looked at again at once.
        let Ok(links) = bluetooth_links(std::path::Path::new("/sys/class/bluetooth")) else { return };
        if self.bt_links.as_ref() != Some(&links) {
            let first = self.bt_links.is_none();
            self.bt_links = Some(links);
            if first && !self.linked() {
                // Nothing open at the start: nothing to ask, and whatever
                // comes is new.
                self.peripherals_known = true;
                return;
            }
            // A change: asked now, and twice again soon.
            self.peripherals_due = Some(Instant::now() + PERIPHERALS_FOLLOW_UP);
            self.peripherals_follow_ups = 2;
            self.read_peripherals();
        } else if self.peripherals_due.is_some_and(|due| due <= Instant::now()) && !self.peripherals_reading {
            // Nothing came or went: the follow-ups to the last change, then
            // the batteries, when they are due.
            self.peripherals_follow_ups = self.peripherals_follow_ups.saturating_sub(1);
            self.peripherals_due = if self.peripherals_follow_ups > 0 {
                Some(Instant::now() + PERIPHERALS_FOLLOW_UP_LATER)
            } else if self.linked() {
                Some(Instant::now() + PERIPHERALS_EVERY)
            } else {
                None
            };
            self.read_peripherals();
        }
    }

    /// Whether the kernel has any Bluetooth link open.
    fn linked(&self) -> bool {
        self.bt_links.as_ref().is_some_and(|links| !links.is_empty())
    }

    /// The face changed: nothing of this watch outlives it -- not the card on
    /// the panel, the ones waiting, nor an answer on its way.
    fn forget_peripherals(&mut self) {
        self.bt_links = None;
        self.peripherals_known = false;
        self.peripherals_reading = false;
        self.peripherals_again = false;
        self.peripherals_era = self.peripherals_era.wrapping_add(1);
        self.peripherals_due = None;
        self.device_cards.clear();
        self.device_toast_until = None;
        if let Some(window) = self.window.upgrade() {
            window.set_device_toast_shown(false);
        }
        self.set_peripherals(Vec::new());
    }

    fn read_peripherals(&mut self) {
        if self.peripherals_reading {
            self.peripherals_again = true;
            return;
        }
        self.peripherals_reading = true;
        let era = self.peripherals_era;
        detached("mediabox-tv-peripherals", async move {
            let answer = rpc::Client::new(socket_path()).bluetooth_status().await.ok();
            let _ = slint::invoke_from_event_loop(move || {
                with_app(|app| app.peripherals_read(answer, era));
            });
        });
    }

    /// bluez's answer: the devices connected now. One that came or went since
    /// the last answer is said with a card (quiet/peripherals.slint), and the
    /// home bar lists them. An answer that could not be read changes nothing;
    /// the next look is already due.
    fn peripherals_read(&mut self, answer: Option<Value>, era: u32) {
        if era != self.peripherals_era {
            return;
        }
        self.peripherals_reading = false;
        // No link in the kernel is nothing connected, whatever bluez said or
        // failed to say.
        let now = if self.linked() { answer.as_ref().and_then(connected_peripherals) } else { Some(Vec::new()) };
        if let Some(now) = now {
            if self.peripherals_known {
                for (p, connected) in peripheral_changes(&self.peripherals, &now) {
                    // What was still to be said of this device is overtaken.
                    self.device_cards.retain(|(waiting, _)| waiting.address != p.address);
                    self.device_cards.push_back((p, connected));
                }
                self.next_device_card();
            }
            self.peripherals_known = true;
            let changed = now.len() != self.peripherals.len()
                || now.iter().zip(&self.peripherals).any(|(a, b)| a.address != b.address || a.battery != b.battery);
            if changed {
                let said: Vec<String> = now.iter().map(|p| format!("{}:{}", p.name, p.battery)).collect();
                eprintln!("mediabox-tv.peripherals connected [{}]", said.join(", "));
            }
            self.set_peripherals(now);
        }
        if std::mem::take(&mut self.peripherals_again) {
            self.read_peripherals();
        }
    }

    fn set_peripherals(&mut self, now: Vec<Peripheral>) {
        self.peripherals = now;
        if let Some(window) = self.window.upgrade() {
            let items: Vec<PeripheralItem> = self
                .peripherals
                .iter()
                .map(|p| PeripheralItem { name: p.name.clone().into(), kind: p.kind.into(), battery: p.battery })
                .collect();
            if !refresh(&window.get_peripherals(), &items) {
                window.set_peripherals(slint::ModelRc::new(slint::VecModel::from(items)));
            }
        }
    }

    /// The next device waiting to be said, once the card before it has had
    /// its time.
    fn next_device_card(&mut self) {
        if self.device_toast_until.is_some() {
            return;
        }
        if let Some((p, connected)) = self.device_cards.pop_front() {
            self.peripheral_card(&p, connected);
        }
    }

    fn peripheral_card(&mut self, p: &Peripheral, connected: bool) {
        let Some(window) = self.window.upgrade() else { return };
        eprintln!("mediabox-tv.input bluetooth {} {:?} kind={}", if connected { "connected" } else { "disconnected" }, p.name, p.kind);
        window.set_device_toast_title(p.name.clone().into());
        window.set_device_toast_kind(p.kind.into());
        window.set_device_toast_battery(if connected { p.battery } else { -1 });
        window.set_device_toast_connected(connected);
        self.device_toast_seq += 1;
        window.set_device_toast_seq(self.device_toast_seq);
        platform::keep_drawing(Duration::from_millis(400));
        window.set_device_toast_shown(true);
        self.device_toast_until = Some(Instant::now() + QUIET_DEVICE_CARD_LIFETIME);
    }

    /// Takes that line away again.
    ///
    /// Nothing else in this interface does: a notice is set and stays set
    /// until something replaces it. That is tolerable for a message about a
    /// tile that could not open, and wrong for a screen a viewer is working
    /// in, so a setting that acts immediately clears it rather than adding to
    /// it.
    fn clear_notice(&mut self) {
        self.notice_until = None;
        if let Some(window) = self.window.upgrade() {
            window.set_notice(Default::default());
        }
    }

    // --------------------------------------------------------- the lights

    /// Draws a setting's section of the status as `section`.
    fn draw_section(&mut self, name: &str, section: Value) {
        if let Some(status) = self.status.as_mut().and_then(Value::as_object_mut) {
            status.insert(name.into(), section);
        }
    }

    /// Puts a mode on the settings row and draws it.
    ///
    /// Writes into the kept status rather than beside it, so there is one
    /// answer the screen is composed from and not two that can disagree.
    fn show_leds(&mut self, mode: mediabox_core::LedMode) {
        let text = Value::String(
            serde_json::to_value(mode)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_else(|| "off".into()),
        );
        match self.status.as_mut().and_then(Value::as_object_mut) {
            Some(status) => {
                let leds = status
                    .entry("leds")
                    .or_insert_with(|| serde_json::json!({"available": true, "leds": []}));
                if let Some(leds) = leds.as_object_mut() {
                    leds.insert("mode".into(), text);
                }
            }
            // No status yet: the daemon has not answered once. The row is a
            // reading until it does, and its answer will carry the mode.
            None => return,
        }
        self.recompose_settings();
    }

    /// The daemon's answer about the display: its whole account, which
    /// replaces the kept one, or a refusal in its own words.
    fn output_answered(&mut self, answer: Result<Value, String>) {
        match answer {
            Ok(output) => {
                // Older than what has been heard since: neither followed nor
                // shown.
                if !follow_output(&output, false) {
                    return;
                }
                if let Some(status) = self.status.as_mut().and_then(Value::as_object_mut) {
                    status.insert("output".into(), output);
                }
            }
            Err(error) => self.say(error),
        }
        self.recompose_settings();
    }

    /// What the daemon said on the event stream about the display.
    fn output_event(&mut self, event: mediabox_core::OutputEvent) {
        use mediabox_core::OutputEvent;
        match event {
            OutputEvent::Apply {
                identity,
                setting,
                trial,
                trial_seconds,
                content,
                as_of,
            } => {
                let newest = output_heard(as_of);
                if content {
                    eprintln!("mediabox-tv.output the film's frame rate chose the next mode");
                }
                // For this output and sink only: a setting made for another
                // display is never tried on this one.
                if platform::identity().as_ref() != Some(&identity) {
                    eprintln!(
                        "mediabox-tv.output an Apply for {} {} is not for this display; ignored",
                        identity.connector,
                        &identity.edid_sha256[..identity.edid_sha256.len().min(12)]
                    );
                    return;
                }
                if !newest {
                    // Sent before something already heard. The daemon says what
                    // is in force, and how long a trial has left
                    // (`screens::output::Output::load` asks about it).
                    spawn_output(mediabox_core::Request::OutputStatus);
                    return;
                }
                platform::apply_output(setting, trial, content);
                if let Some(seconds) = trial_seconds {
                    self.settings.output.trial(seconds);
                    self.output_seconds = (0, false);
                }
                self.paint();
            }
            OutputEvent::Kept { .. } => {
                self.settings.output.trial_ended("Bu ekran için kaydedildi.");
                spawn_output(mediabox_core::Request::OutputStatus);
            }
            OutputEvent::Reverted { timed_out, .. } => {
                self.settings.output.trial_ended(if timed_out {
                    "Onay gelmedi; önceki ayara dönüldü."
                } else {
                    "Önceki ayara dönüldü."
                });
                spawn_output(mediabox_core::Request::OutputStatus);
            }
            OutputEvent::Changed => spawn_output(mediabox_core::Request::OutputStatus),
            OutputEvent::FilmDeciding(now) => platform::film_deciding(now),
            OutputEvent::FilmModes { identity, asked, modes } => {
                if platform::identity().as_ref() == Some(&identity) {
                    platform::film_modes(asked, modes);
                }
            }
        }
    }

    /// Redraws the display question when the seconds on it change.
    fn tick_output(&mut self) {
        if !self.settings.output.asking() {
            return;
        }
        let view = self.settings.output.view();
        let now = (view.seconds, view.confirm_ready);
        if now != self.output_seconds {
            self.output_seconds = now;
            self.paint();
        }
    }

    /// The daemon's answer to a fan curve being saved or reset.
    ///
    /// The status it returns replaces the kept one, so the rows say what the
    /// daemon wrote rather than what was asked for. A refusal is said along
    /// the bottom in the daemon's own words: an unsafe curve, a board whose
    /// boot configuration does not load the overlay.
    fn fan_answered(&mut self, reset: bool, answer: Result<Value, String>) {
        self.fan_pending = false;
        match answer {
            Ok(fan) => {
                let pending = fan
                    .get("pending_reboot")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                // A chip runs a curve from the moment it is saved.
                let live = fan.get("chip").is_some();
                let saved: Option<mediabox_core::FanCurve> = fan
                    .get("configured")
                    .cloned()
                    .and_then(|curve| serde_json::from_value(curve).ok());
                let firmwares = saved
                    .as_ref()
                    .is_some_and(|curve| curve.profile == mediabox_core::FanProfile::Board);
                match (reset, saved) {
                    (true, _) => self.settings.cooling.reset_done(pending),
                    (false, Some(curve)) => self.settings.cooling.saved(curve, pending),
                    // Saved, and the daemon did not say what: keep the draft
                    // as it is and let the next poll tell.
                    (false, None) => {}
                }
                if let Some(status) = self.status.as_mut().and_then(Value::as_object_mut) {
                    status.insert("fan".into(), fan);
                }
                self.say(
                    match (reset, pending) {
                        (false, _) if live && firmwares => "Fan BIOS'un eğrisinde",
                        (false, _) if live => "Fan eğrisi uygulandı",
                        (true, _) if live => "Varsayılan eğri uygulandı: Dengeli",
                        (false, true) => "Fan eğrisi kaydedildi",
                        (false, false) => "Fan eğrisi zaten bu",
                        (true, true) => "Varsayılan fan eğrisine dönülecek",
                        (true, false) => "Zaten varsayılan fan eğrisi",
                    }
                    .into(),
                );
            }
            Err(error) => self.say(format!("Fan eğrisi kaydedilemedi — {error}")),
        }
        self.recompose_settings();
    }

    /// The daemon's account of CEC after a panel change, or why it refused.
    /// Refused, the panel goes back to what the daemon kept, and says why.
    fn cec_answered(&mut self, ticket: u64, answer: Result<Value, String>) {
        let (answer, refusal) = match answer {
            Ok(cec) => (Some(cec), None),
            Err(message) => (None, Some(message)),
        };
        if let Some(cec) = self.cec_drawn.answered(ticket, answer) {
            self.draw_section("cec", cec);
        }
        if let Some(message) = refusal {
            self.say(format!("HDMI-CEC ayarı uygulanmadı: {message}"));
        }
        self.recompose_settings();
    }

    /// The daemon's answer to one of the power settings being changed.
    fn power_answered(&mut self, ticket: u64, answer: Result<Value, String>) {
        let (answer, refusal) = match answer {
            Ok(power) => (Some(power), None),
            Err(message) => (None, Some(message)),
        };
        if let Some(power) = self.power_drawn.answered(ticket, answer) {
            self.draw_section("power", power);
        }
        if let Some(message) = refusal {
            self.say(format!("Güç ayarı kaydedilemedi: {message}"));
        }
        self.recompose_settings();
    }

    // -------------------------------------------------------------- the cover

    /// What an input device did, before anything is made of it: the daemon is
    /// told the box is in use, and the first of it on a covered interface is
    /// spent on taking the cover away (`cover.rs`).
    fn take_input(&mut self, input: cover::Input) -> bool {
        if input.tell {
            spawn_activity(Duration::ZERO);
        }
        if input.lift {
            self.uncover();
        }
        input.spent
    }

    pub fn input_press(&mut self) -> bool {
        let input = self.cover.press(Instant::now());
        self.take_input(input)
    }

    pub fn input_pointer(&mut self) -> bool {
        let input = self.cover.pointer(Instant::now());
        self.take_input(input)
    }

    pub fn input_motion(&mut self, motion: pointer::Motion) -> bool {
        let input = self.cover.motion(motion, Instant::now());
        self.take_input(input)
    }

    fn power_event(&mut self, event: mediabox_core::PowerEvent) {
        use mediabox_core::PowerEvent;
        match event {
            PowerEvent::Cover { style, after_ms, asleep } => {
                let now = Instant::now();
                if self.cover.cover(Duration::from_millis(after_ms), asleep, now) {
                    self.draw_cover(style);
                } else {
                    // Used since the daemon was last told: it counts from
                    // then.
                    spawn_activity(self.cover.idle(now).unwrap_or_default());
                }
            }
            PowerEvent::Uncover => self.uncover(),
            PowerEvent::Changed if self.route() == Route::Settings => spawn_power_status(),
            PowerEvent::Changed => {}
        }
    }

    fn draw_cover(&mut self, style: mediabox_core::ScreensaverStyle) {
        self.hide_pointer();
        let Some(window) = self.window.upgrade() else { return };
        let cover = window.global::<Cover>();
        let clock = style == mediabox_core::ScreensaverStyle::Clock;
        cover.set_clock(clock);
        cover.set_still(self.layout == layout::Layout::Quiet && self.appearance.motion.reduced);
        if clock {
            cover.set_standing(false);
            self.cover_clock();
        } else {
            self.cover_timer.stop();
        }
        cover.set_shown(true);
        eprintln!("mediabox-tv.cover {style:?}");
    }

    /// The clock where it now is, and the next time it moves: out a moment
    /// before the minute turns, and up again in its next place.
    fn cover_clock(&mut self) {
        let Some(window) = self.window.upgrade() else { return };
        let cover = window.global::<Cover>();
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let (time, date) = vitals::clock();
        cover.set_time(time.into());
        cover.set_date(date.into());
        let (across, down) = cover::place(since.as_secs() / 60);
        cover.set_across(across);
        cover.set_down(down);
        cover.set_standing(true);
        const FADE: Duration = Duration::from_secs(1);
        let left = Duration::from_secs(60) - Duration::from_millis((since.as_millis() % 60_000) as u64);
        self.cover_timer.start(slint::TimerMode::SingleShot, left.saturating_sub(FADE), move || {
            with_app(|app| {
                if let Some(window) = app.window.upgrade() {
                    window.global::<Cover>().set_standing(false);
                }
                // A little past the minute, so it is the new one that is read.
                let turn = left.min(FADE) + Duration::from_millis(50);
                app.cover_timer.start(slint::TimerMode::SingleShot, turn, || with_app(|app| app.cover_clock()));
            });
        });
    }

    fn uncover(&mut self) {
        if !self.cover.covered() {
            return;
        }
        self.cover.uncover(Instant::now());
        self.cover_timer.stop();
        if let Some(window) = self.window.upgrade() {
            window.global::<Cover>().set_shown(false);
        }
        eprintln!("mediabox-tv.cover off");
    }

    /// The daemon's answer to a startup method being chosen: kept, it is
    /// what the row shows; refused, the row stays as it was and says why.
    fn live_startup_answered(&mut self, answer: Result<mediabox_core::LiveReceiverStartupPolicy, String>) {
        match answer {
            Ok(policy) => self.keep_live_receiver(|settings| settings.startup_policy = policy),
            Err(message) => self.say(format!("Alıcı başlangıç yöntemi kaydedilemedi: {message}")),
        }
        self.recompose_settings();
    }

    /// The daemon's answer to a tolerance being chosen: kept, it is what the
    /// row shows and what the channel playing is held to from now on.
    fn live_tolerance_answered(&mut self, answer: Result<mediabox_core::LiveSignalTolerance, String>) {
        match answer {
            Ok(tolerance) => self.keep_live_receiver(|settings| settings.signal_tolerance = tolerance),
            Err(message) => self.say(format!("Sinyal bozulmasına tolerans kaydedilemedi: {message}")),
        }
        self.recompose_settings();
    }

    /// One field of the receiver settings in the status, as the daemon kept
    /// it; the other left as the status had it.
    fn keep_live_receiver(&mut self, change: impl FnOnce(&mut mediabox_core::LiveReceiverSettings)) {
        let mut settings = screens::settings::live_receiver(self.status.as_ref()).unwrap_or_default();
        change(&mut settings);
        if let Some(status) = self.status.as_mut().and_then(Value::as_object_mut) {
            status.insert("live_receiver".into(), serde_json::to_value(settings).unwrap_or_default());
        }
    }

    /// The daemon's answer to a light being set.
    ///
    /// Whatever it says is what the row shows, including a refusal: a board
    /// that would not take the write must not be left displaying the mode
    /// somebody asked for.
    fn leds_answered(&mut self, ticket: u64, answer: Result<Value, String>) {
        let (answer, refusal) = match answer {
            Ok(leds) => (Some(leds), None),
            Err(message) => (None, Some(message)),
        };
        if let Some(leds) = self.leds_drawn.answered(ticket, answer) {
            self.draw_section("leds", leds);
        }
        if let Some(message) = refusal {
            self.say(format!("Gösterge ışığı ayarlanamadı: {message}"));
        }
        self.recompose_settings();
    }

    /// Re-composes the settings screen from the kept answers and paints it, on
    /// its own — the machine poll does this for every screen at once, and a
    /// press must not wait for the poll.
    fn recompose_settings(&mut self) {
        self.settings.compose(
            self.status.as_ref(),
            self.diag.as_ref(),
            self.display.as_ref(),
        );
        self.paint();
    }

    // ---------------------------------------------------------- the catalogue

    /// The catalogue, asked for afresh every time it is opened, as the
    /// Stremio clients do. What arrived last time is shown until the answer
    /// is in, and the answer replaces it without a word: the remote stays on
    /// the title it was on.
    fn open_media(&mut self) {
        self.prepare_media();
        self.open(Route::Media);
    }

    fn prepare_media(&mut self) {
        // Composed afresh: "İzlemeye devam edin" held back while the board
        // was last on the panel is in its place from the start.
        self.media.unpresent();
        if !self.board.is_empty() {
            self.shelves = self.compose_shelves();
        }
        self.media.set_shelves(self.board_shelves());
        self.media.arrive();
        if let Some(window) = self.window.upgrade() {
            window.set_media_rails(slint::ModelRc::from(self.media.rails()));
        }
        if !self.loading {
            self.loading = true;
            spawn_loader(self.ui_prefs.spotlight.clone());
        }
    }

    /// The board from the home screen's tile. It goes up whole: until its
    /// first screen -- the shelves on it, "İzlemeye devam edin" there or
    /// known not to be, their posters that are on disk, "Günün Seçimi" --
    /// is in, the home screen stays, and never longer than `board_gate::WAIT`. What
    /// has to come over the network goes up as it comes, in its place.
    fn open_media_from_home(&mut self) {
        let at = Instant::now();
        self.prepare_media();
        let prepared = at.elapsed();
        let ready = self.board_first_screen();
        let checked = at.elapsed();
        if ready {
            self.board_art_state("open");
            self.board_up_at = Some(Instant::now());
            self.open(Route::Media);
            mediabox_core::timeline!(
                "board-open",
                "ready=1 prepare_us={} check_us={} paint_us={}",
                prepared.as_micros(),
                (checked - prepared).as_micros(),
                (at.elapsed() - checked).as_micros()
            );
            return;
        }
        mediabox_core::timeline!("board-open", "ready=0 prepare_us={} check_us={}", prepared.as_micros(), (checked - prepared).as_micros());
        self.await_board();
    }

    /// The screen on the panel stays until the board's first screen is in,
    /// or `board_gate::WAIT` is over (`board_settle`).
    fn await_board(&mut self) {
        self.board_gate.begin(Instant::now());
        self.board_wait_timer.start(slint::TimerMode::SingleShot, board_gate::WAIT, || {
            with_app(|app| {
                app.board_settle(true);
            })
        });
        self.board_want_art();
    }

    /// The board, once its first screen is in or the wait is over: put up,
    /// and the keys pressed meanwhile played on it. True when it went up.
    fn board_settle(&mut self, deadline: bool) -> bool {
        if !self.board_gate.waiting() {
            return false;
        }
        // From the home screen's tile, or by Back from a title's page over a
        // board that has not been up yet (`back`).
        let back = self.route() == Route::Detail;
        let asked = back || matches!(self.route(), Route::Home | Route::Boot);
        let ready = asked && self.board_first_screen();
        match self.board_gate.settle(ready, deadline, asked) {
            board_gate::Settle::Idle => false,
            board_gate::Settle::Wait => {
                self.board_want_art();
                false
            }
            board_gate::Settle::Cancelled => {
                self.board_wait_timer.stop();
                eprintln!("mediabox-tv.board opening cancelled");
                false
            }
            board_gate::Settle::Up { ready, waited, keys } => {
                self.board_wait_timer.stop();
                eprintln!("mediabox-tv.board up ready={ready} waited_ms={} keys={}", waited.as_millis(), keys.len());
                self.board_art_state("up");
                self.board_up_at = Some(Instant::now());
                if back {
                    self.step_back();
                } else {
                    self.open(Route::Media);
                }
                for key in keys {
                    self.act(key);
                }
                true
            }
        }
    }

    /// Where each picture of the board's first screen is, on the timeline:
    /// held (decoded, in memory), pending (asked for), disk (on disk, not
    /// asked for), absent (to be downloaded) or failed.
    fn board_art_state(&self, at: &str) {
        if !mediabox_core::timeline::enabled() {
            return;
        }
        let mut counts = std::collections::BTreeMap::new();
        for key in self.board_first_posters() {
            *counts.entry(self.images.state(&key)).or_insert(0u32) += 1;
        }
        mediabox_core::timeline!("board-art", "at={at} row={} {:?}", self.media.row(), counts);
    }

    /// Asks for what the board's first screen shows while it is not up:
    /// its posters (`sync_artwork`) and "Günün Seçimi"'s pictures.
    fn board_want_art(&mut self) {
        self.media.sync_artwork(&mut self.images, &self.views);
        // Where the keys pressed meanwhile will take the remote is past the
        // window around where it is now: asked for too.
        for key in self.board_first_posters() {
            self.images.want(&key);
        }
        if let Some(window) = self.window.upgrade() {
            self.paint_spotlight(&window);
        }
    }

    /// Whether the board's first screen can go up as it will stay.
    fn board_first_screen(&self) -> bool {
        use spotlight::Answer;
        let planned = !self.board.is_empty() || (self.board_planned_load != 0 && self.board_planned_load == self.board_load);
        let library = self.library_listing.is_some()
            || (self.library_done_load != 0 && self.library_done_load == self.board_load);
        if !planned || !library {
            return false;
        }
        let plan = state::plan_catalogues(&self.board);
        let answered = self.plan_answered();
        // A catalogue has its say when it has answered, or still has what
        // it showed before (it is shown until it answers again).
        let settled = |row: &usize| {
            answered.get(*row).is_some_and(|answer| *answer != Answer::Waiting)
                || plan.get(*row).is_some_and(|shelf| !shelf.items.is_empty())
        };
        let prefs = &self.ui_prefs.spotlight;
        let picks = if prefs.enabled { spotlight::picks(&plan, prefs) } else { Vec::new() };
        let hidden = spotlight::hidden_rows(&plan, &picks, &answered, prefs);
        // The shelves the first screen shows, as the posters are looked at
        // (`first_window`: where the remote is kept, the keys kept): their
        // catalogues. Before the board has shelves, the first ones laid
        // out -- one that answered with nothing is not one of them
        // (`state::laid_out`) -- as many more as the Downs kept take it.
        let reach = self.board_gate.reach();
        let shown = self.media.first_screen_shelves(reach);
        let laid: Vec<usize> = (0..plan.len())
            .filter(|row| {
                !hidden.contains(row)
                    && !(plan[*row].items.is_empty()
                        && answered.get(*row).is_some_and(|answer| *answer != Answer::Waiting))
            })
            .collect();
        let first: Vec<usize> = if shown.is_empty() {
            laid.into_iter().take(screens::shelves::FIRST_ROWS + reach.down).collect()
        } else {
            laid.into_iter().filter(|row| shown.contains(&screens::shelves::shelf_key(&plan[*row]))).collect()
        };
        let catalogues: Vec<bool> = picks.iter().copied().chain(first).map(|row| settled(&row)).collect();
        // "Günün Seçimi"'s first slide: its backdrop and its logo.
        let slides = self.spotlight_slides();
        let index = self.media.spot.as_ref().map_or(0, |spot| spot.index);
        let slide: Vec<images::Key> = slides
            .get(index)
            .or(slides.first())
            .map(|item| {
                let backdrop = item.background.as_deref().map(|url| images::Key::new(url, state::BACKDROP_WIDTH));
                let logo = item.logo.as_deref().map(|url| images::Key::new(url, LOGO_WIDTH));
                backdrop.into_iter().chain(logo).collect()
            })
            .unwrap_or_default();
        let screen = board_gate::FirstScreen { planned, library, catalogues: &catalogues };
        board_gate::ready(
            &screen,
            self.board_first_posters().iter().chain(&slide).map(|key| self.images.settled(key)),
        )
    }

    /// The posters of the board's first screen, as the keys pressed while it
    /// comes will leave it.
    fn board_first_posters(&self) -> Vec<images::Key> {
        let reach = self.board_gate.reach();
        self.media
            .first_screen_posters(reach)
            .map(|url| images::Key::new(url, state::POSTER_WIDTH))
            .collect()
    }

    /// Once the home screen is up, the board is loaded as opening it would
    /// load it, so that it is in when it is opened. Once per run.
    fn prewarm_board(&mut self) {
        if self.board_prewarmed || self.loading || !self.board.is_empty() {
            return;
        }
        self.board_prewarmed = true;
        eprintln!("mediabox-tv.board loading behind the home screen");
        self.loading = true;
        spawn_loader(self.ui_prefs.spotlight.clone());
    }

    fn act_on_media(&mut self, intent: Intent) {
        if self.media.menu.is_some() {
            self.act_on_media_menu(intent);
            return;
        }
        match intent {
            Intent::Move(dx, dy) => {
                if self.media.step(dx, dy) {
                    self.paint();
                }
            }
            Intent::Select => {
                use screens::media::{Place, Zone};
                match self.media.zone {
                    Zone::Search => self.open_screen(state::Nav::Search),
                    Zone::Places => match self.media.focused_place() {
                        Some(Place::Discover) => self.open_tab(Route::Discover),
                        Some(Place::Library) => self.open_tab(Route::Library),
                        // The catalogue's own settings, not the box's.
                        Some(Place::Settings) => self.open_tab(Route::MediaSettings),
                        // The board is this screen.
                        Some(Place::Board) | None => {
                            if self.media.step(1, 0) {
                                self.paint();
                            }
                        }
                    },
                    Zone::Spotlight => self.press_spotlight(),
                    Zone::Shelves => {
                        if let Some(more) = self.media.focused_more().cloned() {
                            self.see_all(more);
                            return;
                        }
                        let item = self.media.focused().cloned();
                        if let Some(item) = item {
                            self.open_detail_for(&item);
                        }
                    }
                }
            }
            // Back on the board: to its top -- the first shelf, its first
            // poster -- and from the top, out of "Filmler ve Diziler".
            Intent::Dismiss => {
                if self.media.back_step() {
                    self.paint();
                } else {
                    self.back();
                }
            }
            _ => {}
        }
    }

    /// The board's shelves: every one, but -- with "Günün Seçimi" on and its
    /// rows switched off -- not those of the catalogues it shows titles from
    /// (`spotlight_hides_row`).
    fn board_shelves(&self) -> Vec<state::Shelf> {
        let plan = state::plan_catalogues(&self.board);
        let picks = spotlight::picks(&plan, &self.ui_prefs.spotlight);
        let places = self.plan_to_shelves();
        let hidden: Vec<usize> = spotlight::hidden_rows(&plan, &picks, &self.plan_answered(), &self.ui_prefs.spotlight)
            .into_iter()
            .filter_map(|row| places[row])
            .collect();
        self.shelves
            .iter()
            .enumerate()
            .filter(|(at, _)| !hidden.contains(at))
            .map(|(_, shelf)| shelf.clone())
            .collect()
    }

    /// The catalogues "Günün Seçimi" now takes its titles from, asked again
    /// for a whole page where the board has only a shelf of them (they were
    /// not its choice when the board was loaded): answered as the board's
    /// own rows are, and only if this load is still the board's.
    fn widen_spotlight_rows(&mut self) {
        if !self.ui_prefs.spotlight.enabled {
            return;
        }
        let plan = state::plan_catalogues(&self.board);
        let rows: Vec<usize> = self
            .board
            .iter()
            .enumerate()
            .filter(|(_, row)| row.addon_id != model::LIBRARY_ADDON_ID)
            .map(|(at, _)| at)
            .collect();
        let load = self.board_load;
        for pick in spotlight::picks(&plan, &self.ui_prefs.spotlight) {
            let Some(&index) = rows.get(pick) else { continue };
            let row = self.board[index].clone();
            // Exactly a shelf's worth: the answer may have been cut there.
            // Fewer is the whole answer; more, a page already. Asked once a
            // load: a page of exactly a shelf's worth is asked no more.
            if row.items.len() != state::RAIL_LIMIT || !self.spot_widened.insert((load, index)) {
                continue;
            }
            detached("mediabox-tv-spotlight-row", async move {
                let client = rpc::Client::new(socket_path());
                let Ok(found) = client.catalog_row(&row.kind, &row.catalog_id, &row.addon_id, SPOTLIGHT_PAGE).await
                else {
                    // What the board has stands.
                    return;
                };
                let _ = slint::invoke_from_event_loop(move || {
                    with_app(|app| {
                        let same = app.board.get(index).is_some_and(|held| {
                            held.addon_id == row.addon_id && held.kind == row.kind && held.catalog_id == row.catalog_id
                        });
                        if same && found.items.len() > row.items.len() {
                            app.board_row(load, index, Ok(found.items));
                        }
                    });
                });
            });
        }
    }

    /// How each of `state::plan_catalogues(&self.board)` has answered in
    /// this load; once it is over, every one not failed has.
    fn plan_answered(&self) -> Vec<spotlight::Answer> {
        use spotlight::Answer;
        self.board
            .iter()
            .enumerate()
            .filter(|(_, row)| row.addon_id != model::LIBRARY_ADDON_ID)
            .map(|(at, _)| match self.board_answered.get(at).copied().unwrap_or(Answer::Waiting) {
                Answer::Waiting if !self.board_pending => Answer::Ready,
                answer => answer,
            })
            .collect()
    }

    /// The places in `self.shelves` of `state::plan_catalogues(&self.board)`,
    /// row by row (the plan names each by its installation, the shelves by
    /// the media core's `addonId`).
    fn plan_to_shelves(&self) -> Vec<Option<usize>> {
        state::plan_rows(&self.board)
            .map(|row| {
                let key = Some(prefs::CatalogKey {
                    addon: row.addon_id.clone(),
                    kind: row.kind.clone(),
                    id: row.catalog_id.clone(),
                });
                self.shelves.iter().position(|shelf| spotlight::key(shelf) == key)
            })
            .collect()
    }

    /// The spotlight's titles, while it is on and has any: from the
    /// catalogues chosen on the board's plan, each as its catalogue answered
    /// it -- all of the answer, not only the shelf's first titles.
    fn spotlight_slides(&self) -> Vec<state::Item> {
        if !self.ui_prefs.spotlight.enabled {
            return Vec::new();
        }
        let plan = state::plan_catalogues(&self.board);
        spotlight::slides(&plan, &spotlight::picks(&plan, &self.ui_prefs.spotlight), &self.plan_answered())
            .into_iter()
            .map(|(row, at)| plan[row].items[at].clone())
            .collect()
    }

    /// "Günün Seçimi" on the board: each title as its `Slide` shows it, and
    /// the buttons of the one on.
    fn paint_spotlight(&mut self, window: &MediaBoxWindow) {
        use screens::media::SpotButton;
        let items = self.spotlight_slides();
        let index = self.media.spot.as_ref().map_or(0, |spot| spot.index).min(items.len().saturating_sub(1));
        let mut buttons = vec![SpotButton::Title, SpotButton::Watch, SpotButton::Library];
        if items.get(index).is_some_and(|item| item.trailer.is_some()) {
            buttons.push(SpotButton::Trailer);
        }
        buttons.push(SpotButton::Previous);
        buttons.extend((0..items.len()).map(SpotButton::Segment));
        buttons.extend([SpotButton::Next, SpotButton::Pause]);
        self.media.set_spotlight(items.len(), buttons);

        // The hero's size in the window's logical pixels (@hero-height), and
        // its backdrops made at half that.
        let size = window.window().size().to_logical(window.window().scale_factor());
        let (vw, vh) = (size.width, size.height);
        let metrics = window.global::<Metrics>();
        let rem = metrics.get_rem();
        let hero_h = (vh * 0.62).min(vw * 0.56).clamp(rem * 38.0, rem * 56.0);
        // Half the panel's own pixels, zoomed or not: under the zoom the
        // logical hero is smaller but drawn as large.
        let half = metrics.get_zoom() / 2.0;
        let hero_w = vw - metrics.get_scrollbar();
        let (art_w, art_h) = ((hero_w * half).round() as u32, (hero_h * half).round() as u32);

        let mut model = Vec::with_capacity(items.len());
        for (k, item) in items.iter().enumerate() {
            let mut slide = SpotSlide {
                name: item.title.clone().into(),
                year: item.year.clone().unwrap_or_default().into(),
                runtime: item.runtime.clone().unwrap_or_default().into(),
                rating: item.rating.clone().unwrap_or_default().into(),
                // `t(label)`: the genres in the interface's language.
                genres: item.genres.iter().map(|g| detail::genre_in_turkish(g)).collect::<Vec<_>>().join(", ").into(),
                description: item.summary.clone().unwrap_or_default().into(),
                ..Default::default()
            };
            // The one on and the next are what `useCarousel` has loaded.
            let near = k == index || k == (index + 1) % items.len().max(1);
            if let Some(url) = item.background.as_deref().filter(|_| near) {
                let kept = (url.to_string(), art_w, art_h);
                if let Some(art) = self.spot_art.get(&kept) {
                    slide.art = art.clone();
                } else {
                    let key = images::Key::new(url, state::BACKDROP_WIDTH);
                    self.images.want(&key);
                    if let Some(buffer) = self.images.get(&key).and_then(|art| art.to_rgba8()) {
                        let art = slint::Image::from_rgba8(images::spotlight_art(
                            &buffer,
                            art_w,
                            art_h,
                            5.5 * rem * half,
                            rem * half,
                        ));
                        if self.spot_art.len() >= 12 {
                            self.spot_art.clear();
                        }
                        self.spot_art.insert(kept, art.clone());
                        slide.art = art;
                    }
                }
            }
            if let Some(url) = item.logo.as_deref().filter(|url| near && !url.is_empty()) {
                // Its shadow's blur is in the viewport's pixels, so it is
                // made again for another rem.
                let kept = format!("{url}#{}", (rem * 8.0).round());
                if let Some((logo, shadow, pad)) = self.spot_logos.get(&kept) {
                    slide.logo = logo.clone();
                    slide.shadow = shadow.clone();
                    slide.shadow_pad = *pad;
                } else {
                    let key = images::Key::new(url, LOGO_WIDTH);
                    self.images.want(&key);
                    if let Some(buffer) = self.images.get(&key).and_then(|logo| logo.to_rgba8()) {
                        let ink = images::ink(&buffer).unwrap_or(buffer);
                        // `--logo-height` (Slide.less): min(7.5rem, 26rem /
                        // ratio, 13.2rem / sqrt(ratio)); the shadow's 14px
                        // blur, a deviation of 7px, at that height.
                        let (w, h) = (ink.width() as f32, ink.height().max(1) as f32);
                        let ratio = (w / h).max(0.01);
                        let logo_h = (rem * 7.5).min(rem * 26.0 / ratio).min(rem * 13.2 / ratio.sqrt());
                        let (shadow, pad) = images::logo_shadow(&ink, 7.0 * h / logo_h.max(1.0));
                        let entry =
                            (slint::Image::from_rgba8(ink), slint::Image::from_rgba8(shadow), pad as f32 / h);
                        if self.spot_logos.len() >= 24 {
                            self.spot_logos.clear();
                        }
                        self.spot_logos.insert(kept, entry.clone());
                        (slide.logo, slide.shadow, slide.shadow_pad) = entry;
                    }
                }
            }
            if k == index {
                match self.hero_state.get(&item.id) {
                    Some(state) => {
                        slide.library =
                            if state.in_library { "remove-from-library" } else { "add-to-library" }.into();
                    }
                    None if !item.local && self.spot_asked.insert(item.id.clone()) => {
                        spawn_hero(item.kind.clone(), item.id.clone(), true);
                    }
                    None => {}
                }
            }
            model.push(slide);
        }
        let spot = self.media.spot.clone().unwrap_or_default();
        let name = |button: SpotButton| match button {
            SpotButton::Title => "title".to_string(),
            SpotButton::Watch => "watch".to_string(),
            SpotButton::Library => "library".to_string(),
            SpotButton::Trailer => "trailer".to_string(),
            SpotButton::Previous => "previous".to_string(),
            SpotButton::Segment(k) => format!("seg{k}"),
            SpotButton::Next => "next".to_string(),
            SpotButton::Pause => "pause".to_string(),
        };
        // One model for as long as the interface runs, its rows changed in
        // place: a new model is new slides to Slint, made afresh in the state
        // they end in, and none of the crossfade, the zoom or the slide's
        // own coming in would play.
        use slint::Model as _;
        let slides_model = self.spot_model.clone();
        if slides_model.row_count() == model.len() {
            for (row, slide) in model.into_iter().enumerate() {
                if slides_model.row_data(row).as_ref() != Some(&slide) {
                    slides_model.set_row_data(row, slide);
                }
            }
        } else {
            slides_model.set_vec(model);
        }
        if !self.spot_model_bound {
            self.spot_model_bound = true;
            window.set_media_spot_slides(slint::ModelRc::from(slides_model));
        }
        window.set_media_spot_index(spot.index as i32);
        // `stopped`: paused, or the board not the screen on.
        window.set_media_spot_stopped(spot.paused || self.route() != Route::Media);
        // The slide's actions, as its row draws them; the title and the
        // pager are drawn where they are.
        window.set_media_spot_buttons(strings(
            spot.buttons
                .iter()
                .filter(|b| matches!(b, SpotButton::Watch | SpotButton::Library | SpotButton::Trailer))
                .map(|button| name(*button)),
        ));
        window.set_media_spot_at(self.media.spot_button().map(name).unwrap_or_default().into());
    }

    /// Ok on a button of the spotlight: the title's page (where it is
    /// watched from, as `İzle` leads to its streams), the library, its
    /// trailer, or the pager's.
    fn press_spotlight(&mut self) {
        use screens::media::SpotButton;
        let slides = self.spotlight_slides();
        let Some(button) = self.media.spot_button() else {
            return;
        };
        let index = self.media.spot.as_ref().map_or(0, |spot| spot.index);
        let Some(item) = slides.get(index).cloned() else {
            return;
        };
        match button {
            // `getMetaDetailsHref` and `metaDetailsStreams` /
            // `metaDetailsVideos`: the title's page, where its streams or
            // its episodes are.
            SpotButton::Title | SpotButton::Watch => self.open_detail_for(&item),
            SpotButton::Segment(slide) => {
                if self.media.show_slide(slide) {
                    self.paint();
                }
            }
            SpotButton::Library => {
                let Some(state) = self.hero_state.get(&item.id) else {
                    // The account has not said yet: ask, and toggle when it
                    // answers.
                    self.spot_library_pending = Some(item.id.clone());
                    if !item.local {
                        spawn_hero(item.kind.clone(), item.id.clone(), true);
                    }
                    return;
                };
                let change = serde_json::json!({
                    "type": item.kind,
                    "id": item.id,
                    "name": item.title,
                    "poster": item.poster,
                    "inLibrary": !state.in_library,
                });
                spawn_preview_change("library", item.id.clone(), change);
            }
            SpotButton::Trailer => {
                if let Some(id) = item.trailer.clone() {
                    spawn_open(format!("https://www.youtube.com/tv#/watch?v={id}"));
                }
            }
            SpotButton::Previous => {
                self.media.turn(-1, true);
                self.paint();
            }
            SpotButton::Next => {
                self.media.turn(1, true);
                self.paint();
            }
            SpotButton::Pause => {
                if let Some(spot) = self.media.spot.as_mut() {
                    spot.paused = !spot.paused;
                }
                self.paint();
            }
        }
    }

    /// "Tümünü Gör" at the end of a board shelf: the catalogue in Discover, or
    /// "İzlemeye devam edin" in the library, as the reference does.
    fn see_all(&mut self, more: state::More) {
        match more {
            state::More::Continuing => {
                self.open_library();
                self.library.show_continuing();
                self.paint();
            }
            state::More::Catalogue { addon_id, kind, id } => {
                self.open(Route::Discover);
                if let Some(page) = self.discover.show(&addon_id, &kind, &id) {
                    spawn_discover_page(page);
                }
                spawn_discover_catalogs();
                self.paint();
            }
        }
    }

    /// Asks for the focused title's full record once the remote has rested
    /// on it, if the shelf did not carry enough to say what it is.
    fn want_hero(&mut self) {
        // The board shows nothing but the shelves, as the reference's does;
        // only the grids have a record beside them.
        let item = match self.route() {
            Route::Library => self.library.focused(),
            // Discover's record shows a title whatever the remote is on.
            Route::Discover => self
                .discover
                .focused()
                .or_else(|| self.discover.items.get(self.discover.index)),
            _ => None,
        };
        let Some(item) = item else {
            return;
        };
        if item.local || self.hero_meta.contains_key(&item.id) {
            return;
        }
        // Discover's record has the title's library and watched buttons, and
        // those need the account's word on it.
        let with_state = self.route() == Route::Discover;
        spawn_hero(item.kind.clone(), item.id.clone(), with_state);
    }

    fn hero_arrived(&mut self, meta: model::Meta, state: Option<model::TitleState>) {
        // Bounded: this is a courtesy for the titles in front of the viewer,
        // not a second copy of the catalogue.
        if self.hero_meta.len() >= 256 {
            self.hero_meta.clear();
            self.hero_state.clear();
        }
        if let Some(state) = state {
            self.hero_state.insert(meta.id.clone(), state);
            // "Kitaplığa Ekle" pressed in the spotlight before the account
            // had said where the title stands: done now.
            if self.spot_library_pending.as_deref() == Some(meta.id.as_str()) {
                self.spot_library_pending = None;
                if self.route() == Route::Media && self.media.spot_button() == Some(screens::media::SpotButton::Library) {
                    self.hero_meta.insert(meta.id.clone(), meta);
                    self.press_spotlight();
                    return;
                }
            }
        }
        let focused = match self.route() {
            Route::Library => self.library.focused(),
            Route::Discover => self.discover.focused(),
            _ => None,
        }
        .is_some_and(|item| item.id == meta.id)
            // The spotlight's title on: its library button waits for it.
            || (self.route() == Route::Media && self.spot_asked.contains(&meta.id));
        self.hero_meta.insert(meta.id.clone(), meta);
        if focused {
            self.paint();
        }
    }

    /// The menu of a poster on "İzlemeye devam edin".
    fn act_on_media_menu(&mut self, intent: Intent) {
        use screens::media::MenuAct;
        match intent {
            Intent::Move(dx, dy) => {
                if self.media.step(dx, dy) {
                    self.paint();
                }
            }
            Intent::Dismiss => {
                self.media.close_menu();
                self.paint();
            }
            Intent::Select => {
                let (act, item) = (self.media.focused_menu_act(), self.media.focused().cloned());
                self.media.close_menu();
                let Some(item) = item else {
                    self.paint();
                    return;
                };
                match act {
                    Some(MenuAct::Details) => self.open_detail_for(&item),
                    Some(MenuAct::Dismiss) => {
                        // Off the shelf at once, as the reference's
                        // RewindLibraryItem takes it off; the account is told.
                        for shelf in &mut self.shelves {
                            if shelf.more == Some(state::More::Continuing) {
                                shelf.items.retain(|other| other.id != item.id);
                            }
                        }
                        self.media.set_shelves(self.board_shelves());
                        if let Some(window) = self.window.upgrade() {
                            window.set_media_rails(slint::ModelRc::from(self.media.rails()));
                        }
                        let change = serde_json::json!({
                            "type": item.kind,
                            "id": item.id,
                            "name": item.title,
                            "poster": item.poster,
                        });
                        spawn_library_change("rewind", item.id.clone(), change);
                        self.paint();
                    }
                    None => self.paint(),
                }
            }
            _ => {}
        }
    }

    fn paint_media(&mut self, window: &MediaBoxWindow) {
        use screens::media::{Zone, PLACES};
        self.media.sync_artwork(&mut self.images, &self.views);
        window.set_media_row(self.media.row() as i32);
        window.set_media_col(self.media.column() as i32);
        window.set_media_columns(slint::ModelRc::new(slint::VecModel::from(self.media.columns())));
        window.set_media_zone(match self.media.zone {
            Zone::Shelves => 0,
            Zone::Places => 1,
            Zone::Search => 2,
            Zone::Spotlight => 3,
        });
        self.paint_spotlight(window);
        window.set_media_place(self.media.place as i32);
        window.set_media_places(strings(PLACES.iter().map(|p| p.icon().to_string())));
        window.set_media_menu(strings(screens::media::MENU.iter().map(|act| act.label().to_string())));
        window.set_media_menu_line(self.media.menu.map(|line| line as i32).unwrap_or(-1));
        // The board's first second from the home screen, on the timeline:
        // which of its first screen's tiles have no picture, and why.
        if mediabox_core::timeline::enabled()
            && self.board_up_at.is_some_and(|at| at.elapsed() < Duration::from_secs(1))
        {
            let mut why = std::collections::BTreeMap::new();
            let empty = self.media.first_screen_empty(board_gate::Reach::default());
            for (_, _, url) in &empty {
                *why.entry(self.images.state(&images::Key::new(url, state::POSTER_WIDTH))).or_insert(0u32) += 1;
            }
            mediabox_core::timeline!(
                "board-tiles",
                "presented={} row={} empty={} rows={:?} {:?}",
                self.media.presented(),
                self.media.row(),
                empty.len(),
                empty.iter().map(|(row, ..)| *row).collect::<std::collections::BTreeSet<_>>(),
                why
            );
        }
        self.media.present();
    }

    // ------------------------------------------------------------- the search

    fn act_on_search(&mut self, intent: Intent) {
        use screens::search::{Pane, Press};
        match intent {
            Intent::Move(dx, dy) => {
                if self.search.step(dx, dy) {
                    self.paint();
                }
            }
            Intent::Select => {
                let press = match self.search.pane {
                    Pane::Results => {
                        let item = self.search.focused_result().cloned();
                        if let Some(item) = item {
                            self.open_detail_for(&item);
                        }
                        return;
                    }
                    Pane::Box => {
                        self.search.open_editing();
                        self.paint();
                        return;
                    }
                    Pane::Places => {
                        match self.search.place {
                            0 => self.open_tab(Route::Media),
                            1 => self.open_tab(Route::Discover),
                            2 => self.open_tab(Route::Library),
                            _ => self.open_tab(Route::MediaSettings),
                        }
                        return;
                    }
                    Pane::List => self.search.choose_entry(),
                    // A keyboard's Enter is the remote's Ok. While text is
                    // coming from the keyboard it means what it means there.
                    Pane::Keys if self.search.typing => self.search.search(),
                    Pane::Keys => self.search.press(),
                };
                match press {
                    Press::Nothing => {}
                    Press::Edited => {
                        self.suggest_soon();
                        self.paint();
                    }
                    Press::Search => {
                        spawn_search(self.search.generation, self.search.query.clone());
                        self.remember();
                        self.paint();
                    }
                }
            }
            Intent::Dismiss => {
                // One press, one step: the list back to the letters, the panel
                // closed, then out (`Search::dismiss`).
                if self.search.dismiss() {
                    self.paint();
                } else {
                    self.back();
                }
            }
            _ => {}
        }
    }

    fn suggest_soon(&mut self) {
        spawn_suggest(self.search.suggest_generation, self.search.query.trim().to_string());
    }

    fn searched(&mut self, generation: u64, answer: Result<Vec<state::Shelf>, String>) {
        match answer {
            Ok(rows) => self.search.take(generation, rows),
            Err(why) => self.search.fail(generation, &why),
        }
        if self.route() == Route::Search {
            self.paint();
        }
    }

    fn suggested(&mut self, generation: u64, query: String, found: Vec<model::Suggestion>) {
        self.search.take_suggestions(generation, &query, found);
        if self.route() == Route::Search {
            self.paint();
        }
    }

    // ------------------------------------------------------------- discover

    fn act_on_discover(&mut self, intent: Intent) {
        use screens::discover::Zone;
        match intent {
            Intent::Move(dx, dy) => {
                let (moved, page) = self.discover.step(dx, dy);
                if let Some(page) = page {
                    spawn_discover_page(page);
                }
                if moved {
                    self.want_hero();
                    self.paint();
                }
            }
            Intent::Select => {
                if self.discover.picker.is_some() {
                    if let Some(page) = self.discover.pick() {
                        spawn_discover_page(page);
                    }
                    self.paint();
                    return;
                }
                match self.discover.zone {
                    Zone::Filters => {
                        if self.discover.open_picker() {
                            self.paint();
                        }
                        return;
                    }
                    Zone::Search => {
                        self.open_screen(state::Nav::Search);
                        return;
                    }
                    Zone::Places => {
                        match self.discover.place {
                            0 => self.open_tab(Route::Media),
                            2 => self.open_tab(Route::Library),
                            3 => self.open_tab(Route::MediaSettings),
                            // Discover is this screen.
                            _ => {
                                self.discover.step(1, 0);
                                self.paint();
                            }
                        }
                        return;
                    }
                    Zone::Panel => {
                        self.press_discover_button();
                        return;
                    }
                    Zone::Grid => {}
                }
                // A page that failed is tried again from wherever the remote is.
                if self.discover.error.is_some() && self.discover.items.is_empty() {
                    if let Some(page) = self.discover.retry() {
                        spawn_discover_page(page);
                        self.paint();
                    }
                    return;
                }
                let item = self.discover.focused().cloned();
                if let Some(item) = item {
                    self.open_detail_for(&item);
                }
            }
            Intent::Dismiss => {
                // The list, the top of the page, the page's mark down the
                // left, and from there the board.
                if self.discover.back_step() {
                    self.paint();
                } else {
                    self.open_tab(Route::Media);
                }
            }
            _ => {}
        }
    }

    /// Ok on one of the buttons under Discover's record.
    fn press_discover_button(&mut self) {
        use screens::discover::Button;
        let (Some(button), Some(item)) = (self.discover.focused_button(), self.discover.focused().cloned())
        else {
            return;
        };
        let state = self.hero_state.get(&item.id);
        let mut change = serde_json::json!({
            "type": item.kind,
            "id": item.id,
            "name": item.title,
            "poster": item.poster,
        });
        match button {
            Button::Show => self.open_detail_for(&item),
            Button::Trailer => {
                if let Some(id) = item.trailer.clone() {
                    spawn_open(format!("https://www.youtube.com/tv#/watch?v={id}"));
                }
            }
            Button::Library => {
                let Some(state) = state else { return };
                change["inLibrary"] = serde_json::json!(!state.in_library);
                spawn_preview_change("library", item.id.clone(), change);
            }
            Button::Watched => {
                let Some(state) = state else { return };
                change["watched"] = serde_json::json!(!(state.times_watched > 0 || state.flagged_watched));
                spawn_preview_change("watched", item.id.clone(), change);
            }
        }
    }

    fn preview_changed(&mut self, id: String, answer: Result<model::TitleState, String>) {
        match answer {
            Ok(state) => {
                self.hero_state.insert(id, state);
            }
            Err(why) => self.say(format!("Stremio hesabına yazılamadı — {why}")),
        }
        if matches!(self.route(), Route::Discover | Route::Media) {
            self.paint();
        }
    }

    fn discover_catalogs_arrived(&mut self, answer: Result<Vec<model::DiscoverCatalog>, String>) {
        match answer {
            Ok(catalogs) => {
                let count = catalogs.len();
                if let Some(page) = self.discover.take_catalogs(catalogs) {
                    spawn_discover_page(page);
                } else if self.discover.items.is_empty() {
                    eprintln!(
                        "mediabox-tv.discover {count} catalogues and no page asked for (loading={}, error={:?})",
                        self.discover.loading, self.discover.error
                    );
                }
            }
            Err(why) => {
                eprintln!("mediabox-tv.discover catalogues unavailable: {why}");
                if self.discover.catalogs.is_empty() {
                    self.discover.error = Some(why);
                }
            }
        }
        if self.route() == Route::Discover {
            self.paint();
        }
    }

    fn discover_page_arrived(&mut self, generation: u64, answer: Result<Vec<state::Item>, String>) {
        match answer {
            Ok(items) => self.discover.take_page(generation, items),
            Err(why) => self.discover.fail(generation, &why),
        }
        if self.route() == Route::Discover {
            self.want_hero();
            self.paint();
        }
    }

    fn paint_discover(&mut self, window: &MediaBoxWindow) {
        use screens::discover::Zone;
        let discover = &self.discover;
        let filters: Vec<DiscoverFilter> = discover
            .filters()
            .into_iter()
            .map(|filter| DiscoverFilter {
                // A filter left open shows its own name, as the reference's
                // "Tür" dropdown does.
                value: if filter.selected == 0 && filter.options.first().is_some_and(|o| o == "Tümü") {
                    filter.label.clone()
                } else {
                    filter.value()
                }
                .into(),
                label: filter.label.into(),
                selected: filter.selected as i32,
                options: strings(filter.options.into_iter()),
            })
            .collect();
        window.set_discover_filters(slint::ModelRc::new(slint::VecModel::from(filters)));
        window.set_discover_filter(discover.filter as i32);
        window.set_discover_on_filters(discover.zone == Zone::Filters);
        window.set_discover_on_grid(discover.zone == Zone::Grid);
        window.set_discover_zone(match discover.zone {
            Zone::Places => 1,
            Zone::Search => 2,
            Zone::Panel => 3,
            Zone::Filters | Zone::Grid => 0,
        });
        window.set_discover_place(discover.place as i32);
        window.set_discover_button(discover.button as i32);
        window.set_discover_picker(discover.picker.map(|p| p as i32).unwrap_or(-1));
        window.set_discover_index(discover.index as i32);
        window.set_discover_columns(self.discover.columns as i32);
        window.set_discover_loading(discover.loading);
        window.set_discover_ended(discover.ended);
        let note = match (&discover.error, discover.ended, discover.items.is_empty()) {
            (Some(why), _, true) => format!("Katalog yüklenemedi — {why}. Tamam ile yeniden deneyin."),
            (Some(why), _, false) => format!("Sonraki sayfa yüklenemedi — {why}"),
            (None, true, true) => "Bu filtrede başlık yok. Başka bir tür ya da katalog seçin.".into(),
            (None, true, false) => String::new(),
            // No catalogue to show: stremio-web's `NO_CATALOG_SELECTED`.
            _ if discover.catalogs.is_empty() && discover.catalogs_known => "Seçilen katalog yok!".into(),
            _ if discover.catalogs.is_empty() => "Kataloglar yükleniyor…".into(),
            _ => String::new(),
        };
        window.set_discover_note(note.into());
        let anchor = self.grid_anchor(self.discover.index, self.discover.columns);
        let tiles = grid_posters(
            &mut self.images,
            &self.discover.items,
            anchor,
            self.discover.columns,
            true,
        );
        // `metaItem.watched`: the account's library says which of a
        // catalogue's titles were watched.
        let watched: std::collections::HashSet<&str> = self
            .library
            .sections
            .iter()
            .flat_map(|section| section.items.iter())
            .filter(|item| item.record.as_ref().is_some_and(|r| r.times_watched > 0))
            .map(|item| item.id.as_str())
            .collect();
        let tiles: Vec<PosterItem> = tiles
            .into_iter()
            .map(|mut tile| {
                tile.watched = tile.watched || watched.contains(tile.id.as_str());
                tile
            })
            .collect();
        window.set_discover_items(slint::ModelRc::new(slint::VecModel::from(tiles)));

        // The record: the grid's focused title, or the one the remote was last
        // on while it is elsewhere, as the reference always shows one. The
        // grid stays scrolled to that same row, so it is always in view.
        let item = self
            .discover
            .focused()
            .or_else(|| self.discover.items.get(self.discover.index))
            .cloned();
        let Some(item) = item else {
            window.set_discover_title("".into());
            return;
        };
        // Drawn from what the catalogue said of the title and nothing else,
        // as the reference draws its preview: asking for the full record and
        // drawing it when it came laid the panel out twice for every title
        // the remote rested on -- the name, then the logo; no runtime or
        // cast, then both. The account's record only sets the buttons.
        let state = self.hero_state.get(&item.id).cloned();
        window.set_discover_title(item.title.clone().into());
        // `Facts`: the year, the runtime, then the rating by IMDb's mark.
        let mut facts: Vec<String> = Vec::new();
        if let Some(year) = item.year.clone() {
            facts.push(year);
        }
        if let Some(runtime) = item.runtime.clone() {
            facts.push(runtime);
        }
        if let Some(rating) = item.rating.clone() {
            facts.push(rating);
        }
        window.set_discover_facts(strings(facts.into_iter()));
        window.set_discover_imdb(item.rating.is_some());
        // Set as the reference sets them, in its rem: the record 23.5rem wide
        // inside its padding, what it is about 1rem a letter, the chips 1rem
        // with 1.25rem either side, 0.75rem apart.
        let summary = item.summary.clone().unwrap_or_default();
        window.set_discover_summary(strings(textfit::wrap_words(&summary, 23.5, 5).into_iter()));
        let chips = |items: Vec<String>| {
            let lines = textfit::chip_lines(&items, 23.5, 2.5, 0.75);
            let rows: Vec<slint::ModelRc<slint::SharedString>> =
                lines.into_iter().map(|line| strings(line.into_iter())).collect();
            slint::ModelRc::new(slint::VecModel::from(rows))
        };
        window.set_discover_genres(chips(item.genres.iter().take(3).map(|g| detail::genre_in_turkish(g)).collect()));
        window.set_discover_cast(chips(item.cast.iter().take(3).cloned().collect()));
        window.set_discover_directors(chips(item.director.iter().take(2).cloned().collect()));
        window.set_discover_has_trailer(item.trailer.is_some());
        window.set_discover_known(state.is_some());
        window.set_discover_in_library(state.as_ref().is_some_and(|s| s.in_library));
        window.set_discover_watched(
            state.as_ref().is_some_and(|s| s.times_watched > 0 || s.flagged_watched),
        );
        window.set_discover_series(item.kind == "series");

        // A title with a logo waits for it rather than showing its name and
        // then swapping the name for the logo.
        let mut logo = slint::Image::default();
        if let Some(url) = item.logo.clone() {
            let key = images::Key::new(&url, state::POSTER_WIDTH);
            self.images.want(&key);
            logo = self.images.get(&key).unwrap_or_default();
        }
        window.set_discover_logo_pending(item.logo.is_some() && logo.size().width == 0);
        window.set_discover_logo(logo);
        let mut art = slint::Image::default();
        // The poster, as the reference's desktop Discover passes it
        // (`background={selectedMetaItem.poster}`), not the scene.
        if let Some(url) = item.poster.clone() {
            // Decoded a few dozen pixels wide on purpose: drawn across the
            // panel it is the reference's blur(10px), which Slint has no
            // filter for.
            let key = images::Key::new(&url, DISCOVER_BLUR_WIDTH);
            self.images.want(&key);
            art = self.images.get(&key).unwrap_or_default();
        }
        window.set_discover_art(art);
    }

    // ------------------------------------------------------------ the library

    fn open_library(&mut self) {
        self.build_library();
        self.library.arrive();
        self.open(Route::Library);
    }

    fn build_library(&mut self) {
        let Some(listing) = self.library_listing.as_ref() else {
            self.library.build(&[], &[], &[]);
            return;
        };
        let account: Vec<state::Item> = listing.stremio.iter().map(state::Item::from_preview).collect();
        let continuing: Vec<state::Item> = listing
            .continue_watching
            .iter()
            .map(|preview| state::Item {
                continuing: true,
                ..state::Item::from_preview(preview)
            })
            .collect();
        let local: Vec<state::Item> = listing.items.iter().map(state::Item::from_preview).collect();
        self.library.build(&account, &continuing, &local);
    }

    fn act_on_library(&mut self, intent: Intent) {
        use screens::library::{Act, Zone};
        match intent {
            Intent::Move(dx, dy) => {
                if self.library.step(dx, dy) {
                    self.paint();
                }
            }
            Intent::Select => {
                if self.library.type_open.is_some() {
                    self.library.pick_type();
                    self.paint();
                    return;
                }
                match self.library.zone {
                    Zone::Filters => {
                        let changed = if self.library.on_types() {
                            self.library.open_types()
                        } else {
                            self.library.choose_sort()
                        };
                        if changed {
                            self.paint();
                        }
                    }
                    Zone::Search => self.open_screen(state::Nav::Search),
                    Zone::Places => match self.library.place {
                        0 => self.open_tab(Route::Media),
                        1 => self.open_tab(Route::Discover),
                        3 => self.open_tab(Route::MediaSettings),
                        // The library is this screen.
                        _ => {
                            self.library.step(1, 0);
                            self.paint();
                        }
                    },
                    // As the reference: Ok opens the title, and holding it
                    // opens the poster's menu (see `ok_held_long`).
                    Zone::Grid => {
                        let item = self.library.focused().cloned();
                        if let Some(item) = item {
                            self.open_detail_for(&item);
                        }
                    }
                    Zone::Menu => {
                        let (Some(act), Some(item)) =
                            (self.library.focused_act(), self.library.focused().cloned())
                        else {
                            return;
                        };
                        self.library.zone = Zone::Grid;
                        let mut change = serde_json::json!({
                            "type": item.kind,
                            "id": item.id,
                            "name": item.title,
                            "poster": item.poster,
                        });
                        match act {
                            Act::Open => {
                                self.open_detail_for(&item);
                                return;
                            }
                            Act::MarkWatched | Act::MarkUnwatched => {
                                change["watched"] = serde_json::json!(act == Act::MarkWatched);
                                spawn_library_change("watched", item.id.clone(), change);
                            }
                            Act::RemoveFromLibrary => {
                                change["inLibrary"] = serde_json::json!(false);
                                self.library.drop_from(&item.id, true, false);
                                spawn_library_change("library", item.id.clone(), change);
                            }
                            Act::RemoveFromContinuing => {
                                self.library.drop_from(&item.id, false, true);
                                spawn_library_change("rewind", item.id.clone(), change);
                            }
                        }
                        self.paint();
                    }
                }
            }
            Intent::Dismiss => {
                // The list or the menu, the top of the page, the page's mark
                // down the left, and from there the board.
                if self.library.back_step() {
                    self.paint();
                } else {
                    self.open_tab(Route::Media);
                }
            }
            _ => {}
        }
    }

    /// The account after a change from the library screen: read again, so the
    /// grid, the shelves and "Devam Et" all say what the account now says.
    fn library_changed(&mut self, answer: Result<model::TitleState, String>) {
        if let Err(why) = answer {
            self.say(format!("Stremio hesabına yazılamadı — {why}"));
        }
        spawn_library_reload();
        if self.route() == Route::Library {
            self.paint();
        }
    }

    fn library_reloaded(&mut self, listing: model::LibraryListing) {
        self.library_listing = Some(listing);
        self.build_library();
        if self.route() == Route::Library {
            self.paint();
        }
    }

    // ------------------------------------------------------------- the detail

    fn open_detail_for(&mut self, item: &state::Item) {
        let detail = detail::Detail::seeded(item);
        let (kind, id) = (detail.kind.clone(), detail.id.clone());
        self.detail = Some(detail);
        self.detail_backdrop = None;
        self.epoch += 1;
        // Nothing of the last film may stay on this screen.
        //
        // The backdrop is drawn as a cross-fade between two slots, and
        // `paint_detail` flips to the other slot as soon as the film changes
        // but writes the new picture into it only once the picture has been
        // decoded. When it had not been -- which is every film that was not
        // already on a shelf the viewer had just scrolled past -- the slot it
        // faded to still held the *previous* film's backdrop, at full
        // opacity, for as long as the decode took. Opening a film showed the
        // one opened before it. The poster and the logo had the same shape:
        // set only on a cache hit, so left over otherwise.
        //
        // Emptied here, where the film changes, rather than guarded in the
        // painter: there is exactly one moment when the screen stops being
        // about one title and starts being about another, and this is it.
        if let Some(window) = self.window.upgrade() {
            let blank = slint::Image::default();
            window.set_detail_art_a(blank.clone());
            window.set_detail_art_b(blank.clone());
            window.set_detail_poster(blank.clone());
            window.set_detail_logo(blank.clone());
            window.set_detail_art_frosted(blank);
            window.set_detail_entered(false);
        }
        self.detail_entering = true;
        self.open(Route::Detail);
        spawn_detail_load(self.epoch, kind, id);
    }

    fn act_on_detail(&mut self, intent: Intent) {
        match intent {
            Intent::Move(dx, dy) => {
                let moved = match self.detail.as_mut() {
                    Some(detail) => detail.step(dx, dy),
                    None => false,
                };
                if moved {
                    self.paint();
                }
            }
            Intent::Select => self.choose_on_detail(),
            Intent::Dismiss => {
                // Back closes the filter's list before it does anything else:
                // one press, one step.
                if self
                    .detail
                    .as_mut()
                    .is_some_and(detail::Detail::close_filter)
                {
                    self.paint();
                    return;
                }
                // Out of an episode's sources is back to the episodes, on the
                // one that was opened.
                if self
                    .detail
                    .as_mut()
                    .is_some_and(detail::Detail::back_to_episodes)
                {
                    self.paint();
                    return;
                }
                // Otherwise Back leaves the title, from wherever the remote is
                // on it: the buttons are reached with Left.
                self.back();
            }
            _ => {}
        }
    }

    fn choose_on_detail(&mut self) {
        let Some(detail) = self.detail.as_mut() else {
            return;
        };

        // On an episode, Ok turns the column over to its sources, asked for by
        // the episode's own id.
        if detail.pane == detail::Pane::Episodes {
            if detail.on_seasons {
                return;
            }
            // The row's watched button: this episode, watched or not.
            if detail.on_mark {
                let Some(video) = detail.focused_episode().map(|v| v.id.clone()) else {
                    return;
                };
                let body = serde_json::json!({
                    "type": detail.kind,
                    "id": detail.id,
                    "videoId": video,
                    "watched": !detail.episode_watched(&video),
                    "name": detail.meta.name,
                    "poster": detail.meta.poster,
                });
                spawn_account("watched", detail.id.clone(), body);
                return;
            }
            if let Some(episode) = detail.choose_episode() {
                let (kind, id) = (detail.kind.clone(), detail.id.clone());
                spawn_sources(
                    self.epoch,
                    detail.panel,
                    kind,
                    id,
                    Some(episode),
                    0,
                    std::time::Instant::now(),
                );
                self.paint();
            }
            return;
        }

        // In the source column, Ok is "play this one". The reference plays on
        // the click rather than selecting and waiting for a second decision,
        // and a viewer who has just read a release name does not want to be
        // told to now press the other button.
        if detail.pane == detail::Pane::Sources {
            if detail.filter_open {
                if detail.choose_provider() {
                    self.paint();
                }
                return;
            }
            if detail.on_filter {
                if detail.open_filter() {
                    self.paint();
                }
                return;
            }
            if detail.choose_source().is_some() {
                self.analyse();
                self.play_here();
                self.paint();
            }
            return;
        }

        // The record's buttons. A film is played by choosing where it comes
        // from, which is Ok in the column.
        let change = |detail: &detail::Detail| {
            serde_json::json!({
                "type": detail.kind,
                "id": detail.id,
                "name": detail.meta.name,
                "poster": detail.meta.poster,
            })
        };
        match detail.focused_action() {
            Some(detail::Action::Trailer) => self.trailer(),
            Some(detail::Action::Library) if detail.watch.is_some() => {
                let mut body = change(detail);
                body["inLibrary"] = serde_json::json!(!detail.in_library());
                spawn_account("library", detail.id.clone(), body);
            }
            Some(detail::Action::Watched) if detail.watch.is_some() => {
                let mut body = change(detail);
                body["watched"] = serde_json::json!(!detail.watched());
                spawn_account("watched", detail.id.clone(), body);
            }
            _ => {}
        }
    }

    fn detail_loaded(&mut self, epoch: u64, answer: Result<DetailAnswer, String>) {
        if epoch != self.epoch {
            return;
        }
        let Some(detail) = self.detail.as_mut() else {
            return;
        };

        match answer {
            Ok(DetailAnswer::Library(envelope)) => detail.take_library(*envelope),
            Ok(DetailAnswer::Meta(meta)) => detail.take_meta(*meta),
            Ok(DetailAnswer::Sources {
                episode,
                panel,
                listing,
                raw,
                again,
                started,
            }) => {
                // An episode's sources arriving after the viewer went on to
                // another episode, or left this one and opened it again, are
                // not this column's.
                if episode != detail.episode || panel != detail.panel {
                    return;
                }
                // Addons still loading are asked again, as Stremio waits on
                // each addon rather than on the slowest: for as long as any is
                // loading, within the interface's bound.
                let owed = sources_owed(&listing.loading, started.elapsed());
                // When the column changes, and how far it has come: the
                // opening's sources against stremio-web's, read off the
                // journal (ms since the discovery's first ask; the frame
                // that draws it follows within one refresh).
                eprintln!(
                    "mediabox-tv.detail sources {} {} {} at {} ms, {} loading",
                    detail.kind,
                    episode.as_deref().unwrap_or(&detail.id),
                    listing.streams.len(),
                    started.elapsed().as_millis(),
                    listing.loading.len()
                );
                if owed {
                    spawn_sources(
                        self.epoch,
                        panel,
                        detail.kind.clone(),
                        detail.id.clone(),
                        episode.clone(),
                        again + 1,
                        started,
                    );
                } else if !listing.loading.is_empty() {
                    eprintln!(
                        "mediabox-tv.detail sources still loading after {} s: {}",
                        SOURCE_BUDGET.as_secs(),
                        listing.loading.join(", ")
                    );
                }
                let changed = if !detail.sources_answered {
                    detail.sources_answered = true;
                    detail.take_streams(*listing, raw);
                    true
                } else {
                    detail.take_late_streams(*listing, raw)
                };
                // The loading line stops with the last addon, or with the
                // interface's bound.
                detail.pending &= owed;
                if !changed {
                    // The source the buttons are about is the same one: its
                    // plan stands.
                    self.paint();
                    return;
                }
            }
            Ok(DetailAnswer::NoSources {
                episode,
                panel,
                why,
                again,
                started,
            }) => {
                if episode != detail.episode || panel != detail.panel {
                    return;
                }
                // A failed ask -- the control plane restarting, a socket
                // refused -- is not the end of the discovery: the same one is
                // asked again for as long as its budget lasts. A list already
                // shown is not taken down meanwhile.
                let retry = started.elapsed() + SOURCE_RETRY_AFTER < SOURCE_BUDGET;
                if retry {
                    eprintln!("mediabox-tv.detail sources unavailable, asking again: {why}");
                    spawn_sources_after(
                        SOURCE_RETRY_AFTER,
                        self.epoch,
                        panel,
                        detail.kind.clone(),
                        detail.id.clone(),
                        episode,
                        again + 1,
                        started,
                    );
                }
                if retry {
                    self.paint();
                    return;
                }
                if !detail.sources_failed_for_good(&why) {
                    eprintln!("mediabox-tv.detail later sources unavailable: {why}");
                }
            }
            Ok(DetailAnswer::Watch(watch)) => detail.take_watch(*watch),
            // The record did not come. The seed stays on the panel, which is
            // the point of having one.
            Err(why) => {
                eprintln!("mediabox-tv.detail record unavailable: {why}");
                // The page stands on what the catalogue said rather than
                // on its placeholder for good.
                detail.record_loaded = true;
            }
        }

        self.analyse();
        self.paint();
    }

    /// The account's word on a title after a change to it: the page, if it is
    /// that title's, shows it at once.
    fn title_changed(&mut self, id: String, answer: Result<model::TitleState, String>) {
        match answer {
            Ok(state) => {
                if let Some(detail) = self.detail.as_mut().filter(|d| d.id == id) {
                    detail.take_watch(state);
                    if self.route() == Route::Detail {
                        self.paint();
                    }
                }
            }
            Err(why) => {
                eprintln!("mediabox-tv.account change refused: {why}");
                if self.route() == Route::Detail {
                    self.say(format!("Stremio hesabına yazılamadı — {why}"));
                    self.paint();
                }
            }
        }
    }

    /// Asks the account again how the page's title stands, after watching some
    /// of it: the episode that was playing may be watched now, and "Devam Et"
    /// may point at the next one.
    fn refresh_watch(&mut self) {
        let Some(detail) = self.detail.as_ref() else {
            return;
        };
        let (epoch, kind, id) = (self.epoch, detail.kind.clone(), detail.id.clone());
        detached("mediabox-tv-detail-watch", async move {
            // After the closing write, which is on its way on another thread.
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let client = rpc::Client::new(socket_path());
            if let Ok(watch) = client.watch_state(&kind, &id).await {
                let _ = slint::invoke_from_event_loop(move || {
                    with_app(|app| app.detail_loaded(epoch, Ok(DetailAnswer::Watch(Box::new(watch)))));
                });
            }
        });
    }

    /// Asks the media core what it would do with the chosen source.
    fn analyse(&mut self) {
        let Some(detail) = self.detail.as_ref() else {
            return;
        };
        let Some(source) = detail.selected_source() else {
            return;
        };
        if !source.parsed.playable {
            return;
        }
        spawn_plan(self.epoch, source.parsed.url.clone(), source.raw.clone());
    }

    fn planned(&mut self, epoch: u64, plan: Option<model::Plan>) {
        if epoch != self.epoch {
            return;
        }
        if let Some(detail) = self.detail.as_mut() {
            detail.plan = plan;
            self.paint();
        }
    }

    /// Starts the film chosen on the page here, in this interface's own
    /// player -- after asking where from, when the account left it part-way.
    fn play_here(&mut self) {
        let Some(detail) = self.detail.as_ref() else {
            return;
        };
        if !detail.selected_source().is_some_and(|source| source.parsed.playable) {
            return;
        }
        let video = detail.episode.clone();
        let left_at = detail.resume_seconds(video.as_deref().unwrap_or(&detail.id));
        // "Yarıda kalan film", from the catalogue's settings: asked, or
        // decided there once and for all.
        match self.prefs.resume.start(left_at) {
            Some(start) => self.choose_player(start),
            None => self.open_sheet(Sheet::resume(left_at)),
        }
    }

    /// Where the film starts is decided; which player it opens in is
    /// "Varsayılan oynatıcı" -- asked when it says to ask, and this
    /// interface's own whenever Kodi is not there to be chosen.
    fn choose_player(&mut self, start: u64) {
        use prefs::PlayerChoice;
        match self.prefs.player {
            PlayerChoice::Kodi if self.kodi_installed() => self.start_on_kodi(start),
            PlayerChoice::Ask if self.kodi_installed() => self.open_sheet(Sheet::player(start)),
            _ => self.start_here(start),
        }
    }

    /// Whether Kodi is on this box, as the launcher last heard. Unknown --
    /// the first answer not in yet -- is taken as there: the daemon refuses
    /// in words if it is not.
    fn kodi_installed(&self) -> bool {
        self.display
            .as_ref()
            .is_none_or(|display| display.applications.iter().any(|app| app.id == "kodi" && app.installed))
    }

    /// Opens the source chosen on the page in Kodi, from `start` seconds.
    ///
    /// The control plane resolves it and hands Kodi the television in one
    /// call, stopping this process on the way, so everything this interface
    /// needs to come back to -- the page, under the catalogue -- is written
    /// down first, exactly as a handover from our own player does it.
    fn start_on_kodi(&mut self, start: u64) {
        if self.handing_over {
            return;
        }
        let Some(detail) = self.detail.as_ref() else {
            return;
        };
        let Some(source) = detail.selected_source().filter(|source| source.parsed.playable) else {
            return;
        };
        let (url, raw) = (source.parsed.url.clone(), source.raw.clone());
        let watch = serde_json::json!({
            "type": detail.kind,
            "id": detail.id,
            "videoId": detail.episode,
            "name": detail.meta.name,
            "poster": detail.meta.poster,
        });
        mark_kodi_return(&detail.kind, &detail.id);
        self.handing_over = true;
        self.remember();
        self.store.flush();
        if let Some(window) = self.window.upgrade() {
            window.set_detail_note("Kodi'de açılıyor…".into());
        }
        self.say("Kodi'de açılıyor…".into());
        spawn_play_on_kodi(url, raw, start, watch);
    }

    /// Kodi did not take the film, in the control plane's own words; the
    /// television is still this interface's.
    fn kodi_refused(&mut self, why: String) {
        self.handing_over = false;
        let _ = std::fs::remove_file(kodi_return_file());
        if let Some(window) = self.window.upgrade() {
            window.set_detail_note("".into());
        }
        self.say(format!("Kodi'de açılamadı — {why}"));
        self.paint();
    }

    /// Starts the film here, from `start` seconds.
    ///
    /// Nothing is handed over: the decoder puts its frames on the video port's
    /// second window and this process keeps DRM master and keeps drawing
    /// underneath. Back stops it and the catalogue is still where it was.
    fn start_here(&mut self, start: u64) {
        let Some(detail) = self.detail.as_ref() else {
            return;
        };
        let Some(source) = detail.selected_source() else {
            return;
        };
        if !source.parsed.playable {
            return;
        }

        let url = source.parsed.url.clone();
        let raw = source.raw.clone();
        // Everything read off the detail screen, before anything borrows self
        // mutably: the film's name and its length go to the player with it.
        let name = detail.meta.name.clone();
        let runtime = detail.runtime_seconds();
        // Where it starts was the viewer's answer (`play_here`).
        let video = detail.episode.clone();
        // Where it got to and how it ended are the control plane's to tell
        // the account; it is told whose film this is.
        let watch = serde_json::json!({
            "type": detail.kind,
            "id": detail.id,
            "videoId": video,
            "name": detail.meta.name,
            "poster": detail.meta.poster,
        });

        // An episode is named with its series, the way it is spoken of.
        self.now.title = match detail.episode_heading() {
            heading if heading.is_empty() => detail.meta.name.clone(),
            heading => format!("{} · {heading}", detail.meta.name),
        };
        self.now.artwork = detail.meta.poster.clone();
        self.now.backdrop = detail.meta.background.clone();
        self.now.logo = detail.meta.logo.clone().filter(|url| !url.is_empty());
        // Same reason as the detail screen's four slots: `paint_now_playing`
        // writes the picture only when it is already decoded, so without this
        // the film that is starting is announced over the last film's still.
        if let Some(window) = self.window.upgrade() {
            window.set_np_art(slint::Image::default());
            window.set_np_logo(slint::Image::default());
        }
        self.now.set_technical(detail.technical_pairs());

        self.remember();
        self.store.flush();
        let opening = next_opening();
        self.here = Some(Playing {
            opening,
            grace: if start > 0 {
                FIRST_FRAME_GRACE_RESUMED
            } else {
                FIRST_FRAME_GRACE
            },
            ..Playing::new()
        });
        self.now.film = true;
        self.now.forget_film();
        // Between here and the first frame there is nothing on the panel: the
        // decoder has to open the source, and on a torrent behind a debrid
        // that is seconds, not milliseconds. The screen used to be the film's
        // name over a black rectangle with a progress bar at 0:00, which is
        // indistinguishable from a player that has failed. Cleared by
        // `watch_the_film` the moment a frame actually lands.
        self.now.note = "Video yükleniyor…".into();
        self.now.focus = 0;
        self.now.row = screens::now_playing::Row::Bar;
        self.now.close_menu();

        if let Some(window) = self.window.upgrade() {
            window.set_detail_note("Oynatılıyor…".into());
        }
        let panel = self.detail.as_ref().map_or(0, |detail| detail.panel);
        spawn_play_here(url, raw, name, runtime, start, watch, opening, panel);
        // The film covers the panel — the video window sits above the primary —
        // so the screen behind it is the one a remote should already be on when
        // it comes back.
        self.open(Route::NowPlaying);
    }

    // ------------------------------------------------------- live television

    fn open_live(&mut self) {
        let mut live = screens::live::Live::new();
        live.favorites = self.live_kept.favorites.iter().copied().collect();
        live.recent = self.live_kept.recent.clone();
        live.problem = Some("Kanallar okunuyor…".into());
        self.live = Some(live);
        self.live_asked = Some(Instant::now());
        // The receiver's link with the channels: on entry the screen says at
        // once that there is no receiver, or that it is on too slow a link.
        self.live_receiver_asked = Some(Instant::now());
        self.live_receiver_lost = false;
        self.open(Route::Live);
        spawn_live_channels();
        spawn_live_receiver();
    }

    /// A channel whose pictures stopped after it had shown is not left frozen
    /// on its last one: that is a picture of the past on a screen that says
    /// live. While the receiver waited for its USB link to come back (up to
    /// 20 s) or sent nothing under a lock (10 s), the panel held the last
    /// frame with nothing said (2026-11-01). After the chosen tolerance's
    /// stall (`LiveSignalTolerance::stall`, 1 s at `Low`) without a new
    /// frame the picture is taken off and the receiver's state said; the
    /// next frame brings it back.
    fn watch_live_flow(&mut self) {
        let Some(playing) = self.here.as_ref() else {
            return;
        };
        if !playing.live || !playing.seen {
            return;
        }
        let stalled = live_stalled(platform::video_arrived(), std::time::Instant::now(), self.live_tolerance().stall());
        let state = self.live_receiver_state.clone();
        let Some(live) = self.live.as_mut() else {
            return;
        };
        if !live_stall_changes(stalled, live.stalled, live.signal_pending()) {
            return;
        }
        live.stalled = stalled;
        if stalled {
            eprintln!("mediabox-tv.live pictures stopped (receiver {state:?}); the picture is taken off");
            if !live.receiver_speaks() {
                live.problem = Some(live_stall_words(state.as_deref()).to_string());
            }
        } else {
            eprintln!("mediabox-tv.live pictures again");
            if !live.receiver_speaks() {
                live.problem = None;
            }
        }
        self.paint();
    }

    /// The signal's loss shown (`Some(true)`) or its end shown (`Some(false)`):
    /// the black's words, and a paint.
    fn live_signal_shown(&mut self, shown: Option<bool>) {
        let (Some(lost), Some(live)) = (shown, self.live.as_mut()) else { return };
        live.problem = if lost { live.current_channel().map(screens::live::no_signal) } else { None };
        eprintln!("mediabox-tv.live signal {}", if lost { "lost" } else { "back" });
        self.paint();
    }

    /// The signal-loss tolerance the daemon keeps; today's (`Low`) before it
    /// has answered.
    fn live_tolerance(&self) -> mediabox_core::LiveSignalTolerance {
        self.status
            .as_ref()
            .and_then(|status| status.pointer("/live_receiver/signal_tolerance"))
            .and_then(|tolerance| tolerance.as_str())
            .and_then(mediabox_core::LiveSignalTolerance::from_arg)
            .unwrap_or_default()
    }

    /// The receiver's link (`mediabox_core::usblink`), asked every second
    /// while live television is open. Unusable, the screen says why and no
    /// channel is opened on it; usable again after that, the channel the
    /// viewer was on opens again by itself -- while its screen is still
    /// open (Back has closed it), nothing is opening, and the setup is not
    /// in use. Before this a failed channel stayed failed: the receiver
    /// plugged back in at 19:26 on 2026-11-01, nothing was asked of it until
    /// a channel was chosen by hand two minutes later.
    fn live_receiver_arrived(&mut self, usable: bool, problem: Option<String>) {
        let Some(live) = self.live.as_mut() else {
            return;
        };
        if !usable {
            // A channel opening (or playing) ends by itself on its own
            // receiver's word; until it has, its banner stays.
            if self.here.is_none() {
                if live.problem != problem {
                    live.problem = problem;
                    self.paint();
                }
                if !self.live_receiver_lost {
                    eprintln!("mediabox-tv.live waiting for the receiver");
                }
                self.live_receiver_lost = true;
            }
            return;
        }
        if !std::mem::take(&mut self.live_receiver_lost) {
            return;
        }
        if self.here.is_some() || live.layer == screens::live::Layer::Setup {
            live.problem = None;
            self.paint();
            return;
        }
        let Some(sid) = live.current.or(self.live_kept.last).filter(|sid| live.channel(*sid).is_some()) else {
            live.problem = None;
            self.paint();
            return;
        };
        eprintln!("mediabox-tv.live the receiver is back; channel {sid} opened again");
        live.tuning(sid, Instant::now());
        self.tune_live(sid);
    }

    fn live_channels_arrived(
        &mut self,
        channels: Vec<mediabox_core::LiveChannel>,
        tkgs: Option<(usize, usize, i64, bool)>,
        setup: Option<(bool, bool, bool, bool, Option<u8>)>,
    ) {
        let Some(live) = self.live.as_mut() else {
            return;
        };
        if let Some((channel_count, transponders, updated, hd_first)) = tkgs {
            live.tkgs.channels = channel_count;
            live.tkgs.transponders = transponders;
            live.tkgs.updated = Some(updated);
            live.tkgs.hd_first = hd_first;
        }
        let scanning = setup.is_some_and(|s| s.3);
        if let Some((off, categories_hidden, hd_first, _, diseqc_port)) = setup {
            live.tkgs.diseqc_port = diseqc_port;
            live.tkgs.off = off;
            live.tkgs.categories_hidden = categories_hidden;
            live.tkgs.hd_first = hd_first;
        }
        let first = !live.loaded;
        live.set_channels(channels);
        if live.channels.is_empty() {
            // Nothing to watch yet: live television opens on the channel
            // setup, as the reference opens on its inputs' setup.
            live.problem = None;
            if live.layer != screens::live::Layer::Setup {
                live.open_setup();
            }
            self.paint();
            return;
        }
        if live.problem.as_deref() == Some("Kanallar okunuyor…") || live.current.is_none() {
            live.problem = None;
        }
        spawn_live_guide();
        // A search running (started elsewhere): the setup shows it, and
        // nothing is tuned that would take its receiver.
        if first && scanning {
            live.open_setup();
            self.paint();
            return;
        }
        // Not on a receiver known to be unusable: the screen says so, and the
        // channel opens once it is (`live_receiver_arrived`).
        if first
            && live.current.is_none()
            && !self.live_receiver_lost
            && let Some(sid) = live.starting_channel(self.live_kept.last)
        {
            live.tuning(sid, Instant::now());
            self.tune_live(sid);
            return;
        }
        self.paint();
    }

    fn live_guide_arrived(&mut self, guide: std::collections::BTreeMap<u16, Vec<mediabox_core::LiveEvent>>) {
        if let Some(live) = self.live.as_mut() {
            live.guide = guide;
            self.paint();
        }
    }

    /// Ask the control plane for channel `sid`. The live state has moved to
    /// it already (`Live::tuning`): the banner says it while it opens.
    fn tune_live(&mut self, sid: u16) {
        let Some(live) = self.live.as_ref() else {
            return;
        };
        let Some(channel) = live.channel(sid).cloned() else {
            return;
        };
        let recent = live.recent.clone();
        let opening = next_opening();
        // The channel before keeps playing until the control plane replaces
        // it: one request, which stops it and waits for its receiver.
        self.here = Some(Playing {
            opening,
            live: true,
            previous_on_plane: platform::video_showing(),
            ..Playing::new()
        });
        self.now.film = false;
        self.left_film = None;
        self.live_kept.last = Some(sid);
        self.live_kept.recent = recent;
        write_live_kept(self.live_kept.clone());
        eprintln!("mediabox-tv.live tune {} {} opening={opening}", channel.number, channel.name);
        self.live_tuned = Some(sid);
        spawn_live_play(channel, opening);
        self.paint();
    }

    fn live_refused(&mut self, opening: u64, why: String) {
        if opening_answer(self.here.as_ref(), opening) != OpeningAnswer::Ours {
            return;
        }
        self.here = None;
        if let Some(live) = self.live.as_mut() {
            live.problem = Some(why);
        }
        self.paint();
    }

    fn act_on_live(&mut self, action: InputAction) {
        let Some(live) = self.live.as_mut() else {
            return;
        };
        let effect = live.key(action, Instant::now(), screens::live::utc_now());
        let zapping = live.zap.is_some();
        self.live_effect(effect);
        // The held zap's tune when the presses stop, not at the next tick.
        if zapping {
            slint::Timer::single_shot(screens::live::ZAP_SETTLE, || with_app(|app| app.tick_live()));
        }
    }

    fn tick_live(&mut self) {
        let Some(live) = self.live.as_mut() else {
            // Live television left while the scan form measured: the
            // receiver is put back all the same.
            self.end_live_signal();
            return;
        };
        let effect = live.tick(Instant::now());
        self.live_effect(effect);
        // A loss the receiver still reports is shown when it has lasted the
        // tolerance, whether or not a status comes at that moment.
        if self.here.as_ref().is_some_and(|playing| playing.live)
            && self.live.as_ref().is_some_and(screens::live::Live::signal_pending)
        {
            let tolerance = self.live_tolerance();
            let shown = self.live.as_mut().and_then(|live| live.settle_signal(tolerance, Instant::now()));
            self.live_signal_shown(shown);
        }
        self.watch_live_flow();
        if self.live_monitor && self.live_monitor_painted.is_none_or(|at| at.elapsed() >= Duration::from_millis(500)) {
            self.live_reports.read();
            self.paint();
        }
        if self.live_receiver_asked.is_none_or(|at| at.elapsed() >= LIVE_RECEIVER_REFRESH) {
            self.live_receiver_asked = Some(Instant::now());
            spawn_live_receiver();
        }
        // What the receiver learns of the multiplex reaches the control
        // plane's store as it arrives; the screen asks for it now and then.
        if self.live_asked.is_none_or(|at| at.elapsed() >= LIVE_REFRESH) {
            self.live_asked = Some(Instant::now());
            spawn_live_channels();
        }
        let scanning = self.live.as_ref().is_some_and(|live| {
            live.tkgs.updating || (live.layer == screens::live::Layer::Setup && live.setup.stage == screens::live::SetupStage::Menu)
        });
        if scanning && self.live_setup_asked.is_none_or(|at| at.elapsed() >= LIVE_SETUP_REFRESH) {
            self.live_setup_asked = Some(Instant::now());
            spawn_live_setup_progress();
        }
        // The manual scan form shows the signal of the carrier typed, as
        // Sony's Manual Tuning does; leaving it puts the receiver back.
        // Only while the form is on the screen: Home leaves it open under
        // another route.
        let shown = self.route() == Route::Live;
        let form = self.live.as_ref().filter(|live| {
            shown && live.layer == screens::live::Layer::Setup && live.setup.stage == screens::live::SetupStage::Manual
        }).map(|live| live.setup.manual.source());
        match form {
            Some(Some(source)) => {
                // Another carrier: the last one's reading is not its own,
                // whenever this one's is asked for.
                if self.live_signal_of.as_ref() != Some(&source) {
                    self.live_signal_of = Some(source.clone());
                    if self.live.as_mut().is_some_and(|live| live.setup.signal.take().is_some()) {
                        self.paint();
                    }
                }
                if self.live_signal_asked.is_none_or(|at| at.elapsed() >= LIVE_SIGNAL_REFRESH) {
                    self.live_signal_asked = Some(Instant::now());
                    spawn_live_signal(Some(source));
                }
            }
            // No carrier the form can name (a number typed half way, or none):
            // the last one's reading is not left up.
            Some(None) | None => self.end_live_signal(),
        }
    }

    /// The scan form's signal reading ended, once.
    fn end_live_signal(&mut self) {
        if self.live_signal_of.take().is_none() {
            return;
        }
        if let Some(live) = self.live.as_mut() {
            live.setup.signal = None;
        }
        spawn_live_signal(None);
        self.paint();
    }

    fn live_effect(&mut self, effect: screens::live::Effect) {
        use screens::live::Effect;
        match effect {
            Effect::Nothing => {}
            Effect::Paint => self.paint(),
            // The channel already playing or opening, chosen again (its
            // number, the guide, the list): the overlays are gone and the
            // picture goes on, or keeps coming, as on a television; it is
            // not opened a second time.
            Effect::Tune(sid)
                if self.here.as_ref().is_some_and(|playing| playing.live)
                    && self.live.as_ref().is_some_and(|live| live.problem.is_none() && live.current == Some(sid))
                    && self.live_tuned == Some(sid) =>
            {
                self.paint();
            }
            Effect::Tune(sid) => self.tune_live(sid),
            Effect::Exit => self.leave_live(),
            Effect::Audio(id) => {
                spawn_here(HereCommand::Audio(id));
                spawn_here_status();
            }
            Effect::Subtitle(id) => {
                spawn_here(HereCommand::Subtitle(id));
                spawn_here_status();
            }
            Effect::Favorites => {
                if let Some(live) = self.live.as_ref() {
                    self.live_kept.favorites = live.favorites.iter().copied().collect();
                    write_live_kept(self.live_kept.clone());
                }
                self.paint();
            }
            Effect::TkgsUpdate => {
                spawn_live_tkgs_update();
                self.paint();
            }
            Effect::TkgsCancel => spawn_live_tkgs_cancel(),
            Effect::TkgsOrdering(hd_first) => {
                spawn_live_setting(screens::live::SetupRow::Ordering, "live_tkgs_ordering_set", "hd_first", hd_first);
                self.paint();
            }
            Effect::TkgsMode(off) => {
                spawn_live_setting(screens::live::SetupRow::TkgsMode, "live_tkgs_mode_set", "off", off);
                self.paint();
            }
            Effect::TkgsCategories(shown) => {
                spawn_live_setting(screens::live::SetupRow::Categories, "live_tkgs_categories_set", "shown", shown);
                self.paint();
            }
            Effect::Diseqc { port, before } => {
                detached("mediabox-tv-live-setting", async move {
                    let client = rpc::Client::new(socket_path());
                    if let Err(error) = client.call(serde_json::json!({"command": "live_diseqc_set", "port": port})).await {
                        eprintln!("mediabox-tv.live live_diseqc_set failed: {error}");
                        live_setting_refused(screens::live::SetupRow::Diseqc, screens::live::Refused::Port(before), error.to_string());
                    }
                    // The list's answer puts the setting kept back on the screen.
                    spawn_live_channels();
                });
                self.paint();
            }
            Effect::ChannelsClear => {
                detached("mediabox-tv-live-clear", async move {
                    let client = rpc::Client::new(socket_path());
                    let result = client
                        .call(serde_json::json!({"command": "live_channels_clear"}))
                        .await
                        .map(|answer| answer.get("removed").and_then(Value::as_u64).unwrap_or(0))
                        .map_err(|error| error.to_string());
                    let _ = slint::invoke_from_event_loop(move || with_app(|app| app.live_cleared(result)));
                });
                self.paint();
            }
            Effect::Scan { source, add_only, free_only, scrambled_only, keep } => {
                spawn_live_scan(source, add_only, free_only, scrambled_only, keep);
                self.paint();
            }
        }
    }

    fn live_tkgs_finished(&mut self, result: Result<TkgsResult, String>) {
        let Some(live) = self.live.as_mut() else { return };
        live.tkgs.updating = false;
        match &result {
            Ok(found) => {
                live.tkgs.channels = found.channels;
                live.tkgs.transponders = found.transponders;
                live.tkgs.updated = Some(found.updated);
                live.tkgs.error = None;
                spawn_live_channels();
            }
            Err(error) => live.tkgs.error = Some(error.clone()),
        }
        live.tkgs_finished(result.map(|found| (found.television, found.radio, found.title)));
        self.paint();
    }

    fn live_scan_finished(&mut self, result: Result<(usize, usize, Option<u16>), String>) {
        let Some(live) = self.live.as_mut() else { return };
        live.tkgs.updating = false;
        match &result {
            Ok(_) => {
                live.tkgs.error = None;
                spawn_live_channels();
            }
            Err(error) => live.tkgs.error = Some(error.clone()),
        }
        live.scan_finished(result);
        self.paint();
    }

    fn live_signal_arrived(&mut self, of: &mediabox_core::LiveSource, reading: (bool, Option<u64>, Option<f64>)) {
        // A late answer to a reading since ended, or of the carrier before
        // this one, is not put up.
        if self.live_signal_of.as_ref() != Some(of) {
            return;
        }
        let Some(live) = self.live.as_mut() else { return };
        if live.layer == screens::live::Layer::Setup
            && live.setup.stage == screens::live::SetupStage::Manual
            // The form may have moved on since the last tick.
            && live.setup.manual.source().as_ref() == Some(of)
        {
            live.setup.signal = Some(reading);
            self.paint();
        }
    }

    fn live_setup_progressed(&mut self, progress: Value) {
        let Some(live) = self.live.as_mut() else { return };
        let number = |key: &str| progress.get(key).and_then(Value::as_u64).unwrap_or(0);
        let running = progress.get("running").and_then(Value::as_bool).unwrap_or(false);
        live.setup_progress(screens::live::Run {
            scan: progress.get("scan").and_then(Value::as_bool).unwrap_or(false),
            reading: progress.get("reading").and_then(Value::as_bool).unwrap_or(false),
            sections: number("sections"),
            expected: number("expected"),
            found: number("found"),
            locked: progress.get("locked").and_then(Value::as_bool).unwrap_or(false),
            strength_pct: progress.get("strength_pct").and_then(Value::as_u64),
            // -100 is the demodulator's word for no reading.
            snr_db: progress.get("snr_db").and_then(Value::as_f64).filter(|snr| *snr > -50.0),
            carrier: number("carrier"),
            carriers: number("carriers"),
            frequency_khz: number("frequency_khz"),
            added: number("added"),
            found_total: number("found_total"),
            kinds: [number("television_total"), number("radio_total"), number("data_total")],
        }, running);
        self.paint();
    }

    /// Take channel `sid`, already playing, as this interface's own live
    /// television: the film screen it was adopted into goes, the Canlı TV
    /// screen comes up on that channel.
    fn adopt_live(&mut self, sid: u16, film: Option<u64>) {
        eprintln!("mediabox-tv.live adopted channel {sid} this interface did not start");
        if self.route() == Route::NowPlaying {
            self.stack.pop();
        }
        self.now.film = false;
        if self.live.is_none() {
            self.open_live();
        } else if self.route() != Route::Live {
            self.open(Route::Live);
        }
        if let Some(live) = self.live.as_mut() {
            live.current = Some(sid);
            // Adopted, the channel is judged by its own receiver statuses,
            // under the tolerance kept, as one tuned here is; a loss shown
            // before gives the banner back its own time.
            if live.display_no_signal {
                live.signal_back(Instant::now());
            }
            live.forget_signal();
            live.problem = live.receiver_gone.then(|| screens::live::RECEIVER_GONE.to_string());
        }
        self.live_tuned = Some(sid);
        if let Some(playing) = self.here.as_mut() {
            playing.live = true;
            playing.film = film;
        }
        self.paint();
    }

    /// Out of live television: the channel is stopped, and the screen under
    /// it -- the home screen -- is what is on the panel.
    /// The channel list deleted: the channel on goes with it, and what was
    /// kept of the channels (last, recent, favourites).
    fn live_cleared(&mut self, result: Result<u64, String>) {
        let Some(live) = self.live.as_mut() else { return };
        if result.is_ok() {
            if self.here.take().is_some() {
                spawn_here(HereCommand::Stop);
            }
            self.live_tuned = None;
            live.current = None;
            live.previous = None;
            live.recent.clear();
            live.favorites.clear();
            live.problem = None;
            self.live_kept = LiveKept::default();
            write_live_kept(self.live_kept.clone());
        }
        live.setup.cleared = Some(result.map_err(|error| error.rsplit(": ").next().unwrap_or(&error).trim_end_matches('.').to_string()));
        spawn_live_channels();
        self.paint();
    }

    fn leave_live(&mut self) {
        if self.here.take().is_some() {
            spawn_here(HereCommand::Stop);
        }
        self.live = None;
        self.live_tuned = None;
        self.live_reopened = None;
        self.left_film = Some(Instant::now());
        self.now.film = false;
        self.now.state = None;
        if self.route() == Route::Live {
            self.back();
        } else {
            self.paint();
        }
    }

    fn controls_open(&self) -> bool {
        self.here
            .as_ref()
            .and_then(|playing| playing.controls_until)
            .is_some_and(|until| until > std::time::Instant::now())
    }

    fn open_controls(&mut self) {
        let Some(playing) = self.here.as_mut() else {
            return;
        };
        playing.controls_until = Some(std::time::Instant::now() + CONTROLS_LINGER);
        self.paint();
    }

    fn close_controls(&mut self) {
        let Some(playing) = self.here.as_mut() else {
            return;
        };
        playing.controls_until = None;
        // The next key on a bare film starts on the bar, so Left and Right
        // there move the film, as they do on every television.
        self.now.row = screens::now_playing::Row::Bar;
        self.paint();
    }

    /// Where the scrub says to send the film, now, if anywhere.
    fn send_scrub(&mut self) {
        if let Some(seconds) = self.now.scrub_to_send(std::time::Instant::now()) {
            self.transport(Transport::SeekTo(seconds));
        }
    }

    /// Where the film has got to, as the player itself answers it.
    fn film_moved(&mut self, status: Value) {
        if self.here.is_none() {
            return;
        }
        self.live_receiver_state = status.pointer("/live/receiver/state").and_then(Value::as_str).map(str::to_string);
        // Which film this is, and how the last one ended, are the control
        // plane's to say. A film this interface adopted learns its number
        // here; one it started learned it from the answer to starting it.
        let current = status.get("film").and_then(Value::as_u64);
        // A live channel this interface did not start -- the web interface or
        // mediaboxctl opened it -- is live television, not a film: it gets
        // the Canlı TV screen and its keys, not the film's controls.
        if let Some(sid) = status.get("live_service").and_then(Value::as_u64).and_then(|sid| u16::try_from(sid).ok())
            && self.here.as_ref().is_some_and(|playing| playing.adopted && !playing.live)
        {
            self.adopt_live(sid, current);
            return;
        }
        let mut learned = false;
        if let Some(playing) = self.here.as_mut()
            && playing.film.is_none()
            && current.is_some()
            && !playing.live
        {
            playing.film = current;
            learned = playing.adopted;
        }
        // An adopted film's page goes under the player the moment the film
        // is known, so Back from it lands where it would have had the film
        // been started here: on the film, not on the home screen.
        if learned && let Some(item) = page_of_film(&status) {
            self.put_page_under_film(&item);
        }
        let film = self.here.as_ref().and_then(|playing| playing.film);
        // A live channel that is putting pictures out has not stopped,
        // whatever the end of the player before it says: that end can come
        // after the channel is back (measured 2026-10-24: the player
        // restarted, the channel played again, and the old player's end
        // then wrote "Yayın durdu." over the picture).
        let live_playing = self.here.as_ref().is_some_and(|playing| playing.live)
            && status.get("picture").and_then(Value::as_bool) == Some(true)
            && status.get("live_service").and_then(Value::as_u64) == self.live_tuned.map(u64::from);
        if let Some(finished) = ending_of(&status, film).filter(|_| !live_playing) {
            self.film_finished(&finished);
            return;
        }
        if current.is_none() || current != film {
            // Between films: nothing to draw from this answer.
            return;
        }
        // A channel opened in the running player has its first picture when
        // the player says it puts pictures out on that channel -- read from
        // every status for as long as it takes, not decided once when the
        // channel was asked for. Measured 2026-10-24: asked during "no
        // signal", the answer said no picture, nothing asked again, and the
        // channel that then played was given up on after 30 s.
        if let Some(playing) = self.here.as_mut()
            && playing.live
            && playing.continued
            && !playing.seen
            && status.get("picture").and_then(Value::as_bool) == Some(true)
            && status.get("live_service").and_then(Value::as_u64) == self.live_tuned.map(u64::from)
            && platform::video_visible()
        {
            eprintln!("mediabox-tv.live first frame {} ms after the key (status)", playing.asked.elapsed().as_millis());
            playing.seen = true;
            self.now.note = String::new();
            if let Some(live) = self.live.as_mut() {
                live.picture_arrived(Instant::now());
                if !live.receiver_speaks() {
                    live.problem = None;
                }
            }
            self.paint();
        }
        // The receiver lost the carrier (the dish's cable out) and is locking
        // again: once that has lasted the chosen tolerance the picture goes
        // black with the reference's words over it, and both go when the
        // stream is back. The channel stays tuned. The receiver's state is
        // taken as it is; only what is shown waits.
        // A status naming another service is the channel before's (the
        // receiver names the new one as soon as it is asked for it): it says
        // nothing of this one, and is left out.
        let about_this = live_status_is_about(&status, self.live_tuned);
        if about_this && self.here.as_ref().is_some_and(|playing| playing.live) {
            let state = status.pointer("/live/receiver/state").and_then(Value::as_str);
            let lost = state == Some("no_signal");
            let tolerance = self.live_tolerance();
            // The device before its signal: gone, it is said at once and
            // nothing of the signal is read until it is back.
            if let Some(live) = self.live.as_mut()
                && let Some(gone) = receiver_device_gone(state)
                && let Some(gone) = live.receiver_presence(gone, Instant::now())
            {
                live.problem = if gone {
                    Some(screens::live::RECEIVER_GONE.to_string())
                } else if live.stalled {
                    Some(live_stall_words(state).to_string())
                } else {
                    None
                };
                eprintln!("mediabox-tv.live receiver {} (state {state:?})", if gone { "gone" } else { "back" });
                self.paint();
            }
            if let Some(live) = self.live.as_mut().filter(|live| !live.receiver_gone) {
                let was = live.receiver_no_signal;
                let shown = live.receiver_signal(lost, tolerance, Instant::now());
                if lost != was && shown.is_none() {
                    eprintln!("mediabox-tv.live receiver signal {} ({tolerance:?}: not shown)", if lost { "lost" } else { "back" });
                }
                self.live_signal_shown(shown);
            }
        }
        // A live channel the receiver finds encrypted will never show a
        // picture: said at once, not after the wait for a first frame.
        let live_seen = self
            .here
            .as_ref()
            .is_some_and(|playing| playing.live && !playing.seen && !playing.scrambled);
        if live_seen
            && status
                .pointer("/live/receiver/selection")
                .is_some_and(screens::live::scrambled)
        {
            // Said at once, and the channel left tuned: stopping it would
            // stop the receiver, and the next channel would start cold.
            eprintln!("mediabox-tv.live the channel is scrambled");
            if let Some(playing) = self.here.as_mut() {
                playing.scrambled = true;
            }
            if let Some(live) = self.live.as_mut() {
                live.problem = Some(screens::live::SCRAMBLED.to_string());
            }
            self.paint();
            return;
        }
        let pill = self.now.pill.clone();
        self.now.take_here(&status);
        if self.controls_open() || self.now.pill != pill {
            self.paint();
        }
    }

    /// Put `item`'s page under the player, unless it is already there.
    ///
    /// Read off the stack, not off `self.detail`: a page kept from an earlier
    /// session can name the same film while nothing of it is under the player.
    fn put_page_under_film(&mut self, item: &state::Item) {
        if self.route() != Route::NowPlaying {
            return;
        }
        let there = self.stack.below() == Some(Route::Detail)
            && self.detail.as_ref().is_some_and(|detail| detail.id == item.id);
        if there {
            return;
        }
        eprintln!("mediabox-tv.play put the page of {} {} under the adopted film", item.kind, item.id);
        self.stack.pop();
        self.open_detail_for(item);
        self.open(Route::NowPlaying);
    }

    /// The subtitle line's own clock, going while a subtitle is on and only
    /// then: ten times a second is most of what wakes an interface at rest.
    ///
    /// The player draws nothing over the film -- its frames go straight to
    /// the video plane -- so this interface asks for the line on screen and
    /// draws it. A tenth of a second is the whole of the error this adds to
    /// a line's timing.
    fn watch_captions(&mut self) {
        let wanted = self.captions_wanted();
        if wanted == self.caption_timer.running() {
            return;
        }
        if wanted {
            self.caption_timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), || {
                with_app(|app| app.poll_caption());
            });
        } else {
            self.caption_timer.stop();
        }
        self.poll_caption();
    }

    fn captions_wanted(&self) -> bool {
        self.here.as_ref().is_some_and(|playing| playing.seen) && self.now.subtitle_on()
    }

    /// Ask for the subtitle line on screen, if a subtitle is on and no
    /// answer is outstanding; clear it when none is.
    fn poll_caption(&mut self) {
        if !self.captions_wanted() {
            if !self.caption.is_empty() {
                self.caption.clear();
                if let Some(window) = self.window.upgrade() {
                    window.set_np_caption("".into());
                }
            }
            return;
        }
        if CAPTION_ASKING.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        // Which film, or channel, the line is asked of.
        let asked = self.here.as_ref().map(|playing| playing.asked);
        detached("mediabox-tv-caption", async move {
            let client = rpc::Client::new(socket_path());
            let answer = client.subtitle_text_here().await;
            CAPTION_ASKING.store(false, std::sync::atomic::Ordering::SeqCst);
            let Ok(answer) = answer else { return };
            // The styled line when the control plane gives it; an older one
            // gives only the plain text, which is the same line unstyled.
            let text = answer
                .get("ass")
                .and_then(Value::as_str)
                .or_else(|| answer.get("text").and_then(Value::as_str))
                .unwrap_or_default()
                .to_string();
            let _ = slint::invoke_from_event_loop(move || {
                with_app(|app| app.caption_came(asked, text));
            });
        });
    }

    /// The line asked of the film `asked` names. Late, it may be the film
    /// before this one's, or one asked for before the subtitle was turned
    /// off, which nothing would take away again.
    fn caption_came(&mut self, asked: Option<std::time::Instant>, text: String) {
        if self.captions_wanted() && self.here.as_ref().map(|playing| playing.asked) == asked {
            self.show_caption(text);
        }
    }

    /// A picture subtitle (PGS) is drawn as the player drew it, where it
    /// falls on the film; see `platform::picture_subtitle`.
    fn show_picture_caption(&mut self) {
        let Some(window) = self.window.upgrade() else { return };
        match platform::picture_subtitle() {
            Some((image, at)) => {
                window.set_np_picture_caption(image);
                window.set_np_picture_caption_x(at.x);
                window.set_np_picture_caption_y(at.y);
                window.set_np_picture_caption_w(at.width);
                window.set_np_picture_caption_h(at.height);
                window.set_np_picture_caption_on(true);
            }
            None => {
                window.set_np_picture_caption_on(false);
                window.set_np_picture_caption(slint::Image::default());
            }
        }
    }

    fn show_caption(&mut self, text: String) {
        // Compared as it came: the same words in another style are another
        // line to draw.
        if text == self.caption {
            return;
        }
        self.caption = text;
        let lines = caption_lines(&self.caption);
        if let Some(window) = self.window.upgrade() {
            let plain = lines
                .iter()
                .map(|line| line.iter().map(|run| run.text.as_str()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n");
            window.set_np_caption(plain.into());
            window.set_np_caption_lines(slint::ModelRc::new(slint::VecModel::from(
                lines
                    .into_iter()
                    .map(|line| CaptionLine {
                        runs: slint::ModelRc::new(slint::VecModel::from(
                            line.into_iter()
                                .map(|run| CaptionRun { text: run.text.into(), italic: run.italic, bold: run.bold })
                                .collect::<Vec<_>>(),
                        )),
                    })
                    .collect::<Vec<_>>(),
            )));
        }
    }

    /// Whether the film this interface started is still on the panel.
    ///
    /// Called four times a second. It asks the control plane where the film
    /// is and whether it has ended -- which is the control plane's to decide,
    /// not a dark plane's (`mediaboxd_rs::playback`). What it decides itself
    /// is only what the control plane cannot see: a source that never put a
    /// picture up, and a control plane that has stopped answering.
    fn watch_the_film(&mut self) {
        // A film this interface did not start is still a film on this
        // interface's plane: the web interface can open one, and a viewer in
        // front of the television should be able to pause it without being
        // told which device asked for it.
        if self.here.is_none() {
            let just_left = self.left_film.is_some_and(|at| at.elapsed() < LEFT_FILM_QUIET);
            // A player whose every frame the display refuses has shown
            // nothing, and is followed all the same: it is told it cannot be
            // shown below, rather than left playing sound over the menu.
            let refused = crate::video::refusal().is_some();
            let stopping = STOPS_WAITING.load(std::sync::atomic::Ordering::SeqCst) > 0;
            if self.handing_over || just_left || stopping || !(platform::video_showing() || refused) {
                return;
            }
            // Pictures on the plane under Canlı TV: a channel the control plane
            // opened without this screen (a player restarted, the web
            // interface) -- or one that came back after this screen gave up
            // on it. Taken as live television, by its status (film_moved ->
            // adopt_live), never with the film's controls over it. Before,
            // with Canlı TV open nothing was adopted, and "Yayın durdu." stayed
            // over a channel that played (measured 2026-10-24).
            if self.live.is_some() {
                eprintln!("mediabox-tv.live pictures on the plane this screen is not following");
                self.here = Some(Playing { seen: true, adopted: true, ..Playing::new() });
                self.now.film = false;
                spawn_here_status();
                return;
            }
            eprintln!("mediabox-tv.play adopted a film this interface did not start");
            self.here = Some(Playing {
                seen: true,
                adopted: true,
                ..Playing::new()
            });
            // An adopted film is still this interface's own player, and it
            // carries the same row as one this interface started.
            self.now.film = true;
            if self.route() != Route::NowPlaying {
                self.open(Route::NowPlaying);
            }
            self.paint();
        }

        // A film whose every frame the display refuses -- before its first
        // picture or after it, the last one frozen on the plane -- is not
        // waited on: its sound would play over a picture that never comes.
        // Not live television, nor a player adopted under Canlı TV whose
        // kind its first status has not said yet (`Playing::new` is a film
        // until then; a status names the film, `film_moved`, or makes it
        // live, `adopt_live`): the daemon would refuse to stop it, and the
        // film's words would be over a channel.
        let undecided = self.live.is_some()
            && self
                .here
                .as_ref()
                .is_some_and(|playing| playing.adopted && !playing.live && playing.film.is_none());
        if self.here.as_ref().is_some_and(|playing| !playing.live)
            && !undecided
            && let Some((pid, why)) = crate::video::refusal_of()
        {
            eprintln!("mediabox-tv.play here gave up: the display refuses player {pid}'s frames: {why}");
            crate::video::clear_refused();
            // That player's film only: one started since is not stopped by
            // this, nor is live television (`Request::MediaStopHereIf`).
            spawn_here(HereCommand::StopPlayer(pid));
            self.leave_film(Some(format!(
                "Bu kaynağın görüntüsü ekranda gösterilemiyor: {why}. Başka bir kaynak seçin."
            )));
            return;
        }
        let Some(playing) = self.here.as_mut() else {
            return;
        };
        // Seen, not only committed: a real flip, and the plane holding the
        // frame opaque under the interface (`platform::video_visible`).
        let mut showing = platform::video_visible();
        if playing.continued {
            showing = playing.seen;
        } else if playing.previous_on_plane {
            if showing {
                showing = false;
            } else {
                playing.previous_on_plane = false;
            }
        }
        if playing.scrambled {
            // Polled still, so its answers keep coming; never given up on.
            if playing.polled.is_none_or(|last| last.elapsed() >= POSITION_INTERVAL) {
                playing.polled = Some(std::time::Instant::now());
                spawn_here_status();
            }
            return;
        }
        // Where the film is, and whether it has ended, are the control
        // plane's to answer, and it is asked for as long as there is a film.
        let due = playing
            .polled
            .is_none_or(|last| last.elapsed() >= POSITION_INTERVAL);
        if due {
            playing.polled = Some(std::time::Instant::now());
            spawn_here_status();
        }

        if showing {
            playing.dark_since = None;
            // The frame that ends the wait. Noticed on the edge, because the
            // note belongs to the player from here on and repainting on every
            // tick would be a frame's work for nothing.
            let first = !playing.seen;
            playing.seen = true;
            if first && playing.live {
                eprintln!("mediabox-tv.live first frame {} ms after the key", playing.asked.elapsed().as_millis());
                if let Some(live) = self.live.as_mut() {
                    live.picture_arrived(Instant::now());
                }
            }
            if first {
                self.now.note = String::new();
                // The picture is back: what was said over the black goes.
                if playing.live
                    && let Some(live) = self.live.as_mut()
                    && !live.receiver_speaks()
                {
                    live.problem = None;
                }
                self.paint();
            }
            if self.now.pill_expired() {
                self.paint();
            }
            // A panel that is down holds the row up with it: the reference's
            // controls do not time out from under an open menu.
            if self.now.menu == screens::now_playing::Menu::None
                && self
                    .here
                    .as_ref()
                    .and_then(|playing| playing.controls_until)
                    .is_some_and(|until| until <= std::time::Instant::now())
            {
                self.close_controls();
            }
            return;
        }
        if !playing.seen {
            // A live channel is never given up on by a clock: black with its
            // banner while it opens, the receiver's own words when it has
            // none ("Sinyal Yok"), as a television does (Sony BRAVIA: every
            // message is the middleware's signal state, never a timeout).
            // The channel stays tuned until it plays or another is chosen.
            // The source has given its picture and the display is being set for
            // it: that is no fault of the source's, and has its own ends with
            // its own words (`platform::film_held_back`). The time it takes is
            // not counted.
            if platform::film_held_back() {
                playing.held_until = Some(std::time::Instant::now());
            }
            let waited = playing.held_until.unwrap_or(playing.asked).elapsed();
            if playing.live || waited < playing.grace {
                return;
            }
            eprintln!("mediabox-tv.play here gave up: no frame in {:?}", playing.grace);
            spawn_here(HereCommand::Stop);
            self.leave_film(Some("Kaynak açılamadı: görüntü gelmedi. Başka bir kaynak seçin.".to_string()));
            return;
        }
        // A dark plane after a picture is not an ending: the control plane
        // says how the film ended, and the answer comes with the position.
        // Only a control plane that says nothing at all for this long is
        // left behind -- the picture is gone and the remote must work.
        let dark = *playing.dark_since.get_or_insert_with(std::time::Instant::now);
        if dark.elapsed() >= DARK_WITHOUT_AN_ANSWER {
            eprintln!("mediabox-tv.play the plane is dark and the control plane has not said why");
            self.leave_film(Some("Oynatıcıdan yanıt alınamadı.".to_string()));
        }
    }

    /// The control plane has decided how the film ended. Stopped and ended
    /// close the player; a failure closes it too, and says so, with where
    /// the film was kept.
    fn film_finished(&mut self, finished: &Value) {
        let outcome = finished.get("outcome").and_then(Value::as_str).unwrap_or("stopped");
        eprintln!("mediabox-tv.play finished: {finished}");
        // A channel that stops has no place to keep: what the receiver said
        // is what is shown, over the black, and the channel keys still work.
        if self.live.is_some() {
            // The receiver's or the player's own reason (the USB link went,
            // the service is not in the multiplex, the picture cannot be
            // decoded) is said.
            if let Some(why) = finished.get("message").and_then(Value::as_str).filter(|why| !why.is_empty()) {
                self.leave_film(Some(why.to_string()));
                return;
            }
            let current = self.live.as_ref().and_then(|live| live.current);
            match outcome {
                // A player that failed with nothing to say is not news to the
                // viewer: the channel is opened again, black and banner, as
                // any other change -- once. Failing again on the same channel
                // within the minute, it is said, and the next key is the
                // viewer's.
                "failed" => {
                    let again = current.is_some_and(|sid| {
                        self.live_reopened.is_some_and(|(last, at)| last == sid && at.elapsed() < LIVE_REOPEN_ONCE)
                    });
                    if again || current.is_none() {
                        eprintln!("mediabox-tv.live the player ended again without a reason; channel {current:?} left");
                        self.leave_film(Some("Oynatıcı durdu.".to_string()));
                        return;
                    }
                    eprintln!("mediabox-tv.live the player ended without a reason; channel {current:?} opened again");
                    self.here = None;
                    if let Some(sid) = current {
                        self.live_reopened = Some((sid, Instant::now()));
                        if let Some(live) = self.live.as_mut() {
                            live.tuning(sid, Instant::now());
                        }
                        self.tune_live(sid);
                    }
                }
                // Stopped from elsewhere (the web interface, mediaboxctl):
                // what happened is said, and nothing is opened again.
                "stopped" => self.leave_film(Some("Yayın durduruldu.".to_string())),
                // A recording read to its end.
                _ => self.leave_film(Some("Yayın sona erdi.".to_string())),
            }
            return;
        }
        let notice = (outcome == "failed").then(|| {
            let why = finished
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Oynatma kesildi.");
            format!("{why} Kaldığınız yer kaydedildi.")
        });
        self.leave_film(notice);
    }

    /// The film on our own player is over -- stopped, refused, or given up
    /// on -- and the viewer is back on the page it was started from, told
    /// why when it did not play. Our player has no screen besides the film
    /// and its controls: the now-playing page pushed under it when it
    /// started is taken away with it, never left standing at 0:00.
    fn leave_film(&mut self, notice: Option<String>) {
        // Live television stays open over a channel that went: zapping on
        // is how a viewer leaves a channel that does not play.
        if let Some(live) = self.live.as_mut() {
            self.here = None;
            self.now.film = false;
            // The receiver that said its device was gone has ended: what is
            // known of the device from here is the link's (`live_receiver_arrived`).
            live.receiver_gone = false;
            live.problem = notice;
            self.paint();
            return;
        }
        self.here = None;
        self.refresh_watch();
        self.left_film = Some(Instant::now());
        self.now.film = false;
        self.now.state = None;
        self.now.close_menu();
        self.now.forget_film();
        if self.route() == Route::NowPlaying {
            self.back();
        }
        if let Some(window) = self.window.upgrade() {
            window.set_detail_note("".into());
        }
        // Through `say`, so it goes away by itself and never sits over the
        // next film.
        if let Some(notice) = notice {
            self.say(notice);
        }
        self.paint();
    }

    /// Hands the film playing here to Kodi, where it has got to.
    ///
    /// The position, the clean stop and the start on Kodi are the control
    /// plane's to sequence — it is the one holding the player's socket — so
    /// this asks for the handover as one call rather than stopping the player
    /// from here and hoping the plane is free by the time Kodi wants it.
    ///
    /// What is left behind matters as much: the remote goes back to the film's
    /// page and that is what is written to the session file, so when Kodi is
    /// closed the interface comes back up where the viewer left it rather than
    /// on a now-playing screen with nothing playing.
    fn hand_to_kodi(&mut self) {
        if self.here.is_none() || self.handing_over {
            return;
        }
        self.handing_over = true;
        // Kodi carries on from here, and the control plane goes on telling
        // the account where it has got to.
        self.here = None;
        self.now.film = false;
        self.now.close_menu();
        if self.route() == Route::NowPlaying {
            self.stack.pop();
        }
        self.now.note = "Kodi'ye aktarılıyor…".into();
        self.remember();
        self.store.flush();
        if let Some(detail) = self.detail.as_ref() {
            mark_kodi_return(&detail.kind, &detail.id);
        }
        self.paint();
        spawn_handoff();
    }

    /// The handover did not happen, and the television is still this
    /// interface's. Said where it can be read, and the watcher let go of.
    fn handoff_failed(&mut self, why: String) {
        self.handing_over = false;
        // `say`, not the window: see the note in `watch_the_film`.
        self.say(format!("Kodi'ye aktarılamadı — {why}"));
        self.paint();
    }

    fn trailer(&mut self) {
        let Some(detail) = self.detail.as_ref() else {
            return;
        };
        let Some(id) = detail.meta.trailer.clone().filter(|id| !id.is_empty()) else {
            return;
        };
        let url = format!("https://www.youtube.com/tv#/watch?v={id}");
        spawn_open(url);
    }

    // -------------------------------------------------------- what is playing

    fn act_on_now_playing(&mut self, intent: Intent) {
        use screens::now_playing::{Control, Film, Menu, Row};

        // Back while the film is still opening has the last word, whatever
        // is open over it: the opening is called off at once -- here, and in
        // the control plane, which puts on nothing that answers late. Three
        // presses were needed on 2026-10-17 while a stalled source was
        // waited on: the first closed the controls, as on a playing film.
        if intent == Intent::Dismiss && self.here.as_ref().is_some_and(|playing| !playing.seen) {
            eprintln!("mediabox-tv.play called off by Back before the first frame");
            spawn_here(HereCommand::Stop);
            self.leave_film(None);
            return;
        }

        // A panel down over the film owns every key while it is down.
        if self.now.menu != Menu::None {
            match intent {
                Intent::Move(dx, dy) => {
                    // On the delay, Up and Down are the value: a tenth of a
                    // second a press, the way the reference's own stepper
                    // moves it. Left and Right stay what they are everywhere
                    // else on the panel — the way between its two columns.
                    if self.now.menu_column == 2 && dy != 0 {
                        self.nudge_delay(if dy < 0 { 0.1 } else { -0.1 });
                        return;
                    }
                    // Left and Right on the preferred subtitle language step
                    // through the languages, the way a value is changed.
                    // Right on a setting changes it, as Ok does; Left goes back
                    // to the groups (`step_menu`).
                    if self.now.menu == Menu::Settings && self.now.menu_column == 1 && dx > 0 && dy == 0 {
                        if let Some(row) = self.focused_setting() {
                            self.act_on_setting(&row);
                        }
                        return;
                    }
                    if self.now.step_menu(dx, dy) {
                        self.paint();
                    }
                }
                Intent::Select => self.choose_in_menu(),
                Intent::Dismiss => {
                    // A group's settings go back to the groups first.
                    if !self.now.menu_back() {
                        self.now.close_menu();
                    }
                    self.paint();
                }
                _ => {}
            }
            return;
        }

        match intent {
            Intent::Move(dx, dy) => {
                if self.now.step(dx, dy) {
                    // Left and Right on the bar move the film, not only the
                    // bar: the first press at once, a held key when it lets go.
                    self.send_scrub();
                    self.paint();
                }
            }
            Intent::Select => {
                if self.now.row == Row::Bar {
                    // Ok on the bar goes where the scrub got to. Ok on a bar
                    // nobody has moved is the ordinary thing a remote does to a
                    // film: stop it for a moment, or start it again.
                    match self.now.take_scrub() {
                        Some(seconds) => self.transport(Transport::SeekTo(seconds)),
                        None => self.transport(Transport::PlayPause),
                    }
                    return;
                }
                // Two rows of buttons, for two players. The film this
                // interface is playing carries the reference's own row; Kodi
                // carries the four a remote needs for a player it does not
                // own.
                if self.here.is_some() {
                    match self.now.focused_film() {
                        Film::PlayPause => self.transport(Transport::PlayPause),
                        Film::Restart => self.transport(Transport::SeekTo(0)),
                        Film::Subtitles => self.open_menu(Menu::Subtitles),
                        Film::Audio => self.open_menu(Menu::Audio),
                        Film::Speed => self.open_menu(Menu::Speed),
                        Film::Scale => {
                            let (mode, _) = self.now.next_scale();
                            spawn_here(HereCommand::Scale(mode));
                            self.paint();
                        }
                        Film::Settings => self.open_menu(Menu::Settings),
                        Film::Player => self.open_menu(Menu::Player),
                    }
                    return;
                }
                match self.now.focused() {
                    Control::SeekBack => self.transport(Transport::Seek(-10)),
                    Control::PlayPause => self.transport(Transport::PlayPause),
                    Control::SeekForward => self.transport(Transport::Seek(30)),
                    Control::Stop => self.transport(Transport::Stop),
                }
            }
            Intent::Dismiss => {
                // A film is on the window above this one, so there is no
                // "leave it running and go back": going back is stopping. But
                // Back is also a key, and every key on a bare film brings the
                // controls up first — so the question is whether they were
                // already up when this one was pressed, not whether they are up
                // now, which they always are by the time this runs.
                if self.here.is_some() {
                    // A scrub in progress is what Back is about first: it
                    // abandons the move rather than the film.
                    if self.now.cancel_scrub() {
                        self.paint();
                        return;
                    }
                    // Back takes away what is on the film, one layer a press:
                    // the controls if they are up, and the film itself only
                    // when there is nothing left over it. Every key brings the
                    // controls up, this one included, so the question is
                    // whether they were up when it was pressed.
                    if self.controls_were_open {
                        self.close_controls();
                        return;
                    }
                    // Stopping leaves the film, and leaving it is one step
                    // back already (`leave_film`): to the page it was started
                    // from. A second step here went past that page too -- to
                    // the catalogue, or home.
                    self.transport(Transport::Stop);
                    return;
                }
                // Kodi's film, which this screen only mirrors: one step back.
                self.back()
            }
            _ => {}
        }
    }

    fn audio_status(&self) -> Option<mediabox_core::AudioStatus> {
        serde_json::from_value(self.status.as_ref()?.get("audio")?.clone()).ok()
    }

    /// The daemon's whole status, kept. Its account of the display is one more
    /// in the same order as the others (`follow_output`): older than what has
    /// been heard, the one kept stays.
    fn keep_status(&mut self, mut fresh: Value) {
        if let Some(output) = fresh.get("output")
            && !follow_output(output, true)
            && let Some(kept) = self.status.as_ref().and_then(|status| status.get("output")).cloned()
            && let Some(fresh) = fresh.as_object_mut()
        {
            fresh.insert("output".into(), kept);
        }
        self.status = Some(fresh);
    }

    fn output_status(&self) -> Option<mediabox_core::OutputStatus> {
        serde_json::from_value(self.status.as_ref()?.get("output")?.clone()).ok()
    }

    /// The film's settings rows in the player panel, as the daemon last
    /// described the display and the sound.
    fn player_settings(&self) -> Vec<screens::audio::PlayerRow> {
        // The subtitle language a film starts with leads: it is the setting
        // a viewer comes back to most, and the only one about the film.
        let auto_sync = self.now.subtitle_auto_sync.unwrap_or(true);
        let show_incompatible = self.now.subtitle_show_incompatible.unwrap_or(false);
        let mut rows = vec![
            // Leads the sound group: the language the next film is heard in.
            screens::audio::PlayerRow {
                label: "Tercih edilen ses dili".into(),
                detail: screens::now_playing::preference_name(Some(self.now.audio_language.as_deref().unwrap_or("en"))),
                active: true,
                act: screens::audio::PlayerAct::AudioLanguage,
            },
            screens::audio::PlayerRow {
                label: "Tercih edilen altyazı dili".into(),
                detail: if self.now.subtitle_unset {
                    screens::now_playing::PREFERENCE_UNSET.into()
                } else {
                    screens::now_playing::preference_name(self.now.subtitle_preference.as_deref())
                },
                active: self.now.subtitle_preference.is_some(),
                act: screens::audio::PlayerAct::SubtitleLanguage,
            },
            // Its own setting: which language a film starts with says nothing
            // about whether a fetched subtitle is timed.
            screens::audio::PlayerRow {
                label: "Otomatik eşitleme".into(),
                detail: if auto_sync { "Açık".into() } else { "Kapalı".into() },
                active: auto_sync,
                act: screens::audio::PlayerAct::SubtitleAutoSync,
            },
            // Whether a subtitle shown not to fit the film stays in the menu:
            // off, it offers only what may fit.
            screens::audio::PlayerRow {
                label: "AutoSync uyumsuz altyazıları göster".into(),
                detail: if show_incompatible { "Açık".into() } else { "Kapalı".into() },
                active: show_incompatible,
                act: screens::audio::PlayerAct::SubtitleShowIncompatible,
            },
        ];
        rows.extend(screens::audio::player_panel(self.output_status().as_ref(), self.audio_status().as_ref()));
        rows
    }

    /// The film's settings by group, the way the panel lists them.
    fn player_groups(&self) -> Vec<(screens::audio::PlayerGroup, Vec<screens::audio::PlayerRow>)> {
        screens::audio::grouped(self.player_settings())
    }

    /// The setting the remote is on, inside a group.
    fn focused_setting(&self) -> Option<screens::audio::PlayerRow> {
        self.player_groups()
            .into_iter()
            .nth(self.now.menu_focus)
            .and_then(|(_, rows)| rows.into_iter().nth(self.now.menu_track_focus))
    }

    /// Change one setting, at once, in the film. The panel stays open on it
    /// so the answer can be read where it was asked.
    fn act_on_setting(&mut self, row: &screens::audio::PlayerRow) {
        use screens::audio::PlayerAct;
        match row.act {
            PlayerAct::SubtitleLanguage => self.step_subtitle_preference(1),
            PlayerAct::AudioLanguage => {
                let next = screens::now_playing::next_audio_language(self.now.audio_language.as_deref(), 1);
                self.set_audio_language(next);
            }
            PlayerAct::SubtitleAutoSync => self.toggle_subtitle_auto_sync(),
            PlayerAct::SubtitleShowIncompatible => self.toggle_subtitle_show_incompatible(),
            PlayerAct::RefreshMatching => spawn_output(mediabox_core::Request::OutputContentMatching {
                enabled: !row.active,
            }),
            act => {
                if let Some(audio) = self.audio_status() {
                    let setting = screens::audio::player_choose(&audio, act);
                    spawn_audio(mediabox_core::Request::AudioSet { setting });
                }
            }
        }
    }

    /// Turn "Otomatik eşitleme" over and keep it.
    fn toggle_subtitle_auto_sync(&mut self) {
        let next = !self.now.subtitle_auto_sync.unwrap_or(true);
        self.now.subtitle_auto_sync = Some(next);
        self.keep_subtitle_setting(serde_json::json!({"command": "subtitle_auto_sync_set", "enabled": next}));
        self.open_controls();
        self.paint();
    }

    /// Turn "AutoSync uyumsuz altyazıları göster" over and keep it.
    fn toggle_subtitle_show_incompatible(&mut self) {
        let next = !self.now.subtitle_show_incompatible.unwrap_or(false);
        self.now.subtitle_show_incompatible = Some(next);
        self.keep_subtitle_setting(serde_json::json!({"command": "subtitle_show_incompatible_set", "enabled": next}));
        self.open_controls();
        self.paint();
    }

    /// "Tercih edilen ses dili", kept by the control plane for the next film.
    fn set_audio_language(&mut self, language: String) {
        self.now.audio_language = Some(language.clone());
        self.keep_subtitle_setting(serde_json::json!({"command": "audio_language_set", "language": language}));
        self.open_controls();
        self.paint();
    }

    /// Move "Tercih edilen altyazı dili" by `step` and put it into effect.
    fn step_subtitle_preference(&mut self, step: i32) {
        // From nothing chosen the first stop is "Kapalı", which is a choice.
        let next = if self.now.subtitle_unset {
            None
        } else {
            screens::now_playing::next_preference(self.now.subtitle_preference.as_deref(), step)
        };
        self.set_subtitle_preference(next);
    }

    /// One of the settings the control plane keeps for subtitles, chosen.
    fn keep_subtitle_setting(&mut self, request: Value) {
        self.subtitle_generation += 1;
        spawn_subtitle_setting(SubtitleSetting::Keep(request));
    }

    /// "Tercih edilen altyazı dili", kept by the control plane and put into
    /// effect on the film there is one.
    fn set_subtitle_preference(&mut self, language: Option<String>) {
        self.now.subtitle_preference = language.clone();
        self.now.subtitle_unset = false;
        self.keep_subtitle_setting(serde_json::json!({"command": "subtitle_preference_set", "language": language}));
        self.open_controls();
        self.paint();
    }


    fn open_menu(&mut self, menu: screens::now_playing::Menu) {
        self.now.player_groups = self.player_groups().iter().map(|(_, rows)| rows.len()).collect();
        if self.now.open_menu(menu) {
            self.open_controls();
            self.paint();
        }
    }

    /// Ok on a row of the open panel. Every one of them closes it: the
    /// reference applies the choice and gets out of the way.
    ///
    /// Two columns can be chosen from. A language on the left takes that
    /// language's first track, which is what a viewer who does not care which
    /// English track it is means by pressing it; a row on the right takes that
    /// exact one.
    fn choose_in_menu(&mut self) {
        fn track_is_on(tracks: &[screens::now_playing::Track], key: &str) -> bool {
            tracks.iter().any(|track| track.key == key && track.selected)
        }
        use screens::now_playing::{Menu, SPEEDS};
        let focus = self.now.menu_focus;
        match self.now.menu {
            Menu::Subtitles | Menu::Audio => {
                let subtitles = self.now.menu == Menu::Subtitles;
                // Ok on the subtitle delay puts the automatic timing back,
                // over whatever was set by hand, and stays on the panel so
                // the value can be read where it was asked.
                if subtitles && self.now.menu_column == 2 {
                    spawn_here(HereCommand::SubtitleAutoSync);
                    return;
                }
                // The subtitle panel's first row is "off" and belongs to no
                // language.
                if subtitles && self.now.menu_column == 0 && focus == 0 {
                    for track in self.now.subtitles.iter_mut() {
                        track.selected = false;
                    }
                    let unified = self.now.subtitles.iter().any(|track| !track.key.is_empty());
                    spawn_here(if unified {
                        HereCommand::SubtitleChoose("off".into())
                    } else {
                        HereCommand::Subtitle(-1)
                    });
                } else {
                    let of_language = self.now.tracks_of_language();
                    let wanted = if self.now.menu_column == 1 {
                        of_language.get(self.now.menu_track_focus).copied()
                    } else if subtitles {
                        // Ok on a language takes its first that the viewer
                        // need not choose by name; with only those, the
                        // focus goes to its rows, to choose one there.
                        let free = of_language.iter().copied().find(|&at| {
                            self.now.subtitles.get(at).is_some_and(|track| !track.viewer_only)
                        });
                        if free.is_none() && !of_language.is_empty() {
                            self.now.menu_column = 1;
                            self.now.menu_track_focus = 0;
                            self.paint();
                            return;
                        }
                        free
                    } else {
                        of_language.first().copied()
                    };
                    let Some(index) = wanted else {
                        return;
                    };
                    let tracks = if subtitles {
                        &mut self.now.subtitles
                    } else {
                        &mut self.now.audio
                    };
                    let Some((id, key, metered, unavailable, viewer_only)) = tracks
                        .get(index)
                        .map(|track| (track.id, track.key.clone(), track.metered, track.unavailable, track.viewer_only))
                    else {
                        return;
                    };
                    // Being downloaded: said, not asked again.
                    let fetching = self.now.fetching.as_ref().is_some_and(|(k, since)| {
                        *k == key && since.elapsed() < screens::now_playing::FETCH_WAIT
                    });
                    if subtitles && fetching && !unavailable {
                        self.now.pill = "Altyazı indiriliyor…".into();
                        self.now.pill_until = Some(std::time::Instant::now() + screens::now_playing::PILL_LINGER);
                        self.paint();
                        return;
                    }
                    // One that cannot be had is not chosen: what is on stays.
                    if subtitles && unavailable {
                        self.now.pill = "Bugünkü indirme hakkı doldu".into();
                        self.now.pill_until = Some(std::time::Instant::now() + screens::now_playing::PILL_LINGER);
                        self.paint();
                        return;
                    }
                    // One that costs a download of the day's quota is asked
                    // about first; nothing changes until the yes.
                    if subtitles && metered && !key.is_empty() {
                        let question = self.now.subtitle_fetch_question(&key);
                        self.now.pending_fetch = Some(key);
                        self.open_sheet(Sheet::confirm(Action::FetchSubtitle, &question));
                        return;
                    }
                    // A kept one of the metered provider's costs nothing, and
                    // is still asked about: it is put on only with a yes.
                    if subtitles && viewer_only && !key.is_empty() {
                        // Already on: nothing to ask, nothing sent.
                        if track_is_on(&self.now.subtitles, &key) {
                            return;
                        }
                        let question = self.now.subtitle_use_question(&key);
                        self.now.pending_fetch = Some(key);
                        self.open_sheet(Sheet::confirm(Action::UseSubtitle, &question));
                        return;
                    }
                    let tracks = if subtitles {
                        &mut self.now.subtitles
                    } else {
                        &mut self.now.audio
                    };
                    for (at, track) in tracks.iter_mut().enumerate() {
                        track.selected = at == index;
                    }
                    // A subtitle is chosen by what it is: a fetched one has no
                    // track number until the control plane has loaded it.
                    spawn_here(if subtitles && !key.is_empty() {
                        HereCommand::SubtitleChoose(key)
                    } else if subtitles {
                        HereCommand::Subtitle(id)
                    } else {
                        HereCommand::Audio(id)
                    });
                }
            }
            Menu::Speed => {
                let value = SPEEDS[focus.min(SPEEDS.len() - 1)];
                self.now.speed = value;
                spawn_here(HereCommand::Speed(value));
            }
            // Each setting applies at once, in the film, and the panel stays
            // open on it so the answer can be read where it was asked.
            // Ok on a group goes into it; on a setting, changes it.
            Menu::Settings => {
                if self.now.menu_column == 0 {
                    if self.now.step_menu(1, 0) {
                        self.paint();
                    }
                    return;
                }
                if let Some(row) = self.focused_setting() {
                    self.act_on_setting(&row);
                }
                return;
            }
            Menu::Player => {
                self.now.close_menu();
                if focus == 1 {
                    self.hand_to_kodi();
                    return;
                }
                self.paint();
                return;
            }
            Menu::None => return,
        }
        // Ok chooses; the subtitle panel stays open on what was chosen, and
        // Back or Esc is what closes it.
        if self.now.menu == screens::now_playing::Menu::Subtitles {
            self.paint();
            return;
        }
        self.now.close_menu();
        self.open_controls();
        self.paint();
    }

    /// One press on the delay beside a panel's list.
    fn nudge_delay(&mut self, by: f64) {
        use screens::now_playing::Menu;
        match self.now.menu {
            Menu::Subtitles => {
                self.now.sub_delay = (self.now.sub_delay + by).clamp(-60.0, 60.0);
                spawn_here(HereCommand::SubtitleDelay(self.now.sub_delay));
            }
            Menu::Audio => {
                self.now.audio_delay = (self.now.audio_delay + by).clamp(-60.0, 60.0);
                spawn_here(HereCommand::AudioDelay(self.now.audio_delay));
            }
            _ => return,
        }
        self.open_controls();
        self.paint();
    }

    /// The transport keys. They belong to whatever is playing, which is Kodi,
    /// so they are forwarded and the screen follows the answer rather than
    /// guessing at it.
    fn transport(&mut self, transport: Transport) {
        // Two players, one set of buttons. Which one a press reaches is decided
        // by which one this interface started, not by asking: a remote pressed
        // while a film is on our own plane must never reach Kodi, which is not
        // running and whose start would take the television.
        if self.here.is_some() {
            match transport {
                Transport::PlayPause => spawn_here(HereCommand::PlayPause),
                Transport::Seek(seconds) => spawn_here(HereCommand::Seek(seconds)),
                Transport::SeekTo(seconds) => {
                    // Drawn immediately rather than when the player answers:
                    // a bar that snaps back to where it was for a moment is
                    // what makes a scrub feel like it did not work.
                    self.now.elapsed_seconds = seconds;
                    spawn_here(HereCommand::SeekTo(seconds));
                }
                Transport::Stop => {
                    // Closed by the viewer: the control plane tells the
                    // account where, which is what "Devam Et" starts from.
                    spawn_here(HereCommand::Stop);
                    self.leave_film(None);
                    return;
                }
                Transport::VolumeUp | Transport::VolumeDown | Transport::Mute => {
                    self.volume_key(transport);
                    return;
                }
            }
            if self.now.active() && self.route() != Route::NowPlaying {
                self.open(Route::NowPlaying);
            }
            return;
        }
        match transport {
            Transport::PlayPause => spawn_kodi(KodiCommand::PlayPause),
            Transport::Stop => spawn_kodi(KodiCommand::Stop),
            Transport::Seek(seconds) => spawn_kodi(KodiCommand::Seek(seconds)),
            // Kodi is asked in the only terms this interface has for it: the
            // distance from where it says it is to where the scrub landed.
            Transport::SeekTo(seconds) => {
                let from = self.now.elapsed_seconds as i64;
                self.now.elapsed_seconds = seconds;
                spawn_kodi(KodiCommand::Seek(seconds as i64 - from));
            }
            // The box's own volume: the player's gain and the softvol the
            // browser and Kodi play through, kept by the daemon.
            Transport::VolumeUp | Transport::VolumeDown | Transport::Mute => {
                self.volume_key(transport);
                return;
            }
        }
        // A transport key pressed anywhere opens the screen it belongs to. It
        // is the one place the position and the state are visible.
        if self.now.active() && self.route() != Route::NowPlaying {
            self.open(Route::NowPlaying);
        }
    }

    // ------------------------------------------------------------- the settings

    fn act_on_settings(&mut self, intent: Intent) {
        match intent {
            Intent::Move(dx, dy) => {
                if self.settings.step(dx, dy) {
                    self.paint();
                }
                if let Some(press) = self.settings.take_audio_press() {
                    self.audio_pressed(press);
                }
            }
            Intent::Select => {
                // A list opened from a card: Ok takes the option under the
                // focus, and the list closes whether or not it changed anything.
                if self.settings.choosing() {
                    match self.settings.choose() {
                        Some(action) => self.run(action),
                        None => self.paint(),
                    }
                    return;
                }
                if self.settings.pane == screens::settings::Pane::Sections {
                    if self.settings.step(1, 0) {
                        self.paint();
                    }
                    return;
                }
                if self.settings.is_cooling() {
                    self.press_cooling();
                    return;
                }
                if self.settings.is_output() {
                    self.press_output();
                    return;
                }
                if self.settings.is_ethernet() {
                    let press = self.settings.ethernet.press();
                    self.ethernet_pressed(press);
                    return;
                }
                if self.settings.is_audio() {
                    let press = self.settings.audio.press();
                    self.audio_pressed(press);
                    return;
                }
                let Some(row) = self.settings.focused() else {
                    return;
                };
                if let Some(page) = row.page {
                    if self.settings.open(page) {
                        self.paint();
                    }
                    return;
                }
                let Some(action) = row.action else {
                    return;
                };
                if action == Action::OpenSubtitlesRemove {
                    // Asked by name, and that name kept for the yes.
                    let name = self
                        .status
                        .as_ref()
                        .and_then(|s| s.pointer("/media/opensubtitles/active"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    if let Some(name) = name {
                        let question = format!("OpenSubtitles.com hesabı {name} kaldırılsın mı?");
                        self.opensubtitles_removing = Some(name);
                        self.open_sheet(Sheet::confirm(action, &question));
                    }
                } else if action.confirms() {
                    self.open_sheet(Sheet::confirm(action, action.question()));
                } else {
                    self.run(action);
                }
            }
            Intent::Dismiss => {
                // Back in the fan editor closes an open cell or the restart
                // question before it leaves the section.
                if self.settings.typing_cooling() && self.settings.cooling.back() {
                    self.paint();
                    return;
                }
                if self.settings.in_output() {
                    if let Some(press) = self.settings.output.back() {
                        self.output_pressed(press);
                        return;
                    }
                }
                if self.settings.is_ethernet() {
                    if let Some(press) = self.settings.ethernet.back() {
                        self.ethernet_pressed(press);
                        return;
                    }
                }
                if self.settings.is_audio() && self.settings.audio.back() {
                    self.paint();
                    return;
                }
                // One level up: a page to its card, a card to the column,
                // and from the column out of the screen.
                if self.settings.back() {
                    self.paint();
                } else {
                    self.back();
                }
            }
            _ => {}
        }
    }

    /// Ok in the fan editor. Editing stays in this process; saving and
    /// resetting are the daemon's. Restarting is asked for from the question
    /// the editor puts up after a save, with "later" under the focus, and that
    /// question is the confirmation.
    fn press_cooling(&mut self) {
        use screens::cooling::Press;
        match self.settings.cooling.press() {
            Press::Nothing => {}
            Press::Changed => self.paint(),
            Press::Save(curve) => {
                self.say("Fan eğrisi kaydediliyor…".into());
                self.fan_pending = true;
                spawn_fan(Some(curve));
            }
            Press::Reset => {
                self.say("Kartın kendi fan eğrisine dönülüyor…".into());
                self.fan_pending = true;
                spawn_fan(None);
            }
            Press::Restart => self.run(Action::Restart),
        }
    }

    /// Ok in the display editor. Choosing stays in this process; a trial,
    /// keeping it and taking it back are the daemon's.
    fn press_output(&mut self) {
        let press = self.settings.output.press();
        self.output_pressed(press);
    }

    fn output_pressed(&mut self, press: screens::output::Press) {
        use screens::output::Press;
        match press {
            Press::Nothing => {}
            Press::Changed => self.paint(),
            Press::Try(resolution, colour) => {
                self.say("Ekran ayarı deneniyor…".into());
                spawn_output(mediabox_core::Request::OutputTry { resolution, colour });
            }
            Press::Keep(trial) => spawn_output(mediabox_core::Request::OutputKeep { trial }),
            Press::Revert(trial) => spawn_output(mediabox_core::Request::OutputRevert { trial }),
        }
    }

    /// A choice on the sound page, or the volume: sent at once, and the
    /// daemon's answer is what the page shows next.
    fn audio_pressed(&mut self, press: screens::audio::Press) {
        use screens::audio::Press;
        match press {
            Press::Nothing => {}
            Press::Changed => self.paint(),
            Press::Set(setting) => spawn_audio(mediabox_core::Request::AudioSet { setting }),
            Press::Step(step) => spawn_audio(mediabox_core::Request::AudioVolume {
                volume: None,
                step: Some(step),
                muted: None,
                toggle_mute: false,
            }),
            Press::ToggleMute => spawn_audio(mediabox_core::Request::AudioVolume {
                volume: None,
                step: None,
                muted: None,
                toggle_mute: true,
            }),
        }
    }

    /// The daemon's account of sound, or its refusal in its own words.
    fn audio_answered(&mut self, answer: Result<Value, String>, announce: bool, ticket: u64) {
        match answer {
            // An answer overtaken by a later request: the level it carries is
            // one the presses after it have already moved on from.
            // It is the one to go back to, though, if those are refused.
            Ok(audio) if ticket != AUDIO_SENT.load(std::sync::atomic::Ordering::SeqCst) => {
                if self.volume_kept.is_some()
                    && let Ok(status) = serde_json::from_value::<mediabox_core::AudioStatus>(audio)
                {
                    self.volume_kept = Some((status.setting.volume, status.setting.muted));
                }
                return;
            }
            Ok(audio) => {
                self.volume_kept = None;
                self.settings.audio.answered();
                if announce && let Ok(status) = serde_json::from_value::<mediabox_core::AudioStatus>(audio.clone()) {
                    let bitstream = status.stream.as_ref().is_some_and(|stream| stream.bitstream);
                    self.show_volume(status.setting.volume, status.setting.muted, bitstream);
                }
                if let Some(status) = self.status.as_mut().and_then(Value::as_object_mut) {
                    status.insert("audio".into(), audio);
                }
            }
            Err(error) => {
                self.settings.audio.refused(error.clone());
                self.say(error);
                // The level moved at the press, before the answer: back to
                // the one kept, unless a later press is still to be answered.
                if ticket == AUDIO_SENT.load(std::sync::atomic::Ordering::SeqCst)
                    && let Some((level, muted)) = self.volume_kept.take()
                {
                    if let Some(setting) =
                        self.status.as_mut().and_then(|status| status.pointer_mut("/audio/setting"))
                    {
                        setting["volume"] = level.into();
                        setting["muted"] = muted.into();
                    }
                    if let Some(osd) = self.volume_osd.as_mut() {
                        (osd.level, osd.muted) = (level, muted);
                        self.paint_volume();
                    }
                }
            }
        }
        self.recompose_settings();
    }

    /// Ok or Back on a wired port's page. Typing stays in this process; a
    /// trial, keeping it and taking it back are the daemon's.
    fn ethernet_pressed(&mut self, press: screens::ethernet::Press) {
        use screens::ethernet::Press;
        self.settings.ethernet.sent(&press);
        match press {
            Press::Nothing => {}
            Press::Changed => self.paint(),
            Press::Try(interface, config) => {
                self.say("Ağ ayarı deneniyor…".into());
                spawn_ethernet(mediabox_core::Request::EthernetTry { interface, config });
            }
            Press::Keep => spawn_ethernet(mediabox_core::Request::EthernetKeep),
            Press::Revert => spawn_ethernet(mediabox_core::Request::EthernetRevert),
        }
    }

    /// The daemon's answer about the wired ports: its whole account, which
    /// replaces the kept one, or a refusal in its own words — said on the page
    /// as well as along the bottom, since it is about what is on the page.
    fn ethernet_answered(&mut self, answer: Result<Value, String>) {
        match answer {
            Ok(ethernet) => {
                if let Some(status) = self.status.as_mut().and_then(Value::as_object_mut) {
                    status.insert("ethernet".into(), ethernet);
                }
            }
            Err(error) => {
                self.settings.ethernet.refused(error.clone());
                self.say(error);
            }
        }
        self.recompose_settings();
    }

    /// Redraws the port's question when its seconds change, and asks the
    /// daemon what happened once they run out: it has taken the address back.
    fn tick_ethernet(&mut self) {
        let now = self.settings.ethernet.countdown();
        if now != self.ethernet_seconds {
            self.ethernet_seconds = now;
            if self.settings.is_ethernet() {
                self.paint();
            }
        }
        if self.settings.ethernet.due_for_status() {
            spawn_ethernet(mediabox_core::Request::EthernetStatus);
        }
    }

    // ------------------------------------------------- the catalogue's settings

    /// "Filmler ve Diziler > Ayarlar", as one of the catalogue's places.
    ///
    /// The subtitle settings are asked of the control plane each time: they
    /// are kept there, and a film's panel may have changed them since. The
    /// display and the sound are the machine poll's, which every screen
    /// reads; asking for the display here would put its setting back on the
    /// wire (`follow_output`), which is not something opening a page should
    /// ever do.
    fn open_media_settings(&mut self) {
        self.media_settings.enter();
        self.open(Route::MediaSettings);
        spawn_subtitle_setting(SubtitleSetting::Read);
        // What the account keeps of its content, read afresh: another
        // device may have changed it.
        spawn_content(None, None);
    }

    /// The subtitle settings the control plane keeps, as it answered once
    /// `answered` of the changes made here were behind it. One made since is
    /// newer than the answer, which is then asked for again, behind it; and
    /// a film's own poll is the authority while one plays.
    fn subtitle_preferences_read(&mut self, answered: u64, status: Value) {
        if self.here.is_some() {
            return;
        }
        if answered != self.subtitle_generation {
            spawn_subtitle_setting(SubtitleSetting::Read);
            return;
        }
        self.now.take_subtitle_preferences(&status);
        if self.route() == Route::MediaSettings {
            self.paint();
        }
    }

    /// The screen's rows and anything else it needs, built from the owners'
    /// last answers.
    fn with_media_context<R>(&self, f: impl FnOnce(&screens::media_settings::Context) -> R) -> R {
        let audio = self.audio_status();
        let output = self.output_status();
        let session = screens::account::Session::from_status(self.status.as_ref());
        let opensubtitles = self.status.as_ref().and_then(|s| s.pointer("/media/opensubtitles")).cloned();
        let plan = state::plan_catalogues(&self.board);
        let picks = spotlight::picks(&plan, &self.ui_prefs.spotlight);
        f(&screens::media_settings::Context {
            prefs: &self.prefs,
            ui: &self.ui_prefs,
            spotlight_value: spotlight::value(&plan, &picks),
            spotlight_many: picks.len() > 1,
            audio: audio.as_ref(),
            output: output.as_ref(),
            subtitle_language: self.now.subtitle_preference.as_deref(),
            subtitle_unset: self.now.subtitle_unset,
            audio_language: self.now.audio_language.as_deref(),
            subtitle_auto_sync: self.now.subtitle_auto_sync,
            subtitle_show_incompatible: self.now.subtitle_show_incompatible,
            opensubtitles: opensubtitles.as_ref(),
            session: &session,
            kodi: self.kodi_installed(),
        })
    }

    fn act_on_media_settings(&mut self, intent: Intent) {
        use screens::media_settings::Step;
        if self.spot_picker.is_some() {
            self.act_on_spot_picker(intent);
            return;
        }
        let category = self.media_settings.current();
        if category == screens::media_settings::Category::Content && self.act_on_content(intent) {
            return;
        }
        let rows = self.with_media_context(|context| screens::media_settings::rows(category, context));
        let step = match intent {
            Intent::Move(dx, dy) => self.media_settings.step(dx, dy, &rows),
            Intent::Select => self.media_settings.select(&rows),
            // The controls back to the path; from the path, the board, as
            // from the catalogue's other places.
            Intent::Dismiss => {
                if !self.media_settings.back() {
                    self.open_tab(Route::Media);
                    return;
                }
                Step::Moved
            }
            _ => Step::Unchanged,
        };
        // A list of the subtitle's look shows the option under the remote in
        // the preview, and what is kept once it closes.
        self.apply_caption_style();
        match step {
            Step::Unchanged => {}
            Step::Moved => self.paint(),
            Step::Change(control) => self.change_media_setting(control),
            Step::Pick(control, index) => self.pick_media_setting(control, index),
            Step::Place(0) => self.open_tab(Route::Media),
            Step::Place(1) => self.open_tab(Route::Discover),
            Step::Place(2) => self.open_tab(Route::Library),
            // This screen's own mark: back onto the path.
            Step::Place(_) => {
                self.media_settings.enter();
                self.paint();
            }
        }
    }

    /// An option taken from a control's list, kept by whoever keeps it.
    fn pick_media_setting(&mut self, control: screens::media_settings::Control, index: usize) {
        use screens::media_settings::{Control, audio_pick, language_pick, prefs_pick};
        if let Some(prefs) = prefs_pick(&self.prefs, control, index) {
            if prefs != self.prefs {
                self.prefs = prefs;
                prefs::write(prefs_file(), prefs);
            }
            self.apply_caption_style();
            self.paint();
            return;
        }
        match control {
            Control::Language => {
                if let Some((code, _)) = prefs::LANGUAGES.get(index) {
                    if self.ui_prefs.language != *code {
                        self.ui_prefs.language = code.to_string();
                        self.apply_language();
                        self.keep_ui_prefs();
                    }
                }
            }
            Control::Zoom => {
                if let Some(scale) = prefs::INTERFACE_SCALES.get(index).copied() {
                    if self.ui_prefs.scale != scale {
                        self.ui_prefs.scale = scale;
                        self.keep_ui_prefs();
                    }
                }
            }
            Control::SubtitleLanguage => {
                let language = language_pick(index);
                // "Kapalı" is always sent: a control plane that does not say
                // whether anything was ever chosen reads as "Kapalı" too.
                if language.is_none() || language != self.now.subtitle_preference {
                    self.set_subtitle_preference(language);
                }
            }
            Control::SubtitleProviders => {
                // Off or on; the account is the one kept under Hesaplar, and
                // stays kept while it is off.
                let account = self
                    .status
                    .as_ref()
                    .and_then(|s| s.pointer("/media/opensubtitles/active"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if index <= 1 {
                    spawn_opensubtitles(
                        mediabox_core::Request::OpenSubtitlesUse { enabled: index == 1, account },
                        if index == 1 { "OpenSubtitles.com açıldı" } else { "OpenSubtitles.com kapatıldı" },
                        None,
                    );
                }
            }
            Control::AudioLanguage => {
                let language = screens::now_playing::PREFERRED_LANGUAGES.get(index).map(|code| code.to_string());
                if let Some(language) = language.filter(|l| Some(l) != self.now.audio_language.as_ref()) {
                    self.set_audio_language(language);
                }
            }
            other => {
                let setting = self.audio_status().and_then(|audio| {
                    audio_pick(&audio, other, index).filter(|setting| *setting != audio.setting)
                });
                if let Some(setting) = setting {
                    spawn_audio(mediabox_core::Request::AudioSet { setting });
                }
            }
        }
        self.paint();
    }

    /// A switch turned over, or an action, by whoever keeps it -- the same
    /// calls the film's own panel makes for the same settings.
    fn change_media_setting(&mut self, control: screens::media_settings::Control) {
        use screens::media_settings::{Control, audio_toggle};
        match control {
            Control::RefreshMatching => {
                let on = self.output_status().is_some_and(|output| output.content_matching);
                spawn_output(mediabox_core::Request::OutputContentMatching { enabled: !on });
            }
            Control::DisplaySync => {
                let on = self.output_status().is_some_and(|output| output.display_sync);
                spawn_output(mediabox_core::Request::OutputDisplaySync { enabled: !on });
            }
            Control::AutoSync => self.toggle_subtitle_auto_sync(),
            Control::ShowIncompatible => self.toggle_subtitle_show_incompatible(),
            Control::Spotlight => {
                self.ui_prefs.spotlight.enabled = !self.ui_prefs.spotlight.enabled;
                self.keep_ui_prefs();
                self.widen_spotlight_rows();
            }
            Control::SpotlightRows => {
                self.ui_prefs.spotlight.show_rows = !self.ui_prefs.spotlight.show_rows;
                self.keep_ui_prefs();
            }
            Control::HideSpoilers => {
                self.ui_prefs.hide_spoilers = !self.ui_prefs.hide_spoilers;
                self.keep_ui_prefs();
            }
            Control::Gamepad => {
                self.ui_prefs.gamepad = !self.ui_prefs.gamepad;
                self.keep_ui_prefs();
            }
            Control::SpotlightCatalogs | Control::SpotlightPreview => self.open_spotlight_picker(),
            Control::SignIn => self.run(Action::OpenAccount),
            Control::SignOut => self.open_sheet(Sheet::confirm(Action::SignOut, Action::SignOut.question())),
            other => {
                let setting = self.audio_status().and_then(|audio| audio_toggle(&audio, other));
                if let Some(setting) = setting {
                    spawn_audio(mediabox_core::Request::AudioSet { setting });
                }
            }
        }
    }

    /// What the spotlight's preview card shows (`PreviewCard`): its first
    /// title's backdrop and logo, how many titles there are, and the chosen
    /// catalogues' names.
    fn spotlight_preview(&mut self) -> MsPreview {
        let plan = state::plan_catalogues(&self.board);
        let picks = spotlight::picks(&plan, &self.ui_prefs.spotlight);
        let slides = spotlight::slides(&plan, &picks, &self.plan_answered());
        let mut preview = MsPreview {
            empty: !plan.is_empty() && picks.is_empty(),
            loaded: !picks.is_empty() && !self.loading,
            count: slides.len() as i32,
            titles: picks.iter().map(|at| plan[*at].title.clone()).collect::<Vec<_>>().join(", ").into(),
            addon: match picks.as_slice() {
                [one] => plan[*one].source.clone().into(),
                _ => "".into(),
            },
            ..Default::default()
        };
        if let Some((row, at)) = slides.first().copied() {
            let item = plan[row].items[at].clone();
            preview.name = item.title.clone().into();
            if let Some(url) = item.background.as_deref() {
                let key = images::Key::new(url, state::BACKDROP_WIDTH);
                self.images.want(&key);
                preview.art = self.images.get(&key).unwrap_or_default();
            }
            if let Some(url) = item.logo.as_deref().filter(|url| !url.is_empty()) {
                let key = images::Key::new(url, LOGO_WIDTH);
                self.images.want(&key);
                preview.logo = self.images.get(&key).unwrap_or_default();
            }
        }
        preview
    }

    /// The board's catalogues as the picker lists them, and which of them
    /// are in force and which are the defaults (places in the list).
    /// `Entry::shelf` is a place in `state::plan_catalogues`.
    fn spot_entries(&self) -> (Vec<screens::spot_picker::Entry>, Vec<usize>, Vec<usize>) {
        let plan = state::plan_catalogues(&self.board);
        let defaults = spotlight::defaults(&plan);
        let entries: Vec<screens::spot_picker::Entry> = plan
            .iter()
            .enumerate()
            .filter_map(|(at, shelf)| {
                spotlight::key(shelf).map(|key| screens::spot_picker::Entry {
                    key,
                    title: shelf.title.clone(),
                    addon: shelf.source.clone(),
                    shelf: at,
                    default: defaults.contains(&at),
                })
            })
            .collect();
        let place = |shelf: usize| entries.iter().position(|entry| entry.shelf == shelf);
        let picks = spotlight::picks(&plan, &self.ui_prefs.spotlight).into_iter().filter_map(place).collect();
        let defaults = defaults.into_iter().filter_map(place).collect();
        (entries, picks, defaults)
    }

    fn open_spotlight_picker(&mut self) {
        let (entries, picks, _) = self.spot_entries();
        self.spot_picker = Some(screens::spot_picker::SpotPicker::open(&entries, picks.len()));
        self.paint();
    }

    /// A press while the picker is open.
    fn act_on_spot_picker(&mut self, intent: Intent) {
        use screens::spot_picker::Act;
        let (entries, picks, defaults) = self.spot_entries();
        let Some(picker) = self.spot_picker.as_mut() else {
            return;
        };
        let act = match intent {
            Intent::Move(dx, dy) => picker.step(dx, dy, &entries, picks.len()),
            Intent::Select => picker.select(&entries, &picks, &defaults),
            Intent::Dismiss => picker.back(),
            _ => Act::Unchanged,
        };
        match act {
            Act::Unchanged => {}
            Act::Moved => self.paint(),
            Act::Close => {
                self.spot_picker = None;
                self.paint();
            }
            Act::Keep(keys) => {
                self.spot_nudge = None;
                self.ui_prefs.spotlight.catalogs = keys;
                let (entries, picks, _) = self.spot_entries();
                if let Some(picker) = self.spot_picker.as_mut() {
                    picker.settle(&entries, picks.len());
                }
                self.media.set_shelves(self.board_shelves());
                self.keep_ui_prefs();
                self.widen_spotlight_rows();
            }
            Act::Nudge(last) => {
                self.spot_nudge = Some((last, Instant::now()));
                self.paint();
                // `NUDGE_DURATION`: the status goes back after 2.4s.
                self.spot_nudge_timer.start(slint::TimerMode::SingleShot, Duration::from_millis(2400), || {
                    with_app(|app| {
                        app.spot_nudge = None;
                        app.paint();
                    })
                });
            }
        }
    }

    /// The picker on the panel.
    fn paint_spot_picker(&mut self, window: &MediaBoxWindow) {
        use screens::spot_picker::Target;
        let Some(picker) = self.spot_picker.clone() else {
            window.set_ms_pk_open(false);
            return;
        };
        let (entries, picks, defaults) = self.spot_entries();
        let plan = state::plan_catalogues(&self.board);
        let target = picker.target(&entries, picks.len());
        let (placed, body_h) = picker.place(&entries);
        let full = picks.len() >= prefs::SPOTLIGHT_MAX;
        let mut focus_y = -1.0;
        let mut items = Vec::with_capacity(placed.len());
        for at in placed {
            if let Some((addon, count)) = at.heading {
                items.push(PkItem {
                    heading: true,
                    addon: addon.into(),
                    count: format!("{count} katalog").into(),
                    y: at.y,
                    ..Default::default()
                });
                continue;
            }
            let Some(index) = at.entry else { continue };
            let entry = &entries[index];
            let shelf = &plan[entry.shelf];
            let first = shelf.items.iter().find(|item| item.background.as_deref().is_some_and(|url| !url.is_empty()));
            let count = shelf
                .items
                .iter()
                .filter(|item| item.background.as_deref().is_some_and(|url| !url.is_empty()))
                .count()
                .min(spotlight::ITEMS);
            let focused = target == Some(Target::Card(index));
            if focused {
                focus_y = at.y;
            }
            let check = picks.iter().position(|pick| *pick == index).map_or(0, |place| place as i32 + 1);
            let mut item = PkItem {
                entry: index as i32,
                x: at.x,
                y: at.y,
                title: entry.title.clone().into(),
                meta: if shelf.items.is_empty() {
                    "".into()
                } else if count > 0 {
                    format!("{count} başlık").into()
                } else {
                    "Poster yok".into()
                },
                name: first.map(|item| item.title.clone()).unwrap_or_default().into(),
                default: entry.default,
                check,
                dimmed: full && check == 0,
                focused,
                ..Default::default()
            };
            if let Some(first) = first {
                if let Some(url) = first.background.as_deref() {
                    let key = images::Key::new(url, state::THUMBNAIL_WIDTH);
                    self.images.want(&key);
                    item.art = self.images.get(&key).unwrap_or_default();
                }
                if let Some(url) = first.logo.as_deref().filter(|url| !url.is_empty()) {
                    let key = images::Key::new(url, LOGO_WIDTH);
                    self.images.want(&key);
                    item.logo = self.images.get(&key).unwrap_or_default();
                }
            }
            items.push(item);
        }
        let picked = format!("{} / {}", picks.len(), prefs::SPOTLIGHT_MAX);
        let status = match self.spot_nudge {
            Some((true, _)) => "Keep at least one catalog".to_string(),
            _ if full => format!("{picked} · Başka bir tane eklemek için birini kaldır"),
            _ => picked,
        };
        window.set_ms_pk_open(true);
        window.set_ms_pk_reset(picks != defaults);
        let (at, at_index) = match target {
            Some(Target::Reset) => ("reset", 0),
            Some(Target::Close) => ("close", 0),
            Some(Target::Search) => ("search", 0),
            Some(Target::Remove(k)) => ("remove", k as i32),
            Some(Target::Card(k)) => ("card", k as i32),
            None => ("", 0),
        };
        window.set_ms_pk_at(if picker.editing { "" } else { at }.into());
        window.set_ms_pk_at_index(at_index);
        window.set_ms_pk_query(picker.query.clone().into());
        window.set_ms_pk_editing(picker.editing);
        window.set_ms_pk_tray(strings(picks.iter().map(|at| entries[*at].title.clone())));
        window.set_ms_pk_status(status.into());
        window.set_ms_pk_nudge(self.spot_nudge.is_some());
        window.set_ms_pk_items(slint::ModelRc::new(slint::VecModel::from(items)));
        window.set_ms_pk_body_h(body_h);
        window.set_ms_pk_focus_y(focus_y);
    }

    /// A game controller's press, as stremio-web reads one: A chooses, B
    /// goes back, the left stick (and the pad) moves, LB and RB step through
    /// the places (`useVerticalNavGamepadNavigation`), and on a film X is
    /// play and pause and the right stick seeks and sets the volume
    /// (`Player.onGamepadSeekAndVol`). Nothing while the setting is off.
    fn gamepad(&mut self, pad: gamepad::Pad) {
        use gamepad::Pad;
        let input = self.cover.pad(pad, Instant::now());
        if self.take_input(input) {
            return;
        }
        if !self.ui_prefs.gamepad || self.opening_takes(matches!(pad, Pad::A | Pad::B), true) {
            return;
        }
        let on_film = self.here.is_some();
        let action = match pad {
            Pad::A => Some(InputAction::Ok),
            Pad::B => Some(InputAction::Back),
            Pad::X if on_film => Some(InputAction::PlayPause),
            Pad::Move(dx, dy) => Some(match (dx, dy) {
                (d, _) if d < 0 => InputAction::Left,
                (d, _) if d > 0 => InputAction::Right,
                (_, d) if d < 0 => InputAction::Up,
                _ => InputAction::Down,
            }),
            Pad::Right(dx, dy) if on_film => Some(match (dx, dy) {
                (d, _) if d < 0 => InputAction::SeekBackward,
                (d, _) if d > 0 => InputAction::SeekForward,
                (_, d) if d < 0 => InputAction::VolumeUp,
                _ => InputAction::VolumeDown,
            }),
            Pad::Lb | Pad::Rb if !on_film && self.sheet.is_none() => {
                // stremio-web's order, less what this catalogue has not:
                // search, board, discover, library, settings.
                const TABS: [Route; 5] =
                    [Route::Search, Route::Media, Route::Discover, Route::Library, Route::MediaSettings];
                if let Some(at) = TABS.iter().position(|tab| *tab == self.route()) {
                    let next = if pad == Pad::Rb { (at + 1).min(TABS.len() - 1) } else { at.saturating_sub(1) };
                    if next != at {
                        self.hide_pointer();
                        if TABS[next] == Route::Search {
                            self.open_tab(Route::Media);
                            self.open_screen(state::Nav::Search);
                        } else {
                            self.open_tab(TABS[next]);
                        }
                    }
                }
                None
            }
            _ => None,
        };
        if let Some(action) = action {
            self.hide_pointer();
            if let Some(action) = self.dispatcher.accept(action, input::Origin::Gamepad) {
                self.act(action);
            }
        }
    }

    /// The interface's strings in the language chosen: its catalogue from the
    /// bundle (build.rs).
    fn apply_language(&self) {
        if let Err(error) = slint::select_bundled_translation(&self.ui_prefs.language) {
            eprintln!("mediabox-tv.language {}: {error:?}", self.ui_prefs.language);
        }
    }

    /// The "Arayüz" settings kept, and in force from the next frame.
    fn keep_ui_prefs(&mut self) {
        prefs::write_interface(interface_prefs_file(), self.ui_prefs.clone());
        self.paint();
    }

    /// "Arayüzü yakınlaştır" on every screen of "Filmler ve Diziler" -- the
    /// film playing from it too, as the reference's zoom is on its whole
    /// page, player and all -- and none anywhere else on the box. Nor on the
    /// account form, which the box's own settings open as well: it is one
    /// keyboard filling nine tenths of the panel's height, and larger than
    /// that its button is off the panel.
    fn apply_zoom(&mut self, window: &MediaBoxWindow) {
        let catalogue = matches!(
            self.route(),
            Route::Media
                | Route::Search
                | Route::Discover
                | Route::Library
                | Route::Detail
                | Route::MediaSettings
                | Route::NowPlaying
        );
        let zoom = if catalogue { prefs::zoom(self.ui_prefs.scale) } else { 1.0 };
        platform::set_zoom(zoom);
        let metrics = window.global::<Metrics>();
        metrics.set_zoom(zoom);
        // The grids are as many across as the viewport the zoom leaves.
        self.discover.columns = metrics.get_grid_columns().max(1) as usize;
        self.library.columns = metrics.get_library_columns().max(1) as usize;
    }

    /// The subtitle's look, as the catalogue's settings keep it, on the one
    /// renderer the film and the preview share.
    fn apply_caption_style(&self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let caption = if self.route() == Route::MediaSettings {
            self.media_settings.caption_preview(&self.prefs)
        } else {
            self.prefs.caption
        };
        let style = window.global::<CaptionStyle>();
        style.set_scale(caption.size.scale());
        style.set_ink(slint::Color::from_argb_encoded(0xff00_0000 | caption.color.rgb()));
        style.set_edge(caption.edge.width());
        let band = caption.background.argb();
        style.set_banded(band >> 24 != 0);
        style.set_band(slint::Color::from_argb_encoded(band));
        style.set_lift(caption.position.lift());
    }

    /// The media core's answer about the content settings: as they are now.
    /// A change to the board's or the search's catalogues makes the board
    /// again, as the account now arranges it.
    /// An answer showing an older state of the settings than the one shown
    /// (`revision`: a read that reached the media core before a change that
    /// was answered first) is not shown; what it says of the change is.
    ///
    /// Two runs of the media core count their revisions apart, and which of
    /// two runs is the later cannot be told from an answer: one from another
    /// run than the one shown is shown, and the settings read again at once
    /// -- a run that is gone answers nothing asked from now on, so what is
    /// shown comes to rest on the one running.
    ///
    /// `asked`: the request's number. The settings are known to be the
    /// running one's only from the answer to a read asked once another
    /// run's had been shown (`content_unsure`), or one asked after it.
    fn content_answered(&mut self, asked: u64, change: Option<screens::content::Change>, answer: Result<Value, String>) {
        use screens::content::{Change, Listing};
        // What was shown when the change was sent, if nothing newer has
        // been shown since.
        let before = if change.is_some() {
            self.content_busy = false;
            self.content_drop_answered = true;
            self.content_before
                .take()
                .filter(|(_, shown)| *shown == (self.content_instance.clone(), self.content_revision))
                .map(|(listing, _)| listing)
        } else {
            None
        };
        match answer {
            Ok(value) => {
                let listing = Listing::parse(&value);
                if listing.synced == Some(false) {
                    // The media core did not keep it.
                    eprintln!("mediabox-tv.content the account did not take the change");
                    self.say("Değişiklik hesaba kaydedilemedi".to_string());
                }
                let same_run = listing.instance == self.content_instance;
                let older = same_run && listing.revision.is_some_and(|revision| revision < self.content_revision);
                if !older {
                    // Shown, and read again until the run that is up has
                    // answered.
                    if !same_run && self.content_instance.is_some() {
                        self.content_unsure = Some(spawn_content(None, None));
                    } else if self.content_unsure.is_some_and(|reread| asked >= reread) {
                        self.content_unsure = None;
                    }
                    self.content_instance = listing.instance.clone();
                    self.content_revision = listing.revision.unwrap_or(0);
                    self.media_settings.set_content(listing.arranging || listing.presets_on);
                    self.content_page.settle(&listing);
                    self.content = Some(listing.clone());
                } else if listing.synced == Some(false) {
                    // Refused, and what is shown may hold it (moved here
                    // ahead of the answer): what was there before it if
                    // nothing has been shown since, else the settings read
                    // again.
                    match before {
                        Some(before) => {
                            self.content_page.settle(&before);
                            self.content = Some(before);
                        }
                        None => {
                            spawn_content(None, None);
                        }
                    }
                }
                let arranged = match &change {
                    Some(Change::Position { key, .. } | Change::Visible { key, .. } | Change::Title { key, .. }) => {
                        key.starts_with("Board|") || key.starts_with("Search|")
                    }
                    _ => false,
                };
                if arranged && listing.synced == Some(true) {
                    spawn_home_reload(self.ui_prefs.spotlight.clone());
                }
            }
            Err(_) if change.is_none() && self.content_unsure.is_some_and(|reread| asked >= reread) => {
                // The read after another run's answer failed: asked again
                // in a moment, until a run answers it.
                // While the settings are open: they are read again on
                // opening anyway.
                slint::Timer::single_shot(std::time::Duration::from_secs(1), || {
                    with_app(|app| {
                        if app.content_unsure.is_some() && app.route() == Route::MediaSettings {
                            app.content_unsure = Some(spawn_content(None, None));
                        }
                    });
                });
            }
            Err(_) => {
                // Not known to be kept: what was there before it, and read
                // again.
                if change.is_some() {
                    self.say("Değişiklik hesaba kaydedilemedi".to_string());
                    if let Some(before) = before {
                        self.content_page.settle(&before);
                        self.content = Some(before);
                    }
                    spawn_content(None, None);
                }
            }
        }
        self.paint();
    }

    /// The remote onto what a pointer is over on "İçerik" (`ms-content`):
    /// a tab (0..), a catalogue's part (100 + its line in view * 10 + the
    /// part), a preset or its "Sil" (1000 + its place * 10 + 0 or 1), "Yeni
    /// Ön Ayar Oluştur" (2000), or a part of the form (3000 + 0 the name, 1
    /// and 2 "Dahil Et" and its check, 3 and 4 "Hariç Tut" and its, 5 and 6
    /// "İptal" and "Oluştur"; 3100 + k and 3200 + k a tag).
    fn content_point(&mut self, index: usize) -> pointer::Aim {
        use screens::content::{Field, Focus, Part};
        let Some(listing) = self.content.clone() else {
            return pointer::Aim::Refused;
        };
        let focus = match index {
            0..=99 => Focus::Tab(index),
            100..=999 => {
                // A line drawn only while one is dragged is not pointed at.
                if self.content_page.drag.is_some() || (index - 100) / 10 >= screens::content::LIST_ROWS {
                    return pointer::Aim::Refused;
                }
                let row = self.content_page.first + (index - 100) / 10;
                let part = match (index - 100) % 10 {
                    0 => Part::Handle,
                    1 => Part::Label,
                    2 => Part::Toggle,
                    3 => Part::Input,
                    4 => Part::Reset,
                    5 => Part::Confirm,
                    _ => return pointer::Aim::Refused,
                };
                Focus::Item(row, part)
            }
            1000..=1999 => Focus::Preset((index - 1000) / 10, (index - 1000) % 10 == 1),
            2000 => Focus::CreateButton,
            3000 => Focus::Form(Field::Name),
            3001 => Focus::Form(Field::IncludeInput),
            3002 => Focus::Form(Field::IncludeAdd),
            3003 => Focus::Form(Field::ExcludeInput),
            3004 => Focus::Form(Field::ExcludeAdd),
            3005 => Focus::Form(Field::Cancel),
            3006 => Focus::Form(Field::Create),
            3100..=3199 => Focus::Form(Field::IncludeTag(index - 3100)),
            3200..=3299 => Focus::Form(Field::ExcludeTag(index - 3200)),
            _ => return pointer::Aim::Refused,
        };
        let before = (self.media_settings.zone, self.content_page.focus);
        if !self.content_page.point(focus, &listing) {
            return pointer::Aim::Refused;
        }
        self.media_settings.enter_page();
        if before == (self.media_settings.zone, self.content_page.focus) {
            pointer::Aim::Here
        } else {
            pointer::Aim::Moved
        }
    }

    /// A catalogue's handle pressed with a pointer, `y` rem under the list's
    /// top: taken up, as dnd-kit's `PointerSensor` takes it.
    fn content_take(&mut self, line: i32, y: f32) {
        let Some(listing) = self.content.clone() else {
            return;
        };
        if self.content_busy || line < 0 {
            return;
        }
        let row = self.content_page.first + line as usize;
        if self.content_page.drag_take(row, y, &listing) {
            self.media_settings.enter_page();
            self.paint();
        }
    }

    /// The arrow, pressed, at `y` rem from the list's top: the line follows.
    fn content_drag(&mut self, y: f32) {
        let Some(count) = self.content_page.drag.as_ref().map(|drag| drag.order.len()) else {
            return;
        };
        let list_h = count.min(screens::content::LIST_ROWS) as f32 * 3.5;
        if self.content_page.drag_move(y, list_h) {
            self.paint();
        }
    }

    /// Let go: the line glides into its place (250ms), and is sent there.
    fn content_put(&mut self) {
        if self.content_page.drag.as_ref().is_none_or(|drag| drag.dropping) {
            return;
        }
        let change = self.content_page.drag_drop();
        self.paint();
        self.content_drop_answered = false;
        self.content_drop_shown = (self.content_instance.clone(), self.content_revision);
        if let Some(change) = change {
            self.content_busy = true;
            self.content_before = self.content.clone().map(|listing| (listing, (self.content_instance.clone(), self.content_revision)));
            spawn_content(Some(change), self.content.as_ref().and_then(|listing| listing.uid.clone()));
        }
        slint::Timer::single_shot(std::time::Duration::from_millis(260), || {
            with_app(|app| app.content_dropped());
        });
    }

    /// In its place: the list takes the new order at once -- each line
    /// already where it is drawn -- and lines glide again from the next paint.
    /// Where the media core has answered meanwhile, its answer is the order
    /// (the move taken, or put back where the account refused it).
    fn content_dropped(&mut self) {
        let Some((key, position)) = self.content_page.drag_end() else {
            return;
        };
        let shown = (self.content_instance.clone(), self.content_revision);
        if !self.content_drop_answered
            && shown == self.content_drop_shown
            && let Some(listing) = self.content.as_mut()
        {
            listing.move_key(&key, position);
        }
        self.content_glide = false;
        self.paint();
        self.content_glide = true;
    }

    /// Whether a key's letter goes into a field of "İçerik".
    fn content_typing(&self) -> bool {
        self.spot_picker.is_none()
            && self.media_settings.current() == screens::media_settings::Category::Content
            && self.media_settings.zone == screens::media_settings::Zone::Controls
            && self.content_page.typing()
    }

    /// Intents on "İçerik"; false when the page has nothing to do with it.
    fn act_on_content(&mut self, intent: Intent) -> bool {
        use screens::content::Act;
        use screens::media_settings::Zone;
        let Some(listing) = self.content.clone() else {
            return false;
        };
        match self.media_settings.zone {
            Zone::Categories => {
                let into = matches!(intent, Intent::Select) || matches!(intent, Intent::Move(dx, _) if dx > 0);
                if into && self.content_page.enter(&listing) {
                    self.media_settings.enter_page();
                    self.paint();
                    return true;
                }
                false
            }
            Zone::Controls => {
                let act = match intent {
                    Intent::Move(dx, dy) => self.content_page.step(dx, dy, &listing),
                    Intent::Select => self.content_page.select(&listing),
                    Intent::Dismiss => {
                        if !self.content_page.back() {
                            self.media_settings.zone = Zone::Categories;
                        }
                        Act::Moved
                    }
                    _ => Act::Unchanged,
                };
                self.content_act(act);
                true
            }
            Zone::Places => false,
        }
    }

    fn content_act(&mut self, act: screens::content::Act) {
        use screens::content::Act;
        match act {
            Act::Unchanged => {}
            Act::Moved => self.paint(),
            Act::Out => {
                self.media_settings.zone = screens::media_settings::Zone::Categories;
                self.paint();
            }
            Act::Send(change) => {
                // One change at a time: the media core answers each with the
                // whole of the settings, which the next one is made against.
                if self.content_busy {
                    return;
                }
                self.content_busy = true;
                self.content_before = self.content.clone().map(|listing| (listing, (self.content_instance.clone(), self.content_revision)));
                spawn_content(Some(change), self.content.as_ref().and_then(|listing| listing.uid.clone()));
                self.paint();
            }
        }
    }

    /// The page "İçerik" laid out, for Slint: each group's card under its
    /// heading, as `screens::content` says where the remote is.
    /// `page_w`: the page's width in rem (`ms::page_width`); a card's
    /// inside is 1.25rem in from each side of it.
    fn content_view(&mut self, page_w: f32) -> CtPage {
        let inner_w = page_w - 2.5;
        use screens::content::{Field, Focus, LIST_ROWS, Part, GROUPS};
        let Some(listing) = self.content.clone() else {
            return CtPage::default();
        };
        let page = self.content_page.clone();
        let in_page = self.media_settings.zone == screens::media_settings::Zone::Controls;
        let focus = in_page.then_some(page.focus);
        // The card of "İçeriği düzenleyin", 6rem under the title.
        let order = page.order(&listing);
        let group = listing.group(page.tab);
        let total = order.len();
        let first = page.first.min(total.saturating_sub(LIST_ROWS));
        let shown: Vec<usize> = (first..total.min(first + LIST_ROWS)).collect();
        let list_h = shown.len() as f32 * 3.5;
        let g1_y = 6.0;
        let card1_y = g1_y + 5.85;
        let card1_h = 6.25 + list_h;
        // While a line is dragged, the lines that are drawn in view though
        // their places are not: the dragged one, wherever the list has
        // scrolled to under it, and the one just past each end that moves
        // in to fill its place. After those of the view, so a line's place
        // in the model is still its line in view (`content_point`).
        let mut drawn = shown.clone();
        if let Some(drag) = &page.drag {
            for row in [Some(drag.from), first.checked_sub(1), Some(first + LIST_ROWS)].into_iter().flatten() {
                if row < total && !drawn.contains(&row) {
                    drawn.push(row);
                }
            }
        }
        let mut items = Vec::new();
        for row in &drawn {
            let Some(item) = order.get(*row).and_then(|key| group.iter().find(|item| item.key == *key)) else {
                continue;
            };
            let logo = match item.logo.as_deref() {
                Some(url) => {
                    let key = images::Key::new(url, 64);
                    self.images.want(&key);
                    self.images.get(&key).unwrap_or_default()
                }
                None => slint::Image::default(),
            };
            let part = match focus {
                Some(Focus::Item(at, part)) if at == *row => match part {
                    Part::Handle => 0,
                    Part::Label => 1,
                    Part::Toggle => 2,
                    Part::Input => 3,
                    Part::Reset => 4,
                    Part::Confirm => 5,
                },
                _ => -1,
            };
            let editing = page.editing.as_ref().filter(|(at, _)| at == row);
            let dragged = page.drag.as_ref().is_some_and(|drag| drag.from == *row);
            let held = page.drag.as_ref().is_some_and(|drag| drag.from == *row && !drag.dropping);
            items.push(CtItem {
                y: page.line_y(*row) - first as f32 * 3.5,
                // The dragged line is where the arrow is, at once; the others
                // glide out of its way, and it glides in once let go.
                glide: self.content_glide && !held,
                label: item.label().into(),
                logo,
                shown: !item.hidden,
                focus: part,
                moving: dragged || (page.moving.is_some() && matches!(page.focus, Focus::Item(at, _) if at == *row)),
                editing: editing.is_some(),
                text: editing.map(|(_, text)| text.clone()).unwrap_or_default().into(),
            });
        }

        // "Akışları süz": 2rem under the first card (or where it would be).
        let g2_y = if listing.arranging { card1_y + card1_h + 2.0 } else { g1_y };
        let card2_y = g2_y + 4.5;
        // A preset's line: 1rem in all round, its name (1.1rem at 500) and a
        // line of keywords under it for its words to include and one for
        // those to exclude, each 0.75rem under what is above it.
        // A keyword: its 0.875rem line (17px at 1920) 0.25rem above and
        // under, in a 1px line -- 26.5px measured.
        let word_h = (17.0 + 7.5 + 2.0) / 15.0;
        let mut presets = Vec::new();
        let mut y = 0.0;
        for (at, preset) in listing.presets.iter().enumerate() {
            let mut words = Vec::new();
            let mut line_y = 1.0 + 1.4;
            for (include, list) in [(true, &preset.include), (false, &preset.exclude)] {
                if list.is_empty() {
                    continue;
                }
                line_y += 0.75;
                let mut x = 0.0;
                for word in list {
                    let w = textfit::shaped_em(word, textfit::Face::Medium) * 0.875 + 1.5 + 2.0 / 15.0;
                    if x > 0.0 && x + w > inner_w - 3.75 - 7.0 {
                        x = 0.0;
                        line_y += word_h + 0.5;
                    }
                    words.push(CtWord { text: word.as_str().into(), x, y: line_y, w, include });
                    x += w + 0.5;
                }
                line_y += word_h;
            }
            let h = line_y + 1.0;
            presets.push(CtPreset {
                name: preset.name.as_str().into(),
                words: slint::ModelRc::new(slint::VecModel::from(words)),
                selected: preset.selected,
                focus: match focus {
                    Some(Focus::Preset(p, delete)) if p == at => i32::from(delete),
                    _ => -1,
                },
                y,
                h,
            });
            y += h;
        }
        let plist_h = if listing.presets.is_empty() { 154.0 / 15.0 } else { y };
        let content_top = 1.25 + 17.0 / 15.0 + 0.5 + 1.5 + plist_h + 1.5;

        // The form: each group under the one above, its tags wrapped.
        let form = page.form.clone();
        let form_at = match focus {
            Some(Focus::Form(field)) => match field {
                Field::Name => "name",
                Field::IncludeInput => "inc-input",
                Field::IncludeAdd => "inc-add",
                Field::ExcludeInput => "exc-input",
                Field::ExcludeAdd => "exc-add",
                Field::Cancel => "cancel",
                Field::Create => "create",
                Field::IncludeTag(_) | Field::ExcludeTag(_) => "",
            },
            _ => "",
        };
        let mut tags = Vec::new();
        let inc_y = 4.2 + 4.7688 + 1.5;
        let mut exc_y = inc_y;
        let mut actions_y = inc_y;
        if let Some(form) = &form {
            let mut lay = |include: bool, top: f32| -> f32 {
                let chosen = if include { &form.include } else { &form.exclude };
                let mut x = 0.0;
                let mut line_y = top + 1.7688 + 3.0 + 0.5 + 0.25;
                for (index, tag) in form.tags(include).into_iter().enumerate() {
                    let common = if include {
                        screens::content::COMMON_INCLUDE.contains(&tag.as_str())
                    } else {
                        screens::content::COMMON_EXCLUDE.contains(&tag.as_str())
                    };
                    let text_w = textfit::shaped_em(&tag, textfit::Face::Medium);
                    let w = if common { text_w + 2.5 } else { (text_w + 1.25 + 0.25 + 2.0 + 0.4).min(inner_w) };
                    if x > 0.0 && x + w > inner_w {
                        x = 0.0;
                        line_y += 2.75 + 0.5;
                    }
                    let focused = matches!(
                        focus,
                        Some(Focus::Form(Field::IncludeTag(k))) if include && k == index
                    ) || matches!(
                        focus,
                        Some(Focus::Form(Field::ExcludeTag(k))) if !include && k == index
                    );
                    tags.push(CtTag {
                        text: tag.as_str().into(),
                        x,
                        y: line_y,
                        w,
                        include,
                        selected: chosen.contains(&tag),
                        custom: !common,
                        focused,
                        index: index as i32,
                    });
                    x += w + 0.5;
                }
                line_y + 2.75
            };
            exc_y = lay(true, inc_y) + 1.5;
            actions_y = lay(false, exc_y) + 1.5;
        }
        let form_h = if form.is_some() { actions_y + 2.75 } else { 0.0 };
        let card2_h = if form.is_some() {
            content_top + form_h + 1.25
        } else {
            content_top + 38.0 / 15.0 + 1.25
        };

        // The foot of what the remote is on, for the page's scroll.
        let focus_bottom = match focus {
            Some(Focus::Tab(_)) => card1_y + 1.25 + 2.75,
            Some(Focus::Item(row, _)) => card1_y + 5.0 + (row.saturating_sub(first) as f32 + 1.0) * 3.5,
            Some(Focus::Preset(at, _)) => {
                let p = presets.get(at).map_or(0.0, |p| p.y + p.h);
                card2_y + 1.25 + 17.0 / 15.0 + 2.0 + p
            }
            Some(Focus::CreateButton) => card2_y + content_top + 38.0 / 15.0,
            Some(Focus::Form(field)) => {
                let local = match field {
                    Field::Name => 4.2 + 4.7688,
                    Field::IncludeInput | Field::IncludeAdd => inc_y + 4.7688,
                    Field::ExcludeInput | Field::ExcludeAdd => exc_y + 4.7688,
                    Field::IncludeTag(_) | Field::ExcludeTag(_) => {
                        tags.iter().find(|tag| tag.focused).map_or(actions_y, |tag| tag.y + 2.75)
                    }
                    Field::Cancel | Field::Create => actions_y + 2.75,
                };
                card2_y + content_top + local
            }
            None => 0.0,
        };
        let page_h = if listing.presets_on { card2_y + card2_h + 5.0 } else { card1_y + card1_h + 5.0 };
        // The lines into the one model, row by row.
        {
            use slint::Model as _;
            let model = &self.content_items;
            if model.row_count() == items.len() {
                for (row, item) in items.into_iter().enumerate() {
                    if model.row_data(row).as_ref() != Some(&item) {
                        model.set_row_data(row, item);
                    }
                }
            } else {
                model.set_vec(items);
            }
        }
        CtPage {
            on: true,
            arranging: listing.arranging,
            presets_on: listing.presets_on,
            tab: page.tab as i32,
            tab_focus: match focus {
                Some(Focus::Tab(k)) => k as i32,
                _ => -1,
            },
            tabs: strings(GROUPS.iter().map(|(_, label)| label.to_string())),
            total: total as i32,
            first: first as i32,
            g1_y,
            card1_y,
            list_h,
            g2_y,
            card2_y,
            card2_h,
            plist_h,
            presets: slint::ModelRc::new(slint::VecModel::from(presets)),
            // SETTINGS_STREAM_PRESETS_SCOPE_ON_DEVICE.
            presets_scope: "Ön ayarlar hesabınızı takip eder. Etkinleştirdiğiniz yalnızca bu cihazda uygulanır.".into(),
            create_focus: focus == Some(Focus::CreateButton),
            form_open: form.is_some(),
            form_name: form.as_ref().map(|f| f.name.clone()).unwrap_or_default().into(),
            inc_text: form.as_ref().map(|f| f.include_text.clone()).unwrap_or_default().into(),
            exc_text: form.as_ref().map(|f| f.exclude_text.clone()).unwrap_or_default().into(),
            form_at: form_at.into(),
            form_ready: form.as_ref().is_some_and(|f| f.ready()),
            tags: slint::ModelRc::new(slint::VecModel::from(tags)),
            inc_y,
            exc_y,
            actions_y,
            focus_bottom,
            page_h,
        }
    }

    fn paint_media_settings(&mut self, window: &MediaBoxWindow) {
        use screens::media_settings::{self as ms, Zone};
        fn model<T: Clone + 'static>(items: Vec<T>) -> slint::ModelRc<T> {
            slint::ModelRc::new(slint::VecModel::from(items))
        }
        let category = self.media_settings.current();
        let rows = self.with_media_context(|context| ms::rows(category, context));
        self.media_settings.settle(&rows);

        let screen = &self.media_settings;
        window.set_ms_zone(match screen.zone {
            Zone::Categories => 0,
            Zone::Controls => 1,
            Zone::Places => 2,
        });
        window.set_ms_place(screen.place as i32);
        window.set_media_places(strings(screens::media::PLACES.iter().map(|p| p.icon().to_string())));
        window.set_ms_category(screen.category as i32);
        window.set_ms_row(screen.row() as i32);
        // The menu upper-cases its group labels (`text-transform`), which
        // in the browser is not Turkish: "Bu cihaz" reads "BU CIHAZ".
        let categories = self.media_settings.categories();
        let tops = ms::menu_tops(&categories);
        window.set_ms_categories(model(
            categories
                .iter()
                .zip(tops)
                .map(|(category, top)| MsCategory {
                    icon: category.icon().into(),
                    label: category.label().into(),
                    group: category.group().to_uppercase().into(),
                    top,
                })
                .collect(),
        ));
        window.set_ms_preview(category == ms::Category::Player);
        if category == ms::Category::Interface {
            let spotlight = self.spotlight_preview();
            window.set_ms_spotlight(spotlight);
        } else {
            self.spot_picker = None;
        }
        self.paint_spot_picker(window);
        window.set_ms_title(category.label().into());
        window.set_ms_scope(category.scope().into());
        // The page's width in rem, as the pane leaves it (`ms::page_width`).
        let page_w = {
            let size = window.window().size().to_logical(window.window().scale_factor());
            ms::page_width(size.width / window.global::<Metrics>().get_rem().max(1.0))
        };
        let content = if category == ms::Category::Content { self.content_view(page_w) } else { CtPage::default() };
        window.set_ms_content(content);
        if !self.content_items_bound {
            self.content_items_bound = true;
            window.set_ms_content_items(slint::ModelRc::from(self.content_items.clone()));
        }
        let (placed, page_h) = ms::place(category, &rows, page_w);
        window.set_ms_page_h(page_h);
        let rows_shown = rows.clone();
        window.set_ms_rows(model(
            rows.into_iter()
                .zip(placed)
                .map(|(row, at)| {
                    let swatch = row.swatch.map_or(slint::Color::default(), slint::Color::from_argb_encoded);
                    // `Combos` and `Keys`: "+" between the keys of one
                    // combination, "veya" between combinations.
                    let mut keys = Vec::new();
                    if row.kind == ms::RowKind::Scale {
                        keys.extend(row.choices.iter().map(|stop| MsKey { text: stop.as_str().into(), kind: 0 }));
                    }
                    for (at, combo) in row.combos.iter().enumerate() {
                        if at > 0 {
                            keys.push(MsKey { text: "".into(), kind: 2 });
                        }
                        for (k, key) in combo.iter().enumerate() {
                            if k > 0 {
                                keys.push(MsKey { text: "".into(), kind: 1 });
                            }
                            keys.push(MsKey { text: key.as_str().into(), kind: 0 });
                        }
                    }
                    MsRow {
                        group: row.group.into(),
                        y: at.y,
                        h: at.h,
                        card: at.card,
                        label: row.label.into(),
                        hint: row.hint.into(),
                        kind: if row.swatch.is_some() { "swatch".into() } else { row.kind.name().into() },
                        value: row.value.into(),
                        on: row.on,
                        swatch,
                        enabled: row.enabled,
                        keys: model(keys),
                        stop: row.selected as i32,
                        rule: row.rule,
                    }
                })
                .collect(),
        ));

        // A control's options, open under it.
        let picker = self.media_settings.picker.and_then(|picker| {
            let row = rows_shown.get(self.media_settings.row())?;
            Some((picker, row.choices.clone(), row.selected))
        });
        window.set_ms_picker_open(picker.is_some());
        if let Some((picker, choices, selected)) = picker {
            // While a pointer is in use the window stays where the hand left
            // it, and the focus may be out of it (-1 then, or past the end).
            let first = self.windows.first(
                pointer::Zone::MsOptions,
                ms::picker_first(choices.len(), picker.focus),
                choices.len(),
                ms::PICKER_VISIBLE,
                self.pointer.shown(),
            );
            self.ms_picker_window = first;
            window.set_ms_picker_total(choices.len() as i32);
            window.set_ms_picker_first(first as i32);
            window.set_ms_picker_focus(picker.focus as i32 - first as i32);
            window.set_ms_picker_selected(selected as i32 - first as i32);
            window.set_ms_picker_options(strings(
                choices.into_iter().skip(first).take(ms::PICKER_VISIBLE),
            ));
        }
    }

    // -------------------------------------------------------------- the account

    fn act_on_account(&mut self, intent: Intent) {
        match intent {
            Intent::Move(dx, dy) => {
                if self.account.step(dx, dy) {
                    self.paint();
                }
            }
            Intent::Select => match self.account.press() {
                screens::account::Press::SignIn => self.sign_in(),
                screens::account::Press::Changed => self.paint(),
                screens::account::Press::Nothing => {}
            },
            Intent::Dismiss => {
                if self.account.dismiss() {
                    self.paint();
                } else {
                    self.back();
                }
            }
            _ => {}
        }
    }

    /// The one place the password leaves the screen. It is moved out here and
    /// wiped as soon as the answer lands, either way — see `account_answered`.
    fn sign_in(&mut self) {
        use screens::account::Kind;
        let email = self.account.email().trim().to_string();
        let password = self.account.password().to_string();
        let ticket = self.account.begin("Bağlanıyor…");
        self.paint();
        match self.account.kind {
            Kind::Stremio => spawn_media_login(email, password, ticket),
            // OpenSubtitles.com checks the key and the account together
            // before the box keeps either.
            Kind::OpenSubtitles => {
                let api_key = self.account.key().trim().to_string();
                // Out of the form and off the screen now, not when the
                // answer comes: the request is the only copy left.
                self.account.forget_password();
                self.paint();
                let done = if email.is_empty() { "API anahtarı kaydedildi" } else { "OpenSubtitles.com hesabı kaydedildi" };
                spawn_opensubtitles(
                    mediabox_core::Request::OpenSubtitlesSetup {
                        api_key: api_key.into(),
                        username: email,
                        password: password.into(),
                    },
                    done,
                    Some(ticket),
                );
            }
        }
    }

    /// OpenSubtitles.com's settings answered: the status read again, and
    /// what was asked said -- on the form if it came from the form, else
    /// as a notice.
    fn opensubtitles_answered(&mut self, said: String, kept: bool, ticket: Option<u64>, status: Option<Value>) {
        if let Some(status) = status {
            self.keep_status(status);
        }
        // Only the form that asked, still waiting: not one opened since,
        // nor Stremio's.
        let form = self.route() == Route::Account
            && self.account.kind == screens::account::Kind::OpenSubtitles
            && self.account.awaits(ticket);
        if form {
            self.account.opensubtitles_answered(&said, kept);
            if kept {
                self.back();
            }
        }
        if !form || kept {
            self.say(said);
        }
        self.recompose_settings();
        self.paint();
    }

    /// Everything the interface holds of the account that was signed in.
    fn forget_account(&mut self) {
        // Every answer still on its way for the account before is dropped
        // when it lands: Discover's pages, the library, a title's record and
        // its sources (`ACCOUNT_ERA`, and the detail's epoch).
        ACCOUNT_ERA.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.epoch += 1;
        self.discover.forget();
        if self.route() == Route::Discover {
            spawn_discover_catalogs();
        }
        if let Some(detail) = self.detail.as_mut() {
            detail.sources.clear();
            detail.sources_answered = false;
            detail.selected = None;
            detail.source_focus = 0;
            detail.loading = false;
            detail.pending = false;
            if self.stack.current() == Route::Detail {
                detail.loading = detail.kind != "series" && detail.kind != "library";
                detail.pending = detail.loading;
                spawn_detail_load(self.epoch, detail.kind.clone(), detail.id.clone());
            }
        }
        self.board.clear();
        self.board_answered.clear();
        self.board_pending = false;
        self.board_planned_load = 0;
        self.library_done_load = 0;
        // A board asked for under the account before is not put up, nor are
        // its keys played, under this one.
        if self.board_gate.cancel() {
            self.board_wait_timer.stop();
        }
        self.library_listing = None;
        self.build_library();
        self.hero_state.clear();
        self.shelves = Vec::new();
        self.media.set_shelves(Vec::new());
        if let Some(window) = self.window.upgrade() {
            window.set_media_rails(slint::ModelRc::from(self.media.rails()));
        }
    }

    /// The answer to a sign-in or a sign-out.
    ///
    /// `status` is a fresh control-plane status rather than the login's own
    /// reply, so what the screen shows afterwards is what the box will say to
    /// anybody else who asks.
    /// `lost`: the media core signed in or out and could not write it down.
    /// `ticket`: the form's login it answers; none for a sign-out from the
    /// settings. Only the form waiting for it is changed by it.
    fn account_answered(&mut self, answer: Result<Value, String>, lost: bool, ticket: Option<u64>) {
        let form = self.account.kind == screens::account::Kind::Stremio && self.account.awaits(ticket);
        match answer {
            Ok(status) => {
                self.keep_status(status);
                if form {
                    self.account.signed_in(self.status.as_ref(), lost);
                } else {
                    self.account.session = screens::account::Session::from_status(self.status.as_ref());
                }
                // Signing out is asked for elsewhere, and the form with its
                // notice is not what is on the screen then.
                if lost && (!form || self.route() != Route::Account) {
                    self.say(self.account.said(true));
                }
                self.recompose_settings();
                // The catalogue is assembled from whatever add-ons the account
                // brings, so it is stale the moment the account changes: the
                // shelves, the library and the titles' records of the account
                // before are dropped now, not when (or if) the new account's
                // answers replace them.
                self.forget_account();
                spawn_home_reload(self.ui_prefs.spotlight.clone());
                // The content settings are the account's: the next one's
                // are read, and none of these are shown meanwhile.
                self.content = None;
                self.content_page = screens::content::ContentPage::default();
                self.content_busy = false;
                self.media_settings.set_content(false);
                spawn_content(None, None);
            }
            Err(why) => {
                if form {
                    self.account.failed(&why);
                }
                // It was done, and only the status after it did not come.
                if lost {
                    self.say("Hesap değişikliği kaydedilemedi: cihaz yeniden başlayınca geri alınabilir".into());
                }
            }
        }
        self.paint();
    }

    fn act_on_diagnostics(&mut self, intent: Intent) {
        match intent {
            Intent::Move(dx, dy) => {
                if self.diagnostics.step(dx, dy) {
                    self.paint();
                }
            }
            Intent::Dismiss => self.back(),
            _ => {}
        }
    }

    // ------------------------------------------------------------ the radios

    fn act_on_wifi(&mut self, intent: Intent) {
        use screens::wireless::Press;
        match intent {
            Intent::Move(dx, dy) => {
                if dy != 0 {
                    self.wifi.step(dy);
                } else {
                    self.wifi.sideways(dx);
                }
                self.paint();
            }
            Intent::Select => {
                if self.wifi.busy {
                    return;
                }
                match self.wifi.press() {
                    Press::None => self.paint(),
                    Press::Power(on) => {
                        self.wifi.busy = true;
                        self.wifi.notice =
                            if on { "Açılıyor…" } else { "Kapatılıyor…" }.into();
                        self.paint();
                        spawn_wifi(WifiCommand::Power(on));
                    }
                    Press::Join => self.join_wifi(),
                    Press::Do(op) => self.peer(op),
                    Press::Rescan => {
                        self.rescan_wifi();
                        self.paint();
                    }
                }
            }
            Intent::Dismiss => {
                if !self.wifi.back() {
                    self.back();
                } else {
                    self.paint();
                }
            }
            _ => {}
        }
    }

    /// The highlighted network's menu, if it has one.
    fn open_wifi_menu(&mut self) -> bool {
        if self.wifi.busy {
            return false;
        }
        let Some((title, choices)) = self.wifi.menu() else {
            return false;
        };
        self.open_sheet(Sheet::peer(title, choices));
        true
    }

    fn open_bt_menu(&mut self) -> bool {
        if self.bt.busy {
            return false;
        }
        let Some((title, choices)) = self.bt.menu() else {
            return false;
        };
        self.open_sheet(Sheet::peer(title, choices));
        true
    }

    /// A choice from a network's or a device's menu, confirmed where it asks.
    fn peer(&mut self, op: screens::wireless::PeerOp) {
        use screens::wireless::PeerOp;
        match op {
            PeerOp::WifiJoin(ssid) => {
                let Some(network) = self.wifi.network(&ssid).cloned() else {
                    return;
                };
                // A stranger with a key asks for it first, as Android's
                // "Bağlan" does.
                if network.key_missing || (network.secured && !network.remembered) {
                    self.wifi.ask_password(network);
                    self.paint();
                    return;
                }
                self.wifi.target = Some(network);
                self.join_wifi();
            }
            PeerOp::WifiModify(ssid) => {
                let Some(network) = self.wifi.network(&ssid).cloned() else {
                    return;
                };
                self.wifi.ask_password(network);
                self.paint();
            }
            PeerOp::WifiDisconnect => {
                self.wifi.busy = true;
                self.paint();
                spawn_wifi(WifiCommand::Disconnect);
            }
            PeerOp::WifiForget(ssid) => {
                // Off the page of a network that is about to stop existing.
                if self.wifi.face == screens::wireless::Face::Details {
                    self.wifi.back();
                }
                self.wifi.busy = true;
                self.paint();
                spawn_wifi(WifiCommand::Forget(ssid));
            }
            PeerOp::BtConnect(address) => self.bt_do(screens::wireless::BtOp::Connect, address),
            PeerOp::BtDisconnect(address) => {
                self.bt_do(screens::wireless::BtOp::Disconnect, address)
            }
            PeerOp::BtForget(address) => self.bt_do(screens::wireless::BtOp::Forget, address),
        }
    }

    /// A verb on one device. Its row says what is happening until the
    /// answer to this very request comes back.
    fn bt_do(&mut self, op: screens::wireless::BtOp, address: String) {
        if self.bt.pending.contains_key(&address) {
            return;
        }
        self.bt.begin(op, &address);
        self.paint();
        spawn_bt(BtCommand::Do(op, address));
    }

    /// Join the network the password face is for.
    ///
    /// Reached from the button on the panel and from Enter on a real
    /// keyboard, so both do exactly the same thing.
    fn join_wifi(&mut self) {
        let Some(target) = self.wifi.target.clone() else {
            return;
        };
        let secret = self.wifi.password().to_string();
        let hidden = self.wifi.adding;
        self.wifi.busy = true;
        // As in the reference video: the list stays, and the network's own row
        // says "Bağlanıyor…" until it says "Bağlı". The dialog closes on
        // the press, not on the answer.
        self.wifi.notice.clear();
        self.wifi.joining = Some(target.ssid.clone());
        self.wifi.finish_password();
        self.paint();
        spawn_wifi(WifiCommand::Connect {
            hidden,
            ssid: target.ssid,
            psk: (!secret.is_empty()).then_some(secret),
        });
        // The typed secret is not kept here a moment longer than the call
        // that carries it.
        self.wifi.forget_secret();
    }

    fn act_on_bluetooth(&mut self, intent: Intent) {
        use screens::wireless::BtPress;
        match intent {
            Intent::Move(_, dy) if dy != 0 => {
                self.bt.step(dy);
                self.paint();
            }
            Intent::Select => match self.bt.press() {
                BtPress::Power(on) => {
                    self.bt.busy = true;
                    self.bt.notice = if on { "Açılıyor…" } else { "Kapatılıyor…" }.into();
                    self.paint();
                    spawn_bt(BtCommand::Power(on));
                }
                BtPress::Scan => {
                    self.bt.begin_scan();
                    self.paint();
                    spawn_bt(BtCommand::Scan);
                }
                BtPress::Do(op, address) => self.bt_do(op, address),
                BtPress::Menu => {
                    self.open_bt_menu();
                }
                BtPress::None => {}
            },
            Intent::Dismiss => self.back(),
            _ => {}
        }
    }

    /// The Bluetooth screen looks every [`BT_POLL`] while it is open; once it
    /// is not, a search it started is ended rather than left to run out.
    fn poll_bt_soon(&mut self) {
        if self.bt_polling {
            return;
        }
        self.bt_polling = true;
        slint::Timer::single_shot(BT_POLL, || {
            with_app(|app| {
                app.bt_polling = false;
                if app.route() == Route::Bluetooth {
                    if !app.bt.busy {
                        spawn_bt(BtCommand::Status);
                    }
                    app.poll_bt_soon();
                } else if app.bt.scanning {
                    app.bt.scanning = false;
                    spawn_bt(BtCommand::StopScan);
                }
            })
        });
    }

    /// An answer from the daemon about the Wi-Fi radio.
    /// The link as it is, while the Wi-Fi screen is open: a link that drops or
    /// comes up is on the panel within seconds, not at the next scan.
    fn poll_wifi_soon(&mut self) {
        if self.wifi_polling {
            return;
        }
        self.wifi_polling = true;
        slint::Timer::single_shot(WIFI_POLL, || {
            with_app(|app| {
                app.wifi_polling = false;
                if app.route() == Route::Wifi {
                    spawn_wifi(WifiCommand::Status);
                    app.poll_wifi_soon();
                }
            })
        });
    }

    /// A scan for "Yenile".
    fn rescan_wifi(&mut self) {
        if self.route() != Route::Wifi || self.wifi.scanning || !self.wifi.powered {
            return;
        }
        let scan = self.wifi.begin_scan();
        self.paint();
        spawn_wifi(WifiCommand::Scan(scan));
    }

    fn wifi_answer(&mut self, answer: Result<serde_json::Value, String>, reply: WifiReply) {
        match reply {
            WifiReply::Networks { last, scan } => {
                // One pass on opening and one per "Yenile", as the reference
                // recording shows; nothing scans on its own in between.
                if last {
                    self.wifi.end_scan(scan);
                }
            }
            // Only the answer to the action that set it. A background status
            // used to clear it while a join was still running, and the next
            // press started a second join on top of the first.
            WifiReply::Done => self.wifi.busy = false,
            WifiReply::Joined => {
                self.wifi.busy = false;
                self.wifi.joining = None;
            }
            WifiReply::Status => {}
        }
        match answer {
            Ok(value) => match reply {
                WifiReply::Networks { .. } => {
                    let networks = value
                        .get("networks")
                        .and_then(serde_json::Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .map(|item| screens::wireless::Network {
                                    ssid: item
                                        .get("ssid")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or_default()
                                        .to_string(),
                                    signal: item
                                        .get("signal")
                                        .and_then(serde_json::Value::as_i64)
                                        .unwrap_or(-99)
                                        as i32,
                                    secured: item
                                        .get("secured")
                                        .and_then(serde_json::Value::as_bool)
                                        .unwrap_or(true),
                                    remembered: item
                                        .get("remembered")
                                        .and_then(serde_json::Value::as_bool)
                                        .unwrap_or(false),
                                    key_missing: item
                                        .get("keyMissing")
                                        .and_then(serde_json::Value::as_bool)
                                        .unwrap_or(false),
                                    heard: true,
                                    missed: 0,
                                    security: item
                                        .get("security")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or_default()
                                        .to_string(),
                                    band: item
                                        .get("band")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or_default()
                                        .to_string(),
                                    bands: item
                                        .get("bands")
                                        .and_then(serde_json::Value::as_array)
                                        .map(|bands| {
                                            bands
                                                .iter()
                                                .filter_map(serde_json::Value::as_str)
                                                .map(str::to_string)
                                                .collect()
                                        })
                                        .unwrap_or_default(),
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    self.wifi.take_networks(networks);
                    // A scan answer carries no link state, so ask for it.
                    if !matches!(reply, WifiReply::Networks { last: false, .. }) {
                        spawn_wifi(WifiCommand::Status);
                    }
                }
                WifiReply::Status | WifiReply::Done => {
                    // A background answer never clears what an action said, nor
                    // takes a half-typed password away.
                    if !self.wifi.busy && self.wifi.notice.ends_with('…') && !self.wifi.scanning {
                        self.wifi.notice.clear();
                    }
                    self.wifi.take_status(&value);
                }
                WifiReply::Joined => {
                    self.wifi.notice.clear();
                    self.wifi.take_status(&value);
                    self.wifi.finish_password();
                }
            },
            Err(error) => self.wifi.notice = error,
        }
        self.paint();
    }

    fn bt_answer(
        &mut self,
        answer: Result<serde_json::Value, String>,
        reply: screens::wireless::BtReply,
    ) {
        self.bt.take_answer(answer, &reply);
        self.paint();
    }

    fn paint_wifi(&mut self, window: &MediaBoxWindow) {
        use screens::wireless::{Face, PasswordFocus, Row};
        let wifi = &self.wifi;
        window.set_wifi_known(wifi.known);
        window.set_wifi_present(wifi.present);
        window.set_wifi_powered(wifi.powered);
        window.set_wifi_busy(wifi.busy);
        window.set_wifi_notice(wifi.notice.clone().into());
        window.set_wifi_face(
            match wifi.face {
                Face::List => "list",
                Face::Saved => "saved",
                Face::Details => "details",
                Face::Password => "password",
            }
            .into(),
        );

        // The rows, each placed by how many rows of each height come before it.
        let card = |network: &screens::wireless::Network, focused: bool, saved_list: bool| {
            let on = wifi.is_connected(&network.ssid);
            let under = if saved_list { if on { "Bağlı" } else { "" } } else { wifi.summary(network) };
            WifiRow {
                kind: "card".into(),
                label: network.ssid.clone().into(),
                under: under.into(),
                bars: if wifi.in_range(network) && !saved_list { network.bars() as i32 } else { -1 },
                secured: network.secured && !saved_list,
                on,
                focused,
                tag: if saved_list { "".into() } else { network.tag().into() },
                info: !saved_list,
                info_focused: false,
                icon: "".into(),
                flats: 0,
                talls: 0,
                notes: 0,
                heads: 0,
                slot: -1,
            }
        };
        let mut rows: Vec<WifiRow> = Vec::new();
        let mut focus = (0, 0, 0, 0, false);
        match wifi.face {
            Face::Saved => {
                window.set_wifi_title("Kayıtlı ağlar".into());
                // SavedAccessPointsWifiSettings2: the saved networks sit in
                // the "Diğer ağlar" category, shown while it has any; the
                // "Abonelikler" one above it holds Passpoint subscriptions,
                // which this board has none of.
                if !wifi.saved().is_empty() {
                    rows.push(WifiRow {
                        kind: "header".into(),
                        label: "Diğer ağlar".into(),
                        bars: -1,
                        slot: -1,
                        ..Default::default()
                    });
                }
                for (at, ssid) in wifi.saved().iter().enumerate() {
                    if let Some(network) = wifi.network(ssid) {
                        let mut row = card(network, at == wifi.saved_index, true);
                        row.slot = at as i32;
                        rows.push(row);
                    }
                }
            }
            _ => {
                window.set_wifi_title("Wi-Fi".into());
                let focused = wifi.focused_row();
                // A row's place among the rows the remote stops on, which
                // is how a pointer names it (`Wifi::point`).
                let mut slots = 0..;
                for row in wifi.list_rows() {
                    let here = focused.as_ref() == Some(&row);
                    let slot = match row {
                        Row::Note(_) | Row::Header(_) => -1,
                        _ => slots.next().unwrap_or_default(),
                    };
                    rows.push(match &row {
                        Row::Toggle => WifiRow {
                            kind: "toggle".into(),
                            label: "Wi-Fi".into(),
                            on: wifi.powered,
                            focused: here,
                            bars: -1,
                            ..Default::default()
                        },
                        Row::Network(ssid) => match wifi.network(ssid) {
                            Some(network) => {
                                let mut row = card(network, here, false);
                                row.info_focused = here && wifi.info;
                                row
                            }
                            None => continue,
                        },
                        Row::Header(text) => WifiRow {
                            kind: "header".into(),
                            label: (*text).into(),
                            bars: -1,
                            ..Default::default()
                        },
                        Row::Others => WifiRow {
                            kind: "header".into(),
                            label: "Diğer ağlar".into(),
                            tag: "Yenile".into(),
                            // As the reference recording shows: the spinner
                            // turns for every scan, the one on opening and the
                            // ones that follow; "Yenile" stands between them.
                            on: wifi.scanning,
                            focused: here,
                            bars: -1,
                            ..Default::default()
                        },
                        Row::Note(text) => WifiRow {
                            kind: "note".into(),
                            label: (*text).into(),
                            bars: -1,
                            ..Default::default()
                        },
                        Row::Add => WifiRow {
                            kind: "card".into(),
                            label: "Ağ ekleyin".into(),
                            focused: here,
                            bars: -1,
                            ..Default::default()
                        },
                        Row::Saved => {
                            let count = wifi.saved().len();
                            WifiRow {
                                kind: "card".into(),
                                label: "Kayıtlı ağlar".into(),
                                under: if count == 1 { "1 ağ".into() } else { format!("{count} ağ").into() },
                                focused: here,
                                bars: -1,
                                ..Default::default()
                            }
                        }
                    });
                    if let Some(last) = rows.last_mut() {
                        last.slot = slot;
                    }
                }
            }
        }
        if let Some(at) = place_rows(&mut rows) {
            focus = at;
        }
        window.set_wifi_focus_flats(focus.0);
        window.set_wifi_focus_talls(focus.1);
        window.set_wifi_focus_notes(focus.2);
        window.set_wifi_focus_heads(focus.3);
        window.set_wifi_focus_tall(focus.4);
        window.set_wifi_rows(slint::ModelRc::new(slint::VecModel::from(rows)));

        // A network's page: WifiNetworkDetailsFragment, its header, buttons
        // and facts. Signal and band only while it can be heard; the network
        // details only for the one the board is on.
        let line = |label: &str, value: String| InfoLine {
            label: label.into(),
            value: value.into(),
            tone: "".into(),
        };
        let mut facts = Vec::new();
        let mut net_facts = Vec::new();
        if let Some(network) = wifi.details.as_deref().and_then(|ssid| wifi.network(ssid)) {
            let on = wifi.is_connected(&network.ssid);
            if wifi.in_range(network) {
                facts.push(line("Sinyal gücü", screens::wireless::strength(network.signal).into()));
                let band = if on { wifi.link.frequency.clone() } else { None }
                    .or_else(|| (!network.band.is_empty()).then(|| network.band.clone()));
                if let Some(band) = band {
                    facts.push(line("Frekans", band));
                }
            }
            if !network.security.is_empty() {
                facts.push(line("Güvenlik", network.security.clone()));
            }
            if on {
                if let Some(mac) = &wifi.link.mac {
                    net_facts.push(line("Cihaz MAC adresi", mac.clone()));
                }
                if let Some(address) = &wifi.address {
                    net_facts.push(line("IP adresi", address.clone()));
                }
                if let Some(gateway) = &wifi.link.gateway {
                    net_facts.push(line("Ağ geçidi", gateway.clone()));
                }
                if let Some(mask) = &wifi.link.netmask {
                    net_facts.push(line("Alt ağ maskesi", mask.clone()));
                }
                if !wifi.link.dns.is_empty() {
                    net_facts.push(line("DNS", wifi.link.dns.join(", ")));
                }
            }
        }
        window.set_wifi_details_status(wifi.details_status().into());
        window.set_wifi_buttons(slint::ModelRc::new(slint::VecModel::from(
            wifi.details_buttons()
                .into_iter()
                .map(|(label, _)| slint::SharedString::from(label))
                .collect::<Vec<_>>(),
        )));
        window.set_wifi_button(wifi.button as i32);
        window.set_wifi_facts(slint::ModelRc::new(slint::VecModel::from(facts)));
        window.set_wifi_net_facts(slint::ModelRc::new(slint::VecModel::from(net_facts)));

        // The password dialog, and "Ağ ekleyin".
        window.set_wifi_target(
            match wifi.face {
                Face::Details => wifi.details.clone().unwrap_or_default(),
                _ => wifi.target.as_ref().map(|network| network.ssid.clone()).unwrap_or_default(),
            }
            .into(),
        );
        window.set_wifi_adding(wifi.adding);
        window.set_wifi_ssid_text(wifi.ssid.clone().into());
        window.set_wifi_secure(wifi.secure);
        window.set_wifi_password_mask(wifi.password_mask().into());
        window.set_wifi_show(wifi.show);
        window.set_wifi_focus(
            match wifi.focus {
                PasswordFocus::Ssid => "ssid",
                PasswordFocus::Security => "security",
                PasswordFocus::Field => "field",
                PasswordFocus::Show => "show",
                PasswordFocus::Keys => "keys",
                PasswordFocus::Join => "join",
            }
            .into(),
        );
        window.set_wifi_key_row(wifi.keys.row() as i32);
        window.set_wifi_key_col(wifi.keys.col() as i32);
        window.set_wifi_keys(key_rows(&wifi.keys));
    }

    /// The Bluetooth list, drawn with the Wi-Fi list's rows.
    fn paint_bluetooth(&mut self, window: &MediaBoxWindow) {
        use screens::wireless::BtLine;
        let bt = &self.bt;
        window.set_bt_known(bt.known);
        window.set_bt_present(bt.present);
        window.set_bt_notice(bt.notice.clone().into());
        window.set_bt_summary(bt.summary().into());
        window.set_bt_powered(bt.powered);
        window.set_bt_scanning(bt.scanning);
        window.set_bt_linked(bt.devices.iter().filter(|device| device.connected).count() as i32);
        window.set_bt_paired(bt.devices.iter().filter(|device| device.paired).count() as i32);
        let focused = bt.focused_row();
        let mut rows: Vec<WifiRow> = Vec::new();
        let mut slots = 0..;
        for row in bt.rows() {
            let here = focused.as_ref() == Some(&row);
            let slot = match row {
                BtLine::Note(_) | BtLine::Header(_) => -1,
                _ => slots.next().unwrap_or_default(),
            };
            rows.push(match &row {
                BtLine::Toggle => WifiRow {
                    kind: "toggle".into(),
                    label: "Bluetooth".into(),
                    on: bt.powered,
                    focused: here,
                    bars: -1,
                    ..Default::default()
                },
                BtLine::Note(text) | BtLine::Header(text) => WifiRow {
                    kind: if matches!(row, BtLine::Note(_)) { "note" } else { "header" }.into(),
                    label: (*text).into(),
                    bars: -1,
                    ..Default::default()
                },
                BtLine::Available => WifiRow {
                    kind: "header".into(),
                    label: "Kullanılabilir cihazlar".into(),
                    tag: "Yenile".into(),
                    on: bt.scanning,
                    focused: here,
                    bars: -1,
                    ..Default::default()
                },
                BtLine::Device(address) => match bt.device(address) {
                    Some(device) => WifiRow {
                        kind: "card".into(),
                        label: device.title().into(),
                        under: bt.under(device).into(),
                        icon: device.glyph().into(),
                        on: device.connected,
                        focused: here,
                        bars: -1,
                        ..Default::default()
                    },
                    None => continue,
                },
            });
            if let Some(last) = rows.last_mut() {
                last.slot = slot;
            }
        }
        let focus = place_rows(&mut rows).unwrap_or_default();
        window.set_bt_focus_flats(focus.0);
        window.set_bt_focus_talls(focus.1);
        window.set_bt_focus_notes(focus.2);
        window.set_bt_focus_heads(focus.3);
        window.set_bt_focus_tall(focus.4);
        window.set_bt_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
    }

    /// The one place a settings decision leaves this process.
    fn run(&mut self, action: Action) {
        match action {
            Action::SetRefreshMatching(enabled) => {
                spawn_output(mediabox_core::Request::OutputContentMatching { enabled });
            }
            Action::OpenAccount => {
                self.account.open(self.status.as_ref());
                self.open(Route::Account);
            }
            Action::SignOut => {
                self.say("Hesap bağlantısı kesiliyor…".into());
                spawn_media_logout();
            }
            Action::OpenSubtitles => {
                self.account.open_as(screens::account::Kind::OpenSubtitles, self.status.as_ref());
                self.open(Route::Account);
            }
            Action::OpenSubtitlesRemove => {
                let asked = self.opensubtitles_removing.take();
                let now = self
                    .status
                    .as_ref()
                    .and_then(|s| s.pointer("/media/opensubtitles/active"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                // Another account came in while the question was open: it is
                // not the one the yes was given for.
                if asked.is_some() && asked != now {
                    self.say("Hesap değişti, kaldırılmadı".into());
                } else if let Some(username) = asked {
                    spawn_opensubtitles(
                        mediabox_core::Request::OpenSubtitlesAccountRemove { username },
                        "OpenSubtitles.com hesabı kaldırıldı",
                        None,
                    );
                }
            }
            Action::OpenWifi => {
                self.wifi.open();
                self.open(Route::Wifi);
                // Ask straight away: a screen that opens empty and waits for a
                // press reads as broken. Not busy: the link and the cached list
                // answer in milliseconds, and the remote stays live while the
                // fresh scan that follows takes its twelve seconds.
                self.wifi.busy = false;
                let scan = self.wifi.begin_scan();
                spawn_wifi(WifiCommand::Refresh(scan));
                self.poll_wifi_soon();
            }
            Action::OpenBluetooth => {
                self.bt.open();
                self.open(Route::Bluetooth);
                // As the Wi-Fi screen: what bluez knows at once, then one
                // search, as Android's pairing page starts one on opening.
                if self.bt.powered {
                    self.bt.begin_scan();
                }
                spawn_bt(BtCommand::Open);
                self.poll_bt_soon();
            }
            Action::OpenDiagnostics => {
                self.diagnostics.compose(
                    self.status.as_ref(),
                    self.diag.as_ref(),
                    self.display.as_ref(),
                );
                self.open(Route::Diagnostics);
            }
            Action::ChooseLeds => {
                if self.settings.open_choice() {
                    self.paint();
                }
            }
            Action::ChooseLayout => {
                if self.settings.open_layout_choice() {
                    self.paint();
                }
            }
            Action::SetLayout(layout) => {
                // The same screen, the same row, the other face: nothing is
                // restarted and no focus moves. Kept before it is drawn, so a
                // restart after this frame comes back to it.
                self.layout = layout;
                self.forget_peripherals();
                self.settings.set_layout(layout);
                self.keep_appearance();
                self.clear_notice();
                self.paint();
            }
            Action::SetIntroEnabled(on) => {
                self.appearance.intro.enabled = on;
                self.keep_appearance();
            }
            Action::ChooseIntroPolicy => {
                if self.settings.open_intro_policy() {
                    self.paint();
                }
            }
            Action::SetIntroPolicy(policy) => {
                self.appearance.intro.policy = policy;
                self.keep_appearance();
            }
            Action::ChooseIntroSkip => {
                if self.settings.open_intro_skip() {
                    self.paint();
                }
            }
            Action::SetIntroSkip(skip) => {
                self.appearance.intro.skip = skip;
                self.keep_appearance();
            }
            Action::PreviewIntro => self.play_intro(),
            Action::SetReduced(on) => {
                self.appearance.motion.reduced = on;
                self.keep_appearance();
            }
            Action::SetIcons(on) => {
                self.appearance.motion.icons = on;
                self.keep_appearance();
            }
            Action::ChooseMotion(param) => {
                if self.settings.open_motion(param) {
                    self.paint();
                }
            }
            Action::SetMotion(param, hundredths) => {
                param.set(&mut self.appearance.motion, hundredths);
                self.keep_appearance();
            }
            Action::ChooseCurve => {
                if self.settings.open_curve() {
                    self.paint();
                }
            }
            Action::SetCurve(curve) => {
                self.appearance.motion.curve = curve;
                self.keep_appearance();
            }
            Action::ResetMotion => {
                self.appearance.motion = appearance::Motion::default();
                self.keep_appearance();
                self.say("Hareket ayarları varsayılana döndü".into());
            }
            Action::ChooseCecTarget => {
                if self.settings.open_cec_choice() {
                    self.paint();
                }
            }
            Action::ChooseCecSourceLost => {
                if self.settings.open_cec_source_lost() {
                    self.paint();
                }
            }
            Action::ChooseLiveStartup => {
                if self.settings.open_live_startup() {
                    self.paint();
                }
            }
            Action::SetLiveStartup(policy) => {
                // Not drawn until the daemon has kept it: the row keeps the
                // method in force until then, and after a refusal. Nothing
                // here touches a channel playing; the next receiver takes it.
                self.clear_notice();
                self.paint();
                spawn_live_startup(policy);
            }
            Action::ChooseLiveTolerance => {
                if self.settings.open_live_tolerance() {
                    self.paint();
                }
            }
            Action::SetLiveTolerance(tolerance) => {
                // Not drawn until the daemon has kept it; then in force on
                // the channel playing too, from the status it is read from.
                self.clear_notice();
                self.paint();
                spawn_live_tolerance(tolerance);
            }
            Action::Cec(change) => {
                let Some(kept) = screens::settings::cec_settings(self.status.as_ref()) else {
                    return;
                };
                let settings = kept.with(change);
                let Some(cec) = self
                    .status
                    .as_mut()
                    .and_then(|status| status.get_mut("cec"))
                    .and_then(Value::as_object_mut)
                else {
                    return;
                };
                // Drawn now; the daemon's answer replaces it.
                let ticket = self.cec_drawn.pressed(Value::Object(cec.clone()));
                cec.insert("settings".into(), serde_json::to_value(settings).unwrap_or_default());
                self.clear_notice();
                self.recompose_settings();
                spawn_panel(mediabox_core::Request::CecSettingsSet { settings }, ticket);
            }
            Action::Power(change) => {
                let Some(kept) = screens::settings::power_settings(self.status.as_ref()) else {
                    return;
                };
                let settings = kept.with(change);
                let Some(power) = self
                    .status
                    .as_mut()
                    .and_then(|status| status.get_mut("power"))
                    .and_then(Value::as_object_mut)
                else {
                    return;
                };
                // Drawn now; the daemon's answer replaces it.
                let ticket = self.power_drawn.pressed(Value::Object(power.clone()));
                power.insert("settings".into(), serde_json::to_value(settings).unwrap_or_default());
                self.clear_notice();
                self.recompose_settings();
                spawn_panel(mediabox_core::Request::PowerSettingsChange { change }, ticket);
            }
            Action::ChooseScreensaverWait => {
                if self.settings.open_screensaver_wait() {
                    self.paint();
                }
            }
            Action::ChooseScreensaverStyle => {
                if self.settings.open_screensaver_style() {
                    self.paint();
                }
            }
            Action::ChooseDisplaySleep => {
                if self.settings.open_display_sleep() {
                    self.paint();
                }
            }
            Action::SetLeds(mode) => {
                // No message along the bottom. A setting whose own row shows
                // the new value has already said it, and this interface's
                // notice line has nothing that clears it — a line about a
                // light would sit there over whatever came next.
                self.clear_notice();
                // Drawn now, on this frame.
                let kept = self.status.as_ref().and_then(|status| status.get("leds")).cloned();
                let ticket = self.leds_drawn.pressed(kept.unwrap_or_default());
                self.show_leds(mode);
                spawn_panel(mediabox_core::Request::LedsSet { mode }, ticket);
            }
            Action::WakeTelevision => {
                self.say("Televizyona açma komutu gönderiliyor…".into());
                spawn_kodi(KodiCommand::WakeTelevision);
            }
            Action::StandbyTelevision => {
                self.say("Televizyona kapatma komutu gönderiliyor…".into());
                spawn_kodi(KodiCommand::StandbyTelevision);
            }
            Action::FetchSubtitle => {
                if let Some(key) = self.now.pending_fetch.take() {
                    // What is on stays marked until the control plane says
                    // the download is on; a second Ok on the row meanwhile
                    // does not ask again.
                    self.now.fetching = Some((key.clone(), std::time::Instant::now()));
                    self.now.pill = "Altyazı indiriliyor…".into();
                    self.now.pill_until = Some(std::time::Instant::now() + screens::now_playing::PILL_LINGER);
                    // The panel stays open, as for any subtitle chosen: Back
                    // or Esc closes it.
                    self.paint();
                    spawn_here(HereCommand::SubtitleFetch(key));
                }
            }
            Action::UseSubtitle => {
                if let Some(key) = self.now.pending_fetch.take() {
                    // What is on stays marked until the control plane says
                    // this one is on, as for a download.
                    self.paint();
                    // With the viewer's yes to this kept one, and not to a
                    // download: gone meanwhile, it is asked about again.
                    self.now.using = Some((key.clone(), std::time::Instant::now()));
                    spawn_here(HereCommand::SubtitleUse(key));
                }
            }
            Action::RestartPlayer => {
                self.say("Oynatıcı yeniden başlatılıyor…".into());
                spawn_kodi(KodiCommand::RestartPlayer);
            }
            Action::Restart | Action::Shutdown => {
                let power = if action == Action::Restart {
                    PowerAction::Restart
                } else {
                    PowerAction::Shutdown
                };
                self.say(
                    if power == PowerAction::Restart {
                        "Yeniden başlatılıyor…"
                    } else {
                        "Kapatılıyor…"
                    }
                    .into(),
                );
                self.remember();
                self.store.flush();
                spawn_power(power);
            }
        }
    }

    // ------------------------------------------------------------- navigation

    /// The pages down the left -- the board, Discover, the library -- are
    /// side by side rather than stacked, as the reference's tabs are: going
    /// to one replaces whichever is showing, and each sits on the board, so
    /// Back from a page's own mark is the board and Back on the board leaves
    /// "Filmler ve Diziler".
    fn open_tab(&mut self, route: Route) {
        while matches!(self.route(), Route::Discover | Route::Library | Route::Search | Route::MediaSettings) {
            if !self.stack.pop() {
                break;
            }
        }
        if route == Route::Media || self.route() != Route::Media {
            self.open_media();
        }
        match route {
            Route::Discover => self.open_screen(state::Nav::Discover),
            Route::Library => self.open_screen(state::Nav::Library),
            Route::MediaSettings => self.open_media_settings(),
            _ => {}
        }
    }

    // ------------------------------------------------------ holding Ok down

    /// Whether a hold of Ok means something here other than a press: a poster
    /// menu, a network's or a paired device's.
    fn wants_ok_hold(&self) -> bool {
        if self.here.is_some() || self.modal() {
            return false;
        }
        match self.route() {
            Route::Library => {
                self.library.zone == screens::library::Zone::Grid && self.library.focused().is_some()
            }
            // The reference's board has a menu on "İzlemeye devam edin" only.
            Route::Media => {
                self.media.menu.is_none() && self.media.focused().is_some_and(|item| item.continuing)
            }
            Route::Wifi => !self.wifi.busy && self.wifi.menu().is_some(),
            Route::Bluetooth => !self.bt.busy && self.bt.menu().is_some(),
            _ => false,
        }
    }

    /// Ok went down on a road that also says when it comes up. Returns
    /// whether it is held for now rather than acted on: where a hold means
    /// something, the press is only a press once it is let go in time.
    fn ok_down(&mut self) -> bool {
        let now = Instant::now();
        if let Some(hold) = self.ok_hold.as_mut() {
            // The remote repeats the press while the key is held.
            if hold.seen.elapsed() < OK_HOLD_LOST {
                hold.seen = now;
                return true;
            }
        }
        if !self.wants_ok_hold() {
            self.ok_hold = None;
            return false;
        }
        self.ok_hold = Some(OkHold { at: now, seen: now, fired: false });
        slint::Timer::single_shot(OK_HOLD, || with_app(|app| app.ok_held_long()));
        true
    }

    /// Ok came up. Let go before the hold was long enough, it is a press.
    fn ok_up(&mut self) {
        if let Some(hold) = self.ok_hold.take() {
            if !hold.fired {
                self.act(InputAction::Ok);
            }
        }
    }

    fn ok_held_long(&mut self) {
        let Some(hold) = self.ok_hold.as_mut() else {
            return;
        };
        if hold.fired || hold.at.elapsed() + Duration::from_millis(20) < OK_HOLD {
            return;
        }
        hold.fired = true;
        if !self.wants_ok_hold() {
            return;
        }
        self.open_hold_menu();
    }

    /// What a long Ok opens where it means something: a poster's menu, a
    /// network's, a paired device's.
    fn open_hold_menu(&mut self) {
        let opened = match self.route() {
            Route::Media => self.media.open_menu(),
            Route::Wifi => self.open_wifi_menu(),
            Route::Bluetooth => self.open_bt_menu(),
            _ => self.library.open_menu(),
        };
        if opened {
            self.paint();
        }
    }

    /// The Menu key. During a film, the film's own settings panel -- the
    /// refresh, the sound; on a shelf that has one, the poster's menu, as a
    /// long Ok opens it. Nothing anywhere else.
    fn options(&mut self) {
        if self.here.is_none()
            && self.route() == Route::Home
            && self.layout == layout::Layout::Quiet
        {
            if let Some(window) = self.window.upgrade() {
                self.lab.toggle(&window);
                self.paint();
            }
            return;
        }
        if self.here.is_some() {
            if self.route() != Route::NowPlaying {
                self.open(Route::NowPlaying);
            }
            self.open_menu(screens::now_playing::Menu::Settings);
            return;
        }
        if self.wants_ok_hold() {
            let opened = match self.route() {
                Route::Media => self.media.open_menu(),
                Route::Wifi => self.open_wifi_menu(),
                Route::Bluetooth => self.open_bt_menu(),
                _ => self.library.open_menu(),
            };
            if opened {
                self.paint();
            }
        }
    }

    /// A key from a remote this interface reads itself -- the board's
    /// infrared receiver, a Bluetooth or USB remote's Back, Home, Menu and
    /// media keys -- already normalised. Ok says when it comes up, as the
    /// television's remote does, so a hold of it is told from a press.
    pub fn remote_key(&mut self, action: InputAction, pressed: bool, origin: input::Origin) {
        if pressed {
            self.hide_pointer();
        }
        self.press(action, pressed, origin);
    }

    /// A press or a release of a remote's key or a mouse's button, on the
    /// same road: the dispatcher, and Ok's hold told from its press.
    fn press(&mut self, action: InputAction, pressed: bool, origin: input::Origin) {
        if self.intro_takes(action, pressed) {
            return;
        }
        if action == InputAction::Ok {
            if !pressed {
                self.ok_up();
                return;
            }
            if self.ok_down() {
                return;
            }
        }
        if !pressed {
            return;
        }
        if let Some(action) = self.dispatcher.accept(action, origin) {
            self.act(action);
        }
    }

    /// A key of a keyboard went down.
    fn keyboard(&mut self, text: &str) {
        let Some(first) = text.chars().next() else {
            return;
        };
        let action = input::action_for_key(text);
        // The key the opening took is its own until it comes up: held down,
        // its repeats are not a press of what was under it.
        if self.opening_key.as_deref() == Some(text) {
            return;
        }
        // Backspace is Back to the opening: there is no text under it.
        let chosen = matches!(action, Some(InputAction::Ok | InputAction::Back)) || input::is_backspace(text);
        if self.opening_takes(chosen, true) {
            // Of the keys that mean something underneath; a letter may come
            // up as another one (Shift let go first).
            self.opening_key = chosen.then(|| text.to_string());
            return;
        }
        self.opening_key = None;
        if action == Some(InputAction::Ok) && self.ok_down() {
            return;
        }
        // Space on a film is pause and play again, as in Stremio's player;
        // anywhere else it is a letter.
        if text == " " && self.here.is_some() {
            if !std::mem::replace(&mut self.space_down, true)
                && let Some(action) = self.dispatcher.accept(InputAction::PlayPause, input::Origin::Keyboard)
            {
                self.act(action);
            }
            return;
        }
        // Backspace is a deletion where there is text and Back where there is
        // not; only the screen knows which, so it is not routed as an action.
        if input::is_backspace(text) {
            self.backspace();
            return;
        }
        match action {
            Some(action) => {
                if let Some(action) = self.dispatcher.accept(action, input::Origin::Keyboard) {
                    self.act(action);
                }
            }
            None => self.typed(first),
        }
    }

    /// And came up.
    fn keyboard_released(&mut self, text: &str) {
        if self.opening_key.as_deref() == Some(text) {
            self.opening_key = None;
        }
        // Enter's release, for a hold of it to be told from a press, as the
        // remote's is.
        if input::action_for_key(text) == Some(InputAction::Ok) {
            self.ok_up();
        }
        if text == " " {
            self.space_down = false;
        }
        if input::is_backspace(text) {
            self.backspace_down = false;
        }
    }

    /// A press or a release from the daemon's bus.
    fn bus_input(&mut self, action: InputAction, pressed: bool, source: mediabox_core::InputSource) {
        if pressed {
            // The daemon heard it first, and kept the one that uncovers.
            self.cover.elsewhere(Instant::now());
            self.uncover();
            self.hide_pointer();
        }
        if self.intro_takes(action, pressed) {
            return;
        }
        // Only the remote says when a key comes up; a press from anywhere
        // else is acted on as it arrives, as it always was.
        if action == InputAction::Ok && source == mediabox_core::InputSource::Cec {
            if !pressed {
                self.ok_up();
                return;
            }
            if self.ok_down() {
                return;
            }
        }
        if !pressed {
            return;
        }
        if let Some(action) = self.dispatcher.accept(action, input::Origin::Bus) {
            self.act(action);
        }
    }

    // ------------------------------------------------------------ the opening

    /// Whether the opening is on the panel (ui/quiet/intro.slint).
    fn intro_shown(&self) -> bool {
        self.window.upgrade().is_some_and(|window| window.global::<QuietIntro>().get_shown())
    }

    /// The opening, over whatever is on the panel, from its first frame: at
    /// the switch-on (`begin_opening`), and as the settings' preview.
    fn play_intro(&mut self) {
        let Some(window) = self.window.upgrade() else { return };
        let intro = window.global::<QuietIntro>();
        intro.invoke_play();
        platform::opening_flips_begin();
        let seconds = intro.get_seconds().max(0.1);
        self.intro_timer.start(slint::TimerMode::SingleShot, Duration::from_secs_f32(seconds), || {
            with_app(|app| app.end_intro())
        });
        eprintln!("mediabox-tv.intro playing {seconds:.1}s skip={:?}", self.appearance.intro.skip);
    }

    fn end_intro(&mut self) {
        self.intro_timer.stop();
        if let Some(flips) = platform::opening_flips_end() {
            eprintln!("mediabox-tv.intro on the panel {}", platform::opening_flips_summary(&flips));
        }
        if let Some(window) = self.window.upgrade() {
            window.global::<QuietIntro>().set_shown(false);
        }
        self.opening_gone();
    }

    /// The switch-on (opening.rs). The logo is on the first frame, over the
    /// home screen and -- where it plays -- the opening held at its first
    /// moment, so that both are drawn, and their scenes made, behind it.
    fn begin_opening(&mut self) {
        let Some(window) = self.window.upgrade() else { return };
        let path = opening_switch_file();
        let last = opening::read_last(&path);
        let now = opening::now();
        let plan = opening::decide(
            fdstore::adopted(),
            last.as_ref(),
            &now,
            &self.appearance.intro,
            self.appearance.motion.reduced,
            self.layout == layout::Layout::Quiet,
        );
        eprintln!(
            "mediabox-tv.opening logo={} intro={} adopted={}",
            plan.logo,
            plan.intro,
            fdstore::adopted()
        );
        if !plan.logo {
            self.opening_gone();
            return;
        }
        opening::record(&path, &now);
        let boot = window.global::<QuietBoot>();
        boot.set_leaving(false);
        boot.set_layered(false);
        boot.set_logo(true);
        if plan.intro {
            let intro = window.global::<QuietIntro>();
            intro.set_scrub(0.0);
            intro.set_shown(true);
        }
        self.opening_intro = plan.intro;
        self.opening_at = Some(Instant::now());
        self.opening_timer.start(slint::TimerMode::Repeated, Duration::from_millis(8), || {
            with_app(|app| app.opening_tick())
        });
    }

    /// Once the logo and the opening are both off the panel -- played out or
    /// skipped -- the output is the settings' again (`platform::opening_over`).
    fn opening_gone(&self) {
        if !self.logo_shown() && !self.intro_shown() {
            eprintln!("mediabox-tv.opening the logo and the opening are gone");
            platform::opening_over();
            slint::Timer::single_shot(Duration::ZERO, || with_app(App::prewarm_board));
        }
    }

    fn logo_shown(&self) -> bool {
        self.window.upgrade().is_some_and(|window| window.global::<QuietBoot>().get_logo())
    }

    /// The logo stays until what is under it is ready -- a frame of it on
    /// the panel, the scenes made -- and for LOGO_SHOWN after the interface's
    /// first commit, so that a monitor that had to lock to a new mode has
    /// shown it. Never longer than OPENING_CAP.
    fn opening_tick(&mut self) {
        const OPENING_CAP: Duration = Duration::from_secs(6);
        const LOGO_SHOWN: Duration = Duration::from_millis(2000);
        // After the first commit the boot logo's helper reads the plane (it
        // looks every 50 ms) to keep the frame; until then every frame is the
        // logo as it was kept. The layer comes after, behind the logo
        // standing still and well before it goes.
        const LOGO_LAYER: Duration = Duration::from_millis(500);
        let Some(window) = self.window.upgrade() else { return };
        let waited = self.opening_at.map(|at| at.elapsed()).unwrap_or_default();
        let capped = waited >= OPENING_CAP;
        if self.opening_committed.is_none() && platform::first_commit_done() {
            self.opening_committed = Some(Instant::now());
        }
        let boot = window.global::<QuietBoot>();
        if !boot.get_layered() && self.opening_committed.is_some_and(|at| at.elapsed() >= LOGO_LAYER) {
            boot.set_layered(true);
        }
        let shown = self.opening_committed.is_some_and(|at| at.elapsed() >= LOGO_SHOWN);
        if (self.opening_drawn < 3 || !spatial::prepared() || !shown) && !capped {
            window.window().request_redraw();
            return;
        }
        self.opening_timer.stop();
        eprintln!(
            "mediabox-tv.opening ready after {} ms frames={} capped={capped}",
            waited.as_millis(),
            self.opening_drawn
        );
        self.leave_logo();
    }

    /// The logo goes into what is under it: the opening, from its first
    /// moment -- dark, as the logo's ground is -- or the interface.
    fn leave_logo(&mut self) {
        let Some(window) = self.window.upgrade() else { return };
        if std::mem::take(&mut self.opening_intro) && self.intro_shown() {
            self.play_intro();
        }
        window.global::<QuietBoot>().set_leaving(true);
        self.opening_timer.start(slint::TimerMode::SingleShot, Duration::from_millis(360), || {
            with_app(|app| app.end_logo())
        });
    }

    fn end_logo(&mut self) {
        if let Some(window) = self.window.upgrade() {
            let boot = window.global::<QuietBoot>();
            boot.set_logo(false);
            boot.set_leaving(false);
        }
        eprintln!("mediabox-tv.opening logo gone");
        self.opening_gone();
    }

    /// A key while the opening plays is the opening's: it ends it, or -- as
    /// the settings say -- does nothing. Never anything underneath.
    fn intro_takes(&mut self, action: InputAction, pressed: bool) -> bool {
        self.opening_takes(matches!(action, InputAction::Ok | InputAction::Back), pressed)
    }

    /// [`App::intro_takes`], for a key that may be no action at all: a letter
    /// is "any key" too. `chosen`: Ok or Back, the two that may be all there
    /// is to skip it with.
    fn opening_takes(&mut self, chosen: bool, pressed: bool) -> bool {
        if self.logo_shown() {
            let leaving = self.window.upgrade().is_some_and(|w| w.global::<QuietBoot>().get_leaving());
            if pressed
                && !leaving
                && self.appearance.intro.skip.skips(chosen)
            {
                eprintln!("mediabox-tv.opening skipped");
                self.opening_intro = false;
                self.end_intro();
                self.opening_timer.stop();
                self.leave_logo();
            }
            if !leaving || self.intro_shown() {
                return true;
            }
        }
        if !self.intro_shown() {
            return false;
        }
        if pressed && self.appearance.intro.skip.skips(chosen) {
            eprintln!("mediabox-tv.intro skipped");
            self.end_intro();
        }
        true
    }

    /// The face, the motion and the opening: applied, drawn on their cards,
    /// and kept whole -- one file, one writer, off the event loop.
    fn keep_appearance(&mut self) {
        self.appearance.layout = self.layout;
        if let Some(window) = self.window.upgrade() {
            self.appearance.motion.apply(&window.global::<QuietMotion>());
        }
        self.settings.set_appearance(self.appearance);
        appearance::write(self.interface.clone(), self.appearance);
        self.paint();
    }

    fn open(&mut self, route: Route) {
        // The live monitor is a measuring tool asked for with M, each time:
        // live television never opens with it up (but under a test's load,
        // `ui_load`).
        if route == Route::Live {
            self.live_monitor = ui_load().is_some_and(|load| load.monitor);
            self.live_monitor_painted = None;
            if self.live_monitor {
                self.live_reports.read();
            }
        }
        self.stack.push(route);
        self.paint();
        self.remember();
    }

    fn back(&mut self) {
        // The board under a title's page that came first (back from Kodi):
        // it goes up whole, as it does from the home screen.
        if self.route() == Route::Detail
            && self.stack.below() == Some(Route::Media)
            && !self.media.presented()
            && !self.board_first_screen()
        {
            self.await_board();
            return;
        }
        self.step_back();
    }

    fn step_back(&mut self) {
        // What was typed on the sign-in form goes in `paint`, with the
        // panel's copies, whichever way the form is left.
        if self.stack.pop() {
            if self.route() != Route::Detail {
                self.detail = None;
            }
            // Coming back to a page is arriving at it: the remote is on its
            // posters where it last was, not on the place that led away.
            match self.route() {
                Route::Media => self.media.arrive(),
                Route::Discover => self.discover.arrive(),
                Route::Library => self.library.arrive(),
                Route::MediaSettings => self.media_settings.arrive(),
                _ => {}
            }
            self.paint();
            self.remember();
        }
    }

    // -------------------------------------------------------------- the data

    fn remember(&mut self) {
        let snapshot = session::Snapshot {
            screen: self.route().name().into(),
            home_col: self.home.column(),
            detail_kind: self
                .detail
                .as_ref()
                .map(|d| d.kind.clone())
                .unwrap_or_default(),
            detail_id: self
                .detail
                .as_ref()
                .map(|d| d.id.clone())
                .unwrap_or_default(),
            search_history: self.search.history.clone(),
        };
        self.store.put(snapshot);
    }

    /// What the box can run, and how it is doing, on the control plane's word.
    /// `overtaken`: a panel setting was pressed or answered while this was on
    /// its way, so what it says of those may be from before.
    fn machine_read(
        &mut self,
        overtaken: bool,
        display: Option<model::DisplayStatus>,
        status: Option<Value>,
        diagnostics: Option<Value>,
        kodi: Option<Value>,
    ) {
        if let Some(display) = display {
            self.meter.launcher_arrived();
            self.home.set_apps(state::app_tiles_from(&display));
            self.display = Some(display);
            if let Some(window) = self.window.upgrade() {
                window.set_apps(slint::ModelRc::from(self.home.app_tiles.clone()));
            }
        }
        if let Some(mut fresh) = status {
            if overtaken || self.cec_drawn.waiting() {
                let kept = self
                    .status
                    .as_ref()
                    .and_then(|status| status.get("cec"))
                    .cloned();
                if let (Some(kept), Some(fresh)) = (kept, fresh.as_object_mut()) {
                    fresh.insert("cec".into(), kept);
                }
            }
            if overtaken || self.power_drawn.waiting() {
                let kept = self.status.as_ref().and_then(|status| status.get("power")).cloned();
                if let (Some(kept), Some(fresh)) = (kept, fresh.as_object_mut()) {
                    fresh.insert("power".into(), kept);
                }
            }
            if overtaken || self.leds_drawn.waiting() {
                let kept = self
                    .status
                    .as_ref()
                    .and_then(|status| status.get("leds"))
                    .cloned();
                if let (Some(kept), Some(fresh)) = (kept, fresh.as_object_mut()) {
                    fresh.insert("leds".into(), kept);
                }
            }
            if self.fan_pending {
                let kept = self
                    .status
                    .as_ref()
                    .and_then(|status| status.get("fan"))
                    .cloned();
                if let (Some(kept), Some(fresh)) = (kept, fresh.as_object_mut()) {
                    fresh.insert("fan".into(), kept);
                }
            }
            self.keep_status(fresh);
        }
        if diagnostics.is_some() {
            self.diag = diagnostics;
        }
        if let Some(kodi) = kodi.as_ref().filter(|_| self.here.is_none()) {
            self.now.take(kodi);
        }

        self.settings.compose(
            self.status.as_ref(),
            self.diag.as_ref(),
            self.display.as_ref(),
        );
        if self.route() == Route::Diagnostics {
            self.diagnostics.compose(
                self.status.as_ref(),
                self.diag.as_ref(),
                self.display.as_ref(),
            );
        }
        // The account screen reads the same status. It takes the new session
        // and nothing else: the poll must not move the remote or throw away
        // half a typed address.
        if self.route() == Route::Account {
            self.account.refresh(self.status.as_ref());
        }

        if let Some(window) = self.window.upgrade() {
            window.set_vitals(vitals::read(self.diag.as_ref()));
        }
        self.paint();
    }

    /// Both answers, or whichever of them arrived. False when there was nothing
    /// in either, which is the loader's signal to ask again.
    /// The board as planned: its catalogues in the order they are shown. A
    /// catalogue still in the plan keeps what it showed until it answers
    /// again, so asking the board again never empties it; one no longer in
    /// it (another account, an addon removed) goes.
    fn board_planned(
        &mut self,
        load: u64,
        plan: Option<Vec<model::CatalogRow>>,
        library: Option<model::LibraryListing>,
    ) {
        if board_superseded(load) {
            return;
        }
        self.board_load = load;
        if library.is_some() {
            self.library_listing = library;
            // The library screen is built when the library changes, not
            // again for every catalogue that answers (`show_board`).
            self.build_library();
        }
        if let Some(plan) = plan {
            let before = self.board.clone();
            self.board = state::plan_board(std::mem::take(&mut self.board), plan);
            // A catalogue still showing what it had is shown until it answers
            // again (`plan_board`), and so is its say in "Günün Seçimi"; one
            // that answered with nothing is not laid out again to be taken
            // away: asked again, the board's geometry does not go back to
            // waiting.
            self.board_answered = state::answers_carried(&before, &self.board_answered, &self.board);
            self.board_pending = true;
            self.board_planned_load = load;
        }
        self.show_board();
    }

    fn library_answered(&mut self, load: u64) {
        if board_superseded(load) {
            return;
        }
        self.library_done_load = load;
        if self.board_gate.waiting() {
            self.paint();
        }
    }

    /// One catalogue of the board answered. A catalogue that failed keeps
    /// what it showed: it costs its own row and nothing else.
    fn board_row(
        &mut self,
        load: u64,
        index: usize,
        answer: Result<Vec<model::MetaPreview>, String>,
    ) {
        if board_superseded(load) || load != self.board_load {
            return;
        }
        let Some(row) = self.board.get_mut(index) else {
            return;
        };
        // A page "Günün Seçimi" has already had of this catalogue in this
        // load is its answer: a shelf's request failing after it takes
        // nothing from it.
        let has_page = self.spot_widened.contains(&(load, index)) && row.items.len() > state::RAIL_LIMIT;
        if let Some(answered) = self.board_answered.get_mut(index) {
            *answered = match (&answer, has_page) {
                (Ok(_), _) | (Err(_), true) => spotlight::Answer::Ready,
                (Err(_), false) => spotlight::Answer::Failed,
            };
        }
        // A failed one keeps what it showed; "Günün Seçimi" no longer
        // waits for it, and takes no titles from it.
        let answered = answer.is_ok();
        if let Ok(items) = answer {
            // A shelf's worth does not cut back a page "Günün Seçimi" has
            // already had of this catalogue in this load: the page holds it.
            let widened = self.spot_widened.contains(&(load, index))
                && items.len() == state::RAIL_LIMIT
                && row.items.len() > items.len();
            if !widened {
                row.items = items;
            }
        }
        self.show_board();
        // A catalogue "Günün Seçimi" has come to take its titles from since
        // the load was asked (it was turned on, or chosen, meanwhile).
        if answered {
            self.widen_spotlight_rows();
        }
    }

    /// Every catalogue of this load has answered or failed. True when the
    /// board has a catalogue on it, which is when the loader stops asking.
    fn board_done(&mut self, load: u64) -> bool {
        if board_superseded(load) || load != self.board_load {
            return true;
        }
        let from_catalogue = self.board.iter().any(|row| !row.items.is_empty());
        self.loading = !from_catalogue;
        // The load is over: a catalogue that is still empty leaves the board,
        // and a board with nothing at all is shown as nothing (the places
        // `show_board` held while it was on go).
        if std::mem::take(&mut self.board_pending)
            && (self.board.iter().any(|row| row.items.is_empty()) || self.compose_shelves().is_empty())
        {
            self.show_board();
        }
        if !from_catalogue {
            eprintln!(
                "mediabox-tv.load only this board's own library so far; still asking for the catalogue"
            );
        }
        from_catalogue
    }

    /// Draws the board from what has come so far: the library's shelf, then
    /// every catalogue that has answered with something, in the plan's order.
    /// The remote stays on the shelf and the title it was on (`Shelves::set`).
    ///
    /// A catalogue on the board is what makes the board final, not the
    /// library, which is read from a file and is therefore always there:
    /// conflating the two made a cold boot show three local files and no
    /// catalogue at all, with nothing asking again (see `spawn_loader`).
    fn show_board(&mut self) {
        let rows = model::HomeRows {
            rows: self.board.clone(),
        };
        let shelves = self.compose_shelves();
        // Nothing for now while the load is still on, the board on the
        // panel: its shelves keep their places, emptied (`hold_viewport`),
        // until the load says what is there.
        let holding = self.board_pending && self.media.presented() && matches!(self.route(), Route::Media | Route::Detail);
        if shelves.is_empty() && !holding {
            // Nothing to show is shown as nothing: an account whose plan is
            // empty does not keep the shelves of the one before it, and a
            // load that ends empty takes the places it held (`holding`).
            if !self.shelves.is_empty() || !self.media.shown().is_empty() {
                self.shelves = Vec::new();
                self.media.set_shelves(Vec::new());
                if let Some(window) = self.window.upgrade() {
                    window.set_media_rails(slint::ModelRc::from(self.media.rails()));
                }
                self.paint();
            }
            return;
        }
        if rows.rows.iter().any(|row| !row.items.is_empty()) {
            self.meter.data_arrived();
            // Whatever the last attempt said, there is a catalogue now.
            if let Some(window) = self.window.upgrade() {
                window.set_failed(false);
            }
        }

        self.shelves = shelves;

        // While the board is on the panel, the load does not add a shelf
        // above or among the ones in front of the viewer -- "İzlemeye devam
        // edin" answering late -- nor take one of them away -- a catalogue
        // ending empty: those are in their place the next time it is opened
        // (`hold_viewport`). Below them, the board is as it is.
        let mut next = self.board_shelves();
        if self.media.presented() && matches!(self.route(), Route::Media | Route::Detail) {
            next = screens::shelves::hold_viewport(self.media.shown(), next, self.media.row() + 3);
        }
        self.media.set_shelves(next);
        // Loaded behind the home screen, or behind a title's page before it
        // was ever up: the first screen's posters are decoded from disk now,
        // so that opening the board is not waiting on them.
        if (self.board_prewarmed && matches!(self.route(), Route::Home | Route::Boot))
            || (self.route() == Route::Detail && !self.media.presented())
        {
            self.media.sync_artwork(&mut self.images, &self.views);
        }

        if let Some(window) = self.window.upgrade() {
            window.set_media_rails(slint::ModelRc::from(self.media.rails()));
        }
        self.paint();
    }

    /// The board's shelves from what has come.
    fn compose_shelves(&self) -> Vec<state::Shelf> {
        let answered: Vec<bool> =
            self.board_answered.iter().map(|answer| *answer != spotlight::Answer::Waiting).collect();
        let rows = model::HomeRows {
            rows: state::laid_out(&self.board, &answered),
        };
        state::shelves_from(&rows, self.library_listing.as_ref(), self.board_pending)
    }

    /// Puts the remote back where it was before the display changed hands.
    /// What the appliance comes back to after a restart.
    ///
    /// The home screen, always. It is this product's opening screen — the
    /// launcher and the board's own vital signs — and an appliance
    /// that reappears three screens deep in a settings tree, or on a detail
    /// page for a film somebody finished last night, is not an appliance that
    /// has started: it is one that never finished what it was doing.
    ///
    /// This used to put the viewer back where they were, which produced a
    /// specific complaint and one real fault before it. The fault was Now
    /// Playing, restored with no player running, greeting somebody with a dead
    /// end and four transport buttons that did nothing; it was fixed by
    /// excluding that one screen, and the same reasoning applies to all of
    /// them. Nothing about a previous session is true at boot.
    ///
    /// A film that is genuinely still playing is a different matter and does
    /// not come through here: `watch_the_film` adopts any film on the plane
    /// four times a second — including one this interface did not start — and
    /// opens Now Playing itself. So that screen is reached when it is true,
    /// and never because a word was left in a file.
    fn restore(&mut self) {
        // Read and dropped: the file is still written, because the session
        // carries more than a screen name, but the screen name no longer
        // decides anything.
        let _ = self.resume.take();
        // One exception, and it is not a word left in a file from another
        // session: this interface handed a film to Kodi in this boot, and Kodi
        // has given the television back. The viewer returns to that title's
        // page -- the catalogue under it, so Back is the board -- as they
        // would to any page they had left for a moment.
        if let Some((kind, id)) = take_kodi_return() {
            eprintln!("mediabox-tv.kodi back from kodi: {kind} {id}");
            // Under it, and not painted: a board taken to be on the panel is
            // not given the shelves that come after (`show_board`), and
            // "İzlemeye devam edin" was missing from it (2026-12-24).
            self.prepare_media();
            self.stack.push(Route::Media);
            self.open_detail_for(&state::Item::bare(&kind, &id));
            return;
        }
        self.paint();
    }

    // ------------------------------------------------------------- the drawing

    fn paint(&mut self) {
        if self.board_gate.waiting() && self.board_settle(false) {
            return;
        }
        /// A screen onto the panel, and which one it replaced (`came-from`)
        /// before it, so the screen coming up knows where the eye was.
        fn show(window: &MediaBoxWindow, screen: &str) {
            let was = window.get_screen();
            if was != screen {
                // The board comes up afresh: its spotlight's backdrop comes
                // in from its first drawn frame (`@starting-style`).
                if screen == "media" {
                    window.set_media_entered(false);
                }
                window.set_came_from(was);
                window.set_screen(screen.into());
            }
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let route = self.route();
        self.apply_zoom(&window);
        self.pointer_sync();
        {
            let session = screens::account::Session::from_status(self.status.as_ref());
            let chip = window.global::<AccountChip>();
            chip.set_signed(session.authenticated);
            chip.set_email(session.email.into());
            let mut avatar = slint::Image::default();
            if let Some(url) = session.avatar.as_deref().filter(|_| session.authenticated) {
                let key = images::Key::new(url, state::POSTER_WIDTH);
                self.images.want(&key);
                avatar = self.images.get(&key).unwrap_or_default();
            }
            chip.set_avatar(avatar);
            chip.set_focus(if self.on_search_box() { self.account_focus } else { 0 });
        }
        // Live television is a film too, with its own overlays rather than a
        // film's controls.
        if route == Route::Live && self.live.is_some() {
            show(&window, "live");
            self.paint_live(&window);
            self.paint_sheet(&window);
            return;
        }
        // A film is drawn by the display controller on the window under this
        // one, so while one is playing this surface is transparent and carries
        // the film's own controls and nothing else. No screen answers to
        // "film", which is how the rest of the interface is kept off the panel.
        if self.here.is_some() {
            show(&window, "film");
            let open = self.controls_open();
            window.set_film_controls(open);
            if std::env::var_os("MEDIABOX_TV_TRACE_INPUT").is_some() {
                eprintln!("mediabox-tv.film paint controls={open}");
            }
            self.paint_now_playing(&window);
            self.paint_sheet(&window);
            return;
        }
        show(&window, route.name());
        // Quiet OS over the other face, once its scenes are there.
        if self.layout != layout::Layout::Quiet
            || window.get_layout() == self.layout.name()
            || spatial::ready_or(|| with_app(App::paint))
        {
            window.set_layout(self.layout.name().into());
        }

        self.paint_sheet(&window);

        // Off the sign-in form by any way (Back, Home, a route opened over
        // it): what was typed goes, and with it the panel's copies.
        if route != Route::Account && self.account.holds_secret() {
            self.account.forget_password();
            self.paint_account(&window);
        }

        match route {
            Route::Boot => {}
            Route::Home => self.paint_home(&window),
            Route::Media => self.paint_media(&window),
            Route::Search => self.paint_search(&window),
            Route::Discover => self.paint_discover(&window),
            Route::Library => self.paint_library(&window),
            Route::Detail => self.paint_detail(&window),
            Route::NowPlaying => self.paint_now_playing(&window),
            Route::Settings => self.paint_settings(&window),
            Route::MediaSettings => self.paint_media_settings(&window),
            Route::Account => self.paint_account(&window),
            Route::Diagnostics => self.paint_diagnostics(&window),
            Route::Wifi => self.paint_wifi(&window),
            Route::Bluetooth => self.paint_bluetooth(&window),
            Route::Live => {}
        }
    }

    /// Live television's overlays, from `screens::live`.
    fn paint_live(&mut self, window: &MediaBoxWindow) {
        use screens::live::{self as lv, Card, Layer};
        fn model<T: Clone + 'static>(items: Vec<T>) -> slint::ModelRc<T> {
            slint::ModelRc::new(slint::VecModel::from(items))
        }
        let rows_of = |tracks: &[screens::now_playing::Track]| -> Vec<lv::TrackRow> {
            tracks
                .iter()
                .map(|t| lv::TrackRow { id: t.id, label: t.label.clone(), detail: t.detail.clone(), selected: t.selected })
                .collect()
        };
        let (audio, subtitles) = (rows_of(&self.now.audio), rows_of(&self.now.subtitles));
        let opening = self
            .here
            .as_ref()
            .is_some_and(|playing| !playing.seen && playing.asked.elapsed() >= Duration::from_millis(1500));
        if self.live_monitor {
            self.live_monitor_painted = Some(Instant::now());
        }
        let Some(live) = self.live.as_mut() else {
            return;
        };
        live.audio = audio;
        live.subtitles = subtitles;
        let live = &*live;
        let at = Instant::now();
        let now = lv::utc_now();

        // A radio channel has no picture: black, and the reference's words.
        let radio = live.current_channel().is_some_and(|channel| channel.radio);
        window.set_live_dark(live.receiver_speaks() || live.stalled || radio);
        window.set_live_monitor_rows(model(if self.live_monitor {
            monitor::rows(&self.live_reports)
                .into_iter()
                .map(|(label, value, state)| LiveMonitorRow { label: label.into(), value: value.into(), state })
                .collect()
        } else {
            Vec::new()
        }));
        // Nothing is said while a channel opens (Sony: TUNING, no words);
        // only what is so -- no signal, a problem, a radio channel.
        let _ = opening;
        window.set_live_message(
            match &live.problem {
                Some(problem) => problem.clone(),
                None if radio => "Yalnızca ses".to_string(),
                None => String::new(),
            }
            .into(),
        );

        // The channel setup.
        window.set_live_setup_shown(live.layer == Layer::Setup);
        if live.layer == Layer::Setup {
            use screens::live::SetupStage;
            let rows = live.setup_rows();
            let title = match &live.setup.stage {
                SetupStage::Menu => "Kanal kurulumu",
                SetupStage::Settings => "TKGS ayarları",
                SetupStage::Manual => "Manuel tarama",
                SetupStage::Satellite => "Uydu taraması",
                SetupStage::Running(_) | SetupStage::ScanDone { .. } | SetupStage::Failed { scan: true, .. } if live.setup.satellite => "Uydu taraması",
                SetupStage::Running(run) => if run.scan { "Manuel tarama" } else { "Otomatik arama · TKGS" },
                SetupStage::TkgsDone { .. } => "Otomatik arama · TKGS",
                SetupStage::ScanDone { .. } | SetupStage::Failed { scan: true, .. } => "Manuel tarama",
                SetupStage::Failed { .. } => "Otomatik arama · TKGS",
            };
            let mut mhz = live.setup.manual.frequency.clone();
            // The found services by type, on the count's own line.
            let digital = |[tv, radio, data]: [u64; 3]| format!("Dijital kanallar · TV {tv} · Radyo {radio} · Veri {data}");
            // The signal and its quality as bars, SNR 15 dB a full one.
            let (mut signal, mut quality) = (-1.0f32, -1.0f32);
            // The card: the count large, what it is, then what is known of how.
            let (big, unit, line, note, progress) = match &live.setup.stage {
                SetupStage::Running(run) if run.scan => {
                    if run.carriers > 0 {
                        mhz = (run.frequency_khz / 1000).to_string();
                    }
                    signal = run.strength_pct.map_or(0.0, |s| s as f32 / 100.0);
                    quality = run.snr_db.filter(|_| run.locked).map_or(0.0, |snr| (snr as f32 / 15.0).clamp(0.0, 1.0));
                    let carrier = match (run.locked, run.snr_db) {
                        (true, Some(snr)) => format!("{mhz} MHz · %{} · {snr:.1} dB", run.strength_pct.unwrap_or(0)),
                        (true, None) => format!("{mhz} MHz · kilitlendi"),
                        (false, _) => format!("{mhz} MHz · sinyal aranıyor"),
                    };
                    if run.carriers > 0 {
                        (
                            run.kinds.iter().sum::<u64>().to_string(),
                            digital(run.kinds),
                            format!("Türksat 42E · Taşıyıcı {} / {} · {carrier}", run.carrier, run.carriers),
                            format!("%{}", 100 * run.carrier.saturating_sub(1) / run.carriers),
                            run.carrier.saturating_sub(1) as f32 / run.carriers as f32,
                        )
                    } else {
                        (run.found.to_string(), "kanal".to_string(), carrier, String::new(), -1.0)
                    }
                }
                SetupStage::Running(run) if !run.reading || run.expected == 0 => (
                    "…".to_string(),
                    "TKGS alınıyor".to_string(),
                    if run.reading { "Tablo bekleniyor".to_string() } else { "Alıcı ayarlanıyor".to_string() },
                    String::new(),
                    0.0,
                ),
                SetupStage::Running(run) => (
                    format!("%{}", run.sections * 100 / run.expected),
                    "TKGS alınıyor".to_string(),
                    format!("{} / {} bölüm", run.sections, run.expected),
                    String::new(),
                    run.sections as f32 / run.expected as f32,
                ),
                SetupStage::TkgsDone { television, radio, title } => (
                    (television + radio).to_string(),
                    "kanal".to_string(),
                    format!("{television} TV · {radio} radyo"),
                    title.clone(),
                    -1.0,
                ),
                SetupStage::ScanDone { found, added, .. } => (
                    if live.setup.satellite { live.setup.kinds.iter().sum::<u64>().to_string() } else { found.to_string() },
                    if live.setup.satellite { digital(live.setup.kinds) } else { "kanal".to_string() },
                    match (live.setup.satellite, *added) {
                        (true, _) => "Türksat 42E · Tarama tamamlandı".to_string(),
                        (false, 0) => format!("{mhz} MHz · yeni kanal yok"),
                        (false, added) => format!("{mhz} MHz · {added} yeni"),
                    },
                    String::new(),
                    -1.0,
                ),
                SetupStage::Failed { error, .. } => ("0".to_string(), "kanal".to_string(), error.clone(), String::new(), -1.0),
                SetupStage::Manual => {
                    if let Some((locked, strength, snr)) = live.setup.signal {
                        signal = strength.map_or(0.0, |s| s as f32 / 100.0);
                        quality = snr.filter(|snr| locked && *snr > -50.0).map_or(0.0, |snr| (snr as f32 / 15.0).clamp(0.0, 1.0));
                    }
                    Default::default()
                }
                SetupStage::Menu | SetupStage::Settings | SetupStage::Satellite => Default::default(),
            };
            window.set_live_setup_title(title.into());
            window.set_live_setup_card(rows.is_empty());
            window.set_live_setup_rows(model(
                rows.iter()
                    .map(|&row| {
                        let (label, value) = live.setup_row_text(row);
                        LivePanelRow { label: label.into(), value: value.into(), checked: false, enabled: live.setup_row_enabled(row) }
                    })
                    .collect(),
            ));
            window.set_live_setup_row(live.setup.focus as i32);
            window.set_live_setup_big(big.into());
            window.set_live_setup_unit(unit.into());
            window.set_live_setup_line(line.into());
            window.set_live_setup_note(note.into());
            window.set_live_setup_progress(progress);
            window.set_live_setup_signal(signal);
            window.set_live_setup_quality(quality);
            window.set_live_setup_actions(model(live.setup.actions().iter().map(|a| slint::SharedString::from(*a)).collect()));
            window.set_live_setup_focus(live.setup.focus as i32);
            // The number pad over the manual form.
            window.set_live_entry_shown(live.pad().is_some());
            if let Some(entry) = live.pad() {
                let (label, unit) = match entry.row {
                    screens::live::SetupRow::Frequency => ("Frekans", "MHz"),
                    _ => ("Sembol oranı", "kS/s"),
                };
                window.set_live_entry_label(label.into());
                window.set_live_entry_text(entry.text.clone().into());
                window.set_live_entry_unit(unit.into());
                window.set_live_entry_keys(model(
                    screens::live::ENTRY_PAD.iter().flatten().map(|k| slint::SharedString::from(*k)).collect(),
                ));
                window.set_live_entry_key((entry.key.0 * 3 + entry.key.1) as i32);
            }
        }

        // The banner.
        let banner = live.banner_shown(at).then(|| live.current_channel()).flatten();
        window.set_live_banner_shown(banner.is_some());
        if let Some(channel) = banner {
            let event = live.event_at(channel.service_id, now);
            window.set_live_banner_number(channel.number.to_string().into());
            window.set_live_banner_name(channel.name.clone().into());
            window.set_live_banner_title(event.map(|e| e.title.clone()).unwrap_or_default().into());
            window.set_live_banner_time(event.map(lv::span).unwrap_or_default().into());
            window.set_live_banner_progress(event.map_or(-1.0, |e| lv::progress(e, now)));
            window.set_live_banner_text(event.map(|e| e.text.clone()).unwrap_or_default().into());
            window.set_live_banner_tag(
                if channel.source == mediabox_core::LiveSource::Recording { "KAYIT" } else { "" }.into(),
            );
            window.set_live_banner_clock(lv::clock(now).into());
            window.set_live_banner_scrambled(channel.scrambled);
            window.set_live_banner_detail(live.banner_detail);
        }

        // The number entry.
        window.set_live_keypad_shown(live.layer == Layer::Keypad);
        if live.layer == Layer::Keypad {
            window.set_live_keypad_typed(live.keypad.typed.clone().into());
            window.set_live_keypad_rows(model(
                live.keypad
                    .candidates
                    .iter()
                    .map(|&i| LiveKeypadRow {
                        number: live.channels[i].number.to_string().into(),
                        name: live.channels[i].name.clone().into(),
                    })
                    .collect(),
            ));
            window.set_live_keypad_selected(live.keypad.selected as i32);
        }

        // The menu.
        window.set_live_menu_shown(live.layer == Layer::Menu);
        if live.layer == Layer::Menu {
            let selected = |tracks: &[lv::TrackRow]| tracks.iter().find(|t| t.selected).map(|t| t.label.clone());
            let rows = live
                .menu_rows()
                .into_iter()
                .map(|(title, cards)| LiveMenuRow {
                    title: title.into(),
                    cards: model(
                        cards
                            .into_iter()
                            .map(|card| {
                                let (title, sub, kind, number) = match card {
                                    Card::Guide => ("Program rehberi".to_string(), String::new(), "guide", String::new()),
                                    Card::ChannelList => {
                                        ("Kanal listesi".to_string(), format!("{} kanal", live.channels.len()), "list", String::new())
                                    }
                                    Card::Favorites => (
                                        "Favoriler".to_string(),
                                        match live.favorites.len() {
                                            0 => "Yok".to_string(),
                                            n => format!("{n} kanal"),
                                        },
                                        "favorites",
                                        String::new(),
                                    ),
                                    Card::Recent(sid) => {
                                        let channel = live.channel(sid);
                                        (
                                            channel.map(|c| c.name.clone()).unwrap_or_default(),
                                            live.event_at(sid, now).map(|e| e.title.clone()).unwrap_or_default(),
                                            "channel",
                                            channel.map(|c| c.number.to_string()).unwrap_or_default(),
                                        )
                                    }
                                    Card::Audio => (
                                        "Ses".to_string(),
                                        selected(&live.audio).unwrap_or_else(|| "Yok".into()),
                                        "audio",
                                        String::new(),
                                    ),
                                    Card::Subtitles => (
                                        "Altyazı".to_string(),
                                        selected(&live.subtitles).unwrap_or_else(|| "Kapalı".into()),
                                        "subtitles",
                                        String::new(),
                                    ),
                                    Card::Settings => ("TV ayarları".to_string(), String::new(), "settings", String::new()),
                                };
                                LiveCard { title: title.into(), sub: sub.into(), kind: kind.into(), number: number.into() }
                            })
                            .collect(),
                    ),
                })
                .collect();
            window.set_live_menu_rows(model(rows));
            window.set_live_menu_row(live.menu.row as i32);
            window.set_live_menu_col(live.menu.col as i32);
        }

        // The guide.
        window.set_live_guide_shown(live.layer == Layer::Guide);
        if live.layer == Layer::Guide {
            let g = live.guide_focus;
            let (start, end) = (g.start, g.start + lv::GUIDE_VIEW);
            let span = lv::GUIDE_VIEW as f32;
            let times = (0..)
                .map(|k| start + k * lv::HALF_HOUR)
                .take_while(|&t| t < end)
                .map(|t| LiveTime { label: lv::clock(t).into(), x: (t - start) as f32 / span })
                .collect();
            window.set_live_guide_times(model(times));
            window.set_live_guide_now_x(if now >= start && now < end { (now - start) as f32 / span } else { -1.0 });
            let focused = live.focused_entry();
            let rows = live
                .channels
                .iter()
                .enumerate()
                .skip(g.top)
                .take(lv::GUIDE_ROWS)
                .map(|(i, channel)| LiveGuideRow {
                    number: channel.number.to_string().into(),
                    name: channel.name.clone().into(),
                    current: live.current == Some(channel.service_id),
                    cells: model(
                        live.entries(channel.service_id, start, end)
                            .into_iter()
                            .map(|entry| LiveGuideCell {
                                x: (entry.start - start) as f32 / span,
                                w: (entry.end - entry.start) as f32 / span,
                                title: entry.event.as_ref().map_or("Bilgi yok".to_string(), |e| e.title.clone()).into(),
                                gap: entry.event.is_none(),
                                on_now: entry.start <= now && now < entry.end && entry.event.is_some(),
                                focused: i == g.row && entry.start <= g.at && g.at < entry.end,
                            })
                            .collect(),
                    ),
                })
                .collect();
            window.set_live_guide_rows(model(rows));
            let event = focused.as_ref().and_then(|entry| entry.event.as_ref());
            window.set_live_guide_detail_title(
                match (&focused, event) {
                    (_, Some(e)) => e.title.clone(),
                    (Some(_), None) => "Bilgi yok".to_string(),
                    _ => String::new(),
                }
                .into(),
            );
            window.set_live_guide_detail_time(event.map(lv::span).unwrap_or_default().into());
            window.set_live_guide_detail_text(event.map(|e| e.text.clone()).unwrap_or_default().into());
            window.set_live_guide_note(
                if live.has_any_guide() {
                    ""
                } else {
                    "Program bilgisi yok: bu kanalların yayın akışı (EIT) henüz alınmadı."
                }
                .into(),
            );
        }

        // A side panel.
        let panel = match live.layer {
            Layer::Panel(panel) => Some(panel),
            _ => None,
        };
        window.set_live_panel_shown(panel.is_some());
        if let Some(panel) = panel {
            let rows = live.panel_rows(panel, now);
            let top = live.panel.top;
            window.set_live_panel_title(panel.title().into());
            window.set_live_panel_above(top > 0);
            window.set_live_panel_below(top + lv::PANEL_ROWS < rows.len());
            window.set_live_panel_focus(live.panel.focus as i32 - top as i32);
            window.set_live_panel_rows(model(
                rows.into_iter()
                    .skip(top)
                    .take(lv::PANEL_ROWS)
                    .map(|r| LivePanelRow {
                        label: r.label.into(),
                        value: r.value.into(),
                        checked: r.checked,
                        enabled: r.enabled,
                    })
                    .collect(),
            ));
        }
    }

    fn paint_sheet(&mut self, window: &MediaBoxWindow) {
        let Some(sheet) = self.sheet.as_ref() else {
            window.set_sheet_open(false);
            return;
        };
        window.set_sheet_open(true);
        window.set_sheet_title(sheet.title().into());

        match sheet {
            Sheet::Power { index, television, across } => {
                window.set_sheet_kind("power".into());
                window.set_sheet_index(*index as i32);
                set_sheet_rows(
                    window,
                    screens::power::choices(*television, *across)
                        .iter()
                        .map(|choice| SheetRow {
                            label: choice.label().into(),
                            hint: choice.hint().into(),
                            mark: choice.mark().into(),
                            tone: if choice.destructive() {
                                "bad".into()
                            } else {
                                "".into()
                            },
                        })
                        .collect::<Vec<_>>(),
                );
            }
            Sheet::Resume { at, index } => {
                // The power sheet's shape: rows, one under the other.
                window.set_sheet_kind("list".into());
                window.set_sheet_index(*index as i32);
                set_sheet_rows(window, vec![
                    SheetRow {
                        label: "Kaldığın yerden devam et".into(),
                        hint: screens::now_playing::timecode(*at).into(),
                        tone: "".into(),
                        mark: "".into(),
                    },
                    SheetRow {
                        label: "Baştan başla".into(),
                        hint: "".into(),
                        tone: "".into(),
                        mark: "".into(),
                    },
                ]);
            }
            Sheet::Player { index, .. } => {
                window.set_sheet_kind("list".into());
                window.set_sheet_index(*index as i32);
                set_sheet_rows(window, vec![
                    SheetRow {
                        label: "MediaBox".into(),
                        hint: "Bu cihazın oynatıcısı, Ayarlar'daki altyazı ve ses ile".into(),
                        tone: "".into(),
                        mark: "".into(),
                    },
                    SheetRow {
                        label: "Kodi".into(),
                        hint: "Televizyon Kodi'ye geçer".into(),
                        tone: "".into(),
                        mark: "".into(),
                    },
                ]);
            }
            Sheet::Peer { choices, index, .. } => {
                window.set_sheet_kind("list".into());
                window.set_sheet_index(*index as i32);
                set_sheet_rows(
                    window,
                    choices
                        .iter()
                        .map(|choice| SheetRow {
                            label: choice.label.into(),
                            hint: choice.value.clone().into(),
                            tone: "".into(),
                            mark: "".into(),
                        })
                        .collect::<Vec<_>>(),
                );
            }
            Sheet::Confirm { yes, .. } | Sheet::ConfirmPeer { yes, .. } => {
                // A question over the appliance's power state wears the power
                // sheet's face under Quiet OS (ui/quiet/power.slint).
                let power = match sheet {
                    Sheet::Confirm { action: Action::Restart, .. } => "restart",
                    Sheet::Confirm { action: Action::Shutdown, .. } => "power",
                    _ => "",
                };
                window.set_sheet_index(i32::from(*yes));
                // A download is not a loss: said as what it does, not in red.
                let fetch = matches!(sheet, Sheet::Confirm { action: Action::FetchSubtitle, .. });
                let use_kept = matches!(sheet, Sheet::Confirm { action: Action::UseSubtitle, .. });
                // Under Quiet OS a subtitle's question is its own scene
                // (quiet/question.slint): the question, then the release it
                // is about, then what it costs, each on its line.
                let quiet = self.layout == layout::Layout::Quiet;
                let kind = match (power.is_empty(), fetch, use_kept, quiet) {
                    (false, ..) => "power-confirm",
                    (true, true, _, true) => "subtitle-fetch",
                    (true, _, true, true) => "subtitle-use",
                    _ => "confirm",
                };
                window.set_sheet_kind(kind.into());
                if kind.starts_with("subtitle-") {
                    let question = sheet.title();
                    let (title, note) = question.split_once(" · ").unwrap_or((question.as_str(), ""));
                    window.set_sheet_title(title.into());
                    window.set_sheet_note(note.into());
                    let detail = self
                        .now
                        .pending_fetch
                        .as_ref()
                        .and_then(|key| self.now.subtitles.iter().find(|track| track.key == *key))
                        .map(|track| format!("{} · {}", track.group, track.name))
                        .unwrap_or_default();
                    window.set_sheet_detail(detail.into());
                }
                set_sheet_rows(window, vec![
                    SheetRow {
                        label: "Vazgeç".into(),
                        hint: "".into(),
                        tone: "".into(),
                        mark: "".into(),
                    },
                    SheetRow {
                        label: if fetch { "İndir" } else if use_kept { "Kullan" } else { "Evet" }.into(),
                        hint: "".into(),
                        tone: if fetch || use_kept { "" } else { "bad" }.into(),
                        mark: power.into(),
                    },
                ]);
            }
        }
    }

    fn paint_home(&mut self, window: &MediaBoxWindow) {
        window.set_focus_col(self.home.column() as i32);
        self.remember();
    }

    fn paint_search(&mut self, window: &MediaBoxWindow) {
        use screens::search::Pane;
        let search = &mut self.search;
        window.set_search_query(search.query.clone().into());
        window.set_search_note(search.note.clone().into());
        window.set_search_searching(search.searching);
        window.set_search_pane(match search.pane {
            Pane::Keys => 0,
            Pane::List => 1,
            Pane::Results => 2,
            Pane::Box => 3,
            Pane::Places => 4,
        });
        window.set_search_editing(search.editing);
        window.set_search_place(search.place as i32);
        window.set_search_key_row(search.key_row as i32);
        window.set_search_key_col(search.key_col as i32);

        let keys: Vec<KeyRow> = search
            .keys()
            .iter()
            .map(|row| KeyRow {
                keys: slint::ModelRc::new(slint::VecModel::from(
                    row.iter()
                        .map(|cap| KeyCap {
                            label: cap.label(false).into(),
                            span: cap.span() as i32,
                        })
                        .collect::<Vec<_>>(),
                )),
            })
            .collect();
        window.set_search_keys(slint::ModelRc::new(slint::VecModel::from(keys)));

        let showing = search.showing_results();
        window.set_search_showing_results(showing);
        let entries: Vec<SearchEntry> = search
            .entries()
            .into_iter()
            .map(|entry| SearchEntry {
                text: entry.text.into(),
                detail: entry.detail.into(),
                earlier: entry.earlier,
            })
            .collect();
        window.set_search_entries(slint::ModelRc::new(slint::VecModel::from(entries)));
        window.set_search_list_index(search.list_index as i32);

        search_artwork(search, &mut self.images, &self.views);
        window.set_search_rails(slint::ModelRc::from(search.results.rails.clone()));
        window.set_search_rail_row(search.results.row as i32);
        window.set_search_rail_col(search.results.column() as i32);
        window.set_search_rail_cols(slint::ModelRc::new(slint::VecModel::from(search.results.columns())));
    }

    fn paint_library(&mut self, window: &MediaBoxWindow) {
        use screens::library::{Zone, SORTS};
        let library = &self.library;
        window.set_library_tabs(strings(library.sections.iter().map(|s| s.title.clone())));
        window.set_library_tab(library.tab as i32);
        window.set_library_type_open(library.type_open.map(|i| i as i32).unwrap_or(-1));
        window.set_library_sorts(strings(SORTS.iter().map(|s| s.label().to_string())));
        window.set_library_sort(SORTS.iter().position(|s| *s == library.sort).unwrap_or(0) as i32);
        window.set_library_sortable(library.sortable());
        window.set_library_zone(match library.zone {
            Zone::Filters => 0,
            Zone::Grid => 1,
            Zone::Menu => 2,
            Zone::Places => 3,
            Zone::Search => 4,
        });
        window.set_library_filter(library.tab_focus as i32);
        window.set_library_actions(strings(library.actions().iter().map(|a| a.label().to_string())));
        window.set_library_action(library.action as i32);
        window.set_library_place(library.place as i32);
        window.set_library_index(library.index() as i32);
        window.set_library_columns(self.library.columns as i32);

        let anchor = self.grid_anchor(self.library.index(), self.library.columns);
        let tiles = grid_posters(
            &mut self.images,
            self.library.items(),
            anchor,
            self.library.columns,
            true,
        );
        window.set_library_items(slint::ModelRc::new(slint::VecModel::from(tiles)));
    }

    fn paint_detail(&mut self, window: &MediaBoxWindow) {
        let Some(detail) = self.detail.as_ref() else {
            return;
        };

        window.set_detail_title(detail.meta.name.clone().into());
        window.set_detail_facts(strings(detail.facts().into_iter()));
        window.set_detail_imdb(detail.has_rating());
        window.set_detail_summary(detail.meta.description.clone().unwrap_or_default().into());
        // The record is 50rem wide, as stremio-web's hero is.
        let (links, label) = detail.link_lines(50.0);
        window.set_detail_links(slint::ModelRc::new(slint::VecModel::from(links)));
        window.set_detail_links_label(label);
        window.set_detail_pending(detail.pending);
        window.set_detail_record_loaded(detail.record_loaded);
        window.set_detail_backdrop_on(
            detail.record_loaded
                && detail.meta.background.as_deref().is_some_and(|url| !url.is_empty()),
        );

        let faces = detail.action_faces();
        window.set_detail_actions(strings(faces.iter().map(|f| f.0.clone())));
        window.set_detail_marks(strings(faces.iter().map(|f| f.1.to_string())));
        window.set_detail_cuts(strings(faces.iter().map(|f| f.2.to_string())));
        window.set_detail_enabled(slint::ModelRc::new(slint::VecModel::from(detail.enabled())));
        window.set_detail_on_mark(detail.on_mark);

        if !self.detail_source_rows_bound {
            self.detail_source_rows_bound = true;
            window.set_detail_sources(slint::ModelRc::from(self.detail_source_rows.clone()));
        }
        let rows = detail.rows_for_display();
        let ids: Vec<Value> =
            detail.shown().into_iter().filter_map(|index| detail.sources.get(index)).map(|source| source.raw.clone()).collect();
        // A press on a line whose source is no longer the one it went down
        // on clicks nothing: a browser's click needs the press and the
        // release on the same element, and a list that moved under the
        // button has put another one there.
        if let pointer::Phase::Pressed { hit: Some(pointer::Hit::Target(pointer::Zone::DetailSources, at)), .. } =
            self.gesture.phase()
            && self.detail_source_ids.get(at) != ids.get(at)
        {
            self.gesture.cancel();
        }
        self.detail_source_ids = ids;
        sync_rows(&self.detail_source_rows, rows);
        window.set_detail_note(detail.note.clone().into());
        window.set_detail_col(detail.action as i32);
        window.set_detail_on_sources(detail.pane == detail::Pane::Sources);

        // A series: the seasons and episodes, in the column, until an episode
        // is chosen.
        let series = detail.is_series();
        window.set_detail_show_episodes(series && detail.pane != detail::Pane::Sources);
        window.set_detail_on_episodes(detail.pane == detail::Pane::Episodes);
        window.set_detail_on_seasons(detail.on_seasons);
        window.set_detail_seasons(strings(detail.season_labels().into_iter()));
        window.set_detail_season_index(detail.season_index() as i32);
        window.set_detail_episode_focus(detail.episode_focus as i32);
        window.set_detail_episode_heading(
            if series { detail.episode_heading() } else { String::new() }.into(),
        );
        let mut rows = detail.episode_rows(&detail::today());
        // Stills for the episodes near the remote, and none for the rest:
        // a season of twenty is twenty pictures nobody is looking at.
        let episodes = detail.episodes();
        // Where a pointer moved the list, the rows it shows.
        let near = self
            .views
            .first(pointer::Zone::DetailEpisodes, -1)
            .map_or(detail.episode_focus, |first| first + 3);
        for (index, row) in rows.iter_mut().enumerate() {
            if index.abs_diff(near) > 6 {
                continue;
            }
            let Some(video) = episodes.get(index) else {
                continue;
            };
            let Some(url) = video.thumbnail.clone().filter(|url| !url.is_empty()) else {
                continue;
            };
            // `hidesSpoiler`: an episode -- a season and a number -- not
            // watched, with "İzlenmemiş bölümlerin resmini bulanıklaştır".
            let spoiler = self.ui_prefs.hide_spoilers
                && video.season.is_some()
                && video.episode.is_some()
                && !row.watched;
            let key = images::Key::new(&url, state::THUMBNAIL_WIDTH);
            self.images.want(&key);
            if let Some(art) = self.images.get(&key) {
                row.art = if spoiler { spoiler_art(&mut self.spoilers, &url, &art) } else { art };
                row.blurred = spoiler;
            }
        }
        window.set_detail_episodes(slint::ModelRc::new(slint::VecModel::from(rows)));
        window.set_detail_on_filter(detail.on_filter);
        window.set_detail_filter_open(detail.filter_open);
        window.set_detail_filter_focus(detail.filter_focus as i32);
        window.set_detail_source_focus(detail.source_focus as i32);
        let mut providers: Vec<String> = vec!["Tümü".into()];
        providers.extend(detail.providers());
        window.set_detail_providers(strings(providers.into_iter()));
        window.set_detail_provider(detail.provider as i32);

        // A title with a logo waits for it, rather than showing its name
        // and swapping the name for the logo a moment later.
        let mut logo_pending = false;
        if let Some(url) = detail.meta.logo.clone().filter(|url| !url.is_empty()) {
            // Decoded as wide as stremio-web's own logo (`logo/medium`,
            // 800 px), which it draws at most 30rem across.
            let key = images::Key::new(&url, LOGO_WIDTH);
            self.images.want(&key);
            match &self.detail_logo {
                Some((held, art)) if *held == url => window.set_detail_logo(art.clone()),
                _ => match self.images.get(&key) {
                    Some(art) => {
                        let inked = art
                            .to_rgba8()
                            .and_then(|buffer| images::ink(&buffer))
                            .map(slint::Image::from_rgba8)
                            .unwrap_or(art);
                        self.detail_logo = Some((url, inked.clone()));
                        window.set_detail_logo(inked);
                    }
                    None => logo_pending = true,
                },
            }
        }
        window.set_detail_logo_pending(logo_pending);

        // The poster is almost always a cache hit: the shelf this screen was
        // opened from decoded it at the same width a moment ago.
        if let Some(url) = detail.meta.poster.clone() {
            let key = images::Key::new(&url, state::POSTER_WIDTH);
            self.images.want(&key);
            if let Some(art) = self.images.get(&key) {
                window.set_detail_poster(art);
            }
        }

        // The backdrop is the full record's own, faded in once it is decoded;
        // until then the page is on the interface's own background, as the
        // reference's is. Never the catalogue's picture or the poster in the
        // meantime -- that was a second picture swapped in a moment later.
        if let Some(url) = detail
            .meta
            .background
            .clone()
            .filter(|url| detail.record_loaded && !url.is_empty())
        {
            let key = images::Key::new(&url, state::BACKDROP_WIDTH);
            self.images.want(&key);
            if self.detail_backdrop.as_deref() != Some(url.as_str()) {
                if let Some(art) = self.images.get(&key) {
                    self.detail_backdrop = Some(url);
                    // Under the stream panel, as its backdrop filter shows it.
                    if let Some(buffer) = art.to_rgba8() {
                        window.set_detail_art_frosted(slint::Image::from_rgba8(images::frosted(&buffer, 1920.0)));
                    }
                    // Into the slot the fade goes to, so it fades in.
                    self.detail_fade = if self.detail_fade > 0.5 { 0.0 } else { 1.0 };
                    if self.detail_fade > 0.5 {
                        window.set_detail_art_b(art);
                    } else {
                        window.set_detail_art_a(art);
                    }
                }
            }
        }
        window.set_detail_fade(self.detail_fade);

        self.remember();
    }

    fn paint_now_playing(&mut self, window: &MediaBoxWindow) {
        self.now.player_groups = self.player_groups().iter().map(|(_, rows)| rows.len()).collect();
        let now = &self.now;
        window.set_np_title(now.title.clone().into());
        window.set_np_subtitle(now.subtitle.clone().into());
        window.set_np_note(now.note.clone().into());
        // The opening message, and only while a film really is opening: from
        // the press until the first frame lands. The note itself is drawn
        // with the controls, and the controls are shut at exactly that
        // moment, so the player overlay is given it separately.
        let waiting = match self.here.as_ref() {
            Some(playing) if self.now.film && !playing.seen => self.now.note.clone(),
            _ => String::new(),
        };
        window.set_np_waiting(waiting.into());
        window.set_np_surface(now.surface.clone().into());
        window.set_np_elapsed(screens::now_playing::timecode(now.elapsed_seconds).into());
        // An unknown length is drawn as unknown. The bar stays empty with it:
        // `progress` is zero without a duration, which is the truth.
        window.set_np_duration(if now.duration_known() {
            screens::now_playing::timecode(now.duration_seconds).into()
        } else {
            slint::SharedString::from("—")
        });
        window.set_np_progress(now.progress());
        window.set_np_focus(now.focus as i32);
        window.set_np_row(match now.row {
            screens::now_playing::Row::Bar => 0,
            screens::now_playing::Row::Controls => 1,
        });
        // The tick's own time, while it is being moved. Empty the rest of the
        // time, which is how the line knows to show the film's.
        window.set_np_scrub(match now.scrub {
            Some(seconds) => screens::now_playing::timecode(seconds).into(),
            None => slint::SharedString::new(),
        });

        let playing = now.playing();
        window.set_np_actions(strings(
            screens::now_playing::CONTROLS
                .iter()
                .map(|control| control.label(playing).to_string()),
        ));
        window.set_np_controls(slint::ModelRc::new(slint::VecModel::from(
            screens::now_playing::CONTROLS
                .iter()
                .map(|control| NpControl {
                    label: control.label(playing).into(),
                    mark: control.mark(playing).into(),
                })
                .collect::<Vec<_>>(),
        )));
        // The film's own row: two layers a mark, and the hairlines between the
        // groups. Drawn for the film screen; the Kodi screen reads the four
        // controls above.
        use screens::now_playing::{FILM_CONTROLS, FILM_RULES, Menu, SPEEDS};
        window.set_np_marks(strings(
            FILM_CONTROLS
                .iter()
                .map(|control| control.fill(playing).to_string()),
        ));
        window.set_np_lines(strings(
            FILM_CONTROLS
                .iter()
                .map(|control| control.line().to_string()),
        ));
        window.set_np_rules(slint::ModelRc::new(slint::VecModel::from(
            FILM_RULES.iter().map(|at| *at as i32).collect::<Vec<_>>(),
        )));
        window.set_np_pill(now.pill.clone().into());
        window.set_np_menu_note(
            if now.menu == screens::now_playing::Menu::Subtitles {
                now.subtitle_note()
            } else {
                String::new()
            }
            .into(),
        );

        // The panels, grouped the way the reference groups them: the languages
        // in the first column and that language's own tracks in the second.
        // Four English audio tracks are one row saying "English" and four rows
        // beside it, not four rows all saying the same word.
        let settings_groups = if now.menu == Menu::Settings { self.player_groups() } else { Vec::new() };
        let mut track_rows: Vec<Option<usize>> = Vec::new();
        let tracks_all: Vec<MenuRow> = if now.menu == Menu::Settings {
            settings_groups
                .get(now.menu_focus)
                .map(|(_, rows)| {
                    rows.iter()
                        .map(|row| MenuRow {
                            label: row.label.clone().into(),
                            detail: row.detail.clone().into(),
                            active: row.active,
                            kept: false,
                            header: false,
                            star: false,
                            bad: false,
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else if now.menu == Menu::Subtitles {
            // Under the heading of where they came from, each row only what
            // tells it from the others: the release, a star on the
            // provider's pick, the tray on one kept from before.
            let mut rows = Vec::new();
            let mut map = Vec::new();
            let tracks = now.tracks();
            let order = now.tracks_of_language();
            for (at, index) in order.iter().enumerate() {
                let track = &tracks[*index];
                if at == 0 || tracks[order[at - 1]].group != track.group {
                    let metered = order
                        .iter()
                        .map(|i| &tracks[*i])
                        .any(|t| t.group == track.group && (t.metered || t.viewer_only));
                    let heading = match (metered, now.subtitle_remaining) {
                        (true, Some(0)) => format!("{} · bugünkü hak doldu", track.group),
                        (true, Some(left)) => format!("{} · {left} indirme hakkı", track.group),
                        _ => track.group.clone(),
                    };
                    rows.push(MenuRow {
                        label: heading.into(),
                        detail: "".into(),
                        active: false,
                        kept: false,
                        header: true,
                        star: false,
                        bad: false,
                    });
                    map.push(None);
                }
                rows.push(MenuRow {
                    label: track.name.clone().into(),
                    detail: "".into(),
                    active: track.selected,
                    kept: track.kept,
                    header: false,
                    star: track.recommended,
                    bad: !track.refusal.is_empty(),
                });
                map.push(Some(at));
            }
            track_rows = map;
            rows
        } else {
            now.tracks_of_language()
                .into_iter()
                .filter_map(|index| now.tracks().get(index))
                .map(|track| MenuRow {
                    label: track.detail.clone().into(),
                    detail: "".into(),
                    active: track.selected,
                    kept: track.kept,
                    header: false,
                    star: false,
                    bad: false,
                })
                .collect()
        };
        // Where the remote is among the rows drawn: headings are not stops.
        let track_focus = if track_rows.is_empty() {
            now.menu_track_focus
        } else {
            track_rows.iter().position(|row| *row == Some(now.menu_track_focus)).unwrap_or(0)
        };
        // Long columns scroll: only what fits is drawn, and the focus is
        // given relative to it.
        let pinned = self.pointer.shown();
        let track_first = self.windows.first(
            pointer::Zone::PlayerTracks,
            screens::now_playing::menu_window(tracks_all.len(), track_focus),
            tracks_all.len(),
            screens::now_playing::MENU_VISIBLE,
            pinned,
        );
        let tracks_shown: Vec<MenuRow> = tracks_all
            .into_iter()
            .skip(track_first)
            .take(screens::now_playing::MENU_VISIBLE)
            .collect();

        let languages = |tracks: &[screens::now_playing::Track], lead: Option<&str>| {
            let names = now.languages_of(tracks);
            let mut rows: Vec<MenuRow> = Vec::new();
            if let Some(lead) = lead {
                rows.push(MenuRow {
                    label: lead.into(),
                    detail: "".into(),
                    active: !tracks.iter().any(|track| track.selected),
                    kept: false,
                    header: false,
                    star: false,
                    bad: false,
                });
            }
            rows.extend(names.iter().map(|name| {
                MenuRow {
                    label: name.clone().into(),
                    detail: "".into(),
                    active: tracks
                        .iter()
                        .any(|track| track.selected && track.label == *name),
                    kept: false,
                    header: false,
                    star: false,
                    bad: false,
                }
            }));
            rows
        };

        let (name, rows, side): (&str, Vec<MenuRow>, Option<(String, String)>) = match now.menu {
            Menu::None => ("", Vec::new(), None),
            Menu::Subtitles => (
                "subtitles",
                languages(&now.subtitles, Some("Etkisizleştirildi")),
                Some(("Gecikme".into(), seconds_shown(now.sub_delay))),
            ),
            Menu::Audio => (
                "audio",
                languages(&now.audio, None),
                Some(("Ses gecikmesi".into(), seconds_shown(now.audio_delay))),
            ),
            Menu::Speed => (
                "speed",
                SPEEDS
                    .iter()
                    .map(|value| MenuRow {
                        // The reference's own spelling: a quarter step keeps
                        // its second digit, a half step does not.
                        label: if (value * 100.0).round() as i64 % 10 == 0 {
                            format!("{value:.1}x")
                        } else {
                            format!("{value:.2}x")
                        }
                        .into(),
                        detail: "".into(),
                        active: (value - now.speed).abs() < 0.01,
                        kept: false,
                        header: false,
                        star: false,
                        bad: false,
                    })
                    .collect(),
                None,
            ),
            // The groups; the settings of the one the remote is on are the
            // second column (`tracks_shown`).
            Menu::Settings => (
                "settings",
                settings_groups
                    .iter()
                    .map(|(group, _)| MenuRow {
                        label: group.label().into(),
                        detail: "".into(),
                        active: false,
                        kept: false,
                        header: false,
                        star: false,
                        bad: false,
                    })
                    .collect(),
                None,
            ),
            Menu::Player => (
                "player",
                ["MediaBox", "Kodi"]
                    .iter()
                    .enumerate()
                    .map(|(index, label)| MenuRow {
                        label: (*label).into(),
                        detail: "".into(),
                        active: index == 0,
                        kept: false,
                        header: false,
                        star: false,
                        bad: false,
                    })
                    .collect(),
                None,
            ),
        };
        let first = self.windows.first(
            pointer::Zone::PlayerMenu,
            screens::now_playing::menu_window(rows.len(), now.menu_focus),
            rows.len(),
            screens::now_playing::MENU_VISIBLE,
            pinned,
        );
        self.np_menu_window = (first, track_first);
        window.set_np_menu_above(first > 0);
        window.set_np_menu_below(first + screens::now_playing::MENU_VISIBLE < rows.len());
        let rows: Vec<MenuRow> = rows.into_iter().skip(first).take(screens::now_playing::MENU_VISIBLE).collect();
        // In the model it has: a new one makes every row again, and the
        // name the remote is on would start its round over at each status.
        if !refresh(&window.get_np_menu_tracks(), &tracks_shown) {
            window.set_np_menu_tracks(slint::ModelRc::new(slint::VecModel::from(tracks_shown)));
        }
        window.set_np_menu_track_focus(track_focus as i32 - track_first as i32);
        self.np_track_rows = track_rows;
        // A question over the panel stands alone: the panel is back, where
        // it was, once it is answered.
        window.set_np_menu(if self.sheet.is_some() { "" } else { name }.into());
        window.set_np_menu_title(
            match now.menu {
                Menu::Subtitles => "Altyazılar",
                Menu::Audio => "Ses",
                Menu::Speed => "Oynatma Hızı",
                Menu::Settings => "Ayarlar",
                Menu::Player => "Oynatıcı",
                Menu::None => "",
            }
            .into(),
        );
        if !refresh(&window.get_np_menu_rows(), &rows) {
            window.set_np_menu_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
        }
        window.set_np_menu_focus(now.menu_focus as i32 - first as i32);
        window.set_np_menu_column(now.menu_column as i32);
        let (side_label, side_value) = side.unwrap_or_default();
        window.set_np_menu_side_label(side_label.into());
        window.set_np_menu_side_value(side_value.into());

        window.set_np_technical(slint::ModelRc::new(slint::VecModel::from(
            now.technical
                .iter()
                .map(|(label, value)| TechRow {
                    label: label.clone().into(),
                    value: value.clone().into(),
                    tone: "".into(),
                })
                .collect::<Vec<_>>(),
        )));

        let art = now.backdrop.clone().or_else(|| now.artwork.clone());
        if let Some(url) = art {
            let key = images::Key::new(&url, state::BACKDROP_WIDTH);
            self.images.want(&key);
            if let Some(art) = self.images.get(&key) {
                window.set_np_art(art);
            }
        }
        // Wanted at poster width: it is drawn at about a fifth of the panel
        // and the shelf it was opened from has usually decoded it already.
        if let Some(url) = now.logo.clone() {
            let key = images::Key::new(&url, state::POSTER_WIDTH);
            self.images.want(&key);
            if let Some(logo) = self.images.get(&key) {
                window.set_np_logo(logo);
            }
        }
    }

    fn paint_settings(&mut self, window: &MediaBoxWindow) {
        window.set_settings_sections(slint::ModelRc::new(slint::VecModel::from(
            self.settings
                .groups
                .iter()
                .map(|group| SettingNav {
                    label: group.title.clone().into(),
                    icon: group.icon.into(),
                    blurb: group.blurb.into(),
                })
                .collect::<Vec<_>>(),
        )));
        window.set_settings_section(self.settings.section as i32);
        window.set_settings_on_sections(self.settings.pane == screens::settings::Pane::Sections);
        window.set_settings_row(self.settings.row_index() as i32);
        let page = self.settings.page();
        window.set_settings_page(self.settings.page_label().into());
        window.set_settings_page_icon(page.map_or("", |page| page.icon()).into());
        window.set_settings_scene(self.settings.scene().into());
        let (title, blurb) = self.settings.heading();
        window.set_settings_title(title.into());
        window.set_settings_blurb(blurb.into());
        let rows = setting_rows(self.settings.rows());
        // Quiet OS keeps the rows it has and changes what changed: a switch
        // whose row is built over again has nothing to slide from.
        if self.layout != layout::Layout::Quiet || !refresh(&window.get_settings_rows(), &rows) {
            window.set_settings_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
        }
        let choice = self.settings.choice_view();
        window.set_settings_choice_open(choice.is_some());
        if let Some(choice) = choice {
            window.set_settings_choice_title(choice.title.into());
            window.set_settings_choice_note(choice.note.into());
            window.set_settings_choice_focus(choice.focus as i32);
            window.set_settings_choice(slint::ModelRc::new(slint::VecModel::from(
                choice
                    .items
                    .into_iter()
                    .enumerate()
                    .map(|(index, (title, sub, selected))| ChoiceItem {
                        title: title.into(),
                        sub: sub.into(),
                        selected,
                        focused: index == choice.focus,
                        enabled: true,
                        badge: "".into(),
                        badge_tone: "".into(),
                        now: false,
                    })
                    .collect::<Vec<_>>(),
            )));
        }
        self.paint_cooling(window);
        self.paint_output(window);
        self.paint_ethernet(window);
        self.paint_audio(window);
    }

    fn paint_audio(&self, window: &MediaBoxWindow) {
        let on = self.settings.is_audio();
        window.set_settings_audio(on);
        if !on {
            return;
        }
        let view = self.settings.audio.view();
        fn model<T: Clone + 'static>(items: Vec<T>) -> slint::ModelRc<T> {
            slint::ModelRc::new(slint::VecModel::from(items))
        }
        let mut next = AudioView {
            available: view.available,
            message: view.message.into(),
            cards: model(
                view.cards
                    .into_iter()
                    .map(|card| AudioCard {
                        icon: card.icon.into(),
                        label: card.label.into(),
                        hint: card.hint.into(),
                        value: card.value.into(),
                        kind: card.kind.into(),
                        focused: card.focused,
                        enabled: card.enabled,
                    })
                    .collect(),
            ),
            note: view.note.into(),
            current_title: view.current_title.into(),
            current_line: view.current_line.into(),
            current_badges: model(
                view.current_badges
                    .into_iter()
                    .map(|(text, tone)| Badge { text: text.into(), tone: tone.into() })
                    .collect(),
            ),
            current_rows: model(
                view.current_rows
                    .into_iter()
                    .map(|(label, value)| InfoLine { label: label.into(), value: value.into(), tone: "".into() })
                    .collect(),
            ),
            picker_open: view.picker_open,
            picker_title: view.picker_title.into(),
            picker: model(
                view.picker
                    .into_iter()
                    .map(|option| ChoiceItem {
                        title: option.title.into(),
                        sub: option.sub.into(),
                        selected: option.selected,
                        focused: option.focused,
                        enabled: true,
                        badge: "".into(),
                        badge_tone: "".into(),
                        now: false,
                    })
                    .collect(),
            ),
            picker_focus: view.picker_focus as i32,
            volume: view.volume,
            muted: view.muted,
            volume_focused: view.volume_focused,
            device_icon: view.device_icon.into(),
            speakers: view.speakers,
            source: view.source.into(),
            form: view.form.into(),
            bitstream: view.bitstream,
            receiver_volume: view.receiver_volume,
        };
        let now = window.get_settings_audio_view();
        keep_models!(now, next, cards, current_badges, current_rows, picker);
        if next != now {
            window.set_settings_audio_view(next);
        }
    }

    fn paint_ethernet(&self, window: &MediaBoxWindow) {
        let on = self.settings.is_ethernet();
        window.set_settings_ethernet(on);
        if !on {
            return;
        }
        let view = self.settings.ethernet.view();
        fn model<T: Clone + 'static>(items: Vec<T>) -> slint::ModelRc<T> {
            slint::ModelRc::new(slint::VecModel::from(items))
        }
        let mut next = EthernetView {
            available: view.available,
            message: view.message.into(),
            cards: model(
                view.cards
                    .into_iter()
                    .map(|card| OutSimple {
                        icon: card.icon.into(),
                        label: card.label.into(),
                        hint: card.hint.into(),
                        value: card.value.into(),
                        kind: "link".into(),
                        focused: card.focused,
                    })
                    .collect(),
            ),
            actions: model(
                view.actions
                    .into_iter()
                    .map(|act| OutAction {
                        label: act.label.into(),
                        enabled: act.enabled,
                        focused: act.focused,
                    })
                    .collect(),
            ),
            note: view.note.into(),
            state: view.state.into(),
            state_tone: view.state_tone.into(),
            current_title: view.current_title.into(),
            current_line: view.current_line.into(),
            current_badges: model(
                view.current_badges
                    .into_iter()
                    .map(|(text, tone)| Badge { text: text.into(), tone: tone.into() })
                    .collect(),
            ),
            current_rows: model(
                view.current_rows
                    .into_iter()
                    .map(|(label, value)| InfoLine { label: label.into(), value: value.into(), tone: "".into() })
                    .collect(),
            ),
            picker_open: view.picker_open,
            picker_title: view.picker_title.into(),
            picker: model(
                view.picker
                    .into_iter()
                    .map(|option| ChoiceItem {
                        title: option.title.into(),
                        sub: option.sub.into(),
                        selected: option.selected,
                        focused: option.focused,
                        enabled: true,
                        badge: "".into(),
                        badge_tone: "".into(),
                        now: false,
                    })
                    .collect(),
            ),
            picker_focus: view.picker_focus as i32,
            entry_open: view.entry_open,
            entry_title: view.entry_title.into(),
            entry_text: view.entry_text.into(),
            entry_hint: view.entry_hint.into(),
            entry_error: view.entry_error.into(),
            keys: model(
                view.keys
                    .into_iter()
                    .map(|row| KeyRow {
                        keys: model(
                            row.into_iter()
                                .map(|(label, span)| KeyCap { label: label.into(), span: span as i32 })
                                .collect(),
                        ),
                    })
                    .collect(),
            ),
            key_row: view.key_row as i32,
            key_col: view.key_col as i32,
            sheet: view.sheet,
            seconds: view.seconds as i32,
            arc: view.arc.into(),
            confirm_ready: view.confirm_ready,
            confirm_focus: view.confirm_focus as i32,
            trial: view.trial.into(),
            previous: view.previous.into(),
            trial_now: view.trial_now.into(),
            link: view.link,
            addressed: view.addressed,
            fixed: view.fixed,
            gateway: view.gateway.into(),
        };
        let now = window.get_settings_ethernet_view();
        keep_models!(now, next, cards, actions, current_badges, current_rows, picker);
        if same_key_rows(&now.keys, &next.keys) {
            next.keys = now.keys.clone();
        }
        if next != now {
            window.set_settings_ethernet_view(next);
        }
    }

    fn paint_output(&self, window: &MediaBoxWindow) {
        let output = self.settings.is_output();
        window.set_settings_output(output);
        if !output {
            return;
        }
        let view = self.settings.output.view();
        fn model<T: Clone + 'static>(items: Vec<T>) -> slint::ModelRc<T> {
            slint::ModelRc::new(slint::VecModel::from(items))
        }
        let rows = |items: &[screens::output::RowView]| {
            model(
                items
                    .iter()
                    .map(|row| OutRow {
                        title: row.title.clone().into(),
                        sub: row.sub.clone().into(),
                        selected: row.selected,
                        open: row.open,
                        focused: row.focused,
                        now: row.now,
                        hdr: row.hdr,
                        divider: row.divider,
                        refused: row.refused,
                    })
                    .collect(),
            )
        };
        let mut next = OutputView {
            available: view.available,
            message: view.message.into(),
            face: view.face,
            simple: model(
                view.simple
                    .iter()
                    .map(|card| OutSimple {
                        icon: card.icon.clone().into(),
                        label: card.label.clone().into(),
                        hint: card.hint.clone().into(),
                        value: card.value.clone().into(),
                        kind: "link".into(),
                        focused: card.focused,
                    })
                    .collect(),
            ),
            simple_actions: model(
                view.simple_actions
                    .iter()
                    .map(|act| OutAction {
                        label: act.label.clone().into(),
                        enabled: act.enabled,
                        focused: act.focused,
                    })
                    .collect(),
            ),
            current_title: view.current_title.into(),
            current_line: view.current_line.into(),
            wire: out_screen(&view.wire),
            same: view.same.into(),
            draft: out_screen(&view.draft),
            unsaved: view.unsaved,
            current_badges: model(
                view.current_badges
                    .into_iter()
                    .map(|(text, tone)| Badge {
                        text: text.into(),
                        tone: tone.into(),
                    })
                    .collect(),
            ),
            current_rows: model(
                view.current_rows
                    .into_iter()
                    .map(|(label, value)| InfoLine {
                        label: label.into(),
                        value: value.into(),
                        tone: "".into(),
                    })
                    .collect(),
            ),
            picker_open: view.picker_open,
            picker_title: view.picker_title.into(),
            picker_note: view.picker_note.into(),
            picker: model(
                view.picker
                    .iter()
                    .map(|option| ChoiceItem {
                        title: option.title.clone().into(),
                        sub: option.sub.clone().into(),
                        selected: option.selected,
                        focused: option.focused,
                        enabled: option.enabled,
                        badge: option.badge.clone().into(),
                        badge_tone: option.badge_tone.clone().into(),
                        now: option.now,
                    })
                    .collect(),
            ),
            picker_focus: view.picker_focus as i32,
            arc: view.arc.into(),
            confirm_ready: view.confirm_ready,
            sink: view.sink.into(),
            wire_size: view.wire_size.into(),
            wire_rate: view.wire_rate.into(),
            wire_format: view.wire_format.into(),
            wire_bits: view.wire_bits.into(),
            load: view.load.into(),
            load_max: view.load_max.into(),
            load_fill: view.load_fill as f32,
            state: view.state.into(),
            state_tone: view.state_tone.into(),
            resolutions: rows(&view.resolutions),
            resolution_focus: view.resolution_focus as i32,
            divider_at: view.divider_at,
            resolution_count: view.resolution_count.into(),
            rate_title: view.rate_title.into(),
            rates: rows(&view.rates),
            colour_title: view.colour_title.into(),
            auto_colour: view.auto_colour.into(),
            auto_colour_selected: view.auto_colour_selected,
            auto_colour_focused: view.auto_colour_focused,
            cells: model(
                view.cells
                    .iter()
                    .map(|cell| OutCell {
                        row: cell.row as i32,
                        col: cell.col as i32,
                        span: cell.span,
                        state: cell.state.clone().into(),
                        mhz: cell.mhz.clone().into(),
                        fill: cell.fill as f32,
                        tick: cell.tick as f32,
                        ok: cell.ok,
                        selected: cell.selected,
                        focused: cell.focused,
                        hdr: cell.hdr,
                        now: cell.now,
                    })
                    .collect(),
            ),
            reason: view.reason.into(),
            actions: model(
                view.actions
                    .iter()
                    .map(|act| OutAction {
                        label: act.label.clone().into(),
                        enabled: act.enabled,
                        focused: act.focused,
                    })
                    .collect(),
            ),
            note: view.note.into(),
            sheet: view.sheet,
            seconds: view.seconds as i32,
            fraction: view.fraction as f32,
            trial: view.trial.into(),
            previous: view.previous.into(),
            confirm_focus: view.confirm_focus as i32,
            edid: model(
                view.edid
                    .into_iter()
                    .map(|(label, value)| OutInfo {
                        label: label.into(),
                        value: value.into(),
                    })
                    .collect(),
            ),
        };
        let now = window.get_settings_output_view();
        keep_models!(now, next, simple, simple_actions, current_badges, current_rows, picker, resolutions, rates, cells, actions, edid);
        if next != now {
            window.set_settings_output_view(next);
        }
    }

    fn paint_cooling(&self, window: &MediaBoxWindow) {
        let cooling = self.settings.is_cooling();
        window.set_settings_cooling(cooling);
        if !cooling {
            return;
        }
        let view = self.settings.cooling.view();
        fn model<T: Clone + 'static>(items: Vec<T>) -> slint::ModelRc<T> {
            slint::ModelRc::new(slint::VecModel::from(items))
        }
        let ticks = |items: &[screens::cooling::Tick]| {
            model(
                items
                    .iter()
                    .map(|tick| CoolTick {
                        at: tick.at as f32,
                        label: tick.label.clone().into(),
                        shown: tick.shown,
                    })
                    .collect(),
            )
        };
        let chips = |items: &[screens::cooling::Chip]| {
            model(
                items
                    .iter()
                    .map(|chip| CoolChip {
                        label: chip.label.clone().into(),
                        enabled: chip.enabled,
                        on: chip.on,
                        focused: chip.focused,
                    })
                    .collect(),
            )
        };
        let line = |items: &[screens::cooling::Segment]| {
            model(
                items
                    .iter()
                    .map(|seg| CoolSeg {
                        x0: seg.x0 as f32,
                        y0: seg.y0 as f32,
                        x1: seg.x1 as f32,
                        y1: seg.y1 as f32,
                    })
                    .collect(),
            )
        };
        let mut next = CoolingView {
            available: view.available,
            message: view.message.into(),
            temperature: view.temperature.into(),
            duty: view.duty.into(),
            duty_raw: view.duty_raw.into(),
            curve: view.curve.into(),
            profile: view.profile.into(),
            state: view.state.into(),
            state_tone: view.state_tone.into(),
            chips: chips(&view.chips),
            line: line(&view.line),
            previous_line: line(&view.previous_line),
            legend: view.legend.into(),
            points: model(
                view.points
                    .iter()
                    .map(|p| CoolPoint {
                        x: p.x as f32,
                        y: p.y as f32,
                        selected: p.selected,
                        last: p.last,
                    })
                    .collect(),
            ),
            x_ticks: ticks(&view.x_ticks),
            y_ticks: ticks(&view.y_ticks),
            has_now: view.now_x.is_some() && view.now_y.is_some(),
            now_x: view.now_x.unwrap_or(0.0) as f32,
            now_y: view.now_y.unwrap_or(0.0) as f32,
            now_temperature: view.now_temperature.into(),
            now_duty: view.now_duty.into(),
            trip_x: view.trip_x as f32,
            trip_label: view.trip_label.into(),
            heat_label: view.heat_label.into(),
            on_chip: view.on_chip,
            callout: view.callout.into(),
            callout_editing: view.callout_editing,
            rows: model(
                view.rows
                    .into_iter()
                    .map(|row| CoolRow {
                        number: row.number.into(),
                        temperature: row.temperature.into(),
                        duty: row.duty.into(),
                        raw: row.raw.into(),
                        locked: row.locked,
                        selected: row.selected,
                        can_add: row.can_add,
                        can_remove: row.can_remove,
                        focus_col: row.focus_col,
                        edit_col: row.edit_col,
                    })
                    .collect(),
            ),
            count: view.count.into(),
            actions: chips(&view.actions),
            note: view.note.into(),
            advanced: view.advanced,
            info: model(
                view.info
                    .into_iter()
                    .map(|(label, value)| CoolInfo {
                        label: label.into(),
                        value: value.into(),
                    })
                    .collect(),
            ),
            prompt: view.prompt,
            prompt_focus: view.prompt_focus as i32,
            celsius: view.celsius.unwrap_or(-1.0) as f32,
            duty_at: view.duty_at.unwrap_or(-1.0) as f32,
        };
        let now = window.get_settings_cooling_view();
        keep_models!(now, next, chips, line, previous_line, points, x_ticks, y_ticks, rows, actions, info);
        if next != now {
            window.set_settings_cooling_view(next);
        }
    }

    fn paint_account(&mut self, window: &MediaBoxWindow) {
        use screens::account::{Field, Focus};

        let account = &self.account;
        let (email_before, email_after) = account.split(Field::Email);
        let (secret_before, secret_after) = account.split(Field::Password);
        let (key_before, key_after) = account.split(Field::Key);
        window.set_account_key_text(account.key().into());
        window.set_account_key_before(key_before.into());
        window.set_account_key_after(key_after.into());
        window.set_account_key_placeholder(
            if account.key_kept() { "Kayıtlı · değiştirmek için yazın" } else { "" }.into(),
        );
        window.set_account_email(account.email().into());
        window.set_account_email_before(email_before.into());
        window.set_account_email_after(email_after.into());
        window.set_account_secret_before(secret_before.into());
        window.set_account_secret_after(secret_after.into());
        // Bullets and a length. The panel is never handed the password.
        window.set_account_password_mask(account.password_mask().into());
        window.set_account_show(account.showing());
        window.set_account_focus(
            match account.focus {
                Focus::Field(Field::Key) => "key",
                Focus::Field(Field::Email) => "email",
                Focus::Field(Field::Password) => "password",
                Focus::Show => "show",
                Focus::Keys => "keys",
                Focus::Submit => "submit",
            }
            .into(),
        );
        window.set_account_editing(
            match account.field {
                Field::Key => "key",
                Field::Email => "email",
                Field::Password => "password",
            }
            .into(),
        );
        window.set_account_key_row(account.keys.row() as i32);
        window.set_account_key_col(account.keys.col() as i32);
        window.set_account_shifted(account.keys.shifted());
        window.set_account_signed_in(account.session.authenticated);
        window.set_account_who(account.session.email.clone().into());
        window.set_account_addons(account.session.addons.map_or(-1, |count| count as i32));
        window.set_account_busy(account.busy);
        window.set_account_notice(account.notice.clone().into());
        window.set_account_submit_label(
            if account.busy {
                "Bağlanıyor…"
            } else {
                account.kind.submit()
            }
            .into(),
        );
        window.set_account_submit_ready(account.can_submit());
        let (first, placeholder, second) = account.kind.labels();
        window.set_account_stremio(account.kind == screens::account::Kind::Stremio);
        window.set_account_has_key(account.kind == screens::account::Kind::OpenSubtitles);
        window.set_account_heading(account.kind.heading().into());
        window.set_account_first_label(first.into());
        window.set_account_first_placeholder(placeholder.into());
        window.set_account_second_label(second.into());

        let shifted = account.keys.shifted();
        let keys: Vec<KeyRow> = account
            .keys
            .rows()
            .iter()
            .map(|row| KeyRow {
                keys: slint::ModelRc::new(slint::VecModel::from(
                    row.iter()
                        .map(|cap| KeyCap {
                            label: cap.label(shifted).into(),
                            span: cap.span() as i32,
                        })
                        .collect::<Vec<_>>(),
                )),
            })
            .collect();
        window.set_account_keys(slint::ModelRc::new(slint::VecModel::from(keys)));
    }

    fn paint_diagnostics(&mut self, window: &MediaBoxWindow) {
        window.set_diag_group(self.diagnostics.group as i32);
        let scene = self.diagnostics.groups.get(self.diagnostics.group).map_or("", |group| group.id);
        window.set_diag_scene(scene.into());
        let soc = &self.diagnostics.soc;
        let measured = |value: Option<f32>| value.unwrap_or(-1.0);
        window.set_diag_soc(SocView {
            known: soc.known,
            cpu: measured(soc.cpu),
            cores: soc.cores,
            memory: measured(soc.memory),
            memory_text: soc.memory_text.clone().into(),
            storage: measured(soc.storage),
            storage_text: soc.storage_text.clone().into(),
            soc: measured(soc.soc),
            big0: measured(soc.big0),
            big1: measured(soc.big1),
            little: measured(soc.little),
            gpu: measured(soc.gpu),
            npu: measured(soc.npu),
            center: measured(soc.center),
        });
        window.set_diag_nav(slint::ModelRc::new(slint::VecModel::from(
            self.diagnostics
                .groups
                .iter()
                .map(|group| SettingNav {
                    label: group.title.clone().into(),
                    icon: screens::diagnostics::icon(group.id).into(),
                    blurb: "".into(),
                })
                .collect::<Vec<_>>(),
        )));
        window.set_diag_groups(slint::ModelRc::new(slint::VecModel::from(
            self.diagnostics
                .groups
                .iter()
                .map(|group| DiagGroup {
                    title: group.title.clone().into(),
                    rows: slint::ModelRc::new(slint::VecModel::from(
                        group
                            .rows
                            .iter()
                            .map(|row| TechRow {
                                label: row.label.clone().into(),
                                value: row.value.clone().into(),
                                tone: row.tone.clone().into(),
                            })
                            .collect::<Vec<_>>(),
                    )),
                })
                .collect::<Vec<_>>(),
        )));
    }
}

fn same_rows<T: Clone + PartialEq + 'static>(a: &slint::ModelRc<T>, b: &slint::ModelRc<T>) -> bool {
    use slint::Model;
    a.row_count() == b.row_count() && (0..a.row_count()).all(|at| a.row_data(at) == b.row_data(at))
}

/// A keypad's rows each hold a model of their own, which a row's `==` takes
/// by identity: rows alike are rows whose keys are alike.
fn same_key_rows(a: &slint::ModelRc<KeyRow>, b: &slint::ModelRc<KeyRow>) -> bool {
    use slint::Model;
    a.row_count() == b.row_count()
        && (0..a.row_count()).all(|at| match (a.row_data(at), b.row_data(at)) {
            (Some(x), Some(y)) => same_rows(&x.keys, &y.keys),
            _ => false,
        })
}

/// Brings a model to `rows` by writing only the rows that differ; false where
/// it cannot (another length, or not a model of ours), and a new one is due.
fn refresh<T: Clone + PartialEq + 'static>(model: &slint::ModelRc<T>, rows: &[T]) -> bool {
    use slint::Model;
    if model.row_count() != rows.len() || model.as_any().downcast_ref::<slint::VecModel<T>>().is_none() {
        return false;
    }
    for (at, row) in rows.iter().enumerate() {
        if model.row_data(at).as_ref() != Some(row) {
            model.set_row_data(at, row.clone());
        }
    }
    true
}

/// The sheet's rows, in the model it already has where that can be: a new
/// one makes every button of the open sheet again, and a power button taken
/// or left plays its movement in the button that is there.
fn set_sheet_rows(window: &MediaBoxWindow, rows: Vec<SheetRow>) {
    if !refresh(&window.get_sheet_rows(), &rows) {
        window.set_sheet_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
    }
}

fn out_screen(view: &screens::output::ScreenView) -> OutScreen {
    OutScreen {
        known: view.known,
        width: view.width,
        height: view.height,
        size: view.size.clone().into(),
        rate: view.rate.clone().into(),
        bits: view.bits,
        chroma: view.chroma.clone().into(),
        hdr: view.hdr,
        unreported: view.unreported,
    }
}

/// The search's result shelves' artwork: around the focused shelf and its
/// column, or what a pointer left on the panel (`pointer::Views`).
fn search_artwork(
    search: &mut screens::search::Search,
    images: &mut images::ImageManager,
    views: &pointer::Views,
) {
    let anchor = views
        .first(pointer::Zone::Shelves, -1)
        .map_or(search.results.row as i32, |first| first as i32 + 1);
    let shown = |row: usize| {
        i32::try_from(row)
            .ok()
            .and_then(|lane| views.first(pointer::Zone::Shelves, lane))
    };
    search.results.sync_artwork(images, anchor, &shown);
}

/// Poster tiles with whatever artwork is already decoded, and a request for
/// what is not.
///
/// The grid screens ask for everything they draw, because a grid is a page and
/// all of it is on the panel. The shelves have their own window instead — a
/// shelf is longer than the television, and decoding the whole catalogue to
/// draw eight of it is how an image cache becomes the resident size.
/// A grid's posters, with artwork only for the rows around the remote: a
/// catalogue browsed for long enough is hundreds of titles, and all of their
/// pictures on the GPU at once is the catalogue on the GPU.
fn grid_posters(
    images: &mut images::ImageManager,
    items: &[state::Item],
    focus: usize,
    columns: usize,
    // Discover's (`watched={metaItem.watched}`) and the library's (`LibItem`)
    // titles wear the watched badge; the board's do not.
    badge: bool,
) -> Vec<PosterItem> {
    let row = focus / columns.max(1);
    let near = |index: usize| (index / columns.max(1)).abs_diff(row) <= 3;
    items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let art = match item.poster.as_deref().filter(|_| near(index)) {
                Some(url) => {
                    let key = images::Key::new(url, state::POSTER_WIDTH);
                    images.want(&key);
                    images.get(&key).unwrap_or_default()
                }
                None => slint::Image::default(),
            };
            PosterItem {
                id: item.id.clone().into(),
                kind: item.kind.clone().into(),
                title: item.title.clone().into(),
                subtitle: item.year.clone().unwrap_or_default().into(),
                art,
                hue: item.hue,
                progress: item.progress,
                local: item.local,
                watched: badge && item.record.as_ref().is_some_and(|r| r.times_watched > 0),
                dismissable: item.continuing,
            }
        })
        .collect()
}

/// The full record of a title the remote has rested on, a moment after it
/// stopped there: walking along a shelf is not a request per poster.
fn spawn_hero(kind: String, id: String, with_state: bool) {
    static RESTING: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    if let Ok(mut resting) = RESTING.lock() {
        resting.clone_from(&id);
    }
    let era = account_era();
    detached("mediabox-tv-hero", async move {
        tokio::time::sleep(HERO_DWELL).await;
        if RESTING.lock().map(|r| *r != id).unwrap_or(true) {
            return;
        }
        let client = rpc::Client::new(socket_path());
        let state = async {
            if with_state {
                client.watch_state(&kind, &id).await.ok()
            } else {
                None
            }
        };
        let (meta, state) = tokio::join!(client.meta(&kind, &id), state);
        if let Ok(envelope) = meta {
            let _ = slint::invoke_from_event_loop(move || {
                if account_era() == era {
                    with_app(|app| app.hero_arrived(envelope.meta, state));
                }
            });
        }
    });
}

/// The settings rows as the panel takes them, each with how many rows of each
/// height come before it: the screen places and scrolls them by arithmetic.
fn setting_rows(rows: &[screens::settings::Row]) -> Vec<SettingRow> {
    use screens::settings::Kind;
    let (mut headers, mut readings, mut cards) = (0, 0, 0);
    rows.iter()
        .map(|row| {
            let kind = row.kind();
            let out = SettingRow {
                label: row.label.clone().into(),
                value: row.value.clone().into(),
                tone: row.tone.clone().into(),
                selectable: row.selectable(),
                enabled: !row.disabled,
                toggle: row.toggle.map_or(-1, i32::from),
                kind: kind.name().into(),
                n_header: headers,
                n_reading: readings,
                n_card: cards,
            };
            match kind {
                Kind::Header => headers += 1,
                Kind::Reading => readings += 1,
                Kind::Link | Kind::Action => cards += 1,
            }
            out
        })
        .collect()
}

fn strings(values: impl Iterator<Item = String>) -> slint::ModelRc<slint::SharedString> {
    let items: Vec<slint::SharedString> = values.map(Into::into).collect();
    slint::ModelRc::new(slint::VecModel::from(items))
}

/// What a detail load came back with. The appliance's own library answers with
/// the record and its sources together; a catalogue title takes two calls.
enum DetailAnswer {
    Library(Box<model::LibraryItemEnvelope>),
    /// The title's full record, over the shelf's seed.
    Meta(Box<model::Meta>),
    /// The sources, for the title or, on a series, for `episode`.
    Sources {
        episode: Option<String>,
        /// The opening of the source column it was asked for (`Detail::panel`).
        panel: u64,
        listing: Box<model::StreamListing>,
        raw: Vec<serde_json::Value>,
        /// 0 for the first ask; more for one made because addons were still
        /// loading.
        again: u32,
        /// When the first ask of this discovery was made.
        started: std::time::Instant,
    },
    /// The sources could not be had. Everything else on the page stays.
    NoSources {
        episode: Option<String>,
        panel: u64,
        why: String,
        again: u32,
        started: std::time::Instant,
    },
    /// How far the title has been watched, from the account.
    Watch(Box<model::TitleState>),
}

/// Where an `App` keeps what outlives it: the product's own places, or a
/// test's.
struct AppFiles {
    cache: String,
    state: String,
    prefs: std::path::PathBuf,
    interface: std::path::PathBuf,
    live_kept: LiveKept,
}

impl AppFiles {
    fn from_env() -> Self {
        AppFiles {
            cache: cache_dir(),
            state: state_file(),
            prefs: prefs_file(),
            interface: interface_file(),
            live_kept: read_live_kept(),
        }
    }
}

impl App {
    /// The interface's state, on `window`, before anything is shown.
    fn new(window: &MediaBoxWindow, started: Instant, trace_input: bool, files: AppFiles) -> Self {
        let kept = appearance::read(&files.interface);
        let layout = kept.layout;
        kept.motion.apply(&window.global::<QuietMotion>());
        let mut settings = screens::settings::Settings::new();
        settings.set_layout(layout);
        settings.set_appearance(kept);
        App {
            window: window.as_weak(),
            stack: route::Stack::new(),
            home: state::Home::new(),
            pointer: pointer::Pointer::default(),
            pointer_context: None,
            scroller: pointer::Scroller::default(),
            gesture: pointer::Gesture::default(),
            coast_timer: slint::Timer::default(),
            pointer_lit: None,
            pointer_pressed_on: None,
            pointer_over: None,
            pointer_area: None,
            windows: pointer::Windows::default(),
            views: pointer::Views::default(),
            np_menu_window: (0, 0),
            np_track_rows: Vec::new(),
            ms_picker_window: 0,
            handed_over: false,
            shelves: Vec::new(),
            loading: false,
            media: screens::media::Media::new(),
            search: screens::search::Search::new(),
            discover: screens::discover::Discover::new(),
            library: screens::library::Library::new(),
            settings,
            media_settings: screens::media_settings::MediaSettings::new(),
            prefs: prefs::read(&files.prefs),
            ui_prefs: prefs::read_interface(interface_prefs_file()),
            spoilers: std::collections::HashMap::new(),
            spot_art: std::collections::HashMap::new(),
            spot_logos: std::collections::HashMap::new(),
            spot_asked: std::collections::HashSet::new(),
            spot_picker: None,
            content: None,
            content_page: screens::content::ContentPage::default(),
            content_busy: false,
            content_items: Rc::new(slint::VecModel::default()),
            content_items_bound: false,
            content_glide: true,
            content_instance: None,
            content_revision: 0,
            content_unsure: None,
            content_drop_shown: (None, 0),
            content_before: None,
            content_drop_answered: false,
            detail_source_rows: Rc::new(slint::VecModel::default()),
            detail_source_rows_bound: false,
            detail_source_ids: Vec::new(),
            spot_nudge: None,
            spot_nudge_timer: slint::Timer::default(),
            layout,
            interface: files.interface.clone(),
            appearance: kept,
            intro_timer: slint::Timer::default(),
            opening_timer: slint::Timer::default(),
            opening_intro: false,
            opening_drawn: 0,
            opening_committed: None,
            opening_at: None,
            account: screens::account::Account::new(),
            opensubtitles_removing: None,
            wifi: screens::wireless::Wifi::new(),
            bt: screens::wireless::Bluetooth::new(),
            diagnostics: screens::diagnostics::Diagnostics::new(),
            now: screens::now_playing::NowPlaying::new(),
            detail: None,
            sheet: None,
            images: images::ImageManager::new(&files.cache, || {
                let _ = slint::invoke_from_event_loop(|| {
                    with_app(|app| {
                        if app.images.collect() {
                            app.paint();
                        }
                    })
                });
            }),
            meter: metrics::Metrics::new(started),
            dispatcher: input::Dispatcher::new(trace_input),
            store: session::Store::new(&files.state),
            status: None,
            diag: None,
            leds_drawn: Drawn::default(),
            cec_drawn: Drawn::default(),
            power_drawn: Drawn::default(),
            cover: cover::Cover::default(),
            cover_timer: slint::Timer::default(),
            output_seconds: (0, false),
            ethernet_seconds: None,
            fan_pending: false,
            display: None,
            controls_were_open: false,
            handing_over: false,
            left_film: None,
            caption: String::new(),
            subtitle_generation: 0,
            ok_hold: None,
            space_down: false,
            backspace_down: false,
            opening_key: None,
            here: None,
            live: None,
            live_kept: files.live_kept,
            live_asked: None,
            live_setup_asked: None,
            live_signal_asked: None,
            live_signal_of: None,
            live_tuned: None,
            live_receiver_asked: None,
            live_receiver_lost: false,
            live_receiver_state: None,
            live_monitor: false,
            live_monitor_painted: None,
            live_reports: monitor::PlayerReports::default(),
            live_reopened: None,
            hero_meta: std::collections::HashMap::new(),
            hero_state: std::collections::HashMap::new(),
            spot_library_pending: None,
            spot_model: std::rc::Rc::new(slint::VecModel::default()),
            spot_model_bound: false,
            library_listing: None,
            board: Vec::new(),
            board_answered: Vec::new(),
            spot_widened: std::collections::HashSet::new(),
            board_load: 0,
            board_planned_load: 0,
            library_done_load: 0,
            board_gate: board_gate::Gate::default(),
            board_wait_timer: slint::Timer::default(),
            board_up_at: None,
            board_prewarmed: false,
            board_pending: false,
            detail_backdrop: None,
            detail_logo: None,
            notice_until: None,
            device_toast_until: None,
            bt_links: None,
            peripherals: Vec::new(),
            peripherals_known: false,
            peripherals_reading: false,
            peripherals_again: false,
            peripherals_era: 0,
            device_toast_seq: 0,
            device_cards: Default::default(),
            peripherals_due: None,
            peripherals_follow_ups: 0,
            volume_osd: None,
            volume_kept: None,
            caption_timer: slint::Timer::default(),
            detail_fade: 0.0,
            detail_entering: false,
            epoch: 0,
            resume: session::read(&files.state),
            account_focus: 0,
            wifi_polling: false,
            bt_polling: false,
            lab: motion_lab::Lab::from_env(),
        }
    }
}

/// The interface's pointer callbacks (ui/pointer.slint) to the application:
/// what the arrow is over, a press and a click on it, the surfaces it moves.
fn wire_pointer(window: &MediaBoxWindow) {
    let hub = window.global::<PointerHub>();
    hub.on_hover(|zone, index, over| with_app(|app| app.pointer_hover(zone.as_str(), index, over)));
    hub.on_press(|zone, index, down| with_app(|app| app.pointer_press(zone.as_str(), index, down)));
    hub.on_cancel(|| with_app(|app| app.pointer_cancel()));
    hub.on_scrub(|zone, phase, at| with_app(|app| app.pointer_scrub(zone.as_str(), phase, at)));
    hub.on_area(|surface, lane, over| {
        with_app(|app| app.pointer_over_area(surface.as_str(), lane, over))
    });
    hub.on_press_area(|surface, lane| {
        with_app(|app| app.pointer_press_area(surface.as_str(), lane))
    });
    hub.on_step(|surface, lane, rows| {
        with_app(|app| app.pointer_rows(surface.as_str(), lane, rows))
    });
    hub.on_edge(|surface, lane| with_app(|app| app.pointer_edge(surface.as_str(), lane)));
    hub.on_view(|surface, lane, first| {
        with_app(|app| app.pointer_view(surface.as_str(), lane, first))
    });
    let drag = window.global::<ContentDrag>();
    drag.on_take(|line, y| with_app(|app| app.content_take(line, y)));
    drag.on_drag(|y| with_app(|app| app.content_drag(y)));
    drag.on_put(|| with_app(|app| app.content_put()));
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Before anything that can spawn a thread — the image workers, the state
    // store, tokio, the Mali driver's own four, and the timeline's. A thread
    // inherits the mask of whoever spawned it, and a SIGTERM delivered to one
    // that has it unblocked kills the process where it stands, without the
    // display ever being released. See session::block_exit_signals. (The
    // timeline's thread was started first once: a snapshot's SIGUSR1 landed
    // on it and killed the interface, 2026-11-01 19:28.)
    session::block_exit_signals();
    mediabox_core::timeline::init("tv");

    // The display device a previous stop left lit, if there is one. Taken
    // before any thread exists; closed once this run's first frame is shown.
    fdstore::adopt();

    let started = Instant::now();
    let trace_input = !std::env::args().any(|a| a == "--quiet-input");

    // Errors from winit, glutin and Slint itself go through `log`. Off unless
    // RUST_LOG says otherwise, so the journal is not filled on an ordinary run.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();

    // Install the RK3588 split render/display platform before Slint creates a
    // component. It renders on the Mali GBM render node and presents the
    // exported dma-buf on the Rockchip KMS card.
    platform::on_output_report(report_output);
    platform::install()?;

    // The window, and nothing else. When the television showed nothing there
    // was no way to tell a broken interface from a broken window system, and
    // guessing at that cost an afternoon. This answers it in one run.
    if std::env::var_os("MEDIABOX_TV_SELFTEST").is_some() {
        let window = MediaBoxWindow::new()?;
        window.set_status("selftest".into());
        window.window().set_rendering_notifier(|state, _| {
            eprintln!("mediabox-tv.selftest rendering-state {state:?}");
        })?;
        eprintln!("mediabox-tv.selftest showing");
        window.run()?;
        return Ok(());
    }

    let window = MediaBoxWindow::new()?;

    let app = Rc::new(RefCell::new(App::new(&window, started, trace_input, AppFiles::from_env())));
    APP.with(|slot| *slot.borrow_mut() = Some(app.clone()));
    // The earlier searches outlive the process, as they do in the reference.
    {
        let mut app = app.borrow_mut();
        if let Some(history) = app.resume.as_ref().map(|r| r.search_history.clone()) {
            app.search.history = history;
        }
    }

    window.set_nav(strings(state::NAV.iter().map(|n| n.label().to_string())));

    // The last position, written the moment the display changed hands. Coming
    // back from a film should not mean starting again at the top of the home
    // screen.
    //
    // Asked of the event loop: the application lives on its thread and this
    // runs on another, where `with_app` finds nothing. Then waited for, the
    // position and the settings alike, no longer than an interface that has
    // stopped answering may hold up its own stop.
    session::on_shutdown(|| {
        let (done, wait) = std::sync::mpsc::channel();
        let asked = slint::invoke_from_event_loop(move || {
            with_app(|app| {
                app.remember();
                app.store.flush_then(done);
            });
        });
        let kept = asked.is_ok() && wait.recv_timeout(Duration::from_secs(1)) == Ok(true);
        // A setting that could not be written was said when it was not.
        let prefs = prefs::flush_within(Duration::from_secs(1));
        eprintln!("mediabox-tv.exit position kept={kept} settings flushed={prefs}");
    });

    // A choice that did not reach the disk is said, by whoever is drawing.
    prefs::on_failure(|why| {
        let message = format!("Seçim şimdilik geçerli ama kaydedilemedi: {why}");
        let _ = slint::invoke_from_event_loop(move || with_app(|app| app.say(message)));
    });

    // A picture of what is on the television, on request. `kill -USR1` from the
    // appliance, and the next frame lands under /var/lib/mediabox-ui/snapshots
    // named after the screen it is of. It is a real scanout frame at the
    // panel's own resolution, which is the only kind of screenshot worth having
    // from a process that holds DRM master.
    session::on_snapshot_request(|| {
        let _ = slint::invoke_from_event_loop(|| {
            with_app(|app| {
                let name = app.route().name().to_string();
                let path = std::path::PathBuf::from(snapshot_dir()).join(format!("{name}.png"));
                platform::snapshot_to(path);
                if let Some(window) = app.window.upgrade() {
                    window.window().request_redraw();
                }
            });
        });
    });

    // Frames are counted from the renderer rather than from a timer, so the
    // number is what was actually presented and not what we hoped for. It also
    // means the idle CPU figure this reports is not inflated by the thing
    // reporting it.
    {
        let handle = window.as_weak();
        let reported = std::cell::Cell::new(false);
        // After the loop's turn: the application may be the one that
        // changed the zoom.
        platform::on_resized(|| {
            slint::Timer::single_shot(std::time::Duration::ZERO, || {
                with_app(|app| app.paint());
            });
        });
        platform::on_drawn(move || {
            with_app(|app| {
                app.meter.frame();
                app.opening_drawn = app.opening_drawn.saturating_add(1);
                // The page of the title just opened is on the panel, not
                // entered: from here its backdrop, logo and content come in.
                // The board, as the detail page: its spotlight comes in from
                // the first frame it was drawn in.
                if app.route() == Route::Media {
                    if let Some(window) = app.window.upgrade() {
                        if window.get_screen() == "media" && !window.get_media_entered() {
                            window.set_media_entered(true);
                            window.window().request_redraw();
                        }
                    }
                }
                if app.detail_entering && app.route() == Route::Detail {
                    app.detail_entering = false;
                    if let Some(window) = app.window.upgrade() {
                        window.set_detail_entered(true);
                        window.window().request_redraw();
                    }
                }
            });
            if !reported.replace(true) {
                if let Some(window) = handle.upgrade() {
                    report_surface(&window);
                }
            }
        });
    }

    spatial::attach(&window);

    // Keys from the appliance's own keyboards, through libinput. The remote
    // does not come this way — the daemon is the authority for it — and the
    // dispatcher drops a press that arrives on both roads.
    window.on_key_released(move |text| with_app(|app| app.keyboard_released(text.as_str())));
    // What the arrow is over, and a click on it (ui/pointer.slint).
    wire_pointer(&window);
    window.on_key_pressed(move |text| {
        with_app(|app| {
            app.hide_pointer();
            app.keyboard(text.as_str());
        });
    });

    // The spotlight's pager filled: its next title.
    window.on_media_spot_cycle(|| {
        with_app(|app| {
            if app.media.turn(1, false) {
                app.paint();
            }
        });
    });

    // The interface's language, as "Kullanıcı Arayüzü Dili" keeps it.
    with_app(|app| app.apply_language());

    // Game controllers, read only while "Oyun kumandası desteğini
    // etkinleştir" is on (`App::gamepad`).
    gamepad::spawn(|pad| {
        let _ = slint::invoke_from_event_loop(move || with_app(|app| app.gamepad(pad)));
    });

    // Everything the daemon normalises — the CEC remote, the phone remote, an
    // injected action — arrives on its event stream.
    spawn_bus_listener();
    // The launcher and the machine's vitals, which are all the home screen is.
    // The catalogue is not asked for here: it is asked for when "Filmler ve
    // Diziler" is opened, so starting this interface -- which every return
    // from Kodi does -- asks nothing of the network.
    spawn_machine_poll();

    let reporter = slint::Timer::default();
    reporter.start(slint::TimerMode::Repeated, Duration::from_secs(5), || {
        with_app(|app| {
            let held = app.images.held_mb();
            if let Some(line) = app.meter.report_due() {
                let film = match crate::video::pace::drain() {
                    Some((frames, median, max, late)) => format!(
                        " film_frames={frames} film_gap_median_ms={median:.1} film_gap_max_ms={max:.1} film_late={late}"
                    ),
                    None => String::new(),
                };
                eprintln!("{line} art_cpu_mb={held}{film}");
            }
        });
    });

    let loaded = slint::Timer::default();
    if let Some(load) = ui_load() {
        loaded.start(slint::TimerMode::Repeated, Duration::from_secs_f64(1.0 / load.hz), || {
            with_app(|app| {
                if let Some(window) = app.window.upgrade() {
                    window.window().request_redraw();
                }
            });
        });
    }


    // A film ends by itself as often as it is stopped, and when it does the
    // player exits and the video window goes dark — this process is the one
    // holding it, so it knows without asking anybody.
    let ended = slint::Timer::default();
    ended.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(250),
        || {
            with_app(|app| {
                // A scrub that has settled goes to the player, here or Kodi.
                if app.now.scrub.is_some() {
                    app.send_scrub();
                }
                app.watch_the_film();
                app.watch_captions();
                app.tick_live();
                app.expire_notice();
                app.expire_volume();
                app.tick_output();
                app.tick_ethernet();
                app.watch_links();
                // The panel's pace, for Quiet OS's motion over a film.
                if let Some(window) = app.window.upgrade() {
                    let (_, _, hz) = platform::active_mode();
                    window.global::<QuietMotion>().set_slow_panel(hz > 0 && hz <= 30);
                    window.global::<QuietMotion>().set_panel_hz(if hz > 0 { hz as i32 } else { 60 });
                }
            });
        },
    );

    // Straight to the home screen: it has nothing to wait for.
    with_app(|app| {
        app.apply_caption_style();
        app.stack.reset(Route::Home);
        app.restore();
        app.begin_opening();
    });
    window.run()?;
    Ok(())
}

/// The panel, the buffer and the scale, as this process sees them.
fn report_surface(window: &MediaBoxWindow) {
    let w = window.window();
    let physical = w.size();
    let scale = w.scale_factor();
    eprintln!(
        "mediabox-tv.surface buffer={}x{} scale={:.3} logical={:.0}x{:.0} env_scale={}",
        physical.width,
        physical.height,
        scale,
        physical.width as f32 / scale,
        physical.height as f32 / scale,
        std::env::var("SLINT_SCALE_FACTOR").unwrap_or_else(|_| "unset".into()),
    );
}

/// One short-lived runtime per request. The control plane answers in
/// milliseconds for everything local and seconds for anything that fans out to
/// addons; keeping a runtime alive between those would be keeping threads alive
/// for an interface that is usually doing nothing at all.
/// A keyboard grid as Slint wants it. Shared by the account form and the
/// Wi-Fi password face, which draw the same letters.
fn key_rows(grid: &crate::keyboard::Grid) -> slint::ModelRc<KeyRow> {
    let shifted = grid.shifted();
    let rows: Vec<KeyRow> = grid
        .rows()
        .iter()
        .map(|row| KeyRow {
            keys: slint::ModelRc::new(slint::VecModel::from(
                row.iter()
                    .map(|cap| KeyCap {
                        label: cap.label(shifted).into(),
                        span: cap.span() as i32,
                    })
                    .collect::<Vec<_>>(),
            )),
        })
        .collect();
    slint::ModelRc::new(slint::VecModel::from(rows))
}

enum WifiCommand {
    /// The link, the cached list and then a fresh scan, each folded in as it
    /// answers: what an opening screen wants.
    /// Each carries the number of the scan it is, which its answer brings back.
    Refresh(u64),
    Status,
    Scan(u64),
    Connect { ssid: String, psk: Option<String>, hidden: bool },
    Disconnect,
    Forget(String),
    Power(bool),
}

/// What a Wi-Fi answer is, so the screen folds it in the right way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WifiReply {
    /// The radio's state, asked for in the background: it says nothing about
    /// whether an action has finished.
    Status,
    /// The radio's state, answering an action -- power, forget, disconnect.
    Done,
    /// The radio's state after a join: the password face has done its job.
    Joined,
    /// A list of networks from scan `scan`; `last` is false while a fresher
    /// one is coming.
    Networks { last: bool, scan: u64 },
}

enum BtCommand {
    /// A look, then a search if the radio is on.
    Open,
    Status,
    Scan,
    StopScan,
    Power(bool),
    Do(screens::wireless::BtOp, String),
}

/// Ask the daemon about the Wi-Fi radio.
///
/// The passphrase travels in the request body and is dropped with this future.
/// It is never a process argument here and never printed: the error path below
/// reports the daemon's own sentence, which is written not to contain it.
fn spawn_wifi(command: WifiCommand) {
    detached("mediabox-tv-wifi", async move {
        let client = rpc::Client::new(socket_path());
        let deliver = |answer: rpc::Result<serde_json::Value>, reply: WifiReply| {
            let answer = answer.map_err(|error| error.to_string());
            let _ = slint::invoke_from_event_loop(move || {
                with_app(|app| app.wifi_answer(answer, reply));
            });
        };
        let follow_up = matches!(command, WifiCommand::Forget(_) | WifiCommand::Disconnect);
        match command {
            WifiCommand::Refresh(scan) => {
                deliver(client.wifi_status().await, WifiReply::Status);
                deliver(client.wifi_scan(true).await, WifiReply::Networks { last: false, scan });
                deliver(client.wifi_scan(false).await, WifiReply::Networks { last: true, scan });
            }
            WifiCommand::Status => deliver(client.wifi_status().await, WifiReply::Status),
            WifiCommand::Scan(scan) => {
                deliver(client.wifi_scan(false).await, WifiReply::Networks { last: true, scan })
            }
            WifiCommand::Connect { ssid, psk, hidden } => {
                deliver(client.wifi_connect(&ssid, psk.as_deref(), hidden).await, WifiReply::Joined)
            }
            WifiCommand::Disconnect => deliver(client.wifi_disconnect().await, WifiReply::Done),
            WifiCommand::Forget(ssid) => {
                deliver(client.wifi_forget(&ssid).await, WifiReply::Done)
            }
            WifiCommand::Power(on) => deliver(client.wifi_power(on).await, WifiReply::Done),
        }
        // Forgetting the network the board is on sends the supplicant to the
        // next one it knows, which takes a few seconds the first answer does
        // not wait for. Asked again, so the screen says where it ended up.
        if follow_up {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            deliver(client.wifi_status().await, WifiReply::Status);
        }
    });
}

fn spawn_bt(command: BtCommand) {
    use screens::wireless::{BtOp, BtReply};
    detached("mediabox-tv-bluetooth", async move {
        let client = rpc::Client::new(socket_path());
        let deliver = |answer: rpc::Result<serde_json::Value>, reply: BtReply| {
            let answer = answer.map_err(|error| error.to_string());
            let _ = slint::invoke_from_event_loop(move || {
                with_app(|app| app.bt_answer(answer, reply));
            });
        };
        match command {
            BtCommand::Open => {
                let status = client.bluetooth_status().await;
                let powered = status.as_ref().is_ok_and(|value| {
                    value.pointer("/controller/powered") == Some(&serde_json::Value::Bool(true))
                });
                deliver(status, BtReply::Status);
                // Answered even when there is nothing to search with, so the
                // spinner the opening started does not wait on it.
                let search = if powered {
                    client.bluetooth_scan(false).await
                } else {
                    client.bluetooth_status().await
                };
                deliver(search, BtReply::Scan);
            }
            BtCommand::Status => deliver(client.bluetooth_status().await, BtReply::Status),
            BtCommand::Scan => deliver(client.bluetooth_scan(false).await, BtReply::Scan),
            BtCommand::StopScan => deliver(client.bluetooth_scan(true).await, BtReply::Status),
            BtCommand::Power(on) => deliver(client.bluetooth_power(on).await, BtReply::Power),
            BtCommand::Do(op, address) => {
                let answer = match op {
                    BtOp::Pair => client.bluetooth_pair(&address).await,
                    BtOp::Connect => client.bluetooth_connect(&address).await,
                    BtOp::Disconnect => client.bluetooth_disconnect(&address).await,
                    BtOp::Forget => client.bluetooth_remove(&address).await,
                };
                deliver(answer, BtReply::Done(address, op));
            }
        }
    });
}

/// Place each row by how many rows of each height come before it, as both
/// radio lists are drawn; the focused row's counts, if one is focused.
fn place_rows(rows: &mut [WifiRow]) -> Option<(i32, i32, i32, i32, bool)> {
    let (mut flats, mut talls, mut notes, mut heads) = (0, 0, 0, 0);
    let mut focus = None;
    for row in rows {
        row.flats = flats;
        row.talls = talls;
        row.notes = notes;
        row.heads = heads;
        let tall = !row.under.is_empty();
        if row.focused {
            focus = Some((flats, talls, notes, heads, tall));
        }
        match (row.kind.as_str(), tall) {
            ("note", _) => notes += 1,
            ("header", _) => heads += 1,
            (_, true) => talls += 1,
            (_, false) => flats += 1,
        }
    }
    focus
}

fn detached(name: &str, work: impl std::future::Future<Output = ()> + Send + 'static) {
    let name = name.to_string();
    std::thread::Builder::new()
        .name(name)
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(work);
        })
        .expect("a control-plane thread could not be started");
}

fn spawn_detail_load(epoch: u64, kind: String, id: String) {
    let era = account_era();
    let answer = move |answer: Result<DetailAnswer, String>| {
        let _ = slint::invoke_from_event_loop(move || {
            if account_era() == era {
                with_app(|app| app.detail_loaded(epoch, answer));
            }
        });
    };

    if kind == "library" || id.starts_with("library:") {
        detached("mediabox-tv-detail", async move {
            let client = rpc::Client::new(socket_path());
            answer(
                client
                    .library_item(&id)
                    .await
                    .map(|envelope| DetailAnswer::Library(Box::new(envelope)))
                    .map_err(|e| e.to_string()),
            );
        });
        return;
    }

    // Three questions, each answered on its own as soon as it can be: the
    // record comes from one addon, the sources from every addon that has any,
    // and how far it was watched from the account. The screen is already drawn
    // from the shelf's seed, and one of them failing takes nothing else down.
    {
        let (kind, id) = (kind.clone(), id.clone());
        detached("mediabox-tv-detail-meta", async move {
            let client = rpc::Client::new(socket_path());
            answer(
                client
                    .meta(&kind, &id)
                    .await
                    .map(|envelope| DetailAnswer::Meta(Box::new(envelope.meta)))
                    .map_err(|e| e.to_string()),
            );
        });
    }
    // A series has no sources of its own: they are asked for per episode.
    if kind != "series" {
        spawn_sources(
            epoch,
            0,
            kind.clone(),
            id.clone(),
            None,
            0,
            std::time::Instant::now(),
        );
    }
    detached("mediabox-tv-detail-watch", async move {
        let client = rpc::Client::new(socket_path());
        if let Ok(watch) = client.watch_state(&kind, &id).await {
            answer(Ok(DetailAnswer::Watch(Box::new(watch))));
        }
    });
}

/// The catalogues Discover can browse.
fn spawn_discover_catalogs() {
    let era = account_era();
    detached("mediabox-tv-discover", async move {
        let client = rpc::Client::new(socket_path());
        let answer = client
            .discover()
            .await
            .map(|found| found.catalogs)
            .map_err(|e| e.to_string());
        let _ = slint::invoke_from_event_loop(move || {
            if account_era() == era {
                with_app(|app| app.discover_catalogs_arrived(answer));
            }
        });
    });
}

/// One page of the catalogue Discover is showing.
fn spawn_discover_page(page: screens::discover::Request) {
    let era = account_era();
    detached("mediabox-tv-discover-page", async move {
        let client = rpc::Client::new(socket_path());
        let answer = client
            .catalog(&page.kind, &page.id, &page.addon_id, &page.extra)
            .await
            .map(|found| found.items.iter().map(state::Item::from_preview).collect())
            .map_err(|e| e.to_string());
        let generation = page.generation;
        let _ = slint::invoke_from_event_loop(move || {
            if account_era() == era {
                with_app(|app| app.discover_page_arrived(generation, answer));
            }
        });
    });
}

/// A change made from Discover's record.
fn spawn_preview_change(action: &'static str, id: String, change: serde_json::Value) {
    detached("mediabox-tv-preview-change", async move {
        let client = rpc::Client::new(socket_path());
        let answer = client.account(action, change).await.map_err(|e| e.to_string());
        let _ = slint::invoke_from_event_loop(move || {
            with_app(|app| app.preview_changed(id, answer));
        });
    });
}

/// A change made from the library screen.
fn spawn_library_change(action: &'static str, _id: String, change: serde_json::Value) {
    detached("mediabox-tv-library-change", async move {
        let client = rpc::Client::new(socket_path());
        let answer = client.account(action, change).await.map_err(|e| e.to_string());
        let _ = slint::invoke_from_event_loop(move || {
            with_app(|app| app.library_changed(answer));
        });
    });
}

/// The account's library, read again.
fn spawn_library_reload() {
    let era = account_era();
    detached("mediabox-tv-library", async move {
        let client = rpc::Client::new(socket_path());
        if let Ok(listing) = client.library().await {
            let _ = slint::invoke_from_event_loop(move || {
                if account_era() == era {
                    with_app(|app| app.library_reloaded(listing));
                }
            });
        }
    });
}

/// A change to the account's record of a title, and the title's standing after it.
fn spawn_account(action: &'static str, id: String, change: serde_json::Value) {
    detached("mediabox-tv-account", async move {
        let client = rpc::Client::new(socket_path());
        let answer = client.account(action, change).await.map_err(|e| e.to_string());
        let _ = slint::invoke_from_event_loop(move || {
            with_app(|app| app.title_changed(id, answer));
        });
    });
}

/// How long a title's sources are asked for again while addons are still
/// loading. Each ask waits for the next addon to answer; the media core keeps
/// every answer of the discovery and reports an addon still loading after 20 s
/// as timed out, so the discovery ends on its own well inside this. This is the
/// interface's own bound, not the expected wait.
const SOURCE_BUDGET: std::time::Duration = std::time::Duration::from_secs(25);

/// Whether a discovery is asked again: while any addon is still loading, for
/// as long as the interface's bound allows -- however many answers came
/// before. A count of asks is what ran out after five quick partial answers
/// and left a late addon's sources to the next visit.
fn sources_owed(loading: &[String], elapsed: std::time::Duration) -> bool {
    !loading.is_empty() && elapsed < SOURCE_BUDGET
}

/// How wide a title's logo is decoded: stremio-web's is `logo/medium`.
const LOGO_WIDTH: u32 = 800;

/// The least time between two asks of one discovery, so a media core that
/// answered at once could not turn the asks into a busy loop.
const SOURCE_ASK_SPACING: std::time::Duration = std::time::Duration::from_millis(50);

/// The ways to watch a title, or one episode of a series, by the episode's
/// own id. `again` counts the asks made because addons were still loading;
/// `started` is when the first of them was made.
///
/// Every ask of one opening of the page, for one episode, names the same
/// discovery: the media core asks each addon once in it and keeps what each
/// answered, so the listing only grows. The process id keeps a discovery of a
/// previous run of this interface from being taken for this one's.
fn spawn_sources(
    epoch: u64,
    panel: u64,
    kind: String,
    id: String,
    episode: Option<String>,
    again: u32,
    started: std::time::Instant,
) {
    let wait = if again > 0 {
        SOURCE_ASK_SPACING
    } else {
        Duration::ZERO
    };
    spawn_sources_after(wait, epoch, panel, kind, id, episode, again, started);
}

/// How long after a failed ask the same discovery is asked again.
const SOURCE_RETRY_AFTER: std::time::Duration = std::time::Duration::from_millis(500);

/// `spawn_sources`, after `wait`. Every ask is bounded by what is left of
/// the discovery's budget: one begun near its end does not run past it.
#[allow(clippy::too_many_arguments)]
fn spawn_sources_after(
    wait: Duration,
    epoch: u64,
    panel: u64,
    kind: String,
    id: String,
    episode: Option<String>,
    again: u32,
    started: std::time::Instant,
) {
    let era = account_era();
    detached("mediabox-tv-detail-sources", async move {
        tokio::time::sleep(wait).await;
        let client = rpc::Client::new(socket_path());
        let query = format!(
            "{}.{epoch}.{panel}.{}",
            std::process::id(),
            episode.as_deref().unwrap_or("-")
        );
        let left = SOURCE_BUDGET.saturating_sub(started.elapsed());
        let asked = tokio::time::timeout(
            left,
            client.streams(&kind, &id, episode.as_deref(), Some(&query)),
        )
        .await;
        let failed = |why: String| DetailAnswer::NoSources {
            episode: episode.clone(),
            panel,
            why,
            again,
            started,
        };
        let answer = match asked {
            Ok(Ok(streams)) => {
                // The parsed listing is what the rows are laid out from; the
                // raw array is what goes back when one is chosen.
                let raw = streams
                    .get("streams")
                    .and_then(|value| value.as_array())
                    .cloned()
                    .unwrap_or_default();
                match serde_json::from_value::<model::StreamListing>(streams) {
                    Ok(listing) => DetailAnswer::Sources {
                        episode: episode.clone(),
                        panel,
                        listing: Box::new(listing),
                        raw,
                        again,
                        started,
                    },
                    Err(e) => failed(format!("kaynak listesi çözülemedi: {e}")),
                }
            }
            Ok(Err(e)) => failed(e.to_string()),
            Err(_) => failed(format!(
                "kaynaklar {} s içinde gelmedi",
                SOURCE_BUDGET.as_secs()
            )),
        };
        let _ = slint::invoke_from_event_loop(move || {
            if account_era() == era {
                with_app(|app| app.detail_loaded(epoch, Ok(answer)));
            }
        });
    });
}

/// One search, made when it was asked for: Ara, Enter, or a suggestion chosen.
///
/// Not debounced and not made while typing. Every searchable catalogue is asked
/// once, at the same time, by the media core.
fn spawn_search(generation: u64, query: String) {
    detached("mediabox-tv-search", async move {
        let client = rpc::Client::new(socket_path());
        let answer = client
            .search(&query)
            .await
            .map(|results| state::search_shelves(&results))
            .map_err(|e| e.to_string());

        let _ = slint::invoke_from_event_loop(move || {
            with_app(|app| app.searched(generation, answer));
        });
    });
}

/// Suggestions for what is in the box, a quarter of a second after the last
/// key -- stremio-web's figure for the same thing. They come from the media
/// core's local index, so nothing here reaches an addon.
fn spawn_suggest(generation: u64, query: String) {
    // What the box is currently typing, readable from a thread that has no
    // access to the interface. The screen's own counter is the authority; this
    // is a copy of it kept where the wait can see it.
    static TYPING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    TYPING.store(generation, std::sync::atomic::Ordering::Relaxed);

    detached("mediabox-tv-suggest", async move {
        if !query.is_empty() {
            tokio::time::sleep(SUGGEST_DEBOUNCE).await;
            if TYPING.load(std::sync::atomic::Ordering::Relaxed) != generation {
                return;
            }
        }
        let client = rpc::Client::new(socket_path());
        let Ok(found) = client.suggest(&query).await else {
            return;
        };
        let _ = slint::invoke_from_event_loop(move || {
            with_app(|app| app.suggested(generation, query, found.items));
        });
    });
}

fn spawn_plan(epoch: u64, url: Option<String>, raw: serde_json::Value) {
    detached("mediabox-tv-plan", async move {
        let client = rpc::Client::new(socket_path());
        let plan = match url.as_deref() {
            Some(url) => client.plan_for_url(url).await,
            None => client.plan_for_stream(&raw).await,
        };
        let plan = match plan {
            Ok(plan) => Some(plan),
            Err(e) => {
                eprintln!("mediabox-tv.plan failed: {e}");
                None
            }
        };
        let _ = slint::invoke_from_event_loop(move || {
            with_app(|app| app.planned(epoch, plan));
        });
    });
}

/// Asks the control plane to hand the film over to Kodi.
/// A delay, as the reference writes one: a tenth of a second, with a comma.
fn seconds_shown(seconds: f64) -> String {
    format!("{seconds:.1}s").replace('.', ",")
}

/// Opens a source in Kodi. A transport error is as likely to be the
/// handover working -- the control plane stops this process while the call
/// is in flight -- as it is to be a failure, so only a refusal the control
/// plane answered with is reported, as `spawn_handoff` does.
fn spawn_play_on_kodi(url: Option<String>, raw: serde_json::Value, start: u64, watch: serde_json::Value) {
    detached("mediabox-tv-play-kodi", async move {
        let client = rpc::Client::new(socket_path());
        let stream = with_url(url.as_deref(), &raw);
        let stream = stream.as_ref();
        match client.play_on_kodi(url.as_deref(), stream, start, Some(&watch)).await {
            Ok(_) => eprintln!("mediabox-tv.play opened on kodi start={start}"),
            Err(rpc::Error::Refused { message, .. }) => {
                eprintln!("mediabox-tv.play kodi refused: {message}");
                let _ = slint::invoke_from_event_loop(move || {
                    with_app(|app| app.kodi_refused(message));
                });
            }
            Err(e) => eprintln!("mediabox-tv.play kodi call ended: {e}"),
        }
    });
}

fn spawn_handoff() {
    detached("mediabox-tv-handoff", async move {
        let client = rpc::Client::new(socket_path());
        // This process is being stopped while the call is in flight — the
        // control plane stops the unit as part of handing the display over —
        // so a transport error here is as likely to be the handover working as
        // it is to be a failure, and only a refusal the daemon actually
        // answered with is reported.
        match client.handoff_to_kodi().await {
            Ok(_) => eprintln!("mediabox-tv.play handed over to kodi"),
            Err(e) => {
                eprintln!("mediabox-tv.handoff failed: {e}");
                let message = e.to_string();
                let _ = slint::invoke_from_event_loop(move || {
                    with_app(|app| app.handoff_failed(message));
                });
            }
        }
    });
}

/// A film this interface started on its own video plane.
struct Playing {
    /// When the player was asked to start. A source takes a second or two to
    /// open and the plane is dark until it has.
    asked: std::time::Instant,
    /// Until when the controls stay up. None is a film with nothing over it,
    /// which is the ordinary state of watching one.
    controls_until: Option<std::time::Instant>,
    /// When the player was last asked where it had got to.
    polled: Option<std::time::Instant>,
    /// Whether a frame has actually reached the plane.
    ///
    /// "No picture" is not "the film has ended", and for the first seconds of
    /// every film it is exactly wrong: an interface that read it that way
    /// believed the film was over before its first frame arrived, went back
    /// to the home screen, and sent every transport key from then on to Kodi
    /// -- a film played with no way to pause, seek or stop it.
    seen: bool,
    /// How long to wait for that first frame before calling the source dead.
    grace: Duration,
    /// When that frame was last here and only the display was waited for
    /// (`platform::film_held_back`); the grace runs from then.
    held_until: Option<std::time::Instant>,
    /// The control plane's number for this film: how its ending is known.
    film: Option<u64>,
    /// Since when the plane has been dark after a picture.
    dark_since: Option<std::time::Instant>,
    /// Started by something else (the web interface, `mediaboxctl`) and
    /// taken up here: there is no page of it under the player until one is
    /// put there.
    adopted: bool,
    /// Which opening this is, of the ones started here (0: adopted). The
    /// control plane's answer to a start belongs to that start alone: an
    /// opening called off with Back answers late, and its refusal once
    /// closed the film opened after it (2026-10-18).
    opening: u64,
    /// A live channel: its number comes from the answer to tuning it, never
    /// from a status that may still be the channel before it.
    live: bool,
    /// The channel before this one was still on the plane when this one was
    /// asked for: its frames are not this one's, so the first frame counted
    /// is one after the plane has gone dark.
    previous_on_plane: bool,
    /// The receiver says the channel is encrypted: no frame will come, and
    /// none is waited for; the channel stays tuned for the next key.
    scrambled: bool,
    /// Opened in the player that was already playing the channel before:
    /// the plane never goes dark, so whether the picture came is the
    /// control plane's answer, not the plane's.
    continued: bool,
}

impl Playing {
    fn new() -> Self {
        Self {
            live: false,
            previous_on_plane: false,
            scrambled: false,
            continued: false,
            asked: std::time::Instant::now(),
            controls_until: None,
            polled: None,
            seen: false,
            grace: FIRST_FRAME_GRACE,
            held_until: None,
            film: None,
            dark_since: None,
            adopted: false,
            opening: 0,
        }
    }
}

/// A number for each film opened here, so a late answer finds its own.
fn next_opening() -> u64 {
    static OPENINGS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    OPENINGS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

/// What becomes of the control plane's answer to opening `opening`, given
/// the film this interface has now.
#[derive(Debug, PartialEq, Eq)]
enum OpeningAnswer {
    /// It is the film being opened: the answer is its.
    Ours,
    /// Another film, or none: Back, or a later start, came first.
    Stale,
}

fn opening_answer(now: Option<&Playing>, opening: u64) -> OpeningAnswer {
    match now {
        Some(playing) if playing.opening == opening => OpeningAnswer::Ours,
        _ => OpeningAnswer::Stale,
    }
}

/// A live channel whose player ends without a reason is opened again once
/// in this long; a second end is said instead.
const LIVE_REOPEN_ONCE: Duration = Duration::from_secs(60);
/// How often live television asks again for the channels and the guide.
const LIVE_REFRESH: Duration = Duration::from_secs(60);

/// How long a film may take to put its first frame on the plane before the
/// interface stops waiting for it. Measured on the appliance: a local file is
/// on screen in under a second, a stream over the network in two to four.
const FIRST_FRAME_GRACE: Duration = Duration::from_secs(25);

/// The same, for a film started where the account says it was left: opening a
/// remote file part of the way in is more round trips than opening it at the
/// start. Measured on the Plus with a 56 GB UHD remux behind a debrid link:
/// first frame at 21.6 s from the start and 26.4 s from 17:52 -- past the
/// plain grace, so a resumed film was stopped a second before it appeared.
const FIRST_FRAME_GRACE_RESUMED: Duration = Duration::from_secs(45);
/// How long the plane may stay dark after a picture, with the control plane
/// not saying how the film ended, before the interface stops waiting for it.
/// The control plane answers within a second of a player stopping; this is
/// for one that does not answer at all.
const DARK_WITHOUT_AN_ANSWER: Duration = Duration::from_secs(10);
/// How long after closing a film here a picture still on the plane is taken
/// for its last frame rather than a film someone else started.
const LEFT_FILM_QUIET: Duration = Duration::from_secs(3);
/// The width Discover's backdrop is decoded at, so that drawn across the
/// record it is as soft as the reference's blur(10px).
const DISCOVER_BLUR_WIDTH: u32 = 48;
/// How long Ok is held for the hold to be its own gesture.
const OK_HOLD: Duration = Duration::from_millis(500);
/// How often the open Wi-Fi screen asks after the link.
const WIFI_POLL: Duration = Duration::from_secs(3);
/// How often the open Bluetooth screen looks: what a search hears reaches the
/// list at this pace, and a device that connects by itself -- a remote woken
/// by a key -- says "Bağlı" without the page being opened again.
const BT_POLL: Duration = Duration::from_secs(2);
/// A held key the remote has stopped repeating and never released: taken as
/// let go, so one lost release does not swallow every press after it.
const OK_HOLD_LOST: Duration = Duration::from_millis(1500);

struct OkHold {
    at: Instant,
    seen: Instant,
    fired: bool,
}

/// How long a line along the bottom of the screen stays up.
///
/// Long enough to read a sentence twice from a sofa, short enough that it is
/// gone before the viewer has finished doing the next thing.
const NOTICE_LIFETIME: Duration = Duration::from_secs(6);

/// How long the Bluetooth card stays up before it slides away.
const DEVICE_TOAST_LIFETIME: Duration = Duration::from_millis(1800);
/// Quiet OS's device card carries a name and what happened: long enough to
/// read both.
const QUIET_DEVICE_CARD_LIFETIME: Duration = Duration::from_millis(3200);
/// After a device comes or goes, bluez is asked again at these two times:
/// its battery is not in the first answer.
const PERIPHERALS_FOLLOW_UP: Duration = Duration::from_secs(4);
const PERIPHERALS_FOLLOW_UP_LATER: Duration = Duration::from_secs(11);
/// And while any stays connected, this often, for the battery.
const PERIPHERALS_EVERY: Duration = Duration::from_secs(120);

/// A Bluetooth device connected to the box (`App::peripherals_read`).
#[derive(Clone, Debug)]
struct Peripheral {
    address: String,
    name: String,
    kind: &'static str,
    battery: i32,
}

/// The kernel's open Bluetooth links, `hci0:<handle>`. No such directory is
/// a box without Bluetooth, and no link; any other failure is not an answer.
fn bluetooth_links(class: &std::path::Path) -> std::io::Result<Vec<String>> {
    let dir = match std::fs::read_dir(class) {
        Ok(dir) => dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut links = Vec::new();
    for entry in dir {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.contains(':') {
            links.push(name);
        }
    }
    links.sort();
    Ok(links)
}

/// The devices connected in the daemon's answer, or none where it says it
/// could not read them (`devicesKnown`): that is not "nothing connected".
/// Only asked while the kernel has a link open, so a daemon too old to say
/// is not believed when it has no device connected: a listing that failed
/// looks just so from there.
fn connected_peripherals(answer: &Value) -> Option<Vec<Peripheral>> {
    let known = answer.get("devicesKnown").and_then(Value::as_bool);
    let devices = answer.get("devices")?.as_array()?;
    let connected: Vec<Peripheral> = devices
        .iter()
        .filter(|device| device.get("connected").and_then(Value::as_bool) == Some(true))
        .map(|device| {
            let address = device.get("address").and_then(Value::as_str).unwrap_or_default().to_string();
            Peripheral {
                name: device
                    .get("name")
                    .and_then(Value::as_str)
                    .map(crate::input::device_title)
                    .unwrap_or_else(|| address.clone()),
                kind: peripheral_kind(device.get("icon").and_then(Value::as_str)),
                battery: device.get("battery").and_then(Value::as_u64).map_or(-1, |level| level.min(100) as i32),
                address,
            }
        })
        .collect();
    known.unwrap_or(!connected.is_empty()).then_some(connected)
}

/// What is different between two looks at the devices connected: each one
/// that came (true), then each that went.
fn peripheral_changes(before: &[Peripheral], now: &[Peripheral]) -> Vec<(Peripheral, bool)> {
    let missing = |from: &[Peripheral], p: &Peripheral| !from.iter().any(|q| q.address == p.address);
    let came = now.iter().filter(|p| missing(before, p)).map(|p| (p.clone(), true));
    let went = before.iter().filter(|p| missing(now, p)).map(|p| (p.clone(), false));
    came.chain(went).collect()
}

/// What a device is, from bluez's class icon (its `Icon` property).
fn peripheral_kind(icon: Option<&str>) -> &'static str {
    match icon {
        Some("input-keyboard") => "keyboard",
        Some("input-mouse" | "input-tablet") => "mouse",
        Some("input-gaming") => "gamepad",
        Some("audio-headset" | "audio-headphones") => "headphones",
        Some("audio-card" | "audio-speakers") => "speaker",
        _ => "bluetooth",
    }
}

/// How long the controls stay up after the last press.
const CONTROLS_LINGER: Duration = Duration::from_secs(5);

/// How often the player is asked where it has got to, while it is up.
const POSITION_INTERVAL: Duration = Duration::from_millis(900);

/// What live television keeps between sessions: the channel left on, the
/// ones before it, the favourites. Beside the session file.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct LiveKept {
    #[serde(default)]
    last: Option<u16>,
    #[serde(default)]
    recent: Vec<u16>,
    #[serde(default)]
    favorites: Vec<u16>,
}

fn live_file() -> std::path::PathBuf {
    std::path::Path::new(&state_file()).with_file_name("live-tv.json")
}

fn read_live_kept() -> LiveKept {
    std::fs::read_to_string(live_file())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Written whole, off the event loop, by the interface's one ordered writer:
/// the favourites and the last channel land in the order they were changed,
/// and one that does not reach the disk is said.
fn write_live_kept(kept: LiveKept) {
    prefs::write_in_background(live_file(), kept);
}

fn spawn_live_channels() {
    detached("mediabox-tv-live-channels", async move {
        let client = rpc::Client::new(socket_path());
        let answer = client.call(serde_json::json!({"command": "live_channels"})).await;
        let (channels, tkgs, setup) = match answer {
            Ok(answer) => {
                let channels = serde_json::from_value(answer.get("channels").cloned().unwrap_or_default()).unwrap_or_default();
                let tkgs = answer.get("tkgs").filter(|v| !v.is_null()).and_then(|v| Some((
                    v.get("channels")?.as_u64()? as usize,
                    v.get("transponders")?.as_u64()? as usize,
                    v.get("updated")?.as_i64()?,
                    v.get("hd_first")?.as_bool()?,
                )));
                // The setup's settings: TKGS off, its categories hidden, HD first.
                let setup = answer.get("setup").and_then(|v| Some((
                    v.get("tkgs_off")?.as_bool()?,
                    v.get("categories_hidden")?.as_bool()?,
                    v.get("hd_first")?.as_bool()?,
                    v.get("running").and_then(|r| r.as_bool()).unwrap_or(false),
                    v.get("diseqc_port").and_then(|p| p.as_u64()).map(|p| p as u8),
                )));
                (channels, tkgs, setup)
            }
            Err(e) => {
                eprintln!("mediabox-tv.live channels failed: {e}");
                return;
            }
        };
        let _ = slint::invoke_from_event_loop(move || with_app(|app| app.live_channels_arrived(channels, tkgs, setup)));
    });
}

/// What the channel setup found.
struct TkgsResult {
    /// TKGS's services, of every kind.
    channels: usize,
    transponders: usize,
    updated: i64,
    /// Of them, the television and radio channels the list has.
    television: usize,
    radio: usize,
    /// The table's own text.
    title: String,
}

const LIVE_SETUP_REFRESH: Duration = Duration::from_millis(500);
const LIVE_SIGNAL_REFRESH: Duration = Duration::from_millis(700);

/// Whether a channel's pictures stopped: one came, and none for `stall`
/// since -- the chosen tolerance's (`LiveSignalTolerance::stall`; 1 s at
/// `Low`, fifty frames at 50 Hz, twenty-five at 25). No picture at all is
/// not a stop: a channel change gives the plane back (`video::Sink::clear`)
/// and the next channel's first picture is the opening's to wait for, on a
/// dark panel with nothing said.
/// Taken as a stop, every change said "Yayın akışı durdu" 0.2 s after the
/// key, 60 of 60 changes (2026-11-05).
fn live_stalled(arrived: Option<Instant>, now: Instant, stall: Duration) -> bool {
    arrived.is_some_and(|at| now.saturating_duration_since(at) >= stall)
}

/// Whether the stall shown changes. A stop that begins while the receiver's
/// `no_signal` waits out its tolerance is not shown: that wait decides, and
/// it ends within the tolerance -- shown as the loss, or called off, after
/// which a stop that is still a stop is shown at the next look. A stop
/// already shown stays until a picture comes.
fn live_stall_changes(stalled: bool, shown: bool, signal_pending: bool) -> bool {
    stalled != shown && !(stalled && signal_pending)
}

/// What a receiver state says of its USB device: gone (`reconnecting`),
/// there (a state only a receiver with its device reaches), or nothing --
/// a receiver that ended or failed says nothing of whether the device came
/// back (Plus, 2026-11-15 15:34:33: `failed` with the USB cable still out
/// was taken for the device back).
fn receiver_device_gone(state: Option<&str>) -> Option<bool> {
    match state? {
        "reconnecting" => Some(true),
        "starting" | "waiting_for_player" | "tuning" | "streaming" | "standby" | "no_signal" => Some(false),
        _ => None,
    }
}

/// Whether a player status's receiver part is about channel `tuned`: true
/// unless it names another service. A status with no selection (an older
/// receiver) is taken as it always was.
fn live_status_is_about(status: &Value, tuned: Option<u16>) -> bool {
    status
        .pointer("/live/receiver/selection/service_id")
        .and_then(Value::as_u64)
        .is_none_or(|sid| tuned.is_some_and(|tuned| u64::from(tuned) == sid))
}

/// What a channel whose pictures stopped says, from its receiver's state.
fn live_stall_words(state: Option<&str>) -> &'static str {
    match state {
        Some("reconnecting") => screens::live::RECEIVER_GONE,
        Some("tuning") => "Uydu alıcısı yeniden ayarlanıyor.",
        Some("no_signal") => "Sinyal yok.",
        _ => "Yayın akışı durdu; alıcıdan veri bekleniyor.",
    }
}

/// How often the receiver's link is asked for while live television is open.
const LIVE_RECEIVER_REFRESH: Duration = Duration::from_secs(1);

fn spawn_live_receiver() {
    detached("mediabox-tv-live-receiver", async move {
        let client = rpc::Client::new(socket_path());
        match client.call(serde_json::json!({"command": "live_receiver"})).await {
            Ok(answer) => {
                let usable = answer.get("usable").and_then(Value::as_bool).unwrap_or(true);
                let problem = answer.get("problem").and_then(Value::as_str).map(str::to_string);
                let _ = slint::invoke_from_event_loop(move || with_app(|app| app.live_receiver_arrived(usable, problem)));
            }
            Err(error) => eprintln!("mediabox-tv.live receiver link failed: {error}"),
        }
    });
}

/// How long one signal request may go unanswered: a reading starts the
/// receiver when none is up (seconds), and is given up on after that.
const LIVE_SIGNAL_DEADLINE: Duration = Duration::from_secs(15);

/// How often, and how far apart, the end of a reading is sent while it does
/// not reach the daemon: without it the receiver stays on the form's carrier.
const LIVE_SIGNAL_END_TRIES: u32 = 3;
const LIVE_SIGNAL_END_PAUSE: Duration = Duration::from_secs(1);

/// The signal request to send next of those waiting; what is to follow it is
/// left in `waiting`. A reading overtaken by a later request is dropped, so
/// the end waits for the one request on its way and not for every one made
/// before it. The end itself is never dropped: a reading after it starts the
/// receiver afresh.
fn next_signal_request(waiting: &mut Vec<Option<mediabox_core::LiveSource>>) -> Option<mediabox_core::LiveSource> {
    let after = match waiting.iter().rposition(Option::is_none) {
        Some(end) => waiting.split_off(end + 1),
        None => return waiting.drain(..).next_back().flatten(),
    };
    waiting.clear();
    waiting.extend(after.into_iter().next_back());
    None
}

/// The scan form's signal requests, one at a time and in the order made:
/// the one that ends the reading never overtakes the one that starts it.
fn spawn_live_signal(source: Option<mediabox_core::LiveSource>) {
    static QUEUE: std::sync::OnceLock<std::sync::Mutex<std::sync::mpsc::Sender<Option<mediabox_core::LiveSource>>>> =
        std::sync::OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (sender, requests) = std::sync::mpsc::channel::<Option<mediabox_core::LiveSource>>();
        detached("mediabox-tv-live-signal", async move {
            let client = rpc::Client::new(socket_path());
            let mut waiting = Vec::new();
            let mut tries = 0;
            loop {
                if waiting.is_empty() {
                    let Ok(request) = requests.recv() else { break };
                    waiting.push(request);
                }
                waiting.extend(requests.try_iter());
                let source = next_signal_request(&mut waiting);
                // One left unanswered does not hold the ones after it,
                // the end of the reading above all.
                let asked = client.call(serde_json::json!({"command": "live_signal", "source": &source}));
                let answer = tokio::time::timeout(LIVE_SIGNAL_DEADLINE, asked).await.unwrap_or_else(|_| {
                    Err(rpc::Error::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, "yanıt gelmedi")))
                });
                // A refusal is an answer: a scan has the receiver by then.
                if source.is_none() && matches!(answer, Err(rpc::Error::Io(_) | rpc::Error::Malformed(_))) {
                    tries += 1;
                    if tries < LIVE_SIGNAL_END_TRIES {
                        waiting.insert(0, None);
                        tokio::time::sleep(LIVE_SIGNAL_END_PAUSE).await;
                        continue;
                    }
                }
                tries = 0;
                match (answer, source) {
                    (Ok(answer), Some(source)) => {
                        let reading = (
                            answer.get("locked").and_then(Value::as_bool).unwrap_or(false),
                            answer.get("strength_pct").and_then(Value::as_u64),
                            answer.get("snr_db").and_then(Value::as_f64),
                        );
                        let _ = slint::invoke_from_event_loop(move || with_app(|app| app.live_signal_arrived(&source, reading)));
                    }
                    (Ok(_), None) => {}
                    (Err(error), _) => eprintln!("mediabox-tv.live signal failed: {error}"),
                }
            }
        });
        std::sync::Mutex::new(sender)
    });
    if queue.lock().unwrap_or_else(|p| p.into_inner()).send(source).is_err() {
        eprintln!("mediabox-tv.live signal requests have stopped");
    }
}

fn spawn_live_tkgs_update() {
    detached("mediabox-tv-live-tkgs", async move {
        let client = rpc::Client::new(socket_path());
        let result = client.call(serde_json::json!({"command": "live_tkgs_update"})).await.map(|answer| {
            let count = |key: &str| answer.get(key).and_then(serde_json::Value::as_u64).unwrap_or(0) as usize;
            TkgsResult {
                channels: count("channels"),
                transponders: count("transponders"),
                updated: answer.get("updated").and_then(serde_json::Value::as_i64).unwrap_or(0),
                television: count("television"),
                radio: count("radio"),
                title: answer.get("title").and_then(serde_json::Value::as_str).unwrap_or_default().to_string(),
            }
        }).map_err(|error| error.to_string());
        let _ = slint::invoke_from_event_loop(move || with_app(|app| app.live_tkgs_finished(result)));
    });
}

/// The manual scan: answered when it is done.
fn spawn_live_scan(source: Option<mediabox_core::LiveSource>, add_only: bool, free_only: bool, scrambled_only: bool, keep: mediabox_core::LiveScanKeep) {
    detached("mediabox-tv-live-scan", async move {
        let client = rpc::Client::new(socket_path());
        let request = match source {
            Some(source) => serde_json::json!({
                "command": "live_scan", "source": source, "free_only": free_only, "scrambled_only": scrambled_only, "keep": keep,
            }),
            None => serde_json::json!({"command": "live_satellite_scan", "add_only": add_only, "free_only": free_only, "scrambled_only": scrambled_only, "keep": keep}),
        };
        let result = client.call(request).await.map(|answer| {
            let count = |key: &str| answer.get(key).and_then(serde_json::Value::as_u64).unwrap_or(0) as usize;
            let first = answer.get("first").and_then(serde_json::Value::as_u64).map(|sid| sid as u16);
            (count("found"), count("added"), first)
        }).map_err(|error| error.to_string());
        let _ = slint::invoke_from_event_loop(move || with_app(|app| app.live_scan_finished(result)));
    });
}

/// One of the setup's settings, then the channel list it changes.
fn spawn_live_setting(row: screens::live::SetupRow, command: &'static str, key: &'static str, value: bool) {
    detached("mediabox-tv-live-setting", async move {
        let client = rpc::Client::new(socket_path());
        if let Err(error) = client.call(serde_json::json!({"command": command, key: value})).await {
            eprintln!("mediabox-tv.live {command} failed: {error}");
            // The request's value the other way round: what it was before.
            live_setting_refused(row, screens::live::Refused::Flag(!value), error.to_string());
        }
        // The list's answer puts the setting kept back on the screen.
        spawn_live_channels();
    });
}

/// A channel setup setting the control plane did not keep: said on its row,
/// and in the notice once the setup is left.
fn live_setting_refused(row: screens::live::SetupRow, before: screens::live::Refused, message: String) {
    let _ = slint::invoke_from_event_loop(move || {
        with_app(|app| {
            if let Some(live) = app.live.as_mut() {
                live.setting_refused(row, before);
            }
            app.say(format!("Ayar kaydedilemedi — {message}"));
            app.paint();
        })
    });
}

fn spawn_live_setup_progress() {
    detached("mediabox-tv-live-setup", async move {
        let client = rpc::Client::new(socket_path());
        match client.call(serde_json::json!({"command": "live_tkgs_progress"})).await {
            Ok(progress) => {
                let _ = slint::invoke_from_event_loop(move || with_app(|app| app.live_setup_progressed(progress)));
            }
            Err(error) => eprintln!("mediabox-tv.live setup progress failed: {error}"),
        }
    });
}

fn spawn_live_tkgs_cancel() {
    detached("mediabox-tv-live-tkgs-cancel", async move {
        let client = rpc::Client::new(socket_path());
        if let Err(error) = client.call(serde_json::json!({"command": "live_tkgs_cancel"})).await {
            eprintln!("mediabox-tv.live setup cancel failed: {error}");
        }
    });
}

/// From three hours back -- what is on now began some time ago -- to the
/// end of the guide's reach.
fn spawn_live_guide() {
    detached("mediabox-tv-live-guide", async move {
        let client = rpc::Client::new(socket_path());
        let now = screens::live::utc_now();
        let request = serde_json::json!({
            "command": "live_guide",
            "from": now - 3 * 3600,
            "to": now + screens::live::GUIDE_HORIZON,
        });
        let guide: std::collections::BTreeMap<u16, Vec<mediabox_core::LiveEvent>> = match client.call(request).await {
            Ok(answer) => serde_json::from_value(answer.get("events").cloned().unwrap_or_default()).unwrap_or_default(),
            Err(e) => {
                eprintln!("mediabox-tv.live guide failed: {e}");
                return;
            }
        };
        let _ = slint::invoke_from_event_loop(move || with_app(|app| app.live_guide_arrived(guide)));
    });
}

fn spawn_live_play(channel: mediabox_core::LiveChannel, opening: u64) {
    detached("mediabox-tv-live-play", async move {
        let client = rpc::Client::new(socket_path());
        let request = serde_json::json!({
            "command": "live_play_here",
            "service_id": channel.service_id,
            "source": channel.source,
            "title": channel.name,
        });
        match client.call(request).await {
            Ok(answer) => {
                let continued = answer.get("continued").and_then(Value::as_bool) == Some(true);
                if let Some(film) = answer.get("film").and_then(Value::as_u64) {
                    let _ = slint::invoke_from_event_loop(move || {
                        with_app(|app| {
                            if opening_answer(app.here.as_ref(), opening) == OpeningAnswer::Ours
                                && let Some(playing) = app.here.as_mut()
                            {
                                playing.film = Some(film);
                                // Opened in the running player: its first
                                // picture is the status's (`film_moved`).
                                if continued {
                                    playing.continued = true;
                                    app.paint();
                                }
                            }
                        })
                    });
                }
            }
            Err(rpc::Error::Refused { ref code, .. }) if code == "START_CALLED_OFF" => {
                eprintln!("mediabox-tv.live opening {opening} called off");
            }
            Err(e) => {
                eprintln!("mediabox-tv.live play failed: {e}");
                let why = match &e {
                    rpc::Error::Refused { message, .. } => message.clone(),
                    other => other.to_string(),
                };
                let _ = slint::invoke_from_event_loop(move || with_app(|app| app.live_refused(opening, why)));
            }
        }
    });
}

/// What the remote can do to a film playing on this interface's own video
/// plane. Closed for the same reason `KodiCommand` is.
enum HereCommand {
    PlayPause,
    Stop,
    /// Stop only the film of the player with this process id.
    StopPlayer(u32),
    Seek(i64),
    SeekTo(u64),
    Subtitle(i64),
    SubtitleChoose(String),
    /// An OpenSubtitles.com subtitle, with the viewer's yes to its download.
    SubtitleFetch(String),
    /// A kept OpenSubtitles.com subtitle, with the viewer's yes to it and not
    /// to a download.
    SubtitleUse(String),
    SubtitleAutoSync,
    Audio(i64),
    SubtitleDelay(f64),
    AudioDelay(f64),
    Speed(f64),
    Scale(mediabox_core::ScaleMode),
}

/// A caption request is out; the next tick does not ask again until it is
/// answered.
static CAPTION_ASKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// One stretch of a subtitle line in one style.
#[derive(Debug, Clone, PartialEq)]
struct Run {
    text: String,
    italic: bool,
    bold: bool,
}

/// A subtitle as mpv's `sub-text/ass` gives it, as lines of styled stretches.
///
/// mpv hands every text subtitle over in ASS: an SRT's `<i>` is `{\i1}`,
/// its `<b>` is `{\b1}`, a line break is `\N`, and two lines on screen at
/// once are two lines of text. Italic and bold are kept -- a voice off
/// screen is written in italics, and a subtitle that loses them says
/// something else -- `\r` puts both back, a drawing (`\p1`) is not text,
/// and every other tag (colour, position, fade) is left to a renderer that
/// draws ASS.
fn caption_lines(ass: &str) -> Vec<Vec<Run>> {
    let mut lines: Vec<Vec<Run>> = vec![Vec::new()];
    let (mut italic, mut bold, mut drawing) = (false, false, false);
    let mut text = String::new();
    let flush = |lines: &mut Vec<Vec<Run>>, text: &mut String, italic: bool, bold: bool| {
        if text.is_empty() {
            return;
        }
        let line = lines.last_mut().expect("there is always a line");
        match line.last_mut() {
            Some(last) if last.italic == italic && last.bold == bold => last.text.push_str(text),
            _ => line.push(Run { text: std::mem::take(text), italic, bold }),
        }
        text.clear();
    };
    let mut chars = ass.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '{' => {
                let mut block = String::new();
                for inner in chars.by_ref() {
                    if inner == '}' {
                        break;
                    }
                    block.push(inner);
                }
                flush(&mut lines, &mut text, italic, bold);
                for tag in block.split('\\').map(str::trim).filter(|tag| !tag.is_empty()) {
                    if tag == "r" || tag.starts_with('r') && !tag.starts_with("rnd") {
                        (italic, bold) = (false, false);
                    } else if let Some(value) = tag.strip_prefix('i').filter(|v| v.chars().all(|c| c.is_ascii_digit())) {
                        italic = value.parse::<u32>().is_ok_and(|v| v != 0);
                    } else if let Some(value) = tag.strip_prefix('b').filter(|v| v.chars().all(|c| c.is_ascii_digit())) {
                        // 1, or a weight: 700 is bold, 400 is not.
                        bold = value.parse::<u32>().is_ok_and(|v| v == 1 || v >= 600);
                    } else if let Some(value) = tag.strip_prefix('p').filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit())) {
                        drawing = value.parse::<u32>().is_ok_and(|v| v != 0);
                    }
                }
            }
            '\\' if matches!(chars.peek(), Some('N' | 'n' | 'h')) => {
                match chars.next() {
                    Some('N') => {
                        flush(&mut lines, &mut text, italic, bold);
                        lines.push(Vec::new());
                    }
                    Some('h') if !drawing => text.push('\u{a0}'),
                    Some('n') if !drawing => text.push(' '),
                    _ => {}
                }
            }
            '\n' => {
                flush(&mut lines, &mut text, italic, bold);
                lines.push(Vec::new());
            }
            _ if drawing => {}
            _ => text.push(ch),
        }
    }
    flush(&mut lines, &mut text, italic, bold);
    // Edges of a line are the file's spacing, not the film's words.
    for line in lines.iter_mut() {
        if let Some(first) = line.first_mut() {
            first.text = first.text.trim_start().to_string();
        }
        if let Some(last) = line.last_mut() {
            last.text = last.text.trim_end().to_string();
        }
        line.retain(|run| !run.text.is_empty());
    }
    lines.retain(|line| !line.is_empty());
    lines
}

/// The page of the film playing, from the control plane's status: its kind
/// and id, and the name and poster it was started with. None when it did not
/// say (a bare URL played from a shell).
fn page_of_film(status: &Value) -> Option<state::Item> {
    let watch = status.get("watch")?;
    let kind = watch.get("type").and_then(Value::as_str).filter(|kind| !kind.is_empty())?;
    let id = watch.get("id").and_then(Value::as_str).filter(|id| !id.is_empty())?;
    let mut item = state::Item::bare(kind, id);
    if let Some(name) = watch.get("name").and_then(Value::as_str) {
        item.title = name.to_string();
    }
    item.poster = watch.get("poster").and_then(Value::as_str).map(str::to_owned);
    Some(item)
}

/// The subtitle settings the control plane keeps, for the catalogue's
/// settings screen. The film's own status carries them and answers with no
/// film playing too; nothing else in it is read here.
/// "Ayarlar > İçerik": the account's content settings read, or one change
/// to them made, by the media core; its answer -- the settings as they now
/// are -- comes back to the event loop.
/// `model` made `rows`, a line changed only where it differs: each line
/// kept keeps its Slint instance (its `TouchArea`, its animations).
fn sync_rows<T: Clone + PartialEq + 'static>(model: &slint::VecModel<T>, rows: Vec<T>) {
    use slint::Model;
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
    }
    for (at, row) in rows.into_iter().enumerate() {
        if at < model.row_count() {
            if model.row_data(at).as_ref() != Some(&row) {
                model.set_row_data(at, row);
            }
        } else {
            model.push(row);
        }
    }
}

/// Returns the request's number: each asked after it has a higher one.
/// `uid`: for a change, the account whose settings it was made on.
fn spawn_content(change: Option<screens::content::Change>, uid: Option<String>) -> u64 {
    use mediabox_core::Request;
    use screens::content::Change;
    let request = match &change {
        None => Request::MediaContent,
        Some(Change::Position { key, position }) => Request::MediaContentChange {
            change: serde_json::json!({"key": key, "position": position, "uid": uid}),
        },
        Some(Change::Visible { key, visible }) => Request::MediaContentChange {
            change: serde_json::json!({"key": key, "visible": visible, "uid": uid}),
        },
        Some(Change::Title { key, title }) => Request::MediaContentChange {
            change: serde_json::json!({"key": key, "title": title, "uid": uid}),
        },
        Some(Change::Create { name, include, exclude }) => Request::MediaPresetCreate {
            change: serde_json::json!({"name": name, "include": include, "exclude": exclude, "uid": uid}),
        },
        Some(Change::Select(id)) => Request::MediaPresetSelect { id: id.clone(), uid: uid.clone() },
        Some(Change::Delete(id)) => Request::MediaPresetDelete { id: id.clone(), uid: uid.clone() },
    };
    // Named, never shown: a key carries the addon's address, and an
    // address may carry the addon's own key to a debrid service.
    let what = match &change {
        None => "read",
        Some(Change::Position { .. }) => "move",
        Some(Change::Visible { .. }) => "show or hide",
        Some(Change::Title { .. }) => "rename",
        Some(Change::Create { .. }) => "preset create",
        Some(Change::Select(_)) => "preset select",
        Some(Change::Delete(_)) => "preset delete",
    };
    static ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let asked = ASKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if change.is_some() && uid.is_none() {
        // Settings of no known account: not sent, as a change the media
        // core would refuse.
        slint::Timer::single_shot(std::time::Duration::ZERO, move || {
            with_app(|app| app.content_answered(asked, change, Err("no account".to_string())));
        });
        return asked;
    }
    let era = account_era();
    detached("mediabox-tv-content", async move {
        let client = rpc::Client::new(socket_path());
        let answer = client.request(&request).await.map_err(|error| {
            eprintln!("mediabox-tv.content {what} failed: {error}");
            error.to_string()
        });
        let _ = slint::invoke_from_event_loop(move || {
            if account_era() == era {
                with_app(|app| app.content_answered(asked, change, answer));
            }
        });
    });
    asked
}

/// Asks the interface's own player where it has got to.
/// One question at a time: asked for while one is out, it is asked once more
/// when that one is answered, which may have been read before whatever the
/// asker had just changed.
fn spawn_here_status() {
    use std::sync::atomic::{AtomicU32, Ordering};
    static WANTED: AtomicU32 = AtomicU32::new(0);
    if WANTED.fetch_add(1, Ordering::SeqCst) > 0 {
        return;
    }
    detached("mediabox-tv-here-status", async move {
        let client = rpc::Client::new(socket_path());
        loop {
            let wanted = WANTED.load(Ordering::SeqCst);
            if let Ok(status) = client.status_here().await {
                let _ = slint::invoke_from_event_loop(move || {
                    with_app(|app| app.film_moved(status));
                });
            }
            // However many asked meanwhile, one more answers them all.
            if WANTED.compare_exchange(wanted, 0, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                return;
            }
        }
    });
}

/// How the control plane says this film ended, if it has: only ever the
/// ending of the film with this number, never the last film's.
fn ending_of(status: &Value, film: Option<u64>) -> Option<Value> {
    let film = film?;
    status
        .get("finished")
        .filter(|finished| finished.get("film").and_then(Value::as_u64) == Some(film))
        .cloned()
}

/// What the queue of the subtitle settings carries.
enum SubtitleSetting {
    Keep(Value),
    /// What the control plane keeps, for `App::subtitle_preferences_read`.
    Read,
}

/// Whether a later press of the same setting is waiting behind this one,
/// which then need not be sent: the later one says it all.
fn overtaken(request: &Value, waiting: &std::collections::VecDeque<SubtitleSetting>) -> bool {
    waiting
        .iter()
        .any(|later| matches!(later, SubtitleSetting::Keep(later) if later["command"] == request["command"]))
}

/// The settings the control plane keeps in its subtitle preferences. One at a
/// time, in the order pressed: sent on a thread each, two presses could
/// arrive the other way round and the first be the one kept. Reading them
/// waits its turn too, so it is never of a moment before a choice it follows.
///
/// A choice that is refused, or is in force and not on the disk, is said, and
/// what the control plane keeps is read back.
fn spawn_subtitle_setting(setting: SubtitleSetting) {
    static QUEUE: std::sync::OnceLock<std::sync::mpsc::Sender<SubtitleSetting>> = std::sync::OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (send, receive) = std::sync::mpsc::channel::<SubtitleSetting>();
        detached("mediabox-tv-subset", async move {
            let client = rpc::Client::new(socket_path());
            let mut waiting = std::collections::VecDeque::new();
            // Of the choices made here, how many are behind a reading.
            let mut answered = 0;
            while let Some(setting) = waiting.pop_front().or_else(|| receive.recv().ok()) {
                waiting.extend(receive.try_iter());
                let request = match setting {
                    SubtitleSetting::Keep(request) => request,
                    SubtitleSetting::Read => {
                        match client.subtitle_settings().await {
                            Ok(status) => {
                                let _ = slint::invoke_from_event_loop(move || {
                                    with_app(|app| app.subtitle_preferences_read(answered, status));
                                });
                            }
                            Err(e) => eprintln!("mediabox-tv.subtitles preferences unavailable: {e}"),
                        }
                        continue;
                    }
                };
                answered += 1;
                if overtaken(&request, &waiting) {
                    continue;
                }
                let failed = match client.keep_setting(request).await {
                    Ok(answer) => answer
                        .get("unsaved")
                        .and_then(Value::as_str)
                        .map(|why| format!("Seçim şimdilik geçerli ama kaydedilemedi: {why}")),
                    Err(rpc::Error::Io(error)) => Some(format!("Ayarın uygulandığı doğrulanamadı: {error}")),
                    Err(error) => Some(format!("Ayar uygulanamadı: {error}")),
                };
                if let Some(message) = failed {
                    eprintln!("mediabox-tv.settings {message}");
                    let _ = slint::invoke_from_event_loop(move || with_app(|app| app.say(message)));
                    waiting.push_back(SubtitleSetting::Read);
                }
            }
        });
        send
    });
    let _ = queue.send(setting);
}

/// Stops of a film waiting for a control plane to hear them: the film they are
/// for is not taken for one somebody else started meanwhile.
static STOPS_WAITING: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Back pressed while the control plane was starting again. Where the film
/// lives through that (`platform::film_player`), the press must too: asked
/// until it is answered, of that player alone -- a film started since is
/// another's.
async fn stop_when_answered(client: &rpc::Client, player: u32) -> rpc::Result<Value> {
    use std::sync::atomic::Ordering;
    const PATIENCE: Duration = Duration::from_secs(15);
    STOPS_WAITING.fetch_add(1, Ordering::SeqCst);
    let since = Instant::now();
    let answer = loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        match client.stop_here_if(player).await {
            Err(rpc::Error::Io(_) | rpc::Error::Malformed(_)) if since.elapsed() < PATIENCE => {}
            answer => break answer,
        }
    };
    STOPS_WAITING.fetch_sub(1, Ordering::SeqCst);
    answer
}

fn spawn_here(command: HereCommand) {
    let player = matches!(command, HereCommand::Stop).then(platform::film_player).flatten();
    detached("mediabox-tv-here", async move {
        let client = rpc::Client::new(socket_path());
        let answer = match command {
            HereCommand::PlayPause => client.transport_here(serde_json::json!("play_pause")).await,
            HereCommand::Seek(seconds) => {
                client
                    .transport_here(serde_json::json!({"seek": {"seconds": seconds}}))
                    .await
            }
            HereCommand::SeekTo(seconds) => {
                client
                    .transport_here(serde_json::json!({"seek_to": {"seconds": seconds}}))
                    .await
            }
            HereCommand::Subtitle(id) => {
                client
                    .transport_here(serde_json::json!({"subtitle": {"id": id}}))
                    .await
            }
            HereCommand::SubtitleChoose(id) => {
                client
                    .transport_here(serde_json::json!({"subtitle_choose": {"id": id}}))
                    .await
            }
            HereCommand::SubtitleFetch(id) => {
                client
                    .transport_here(serde_json::json!({"subtitle_choose": {"id": id, "confirmed": true, "download": true}}))
                    .await
            }
            HereCommand::SubtitleUse(id) => {
                client
                    .transport_here(serde_json::json!({"subtitle_choose": {"id": id, "confirmed": true, "download": false}}))
                    .await
            }
            HereCommand::SubtitleAutoSync => {
                client.transport_here(serde_json::json!("subtitle_auto_sync")).await
            }

            HereCommand::Audio(id) => {
                client
                    .transport_here(serde_json::json!({"audio": {"id": id}}))
                    .await
            }
            HereCommand::SubtitleDelay(seconds) => {
                client
                    .transport_here(serde_json::json!({"subtitle_delay": {"seconds": seconds}}))
                    .await
            }
            HereCommand::AudioDelay(seconds) => {
                client
                    .transport_here(serde_json::json!({"audio_delay": {"seconds": seconds}}))
                    .await
            }
            HereCommand::Speed(value) => {
                client
                    .transport_here(serde_json::json!({"speed": {"value": value}}))
                    .await
            }
            HereCommand::Scale(mode) => {
                client
                    .transport_here(serde_json::json!({"scale": {"mode": mode}}))
                    .await
            }
            HereCommand::Stop => match (client.stop_here().await, player) {
                (Err(rpc::Error::Io(_) | rpc::Error::Malformed(_)), Some(pid)) => stop_when_answered(&client, pid).await,
                (answer, _) => answer,
            },
            HereCommand::StopPlayer(pid) => client.stop_here_if(pid).await,
        };
        if let Err(e) = answer {
            eprintln!("mediabox-tv.here failed: {e}");
        }
    });
}

/// What goes to the control plane beside a source: the addon's stream
/// itself when it is played by it, and with a URL only the column's mark of
/// it (`playedKey`), which makes it the one last used once it plays -- the
/// whole descriptor is not carried twice. A source without one (the
/// appliance's own library) sends nothing beside its URL.
fn with_url(url: Option<&str>, raw: &serde_json::Value) -> Option<serde_json::Value> {
    match url {
        None => Some(raw.clone()),
        Some(_) => raw.get("playedKey").map(|key| serde_json::json!({"playedKey": key})),
    }
}

/// Starts the film on this interface's own video plane.
///
/// The name and the length go with it. Neither is the player's to work out —
/// a film opened from the catalogue is played through a session whose address
/// is a hexadecimal identifier with no duration in it — and this is the one
/// moment both are known.
fn spawn_play_here(
    url: Option<String>,
    raw: serde_json::Value,
    title: String,
    runtime: Option<u64>,
    start: u64,
    watch: serde_json::Value,
    opening: u64,
    panel: u64,
) {
    detached("mediabox-tv-play-here", async move {
        let client = rpc::Client::new(socket_path());
        let stream = with_url(url.as_deref(), &raw);
        let stream = stream.as_ref();
        match client
            .play_here(url.as_deref(), stream, start, Some(title.as_str()), runtime, Some(&watch))
            .await
        {
            Ok(answer) => {
                eprintln!("mediabox-tv.play started here=true");
                // It plays: the column shows it as the one last used of its
                // video when it is back in view (the control plane kept it).
                if let (Some(key), Some(video)) = (
                    raw.get("playedKey").cloned(),
                    watch.get("videoId").and_then(serde_json::Value::as_str).or_else(|| watch.get("id").and_then(serde_json::Value::as_str)).map(str::to_string),
                ) {
                    let id = watch.get("id").and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
                    let _ = slint::invoke_from_event_loop(move || {
                        with_app(|app| {
                            // Only the page and the opening it was started
                            // from: the same title, the same source column
                            // (`panel`: the episode's opening of it), and
                            // this film still the one opening or playing.
                            if opening_answer(app.here.as_ref(), opening) != OpeningAnswer::Ours {
                                return;
                            }
                            if let Some(detail) = app
                                .detail
                                .as_mut()
                                .filter(|detail| detail.id == id && detail.panel == panel)
                            {
                                detail.played(&key, &video);
                            }
                        });
                    });
                }
                // The control plane's number for this film: how its ending
                // will be recognised.
                if let Some(film) = answer.get("film").and_then(serde_json::Value::as_u64) {
                    let _ = slint::invoke_from_event_loop(move || {
                        with_app(|app| {
                            if opening_answer(app.here.as_ref(), opening) == OpeningAnswer::Ours
                                && let Some(playing) = app.here.as_mut()
                            {
                                playing.film = Some(film);
                            }
                        });
                    });
                }
            }
            // Called off -- Back, or a later start -- is what the viewer did,
            // not a failure: nothing is said, and nothing is closed.
            Err(rpc::Error::Refused { ref code, .. }) if code == "START_CALLED_OFF" => {
                eprintln!("mediabox-tv.play opening {opening} called off");
            }
            Err(e) => {
                eprintln!("mediabox-tv.play here failed: {e}");
                let notice = play_refusal(&e.to_string());
                let _ = slint::invoke_from_event_loop(move || {
                    with_app(|app| {
                        // Only the film that was being opened, and only before
                        // it showed: a refusal for another opening, or one
                        // that arrives after the picture, is not this film's.
                        if opening_answer(app.here.as_ref(), opening) == OpeningAnswer::Ours
                            && app.here.as_ref().is_some_and(|playing| !playing.seen)
                        {
                            app.leave_film(Some(notice));
                        }
                    });
                });
            }
        }
    });
}

/// What the viewer is told when the player refuses a source, in words rather
/// than the worker's error body.
fn play_refusal(error: &str) -> String {
    if error.contains("SOURCE_NOT_PREFERRED") {
        return "Bu kaynak açılamadı: yalnızca yedek olarak oynatılabiliyor. Başka bir kaynak seçin.".into();
    }
    if error.contains("DISPLAY_NOT_READ") {
        return "Bu kaynak HDR; bağlı ekranın HDR gösterip göstermediği henüz okunamadı. Ekran açıkken yeniden deneyin.".into();
    }
    // Refused for what this display or this chip cannot show, with the reasons
    // named (the worker's profiles other than the default one).
    if platform::stack().capability_profile.is_some() && error.contains("SOURCE_UNSUPPORTED") {
        let why = if error.contains("DV_PROFILE5_NO_BASE_LAYER") {
            "Dolby Vision'ın HDR10 katmanı olmayan türünde ve renkleri yanlış çıkar"
        } else if error.contains("DV_PROFILE_UNKNOWN") {
            "Dolby Vision, ama altındaki görüntünün hangi biçimde olduğunu söylemiyor; renkleri yanlış çıkar"
        } else if error.contains("HDR_FORMAT_UNSUPPORTED") {
            "HDR ve bağlı ekran bunu bildirmiyor"
        } else {
            "bu cihazın oynatamadığı bir biçimde"
        };
        return format!("Bu kaynak {why}. Başka bir kaynak seçin.");
    }
    // The worker's own sentence when it wrote one, not the JSON around it.
    let reason = error
        .split("\"message\": \"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or(error);
    format!("Kaynak açılamadı: {reason}")
}

/// The few things this interface asks the control plane to do that are not
/// about the catalogue. Each is one closed variant rather than a command, for
/// the same reason the daemon's own request type is an enum.
enum KodiCommand {
    PlayPause,
    Stop,
    Seek(i64),
    RestartPlayer,
    WakeTelevision,
    StandbyTelevision,
}

fn spawn_kodi(command: KodiCommand) {
    detached("mediabox-tv-control", async move {
        let client = rpc::Client::new(socket_path());
        // Asked for from the settings or the power menu, whose line still
        // says it is being done. The player's own keys have no such line.
        let failed = match command {
            KodiCommand::RestartPlayer => Some("Oynatıcı yeniden başlatılamadı"),
            KodiCommand::WakeTelevision => Some("Televizyon açma komutu iletilemedi"),
            KodiCommand::StandbyTelevision => Some("Televizyon kapatma komutu iletilemedi"),
            KodiCommand::PlayPause | KodiCommand::Stop | KodiCommand::Seek(_) => None,
        };
        let answer = match command {
            KodiCommand::PlayPause => client.kodi_play_pause().await,
            KodiCommand::Stop => client.kodi_stop().await,
            KodiCommand::Seek(seconds) => client.kodi_seek(seconds).await,
            KodiCommand::RestartPlayer => client.kodi_restart().await,
            KodiCommand::WakeTelevision => client.cec_wake_tv().await,
            KodiCommand::StandbyTelevision => client.cec_standby_tv().await,
        };
        if let Err(e) = answer {
            eprintln!("mediabox-tv.control failed: {e}");
            if let Some(failed) = failed {
                let _ = slint::invoke_from_event_loop(move || {
                    with_app(|app| app.say(format!("{failed}: {e}")));
                });
            }
        }
    });
}

/// Sign in to a Stremio account.
///
/// The password is moved in here, used once, and dropped when this future
/// ends. It is a field in a JSON body over the daemon's socket: never a process
/// argument, never a shell word, and never printed — the error path below
/// reports the daemon's message and nothing of what was typed.
fn spawn_media_login(email: String, password: String, ticket: u64) {
    detached("mediabox-tv-account", async move {
        let client = rpc::Client::new(socket_path());
        let answer = match client.media_login(&email, &password).await {
            // The login's own reply is not what the screen shows: a fresh
            // status is, so that what is drawn is what the box would tell
            // anybody else who asked. Only whether it was written down is
            // the reply's to say.
            Ok(reply) => (client.status().await, not_saved(&reply)),
            Err(error) => (Err(error), false),
        };
        drop(password);
        account_answer(answer, Some(ticket));
    });
}

/// One OpenSubtitles.com setting: sent, the status read again, and the
/// answer in the viewer's words. A key or a password is in `request` alone,
/// moved in and dropped here, never printed.
/// `ticket`: the form's request it answers; none for a row of the settings.
fn spawn_opensubtitles(request: mediabox_core::Request, done: &'static str, ticket: Option<u64>) {
    detached("mediabox-tv-opensubtitles", async move {
        let client = rpc::Client::new(socket_path());
        let answer = client.request(&request).await;
        drop(request);
        let (said, kept) = match &answer {
            Ok(_) => (done.to_string(), true),
            Err(error) => (opensubtitles_refusal(&error.to_string()), false),
        };
        let status = client.status().await.ok();
        let _ = slint::invoke_from_event_loop(move || {
            with_app(|app| app.opensubtitles_answered(said, kept, ticket, status));
        });
    });
}

/// What the box's refusal means, in the viewer's words: by the code the
/// worker answered, never the words it was asked with.
fn opensubtitles_refusal(raw: &str) -> String {
    let said = |code: &str| raw.contains(code);
    if said("OPENSUBTITLES_KEY_REFUSED") {
        "OpenSubtitles.com API anahtarını kabul etmedi".into()
    } else if said("OPENSUBTITLES_ACCOUNT_REFUSED") {
        "Kullanıcı adı ya da şifre yanlış".into()
    } else if said("OPENSUBTITLES_RATE_LIMITED") {
        "OpenSubtitles.com beklemeyi istiyor, biraz sonra yeniden deneyin".into()
    } else if said("OPENSUBTITLES_UNREACHABLE") {
        "OpenSubtitles.com'a ulaşılamadı".into()
    } else if said("OPENSUBTITLES_NO_KEY") {
        "Önce API anahtarını kaydedin".into()
    } else {
        "Kaydedilemedi".into()
    }
}

/// What signing in or out says when it holds only until the next start.
fn not_saved(reply: &Value) -> bool {
    reply.get("sessionSaved").and_then(Value::as_bool) == Some(false)
}

fn account_answer((answer, lost): (rpc::Result<Value>, bool), ticket: Option<u64>) {
    let answer = answer.map_err(|error| error.to_string());
    let _ = slint::invoke_from_event_loop(move || {
        with_app(|app| app.account_answered(answer, lost, ticket));
    });
}

fn spawn_media_logout() {
    detached("mediabox-tv-account", async move {
        let client = rpc::Client::new(socket_path());
        let answer = match client.media_logout().await {
            Ok(reply) => (client.status().await, not_saved(&reply)),
            Err(error) => (Err(error), false),
        };
        account_answer(answer, None);
    });
}

/// Fetch the catalogue again, because the account behind it changed.
///
/// The loader thread runs until it has something and then stops, which is
/// right for a box that has just been turned on and wrong for one whose
/// add-ons have just been replaced.
fn spawn_home_reload(spotlight: prefs::Spotlight) {
    // A new load: rows of the account before this one are not taken for this
    // one's, and a catalogue the new account does not have leaves the board.
    spawn_loader(spotlight);
}

/// The board's indicator lights.
///
/// Unlike the fire-and-forget calls above, this one carries its answer back to
/// the event loop. The daemon replies with the light status it actually
/// reached, and that is what the row must show: a press that was refused —
/// a board with no controllable lights, an unwritable sysfs — has to put the
/// row back rather than leave the chosen mode sitting there as though it had
/// worked.
/// One call about the display; the answer comes back to the event loop.
fn spawn_ethernet(request: mediabox_core::Request) {
    detached("mediabox-tv-ethernet", async move {
        let client = rpc::Client::new(socket_path());
        let answer = client.request(&request).await.map_err(|error| {
            eprintln!("mediabox-tv.ethernet {request:?} failed: {error}");
            error.to_string()
        });
        let _ = slint::invoke_from_event_loop(move || {
            with_app(|app| app.ethernet_answered(answer));
        });
    });
}

/// One call about sound; the answer comes back to the event loop.
/// The number of the last sound request sent: only its answer is drawn.
static AUDIO_SENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Ask the daemon about sound, one request at a time and in the order asked.
///
/// A held volume key repeats sixteen to twenty-four times a second. Each press
/// used to go out on a thread of its own, the answers came back in any order,
/// and each put its own level on the indicator: it jumped back and forth while
/// the key was held. As Android's AudioService takes volume keys on one
/// handler, in order, these go through one queue, and the indicator takes only
/// the answer to the last one sent -- the level the presses before it led to.
fn spawn_audio(request: mediabox_core::Request) {
    static QUEUE: std::sync::OnceLock<std::sync::mpsc::Sender<(mediabox_core::Request, u64)>> =
        std::sync::OnceLock::new();
    let ticket = AUDIO_SENT.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let queue = QUEUE.get_or_init(|| {
        let (send, receive) = std::sync::mpsc::channel::<(mediabox_core::Request, u64)>();
        detached("mediabox-tv-audio", async move {
            let client = rpc::Client::new(socket_path());
            let mut held = None;
            while let Some((mut request, mut ticket)) = held.take().or_else(|| receive.recv().ok()) {
                // Steps waiting behind this one in the same direction go as
                // one: each costs the daemon a round of device discovery
                // (~90 ms measured on the Plus), and a held key's twenty sent
                // one by one reached the level a second after the key was
                // let go. Only the same direction: at the end of the range
                // "up, up, down" is not the sum of its steps.
                while let mediabox_core::Request::AudioVolume { step: Some(step), volume: None, muted: None, toggle_mute: false } = &mut request {
                    match receive.try_recv() {
                        Ok((mediabox_core::Request::AudioVolume { step: Some(next), volume: None, muted: None, toggle_mute: false }, later))
                            if next.signum() == step.signum() =>
                        {
                            *step += next;
                            ticket = later;
                        }
                        Ok(other) => {
                            held = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                let announce = matches!(request, mediabox_core::Request::AudioVolume { .. });
                let answer = client.request(&request).await.map_err(|error| {
                    eprintln!("mediabox-tv.audio {request:?} failed: {error}");
                    error.to_string()
                });
                let _ = slint::invoke_from_event_loop(move || {
                    with_app(|app| app.audio_answered(answer, announce, ticket));
                });
            }
        });
        send
    });
    let _ = queue.send((request, ticket));
}

fn spawn_output(request: mediabox_core::Request) {
    detached("mediabox-tv-output", async move {
        let client = rpc::Client::new(socket_path());
        let answer = client.output(&request).await.map_err(|error| {
            eprintln!("mediabox-tv.output {request:?} failed: {error}");
            error.to_string()
        });
        let _ = slint::invoke_from_event_loop(move || {
            with_app(|app| app.output_answered(answer));
        });
    });
}

/// What this process committed, to the daemon. Called by the platform after
/// every mode set; the daemon takes it for the output and sink the observer
/// sees, and the web page and `mediaboxctl` read it as the applied state.
/// One at a time, in the order committed: two commits a frame apart, reported
/// on threads of their own, could leave the daemon with the earlier one. One
/// not answered in time does not hold the ones after it: what is on the wire
/// by then is reported afresh, behind them.
fn report_output(report: mediabox_core::OwnerReport) {
    const REPORT_PATIENCE: Duration = Duration::from_secs(2);
    static QUEUE: std::sync::OnceLock<std::sync::mpsc::Sender<mediabox_core::OwnerReport>> = std::sync::OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (send, receive) = std::sync::mpsc::channel::<mediabox_core::OwnerReport>();
        detached("mediabox-tv-output-report", async move {
            let client = rpc::Client::new(socket_path());
            while let Ok(report) = receive.recv() {
                match tokio::time::timeout(REPORT_PATIENCE, client.owner_report(&report)).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => eprintln!("mediabox-tv.output report failed: {error}"),
                    Err(_) => {
                        eprintln!("mediabox-tv.output report not answered in {} s", REPORT_PATIENCE.as_secs());
                        let _ = slint::invoke_from_event_loop(platform::report_output_again);
                    }
                }
            }
        });
        send
    });
    let _ = queue.send(report);
}

/// Notes the daemon's word on the display from `as_of`
/// (`OutputStatus::as_of`), and says whether it is the newest so far.
fn output_heard(as_of: u64) -> bool {
    thread_local! {
        static NEWEST: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }
    NEWEST.with(|newest| {
        let is = as_of >= newest.get();
        newest.set(newest.get().max(as_of));
        is
    })
}

/// The daemon's account of the display, followed: the setting it says is in
/// force here -- the trial's, or the kept one -- is put on the wire when it
/// is not what is there. A daemon that restarted mid-trial took the trial
/// back, and this is how the wire hears of it; an `Apply` lost on the way is
/// made up for the same way. False for an account older than one already
/// heard, which is not followed. `polled`: see `platform::follow_output`.
fn follow_output(output: &Value, polled: bool) -> bool {
    let Ok(status) = serde_json::from_value::<mediabox_core::OutputStatus>(output.clone()) else {
        return true;
    };
    // An event about it may have been missed; one already heard, or an answer
    // older than it, changes nothing.
    if let Some(now) = status.deciding {
        platform::film_deciding(now);
    }
    // Asked before a setting that has come since: what it says is in force
    // no longer is.
    if !output_heard(status.as_of) {
        return false;
    }
    let Some(ours) = platform::identity() else { return true };
    if status.display.as_ref().and_then(|display| display.identity()) != Some(ours.clone()) {
        return true;
    }
    match (&status.trial, &status.content) {
        // The event about them may have been missed.
        (None, Some(content)) if !content.modes.is_empty() => {
            platform::film_modes(content.asked, content.modes.iter().map(|mode| mode.timing_key).collect());
        }
        _ => platform::no_film_modes(status.as_of),
    }
    // A trial first, then a film's frame rate, then what is kept: the same
    // order the daemon puts them on the wire in.
    let (wanted, trial, content) = match (&status.trial, &status.content) {
        (Some(trial), _) => (trial.setting.clone(), Some(trial.id), false),
        (None, Some(content)) => (content.setting.clone(), None, true),
        (None, None) => (status.setting.clone(), None, false),
    };
    if wanted.edid_sha256 != ours.edid_sha256 {
        return true;
    }
    platform::follow_output(wanted, trial, content, polled);
    true
}

/// Save a fan curve for the next boot, or `None` to go back to this product's
/// default. The answer comes back to the event loop either way: a refusal is the
/// daemon's to explain.
fn spawn_fan(curve: Option<mediabox_core::FanCurve>) {
    detached("mediabox-tv-fan", async move {
        let client = rpc::Client::new(socket_path());
        let reset = curve.is_none();
        let answer = match &curve {
            Some(curve) => client.fan_curve_set(curve).await,
            None => client.fan_curve_reset().await,
        }
        .map_err(|error| {
            eprintln!("mediabox-tv.fan failed: {error}");
            error.to_string()
        });
        let _ = slint::invoke_from_event_loop(move || {
            with_app(|app| app.fan_answered(reset, answer));
        });
    });
}

/// A section of the status drawn as pressed, before the daemon has answered.
///
/// `kept` is the section as the daemon last said it was, while an answer is
/// waited for: what is drawn again when the last press is refused.
#[derive(Default)]
struct Drawn {
    kept: Option<Value>,
    sent: u64,
}

impl Drawn {
    /// A press, over a section drawn as `now`. Presses on top of one still
    /// waited for leave what the daemon said alone.
    fn pressed(&mut self, now: Value) -> u64 {
        self.kept.get_or_insert(now);
        self.sent += 1;
        self.sent
    }

    fn waiting(&self) -> bool {
        self.kept.is_some()
    }

    /// The daemon's answer to one press, `None` when it refused. Gives back
    /// what to draw, if that changes: a later press is still drawn as pressed.
    fn answered(&mut self, ticket: u64, answer: Option<Value>) -> Option<Value> {
        if ticket == self.sent {
            let kept = self.kept.take();
            return answer.or(kept);
        }
        if answer.is_some() && self.kept.is_some() {
            self.kept = answer;
        }
        None
    }
}

/// Presses of these and answers to them, counted: a status asked for before
/// one and read after it is older than what is drawn.
static PANEL_MOVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How long one of these may go unanswered: claiming the CEC bus is seconds.
const PANEL_DEADLINE: Duration = Duration::from_secs(15);

/// The HDMI-CEC panel's and the lights' changes, in the order pressed: each
/// carries the whole setting, so one arriving late would undo the next.
fn spawn_panel(request: mediabox_core::Request, ticket: u64) {
    type Queue = std::sync::OnceLock<std::sync::mpsc::Sender<(mediabox_core::Request, u64)>>;
    static CEC: Queue = Queue::new();
    static LEDS: Queue = Queue::new();
    static POWER: Queue = Queue::new();
    PANEL_MOVES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    type Answered = fn(&mut App, u64, Result<Value, String>);
    let (queue, name, answered): (&Queue, &str, Answered) = match request {
        mediabox_core::Request::CecSettingsSet { .. } => (&CEC, "mediabox-tv-cec", App::cec_answered),
        mediabox_core::Request::PowerSettingsChange { .. } => (&POWER, "mediabox-tv-power-settings", App::power_answered),
        _ => (&LEDS, "mediabox-tv-leds", App::leds_answered),
    };
    let queue = queue.get_or_init(|| {
        let (send, receive) = std::sync::mpsc::channel::<(mediabox_core::Request, u64)>();
        detached(name, async move {
            let client = rpc::Client::new(socket_path());
            while let Ok((request, ticket)) = receive.recv() {
                let answer = match tokio::time::timeout(PANEL_DEADLINE, client.request(&request)).await {
                    Ok(answer) => answer.map_err(|error| error.to_string()),
                    Err(_) => Err("yanıt gelmedi".into()),
                };
                if let Err(error) = &answer {
                    eprintln!("{name} {request:?} failed: {error}");
                }
                let _ = slint::invoke_from_event_loop(move || {
                    PANEL_MOVES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    with_app(|app| answered(app, ticket, answer));
                });
            }
        });
        send
    });
    let _ = queue.send((request, ticket));
}

/// Tells the daemon the box is in use, or was `ago`. That and nothing of what
/// was pressed.
fn spawn_activity(ago: Duration) {
    detached("mediabox-tv-activity", async move {
        let client = rpc::Client::new(socket_path());
        let request = mediabox_core::Request::PowerActivity { ago_ms: ago.as_millis() as u64 };
        match tokio::time::timeout(Duration::from_secs(5), client.request(&request)).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => eprintln!("mediabox-tv.activity not told: {error}"),
            Err(_) => eprintln!("mediabox-tv.activity not told: no answer"),
        }
    });
}

/// The power section again, after the daemon said it changed.
fn spawn_power_status() {
    detached("mediabox-tv-power-status", async {
        let client = rpc::Client::new(socket_path());
        let moves = PANEL_MOVES.load(std::sync::atomic::Ordering::SeqCst);
        let Ok(Ok(power)) =
            tokio::time::timeout(PANEL_DEADLINE, client.request(&mediabox_core::Request::PowerStatus)).await
        else {
            return;
        };
        let _ = slint::invoke_from_event_loop(move || {
            with_app(|app| {
                // Older than a press drawn since.
                if moves == PANEL_MOVES.load(std::sync::atomic::Ordering::SeqCst) && !app.power_drawn.waiting() {
                    app.draw_section("power", power);
                    app.recompose_settings();
                }
            });
        });
    });
}

fn spawn_live_startup(policy: mediabox_core::LiveReceiverStartupPolicy) {
    detached("mediabox-tv-live-startup", async move {
        let client = rpc::Client::new(socket_path());
        let answer = client
            .live_startup_policy_set(policy)
            .await
            .map_err(|error| {
                eprintln!("mediabox-tv.live-startup failed: {error}");
                match error {
                    rpc::Error::Refused { message, .. } => message,
                    other => other.to_string(),
                }
            })
            .and_then(|kept| screens::settings::kept_live_startup(&kept));
        let _ = slint::invoke_from_event_loop(move || {
            with_app(|app| app.live_startup_answered(answer));
        });
    });
}

fn spawn_live_tolerance(tolerance: mediabox_core::LiveSignalTolerance) {
    detached("mediabox-tv-live-tolerance", async move {
        let client = rpc::Client::new(socket_path());
        let answer = client
            .live_signal_tolerance_set(tolerance)
            .await
            .map_err(|error| {
                eprintln!("mediabox-tv.live-tolerance failed: {error}");
                match error {
                    rpc::Error::Refused { message, .. } => message,
                    other => other.to_string(),
                }
            })
            .and_then(|kept| screens::settings::kept_live_tolerance(&kept));
        let _ = slint::invoke_from_event_loop(move || {
            with_app(|app| app.live_tolerance_answered(answer));
        });
    });
}

/// The appliance's own power state, and the only call in this process that can
/// change it. Reached from one place: a confirmation whose focus started on
/// "Vazgeç" and was deliberately moved.
fn spawn_power(action: PowerAction) {
    detached("mediabox-tv-power", async move {
        eprintln!("mediabox-tv.power confirmed action={action:?}");
        let client = rpc::Client::new(socket_path());
        if let Err(e) = client.system_power(action).await {
            eprintln!("mediabox-tv.power failed: {e}");
            let message = e.to_string();
            let _ = slint::invoke_from_event_loop(move || {
                with_app(|app| app.say(format!("Yapılamadı — {message}")));
            });
        }
    });
}

/// Hands the television to another application.
fn spawn_launch(id: String, name: String) {
    detached("mediabox-tv-launch", async move {
        let client = rpc::Client::new(socket_path());
        if let Err(e) = client.application_launch(&id).await {
            eprintln!("mediabox-tv.launch {id} failed: {e}");
            let message = format!("{name} açılamadı — {e}");
            let _ = slint::invoke_from_event_loop(move || {
                with_app(|app| {
                    app.handed_over = false;
                    app.say(message);
                });
            });
        } else {
            eprintln!("mediabox-tv.launch {id} started");
        }
    });
}

/// The machine's own readings, on a slow timer: one thread for all four.
///
/// Each is asked and shown on its own, so what one of them waits for holds back
/// no other. `status` goes through the media worker, and shown together with
/// it the launcher's applications came 30 s after the first frame while the
/// internet was away (the Plus, 2026-12-24).
fn spawn_machine_poll() {
    /// One of the readings, asked again and again.
    async fn each<T: Send + 'static, F: Future<Output = rpc::Result<T>>>(
        ask: impl Fn(rpc::Client) -> F,
        show: fn(&mut App, bool, Option<T>),
    ) {
        loop {
            let asked_at = PANEL_MOVES.load(std::sync::atomic::Ordering::SeqCst);
            let era = account_era();
            let answer = ask(rpc::Client::new(socket_path())).await.ok();
            let _ = slint::invoke_from_event_loop(move || {
                // Asked under the account before: the status its change was
                // answered with is newer, and is the one kept.
                let answer = answer.filter(|_| account_era() == era);
                let overtaken = asked_at != PANEL_MOVES.load(std::sync::atomic::Ordering::SeqCst);
                with_app(|app| show(app, overtaken, answer));
            });
            tokio::time::sleep(vitals::EVERY).await;
        }
    }
    detached("mediabox-tv-vitals", async move {
        tokio::join!(
            each(|client| async move { client.applications().await }, |app, overtaken, display| {
                app.machine_read(overtaken, display, None, None, None)
            }),
            each(|client| async move { client.status().await }, |app, overtaken, status| {
                app.machine_read(overtaken, None, status, None, None)
            }),
            each(|client| async move { client.diagnostics().await }, |app, overtaken, diagnostics| {
                app.machine_read(overtaken, None, None, diagnostics, None)
            }),
            each(|client| async move { client.kodi_status().await }, |app, overtaken, kodi| {
                app.machine_read(overtaken, None, None, None, kodi)
            }),
        );
    });
}

fn spawn_open(url: String) {
    detached("mediabox-tv-open", async move {
        let client = rpc::Client::new(socket_path());
        if let Err(e) = client.browser_open(&url).await {
            eprintln!("mediabox-tv.trailer failed: {e}");
        }
    });
}

/// Asks the control plane for the catalogue and the account's library, until
/// it answers with the catalogue. Sent when "Filmler ve Diziler" is opened.
///
/// The board is asked for as stremio-core's board is: the list of its
/// catalogues first, with the library, then every catalogue on its own, each
/// shown in its place the moment it answers. Asked as one answer, the board
/// was as slow as its slowest third-party host -- up to the media core's six
/// seconds, measured 5.4 s on the appliance for one slow row among fifteen.
///
/// It asks again if nothing came back, and that is not defensive
/// programming — it is the difference between a working television and a broken
/// one after a power cut. Measured on the appliance, one second into a cold
/// boot:
///
///   mediabox-tv.load media_home+library_ms=16
///   mediabox-tv.load home failed: media worker HTTP 502 Bad Gateway:
///     UPSTREAM_FAILED api.strem.io is unreachable (urlopen error [Errno 16])
///
/// The daemon was up; its upstreams were not, because the network was still
/// coming up. The interface asked sixteen milliseconds after it started, took
/// the refusal as the answer, and showed an empty catalogue until somebody
/// restarted the unit — which, on this box, is what starting a film and coming
/// back happens to do. Hence the retry, and hence the unit now waiting for the
/// network as well as for the daemon.
/// One load of the board: rows answered for an earlier one are not this one's.
/// Which account the interface is on: moved by every sign-in and sign-out.
/// An answer asked for under another one is not taken.
static ACCOUNT_ERA: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn account_era() -> u64 {
    ACCOUNT_ERA.load(std::sync::atomic::Ordering::SeqCst)
}

static BOARD_LOAD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Catalogues of the board asked at once: the media core's own home fan-out.
/// It serves twelve ordinary requests at a time, and the detail page,
/// Discover and the player share the other four. Measured on the appliance,
/// six left the last two addons' rows to a second round (all rows at
/// 1.4-2.6 s against 0.8-1.2 s for the board asked as one answer).
const BOARD_FAN_OUT: usize = 8;

/// Whether a newer load of the board has begun since `load`.
fn board_superseded(load: u64) -> bool {
    BOARD_LOAD.load(std::sync::atomic::Ordering::SeqCst) != load
}

/// The places for catalogue requests, shared by every load of the board: a
/// load begun while another is still asking does not double the requests.
fn board_gate() -> std::sync::Arc<tokio::sync::Semaphore> {
    static GATE: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> =
        std::sync::OnceLock::new();
    GATE.get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(BOARD_FAN_OUT)))
        .clone()
}

/// The newest load of the board, told to every load under way: one that is
/// no longer the newest stops at once, whatever it is waiting for.
fn board_cancel() -> &'static tokio::sync::watch::Sender<u64> {
    static CANCEL: std::sync::OnceLock<tokio::sync::watch::Sender<u64>> =
        std::sync::OnceLock::new();
    CANCEL.get_or_init(|| tokio::sync::watch::Sender::new(0))
}

/// How many titles a catalogue "Günün Seçimi" takes its titles from is
/// asked for: a page of it, as stremio-core asks a catalogue
/// (`CATALOG_PAGE_SIZE`), where a shelf shows its first `RAIL_LIMIT`.
const SPOTLIGHT_PAGE: u32 = 100;

/// `spotlight`: "Günün Seçimi" as it is set; the catalogues it takes its
/// titles from are asked for a whole page, the others for a shelf.
fn spawn_loader(spotlight: prefs::Spotlight) {
    // The new load is the board's from now: whatever the one before it still
    // has under way is not taken, and it stops asking.
    let load = BOARD_LOAD.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    board_cancel().send_modify(|newest| *newest = (*newest).max(load));
    let mut cancelled = board_cancel().subscribe();
    std::thread::Builder::new()
        .name("mediabox-tv-data".into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };

            // The load runs until it ends or a newer one begins: then the
            // plan, the library, a place at the gate and every catalogue
            // still asked are dropped where they are, and with the runtime
            // their tasks and connections, so the places go to the new load
            // without waiting for an old answer.
            let body = async {
                let client = rpc::Client::new(socket_path());
                let began = Instant::now();

                for attempt in 1u32.. {
                    let at = Instant::now();
                    // The library comes on its own: it is the account's, asked
                    // of Stremio, and measured at 350 ms it held every row back
                    // by as much when the two were awaited together.
                    let library = {
                        let client = client.clone();
                        tokio::spawn(async move { client.library().await })
                    };
                    let plan = client.home_catalogs().await;
                    eprintln!(
                        "mediabox-tv.load attempt={attempt} catalogs_ms={}",
                        at.elapsed().as_millis()
                    );

                    let plan = match plan {
                        Ok(plan) => Some(plan.catalogs),
                        Err(e) => {
                            eprintln!("mediabox-tv.load catalogues failed: {e}");
                            None
                        }
                    };
                    // The board as planned: every catalogue in its place, with
                    // what it showed before until it answers again.
                    let asked = plan.clone().unwrap_or_default();
                    let posted = slint::invoke_from_event_loop(move || {
                        with_app(|app| app.board_planned(load, plan, None));
                    });
                    if posted.is_err() {
                        return;
                    }
                    let library = tokio::spawn(async move {
                        let library = match library.await {
                            Ok(Ok(library)) => Some(library),
                            Ok(Err(e)) => {
                                eprintln!("mediabox-tv.load library failed: {e}");
                                None
                            }
                            Err(_) => None,
                        };
                        // Failed or not, the library has answered: the board
                        // no longer waits to know where its first shelf is.
                        let _ = slint::invoke_from_event_loop(move || {
                            with_app(|app| {
                                if library.is_some() {
                                    app.board_planned(load, None, library);
                                }
                                app.library_answered(load);
                            });
                        });
                    });

                    // The spotlight's catalogues: its titles are those of the
                    // whole answer with a backdrop (`merge_spotlight_items`
                    // over the page), not of the shelf's first few.
                    let spotted: Vec<prefs::CatalogKey> = if spotlight.enabled {
                        let plan = state::plan_catalogues(&asked);
                        spotlight::picks(&plan, &spotlight).into_iter().filter_map(|at| spotlight::key(&plan[at])).collect()
                    } else {
                        Vec::new()
                    };
                    // Each catalogue on its own, shown as it comes: a slow one
                    // is late, it does not hold the others.
                    let gate = board_gate();
                    let mut rows = tokio::task::JoinSet::new();
                    for (index, row) in asked.into_iter().enumerate() {
                        let client = client.clone();
                        let gate = gate.clone();
                        let limit = match state::plan_catalogues(std::slice::from_ref(&row)).first().and_then(spotlight::key) {
                            Some(key) if spotted.contains(&key) => SPOTLIGHT_PAGE,
                            _ => state::RAIL_LIMIT as u32,
                        };
                        rows.spawn(async move {
                            let _place = gate.acquire_owned().await;
                            if board_superseded(load) {
                                return (index, row, Err("superseded".to_string()), Duration::ZERO);
                            }
                            let at = Instant::now();
                            let answer = client
                                .catalog_row(&row.kind, &row.catalog_id, &row.addon_id, limit)
                                .await
                                .map(|found| found.items)
                                .map_err(|e| e.to_string());
                            (index, row, answer, at.elapsed())
                        });
                    }
                    let mut first = true;
                    while let Some(done) = rows.join_next().await {
                        if board_superseded(load) {
                            // A newer load has the board: what this one still
                            // has under way is dropped, not waited for.
                            rows.abort_all();
                            library.abort();
                            eprintln!("mediabox-tv.load load={load} superseded; stopped");
                            return;
                        }
                        let Ok((index, row, answer, took)) = done else {
                            continue;
                        };
                        match &answer {
                            Ok(items) => {
                                eprintln!(
                                    "mediabox-tv.load row={index} {}/{} items={} ms={} since_open_ms={}",
                                    row.addon_id,
                                    row.catalog_id,
                                    items.len(),
                                    took.as_millis(),
                                    began.elapsed().as_millis()
                                );
                                if first && !items.is_empty() {
                                    first = false;
                                    eprintln!(
                                        "mediabox-tv.load first_row_ms={}",
                                        began.elapsed().as_millis()
                                    );
                                }
                            }
                            Err(e) => eprintln!(
                                "mediabox-tv.load row={index} {}/{} failed after {} ms: {e}",
                                row.addon_id,
                                row.catalog_id,
                                took.as_millis()
                            ),
                        }
                        let posted = slint::invoke_from_event_loop(move || {
                            with_app(|app| app.board_row(load, index, answer));
                        });
                        if posted.is_err() {
                            return;
                        }
                    }
                    eprintln!("mediabox-tv.load all_rows_ms={}", began.elapsed().as_millis());
                    // The library's shelf, if it is later than every row: the
                    // runtime it runs on ends with this loop.
                    let _ = library.await;

                    // Whether this answer is worth stopping at is the home
                    // model's decision, not this thread's, so it is asked.
                    let (sender, receiver) = tokio::sync::oneshot::channel();
                    let posted = slint::invoke_from_event_loop(move || {
                        with_app(|app| {
                            let _ = sender.send(app.board_done(load));
                        });
                    });
                    if posted.is_err() {
                        return;
                    }
                    if receiver.await.unwrap_or(false) {
                        return;
                    }

                    // One second, two, four, eight, then every fifteen. A
                    // television left on overnight with no network should be
                    // showing its catalogue the moment there is one, without
                    // having asked for it four thousand times.
                    let wait = match attempt {
                        1 => 1,
                        2 => 2,
                        3 => 4,
                        4 => 8,
                        _ => 15,
                    };
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    if board_superseded(load) {
                        return;
                    }
                }
            };
            runtime.block_on(async {
                tokio::select! {
                    () = body => {}
                    _ = cancelled.wait_for(|newest| *newest != load) => {
                        eprintln!("mediabox-tv.load load={load} superseded; stopped");
                    }
                }
            });
            // Dropping the runtime drops the tasks the load still had.
            drop(runtime);
        })
        .expect("the loader thread could not be started");
}

/// Reads the daemon's event stream for as long as the process lives,
/// reconnecting when it ends.
fn spawn_bus_listener() {
    std::thread::Builder::new()
        .name("mediabox-tv-bus".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(e) => {
                    eprintln!("mediabox-tv.bus no runtime: {e}");
                    return;
                }
            };

            runtime.block_on(async move {
                loop {
                    if let Err(e) = read_events().await {
                        eprintln!("mediabox-tv.bus disconnected: {e}");
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            });
        })
        .expect("the input thread could not be started");
}

async fn read_events() -> Result<(), Box<dyn std::error::Error>> {
    let mut response = reqwest::Client::new()
        .get(events_url())
        .send()
        .await?
        .error_for_status()?;

    // Connected: a daemon that has just started knows nothing about the
    // display until it is told, and its runtime directory -- the plan Kodi and
    // the browser start from -- went with the last one.
    let _ = slint::invoke_from_event_loop(platform::report_output_again);

    // Frames are newline-delimited and small; assembling them here avoids
    // pulling a stream adapter crate in for four lines of work.
    let mut pending = String::new();
    while let Some(chunk) = response.chunk().await? {
        pending.push_str(&String::from_utf8_lossy(&chunk));

        while let Some(at) = pending.find('\n') {
            let line: String = pending.drain(..=at).collect();
            deliver(line.trim_end());
        }
    }

    Ok(())
}

fn deliver(line: &str) {
    // Keepalives arrive as comment frames and carry no payload.
    let Some(payload) = line.strip_prefix("data: ") else {
        return;
    };
    if let Ok(event) = serde_json::from_str::<mediabox_core::OutputEvent>(payload) {
        let _ = slint::invoke_from_event_loop(move || {
            with_app(|app| app.output_event(event));
        });
        return;
    }
    if let Ok(event) = serde_json::from_str::<mediabox_core::AudioEvent>(payload) {
        let _ = slint::invoke_from_event_loop(move || {
            with_app(|app| app.audio_event(event));
        });
        return;
    }
    if let Ok(event) = serde_json::from_str::<mediabox_core::PowerEvent>(payload) {
        let _ = slint::invoke_from_event_loop(move || {
            with_app(|app| app.power_event(event));
        });
        return;
    }
    let Ok(event) = serde_json::from_str::<InputEvent>(payload) else {
        return;
    };

    // Through CEC the press, the hold and the release each arrive as their
    // own event. The release matters only to Ok, whose hold means something
    // on a poster or a paired device; `bus_input` drops the rest.
    let (action, pressed, source) = (event.action, event.pressed, event.source);
    let _ = slint::invoke_from_event_loop(move || {
        with_app(|app| app.bus_input(action, pressed, source));
    });
}

#[cfg(test)]
mod tests {
    use super::{Drawn, Peripheral, connected_peripherals, next_signal_request, peripheral_changes};
    use mediabox_core::{LiveSource, SatellitePolarisation};
    use serde_json::json;

    /// Back while ten readings wait sends the end next, not eleventh; and an
    /// end is not lost to a reading started after it.
    #[test]
    fn the_end_of_a_signal_reading_does_not_wait_behind_the_readings() {
        let on = |frequency_khz| {
            Some(LiveSource::Satellite { frequency_khz, symbol_rate_ksps: 27500, polarisation: SatellitePolarisation::Vertical })
        };
        let mut waiting = vec![on(1), on(1), on(2), None];
        assert_eq!(next_signal_request(&mut waiting), None);
        assert!(waiting.is_empty());
        let mut waiting = vec![on(1), None, on(2), on(3)];
        assert_eq!(next_signal_request(&mut waiting), None);
        assert_eq!(waiting, [on(3)]);
        assert_eq!(next_signal_request(&mut waiting), on(3));
        assert!(waiting.is_empty());
        let mut waiting = vec![on(1), on(2)];
        assert_eq!(next_signal_request(&mut waiting), on(2));
        assert!(waiting.is_empty());
    }

    /// A refused press goes back to what the daemon last kept, not to what
    /// an earlier press drew.
    #[test]
    fn a_refused_setting_is_drawn_as_the_daemon_kept_it() {
        let mut drawn = Drawn::default();
        let first = drawn.pressed(json!("kept"));
        assert_eq!(drawn.answered(first, None), Some(json!("kept")));
        assert!(!drawn.waiting());

        let first = drawn.pressed(json!("kept"));
        let second = drawn.pressed(json!("drawn by the first"));
        assert_eq!(drawn.answered(first, None), None);
        assert!(drawn.waiting());
        assert_eq!(drawn.answered(second, None), Some(json!("kept")));

        let first = drawn.pressed(json!("kept"));
        let second = drawn.pressed(json!("drawn by the first"));
        assert_eq!(drawn.answered(first, Some(json!("first"))), None);
        assert_eq!(drawn.answered(second, None), Some(json!("first")));
    }

    /// One look at bluez can find several devices come and gone, and each
    /// is said; one whose battery alone moved is not.
    #[test]
    fn every_device_that_came_or_went_is_a_change() {
        let device = |address: &str, battery| Peripheral {
            address: address.into(),
            name: address.into(),
            kind: "bluetooth",
            battery,
        };
        let said = |before: &[Peripheral], now: &[Peripheral]| -> Vec<(String, bool)> {
            peripheral_changes(before, now).into_iter().map(|(p, came)| (p.address, came)).collect()
        };
        let two = [device("a", 80), device("b", -1)];
        assert_eq!(said(&two, &[]), [("a".to_string(), false), ("b".to_string(), false)]);
        assert_eq!(said(&two, &[device("b", 40), device("c", -1)]), [("c".to_string(), true), ("a".to_string(), false)]);
        assert!(said(&two, &[device("a", 79), device("b", 10)]).is_empty());
    }

    /// A list the daemon could not read is no news; an empty one it could is.
    #[test]
    fn devices_that_could_not_be_read_are_not_devices_gone() {
        let device = serde_json::json!({"address": "a", "name": "Kulaklık", "connected": true, "battery": 80});
        let read = |answer| connected_peripherals(&answer).map(|now| now.len());
        assert_eq!(read(serde_json::json!({"devices": [], "devicesKnown": false})), None);
        assert_eq!(read(serde_json::json!({"devices": [], "devicesKnown": true})), Some(0));
        assert_eq!(read(serde_json::json!({"devices": [device]})), Some(1), "a daemon that does not say");
        assert_eq!(read(serde_json::json!({"devices": []})), None, "nor whether it could read them");
    }

    #[test]
    fn a_new_board_load_supersedes_the_one_before_at_once_and_shares_its_gate() {
        use std::sync::atomic::Ordering;
        let before = super::BOARD_LOAD.load(Ordering::SeqCst);
        let older = before;
        // What spawn_loader does first, on the caller's thread.
        let newer = super::BOARD_LOAD.fetch_add(1, Ordering::SeqCst) + 1;
        assert!(super::board_superseded(older));
        assert!(!super::board_superseded(newer));
        let gate = super::board_gate();
        assert!(std::sync::Arc::ptr_eq(&gate, &super::board_gate()));
        assert_eq!(gate.available_permits(), super::BOARD_FAN_OUT);
    }

    /// CR-09: a load that is no longer the newest is told so at once, while
    /// it waits on anything, and does not wait for an answer to find out.
    #[test]
    fn a_load_under_way_is_told_at_once_that_a_newer_one_began() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let older = super::BOARD_LOAD.load(std::sync::atomic::Ordering::SeqCst);
        super::board_cancel().send_modify(|newest| *newest = (*newest).max(older));
        let mut cancelled = super::board_cancel().subscribe();
        let told = runtime.block_on(async {
            let waiting = tokio::spawn(async move {
                // An RPC that never answers, as the review's eight held ones.
                let held = std::future::pending::<()>();
                tokio::select! {
                    () = held => false,
                    _ = cancelled.wait_for(|newest| *newest != older) => true,
                }
            });
            tokio::task::yield_now().await;
            let newer = super::BOARD_LOAD.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            super::board_cancel().send_modify(|newest| *newest = (*newest).max(newer));
            tokio::time::timeout(std::time::Duration::from_secs(1), waiting).await
        });
        assert!(matches!(told, Ok(Ok(true))), "{told:?}");
    }

    #[test]
    fn a_discovery_is_asked_again_by_its_state_not_by_a_count_of_answers() {
        let loading = vec!["torrentio".to_string()];
        // Five quick partial answers are not the end of it.
        for asked in 0..50u64 {
            assert!(super::sources_owed(
                &loading,
                std::time::Duration::from_millis(asked * 60)
            ));
        }
        let done = std::time::Duration::from_millis(100);
        assert!(!super::sources_owed(&[], done), "complete");
        let late = super::SOURCE_BUDGET;
        assert!(!super::sources_owed(&loading, late), "bounded");
    }

    use super::{
        OpeningAnswer, Playing, ending_of, next_opening, opening_answer, page_of_film, parse_kodi_return, play_refusal,
    };

    /// 2026-10-18: Back called opening A off, Ok opened B, and A's refusal --
    /// arriving late -- closed B with "açılış geri alındı". An answer goes
    /// to its own opening only.
    #[test]
    fn a_late_answer_belongs_to_its_own_opening_only() {
        let b = Playing { opening: 2, ..Playing::new() };
        assert_eq!(opening_answer(Some(&b), 2), OpeningAnswer::Ours);
        assert_eq!(opening_answer(Some(&b), 1), OpeningAnswer::Stale, "A's answer, B on");
        assert_eq!(opening_answer(None, 1), OpeningAnswer::Stale, "A's answer after Back");
        let adopted = Playing { adopted: true, ..Playing::new() };
        assert_eq!(opening_answer(Some(&adopted), 1), OpeningAnswer::Stale);
        assert!(next_opening() < next_opening());
    }

    #[test]
    fn a_film_ends_only_when_the_control_plane_says_that_film_ended() {
        let status = serde_json::json!({
            "film": 8,
            "finished": {"film": 7, "outcome": "failed", "message": "Oynatma 0:40:00 konumunda kesildi"},
        });
        // The last film's ending is not this one's.
        assert!(ending_of(&status, Some(8)).is_none());
        // Nor anything before this film has a number.
        assert!(ending_of(&status, None).is_none());
        assert_eq!(ending_of(&status, Some(7)).unwrap()["outcome"], "failed");
        assert!(ending_of(&serde_json::json!({"film": 8, "finished": null}), Some(8)).is_none());
    }

    /// What mpv v0.41 answered for an SRT with <i> and <b> in it: the voice
    /// off screen stays italic, the bold word bold, the lines as they were.
    #[test]
    fn a_styled_subtitle_keeps_its_italics_and_its_lines() {
        use super::{Run, caption_lines};
        let run = |text: &str, italic: bool, bold: bool| Run { text: text.into(), italic, bold };
        let lines = caption_lines("{\\i1}Dış ses: Merhaba.{\\i0}\\Nİkinci satır {\\b1}kalın{\\b0} ve {\\i1}italik{\\i0}.");
        assert_eq!(
            lines,
            vec![
                vec![run("Dış ses: Merhaba.", true, false)],
                vec![
                    run("İkinci satır ", false, false),
                    run("kalın", false, true),
                    run(" ve ", false, false),
                    run("italik", true, false),
                    run(".", false, false),
                ],
            ]
        );
        // Position and colour are dropped, the words kept; \\r resets; a
        // drawing is not text; two events on screen are two lines.
        let lines = caption_lines("{\\an8\\c&H00FFFF&\\i1}Üstte{\\r} düz\n{\\p1}m 0 0 l 10 10{\\p0}Alt\\hsatır");
        assert_eq!(lines, vec![vec![run("Üstte", true, false), run(" düz", false, false)], vec![run("Alt\u{a0}satır", false, false)]]);
        assert!(caption_lines("").is_empty());
        assert!(caption_lines("{\\i1}{\\i0}  ").is_empty());
        // A weight is bold from 600 up.
        assert_eq!(caption_lines("{\\b700}A{\\b400}B"), vec![vec![run("A", false, true), run("B", false, false)]]);
    }

    /// A film started elsewhere is known by what the control plane says of
    /// it: its page, so Back from the player goes there and not home.
    #[test]
    fn an_adopted_film_has_its_own_page_under_the_player() {
        let status = serde_json::json!({"film": 3, "finished": null, "watch": {
            "type": "movie", "id": "tt22526100", "videoId": null, "name": "The Love Hypothesis", "poster": "https://p/x.jpg"}});
        let item = page_of_film(&status).unwrap();
        assert_eq!((item.kind.as_str(), item.id.as_str(), item.title.as_str()), ("movie", "tt22526100", "The Love Hypothesis"));
        assert_eq!(item.poster.as_deref(), Some("https://p/x.jpg"));
        // A bare address played from a shell has no page.
        assert!(page_of_film(&serde_json::json!({"film": 3, "watch": null})).is_none());
        assert!(page_of_film(&serde_json::json!({"film": 3})).is_none());
    }

    /// Back from Kodi in the same boot is the title's page; a note left by
    /// an earlier boot is not, which keeps a cold start on the home screen.
    #[test]
    fn only_a_handover_in_this_boot_brings_the_title_back() {
        let note = "boot-a\nseries\ntt33049767\n";
        assert_eq!(
            parse_kodi_return(note, "boot-a"),
            Some(("series".into(), "tt33049767".into()))
        );
        assert_eq!(parse_kodi_return(note, "boot-b"), None);
        assert_eq!(parse_kodi_return(note, ""), None);
        assert_eq!(parse_kodi_return("boot-a\n", "boot-a"), None);
    }

    /// The screenshot of 2026-09-26: the worker's 409 body is not what the
    /// viewer reads.
    #[test]
    fn a_refused_source_is_told_in_words_not_the_workers_json() {
        let error = r#"media worker HTTP 409 Conflict: {"error": {"code": "SOURCE_NOT_PREFERRED", "message": "this source is only playable as a fallback; resolve a safer rendition first"}}"#;
        let text = play_refusal(error);
        assert!(text.starts_with("Bu kaynak açılamadı"), "{text}");
        assert!(!text.contains('{'));

        let other = r#"media worker HTTP 502 Bad Gateway: {"error": {"code": "UPSTREAM", "message": "debrid timed out"}}"#;
        assert_eq!(play_refusal(other), "Kaynak açılamadı: debrid timed out");
    }
}

#[cfg(test)]
mod live_flow_tests {
    use super::*;

    #[test]
    fn a_channel_change_is_not_a_stop() {
        let now = Instant::now();
        for tolerance in mediabox_core::LiveSignalTolerance::ALL {
            let stall = tolerance.stall();
            // The plane given back at the change: no picture yet, nothing said.
            assert!(!live_stalled(None, now, stall));
            assert!(!live_stalled(Some(now - stall / 2), now, stall));
            assert!(live_stalled(Some(now - stall), now, stall));
        }
    }

    #[test]
    fn a_stop_does_not_cut_short_the_wait_for_the_signal() {
        // Not stalled before, stopped now, the receiver's no_signal waiting:
        // nothing shown yet.
        assert!(!live_stall_changes(true, false, true));
        // The same stop with nothing pending (Low, or the wait over): shown.
        assert!(live_stall_changes(true, false, false));
        // A stop already shown is not lifted by a wait, only by a picture.
        assert!(!live_stall_changes(true, true, true));
        assert!(live_stall_changes(false, true, true));
        assert!(!live_stall_changes(false, false, true));
    }

    #[test]
    fn only_a_receiver_with_its_device_says_the_device_is_back() {
        assert_eq!(receiver_device_gone(Some("reconnecting")), Some(true));
        for there in ["starting", "waiting_for_player", "tuning", "streaming", "standby", "no_signal"] {
            assert_eq!(receiver_device_gone(Some(there)), Some(false), "{there}");
        }
        for silent in ["failed", "ended", "stopping", "something_new"] {
            assert_eq!(receiver_device_gone(Some(silent)), None, "{silent}");
        }
        assert_eq!(receiver_device_gone(None), None);
    }

    #[test]
    fn a_status_of_the_channel_before_says_nothing_of_this_one() {
        let of = |sid: u64| serde_json::json!({"live": {"receiver": {"state": "no_signal", "selection": {"service_id": sid}}}});
        assert!(live_status_is_about(&of(10801), Some(10801)));
        assert!(!live_status_is_about(&of(10801), Some(10802)), "the zap's old channel");
        assert!(!live_status_is_about(&of(10801), None));
        let bare = serde_json::json!({"live": {"receiver": {"state": "no_signal"}}});
        assert!(live_status_is_about(&bare, Some(10802)), "no selection: taken as before");
    }

    #[test]
    fn the_stall_follows_the_tolerance() {
        use mediabox_core::LiveSignalTolerance::{Balanced, High, Low};
        let now = Instant::now();
        let stopped = Some(now - Duration::from_millis(1_500));
        assert!(live_stalled(stopped, now, Low.stall()), "today's 1 s");
        assert!(!live_stalled(stopped, now, Balanced.stall()));
        assert!(!live_stalled(stopped, now, High.stall()));
        let stopped = Some(now - Duration::from_millis(2_500));
        assert!(live_stalled(stopped, now, Balanced.stall()));
        assert!(!live_stalled(stopped, now, High.stall()));
        assert!(live_stalled(Some(now - Duration::from_secs(3)), now, High.stall()));
    }
}
