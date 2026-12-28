//! The display setting: what a person chose, the display it was chosen on, a
//! new choice on trial, and the plan the other owners start from.
//!
//! What the display *is* is not decided here and is not taken from any
//! client. The observer (`mediabox_platform::observer`) publishes the
//! hardware -- the generation, the sink's EDID identity, the topology, the
//! kernel's mode list and the offer computed from it, and what the display
//! controller reports on the wire -- in a directory only it writes, and this
//! reads that, level-triggered: on every request and once a second. What the
//! owner of the display committed arrives as an [`OwnerReport`] on the local
//! socket, and is taken only for the output and sink the observer sees now.
//! A controller on the LAN can ask for a setting and read all of it; the
//! request vocabulary has no way to say what the hardware is.
//!
//! What is kept here is the part that has to outlive every owner:
//!
//! * the kept setting, one record bound to the SHA-256 of the sink's EDID --
//!   the reference Android box's model (`hdmimode`, `<mode>_deepcolor`,
//!   `hdmichecksum`): a different display is `Auto`, and the record moves to
//!   it. A record written before (bound to block checksums, a mode by size
//!   and millihertz) is migrated once, when its sink is seen;
//! * the trial: a new setting is sent to the owner and not written down. It
//!   has an id, is bound to the output and sink it was made for, and is
//!   journalled on disk before it is sent, so a daemon that restarts takes it
//!   back rather than finding it kept. It can be kept only once the owner has
//!   reported it committed, on that same sink; anything that ends it --
//!   [`OUTPUT_TRIAL_SECONDS`], a revert, the owner restarting or handing the
//!   display over, the sink changing, the owner failing to apply it -- puts
//!   the earlier setting back;
//! * the plan (`mediabox_platform::output::Plan`) Kodi and the browser start
//!   from, written for the observer's current generation and removed the
//!   moment that is no longer the generation.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mediabox_core::{
    AppliedOutput, Cadence, ColorMode, ContentOutput, DisplayIdentity, ModeTiming, OUTPUT_TRIAL_SECONDS, ObservedOutput,
    OutputEvent, OutputSetting, OutputStatus, OutputTrial, OwnerReport, ResolutionChoice,
    StoredSetting, TimingKey,
};
use mediabox_platform::observer::{self, KernelModes, Snapshot};
use mediabox_platform::output::{Plan, Provenance};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

/// Where everything this keeps lives. The production paths are
/// [`Paths::system`]; a test puts them in a directory of its own.
#[derive(Debug, Clone)]
pub struct Paths {
    /// The kept setting, in the daemon's own `StateDirectory`.
    pub setting: PathBuf,
    /// The trial in progress, beside it: what to take back if this daemon
    /// does not live to see the trial end.
    pub trial: PathBuf,
    /// The plan `mediabox-hdmi-prepare` gives Kodi and the browser.
    pub plan: PathBuf,
    /// The observer's runtime directory.
    pub observer: PathBuf,
    /// Whether a film's frame rate chooses the refresh: one word, `on` or
    /// `off`, beside the display's record. Absent is on.
    pub matching: PathBuf,
    /// "Oynatımı görüntüye eşitle": `on` or `off`. Absent is off, as in Kodi
    /// on this box.
    pub display_sync: PathBuf,
}

impl Paths {
    pub fn system() -> Self {
        let roots = mediabox_platform::Roots::system();
        Self {
            setting: roots.state("output.json"),
            trial: roots.state("output-trial.json"),
            plan: roots.run(mediabox_platform::output::PLAN_FILE),
            observer: roots.run(observer::RUNTIME),
            matching: roots.state("output-content-matching"),
            display_sync: roots.state("output-display-sync"),
        }
    }
}

/// The trial as it is journalled: enough to know, after a restart, that it
/// was never kept and what was in force before it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Journal {
    id: u64,
    identity: DisplayIdentity,
    setting: OutputSetting,
    previous: OutputSetting,
}

struct Trial {
    journal: Journal,
    deadline: Instant,
    /// The owner reported it committed, on this sink.
    applied: bool,
}

#[derive(Default)]
struct State {
    /// What `output.json` holds.
    stored: Option<StoredSetting>,
    /// The kept setting, for the sink in `snapshot`.
    kept: OutputSetting,
    notes: Vec<String>,
    /// The observer's last snapshot, and the identity it was about.
    snapshot: Option<Snapshot>,
    identity: Option<DisplayIdentity>,
    trial: Option<Trial>,
    /// What the owner last reported committing, for `identity`.
    applied: Option<AppliedOutput>,
    /// The plan file's contents as last written, empty for no plan.
    plan: String,
    error: Option<String>,
    /// A film's frame rate matched on the wire, for the film it belongs to.
    content: Option<Content>,
    /// The last film's matching, under way or over (`film_deciding`).
    deciding: Option<mediabox_core::Deciding>,
    /// The last film known to be HDR, where only an HDR mode shows one
    /// (`film_is_hdr`).
    hdr_film: Option<u64>,
    /// The last film held on such a source, HDR or not, and the match it had
    /// when its display went (`Away`).
    held_film: Option<u64>,
    away: Option<Away>,
    /// How many films are being opened on such a source (`film_opening`), and
    /// the one that ended meanwhile: its match stays for the film after it, or
    /// until there is none.
    openings: u32,
    over: Option<u64>,
    /// A film was taken up from a daemon before this one (`film_adopted`), and
    /// its owner has not reported since: what it reports first is what was on
    /// the wire all along.
    adopted: bool,
    /// The kept setting on its way back after a film, on such a source, until
    /// the owner has it on the wire (`go_back_again`). It stays through a film
    /// opened meanwhile, asking for nothing: that film's end asks afresh.
    going_back: Option<GoingBack>,
    /// The source was seen to be such a one: it stays so while there is no
    /// offer to read it from.
    hdr_only: bool,
    /// The newest matching whose film the owner has set the display for
    /// (`OwnerReport::FilmShown`).
    film_shown: u64,
    /// Whether films choose the refresh at all.
    matching: bool,
    /// Whether the player is timed to the display.
    display_sync: bool,
    /// A live channel is giving way to the next one: the film that ends
    /// leaves its match on the wire for the one that follows, so a channel
    /// change is not two mode changes (two re-locks of the television).
    handover: bool,
    /// The last film match's number (`Content::request`).
    requests: u64,
    /// The film playing while a person's trial holds the display, and its
    /// rate: matched again the moment the trial ends, however it ends
    /// (`rematch`). A trial started under a 50 fps channel left it at the
    /// trial's 60 Hz until the next channel (measured 2026-11-11).
    suspended: Option<(u64, Cadence)>,
    /// That match, sent, for the film's follower to see through: the film
    /// and the match's number (`take_rematch`).
    rematched: Option<(u64, u64)>,
    /// How many real changes of the wire the owner has reported
    /// (`ModeApplied::generation`).
    mode_generation: u64,
}

/// A change of what is on the wire, reported by its owner as committed: a
/// timing or a colour other than the one it reported before (`wire_changed`). The
/// commit stops HDMI's sound stream (hdmi-codec `plugged_cb`), and nothing
/// else says so; whoever plays sound on that connector opens it again for
/// this `generation` (`daemon::follow_output_modes`). A report repeated is not
/// one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModeApplied {
    pub generation: u64,
    pub connector: String,
    pub previous: Option<String>,
    pub current: String,
    pub reason: ModeReason,
}

/// What a change of the wire was for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeReason {
    /// A person's trial of a setting.
    Trial,
    /// A film's (a channel's) frame rate matched, or a trial ending.
    Content,
    /// Anything else: the kept setting put back, an owner restarted.
    Other,
}

impl ModeReason {
    pub fn name(self) -> &'static str {
        match self {
            ModeReason::Trial => "trial",
            ModeReason::Content => "content",
            ModeReason::Other => "other",
        }
    }
}

/// Whether `after` changes the wire from `before` so that sound on it is to be
/// opened again: the sink, the timing or the colour -- format, depth or HDR
/// signalling, metadata included, as the driver compares them -- save a
/// colour the driver is sure to change in place.
///
/// It is sure to where both colours go at the pixel clock itself (eight-bit
/// RGB and 4:4:4, and 4:2:2): dw_hdmi_connector_atomic_check then finds pixel
/// and TMDS clock unchanged and rewrites the infoframes under an AV mute. At
/// any other rate, the same one included, it may not: it compares a rate
/// worked out in hertz with one worked out in kilohertz (296703 kHz at ten
/// bits: 370878750 against 370878000), and relinks. And on a few sinks it
/// always does (`AppliedOutput::sink_relinks`).
pub fn wire_changed(before: Option<&AppliedOutput>, after: &AppliedOutput) -> bool {
    use mediabox_core::ColorFormat;
    let at_pixel_clock = |output: &AppliedOutput| {
        output.colour.is_some_and(|colour| match colour.format {
            ColorFormat::Ycbcr422 => true,
            ColorFormat::Rgb | ColorFormat::Ycbcr444 => colour.bits == 8,
            ColorFormat::Ycbcr420 => false,
        })
    };
    before.is_none_or(|before| {
        before.identity != after.identity
            || before.timing_key != after.timing_key
            || (before.colour != after.colour || before.hdr != after.hdr || before.hdr_metadata != after.hdr_metadata)
                && (after.sink_relinks || !at_pixel_clock(before) || !at_pixel_clock(after))
    })
}

/// The display while one film plays. `film` is the player's number for it;
/// only that film can take it back, so a film that ends late never undoes
/// the next one's match.
struct Content {
    film: u64,
    identity: DisplayIdentity,
    output: ContentOutput,
    /// Its number among every film match asked for: a report, a failure or
    /// a wait is about one request, not about whichever film holds the
    /// number now (a live channel's film number stays through a zap).
    request: u64,
    /// The timing the setting puts on the wire: what an owner report must
    /// say for it to be applied.
    target_key: Option<mediabox_core::TimingKey>,
    /// The owner could not put it on the wire.
    failed: Option<String>,
    /// None of the film's modes takes it (`OwnerReport::FilmRefused`), and why.
    refused: Option<String>,
}

/// A held film whose display is not there: matched again the moment the same
/// one is back (`Output::back_again`), so that the kept setting does not go on
/// the wire in between. A television's cable pulses for a moment when it wakes
/// or changes input; a paused film has no frame to come back with after it.
struct Away {
    film: u64,
    cadence: Cadence,
    /// The sink it was matched on, and to what. Neither is known of a film
    /// taken up from the daemon before: the first sink seen is its.
    matched: Option<(DisplayIdentity, ContentOutput)>,
}

/// The kept setting, asked for again where the owner could not put it on the
/// wire: no film is left whose follower would. The owner itself does not
/// (`mediabox-tv`, `platform::follow_output`), so this is all there is, and it
/// is a few times and ever further apart. A display that comes back is asked
/// afresh; while it is away nothing is.
struct GoingBack {
    identity: DisplayIdentity,
    tries: usize,
    /// When it is asked for next; `None`: not refused so far, or given up.
    due: Option<Instant>,
}

impl GoingBack {
    const AGAIN: [Duration; 5] = [
        Duration::from_secs(2),
        Duration::from_secs(4),
        Duration::from_secs(8),
        Duration::from_secs(16),
        Duration::from_secs(30),
    ];

    fn to(identity: DisplayIdentity) -> Self {
        Self { identity, tries: 0, due: None }
    }
}

/// How a film's match (`Output::content_start_request`) stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentProgress {
    /// Sent to the owner, not reported yet.
    Pending,
    /// On the wire: the owner reported it, or nothing had to change.
    Applied,
    /// The owner reported it could not commit it.
    Failed(String),
    /// Another match took its place before it was settled.
    Superseded,
}

/// How a film stands with the display (`Output::film_progress`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilmProgress {
    /// A person's trial holds the display; the film is matched when it ends.
    Trial,
    Pending,
    Applied,
    Failed(String),
    /// The display takes it at none of its modes: asking again says no more.
    Refused(String),
    /// No match is kept for it: none was asked for, or the sink went.
    Unmatched,
}

/// Why an HDR film has no mode here (`Output::content_start`).
pub const NO_HDR_MODE: &str = "bağlı ekranın HDR taşıyan uygun bir kipi yok";

/// A film held while its display is matched. The owner keeps the film's HDR
/// for the mode's commit while this is open; it is said over on every way
/// out, the film let go or not.
pub struct FilmDeciding {
    output: Arc<Output>,
    film: u64,
    matching: u64,
    open: bool,
}

impl FilmDeciding {
    pub fn film(&self) -> u64 {
        self.film
    }

    pub fn matching(&self) -> u64 {
        self.matching
    }

    pub fn over(&mut self) {
        if !std::mem::take(&mut self.open) {
            return;
        }
        let over = mediabox_core::Deciding { matching: self.matching, deciding: false };
        {
            let mut state = self.output.state();
            if state.deciding.is_some_and(|last| last.matching == self.matching) {
                state.deciding = Some(over);
            }
        }
        self.output.send(vec![OutputEvent::FilmDeciding(over)]);
    }
}

impl Drop for FilmDeciding {
    fn drop(&mut self) {
        self.over();
    }
}

/// A film being opened (`Output::film_opening`), until its display is settled
/// or it is not to be: then what the film before it left goes back.
pub struct Opening {
    output: Arc<Output>,
    said: Instant,
    deciding: Option<FilmDeciding>,
}

impl Opening {
    /// The owner takes a matching as over after ten seconds without a word.
    const SAID_AGAIN: Duration = Duration::from_secs(4);

    /// The owner told, in time, that the film is still being opened.
    pub fn say(&mut self) {
        if self.deciding.is_some() && self.said.elapsed() >= Self::SAID_AGAIN {
            self.deciding = Some(self.output.film_deciding(0));
            self.said = Instant::now();
        }
    }

    /// The film has a number, and a matching of its own that is said by it.
    pub fn numbered(&mut self) {
        self.deciding = None;
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        let events = {
            let mut state = self.output.state();
            state.openings -= 1;
            match state.over {
                Some(film) if state.openings == 0 => self.output.end_match(&mut state, film),
                _ => Vec::new(),
            }
        };
        self.output.send(events);
    }
}

pub struct Output {
    paths: Paths,
    state: Mutex<State>,
    events: broadcast::Sender<OutputEvent>,
    /// The last change of the wire (`ModeApplied`): its follower needs the
    /// newest one, and its generation says how many came before it.
    modes: tokio::sync::watch::Sender<Option<ModeApplied>>,
    /// Asks for the display's owner to be put back on a sink that changed:
    /// `mediabox-display-changed`, which compares against its own record and
    /// does nothing when there is nothing to do.
    recover: Box<dyn Fn() + Send + Sync>,
}

