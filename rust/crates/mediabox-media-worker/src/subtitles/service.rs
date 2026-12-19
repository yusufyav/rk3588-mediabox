//! The subtitle system as the rest of the media core sees it
//! (`media/subtitles/service.py`).
//!
//! For one playing film (one media session):
//!
//! ```text
//! prepare   which external subtitles there are for it, best first
//! load      one of them, fetched, checked and served on the loopback
//! sync      whether it belongs to this film's timeline (`eligibility`), and
//!           if it does, the offset its lines need -- in the background, kept
//! file      the bytes of a kept subtitle, for the player
//! ```
//!
//! The network stays here: the player is given
//! `http://127.0.0.1:.../media/subtitles/file/<key>.srt`, never an addon's
//! URL. Every child (ffmpeg, the sync engine) is started through `child`,
//! and a job's cancel reaches whichever is running.
//!
//! Bounds the reference left open are closed here: at most
//! [`MAX_CONTEXTS`] film contexts (only a dead session's is let go; one more
//! live session is refused before anything of it starts), at most
//! [`MAX_RUNNING_JOBS`] syncs in progress, and one analysis -- one ffmpeg
//! or one engine process of a sound analysis -- at a time, as the reference
//! had it, plus at most [`MAX_ENGINE_CHILDREN`] engine processes of the
//! pre-filter.

use super::audio::{self, ListenConfig, ListenError, has_centre};
use super::eligibility::{self, Eligibility, Reference, Thresholds, Verdict};
use super::formats::{Document, SubtitleFormatError, parse};
use super::mkv::{self, ContainerIndex, IndexUnavailable};
use super::accounts;
use super::opensubtitles::{self, Credentials, OpenSubtitlesCom};
use super::pyfloat as pf;
use super::runner::{Engine, Facts};
use super::store::{DEFAULT_CEILING_BYTES, SubtitleStore};
use super::sync::{self as engine, Interval, Plan, SyncResult, Window};
use crate::cancel::{Cancel, StopOnDrop};
use crate::digest::{digest, valid_key};
use crate::error::MediaError;
use crate::http::{self, Access};
use crate::inspector::MediaInfo;
use crate::language::canonical;
use crate::log;
use crate::proxy::gateway::SourceGateway;
use crate::py;
use crate::security::{
    LocalPaths, SourcePolicy, local_grant, open_local_file, validate_source_url,
};
use crate::stremio::models::{Stream, Subtitle, SubtitleSource};
use serde_json::{Map, Value, json};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

const LOGGER: &str = "media.subtitles";

/// The most a sync may make this box download of a film streamed over HTTP.
pub const DEFAULT_MAX_BYTES: i64 = 2 * 1024 * 1024 * 1024;
/// Fewer affordable windows than this and an HTTP source is not listened to.
pub const MIN_AFFORDABLE_WINDOWS: i64 = 12;
pub const WINDOW_SECONDS: f64 = 30.0;
/// OpenSubtitles.com's candidates offered per language, whatever their
/// metadata says; the free providers' are offered every one.
pub const PER_LANGUAGE: usize = 3;
/// How long the list waits for a provider's search.
pub const PROVIDER_SEARCH_SECONDS: f64 = 20.0;
/// mbidx-5: references kept as "no-range-support" because a redirect to
/// the file's host dropped the range (http.rs) are not believed; read again.
/// mbidx-6: an English track tagged with its region ("en-US") was not taken
/// for English, and another language's was chosen before it; chosen again.
pub const REFERENCE_VERSION: &str = "mbidx-6";
/// Dialogue tracks tried as the reference, in `reference_order`.
pub const REFERENCE_TRIES: usize = 3;
/// Two tracks that "confirm" each other this far apart are not one timeline.
pub const CONSENSUS_OFFSET: f64 = 1.0;
/// Film contexts kept. Only a dead session's is let go for a new one; with
/// this many live sessions a new session is refused
/// (`SUBTITLE_CONTEXT_BUSY`).
pub const MAX_CONTEXTS: usize = 32;
/// Syncs in progress at once; one more is refused, not queued.
pub const MAX_RUNNING_JOBS: usize = 16;
/// Engine processes of the pre-filter at once.
pub const MAX_ENGINE_CHILDREN: usize = 2;
/// Finished jobs kept before the oldest are forgotten.
const MAX_JOBS: usize = 64;
const PRUNED_JOBS: usize = 16;
const KEPT_REFERENCES: usize = 16;
const SUBTITLE_BYTES: usize = 8 * 1024 * 1024;
/// How long a listening window's gateway grant lives beyond ffmpeg's own
/// deadline.
const LISTEN_GRANT_MARGIN: f64 = 15.0;

/// `f"{ALGORITHM}+{VERSION}+{REFERENCE_VERSION}"`.
pub fn sync_version() -> String {
    format!(
        "{}+{}+{REFERENCE_VERSION}",
        engine::ALGORITHM,
        eligibility::VERSION
    )
}

/// Which dialogue track is asked first to be the timing reference.
pub fn reference_order(reference: &Reference) -> (i64, i64, i64) {
    (
        // English by its primary subtag: a muxer's "en-US" or "en-GB" is
        // as English as "en".
        if reference.language.as_deref().and_then(|code| code.split('-').next()) == Some("en") {
            0
        } else {
            1
        },
        if reference.kind == "text" { 0 } else { 1 },
        -(reference.times.len() as i64),
    )
}

// ---------------------------------------------------------------- context

#[derive(Debug, Clone, Default)]
pub struct VideoContext {
    pub session_id: String,
    pub source_url: String,
    /// "torrent" | "http" | "file"
    pub kind: String,
    pub duration: Option<f64>,
    pub size: Option<i64>,
    pub filename: Option<String>,
    pub video_hash: Option<String>,
    pub identity: String,
    pub stream: Option<Stream>,
    pub type_name: Option<String>,
    pub item_id: Option<String>,
    pub video_id: Option<String>,
    pub title: Option<String>,
    /// Candidates by id, in the order offered.
    pub candidates: Vec<(String, Subtitle)>,
    /// Candidate id -> kept key, in the order loaded.
    pub loaded: Vec<(String, String)>,
    /// (channels, layout) of each audio track, as `0:a:N` counts them.
    pub audio: Vec<(Option<i64>, Option<String>)>,
    pub video_rate: Option<f64>,
    pub container: Option<String>,
    pub embedded_subtitles: Option<usize>,
}

impl VideoContext {
    pub fn as_json(&self) -> Value {
        json!({
            "sessionId": self.session_id,
            "kind": self.kind,
            "identity": self.identity,
            "videoHash": self.video_hash,
            "videoSize": self.size,
            "filename": self.filename,
            "duration": self.duration,
            "videoRate": self.video_rate,
        })
    }

    fn candidate(&self, id: &str) -> Option<&Subtitle> {
        self.candidates
            .iter()
            .find(|(c, _)| c == id)
            .map(|(_, s)| s)
    }

    fn loaded_key(&self, id: &str) -> Option<&str> {
        self.loaded
            .iter()
            .find(|(c, _)| c == id)
            .map(|(_, k)| k.as_str())
    }
}

type Context = Arc<Mutex<VideoContext>>;

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

// -------------------------------------------------------------------- job

#[derive(Debug, Clone)]
pub struct JobState {
    /// running | waiting | done | failed | cancelled
    pub state: String,
    pub cache: String,
    pub result: Option<Map<String, Value>>,
    pub apply: Option<Value>,
    pub error: Option<String>,
    pub finished: Option<Instant>,
    pub heard: i64,
    pub position: Option<f64>,
    pub duration: Option<f64>,
}

pub struct SyncJob {
    pub id: String,
    pub session_id: String,
    pub key: String,
    pub identity: String,
    started: Instant,
    cancel: Cancel,
    state: Mutex<JobState>,
}

impl SyncJob {
    fn new(id: &str, session_id: &str, key: &str, identity: &str, position: Option<f64>) -> Self {
        Self {
            id: id.into(),
            session_id: session_id.into(),
            key: key.into(),
            identity: identity.into(),
            started: Instant::now(),
            cancel: Cancel::default(),
            state: Mutex::new(JobState {
                state: "running".into(),
                cache: "miss".into(),
                result: None,
                apply: None,
                error: None,
                finished: None,
                heard: 0,
                position,
                duration: None,
            }),
        }
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.stopped()
    }

    pub fn cancel(&self) {
        let mut state = locked(&self.state);
        if state.state == "done" || state.state == "failed" {
            return;
        }
        self.cancel.stop();
        if state.state == "waiting" {
            state.state = "cancelled".into();
        }
    }

    pub fn snapshot(&self) -> JobState {
        locked(&self.state).clone()
    }

    fn update(&self, change: impl FnOnce(&mut JobState)) {
        change(&mut locked(&self.state));
    }

    pub fn as_json(&self) -> Value {
        let state = self.snapshot();
        let end = state.finished.unwrap_or_else(Instant::now);
        let eligibility = state
            .result
            .as_ref()
            .and_then(|r| r.get("eligibility").cloned())
            .unwrap_or(Value::Null);
        json!({
            "job": self.id,
            "key": self.key,
            "state": state.state,
            "cache": state.cache,
            "result": state.result,
            "eligibility": eligibility,
            "apply": state.apply,
            "error": state.error,
            "windows": state.heard,
            "seconds": pf::round(end.duration_since(self.started).as_secs_f64(), 2),
        })
    }
}

// -------------------------------------------------------------- reference

/// What a video's own index offers the pre-filter.
#[derive(Debug, Clone, PartialEq)]
pub struct ReferenceInfo {
    pub reference: Option<Reference>,
    pub video_rate: Option<f64>,
    /// Why there is no reference ("" when there is one).
    pub reason: String,
    pub bytes: i64,
    /// A reason that may not hold next time: not kept on disk.
    pub transient: bool,
}

impl ReferenceInfo {
    fn none(video_rate: Option<f64>, reason: &str, bytes: i64, transient: bool) -> Self {
        Self {
            reference: None,
            video_rate,
            reason: reason.into(),
            bytes,
            transient,
        }
    }

    pub fn as_json(&self) -> Value {
        let reference = self.reference.as_ref().map(|r| {
            let mut found = r.as_json();
            found["times"] = json!(r.times.iter().map(|t| pf::round(*t, 3)).collect::<Vec<_>>());
            found
        });
        json!({
            "version": REFERENCE_VERSION,
            "videoRate": self.video_rate,
            "reason": self.reason,
            "bytes": self.bytes,
            "reference": reference,
        })
    }

    /// `ReferenceInfo.from_dict`; `Err` where Python raised.
    pub fn from_json(payload: &Map<String, Value>) -> Result<Self, String> {
        let reference = match payload.get("reference") {
            Some(Value::Object(found)) => {
                let kind = found
                    .get("kind")
                    .map(py::py_str)
                    .ok_or("KeyError: 'kind'")?;
                let times = found
                    .get("times")
                    .and_then(Value::as_array)
                    .ok_or("KeyError: 'times'")?
                    .iter()
                    .map(|t| py::float_of(t).ok_or("ValueError: times"))
                    .collect::<Result<Vec<_>, _>>()?;
                let text = |key: &str| found.get(key).and_then(Value::as_str).map(str::to_string);
                Some(Reference {
                    kind,
                    times,
                    track: found.get("track").and_then(Value::as_i64),
                    language: text("language"),
                    codec: text("codec"),
                    quality: found
                        .get("quality")
                        .map(py::py_str)
                        .unwrap_or_else(|| "single".into()),
                })
            }
            _ => None,
        };
        let bytes = match payload.get("bytes") {
            Some(value) if py::truthy(value) => py::int_of(value).ok_or("ValueError: bytes")?,
            _ => 0,
        };
        Ok(Self {
            reference,
            video_rate: payload
                .get("videoRate")
                .and_then(|v| v.is_number().then(|| v.as_f64()).flatten()),
            reason: payload.get("reason").map(py::py_str).unwrap_or_default(),
            bytes,
            transient: false,
        })
    }
}

