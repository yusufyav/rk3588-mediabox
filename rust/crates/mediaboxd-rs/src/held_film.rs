//! A film held at its first frame until the display is set for it, on a source
//! that shows an HDR film no other way (`OutputLink::hdr_film_resizes`).
//!
//! It is let go once the owner has said the display is set for its colours,
//! however long the source took to open, and an HDR film the display cannot be
//! set for is stopped with the reason on the screen. Its frames do not go up
//! before that (`mediabox-tv`, `StageState::film_waits`), let go or not.
//!
//! What the film is, is the worker's decision, and the player is brought to it
//! before anything is shown: the plane is set by what the player says of its
//! frames, and the two can read one file differently (`HeldFilm::agree`).
//!
//! Anywhere else a film is followed by `daemon::follow_film`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use mediabox_core::Cadence;
use serde_json::{Value, json};

use crate::film_record::{FilmRecord, Records, Shown};
use crate::output::{FilmDeciding, FilmProgress, NO_HDR_MODE, Opening, Output};
use crate::playback::{Signal, Supervisor};
use crate::player::PlayerManager;

/// What the worker decided the film is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Told {
    /// Its transfer as mpv names it, where that is HDR: PQ or HLG, a Dolby
    /// Vision or HDR10+ film by its base layer.
    pub curve: Option<&'static str>,
    /// Its matrix is BT.2020's: the file says so, or says nothing.
    pub matrix: bool,
    /// HLG in DVB's form: the samples are tagged BT.2020 (VUI 14), which is
    /// SDR to the player, and HLG is named beside them. Of Dolby Vision's
    /// compatibility id 4 alone (the worker's `dolby_vision_decision`).
    pub dvb_hlg: bool,
}

pub(crate) fn told(session: &Value) -> Told {
    let curve = match session.pointer("/playback/video/hdr").and_then(Value::as_str) {
        Some("HDR10" | "HDR10+") => Some("pq"),
        Some("HLG") => Some("hlg"),
        _ => None,
    };
    let tag = |name: &str| session.pointer(&format!("/playback/video/track/{name}")).and_then(Value::as_str);
    Told {
        curve,
        matrix: tag("colorMatrix").is_none_or(|matrix| matrix.starts_with("bt2020")),
        dvb_hlg: curve == Some("hlg") && tag("colorTransfer") == Some("bt2020-10"),
    }
}

/// What the player says of the frames it puts out (mpv's `video-out-params`):
/// this, and nothing else, is what the plane and the connector are set by.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Label {
    curve: String,
    matrix: String,
}

impl Label {
    fn hdr(&self) -> bool {
        matches!(self.curve.as_str(), "pq" | "hlg")
    }
}

pub(crate) struct HeldFilm {
    player: Arc<PlayerManager>,
    output: Arc<Output>,
    film: u64,
    /// The owner keeps the film's frames back while this is open.
    deciding: Option<FilmDeciding>,
    said: Instant,
    /// The film before it leaves its display to this one while this is there.
    opening: Option<Opening>,
    /// The film's first matching: the owner's word on any from it on is about
    /// this film.
    first: u64,
    /// The last change of the wire seen, and when.
    generation: u64,
    changed: Option<Instant>,
    /// What a daemon after this one needs to go on with the film.
    record: FilmRecord,
    records: Records,
}

/// Why a held film goes no further.
enum HeldEnd {
    /// It was stopped, or another took its place.
    Gone,
    /// The display was not set for it, or its player hung; the viewer's words.
    NotShown(String),
}