impl Output {
    /// Reads the kept setting, and takes back a trial a previous run left:
    /// the journal says one was sent and never kept, so what is kept on disk
    /// is what is in force. The owner is told on its next look at the status.
    pub fn new(paths: Paths, recover: impl Fn() + Send + Sync + 'static) -> Arc<Self> {
        let stored = std::fs::read_to_string(&paths.setting)
            .ok()
            .and_then(|text| StoredSetting::parse(&text));
        let mut notes = Vec::new();
        if let Some(journal) = std::fs::read_to_string(&paths.trial)
            .ok()
            .and_then(|text| serde_json::from_str::<Journal>(&text).ok())
        {
            let kept = matches!(&stored, Some(StoredSetting::Current(setting)) if *setting == journal.setting);
            eprintln!(
                "mediaboxd-rs: output trial {} found at start; {}",
                journal.id,
                if kept {
                    "it had been written down, so it was kept"
                } else {
                    "it was never kept and the kept setting is in force"
                }
            );
            if !kept {
                notes.push("Onaylanmamış ekran denemesi yeniden başlatmada geri alındı.".into());
            }
        }
        let _ = std::fs::remove_file(&paths.trial);
        let matching = std::fs::read_to_string(&paths.matching)
            .map(|text| text.trim() != "off")
            .unwrap_or(true);
        let display_sync = std::fs::read_to_string(&paths.display_sync)
            .map(|text| text.trim() == "on")
            .unwrap_or(false);
        let (events, _) = broadcast::channel(16);
        Arc::new(Self {
            paths,
            state: Mutex::new(State {
                stored,
                notes,
                matching,
                display_sync,
                ..Default::default()
            }),
            events,
            modes: tokio::sync::watch::channel(None).0,
            recover: Box::new(recover),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<OutputEvent> {
        self.events.subscribe()
    }

    /// Every change of the wire the owner reports (`ModeApplied`).
    pub fn modes(&self) -> tokio::sync::watch::Receiver<Option<ModeApplied>> {
        self.modes.subscribe()
    }

    /// The number of the last change of the wire.
    pub fn mode_generation(&self) -> u64 {
        self.state().mode_generation
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Film `film` is held while its display is matched, until what this
    /// returns is dropped or told it is over (`OutputEvent::FilmDeciding`).
    pub fn film_deciding(self: &Arc<Self>, film: u64) -> FilmDeciding {
        let now = mediabox_core::Deciding { matching: mediabox_core::timeline::now_ns(), deciding: true };
        self.state().deciding = Some(now);
        self.send(vec![OutputEvent::FilmDeciding(now)]);
        FilmDeciding { output: Arc::clone(self), film, matching: now.matching, open: true }
    }

    /// A film is being opened: the one before it, ending now, leaves its match
    /// on the wire, and the owner its colours, so that the display goes from
    /// the one film's setting to the other's and not by way of the kept one.
    /// Only where a film is held for its display (`held_film`).
    pub fn film_opening(self: &Arc<Self>) -> Opening {
        self.state().openings += 1;
        Opening { output: Arc::clone(self), said: Instant::now(), deciding: Some(self.film_deciding(0)) }
    }

    fn send(&self, events: Vec<OutputEvent>) {
        for event in events {
            let _ = self.events.send(event);
        }
    }

    /// Look at the observer's snapshot again, and follow it.
    pub fn reconcile(&self) {
        let events = {
            let mut state = self.state();
            let mut events = self.follow(&mut state);
            events.extend(self.go_back_again(&mut state));
            events
        };
        self.send(events);
    }

    /// The kept setting asked for once more, if it is due (`GoingBack`) and
    /// nothing else has the display: a film, one being opened, a trial.
    fn go_back_again(&self, state: &mut State) -> Vec<OutputEvent> {
        let now = Instant::now();
        let Some(back) = &state.going_back else { return Vec::new() };
        let Some(identity) = &state.identity else { return Vec::new() };
        if back.identity != *identity {
            // Another display: the recovery's (`follow`).
            state.going_back = None;
            return Vec::new();
        }
        if back.due.is_none_or(|due| now < due)
            || state.snapshot.as_ref().is_none_or(|snapshot| snapshot.offer.is_none())
            || state.content.is_some()
            || state.away.is_some()
            || state.trial.is_some()
            || state.openings > 0
            || state.deciding.is_some_and(|last| last.deciding)
        {
            return Vec::new();
        }
        let tries = back.tries + 1;
        eprintln!("mediaboxd-rs: the kept display setting is asked for again ({tries}/{})", GoingBack::AGAIN.len());
        let identity = identity.clone();
        state.going_back = Some(GoingBack {
            identity: identity.clone(),
            tries,
            due: GoingBack::AGAIN.get(tries).map(|wait| now + *wait),
        });
        vec![
            OutputEvent::Apply {
                identity,
                setting: state.kept.clone(),
                trial: None,
                trial_seconds: None,
                content: false,
                as_of: mediabox_core::timeline::now_ns(),
            },
            OutputEvent::Changed,
        ]
    }

    /// Everything that follows from a new snapshot, under the lock; the
    /// events to send once it is let go.
    fn follow(&self, state: &mut State) -> Vec<OutputEvent> {
        let mut events = Vec::new();
        let Some(snapshot) = observer::published(&self.paths.observer) else {
            if state.snapshot.take().is_some() {
                eprintln!("mediaboxd-rs: the display observer's snapshot is gone");
            }
            state.identity = None;
            self.write_plan(state);
            return events;
        };
        if state.snapshot.as_ref().is_some_and(|old| {
            old.generation == snapshot.generation && old.offer.is_some() == snapshot.offer.is_some()
        }) {
            state.snapshot = Some(snapshot);
            return events;
        }
        let identity = snapshot.identity();
        let first = state.snapshot.is_none();
        let sink_changed = !first && identity != state.identity;
        if sink_changed {
            eprintln!(
                "mediaboxd-rs: display generation {}:{}: the sink changed ({} -> {})",
                snapshot.generation.boot_id,
                snapshot.generation.seq,
                describe(state.identity.as_ref()),
                describe(identity.as_ref())
            );
            state.applied = None;
            // A match made for the last sink is not tried on this one; the
            // owner is put back by the recovery below.
            if let Some(content) = state.content.take()
                && state.held_film == Some(content.film)
                && state.over != Some(content.film)
            {
                state.away = Some(Away {
                    film: content.film,
                    cadence: content.output.cadence,
                    matched: Some((content.identity, content.output)),
                });
            }
            state.over = None;
            state.suspended = None;
            if let Some(back) = state.going_back.as_mut() {
                (back.tries, back.due) = (0, Some(Instant::now()));
            }
            if let Some(trial) = state.trial.take() {
                events.extend(self.taken_back(state, trial, false, "ekran değişti"));
            }
            (self.recover)();
        }
        state.identity = identity;
        state.snapshot = Some(snapshot);
        self.resolve_kept(state);
        self.write_plan(state);
        events.extend(self.back_again(state));
        events.push(OutputEvent::Changed);
        events
    }

    /// The film whose display went (`State::away`), matched again on the same
    /// one; the events that say so. Nothing while there is no mode list to
    /// match against; on another display it is its follower's to match.
    fn back_again(&self, state: &mut State) -> Vec<OutputEvent> {
        let Some(identity) = state.identity.clone() else { return Vec::new() };
        if state.snapshot.as_ref().is_none_or(|snapshot| snapshot.offer.is_none()) {
            return Vec::new();
        }
        let Some(away) = state.away.take() else { return Vec::new() };
        if away.matched.as_ref().is_some_and(|(sink, _)| *sink != identity) {
            return Vec::new();
        }
        // What is on the wire is not known: sent whatever it is. An owner
        // that has it there says so and changes nothing.
        let wire = (state.kept.clone(), false);
        match self.match_film(state, away.film, away.cadence, Some(wire)) {
            Ok((_, events)) => events,
            Err(why) => {
                eprintln!("mediaboxd-rs: film {}: not matched on its display again: {why}", away.film);
                Vec::new()
            }
        }
    }

    /// The kept setting for the sink seen now, migrating a legacy record the
    /// first time its sink is seen. A record that moves -- to a new sink, or
    /// out of the legacy form -- is written down.
    fn resolve_kept(&self, state: &mut State) {
        let Some(offer) = state.snapshot.as_ref().and_then(|snapshot| snapshot.offer.clone()) else {
            return;
        };
        let kernel = kernel_timings(state.snapshot.as_ref());
        let (kept, notes) = match &state.stored {
            Some(stored) => stored.for_offer(&offer, &kernel),
            None => (OutputSetting::default().for_sink(&offer.edid_sha256), Vec::new()),
        };
        let moved = match &state.stored {
            Some(StoredSetting::Current(current)) => current.edid_sha256 != kept.edid_sha256,
            Some(StoredSetting::Legacy(_)) => true,
            None => false,
        };
        for note in &notes {
            eprintln!("mediaboxd-rs: output setting: {note}");
        }
        state.notes.extend(notes);
        if moved {
            match write_atomic(&self.paths.setting, &kept.to_stored()) {
                Ok(()) => state.stored = Some(StoredSetting::Current(kept.clone())),
                Err(error) => {
                    eprintln!("mediaboxd-rs: output setting not written: {error}");
                    state.error = Some(format!("Ekran ayarı kaydedilemedi: {error}"));
                }
            }
        }
        state.kept = kept;
    }

    /// The plan for the generation seen now, from the kept setting; no plan
    /// at all when there is no generation, sink or offer to make it for.
    fn write_plan(&self, state: &mut State) {
        let plan = state.snapshot.as_ref().and_then(|snapshot| {
            let offer = snapshot.offer.as_ref()?;
            mediabox_platform::output::plan(
                offer,
                &state.kept,
                Provenance {
                    generation: snapshot.generation.clone(),
                    identity: state.identity.clone()?,
                    transmitter: snapshot.material.transmitter.clone().unwrap_or_else(|| "-".into()),
                    source_profile: snapshot.material.source_profile.clone(),
                },
            )
        });
        let text = plan.as_ref().map(Plan::render).unwrap_or_default();
        if text == state.plan {
            return;
        }
        let written = match &plan {
            Some(_) => write_atomic(&self.paths.plan, &text),
            None => match std::fs::remove_file(&self.paths.plan) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.to_string()),
                _ => Ok(()),
            },
        };
        match written {
            Ok(()) => state.plan = text,
            Err(error) => eprintln!("mediaboxd-rs: output plan not written: {error}"),
        }
    }

    pub fn status(&self) -> OutputStatus {
        let events;
        let status = {
            let mut state = self.state();
            events = self.follow(&mut state);
            self.status_of(&state)
        };
        self.send(events);
        status
    }

    fn status_of(&self, state: &State) -> OutputStatus {
        let snapshot = state.snapshot.as_ref();
        let offer = snapshot.and_then(|snapshot| snapshot.offer.clone());
        let on_wire = state
            .trial
            .as_ref()
            .map(|trial| &trial.journal.setting)
            .or(state.content.as_ref().map(|content| &content.output.setting))
            .unwrap_or(&state.kept);
        let error = match snapshot {
            None => Some("Ekran gözlemcisi henüz bir durum yayımlamadı".to_string()),
            Some(snapshot) if snapshot.identity().is_none() => {
                Some("Bağlı, EDID'i okunabilen bir ekran yok".to_string())
            }
            Some(_) if offer.is_none() => Some("Ekranın mod listesi henüz okunmadı".to_string()),
            Some(_) => None,
        };
        OutputStatus {
            as_of: mediabox_core::timeline::now_ns(),
            display: snapshot.map(Snapshot::display_state),
            selected: offer.as_ref().and_then(|offer| offer.select(on_wire)),
            offer,
            setting: state.kept.clone(),
            trial: state.trial.as_ref().map(|trial| OutputTrial {
                id: trial.journal.id,
                setting: trial.journal.setting.clone(),
                previous: trial.journal.previous.clone(),
                seconds_left: trial
                    .deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs_f32()
                    .ceil() as u32,
                applied: trial.applied,
            }),
            applied: state
                .applied
                .clone()
                .filter(|applied| Some(&applied.identity) == state.identity.as_ref()),
            observed: snapshot.map(|snapshot| ObservedOutput {
                colour: snapshot
                    .bus_format
                    .as_known()
                    .and_then(|name| mediabox_platform::output::bus_colour(name)),
                mode: snapshot.current_mode.clone(),
                bus_format: snapshot.bus_format.clone(),
                phy_clock_khz: snapshot.phy_clock_khz.clone(),
            }),
            notes: state.notes.clone(),
            error: state.error.clone().or(error),
            content: state
                .content
                .as_ref()
                .map(|content| (&content.identity, &content.output))
                // Back, and its modes not read yet: still the film's.
                .or(state.away.as_ref().and_then(|away| away.matched.as_ref()).map(|(sink, output)| (sink, output)))
                .filter(|(sink, _)| Some(*sink) == state.identity.as_ref())
                .map(|(_, output)| output.clone()),
            deciding: state.deciding,
            content_matching: state.matching,
            display_sync: state.display_sync,
        }
    }

    /// Whether the next film is timed to the display.
    pub fn display_sync(&self) -> bool {
        self.state().display_sync
    }

    /// Kept for the next film; the one playing keeps how it was started,
    /// as Kodi's does.
    pub fn set_display_sync(&self, enabled: bool) -> Result<OutputStatus, String> {
        write_atomic(&self.paths.display_sync, if enabled { "on\n" } else { "off\n" })
            .map_err(|error| format!("Ayar kaydedilemedi: {error}"))?;
        self.state().display_sync = enabled;
        self.send(vec![OutputEvent::Changed]);
        Ok(self.status())
    }

    /// Whether a film's frame rate chooses the refresh, from now on and for
    /// the film playing now: turned off, the kept mode goes back at once;
    /// turned on, the film playing is matched again. Where that film refuses
    /// it the setting is as it was, in force and on the disk alike: what is
    /// refused is not kept.
    pub fn set_matching(&self, enabled: bool) -> Result<OutputStatus, String> {
        let keep = |enabled: bool| {
            write_atomic(&self.paths.matching, if enabled { "on\n" } else { "off\n" })
                .map_err(|error| format!("Ayar kaydedilemedi: {error}"))
        };
        keep(enabled)?;
        let events = {
            let mut state = self.state();
            let before = std::mem::replace(&mut state.matching, enabled);
            match state.content.as_ref().map(|content| (content.film, content.output.cadence)) {
                Some((film, cadence)) => match self.match_film(&mut state, film, cadence, None) {
                    Ok((_, events)) => events,
                    Err(error) => {
                        state.matching = before;
                        keep(before)?;
                        return Err(error);
                    }
                },
                None => vec![OutputEvent::Changed],
            }
        };
        self.send(events);
        Ok(self.status())
    }

    /// Film `film` is playing at `cadence`: show it at the refresh that fits
    /// it, at the size the kept setting chose, until [`Output::content_end`].
    ///
    /// Nothing is written down and nothing is on trial. Refused -- the
    /// display is left alone -- while a person's own change is on trial, and
    /// when there is no sink with an offer to match against. The answer says
    /// what was chosen; `matched: None` when nothing at that size fits.
    pub fn content_start(&self, film: u64, cadence: Cadence) -> Result<ContentOutput, String> {
        self.content_start_request(film, cadence).map(|(output, _)| output)
    }

    /// [`Output::content_start`], and the request's number for
    /// [`Output::content_progress`].
    pub fn content_start_request(&self, film: u64, cadence: Cadence) -> Result<(ContentOutput, u64), String> {
        let (output, request, events) = {
            let mut state = self.state();
            let mut events = self.follow(&mut state);
            let (output, more) = self.match_film(&mut state, film, cadence, None)?;
            events.extend(more);
            (output, state.requests, events)
        };
        self.send(events);
        Ok((output, request))
    }

    /// The HDR formats a film can go out in on the display seen now, where the
    /// source can show one no other way (`OutputOffer::hdr_film_formats`):
    /// none while such a source has no display read.
    pub fn hdr_film_formats(&self) -> Option<Vec<&'static str>> {
        let mut state = self.state();
        let Some(offer) = state.snapshot.as_ref().and_then(|snapshot| snapshot.offer.as_ref()) else {
            return state.hdr_only.then(Vec::new);
        };
        let formats = offer.hdr_film_formats(&state.kept);
        if formats.is_some() {
            state.hdr_only = true;
        }
        formats
    }

    /// There is a display, and what it takes has been read.
    pub fn display_read(&self) -> bool {
        self.state().snapshot.as_ref().is_some_and(|snapshot| snapshot.offer.is_some())
    }

    /// Whether film `film` is HDR, on a source that shows one only at a mode
    /// that carries HDR: matched, it goes to such a mode
    /// (`OutputOffer::hdr_content_mode`).
    pub fn film_is_hdr(&self, film: u64, hdr: bool) {
        let mut state = self.state();
        state.hdr_film = hdr.then_some(film);
        state.held_film = Some(film);
    }

    /// Film `film` was playing under the daemon before this one, its display
    /// set for `cadence` (`None`: left as it was): matched before anybody can
    /// ask what is in force, so the owner is never told of the kept setting.
    /// Called before the control plane serves.
    pub fn film_adopted(&self, film: u64, hdr: bool, cadence: Option<Cadence>) {
        let events = {
            let mut state = self.state();
            state.hdr_only = true;
            state.hdr_film = hdr.then_some(film);
            state.held_film = Some(film);
            state.adopted = true;
            state.away = cadence.map(|cadence| Away { film, cadence, matched: None });
            let mut events = self.follow(&mut state);
            events.extend(self.back_again(&mut state));
            events
        };
        self.send(events);
    }

    /// How film `film`'s display stands, whichever request it is on.
    pub fn film_progress(&self, film: u64) -> FilmProgress {
        let state = self.state();
        if state.trial.is_some() && state.suspended.is_some_and(|(suspended, _)| suspended == film) {
            return FilmProgress::Trial;
        }
        match state.content.as_ref().filter(|content| content.film == film) {
            Some(Content { refused: Some(why), .. }) => FilmProgress::Refused(why.clone()),
            Some(content) => match (&content.failed, content.output.applied) {
                (_, true) => FilmProgress::Applied,
                (Some(why), false) => FilmProgress::Failed(why.clone()),
                (None, false) => FilmProgress::Pending,
            },
            None => FilmProgress::Unmatched,
        }
    }

    /// The newest matching whose film the owner has set the display for.
    pub fn film_shown(&self) -> u64 {
        self.state().film_shown
    }

    /// How film match `request` stands.
    pub fn content_progress(&self, request: u64) -> ContentProgress {
        let state = self.state();
        match state.content.as_ref() {
            Some(Content { refused: Some(why), request: of, .. }) if *of == request => ContentProgress::Failed(why.clone()),
            Some(content) if content.request == request => match (&content.failed, content.output.applied) {
                (_, true) => ContentProgress::Applied,
                (Some(why), false) => ContentProgress::Failed(why.clone()),
                (None, false) => ContentProgress::Pending,
            },
            _ => ContentProgress::Superseded,
        }
    }

    /// Match film `film` at `cadence` -- or, with matching off, record it and
    /// keep the kept mode -- and the events that put it on the wire.
    ///
    /// `wire`: what is on the wire, and whether it is settled there, when
    /// it is not what the film before left (a trial that has just ended);
    /// `None`, worked out as below.
    ///
    /// While a person's trial holds the display the film does not touch it:
    /// it plays on the trial's mode and is matched when the trial ends
    /// (`suspended`). Nothing is sent and nothing waited for, so the answer
    /// is applied; refused, a channel opened during a trial failed outright
    /// (`mode-refused`, 2026-11-11).
    fn match_film(
        &self,
        state: &mut State,
        film: u64,
        cadence: Cadence,
        wire: Option<(OutputSetting, bool)>,
    ) -> Result<(ContentOutput, Vec<OutputEvent>), String> {
        state.handover = false;
        state.away = None;
        let (Some(offer), Some(identity)) = (
            state.snapshot.as_ref().and_then(|snapshot| snapshot.offer.clone()),
            state.identity.clone(),
        ) else {
            return Err("Ekranın mod listesi henüz okunmadı.".into());
        };
        // An HDR film goes to a mode that carries it, whether or not the
        // refresh follows films: at any other its colours are wrong. Where the
        // kept mode is not one, the mode changes in any case, and to the
        // film's own refresh.
        let hdr = state.hdr_film == Some(film);
        let carried = hdr
            .then(|| {
                let stays = !state.matching && offer.select(&state.kept).is_some_and(|kept| kept.hdr.is_some());
                offer.hdr_content_mode(&state.kept, (!stays).then_some(cadence))
            })
            .flatten();
        let follows = state.matching || carried.is_some();
        let carried_none = carried.is_none();
        let matched = carried.or_else(|| offer.content_mode(&state.kept, cadence));
        if let Some(trial) = state.trial.as_ref() {
            eprintln!("mediaboxd-rs: film {film} at {} fps: a display trial is running; matched when it ends", cadence.label());
            let setting = trial.journal.setting.clone();
            state.content = None;
            state.suspended = Some((film, cadence));
            let output = ContentOutput {
                cadence,
                cadence_label: cadence.label(),
                matched,
                setting,
                applied: true,
                modes: Vec::new(),
                asked: 0,
            };
            return Ok((output, vec![OutputEvent::Changed]));
        }
        if hdr && carried_none {
            return Err(NO_HDR_MODE.into());
        }
        let mut setting = state.kept.clone();
        setting.edid_sha256 = offer.edid_sha256.clone();
        let kept_key = offer.select(&state.kept).map(|selected| selected.timing_key);
        let changes = follows
            && matched
                .as_ref()
                .is_some_and(|matched| Some(matched.timing_key) != kept_key);
        if let Some(matched) = matched.as_ref().filter(|_| changes) {
            setting.resolution = ResolutionChoice::Timing { key: matched.timing_key };
        }
        // What the wire carries now: the kept setting, or the film before
        // this one's match -- a live channel's, handed over to this one --
        // and whether that is on the wire yet or only asked for.
        // A trial that ended before its owner reported it: what the wire
        // carries is not known, and the match is sent whatever it is.
        // Nor is it while the kept setting is still on its way back
        // (`GoingBack`), asked for, refused or given up: the film's setting is
        // sent, and the owner's report says when it is there.
        let coming_back = wire.is_none()
            && state.content.is_none()
            && state.going_back.as_ref().is_some_and(|back| back.identity == identity);
        let unknown = coming_back || wire.as_ref().is_some_and(|(_, settled)| !settled);
        let (on_wire, settled) = wire.unwrap_or_else(|| {
            state
                .content
                .as_ref()
                .map(|content| (content.output.setting.clone(), content.output.applied))
                .unwrap_or_else(|| (state.kept.clone(), !coming_back))
        });
        let target_key = offer.select(&setting).map(|selected| selected.timing_key);
        // A match the owner could not commit is not on the wire, and what is
        // has not been said since: asked for again, it is sent again. Taken
        // for on the wire, the next channel at the same rate waited for a
        // report that was never coming and failed (`mode-timeout`).
        let after_failure = state.content.as_ref().is_some_and(|content| content.failed.is_some() || content.refused.is_some());
        // Whether the driver takes the film's frame at that mode is its owner's
        // to ask, which needs the ones to go to where it does not.
        let modes = target_key.map_or_else(Vec::new, |first| offer.film_modes(&state.kept, first, cadence, hdr));
        let asked = if modes.is_empty() { 0 } else { mediabox_core::timeline::now_ns() };
        let output = ContentOutput {
            cadence,
            cadence_label: cadence.label(),
            matched,
            setting: setting.clone(),
            // Already on the wire is applied: nothing is sent, so no owner
            // will report it. Waited for, it held a channel's first frame
            // for the five seconds of the wait (2026-10-22). The same
            // setting asked for again while the owner still commits it is
            // not on the wire yet: taken for it, a channel opened in the
            // middle of the commit (FAZ 2F). Nor is the kept setting going
            // back after a film's: it is sent, and reported like any other.
            applied: on_wire == setting && settled && !after_failure,
            modes,
            asked,
        };
        eprintln!(
            "mediaboxd-rs: film {film} at {} fps: {}",
            output.cadence_label,
            match &output.matched {
                _ if !follows => "matching is off; the kept mode stays".into(),
                Some(matched) if changes => format!("{} ({})", matched.label, matched.fit.label()),
                Some(matched) if coming_back => format!("{} asked for: what is on the wire is not known", matched.label),
                Some(matched) => format!("{} already on the wire", matched.label),
                None => "nothing at this size fits; the display is left alone".into(),
            }
        );
        state.requests += 1;
        state.over = None;
        state.content = Some(Content {
            film,
            identity: identity.clone(),
            output: output.clone(),
            request: state.requests,
            target_key,
            failed: None,
            refused: None,
        });
        let mut events = Vec::new();
        if !output.modes.is_empty() {
            events.push(OutputEvent::FilmModes {
                identity: identity.clone(),
                asked,
                modes: output.modes.iter().map(|mode| mode.timing_key).collect(),
            });
        }
        if on_wire != setting || unknown || after_failure {
            events.push(OutputEvent::Apply {
                identity,
                setting,
                trial: None,
                trial_seconds: None,
                // At the kept mode too it is the film's to be refused.
                content: changes || !output.modes.is_empty(),
                as_of: mediabox_core::timeline::now_ns(),
            });
        }
        events.push(OutputEvent::Changed);
        Ok((output, events))
    }

    /// Film `film` is over: the kept setting goes back on the wire if the
    /// film's match had moved it. Nothing when another film has taken over.
    pub fn content_end(&self, film: u64) {
        let events = {
            let mut state = self.state();
            if state.suspended.is_some_and(|(suspended, _)| suspended == film) && !state.handover {
                state.suspended = None;
            }
            if state.away.as_ref().is_some_and(|away| away.film == film) {
                state.away = None;
            }
            match &state.content {
                Some(content) if content.film == film => {}
                _ => return,
            }
            if state.handover {
                eprintln!("mediaboxd-rs: film {film} ended; its display stays for the channel after it");
                return;
            }
            if state.openings > 0 {
                eprintln!("mediaboxd-rs: film {film} ended; its display stays for the film being opened");
                state.over = Some(film);
                return;
            }
            self.end_match(&mut state, film)
        };
        self.send(events);
    }

    /// Film `film`'s match taken back, if it is the one in force: the events
    /// that put the kept setting on the wire.
    fn end_match(&self, state: &mut State, film: u64) -> Vec<OutputEvent> {
        state.over = None;
        let Some(content) = state.content.take_if(|content| content.film == film) else {
            return Vec::new();
        };
        let mut events = Vec::new();
        // At the kept setting too where it never was seen back before the film:
        // what the film before left may still be on the wire.
        if (content.output.setting != state.kept || state.going_back.is_some())
            && state.trial.is_none()
            && Some(&content.identity) == state.identity.as_ref()
        {
            eprintln!("mediaboxd-rs: film {film} ended; the kept display setting goes back");
            state.going_back = state.hdr_only.then(|| GoingBack::to(content.identity.clone()));
            events.push(OutputEvent::Apply {
                identity: content.identity,
                setting: state.kept.clone(),
                trial: None,
                trial_seconds: None,
                content: false,
                as_of: mediabox_core::timeline::now_ns(),
            });
        }
        events.push(OutputEvent::Changed);
        events
    }

    /// The film playing now is a live channel about to give way to another:
    /// see `State::handover`.
    pub fn content_handover(&self) {
        self.state().handover = true;
    }

    /// The channel that was to follow did not start, or never matched the
    /// display (an encrypted one has no picture to read a rate from), and
    /// live television is stopping: the handover is called off, and the
    /// display goes back as the last film's end would have. Nothing when no
    /// handover is pending.
    pub fn content_handover_failed(&self) {
        let film = {
            let mut state = self.state();
            if !state.handover {
                return;
            }
            state.handover = false;
            state.content.as_ref().map(|content| content.film)
        };
        if let Some(film) = film {
            self.content_end(film);
        }
    }

    /// Whether film `film`'s match is on the wire: the owner reported the
    /// matched mode, or nothing had to change.
    pub fn content_applied(&self, film: u64) -> bool {
        self.state()
            .content
            .as_ref()
            .is_some_and(|content| content.film == film && content.output.applied)
    }

    /// Put a mode, and a colour at it, on the wire on trial.
    ///
    /// Refused unless the interface is the one holding the display -- only it
    /// sets a mode on request -- unless the observer sees a sink with an
    /// offer, and unless that offer lists the mode and the colour can be sent
    /// there. The trial is journalled before it is sent; if it cannot be,
    /// nothing is sent.
    pub fn try_setting(
        self: &Arc<Self>,
        resolution: ResolutionChoice,
        colour: Option<ColorMode>,
        interface_holds_display: bool,
    ) -> Result<OutputStatus, String> {
        if !interface_holds_display {
            return Err("Ekranı şu an başka bir uygulama kullanıyor; ayar arayüzden değiştirilir.".into());
        }
        let (id, events) = {
            let mut state = self.state();
            let mut events = self.follow(&mut state);
            let (Some(offer), Some(identity)) = (
                state.snapshot.as_ref().and_then(|snapshot| snapshot.offer.clone()),
                state.identity.clone(),
            ) else {
                return Err("Ekranın mod listesi henüz okunmadı.".into());
            };
            if let ResolutionChoice::Timing { key } = resolution
                && !offer
                    .mode_by_key(key)
                    .is_some_and(|mode| mode.allowed().next().is_some())
            {
                return Err("Bu ekran bu modu listelemiyor.".into());
            }
            let Some(mode) = offer.resolve(resolution) else {
                return Err("Bu ekranda gönderilebilecek bir mod yok.".into());
            };
            if let Some(chosen) = colour {
                match mode.cells.iter().find(|cell| cell.mode == chosen) {
                    None => return Err(format!("{} bu kartta yok.", chosen.label())),
                    Some(cell) => {
                        if let Some(refusal) = cell.refused {
                            return Err(refusal.text(chosen.format));
                        }
                    }
                }
            }
            // An HDR film playing is not shown in a mode that does not carry
            // it, nor stopped by a setting tried under it.
            if state.hdr_film.is_some_and(|film| {
                state.content.as_ref().is_some_and(|content| content.film == film)
                    || state.suspended.is_some_and(|(suspended, _)| suspended == film)
            }) {
                let mut tried = state.trial.as_ref().map_or(&state.kept, |trial| &trial.journal.setting).clone();
                tried.resolution = resolution;
                match colour {
                    Some(chosen) => tried.colours.insert(mode.timing_key, chosen),
                    None => tried.colours.remove(&mode.timing_key),
                };
                if offer.select(&tried).is_none_or(|selected| selected.hdr.is_none()) {
                    return Err("Oynayan HDR film bu modda gösterilemez; önce filmi kapatın.".into());
                }
            }
            // A person changing the display sets a film's match aside: what
            // they chose is what goes on the wire, for as long as the trial
            // runs; when it ends the film is matched again (`rematch`).
            if let Some(content) = state.content.take() {
                state.suspended = Some((content.film, content.output.cadence));
            }
            // A second change during a trial is measured against the setting
            // that was kept, not against the one still on trial.
            let previous = state.kept.clone();
            let mut setting = state
                .trial
                .as_ref()
                .map(|trial| trial.journal.setting.clone())
                .unwrap_or_else(|| previous.clone());
            setting.edid_sha256 = offer.edid_sha256.clone();
            setting.resolution = resolution;
            match colour {
                Some(chosen) => {
                    setting.colours.insert(mode.timing_key, chosen);
                }
                None => {
                    setting.colours.remove(&mode.timing_key);
                }
            }
            let journal = Journal {
                id: fresh_id(),
                identity: identity.clone(),
                setting: setting.clone(),
                previous,
            };
            write_atomic(
                &self.paths.trial,
                &serde_json::to_string(&journal).map_err(|error| error.to_string())?,
            )
            .map_err(|error| format!("Deneme kaydedilemedi, ayar gönderilmedi: {error}"))?;
            if let Some(replaced) = state.trial.take() {
                eprintln!(
                    "mediaboxd-rs: output trial {} replaced by {}",
                    replaced.journal.id, journal.id
                );
            }
            let id = journal.id;
            state.going_back = None;
            state.trial = Some(Trial {
                journal,
                deadline: Instant::now() + Duration::from_secs(OUTPUT_TRIAL_SECONDS.into()),
                applied: false,
            });
            events.push(OutputEvent::Apply {
                identity,
                setting,
                trial: Some(id),
                trial_seconds: Some(OUTPUT_TRIAL_SECONDS),
                content: false,
                as_of: mediabox_core::timeline::now_ns(),
            });
            (id, events)
        };
        self.send(events);
        let this = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(OUTPUT_TRIAL_SECONDS.into())).await;
            this.end_trial(id, true, "onay gelmedi");
        });
        Ok(self.status())
    }

    /// Keep trial `id`: write it down, and use it from now on.
    ///
    /// Only the trial running now, only once the owner has reported it
    /// committed, and only while the sink is the one it was made for. A write
    /// that fails is reported and keeps nothing: the trial runs on and is
    /// taken back when its time is up.
    pub fn keep(&self, id: u64) -> Result<OutputStatus, String> {
        let events = {
            let mut state = self.state();
            let mut events = self.follow(&mut state);
            let Some(trial) = state.trial.as_ref() else {
                return Err("Onay bekleyen bir ayar yok.".into());
            };
            if trial.journal.id != id {
                return Err("Bu deneme artık geçerli değil; onaylanmadı.".into());
            }
            if Some(&trial.journal.identity) != state.identity.as_ref() {
                return Err("Ekran değişti; deneme onaylanamaz.".into());
            }
            if !trial.applied {
                return Err("Ayar ekrana henüz uygulanmadı; onaylanamaz.".into());
            }
            let setting = trial.journal.setting.clone();
            let identity = trial.journal.identity.clone();
            write_atomic(&self.paths.setting, &setting.to_stored())
                .map_err(|error| format!("Ayar kaydedilemedi: {error}"))?;
            // Written down: from here the journal only says what the file
            // already does, and a restart that finds it treats it as kept.
            let _ = std::fs::remove_file(&self.paths.trial);
            state.trial = None;
            state.stored = Some(StoredSetting::Current(setting.clone()));
            state.kept = setting.clone();
            state.error = None;
            self.write_plan(&mut state);
            // The film playing is matched again, from the setting kept.
            events.extend(self.rematch(&mut state, &identity, (setting, true)));
            events.push(OutputEvent::Kept { trial: id });
            events
        };
        self.send(events);
        Ok(self.status())
    }

    /// Take trial `id` back now.
    pub fn revert(&self, id: u64) -> Result<OutputStatus, String> {
        if !self.end_trial(id, false, "geri alındı") {
            return Err("Bu deneme artık geçerli değil.".into());
        }
        Ok(self.status())
    }

    /// The display is changing hands. A trial belongs to the owner it was
    /// sent to; the next one starts from the kept setting.
    pub fn owner_changing(&self) {
        let events = {
            let mut state = self.state();
            state.applied = None;
            state.content = None;
            state.away = None;
            state.suspended = None;
            state.going_back = None;
            match state.trial.take() {
                Some(trial) => self.taken_back(&mut state, trial, false, "ekran başka bir uygulamaya geçti"),
                None => Vec::new(),
            }
        };
        self.send(events);
    }

    /// What the owner committed, or could not.
    ///
    /// Taken only for the output and sink the observer sees now, and -- when
    /// it names a mode -- only for a mode of the offer. A commit that is not
    /// the trial running means the owner is not running the trial (it
    /// restarted, and put the kept setting back): the trial is over.
    pub fn owner_report(&self, report: OwnerReport) -> Result<OutputStatus, String> {
        let events = {
            let mut state = self.state();
            let mut events = self.follow(&mut state);
            let identity = match &report {
                OwnerReport::Applied(applied) => &applied.identity,
                OwnerReport::Failed { identity, .. }
                | OwnerReport::FilmShown { identity, .. }
                | OwnerReport::FilmMode { identity, .. }
                | OwnerReport::FilmRefused { identity, .. } => identity,
            };
            if Some(identity) != state.identity.as_ref() {
                return Err(format!(
                    "rapor {} için; gözlemci {} görüyor",
                    describe(Some(identity)),
                    describe(state.identity.as_ref())
                ));
            }
            let offer = state.snapshot.as_ref().and_then(|snapshot| snapshot.offer.clone());
            match report {
                OwnerReport::Applied(applied) => {
                    if let Some(offer) = &offer
                        && offer.mode_by_key(applied.timing_key).is_none()
                    {
                        return Err(format!("{} bu ekranın mod listesinde yok", applied.label));
                    }
                    let running = state.trial.as_ref().map(|trial| trial.journal.id);
                    match (running, applied.trial) {
                        (Some(running), Some(reported)) if running == reported => {
                            let target = offer.as_ref().and_then(|offer| {
                                offer.select(&state.trial.as_ref()?.journal.setting)
                            });
                            let matches = target.is_some_and(|target| {
                                target.timing_key == applied.timing_key
                                    && (applied.colour.is_none()
                                        || applied.colour == target.sdr
                                        || applied.colour == target.hdr)
                            });
                            if matches {
                                if let Some(trial) = state.trial.as_mut() {
                                    trial.applied = true;
                                }
                            } else if let Some(trial) = state.trial.take() {
                                events.extend(self.taken_back(
                                    &mut state,
                                    trial,
                                    false,
                                    "ekrana istenenden başka bir ayar uygulandı",
                                ));
                            }
                        }
                        // About an earlier trial, overtaken by this one on the
                        // way: it says nothing about the one running.
                        (Some(_), Some(_)) => {}
                        (Some(_), None) => {
                            if let Some(trial) = state.trial.take() {
                                events.extend(self.taken_back(
                                    &mut state,
                                    trial,
                                    false,
                                    "ekranın sahibi denemeyi sürdürmedi",
                                ));
                            }
                        }
                        (None, _) => {}
                    }
                    if applied.trial.is_none()
                        && let Some(content) = state.content.as_mut()
                        && content.identity == applied.identity
                        && content.target_key == Some(applied.timing_key)
                    {
                        content.output.applied = true;
                    }
                    // Back: the kept mode, and no film's colours on it. What
                    // the owner stays on after a refusal is reported too.
                    if applied.trial.is_none()
                        && !applied.hdr
                        && state.going_back.is_some()
                        && offer.as_ref().and_then(|offer| offer.select(&state.kept)).map(|kept| kept.timing_key)
                            == Some(applied.timing_key)
                    {
                        state.going_back = None;
                    }
                    // On the wire since before this daemon: the film's sound
                    // was opened on it, and is not to be opened again.
                    let was_there = std::mem::take(&mut state.adopted)
                        && state.content.as_ref().is_none_or(|content| content.target_key == Some(applied.timing_key));
                    if !was_there && wire_changed(state.applied.as_ref(), &applied) {
                        state.mode_generation += 1;
                        let reason = match applied.trial {
                            Some(_) => ModeReason::Trial,
                            None if state.content.as_ref().is_some_and(|content| content.target_key == Some(applied.timing_key)) => ModeReason::Content,
                            None => ModeReason::Other,
                        };
                        let change = ModeApplied {
                            generation: state.mode_generation,
                            connector: applied.identity.connector.clone(),
                            previous: state.applied.as_ref().map(|before| before.label.clone()),
                            current: applied.label.clone(),
                            reason,
                        };
                        eprintln!(
                            "mediaboxd-rs: output mode {} -> {} on {} ({}), generation {}",
                            change.previous.as_deref().unwrap_or("?"),
                            change.current,
                            change.connector,
                            reason.name(),
                            change.generation
                        );
                        mediabox_core::timeline!(
                            "mode-applied",
                            "gen={} label={} reason={}",
                            change.generation,
                            change.current,
                            reason.name()
                        );
                        self.modes.send_replace(Some(change));
                    }
                    state.applied = Some(applied);
                }
                OwnerReport::FilmShown { matching, .. } => {
                    state.film_shown = state.film_shown.max(matching);
                }
                OwnerReport::FilmMode { asked, timing_key, .. } => {
                    // Its match is this one from here on: what the owner says
                    // is applied, what is in force, what the film's end takes
                    // back. Of a match made since, or one there already, it
                    // says nothing.
                    if let Some(content) = state.content.as_mut()
                        && content.output.asked == asked
                        && content.target_key != Some(timing_key)
                        && let Some(found) = content.output.modes.iter().find(|mode| mode.timing_key == timing_key).cloned()
                    {
                        eprintln!(
                            "mediaboxd-rs: film {}: the driver does not take its frame at {}; {} ({}) instead",
                            content.film,
                            content.target_key.map(|key| key.timing().label()).unwrap_or_default(),
                            found.label,
                            found.fit.label()
                        );
                        content.output.setting.resolution = ResolutionChoice::Timing { key: timing_key };
                        content.output.matched = Some(found);
                        content.output.applied = false;
                        content.target_key = Some(timing_key);
                        content.failed = None;
                    }
                }
                // Of a film before this one's it is not said of this one. It is
                // the film that is refused, not a setting.
                OwnerReport::FilmRefused { asked, why, .. } => {
                    if let Some(content) = state.content.as_mut()
                        && !content.output.modes.is_empty()
                        && content.output.asked == asked
                    {
                        eprintln!("mediaboxd-rs: film {}: {why}", content.film);
                        content.refused = Some(why);
                    }
                }
                OwnerReport::Failed { trial, error, identity } => {
                    eprintln!("mediaboxd-rs: the display's owner could not apply a setting: {error}");
                    // Not a trial's: the film's match, if one waits for it.
                    if trial.is_none()
                        && let Some(content) = state.content.as_mut()
                        && !content.output.applied
                    {
                        content.failed = Some(error.clone());
                    }
                    // Nobody's but the kept setting's, or a film's colours not
                    // coming off: asked for again (`go_back_again`).
                    if state.hdr_only && trial.is_none() && state.trial.is_none() && state.content.is_none() {
                        let back = state.going_back.get_or_insert_with(|| GoingBack::to(identity));
                        if back.tries == 0 && back.due.is_none() {
                            back.due = Some(Instant::now() + GoingBack::AGAIN[0]);
                        }
                    }
                    state.error = Some(if state.hdr_only && !mediabox_core::kernel_refused(&error) {
                        format!("Bu görüntü ayarı kurulamadı: {error}")
                    } else {
                        format!("Çekirdek bu ayarı kabul etmedi: {error}")
                    });
                    if let (Some(running), Some(failed)) =
                        (state.trial.as_ref().map(|trial| trial.journal.id), trial)
                        && running == failed
                        && let Some(trial) = state.trial.take()
                    {
                        events.extend(self.taken_back(&mut state, trial, false, "uygulanamadı"));
                    }
                }
            }
            events.push(OutputEvent::Changed);
            events
        };
        self.send(events);
        Ok(self.status())
    }

    /// End trial `id` if it is still the one running.
    fn end_trial(&self, id: u64, timed_out: bool, reason: &str) -> bool {
        let events = {
            let mut state = self.state();
            match state.trial.as_ref() {
                Some(trial) if trial.journal.id == id => {}
                _ => return false,
            }
            let trial = state.trial.take().expect("checked above");
            self.taken_back(&mut state, trial, timed_out, reason)
        };
        self.send(events);
        true
    }

    /// A trial that ends without being kept: the journal goes, and the owner
    /// is told to put the earlier setting back -- on the sink the trial was
    /// for, and no other. With a film playing, the earlier setting is the
    /// film's match, sent at once: one mode change back, not the kept mode
    /// and then the film's.
    fn taken_back(&self, state: &mut State, trial: Trial, timed_out: bool, reason: &str) -> Vec<OutputEvent> {
        let _ = std::fs::remove_file(&self.paths.trial);
        eprintln!(
            "mediaboxd-rs: output trial {} taken back: {reason}",
            trial.journal.id
        );
        let wire = (trial.journal.setting.clone(), trial.applied);
        let mut events = self.rematch(state, &trial.journal.identity, wire);
        if events.is_empty() {
            events.push(OutputEvent::Apply {
                identity: trial.journal.identity,
                setting: trial.journal.previous,
                trial: None,
                trial_seconds: None,
                content: false,
                as_of: mediabox_core::timeline::now_ns(),
            });
        }
        events.push(OutputEvent::Reverted {
            trial: trial.journal.id,
            timed_out,
            reason: Some(reason.to_string()),
        });
        events
    }

    /// The trial is over: the film it set aside (`State::suspended`), if one
    /// is still playing on this sink, matched again -- once, by the same
    /// rule as at its start, against `wire` (the trial's setting, and
    /// whether its owner had reported it). Its events; none when there is
    /// no film to match.
    fn rematch(&self, state: &mut State, identity: &DisplayIdentity, wire: (OutputSetting, bool)) -> Vec<OutputEvent> {
        let Some((film, cadence)) = state.suspended.take() else {
            return Vec::new();
        };
        if Some(identity) != state.identity.as_ref() {
            return Vec::new();
        }
        match self.match_film(state, film, cadence, Some(wire)) {
            Ok((output, events)) => {
                eprintln!("mediaboxd-rs: film {film}: the display trial ended; matched again");
                if !output.applied {
                    state.rematched = Some((film, state.requests));
                }
                events
            }
            Err(why) => {
                eprintln!("mediaboxd-rs: film {film}: not matched again after the trial: {why}");
                Vec::new()
            }
        }
    }

    /// The match `rematch` sent for film `film` after a trial, once: its
    /// number, for the film's follower to wait for it and open the sound
    /// again (`daemon::settle_rematch`).
    pub fn take_rematch(&self, film: u64) -> Option<u64> {
        let mut state = self.state();
        match state.rematched {
            Some((rematched, request)) if rematched == film => {
                state.rematched = None;
                Some(request)
            }
            _ => None,
        }
    }
}