/// OpenSubtitles' file hash: the size plus the 64-bit little-endian sums of
/// the first and last 64 KiB, modulo 2**64.
pub fn opensubtitles_hash(first: &[u8], last: &[u8], size: i64) -> String {
    let mut total = size as u64;
    let head = &first[..first.len().min(65536)];
    let tail = &last[last.len().saturating_sub(65536)..];
    for block in [head, tail] {
        for chunk in block.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            total = total.wrapping_add(u64::from_le_bytes(word));
        }
    }
    format!("{total:016x}")
}

// ------------------------------------------------------------------ hooks

/// One listening window, as the listener is asked for it.
pub struct ListenRequest<'a> {
    pub source_url: &'a str,
    pub start: f64,
    pub length: f64,
    pub audio_index: Option<i64>,
    pub centre: bool,
    pub cancelled: &'a (dyn Fn() -> bool + Sync),
}

pub type AddonSubtitlesFn = Arc<
    dyn Fn(&str, &str, Option<&str>, &[(String, String)]) -> Result<Vec<Subtitle>, MediaError>
        + Send
        + Sync,
>;
pub type SourcesFn = Arc<dyn Fn() -> Vec<Value> + Send + Sync>;
pub type OpensubHashFn =
    Arc<dyn Fn(&str) -> Result<Option<(String, i64)>, MediaError> + Send + Sync>;
pub type ListenFn =
    Arc<dyn Fn(&ListenRequest<'_>) -> Result<(Window, usize), ListenError> + Send + Sync>;
pub type AlignFn = Arc<
    dyn Fn(
            &[Interval],
            &[Window],
            f64,
            &[f64],
            &(dyn Fn() -> bool + Sync),
        ) -> Result<SyncResult, String>
        + Send
        + Sync,
>;
pub type EvaluateFn = Arc<
    dyn Fn(
            &[Interval],
            &Reference,
            Option<f64>,
            Option<f64>,
            usize,
            &[Option<&str>],
            &(dyn Fn() -> bool + Sync),
        ) -> Result<Verdict, String>
        + Send
        + Sync,
>;
pub type CrossCheckFn = Arc<
    dyn Fn(
            &Reference,
            &Reference,
            Option<f64>,
            &(dyn Fn() -> bool + Sync),
        ) -> Result<(String, Option<f64>), String>
        + Send
        + Sync,
>;
/// The index of a video, or why not: `Err(Ok(..))` is `IndexUnavailable`,
/// `Err(Err(..))` the network's or the file system's failure.
pub type IndexFn = Arc<
    dyn Fn(&VideoContext) -> Result<ContainerIndex, Result<IndexUnavailable, String>> + Send + Sync,
>;
pub type AliveFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Everything the service asks of the world, replaceable as the reference's
/// attributes were (`service._listen = ...`) for the tests.
#[derive(Clone)]
pub struct Hooks {
    pub addon_subtitles: AddonSubtitlesFn,
    pub sources: SourcesFn,
    pub opensub_hash: OpensubHashFn,
    pub listen: ListenFn,
    pub align: AlignFn,
    pub evaluate: EvaluateFn,
    pub cross_check: CrossCheckFn,
    pub index: Option<IndexFn>,
    pub alive: AliveFn,
}

/// What a service is built from.
pub struct ServiceConfig {
    pub root: Option<String>,
    pub base_url: String,
    pub streaming_server_url: String,
    pub ffmpeg: String,
    pub max_bytes: i64,
    pub policy: SourcePolicy,
    pub gateway: Option<Arc<SourceGateway>>,
    pub engine: Engine,
    pub opensubtitles: Option<Arc<OpenSubtitlesCom>>,
}

/// A count of something with a ceiling, waited for while a cancel is
/// watched.
struct Slots {
    used: Mutex<usize>,
    limit: usize,
}

struct Slot<'a>(&'a Slots);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        *locked(&self.0.used) -= 1;
    }
}

impl Slots {
    fn new(limit: usize) -> Self {
        Self {
            used: Mutex::new(0),
            limit,
        }
    }

    /// A slot, or `None` once `cancelled` says so.
    fn take(&self, cancelled: &dyn Fn() -> bool) -> Option<Slot<'_>> {
        loop {
            {
                let mut used = locked(&self.used);
                if *used < self.limit {
                    *used += 1;
                    return Some(Slot(self));
                }
            }
            if cancelled() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// A place for one film context, held while its session is made
/// ([`SubtitleService::reserve_context`]). [`ContextReservation::commit`]
/// turns it into the session's context; dropped uncommitted — the session
/// was not made — it is given back.
pub struct ContextReservation<'a> {
    service: &'a SubtitleService,
    held: bool,
}

impl ContextReservation<'_> {
    /// The session was made: remember what its film is, in the place held.
    pub fn commit(
        mut self,
        session_id: &str,
        source_url: &str,
        info: Option<&MediaInfo>,
        stream: Option<&Map<String, Value>>,
    ) -> Result<(), MediaError> {
        let context = self
            .service
            .context_for(session_id, source_url, info, stream);
        let mut contexts = locked(&self.service.contexts);
        if self.service.stopping.load(Ordering::Acquire) {
            return Err(MediaError::shutting_down());
        }
        let mut reserved = locked(&self.service.reserved);
        contexts.retain(|(id, _)| id != session_id);
        contexts.push((session_id.into(), Arc::new(Mutex::new(context))));
        *reserved -= 1;
        self.held = false;
        Ok(())
    }
}

impl Drop for ContextReservation<'_> {
    fn drop(&mut self) {
        if self.held {
            // In the same order as everywhere: the contexts, then the count.
            let _contexts = locked(&self.service.contexts);
            *locked(&self.service.reserved) -= 1;
        }
    }
}

pub struct SubtitleService {
    pub store: SubtitleStore,
    pub base_url: String,
    pub streaming_server: String,
    pub listen_config: ListenConfig,
    pub max_bytes: i64,
    policy: SourcePolicy,
    hooks: RwLock<Hooks>,
    opensubtitles: RwLock<Option<Arc<OpenSubtitlesCom>>>,
    /// OpenSubtitles.com as the settings keep it, and its file; changes one
    /// at a time.
    accounts: Mutex<accounts::Saved>,
    account_store: accounts::Store,
    account_dir: Option<std::path::PathBuf>,
    accounts_lock: Mutex<()>,
    contexts: Mutex<Vec<(String, Context)>>,
    stopping: AtomicBool,
    /// Places taken by sessions being made, not yet registered. Changed only
    /// while `contexts` is held, so a count of both is never stale.
    reserved: Mutex<usize>,
    jobs: Mutex<Vec<(String, Arc<SyncJob>)>>,
    workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
    references: Mutex<Vec<(String, ReferenceInfo)>>,
    reference_lock: Mutex<()>,
    /// One download from a metered provider at a time: two loads of the same
    /// file never both spend a download, the second finds it kept.
    metered_lock: Mutex<()>,
    /// One analysis at a time: the film is playing on the same cores.
    analysis: Slots,
    engine_children: Slots,
}

fn text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) if !py::strip(s).is_empty() => Some(py::strip(s).to_string()),
        _ => None,
    }
}

/// `isinstance(v, (int, float))` -- a bool is an int there -- as a float.
fn py_number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// `isinstance(v, int)`, a bool included.
fn py_int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(n) if n.is_i64() || n.is_u64() => n.as_i64(),
        _ => None,
    }
}

impl SubtitleService {
    pub fn new(
        config: ServiceConfig,
        stremio: Option<Arc<crate::stremio::adapter::HeadlessStremio>>,
        alive: AliveFn,
    ) -> std::io::Result<Self> {
        let root = config.root.as_deref().map(Path::new);
        let store = SubtitleStore::new(root, DEFAULT_CEILING_BYTES)?;
        let listen_config = ListenConfig {
            ffmpeg: config.ffmpeg.clone(),
            ..ListenConfig::default()
        };
        let hooks = default_hooks(&config, stremio, alive, &listen_config);
        // What the settings kept wins over the environment file; with
        // nothing kept, the environment's values are where they start.
        let account_store = accounts::Store::new(root);
        let mut opensubtitles = config.opensubtitles;
        let saved = match account_store.load() {
            Ok(Some(saved)) => saved,
            Ok(None) => opensubtitles
                .as_ref()
                .map(|provider| accounts::Saved::from_credentials(&provider.credentials))
                .unwrap_or_default(),
            // Kept once and unreadable now: off, never the environment's
            // account again, until the settings write it whole.
            Err(error) => {
                crate::log::warning(
                    "media.subtitles.opensubtitles",
                    &format!("OpenSubtitles.com settings unreadable ({:?}); the provider is off", error.kind()),
                );
                accounts::Saved { enabled: false, ..accounts::Saved::default() }
            }
        };
        // Built from the settings either way: the environment's key with no
        // account is not a provider that is on.
        if let Some(provider) = &opensubtitles {
            opensubtitles = Some(Arc::new(provider.with_credentials(saved.credentials(), root)));
        }
        // The quota the settings show, read once the worker is up rather
        // than at the first search; off the start's own path.
        if let Some(provider) = opensubtitles.clone()
            && provider.credentials.account()
        {
            let _ = std::thread::Builder::new()
                .name("opensubtitles-sign-in".into())
                .spawn(move || provider.sign_in());
        }
        Ok(Self {
            store,
            base_url: config.base_url.trim_end_matches('/').to_string(),
            streaming_server: config
                .streaming_server_url
                .trim_end_matches('/')
                .to_string(),
            listen_config,
            max_bytes: config.max_bytes,
            policy: config.policy,
            hooks: RwLock::new(hooks),
            opensubtitles: RwLock::new(opensubtitles),
            accounts: Mutex::new(saved),
            account_store,
            account_dir: root.map(Path::to_path_buf),
            accounts_lock: Mutex::new(()),
            contexts: Mutex::new(Vec::new()),
            stopping: AtomicBool::new(false),
            reserved: Mutex::new(0),
            jobs: Mutex::new(Vec::new()),
            workers: Mutex::new(Vec::new()),
            references: Mutex::new(Vec::new()),
            reference_lock: Mutex::new(()),
            metered_lock: Mutex::new(()),
            analysis: Slots::new(1),
            engine_children: Slots::new(MAX_ENGINE_CHILDREN),
        })
    }

    pub fn hooks(&self) -> Hooks {
        self.hooks.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Replaces what the service asks of the world; for tests.
    pub fn set_hooks(&self, change: impl FnOnce(&mut Hooks)) {
        change(&mut self.hooks.write().unwrap_or_else(|e| e.into_inner()));
    }

    pub fn opensubtitles(&self) -> Option<Arc<OpenSubtitlesCom>> {
        self.opensubtitles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_opensubtitles(&self, provider: Option<Arc<OpenSubtitlesCom>>) {
        *self
            .opensubtitles
            .write()
            .unwrap_or_else(|e| e.into_inner()) = provider;
    }

    // ------------------------------------------------------------ sessions

    /// A media session was created: remember what the film is.
    pub fn register(
        &self,
        session_id: &str,
        source_url: &str,
        info: Option<&MediaInfo>,
        stream: Option<&Map<String, Value>>,
    ) -> Result<(), MediaError> {
        self.reserve_context()?
            .commit(session_id, source_url, info, stream)
    }

    /// A place for one more film context, taken now and held until it is
    /// committed or dropped. With [`MAX_CONTEXTS`] contexts and reservations
    /// already counted, the contexts of sessions that are no longer alive
    /// are let go; a live one never is. If every place is still a live
    /// session's, the answer is `429 SUBTITLE_CONTEXT_BUSY`.
    ///
    /// Whether a session is alive is asked without the contexts held: the
    /// session manager is never waited for under the subtitle lock.
    pub fn reserve_context(&self) -> Result<ContextReservation<'_>, MediaError> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(MediaError::shutting_down());
        }
        if let Some(reservation) = self.try_reserve() {
            return Ok(reservation);
        }
        self.reclaim_dead_contexts();
        self.reserve_context_without_reaping()
    }