impl HeldFilm {
    const TICK: Duration = Duration::from_millis(100);
    /// The owner takes a matching as over after ten seconds without a word.
    const SAID_AGAIN: Duration = Duration::from_secs(4);
    /// A television locks to a new signal in this.
    const WIRE_SETTLES: Duration = Duration::from_millis(1500);
    /// How long the owner has for a mode and the film's colours on it.
    const DISPLAY_PATIENCE: Duration = Duration::from_secs(10);
    /// A refusal may be a moment's (a link still training, a television just
    /// awake): asked once more after this.
    const REFUSED_AGAIN: Duration = Duration::from_secs(1);
    /// How long the player has to describe its frames as it was told to: it
    /// decodes the first one again.
    const LABEL_PATIENCE: Duration = Duration::from_secs(10);
    /// How long a source has to give its first picture. The interface and the
    /// player give up on one sooner or later by themselves; this is the end of
    /// the hold where neither does.
    const OPENING_PATIENCE: Duration = Duration::from_secs(120);
    /// How long a player that is there may say nothing before it is taken as
    /// hung and stopped. Shorter silences are a busy player's: its film plays
    /// on, and so do its display and its record.
    const SILENT_PATIENCE: Duration = Duration::from_secs(60);

    /// `deciding`: opened before the player was started, so that nothing of
    /// the film can be there first.
    pub fn new(
        player: Arc<PlayerManager>,
        output: Arc<Output>,
        deciding: FilmDeciding,
        opening: Option<Opening>,
        record: FilmRecord,
    ) -> Self {
        let first = deciding.matching();
        Self { opening, ..Self::with(player, output, Some(deciding), first, record) }
    }

    /// A film a daemon before this one started (`AppState::adopt_film`).
    pub fn taken_up(player: Arc<PlayerManager>, output: Arc<Output>, record: FilmRecord) -> Self {
        let deciding = (record.held || record.shown.is_none()).then(|| output.film_deciding(record.film));
        let first = deciding.as_ref().map_or(0, FilmDeciding::matching);
        Self::with(player, output, deciding, first, record)
    }

    fn with(player: Arc<PlayerManager>, output: Arc<Output>, deciding: Option<FilmDeciding>, first: u64, record: FilmRecord) -> Self {
        let records = player.records();
        records.write(&record, || player.film() == record.film);
        Self {
            film: record.film,
            first,
            generation: output.mode_generation(),
            changed: None,
            said: Instant::now(),
            opening: None,
            deciding,
            player,
            output,
            record,
            records,
        }
    }

    fn gone(&self) -> bool {
        self.player.film() != self.film
    }

    fn hdr(&self) -> bool {
        self.record.shown.is_some_and(|shown| shown.hdr)
    }

    fn write_down(&mut self, change: impl FnOnce(&mut FilmRecord)) {
        let before = self.record.clone();
        change(&mut self.record);
        if self.record != before {
            self.records.write(&self.record, || !self.gone());
        }
    }

    /// The owner told, in time, that the hold goes on.
    fn say(&mut self) {
        if self.deciding.is_none() || self.said.elapsed() >= Self::SAID_AGAIN {
            self.deciding = Some(self.output.film_deciding(self.film));
            self.said = Instant::now();
        }
    }

    /// One tick of the hold.
    async fn hold(&mut self) {
        self.say();
        self.tick().await;
    }

    async fn tick(&mut self) {
        tokio::time::sleep(Self::TICK).await;
        let generation = self.output.mode_generation();
        if generation != self.generation {
            self.generation = generation;
            self.changed = Some(Instant::now());
        }
        // Play/Pause during the hold: the film is the viewer's to let go.
        if self.record.held && !self.player.holding() {
            self.write_down(|record| record.held = false);
        }
    }

    async fn label(&self) -> Option<Label> {
        let now = self.player.property("video-out-params").await?;
        let word = |name: &str| now.get(name).and_then(Value::as_str).map(str::to_owned);
        Some(Label { curve: word("gamma")?, matrix: word("colormatrix").unwrap_or_default() })
    }