/// The kernel's mode list for the sink in `snapshot`, as the timings a legacy
/// record is migrated against.
fn kernel_timings(snapshot: Option<&Snapshot>) -> Vec<ModeTiming> {
    match snapshot.map(|snapshot| &snapshot.kernel_modes) {
        Some(KernelModes::Known { keys, .. }) => keys
            .iter()
            .filter_map(|key| TimingKey::parse(key))
            .map(|key| key.timing())
            .collect(),
        _ => Vec::new(),
    }
}

fn describe(identity: Option<&DisplayIdentity>) -> String {
    match identity {
        Some(identity) => format!(
            "{} {}",
            identity.connector,
            &identity.edid_sha256[..identity.edid_sha256.len().min(12)]
        ),
        None => "ekran yok".into(),
    }
}

/// A trial id no earlier run of this daemon can have used. Fifty-three bits,
/// so a web page reading it as a JavaScript number reads it exactly.
fn fresh_id() -> u64 {
    let mut bytes = [0u8; 8];
    // SAFETY: eight bytes into a live buffer of eight.
    let got = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
    if got != bytes.len() as isize {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        return (now.as_nanos() as u64 ^ u64::from(std::process::id())) >> 11;
    }
    (u64::from_ne_bytes(bytes) >> 11).max(1)
}