    /// Let go contexts whose sessions have ended. The session manager is
    /// asked with no subtitle lock held, so its lock never nests inside ours.
    fn reclaim_dead_contexts(&self) {
        let ids: Vec<String> = locked(&self.contexts)
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        let alive = self.hooks().alive;
        let dead: Vec<String> = ids.into_iter().filter(|id| !alive(id)).collect();
        for id in dead {
            self.forget(&id);
        }
    }

    /// Reserve without asking the session manager which contexts are dead.
    /// Used only from the session manager's atomic create-or-reuse section,
    /// where calling `alive` would try to take that manager's lock again.
    pub(crate) fn reserve_context_without_reaping(
        &self,
    ) -> Result<ContextReservation<'_>, MediaError> {
        self.try_reserve().ok_or_else(|| {
            if self.stopping.load(Ordering::Acquire) {
                MediaError::shutting_down()
            } else {
                MediaError::new(
                    "SUBTITLE_CONTEXT_BUSY",
                    format!("{MAX_CONTEXTS} media sessions are already playing; try again later"),
                    429,
                )
            }
        })
    }

    fn try_reserve(&self) -> Option<ContextReservation<'_>> {
        let contexts = locked(&self.contexts);
        let mut reserved = locked(&self.reserved);
        if self.stopping.load(Ordering::Acquire) || contexts.len() + *reserved >= MAX_CONTEXTS {
            return None;
        }
        *reserved += 1;
        Some(ContextReservation {
            service: self,
            held: true,
        })
    }

    /// Film contexts kept and places reserved, as one count.
    pub fn contexts_in_use(&self) -> usize {
        let contexts = locked(&self.contexts);
        let reserved = locked(&self.reserved);
        contexts.len() + *reserved
    }

    fn context_for(
        &self,
        session_id: &str,
        source_url: &str,
        info: Option<&MediaInfo>,
        stream: Option<&Map<String, Value>>,
    ) -> VideoContext {
        let kind = if source_url.starts_with("file:") {
            "file"
        } else if !self.streaming_server.is_empty()
            && source_url.starts_with(&format!("{}/", self.streaming_server))
        {
            "torrent"
        } else {
            "http"
        };
        let mut context = VideoContext {
            session_id: session_id.into(),
            source_url: source_url.into(),
            kind: kind.into(),
            ..VideoContext::default()
        };
        if let Some(info) = info {
            context.duration = info.container.duration_seconds;
            context.size = info.container.size_bytes;
            context.audio = info
                .audio
                .iter()
                .map(|track| (track.channels, track.channel_layout.clone()))
                .collect();
            context.video_rate = eligibility::snap_rate(
                info.primary_video().and_then(|v| v.fps),
                &Thresholds::default(),
            );
            context.container = info.container.format_name.clone();
            context.embedded_subtitles = Some(info.subtitles.len());
        }
        if let Some(stream) = stream {
            let addon = stream.get("addonId").and_then(Value::as_str);
            context.stream = Some(crate::stremio::addons::parse_stream(stream, addon));
        }
        context
    }

    /// The session ended: its film is forgotten and its syncs stop.
    pub fn forget(&self, session_id: &str) {
        locked(&self.contexts).retain(|(id, _)| id != session_id);
        let jobs: Vec<Arc<SyncJob>> = locked(&self.jobs)
            .iter()
            .filter(|(_, job)| job.session_id == session_id)
            .map(|(_, job)| Arc::clone(job))
            .collect();
        for job in jobs {
            job.cancel();
        }
    }

    /// Every sync stops: the worker is going.
    pub fn shutdown(&self) {
        // Close admission under the same lock as reservation/commit.
        {
            let mut contexts = locked(&self.contexts);
            self.stopping.store(true, Ordering::Release);
            contexts.clear();
        }
        let jobs: Vec<Arc<SyncJob>> = locked(&self.jobs)
            .iter()
            .map(|(_, j)| Arc::clone(j))
            .collect();
        for job in jobs {
            job.cancel();
        }
    }

    /// Shutdown closes admission before this joins every admitted worker.
    pub(crate) fn join_jobs(&self) {
        let workers = std::mem::take(&mut *locked(&self.workers));
        for worker in workers {
            let _ = worker.join();
        }
    }

    fn context(&self, session_id: &str) -> Result<Context, MediaError> {
        locked(&self.contexts)
            .iter()
            .find(|(id, _)| id == session_id)
            .map(|(_, c)| Arc::clone(c))
            .ok_or_else(|| MediaError::not_found("no such media session for subtitles"))
    }

    /// A copy of a session's context, for tests and diagnostics.
    pub fn context_of(&self, session_id: &str) -> Result<VideoContext, MediaError> {
        let shared = self.context(session_id)?;
        let context = locked(&shared).clone();
        Ok(context)
    }

    // -------------------------------------------------------------- prepare

    pub fn prepare(&self, body: &Map<String, Value>) -> Result<Value, MediaError> {
        let Some(session_id) = text(body.get("sessionId")) else {
            return Err(MediaError::invalid_request("sessionId is required"));
        };
        let shared = self.context(&session_id)?;
        {
            let mut context = locked(&shared);
            context.type_name = text(body.get("type"));
            context.item_id = text(body.get("id"));
            context.video_id = text(body.get("videoId"));
            if let Some(duration) = py_number(body.get("duration")).filter(|d| *d > 0.0) {
                context.duration = Some(duration);
            }
        }
        self.identify(&shared);
        locked(&shared).title = text(body.get("title"));
        let languages: Vec<String> = match body.get("languages") {
            Some(Value::Array(items)) => {
                items.iter().filter_map(|v| canonical(v.as_str())).collect()
            }
            _ => Vec::new(),
        };
        let context = locked(&shared).clone();
        let hooks = self.hooks();
        let provider = self.opensubtitles().filter(|p| p.configured());

        // OpenSubtitles.com is searched alongside the addons; nothing of it
        // is downloaded here.
        let search_cancel = StopOnDrop(Cancel::current().child());
        let searcher = provider.as_ref().map(|provider| {
            let target = opensubtitles::target_for(
                context.type_name.as_deref(),
                context.item_id.as_deref(),
                context.video_id.as_deref(),
                context.video_hash.as_deref(),
                context.filename.as_deref(),
                context.title.as_deref(),
            );
            let provider = Arc::clone(provider);
            let languages = languages.clone();
            let (sent, received) = std::sync::mpsc::channel();
            search_cancel
                .0
                .spawn(
                    std::thread::Builder::new().name("subtitle-provider-search".into()),
                    move || {
                        let _ = sent.send(provider.search(&target, &languages));
                    },
                )
                .map(|_| received)
        });

        let mut found: Vec<Subtitle> = context
            .stream
            .as_ref()
            .map(|s| s.subtitles.clone())
            .unwrap_or_default();
        if let (Some(type_name), Some(item_id)) = (&context.type_name, &context.item_id) {
            let mut extra: Vec<(String, String)> = Vec::new();
            if let Some(hash) = &context.video_hash {
                extra.push(("videoHash".into(), hash.clone()));
            }
            if let Some(size) = context.size.filter(|s| *s != 0) {
                extra.push(("videoSize".into(), size.to_string()));
            }
            if let Some(name) = context.filename.as_ref().filter(|n| !n.is_empty()) {
                extra.push(("filename".into(), name.clone()));
            }
            match (hooks.addon_subtitles)(type_name, item_id, context.video_id.as_deref(), &extra) {
                Ok(more) => found.extend(more),
                Err(error) => log::info(
                    LOGGER,
                    &format!(
                        "subtitle addons unavailable for {item_id}: {}",
                        error.message
                    ),
                ),
            }
        }
        if let Some(Ok(received)) = searcher {
            let began = Instant::now();
            let answer = loop {
                if search_cancel.0.stopped()
                    || began.elapsed().as_secs_f64() >= PROVIDER_SEARCH_SECONDS
                {
                    break Err(std::sync::mpsc::RecvTimeoutError::Timeout);
                }
                match received.recv_timeout(Duration::from_millis(20)) {
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    result => break result,
                }
            };
            match answer {
                Ok(direct) => found.extend(direct),
                Err(_) => log::info(
                    LOGGER,
                    &format!(
                        "{} search did not answer in time",
                        opensubtitles::PROVIDER_NAME
                    ),
                ),
            }
        }

        search_cancel.0.stop();
        let mut metadata: Vec<(String, Verdict)> = Vec::new();
        for subtitle in &found {
            if let Some(verdict) = eligibility::from_metadata(
                subtitle.details.as_ref(),
                context.video_rate,
                subtitle.hash_match,
            ) {
                let id = candidate_id(subtitle);
                match metadata.iter_mut().find(|(c, _)| *c == id) {
                    Some(entry) => entry.1 = verdict,
                    None => metadata.push((id, verdict)),
                }
            }
        }
        let refused: Vec<String> = metadata.iter().map(|(id, _)| id.clone()).collect();
        let ranked = rank(
            &found,
            &languages,
            context.filename.as_deref(),
            context.video_rate,
            &refused,
        );
        let mut offered: Vec<Subtitle> = Vec::new();
        let mut per_language: Vec<((Option<String>, bool, bool), usize)> = Vec::new();
        let mut seen_urls: Vec<String> = Vec::new();
        for subtitle in ranked {
            if seen_urls.contains(&subtitle.url) {
                continue;
            }
            seen_urls.push(subtitle.url.clone());
            // OpenSubtitles.com's count apart: the free ones of a language
            // never push the ones it found off the list, nor these them.
            // OpenSubtitles.com's three a language at most, whatever their
            // metadata says; the others' are not counted.
            let metered = quota_provider(&subtitle);
            let slot = (
                canonical(subtitle.language.as_deref()),
                !metered && refused.contains(&candidate_id(&subtitle)),
                metered,
            );
            let count = per_language
                .iter()
                .find(|(s, _)| *s == slot)
                .map_or(0, |(_, c)| *c);
            // Only OpenSubtitles.com's are counted: a free one costs nothing
            // to list, and one left off the list is one never tried.
            if slot.2 && count >= PER_LANGUAGE {
                continue;
            }
            match per_language.iter_mut().find(|(s, _)| *s == slot) {
                Some(entry) => entry.1 += 1,
                None => per_language.push((slot, 1)),
            }
            offered.push(subtitle);
        }
        {
            let mut context = locked(&shared);
            let mut candidates: Vec<(String, Subtitle)> = Vec::new();
            for subtitle in &offered {
                let id = candidate_id(subtitle);
                match candidates.iter_mut().find(|(c, _)| *c == id) {
                    Some(entry) => entry.1 = subtitle.clone(),
                    None => candidates.push((id, subtitle.clone())),
                }
            }
            context.candidates = candidates;
        }
        let exhausted = self.opensubtitles().is_some_and(|p| p.spent());
        let sources = (hooks.sources)();
        let mut by_provider: Vec<(String, usize)> = Vec::new();
        for subtitle in &found {
            let name = subtitle
                .provider
                .clone()
                .or_else(|| subtitle.addon_id.clone())
                .unwrap_or_else(|| "?".into());
            match by_provider.iter_mut().find(|(n, _)| *n == name) {
                Some(entry) => entry.1 += 1,
                None => by_provider.push((name, 1)),
            }
        }
        by_provider.sort();
        let listed = by_provider
            .iter()
            .map(|(k, v)| format!("{k}:{v}"))
            .collect::<Vec<_>>()
            .join(",");
        log::info(
            LOGGER,
            &format!(
                "subtitle candidates video={} found={} offered={} by_provider={}",
                if context.identity.is_empty() {
                    "?"
                } else {
                    &context.identity
                },
                found.len(),
                offered.len(),
                if listed.is_empty() { "-" } else { &listed },
            ),
        );
        let best = recommended(&found, context.filename.as_deref(), context.video_rate, &refused);
        let candidates: Vec<Value> = offered
            .iter()
            .enumerate()
            .map(|(index, subtitle)| {
                let id = candidate_id(subtitle);
                let verdict = metadata.iter().find(|(c, _)| *c == id).map(|(_, v)| v);
                // Kept from an earlier night: loading it asks nothing of
                // the quota, and it is not counted as if it did.
                let kept = opensubtitles::file_id_of(subtitle).is_some_and(|file| {
                    self.store
                        .provider_file(opensubtitles::PROVIDER, &file.to_string())
                        .and_then(|key| self.store.get(&key))
                        .is_some()
                });
                let metered = quota_provider(subtitle) && !kept;
                let unavailable = (exhausted && metered).then_some("quota-exhausted");
                let choice = Choice { metered, recommended: best.contains(&id) };
                describe(subtitle, index, verdict, unavailable, choice)
            })
            .collect();
        let video = locked(&shared).as_json();
        Ok(json!({
            "video": video,
            "candidates": candidates,
            "providers": self.providers(),
            "sources": sources,
        }))
    }

    /// The direct providers' state, for diagnostics: no credential in it.
    // ---------------------------------------------- OpenSubtitles.com setup

    /// OpenSubtitles.com as set up: whether a key is kept, the accounts by
    /// name, the one in use, whether it takes part, and the provider's own
    /// state. Never a key or a password.
    pub fn opensubtitles_settings(&self) -> Value {
        let mut answer = locked(&self.accounts).as_json();
        answer["provider"] = self
            .opensubtitles()
            .map(|provider| provider.status())
            .unwrap_or(Value::Null);
        answer
    }

    /// Checked with OpenSubtitles.com as it will be used, then kept, then put
    /// in place of the provider; refused as the provider answered, with the
    /// settings and the provider as they were.
    ///
    /// `change` answers what to check: the credentials the settings will
    /// use (a key and an account), or nothing for a change that turns it off
    /// or takes the account away, which asks OpenSubtitles.com nothing.
    /// The check is made by a provider with no session file; only once the
    /// settings are kept does the one used take its login over and write it.
    fn change_opensubtitles(
        &self,
        change: impl FnOnce(&mut accounts::Saved) -> Result<Option<Credentials>, MediaError>,
    ) -> Result<Value, MediaError> {
        let _one = locked(&self.accounts_lock);
        let mut next = locked(&self.accounts).clone();
        let check = change(&mut next)?;
        let current = self.opensubtitles();
        let build = |credentials: Credentials, dir: Option<&Path>| match &current {
            Some(provider) => provider.with_credentials(credentials, dir),
            None => OpenSubtitlesCom::networked(credentials, dir),
        };
        let checked = match check {
            Some(credentials) => {
                let candidate = build(credentials, None);
                if let Some(error) = accounts::verdict_error(candidate.verify()) {
                    return Err(error);
                }
                Some(candidate)
            }
            None => None,
        };
        self.account_store
            .save(&next)
            .map_err(|error| MediaError::new("OPENSUBTITLES_NOT_KEPT", format!("the settings could not be kept: {error}"), 500))?;
        // The one before first: from here it starts nothing and writes no
        // session file, so the one used is the only writer.
        if let Some(old) = &current {
            old.retire();
        }
        let used = build(next.credentials(), self.account_dir.as_deref());
        match &checked {
            Some(candidate) => used.adopt(candidate),
            // No account any more: its kept session goes with it.
            None if next.account().is_none() => used.forget_session(),
            None => {}
        }
        self.set_opensubtitles(Some(Arc::new(used)));
        *locked(&self.accounts) = next;
        crate::log::info("media.subtitles.opensubtitles", "OpenSubtitles.com settings changed");
        Ok(self.opensubtitles_settings())
    }

    /// The settings' one form: the key (empty: the one kept), the username
    /// and the password -- all needed. Checked together as they will be
    /// used, then kept; the account replaces the one before and is used.
    pub fn opensubtitles_setup(&self, key: &str, username: &str, password: &str) -> Result<Value, MediaError> {
        let (key, username) = (key.trim().to_string(), username.trim().to_string());
        let password = password.to_string();
        if username.is_empty() || password.is_empty() {
            return Err(MediaError::invalid_request("username and password are required"));
        }
        self.change_opensubtitles(|saved| {
            if !key.is_empty() {
                saved.api_key = Some(key.clone());
            }
            if saved.key().is_none() {
                return Err(MediaError::new("OPENSUBTITLES_NO_KEY", "an API key is needed first", 409));
            }
            saved.enabled = true;
            saved.accounts = vec![accounts::Account {
                username: username.clone(),
                password: password.clone(),
                state: "ok".into(),
            }];
            saved.active = Some(username.clone());
            Ok(Some(saved.credentials()))
        })
    }

    /// The account taken away: the provider is off until another is saved.
    pub fn opensubtitles_remove_account(&self, username: &str) -> Result<Value, MediaError> {
        self.change_opensubtitles(|saved| {
            if !saved.accounts.iter().any(|account| account.username == username) {
                return Err(MediaError::not_found("no such OpenSubtitles.com account"));
            }
            saved.accounts.retain(|account| account.username != username);
            if saved.active.as_deref() == Some(username) {
                saved.active = None;
            }
            Ok(None)
        })
    }

    /// On or off. On needs the key and the account kept, and is checked as
    /// a save is; off asks nothing and keeps the account.
    pub fn opensubtitles_use(&self, enabled: bool, active: Option<&str>) -> Result<Value, MediaError> {
        self.change_opensubtitles(|saved| {
            if let Some(name) = active {
                if !saved.accounts.iter().any(|account| account.username == name) {
                    return Err(MediaError::not_found("no such OpenSubtitles.com account"));
                }
                saved.active = Some(name.to_string());
            }
            saved.enabled = enabled;
            if !enabled {
                return Ok(None);
            }
            if saved.key().is_none() {
                return Err(MediaError::new("OPENSUBTITLES_NO_KEY", "an API key is needed first", 409));
            }
            if saved.account().is_none() {
                return Err(MediaError::new("OPENSUBTITLES_NO_ACCOUNT", "an account is needed first", 409));
            }
            Ok(Some(saved.credentials()))
        })
    }

    pub fn providers(&self) -> Value {
        match self.opensubtitles() {
            None => json!({}),
            Some(provider) => json!({ opensubtitles::PROVIDER: provider.status() }),
        }
    }

    /// Hash, size and name of the file, from what is known without guessing.
    fn identify(&self, shared: &Context) {
        {
            let mut context = locked(shared);
            let hints = context
                .stream
                .as_ref()
                .map(|s| s.behavior_hints.clone())
                .unwrap_or_default();
            if let Some(Value::String(hash)) = hints.get("videoHash")
                && !py::strip(hash).is_empty()
            {
                context.video_hash = Some(py::strip(hash).to_lowercase());
            }
            if let Some(size) = hints
                .get("videoSize")
                .filter(|v| v.is_i64() || v.is_u64())
                .and_then(Value::as_i64)
                && context.size.is_none_or(|s| s == 0)
            {
                context.size = Some(size);
            }
            if let Some(Value::String(name)) = hints.get("filename")
                && !py::strip(name).is_empty()
            {
                context.filename = Some(py::strip(name).to_string());
            }
            if context.filename.as_deref().is_none_or(str::is_empty) {
                let path = py::urlsplit(&context.source_url)
                    .map(|p| p.path)
                    .unwrap_or_default();
                let name = path.rsplit('/').next().unwrap_or("").to_string();
                // A torrent's address ends in a file index, not a name.
                if name.contains('.') && context.kind != "torrent" {
                    context.filename = Some(name);
                }
            }
        }
        let known = locked(shared).video_hash.is_some();
        if !known && let Err(error) = self.hash(shared) {
            let session = locked(shared).session_id.clone();
            log::info(LOGGER, &format!("no video hash for {session}: {error}"));
        }
        let mut context = locked(shared);
        let size = context.size.filter(|s| *s != 0);
        context.identity = if let (Some(hash), Some(size)) =
            (context.video_hash.as_ref().filter(|h| !h.is_empty()), size)
        {
            format!("osh:{hash}:{size}")
        } else if let Some(stream) = context
            .stream
            .as_ref()
            .filter(|s| s.info_hash.as_deref().is_some_and(|h| !h.is_empty()))
        {
            format!(
                "bt:{}:{}",
                stream.info_hash.as_deref().unwrap_or(""),
                stream.file_idx.map_or("-".to_string(), |i| i.to_string())
            )
        } else if let (Some(name), Some(size)) =
            (context.filename.as_ref().filter(|n| !n.is_empty()), size)
        {
            format!("file:{name}:{size}")
        } else {
            let parts = py::urlsplit(&context.source_url).ok();
            let (scheme, netloc, path) = parts
                .map(|p| (p.scheme, p.netloc, p.path))
                .unwrap_or_default();
            format!("url:{}", digest(&[&scheme, &netloc, &path]))
        };
    }

    fn hash(&self, shared: &Context) -> Result<(), String> {
        let (kind, url) = {
            let context = locked(shared);
            (context.kind.clone(), context.source_url.clone())
        };
        if kind == "torrent" {
            if let Some((hash, size)) = (self.hooks().opensub_hash)(&url).map_err(|e| e.message)? {
                let mut context = locked(shared);
                context.video_hash = Some(hash);
                if context.size.is_none_or(|s| s == 0) {
                    context.size = Some(size);
                }
            }
            return Ok(());
        }
        if kind == "file" {
            let (file, _) = open_local_file(&url, &self.policy).map_err(|e| e.message)?;
            let size = file.metadata().map_err(|e| e.to_string())?.len();
            let read = |offset: u64| -> Result<Vec<u8>, String> {
                use std::os::unix::fs::FileExt;
                let mut data = vec![0u8; 65536];
                let mut filled = 0;
                while filled < data.len() {
                    match file.read_at(&mut data[filled..], offset + filled as u64) {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(e.to_string()),
                    }
                }
                data.truncate(filled);
                Ok(data)
            };
            let first = read(0)?;
            let last = read(size.saturating_sub(65536))?;
            let mut context = locked(shared);
            context.size = Some(size as i64);
            context.video_hash = Some(opensubtitles_hash(&first, &last, size as i64));
            return Ok(());
        }
        let ranged = |range: String| {
            http::request(
                &url,
                &http::Request {
                    headers: vec![("Range".into(), range)],
                    timeout_seconds: 6.0,
                    max_bytes: 70000,
                    access: Access::Public(self.policy.clone()),
                    ..http::Request::default()
                },
            )
            .map_err(|e| e.message)
        };
        let head = ranged("bytes=0-65535".into())?;
        let total = total_size(head.header("content-range"));
        let Some(total) = total.filter(|t| *t != 0 && head.status == 206) else {
            return Ok(());
        };
        let tail = ranged(format!("bytes={}-{}", (total - 65536).max(0), total - 1))?;
        if tail.status != 206 {
            return Ok(());
        }
        let mut context = locked(shared);
        context.size = Some(total);
        context.video_hash = Some(opensubtitles_hash(&head.body, &tail.body, total));
        Ok(())
    }

    // ----------------------------------------------------------------- load

    pub fn load(&self, body: &Map<String, Value>) -> Result<Value, MediaError> {
        let shared = self.context(&text(body.get("sessionId")).unwrap_or_default())?;
        let wanted = text(body.get("candidate")).unwrap_or_default();
        let (subtitle, already) = {
            let context = locked(&shared);
            (
                context.candidate(&wanted).cloned(),
                context.loaded_key(&wanted).map(str::to_string),
            )
        };
        let Some(subtitle) = subtitle else {
            return Err(MediaError::not_found("no such subtitle candidate"));
        };
        let file_id = opensubtitles::file_id_of(&subtitle);
        if let Some(already) = already.filter(|k| !k.is_empty())
            && let Some(document) = self.store.get(&already)
        {
            let mut answer = self.loaded(&already, &document, &subtitle);
            self.quota_into(&mut answer, file_id, false);
            return Ok(answer);
        }
        // The viewer's yes to a download of the daily quota. Asked here, where
        // the download is made, whatever the caller thought it cost: a file
        // kept from an earlier night costs nothing and needs none.
        let confirmed = body.get("confirmed").and_then(Value::as_bool).unwrap_or(false);
        let _metered = file_id.map(|_| self.metered_lock.lock().unwrap_or_else(|e| e.into_inner()));
        let kept = file_id.and_then(|id| {
            self.store
                .provider_file(opensubtitles::PROVIDER, &id.to_string())
        });
        let mut downloaded = false;
        let document = match kept.and_then(|key| self.store.get(&key)) {
            Some(document) => (*document).clone(),
            None if file_id.is_some() && !confirmed => {
                return Err(MediaError::new(
                    "SUBTITLE_CONFIRMATION_REQUIRED",
                    "this subtitle costs a download and the viewer has not said yes",
                    409,
                ));
            }
            None => {
                downloaded = file_id.is_some();
                self.fetch(&subtitle, file_id)?
            }
        };
        let key = self.store.put(&document).map_err(|e| {
            log::error(
                LOGGER,
                &format!("a subtitle could not be kept: {:?}", e.kind()),
            );
            MediaError::internal()
        })?;
        if let Some(id) = file_id {
            // The file, not the link: the next film night asks nothing of
            // the quota.
            let _ = self
                .store
                .keep_provider_file(opensubtitles::PROVIDER, &id.to_string(), &key);
        }
        let twin = {
            let mut context = locked(&shared);
            let twin = context
                .loaded
                .iter()
                .find(|(cid, k)| *k == key && *cid != wanted)
                .map(|(cid, _)| cid.clone());
            match context.loaded.iter_mut().find(|(cid, _)| *cid == wanted) {
                Some(entry) => entry.1 = key.clone(),
                None => context.loaded.push((wanted.clone(), key.clone())),
            }
            twin
        };
        let mut answer = self.loaded(&key, &document, &subtitle);
        if let Some(twin) = twin {
            answer["duplicateOf"] = json!(twin);
        }
        self.quota_into(&mut answer, file_id, downloaded);
        Ok(answer)
    }

    /// What the quota is now, as the provider last said, on every answer
    /// about one of its files: the control plane shows this, never a count of
    /// its own.
    fn quota_into(&self, answer: &mut Value, file_id: Option<i64>, downloaded: bool) {
        if file_id.is_none() {
            return;
        }
        answer["downloaded"] = json!(downloaded);
        if let Some(provider) = self.opensubtitles() {
            let status = provider.status();
            answer["remainingDownloads"] = status.get("remainingDownloads").cloned().unwrap_or(Value::Null);
            answer["quotaExhausted"] = json!(provider.spent());
        }
    }

    /// The subtitle's text, fetched once, checked to be a subtitle.
    fn fetch(&self, subtitle: &Subtitle, file_id: Option<i64>) -> Result<Document, MediaError> {
        let get = |url: &str| {
            http::request(
                url,
                &http::Request {
                    timeout_seconds: 15.0,
                    max_bytes: SUBTITLE_BYTES,
                    access: Access::Public(self.policy.clone()),
                    ..http::Request::default()
                },
            )
        };
        let response = if let Some(file_id) = file_id {
            let Some(provider) = self.opensubtitles() else {
                return Err(MediaError::not_found(
                    "that subtitle's provider is not configured",
                ));
            };
            // The one call the quota counts, made for this one subtitle.
            let link = provider.download(file_id)?;
            // Turned off or replaced while the link was being asked for:
            // it is not followed.
            if provider.is_retired() {
                return Err(MediaError::not_found("that subtitle's provider is off"));
            }
            // The link is fetched on the public path with nothing of the
            // provider's attached; it is a temporary credential of sorts and
            // never repeated in an error.
            let url = validate_source_url(&link, &self.policy)
                .map_err(|_| MediaError::upstream("the subtitle file could not be fetched"))?;
            // And again after the check, which may wait on a name lookup:
            // turned off meanwhile, nothing is fetched.
            if provider.is_retired() {
                return Err(MediaError::not_found("that subtitle's provider is off"));
            }
            get(url).map_err(|_| MediaError::upstream("the subtitle file could not be fetched"))?
        } else {
            let url = validate_source_url(&subtitle.url, &self.policy)?;
            get(url)?
        };
        // A 2xx answer only: an ended redirect is not the subtitle.
        if !(200..300).contains(&response.status) {
            return Err(MediaError::upstream(format!(
                "the subtitle answered HTTP {}",
                response.status
            )));
        }
        parse(&response.body, subtitle.language.as_deref()).map_err(
            |SubtitleFormatError(message)| MediaError::new("SUBTITLE_UNREADABLE", message, 422),
        )
    }

    fn loaded(&self, key: &str, document: &Document, subtitle: &Subtitle) -> Value {
        let last = document
            .cues
            .iter()
            .map(|c| c.end)
            .fold(None, |best: Option<f64>, end| {
                Some(best.map_or(end, |b| pf::max(b, end)))
            });
        let last = pf::round(last.unwrap_or(0.0), 3);
        json!({
            "key": key,
            "url": self.file_url(key, document.extension()),
            "format": document.format,
            "cues": document.cues.len(),
            "lastCue": if last == 0.0 { Value::Null } else { json!(last) },
            "language": canonical(subtitle.language.as_deref()),
        })
    }

    pub fn file_url(&self, key: &str, extension: &str) -> String {
        format!("{}/media/subtitles/file/{key}.{extension}", self.base_url)
    }

    pub fn file(&self, name: &str) -> Result<(Vec<u8>, String), MediaError> {
        let key = name.split('.').next().unwrap_or("");
        if !valid_key(key) {
            return Err(MediaError::not_found("no such subtitle"));
        }
        self.store
            .read(key)
            .ok_or_else(|| MediaError::not_found("no such subtitle"))
    }

    // ----------------------------------------------------------------- sync

    pub fn sync(self: &Arc<Self>, body: &Map<String, Value>) -> Result<Value, MediaError> {
        let shared = self.context(&text(body.get("sessionId")).unwrap_or_default())?;
        let key = text(body.get("key")).unwrap_or_default();
        if !valid_key(&key) || self.store.get(&key).is_none() {
            return Err(MediaError::not_found("no such loaded subtitle"));
        }
        if let Some(duration) = py_number(body.get("duration")).filter(|d| *d > 0.0) {
            locked(&shared).duration = Some(duration);
        }
        let position = py_number(body.get("position")).filter(|p| *p >= 0.0);
        let audio_index = py_int(body.get("audioIndex")).filter(|i| *i >= 0);
        let context = locked(&shared).clone();
        let job_id = digest(&["job", &context.session_id, &key])[..16].to_string();
        let job = {
            // Forget/shutdown cannot miss a job admitted concurrently:
            // admission holds contexts until the job is in the jobs table.
            let contexts = locked(&self.contexts);
            if self.stopping.load(Ordering::Acquire) {
                return Err(MediaError::shutting_down());
            }
            if !contexts
                .iter()
                .any(|(id, current)| id == &context.session_id && Arc::ptr_eq(current, &shared))
            {
                return Err(MediaError::not_found("no such media session for subtitles"));
            }
            let mut jobs = locked(&self.jobs);
            if let Some((_, job)) = jobs.iter().find(|(id, _)| *id == job_id) {
                let state = job.snapshot().state;
                if job.snapshot().finished.is_none() {
                    if position.is_some() {
                        job.update(|s| s.position = position);
                    }
                    return Ok(job.as_json());
                }
                if matches!(state.as_str(), "done" | "failed" | "cancelled") {
                    return Ok(job.as_json());
                }
            }
            let running = jobs
                .iter()
                .filter(|(_, j)| j.snapshot().finished.is_none())
                .count();
            if running >= MAX_RUNNING_JOBS {
                return Err(MediaError::new(
                    "SUBTITLE_SYNC_BUSY",
                    "too many subtitle syncs are running; try again later",
                    429,
                ));
            }
            let job = Arc::new(SyncJob::new(
                &job_id,
                &context.session_id,
                &key,
                &context.identity,
                position,
            ));
            job.update(|s| s.duration = context.duration);
            jobs.retain(|(id, _)| *id != job_id);
            jobs.push((job_id.clone(), Arc::clone(&job)));
            // Forget finished jobs of films long gone.
            if jobs.len() > MAX_JOBS {
                let stale: Vec<String> = jobs
                    .iter()
                    .filter(|(_, j)| j.snapshot().finished.is_some())
                    .take(PRUNED_JOBS)
                    .map(|(id, _)| id.clone())
                    .collect();
                jobs.retain(|(id, _)| !stale.contains(id));
            }
            // Publish the join handle while context admission is still
            // held. Shutdown cannot miss a worker between spawn and insert.
            let hash_match = context.candidates.iter().any(|(cid, subtitle)| {
                context.loaded_key(cid) == Some(key.as_str()) && subtitle.hash_match
            });
            let service = Arc::clone(self);
            let worker = Arc::clone(&job);
            let cancel = job.cancel.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("subtitle-sync-{job_id}"))
                .spawn(move || {
                    cancel.scope(|| service.run(&worker, &shared, audio_index, hash_match))
                });
            let mut workers = locked(&self.workers);
            let mut index = 0;
            while index < workers.len() {
                if workers[index].is_finished() {
                    let _ = workers.swap_remove(index).join();
                } else {
                    index += 1;
                }
            }
            match spawned {
                Ok(worker) => workers.push(worker),
                Err(_) => job.update(|s| {
                    s.state = "failed".into();
                    s.error = Some("the sync could not be started".into());
                    s.finished = Some(Instant::now());
                }),
            }
            job
        };
        Ok(job.as_json())
    }

    pub fn job(&self, job_id: &str) -> Result<Value, MediaError> {
        locked(&self.jobs)
            .iter()
            .find(|(id, _)| id == job_id)
            .map(|(_, job)| job.as_json())
            .ok_or_else(|| MediaError::not_found("no such sync job"))
    }

    fn run(&self, job: &SyncJob, shared: &Context, audio_index: Option<i64>, hash_match: bool) {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if job.cancelled() {
                return Err("cancelled".into());
            }
            self.analyse(job, shared, audio_index, hash_match)
        }));
        let failure = match outcome {
            Ok(Ok(())) => None,
            Ok(Err(message)) => Some(message),
            Err(_) => Some("the sync failed unexpectedly".to_string()),
        };
        if let Some(message) = failure {
            if job.cancelled() {
                // Stopped under it: the film ended, or the worker is going
                // and took the engine's process with it.
                job.update(|s| s.state = "cancelled".into());
            } else {
                log::error(
                    LOGGER,
                    &format!("subtitle sync {} failed: {message}", job.id),
                );
                job.update(|s| {
                    s.state = "failed".into();
                    s.error = Some(message);
                });
            }
        }
        job.cancel.wait_for_tasks();
        job.update(|s| {
            if job.cancelled() {
                s.state = "cancelled".into();
                s.result = None;
                s.apply = None;
            }
            s.finished = Some(Instant::now());
        });
    }

    fn analyse(
        &self,
        job: &SyncJob,
        shared: &Context,
        audio_index: Option<i64>,
        hash_match: bool,
    ) -> Result<(), String> {
        let context = locked(shared).clone();
        let version = sync_version();
        if let Some(Value::Object(cached)) =
            self.store.result(&context.identity, &job.key, &version)
            && let Some(Value::Object(result)) = cached.get("result")
            && matches!(
                result.get("decision").and_then(Value::as_str),
                Some("apply" | "reject")
            )
        {
            let heard = match result.get("windows") {
                None => 0,
                Some(value) => py::int_of(value).ok_or("ValueError: windows")?,
            };
            let apply = apply_of(result);
            job.update(|s| {
                s.cache = "hit".into();
                s.result = Some(result.clone());
                s.apply = apply;
                s.heard = heard;
                s.state = "done".into();
            });
            self.log_job(job, &context, "hit");
            return Ok(());
        }

        let Some(document) = self.store.get(&job.key) else {
            job.update(|s| {
                s.state = "failed".into();
                s.error = Some("the subtitle is no longer kept".into());
            });
            return Ok(());
        };
        let cues: Vec<Interval> = document.cues.iter().map(|c| (c.start, c.end)).collect();
        let duration = match context.duration.filter(|d| *d != 0.0) {
            Some(duration) => duration,
            None => {
                let last = cues
                    .iter()
                    .map(|(_, e)| *e)
                    .fold(None, |best: Option<f64>, end| {
                        Some(best.map_or(end, |b| pf::max(b, end)))
                    });
                last.ok_or("ValueError: max() arg is an empty sequence")? + 60.0
            }
        };
        let seekable = context.kind != "torrent";
        let labels = self.names(shared, &job.key);
        let names: Vec<Option<&str>> = labels.iter().map(|n| n.as_deref()).collect();
        let th = Thresholds::default();
        let alive = self.hooks().alive;
        // A session that ended without a stop (the reaper took it) stops
        // its sync too, whichever child is running at the time.
        let cancelled = || {
            if job.cancelled() {
                return true;
            }
            if !alive(&context.session_id) {
                job.cancel();
                return true;
            }
            false
        };

        // 1. Coverage, from the subtitle alone.
        if let Some((reason, metrics)) = eligibility::partial(
            &cues,
            context.duration,
            None,
            &[("1".into(), 1.0)],
            &names,
            &th,
        ) {
            let mut verdict = Verdict::new(Eligibility::RejectPartial, &reason, "none", None);
            verdict.metrics = metrics;
            self.finish(job, &context, verdict, None);
            return Ok(());
        }

        // 2. The video's own subtitle tracks, from its index.
        let info = self.reference(&context, &cancelled)?;
        if cancelled() {
            return Err("cancelled".into());
        }
        let hooks = self.hooks();
        let mut verdict: Option<Verdict> = None;
        if let Some(reference) = &info.reference {
            let mut found = {
                let Some(_slot) = self.engine_children.take(&cancelled) else {
                    return Err("cancelled".into());
                };
                (hooks.evaluate)(
                    &cues,
                    reference,
                    info.video_rate,
                    context.duration,
                    document.reversed_cues,
                    &names,
                    &cancelled,
                )?
            };
            found
                .metrics
                .insert("referenceQuality".into(), json!(reference.quality));
            found
                .metrics
                .insert("referenceBytes".into(), json!(info.bytes));
            log::info(
                LOGGER,
                &format!(
                    "subtitle eligibility video={} subtitle={} result={} reason={} reference={} ratio={} offset={}",
                    context.identity,
                    job.key,
                    found.result.value(),
                    found.reason,
                    found.reference,
                    found.ratio_label.as_deref().unwrap_or("None"),
                    found.offset.map_or("None".to_string(), py::float_repr),
                ),
            );
            if !found.result.accepted() {
                self.finish(job, &context, found, None);
                return Ok(());
            }
            // Accepted against the film's own track: that match is the
            // offset. Nothing is listened to.
            let windows = match found.metrics.get("reliableWindows") {
                Some(value) if py::truthy(value) => py::int_of(value).unwrap_or(0),
                _ => 0,
            };
            let total = match found.metrics.get("windows") {
                Some(Value::Array(items)) if !items.is_empty() => items.len() as i64,
                _ => 1,
            };
            let mut matched = SyncResult::new(
                "offset",
                "apply",
                pf::min(1.0, windows as f64 / total as f64),
            );
            matched.offset = found.offset.unwrap_or(0.0);
            matched.windows = windows;
            matched.inliers = windows;
            matched.reason = "embedded-reference".into();
            self.finish(job, &context, found, Some(matched));
            return Ok(());
        } else if document.reversed_cues >= th.max_reversed_cues {
            let mut found = Verdict::new(
                Eligibility::RejectWrongRelease,
                "reversed-cues",
                "none",
                info.video_rate,
            );
            found
                .metrics
                .insert("reversedCues".into(), json!(document.reversed_cues));
            found
                .metrics
                .insert("referenceUnavailable".into(), json!(info.reason));
            self.finish(job, &context, found, None);
            return Ok(());
        }

        // 3. No reference: the sound answers, under the same rules.
        let ratios: Vec<f64> = eligibility::canonical_ratios(info.video_rate, &th)
            .into_iter()
            .map(|(_, r)| r)
            .collect();
        let mut most: i64 = 40;
        if context.kind == "http" {
            if let (Some(size), Some(length)) = (
                context.size.filter(|s| *s != 0),
                context.duration.filter(|d| *d != 0.0),
            ) {
                let per_window = size as f64 / length * WINDOW_SECONDS;
                most = most.min((self.max_bytes as f64 / pf::max(1.0, per_window)) as i64);
            }
            if most < MIN_AFFORDABLE_WINDOWS {
                let heavy = SyncResult::rejected("reject", "source-too-heavy");
                let found = verdict.take().unwrap_or_else(|| {
                    Verdict::new(
                        Eligibility::Inconclusive,
                        "source-too-heavy",
                        "none",
                        info.video_rate,
                    )
                });
                self.finish(job, &context, found, Some(heavy));
                return Ok(());
            }
        }

        let track = audio_index.unwrap_or(0).max(0) as usize;
        let centre = context
            .audio
            .get(track)
            .is_some_and(|(channels, layout)| has_centre(*channels, layout.as_deref()));
        // Heard from the centre is not heard from a downmix: kept apart.
        let evidence = if centre { "centre" } else { "" };
        let mut heard = self.store.speech(&context.identity, evidence);
        let mut result: Option<SyncResult> = if heard.is_empty() {
            None
        } else {
            Some((hooks.align)(&cues, &heard, duration, &ratios, &cancelled)?)
        };
        {
            let Some(_analysis) = self.analysis.take(&cancelled) else {
                job.update(|s| s.state = "cancelled".into());
                return Ok(());
            };
            while !job.cancelled() {
                if !(hooks.alive)(&context.session_id) {
                    job.update(|s| s.state = "cancelled".into());
                    return Ok(());
                }
                let taken: Vec<Interval> = heard.iter().map(|w| (w.start, w.end)).collect();
                let spans = engine::next_windows(
                    result.as_ref(),
                    duration,
                    &taken,
                    seekable,
                    job.snapshot().position,
                    Plan {
                        length: WINDOW_SECONDS,
                        first: if hash_match { 8 } else { 16 },
                        more: 8,
                        most: most.max(0) as usize,
                    },
                );
                if spans.is_empty() {
                    break;
                }
                for (start, end) in spans {
                    if job.cancelled() {
                        break;
                    }
                    let request = ListenRequest {
                        source_url: &context.source_url,
                        start,
                        length: end - start,
                        audio_index,
                        centre,
                        cancelled: &cancelled,
                    };
                    let window = match (hooks.listen)(&request) {
                        Ok((window, _)) => window,
                        Err(error) => {
                            log::info(
                                LOGGER,
                                &format!(
                                    "subtitle sync {}: nothing heard at {start:.0} s: {error}",
                                    job.id
                                ),
                            );
                            // Kept as heard-and-silent, so it is not asked for again.
                            Window::new(start, end, Vec::new())
                        }
                    };
                    heard.push(window);
                    let count = heard.len() as i64;
                    job.update(|s| s.heard = count);
                }
                {
                    let _state = locked(&job.state);
                    if job.cancelled() {
                        return Err("cancelled".into());
                    }
                    let _ = self.store.keep_speech(&context.identity, &heard, evidence);
                }
                result = Some((hooks.align)(&cues, &heard, duration, &ratios, &cancelled)?);
            }
        }
        if job.cancelled() {
            job.update(|s| s.state = "cancelled".into());
            return Ok(());
        }
        let mut result =
            result.unwrap_or_else(|| SyncResult::rejected("gather", "nothing-to-listen-to"));
        let position = job.snapshot().position;
        let waiting =
            !seekable && result.decision == "gather" && position.unwrap_or(0.0) < duration * 0.97;
        if result.decision == "gather" && !waiting {
            // Everything affordable has been heard and it is still not sure.
            result.decision = "reject".into();
            result.model = "rejected".into();
            result.reason = format!("unresolved-{}", result.reason);
        }
        if waiting {
            let mut answer = as_map(result.as_json());
            if let Some(found) = &verdict {
                answer.insert("eligibility".into(), found.as_json());
            }
            job.update(|s| {
                s.result = Some(answer);
                s.apply = None;
                s.state = "waiting".into();
            });
            self.log_job(job, &context, "miss");
            return Ok(());
        }
        let found = match verdict {
            Some(found) => found,
            None => {
                let mut found = eligibility::from_audio(&result.as_json(), info.video_rate, &th);
                found
                    .metrics
                    .insert("referenceUnavailable".into(), json!(info.reason));
                found
            }
        };
        self.finish(job, &context, found, Some(result));
        Ok(())
    }

    /// The answer as the control plane reads it, and kept. Only an accepted
    /// timeline with one constant offset is ever applied.
    fn finish(
        &self,
        job: &SyncJob,
        context: &VideoContext,
        verdict: Verdict,
        result: Option<SyncResult>,
    ) {
        let result = result.unwrap_or_else(|| SyncResult::rejected("reject", &verdict.reason));
        let mut answer = as_map(result.as_json());
        let scale = answer.get("scale").and_then(Value::as_f64).unwrap_or(1.0);
        let applicable = verdict.result.accepted()
            && answer.get("decision") == Some(&json!("apply"))
            && answer.get("model") == Some(&json!("offset"))
            && (scale - 1.0).abs() < 1e-9;
        if !applicable && answer.get("decision") == Some(&json!("apply")) {
            // The sound found a model the pre-filter does not allow.
            answer.insert("decision".into(), json!("reject"));
            answer.insert("model".into(), json!("rejected"));
            let reason = if !verdict.result.accepted() {
                verdict.reason.clone()
            } else {
                format!("not-an-offset-{}", result.model)
            };
            answer.insert("reason".into(), json!(reason));
        } else if !verdict.result.accepted() {
            answer.insert("reason".into(), json!(verdict.reason));
        }
        answer.insert("eligibility".into(), verdict.as_json());
        let apply = apply_of(&answer);
        let kept = json!({"result": Value::Object(answer.clone())});
        let mut state = locked(&job.state);
        if job.cancelled() {
            return;
        }
        if let Err(error) =
            self.store
                .keep_result(&context.identity, &job.key, &sync_version(), &kept)
        {
            log::info(
                LOGGER,
                &format!("subtitle sync {} not kept: {:?}", job.id, error.kind()),
            );
        }
        state.result = Some(answer);
        state.apply = apply;
        state.state = "done".into();
        drop(state);
        self.log_job(job, context, "miss");
    }

    /// What the subtitle was called where it was found.
    fn names(&self, shared: &Context, key: &str) -> Vec<Option<String>> {
        let context = locked(shared);
        context
            .loaded
            .iter()
            .filter(|(_, k)| k == key)
            .filter_map(|(cid, _)| context.candidate(cid))
            .map(|s| s.label.clone())
            .collect()
    }

    // ------------------------------------------------------------ reference

    /// The reference of a video, read once per identity.
    pub fn reference(
        &self,
        context: &VideoContext,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<ReferenceInfo, String> {
        if context.identity.is_empty() {
            return Ok(self.read_reference(context, cancelled));
        }
        let _reading = loop {
            if cancelled() || Cancel::current().stopped() {
                return Err("cancelled".into());
            }
            match self.reference_lock.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(20))
                }
            }
        };
        if let Some((_, known)) = locked(&self.references)
            .iter()
            .find(|(id, _)| *id == context.identity)
        {
            return Ok(known.clone());
        }
        let info = match self.store.reference(&context.identity, REFERENCE_VERSION) {
            Some(kept) => ReferenceInfo::from_json(&kept)?,
            None => {
                let info = self.read_reference(context, cancelled);
                if cancelled() || Cancel::current().stopped() {
                    return Err("cancelled".into());
                }
                if !info.transient {
                    let _ = self.store.keep_reference(
                        &context.identity,
                        REFERENCE_VERSION,
                        &info.as_json(),
                    );
                }
                info
            }
        };
        if cancelled() || Cancel::current().stopped() {
            return Err("cancelled".into());
        }
        let mut references = locked(&self.references);
        references.push((context.identity.clone(), info.clone()));
        if references.len() > KEPT_REFERENCES {
            references.remove(0);
        }
        Ok(info)
    }

    fn read_reference(
        &self,
        context: &VideoContext,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> ReferenceInfo {
        let mut rate = context.video_rate;
        if context.embedded_subtitles == Some(0) {
            return ReferenceInfo::none(rate, "no-embedded-subtitles", 0, false);
        }
        if let Some(container) = context.container.as_deref().filter(|c| !c.is_empty())
            && !container.contains("matroska")
        {
            return ReferenceInfo::none(rate, "unsupported-container", 0, false);
        }
        let reader = self.hooks().index;
        let read = match reader {
            Some(reader) => reader(context),
            None => self.read_index(context),
        };
        let index = match read {
            Ok(index) => index,
            Err(Ok(unavailable)) => {
                let transient = unavailable.reason.starts_with("read-failed")
                    || unavailable.reason.starts_with("short-read");
                log::info(
                    LOGGER,
                    &format!(
                        "subtitle reference for {}: {}",
                        context.identity, unavailable.reason
                    ),
                );
                return ReferenceInfo::none(rate, &unavailable.reason, 0, transient);
            }
            Err(Err(message)) => {
                return ReferenceInfo::none(rate, &format!("read-failed: {message}"), 0, true);
            }
        };
        let rates: Vec<f64> = eligibility::canonical_rates()
            .iter()
            .map(|(_, r)| *r)
            .collect();
        if let Some(measured) = mkv::video_rate(&index, &rates) {
            rate = Some(measured);
        } else if rate.is_some()
            && index
                .tracks
                .iter()
                .any(|t| t.kind == mkv::VIDEO && t.default_duration_ns.is_some_and(|d| d != 0))
        {
            // The index contradicts the probe: neither is believed.
            rate = None;
        }
        let mut tracks: Vec<Reference> = Vec::new();
        for track in &index.tracks {
            let kind = if track.kind == mkv::SUBTITLE {
                mkv::subtitle_kind(&track.codec)
            } else {
                None
            };
            let Some(kind) = kind else { continue };
            if !mkv::is_dialogue(track) {
                continue;
            }
            let times: Vec<f64> = index
                .cues_of(track.number)
                .iter()
                .copied()
                .filter(|t| *t > 0.5)
                .collect();
            tracks.push(Reference {
                kind: kind.into(),
                times,
                track: i64::try_from(track.number).ok(),
                language: canonical(track.language.as_deref()),
                codec: Some(track.codec.clone()),
                quality: "single".into(),
            });
        }
        tracks.sort_by_key(reference_order);
        let th = Thresholds::default();
        let usable: Vec<Reference> = tracks
            .iter()
            .filter(|r| r.times.len() >= th.min_reference_events)
            .cloned()
            .collect();
        if usable.is_empty() {
            return ReferenceInfo::none(
                rate,
                "no-indexed-subtitle-track",
                index.bytes_read as i64,
                false,
            );
        }
        self.consensus(&usable, &tracks, rate, index.bytes_read as i64, cancelled)
    }

    /// The reference: the first, in `reference_order`, of the largest group
    /// of dialogue tracks that confirm one another pair by pair; else the
    /// first that nothing contradicts; else none.
    fn consensus(
        &self,
        usable: &[Reference],
        tracks: &[Reference],
        rate: Option<f64>,
        read: i64,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> ReferenceInfo {
        let th = Thresholds::default();
        let mut pool: Vec<Reference> = tracks
            .iter()
            .filter(|r| r.times.len() >= th.min_second_reference_events)
            .take(REFERENCE_TRIES)
            .cloned()
            .collect();
        for primary in usable.iter().take(REFERENCE_TRIES) {
            if !pool.contains(primary) {
                pool.push(primary.clone());
            }
        }
        let cross_check = self.hooks().cross_check;
        let mut quality: Vec<((usize, usize), String)> = Vec::new();
        for i in 0..pool.len() {
            for j in i + 1..pool.len() {
                let (first, second) = if pool[i].times.len() >= pool[j].times.len() {
                    (&pool[i], &pool[j])
                } else {
                    (&pool[j], &pool[i])
                };
                if first.times.len() < th.min_reference_events {
                    continue;
                }
                let checked = match self.engine_children.take(&|| cancelled()) {
                    Some(_slot) => cross_check(first, second, rate, cancelled),
                    None => Err("cancelled".into()),
                };
                let (mut found, offset) = match checked {
                    Ok(answer) => answer,
                    Err(message) => {
                        log::info(
                            LOGGER,
                            &format!("subtitle reference cross-check failed: {message}"),
                        );
                        ("single".into(), None)
                    }
                };
                if found == "confirmed" && offset.is_none_or(|o| o.abs() > CONSENSUS_OFFSET) {
                    // Agreeing in shape but seconds apart.
                    found = "ambiguous".into();
                }
                quality.push(((i, j), found));
            }
        }
        let mut group: Vec<usize> = (0..pool.len()).collect();
        fn root(group: &[usize], mut n: usize) -> usize {
            while group[n] != n {
                n = group[n];
            }
            n
        }
        for ((i, j), found) in &quality {
            if found == "confirmed" {
                let (rj, ri) = (root(&group, *j), root(&group, *i));
                group[rj] = ri;
            }
        }
        let mut clusters: Vec<(usize, Vec<usize>)> = Vec::new();
        for n in 0..pool.len() {
            let confirmed = quality
                .iter()
                .any(|((i, j), found)| found == "confirmed" && (*i == n || *j == n));
            if !confirmed {
                continue;
            }
            let r = root(&group, n);
            match clusters.iter_mut().find(|(k, _)| *k == r) {
                Some(entry) => entry.1.push(n),
                None => clusters.push((r, vec![n])),
            }
        }
        let weight = |members: &[usize]| {
            (
                members.len(),
                members.iter().map(|n| pool[*n].times.len()).sum::<usize>(),
            )
        };
        let mut best: Option<&Vec<usize>> = None;
        for (_, members) in &clusters {
            if best.is_none_or(|b| weight(members) > weight(b)) {
                best = Some(members);
            }
        }
        if let Some(best) = best {
            let mut chosen: Option<&Reference> = None;
            for n in best {
                if !usable.contains(&pool[*n]) {
                    continue;
                }
                if chosen.is_none_or(|c| reference_order(&pool[*n]) < reference_order(c)) {
                    chosen = Some(&pool[*n]);
                }
            }
            if let Some(chosen) = chosen {
                let mut found = chosen.clone();
                found.quality = "confirmed".into();
                return ReferenceInfo {
                    reference: Some(found),
                    video_rate: rate,
                    reason: String::new(),
                    bytes: read,
                    transient: false,
                };
            }
        }
        // No two agree: a track nothing contradicted serves alone.
        for primary in usable.iter().take(REFERENCE_TRIES) {
            let n = pool
                .iter()
                .position(|r| r == primary)
                .expect("every primary is in the pool");
            let ambiguous = quality
                .iter()
                .any(|((i, j), found)| (*i == n || *j == n) && found == "ambiguous");
            if !ambiguous {
                let mut found = primary.clone();
                found.quality = "single".into();
                return ReferenceInfo {
                    reference: Some(found),
                    video_rate: rate,
                    reason: String::new(),
                    bytes: read,
                    transient: false,
                };
            }
        }
        ReferenceInfo::none(rate, "ambiguous-embedded-reference", read, false)
    }

    /// The video's index, read under `mkv::INDEX_BUDGET`.
    fn read_index(
        &self,
        context: &VideoContext,
    ) -> Result<ContainerIndex, Result<IndexUnavailable, String>> {
        if context.kind == "file" {
            let mut ranges = mkv::FileRanges::open(&context.source_url, &self.policy)
                .map_err(|e| Err(e.message))?;
            return mkv::read_index(&mut ranges).map_err(Ok);
        }
        let access = source_access(&context.source_url, &self.policy).map_err(Err)?;
        let size = match context.size.filter(|s| *s > 0) {
            Some(size) => size as u64,
            None => mkv::remote_size(&context.source_url, &access).map_err(Ok)?,
        };
        let mut ranges = mkv::HttpRanges::new(&context.source_url, size, access);
        mkv::read_index(&mut ranges).map_err(Ok)
    }

    fn log_job(&self, job: &SyncJob, context: &VideoContext, cache: &str) {
        let state = job.snapshot();
        let answer = state.result.unwrap_or_default();
        let verdict = answer
            .get("eligibility")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let show = |v: Option<&Value>| v.map_or("None".to_string(), py::py_str);
        let number = |v: Option<&Value>, default: f64| {
            v.and_then(Value::as_f64)
                .filter(|n| *n != 0.0)
                .unwrap_or(default)
        };
        log::info(
            LOGGER,
            &format!(
                "subtitle sync video={} subtitle={} source={} eligibility={} reference={} ratio={} model={} \
                 offset={:+.3} scale={:.6} windows={} inliers={} confidence={:.2} decision={} seconds={:.1} cache={cache} reason={}",
                context.identity,
                job.key,
                context.kind,
                show(verdict.get("result")),
                show(verdict.get("reference")),
                show(verdict.get("ratioLabel")),
                show(answer.get("model")),
                number(answer.get("offset"), 0.0),
                number(answer.get("scale"), 1.0),
                show(answer.get("windows")),
                show(answer.get("inliers")),
                number(answer.get("confidence"), 0.0),
                show(answer.get("decision")),
                job.started.elapsed().as_secs_f64(),
                show(answer.get("reason")),
            ),
        );
    }
}

/// The role a video's own bytes are read with. The URL is held to the
/// source policy first; the streaming server's media role is given only to
/// a URL the policy grants that origin's media paths to — never because of
/// what the context calls the source — and every other source is public.
fn source_access(url: &str, policy: &SourcePolicy) -> Result<Access, String> {
    // Names are resolved and held to the rules when connected to, as for
    // any public request; here the URL itself is checked.
    let offline = SourcePolicy {
        resolve_names: false,
        ..policy.clone()
    };
    validate_source_url(url, &offline).map_err(|error| error.message)?;
    match local_grant(url, policy) {
        Some(origin)
            if policy.allowed_local_origins.get(&origin) == Some(&LocalPaths::StreamingMedia) =>
        {
            Ok(Access::StreamingMedia { origin })
        }
        _ => Ok(Access::Public(policy.clone())),
    }
}

fn as_map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// What the player has to be told, if anything: a delay, nothing else.
fn apply_of(answer: &Map<String, Value>) -> Option<Value> {
    let verdict = answer.get("eligibility").and_then(Value::as_object);
    let accepted = verdict
        .and_then(|v| v.get("result"))
        .and_then(Value::as_str)
        == Some(Eligibility::AcceptTimelineCompatible.value());
    if answer.get("decision").and_then(Value::as_str) != Some("apply")
        || answer.get("model").and_then(Value::as_str) != Some("offset")
        || !accepted
    {
        return None;
    }
    Some(
        json!({"kind": "properties", "subDelay": answer.get("offset").cloned().unwrap_or(Value::Null), "subSpeed": 1.0}),
    )
}

fn total_size(content_range: Option<&str>) -> Option<i64> {
    let (_, total) = content_range?.rsplit_once('/')?;
    let total = py::strip(total);
    (!total.is_empty() && total.bytes().all(|b| b.is_ascii_digit()))
        .then(|| total.parse().ok())
        .flatten()
}

// ------------------------------------------------------------------ helpers

pub fn candidate_id(subtitle: &Subtitle) -> String {
    format!("ext:{}", &digest(&["candidate", &subtitle.url])[..16])
}

pub fn describe(
    subtitle: &Subtitle,
    rank_index: usize,
    metadata: Option<&Verdict>,
    unavailable: Option<&str>,
    choice: Choice,
) -> Value {
    let eligibility = metadata.map(|verdict| {
        let mut found = verdict.as_json();
        found["stage"] = json!("metadata");
        found
    });
    json!({
        "id": candidate_id(subtitle),
        "source": subtitle.source.value(),
        "language": canonical(subtitle.language.as_deref()),
        "rawLanguage": subtitle.language,
        "label": subtitle.label,
        "addonId": subtitle.addon_id,
        "provider": subtitle.provider,
        "providerName": subtitle.provider_name,
        "hashMatch": subtitle.hash_match,
        "rank": rank_index,
        "details": subtitle.details.as_ref().map(|d| d.as_json()),
        "eligibility": eligibility,
        "unavailable": unavailable,
        // A download of the daily quota: never fetched on the box's own
        // account, only when the viewer says so. One already kept is not.
        "metered": choice.metered,
        // The provider's subtitle most likely to be this file's.
        "recommended": choice.recommended,
    })
}

/// What `describe` says of a candidate beyond the subtitle itself.
#[derive(Debug, Clone, Copy, Default)]
pub struct Choice {
    pub metered: bool,
    pub recommended: bool,
}

/// Whether the provider that found it counts each download against a daily
/// quota: OpenSubtitles.com.
pub fn quota_provider(subtitle: &Subtitle) -> bool {
    subtitle.provider.as_deref() == Some(opensubtitles::PROVIDER)
}

/// What a release was made from, as its name says: a disc's, a web's, a
/// DVD's or a broadcast's timing are not each other's.
/// Read from the name's words, never from inside one: a group called
/// "REMUX" on a broadcast's release does not make it a disc's. A name that
/// says two (a "BluRay ... WEB-DL" mix) says none.
fn source_of(name: Option<&str>) -> Option<&'static str> {
    let words = name_words(name?);
    let pair = |a: &str, b: &str| words.windows(2).any(|w| w[0] == a && w[1] == b);
    let mut found: Vec<&'static str> = Vec::new();
    let mut note = |source: &'static str| {
        if !found.contains(&source) {
            found.push(source);
        }
    };
    for word in &words {
        match word.as_str() {
            "bluray" | "bdrip" | "brrip" | "bdremux" | "bd" | "remux" => note("bluray"),
            "webdl" | "webrip" | "web" => note("web"),
            "dvdrip" | "dvd" | "dvdr" | "dvd5" | "dvd9" => note("dvd"),
            "hdtv" | "tvrip" | "pdtv" | "dsr" => note("tv"),
            _ => {}
        }
    }
    if pair("blu", "ray") {
        note("bluray");
    }
    (found.len() == 1).then(|| found[0])
}