    /// Until the player has put out the film's first picture: how it describes
    /// it. `None` for a file without a picture, or one that gave none in time.
    async fn first_picture(&mut self) -> Result<Option<Label>, HeldEnd> {
        let started = Instant::now();
        let mut pictureless = None;
        while started.elapsed() < Self::OPENING_PATIENCE {
            if self.gone() {
                return Err(HeldEnd::Gone);
            }
            if let Some(label) = self.label().await {
                return Ok(Some(label));
            }
            if self.player.property("file-format").await.is_some()
                && self.player.property("vid").await == Some(Value::Bool(false))
            {
                let since = *pictureless.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_secs(3) {
                    return Ok(None);
                }
            } else {
                pictureless = None;
            }
            self.hold().await;
        }
        eprintln!("mediaboxd-rs: film {}: no first picture in {:?}", self.film, Self::OPENING_PATIENCE);
        Ok(None)
    }

    /// The player's description of the film brought to the worker's decision,
    /// and whether the film is HDR.
    ///
    /// ffprobe reads the colours an MP4 names in its container (`colr`); mpv
    /// takes them from the samples alone, and a file that names them nowhere
    /// is SDR to it, a Dolby Vision base layer known by its record included.
    /// And of a file that names its transfer but no matrix, mpv guesses the
    /// matrix by the picture's size. Such a film is described to it
    /// (`vf=format`, which moves no sample), and the frames it then puts out
    /// are read again: a film it goes on describing otherwise is not shown.
    ///
    /// Only where the samples name no curve themselves (`video-dec-params`,
    /// `auto`), or DVB's form of HLG. Where they name another than the worker
    /// says, or HDR where it says SDR, the player stands: it reads that from
    /// the samples it decodes, and which of a container and its samples an
    /// ffprobe goes by changes with its version (7.1.6 the samples, 9.1 the
    /// container).
    async fn agree(&mut self, read: Option<Label>) -> Result<bool, HeldEnd> {
        let Some(told) = self.record.told.clone() else {
            let hdr = read.as_ref().is_some_and(Label::hdr);
            if hdr {
                eprintln!("mediaboxd-rs: film {}: the player reads {read:?}, the worker said SDR; the player's stands", self.film);
            }
            return Ok(hdr);
        };
        // A file without a picture has no colours.
        let Some(read) = read else { return Ok(false) };
        let matrix = self.record.matrix;
        let agrees = |label: &Label| label.curve == told && (!matrix || label.matrix.starts_with("bt.2020"));
        if agrees(&read) {
            return Ok(true);
        }
        if read.curve != told && !self.record.dvb_hlg {
            let own = self.player.property("video-dec-params").await;
            let own = own.as_ref().and_then(|own| own.get("gamma")).and_then(Value::as_str);
            if let Some(own) = own.filter(|own| *own != "auto") {
                eprintln!("mediaboxd-rs: film {}: its samples are tagged {own}, the worker said {told}; the player's stands", self.film);
                return Ok(read.hdr());
            }
        }
        eprintln!("mediaboxd-rs: film {}: the player reads {read:?}, the worker said {told}; described to it so", self.film);
        let mut filter = format!("@mediabox-colours:format=convert=no:gamma={told}:primaries=bt.2020");
        if matrix {
            filter.push_str(":colormatrix=bt.2020-ncl");
        }
        let name = if told == "hlg" { "HLG" } else { "HDR10" };
        if self.player.command_film(self.film, json!(["vf", "add", filter])).await {
            let until = Instant::now() + Self::LABEL_PATIENCE;
            while Instant::now() < until {
                if self.gone() {
                    return Err(HeldEnd::Gone);
                }
                if self.label().await.as_ref().is_some_and(agrees) {
                    return Ok(true);
                }
                self.hold().await;
            }
        }
        if self.gone() {
            return Err(HeldEnd::Gone);
        }
        Err(HeldEnd::NotShown(format!("oynatıcı filmin {name} renklerini tanımadı")))
    }

