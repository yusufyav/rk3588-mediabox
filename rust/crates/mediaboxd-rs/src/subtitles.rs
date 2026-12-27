//! Subtitles for the interface's own player.
//!
//! Three kinds of subtitle meet here and leave as one list:
//!
//! * `embedded` -- the tracks the file carries, which mpv already lists;
//! * `stream_external` -- ones the addon attached to the stream itself;
//! * `addon_external` -- ones a subtitle addon found for the title;
//! * `provider_external` -- ones a provider the worker asks itself found
//!   (OpenSubtitles.com).
//!
//! A fetched one says which provider found it (`provider`, `provider_name`)
//! and the menu shows that name. The last three are the worker's to find,
//! fetch and time
//! (`media/subtitles/`): it owns the network, and this player's ffmpeg has
//! no TLS. This module decides what is on, tells mpv, and puts the worker's
//! timing into effect with `sub-delay`.
//!
//! The worker first asks whether an external subtitle belongs to this film's
//! timeline at all (`Eligibility`); only one that does is timed, and only by
//! a constant offset. A subtitle for another timebase or another cut is left
//! as it came, never converted.
//!
//! Three rules shape what it may do on its own:
//!
//! * the viewer's choice is final for the film: once somebody has picked a
//!   subtitle, or moved its delay, nothing automatic changes either until
//!   they ask for it again (`SubtitleAutoSync`);
//! * "Otomatik eşitleme" off means no external subtitle is analysed or timed
//!   unless the viewer asks for it in so many words;
//! * a choice is remembered by what it means -- on or off, which language,
//!   carried or fetched -- and never by a track number, which means nothing
//!   in the next episode.
//!
//! And one about what is never done on its own: a subtitle shown not to fit
//! the film (`known_bad`) is never put on automatically, not even as the
//! last resort when every candidate was refused -- the film's own text
//! track in the language is, or nothing. Chosen by hand it stays on,
//! untimed. With "AutoSync uyumsuz altyazıları göster" off (the default)
//! no subtitle AutoSync refused -- `INCONCLUSIVE` included -- is in the menu
//! or on the screen; on, they are both.
//!
//! With "Otomatik eşitleme" on, every fetched subtitle in the preferred
//! language is checked, not only the first that fits (`survey`).
//!
//! And one about what costs: a subtitle whose download counts against a
//! provider's daily quota (`metered`: OpenSubtitles.com's, not kept from an
//! earlier night) is never fetched on the box's own account -- not by the
//! automatic choice, not by the survey. The worker names the one of them
//! most likely to be this file's (`recommended`); the panel says it is
//! there, and it is fetched only when the viewer chooses it and says yes to
//! the download (`choose` with `confirmed`).

use crate::media::MediaClient;
use crate::player::PlayerManager;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Where the viewer's subtitle preference is kept, under the daemon's
/// `StateDirectory`.
pub const PREFERENCES_FILE: &str = "/var/lib/mediabox/subtitles.json";

/// Candidates of one language tried in turn when the automatic choice's
/// timing is rejected -- a subtitle for another release, or another film.
const ATTEMPTS: usize = 3;

/// How often a running sync is asked how it is going. Each question is a
/// line in the worker's journal; a sync takes tens of seconds.
#[cfg(not(test))]
const POLL: Duration = Duration::from_secs(5);
#[cfg(test)]
const POLL: Duration = Duration::from_millis(300);

/// A torrent's evidence arrives as the film plays; asked again this often.
const WAITING: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Embedded,
    External,
}

/// The worker's pre-filter answer for one external subtitle. The same
/// strings as `media/subtitles/eligibility.py`'s `Eligibility`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Eligibility {
    /// This film's timeline up to one offset: AutoSync may time it.
    AcceptTimelineCompatible,
    /// Only part of the film (CD1, a trailer's lines).
    RejectPartial,
    /// Another timebase (25/24, 23.976/24 ...): refused, not converted.
    RejectTimebaseMismatch,
    /// Another cut or release: a step, lines outside the film, broken timings.
    RejectWrongRelease,
    /// The same file as a candidate already tried.
    RejectDuplicate,
    /// Nothing could be told reliably: treated as a refusal.
    Inconclusive,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Preferences {
    /// None until the viewer has chosen anything: the player's own default
    /// is left alone rather than guessed over.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Canonical language code (`tr`, `en`, `pt-br`).
    #[serde(default)]
    pub language: Option<String>,
    /// Whether the last choice was a carried or a fetched subtitle; it only
    /// breaks a tie between the two in the same language.
    #[serde(default)]
    pub origin: Option<Origin>,
    /// "Otomatik eşitleme". Absent in files written before it existed, and
    /// then on: timing external subtitles is what those films had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_sync_enabled: Option<bool>,
    /// "AutoSync uyumsuz altyazıları göster". Absent in older files, and then
    /// off: the menu carries only what may fit the film.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_incompatible_subtitles: Option<bool>,
    /// "Tercih edilen ses dili", kept with the subtitle language: the two
    /// languages a film starts in. Absent until chosen, and then English,
    /// as Stremio's `audio_language` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_language: Option<String>,
}

impl Preferences {
    /// The language a film's sound is chosen in, canonical (`en`, `tr`).
    pub fn audio_language(&self) -> String {
        self.audio_language.clone().unwrap_or_else(|| "en".into())
    }

    /// As the interface's settings panel reads them.
    pub fn as_settings(&self) -> Value {
        json!({
            // "Tercih edilen altyazı dili".
            "subtitle_preference": self.language.clone().filter(|_| self.enabled == Some(true)),
            // "Kapalı" chosen, or nothing chosen yet: both name no language,
            // and only the first starts a film without one.
            "subtitle_chosen": self.enabled.is_some(),
            // "Otomatik eşitleme".
            "subtitle_auto_sync": self.auto_sync(),
            // "AutoSync uyumsuz altyazıları göster".
            "subtitle_show_incompatible": self.show_incompatible(),
            // "Tercih edilen ses dili", from the next film.
            "audio_language": self.audio_language(),
        })
    }

    pub fn auto_sync(&self) -> bool {
        self.auto_sync_enabled.unwrap_or(true)
    }

    pub fn show_incompatible(&self) -> bool {
        self.show_incompatible_subtitles.unwrap_or(false)
    }
}

/// One external subtitle the worker offered for this film.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub id: String,
    pub source: String,
    pub language: Option<String>,
    pub label: Option<String>,
    pub hash_match: bool,
    /// Who found it (`opensubtitles_com`, `opensubtitles_v3`), and the name
    /// the menu shows for it. None for one the stream carried.
    pub provider: Option<String>,
    pub provider_name: Option<String>,
    /// What the provider's own metadata already said against it, before
    /// anything was downloaded: a refusal, or nothing.
    pub metadata: Option<(Eligibility, Option<String>)>,
    /// Why it cannot be had now ("quota-exhausted"), if it cannot.
    pub unavailable: Option<String>,
    /// Loading it spends a download of a provider's daily quota.
    pub metered: bool,
    /// The provider's subtitle most likely to be this file's, by its
    /// metadata alone.
    pub recommended: bool,
}

/// The provider whose every download counts against a daily quota.
const METERED_PROVIDER: &str = "opensubtitles_com";

impl Candidate {
    /// Put on only by the viewer: what the metered provider found, kept from
    /// an earlier night or not. The automatic choice never takes it; it is
    /// offered (`offer`) and chosen from the menu.
    fn needs_viewer(&self) -> bool {
        self.metered || self.provider.as_deref() == Some(METERED_PROVIDER)
    }

    fn from_worker(value: &Value) -> Option<Self> {
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
        let metadata = value.get("eligibility").and_then(|verdict| {
            let result = serde_json::from_value(verdict.get("result")?.clone()).ok()?;
            Some((result, verdict.get("reason").and_then(Value::as_str).map(str::to_owned)))
        });
        Some(Self {
            id: value.get("id")?.as_str()?.to_owned(),
            source: value
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("addon_external")
                .to_owned(),
            language: value.get("language").and_then(Value::as_str).map(str::to_owned),
            label: value.get("label").and_then(Value::as_str).map(str::to_owned),
            hash_match: value.get("hashMatch").and_then(Value::as_bool).unwrap_or(false),
            provider: text("provider"),
            provider_name: text("providerName"),
            metadata: metadata.filter(|(result, _)| *result != Eligibility::AcceptTimelineCompatible),
            unavailable: text("unavailable"),
            // A worker that does not say is taken at its provider: what
            // OpenSubtitles.com finds costs a download unless said otherwise.
            metered: value
                .get("metered")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| text("provider").as_deref() == Some(METERED_PROVIDER)),
            recommended: value.get("recommended").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    /// The timing its metadata already settles: refused, from the metadata.
    fn metadata_timing(&self) -> Option<Timing> {
        let (eligibility, reason) = self.metadata.clone()?;
        Some(Timing {
            state: "rejected".into(),
            scale: 1.0,
            reason,
            eligibility: Some(eligibility),
            reference: Some("metadata".into()),
            ..Timing::default()
        })
    }
}

/// Where the worker's analysis of one candidate has got to.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Timing {
    /// analysing | waiting | applied | ready | rejected | failed
    pub state: String,
    pub model: Option<String>,
    pub offset: f64,
    pub scale: f64,
    pub confidence: f64,
    pub reason: Option<String>,
    /// The pre-filter's answer, once there is one.
    pub eligibility: Option<Eligibility>,
    /// What the timeline was compared with: embedded-picture, embedded-text,
    /// audio, none.
    pub reference: Option<String>,
    /// The canonical timebase equivalent the timeline follows ("1", "25/24").
    pub ratio: Option<String>,
    /// The pre-filter's own estimate of the offset (seconds).
    pub estimated_offset: Option<f64>,
    /// How many of the engine's windows agreed with `offset`.
    pub inliers: u64,
    /// Answered from what was kept, not worked out now.
    pub cached: bool,
}

impl Timing {
    fn as_json(&self) -> Value {
        json!({
            "state": self.state,
            "model": self.model,
            "offset": self.offset,
            "scale": self.scale,
            "confidence": self.confidence,
            "reason": self.reason,
            "eligibility": self.eligibility,
            "reference": self.reference,
            "ratio": self.ratio,
            "estimated_offset": self.estimated_offset,
            "cached": self.cached,
        })
    }