/// The picture's height a release name gives, if it gives one.
fn resolution_of(name: Option<&str>) -> Option<u32> {
    let words = name_words(name?);
    let height = |word: &str| match word {
        "2160p" | "4k" | "uhd" => Some(2160),
        "1080p" | "1080i" => Some(1080),
        "720p" => Some(720),
        "576p" => Some(576),
        "480p" => Some(480),
        _ => None,
    };
    words.iter().find_map(|word| height(word))
}

/// A release name's words, lower case, split at anything but a letter or a
/// digit.
fn name_words(name: &str) -> Vec<String> {
    name.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

/// For each language, the OpenSubtitles.com subtitle most likely to be this
/// file's, from its metadata alone -- nothing is downloaded to tell. The
/// file's own hash first; then one file, not at a frame rate that is plainly
/// another; then a release made from the same source (a disc against a
/// disc), at the same height, sharing the most of the file name's words; the
/// video's exact rate before the 23.976 a label calls 24 (which the timeline
/// tells apart); a human translation; a trusted uploader; the most
/// downloaded. One the metadata rules out
/// (`refused`) is never recommended.
pub fn recommended(
    subtitles: &[Subtitle],
    filename: Option<&str>,
    video_rate: Option<f64>,
    refused: &[String],
) -> Vec<String> {
    let th = Thresholds::default();
    let file_tokens = tokens(filename);
    let (file_source, file_height) = (source_of(filename), resolution_of(filename));
    let differs = |ours: Option<&str>, theirs: Option<&str>| match (ours, theirs) {
        (Some(a), Some(b)) if a == b => 0,
        (Some(_), Some(_)) => 2,
        _ => 1,
    };
    let score = |subtitle: &Subtitle| {
        let details = subtitle.details.as_ref();
        let name = details.and_then(|d| d.release.as_deref()).or(subtitle.label.as_deref());
        let whole = details.is_some_and(|d| d.nb_cd.filter(|n| *n != 0).unwrap_or(1) == 1 && d.files <= 1);
        // The video's rate; unknown, or the 23.976 a label calls 24 (which
        // the timeline tells apart); another.
        let rate = details.and_then(|d| d.fps).filter(|f| *f != 0.0);
        let rate = match (eligibility::snap_rate(rate, &th), video_rate) {
            (Some(rate), Some(video)) if rate == video => 0,
            (Some(rate), Some(video)) if (rate.max(video) / rate.min(video) - 1.001).abs() < 0.0005 => 1,
            (Some(_), Some(_)) => 2,
            _ => 1,
        };
        let height = differs(
            file_height.map(|h| h.to_string()).as_deref(),
            resolution_of(name).map(|h| h.to_string()).as_deref(),
        );
        let label = tokens(name);
        let overlap = file_tokens.iter().filter(|t| label.contains(t)).count() as i64;
        (
            !subtitle.hash_match,
            !whole,
            rate == 2,
            differs(file_source, source_of(name)),
            height,
            -overlap,
            rate,
            details.is_some_and(|d| d.ai_translated || d.machine_translated),
            !details.is_some_and(|d| d.from_trusted),
            -details.and_then(|d| d.download_count).unwrap_or(0),
        )
    };
    let mut best: Vec<(Option<String>, &Subtitle)> = Vec::new();
    for subtitle in subtitles {
        if !quota_provider(subtitle) || refused.contains(&candidate_id(subtitle)) {
            continue;
        }
        let language = canonical(subtitle.language.as_deref());
        match best.iter_mut().find(|(code, _)| *code == language) {
            Some(entry) if score(subtitle) < score(entry.1) => entry.1 = subtitle,
            Some(_) => {}
            None => best.push((language, subtitle)),
        }
    }
    best.into_iter().map(|(_, subtitle)| candidate_id(subtitle)).collect()
}

fn tokens(name: Option<&str>) -> Vec<String> {
    let Some(name) = name.filter(|n| !n.is_empty()) else {
        return Vec::new();
    };
    let mut found: Vec<String> = Vec::new();
    for word in name
        .to_lowercase()
        .split(|c: char| !(c.is_ascii_digit() || c.is_ascii_lowercase()))
    {
        if word.chars().count() >= 3
            && !["mkv", "mp4", "avi", "srt"].contains(&word)
            && !found.iter().any(|w| w == word)
        {
            found.push(word.to_string());
        }
    }
    found
}

/// Best candidates first, by evidence. Within a language the subtitles that
/// cost a download of OpenSubtitles.com's daily quota come after the rest,
/// its recommended one (`recommended`) first among them: the free ones are
/// tried and timed on their own, those only when the viewer says so.
/// `refused` holds the candidate ids the providers' metadata rules out.
pub fn rank(
    subtitles: &[Subtitle],
    languages: &[String],
    filename: Option<&str>,
    video_rate: Option<f64>,
    refused: &[String],
) -> Vec<Subtitle> {
    let file_tokens = tokens(filename);
    let mut positions: Vec<(Option<String>, usize)> = Vec::new();
    let mut within: Vec<usize> = Vec::new();
    for subtitle in subtitles {
        let at = positions.iter().position(|(p, _)| *p == subtitle.provider);
        let count = at.map_or(0, |i| positions[i].1);
        within.push(count);
        match at {
            Some(i) => positions[i].1 = count + 1,
            None => positions.push((subtitle.provider.clone(), 1)),
        }
    }
    let th = Thresholds::default();
    let fits = |subtitle: &Subtitle| -> i64 {
        let Some(details) = &subtitle.details else {
            return 1;
        };
        let Some(fps) = details.fps.filter(|f| *f != 0.0) else {
            return 1;
        };
        let Some(video_rate) = video_rate else {
            return 1;
        };
        let whole = details.nb_cd.filter(|n| *n != 0).unwrap_or(1) == 1 && details.files == 1;
        let same = eligibility::snap_rate(Some(fps), &th) == Some(video_rate);
        if whole && same { 0 } else { 1 }
    };
    let best = recommended(subtitles, filename, video_rate, refused);
    let key = |index: usize| {
        let subtitle = &subtitles[index];
        let code = canonical(subtitle.language.as_deref());
        let language_rank = code
            .as_ref()
            .and_then(|c| languages.iter().position(|l| l == c))
            .unwrap_or(languages.len());
        let overlap = if file_tokens.is_empty() {
            0
        } else {
            let label = tokens(subtitle.label.as_deref());
            file_tokens.iter().filter(|t| label.contains(t)).count() as i64
        };
        let details = subtitle.details.as_ref();
        (
            subtitle.source != SubtitleSource::Stream,
            language_rank,
            refused.contains(&candidate_id(subtitle)),
            quota_provider(subtitle),
            !best.contains(&candidate_id(subtitle)),
            !subtitle.hash_match,
            fits(subtitle),
            -overlap,
            !details.is_some_and(|d| d.from_trusted),
            details.is_some_and(|d| d.ai_translated || d.machine_translated),
            within[index],
            index,
        )
    };
    let mut order: Vec<usize> = (0..subtitles.len()).collect();
    order.sort_by_key(|index| key(*index));
    order
        .into_iter()
        .map(|index| subtitles[index].clone())
        .collect()
}

// ------------------------------------------------------------------ hooks

fn default_hooks(
    config: &ServiceConfig,
    stremio: Option<Arc<crate::stremio::adapter::HeadlessStremio>>,
    alive: AliveFn,
    listen_config: &ListenConfig,
) -> Hooks {
    let addons = stremio.clone();
    let sources = stremio.clone();
    let server = stremio;
    let gateway = config.gateway.clone();
    let listen_config = listen_config.clone();
    let engine = config.engine.clone();
    let (evaluate_engine, cross_engine) = (engine.clone(), engine.clone());
    Hooks {
        addon_subtitles: Arc::new(move |type_name, item_id, video_id, extra| match &addons {
            Some(stremio) => stremio.subtitles(type_name, item_id, video_id, extra),
            None => Ok(Vec::new()),
        }),
        sources: Arc::new(move || {
            sources
                .as_ref()
                .map(|s| s.subtitle_sources())
                .unwrap_or_default()
        }),
        opensub_hash: Arc::new(move |url| match &server {
            Some(stremio) => stremio.server.opensub_hash(url),
            None => Ok(None),
        }),
        listen: Arc::new(move |request| {
            // ffmpeg reads the film through the gateway, never the source.
            let Some(gateway) = &gateway else {
                return Err(ListenError("no source gateway".into()));
            };
            let ttl = Duration::from_secs_f64(
                listen_config.timeout_seconds.max(0.0) + LISTEN_GRANT_MARGIN,
            );
            let grant = gateway
                .register(request.source_url, Some(ttl))
                .map_err(|error| ListenError(error.message))?;
            audio::listen(
                grant.url(),
                request.start,
                request.length,
                &listen_config,
                request.audio_index,
                request.centre,
                request.cancelled,
            )
            .map_err(|ListenError(message)| ListenError(grant.scrub(&message)))
        }),
        align: Arc::new(move |cues, windows, duration, ratios, cancelled| {
            engine.align(cues, windows, Some(duration), ratios, cancelled)
        }),
        evaluate: Arc::new(
            move |cues, reference, rate, duration, reversed, names, cancelled| {
                let facts = Facts {
                    video_rate: rate,
                    duration,
                    reversed_cues: reversed,
                    names,
                };
                evaluate_engine.evaluate(cues, reference, &facts, cancelled)
            },
        ),
        cross_check: Arc::new(move |first, second, rate, cancelled| {
            cross_engine.cross_check(first, second, rate, cancelled)
        }),
        index: None,
        alive,
    }
}

/// `opensubtitles_hash` of a local file, for tests.
pub fn file_hash(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut first = Vec::new();
    (&mut file).take(65536).read_to_end(&mut first)?;
    use std::io::Seek;
    file.seek(std::io::SeekFrom::Start(size.saturating_sub(65536)))?;
    let mut last = Vec::new();
    file.take(65536).read_to_end(&mut last)?;
    Ok(opensubtitles_hash(&first, &last, size as i64))
}