    /// The display to a mode for `cadence` -- `None`: as it is -- with the
    /// film's colours on it, and the television given its moment.
    async fn set_display(&mut self, cadence: Option<Cadence>) -> Result<(), HeldEnd> {
        let mut until = Instant::now() + Self::DISPLAY_PATIENCE;
        let mut why = "ekran filmin görüntü ayarına geçmedi".to_string();
        let mut refused_before = false;
        loop {
            if self.gone() {
                return Err(HeldEnd::Gone);
            }
            let progress = match cadence {
                Some(_) => self.output.film_progress(self.film),
                None => FilmProgress::Applied,
            };
            match progress {
                FilmProgress::Unmatched => {
                    let cadence = cadence.expect("a film is matched by its rate");
                    // Said first: a refusal is then this film's follower's to
                    // answer, not the owner's.
                    self.say();
                    match self.output.content_start(self.film, cadence) {
                        Ok(_) => continue,
                        Err(refused) if refused == NO_HDR_MODE => return Err(HeldEnd::NotShown(refused)),
                        // No display to read a mode from: it may be a moment's.
                        Err(refused) => why = refused.trim_end_matches('.').to_string(),
                    }
                    self.hold().await;
                }
                // Whoever tries a setting has their time, and the film after.
                // SDR is in its colours at that setting too: it plays now, and
                // is matched when the trial ends (`Output::rematch`).
                FilmProgress::Trial if self.hdr() => {
                    until = Instant::now() + Self::DISPLAY_PATIENCE;
                    self.hold().await;
                }
                FilmProgress::Pending => self.hold().await,
                FilmProgress::Refused(why) => return Err(HeldEnd::NotShown(why)),
                FilmProgress::Failed(refused) => {
                    let refusal = if mediabox_core::kernel_refused(&refused) {
                        format!("ekran denetleyicisi görüntü ayarını kabul etmedi ({refused})")
                    } else {
                        format!("görüntü ayarı kurulamadı ({refused})")
                    };
                    if !self.hdr() || std::mem::replace(&mut refused_before, true) {
                        return Err(HeldEnd::NotShown(refusal));
                    }
                    eprintln!("mediaboxd-rs: film {}: {refusal}; asked once more", self.film);
                    let again = Instant::now() + Self::REFUSED_AGAIN;
                    while Instant::now() < again && !self.gone() {
                        self.hold().await;
                    }
                    until = Instant::now() + Self::DISPLAY_PATIENCE;
                    if let Some(cadence) = cadence.filter(|_| !self.gone())
                        && let Err(refused) = self.output.content_start(self.film, cadence)
                    {
                        why = refused.trim_end_matches('.').to_string();
                    }
                }
                // The mode is on: the owner's word that the film's colours are
                // on it comes once it is told there is nothing more to wait for.
                FilmProgress::Applied | FilmProgress::Trial => {
                    self.deciding = None;
                    let shown = self.output.film_shown() >= self.first;
                    self.tick().await;
                    if shown {
                        break;
                    }
                }
            }
            if Instant::now() >= until {
                return Err(HeldEnd::NotShown(why));
            }
        }
        while self.changed.is_some_and(|at| at.elapsed() < Self::WIRE_SETTLES) {
            if self.gone() {
                return Err(HeldEnd::Gone);
            }
            self.tick().await;
        }
        self.changed = None;
        Ok(())
    }

    /// From the player's start to the film being let go.
    async fn open(&mut self) -> Result<Shown, HeldEnd> {
        let film = self.film;
        let read = self.first_picture().await?;
        self.player.number_film(film, self.record.playing).await;
        let picture = read.is_some();
        let hdr = self.agree(read).await?;
        // What was read may have been the next film's by now.
        if self.gone() {
            return Err(HeldEnd::Gone);
        }
        self.output.film_is_hdr(film, hdr);
        let (cadence, sure) = if let Some(found) = rate(self.player.property("container-fps").await) {
            (Some(found), true)
        } else if let Some(found) = self.record.probed.and_then(Cadence::from_fps) {
            (Some(found), false)
        } else {
            // An HDR film goes to a mode that carries it before a frame is
            // seen, its rate known or not: what most of them are.
            (hdr.then(|| Cadence::new(24000, 1001)).flatten(), false)
        };
        match cadence {
            Some(cadence) => eprintln!("mediaboxd-rs: film {film}: {} fps, sure={sure}, hdr={hdr}", cadence.label()),
            None => eprintln!("mediaboxd-rs: film {film}: no frame rate yet"),
        }
        let shown = Shown { hdr, cadence, sure };
        self.write_down(|record| record.shown = Some(shown));
        // Nothing to match it by: the display the film before it left is not
        // this one's either.
        if cadence.is_none() || !picture {
            self.opening = None;
        }
        // A file without a picture has nothing to set the display for.
        if picture && (hdr || self.output.display_read()) {
            match self.set_display(cadence).await {
                // SDR is in its colours at any mode.
                Err(HeldEnd::NotShown(why)) if !hdr => eprintln!("mediaboxd-rs: film {film}: display not matched: {why}"),
                set => set?,
            }
        }
        self.opening = None;
        self.deciding = None;
        self.player.release(film).await;
        self.write_down(|record| record.held = false);
        Ok(shown)
    }

