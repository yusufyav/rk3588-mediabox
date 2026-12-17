//! When the panel rests.
//!
//! One policy for the whole box, here and nowhere else: the interface, Kodi
//! and the browser keep no clocks of their own for it. Nothing looks at the
//! picture. What is known is who used the box last, and whether something is
//! playing:
//!
//! - **use** comes from whoever holds the input devices. The television's
//!   interface grabs its keyboards, mice and remotes and says so
//!   (`PowerActivity`); CEC and the phone's remote pass through this daemon;
//!   the browser's compositor says it (`ext-idle-notify`); Kodi is asked how
//!   long it has been idle, at the moment it matters.
//! - **playing** is the playback supervisor's (films and live television),
//!   Kodi's own player list, and the compositor's idle inhibitors. What cannot
//!   be read is taken as playing: a panel left on is a smaller fault than one
//!   that goes dark over a film.
//!
//! [`Machine`] is the policy: plain state and the clock it is given, no I/O.
//! [`Power`] holds it for the daemon, and [`run`] sleeps until the machine's
//! next deadline or until something is said -- there is no tick.
//!
//! The screensaver is drawn by the interface, over itself, and only while it
//! holds the display. Display sleep is `<Standby>` to a television that is
//! showing this box, and nothing else: no output is switched off here. Why the
//! display controller's own switch is not used is in docs/power.md.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mediabox_core::{PowerChange, PowerEvent, PowerSettings, PowerState, PowerStatus};
use tokio::sync::{Notify, broadcast};

pub const SETTINGS_FILE: &str = "/var/lib/mediabox/power.json";
/// Use this recent is `Active` in the status; after it, `Idle`.
const IN_USE: Duration = Duration::from_secs(60);

/// Which of the display's owners is on the panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// The television's interface.
    Interface,
    Kodi,
    Browser,
    /// Nobody, or another product.
    Other,
}

/// What an owner other than the interface is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    Quiet,
    /// Somebody is at it or a video holds it awake; its compositor says one
    /// word for both.
    InUse,
    Playing,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Awake,
    Screensaver,
    Asleep,
}

/// What the machine wants done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The interface draws the screensaver.
    Screensaver,
    /// The display is asked to sleep.
    Sleep,
}

pub struct Machine {
    settings: PowerSettings,
    /// A minute of the settings. Sixty seconds, but in a test on the device.
    minute: Duration,
    owner: Owner,
    /// Every handover is another one: what a follower of an earlier owner
    /// says is not about this one.
    session: u64,
    /// A film or a channel playing, or one starting (`playback::Supervisor`).
    film: bool,
    /// What the owner is doing, when it is not the interface.
    app: Evidence,
    /// The last time the waits began: use, or something ceasing to play.
    since: Instant,
    used: Instant,
    phase: Phase,
    /// The display was asked to sleep and did not; not again before somebody
    /// uses the box.
    gave_up: bool,
    /// The display was told to sleep and has not been woken since.
    wake: bool,
    /// Somebody is back, and it is to be woken now.
    call: bool,
    /// How often in a row it would not, and did not say whether it sleeps.
    wake_silent: u8,
    /// It said it is asleep. Until then it was only told to be.
    confirmed: bool,
}

impl Machine {
    pub fn new(settings: PowerSettings, minute: Duration, now: Instant) -> Self {
        Self {
            settings,
            minute,
            owner: Owner::Other,
            session: 0,
            film: false,
            app: Evidence::Unknown,
            since: now,
            used: now,
            phase: Phase::Awake,
            gave_up: false,
            wake: false,
            call: false,
            wake_silent: 0,
            confirmed: false,
        }
    }

    /// Something is playing, as far as drawing over it goes.
    fn playing(&self) -> bool {
        self.film || self.app == Evidence::Playing
    }

    fn held(&self) -> bool {
        self.film || self.app != Evidence::Quiet
    }

    /// A change to what is playing. The waits begin again when it stops, and
    /// something that starts on a covered or sleeping panel brings it back.
    fn change(&mut self, now: Instant, change: impl FnOnce(&mut Self)) {
        let (held, playing) = (self.held(), self.playing());
        change(self);
        if held && !self.held() {
            self.since = self.since.max(now);
        }
        // Not a display somebody let go to sleep over what was playing: the
        // next episode begins by itself.
        let asleep_over_it = self.phase == Phase::Asleep && !self.settings.keep_on_while_playing;
        if !playing && self.playing() && self.phase != Phase::Awake && !asleep_over_it {
            self.awake(now);
        }
    }

    fn awake(&mut self, now: Instant) {
        self.phase = Phase::Awake;
        self.since = self.since.max(now);
        self.gave_up = false;
        self.call = self.wake;
    }

    /// Somebody used the box at `at`.
    pub fn used(&mut self, at: Instant) {
        self.used = self.used.max(at);
        self.awake(at);
    }

    /// What `session`'s owner says it is doing. An earlier session's word is
    /// dropped.
    pub fn app(&mut self, session: u64, evidence: Evidence, now: Instant) {
        if session == self.session {
            self.change(now, |machine| machine.app = evidence);
        }
    }

    pub fn film(&mut self, playing: bool, now: Instant) {
        self.change(now, |machine| machine.film = playing);
    }

    /// The film stopped and another thing happened before anybody looked: the
    /// waits begin from now all the same.
    pub fn film_released(&mut self, now: Instant) {
        if !self.held() {
            self.since = self.since.max(now);
        }
    }

    /// The display is changing hands: whatever the last owner was doing is
    /// over, and until the next one is known nothing is decided. A display
    /// that sleeps sleeps on: whoever asked for the handover used the box, and
    /// that is what wakes it -- a daemon that restarts does not.
    pub fn handover(&mut self, now: Instant) -> u64 {
        self.session += 1;
        self.owner = Owner::Other;
        self.app = Evidence::Unknown;
        if self.phase == Phase::Asleep {
            self.since = self.since.max(now);
        } else {
            self.used(now);
        }
        self.session
    }

    /// Who holds it now. An owner that has to be asked is unknown until it
    /// has answered.
    pub fn settled(&mut self, session: u64, owner: Owner, now: Instant) {
        if session != self.session {
            return;
        }
        self.owner = owner;
        self.change(now, |machine| {
            machine.app = match owner {
                Owner::Interface | Owner::Other => Evidence::Quiet,
                Owner::Kodi | Owner::Browser => Evidence::Unknown,
            }
        });
    }

    pub fn configure(&mut self, settings: PowerSettings, now: Instant) {
        self.settings = settings;
        self.used(now);
    }

    fn saver_at(&self) -> Option<Instant> {
        (self.phase == Phase::Awake
            && self.settings.screensaver
            && self.owner == Owner::Interface
            && !self.held())
        .then(|| self.since + self.minute * self.settings.screensaver_minutes)
    }

    fn sleep_at(&self) -> Option<Instant> {
        // With "keep the screen on while playing" off, what is *known* to be
        // playing no longer holds the display; what cannot be read still does.
        let held = if self.settings.keep_on_while_playing {
            self.held()
        } else {
            matches!(self.app, Evidence::Unknown | Evidence::InUse)
        };
        let since = if self.held() { self.used } else { self.since };
        (self.phase != Phase::Asleep
            && self.settings.display_sleep_minutes > 0
            && !self.gave_up
            && self.owner != Owner::Other
            && !held)
            .then(|| since + self.minute * self.settings.display_sleep_minutes)
    }