/// Written beside, flushed, and renamed over, so a reader never sees half a
/// file and a power cut leaves the old one or the new one.
pub(crate) fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    let parent = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let partial = path.with_extension("partial");
    let mut file = std::fs::File::create(&partial).map_err(|error| error.to_string())?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|error| error.to_string())?;
    std::fs::rename(&partial, path).map_err(|error| error.to_string())?;
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mediabox_core::{
        ColorFormat, DisplayGeneration, Observed, OutputOffer, Route, StoredSetting,
    };
    use mediabox_platform::observer::{Material, Reason};
    use mediabox_platform::video::Timing;

    /// Sony KD-65XE9005, the 600 MHz input: the EDID HDMI-A-2 on the Plus
    /// published on 2026-09-24.
    const SONY: &str = "\
00ffffffffffff004dd903f901010101011b0103809051780a0dc9a05747982712484c2108008180a9c0714f\
b300010101010101010108e80030f2705a80b0588a009f295300001e023a801871382d40582c45009f295300\
001e000000fc00534f4e5920545620202a30300a000000fd00173e0e883c000a2020202020200171020359f0\
5b61605d5e5f621f101405130420223c3e12160307111502060165662c0d7f071507503d07bc570400830f00\
006e030c003000b83c2f00800102030467d85dc401788001e200cbe305ff01e50f03000006e3060d01011d00\
7251d01e206e2855009f295300001e00000000000000000000000000000000000000006b";
    /// The same set's 300 MHz input: another sink.
    const SONY_300: &str = "\
00ffffffffffff004dd903f301010101011a0103809051780a0dc9a05747982712484c2108008180a9c0714f\
b3000101010101010101023a801871382d40582c45009f295300001e011d007251d01e206e2855009f295300\
001e000000fc00534f4e5920545620202a30300a000000fd00303e0e461e000a20202020202001d302034df0\
575d5e5f621f101405130420223c3e1216030711150206012c0d7f071507503d07bc570600830f00006e030c\
004000b83c2f008001020304e200f9e305ff01e50e60616566e3060d01011d8018711c1620582c25009f2953\
00009e0000000000000000000000000000000000000000000000000000000000000000d7";

    fn bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
            .collect()
    }

    /// The Sony with its serial moved +1 in one byte and -1 in the next: every
    /// block checksum is the same, the EDID is not.
    fn sony_twin() -> Vec<u8> {
        let mut twin = bytes(SONY);
        twin[12] = twin[12].wrapping_add(1);
        twin[13] = twin[13].wrapping_sub(1);
        twin
    }

    fn kernel() -> Vec<Timing> {
        vec![
            Timing::new(3840, 2160, 594_000, 4400, 2250, false, true),
            // 50 Hz, as the Plus's kernel lists it for this set.
            Timing::new(3840, 2160, 594_000, 5280, 2250, false, false),
            Timing::new(3840, 2160, 297_000, 4400, 2250, false, false),
            Timing::new(3840, 2160, 297_000, 5500, 2250, false, false),
            Timing::new(3840, 2160, 296_703, 5500, 2250, false, false),
            Timing::new(1920, 1080, 148_500, 2200, 1125, false, false),
            Timing::new(1920, 1080, 74_250, 2200, 1125, true, false),
        ]
    }

    struct Rig {
        dir: tempfile::TempDir,
        recovered: Arc<std::sync::atomic::AtomicU32>,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                dir: tempfile::TempDir::new().unwrap(),
                recovered: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            }
        }

        fn paths(&self) -> Paths {
            Paths {
                setting: self.dir.path().join("output.json"),
                trial: self.dir.path().join("output-trial.json"),
                plan: self.dir.path().join("output-plan"),
                observer: self.dir.path().join("observer"),
                matching: self.dir.path().join("output-content-matching"),
                display_sync: self.dir.path().join("output-display-sync"),
            }
        }

        fn output(&self) -> Arc<Output> {
            let recovered = Arc::clone(&self.recovered);
            Output::new(self.paths(), move || {
                recovered.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        }

        /// The observer publishes generation `seq`: `edid` on HDMI-A-2, or
        /// nothing connected.
        fn observe(&self, seq: u64, edid: Option<&[u8]>) -> Option<OutputOffer> {
            self.observe_from(seq, edid, &mediabox_platform::video::RK3588_HDMI)
        }

        fn observe_from(&self, seq: u64, edid: Option<&[u8]>, source: &mediabox_platform::video::SourceCaps) -> Option<OutputOffer> {
            let offer = edid.and_then(|edid| {
                mediabox_platform::output::offer(
                    &kernel(),
                    edid,
                    "HDMI-A-2",
                    None,
                    source,
                )
            });
            let report = edid.map(mediabox_platform::edid::EdidReport::of);
            let keys: Vec<String> = kernel().iter().map(|timing| timing.key().to_string()).collect();
            let snapshot = Snapshot {
                schema: observer::SCHEMA,
                generation: DisplayGeneration { boot_id: "b0071d".into(), seq },
                material_digest: format!("{seq}"),
                reason: Reason::Periodic,
                boottime_ns: observer::boottime_ns(),
                realtime_ms: 0,
                material: Material {
                    connector: edid.map(|_| "HDMI-A-2".into()),
                    connected: edid.map(|_| true),
                    edid_sha256: report.as_ref().and_then(|r| r.sha256.clone()).map(|id| id.0),
                    transmitter: Some("fdea0000.hdmi".into()),
                    source_profile: "rk3588-vendor61-dw-hdmi-qp@2".into(),
                    ..Default::default()
                },
                primary_minor: Some(0),
                physical_address: None,
                edid_status: report.as_ref().map(|r| r.status),
                edid_legacy_checkvalue: report.as_ref().map(|r| r.legacy_checkvalue.clone()),
                source_profile: "rk3588-vendor61-dw-hdmi-qp@2 (matched)".into(),
                topology_evidence: Vec::new(),
                audio: Route::default(),
                cec: Route::default(),
                current_mode: Observed::Known("3840x2160p60".into()),
                bus_format: Observed::Known("RGB888_1X24".into()),
                phy_clock_khz: Observed::Unknown("not measured here".into()),
                debugfs: mediabox_platform::debugfs::Debugfs::Unknown { reason: "test".into() },
                kernel_modes: KernelModes::Known {
                    count: keys.len(),
                    fingerprint: "f".into(),
                    preferred: None,
                    keys,
                },
                offer: offer.clone(),
                drm_master: Observed::Unknown("test".into()),
                warnings: Vec::new(),
            };
            std::fs::create_dir_all(self.paths().observer).unwrap();
            std::fs::write(
                self.paths().observer.join("snapshot.json"),
                serde_json::to_string(&snapshot).unwrap(),
            )
            .unwrap();
            offer
        }

        fn stored(&self) -> Option<StoredSetting> {
            StoredSetting::parse(&std::fs::read_to_string(self.paths().setting).ok()?)
        }

        fn plan(&self) -> Option<String> {
            std::fs::read_to_string(self.paths().plan).ok()
        }
    }

    fn identity(offer: &OutputOffer) -> DisplayIdentity {
        DisplayIdentity {
            connector: offer.connector.clone(),
            edid_sha256: offer.edid_sha256.clone(),
        }
    }

    fn thirty(offer: &OutputOffer) -> ResolutionChoice {
        offer.mode("3840x2160p30").unwrap().choice()
    }

    /// What the owner reports once it has put `setting` on the wire.
    fn applied(offer: &OutputOffer, setting: &OutputSetting, trial: Option<u64>) -> OwnerReport {
        let selected = offer.select(setting).unwrap();
        OwnerReport::Applied(AppliedOutput {
            identity: identity(offer),
            trial,
            timing_key: selected.timing_key,
            label: selected.label,
            colour: selected.sdr,
            hdr: false,
            hdr_metadata: Vec::new(),
            sink_relinks: false,
        })
    }

    /// Try `thirty` and have the owner commit it.
    fn applied_trial(output: &Arc<Output>, offer: &OutputOffer) -> u64 {
        let status = output.try_setting(thirty(offer), None, true).unwrap();
        let trial = status.trial.unwrap();
        output
            .owner_report(applied(offer, &trial.setting, Some(trial.id)))
            .unwrap();
        trial.id
    }

    #[tokio::test]
    async fn a_trial_is_journalled_not_kept_and_is_kept_only_once_applied() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let mut events = output.subscribe();
        let status = output.try_setting(thirty(&offer), None, true).expect("a mode it lists");
        let trial = status.trial.clone().unwrap();
        assert!(!trial.applied);
        assert_eq!(status.setting.resolution, ResolutionChoice::Auto, "kept is still Auto");
        loop {
            if let OutputEvent::Apply { identity: to, setting, trial: id, trial_seconds, .. } =
                events.recv().await.unwrap()
            {
                assert_eq!(to, identity(&offer));
                assert_eq!(setting.resolution, thirty(&offer));
                assert_eq!(id, Some(trial.id));
                assert_eq!(trial_seconds, Some(OUTPUT_TRIAL_SECONDS));
                break;
            }
        }
        // Journalled before it was sent; not written down.
        assert!(rig.paths().trial.exists());
        assert_ne!(rig.stored(), Some(StoredSetting::Current(trial.setting.clone())));
        // Not applied yet: not keepable.
        assert!(output.keep(trial.id).unwrap_err().contains("uygulanmadı"));
        output.owner_report(applied(&offer, &trial.setting, Some(trial.id))).unwrap();
        assert!(output.status().trial.unwrap().applied);
        output.keep(trial.id).expect("applied, the same sink, the running trial");
        assert_eq!(rig.stored(), Some(StoredSetting::Current(trial.setting.clone())));
        assert!(!rig.paths().trial.exists(), "the journal goes once it is written down");
        assert!(rig.plan().unwrap().contains("kodi_screenmode=0384002160030.00000pstd"));
    }

    /// The next `Apply` on the event stream.
    async fn next_apply(events: &mut broadcast::Receiver<OutputEvent>) -> (OutputSetting, Option<u64>, bool) {
        loop {
            if let OutputEvent::Apply { setting, trial, content, .. } = events.recv().await.unwrap() {
                return (setting, trial, content);
            }
        }
    }

    #[tokio::test]
    async fn a_film_moves_the_refresh_for_its_length_and_puts_it_back() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let mut events = output.subscribe();
        let film = Cadence::from_fps(23.976).unwrap();
        let chosen = output.content_start(7, film).unwrap();
        let matched = chosen.matched.clone().unwrap();
        assert_eq!(matched.label, "3840x2160p23.976");
        assert!(!chosen.applied, "not on the wire until the owner says so");
        let (setting, trial, content) = next_apply(&mut events).await;
        assert_eq!(setting.resolution, ResolutionChoice::Timing { key: matched.timing_key });
        assert_eq!((trial, content), (None, true));
        assert_eq!(rig.stored(), None, "nothing is written down for a film");
        // The owner commits it.
        output.owner_report(applied(&offer, &setting, None)).unwrap();
        assert!(output.content_applied(7));
        let status = output.status();
        assert_eq!(status.selected.unwrap().label, "3840x2160p23.976");
        assert_eq!(status.setting.resolution, ResolutionChoice::Auto, "the kept setting is untouched");
        assert!(status.content.is_some());
        // Another film's end is not this one's.
        output.content_end(6);
        assert!(output.status().content.is_some());
        output.content_end(7);
        let (setting, trial, content) = next_apply(&mut events).await;
        assert_eq!(setting.resolution, ResolutionChoice::Auto);
        assert_eq!((trial, content), (None, false));
        let status = output.status();
        assert!(status.content.is_none());
        assert_eq!(status.selected.unwrap().label, "3840x2160p60");
    }

    /// Each film match is its own request: asked again for the same mode
    /// while the owner still commits it, it is not on the wire yet; the
    /// owner's report of a mode asked for before is not this one's; and a
    /// commit the owner could not do is said, not waited out. Before, the
    /// same mode asked twice was taken as on the wire at once -- a live
    /// channel let go in the middle of the commit (FAZ 2F).
    #[tokio::test]
    async fn a_match_is_applied_only_by_the_owners_report_of_it() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let mut events = output.subscribe();
        let thirty = Cadence::from_fps(30.0).unwrap();
        let (_, first) = output.content_start_request(1, thirty).unwrap();
        let (thirty_hz, _, _) = next_apply(&mut events).await;
        // The same film (a zap), the same rate, before the owner said a word.
        let (again, second) = output.content_start_request(1, thirty).unwrap();
        assert_ne!(first, second);
        assert!(!again.applied, "asked for, not on the wire");
        assert_eq!(output.content_progress(first), ContentProgress::Superseded);
        assert_eq!(output.content_progress(second), ContentProgress::Pending);
        output.owner_report(applied(&offer, &thirty_hz, None)).unwrap();
        assert_eq!(output.content_progress(second), ContentProgress::Applied);
        // Another rate, then the owner's late word on the one before it.
        let (_, third) = output.content_start_request(1, Cadence::from_fps(50.0).unwrap()).unwrap();
        let (fifty_hz, _, _) = next_apply(&mut events).await;
        output.owner_report(applied(&offer, &thirty_hz, None)).unwrap();
        assert_eq!(output.content_progress(third), ContentProgress::Pending, "a report of the mode before");
        // The owner could not commit it.
        output
            .owner_report(OwnerReport::Failed { identity: offer_identity(&offer), trial: None, error: "commit: EINVAL".into() })
            .unwrap();
        assert_eq!(output.content_progress(third), ContentProgress::Failed("commit: EINVAL".into()));
        let _ = fifty_hz;
    }

    /// `future`, or the test fails saying which step did not come.
    async fn within<T>(future: impl std::future::Future<Output = T>, what: &str) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(5), future).await.unwrap_or_else(|_| panic!("{what}: not within 5 s"))
    }

    /// A live channel's opening on the real `Output`, its player and its
    /// receiver scripted: what the owner reports is the only thing that moves
    /// a match on.
    struct OnOutput {
        output: Arc<Output>,
        epoch: u64,
        newest: Arc<std::sync::atomic::AtomicU64>,
        fps: f64,
        opened: std::sync::Mutex<Vec<String>>,
        given_up: std::sync::Mutex<Vec<String>>,
    }

    impl crate::live_gate::GateIo for OnOutput {
        fn current(&self) -> bool {
            self.newest.load(std::sync::atomic::Ordering::SeqCst) == self.epoch
        }
        fn stream_rate(&self) -> Option<f64> {
            Some(self.fps)
        }
        fn has_picture(&self) -> Option<bool> {
            Some(true)
        }
        async fn player_gate(&self) -> Option<serde_json::Value> {
            None
        }
        fn start_mode(&self, cadence: Cadence) -> Result<(bool, u64), String> {
            self.output.content_start_request(1, cadence).map(|(chosen, request)| (chosen.applied, request))
        }
        fn mode_progress(&self, request: u64) -> ContentProgress {
            self.output.content_progress(request)
        }
        fn mode_changed(&self) {}
        fn sound_current(&self) -> bool {
            true
        }
        async fn reload_sound(&self) -> Result<(), String> {
            Ok(())
        }
        async fn open(&self, outcome: &str) -> Result<(), String> {
            self.opened.lock().unwrap().push(outcome.to_string());
            Ok(())
        }
        fn matched(&self, _: Cadence) {}
        async fn give_up(&self, code: &str) -> bool {
            self.given_up.lock().unwrap().push(code.to_string());
            true
        }
    }

    /// The owner's late report of a match a newer channel has replaced, on
    /// the real parts and in a fixed order: channel 1 asks for 30 Hz, channel
    /// 2 for 60 Hz before the owner has said a word, the owner then reports
    /// 30 Hz and only after it 50 Hz. Channel 1 ends stale and is never let
    /// go; the report of 30 Hz is not taken for channel 2's 50 Hz, which goes
    /// only on its own report. Then a channel whose match is failed by the
    /// owner, and the channel after it.
    #[tokio::test]
    async fn a_late_report_of_a_replaced_match_lets_nothing_go() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let mut events = output.subscribe();
        let newest = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let channel = |epoch: u64, fps: f64| OnOutput {
            output: Arc::clone(&output),
            epoch,
            newest: Arc::clone(&newest),
            fps,
            opened: std::sync::Mutex::new(Vec::new()),
            given_up: std::sync::Mutex::new(Vec::new()),
        };
        let (one, two) = (channel(1, 30.0), channel(2, 60.0));
        let first = crate::live_gate::open_channel(&one);
        let script = async {
            let (thirty, _, _) = within(next_apply(&mut events), "30 Hz asked").await;
            // The zap: channel 2 is the newest, and asks for its own.
            newest.store(2, std::sync::atomic::Ordering::SeqCst);
            let second = crate::live_gate::open_channel(&two);
            let owner = async {
                // Channel 2's request is in before the owner's word on 1's.
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                output.owner_report(applied(&offer, &thirty, None)).unwrap();
                let (sixty, _, _) = within(next_apply(&mut events), "60 Hz asked").await;
                // Several polls of channel 2's wait on the late report.
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                assert!(two.opened.lock().unwrap().is_empty(), "the report of 30 Hz let 60 Hz go");
                output.owner_report(applied(&offer, &sixty, None)).unwrap();
            };
            let (end, ()) = tokio::join!(within(second, "channel 2"), owner);
            end
        };
        let (first, second) = tokio::join!(within(first, "channel 1"), script);
        assert_eq!(first, crate::live_gate::End::Stale("mode"));
        assert!(one.opened.lock().unwrap().is_empty() && one.given_up.lock().unwrap().is_empty());
        assert_eq!(second, crate::live_gate::End::Opened("matched".into()));
        assert_eq!(*two.opened.lock().unwrap(), ["matched"]);
        // Channel 3 at 30 Hz, failed by the owner; channel 4 at 30 Hz after it.
        newest.store(3, std::sync::atomic::Ordering::SeqCst);
        let three = channel(3, 30.0);
        let owner = async {
            let _ = within(next_apply(&mut events), "channel 3 asked").await;
            output
                .owner_report(OwnerReport::Failed { identity: offer_identity(&offer), trial: None, error: "commit: EINVAL".into() })
                .unwrap();
        };
        let (end, ()) = tokio::join!(within(crate::live_gate::open_channel(&three), "channel 3"), owner);
        assert_eq!(end, crate::live_gate::End::Failed("mode-failed".into()));
        assert!(three.opened.lock().unwrap().is_empty());
        newest.store(4, std::sync::atomic::Ordering::SeqCst);
        let four = channel(4, 30.0);
        let owner = async {
            let (thirty, _, _) = within(next_apply(&mut events), "channel 4 asked: the rate failed before is sent again").await;
            output.owner_report(applied(&offer, &thirty, None)).unwrap();
        };
        let (end, ()) = tokio::join!(within(crate::live_gate::open_channel(&four), "channel 4"), owner);
        assert_eq!(end, crate::live_gate::End::Opened("matched".into()), "the channel after a failure");
    }

    fn offer_identity(offer: &OutputOffer) -> DisplayIdentity {
        DisplayIdentity { connector: offer.connector.clone(), edid_sha256: offer.edid_sha256.clone() }
    }

    #[tokio::test]
    async fn a_channel_change_keeps_the_mode_and_is_applied_at_once() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let mut events = output.subscribe();
        let rate = Cadence::from_fps(23.976).unwrap();
        output.content_start(1, rate).unwrap();
        let (setting, _, _) = tokio::time::timeout(std::time::Duration::from_secs(3), next_apply(&mut events)).await.expect("first apply");
        output.owner_report(applied(&offer, &setting, None)).unwrap();
        // The next channel: the first one ends after handing over.
        output.content_handover();
        output.content_end(1);
        let chosen = output.content_start(2, rate).unwrap();
        assert!(chosen.applied, "the mode is on the wire already: nothing to wait for");
        assert!(output.content_applied(2));
        // Nothing was sent between the two: no mode change, no re-lock.
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event, OutputEvent::Apply { .. }), "{event:?}");
        }
        // A handover that nothing followed puts the kept mode back.
        output.content_handover();
        output.content_handover_failed();
        let (setting, _, content) = tokio::time::timeout(std::time::Duration::from_secs(3), next_apply(&mut events)).await.expect("apply after a failed handover");
        assert_eq!(setting.resolution, ResolutionChoice::Auto);
        assert!(!content);
    }

    #[tokio::test]
    async fn matching_can_be_turned_off_and_on_during_a_film() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let mut events = output.subscribe();
        output.content_start(1, Cadence::from_fps(24.0).unwrap()).unwrap();
        let (setting, _, _) = next_apply(&mut events).await;
        assert_eq!(offer.select(&setting).unwrap().label, "3840x2160p24");
        // Off: the kept mode goes back at once, and the choice outlives the
        // daemon.
        let status = output.set_matching(false).unwrap();
        assert!(!status.content_matching);
        let (setting, _, content) = next_apply(&mut events).await;
        assert_eq!(setting.resolution, ResolutionChoice::Auto);
        assert!(!content);
        assert!(!rig.output().status().content_matching);
        // The next film is not matched. The kept mode going back is on its
        // way, not on the wire, until the owner says so.
        let (chosen, request) = output.content_start_request(2, Cadence::from_fps(23.976).unwrap()).unwrap();
        assert_eq!(chosen.setting.resolution, ResolutionChoice::Auto);
        assert!(!chosen.applied);
        assert_eq!(output.content_progress(request), ContentProgress::Pending);
        output.owner_report(applied(&offer, &setting, None)).unwrap();
        assert_eq!(output.content_progress(request), ContentProgress::Applied);
        // On again: the film playing is matched.
        output.set_matching(true).unwrap();
        let (setting, _, content) = next_apply(&mut events).await;
        assert_eq!(offer.select(&setting).unwrap().label, "3840x2160p23.976");
        assert!(content);
    }

    /// What the film playing refuses is not kept: not in force, not on the
    /// disk, and the answer is the refusal.
    #[tokio::test]
    async fn a_matching_that_is_refused_is_not_kept() {
        let rig = Rig::new();
        rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        output.content_start(7, Cadence::from_fps(24.0).unwrap()).unwrap();
        assert!(output.status().content_matching);
        // The display's offer is not read: there is nothing to match against.
        output.state().snapshot.as_mut().unwrap().offer = None;
        assert!(output.set_matching(false).is_err());
        assert!(output.status().content_matching);
        assert_eq!(std::fs::read_to_string(&output.paths.matching).unwrap().trim(), "on");
    }

    #[tokio::test]
    async fn display_sync_is_off_until_turned_on_and_stays_apart_from_matching() {
        let rig = Rig::new();
        rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        // Off, as Kodi's is on this box; matching keeps its own default.
        assert!(!output.display_sync());
        assert!(output.status().content_matching);
        let status = output.set_display_sync(true).unwrap();
        assert!(status.display_sync);
        assert!(status.content_matching, "the refresh setting is not this one");
        // Kept across a restart of the daemon.
        assert!(rig.output().display_sync());
        output.set_display_sync(false).unwrap();
        assert!(!rig.output().display_sync());
    }

    /// A film's modes as an event named them, and their number.
    type Named = (u64, Vec<TimingKey>);

    /// Every event so far that puts something on the wire or names a film's
    /// modes: `None` for the latter.
    fn asked_for(events: &mut broadcast::Receiver<OutputEvent>) -> (Vec<Option<OutputSetting>>, Option<Named>) {
        let (mut seen, mut modes) = (Vec::new(), None);
        while let Ok(event) = events.try_recv() {
            match event {
                OutputEvent::Apply { setting, .. } => seen.push(Some(setting)),
                OutputEvent::FilmModes { asked, modes: now, .. } => {
                    seen.push(None);
                    modes = Some((asked, now));
                }
                _ => {}
            }
        }
        (seen, modes)
    }

    #[tokio::test]
    async fn a_film_the_driver_takes_at_another_of_its_modes_is_matched_there_and_the_kept_one_comes_back() {
        let rig = Rig::new();
        let offer = rig.observe_from(1, Some(&bytes(SONY)), &mediabox_platform::source::I915.caps).unwrap();
        let output = rig.output();
        output.status();
        let mut events = output.subscribe();
        output.film_is_hdr(7, true);
        let chosen = output.content_start(7, Cadence::from_fps(24.0).unwrap()).unwrap();
        assert_eq!(chosen.matched.as_ref().unwrap().label, "3840x2160p24", "what is matched is as it was");
        assert!(!chosen.applied);
        let (seen, modes) = asked_for(&mut events);
        let (asked, modes) = modes.unwrap();
        assert_eq!(seen, [None, Some(chosen.setting.clone())], "the modes first, then the Apply");
        assert_eq!(modes[0], chosen.matched.unwrap().timing_key);

        // Of an earlier match, or a mode that is none of the film's: nothing.
        let other = offer.mode("3840x2160p30").unwrap().timing_key;
        let say = |asked, timing_key| output.owner_report(OwnerReport::FilmMode { identity: identity(&offer), asked, timing_key }).unwrap();
        say(asked - 1, other);
        say(asked, offer.mode("1920x1080i60").unwrap().timing_key);
        assert_eq!(output.film_progress(7), FilmProgress::Pending);
        assert_eq!(output.status().content.unwrap().setting, chosen.setting);

        assert!(modes.contains(&other));
        let status = say(asked, other);
        let content = status.content.unwrap();
        assert_eq!(content.matched.unwrap().label, "3840x2160p30");
        assert_eq!(output.film_progress(7), FilmProgress::Pending, "until it is on");
        output.owner_report(applied(&offer, &content.setting, None)).unwrap();
        assert_eq!(output.film_progress(7), FilmProgress::Applied);
        assert_eq!(output.modes().borrow().as_ref().unwrap().reason, ModeReason::Content);
        // Said again, it is no change.
        say(asked, other);
        assert_eq!(output.film_progress(7), FilmProgress::Applied);
        asked_for(&mut events);
        output.content_end(7);
        assert_eq!(asked_for(&mut events).0, [Some(output.status().setting)]);
    }

    #[tokio::test]
    async fn a_film_on_the_mode_it_fits_names_its_modes_and_changes_nothing() {
        let rig = Rig::new();
        rig.observe_from(1, Some(&bytes(SONY)), &mediabox_platform::source::I915.caps).unwrap();
        let output = rig.output();
        output.status();
        let mut events = output.subscribe();
        output.film_is_hdr(3, false);
        assert!(output.content_start(3, Cadence::from_fps(60.0).unwrap()).unwrap().applied);
        assert_eq!(asked_for(&mut events).0, [None]);
        // Where the driver is not asked, there are none to name.
        rig.observe(2, Some(&bytes(SONY))).unwrap();
        output.status();
        asked_for(&mut events);
        output.content_start(4, Cadence::from_fps(24.0).unwrap()).unwrap();
        assert!(asked_for(&mut events).1.is_none());
        assert!(output.status().content.unwrap().modes.is_empty());
    }

    /// Two films one after the other: what is said late of the first is not
    /// said of the second.
    #[tokio::test]
    async fn a_film_refused_is_that_film_and_not_the_one_after_it() {
        let rig = Rig::new();
        let offer = rig.observe_from(1, Some(&bytes(SONY)), &mediabox_platform::source::I915.caps).unwrap();
        let output = rig.output();
        output.status();
        let mut events = output.subscribe();
        let refuse = |asked, why: &str| {
            output.owner_report(OwnerReport::FilmRefused { identity: identity(&offer), asked, why: why.into() }).unwrap()
        };
        let start = |film, fps, events: &mut broadcast::Receiver<OutputEvent>| {
            output.film_is_hdr(film, true);
            output.content_start(film, Cadence::from_fps(fps).unwrap()).unwrap();
            asked_for(events).1.unwrap().0
        };
        let first = start(7, 24.0, &mut events);
        output.content_end(7);
        let second = start(8, 25.0, &mut events);
        assert!(second > first);

        let before = output.film_progress(8);
        refuse(first, "birincisi");
        assert_eq!(output.film_progress(8), before, "an old number is not heard");
        output.owner_report(OwnerReport::FilmMode {
            identity: identity(&offer),
            asked: first,
            timing_key: offer.mode("3840x2160p30").unwrap().timing_key,
        }).unwrap();
        assert_eq!(output.film_progress(8), before);

        // Its own is, at once, and no setting is said to be at fault.
        let status = refuse(second, "ikincisi");
        assert_eq!(output.film_progress(8), FilmProgress::Refused("ikincisi".into()));
        assert_eq!(status.error, None);
        // Nor does a report of the mode that was on the wire take it back.
        output.owner_report(applied(&offer, &status.setting, None)).unwrap();
        assert_eq!(output.film_progress(8), FilmProgress::Refused("ikincisi".into()));

        // The same film asked for anew is asked about anew; and at a mode that
        // was on the wire already it is refused just the same.
        output.content_end(8);
        let status = output.status();
        output.owner_report(applied(&offer, &status.setting, None)).unwrap();
        output.film_is_hdr(9, false);
        assert!(output.content_start(9, Cadence::from_fps(60.0).unwrap()).unwrap().applied);
        let third = asked_for(&mut events).1.unwrap().0;
        refuse(second, "ikincisi");
        assert_eq!(output.film_progress(9), FilmProgress::Applied);
        refuse(third, "üçüncüsü");
        assert_eq!(output.film_progress(9), FilmProgress::Refused("üçüncüsü".into()));
    }

    #[tokio::test]
    async fn a_film_that_already_fits_changes_nothing() {
        let rig = Rig::new();
        rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let mut events = output.subscribe();
        let chosen = output.content_start(1, Cadence::from_fps(60.0).unwrap()).unwrap();
        assert_eq!(chosen.matched.unwrap().label, "3840x2160p60");
        assert!(chosen.applied);
        assert!(output.content_applied(1));
        output.content_end(1);
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event, OutputEvent::Apply { .. }), "nothing sent: {event:?}");
        }
        // Nothing fits 23 fps at 4K here: the display is left alone.
        let none = output.content_start(2, Cadence::from_fps(23.0).unwrap()).unwrap();
        assert!(none.matched.is_none());
        assert_eq!(none.setting.resolution, ResolutionChoice::Auto);
    }

    #[tokio::test]
    async fn a_person_s_trial_and_a_new_sink_outrank_a_film() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let film = Cadence::from_fps(24.0).unwrap();
        // During a trial the film does not touch the display: it plays on
        // the trial's mode, and is matched when the trial ends.
        let trial = output.try_setting(thirty(&offer), None, true).unwrap().trial.unwrap();
        let chosen = output.content_start(1, film).unwrap();
        assert!(chosen.applied, "nothing sent, nothing to wait for");
        assert!(output.status().content.is_none());
        output.revert(trial.id).unwrap();
        assert_eq!(output.status().content.map(|content| content.cadence), Some(film));
        // A trial started during a film sets the film's match aside.
        output.content_start(2, film).unwrap();
        output.try_setting(thirty(&offer), None, true).unwrap();
        assert!(output.status().content.is_none());
        let id = output.status().trial.unwrap().id;
        output.revert(id).unwrap();
        // A different sink: the match is for the old one and goes.
        output.content_start(3, film).unwrap();
        rig.observe(2, Some(&bytes(SONY_300)));
        assert!(output.status().content.is_none());
        assert!(!output.content_applied(3));
    }

    /// Everything on the event stream now: the Applies (setting's label,
    /// trial, content) and whether a Reverted came.
    fn drain(offer: &OutputOffer, events: &mut broadcast::Receiver<OutputEvent>) -> (Vec<(String, Option<u64>, bool)>, bool) {
        let (mut applies, mut reverted) = (Vec::new(), false);
        while let Ok(event) = events.try_recv() {
            match event {
                OutputEvent::Apply { setting, trial, content, .. } => {
                    applies.push((offer.select(&setting).unwrap().label, trial, content))
                }
                OutputEvent::Reverted { .. } => reverted = true,
                _ => {}
            }
        }
        (applies, reverted)
    }

    /// A 50 fps channel on its matched 50 Hz, and a person's trial of the
    /// 60 Hz kept mode running and committed: the trial's id.
    async fn fifty_under_a_trial(output: &Arc<Output>, offer: &OutputOffer, events: &mut broadcast::Receiver<OutputEvent>, film: u64) -> u64 {
        let fifty = Cadence::from_fps(50.0).unwrap();
        output.content_start_request(film, fifty).unwrap();
        let (fifty_hz, _, content) = next_apply(events).await;
        assert!(content);
        assert_eq!(offer.select(&fifty_hz).unwrap().label, "3840x2160p50");
        output.owner_report(applied(offer, &fifty_hz, None)).unwrap();
        assert!(output.content_applied(film));
        let trial = output.try_setting(ResolutionChoice::Auto, None, true).unwrap().trial.unwrap();
        let (sixty, id, _) = next_apply(events).await;
        assert_eq!((offer.select(&sixty).unwrap().label.as_str(), id), ("3840x2160p60", Some(trial.id)));
        output.owner_report(applied(offer, &sixty, Some(trial.id))).unwrap();
        trial.id
    }

    /// The match sent when the trial ended, reported by the owner: applied,
    /// handed to the film's follower once, and nothing after it -- no
    /// going back and forth between 50 and 60.
    fn rematch_settles(output: &Arc<Output>, offer: &OutputOffer, events: &mut broadcast::Receiver<OutputEvent>, film: u64) {
        let request = output.take_rematch(film).expect("the follower is told");
        assert_eq!(output.content_progress(request), ContentProgress::Pending);
        let setting = output.status().content.unwrap().setting;
        output.owner_report(applied(offer, &setting, None)).unwrap();
        assert_eq!(output.content_progress(request), ContentProgress::Applied);
        assert!(output.take_rematch(film).is_none(), "once");
        assert!(drain(offer, events).0.is_empty(), "one mode change, not two");
    }

    /// FAZ 3J.1: a trial taken back under a 50 fps channel left it at 60 Hz
    /// until the next channel. Taken back now, the channel's 50 Hz goes on
    /// the wire at once, as its one Apply -- not the kept mode first.
    #[tokio::test]
    async fn a_trial_taken_back_under_a_50_fps_channel_goes_back_to_50_hz() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let mut events = output.subscribe();
        let id = fifty_under_a_trial(&output, &offer, &mut events, 7).await;
        assert!(output.status().content.is_none(), "set aside while the trial runs");
        output.revert(id).unwrap();
        let (applies, reverted) = drain(&offer, &mut events);
        assert_eq!(applies, [("3840x2160p50".to_string(), None, true)]);
        assert!(reverted);
        rematch_settles(&output, &offer, &mut events, 7);
    }

    /// Kept, the trial's setting is the kept one, and the channel is
    /// matched from it: 30 Hz kept, the 50 fps channel back on 50 Hz.
    #[tokio::test]
    async fn a_trial_kept_under_a_50_fps_channel_matches_it_from_the_new_setting() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let mut events = output.subscribe();
        let fifty = Cadence::from_fps(50.0).unwrap();
        output.content_start_request(7, fifty).unwrap();
        let (fifty_hz, _, _) = next_apply(&mut events).await;
        output.owner_report(applied(&offer, &fifty_hz, None)).unwrap();
        let id = applied_trial(&output, &offer);
        drain(&offer, &mut events);
        output.keep(id).unwrap();
        assert_eq!(output.status().setting.resolution, thirty(&offer));
        let (applies, _) = drain(&offer, &mut events);
        assert_eq!(applies, [("3840x2160p50".to_string(), None, true)]);
        rematch_settles(&output, &offer, &mut events, 7);
    }

    /// Nobody answered: the trial times out, and the channel is back on
    /// 50 Hz the same way.
    #[tokio::test(start_paused = true)]
    async fn a_trial_timing_out_under_a_50_fps_channel_goes_back_to_50_hz() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let mut events = output.subscribe();
        fifty_under_a_trial(&output, &offer, &mut events, 7).await;
        tokio::time::sleep(Duration::from_secs(u64::from(OUTPUT_TRIAL_SECONDS) + 1)).await;
        let (applies, reverted) = drain(&offer, &mut events);
        assert_eq!(applies, [("3840x2160p50".to_string(), None, true)]);
        assert!(reverted);
        rematch_settles(&output, &offer, &mut events, 7);
    }

    /// A channel opened while a trial runs: it opens on the trial's mode
    /// (nothing sent, nothing waited for, not refused), and is matched when
    /// the trial ends. One that ended before that is not matched at all.
    #[tokio::test]
    async fn a_channel_opened_during_a_trial_is_matched_when_it_ends() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let mut events = output.subscribe();
        let fifty = Cadence::from_fps(50.0).unwrap();
        let id = applied_trial(&output, &offer);
        drain(&offer, &mut events);
        let (chosen, _) = output.content_start_request(8, fifty).unwrap();
        assert!(chosen.applied);
        assert!(drain(&offer, &mut events).0.is_empty(), "the trial's mode stays");
        output.revert(id).unwrap();
        let (applies, _) = drain(&offer, &mut events);
        assert_eq!(applies, [("3840x2160p50".to_string(), None, true)]);
        rematch_settles(&output, &offer, &mut events, 8);
        // Over before the trial: the kept setting goes back, nothing else.
        let id = applied_trial(&output, &offer);
        output.content_start_request(9, fifty).unwrap();
        output.content_end(9);
        drain(&offer, &mut events);
        output.revert(id).unwrap();
        let (applies, _) = drain(&offer, &mut events);
        assert_eq!(applies, [("3840x2160p60".to_string(), None, false)]);
        assert!(output.take_rematch(9).is_none());
    }

    // FAZ 3J.3A: every change of the wire is one `ModeApplied`, from the
    // owner's report, and only a real one.

    /// The last change of the wire: (generation, previous, current, reason).
    fn last_mode(output: &Arc<Output>) -> Option<(u64, Option<String>, String, ModeReason)> {
        output.modes().borrow().clone().map(|m| (m.generation, m.previous, m.current, m.reason))
    }

    /// Cases 1, 2, 4, 5: a channel's 50 Hz, a trial's 60, taken back by
    /// hand: one generation each, at the owner's report and not at the
    /// asking; the same report twice is one.
    #[tokio::test]
    async fn each_real_change_of_the_wire_is_one_generation_at_the_owners_report() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let mut events = output.subscribe();
        output.content_start_request(7, Cadence::from_fps(50.0).unwrap()).unwrap();
        let (fifty, _, _) = next_apply(&mut events).await;
        assert_eq!(output.mode_generation(), 0, "asked, not applied");
        assert!(last_mode(&output).is_none());
        output.owner_report(applied(&offer, &fifty, None)).unwrap();
        assert_eq!(last_mode(&output), Some((1, None, "3840x2160p50".into(), ModeReason::Content)));
        // Reported again: not a change.
        output.owner_report(applied(&offer, &fifty, None)).unwrap();
        assert_eq!(output.mode_generation(), 1);
        let trial = output.try_setting(ResolutionChoice::Auto, None, true).unwrap().trial.unwrap();
        let (sixty, _, _) = next_apply(&mut events).await;
        assert_eq!(output.mode_generation(), 1, "the trial asked, not applied");
        output.owner_report(applied(&offer, &sixty, Some(trial.id))).unwrap();
        assert_eq!(
            last_mode(&output),
            Some((2, Some("3840x2160p50".into()), "3840x2160p60".into(), ModeReason::Trial))
        );
        output.owner_report(applied(&offer, &sixty, Some(trial.id))).unwrap();
        assert_eq!(output.mode_generation(), 2, "the same report twice is one change");
        output.revert(trial.id).unwrap();
        let (back, _, content) = next_apply(&mut events).await;
        assert!(content);
        assert_eq!(output.mode_generation(), 2);
        output.owner_report(applied(&offer, &back, None)).unwrap();
        assert_eq!(
            last_mode(&output),
            Some((3, Some("3840x2160p60".into()), "3840x2160p50".into(), ModeReason::Content))
        );
    }

    /// Case 3: a change the owner could not commit is none.
    #[tokio::test]
    async fn a_change_the_owner_could_not_commit_is_not_one() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let mut events = output.subscribe();
        output.content_start_request(7, Cadence::from_fps(50.0).unwrap()).unwrap();
        next_apply(&mut events).await;
        output
            .owner_report(OwnerReport::Failed { identity: offer_identity(&offer), trial: None, error: "commit: EINVAL".into() })
            .unwrap();
        assert_eq!(output.mode_generation(), 0);
        assert!(last_mode(&output).is_none());
    }

    /// Case 6: a trial timing out under a 50 fps channel: its 60 Hz one
    /// change, the 50 Hz back another.
    #[tokio::test(start_paused = true)]
    async fn a_trial_timing_out_is_one_change_back() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let mut events = output.subscribe();
        fifty_under_a_trial(&output, &offer, &mut events, 7).await;
        assert_eq!(output.mode_generation(), 2);
        tokio::time::sleep(Duration::from_secs(u64::from(OUTPUT_TRIAL_SECONDS) + 1)).await;
        let (applies, _) = drain(&offer, &mut events);
        assert_eq!(applies.len(), 1);
        output.owner_report(applied(&offer, &output.status().content.unwrap().setting, None)).unwrap();
        assert_eq!(last_mode(&output).map(|m| (m.0, m.2)), Some((3, "3840x2160p50".into())));
    }

    /// Cases 7, 8: a trial kept stays on the wire -- no change; with a 50
    /// fps channel playing, its match back to 50 Hz is the one real change.
    #[tokio::test]
    async fn a_trial_kept_changes_the_wire_only_when_a_channel_is_matched_again() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let mut events = output.subscribe();
        // Nothing playing: kept, nothing more.
        let id = applied_trial(&output, &offer);
        assert_eq!(output.mode_generation(), 1);
        output.keep(id).unwrap();
        assert!(drain(&offer, &mut events).0.iter().all(|(label, _, _)| label == "3840x2160p30"));
        assert_eq!(output.mode_generation(), 1, "keeping is not a change");
        // A 50 fps channel, a trial of 60 kept: the channel back on 50.
        output.content_start_request(8, Cadence::from_fps(50.0).unwrap()).unwrap();
        let (fifty, _, _) = next_apply(&mut events).await;
        output.owner_report(applied(&offer, &fifty, None)).unwrap();
        assert_eq!(output.mode_generation(), 2);
        let trial = output.try_setting(ResolutionChoice::Auto, None, true).unwrap().trial.unwrap();
        let (sixty, _, _) = next_apply(&mut events).await;
        output.owner_report(applied(&offer, &sixty, Some(trial.id))).unwrap();
        assert_eq!(output.mode_generation(), 3);
        output.keep(trial.id).unwrap();
        let (applies, _) = drain(&offer, &mut events);
        assert_eq!(applies, [("3840x2160p50".to_string(), None, true)]);
        assert_eq!(output.mode_generation(), 3, "asked, not applied");
        output.owner_report(applied(&offer, &output.status().content.unwrap().setting, None)).unwrap();
        assert_eq!(last_mode(&output).map(|m| (m.0, m.2, m.3)), Some((4, "3840x2160p50".into(), ModeReason::Content)));
    }

    #[tokio::test]
    async fn a_late_report_about_an_earlier_trial_does_not_end_the_next() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let first = output.try_setting(thirty(&offer), None, true).unwrap().trial.unwrap();
        let second = output.try_setting(ResolutionChoice::Auto, None, true).unwrap().trial.unwrap();
        // The owner's report of the first arrives after the second started.
        output
            .owner_report(applied(&offer, &first.setting, Some(first.id)))
            .unwrap();
        let running = output.status().trial.unwrap();
        assert_eq!(running.id, second.id);
        assert!(!running.applied, "and the second is not applied by it");
        output
            .owner_report(applied(&offer, &second.setting, Some(second.id)))
            .unwrap();
        output.keep(second.id).unwrap();
    }

    #[tokio::test]
    async fn a_stale_keep_keeps_nothing() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let first = applied_trial(&output, &offer);
        // A second change replaces the first trial; a Keep sent for the first
        // -- from a page that had not caught up -- is not a Keep of this one.
        let second = output.try_setting(ResolutionChoice::Auto, None, true).unwrap().trial.unwrap().id;
        assert_ne!(first, second);
        assert!(output.keep(first).unwrap_err().contains("geçerli değil"));
        assert!(output.revert(first).is_err(), "nor a revert");
        assert_eq!(output.status().trial.unwrap().id, second);
        assert_eq!(rig.stored(), None, "nothing was written");
    }

    #[tokio::test(start_paused = true)]
    async fn a_trial_nobody_keeps_is_taken_back() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let id = applied_trial(&output, &offer);
        let mut events = output.subscribe();
        tokio::time::sleep(Duration::from_secs(u64::from(OUTPUT_TRIAL_SECONDS) + 1)).await;
        match events.recv().await.unwrap() {
            OutputEvent::Apply { setting, trial: None, .. } => {
                assert_eq!(setting.resolution, ResolutionChoice::Auto)
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            events.recv().await.unwrap(),
            OutputEvent::Reverted { trial, timed_out: true, .. } if trial == id
        ));
        assert!(output.status().trial.is_none());
        assert!(output.keep(id).is_err(), "nothing left to keep");
        assert!(!rig.paths().trial.exists());
    }

    #[tokio::test]
    async fn a_daemon_that_restarts_mid_trial_takes_it_back() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let id = {
            let output = rig.output();
            applied_trial(&output, &offer)
        };
        assert!(rig.paths().trial.exists(), "the journal outlives the daemon");
        // The next daemon finds the journal: nothing was kept, and the kept
        // setting is what is in force.
        let output = rig.output();
        assert!(!rig.paths().trial.exists());
        let status = output.status();
        assert!(status.trial.is_none());
        assert_eq!(status.setting.resolution, ResolutionChoice::Auto);
        assert!(!status.notes.is_empty(), "and it says so");
        assert!(output.keep(id).is_err(), "a Keep for the old trial keeps nothing");
        // The owner, still on the trial, reports it: that trial is not the
        // daemon's any more; the status tells the owner to go back.
        let wanted = status.setting.clone();
        assert_eq!(wanted.resolution, ResolutionChoice::Auto);
    }

    #[tokio::test]
    async fn a_journal_the_kept_file_already_says_is_kept() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        applied_trial(&output, &offer);
        let setting = output.status().trial.unwrap().setting;
        // The file was written, and the daemon died before the journal went.
        std::fs::write(rig.paths().setting, setting.to_stored()).unwrap();
        drop(output);
        let output = rig.output();
        let status = output.status();
        assert_eq!(status.setting, setting);
        assert!(status.notes.is_empty(), "nothing was taken back");
    }

    #[tokio::test]
    async fn an_owner_that_restarts_mid_trial_ends_it() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let id = applied_trial(&output, &offer);
        let mut events = output.subscribe();
        // The interface crashed and came back: it put the kept setting on the
        // wire and says so, with no trial.
        output
            .owner_report(applied(&offer, &OutputSetting::default(), None))
            .unwrap();
        assert!(output.status().trial.is_none());
        assert!(output.keep(id).is_err());
        let mut reverted = false;
        while let Ok(event) = events.try_recv() {
            reverted |= matches!(event, OutputEvent::Reverted { trial, .. } if trial == id);
        }
        assert!(reverted);
        assert_eq!(rig.stored(), None);
    }

    #[tokio::test]
    async fn handing_the_display_over_mid_trial_ends_it() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let id = applied_trial(&output, &offer);
        output.owner_changing();
        assert!(output.status().trial.is_none());
        assert!(output.keep(id).is_err());
        assert!(!rig.paths().trial.exists());
        assert!(rig.plan().unwrap().contains("kodi_screenmode=0384002160060.00000pstd"), "the next owner starts from the kept setting");
        assert!(
            output.try_setting(thirty(&offer), None, false).is_err(),
            "and only the interface starts a trial"
        );
    }

    #[tokio::test]
    async fn a_sink_replaced_mid_trial_ends_it_and_the_old_plan_goes() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let id = applied_trial(&output, &offer);
        let old_plan = rig.plan().unwrap();
        assert!(old_plan.contains(&format!("edid_sha256={}", offer.edid_sha256)));

        // Connected to connected, another EDID, no unplug in between.
        let other = rig.observe(2, Some(&bytes(SONY_300))).unwrap();
        let status = output.status();
        assert!(status.trial.is_none(), "a trial for another sink is over");
        assert!(output.keep(id).unwrap_err().len() > 0);
        assert_eq!(status.setting.edid_sha256, other.edid_sha256);
        assert_eq!(status.setting.resolution, ResolutionChoice::Auto);
        assert!(status.applied.is_none(), "what was applied was applied to the other sink");
        let plan = rig.plan().unwrap();
        assert!(plan.contains(&format!("edid_sha256={}", other.edid_sha256)));
        assert!(plan.contains("generation=2"));
        assert!(!plan.contains(&offer.edid_sha256));
        assert_eq!(rig.recovered.load(std::sync::atomic::Ordering::SeqCst), 1, "recovery asked for");
    }

    #[tokio::test]
    async fn a_failed_apply_ends_the_trial() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let trial = output.try_setting(thirty(&offer), None, true).unwrap().trial.unwrap();
        output
            .owner_report(OwnerReport::Failed {
                identity: identity(&offer),
                trial: Some(trial.id),
                error: "TEST_ONLY: Invalid argument".into(),
            })
            .unwrap();
        let status = output.status();
        assert!(status.trial.is_none());
        assert!(status.error.unwrap().contains("Invalid argument"));
        assert!(output.keep(trial.id).is_err());
    }

    #[tokio::test]
    async fn a_keep_that_cannot_be_written_keeps_nothing() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let mut paths = rig.paths();
        // A file where the state directory should be: nothing can be written
        // under it.
        std::fs::write(rig.dir.path().join("blocked"), "").unwrap();
        paths.setting = rig.dir.path().join("blocked/output.json");
        let output = Output::new(paths, || {});
        let id = applied_trial(&output, &offer);
        let error = output.keep(id).unwrap_err();
        assert!(error.contains("kaydedilemedi"), "{error}");
        let status = output.status();
        assert_eq!(status.trial.map(|trial| trial.id), Some(id), "the trial runs on");
        assert_eq!(status.setting.resolution, ResolutionChoice::Auto, "nothing kept");
    }

    #[tokio::test]
    async fn a_trial_that_cannot_be_journalled_is_not_sent() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let mut paths = rig.paths();
        std::fs::write(rig.dir.path().join("blocked"), "").unwrap();
        paths.trial = rig.dir.path().join("blocked/output-trial.json");
        let output = Output::new(paths, || {});
        let mut events = output.subscribe();
        let error = output.try_setting(thirty(&offer), None, true).unwrap_err();
        assert!(error.contains("gönderilmedi"), "{error}");
        assert!(output.status().trial.is_none());
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event, OutputEvent::Apply { .. }), "nothing sent: {event:?}");
        }
    }

    #[tokio::test]
    async fn what_cannot_be_sent_is_refused_with_the_reason() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY_300))).unwrap();
        let output = rig.output();
        let sixty = offer.mode("3840x2160p60").unwrap().choice();
        let error = output
            .try_setting(sixty, Some(mediabox_core::ColorMode::new(ColorFormat::Rgb, 8)), true)
            .unwrap_err();
        assert!(error.contains("4:2:0"), "{error}");
        // A key the display does not list.
        let foreign = Timing::new(2560, 1440, 241_500, 2720, 1481, false, false).key();
        let error = output
            .try_setting(ResolutionChoice::Timing { key: foreign }, None, true)
            .unwrap_err();
        assert!(error.contains("listelemiyor"), "{error}");
        assert!(output.status().trial.is_none());
    }

    #[tokio::test]
    async fn an_owner_report_about_another_sink_or_mode_is_refused() {
        let rig = Rig::new();
        let offer = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let other = mediabox_platform::output::offer(
            &kernel(),
            &bytes(SONY_300),
            "HDMI-A-2",
            None,
            &mediabox_platform::video::RK3588_HDMI,
        )
        .unwrap();
        let output = rig.output();
        assert!(output.owner_report(applied(&other, &OutputSetting::default(), None)).is_err());
        let mut report = applied(&offer, &OutputSetting::default(), None);
        if let OwnerReport::Applied(applied) = &mut report {
            applied.timing_key = Timing::new(2560, 1440, 241_500, 2720, 1481, false, false).key();
            applied.label = "2560x1440p60".into();
        }
        assert!(output.owner_report(report).is_err());
        assert!(output.status().applied.is_none());
        output.owner_report(applied(&offer, &OutputSetting::default(), None)).unwrap();
        assert_eq!(output.status().applied.unwrap().label, "3840x2160p60");
    }

    #[tokio::test]
    async fn an_observer_that_stopped_is_not_the_display_now() {
        let rig = Rig::new();
        rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        assert!(output.status().offer.is_some());
        assert!(rig.plan().is_some());
        // The file is still there; the observer stopped writing it.
        let path = rig.paths().observer.join("snapshot.json");
        let mut old: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let stale = observer::boottime_ns().saturating_sub(observer::STALE_AFTER.as_nanos() as u64 + 1_000_000_000);
        old["boottime_ns"] = stale.into();
        std::fs::write(&path, old.to_string()).unwrap();
        let status = output.status();
        assert!(status.offer.is_none() && status.display.is_none());
        assert!(status.error.is_some());
        assert_eq!(rig.plan(), None, "no plan from a display nobody is watching");
    }

    #[tokio::test]
    async fn the_plan_follows_the_generation_and_is_never_another_sinks() {
        let rig = Rig::new();
        let output = rig.output();
        // No observer yet: no plan, and the status says why.
        let status = output.status();
        assert!(status.error.is_some());
        assert_eq!(rig.plan(), None);

        let sony = rig.observe(4, Some(&bytes(SONY))).unwrap();
        output.reconcile();
        let plan = mediabox_platform::output::Plan::parse(&rig.plan().unwrap()).unwrap();
        assert_eq!(plan.provenance.generation.seq, 4);
        assert_eq!(plan.provenance.identity, identity(&sony));
        assert_eq!(plan.provenance.transmitter, "fdea0000.hdmi");
        assert_eq!(plan.provenance.source_profile, "rk3588-vendor61-dw-hdmi-qp@2");
        assert_eq!(plan.timing_key, sony.mode("3840x2160p60").unwrap().timing_key);

        // A generation that moved for any reason: the plan is rewritten for it.
        rig.observe(5, Some(&bytes(SONY)));
        output.reconcile();
        assert!(rig.plan().unwrap().contains("generation=5"));

        // Unplugged: no plan at all rather than the last sink's.
        rig.observe(6, None);
        output.reconcile();
        assert_eq!(rig.plan(), None);
        assert!(output.status().error.is_some());
    }

    #[tokio::test]
    async fn another_display_is_auto_and_the_record_moves_to_it() {
        let rig = Rig::new();
        let sony = rig.observe(1, Some(&bytes(SONY))).unwrap();
        let output = rig.output();
        let id = applied_trial(&output, &sony);
        output.keep(id).unwrap();
        let other = rig.observe(2, Some(&bytes(SONY_300))).unwrap();
        let status = output.status();
        assert_eq!(status.setting.edid_sha256, other.edid_sha256);
        assert_eq!(status.setting.resolution, ResolutionChoice::Auto);
        match rig.stored() {
            Some(StoredSetting::Current(kept)) => {
                assert_eq!(kept.edid_sha256, other.edid_sha256);
                assert_eq!(kept.resolution, ResolutionChoice::Auto);
            }
            other => panic!("{other:?}"),
        }
        assert!(rig.plan().unwrap().contains("kodi_screenmode=0384002160060.00000pstd"), "not the other sink's 30 Hz");
    }

    #[tokio::test]
    async fn a_legacy_record_is_migrated_once_by_its_checksums_and_then_bound_to_the_sha() {
        let rig = Rig::new();
        let sony = rig.observe(1, Some(&bytes(SONY))).unwrap();
        // What the daemon before this one wrote: block checksums, size and
        // millihertz, a colour by label.
        std::fs::write(
            rig.paths().setting,
            format!(
                r#"{{"sink":"{}","resolution":{{"kind":"fixed","width":3840,"height":2160,"refresh_mhz":30000,"interlaced":false}},"colours":{{"3840x2160p30":{{"format":"ycbcr422","bits":10}}}}}}"#,
                sony.legacy_checkvalue
            ),
        )
        .unwrap();
        let output = rig.output();
        let status = output.status();
        assert_eq!(status.setting.edid_sha256, sony.edid_sha256);
        assert_eq!(status.setting.resolution, thirty(&sony));
        let key = sony.mode("3840x2160p30").unwrap().timing_key;
        assert_eq!(
            status.setting.colours.get(&key),
            Some(&mediabox_core::ColorMode::new(ColorFormat::Ycbcr422, 10))
        );
        assert!(status.notes.is_empty(), "{:?}", status.notes);
        // Written back in the new form, bound to the SHA-256.
        assert!(matches!(rig.stored(), Some(StoredSetting::Current(ref kept)) if kept.edid_sha256 == sony.edid_sha256));

        // A second display with the same checksums and a different EDID is a
        // different display now: Auto, whatever the checksums say.
        let twin = rig.observe(2, Some(&sony_twin())).unwrap();
        assert_eq!(twin.legacy_checkvalue, sony.legacy_checkvalue);
        assert_ne!(twin.edid_sha256, sony.edid_sha256);
        let status = output.status();
        assert_eq!(status.setting.edid_sha256, twin.edid_sha256);
        assert_eq!(status.setting.resolution, ResolutionChoice::Auto);
    }

    #[tokio::test]
    async fn a_legacy_choice_that_names_more_than_one_timing_is_not_guessed() {
        let rig = Rig::new();
        let sony = rig.observe(1, Some(&bytes(SONY))).unwrap();
        // The kernel lists 3840x2160p24 twice, with different sync: the old
        // record's size and millihertz fit both.
        let legacy = mediabox_core::LegacySetting {
            sink: sony.legacy_checkvalue.clone(),
            resolution: mediabox_core::LegacyResolution::Fixed {
                width: 3840,
                height: 2160,
                refresh_mhz: 24_000,
                interlaced: false,
            },
            colours: Default::default(),
        };
        let mut kernel: Vec<ModeTiming> = kernel().iter().map(|timing| timing.mode).collect();
        let mut twin = Timing::new(3840, 2160, 297_000, 5500, 2250, false, false).mode;
        twin.hsync_start += 8;
        twin.hsync_end += 8;
        kernel.push(twin);
        let (setting, notes) = legacy.migrate(&sony, &kernel);
        assert_eq!(setting.resolution, ResolutionChoice::Auto);
        assert_eq!(setting.edid_sha256, sony.edid_sha256);
        assert!(notes.iter().any(|note| note.contains("tahmin edilmedi")), "{notes:?}");
    }
}