    /// Until the film ends.
    async fn play(&mut self) -> Result<(), HeldEnd> {
        let film = self.film;
        let shown = match self.record.shown.filter(|_| !self.record.held) {
            // Taken up while it played.
            Some(shown) => shown,
            None => self.open().await?,
        };
        let mut checks = if shown.sure { 0 } else { 15 };
        let mut seen: Option<(Cadence, u32)> = None;
        let mut silent = None;
        let mut left = 0;
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if self.gone() {
                return Err(HeldEnd::Gone);
            }
            if self.player.answers().await {
                (silent, left) = (None, 0);
            } else {
                // Over once there is no player, not once one is slow.
                let since = *silent.get_or_insert_with(Instant::now);
                left = if self.player.left().await { left + 1 } else { 0 };
                if left >= 2 {
                    return Ok(());
                }
                if left == 0 && since.elapsed() >= Self::SILENT_PATIENCE {
                    return Err(HeldEnd::NotShown("oynatıcı yanıt vermiyor".into()));
                }
                continue;
            }
            // The rate the frames keep, where the file did not say: the same
            // reading three times running, as `follow_film` has it.
            if checks > 0 {
                checks -= 1;
                seen = match (rate(self.player.property("estimated-vf-fps").await), seen) {
                    (Some(now), Some((before, count))) if now == before => Some((now, count + 1)),
                    (Some(now), _) => Some((now, 1)),
                    (None, _) => None,
                };
                if let Some((now, 3)) = seen {
                    checks = 0;
                    if Some(now) != self.record.shown.and_then(|shown| shown.cadence) {
                        eprintln!("mediaboxd-rs: film {film}: the frames run at {} fps; matched to that", now.label());
                        crate::daemon::rematch_live(&self.player, &self.output, film, now).await;
                    }
                    self.write_down(|record| record.shown = Some(Shown { cadence: Some(now), sure: true, ..shown }));
                }
            }
            // The television was away, or would not take the film's setting
            // since: an HDR film is shown in its colours or not at all.
            if shown.hdr
                && self.output.display_read()
                && !matches!(self.output.film_progress(film), FilmProgress::Applied | FilmProgress::Trial)
            {
                let cadence = self.record.shown.and_then(|shown| shown.cadence);
                self.set_display(cadence).await?;
                self.deciding = None;
            }
        }
    }
}

fn rate(value: Option<Value>) -> Option<Cadence> {
    value.and_then(|value| value.as_f64()).and_then(Cadence::from_fps)
}

pub(crate) async fn follow_held_film(mut held: HeldFilm, playback: Arc<Supervisor>) {
    let (film, playing) = (held.film, held.record.playing);
    if let Err(HeldEnd::NotShown(why)) = held.play().await {
        eprintln!("mediaboxd-rs: film {film}: stopped: {why}");
        // Only where it is still this film's: one stopped meanwhile has its
        // own end.
        if !held.gone() {
            playback.finish(playing, Signal::NotShown { why });
            held.player.stop_if_current(film).await;
        }
    }
    held.output.content_end(film);
    held.records.forget(film);
}