    /// When there is something to decide, and nothing before it.
    pub fn next(&self) -> Option<Instant> {
        self.saver_at().into_iter().chain(self.sleep_at()).min()
    }

    /// What is due. The display's sleep first: a panel going dark needs no
    /// screensaver on the way.
    pub fn due(&self, now: Instant) -> Option<Step> {
        if self.sleep_at().is_some_and(|at| at <= now) {
            return Some(Step::Sleep);
        }
        self.saver_at().is_some_and(|at| at <= now).then_some(Step::Screensaver)
    }

    /// The step was taken.
    pub fn took(&mut self, step: Step) {
        match step {
            Step::Screensaver => self.phase = Phase::Screensaver,
            Step::Sleep => {
                self.phase = Phase::Asleep;
                self.wake = true;
                self.call = false;
                self.wake_silent = 0;
                self.confirmed = false;
            }
        }
    }

    /// The display would not sleep, or did not. What covers the interface
    /// stays; the display is as it was.
    pub fn refused(&mut self) {
        if self.phase == Phase::Asleep {
            self.gave_up = true;
            self.phase = if self.settings.screensaver && self.owner == Owner::Interface && !self.playing() {
                Phase::Screensaver
            } else {
                Phase::Awake
            };
        }
        // Not a display that somebody came back to meanwhile: that one is in
        // use, and its waits have begun again.
        self.wake = false;
    }

    /// The display came back by itself: its own remote turned it on, or took
    /// it to another input. Nothing is sent to it.
    pub fn woken_elsewhere(&mut self, now: Instant) {
        if self.phase == Phase::Asleep {
            self.wake = false;
            self.awake(now);
        }
    }

    /// The display cannot be put to sleep as things are; not asked again
    /// before somebody uses the box.
    pub fn unable(&mut self) {
        self.gave_up = true;
    }

    /// The television said it is asleep.
    pub fn confirm(&mut self) {
        self.confirmed = self.phase == Phase::Asleep;
    }

    /// Whether the display is to be woken now.
    pub fn owes_wake(&self) -> bool {
        self.wake && self.call
    }

    /// Somebody is back and the display is not yet: whoever presses a key now
    /// still cannot see what it would do.
    fn waking(&self) -> bool {
        self.wake && self.phase == Phase::Awake
    }

    /// It was asked to. One that would not is asked again at the next use for
    /// as long as it says it sleeps (`asleep`). One that says nothing is asked
    /// twice and no more: it may be on, and somebody is at it.
    pub fn woke(&mut self, done: bool, asleep: Option<bool>) {
        const TRIES: u8 = 2;
        self.call = false;
        self.wake_silent = if asleep.is_none() { self.wake_silent + 1 } else { 0 };
        if done || asleep == Some(false) || self.wake_silent >= TRIES {
            self.wake = false;
            self.wake_silent = 0;
        }
    }

    /// The display was told to sleep by the daemon before this one.
    pub fn found_asleep(&mut self) {
        self.took(Step::Sleep);
    }

    /// Whether the display may still be told to sleep: nothing has happened
    /// since the step was taken.
    fn still_resting(&self, session: u64) -> bool {
        self.phase == Phase::Asleep && self.session == session
    }

    pub fn state(&self, now: Instant) -> PowerState {
        match self.phase {
            Phase::Asleep if self.confirmed => PowerState::DisplaySleep,
            // Told to sleep is not asleep: what is certain is the black the
            // interface draws, or that nobody is here.
            Phase::Asleep if self.owner == Owner::Interface => PowerState::Screensaver,
            Phase::Asleep => PowerState::Idle,
            Phase::Screensaver => PowerState::Screensaver,
            Phase::Awake if self.playing() => PowerState::Inhibited,
            Phase::Awake if self.owner == Owner::Other || self.app == Evidence::Unknown => PowerState::Unknown,
            Phase::Awake if self.app == Evidence::InUse => PowerState::Active,
            Phase::Awake if now.saturating_duration_since(self.since) < IN_USE => PowerState::Active,
            Phase::Awake => PowerState::Idle,
        }
    }

    /// What the interface is to be covered with, if it is.
    fn cover(&self) -> Option<PowerEvent> {
        use mediabox_core::ScreensaverStyle;
        if self.owner != Owner::Interface {
            return None;
        }
        // A television in standby shows nothing: there is nothing to draw for
        // it, and every press until it is back must find a cover to land on.
        let asleep = self.phase == Phase::Asleep || self.waking();
        let (style, minutes) = match self.phase {
            _ if asleep => (ScreensaverStyle::Black, self.settings.display_sleep_minutes),
            Phase::Screensaver => (self.settings.screensaver_style, self.settings.screensaver_minutes),
            _ => return None,
        };
        Some(PowerEvent::Cover { style, after_ms: (self.minute * minutes).as_millis() as u64, asleep })
    }
}

// --------------------------------------------------------------- the holder

struct Inner {
    machine: Machine,
    covered: Option<PowerEvent>,
    error: Option<String>,
    /// Whether the owner has been read since the last handover.
    settled: bool,
    /// When to ask the television whether it went to sleep, and how often it
    /// has been asked.
    verify: Option<(Instant, u8)>,
    /// Counts what is said of the owner's playing, so that an answer to a
    /// question is not taken for newer than a notification that overtook it.
    word: u64,
    /// A press held down, as the bus repeats it, and whether it was spent.
    held: Option<(mediabox_core::InputAction, Instant, bool)>,
}

/// The policy, held for the daemon. Every call is a lock and a comparison;
/// what takes time is [`run`]'s.
pub struct Power {
    file: PathBuf,
    inner: Mutex<Inner>,
    /// One change of the settings at a time.
    writing: Mutex<()>,
    events: broadcast::Sender<PowerEvent>,
    wake: Notify,
}

impl Power {
    pub fn load(file: impl Into<PathBuf>) -> Self {
        Self::with_minute(file, minute())
    }