    fn analysing() -> Self {
        Timing { state: "analysing".into(), scale: 1.0, ..Timing::default() }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Loaded {
    key: String,
    url: String,
    mpv: i64,
    /// An OpenSubtitles.com file: put on only with the viewer's yes. Kept
    /// with the track, as a later search may no longer list its candidate.
    viewer: bool,
    /// When its last line ends, in seconds, as the worker read it.
    last: Option<f64>,
}

/// What is known about the subtitles of the film playing now.
#[derive(Debug, Default)]
struct Film {
    number: u64,
    session: String,
    candidates: Vec<Candidate>,
    loaded: HashMap<String, Loaded>,
    timing: HashMap<String, Timing>,
    /// The viewer has chosen during this film.
    manual: bool,
    /// The viewer has moved the delay of the subtitle that is on.
    manual_delay: bool,
    /// The viewer asked for the automatic timing in so many words: it is put
    /// on when it arrives, "Otomatik eşitleme" or not.
    requested: bool,
    /// The unified id of what is on, as this module last set it.
    selected: Option<String>,
    /// Automatic candidates already tried, in order.
    tried: Vec<String>,
    /// The automatic choice ended with subtitles off although the viewer
    /// asked for this language: nothing fetched fits this release and the
    /// file has no track in it. Cleared by anything put on.
    nothing_for: Option<String>,
    /// The automatic choice put the file's own track on, in this language:
    /// said once at the start of the film. Cleared by anything else put on.
    own_for: Option<String>,
    /// The automatic choice ended on a fetched subtitle AutoSync could not
    /// time, shown as it came: its id. Said once.
    untimed: Option<String>,
    /// The worker's subtitle providers and addons that are not taking part
    /// (name, state): `not-configured`, `quota-exhausted`, `suspended`,
    /// `failed`. Ones that answered are not listed.
    providers: Vec<(String, String)>,
    /// How many downloads the metered provider has left today, as it last
    /// said; None when it has not said.
    remaining: Option<i64>,
    /// The languages the providers were asked for, and what they were asked
    /// about, so a preferred language outside them is asked again.
    searched: Vec<String>,
    /// Languages a search failed for, not asked again by the automatic
    /// choice; a language the viewer chooses is asked again.
    unanswered: Vec<String>,
    asked: Option<(Option<mediabox_core::WatchRef>, Option<u64>)>,
    /// The fetched subtitle put on last: how many have been (each put-on its
    /// own, for the interface to say once), and for the metered provider's
    /// whether that put-on downloaded it (`downloaded`) or found it kept
    /// (`kept`) -- of that choice, not of an earlier one of the same file.
    chosen_seq: u64,
    chosen_had: Option<String>,
    /// Counts what decided the subtitle: the viewer's every choice and a
    /// change of the preferred language each move it on. A load or a choice
    /// begun at an older count is not put on when it ends: a newer decision
    /// was made meanwhile.
    turn: u64,
}

/// What the automatic choice comes to.
#[derive(Debug, Clone, PartialEq)]
pub enum Choice {
    /// Leave the player's own default: the viewer has never said.
    Leave,
    Off,
    Embedded(i64),
    External(String),
}

pub struct Subtitles {
    media: Arc<MediaClient>,
    player: Arc<PlayerManager>,
    preferences_file: PathBuf,
    preferences: Arc<Mutex<Preferences>>,
    /// Held across a write of the file: one at a time, each with what was
    /// chosen last, so the last one on the disk is the last choice.
    writing: Arc<Mutex<()>>,
    film: Mutex<Option<Film>>,
    catching_up: Mutex<CatchingUp>,
    /// `CatchingUp::turn`, for the one at it to hear that it has changed.
    turns: tokio::sync::watch::Sender<u64>,
    /// Held while a film is told of the settings: one at a time.
    telling: tokio::sync::Mutex<()>,
    /// Held from a file's being given to the player until it is in
    /// `Film::loaded`: nothing is stopped between the two, which would leave
    /// a track in the player that is nobody's.
    adding: tokio::sync::Mutex<()>,
    /// One change of the subtitle on at a time: its turn checked, mpv told,
    /// and what is on written, with nothing of another choice between.
    selecting: tokio::sync::Mutex<()>,
    /// The viewer's subtitle requests, one at a time in the order they
    /// came (tokio's mutex is first come, first served): each is checked,
    /// put to mpv and written before the next is looked at, so the later
    /// of two is the one that stands, and a refused or failed one leaves
    /// the next to find the decision as it was.
    viewer: tokio::sync::Mutex<()>,
    /// One search of the providers at a time, for the worker keeps one list
    /// of candidates per session: the answers are written in the order the
    /// searches were asked.
    searching: tokio::sync::Mutex<()>,
}

/// What a film has still to be told of the settings (`Subtitles::catch_up`).
#[derive(Debug, Default)]
struct CatchingUp {
    film: u64,
    language: bool,
    incompatible: bool,
    /// How many changes there have been: the last one is the one to tell.
    turn: u64,
}

/// A setting changed: whether there is a film now that is being told of it,
/// behind this answer, and why it is not on the disk where it is not. It is
/// in force either way until the control plane starts again.
#[derive(Debug, Clone, PartialEq)]
pub struct Kept {
    pub applying: bool,
    pub unsaved: Option<String>,
}

/// A write of the preferences on its way to the disk.
struct Writing(tokio::task::JoinHandle<Result<(), String>>);

impl Writing {
    async fn kept(self, applying: bool) -> Kept {
        let unsaved = self.0.await.unwrap_or_else(|error| Err(error.to_string())).err();
        if let Some(error) = &unsaved {
            eprintln!("mediaboxd-rs: subtitle preferences not saved: {error}");
        }
        Kept { applying, unsaved }
    }
}

impl Subtitles {
    pub fn new(media: Arc<MediaClient>, player: Arc<PlayerManager>, preferences_file: impl Into<PathBuf>) -> Arc<Self> {
        let preferences_file = preferences_file.into();
        let preferences = std::fs::read(&preferences_file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Arc::new(Self {
            media,
            player,
            preferences_file,
            preferences: Arc::new(Mutex::new(preferences)),
            writing: Arc::default(),
            film: Mutex::new(None),
            catching_up: Mutex::default(),
            turns: tokio::sync::watch::Sender::new(0),
            telling: tokio::sync::Mutex::default(),
            adding: tokio::sync::Mutex::default(),
            selecting: tokio::sync::Mutex::default(),
            viewer: tokio::sync::Mutex::default(),
            searching: tokio::sync::Mutex::default(),
        })
    }

    pub fn preferences(&self) -> Preferences {
        self.preferences.lock().unwrap().clone()
    }

    /// In force at once; on the disk when the answer is awaited.
    fn remember(&self, change: impl FnOnce(&mut Preferences)) -> Writing {
        change(&mut self.preferences.lock().unwrap());
        let path = self.preferences_file.clone();
        let (preferences, writing) = (Arc::clone(&self.preferences), Arc::clone(&self.writing));
        // Written off the runtime: /var/lib is a disk and this is a remote
        // press away from being asked again. What is written is read under the
        // writer's own lock: two presses may reach the disk in either order,
        // and both write the later one.
        Writing(tokio::task::spawn_blocking(move || {
            let _one = writing.lock().unwrap();
            let newest = preferences.lock().unwrap().clone();
            let text = serde_json::to_string_pretty(&newest).map_err(|error| error.to_string())?;
            crate::output::write_atomic(&path, &text)
        }))
    }

    fn with_film<T>(&self, number: u64, f: impl FnOnce(&mut Film) -> T) -> Option<T> {
        let mut film = self.film.lock().unwrap();
        film.as_mut().filter(|film| film.number == number).map(f)
    }

    // ------------------------------------------------------------ a new film

    /// A film has started here: find its subtitles and put the preferred one
    /// on. Runs in the background; the film does not wait for any of it.
    pub fn begin(
        self: &Arc<Self>,
        number: u64,
        session: String,
        watch: Option<mediabox_core::WatchRef>,
        duration: Option<u64>,
    ) {
        *self.film.lock().unwrap() = Some(Film {
            number,
            session: session.clone(),
            ..Film::default()
        });
        let this = Arc::clone(self);
        tokio::spawn(async move { this.settle(number, session, watch, duration).await });
    }

    /// A film taken up from a daemon before this one (`AppState::adopt_film`):
    /// the subtitle on it stays, as the viewer's own choice would. What can be
    /// fetched is looked for again, for the menu, and the files the player
    /// already has are known again by their address and title.
    pub fn adopt(
        self: &Arc<Self>,
        number: u64,
        session: String,
        watch: Option<mediabox_core::WatchRef>,
        duration: Option<u64>,
    ) {
        *self.film.lock().unwrap() = Some(Film {
            number,
            session: session.clone(),
            manual: true,
            ..Film::default()
        });
        let this = Arc::clone(self);
        tokio::spawn(async move {
            Arc::clone(&this).settle(number, session, watch, duration).await;
            this.know_loaded(number).await;
        });
    }

    async fn know_loaded(&self, number: u64) {
        let _whole = self.adding.lock().await;
        let _selecting = self.selecting.lock().await;
        let tracks = self.player.tracks().await;
        self.with_film(number, |film| {
            if film.selected.is_some() {
                return;
            }
            let mut on = "off".to_string();
            for track in tracks.iter().filter(|track| track.get("type").and_then(Value::as_str) == Some("sub")) {
                let text = |name: &str| track.get(name).and_then(Value::as_str);
                let Some(mpv) = track.get("id").and_then(Value::as_i64) else { continue };
                let mut id = format!("emb:{mpv}");
                if let Some(url) = text("external-filename").filter(|url| is_worker_file(url)) {
                    let key = url.rsplit('/').next().and_then(|name| name.split('.').next()).unwrap_or_default();
                    let Some(candidate) = film.candidates.iter().find(|candidate| {
                        !film.loaded.contains_key(&candidate.id)
                            && Some(title_for(candidate).as_str()) == text("title")
                            && canonical(candidate.language.as_deref()) == canonical(text("lang"))
                    }) else {
                        continue;
                    };
                    id = candidate.id.clone();
                    let loaded = Loaded { key: key.into(), url: url.into(), mpv, last: None, viewer: candidate.needs_viewer() };
                    film.loaded.insert(id.clone(), loaded);
                }
                if track.get("selected").and_then(Value::as_bool) == Some(true) {
                    on = id;
                }
            }
            film.selected = Some(on);
        });
    }

    async fn settle(
        self: Arc<Self>,
        number: u64,
        session: String,
        watch: Option<mediabox_core::WatchRef>,
        duration: Option<u64>,
    ) {
        // The file's own tracks are known once mpv has opened it.
        let mut tracks = Vec::new();
        for _ in 0..150 {
            if self.player.film() != number {
                return;
            }
            tracks = self.player.tracks().await;
            if !tracks.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let searching = self.searching.lock().await;
        let preferences = self.preferences();
        // Asked again for a language another search has answered for since:
        // that answer is the one decided on.
        let answered = preferences.language.as_ref().is_some_and(|language| {
            self.with_film(number, |film| film.searched.contains(language)).unwrap_or(false)
        });
        if let Some(watch) = watch.as_ref().filter(|_| !answered) {
            let mut languages: Vec<String> = preferences.language.iter().cloned().collect();
            for fallback in ["tr", "en"] {
                if !languages.iter().any(|code| code == fallback) {
                    languages.push(fallback.into());
                }
            }
            self.with_film(number, |film| {
                film.asked = Some((Some(watch.clone()), duration));
            });
            let body = json!({
                "sessionId": session,
                "type": watch.kind,
                "id": watch.id,
                "videoId": watch.video_id,
                // Only for a provider's last resort: a film with no IMDb or
                // TMDb identity is searched by name.
                "title": watch.name,
                "duration": duration,
                "languages": languages,
            });
            match self.media.subtitles_prepare(body).await {
                Ok(answer) => {
                    let candidates: Vec<Candidate> = answer
                        .get("candidates")
                        .and_then(Value::as_array)
                        .map(|list| list.iter().filter_map(Candidate::from_worker).collect())
                        .unwrap_or_default();
                    eprintln!(
                        "mediaboxd-rs: film {number}: {} external subtitles, video {}",
                        candidates.len(),
                        answer.pointer("/video/identity").and_then(Value::as_str).unwrap_or("?")
                    );
                    let providers = idle_providers(&answer);
                    if !providers.is_empty() {
                        eprintln!("mediaboxd-rs: film {number}: subtitle providers not taking part: {providers:?}");
                    }
                    self.with_film(number, |film| {
                        for candidate in &candidates {
                            if let Some(timing) = candidate.metadata_timing() {
                                film.timing.insert(candidate.id.clone(), timing);
                            }
                        }
                        film.candidates = candidates;
                        film.providers = providers;
                        film.remaining = remaining_downloads(&answer);
                        // What the list now answers for.
                        film.searched = languages.clone();
                        film.unanswered.clear();
                    });
                }
                Err(error) => {
                    eprintln!("mediaboxd-rs: film {number}: no external subtitles: {error}");
                    // Not answered: the list stays what it answered for; the
                    // automatic choice does not ask again for these.
                    self.with_film(number, |film| film.unanswered = languages.clone());
                }
            }
        }

        drop(searching);
        // Chosen by the viewer while the providers were asked: that stands.
        // A preferred language changed meanwhile was put on with what was
        // known then; this decision, with the candidates found, is newer.
        let Some(Some(turn)) = self.with_film(number, |film| {
            (!film.manual).then(|| {
                film.turn += 1;
                film.turn
            })
        }) else {
            return;
        };
        // The search took its time: what is wanted, and what the file
        // carries, as they are now. A language chosen meanwhile that the
        // providers were not asked for is asked for now, and decided then.
        let preferences = self.preferences();
        if watch.is_some()
            && let Some(language) = preferences.language.clone()
            && self
                .with_film(number, |film| !film.searched.contains(&language) && !film.unanswered.contains(&language))
                .unwrap_or(false)
        {
            let this = Arc::clone(&self);
            spawn_settle(this, number, session, watch, duration);
            return;
        }
        let fresh = self.player.tracks().await;
        if !fresh.is_empty() {
            tracks = fresh;
        }
        let Some(candidates) = self.with_film(number, |film| (film.turn == turn).then(|| usable(film))).flatten() else {
            return;
        };
        let choice = auto_choice(&preferences, &tracks, &candidates);
        // An external choice surveys the rest once it has settled.
        let external = matches!(choice, Choice::External(_));
        self.apply(number, choice, turn).await;
        if !external {
            spawn_survey(Arc::clone(&self), number);
        }
    }

    /// Put an automatically chosen external subtitle on and, with
    /// "Otomatik eşitleme" on, have it checked and timed. One that cannot be
    /// had (the provider's quota, the network) is passed over for the next
    /// of its language, as a refused one is.
    async fn try_external(self: &Arc<Self>, number: u64, id: String, turn: u64) {
        let mut id = id;
        loop {
            if !self.current(number, turn) {
                return;
            }
            // Never the automatic choice's, whoever passed it here.
            if self
                .with_film(number, |film| film.candidates.iter().any(|c| c.id == id && c.needs_viewer()))
                .unwrap_or(true)
            {
                eprintln!("mediaboxd-rs: film {number}: subtitle {id} is the viewer's to choose; not put on automatically");
                self.fall_back(number, turn).await;
                return;
            }
            self.with_film(number, |film| film.tried.push(id.clone()));
            if self.put_on(number, &id, false, turn).await {
                if self.preferences().auto_sync() {
                    spawn_timing(Arc::clone(self), number, id, Some(turn));
                }
                return;
            }
            let next = self
                .with_film(number, |film| {
                    if film.manual || film.turn != turn {
                        return None;
                    }
                    next_candidate(&film.candidates, &film.tried, &film.timing, &id)
                })
                .flatten();
            if self.with_film(number, |film| film.turn != turn).unwrap_or(true) {
                return;
            }
            match next {
                Some(next) => id = next,
                None => {
                    self.fall_back(number, turn).await;
                    return;
                }
            }
        }
    }

    /// Whether `turn` is still what decides the film's subtitle: nothing
    /// was chosen, nor the preferred language changed, since.
    fn current(&self, number: u64, turn: u64) -> bool {
        self.with_film(number, |film| film.turn == turn).unwrap_or(false)
    }

    /// Load (if need be) and select one external candidate. `confirmed`
    /// carries the viewer's yes to a download of the daily quota. `turn` is
    /// the decision it belongs to: not put on when something newer was
    /// decided while it was being had.
    async fn put_on(&self, number: u64, id: &str, confirmed: bool, turn: u64) -> bool {
        let Some((loaded, downloaded)) = self.load(number, id, confirmed).await else {
            return false;
        };
        let _selecting = self.selecting.lock().await;
        if self.with_film(number, |film| film.turn != turn).unwrap_or(true) {
            eprintln!("mediaboxd-rs: film {number}: subtitle {id} loaded after another choice; kept, not put on");
            return false;
        }
        let applied = self.with_film(number, |film| film.timing.get(id).cloned()).flatten();
        // mpv did not take it (the track gone): nothing is said to be on.
        if !self.player.select_subtitle(Some(loaded.mpv)).await {
            eprintln!("mediaboxd-rs: film {number}: mpv did not put subtitle {id} on");
            return false;
        }
        // A delay AutoSync worked out before (in the background, for a kept
        // one) is put on with it, as one worked out after would be.
        let ready = applied.as_ref().is_some_and(|timing| timing.state == "ready") && self.preferences().auto_sync();
        let delay = applied
            .as_ref()
            .filter(|timing| timing.state == "applied" || ready)
            .map_or(0.0, |timing| timing.offset);
        let timed = self.player.subtitle_timing(delay, 1.0).await;
        // "applied" says the delay is on: only when mpv took it.
        if let Some(timing) = applied.filter(|timing| timing.state == "applied" || ready) {
            let state = if timed { "applied" } else { "ready" };
            if timing.state != state {
                self.set_timing(number, id, Timing { state: state.into(), ..timing });
            }
        }
        // A newer decision made while mpv was told: that one's selection is
        // what stands, and it writes its own.
        self.with_film(number, |film| {
            if film.turn != turn {
                return false;
            }
            film.selected = Some(id.to_owned());
            film.manual_delay = false;
            film.nothing_for = None;
            film.own_for = None;
            film.untimed = None;
            film.chosen_seq += 1;
            let metered = film
                .candidates
                .iter()
                .any(|c| c.id == id && c.provider.as_deref() == Some(METERED_PROVIDER));
            film.chosen_had = metered.then(|| if downloaded { "downloaded" } else { "kept" }.to_string());
            true
        })
        .unwrap_or(false)
    }

    /// The subtitle in mpv, and whether this call downloaded it.
    async fn load(&self, number: u64, id: &str, confirmed: bool) -> Option<(Loaded, bool)> {
        if let Some(loaded) = self.with_film(number, |film| film.loaded.get(id).cloned()).flatten() {
            return Some((loaded, false));
        }
        let (session, candidate) = self.with_film(number, |film| {
            (film.session.clone(), film.candidates.iter().find(|c| c.id == id).cloned())
        })?;
        let candidate = candidate?;
        let answer = match self.media.subtitles_load(&session, id, confirmed).await {
            Ok(answer) => answer,
            Err(error) => {
                eprintln!("mediaboxd-rs: film {number}: subtitle {id} not loaded: {error}");
                let error = error.to_string();
                self.with_film(number, |film| {
                    // The provider's quota is used up: said beside every one
                    // still to be downloaded, not retried.
                    if error.contains("SUBTITLE_QUOTA_EXHAUSTED") {
                        film.remaining = Some(0);
                        quota_spent(film);
                        if let Some(candidate) = film.candidates.iter_mut().find(|c| c.id == id) {
                            candidate.unavailable = Some("quota-exhausted".into());
                        }
                    }
                    // What was kept is no longer: it costs a download again.
                    if error.contains("SUBTITLE_CONFIRMATION_REQUIRED")
                        && let Some(candidate) = film.candidates.iter_mut().find(|c| c.id == id)
                    {
                        candidate.metered = true;
                        // And with the day's used up, it cannot be had at all.
                        if film.remaining == Some(0) {
                            candidate.unavailable = Some("quota-exhausted".into());
                        }
                    }
                });
                // A download may have been spent before the file failed (its
                // link, its text): the quota as the provider has it now.
                if confirmed && candidate.provider.as_deref() == Some(METERED_PROVIDER) {
                    if let Ok(providers) = self.media.subtitles_providers().await {
                        let left = remaining_downloads(&providers);
                        self.with_film(number, |film| {
                            if left.is_some() {
                                film.remaining = left;
                            }
                            if left == Some(0) {
                                quota_spent(film);
                            }
                        });
                    }
                }
                return None;
            }
        };
        // The quota as the provider says it is now, whatever became of the
        // file: a download spent is spent even if mpv will not take it.
        self.with_film(number, |film| {
            if let Some(left) = answer.get("remainingDownloads").and_then(Value::as_i64) {
                film.remaining = Some(left);
            }
            if let Some(candidate) = film.candidates.iter_mut().find(|c| c.id == id)
                && answer.get("downloaded").is_some()
            {
                // Kept by the worker now: the next load asks nothing of it.
                candidate.metered = false;
            }
            if answer.get("quotaExhausted").and_then(Value::as_bool) == Some(true) || film.remaining == Some(0) {
                quota_spent(film);
            }
        });
        let url = answer.get("url").and_then(Value::as_str)?.to_owned();
        let key = answer.get("key").and_then(Value::as_str)?.to_owned();
        let downloaded = answer.get("downloaded").and_then(Value::as_bool).unwrap_or(false);
        let title = title_for(&candidate);
        let _whole = self.adding.lock().await;
        // Waited for while the next film began: this is not a file of its.
        if self.player.film() != number {
            return None;
        }
        // Added meanwhile by another load of the same subtitle (the survey,
        // the viewer): that one track, not a second.
        if let Some(loaded) = self.with_film(number, |film| film.loaded.get(id).cloned()).flatten() {
            return Some((loaded, downloaded));
        }
        let mpv = self
            .player
            .sub_add(&url, &title, candidate.language.as_deref())
            .await?;
        let last = answer.get("lastCue").and_then(Value::as_f64);
        let loaded = Loaded { key, url, mpv, last, viewer: candidate.needs_viewer() };
        self.with_film(number, |film| {
            film.loaded.insert(id.to_owned(), loaded.clone());
            // Could not be had once; had now, it can be timed.
            if film.timing.get(id).is_some_and(|t| t.state == "failed") {
                film.timing.remove(id);
            }
        })?;
        Some((loaded, downloaded))
    }

    // ---------------------------------------------------------- the timing

    /// Ask the worker where this subtitle's lines go, and put the answer into
    /// effect if it is still the one on and its delay is still nobody's.
    /// `automatic` is the turn of the automatic decision that put it on, or
    /// None for one the viewer chose or one only checked: a refused one
    /// moves on to the next candidate only while that decision stands.
    async fn time(self: Arc<Self>, number: u64, id: String, automatic: Option<u64>) {
        let Some(key) = self
            .with_film(number, |film| film.loaded.get(&id).map(|l| l.key.clone()))
            .flatten()
        else {
            return;
        };
        let Some(session) = self.with_film(number, |film| film.session.clone()) else {
            return;
        };
        if automatic.is_some() {
            // The same file as one already tried, under another addon's id:
            // it was answered once and the answer would be the same.
            let twin = self
                .with_film(number, |film| {
                    film.tried
                        .iter()
                        .filter(|tried| tried.as_str() != id)
                        .any(|tried| film.loaded.get(tried).is_some_and(|l| l.key == key))
                })
                .unwrap_or(false);
            if twin {
                self.set_timing(
                    number,
                    &id,
                    Timing {
                        state: "rejected".into(),
                        scale: 1.0,
                        reason: Some("duplicate".into()),
                        eligibility: Some(Eligibility::RejectDuplicate),
                        ..Timing::default()
                    },
                );
                self.move_on(number, &id, automatic).await;
                return;
            }
        }
        self.set_timing(number, &id, Timing::analysing());
        loop {
            if self.player.film() != number {
                return;
            }
            let duration = self
                .player
                .property("duration")
                .await
                .and_then(|value| value.as_f64())
                .filter(|seconds| *seconds > 0.0);
            let position = self.player.position().await;
            let body = json!({
                "sessionId": session,
                "key": key,
                "duration": duration,
                "position": position,
            });
            let mut job = match self.media.subtitles_sync(body).await {
                Ok(job) => job,
                Err(error) => {
                    eprintln!("mediaboxd-rs: film {number}: subtitle sync not started: {error}");
                    self.set_timing(number, &id, Timing { state: "failed".into(), ..Timing::analysing() });
                    return;
                }
            };
            let job_id = job.get("job").and_then(Value::as_str).unwrap_or_default().to_owned();
            while job.get("state").and_then(Value::as_str) == Some("running") {
                tokio::time::sleep(POLL).await;
                if self.player.film() != number {
                    return;
                }
                match self.media.subtitles_job(&job_id).await {
                    Ok(next) => job = next,
                    Err(_) => {
                        self.set_timing(number, &id, Timing { state: "failed".into(), scale: 1.0, ..Timing::default() });
                        return;
                    }
                }
            }
            match job.get("state").and_then(Value::as_str) {
                Some("waiting") => {
                    self.set_timing(number, &id, timing_from(&job, "waiting"));
                    tokio::time::sleep(WAITING).await;
                    continue;
                }
                Some("done") => {
                    self.settled(number, &id, &job, automatic).await;
                    return;
                }
                _ => {
                    self.set_timing(number, &id, timing_from(&job, "failed"));
                    return;
                }
            }
        }
    }

    fn set_timing(&self, number: u64, id: &str, timing: Timing) {
        self.with_film(number, |film| {
            film.timing.insert(id.to_owned(), timing);
        });
    }

    async fn settled(self: &Arc<Self>, number: u64, id: &str, job: &Value, automatic: Option<u64>) {
        // Only ever a delay: the worker answers nothing else for a subtitle
        // it accepted, and nothing at all for one it did not.
        let delay = job
            .get("apply")
            .filter(|apply| apply.get("kind").and_then(Value::as_str) == Some("properties"))
            .and_then(|apply| apply.get("subDelay"))
            .and_then(Value::as_f64);
        let Some(delay) = delay else {
            self.set_timing(number, id, timing_from(job, "rejected"));
            self.move_on(number, id, automatic).await;
            self.withdraw(number, Some(id)).await;
            return;
        };
        let timing = Timing { offset: delay, scale: 1.0, ..timing_from(job, "applied") };
        // Put on with the subtitle's changes held: one put on meanwhile is not
        // given this one's delay.
        let _selecting = self.selecting.lock().await;
        let (on, by_hand, requested) = self
            .with_film(number, |film| (film.selected.as_deref() == Some(id), film.manual_delay, film.requested))
            .unwrap_or((false, true, false));
        // Turned off while it was being worked out: kept, and put on only
        // when asked for.
        let allowed = self.preferences().auto_sync() || requested;
        // "applied" only when mpv took the delay; otherwise it is still ready.
        let applied = on && !by_hand && allowed && self.player.subtitle_timing(timing.offset, 1.0).await;
        let state = if applied { "applied" } else { "ready" };
        self.set_timing(number, id, Timing { state: state.into(), ..timing });
        if automatic.is_some() {
            spawn_survey(Arc::clone(self), number);
        }
    }

    /// With "AutoSync uyumsuz altyazıları göster" off, a subtitle AutoSync
    /// refused is not left on the screen, whoever put it on.
    /// `id`, or whatever is on when None -- read with the subtitle's changes
    /// held, so one put on meanwhile is the one looked at.
    async fn withdraw(&self, number: u64, id: Option<&str>) {
        if self.preferences().show_incompatible() {
            return;
        }
        // Looked at again with the subtitle's changes held: one chosen
        // meanwhile is not taken off for this one.
        let _selecting = self.selecting.lock().await;
        let on = self
            .with_film(number, |film| {
                let selected = film.selected.clone()?;
                let off = id.is_none_or(|id| id == selected) && incompatible(film.timing.get(&selected));
                off.then_some(selected)
            })
            .flatten();
        if let Some(id) = on {
            eprintln!("mediaboxd-rs: film {number}: subtitle {id} is incompatible, taken off");
            if self.player.select_subtitle(None).await {
                self.with_film(number, |film| film.selected = Some("off".into()));
            } else {
                eprintln!("mediaboxd-rs: film {number}: mpv did not take the refused subtitle off");
            }
        }
    }

    /// With "Otomatik eşitleme" on, every fetched subtitle in the preferred
    /// language is checked, not only the first that fits: the menu then says
    /// of each whether it fits. One at a time, once the automatic choice has
    /// settled; none of them is put on.
    async fn survey(self: Arc<Self>, number: u64) {
        let mut skipped: Vec<String> = Vec::new();
        loop {
            let preferences = self.preferences();
            if !preferences.auto_sync() || preferences.enabled != Some(true) || self.player.film() != number {
                return;
            }
            let Some(language) = preferences.language else {
                return;
            };
            let next = self.with_film(number, |film| {
                let busy = film.timing.values().any(|t| t.state == "analysing" || t.state == "waiting");
                let next = film
                    .candidates
                    .iter()
                    .find(|c| {
                        c.language.as_deref() == Some(language.as_str())
                            && c.unavailable.is_none()
                            && !c.metered
                            && !film.timing.contains_key(&c.id)
                            && !film.tried.contains(&c.id)
                            && !skipped.contains(&c.id)
                    })
                    .map(|c| c.id.clone());
                (busy, next)
            });
            match next {
                None | Some((_, None)) => return,
                Some((true, Some(_))) => tokio::time::sleep(POLL).await,
                Some((false, Some(id))) => {
                    eprintln!("mediaboxd-rs: film {number}: checking subtitle {id} as well");
                    if self.load(number, &id, false).await.is_some() {
                        Arc::clone(&self).time(number, id, None).await;
                    } else {
                        // Answered, if not as hoped: it holds up nothing said
                        // of the others.
                        self.set_timing(number, &id, Timing { state: "failed".into(), scale: 1.0, ..Timing::default() });
                        skipped.push(id);
                    }
                }
            }
        }
    }

    /// A timing nobody could find, or a subtitle that does not fit this film:
    /// an automatic choice moves on to the next of its language; one the
    /// viewer made stays exactly as it is, untimed.
    async fn move_on(self: &Arc<Self>, number: u64, id: &str, automatic: Option<u64>) {
        let Some(turn) = automatic else {
            return;
        };
        // Only while the decision that put it on stands: a newer one (the
        // viewer's, or another language) is not undone by an old answer.
        let Some(Some(next)) = self.with_film(number, |film| {
            if film.manual || film.turn != turn || film.selected.as_deref() != Some(id) {
                return None;
            }
            Some(next_candidate(&film.candidates, &film.tried, &film.timing, id))
        }) else {
            return;
        };
        match next {
            Some(next) => {
                eprintln!("mediaboxd-rs: film {number}: subtitle {id} does not fit, trying {next}");
                self.try_external(number, next, turn).await;
            }
            None => self.fall_back(number, turn).await,
        }
    }

    /// Every automatic candidate was tried and none was accepted. A subtitle
    /// shown not to fit is never what is left on: the film's own text track
    /// in the language, else -- only with "AutoSync uyumsuz altyazıları
    /// göster" on -- one whose fit could not be told (untimed, as it came)
    /// and that the engine did not place on another rate, else nothing.
    ///
    /// No timing the engine did not accept is put on. An estimate of one it
    /// refused was once (Carmen, 2026-10-18: -18.12 s from 3 of 31 windows);
    /// Mary and Max (2026-12-21) had one put on at -0.25 s whose windows
    /// followed 24 against 23.976, and the lines ran 2.7 s ahead at the
    /// middle and 5.4 s at the end. What is timed is what AutoSync accepted.
    async fn fall_back(self: &Arc<Self>, number: u64, turn: u64) {
        // The automatic choice is over: the rest of the language is checked.
        spawn_survey(Arc::clone(self), number);
        let show = self.preferences().show_incompatible();
        let Some((manual, undecided)) = self.with_film(number, |film| {
            let open: Vec<&String> = film
                .tried
                .iter()
                .filter(|tried| film.loaded.contains_key(tried.as_str()) && !known_bad(film.timing.get(tried.as_str())))
                .collect();
            let last = |id: &String| film.loaded.get(id.as_str()).and_then(|loaded| loaded.last);
            // One the engine placed on another rate runs away from the
            // speech however it is shown: it is not left on untimed either.
            let undecided: Vec<(String, Option<f64>)> = open
                .iter()
                .filter(|_| show)
                .filter(|id| !on_another_rate(film.timing.get(id.as_str())))
                .map(|id| ((*id).clone(), last(id)))
                .collect();
            (film.manual || film.turn != turn, undecided)
        }) else {
            return;
        };
        if manual {
            return;
        }
        // Which of them, when there is a choice: the film's length is asked
        // for only then.
        let duration = if undecided.len() > 1 {
            self.player
                .property("duration")
                .await
                .and_then(|value| value.as_f64())
                .filter(|seconds| *seconds > 0.0)
        } else {
            None
        };
        let tracks = self.player.tracks().await;
        if !self.current(number, turn) {
            return;
        }
        let preferences = self.preferences();
        let own = fallback_choice(&preferences, &tracks);
        let choice = match (own, undecided_to_show(&undecided, duration)) {
            (Choice::Embedded(track), _) => Choice::Embedded(track),
            (_, Some(undecided)) => {
                eprintln!("mediaboxd-rs: film {number}: no subtitle could be timed; showing {undecided} untimed");
                let on = self.with_film(number, |film| film.selected.as_deref() == Some(undecided.as_str()));
                if on != Some(true) && !self.put_on(number, &undecided, false, turn).await {
                    return;
                }
                self.with_film(number, |film| {
                    if film.turn == turn {
                        film.untimed = Some(undecided);
                    }
                });
                return;
            }
            (choice, None) => choice,
        };
        eprintln!("mediaboxd-rs: film {number}: no fetched subtitle fits; {choice:?}");
        if !self.with_film(number, |film| film.manual).unwrap_or(true) {
            self.apply_own(number, choice, turn).await;
        }
    }

    // ------------------------------------------------------- the viewer

    /// The viewer chose `id` from the menu. A metered one is only fetched
    /// when the viewer said yes to the download (`confirmed`); without it
    /// nothing changes.
    /// `confirmed`: the viewer's yes to this one; `download`: and to a
    /// download of the day's quota for it.
    pub async fn choose(self: &Arc<Self>, id: &str, confirmed: bool, download: bool) -> bool {
        // The film it was asked for: one waiting while the next film began
        // is not that film's.
        let number = self.player.film();
        let _viewer = self.viewer.lock().await;
        if self.player.film() != number {
            eprintln!("mediaboxd-rs: film {number}: ended while subtitle {id} waited; not chosen");
            return false;
        }
        // The decision this request is made against: one the film makes by
        // itself while it is checked below (a search settling) wins, and
        // this one changes nothing.
        let asked_at = self.with_film(number, |film| film.turn);
        let (unasked, unavailable) = self
            .with_film(number, |film| {
                let candidate = film.candidates.iter().find(|c| c.id == id);
                (
                    // OpenSubtitles.com's, kept or not: the viewer says yes
                    // to each, whoever asks (the television, the web, ctl).
                    candidate.is_some_and(|c| c.needs_viewer()),
                    candidate.is_some_and(|c| c.unavailable.is_some()),
                )
            })
            .unwrap_or((false, false));
        // Nothing changes for what cannot be had, nor for a download the
        // viewer has not said yes to.
        if unavailable {
            eprintln!("mediaboxd-rs: film {number}: subtitle {id} cannot be had now");
            return false;
        }
        if unasked && !confirmed {
            eprintln!("mediaboxd-rs: film {number}: subtitle {id} needs the viewer's yes and was not confirmed");
            return false;
        }
        // An OpenSubtitles.com file already in mpv is not the film's own:
        // chosen by its own id, with the viewer's yes. Refused before
        // anything of the film's decision is touched, as is an `emb:` that
        // names no track.
        if let Some(number_part) = id.strip_prefix("emb:") {
            let Ok(track) = number_part.parse::<i64>() else {
                eprintln!("mediaboxd-rs: film {number}: {id} names no track");
                return false;
            };
            if self.track_needs_viewer(track).await {
                eprintln!("mediaboxd-rs: film {number}: track {track} needs the viewer's yes; not chosen as {id}");
                return false;
            }
        }
        // A fetched one that is not in the list, or that the menu leaves out
        // (refused, incompatible hidden): refused, the film's decision
        // untouched.
        if id != "off" && !id.starts_with("emb:") {
            let known = self
                .with_film(number, |film| film.candidates.iter().any(|c| c.id == id))
                .unwrap_or(false);
            let hidden = !self.preferences().show_incompatible()
                && self.with_film(number, |film| incompatible(film.timing.get(id))).unwrap_or(false);
            if !known || hidden {
                return false;
            }
        }
        let turn = match self.with_film(number, |film| {
            if Some(film.turn) != asked_at {
                return None;
            }
            film.manual = true;
            film.manual_delay = false;
            film.nothing_for = None;
            film.turn += 1;
            Some(film.turn)
        }) {
            Some(Some(turn)) => turn,
            Some(None) => {
                eprintln!("mediaboxd-rs: film {number}: a newer subtitle decision came first; {id} not chosen");
                return false;
            }
            None => {
                // A film nobody began (the web interface's): still the
                // viewer's -- only while it is still the one playing, and
                // never over the record of the film playing now (one begun
                // while this was checked); an ended film's record goes.
                let mut film = self.film.lock().unwrap();
                let playing = self.player.film();
                let current = film.as_ref().is_some_and(|f| f.number == playing);
                if current || asked_at.is_some() || playing != number {
                    eprintln!("mediaboxd-rs: film {number}: no longer the film playing; {id} not chosen");
                    return false;
                }
                *film = Some(Film { number, manual: true, ..Film::default() });
                0
            }
        };
        if id == "off" {
            let _selecting = self.selecting.lock().await;
            if !self.current(number, turn) {
                return false;
            }
            let done = self.player.select_subtitle(None).await;
            if done {
                self.with_film(number, |film| film.selected = Some("off".into()));
            }
            return done;
        }
        if let Some(track) = id.strip_prefix("emb:").and_then(|n| n.parse::<i64>().ok()) {
            let _selecting = self.selecting.lock().await;
            if !self.current(number, turn) {
                return false;
            }
            let done = self.player.select_subtitle(Some(track)).await;
            if done {
                self.player.subtitle_timing(0.0, 1.0).await;
                self.with_film(number, |film| film.selected = Some(id.to_owned()));
            }
            return done;
        }
        if !self.put_on(number, id, download, turn).await {
            return false;
        }
        // The viewer's pick is final: it stays on whatever the answer is.
        // Checked and timed only with "Otomatik eşitleme" on -- even when
        // the film has an embedded track in the preferred language, which
        // then serves as the timing reference and nothing more.
        let untimed = self
            .with_film(number, |film| !film.timing.contains_key(id))
            .unwrap_or(false);
        if untimed && self.preferences().auto_sync() {
            spawn_timing(Arc::clone(self), number, id.to_owned(), None);
        }
        true
    }

    /// The viewer picked a track by the player's number (the older request):
    /// `pick` tells mpv, with the subtitle's changes held, and what is on is
    /// written only when it did.
    /// Whether mpv's track is an OpenSubtitles.com subtitle already in it
    /// (kept, or checked in the background): chosen only through
    /// `choose`, with the viewer's yes, never by its track number.
    ///
    /// A file of the worker's that mpv has and this module has no record of
    /// (added, then the track list could not be read, or not yet recorded)
    /// is taken to be one: nothing it is known to be says otherwise.
    pub async fn track_needs_viewer(&self, track: i64) -> bool {
        let number = self.player.film();
        let known = self
            .with_film(number, |film| {
                film.loaded.values().find(|loaded| loaded.mpv == track).map(|loaded| loaded.viewer)
            })
            .flatten();
        if let Some(viewer) = known {
            return viewer;
        }
        // Allowed only when mpv's list, read now, has it as a subtitle that is
        // not the worker's: a list that cannot be read, or a number not in
        // it, is refused.
        let tracks = self.player.tracks().await;
        let free = tracks.iter().any(|t| {
            t.get("id").and_then(Value::as_i64) == Some(track)
                && t.get("type").and_then(Value::as_str) == Some("sub")
                && !t.get("external-filename").and_then(Value::as_str).is_some_and(is_worker_file)
        });
        !free
    }

    pub async fn choose_track<F>(&self, track: i64, pick: F) -> bool
    where
        F: std::future::Future<Output = bool>,
    {
        // As `choose`: checked against the decision it was asked at, and an
        // OpenSubtitles.com file never by its number.
        let number = self.player.film();
        let _viewer = self.viewer.lock().await;
        if self.player.film() != number {
            eprintln!("mediaboxd-rs: film {number}: ended while track {track} waited; not chosen");
            return false;
        }
        let asked_at = self.with_film(number, |film| film.turn);
        if track >= 0 && self.track_needs_viewer(track).await {
            eprintln!("mediaboxd-rs: subtitle track {track} needs the viewer's yes; not chosen by number");
            return false;
        }
        let _selecting = self.selecting.lock().await;
        if self.player.film() != number || self.with_film(number, |film| film.turn) != asked_at {
            eprintln!("mediaboxd-rs: film {number}: a newer subtitle decision came first; track {track} not chosen");
            return false;
        }
        let moved = pick.await;
        // Written only once mpv has it, and only while the decision it was
        // asked at still stands: a failed choice touches nothing, and a
        // newer decision made meanwhile is left as it is.
        if moved {
            self.chose_track(number, asked_at, track);
        }
        moved
    }

    /// What `choose_track` writes, in one go, while its decision stands.
    fn chose_track(&self, number: u64, asked_at: Option<u64>, track: i64) {
        self.with_film(number, |film| {
            if Some(film.turn) != asked_at {
                return;
            }
            film.manual = true;
            film.manual_delay = false;
            film.turn += 1;
            let found = film.loaded.iter().find(|(_, l)| l.mpv == track).map(|(id, _)| id.clone());
            film.selected = Some(if track < 0 {
                "off".into()
            } else {
                found.unwrap_or_else(|| format!("emb:{track}"))
            });
        });
    }

    /// The settings panel's "Tercih edilen altyazı dili" was changed: kept
    /// for every film from now on, and put into effect on this one.
    ///
    /// The preference is only ever written here. A subtitle picked from the
    /// panel during a film is that film's business and leaves it alone.
    ///
    /// Answered once it is kept. The film is told behind the answer: a player
    /// that does not answer, or a subtitle that takes its time to be fetched,
    /// holds up neither the next setting nor the disk.
    pub async fn set_preference(self: &Arc<Self>, language: Option<String>) -> Kept {
        let language = canonical(language.as_deref());
        let writing = self.remember(|p| {
            p.enabled = Some(language.is_some());
            if language.is_some() {
                p.language = language.clone();
            }
        });
        let number = self.player.film();
        // Asked for in so many words: the automatic choice is the viewer's
        // own again for this film.
        let playing = self.with_film(number, |film| film.manual = false).is_some();
        if playing {
            self.catch_up(number, |behind| behind.language = true);
        }
        writing.kept(playing).await
    }

    /// Have film `number` told of a setting, as it is kept by then. One at a
    /// time: told of a later change, the one at it stops where it is waiting
    /// -- on the worker's file, on the player -- and leaves what it had to do
    /// to the next. So the last choice is what the film ends with, and waits
    /// for none before it.
    fn catch_up(self: &Arc<Self>, number: u64, changed: impl FnOnce(&mut CatchingUp)) {
        let turn = {
            let mut behind = self.catching_up.lock().unwrap();
            // The next film has begun since: it starts with what is kept,
            // and what it is being told is not to be stopped for this.
            if self.player.film() != number {
                return;
            }
            if behind.film != number {
                (behind.film, behind.language, behind.incompatible) = (number, false, false);
            }
            changed(&mut behind);
            behind.turn += 1;
            self.turns.send_replace(behind.turn);
            behind.turn
        };
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let _one = this.telling.lock().await;
            let (language, incompatible) = {
                let behind = this.catching_up.lock().unwrap();
                if behind.turn != turn {
                    return;
                }
                (behind.language, behind.incompatible)
            };
            let mut turns = this.turns.subscribe();
            tokio::select! {
                () = this.tell(number, language, incompatible) => {}
                _ = async {
                    let _ = turns.wait_for(|now| *now != turn).await;
                    this.adding.lock().await
                } => return,
            }
            let mut behind = this.catching_up.lock().unwrap();
            if behind.turn == turn {
                (behind.language, behind.incompatible) = (false, false);
            }
        });
    }

    async fn tell(self: &Arc<Self>, number: u64, language: bool, incompatible: bool) {
        if language {
            self.put_preferred_on(number).await;
        }
        if incompatible {
            self.withdraw(number, None).await;
        }
    }

    /// The preferred subtitle, on the film playing now.
    async fn put_preferred_on(self: &Arc<Self>, number: u64) {
        // Another film, which starts with what is kept; or a subtitle picked
        // by hand since, which is newer than the setting.
        if self.player.film() != number {
            return;
        }
        let Some(Some((candidates, turn))) = self.with_film(number, |film| {
            (!film.manual).then(|| {
                film.tried.clear();
                film.turn += 1;
                (usable(film), film.turn)
            })
        }) else {
            return;
        };
        // A language the providers were not asked for: asked now, and the
        // answer decides (`settle`).
        let preferences = self.preferences();
        let again = self
            .with_film(number, |film| {
                let language = preferences.language.as_ref()?;
                // Chosen by the viewer: asked again even if it failed once.
                film.unanswered.clear();
                if film.searched.contains(language) {
                    return None;
                }
                let (watch, duration) = film.asked.clone()?;
                Some((film.session.clone(), watch, duration))
            })
            .flatten();
        if let Some((session, watch, duration)) = again {
            let this = Arc::clone(self);
            spawn_settle(this, number, session, watch, duration);
            return;
        }
        let tracks = self.player.tracks().await;
        if !self.current(number, turn) {
            return;
        }
        let choice = auto_choice(&preferences, &tracks, &candidates);
        let external = matches!(choice, Choice::External(_));
        self.apply(number, choice, turn).await;
        if !external {
            spawn_survey(Arc::clone(self), number);
        }
    }

    async fn apply(self: &Arc<Self>, number: u64, choice: Choice, turn: u64) {
        match choice {
            Choice::External(id) => self.try_external(number, id, turn).await,
            other => self.apply_own(number, other, turn).await,
        }
    }

    /// `apply` for everything but a fetched subtitle, for the decision
    /// `turn`: nothing, when a newer one was made.
    async fn apply_own(&self, number: u64, choice: Choice, turn: u64) {
        let _selecting = self.selecting.lock().await;
        if !self.current(number, turn) {
            return;
        }
        match choice {
            Choice::Leave | Choice::External(_) => {}
            Choice::Off => {
                if !self.player.select_subtitle(None).await {
                    eprintln!("mediaboxd-rs: film {number}: mpv did not turn the subtitle off");
                    return;
                }
                // Off although a language was asked for: said, not silent.
                let preferences = self.preferences();
                let wanted = preferences.language.filter(|_| preferences.enabled == Some(true));
                self.with_film(number, |film| {
                    if film.turn == turn {
                        film.selected = Some("off".into());
                        film.nothing_for = wanted;
                        film.own_for = None;
                    }
                });
            }
            Choice::Embedded(id) => {
                if !self.player.select_subtitle(Some(id)).await {
                    eprintln!("mediaboxd-rs: film {number}: mpv did not put track {id} on");
                    return;
                }
                self.player.subtitle_timing(0.0, 1.0).await;
                // Only ever the preferred language's own track (`auto_choice`).
                let language = self.preferences().language;
                self.with_film(number, |film| {
                    if film.turn == turn {
                        film.selected = Some(format!("emb:{id}"));
                        film.nothing_for = None;
                        film.own_for = language;
                    }
                });
            }
        }
    }

    /// "Otomatik eşitleme" was turned on or off in the settings panel: kept
    /// for every film from now on. Turned on during a film, the external
    /// subtitle that is on is checked and timed now.
    pub async fn set_auto_sync(self: &Arc<Self>, enabled: bool) -> Kept {
        let writing = self.remember(|p| p.auto_sync_enabled = Some(enabled));
        let number = self.player.film();
        let playing = self.with_film(number, |_| ()).is_some();
        if !enabled {
            return writing.kept(playing).await;
        }
        let waiting = self
            .with_film(number, |film| {
                let selected = film.selected.clone().filter(|id| id.starts_with("ext:"))?;
                (!film.timing.contains_key(&selected)).then(|| (selected, (!film.manual).then_some(film.turn)))
            })
            .flatten();
        let chained = matches!(waiting, Some((_, Some(_))));
        if let Some((id, automatic)) = waiting {
            spawn_timing(Arc::clone(self), number, id, automatic);
        }
        // An automatic one surveys the rest once it has settled.
        if !chained {
            spawn_survey(Arc::clone(self), number);
        }
        writing.kept(playing).await
    }

    /// Keep "Tercih edilen ses dili". The next film's sound is chosen in it;
    /// `None` for a language that is no language.
    pub async fn set_audio_language(&self, language: &str) -> Option<Kept> {
        let language = canonical(Some(language))?;
        Some(self.remember(|p| p.audio_language = Some(language)).kept(false).await)
    }

    /// "AutoSync uyumsuz altyazıları göster" was turned on or off: kept for
    /// every film, and the menu reads it on its next look. Turned off during
    /// a film, an incompatible subtitle that is on is taken off.
    pub async fn set_show_incompatible(self: &Arc<Self>, enabled: bool) -> Kept {
        let writing = self.remember(|p| p.show_incompatible_subtitles = Some(enabled));
        let number = self.player.film();
        let playing = self.with_film(number, |_| ()).is_some();
        if playing && !enabled {
            self.catch_up(number, |behind| behind.incompatible = true);
        }
        writing.kept(playing).await
    }

    /// The viewer moved the delay: automatic timing keeps off it from here.
    pub fn delay_moved(&self) {
        let number = self.player.film();
        self.with_film(number, |film| film.manual_delay = true);
    }

    /// Put the automatic timing back on the subtitle that is on: the
    /// viewer's own request, honoured whether "Otomatik eşitleme" is on or
    /// not. A subtitle the worker refused stays as it is.
    pub async fn auto_sync(self: &Arc<Self>) -> bool {
        let number = self.player.film();
        let Some((selected, timing)) = self
            .with_film(number, |film| {
                film.manual_delay = false;
                film.requested = true;
                let selected = film.selected.clone()?;
                Some((selected.clone(), film.timing.get(&selected).cloned()))
            })
            .flatten()
        else {
            return false;
        };
        if !selected.starts_with("ext:") {
            return false;
        }
        match timing {
            // Shown not to fit: stays on as the viewer's choice, untimed.
            Some(timing) if known_bad(Some(&timing)) => false,
            Some(timing) if timing.state == "applied" || timing.state == "ready" => {
                let _selecting = self.selecting.lock().await;
                if self.with_film(number, |film| film.selected.as_deref() != Some(selected.as_str())).unwrap_or(true) {
                    return false;
                }
                if !self.player.subtitle_timing(timing.offset, 1.0).await {
                    return false;
                }
                self.set_timing(number, &selected, Timing { state: "applied".into(), ..timing });
                true
            }
            Some(timing) if timing.state == "analysing" || timing.state == "waiting" => true,
            _ => {
                spawn_timing(Arc::clone(self), number, selected, None);
                true
            }
        }
    }

    // ------------------------------------------------------------ reading

    /// The one list the menu shows: the file's tracks and the external
    /// candidates, loaded or not, each with where it came from.
    pub fn unified(&self, tracks: &[Value]) -> Value {
        let number = self.player.film();
        let film = self.film.lock().unwrap();
        let film = film.as_ref().filter(|film| film.number == number);
        let show = self.preferences().show_incompatible();
        Value::Array(unify(
            tracks,
            film.map(|film| (&film.candidates, &film.loaded, &film.timing)),
            show,
        ))
    }

    /// Why the film has no subtitle on although one was asked for, and the
    /// providers not taking part -- for the panel to say.
    ///
    /// `outcome`: `no-match` when candidates in the language were found and
    /// none fits this release (refused for its cut or timebase, or untimed
    /// with incompatible ones hidden); `none-found` when there was none in
    /// the language at all; null otherwise, and as soon as one in the
    /// language turns out to fit.
    pub fn status(&self) -> Value {
        let number = self.player.film();
        let film = self.film.lock().unwrap();
        let Some(film) = film.as_ref().filter(|film| film.number == number) else {
            return json!({"outcome": null, "language": null, "own": null, "own_ready": 0, "own_providers": [], "chosen": null, "untimed": null, "offer": null, "remaining": null, "providers": []});
        };
        let providers: Vec<Value> = film
            .providers
            .iter()
            .map(|(name, state)| json!({"name": name, "state": state}))
            .collect();
        // The metered provider's recommended subtitle in the preferred
        // language, not fetched: said once, for the viewer to choose from
        // the menu -- while the film's own is on, or nothing is, not while a
        // fetched one is being tried or is on.
        let preferences = self.preferences();
        let wanted = preferences.language.as_deref().filter(|_| preferences.enabled == Some(true));
        let settled = match film.selected.as_deref() {
            Some(selected) if selected == "off" || selected.starts_with("emb:") => true,
            Some(_) => false,
            None => film.nothing_for.is_some(),
        };
        let offer = wanted
            .filter(|_| !film.manual && settled)
            .and_then(|language| {
                film.candidates.iter().find(|c| {
                    c.recommended
                        && c.needs_viewer()
                        && c.unavailable.is_none()
                        // Shown by AutoSync not to fit: not offered; nor one
                        // the menu leaves out (refused, incompatible hidden).
                        && !known_bad(film.timing.get(&c.id))
                        && (preferences.show_incompatible() || !incompatible(film.timing.get(&c.id)))
                        && c.language.as_deref() == Some(language)
                        && film.selected.as_deref() != Some(c.id.as_str())
                })
            })
            .map(|c| json!({"id": c.id, "language": c.language, "provider_name": c.provider_name, "title": c.label}));
        // Waiting for the viewer's yes is not "nothing fits": said as the
        // offer, not as both.
        let outcome = film.nothing_for.as_deref().filter(|_| offer.is_none()).and_then(|language| {
            let of_language: Vec<&Candidate> =
                film.candidates.iter().filter(|c| c.language.as_deref() == Some(language)).collect();
            let fits = of_language.iter().any(|c| {
                film.timing
                    .get(&c.id)
                    .is_some_and(|timing| timing.state == "ready" || timing.state == "applied")
            });
            match (film.selected.as_deref(), fits, of_language.is_empty()) {
                (Some("off"), false, false) => Some(("no-match", language)),
                (Some("off"), false, true) => Some(("none-found", language)),
                _ => None,
            }
        });
        // The file's own track in the preferred language, put on by the
        // automatic choice and still on: the language, for the interface to
        // say once.
        let own = film
            .own_for
            .as_deref()
            .filter(|_| !film.manual && film.selected.as_deref().is_some_and(|s| s.starts_with("emb:")));
        // Beside the film's own: how many fetched ones in the same language
        // AutoSync has found to fit and keeps ready to be chosen instead.
        let own_ready = own.map_or(0, |language| {
            film.candidates
                .iter()
                .filter(|c| c.language.as_deref() == Some(language))
                .filter(|c| film.timing.get(&c.id).is_some_and(|t| t.state == "ready"))
                .count()
        });
        // Beside the film's own: each provider that has one in the language
        // its metadata does not rule out and that costs nothing to have
        // (the metered one's is the `offer`), and whether AutoSync found it
        // to fit. With "Otomatik eşitleme" on, said once the survey has
        // answered for all of them, so a fit is not said as only found.
        let own_providers: Vec<Value> = own.map_or_else(Vec::new, |language| {
            let free: Vec<&Candidate> = film
                .candidates
                .iter()
                .filter(|c| c.language.as_deref() == Some(language))
                .filter(|c| c.provider_name.is_some() && !c.needs_viewer() && c.unavailable.is_none())
                .filter(|c| !known_bad(film.timing.get(&c.id)))
                .collect();
            let pending = preferences.auto_sync()
                && free.iter().any(|c| {
                    film.timing
                        .get(&c.id)
                        .map_or(!film.tried.contains(&c.id), |t| t.state == "analysing" || t.state == "waiting")
                });
            if pending {
                return Vec::new();
            }
            let mut by: Vec<(String, bool)> = Vec::new();
            for c in free {
                let name = c.provider_name.clone().unwrap_or_default();
                let ready = film.timing.get(&c.id).is_some_and(|t| t.state == "ready");
                match by.iter_mut().find(|(n, _)| *n == name) {
                    Some(entry) => entry.1 |= ready,
                    None => by.push((name, ready)),
                }
            }
            by.into_iter().map(|(name, ready)| json!({"provider_name": name, "ready": ready})).collect()
        });
        // A fetched subtitle on, untimed, because nothing could be timed:
        // its language, for the interface to say once.
        let untimed = film
            .untimed
            .as_deref()
            .filter(|id| !film.manual && film.selected.as_deref() == Some(*id))
            .and_then(|id| film.candidates.iter().find(|c| c.id == id))
            .and_then(|c| c.language.as_deref());
        // The fetched subtitle on now: who found it, and for the metered
        // provider's whether it was downloaded for it or kept -- for the
        // interface to say once what was put on.
        let chosen = film
            .selected
            .as_deref()
            .filter(|id| id.starts_with("ext:"))
            .and_then(|id| film.candidates.iter().find(|c| c.id == id))
            .map(|c| {
                json!({
                    "id": c.id,
                    "provider_name": c.provider_name,
                    "language": c.language,
                    "had": film.chosen_had,
                    "seq": film.chosen_seq,
                    "manual": film.manual,
                })
            });
        json!({
            "chosen": chosen,
            "outcome": outcome.map(|(what, _)| what),
            "language": outcome.map(|(_, language)| language),
            "own": own,
            "own_ready": own_ready,
            "own_providers": own_providers,
            "untimed": untimed,
            "offer": offer,
            "remaining": film.remaining,
            "providers": providers,
        })
    }

    /// The line on screen, for the interface to draw.
    pub async fn text(&self) -> Value {
        // One question of mpv ten times a second: the styled line, and the
        // plain one made from it for whoever only wants the words.
        let ass = self.player.subtitle_ass().await.unwrap_or_default();
        json!({"film": self.player.film(), "text": plain_caption(&ass), "ass": ass})
    }
}

/// A line as mpv's `sub-text/ass` gives it, without its styling: override
/// blocks removed, `\N` a line break, `\h` a space.
pub fn plain_caption(ass: &str) -> String {
    let mut out = String::with_capacity(ass.len());
    let mut depth = 0usize;
    for ch in ass.replace("\\N", "\n").replace("\\n", " ").replace("\\h", " ").chars() {
        match ch {
            '{' => depth += 1,
            '}' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out.trim().to_string()
}

/// `Subtitles::time` on the runtime. Boxed, because a rejected automatic
/// choice moves on to the next candidate from inside it, which starts this
/// again: without the box the future would contain itself.
/// `settle` again, from inside it: boxed for the reason `spawn_timing` is.
fn spawn_settle(
    this: Arc<Subtitles>,
    number: u64,
    session: String,
    watch: Option<mediabox_core::WatchRef>,
    duration: Option<u64>,
) {
    let future: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
        Box::pin(async move { this.settle(number, session, watch, duration).await });
    tokio::spawn(future);
}

fn spawn_timing(this: Arc<Subtitles>, number: u64, id: String, automatic: Option<u64>) {
    let future: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
        Box::pin(async move { this.time(number, id, automatic).await });
    tokio::spawn(future);
}

/// `Subtitles::survey` on the runtime, boxed for the same reason.
fn spawn_survey(this: Arc<Subtitles>, number: u64) {
    let future: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
        Box::pin(async move { this.survey(number).await });
    tokio::spawn(future);
}

// ------------------------------------------------------------ pure parts

/// What to put on when a film starts, from what the viewer chose before.
pub fn auto_choice(preferences: &Preferences, tracks: &[Value], candidates: &[Candidate]) -> Choice {
    match preferences.enabled {
        None => return Choice::Leave,
        Some(false) => return Choice::Off,
        Some(true) => {}
    }
    let Some(language) = preferences.language.as_deref() else {
        return Choice::Leave;
    };
    // The file's own in that language: a full one before a forced-only one,
    // the default before the rest, text before a picture (PGS, VobSub). Both
    // are drawn -- the text by the interface from its words, the picture as
    // the player drew it -- and both are the film's own, timed to it.
    let of_language = |track: &&Value| {
        track.get("type").and_then(Value::as_str) == Some("sub")
            && !track.get("external").and_then(Value::as_bool).unwrap_or(false)
            && canonical(track.get("lang").and_then(Value::as_str)).as_deref() == Some(language)
    };
    let best = |text: bool| {
        tracks
            .iter()
            .filter(of_language)
            .filter(|track| is_picture(track) != text)
            .min_by_key(|track| {
                (
                    track.get("forced").and_then(Value::as_bool).unwrap_or(false),
                    !track.get("default").and_then(Value::as_bool).unwrap_or(false),
                    track.get("id").and_then(Value::as_i64).unwrap_or(i64::MAX),
                )
            })
            .and_then(|track| track.get("id").and_then(Value::as_i64))
    };
    let embedded = best(true);
    let picture = best(false);
    // Candidates arrive ranked; the first of the language is the best.
    let external = candidates
        .iter()
        .find(|candidate| candidate.language.as_deref() == Some(language))
        .map(|candidate| candidate.id.clone());
    // The original before a fetched one, always. (An older build kept the
    // origin of the last pick in the preferences file; it is read and
    // ignored.) Nothing in the language at all: subtitles stay off rather
    // than on in a language nobody asked for.
    embedded
        .or(picture)
        .map(Choice::Embedded)
        .or(external.map(Choice::External))
        .unwrap_or(Choice::Off)
}

/// A subtitle that is pictures, not text.
fn is_picture(track: &Value) -> bool {
    matches!(
        track.get("codec").and_then(Value::as_str),
        Some("hdmv_pgs_subtitle" | "dvd_subtitle" | "dvb_subtitle" | "xsub")
    )
}

/// The next untried candidate in the same language as `current`, passing
/// over the ones already known not to fit or not to be had.
fn next_candidate(
    candidates: &[Candidate],
    tried: &[String],
    timing: &HashMap<String, Timing>,
    current: &str,
) -> Option<String> {
    let language = candidates.iter().find(|c| c.id == current)?.language.clone();
    // Only a try the film's sound answered is counted: one against its own
    // subtitle track, refused before any comparison, or not had at all is a
    // few seconds and nothing heard, and every one of the language is tried.
    let heard = tried
        .iter()
        .filter(|id| timing.get(*id).and_then(|t| t.reference.as_deref()) == Some("audio"))
        .count();
    let left = ATTEMPTS.saturating_sub(heard);
    candidates
        .iter()
        .filter(|c| c.language == language && !tried.contains(&c.id))
        .filter(|c| c.unavailable.is_none() && !c.needs_viewer() && !known_bad(timing.get(&c.id)))
        .take(left)
        .map(|c| c.id.clone())
        .next()
}

/// Whether this subtitle was shown not to fit the film: part of it (a CD1, a
/// trailer's lines), another timebase, another cut, or a file already tried.
/// Never put on automatically; left out of the menu unless asked for.
/// INCONCLUSIVE is not among them: it says only that nothing could be told.
fn known_bad(timing: Option<&Timing>) -> bool {
    timing.is_some_and(|timing| {
        matches!(
            timing.eligibility,
            Some(
                Eligibility::RejectPartial
                    | Eligibility::RejectTimebaseMismatch
                    | Eligibility::RejectWrongRelease
                    | Eligibility::RejectDuplicate
            )
        ) || timing.reason.as_deref() == Some("does-not-cover-film")
    })
}

/// Whether AutoSync refused this subtitle, for whatever reason --
/// `INCONCLUSIVE` and the metadata's refusals included. What "AutoSync
/// uyumsuz altyazıları göster" off keeps out of the menu and off the screen.
fn incompatible(timing: Option<&Timing>) -> bool {
    timing.is_some_and(|timing| timing.state == "rejected")
}

/// Of the subtitles whose fit could not be told, in the order they were
/// tried, the one to show untimed.
///
/// The first tried, as it always was -- unless the film's length and each
/// one's last line are known: then the one that covers the most of the film
/// without running past its end. The same translation is often there timed
/// twice, for 25 and for 23.976 frames a second; measured on the Plus
/// (Carmen, 2026-10-18), the first tried was the 25 one, which ended 4 %
/// early on the 23.976 film and fell further behind it all the way, while
/// the other ended 43 s before the film did. A subtitle timed for a slower
/// film runs past this one's end.
fn undecided_to_show(undecided: &[(String, Option<f64>)], duration: Option<f64>) -> Option<String> {
    let first = undecided.first().map(|(id, _)| id.clone());
    let Some(duration) = duration else {
        return first;
    };
    let limit = duration * UNDECIDED_RUN_PAST;
    undecided
        .iter()
        .filter_map(|(id, last)| last.filter(|last| *last <= limit).map(|last| (id, last)))
        .fold(None::<(&String, f64)>, |best, (id, last)| match best {
            Some((_, kept)) if kept >= last => best,
            _ => Some((id, last)),
        })
        .map(|(id, _)| id.clone())
        .or(first)
}

/// How many of the engine's windows must agree on a rate before it counts
/// as the subtitle's. One window is chance.
const RATE_MIN_INLIERS: u64 = 3;

/// How far from 1 the engine's rate for a subtitle may be and still be the
/// video's: the window offsets' noise, not a timebase.
const RATE_TOLERANCE: f64 = 1e-4;

/// Whether the engine placed this subtitle, on enough of its windows, on a
/// rate other than the video's. Shown untimed it drifts from the speech:
/// Mary and Max (2026-12-21), the 24 fps subtitle was the one left on.
fn on_another_rate(timing: Option<&Timing>) -> bool {
    timing.is_some_and(|timing| {
        timing.state == "rejected"
            && timing.inliers >= RATE_MIN_INLIERS
            && (timing.scale - 1.0).abs() > RATE_TOLERANCE
    })
}

/// How far past the film's end a subtitle's last line may run and still be
/// taken for this film: a closing line held over the last frame.
const UNDECIDED_RUN_PAST: f64 = 1.01;

/// The candidates the automatic choice may take, in their order.
fn usable(film: &Film) -> Vec<Candidate> {
    film.candidates
        .iter()
        .filter(|c| c.unavailable.is_none() && !c.needs_viewer() && !known_bad(film.timing.get(&c.id)))
        .cloned()
        .collect()
}

/// The metered provider has nothing left today: every one of its candidates
/// still to be downloaded says so, and none is offered.
fn quota_spent(film: &mut Film) {
    for candidate in film.candidates.iter_mut().filter(|c| c.metered) {
        candidate.unavailable = Some("quota-exhausted".into());
    }
}

/// What the metered provider says it has left today, from a `prepare`
/// answer's `providers`.
fn remaining_downloads(answer: &Value) -> Option<i64> {
    answer
        .get("providers")?
        .as_object()?
        .values()
        .find_map(|provider| provider.get("remainingDownloads").and_then(Value::as_i64))
}

/// What is left when no fetched subtitle fits: the film's own track in the
/// language, or nothing.
fn fallback_choice(preferences: &Preferences, tracks: &[Value]) -> Choice {
    match auto_choice(preferences, tracks, &[]) {
        Choice::Embedded(id) => Choice::Embedded(id),
        _ => Choice::Off,
    }
}

/// The providers and addons of a `prepare` answer that are not taking part,
/// as (name, state): OpenSubtitles.com without credentials, a used-up quota,
/// an addon left out or unreachable.
fn idle_providers(answer: &Value) -> Vec<(String, String)> {
    let mut idle = Vec::new();
    let entry = |value: &Value| {
        let state = value.get("state").and_then(Value::as_str)?;
        let name = value.get("name").and_then(Value::as_str).or_else(|| value.get("id").and_then(Value::as_str))?;
        (!matches!(state, "ok" | "ready"))
            .then(|| (name.to_owned(), state.to_owned()))
    };
    if let Some(providers) = answer.get("providers").and_then(Value::as_object) {
        idle.extend(providers.values().filter_map(entry));
    }
    if let Some(sources) = answer.get("sources").and_then(Value::as_array) {
        idle.extend(sources.iter().filter_map(entry));
    }
    idle
}

fn timing_from(job: &Value, state: &str) -> Timing {
    let result = job.get("result").cloned().unwrap_or(Value::Null);
    let verdict = result.get("eligibility").cloned().unwrap_or(Value::Null);
    Timing {
        state: state.into(),
        model: result.get("model").and_then(Value::as_str).map(str::to_owned),
        offset: result.get("offset").and_then(Value::as_f64).unwrap_or(0.0),
        scale: result.get("scale").and_then(Value::as_f64).unwrap_or(1.0),
        confidence: result.get("confidence").and_then(Value::as_f64).unwrap_or(0.0),
        reason: result.get("reason").and_then(Value::as_str).map(str::to_owned),
        eligibility: verdict.get("result").cloned().and_then(|v| serde_json::from_value(v).ok()),
        reference: verdict.get("reference").and_then(Value::as_str).map(str::to_owned),
        ratio: verdict.get("ratioLabel").and_then(Value::as_str).map(str::to_owned),
        estimated_offset: verdict.get("offset").and_then(Value::as_f64),
        inliers: result.get("inliers").and_then(Value::as_u64).unwrap_or(0),
        cached: job.get("cache").and_then(Value::as_str) == Some("hit"),
    }
}

fn title_for(candidate: &Candidate) -> String {
    let origin = candidate.provider_name.clone().unwrap_or_else(|| {
        match candidate.source.as_str() {
            "stream_external" => "Akış",
            _ => "Harici",
        }
        .into()
    });
    match candidate.label.as_deref() {
        Some(label) => format!("{origin} · {label}"),
        None => origin,
    }
}

/// Whether mpv's external file is one the media worker serves: a fetched
/// subtitle, added by this module.
fn is_worker_file(url: &str) -> bool {
    url.contains("/media/subtitles/file/")
}

fn unify(
    tracks: &[Value],
    film: Option<(&Vec<Candidate>, &HashMap<String, Loaded>, &HashMap<String, Timing>)>,
    show_incompatible: bool,
) -> Vec<Value> {
    let mut out = Vec::new();
    let by_mpv: HashMap<i64, &String> = film
        .map(|(_, loaded, _)| loaded.iter().map(|(id, l)| (l.mpv, id)).collect())
        .unwrap_or_default();
    for track in tracks {
        if track.get("type").and_then(Value::as_str) != Some("sub") {
            continue;
        }
        let Some(mpv) = track.get("id").and_then(Value::as_i64) else { continue };
        // A track this module added is listed as its candidate, below; one
        // of the worker's files it has no record of is not listed at all --
        // never as a local file anyone may put on.
        if by_mpv.contains_key(&mpv)
            || track.get("external-filename").and_then(Value::as_str).is_some_and(is_worker_file)
        {
            continue;
        }
        let external = track.get("external").and_then(Value::as_bool).unwrap_or(false);
        out.push(json!({
            "id": format!("emb:{mpv}"),
            "mpv_id": mpv,
            "source": if external { "local" } else { "embedded" },
            "language": canonical(track.get("lang").and_then(Value::as_str)),
            "title": track.get("title").cloned().unwrap_or(Value::Null),
            "codec": track.get("codec").cloned().unwrap_or(Value::Null),
            "selected": track.get("selected").and_then(Value::as_bool).unwrap_or(false),
            "forced": track.get("forced").and_then(Value::as_bool).unwrap_or(false),
            "default": track.get("default").and_then(Value::as_bool).unwrap_or(false),
            "sync": Value::Null,
        }));
    }
    let Some((candidates, loaded, timing)) = film else {
        return out;
    };
    for candidate in candidates {
        let track = loaded.get(&candidate.id).and_then(|l| {
            tracks.iter().find(|track| {
                track.get("type").and_then(Value::as_str) == Some("sub")
                    && track.get("id").and_then(Value::as_i64) == Some(l.mpv)
            })
        });
        // Refused by AutoSync: out of the menu unless asked for.
        if !show_incompatible && incompatible(timing.get(&candidate.id)) {
            continue;
        }
        out.push(json!({
            "id": candidate.id,
            "mpv_id": track.and_then(|t| t.get("id")).cloned().unwrap_or(Value::Null),
            "source": candidate.source,
            "language": candidate.language,
            "title": candidate.label,
            "codec": track.and_then(|t| t.get("codec")).cloned().unwrap_or(Value::Null),
            "selected": track.and_then(|t| t.get("selected")).and_then(Value::as_bool).unwrap_or(false),
            "forced": false,
            "default": false,
            "hash_match": candidate.hash_match,
            "provider": candidate.provider,
            "provider_name": candidate.provider_name,
            "unavailable": candidate.unavailable,
            "metered": candidate.metered,
            "recommended": candidate.recommended,
            // Put on only by the viewer choosing this row by name.
            "viewer_only": candidate.needs_viewer(),
            // Downloaded on an earlier night and kept: costs nothing now.
            "kept": candidate.provider.as_deref() == Some(METERED_PROVIDER) && !candidate.metered,
            "sync": timing.get(&candidate.id).map(Timing::as_json).unwrap_or(Value::Null),
        }));
    }
    out
}

/// Language codes as muxers and addons write them, made comparable. The
/// same table as the worker's `media/subtitles/languages.py`, for the codes
/// a file is likely to carry.
pub fn canonical(code: Option<&str>) -> Option<String> {
    let value = code?.trim().to_ascii_lowercase().replace('_', "-");
    if value.is_empty() || matches!(value.as_str(), "und" | "unk" | "mul" | "zxx" | "mis") {
        return None;
    }
    let mapped = match value.as_str() {
        "tur" => "tr",
        "eng" => "en",
        "ger" | "deu" => "de",
        "fre" | "fra" => "fr",
        "spa" => "es",
        "ita" => "it",
        "por" => "pt",
        "pob" | "ptb" => "pt-br",
        "rus" => "ru",
        "ara" => "ar",
        "jpn" => "ja",
        "kor" => "ko",
        "chi" | "zho" => "zh",
        "dut" | "nld" => "nl",
        "pol" => "pl",
        "swe" => "sv",
        "nor" | "nob" => "no",
        "dan" => "da",
        "fin" => "fi",
        "gre" | "ell" => "el",
        "heb" => "he",
        "hun" => "hu",
        "cze" | "ces" => "cs",
        "rum" | "ron" => "ro",
        "bul" => "bg",
        "hrv" => "hr",
        "srp" => "sr",
        "ukr" => "uk",
        "per" | "fas" => "fa",
        other => other,
    };
    Some(mapped.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: i64, lang: &str, external: bool) -> Value {
        json!({"id": id, "type": "sub", "lang": lang, "external": external, "selected": false, "codec": "subrip"})
    }

    fn candidate(id: &str, language: &str) -> Candidate {
        Candidate {
            id: id.into(),
            source: "addon_external".into(),
            language: Some(language.into()),
            label: None,
            hash_match: false,
            provider: None,
            provider_name: None,
            metadata: None,
            unavailable: None,
            metered: false,
            recommended: false,
        }
    }

    fn refused(eligibility: Eligibility) -> Timing {
        Timing { state: "rejected".into(), scale: 1.0, eligibility: Some(eligibility), ..Timing::default() }
    }

    fn on(language: &str, origin: Option<Origin>) -> Preferences {
        Preferences { enabled: Some(true), language: Some(language.into()), origin, ..Preferences::default() }
    }

    fn undecided(entries: &[(&str, Option<f64>)]) -> Vec<(String, Option<f64>)> {
        entries.iter().map(|(id, last)| (id.to_string(), *last)).collect()
    }

    #[test]
    fn of_the_untimed_the_one_that_covers_the_film_is_shown() {
        // Carmen, 2026-10-18: a 6094 s film, the same translation for 25
        // frames a second (ends 5766 s) and for 23.976 (ends 6051 s).
        let both = undecided(&[("ext:pal", Some(5766.1)), ("ext:film", Some(6051.1))]);
        assert_eq!(undecided_to_show(&both, Some(6094.1)).as_deref(), Some("ext:film"));
        // One timed for a slower film runs past this one's end.
        let past = undecided(&[("ext:fits", Some(5800.0)), ("ext:slow", Some(6350.0))]);
        assert_eq!(undecided_to_show(&past, Some(6094.0)).as_deref(), Some("ext:fits"));
    }

    #[test]
    fn without_the_lengths_the_first_tried_is_shown_as_it_always_was() {
        let both = undecided(&[("ext:a", Some(5766.0)), ("ext:b", Some(6051.0))]);
        assert_eq!(undecided_to_show(&both, None).as_deref(), Some("ext:a"));
        let unknown = undecided(&[("ext:a", None), ("ext:b", None)]);
        assert_eq!(undecided_to_show(&unknown, Some(6094.0)).as_deref(), Some("ext:a"));
        let all_past = undecided(&[("ext:a", Some(7000.0)), ("ext:b", Some(7100.0))]);
        assert_eq!(undecided_to_show(&all_past, Some(6094.0)).as_deref(), Some("ext:a"));
        assert_eq!(undecided_to_show(&[], Some(6094.0)), None);
    }

    #[test]
    fn nothing_is_chosen_for_a_viewer_who_never_chose() {
        let tracks = [track(1, "tur", false)];
        assert_eq!(auto_choice(&Preferences::default(), &tracks, &[]), Choice::Leave);
    }

    #[test]
    fn off_stays_off() {
        let preferences = Preferences { enabled: Some(false), language: Some("tr".into()), ..Preferences::default() };
        assert_eq!(auto_choice(&preferences, &[track(1, "tur", false)], &[]), Choice::Off);
    }

    #[test]
    fn the_language_is_matched_not_the_track_number() {
        // Last episode's Turkish was track 3; in this one it is track 2.
        let tracks = [track(1, "eng", false), track(2, "tur", false)];
        assert_eq!(auto_choice(&on("tr", None), &tracks, &[]), Choice::Embedded(2));
    }

    #[test]
    fn the_original_before_a_fetched_one() {
        let tracks = [track(4, "tur", false)];
        let candidates = [candidate("ext:a", "tr")];
        assert_eq!(auto_choice(&on("tr", None), &tracks, &candidates), Choice::Embedded(4));
        assert_eq!(auto_choice(&on("tr", Some(Origin::Embedded)), &tracks, &candidates), Choice::Embedded(4));
        // A stale "external" from an older build does not put a fetched
        // subtitle over the film's own.
        assert_eq!(auto_choice(&on("tr", Some(Origin::External)), &tracks, &candidates), Choice::Embedded(4));
    }

    #[test]
    fn a_fetched_one_when_the_file_has_none_in_the_language() {
        let tracks = [track(1, "eng", false)];
        let candidates = [candidate("ext:e", "en"), candidate("ext:t", "tr"), candidate("ext:t2", "tr")];
        assert_eq!(auto_choice(&on("tr", None), &tracks, &candidates), Choice::External("ext:t".into()));
    }

    #[test]
    fn the_films_own_picture_subtitle_before_a_fetched_one_and_after_its_text() {
        let mut picture = track(1, "tur", false);
        picture["codec"] = json!("hdmv_pgs_subtitle");
        let candidates = [candidate("ext:t", "tr")];
        assert_eq!(auto_choice(&on("tr", None), &[picture.clone()], &candidates), Choice::Embedded(1));
        assert_eq!(auto_choice(&on("tr", None), &[picture.clone()], &[]), Choice::Embedded(1));
        assert_eq!(auto_choice(&on("tr", None), &[picture, track(3, "tur", false)], &candidates), Choice::Embedded(3));
        // Nothing in the language: off, not some other language.
        assert_eq!(auto_choice(&on("tr", None), &[track(2, "eng", false)], &[]), Choice::Off);
    }

    #[test]
    fn a_full_track_before_a_forced_one() {
        let mut forced = track(1, "tur", false);
        forced["forced"] = json!(true);
        let tracks = [forced, track(2, "tur", false)];
        assert_eq!(auto_choice(&on("tr", None), &tracks, &[]), Choice::Embedded(2));
    }

    #[test]
    fn the_next_candidate_is_of_the_same_language_and_attempts_are_bounded() {
        let candidates = [
            candidate("ext:1", "tr"),
            candidate("ext:e", "en"),
            candidate("ext:2", "tr"),
            candidate("ext:3", "tr"),
            candidate("ext:4", "tr"),
        ];
        let none = HashMap::new();
        assert_eq!(next_candidate(&candidates, &["ext:1".into()], &none, "ext:1"), Some("ext:2".into()));
        let tried: Vec<String> = ["ext:1", "ext:2", "ext:3"].iter().map(|s| s.to_string()).collect();
        // Against the film's own track, or refused before any comparison,
        // a try is not counted: every one of the language is tried.
        assert_eq!(next_candidate(&candidates, &tried, &none, "ext:3"), Some("ext:4".into()));
        // Three timed against the film's sound are the end of it.
        let heard = Timing { state: "rejected".into(), scale: 1.0, reference: Some("audio".into()), ..Timing::default() };
        let by_ear: HashMap<String, Timing> = tried.iter().map(|id| (id.clone(), heard.clone())).collect();
        assert_eq!(next_candidate(&candidates, &tried, &by_ear, "ext:3"), None);
        // One its metadata already refused, or one that cannot be had, is
        // passed over without being downloaded.
        let mut timing = HashMap::new();
        timing.insert("ext:2".to_string(), refused(Eligibility::RejectTimebaseMismatch));
        let mut candidates = candidates.to_vec();
        candidates[3].unavailable = Some("quota-exhausted".into());
        assert_eq!(next_candidate(&candidates, &["ext:1".into()], &timing, "ext:1"), Some("ext:4".into()));
    }

    #[test]
    fn what_is_shown_not_to_fit_is_known_bad_and_inconclusive_is_not() {
        for bad in [
            Eligibility::RejectPartial,
            Eligibility::RejectTimebaseMismatch,
            Eligibility::RejectWrongRelease,
            Eligibility::RejectDuplicate,
        ] {
            assert!(known_bad(Some(&refused(bad))), "{bad:?}");
        }
        assert!(!known_bad(Some(&refused(Eligibility::Inconclusive))));
        assert!(!known_bad(Some(&refused(Eligibility::AcceptTimelineCompatible))));
        assert!(!known_bad(None));
    }

    #[test]
    fn with_nothing_fetched_fitting_the_films_own_or_nothing() {
        let turkish = on("tr", None);
        assert_eq!(fallback_choice(&turkish, &[track(1, "eng", false), track(4, "tur", false)]), Choice::Embedded(4));
        let mut picture = track(2, "tur", false);
        picture["codec"] = json!("hdmv_pgs_subtitle");
        assert_eq!(fallback_choice(&turkish, &[picture]), Choice::Embedded(2));
        assert_eq!(fallback_choice(&turkish, &[track(1, "eng", false)]), Choice::Off);
    }

    #[test]
    fn the_menu_leaves_out_what_autosync_refused_unless_asked() {
        let candidates: Vec<Candidate> = ["ext:p", "ext:t", "ext:w", "ext:d", "ext:i", "ext:ok", "ext:new"]
            .iter()
            .map(|id| candidate(id, "tr"))
            .collect();
        let mut timing = HashMap::new();
        timing.insert("ext:p".to_string(), refused(Eligibility::RejectPartial));
        timing.insert("ext:t".to_string(), refused(Eligibility::RejectTimebaseMismatch));
        timing.insert("ext:w".to_string(), refused(Eligibility::RejectWrongRelease));
        timing.insert("ext:d".to_string(), refused(Eligibility::RejectDuplicate));
        timing.insert("ext:i".to_string(), refused(Eligibility::Inconclusive));
        timing.insert(
            "ext:ok".to_string(),
            Timing { state: "applied".into(), eligibility: Some(Eligibility::AcceptTimelineCompatible), ..Timing::default() },
        );
        let loaded = HashMap::new();
        let ids = |list: Vec<Value>| list.iter().map(|t| t["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        // INCONCLUSIVE is refused too; one not checked yet is not refused.
        let hidden = unify(&[], Some((&candidates, &loaded, &timing)), false);
        assert_eq!(ids(hidden), ["ext:ok", "ext:new"]);
        let all = unify(&[], Some((&candidates, &loaded, &timing)), true);
        assert_eq!(all.len(), 7);
        assert_eq!(all[1]["sync"]["eligibility"], "REJECT_TIMEBASE_MISMATCH");
        assert_eq!(all[4]["sync"]["eligibility"], "INCONCLUSIVE");
    }

    #[test]
    fn a_fetched_one_carries_its_providers_name_and_metadata() {
        let found = Candidate::from_worker(&json!({
            "id": "ext:c", "source": "provider_external", "language": "tr", "label": "WEB-DL",
            "provider": "opensubtitles_com", "providerName": "OpenSubtitles.com",
            "eligibility": {"result": "REJECT_PARTIAL", "reason": "metadata-multi-part", "stage": "metadata"},
        }))
        .unwrap();
        assert_eq!(found.provider.as_deref(), Some("opensubtitles_com"));
        assert_eq!(title_for(&found), "OpenSubtitles.com · WEB-DL");
        let timing = found.metadata_timing().unwrap();
        assert_eq!((timing.state.as_str(), timing.eligibility), ("rejected", Some(Eligibility::RejectPartial)));
        assert_eq!(timing.reference.as_deref(), Some("metadata"));
        let v3 = Candidate::from_worker(&json!({"id": "ext:v", "source": "addon_external", "language": "tr",
            "provider": "opensubtitles_v3", "providerName": "OpenSubtitles v3"}))
        .unwrap();
        assert!(v3.metadata.is_none() && v3.metadata_timing().is_none());
        assert_eq!(title_for(&v3), "OpenSubtitles v3");
        let carried = Candidate::from_worker(&json!({"id": "ext:s", "source": "stream_external"})).unwrap();
        assert_eq!(title_for(&carried), "Akış");
    }

    #[test]
    fn embedded_and_external_share_one_list_and_keep_their_origin() {
        let mut loaded = HashMap::new();
        loaded.insert(
            "ext:a".to_string(),
            Loaded { key: "k".into(), url: "http://127.0.0.1:8790/media/subtitles/file/k.srt".into(), mpv: 3, last: None, viewer: false },
        );
        let mut added = track(3, "tur", true);
        added["selected"] = json!(true);
        let tracks = [track(1, "eng", false), track(2, "tur", false), added];
        let candidates = vec![candidate("ext:a", "tr"), candidate("ext:b", "en")];
        let mut timing = HashMap::new();
        timing.insert(
            "ext:a".to_string(),
            Timing {
                state: "applied".into(),
                model: Some("offset".into()),
                offset: 1.82,
                scale: 1.0,
                confidence: 0.97,
                eligibility: Some(Eligibility::AcceptTimelineCompatible),
                ..Timing::default()
            },
        );
        let list = unify(&tracks, Some((&candidates, &loaded, &timing)), false);
        let ids: Vec<&str> = list.iter().map(|t| t["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["emb:1", "emb:2", "ext:a", "ext:b"]);
        assert_eq!(list[1]["source"], "embedded");
        assert_eq!(list[1]["language"], "tr");
        assert_eq!(list[2]["source"], "addon_external");
        assert_eq!(list[2]["mpv_id"], 3);
        assert_eq!(list[2]["selected"], true);
        assert_eq!(list[2]["sync"]["offset"], 1.82);
        assert_eq!(list[2]["sync"]["eligibility"], "ACCEPT_TIMELINE_COMPATIBLE");
        // Not loaded yet: listed, with no track number.
        assert!(list[3]["mpv_id"].is_null());
    }

    #[test]
    fn a_preferences_file_from_before_auto_sync_keeps_it_on() {
        let old: Preferences = serde_json::from_str(r#"{"enabled": true, "language": "tr", "origin": "embedded"}"#).unwrap();
        assert!(old.auto_sync());
        assert_eq!(old.language.as_deref(), Some("tr"));
        let off = Preferences { auto_sync_enabled: Some(false), ..old.clone() };
        let written = serde_json::to_value(&off).unwrap();
        assert_eq!(written["auto_sync_enabled"], false);
        assert!(!serde_json::from_value::<Preferences>(written).unwrap().auto_sync());
        // A file that never said is written as it was.
        assert!(serde_json::to_value(&old).unwrap().get("auto_sync_enabled").is_none());
        // Nor did it say anything of the incompatible ones: left out.
        assert!(!old.show_incompatible());
        assert!(serde_json::to_value(&old).unwrap().get("show_incompatible_subtitles").is_none());
        let shown = Preferences { show_incompatible_subtitles: Some(true), ..old.clone() };
        let written = serde_json::to_value(&shown).unwrap();
        assert_eq!(written["show_incompatible_subtitles"], true);
        let read: Preferences = serde_json::from_value(written).unwrap();
        assert!(read.show_incompatible() && read.auto_sync());
    }

    #[test]
    fn the_pre_filters_answers_are_the_workers_strings() {
        for (name, value) in [
            ("ACCEPT_TIMELINE_COMPATIBLE", Eligibility::AcceptTimelineCompatible),
            ("REJECT_PARTIAL", Eligibility::RejectPartial),
            ("REJECT_TIMEBASE_MISMATCH", Eligibility::RejectTimebaseMismatch),
            ("REJECT_WRONG_RELEASE", Eligibility::RejectWrongRelease),
            ("REJECT_DUPLICATE", Eligibility::RejectDuplicate),
            ("INCONCLUSIVE", Eligibility::Inconclusive),
        ] {
            assert_eq!(serde_json::to_value(value).unwrap(), name);
            assert_eq!(serde_json::from_value::<Eligibility>(json!(name)).unwrap(), value);
        }
        let job = json!({"cache": "hit", "result": {"model": "rejected", "reason": "canonical-timebase",
            "eligibility": {"result": "REJECT_TIMEBASE_MISMATCH", "reference": "embedded-picture", "ratioLabel": "25/24", "offset": 0.4}}});
        let timing = timing_from(&job, "rejected");
        assert_eq!(timing.eligibility, Some(Eligibility::RejectTimebaseMismatch));
        assert_eq!(timing.ratio.as_deref(), Some("25/24"));
        assert_eq!(timing.reference.as_deref(), Some("embedded-picture"));
        assert!(timing.cached);
    }

    #[test]
    fn a_styled_line_read_plain() {
        // What mpv v0.41 answered for an SRT with <i> and <b> in it.
        let ass = "{\\i1}Dış ses: Merhaba.{\\i0}\\Nİkinci satır {\\b1}kalın{\\b0} ve {\\i1}italik{\\i0}.";
        assert_eq!(plain_caption(ass), "Dış ses: Merhaba.\nİkinci satır kalın ve italik.");
        assert_eq!(plain_caption(""), "");
        assert_eq!(plain_caption("a\\hb\\nc"), "a b c");
    }

    #[test]
    fn language_codes_compare() {
        assert_eq!(canonical(Some("tur")).as_deref(), Some("tr"));
        assert_eq!(canonical(Some("TR")).as_deref(), Some("tr"));
        assert_eq!(canonical(Some("pob")).as_deref(), Some("pt-br"));
        assert_eq!(canonical(Some("und")), None);
        assert_eq!(canonical(None), None);
    }
}

/// The manager against a stand-in mpv (a unix socket speaking its JSON IPC)
/// and a stand-in worker (loopback HTTP), end to end through the real
/// `PlayerManager` and `MediaClient`.
#[cfg(test)]
mod flows {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, UnixListener};

    #[derive(Default)]
    struct Mpv {
        tracks: Vec<Value>,
        sid: Option<i64>,
        delay: f64,
        speed: f64,
        log: Vec<Value>,
        /// Takes what it is told and answers nothing.
        silent: bool,
        /// How long it takes over each answer.
        slow: Duration,
    }

    impl Mpv {
        fn answer(&mut self, command: &[Value]) -> Value {
            self.log.push(Value::Array(command.to_vec()));
            let name = command.first().and_then(Value::as_str).unwrap_or_default();
            let ok = |data: Value| json!({"error": "success", "data": data});
            match name {
                "get_property" => match command[1].as_str().unwrap() {
                    "track-list" => {
                        let sid = self.sid;
                        let tracks: Vec<Value> = self
                            .tracks
                            .iter()
                            .map(|t| {
                                let mut t = t.clone();
                                if t["type"] == "sub" {
                                    t["selected"] = json!(t["id"].as_i64() == sid);
                                }
                                t
                            })
                            .collect();
                        ok(json!(tracks))
                    }
                    "duration" => ok(json!(5400.0)),
                    "time-pos" => ok(json!(120.0)),
                    "sub-text" => ok(json!(if self.sid.is_some() { "Merhaba" } else { "" })),
                    "sub-text/ass" => ok(json!(if self.sid.is_some() { "{\\i1}Merhaba{\\i0}\\Nnasılsın" } else { "" })),
                    _ => ok(Value::Null),
                },
                "set_property" => {
                    match command[1].as_str().unwrap() {
                        "sid" => self.sid = command[2].as_i64(),
                        "sub-delay" => self.delay = command[2].as_f64().unwrap(),
                        "sub-speed" => self.speed = command[2].as_f64().unwrap(),
                        _ => {}
                    }
                    ok(Value::Null)
                }
                "sub-add" => {
                    let id = self.tracks.iter().filter_map(|t| t["id"].as_i64()).max().unwrap_or(0) + 1;
                    self.tracks.push(json!({
                        "id": id, "type": "sub", "external": true,
                        "external-filename": command[1], "title": command[3],
                        "lang": command.get(4).cloned().unwrap_or(Value::Null), "codec": "subrip",
                    }));
                    ok(Value::Null)
                }
                "sub-remove" => {
                    let id = command[1].as_i64();
                    self.tracks.retain(|t| !(t["type"] == "sub" && t["id"].as_i64() == id));
                    if self.sid == id {
                        self.sid = None;
                    }
                    ok(Value::Null)
                }
                _ => ok(Value::Null),
            }
        }
    }

    async fn serve_mpv(path: PathBuf, mpv: Arc<StdMutex<Mpv>>) {
        let listener = UnixListener::bind(&path).unwrap();
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mpv = Arc::clone(&mpv);
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let command = request["command"].as_array().cloned().unwrap_or_default();
                    if mpv.lock().unwrap().silent {
                        continue;
                    }
                    let (answer, slow) = {
                        let mut mpv = mpv.lock().unwrap();
                        (mpv.answer(&command), mpv.slow)
                    };
                    tokio::time::sleep(slow).await;
                    let _ = writer.write_all(format!("{answer}\n").as_bytes()).await;
                }
            });
        }
    }

    /// How the stand-in worker answers a sync.
    #[derive(Clone, Default)]
    struct Worker {
        apply: Value,
        /// Polls answered "running" before "done".
        polls_before_done: usize,
        /// How many windows agree with the engine's offset in its answer.
        inliers: Option<u64>,
        /// When each candidate's last line ends, as the worker reads it.
        last_cues: &'static [(&'static str, f64)],
        /// The candidate whose subtitle ends long before the film.
        misfit: Option<&'static str>,
        /// The pre-filter's answer for a refused one.
        refusal: Option<&'static str>,
        /// Candidates that are the same file as the first Turkish one.
        twins: bool,
        /// The first Turkish one comes with its provider's metadata already
        /// refusing it (another timebase).
        metadata_refused: bool,
        /// A candidate whose provider's download quota is used up.
        quota: Option<&'static str>,
        /// A subtitle's file is given only for a permit.
        loads: Option<Arc<tokio::sync::Semaphore>>,
    }

    async fn serve_worker(listener: TcpListener, worker: Worker, seen: Arc<StdMutex<Vec<String>>>) {
        let polls = Arc::new(StdMutex::new(0usize));
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let worker = worker.clone();
            let seen = Arc::clone(&seen);
            let polls = Arc::clone(&polls);
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 65536];
                let mut used = 0;
                let (head, body) = loop {
                    let n = stream.read(&mut buffer[used..]).await.unwrap();
                    used += n;
                    let text = String::from_utf8_lossy(&buffer[..used]).to_string();
                    if let Some(at) = text.find("\r\n\r\n") {
                        let length = text[..at]
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                            .unwrap_or(0);
                        if used >= at + 4 + length || n == 0 {
                            break (text[..at].to_string(), text[at + 4..].to_string());
                        }
                    }
                };
                let line = head.lines().next().unwrap().to_string();
                seen.lock().unwrap().push(format!("{line} {body}"));
                let mut status = "200 OK";
                let answer = if line.starts_with("POST /media/subtitles/prepare") {
                    let refused = worker.metadata_refused.then(|| {
                        json!({"result": "REJECT_TIMEBASE_MISMATCH", "reason": "metadata-fps", "stage": "metadata"})
                    });
                    json!({"video": {"identity": "osh:1:2"}, "candidates": [
                        // These flows are the automatic choice's: a free
                        // provider's. OpenSubtitles.com's is never taken by it.
                        {"id": "ext:tr1", "source": "addon_external", "language": "tr", "label": "WEB-DL",
                         "provider": "opensubtitles_v3", "providerName": "OpenSubtitles v3", "eligibility": refused},
                        {"id": "ext:tr2", "source": "addon_external", "language": "tr",
                         "provider": "opensubtitles_v3", "providerName": "OpenSubtitles v3"},
                        {"id": "ext:en1", "source": "stream_external", "language": "en"},
                    ],
                    // A clean installation: OpenSubtitles.com without an
                    // account, a dead addon left out, v3 answering.
                    "providers": {"opensubtitles_com": {"name": "OpenSubtitles.com", "state": "not-configured"}},
                    "sources": [
                        {"id": "org.legacy", "name": "OpenSubtitles", "state": "suspended", "reason": "not-json"},
                        {"id": "org.v3", "name": "OpenSubtitles v3", "state": "ok", "count": 2},
                    ]})
                } else if line.starts_with("POST /media/subtitles/load") {
                    if let Some(loads) = &worker.loads {
                        loads.acquire().await.unwrap().forget();
                    }
                    let candidate: Value = serde_json::from_str(&body).unwrap();
                    let id = candidate["candidate"].as_str().unwrap().trim_start_matches("ext:");
                    if worker.quota == Some(id) {
                        status = "429 Too Many Requests";
                    }
                    let same = if worker.twins && id == "tr2" { "tr1" } else { id };
                    if status == "200 OK" {
                        let last = worker.last_cues.iter().find(|(c, _)| *c == id).map(|(_, last)| *last);
                        json!({"key": format!("{same:0>32}"), "url": format!("http://127.0.0.1:8790/media/subtitles/file/{id}.srt"), "format": "srt", "lastCue": last})
                    } else {
                        json!({"error": {"code": "SUBTITLE_QUOTA_EXHAUSTED", "message": "quota"}})
                    }
                } else if line.starts_with("POST /media/subtitles/sync") {
                    let request: Value = serde_json::from_str(&body).unwrap();
                    json!({"job": request["key"], "state": "running"})
                } else if line.starts_with("GET /media/subtitles/sync/") {
                    let path = line.split_whitespace().nth(1).unwrap().split('?').next().unwrap();
                    let job = path.rsplit('/').next().unwrap().to_owned();
                    let (reason, eligibility) = match worker.misfit {
                        Some(misfit) if job.ends_with(misfit) => ("does-not-cover-film", "REJECT_PARTIAL"),
                        _ => ("canonical-timebase", worker.refusal.unwrap_or("REJECT_TIMEBASE_MISMATCH")),
                    };
                    let mut count = polls.lock().unwrap();
                    *count += 1;
                    if *count <= worker.polls_before_done {
                        json!({"job": job, "state": "running"})
                    } else {
                        let decision = if worker.apply.is_null() { "reject" } else { "apply" };
                        let verdict = if worker.apply.is_null() { eligibility } else { "ACCEPT_TIMELINE_COMPATIBLE" };
                        json!({"job": job, "state": "done", "apply": worker.apply,
                               "result": {"model": if worker.apply["kind"] == "file" {"piecewise"} else {"offset"},
                                          "decision": decision, "offset": 1.82, "scale": 1.0, "confidence": 0.97,
                                          "inliers": worker.inliers,
                                          "reason": if worker.apply.is_null() { Some(reason) } else { None },
                                          "eligibility": {"result": verdict, "reference": "embedded-picture", "ratioLabel": "1"}}})
                    }
                } else {
                    json!({})
                };
                let body = answer.to_string();
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    }

    struct Rig {
        subtitles: Arc<Subtitles>,
        mpv: Arc<StdMutex<Mpv>>,
        seen: Arc<StdMutex<Vec<String>>>,
        _dir: tempfile::TempDir,
    }

    async fn rig(worker: Worker, preferences: Preferences) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("player.sock");
        let mpv = Arc::new(StdMutex::new(Mpv {
            tracks: vec![
                json!({"id": 1, "type": "video"}),
                json!({"id": 1, "type": "sub", "lang": "eng", "external": false, "codec": "subrip"}),
                json!({"id": 2, "type": "sub", "lang": "ger", "external": false, "codec": "hdmv_pgs_subtitle"}),
            ],
            speed: 1.0,
            ..Mpv::default()
        }));
        tokio::spawn(serve_mpv(socket.clone(), Arc::clone(&mpv)));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        tokio::spawn(serve_worker(listener, worker, Arc::clone(&seen)));
        for _ in 0..50 {
            if socket.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let media = Arc::new(MediaClient::new(&format!("http://{address}"), Duration::from_secs(5)).unwrap());
        let player = Arc::new(PlayerManager::new("/bin/true", &socket));
        let file = dir.path().join("subtitles.json");
        std::fs::write(&file, serde_json::to_vec(&preferences).unwrap()).unwrap();
        let subtitles = Subtitles::new(media, player, file);
        Rig { subtitles, mpv, seen, _dir: dir }
    }

    fn watch() -> Option<mediabox_core::WatchRef> {
        Some(mediabox_core::WatchRef {
            kind: "series".into(),
            id: "tt1".into(),
            video_id: Some("tt1:1:2".into()),
            name: "Dizi".into(),
            poster: None,
        })
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..100 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("never happened: {what}");
    }

    fn turkish() -> Preferences {
        Preferences { enabled: Some(true), language: Some("tr".into()), ..Preferences::default() }
    }

    fn syncs(seen: &StdMutex<Vec<String>>) -> usize {
        seen.lock().unwrap().iter().filter(|l| l.starts_with("POST /media/subtitles/sync")).count()
    }

    fn properties() -> Value {
        json!({"kind": "properties", "subDelay": 1.82, "subSpeed": 1.0})
    }

    #[tokio::test]
    async fn an_addon_subtitle_reaches_the_player_and_is_timed() {
        let rig = rig(Worker { apply: properties(), ..Worker::default() }, turkish()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let mpv = Arc::clone(&rig.mpv);
        until("the Turkish subtitle is on", || {
            let mpv = mpv.lock().unwrap();
            mpv.sid == Some(3) && mpv.tracks.iter().any(|t| t["external-filename"] == "http://127.0.0.1:8790/media/subtitles/file/tr1.srt")
        })
        .await;
        let mpv2 = Arc::clone(&rig.mpv);
        until("the timing is in effect", || (mpv2.lock().unwrap().delay - 1.82).abs() < 1e-9).await;
        // The addons were asked about the episode, through the worker.
        let seen = rig.seen.lock().unwrap().clone();
        assert!(seen.iter().any(|l| l.starts_with("POST /media/subtitles/prepare") && l.contains("tt1:1:2")), "{seen:?}");
        // Carried and fetched share one list.
        let tracks = rig.subtitles.player.tracks().await;
        let list = rig.subtitles.unified(&tracks);
        let ids: Vec<&str> = list.as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["emb:1", "emb:2", "ext:tr1", "ext:tr2", "ext:en1"]);
        let on = &list[2];
        assert_eq!(on["selected"], true);
        assert_eq!(on["source"], "addon_external");
        assert_eq!(on["provider_name"], "OpenSubtitles v3");
        assert_eq!(list[3]["provider_name"], "OpenSubtitles v3");
        assert!(list[4]["provider_name"].is_null(), "the stream's own is nobody's");
        assert_eq!(on["sync"]["state"], "applied");
        assert_eq!(list[0]["source"], "embedded");
        assert_eq!(list[4]["source"], "stream_external");
    }

    #[tokio::test]
    async fn the_viewers_choice_is_not_overwritten_by_a_late_answer() {
        // The worker takes a few polls to answer; meanwhile the viewer picks
        // the file's English track.
        let rig = rig(Worker { apply: properties(), polls_before_done: 2, ..Worker::default() }, turkish()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let mpv = Arc::clone(&rig.mpv);
        until("the automatic choice is on", || mpv.lock().unwrap().sid == Some(3)).await;
        assert!(rig.subtitles.choose("emb:1", false, false).await);
        tokio::time::sleep(Duration::from_millis(3500)).await;
        let mpv = rig.mpv.lock().unwrap();
        assert_eq!(mpv.sid, Some(1), "the viewer's track stays on");
        assert_eq!(mpv.delay, 0.0, "the other subtitle's timing is not put on it");
        drop(mpv);
        // The film's choice is the film's: the preference is the setting's.
        assert_eq!(rig.subtitles.preferences().language.as_deref(), Some("tr"));
    }

    #[tokio::test]
    async fn a_delay_set_by_hand_is_kept_until_auto_sync_is_asked_for() {
        let rig = rig(Worker { apply: properties(), polls_before_done: 1, ..Worker::default() }, turkish()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let mpv = Arc::clone(&rig.mpv);
        until("the automatic choice is on", || mpv.lock().unwrap().sid == Some(3)).await;
        rig.subtitles.delay_moved();
        rig.mpv.lock().unwrap().delay = 0.5;
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(rig.mpv.lock().unwrap().delay, 0.5);
        let tracks = rig.subtitles.player.tracks().await;
        assert_eq!(rig.subtitles.unified(&tracks)[2]["sync"]["state"], "ready");
        assert!(rig.subtitles.auto_sync().await);
        assert!((rig.mpv.lock().unwrap().delay - 1.82).abs() < 1e-9);
    }

    #[tokio::test]
    async fn a_corrected_file_is_never_swapped_in() {
        // An older worker's answer for a different cut: a remapped file. The
        // rule now is to refuse such a subtitle, not to rescue it.
        let corrected = json!({"kind": "file", "key": "c".repeat(32), "url": "http://127.0.0.1:8790/media/subtitles/file/corrected.srt"});
        let rig = rig(Worker { apply: corrected, ..Worker::default() }, turkish()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let seen = Arc::clone(&rig.seen);
        until("the first answer is in", || syncs(&seen) >= 1).await;
        tokio::time::sleep(Duration::from_millis(1000)).await;
        let mpv = rig.mpv.lock().unwrap();
        assert!(!mpv.tracks.iter().any(|t| t["external-filename"] == "http://127.0.0.1:8790/media/subtitles/file/corrected.srt"));
        assert!(!mpv.log.iter().any(|c| c[0] == "sub-remove"));
        assert_eq!((mpv.delay, mpv.speed), (0.0, 1.0));
    }

    #[tokio::test]
    async fn a_rejected_automatic_choice_moves_to_the_next_of_its_language() {
        let rig = rig(Worker { apply: Value::Null, ..Worker::default() }, turkish()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let seen = Arc::clone(&rig.seen);
        until("the second Turkish candidate is loaded", || {
            seen.lock().unwrap().iter().any(|l| l.contains("\"candidate\":\"ext:tr2\""))
        })
        .await;
        // Never the English one: the language is the viewer's.
        assert!(!rig.seen.lock().unwrap().iter().any(|l| l.contains("ext:en1") && l.starts_with("POST /media/subtitles/load")));
    }

    /// The unified list, once `done` says it has settled.
    async fn settled(subtitles: &Arc<Subtitles>, done: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..100 {
            let tracks = subtitles.player.tracks().await;
            let list = subtitles.unified(&tracks);
            if done(&list) {
                return list;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("never settled");
    }

    fn entry<'a>(list: &'a Value, id: &str) -> Option<&'a Value> {
        list.as_array().unwrap().iter().find(|t| t["id"] == id)
    }

    #[tokio::test]
    async fn every_automatic_choice_refused_leaves_none_of_them_on() {
        // The first Turkish one is a trailer's, the second another
        // timebase: both shown not to fit. Neither is left on as a last
        // resort, and the film has no Turkish text of its own: off.
        let rig = rig(Worker { apply: Value::Null, misfit: Some("tr1"), ..Worker::default() }, turkish()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let seen = Arc::clone(&rig.seen);
        until("both were answered", || syncs(&seen) >= 2).await;
        let mpv = Arc::clone(&rig.mpv);
        until("subtitles are off", || mpv.lock().unwrap().sid.is_none()).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(rig.mpv.lock().unwrap().sid, None);
        // And the menu, with the setting off, does not offer them.
        let tracks = rig.subtitles.player.tracks().await;
        let list = rig.subtitles.unified(&tracks);
        assert!(entry(&list, "ext:tr1").is_none() && entry(&list, "ext:tr2").is_none(), "{list:?}");
        assert!(entry(&list, "ext:en1").is_some());
        // Asked for, they are there, each with why.
        rig.subtitles.set_show_incompatible(true).await;
        let list = rig.subtitles.unified(&rig.subtitles.player.tracks().await);
        assert_eq!(entry(&list, "ext:tr1").unwrap()["sync"]["eligibility"], "REJECT_PARTIAL");
        assert_eq!(entry(&list, "ext:tr2").unwrap()["sync"]["eligibility"], "REJECT_TIMEBASE_MISMATCH");
    }

    #[tokio::test]
    async fn a_wrong_release_is_never_put_on_and_nothing_fitting_is_said() {
        // Both Turkish ones are for another release. Neither is left on --
        // not as a last resort, not untimed -- and the control plane says
        // why subtitles are off rather than leaving them silently off.
        let rig = rig(Worker { apply: Value::Null, refusal: Some("REJECT_WRONG_RELEASE"), ..Worker::default() }, turkish()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let seen = Arc::clone(&rig.seen);
        until("both were answered", || syncs(&seen) >= 2).await;
        let subtitles = Arc::clone(&rig.subtitles);
        until("the outcome is said", || subtitles.status()["outcome"] == "no-match").await;
        assert_eq!(rig.mpv.lock().unwrap().sid, None);
        let status = rig.subtitles.status();
        assert_eq!(status["language"], "tr");
        assert_eq!(
            status["providers"],
            json!([{"name": "OpenSubtitles.com", "state": "not-configured"},
                   {"name": "OpenSubtitles", "state": "suspended"}])
        );
        // Even with incompatible ones shown, a wrong release is not put on.
        rig.subtitles.set_show_incompatible(true).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(rig.mpv.lock().unwrap().sid, None);
        // The viewer picks one anyway: their choice, and nothing more to say.
        assert!(rig.subtitles.choose("ext:tr1", false, false).await);
        assert_eq!(rig.subtitles.status()["outcome"], Value::Null);
    }

    #[tokio::test]
    async fn one_that_fits_says_nothing() {
        let rig = rig(Worker { apply: properties(), ..Worker::default() }, turkish()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let mpv = Arc::clone(&rig.mpv);
        until("the timing is in effect", || (mpv.lock().unwrap().delay - 1.82).abs() < 1e-9).await;
        assert!(rig.mpv.lock().unwrap().sid.is_some());
        assert_eq!(rig.subtitles.status()["outcome"], Value::Null);
    }

    fn shown() -> Preferences {
        Preferences { show_incompatible_subtitles: Some(true), ..turkish() }
    }

    fn language_of(mpv: &Mpv, sid: Option<i64>) -> Option<String> {
        mpv.tracks
            .iter()
            .find(|t| t["type"] == "sub" && t["id"].as_i64() == sid)
            .and_then(|t| t["lang"].as_str().map(str::to_owned))
    }

    #[tokio::test]
    async fn an_inconclusive_one_is_never_shown_while_incompatible_ones_are_hidden() {
        // The default: "AutoSync uyumsuz altyazıları göster" off. Both
        // Turkish ones are INCONCLUSIVE; neither is left on, neither is in
        // the menu, and the film has no Turkish text of its own: off.
        let rig = rig(Worker { apply: Value::Null, refusal: Some("INCONCLUSIVE"), ..Worker::default() }, turkish()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let seen = Arc::clone(&rig.seen);
        until("both were answered", || syncs(&seen) >= 2).await;
        let mpv = Arc::clone(&rig.mpv);
        until("subtitles are off", || mpv.lock().unwrap().sid.is_none()).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(rig.mpv.lock().unwrap().sid, None);
        let list = rig.subtitles.unified(&rig.subtitles.player.tracks().await);
        assert!(entry(&list, "ext:tr1").is_none() && entry(&list, "ext:tr2").is_none(), "{list:?}");
        // Picked anyway (an old menu), it is not put on.
        assert!(!rig.subtitles.choose("ext:tr1", false, false).await);
        assert_eq!(rig.mpv.lock().unwrap().sid, None);
    }

    #[tokio::test]
    async fn when_nothing_could_be_told_the_first_stays_on_untimed() {
        // With incompatible ones shown, INCONCLUSIVE is not "does not fit":
        // the best-ranked stays on, as it came, and nothing is timed.
        let rig = rig(Worker { apply: Value::Null, refusal: Some("INCONCLUSIVE"), ..Worker::default() }, shown()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let subtitles = Arc::clone(&rig.subtitles);
        let list = settled(&subtitles, |list| {
            entry(list, "ext:tr2").is_some_and(|e| e["sync"]["state"] == "rejected")
        })
        .await;
        assert_eq!(entry(&list, "ext:tr1").unwrap()["sync"]["eligibility"], "INCONCLUSIVE");
        let mpv = Arc::clone(&rig.mpv);
        until("the first is back on", || mpv.lock().unwrap().sid == Some(3)).await;
        assert_eq!(rig.mpv.lock().unwrap().delay, 0.0);
        // Turned off now, it comes off the screen and out of the menu.
        rig.subtitles.set_show_incompatible(false).await;
        let mpv = Arc::clone(&rig.mpv);
        until("it is off", || mpv.lock().unwrap().sid.is_none()).await;
        let list = rig.subtitles.unified(&rig.subtitles.player.tracks().await);
        assert!(entry(&list, "ext:tr1").is_none() && entry(&list, "ext:tr2").is_none(), "{list:?}");
    }

    #[tokio::test]
    async fn when_nothing_could_be_told_the_one_that_covers_the_film_stays_on() {
        // The film is 5400 s. tr1, the first tried, is the 25-frame timing
        // of the same text and ends 4 % early; tr2 ends just before the film.
        let worker = Worker {
            apply: Value::Null,
            refusal: Some("INCONCLUSIVE"),
            last_cues: &[("tr1", 5175.0), ("tr2", 5380.0)],
            ..Worker::default()
        };
        let rig = rig(worker, shown()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let subtitles = Arc::clone(&rig.subtitles);
        let list = settled(&subtitles, |list| {
            entry(list, "ext:tr2").is_some_and(|e| e["sync"]["state"] == "rejected" && e["selected"] == true)
        })
        .await;
        assert_eq!(entry(&list, "ext:tr1").unwrap()["selected"], false);
        assert_eq!(rig.mpv.lock().unwrap().delay, 0.0);
    }

    #[tokio::test]
    async fn when_nothing_could_be_confirmed_no_estimate_is_put_on_however_many_windows_agree() {
        // The user's rule (2026-12-22): only what AutoSync accepted is timed.
        // Shown or not, a refused one is never put at the engine's estimate.
        for (preferences, shown_untimed) in [(turkish(), false), (shown(), true)] {
            let worker = Worker {
                apply: Value::Null,
                refusal: Some("INCONCLUSIVE"),
                inliers: Some(3),
                last_cues: &[("tr1", 5175.0), ("tr2", 5380.0)],
                ..Worker::default()
            };
            let rig = rig(worker, preferences).await;
            rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
            let seen = Arc::clone(&rig.seen);
            until("both were answered", || syncs(&seen) >= 2).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            let mpv = rig.mpv.lock().unwrap();
            assert_eq!(mpv.delay, 0.0);
            assert_eq!(mpv.sid.is_some(), shown_untimed);
        }
    }

    #[tokio::test]
    async fn an_estimate_one_window_agrees_on_is_not_used() {
        for (preferences, shown_untimed) in [(turkish(), false), (shown(), true)] {
            let worker = Worker {
                apply: Value::Null,
                refusal: Some("INCONCLUSIVE"),
                inliers: Some(1),
                ..Worker::default()
            };
            let rig = rig(worker, preferences).await;
            rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
            let seen = Arc::clone(&rig.seen);
            until("both were answered", || syncs(&seen) >= 2).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            let mpv = rig.mpv.lock().unwrap();
            assert_eq!(mpv.delay, 0.0);
            assert_eq!(mpv.sid.is_some(), shown_untimed);
        }
    }

    #[tokio::test]
    async fn a_subtitle_picked_by_hand_and_refused_is_taken_off() {
        let rig = rig(Worker { apply: Value::Null, refusal: Some("INCONCLUSIVE"), ..Worker::default() }, turkish()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let seen = Arc::clone(&rig.seen);
        until("the automatic choice is answered", || syncs(&seen) >= 2).await;
        assert!(rig.subtitles.choose("ext:en1", false, false).await);
        {
            let mpv = rig.mpv.lock().unwrap();
            assert_eq!(language_of(&mpv, mpv.sid).as_deref(), Some("en"));
        }
        let mpv = Arc::clone(&rig.mpv);
        until("the refused pick is off", || mpv.lock().unwrap().sid.is_none()).await;
        let list = rig.subtitles.unified(&rig.subtitles.player.tracks().await);
        assert!(entry(&list, "ext:en1").is_none(), "{list:?}");
    }

    #[tokio::test]
    async fn every_subtitle_of_the_language_is_checked_not_only_the_first_that_fits() {
        let rig = rig(Worker { apply: properties(), ..Worker::default() }, turkish()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let subtitles = Arc::clone(&rig.subtitles);
        let list = settled(&subtitles, |list| {
            entry(list, "ext:tr2").is_some_and(|e| e["sync"]["state"] == "ready")
        })
        .await;
        assert_eq!(entry(&list, "ext:tr1").unwrap()["sync"]["state"], "applied");
        assert_eq!(entry(&list, "ext:tr2").unwrap()["sync"]["eligibility"], "ACCEPT_TIMELINE_COMPATIBLE");
        // The first stays the one on; the other language is not touched.
        assert_eq!(rig.mpv.lock().unwrap().sid, Some(3));
        assert_eq!(syncs(&rig.seen), 2);
        assert!(!rig.seen.lock().unwrap().iter().any(|l| l.contains("\"candidate\":\"ext:en1\"")));
    }

    #[tokio::test]
    async fn one_its_metadata_refused_is_never_downloaded_automatically() {
        let rig = rig(Worker { apply: properties(), metadata_refused: true, ..Worker::default() }, turkish()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let mpv = Arc::clone(&rig.mpv);
        until("the second Turkish one is timed", || (mpv.lock().unwrap().delay - 1.82).abs() < 1e-9).await;
        let seen = rig.seen.lock().unwrap().clone();
        assert!(!seen.iter().any(|l| l.contains("\"candidate\":\"ext:tr1\"")), "{seen:?}");
        let list = rig.subtitles.unified(&rig.subtitles.player.tracks().await);
        // Out of the menu, and the one on is named by its provider.
        assert!(entry(&list, "ext:tr1").is_none());
        let on = entry(&list, "ext:tr2").unwrap();
        assert_eq!((on["provider"].as_str(), on["provider_name"].as_str()), (Some("opensubtitles_v3"), Some("OpenSubtitles v3")));
        assert_eq!(on["selected"], true);
    }

    #[tokio::test]
    async fn chosen_by_hand_one_its_metadata_refused_stays_on_untimed() {
        // With incompatible ones shown; hidden, it cannot be put on at all.
        let rig = rig(Worker { apply: properties(), metadata_refused: true, ..Worker::default() }, shown()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let mpv = Arc::clone(&rig.mpv);
        until("the automatic choice is timed", || (mpv.lock().unwrap().delay - 1.82).abs() < 1e-9).await;
        let before = syncs(&rig.seen);
        assert!(rig.subtitles.choose("ext:tr1", false, false).await);
        // Downloaded now, because it was asked for; put on; never timed.
        assert!(rig.seen.lock().unwrap().iter().any(|l| l.contains("\"candidate\":\"ext:tr1\"")));
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(!rig.subtitles.auto_sync().await);
        assert_eq!(syncs(&rig.seen), before);
        assert_eq!(rig.mpv.lock().unwrap().delay, 0.0);
        let list = rig.subtitles.unified(&rig.subtitles.player.tracks().await);
        assert_eq!(entry(&list, "ext:tr1").unwrap()["selected"], true, "the one on is listed");
    }

    #[tokio::test]
    async fn a_used_up_quota_passes_on_to_the_next() {
        let rig = rig(Worker { apply: properties(), quota: Some("tr1"), ..Worker::default() }, turkish()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let mpv = Arc::clone(&rig.mpv);
        until("the second Turkish one is timed", || (mpv.lock().unwrap().delay - 1.82).abs() < 1e-9).await;
        let list = rig.subtitles.unified(&rig.subtitles.player.tracks().await);
        assert_eq!(entry(&list, "ext:tr1").unwrap()["unavailable"], "quota-exhausted");
        assert_eq!(entry(&list, "ext:tr2").unwrap()["selected"], true);
    }

    #[tokio::test]
    async fn the_preference_set_during_a_film_is_kept_and_put_on() {
        let rig = rig(Worker { apply: properties(), ..Worker::default() }, Preferences::default()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let seen = Arc::clone(&rig.seen);
        until("the candidates are known", || {
            seen.lock().unwrap().iter().any(|l| l.starts_with("POST /media/subtitles/prepare"))
        })
        .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        // The file's English track.
        assert!(rig.subtitles.set_preference(Some("eng".into())).await.applying);
        let mpv = Arc::clone(&rig.mpv);
        until("the English one is on", || mpv.lock().unwrap().sid == Some(1)).await;
        assert_eq!(rig.subtitles.preferences().language.as_deref(), Some("en"));
        // Turkish: only fetched ones exist, so one of those.
        assert!(rig.subtitles.set_preference(Some("tr".into())).await.applying);
        let mpv = Arc::clone(&rig.mpv);
        until("a Turkish one is on", || {
            let mpv = mpv.lock().unwrap();
            language_of(&mpv, mpv.sid).as_deref() == Some("tr")
        })
        .await;
        // Off.
        assert_eq!(rig.subtitles.set_preference(None).await, Kept { applying: true, unsaved: None });
        let mpv = Arc::clone(&rig.mpv);
        until("it is off", || mpv.lock().unwrap().sid.is_none()).await;
        assert_eq!(rig.subtitles.preferences().enabled, Some(false));
        // On the disk by the time it answers, for the next film.
        let kept: Preferences = serde_json::from_slice(&std::fs::read(&rig.subtitles.preferences_file).unwrap()).unwrap();
        assert_eq!(kept.enabled, Some(false));
        assert_eq!(kept.language.as_deref(), Some("tr"));
    }

    /// A subtitle that does not come and a player that does not answer hold
    /// up no setting: each is on the disk when it answers, whatever came
    /// before it is still waiting for. And the film has what was chosen last,
    /// without waiting for what was asked for first, nor ever showing it.
    #[tokio::test]
    async fn settings_are_kept_while_the_film_is_not_answering() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let worker = Worker { loads: Some(Arc::clone(&gate)), ..Worker::default() };
        let rig = rig(worker, Preferences::default()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let subtitles = Arc::clone(&rig.subtitles);
        until("the candidates are known", || {
            subtitles.with_film(0, |film| !film.candidates.is_empty()) == Some(true)
        })
        .await;
        let kept = || -> Preferences {
            serde_json::from_slice(&std::fs::read(&rig.subtitles.preferences_file).unwrap()).unwrap()
        };
        let soon = Duration::from_millis(500);

        // Turkish, whose file the worker is asked for and does not give.
        let answer = tokio::time::timeout(soon, rig.subtitles.set_preference(Some("tr".into()))).await;
        assert_eq!(answer.expect("kept without the film"), Kept { applying: true, unsaved: None });
        let seen = Arc::clone(&rig.seen);
        until("the file is asked for", || {
            seen.lock().unwrap().iter().any(|l| l.starts_with("POST /media/subtitles/load"))
        })
        .await;
        // And the player says nothing either.
        rig.mpv.lock().unwrap().silent = true;
        for language in ["de", "fr", "tr"] {
            let answer = tokio::time::timeout(soon, rig.subtitles.set_audio_language(language)).await;
            assert_eq!(answer.expect("kept without the film").unwrap().unsaved, None);
            assert_eq!(kept().audio_language(), language);
        }
        for language in [Some("en"), None] {
            let answer = tokio::time::timeout(soon, rig.subtitles.set_preference(language.map(str::to_owned))).await;
            assert_eq!(answer.expect("kept without the film").unsaved, None);
        }
        assert_eq!(kept().enabled, Some(false));
        assert_eq!(rig.subtitles.preferences().as_settings()["subtitle_chosen"], true);

        // The player comes round, and the file is still not given: "Kapalı",
        // pressed now that it can be told, is in effect at once. Then the
        // file is given, and stays off the screen.
        rig.mpv.lock().unwrap().silent = false;
        rig.subtitles.set_preference(None).await;
        until("the film has caught up", || !rig.subtitles.catching_up.lock().unwrap().language).await;
        gate.add_permits(1);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mpv = rig.mpv.lock().unwrap();
        let sids: Vec<&Value> =
            mpv.log.iter().filter(|c| c[0] == "set_property" && c[1] == "sid").map(|c| &c[2]).collect();
        assert_eq!(sids, [&json!("no")]);
    }

    /// The next film is told at once, whatever the one before it was still
    /// being told: its subtitle does not stay on behind that.
    #[tokio::test]
    async fn the_next_film_does_not_wait_for_the_one_before() {
        let worker = Worker { loads: Some(Arc::new(tokio::sync::Semaphore::new(0))), ..Worker::default() };
        let rig = rig(worker, Preferences::default()).await;
        let subtitles = Arc::clone(&rig.subtitles);
        subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        until("the candidates are known", || {
            subtitles.with_film(0, |film| !film.candidates.is_empty()) == Some(true)
        })
        .await;
        subtitles.set_preference(Some("tr".into())).await;
        until("the file is asked for", || {
            rig.seen.lock().unwrap().iter().any(|l| l.starts_with("POST /media/subtitles/load"))
        })
        .await;

        subtitles.player.film_for_tests(1);
        *subtitles.film.lock().unwrap() = Some(Film { number: 1, ..Film::default() });
        rig.mpv.lock().unwrap().sid = Some(1);
        assert!(subtitles.set_preference(None).await.applying);
        until("the second film's is off", || rig.mpv.lock().unwrap().sid.is_none()).await;
        assert!(subtitles.with_film(1, |film| film.selected.as_deref() == Some("off")).unwrap());

        // A change that was made during the film before, and comes late, has
        // nothing to say to this one, nor stops what it is being told.
        let turn = subtitles.catching_up.lock().unwrap().turn;
        subtitles.catch_up(0, |behind| behind.language = true);
        let behind = subtitles.catching_up.lock().unwrap();
        assert_eq!((behind.film, behind.turn), (1, turn));
    }

    /// A file that waits its turn to be given to the player is not given to
    /// the film that has begun meanwhile.
    #[tokio::test]
    async fn a_file_is_not_given_to_the_next_film() {
        let rig = rig(Worker::default(), Preferences::default()).await;
        let subtitles = Arc::clone(&rig.subtitles);
        subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        until("the candidates are known", || {
            subtitles.with_film(0, |film| !film.candidates.is_empty()) == Some(true)
        })
        .await;
        let another = subtitles.adding.lock().await;
        let late = tokio::spawn({
            let subtitles = Arc::clone(&subtitles);
            async move { subtitles.load(0, "ext:tr1", false).await }
        });
        until("the worker has given it", || {
            rig.seen.lock().unwrap().iter().any(|l| l.starts_with("POST /media/subtitles/load"))
        })
        .await;
        subtitles.player.film_for_tests(1);
        drop(another);
        assert_eq!(late.await.unwrap(), None);
        assert!(rig.mpv.lock().unwrap().log.iter().all(|c| c[0] != "sub-add"));
    }

    /// Stopped while the player is taking a file in: the file is put down as
    /// the film's before anything else, so no track is left that the menu
    /// would show as the film's own; and it is not put on.
    #[tokio::test]
    async fn a_file_the_player_was_given_is_put_down_before_stopping() {
        let rig = rig(Worker::default(), Preferences::default()).await;
        let subtitles = Arc::clone(&rig.subtitles);
        subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        until("the candidates are known", || {
            subtitles.with_film(0, |film| !film.candidates.is_empty()) == Some(true)
        })
        .await;
        rig.mpv.lock().unwrap().slow = Duration::from_millis(250);
        subtitles.set_preference(Some("tr".into())).await;
        let mpv = Arc::clone(&rig.mpv);
        until("the player has the file", || mpv.lock().unwrap().log.iter().any(|c| c[0] == "sub-add")).await;
        subtitles.set_preference(None).await;
        until("the film has caught up", || !subtitles.catching_up.lock().unwrap().language).await;
        assert!(subtitles.with_film(0, |film| film.loaded.contains_key("ext:tr1")).unwrap());
        let mpv = rig.mpv.lock().unwrap();
        assert_eq!(mpv.log.iter().filter(|c| c[0] == "sub-add").count(), 1);
        assert_eq!(mpv.sid, None);
    }

    /// Picked by hand after the setting and before the film was told of it:
    /// the pick is the newer of the two.
    #[tokio::test]
    async fn a_subtitle_picked_after_the_setting_stays() {
        let rig = rig(Worker::default(), Preferences::default()).await;
        rig.subtitles.begin(0, "s".repeat(32), None, None);
        rig.subtitles.with_film(0, |film| film.manual = true).expect("a film");
        rig.subtitles.put_preferred_on(0).await;
        assert!(rig.mpv.lock().unwrap().log.iter().all(|c| c[0] != "set_property"), "left alone");
    }

    /// Languages pressed faster than the disk: whichever write runs last, the
    /// file ends as the last choice, and no half-written one is left.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rapid_choices_leave_the_last_one_on_the_disk() {
        let rig = rig(Worker::default(), Preferences::default()).await;
        for round in 0..20 {
            let mut writes: Vec<Writing> = (0..12)
                .map(|n| rig.subtitles.remember(|p| p.language = Some(format!("l{round}-{n}"))))
                .collect();
            // Awaited in the order that would hide nothing.
            while let Some(writing) = writes.pop() {
                assert_eq!(writing.kept(true).await.unsaved, None);
            }
            let kept: Preferences =
                serde_json::from_slice(&std::fs::read(&rig.subtitles.preferences_file).unwrap()).unwrap();
            assert_eq!(kept.language.as_deref(), Some(format!("l{round}-11").as_str()));
        }
        assert!(!rig.subtitles.preferences_file.with_extension("partial").exists());
    }

    /// A disk that takes nothing: the choice is in force and its answer says
    /// that it will not outlive the control plane.
    #[tokio::test]
    async fn a_choice_that_cannot_be_saved_says_so() {
        let rig = rig(Worker::default(), Preferences::default()).await;
        std::fs::remove_file(&rig.subtitles.preferences_file).unwrap();
        std::fs::create_dir(&rig.subtitles.preferences_file).unwrap();
        let kept = rig.subtitles.set_audio_language("tur").await.unwrap();
        assert!(kept.unsaved.is_some());
        assert_eq!(rig.subtitles.preferences().audio_language(), "tr");
        let _ = std::fs::remove_dir(&rig.subtitles.preferences_file);
    }

    #[tokio::test]
    async fn choosing_off_and_an_unloaded_external() {
        let rig = rig(Worker { apply: properties(), ..Worker::default() }, Preferences::default()).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        tokio::time::sleep(Duration::from_millis(300)).await;
        // Nobody chose before: nothing was put on.
        assert_eq!(rig.mpv.lock().unwrap().sid, None);
        assert!(rig.subtitles.choose("ext:en1", false, false).await);
        let on = rig.mpv.lock().unwrap().sid;
        assert!(on.is_some());
        assert!(rig.subtitles.choose("off", false, false).await);
        assert_eq!(rig.mpv.lock().unwrap().sid, None);
        assert_eq!(rig.subtitles.preferences().enabled, None);
        let text = rig.subtitles.text().await;
        assert_eq!(text["text"], "");
        assert_eq!(text["ass"], "");
    }

    #[tokio::test]
    async fn h_an_external_chosen_over_the_preferred_embedded_one_is_checked_and_kept() {
        // The film has its own Turkish track, which is what comes on; the
        // viewer picks a fetched Turkish one instead. It is checked (the
        // embedded track is only the worker's timing reference), found to be
        // another timebase, and stays on as the viewer's choice, untimed.
        // Shown, the refused one can be picked at all.
        let rig = rig(Worker { apply: Value::Null, ..Worker::default() }, shown()).await;
        rig.mpv.lock().unwrap().tracks.push(json!({"id": 9, "type": "sub", "lang": "tur", "external": false, "codec": "subrip"}));
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let mpv = Arc::clone(&rig.mpv);
        until("the embedded Turkish track is on", || mpv.lock().unwrap().sid == Some(9)).await;
        // The fetched ones are checked beside it, and none is put on.
        let seen = Arc::clone(&rig.seen);
        until("both fetched Turkish ones are analysed", || syncs(&seen) == 2).await;
        assert_eq!(rig.mpv.lock().unwrap().sid, Some(9));
        assert!(rig.subtitles.choose("ext:tr2", false, false).await);
        let chosen = rig.mpv.lock().unwrap().sid;
        assert!(chosen.is_some() && chosen != Some(9));
        let subtitles = Arc::clone(&rig.subtitles);
        let mut refused = Value::Null;
        for _ in 0..100 {
            let tracks = subtitles.player.tracks().await;
            let list = subtitles.unified(&tracks);
            if let Some(entry) = list.as_array().unwrap().iter().find(|t| t["id"] == "ext:tr2") {
                if entry["sync"]["state"] == "rejected" {
                    refused = entry.clone();
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(refused["sync"]["eligibility"], "REJECT_TIMEBASE_MISMATCH", "{refused:?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mpv = rig.mpv.lock().unwrap();
        assert_eq!(mpv.sid, chosen, "the viewer's choice stays, embedded or not");
        assert_eq!(mpv.delay, 0.0);
        drop(mpv);
        // Already answered, it is not analysed again, and nothing else is
        // tried in its place.
        assert_eq!(syncs(&rig.seen), 2);
    }

    #[tokio::test]
    async fn i_with_auto_sync_off_nothing_is_analysed_or_timed() {
        let off = Preferences { auto_sync_enabled: Some(false), ..turkish() };
        let rig = rig(Worker { apply: properties(), ..Worker::default() }, off).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let mpv = Arc::clone(&rig.mpv);
        until("the Turkish subtitle is on", || mpv.lock().unwrap().sid == Some(3)).await;
        assert!(rig.subtitles.choose("ext:tr2", false, false).await);
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert_eq!(syncs(&rig.seen), 0);
        assert_eq!(rig.mpv.lock().unwrap().delay, 0.0);
        // Asked for in so many words (Ok on the delay), it is done.
        assert!(rig.subtitles.auto_sync().await);
        let seen = Arc::clone(&rig.seen);
        until("the requested analysis ran", || syncs(&seen) == 1).await;
        let mpv = Arc::clone(&rig.mpv);
        until("the requested timing is on", || (mpv.lock().unwrap().delay - 1.82).abs() < 1e-9).await;
    }

    #[tokio::test]
    async fn turning_auto_sync_on_during_a_film_times_the_subtitle_that_is_on() {
        let off = Preferences { auto_sync_enabled: Some(false), ..turkish() };
        let rig = rig(Worker { apply: properties(), ..Worker::default() }, off).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let mpv = Arc::clone(&rig.mpv);
        until("the Turkish subtitle is on", || mpv.lock().unwrap().sid == Some(3)).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(syncs(&rig.seen), 0);
        assert!(rig.subtitles.set_auto_sync(true).await.applying);
        let mpv = Arc::clone(&rig.mpv);
        until("the timing is on", || (mpv.lock().unwrap().delay - 1.82).abs() < 1e-9).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let kept: Preferences = serde_json::from_slice(&std::fs::read(&rig.subtitles.preferences_file).unwrap()).unwrap();
        assert_eq!(kept.auto_sync_enabled, Some(true));
        assert_eq!(kept.language.as_deref(), Some("tr"), "the language is its own setting");
    }

    #[tokio::test]
    async fn the_same_file_under_another_id_is_not_analysed_again() {
        // ext:tr2 is the file ext:tr1 was: the first is refused, the second
        // is skipped as a duplicate rather than sent to the worker again.
        // Shown in the menu for the test to read: it is left out by default.
        let shown = Preferences { show_incompatible_subtitles: Some(true), ..turkish() };
        let rig = rig(Worker { apply: Value::Null, twins: true, ..Worker::default() }, shown).await;
        rig.subtitles.begin(0, "s".repeat(32), watch(), Some(5400));
        let subtitles = Arc::clone(&rig.subtitles);
        let mut duplicate = Value::Null;
        for _ in 0..100 {
            let tracks = subtitles.player.tracks().await;
            let list = subtitles.unified(&tracks);
            if let Some(entry) = list.as_array().unwrap().iter().find(|t| t["id"] == "ext:tr2") {
                if !entry["sync"].is_null() && entry["sync"]["state"] == "rejected" {
                    duplicate = entry.clone();
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(duplicate["sync"]["eligibility"], "REJECT_DUPLICATE", "{duplicate:?}");
        assert_eq!(syncs(&rig.seen), 1);
    }
}