    pub fn with_minute(file: impl Into<PathBuf>, minute: Duration) -> Self {
        let file = file.into();
        let settings = match std::fs::read(&file) {
            Ok(bytes) => {
                PowerSettings::read(&serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
            }
            Err(_) => PowerSettings::default(),
        };
        Self {
            file,
            inner: Mutex::new(Inner {
                machine: Machine::new(settings, minute, Instant::now()),
                covered: None,
                error: None,
                settled: false,
                verify: None,
                word: 0,
                held: None,
            }),
            writing: Mutex::new(()),
            events: broadcast::channel(16).0,
            wake: Notify::new(),
        }
    }

    pub fn system() -> Self {
        Self::load(SETTINGS_FILE)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Change the machine, tell the interface what follows, and have [`run`]
    /// look again when a deadline or a wake came out of it.
    fn with<T>(&self, change: impl FnOnce(&mut Inner) -> T) -> T {
        let mut inner = self.lock();
        let before = inner.machine.next();
        let out = change(&mut inner);
        self.tell(&mut inner);
        let again = inner.machine.owes_wake() || inner.machine.next() != before;
        drop(inner);
        if again {
            self.wake.notify_one();
        }
        out
    }

    fn tell(&self, inner: &mut Inner) {
        let cover = inner.machine.cover();
        if cover != inner.covered {
            inner.covered = cover;
            let _ = self.events.send(cover.unwrap_or(PowerEvent::Uncover));
        }
    }

    /// The events, and what is covered as they begin: an interface that
    /// connects late draws what the panel should be showing. `interface`: it
    /// is the television's own, which has the display or is about to.
    pub fn subscribe(&self, interface: bool) -> (broadcast::Receiver<PowerEvent>, Option<PowerEvent>) {
        if interface {
            self.interface_here();
        }
        let inner = self.lock();
        (self.events.subscribe(), inner.covered)
    }

    /// What the interface should be showing now.
    pub fn cover_now(&self) -> PowerEvent {
        self.lock().covered.unwrap_or(PowerEvent::Uncover)
    }

    pub fn used(&self) {
        self.used_at(Instant::now());
    }

    fn used_at(&self, at: Instant) {
        self.with(|inner| inner.machine.used(at));
    }

    /// The television's interface was used: it holds the display, whatever was
    /// read when it was being restarted.
    pub fn interface_used(&self, ago: Duration) {
        let now = Instant::now();
        self.used_at(now.checked_sub(ago).unwrap_or(now));
        self.interface_here();
    }

    /// Somebody at `session`'s owner; an earlier one's word is dropped.
    pub fn used_in(&self, session: u64, at: Instant) {
        self.with(|inner| {
            if inner.machine.session == session {
                inner.machine.used(at);
            }
        });
    }

    fn interface_here(&self) {
        let known = {
            let inner = self.lock();
            // Not while a handover is being settled: that asks on its own.
            inner.machine.owner == Owner::Interface || !inner.settled
        };
        if !known {
            self.handover();
        }
    }

    pub fn session(&self) -> u64 {
        self.lock().machine.session
    }

    /// The display was asleep when the daemon before this one stopped.
    pub fn found_asleep(&self) {
        self.with(|inner| {
            inner.machine.found_asleep();
            inner.verify = Some((Instant::now(), 0));
        });
    }

    /// A press on the bus: CEC, or the phone's remote. Answers whether it is
    /// spent on waking the panel: it goes no further. A key of the
    /// television's remote held down says itself again until it is let go, and
    /// that is one press; every press of the phone's is its own, and it has no
    /// release to wait for.
    pub fn pressed(&self, action: mediabox_core::InputAction, down: bool, held: bool) -> bool {
        /// A remote repeats a held key every 200-500 ms (CEC 1.4, table 6).
        const REPEATS: Duration = Duration::from_millis(700);
        self.with(|inner| {
            let now = Instant::now();
            if !down {
                if held {
                    inner.held = None;
                }
                return false;
            }
            if held
                && let Some((of, at, spent)) = inner.held
                && of == action
                && now.duration_since(at) < REPEATS
            {
                inner.held = Some((action, now, spent));
                return spent;
            }
            let spent = inner.machine.phase != Phase::Awake || inner.machine.waking();
            if held {
                inner.held = Some((action, now, spent));
            }
            inner.machine.used(now);
            spent
        })
    }

    pub fn film(&self, playing: bool) {
        self.with(|inner| {
            let now = Instant::now();
            inner.machine.film(playing, now);
            if !playing {
                inner.machine.film_released(now);
            }
        });
    }

    /// `session`'s owner says what it is doing, as it happens.
    pub fn app(&self, session: u64, evidence: Evidence) {
        self.app_at(session, evidence, Instant::now());
    }

    fn app_at(&self, session: u64, evidence: Evidence, at: Instant) {
        self.with(|inner| {
            if inner.machine.session == session {
                inner.word += 1;
                inner.machine.app(session, evidence, at);
            }
        });
    }

    /// Before an owner is asked what it is doing: what [`Power::answered`]
    /// wants back with the answer.
    pub fn asking(&self) -> u64 {
        let mut inner = self.lock();
        inner.word += 1;
        inner.word
    }

    /// The answer, unless something was said or asked since: then it is of
    /// before that, and is dropped. Says whether it was taken.
    pub fn answered(&self, asked: u64, session: u64, evidence: Evidence) -> bool {
        self.with(|inner| {
            let newest = inner.word == asked && inner.machine.session == session;
            if newest {
                inner.machine.app(session, evidence, Instant::now());
            }
            newest
        })
    }

    /// Somebody or something at the browser.
    pub fn in_use(&self, session: u64) {
        self.app(session, Evidence::InUse);
        self.used_in(session, Instant::now());
    }

    /// The owner's compositor: nobody has used it since `at`, and nothing
    /// holds it awake.
    pub fn quiet_since(&self, session: u64, at: Instant) {
        self.app_at(session, Evidence::Quiet, at);
    }

    /// The display is changing hands; called from the one gate every handover
    /// goes through, so it only writes down that it happened.
    pub fn handover(&self) {
        self.with(|inner| {
            inner.machine.handover(Instant::now());
            inner.settled = false;
        });
        self.wake.notify_one();
    }

    /// The television said something about its own power or its input.
    pub fn television_elsewhere(&self) {
        self.with(|inner| {
            inner.machine.woken_elsewhere(Instant::now());
            inner.verify = None;
        });
    }

    pub fn status(&self, can_sleep: Result<(), Unable>) -> PowerStatus {
        let inner = self.lock();
        let now = Instant::now();
        let state = inner.machine.state(now);
        PowerStatus {
            settings: inner.machine.settings,
            state,
            display_sleep: mediabox_core::DisplaySleepSupport {
                supported: can_sleep.is_ok(),
                possible: !matches!(can_sleep, Err(Unable::Unsupported(_))),
                reason: can_sleep.err().map(|(Unable::Unsupported(why) | Unable::NotNow(why))| why),
            },
            error: inner.error.clone(),
            idle_seconds: (!inner.machine.held() && inner.machine.owner != Owner::Other)
                .then(|| now.saturating_duration_since(inner.machine.since).as_secs()),
        }
    }

    /// One setting, changed over the ones kept now: two clients changing two
    /// of them do not undo each other. Written before it is in force: one that
    /// could not be is refused, and the one before it stays. The panel's lock
    /// is not held for the write.
    pub fn set(&self, change: PowerChange) -> Result<(), (&'static str, String)> {
        let _writing = self.writing.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let settings = self.lock().machine.settings.with(change);
        settings.validate().map_err(|why| ("POWER_SETTINGS_INVALID", why.to_string()))?;
        crate::cec::write_json(&self.file, &settings)
            .map_err(|error| ("POWER_SETTINGS_WRITE", format!("{}: {error}", self.file.display())))?;
        self.with(|inner| inner.machine.configure(settings, Instant::now()));
        self.wake.notify_one();
        let _ = self.events.send(PowerEvent::Changed);
        Ok(())
    }
}

/// The length of a minute in the settings. `MEDIABOX_POWER_MINUTE_MS` shortens
/// it for a test on the device, from a drop-in under /run that a restart
/// forgets; the kept settings are never touched for one.
fn minute() -> Duration {
    let minute = std::env::var("MEDIABOX_POWER_MINUTE_MS")
        .ok()
        .and_then(|ms| ms.parse::<u64>().ok())
        .filter(|ms| (100..60_000).contains(ms))
        .map_or(Duration::from_secs(60), Duration::from_millis);
    if minute != Duration::from_secs(60) {
        eprintln!("mediaboxd.power TEST: a minute is {minute:?}");
    }
    minute
}

/// Whether any sound card is playing, from the kernel. Every player here ends
/// at one, so a panel about to rest asks once more: whatever the rest of this
/// module believes, sound coming out is somebody's film.
pub fn sounding(asound: &Path) -> bool {
    // What cannot be read is taken as playing, here as everywhere.
    read_sounding(asound).unwrap_or(true)
}

fn read_sounding(asound: &Path) -> std::io::Result<bool> {
    let dirs = |path: &Path, prefix: &str, last: &str| -> std::io::Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let number = name.strip_prefix(prefix).and_then(|rest| rest.strip_suffix(last));
            if number.is_some_and(|number| number.parse::<u32>().is_ok()) {
                found.push(entry.path());
            }
        }
        Ok(found)
    };
    for card in dirs(asound, "card", "")? {
        for pcm in dirs(&card, "pcm", "p")? {
            for sub in dirs(&pcm, "sub", "")? {
                if std::fs::read_to_string(sub.join("status"))?.contains("state: RUNNING") {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// The interrupts of the video decoders so far, from `/proc/interrupts`: one
/// or more for every picture decoded. For the video that makes no sound and
/// that nobody spoke for. What is in the pictures is not looked at.
pub fn decoded(interrupts: &str) -> u64 {
    const DECODERS: [&str; 4] = ["rkvdec", "av1d", "vdpu", "avsd"];
    interrupts
        .lines()
        .filter(|line| DECODERS.iter().any(|name| line.contains(name)))
        .flat_map(|line| line.split_whitespace().skip(1).map_while(|count| count.parse::<u64>().ok()))
        .sum()
}

/// Why the display is not put to sleep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unable {
    /// It never can be, as it is connected and set up.
    Unsupported(String),
    /// It can, but not while it shows something else.
    NotNow(String),
}

/// What [`run`] needs of the box. The daemon's is `daemon::PowerPort`; a test
/// has its own.
pub trait Port: Send + Sync + 'static {
    /// Waits out a handover in progress and says who has the display.
    fn owner(&self) -> impl Future<Output = Owner> + Send;
    /// Whether the display can be put to sleep: `Err` is why not.
    fn can_sleep(&self) -> Result<(), Unable>;
    /// What an owner that has to be asked is doing, and for how long at least
    /// nobody has been at it, up to `wait`. `Unknown` when either is.
    fn ask(&self, owner: Owner, wait: Duration) -> impl Future<Output = (Evidence, Duration)> + Send;
    /// What the hardware itself is doing that only a playback does, whoever
    /// began it: asked once, when the panel is about to rest.
    fn busy(&self, owner: Owner) -> impl Future<Output = Option<&'static str>> + Send;
    /// Tells the display to sleep. `still` is asked before every attempt, at
    /// the last moment there is; `Ok(false)` is nothing sent.
    fn sleep(
        &self,
        still: impl Fn() -> bool + Send + 'static,
    ) -> impl Future<Output = Result<bool, String>> + Send;
    /// Whether it did: `None` when the television does not say.
    fn slept(&self) -> impl Future<Output = Option<bool>> + Send;
    fn wake(&self) -> impl Future<Output = Result<(), String>> + Send;
    /// How long a television is given to go to standby before it is asked.
    fn settles(&self) -> Duration {
        Duration::from_secs(8)
    }
    /// Follows an owner for as long as `session` is the display's.
    fn follow(&self, owner: Owner, session: u64);
}

/// How often Kodi is asked whether somebody is back, while the display sleeps
/// under it and only then: it holds its own input devices and says nothing of
/// a key on its own.
const ASLEEP_UNDER_KODI: Duration = Duration::from_secs(2);

/// The policy at work: until the machine's next deadline, or until something
/// is said.
pub async fn run(power: Arc<Power>, port: Arc<impl Port>) {
    loop {
        // Somebody is back: before anything else, whoever has the display.
        if power.lock().machine.owes_wake() {
            let woke = port.wake().await;
            let asleep = if woke.is_err() { port.slept().await } else { None };
            power.with(|inner| {
                inner.machine.woke(woke.is_ok(), asleep);
                inner.verify = None;
                inner.error = woke.err().map(|why| format!("Ekran uyandırılamadı: {why}"));
                if let Some(error) = &inner.error {
                    eprintln!("mediaboxd.power {error}");
                }
                // Said again, whoever used it since: an interface that hears
                // nothing lets its cover go by itself.
                if inner.machine.waking()
                    && let Some(PowerEvent::Cover { style, asleep, .. }) = inner.covered
                {
                    let _ = power.events.send(PowerEvent::Cover { style, after_ms: 0, asleep });
                }
            });
            let _ = power.events.send(PowerEvent::Changed);
            continue;
        }
        // Who has the display, after every handover.
        let (session, settled) = {
            let inner = power.lock();
            (inner.machine.session, inner.settled)
        };
        if !settled {
            let owner = tokio::select! {
                owner = port.owner() => owner,
                _ = power.wake.notified() => continue,
            };
            let current = power.with(|inner| {
                inner.machine.settled(session, owner, Instant::now());
                inner.settled = inner.machine.session == session;
                inner.settled
            });
            if current {
                port.follow(owner, session);
            }
            continue;
        }
        let (due, verify, next, under_kodi) = {
            let inner = power.lock();
            let now = Instant::now();
            (
                inner.machine.due(now),
                inner.verify.filter(|(at, _)| *at <= now).is_some(),
                inner.machine.next().into_iter().chain(inner.verify.map(|(at, _)| at)).min(),
                (inner.machine.phase == Phase::Asleep || inner.machine.waking())
                    && inner.machine.owner == Owner::Kodi,
            )
        };
        if verify {
            check_asleep(&power, &*port).await;
            continue;
        }
        if let Some(step) = due {
            rest(&power, &*port, session, step).await;
            continue;
        }
        let until = async {
            let next = if under_kodi {
                let ask = Instant::now() + ASLEEP_UNDER_KODI;
                Some(next.map_or(ask, |next| next.min(ask)))
            } else {
                next
            };
            match next {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = power.wake.notified() => {}
            _ = until => {
                if under_kodi {
                    look_at_kodi(&power, &*port, session).await;
                }
            }
        }
    }
}

/// Asks the television whether it went to sleep. Only its yes is sleep: one
/// that is still on is on, and one that will not say is not shown as asleep.
async fn check_asleep(power: &Power, port: &impl Port) {
    const ASKS: u8 = 3;
    let slept = port.slept().await;
    power.with(|inner| {
        let Some((_, asked)) = inner.verify.take() else { return };
        if inner.machine.phase != Phase::Asleep {
            return;
        }
        match slept {
            Some(true) => inner.machine.confirm(),
            Some(false) => {
                inner.error = Some("Televizyon bekleme komutuna uymadı".into());
                eprintln!("mediaboxd.power the television is still on after <Standby>");
                inner.machine.refused();
            }
            None if asked + 1 < ASKS => {
                inner.verify = Some((Instant::now() + port.settles(), asked + 1));
            }
            None => {
                inner.error = Some("Televizyon uykuya geçtiğini doğrulamadı".into());
                eprintln!("mediaboxd.power the television does not say whether it sleeps");
            }
        }
    });
    let _ = power.events.send(PowerEvent::Changed);
}

/// Somebody back at Kodi while the display sleeps.
async fn look_at_kodi(power: &Power, port: &impl Port, session: u64) {
    let wait = ASLEEP_UNDER_KODI * 2;
    let asked = power.asking();
    let (evidence, idle) = port.ask(Owner::Kodi, wait).await;
    if evidence == Evidence::Unknown {
        return;
    }
    power.answered(asked, session, evidence);
    let now = Instant::now();
    let at = now.checked_sub(idle).unwrap_or(now);
    // Kodi counts whole seconds. Not the press that was already answered for:
    // one press is one try at waking the display.
    let known = power.lock().machine.used + Duration::from_secs(1);
    if idle < wait && at > known {
        power.used_in(session, at);
    }
}

/// A deadline has come. What was believed is checked once more against what
/// can be asked now; then the step is taken, if it is still the thing to do.
async fn rest(power: &Arc<Power>, port: &impl Port, session: u64, step: Step) {
    let (owner, since, wait) = {
        let inner = power.lock();
        let machine = &inner.machine;
        let minutes = match step {
            Step::Screensaver => machine.settings.screensaver_minutes,
            Step::Sleep => machine.settings.display_sleep_minutes,
        };
        (machine.owner, machine.since, machine.minute * minutes)
    };
    if port.owner().await != owner {
        // It changed hands behind the gate's back.
        if power.session() == session {
            power.handover();
        }
        return;
    }
    if owner == Owner::Kodi {
        let asked = power.asking();
        let (evidence, idle) = port.ask(owner, wait).await;
        if evidence == Evidence::Unknown {
            // It did not answer. Not a reason to rest, and not one to never
            // ask again: the wait begins once more.
            power.used_in(session, Instant::now());
            return;
        }
        if !power.answered(asked, session, evidence) {
            return;
        }
        // Something it plays is slept over only by whoever asked for that.
        let keeps_on = power.lock().machine.settings.keep_on_while_playing;
        if evidence != Evidence::Quiet && (step == Step::Screensaver || keeps_on) {
            return;
        }
        let now = Instant::now();
        let at = now.checked_sub(idle).unwrap_or(now);
        if idle < wait && at > since {
            // Somebody has been at Kodi's own remote or keyboard since: the
            // wait is counted from then.
            power.used_in(session, at);
            return;
        }
    }
    let keeps_on = power.lock().machine.settings.keep_on_while_playing;
    if (step == Step::Screensaver || keeps_on)
        && let Some(what) = port.busy(owner).await
    {
        // Something is playing that nothing here knew of.
        eprintln!("mediaboxd.power the panel is left on: {what}");
        power.used_in(session, Instant::now());
        return;
    }
    if step == Step::Sleep
        && let Err(why) = port.can_sleep()
    {
        eprintln!("mediaboxd.power the display is left on: {why:?}");
        power.with(|inner| {
            if inner.machine.since == since {
                inner.machine.unable();
            }
        });
        return;
    }
    // Asked while a press arrived, a film began or the display changed hands:
    // the machine knows, and `due` says so.
    let took = power.with(|inner| {
        let still = inner.machine.session == session
            && inner.machine.since == since
            && inner.machine.due(Instant::now()) == Some(step);
        if still {
            inner.machine.took(step);
            inner.error = None;
        }
        still
    });
    if !took {
        return;
    }
    eprintln!("mediaboxd.power {step:?} after {wait:?} on {owner:?}");
    if step == Step::Screensaver {
        return;
    }
    // Once more at the moment of sending, and before each attempt: what began
    // in between is not to be cut off and then woken.
    let still = {
        let power = Arc::clone(power);
        move || power.lock().machine.still_resting(session)
    };
    let sent = port.sleep(still).await;
    power.with(|inner| match sent {
        Ok(true) => {
            if inner.machine.still_resting(session) {
                inner.verify = Some((Instant::now() + port.settles(), 0));
            }
        }
        Ok(false) => inner.machine.refused(),
        Err(why) => {
            eprintln!("mediaboxd.power the display would not sleep: {why}");
            inner.error = Some(format!("Ekran uykuya alınamadı: {why}"));
            inner.machine.refused();
        }
    });
    let _ = power.events.send(PowerEvent::Changed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use mediabox_core::{InputAction, ScreensaverStyle};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    const MINUTE: Duration = Duration::from_secs(60);

    /// A machine on the interface with the product's settings, and a clock in
    /// minutes from its start.
    struct Bench {
        machine: Machine,
        start: Instant,
    }

    impl Bench {
        fn new(settings: PowerSettings) -> Self {
            let start = Instant::now();
            let mut bench = Self { machine: Machine::new(settings, MINUTE, start), start };
            bench.on(Owner::Interface, 0.0);
            bench
        }
        fn at(&self, minutes: f64) -> Instant {
            self.start + MINUTE.mul_f64(minutes)
        }
        fn on(&mut self, owner: Owner, minutes: f64) -> u64 {
            let now = self.at(minutes);
            let session = self.machine.handover(now);
            self.machine.settled(session, owner, now);
            session
        }
        /// Runs to `minutes`, taking every step as it falls due.
        fn run(&mut self, minutes: f64) -> Vec<(u64, Step)> {
            let mut taken = Vec::new();
            while let Some(at) = self.machine.next().filter(|at| *at <= self.at(minutes)) {
                let step = self.machine.due(at).expect("a deadline has a step");
                self.machine.took(step);
                taken.push((at.duration_since(self.start).as_secs() / 60, step));
            }
            taken
        }
        fn state(&self, minutes: f64) -> PowerState {
            self.machine.state(self.at(minutes))
        }
    }

    fn defaults() -> Bench {
        Bench::new(PowerSettings::default())
    }

    #[test]
    fn nobody_at_home_is_the_screensaver_and_then_sleep() {
        let mut bench = defaults();
        assert_eq!(bench.state(0.5), PowerState::Active);
        assert_eq!(bench.state(5.0), PowerState::Idle);
        assert_eq!(bench.run(14.9), []);
        assert_eq!(bench.run(15.0), [(15, Step::Screensaver)]);
        assert_eq!(bench.state(20.0), PowerState::Screensaver);
        assert_eq!(bench.run(500.0), [(30, Step::Sleep)]);
        bench.machine.confirm();
        assert_eq!(bench.state(500.0), PowerState::DisplaySleep);
        assert_eq!(bench.machine.next(), None, "nothing left to wait for");
    }

    #[test]
    fn using_the_box_starts_the_waits_again_and_uncovers_it() {
        let mut bench = defaults();
        bench.machine.used(bench.at(14.0));
        assert_eq!(bench.run(28.9), []);
        assert_eq!(bench.run(29.0), [(29, Step::Screensaver)]);
        bench.machine.used(bench.at(40.0));
        assert_eq!(bench.state(40.1), PowerState::Active);
        assert!(!bench.machine.owes_wake(), "the display was never asleep");
        assert_eq!(bench.run(70.0), [(55, Step::Screensaver), (70, Step::Sleep)]);
        bench.machine.used(bench.at(80.0));
        assert!(bench.machine.owes_wake());
        bench.machine.woke(true, None);
        assert!(!bench.machine.owes_wake());
    }

    #[test]
    fn hours_of_film_without_a_key_are_hours_of_picture() {
        let mut bench = defaults();
        bench.machine.film(true, bench.at(1.0));
        assert_eq!(bench.machine.next(), None);
        assert_eq!(bench.run(600.0), []);
        assert_eq!(bench.state(600.0), PowerState::Inhibited);
        // It ends by itself, or is paused: the waits begin there.
        bench.machine.film(false, bench.at(600.0));
        assert_eq!(bench.state(600.1), PowerState::Active);
        assert_eq!(bench.run(614.9), []);
        // It goes on: the wait that was running is no more.
        bench.machine.film(true, bench.at(614.9));
        assert_eq!(bench.run(900.0), []);
        bench.machine.film(false, bench.at(900.0));
        assert_eq!(bench.run(930.0), [(915, Step::Screensaver), (930, Step::Sleep)]);
    }

    #[test]
    fn a_film_begun_from_a_phone_brings_the_panel_back() {
        let mut bench = defaults();
        bench.run(30.0);
        bench.machine.film(true, bench.at(50.0));
        assert_eq!(bench.state(50.0), PowerState::Inhibited);
        assert!(bench.machine.owes_wake());
    }

    #[test]
    fn with_keep_on_off_a_film_is_let_to_sleep_but_never_covered() {
        let mut bench = Bench::new(PowerSettings { keep_on_while_playing: false, ..PowerSettings::default() });
        bench.machine.film(true, bench.at(1.0));
        assert_eq!(bench.run(600.0), [(30, Step::Sleep)]);
        // The next episode, by itself, does not turn the television on.
        bench.machine.film(false, bench.at(601.0));
        bench.machine.film(true, bench.at(601.1));
        bench.machine.confirm();
        assert_eq!(bench.state(602.0), PowerState::DisplaySleep);
        // What cannot be read holds it even so.
        let mut bench = Bench::new(PowerSettings { keep_on_while_playing: false, ..PowerSettings::default() });
        bench.on(Owner::Kodi, 1.0);
        assert_eq!(bench.run(600.0), []);
    }

    #[test]
    fn an_owner_that_has_not_answered_is_taken_as_playing() {
        for owner in [Owner::Kodi, Owner::Browser] {
            let mut bench = defaults();
            let session = bench.on(owner, 1.0);
            assert_eq!(bench.state(5.0), PowerState::Unknown);
            assert_eq!(bench.run(600.0), []);
            bench.machine.app(session, Evidence::Quiet, bench.at(600.0));
            assert_eq!(bench.run(700.0), [(630, Step::Sleep)], "no screensaver is drawn over {owner:?}");
            // Gone quiet altogether while it was asleep.
            bench.machine.used(bench.at(700.0));
            bench.machine.app(session, Evidence::Unknown, bench.at(700.0));
            assert_eq!(bench.run(9000.0), []);
        }
    }

    #[test]
    fn an_earlier_owners_word_is_not_about_this_one() {
        let mut bench = defaults();
        let kodi = bench.on(Owner::Kodi, 0.0);
        bench.machine.app(kodi, Evidence::Playing, bench.at(1.0));
        assert_eq!(bench.state(100.0), PowerState::Inhibited);
        let browser = bench.on(Owner::Browser, 100.0);
        assert_eq!(bench.state(100.0), PowerState::Unknown, "Kodi's film went with Kodi");
        bench.machine.app(kodi, Evidence::Quiet, bench.at(101.0));
        assert_eq!(bench.state(101.0), PowerState::Unknown, "a late answer of Kodi's");
        bench.machine.app(browser, Evidence::InUse, bench.at(102.0));
        bench.on(Owner::Interface, 103.0);
        bench.machine.app(browser, Evidence::Playing, bench.at(104.0));
        assert_eq!(bench.run(120.0), [(118, Step::Screensaver)]);
        // And an owner read for a handover that another has overtaken.
        let mut bench = defaults();
        let first = bench.machine.handover(bench.at(1.0));
        bench.machine.handover(bench.at(1.1));
        bench.machine.settled(first, Owner::Interface, bench.at(1.2));
        assert_eq!(bench.run(600.0), [], "nobody is known to have the display");
    }

    #[test]
    fn a_display_that_will_not_sleep_is_left_alone_until_somebody_is_back() {
        let mut bench = defaults();
        assert_eq!(bench.run(30.0).len(), 2);
        bench.machine.refused();
        assert_eq!(bench.state(31.0), PowerState::Screensaver, "what covers it stays");
        assert_eq!(bench.run(600.0), []);
        bench.machine.used(bench.at(600.0));
        assert!(!bench.machine.owes_wake(), "it never slept");
        assert_eq!(bench.run(630.0).last(), Some(&(630, Step::Sleep)));
        // Somebody came back before the refusal did: their waits stand.
        bench.machine.used(bench.at(631.0));
        bench.machine.refused();
        assert_eq!(bench.run(661.0).last(), Some(&(661, Step::Sleep)));
        // Not able to in the first place.
        let mut bench = defaults();
        bench.run(20.0);
        bench.machine.unable();
        assert_eq!(bench.run(600.0), []);
        assert_eq!(bench.state(600.0), PowerState::Screensaver);
    }

    #[test]
    fn a_display_that_would_not_wake_is_asked_again_at_the_next_press_only() {
        let mut bench = defaults();
        bench.run(30.0);
        bench.machine.used(bench.at(31.0));
        bench.machine.woke(false, Some(true));
        assert!(!bench.machine.owes_wake(), "not over and over by itself");
        bench.machine.used(bench.at(31.1));
        assert!(bench.machine.owes_wake());
        bench.machine.woke(true, None);
        // Turned on by its own remote, nothing is sent to it.
        bench.run(62.0);
        bench.machine.woken_elsewhere(bench.at(63.0));
        assert!(!bench.machine.owes_wake());
        assert_eq!(bench.state(63.0), PowerState::Active);
    }

    #[test]
    fn a_handover_does_not_wake_a_sleeping_display_and_a_press_does() {
        let mut bench = defaults();
        bench.machine.found_asleep();
        bench.on(Owner::Interface, 1.0);
        assert_eq!(bench.state(1.0), PowerState::Screensaver, "told to is not asleep");
        bench.machine.confirm();
        assert_eq!(bench.state(1.0), PowerState::DisplaySleep);
        assert!(!bench.machine.owes_wake());
        assert!(matches!(bench.machine.cover(), Some(PowerEvent::Cover { style: ScreensaverStyle::Black, .. })));
        bench.machine.used(bench.at(2.0));
        assert!(bench.machine.owes_wake());
    }

    #[test]
    fn each_wait_can_be_off_without_the_other() {
        let off = PowerSettings::default().with(PowerChange::Screensaver(false));
        assert_eq!(Bench::new(off).run(600.0), [(30, Step::Sleep)]);
        let never = PowerSettings::default().with(PowerChange::DisplaySleepMinutes(0));
        assert_eq!(Bench::new(never).run(600.0), [(15, Step::Screensaver)]);
        assert_eq!(Bench::new(off.with(PowerChange::DisplaySleepMinutes(0))).run(600.0), []);
    }

    #[test]
    fn only_the_interface_is_covered_and_a_black_one_for_a_sleeping_display() {
        let mut bench = defaults();
        assert_eq!(bench.machine.cover(), None);
        bench.run(15.0);
        assert_eq!(
            bench.machine.cover(),
            Some(PowerEvent::Cover { style: ScreensaverStyle::Clock, after_ms: 15 * 60_000, asleep: false })
        );
        bench.run(30.0);
        assert!(matches!(
            bench.machine.cover(),
            Some(PowerEvent::Cover { style: ScreensaverStyle::Black, asleep: true, .. })
        ));
        let session = bench.on(Owner::Kodi, 31.0);
        bench.machine.app(session, Evidence::Quiet, bench.at(31.0));
        assert_eq!(bench.machine.cover(), None);
    }

    // ------------------------------------------------- the holder and `run`

    /// A box whose minute is 20 ms.
    struct FakeBox {
        owner: Mutex<Owner>,
        able: AtomicBool,
        sounding: AtomicBool,
        sleep: Mutex<Result<(), String>>,
        slept: Mutex<Option<bool>>,
        sleeps: AtomicU32,
        wakes: AtomicU32,
        follows: Mutex<Vec<(Owner, u64)>>,
        /// How short of a wait Kodi's idle time falls, and what it says it
        /// does.
        kodi_used: Mutex<Duration>,
        kodi: Mutex<Evidence>,
        /// What happens while something is being asked or sent.
        meanwhile: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        /// What the display answers to being woken.
        woken: Mutex<Result<(), String>>,
    }

    impl Default for FakeBox {
        fn default() -> Self {
            Self {
                owner: Mutex::new(Owner::Interface),
                able: AtomicBool::new(true),
                sounding: AtomicBool::new(false),
                sleep: Mutex::new(Ok(())),
                slept: Mutex::new(Some(true)),
                sleeps: AtomicU32::new(0),
                wakes: AtomicU32::new(0),
                follows: Mutex::new(Vec::new()),
                kodi_used: Mutex::new(Duration::ZERO),
                kodi: Mutex::new(Evidence::Quiet),
                meanwhile: Mutex::new(None),
                woken: Mutex::new(Ok(())),
            }
        }
    }

    impl Port for FakeBox {
        async fn owner(&self) -> Owner {
            *self.owner.lock().unwrap()
        }
        fn can_sleep(&self) -> Result<(), Unable> {
            self.able
                .load(Ordering::SeqCst)
                .then_some(())
                .ok_or_else(|| Unable::Unsupported("HDMI-CEC kapalı".into()))
        }
        async fn ask(&self, _: Owner, wait: Duration) -> (Evidence, Duration) {
            let said = (*self.kodi.lock().unwrap(), wait.saturating_sub(*self.kodi_used.lock().unwrap()));
            self.meanwhile();
            said
        }
        async fn busy(&self, _: Owner) -> Option<&'static str> {
            self.sounding.load(Ordering::SeqCst).then_some("ses")
        }
        async fn sleep(&self, still: impl Fn() -> bool + Send + 'static) -> Result<bool, String> {
            self.meanwhile();
            if !still() {
                return Ok(false);
            }
            self.sleeps.fetch_add(1, Ordering::SeqCst);
            self.sleep.lock().unwrap().clone().map(|()| true)
        }
        async fn slept(&self) -> Option<bool> {
            *self.slept.lock().unwrap()
        }
        async fn wake(&self) -> Result<(), String> {
            self.wakes.fetch_add(1, Ordering::SeqCst);
            self.woken.lock().unwrap().clone()
        }
        fn settles(&self) -> Duration {
            Duration::from_millis(50)
        }
        fn follow(&self, owner: Owner, session: u64) {
            self.follows.lock().unwrap().push((owner, session));
        }
    }

    impl FakeBox {
        fn meanwhile(&self) {
            let happens = self.meanwhile.lock().unwrap().take();
            if let Some(happens) = happens {
                happens();
            }
        }
    }

    fn start(port: FakeBox) -> (Arc<Power>, Arc<FakeBox>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let power = Arc::new(Power::with_minute(dir.path().join("power.json"), Duration::from_millis(20)));
        let port = Arc::new(port);
        tokio::spawn(run(power.clone(), port.clone()));
        (power, port, dir)
    }

    async fn until(power: &Power, state: PowerState) {
        for _ in 0..400 {
            if power.status(Ok(())).state == state {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("never {state:?}: {:?}", power.status(Ok(())));
    }

    async fn pass(minutes: u64) {
        tokio::time::sleep(Duration::from_millis(20 * minutes)).await;
    }

    #[tokio::test]
    async fn the_panel_rests_sleeps_and_is_woken_by_one_press_that_does_nothing_else() {
        let (power, port, _dir) = start(FakeBox::default());
        let (mut events, covered) = power.subscribe(true);
        assert_eq!(covered, None);
        until(&power, PowerState::Screensaver).await;
        assert!(matches!(events.recv().await.unwrap(), PowerEvent::Cover { style: ScreensaverStyle::Clock, .. }));
        until(&power, PowerState::DisplaySleep).await;
        assert!(power.subscribe(true).1.is_some(), "an interface that connects now is told");
        assert!(power.pressed(InputAction::Ok, true, true), "spent on waking");
        assert!(power.pressed(InputAction::Back, true, false), "and so is one before it is awake");
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(!power.pressed(InputAction::Back, true, false), "the phone's next one is a press");
        assert_eq!(port.sleeps.load(Ordering::SeqCst), 1);
        assert_eq!(port.wakes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_held_key_of_the_television_s_remote_is_one_press() {
        let dir = tempfile::tempdir().unwrap();
        let power = Power::with_minute(dir.path().join("power.json"), MINUTE);
        power.with(|inner| inner.machine.took(Step::Screensaver));
        assert!(power.pressed(InputAction::Ok, true, true));
        assert!(power.pressed(InputAction::Ok, true, true), "its repeat");
        assert!(!power.pressed(InputAction::Ok, true, false), "the phone's is its own");
        assert!(!power.pressed(InputAction::Ok, false, true));
        assert!(!power.pressed(InputAction::Ok, true, true));
    }

    #[tokio::test]
    async fn what_begins_while_the_display_is_told_to_sleep_stops_it() {
        let (power, port, _dir) = start(FakeBox::default());
        until(&power, PowerState::Screensaver).await;
        let film = Arc::clone(&power);
        *port.meanwhile.lock().unwrap() = Some(Box::new(move || film.film(true)));
        until(&power, PowerState::Inhibited).await;
        pass(40).await;
        assert_eq!(power.status(Ok(())).state, PowerState::Inhibited);
        assert_eq!((port.sleeps.load(Ordering::SeqCst), port.wakes.load(Ordering::SeqCst)), (0, 0));
    }

    #[tokio::test]
    async fn an_answer_kodi_overtook_is_not_believed() {
        let (power, port, _dir) = start(FakeBox { owner: Mutex::new(Owner::Kodi), ..Default::default() });
        pass(2).await;
        let (told, session) = (Arc::clone(&power), power.session());
        *port.meanwhile.lock().unwrap() = Some(Box::new(move || told.app(session, Evidence::Playing)));
        power.app(session, Evidence::Quiet);
        pass(80).await;
        assert_eq!(power.status(Ok(())).state, PowerState::Inhibited);
        assert_eq!(port.sleeps.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn with_keep_on_off_kodi_s_film_is_slept_over_once() {
        let (power, port, _dir) = start(FakeBox {
            owner: Mutex::new(Owner::Kodi),
            kodi: Mutex::new(Evidence::Playing),
            ..Default::default()
        });
        power.set(PowerChange::KeepOnWhilePlaying(false)).unwrap();
        pass(2).await;
        power.app(power.session(), Evidence::Playing);
        until(&power, PowerState::DisplaySleep).await;
        pass(20).await;
        assert_eq!((port.sleeps.load(Ordering::SeqCst), port.wakes.load(Ordering::SeqCst)), (1, 0));
    }

    #[tokio::test]
    async fn a_kodi_that_does_not_answer_once_is_asked_again() {
        let (power, port, _dir) = start(FakeBox {
            owner: Mutex::new(Owner::Kodi),
            kodi: Mutex::new(Evidence::Unknown),
            ..Default::default()
        });
        pass(2).await;
        power.app(power.session(), Evidence::Quiet);
        pass(45).await;
        assert_eq!(port.sleeps.load(Ordering::SeqCst), 0);
        *port.kodi.lock().unwrap() = Evidence::Quiet;
        until(&power, PowerState::DisplaySleep).await;
    }

    #[tokio::test]
    async fn a_display_that_will_not_wake_is_tried_while_it_says_it_sleeps() {
        let port = FakeBox { woken: Mutex::new(Err("yanıt yok".into())), ..Default::default() };
        let (power, port, _dir) = start(port);
        until(&power, PowerState::DisplaySleep).await;
        for _ in 0..4 {
            assert!(power.pressed(InputAction::Ok, true, false), "it cannot be seen yet");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        *port.slept.lock().unwrap() = None;
        for _ in 0..2 {
            assert!(power.pressed(InputAction::Ok, true, false), "it did not answer once");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!power.pressed(InputAction::Ok, true, false), "it may be on: not covered for ever");
        assert_eq!(port.wakes.load(Ordering::SeqCst), 6);
    }

    #[tokio::test]
    async fn sound_nobody_spoke_for_keeps_the_panel_on() {
        let (power, port, _dir) = start(FakeBox { sounding: AtomicBool::new(true), ..Default::default() });
        pass(60).await;
        assert!(!matches!(power.status(Ok(())).state, PowerState::Screensaver | PowerState::DisplaySleep));
        assert_eq!(port.sleeps.load(Ordering::SeqCst), 0);
        port.sounding.store(false, Ordering::SeqCst);
        until(&power, PowerState::DisplaySleep).await;
    }

    #[tokio::test]
    async fn a_display_that_cannot_or_does_not_sleep_is_never_said_to() {
        // It cannot.
        let (power, port, _dir) = start(FakeBox { able: AtomicBool::new(false), ..Default::default() });
        pass(60).await;
        assert_eq!(power.status(Ok(())).state, PowerState::Screensaver);
        assert_eq!(port.sleeps.load(Ordering::SeqCst), 0);
        // It refuses.
        let (power, port, _dir) = start(FakeBox { sleep: Mutex::new(Err("onaylanmadı".into())), ..Default::default() });
        pass(60).await;
        let status = power.status(Ok(()));
        assert_eq!(status.state, PowerState::Screensaver);
        assert!(status.error.is_some_and(|error| error.contains("onaylanmadı")));
        assert_eq!(port.sleeps.load(Ordering::SeqCst), 1, "not over and over");
        // It says yes and stays on.
        let (power, port, _dir) = start(FakeBox { slept: Mutex::new(Some(false)), ..Default::default() });
        pass(60).await;
        let status = power.status(Ok(()));
        assert_eq!(status.state, PowerState::Screensaver);
        assert!(status.error.is_some());
        power.used();
        pass(2).await;
        assert_eq!(port.wakes.load(Ordering::SeqCst), 0, "there was nothing to wake");
        // It will not say: it was told, so a key wakes it, and it is not
        // called asleep.
        let (power, port, _dir) = start(FakeBox { slept: Mutex::new(None), ..Default::default() });
        pass(60).await;
        let status = power.status(Ok(()));
        assert_eq!(status.state, PowerState::Screensaver);
        assert!(status.error.is_some());
        power.used();
        pass(2).await;
        assert_eq!(port.wakes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_film_holds_it_and_a_handover_is_settled_once() {
        let (power, port, _dir) = start(FakeBox::default());
        power.film(true);
        pass(60).await;
        assert_eq!(power.status(Ok(())).state, PowerState::Inhibited);
        *port.owner.lock().unwrap() = Owner::Browser;
        power.handover();
        power.film(false);
        pass(3).await;
        let session = power.session();
        assert_eq!(*port.follows.lock().unwrap(), [(Owner::Interface, 0), (Owner::Browser, session)]);
        pass(60).await;
        assert_eq!(power.status(Ok(())).state, PowerState::Unknown);
        power.quiet_since(session, Instant::now());
        until(&power, PowerState::DisplaySleep).await;
    }

    #[tokio::test]
    async fn the_wait_is_counted_from_the_last_key_kodi_had() {
        let (power, port, _dir) = start(FakeBox { owner: Mutex::new(Owner::Kodi), ..Default::default() });
        *port.kodi_used.lock().unwrap() = Duration::from_millis(200);
        let begun = Instant::now();
        pass(2).await;
        power.app(power.session(), Evidence::Quiet);
        // 600 ms is the wait, and at its end Kodi was used 400 ms ago.
        pass(34).await;
        assert_eq!(power.status(Ok(())).state, PowerState::Active);
        *port.kodi_used.lock().unwrap() = Duration::ZERO;
        until(&power, PowerState::DisplaySleep).await;
        assert!(begun.elapsed() < Duration::from_millis(1150), "{:?}", begun.elapsed());
    }

    #[tokio::test]
    async fn the_settings_are_kept_before_they_are_in_force() {
        let (power, _port, dir) = start(FakeBox::default());
        let chosen = PowerSettings::default().with(PowerChange::ScreensaverMinutes(60));
        power.set(PowerChange::ScreensaverMinutes(60)).unwrap();
        assert_eq!(power.status(Ok(())).settings, chosen);
        let file = dir.path().join("power.json");
        assert_eq!(Power::load(&file).status(Ok(())).settings, chosen, "a restart reads them back");
        assert_eq!(power.set(PowerChange::ScreensaverMinutes(7)).unwrap_err().0, "POWER_SETTINGS_INVALID");
        std::fs::write(&file, "{bozuk").unwrap();
        assert_eq!(Power::load(&file).status(Ok(())).settings, PowerSettings::default());
        // One that cannot be written is not in force either.
        drop(dir);
        assert_eq!(power.set(PowerChange::Screensaver(false)).unwrap_err().0, "POWER_SETTINGS_WRITE");
        assert_eq!(power.status(Ok(())).settings, chosen);
    }

    #[test]
    fn decoded_pictures_are_counted_over_every_core() {
        let of = |a: u32, b: u32| {
            format!(
                "           CPU0       CPU1\n 57:        115          0  GICv3 149 Level     fdbb0800.iommu, fdbb0000.iep\n\
                 163:       {a}          3  GICv3 127 Level     fdc38100.rkvdec-core\n\
                 164:          0       {b}  GICv3 129 Level     fdc48100.rkvdec-core\n\
                 167:          1          0  GICv3 140 Level     fdc70000.av1d\n\
                 NMI:          0          0   Non-maskable interrupts\n"
            )
        };
        assert_eq!(decoded(&of(2091, 10)), 2105);
        assert_eq!(decoded(&of(2115, 34)) - decoded(&of(2091, 10)), 48);
        assert_eq!(decoded(""), 0);
    }

    #[test]
    fn sound_is_read_from_the_kernel() {
        let dir = tempfile::tempdir().unwrap();
        let sub = |card: &str, pcm: &str, status: &str| {
            let path = dir.path().join(card).join(pcm).join("sub0");
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("status"), status).unwrap();
        };
        sub("card0", "pcm0p", "closed\n");
        sub("card1", "pcm0c", "state: RUNNING\n");
        sub("card1", "pcm0p", "state: PAUSED\n");
        assert!(!sounding(dir.path()), "a microphone and a paused film are not sound");
        sub("card2", "pcm1p", "state: RUNNING\nowner_pid   : 1\n");
        assert!(sounding(dir.path()));
        assert!(sounding(&dir.path().join("yok")), "what cannot be read is not quiet");
    }
}
