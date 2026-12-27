//! Media sessions: one owner for every process the media core starts
//! (`media/proxy/session.py`).
//!
//! *A process the appliance started must not outlive the reason it was
//! started.* So a session owns its child completely:
//!
//! * one child per session, one session per source and mode;
//! * every child in its own process group, so ending it ends what it started;
//! * stop is idempotent, and does not return until the child is reaped;
//! * the reaper ends only a session nobody holds and nobody reads, once its
//!   TTL has passed since the last of either.
//!
//! `Direct` sessions start nothing; their bytes are relayed by the API.

use super::ffmpeg::{FFmpegConfig, build_argv};
use super::gateway::{Grant, SourceGateway, scrub};
use super::relay::Relay;
use crate::body::{Chunks, monotonic};
use crate::error::MediaError;
use crate::log;
use crate::policy::{PlaybackDecision, PlaybackMode, mode_when_chosen};
use crate::process::{exited_unreaped, filter_environment, nonblocking, terminate_group};
use crate::security::{SourcePolicy, validate_session_id, validate_source_url};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const LOGGER: &str = "media.proxy.session";

pub const READ_CHUNK_BYTES: usize = 64 * 1024;
pub const DEFAULT_IDLE_TIMEOUT_SECONDS: f64 = 45.0;
pub const REAPER_INTERVAL_SECONDS: f64 = 5.0;
pub const TERMINATE_GRACE_SECONDS: f64 = 5.0;
pub const MAX_STDERR_BYTES: usize = 32 * 1024;
/// How long one read of the upstream may wait, for a child reading through
/// the gateway (the relay's own read timeout).
pub const GATEWAY_READ_TIMEOUT_SECONDS: f64 = 30.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMode {
    /// No process. The player is handed the source URL.
    Direct,
    /// Bytes relayed by the media core without being re-muxed.
    DirectProxy,
    Remux,
    AudioTranscode,
}

impl SessionMode {
    pub fn value(self) -> &'static str {
        match self {
            SessionMode::Direct => "Direct",
            SessionMode::DirectProxy => "DirectProxy",
            SessionMode::Remux => "Remux",
            SessionMode::AudioTranscode => "AudioTranscode",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Created,
    Running,
    Stopping,
    Stopped,
    Failed,
}

impl SessionState {
    pub fn value(self) -> &'static str {
        match self {
            SessionState::Created => "created",
            SessionState::Running => "running",
            SessionState::Stopping => "stopping",
            SessionState::Stopped => "stopped",
            SessionState::Failed => "failed",
        }
    }

    pub fn is_live(self) -> bool {
        matches!(self, SessionState::Created | SessionState::Running)
    }
}

/// One child and the pipe its output comes from, shared by its readers.
struct Process {
    child: Arc<Mutex<Child>>,
    stdout: Arc<Mutex<ChildStdout>>,
    pid: u32,
    /// When it was started, on the monotonic clock: its first byte is due
    /// within `FFmpegConfig::start_timeout_seconds` of this.
    started: Instant,
    /// Whether it has written anything yet.
    produced: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    stderr_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// A session as it stands: what `get` and `create` hand out.
#[derive(Debug, Clone)]
pub struct MediaSession {
    pub session_id: String,
    pub source: String,
    pub mode: SessionMode,
    pub decision: PlaybackDecision,
    pub created_at: f64,
    pub last_seen: f64,
    pub state: SessionState,
    pub pid: Option<u32>,
    pub clients: usize,
    pub started_at: Option<f64>,
    pub stopped_at: Option<f64>,
    pub exit_code: Option<i32>,
    pub stop_reason: Option<String>,
    pub stderr: Vec<u8>,
    pub argv: Vec<String>,
    pub playback_url: Option<String>,
    /// Whether anybody has read a byte out of the child yet.
    pub served: bool,
    /// Who holds the session open; a held session is never reaped.
    pub owner: Option<String>,
}

impl MediaSession {
    pub fn selected_tracks(&self) -> Value {
        let video = self.decision.video.track.as_ref().map(|video| {
            json!({
                "streamIndex": video.stream_index,
                "codec": video.codec,
                "profile": video.profile,
                "width": video.width,
                "height": video.height,
                "hdr": self.decision.video.hdr.value(),
                "action": "copy",
            })
        });
        let audio_decision = &self.decision.audio;
        let audio = audio_decision.track.as_ref().map(|audio| {
            json!({
                "streamIndex": audio.stream_index,
                "codec": audio.codec,
                "channels": audio.channels,
                "language": audio.language,
                "action": audio_decision.action.value(),
                "target": if audio_decision.requires_encoder() {
                    json!({
                        "codec": audio_decision.target_codec,
                        "channels": audio_decision.target_channels,
                        "bitRate": audio_decision.target_bitrate,
                    })
                } else {
                    Value::Null
                },
            })
        });
        json!({"video": video, "audio": audio})
    }

    pub fn as_json(&self) -> Value {
        let reasons: Vec<Value> = self
            .decision
            .reasons
            .iter()
            .chain(&self.decision.video.reasons)
            .chain(&self.decision.audio.reasons)
            .map(|reason| reason.as_json())
            .collect();
        let stderr = String::from_utf8_lossy(&self.stderr).into_owned();
        let count = stderr.chars().count();
        let tail: String = stderr.chars().skip(count.saturating_sub(2000)).collect();
        json!({
            "sessionId": self.session_id,
            "source": self.source,
            "mode": self.mode.value(),
            "state": self.state.value(),
            "pid": self.pid,
            "clients": self.clients,
            "createdAt": self.created_at,
            "startedAt": self.started_at,
            "lastSeen": self.last_seen,
            "owner": self.owner,
            "stoppedAt": self.stopped_at,
            "exitCode": self.exit_code,
            "stopReason": self.stop_reason,
            "playbackUrl": self.playback_url,
            "selectedTracks": self.selected_tracks(),
            "videoCopied": self.decision.video_is_copied(),
            "reasons": reasons,
            "stderr": if tail.is_empty() { Value::Null } else { Value::String(tail) },
        })
    }
}

struct Entry {
    view: MediaSession,
    process: Option<Process>,
    stderr: Arc<Mutex<Vec<u8>>>,
    /// The child's input: the source, through the gateway, for as long as
    /// the session lives.
    grant: Option<Grant>,
    /// The grant's token, kept after it is revoked so what the child wrote
    /// about its input never shows it.
    token: Option<String>,
    container: Option<String>,
    start_seconds: Option<f64>,
    cancel: crate::cancel::Cancel,
    transitioning: bool,
    claimed: bool,
    cleanup_error: Option<MediaError>,
}

impl Entry {
    fn snapshot(&self) -> MediaSession {
        let mut view = self.view.clone();
        let stderr = lock(&self.stderr).clone();
        view.stderr = match &self.token {
            Some(token) => scrub(&String::from_utf8_lossy(&stderr), token).into_bytes(),
            None => stderr,
        };
        view
    }
}

#[derive(Default)]
struct Inner {
    /// In creation order, as the reference's dict lists them.
    order: Vec<String>,
    sessions: HashMap<String, Entry>,
    by_source: HashMap<(String, &'static str), String>,
    reaper_running: bool,
    stopping: bool,
}

impl Inner {
    fn remove_source_for(&mut self, key: &(String, &'static str), session_id: &str) {
        if self.by_source.get(key).is_some_and(|id| id == session_id) {
            self.by_source.remove(key);
        }
    }
}

// The table owns the transition; cleanup happens after releasing its lock.
fn take_for_end(
    inner: &mut Inner,
    session_id: &str,
    reason: &str,
) -> (Option<Process>, Option<Grant>) {
    let entry = inner.sessions.get_mut(session_id).expect("owned session");
    entry.cancel.stop();
    entry.transitioning = false;
    entry.view.state = SessionState::Stopping;
    entry.view.stop_reason = Some(reason.to_string());
    let key = (entry.view.source.clone(), entry.view.mode.value());
    let process = entry.process.take();
    let grant = entry.grant.take();
    inner.remove_source_for(&key, session_id);
    (process, grant)
}

pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

type EndCallback = Arc<dyn Fn(&str) + Send + Sync>;

struct Shared {
    inner: Mutex<Inner>,
    /// Wakes the reaper early at shutdown.
    wake: Condvar,
    policy: SourcePolicy,
    ffmpeg: FFmpegConfig,
    idle_timeout: f64,
    base_url: String,
    clock: Clock,
    gateway: Option<Arc<SourceGateway>>,
    on_end: Mutex<Option<EndCallback>>,
    reaper: Mutex<Option<std::thread::JoinHandle<()>>>,
    cleanup_failed: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn mode_for(mode: PlaybackMode) -> SessionMode {
    match mode {
        PlaybackMode::DirectWithAudioTranscode => SessionMode::AudioTranscode,
        PlaybackMode::Remux => SessionMode::Remux,
        _ => SessionMode::Direct,
    }
}

fn session_id() -> String {
    let mut bytes = [0u8; 16];
    // SAFETY: `bytes` is writable for its whole length.
    let filled = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
    assert_eq!(
        filled,
        bytes.len() as isize,
        "the kernel's random source answers"
    );
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Creates, serves, and ends every media session on this appliance.
#[derive(Clone)]
pub struct SessionManager {
    shared: Arc<Shared>,
}

/// What a [`SessionManager`] is built from.
pub struct SessionManagerConfig {
    pub source_policy: SourcePolicy,
    pub ffmpeg: FFmpegConfig,
    pub idle_timeout_seconds: f64,
    pub base_url: String,
    pub clock: Clock,
    /// The gateway children read through; one of its own, over a relay with
    /// `source_policy`, when none is given.
    pub gateway: Option<Arc<SourceGateway>>,
}

impl Default for SessionManagerConfig {
    fn default() -> Self {
        Self {
            source_policy: SourcePolicy::default(),
            ffmpeg: FFmpegConfig::default(),
            idle_timeout_seconds: DEFAULT_IDLE_TIMEOUT_SECONDS,
            base_url: String::new(),
            clock: Arc::new(monotonic),
            gateway: None,
        }
    }
}

impl SessionManager {
    pub fn new(config: SessionManagerConfig) -> Self {
        let gateway = config.gateway.or_else(|| {
            SourceGateway::start(
                Arc::new(Relay::new(config.source_policy.clone())),
                GATEWAY_READ_TIMEOUT_SECONDS,
            )
            .ok()
        });
        Self {
            shared: Arc::new(Shared {
                gateway,
                inner: Mutex::default(),
                wake: Condvar::new(),
                on_end: Mutex::default(),
                reaper: Mutex::default(),
                cleanup_failed: AtomicBool::new(false),
                policy: config.source_policy,
                ffmpeg: config.ffmpeg,
                idle_timeout: config.idle_timeout_seconds,
                base_url: config.base_url.trim_end_matches('/').to_string(),
                clock: config.clock,
            }),
        }
    }

    pub(crate) fn on_end(&self, callback: impl Fn(&str) + Send + Sync + 'static) {
        *lock(&self.shared.on_end) = Some(Arc::new(callback));
    }

    fn notify_end(&self, id: &str) {
        let callback = lock(&self.shared.on_end).clone();
        if let Some(callback) = callback {
            callback(id);
        }
    }

    fn now(&self) -> f64 {
        (self.shared.clock)()
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        lock(&self.shared.inner)
    }

    fn wait_transition(&self, session_id: &str) -> MutexGuard<'_, Inner> {
        self.shared
            .wake
            .wait_while(self.inner(), |inner| {
                inner
                    .sessions
                    .get(session_id)
                    .is_some_and(|entry| entry.transitioning)
            })
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Create a session, or return the live one for the same source and
    /// mode: two encoders for one viewer is what this module prevents.
    pub fn create(
        &self,
        source: &str,
        decision: &PlaybackDecision,
        start_seconds: Option<f64>,
        container: Option<&str>,
        owner: Option<&str>,
    ) -> Result<MediaSession, MediaError> {
        self.create_admitted(
            source,
            decision,
            start_seconds,
            container,
            owner,
            |_| Ok(()),
        )
        .map(|(session, _)| session)
    }

    /// Create and publish a session, or reuse the existing live source/mode.
    /// The caller's admission callback commits its context before the session
    /// becomes visible. It must not call back into this manager. A failure
    /// drops the provisional grant without publishing a session.
    pub fn create_admitted(
        &self,
        source: &str,
        decision: &PlaybackDecision,
        start_seconds: Option<f64>,
        container: Option<&str>,
        owner: Option<&str>,
        admit: impl FnOnce(&MediaSession) -> Result<(), MediaError>,
    ) -> Result<(MediaSession, bool), MediaError> {
        validate_source_url(source, &self.shared.policy)?;
        if decision.mode == PlaybackMode::Unsupported {
            let refused = MediaError::session(
                "SOURCE_UNSUPPORTED",
                "this source cannot be played by this appliance",
                Some(422),
            );
            // Why, for the viewer. The default profile's answer is as it
            // always was.
            if decision.profile_name == crate::policy::DEFAULT_PROFILE_NAME {
                return Err(refused);
            }
            let reasons: Vec<&str> = decision
                .video
                .reasons
                .iter()
                .chain(&decision.audio.reasons)
                .filter(|reason| {
                    reason.severity == crate::policy::reasons::Severity::Blocking
                        || matches!(
                            reason.code,
                            crate::policy::reasons::DV_PROFILE5_NO_BASE_LAYER | crate::policy::reasons::DV_PROFILE_UNKNOWN
                        )
                })
                .map(|reason| reason.code)
                .collect();
            return Err(refused.with_details(serde_json::json!({"reasons": reasons})));
        }
        // The viewer's choice is played; a risky rendition is ranked last,
        // never refused here.
        let mode = mode_for(mode_when_chosen(decision));
        let key = (source.to_string(), mode.value());
        let now = self.now();
        let reuse = |inner: &mut Inner| {
            let id = inner.by_source.get(&key)?.clone();
            let entry = inner.sessions.get_mut(&id)?;
            if !entry.view.state.is_live() {
                return None;
            }
            entry.claimed = true;
            entry.view.last_seen = now;
            if let Some(owner) = owner {
                entry.view.owner = Some(owner.to_string());
            }
            Some(entry.snapshot())
        };
        {
            let mut inner = self.inner();
            if inner.stopping || crate::cancel::Cancel::current().stopped() {
                return Err(MediaError::shutting_down());
            }
            if let Some(existing) = reuse(&mut inner) {
                return Ok((existing, false));
            }
        }
        // DNS, executable lookup and provisional grant destruction must
        // never hold the session table.
        let grant = if mode == SessionMode::Direct {
            None
        } else {
            Some(self.grant_for(source)?)
        };
        let id = session_id();
        let mut view = MediaSession {
            session_id: id.clone(),
            source: source.to_string(),
            mode,
            decision: decision.clone(),
            created_at: now,
            last_seen: now,
            state: SessionState::Created,
            pid: None,
            clients: 0,
            started_at: None,
            stopped_at: None,
            exit_code: None,
            stop_reason: None,
            stderr: Vec::new(),
            argv: Vec::new(),
            playback_url: None,
            served: false,
            owner: owner.map(str::to_string),
        };
        if mode == SessionMode::Direct {
            view.state = SessionState::Running;
            view.playback_url = Some(source.to_string());
        } else {
            view.playback_url = Some(format!("{}/media/session/{id}", self.shared.base_url));
            view.argv = build_argv(
                source,
                decision,
                &self.shared.ffmpeg,
                container,
                start_seconds.filter(|s| *s != 0.0),
            )?;
        }
        let session = {
            let mut inner = self.inner();
            if inner.stopping || crate::cancel::Cancel::current().stopped() {
                return Err(MediaError::shutting_down());
            }
            if let Some(existing) = reuse(&mut inner) {
                return Ok((existing, false));
            }
            // Commit context before publishing the new session.
            admit(&view)?;
            inner.order.push(id.clone());
            inner.sessions.insert(
                id.clone(),
                Entry {
                    view: view.clone(),
                    process: None,
                    stderr: Arc::default(),
                    token: grant.as_ref().map(|g| g.token().to_string()),
                    grant,
                    container: container.map(str::to_string),
                    start_seconds: start_seconds.filter(|s| *s != 0.0),
                    cancel: crate::cancel::Cancel::default(),
                    transitioning: false,
                    claimed: false,
                    cleanup_error: None,
                },
            );
            inner.by_source.insert(key, id);
            view
        };
        self.ensure_reaper();
        Ok((session, true))
    }

    /// Whether a live session exists for this source in any mode. This is a
    /// cheap preflight only: the exact source+mode decision remains atomic in
    /// [`create_admitted`].
    pub fn has_live_source(&self, source: &str) -> bool {
        self.inner()
            .sessions
            .values()
            .any(|entry| entry.view.source == source && entry.view.state.is_live())
    }

    pub fn get(&self, session_id: &str) -> Result<MediaSession, MediaError> {
        validate_session_id(session_id)?;
        self.inner()
            .sessions
            .get(session_id)
            .map(Entry::snapshot)
            .ok_or_else(|| MediaError::not_found("no such media session"))
    }

    pub(crate) fn stream_cancel(
        &self,
        session_id: &str,
    ) -> Result<crate::cancel::Cancel, MediaError> {
        let inner = self.inner();
        let entry = inner
            .sessions
            .get(session_id)
            .filter(|entry| entry.view.state.is_live())
            .ok_or_else(|| {
                MediaError::session("SESSION_STOPPED", "this media session has ended", Some(410))
            })?;
        Ok(crate::cancel::Cancel::current().linked(&entry.cancel))
    }

    /// Start the child if needed and stream its output to one client. The
    /// returned stream counts as a client until it is dropped.
    pub fn attach(&self, session_id: &str) -> Result<Box<dyn Chunks>, MediaError> {
        let session = self.get(session_id)?;
        if session.mode == SessionMode::Direct {
            return Err(MediaError::session(
                "SESSION_IS_DIRECT",
                "this session is played directly from the source; there is nothing to relay",
                Some(409),
            ));
        }
        let (mut reader, generation, deadline) = loop {
            self.rewind_for_a_new_reader(session_id);
            let started = self.start(session_id)?;
            let now = self.now();
            let mut inner = self.wait_transition(session_id);
            if inner.stopping {
                return Err(MediaError::shutting_down());
            }
            if crate::cancel::Cancel::current().stopped() {
                drop(inner);
                // A child can be published before this request has a reader.
                // Reset only the generation start() acquired, and only if
                // another reader has not claimed it.
                self.detach_cancelled(session_id, &started);
                return Err(MediaError::shutting_down());
            }
            let Some(entry) = inner.sessions.get_mut(session_id) else {
                return Err(MediaError::not_found("no such media session"));
            };
            if !entry.view.state.is_live() {
                return Err(MediaError::session(
                    "SESSION_STOPPED",
                    "this media session has ended",
                    Some(409),
                ));
            }
            let Some(process) = &entry.process else {
                // A last reader may have reset the process after start().
                // Retry against the same live session, not a stale child.
                continue;
            };
            if !Arc::ptr_eq(&process.stopping, &started) {
                continue;
            }
            let generation = started;
            let deadline = process.started
                + Duration::from_secs_f64(self.shared.ffmpeg.start_timeout_seconds.max(0.0));
            let reader = SessionReader {
                cancel: crate::cancel::Cancel::current(),
                manager: self.clone(),
                session_id: session_id.to_string(),
                stdout: Arc::clone(&process.stdout),
                produced: Arc::clone(&process.produced),
                stopping: Arc::clone(&generation),
                pending: None,
            };
            entry.claimed = true;
            entry.view.clients += 1;
            entry.view.last_seen = now;
            break (reader, generation, deadline);
        };
        if !reader.produced.load(Ordering::SeqCst) {
            // The first byte is waited for here, before any reply head is
            // sent, so a child that never answers is an error the client can
            // be told about. No lock is held: a stop ends the wait at once.
            match reader.first_by(deadline) {
                Ok(first) => reader.pending = first,
                Err(()) => {
                    let waited = self.shared.ffmpeg.start_timeout_seconds;
                    let reason = format!(
                        "ffmpeg produced nothing within {} s",
                        crate::py::format_g(waited)
                    );
                    drop(reader);
                    self.end_if(session_id, &reason, SessionState::Failed, true, |entry| {
                        entry.process.as_ref().is_some_and(|process| {
                            Arc::ptr_eq(&process.stopping, &generation)
                                && !process.produced.load(Ordering::Acquire)
                        })
                    });
                    return Err(MediaError::session(
                        "SESSION_START_TIMEOUT",
                        format!("the media session {reason}"),
                        Some(504),
                    ));
                }
            }
        }
        if reader.cancel.stopped() {
            drop(reader);
            return Err(MediaError::shutting_down());
        }
        Ok(Box::new(reader))
    }

    /// The grant a transforming session reads its source through.
    fn grant_for(&self, source: &str) -> Result<Grant, MediaError> {
        match &self.shared.gateway {
            Some(gateway) => gateway.register(source, None),
            None => Err(MediaError::session(
                "SOURCE_GATEWAY_UNAVAILABLE",
                "the media session has no way to read its source",
                Some(500),
            )),
        }
    }

    /// Count a reader of a direct session for as long as it reads.
    pub fn read_direct(
        &self,
        session_id: &str,
        chunks: Box<dyn Chunks>,
    ) -> Result<Box<dyn Chunks>, MediaError> {
        validate_session_id(session_id)?;
        let now = self.now();
        let mut inner = self.inner();
        if inner.stopping {
            return Err(MediaError::shutting_down());
        }
        let entry = inner
            .sessions
            .get_mut(session_id)
            .ok_or_else(|| MediaError::not_found("no such media session"))?;
        if !entry.view.state.is_live() {
            return Err(MediaError::session(
                "SESSION_STOPPED",
                "this media session has ended",
                Some(410),
            ));
        }
        entry.claimed = true;
        entry.view.clients += 1;
        entry.view.last_seen = now;
        drop(inner);
        Ok(Box::new(CountedStream {
            manager: self.clone(),
            session_id: session_id.to_string(),
            chunks: Some(chunks),
        }))
    }

    fn touch(&self, session_id: &str, served: bool) {
        let now = self.now();
        if let Some(entry) = self.inner().sessions.get_mut(session_id) {
            entry.view.last_seen = now;
            if served {
                entry.view.served = true;
            }
        }
    }

    /// The holder is done with the session: it is kept for its TTL from now
    /// for any reader still on it, and reaped after that.
    pub fn release(&self, session_id: &str) -> Result<Value, MediaError> {
        self.get(session_id)?;
        let now = self.now();
        if let Some(entry) = self.inner().sessions.get_mut(session_id) {
            entry.claimed = true;
            entry.view.owner = None;
            entry.view.last_seen = now;
        }
        Ok(json!({"released": true, "sessionId": session_id}))
    }

    /// A reader that arrives when nobody else is reading gets a child of its
    /// own, from the same command: a pipe has one position, and a second
    /// reader would get the middle of a cluster instead of the header.
    fn rewind_for_a_new_reader(&self, session_id: &str) {
        self.reset_process(session_id, |entry| entry.view.served);
    }

    fn detach_cancelled(&self, session_id: &str, generation: &Arc<AtomicBool>) {
        self.reset_process(session_id, |entry| {
            entry
                .process
                .as_ref()
                .is_some_and(|process| Arc::ptr_eq(&process.stopping, generation))
        });
    }

    // Other sessions remain accessible throughout TERM/KILL/reap.
    fn reset_process(&self, session_id: &str, eligible: impl FnOnce(&Entry) -> bool) {
        let process = {
            let mut inner = self.wait_transition(session_id);
            if inner.stopping {
                return;
            }
            let Some(entry) = inner.sessions.get_mut(session_id) else {
                return;
            };
            if !entry.view.state.is_live() || entry.view.clients > 0 || !eligible(entry) {
                return;
            }
            let Some(process) = entry.process.take() else {
                return;
            };
            entry.transitioning = true;
            process
        };
        let ended = terminate(&process);
        let mut inner = self.inner();
        if let Err(error) = ended {
            let reason = error.to_string();
            let (process, grant) = take_for_end(&mut inner, session_id, &reason);
            drop(inner);
            self.finish_end(
                session_id,
                &reason,
                SessionState::Failed,
                process,
                grant,
                Some(error),
            );
            return;
        }
        let entry = inner
            .sessions
            .get_mut(session_id)
            .expect("transition owns session");
        entry.view.pid = None;
        entry.view.served = false;
        entry.view.state = SessionState::Created;
        entry.transitioning = false;
        self.shared.wake.notify_all();
    }

    pub fn detach(&self, session_id: &str) {
        let now = self.now();
        if let Some(entry) = self.inner().sessions.get_mut(session_id) {
            entry.view.clients = entry.view.clients.saturating_sub(1);
            entry.view.last_seen = now;
        }
    }

    fn start(&self, session_id: &str) -> Result<Arc<AtomicBool>, MediaError> {
        let (source, decision, container, start_seconds, stderr) = {
            let mut inner = self.wait_transition(session_id);
            if inner.stopping || crate::cancel::Cancel::current().stopped() {
                return Err(MediaError::shutting_down());
            }
            let entry = inner
                .sessions
                .get_mut(session_id)
                .ok_or_else(|| MediaError::not_found("no such media session"))?;
            if let Some(error) = &entry.cleanup_error {
                return Err(error.clone());
            }
            if !entry.view.state.is_live() {
                return Err(MediaError::session(
                    "SESSION_STOPPED",
                    "this media session has ended",
                    Some(409),
                ));
            }
            if let Some(process) = &entry.process {
                return Ok(Arc::clone(&process.stopping));
            }
            let grant = entry.grant.as_ref().ok_or_else(|| {
                MediaError::session(
                    "SOURCE_GATEWAY_UNAVAILABLE",
                    "the media session has no way to read its source",
                    Some(500),
                )
            })?;
            let source = grant.url().to_string();
            entry.transitioning = true;
            (
                source,
                entry.view.decision.clone(),
                entry.container.clone(),
                entry.start_seconds,
                Arc::clone(&entry.stderr),
            )
        };
        let started = build_argv(
            &source,
            &decision,
            &self.shared.ffmpeg,
            container.as_deref(),
            start_seconds,
        )
        .and_then(|argv| spawn_process(&argv, stderr));
        let mut inner = self.inner();
        match started {
            Ok(process) => {
                let entry = inner
                    .sessions
                    .get_mut(session_id)
                    .expect("transition owns session");
                let pid = process.pid;
                let generation = Arc::clone(&process.stopping);
                entry.view.pid = Some(pid);
                entry.process = Some(process);
                entry.view.state = SessionState::Running;
                entry.view.started_at = Some(self.now());
                entry.transitioning = false;
                self.shared.wake.notify_all();
                let mode = entry.view.mode.value();
                drop(inner);
                log::info(
                    LOGGER,
                    &format!("media session {session_id} started pid={pid} mode={mode}"),
                );
                Ok(generation)
            }
            Err(error) => {
                let reason = error.message.clone();
                let (process, grant) = take_for_end(&mut inner, session_id, &reason);
                drop(inner);
                let cleanup = (error.code == "SESSION_CLEANUP_FAILED").then(|| error.clone());
                self.finish_end(
                    session_id,
                    &reason,
                    SessionState::Failed,
                    process,
                    grant,
                    cleanup,
                );
                Err(error)
            }
        }
    }

    /// End a session. Safe to call any number of times, from any thread.
    pub fn stop(&self, session_id: &str, reason: &str) -> Value {
        self.end(session_id, reason, SessionState::Stopped)
    }

    pub(crate) fn cancel_unclaimed_creation(&self, session_id: &str) {
        self.end_if(
            session_id,
            "caller-cancelled",
            SessionState::Stopped,
            true,
            |entry| !entry.claimed,
        );
    }

    /// End a session in `state` (`Stopped`, or `Failed` for a child that
    /// never answered): the child's group is ended and reaped, its input's
    /// grant revoked.
    fn end(&self, session_id: &str, reason: &str, state: SessionState) -> Value {
        self.end_if(session_id, reason, state, true, |_| true)
    }

    fn end_if(
        &self,
        session_id: &str,
        reason: &str,
        state: SessionState,
        wait: bool,
        eligible: impl FnOnce(&Entry) -> bool,
    ) -> Value {
        let (process, grant) = {
            let transitioning = |inner: &mut Inner| {
                inner.sessions.get(session_id).is_some_and(|entry| {
                    entry.transitioning || entry.view.state == SessionState::Stopping
                })
            };
            let mut inner = self.inner();
            if wait {
                inner = self
                    .shared
                    .wake
                    .wait_while(inner, transitioning)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            } else if transitioning(&mut inner) {
                return json!({"stopped": false, "sessionId": session_id});
            }
            let Some(entry) = inner.sessions.get_mut(session_id) else {
                return json!({"stopped": false, "sessionId": session_id});
            };
            if let Some(error) = &entry.cleanup_error {
                return failed_stop(session_id, error);
            }
            if matches!(
                entry.view.state,
                SessionState::Stopped | SessionState::Failed
            ) {
                return json!({"stopped": false, "sessionId": session_id, "state": entry.view.state.value()});
            }
            if !eligible(entry) {
                return json!({"stopped": false, "sessionId": session_id});
            }
            take_for_end(&mut inner, session_id, reason)
        };
        self.finish_end(session_id, reason, state, process, grant, None)
    }

    fn finish_end(
        &self,
        session_id: &str,
        reason: &str,
        state: SessionState,
        process: Option<Process>,
        grant: Option<Grant>,
        cleanup: Option<MediaError>,
    ) -> Value {
        // Close context admission before publishing a terminal state.
        // The manager mutex is not held while calling the subtitle service.
        self.notify_end(session_id);
        let ended = process.as_ref().map_or(Ok(None), terminate);
        let (exit_code, cleanup) = match ended {
            Ok(code) => (code, cleanup),
            Err(error) => (None, Some(error)),
        };
        drop(grant);
        if cleanup.is_some() {
            self.shared.cleanup_failed.store(true, Ordering::Release);
        }
        let now = self.now();
        if let Some(entry) = self.inner().sessions.get_mut(session_id) {
            if exit_code.is_some() {
                entry.view.exit_code = exit_code;
            }
            if let Some(error) = &cleanup {
                entry.view.state = SessionState::Failed;
                entry.view.stop_reason = Some(error.to_string());
                entry.cleanup_error = Some(error.clone());
            } else {
                entry.view.state = state;
            }
            entry.view.stopped_at = Some(now);
            entry.view.clients = 0;
        }
        self.shared.wake.notify_all();
        if let Some(error) = cleanup {
            log::error(LOGGER, &format!("media session {session_id}: {error}"));
            return failed_stop(session_id, &error);
        }
        log::info(
            LOGGER,
            &format!("media session {session_id} stopped ({reason})"),
        );
        json!({"stopped": true, "sessionId": session_id, "reason": reason})
    }

    pub fn list(&self) -> Vec<Value> {
        let inner = self.inner();
        inner
            .order
            .iter()
            .filter_map(|id| inner.sessions.get(id))
            .map(|entry| entry.snapshot().as_json())
            .collect()
    }

    pub fn active(&self) -> Vec<MediaSession> {
        let inner = self.inner();
        inner
            .order
            .iter()
            .filter_map(|id| inner.sessions.get(id))
            .filter(|entry| entry.view.state.is_live())
            .map(Entry::snapshot)
            .collect()
    }

    /// Drop old terminal records, except unresolved process cleanup failures.
    /// Preserve their stop error for the lifetime of this worker.
    pub fn forget_stopped(&self, older_than_seconds: f64) -> usize {
        let cutoff = self.now() - older_than_seconds;
        let mut inner = self.inner();
        let expired: Vec<String> = inner
            .sessions
            .iter()
            .filter(|(_, entry)| {
                matches!(
                    entry.view.state,
                    SessionState::Stopped | SessionState::Failed
                ) && entry.cleanup_error.is_none()
                    && entry.view.stopped_at.is_some_and(|at| at < cutoff)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            inner.sessions.remove(id);
        }
        inner.order.retain(|id| !expired.contains(id));
        expired.len()
    }

    fn ensure_reaper(&self) {
        let mut inner = self.inner();
        if inner.reaper_running || inner.stopping {
            return;
        }
        inner.reaper_running = true;
        // The reaper holds the manager only weakly: a manager nobody holds
        // any more ends with its reaper.
        let shared = Arc::downgrade(&self.shared);
        let spawned = std::thread::Builder::new()
            .name("media-session-reaper".into())
            .spawn(move || {
                loop {
                    let Some(shared) = shared.upgrade() else {
                        return;
                    };
                    {
                        let inner = lock(&shared.inner);
                        let (inner, _) = shared
                            .wake
                            .wait_timeout_while(
                                inner,
                                Duration::from_secs_f64(REAPER_INTERVAL_SECONDS),
                                |inner| !inner.stopping,
                            )
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if inner.stopping {
                            return;
                        }
                    }
                    let manager = SessionManager { shared };
                    manager.reap_once();
                    manager.forget_stopped(300.0);
                }
            });
        match spawned {
            Ok(thread) => *lock(&self.shared.reaper) = Some(thread),
            Err(_) => {
                inner.reaper_running = false;
                log::error(LOGGER, "the media session reaper could not be started");
            }
        }
    }

    /// End every session whose deadline has passed. Idleness counts only
    /// for a session nobody holds and nobody reads.
    pub fn reap_once(&self) -> Vec<String> {
        let ids = self.inner().order.clone();
        let mut stopped = Vec::new();
        for id in ids {
            let idle = self.end_if(&id, "idle", SessionState::Stopped, false, |entry| {
                let view = &entry.view;
                let held = view.owner.is_some() || view.clients > 0;
                let idle = self.shared.idle_timeout;
                let limit = if view.mode == SessionMode::Direct {
                    idle * 4.0
                } else {
                    idle
                };
                view.state.is_live() && !held && self.now() - view.last_seen > limit
            });
            let ended = idle["stopped"] == true
                || self.end_if(&id, "child-exited", SessionState::Stopped, false, |entry| {
                    entry.view.state.is_live()
                        && entry
                            .process
                            .as_ref()
                            .is_some_and(|process| exited_unreaped(process.pid).unwrap_or(false))
                })["stopped"]
                    == true;
            if ended {
                stopped.push(id);
            }
        }
        stopped
    }

    pub(crate) fn has_cleanup_failure(&self) -> bool {
        self.shared.cleanup_failed.load(Ordering::Acquire)
    }

    /// End every session and record any cleanup failure.
    pub fn shutdown(&self) {
        let ids = {
            let mut inner = self.inner();
            inner.stopping = true;
            inner
                .sessions
                .iter()
                .filter(|(_, entry)| {
                    entry.view.state.is_live() || entry.view.state == SessionState::Stopping
                })
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>()
        };
        self.shared.wake.notify_all();
        // End all admitted sessions concurrently: one unresponsive muxer
        // must not multiply the TERM grace by the number of films.
        std::thread::scope(|scope| {
            for id in ids {
                scope.spawn(move || {
                    self.stop(&id, "shutdown");
                });
            }
        });
        if let Some(reaper) = lock(&self.shared.reaper).take() {
            let _ = reaper.join();
        }
    }
}

fn spawn_process(argv: &[String], kept: Arc<Mutex<Vec<u8>>>) -> Result<Process, MediaError> {
    let failed = |error: std::io::Error| {
        MediaError::session("SESSION_START_FAILED", error.to_string(), Some(500))
    };
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    filter_environment(&mut command);
    let mut child = command.spawn().map_err(failed)?;
    let pid = child.id();
    let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        terminate_group(&mut child, Duration::ZERO).map_err(cleanup_error)?;
        return Err(MediaError::session(
            "SESSION_START_FAILED",
            "the child pipes were not opened",
            Some(500),
        ));
    };
    if let Err(error) = nonblocking(&stdout).and_then(|_| nonblocking(&stderr)) {
        terminate_group(&mut child, Duration::ZERO).map_err(cleanup_error)?;
        return Err(failed(error));
    }
    let stopping = Arc::new(AtomicBool::new(false));
    let thread_stopping = Arc::clone(&stopping);
    let spawned = std::thread::Builder::new()
        .name(format!("media-session-stderr-{pid}"))
        .spawn(move || {
            let mut block = [0u8; 8192];
            while !thread_stopping.load(Ordering::Acquire) {
                match stderr.read(&mut block) {
                    Ok(0) => return,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => return,
                    Ok(read) => {
                        let mut kept = lock(&kept);
                        let room = MAX_STDERR_BYTES.saturating_sub(kept.len());
                        kept.extend_from_slice(&block[..read.min(room)]);
                    }
                }
            }
        });
    let stderr_thread = match spawned {
        Ok(thread) => thread,
        Err(error) => {
            terminate_group(&mut child, Duration::ZERO).map_err(cleanup_error)?;
            return Err(failed(error));
        }
    };
    Ok(Process {
        child: Arc::new(Mutex::new(child)),
        stdout: Arc::new(Mutex::new(stdout)),
        pid,
        started: Instant::now(),
        produced: Arc::default(),
        stopping,
        stderr_thread: Mutex::new(Some(stderr_thread)),
    })
}

fn cleanup_error(error: std::io::Error) -> MediaError {
    MediaError::session(
        "SESSION_CLEANUP_FAILED",
        format!("child process-group cleanup could not be verified: {error}"),
        Some(500),
    )
}

fn failed_stop(session_id: &str, error: &MediaError) -> Value {
    let mut response = error.as_json();
    response["stopped"] = json!(false);
    response["sessionId"] = json!(session_id);
    response["state"] = json!("failed");
    response
}

/// SIGTERM the process group, then SIGKILL, then wait. Report failure if
/// cleanup could not be verified, not a successful stop with no exit code.
fn terminate(process: &Process) -> Result<Option<i32>, MediaError> {
    process.stopping.store(true, Ordering::Release);
    let status = terminate_group(
        &mut lock(&process.child),
        Duration::from_secs_f64(TERMINATE_GRACE_SECONDS),
    );
    let joined = lock(&process.stderr_thread)
        .take()
        .map_or(Ok(()), |thread| thread.join());
    let status = status.map_err(cleanup_error)?;
    joined.map_err(|_| cleanup_error(std::io::Error::other("stderr reader panicked")))?;
    use std::os::unix::process::ExitStatusExt;
    Ok(status
        .code()
        .or_else(|| status.signal().map(|signal| -signal)))
}

/// What one bounded wait for a session's output found.
#[derive(Debug, PartialEq, Eq)]
enum Readiness {
    /// Data is there (perhaps with the writer gone): read it.
    Readable,
    /// Nothing within the wait, or a signal: check the deadline and the stop
    /// flag, then wait again.
    Idle,
    /// The writer is gone and no data was signalled: what is left is read,
    /// and the next empty read ends the stream.
    HungUp,
    /// The descriptor cannot be waited on: the stream ends.
    Broken(String),
}

/// `poll(POLLIN)` on `descriptor` for `wait` (1 to 20 ms), its answer kept.
fn wait_readable(descriptor: std::os::fd::RawFd, wait: Duration) -> Readiness {
    let mut ready = libc::pollfd {
        fd: descriptor,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = wait.as_millis().clamp(1, 20) as libc::c_int;
    // SAFETY: one pollfd, valid for the call.
    let answer = unsafe { libc::poll(&mut ready, 1, millis) };
    if answer < 0 {
        let error = std::io::Error::last_os_error();
        return if error.kind() == std::io::ErrorKind::Interrupted {
            Readiness::Idle
        } else {
            Readiness::Broken(format!("poll: {error}"))
        };
    }
    if answer == 0 {
        return Readiness::Idle;
    }
    if ready.revents & libc::POLLNVAL != 0 {
        return Readiness::Broken("POLLNVAL".into());
    }
    if ready.revents & libc::POLLIN != 0 {
        return Readiness::Readable;
    }
    if ready.revents & libc::POLLHUP != 0 {
        return Readiness::HungUp;
    }
    Readiness::Broken(format!("revents {:#x}", ready.revents))
}

/// One reader of a transformed session: counted while it exists.
struct SessionReader {
    cancel: crate::cancel::Cancel,
    manager: SessionManager,
    session_id: String,
    stdout: Arc<Mutex<ChildStdout>>,
    produced: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    /// The first block, read while the deadline was kept: given first.
    pending: Option<Vec<u8>>,
}

impl SessionReader {
    /// The child's first block, waited for until `deadline` and no longer:
    /// `Ok(None)` when it ended without writing, `Err` when the deadline
    /// passed. The pipe is nonblocking and every retry checks the deadline.
    fn first_by(&self, deadline: Instant) -> Result<Option<Vec<u8>>, ()> {
        self.read_until(Some(deadline))
    }

    fn read_until(&self, deadline: Option<Instant>) -> Result<Option<Vec<u8>>, ()> {
        let mut block = vec![0; READ_CHUNK_BYTES];
        // Valid for as long as `self.stdout` is held, which `self` does.
        let descriptor = std::os::fd::AsRawFd::as_raw_fd(&*lock(&self.stdout));
        let mut hung_up = false;
        let read = loop {
            if self.stopping.load(Ordering::Acquire) || self.cancel.stopped() {
                return Ok(None);
            }
            if deadline.is_some_and(|at| Instant::now() >= at) {
                return Err(());
            }
            // A competing reader consuming readiness cannot extend this wait.
            let result = lock(&self.stdout).read(&mut block);
            match result {
                Ok(read) => break read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if hung_up {
                        // The writer is gone and nothing is left to read.
                        return Ok(None);
                    }
                    let wait = deadline.map_or(Duration::from_millis(20), |at| {
                        at.saturating_duration_since(Instant::now())
                            .min(Duration::from_millis(20))
                    });
                    // Woken by the child's next write, not after a fixed
                    // sleep: a sleep per empty pipe capped a session at one
                    // pipe buffer per 20 ms (about 3 MB/s, below a 4K
                    // remux). The bound keeps the stop flag and the
                    // deadline checked.
                    match wait_readable(descriptor, wait) {
                        Readiness::Readable | Readiness::Idle => {}
                        Readiness::HungUp => hung_up = true,
                        Readiness::Broken(why) => {
                            log::warning(
                                LOGGER,
                                &format!(
                                    "media session {} output cannot be waited on ({why}); ending it",
                                    self.session_id
                                ),
                            );
                            return Ok(None);
                        }
                    }
                }
                Err(_) => return Ok(None),
            }
        };
        if read == 0 {
            return Ok(None);
        }
        block.truncate(read);
        self.produced.store(true, Ordering::SeqCst);
        self.manager.touch(&self.session_id, true);
        Ok(Some(block))
    }
}

impl Chunks for SessionReader {
    fn next_chunk(&mut self) -> Option<Vec<u8>> {
        if self.stopping.load(Ordering::Acquire) || self.cancel.stopped() {
            return None;
        }
        if let Some(first) = self.pending.take() {
            return Some(first);
        }
        self.read_until(None).ok().flatten()
    }
}

impl Drop for SessionReader {
    fn drop(&mut self) {
        self.manager.detach(&self.session_id);
        if self.cancel.stopped() {
            self.manager
                .detach_cancelled(&self.session_id, &self.stopping);
        }
    }
}

/// One reader of a direct session: counted while open, let go once.
struct CountedStream {
    manager: SessionManager,
    session_id: String,
    chunks: Option<Box<dyn Chunks>>,
}

impl Chunks for CountedStream {
    fn next_chunk(&mut self) -> Option<Vec<u8>> {
        let block = self.chunks.as_mut()?.next_chunk();
        match block {
            Some(block) => {
                self.manager.touch(&self.session_id, false);
                Some(block)
            }
            None => {
                self.chunks = None;
                None
            }
        }
    }
}

impl Drop for CountedStream {
    fn drop(&mut self) {
        self.chunks = None;
        self.manager.detach(&self.session_id);
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[test]
    fn a_wait_on_the_output_says_what_it_found_and_never_spins() {
        let mut ends = [0; 2];
        // SAFETY: two ints for pipe2 to fill.
        assert_eq!(
            unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) },
            0
        );
        let (read_end, write_end) = (ends[0], ends[1]);
        // Empty, writer open: idle, and only after waiting.
        let started = Instant::now();
        assert_eq!(
            wait_readable(read_end, Duration::from_millis(20)),
            Readiness::Idle
        );
        assert!(started.elapsed() >= Duration::from_millis(15));
        // Data.
        // SAFETY: one byte from a valid buffer to an open pipe.
        assert_eq!(
            unsafe { libc::write(write_end, b"x".as_ptr().cast(), 1) },
            1
        );
        assert_eq!(
            wait_readable(read_end, Duration::from_millis(20)),
            Readiness::Readable
        );
        // Data left after the writer is gone: still readable.
        // SAFETY: closing the write end this test owns.
        unsafe { libc::close(write_end) };
        assert_eq!(
            wait_readable(read_end, Duration::from_millis(20)),
            Readiness::Readable
        );
        let mut byte = [0u8; 1];
        // SAFETY: one byte into a valid buffer.
        assert_eq!(
            unsafe { libc::read(read_end, byte.as_mut_ptr().cast(), 1) },
            1
        );
        // Drained, writer gone: hung up, at once.
        let started = Instant::now();
        assert_eq!(
            wait_readable(read_end, Duration::from_millis(20)),
            Readiness::HungUp
        );
        assert!(started.elapsed() < Duration::from_millis(15));
        // SAFETY: closing the read end this test owns.
        unsafe { libc::close(read_end) };
        // A descriptor that is not open: broken, not idle.
        assert!(matches!(
            wait_readable(read_end, Duration::from_millis(20)),
            Readiness::Broken(why) if why == "POLLNVAL"
        ));
    }
    use crate::inspector::HdrFormat;
    use crate::policy::{AudioAction, AudioDecision, VideoDecision, VideoVerdict};

    fn direct() -> PlaybackDecision {
        PlaybackDecision {
            mode: PlaybackMode::Direct,
            profile_name: "test".into(),
            video: VideoDecision {
                verdict: VideoVerdict::Direct,
                hdr: HdrFormat::Sdr,
                track: None,
                reasons: Vec::new(),
                prefer_alternative: false,
            },
            audio: AudioDecision {
                action: AudioAction::None,
                track: None,
                reasons: Vec::new(),
                target_codec: None,
                target_channels: None,
                target_bitrate: None,
                target_sample_rate: None,
            },
            reasons: Vec::new(),
            source_url: "https://example.org/video".into(),
            needs_session: false,
        }
    }

    fn manager() -> SessionManager {
        SessionManager::new(SessionManagerConfig {
            source_policy: SourcePolicy {
                resolve_names: false,
                ..SourcePolicy::default()
            },
            ..SessionManagerConfig::default()
        })
    }

    #[test]
    fn original_creator_cannot_end_a_reused_session() {
        let manager = manager();
        let decision = direct();
        let original = manager
            .create(&decision.source_url, &decision, None, None, Some("old"))
            .unwrap();
        let reused = manager
            .create(&decision.source_url, &decision, None, None, Some("new"))
            .unwrap();
        assert_eq!(original.session_id, reused.session_id);
        manager.cancel_unclaimed_creation(&original.session_id);
        let live = manager.get(&original.session_id).unwrap();
        assert_eq!(live.state, SessionState::Running);
        assert_eq!(live.owner.as_deref(), Some("new"));
        manager.shutdown();
    }

    #[test]
    fn terminal_publication_waits_for_context_cleanup_without_table_lock() {
        let manager = manager();
        let decision = direct();
        let session = manager
            .create(&decision.source_url, &decision, None, None, None)
            .unwrap();
        let weak = Arc::downgrade(&manager.shared);
        let (entered, observed) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let released = Mutex::new(released);
        manager.on_end(move |id| {
            let manager = SessionManager {
                shared: weak.upgrade().unwrap(),
            };
            entered.send(manager.get(id).unwrap().state).unwrap();
            lock(&released)
                .recv_timeout(Duration::from_secs(3))
                .unwrap();
        });
        let stopping = manager.clone();
        let id = session.session_id.clone();
        let thread = std::thread::spawn(move || stopping.stop(&id, "requested"));
        assert_eq!(
            observed.recv_timeout(Duration::from_secs(2)).unwrap(),
            SessionState::Stopping
        );
        assert_eq!(
            manager.get(&session.session_id).unwrap().state,
            SessionState::Stopping
        );
        release.send(()).unwrap();
        assert_eq!(thread.join().unwrap()["stopped"], true);
        assert_eq!(
            manager.get(&session.session_id).unwrap().state,
            SessionState::Stopped
        );
        manager.shutdown();
    }

    #[test]
    fn cancelled_attach_reaps_child_published_before_reader_registration() {
        use crate::cancel::Cancel;
        use crate::inspector::{ProbeResult, build_media_info};
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("mbmw-attach-{}", session_id()));
        std::fs::create_dir(&dir).unwrap();
        let marker = dir.join("pid");
        let binary = dir.join("ffmpeg");
        std::fs::write(
            &binary,
            format!(
                "#!/bin/sh\necho $$ > '{}'\nexec sleep 60\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let armed = Arc::new(AtomicBool::new(false));
        let token = Cancel::default();
        let caller = std::thread::current().id();
        let clock = {
            let armed = Arc::clone(&armed);
            let token = token.clone();
            let marker = marker.clone();
            Arc::new(move || {
                if std::thread::current().id() == caller && armed.swap(false, Ordering::AcqRel) {
                    let began = Instant::now();
                    while !std::fs::read_to_string(&marker)
                        .is_ok_and(|s| s.trim().parse::<u32>().is_ok())
                        && began.elapsed() < Duration::from_secs(2)
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    // start() calls this clock after spawning and publishing
                    // the process, before attach can register its reader.
                    token.stop();
                }
                monotonic()
            })
        };
        let manager = SessionManager::new(SessionManagerConfig {
            source_policy: SourcePolicy {
                resolve_names: false,
                ..SourcePolicy::default()
            },
            ffmpeg: FFmpegConfig {
                binary: binary.to_string_lossy().into_owned(),
                ..FFmpegConfig::default()
            },
            clock,
            ..SessionManagerConfig::default()
        });
        let mut decision = direct();
        decision.mode = PlaybackMode::Remux;
        decision.needs_session = true;
        let stream = json!({"codec_type": "video", "codec_name": "h264", "index": 0});
        let info = build_media_info(
            &decision.source_url,
            &ProbeResult {
                streams: vec![stream.as_object().unwrap().clone()],
                ..ProbeResult::default()
            },
        );
        decision.video.track = info.primary_video().cloned();
        let session = manager
            .create(&decision.source_url, &decision, None, None, Some("owner"))
            .unwrap();
        armed.store(true, Ordering::Release);
        let result = token.scope(|| manager.attach(&session.session_id));
        let snapshot = manager.get(&session.session_id).unwrap();
        let pid: u32 = std::fs::read_to_string(marker)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let reaped = !std::path::Path::new(&format!("/proc/{pid}")).exists();
        manager.shutdown();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(matches!(result, Err(error) if error.code == "WORKER_STOPPING"));
        assert!(reaped);
        assert_eq!(snapshot.state, SessionState::Created);
        assert_eq!(snapshot.clients, 0);
        assert!(snapshot.pid.is_none());
        assert_eq!(snapshot.owner.as_deref(), Some("owner"));
    }

    #[test]
    fn unverified_cleanup_is_a_failed_terminal_record_and_stop_result() {
        let manager = manager();
        let decision = direct();
        let session = manager
            .create(&decision.source_url, &decision, None, None, None)
            .unwrap();
        let id = &session.session_id;
        let (process, grant) = take_for_end(&mut manager.inner(), id, "requested");
        let failure = cleanup_error(std::io::Error::from_raw_os_error(libc::EPERM));
        let result = manager.finish_end(
            id,
            "requested",
            SessionState::Stopped,
            process,
            grant,
            Some(failure),
        );
        assert_eq!(result["stopped"], false);
        assert_eq!(result["error"]["code"], "SESSION_CLEANUP_FAILED");
        assert_eq!(manager.get(id).unwrap().state, SessionState::Failed);
        assert_eq!(manager.stop(id, "again"), result);
        assert!(manager.has_cleanup_failure());

        // A normally stopped session remains eligible for TTL pruning.
        let normal = manager
            .create(&decision.source_url, &decision, None, None, None)
            .unwrap();
        assert_ne!(normal.session_id, *id);
        assert_eq!(
            manager.stop(&normal.session_id, "requested")["stopped"],
            true
        );
        let expired_at = manager.now() - 301.0;
        {
            let mut inner = manager.inner();
            for session_id in [id, &normal.session_id] {
                let entry = inner.sessions.get_mut(session_id).unwrap();
                entry.view.stopped_at = Some(expired_at);
            }
        }
        manager.forget_stopped(300.0);
        assert!(manager.get(&normal.session_id).is_err());
        assert_eq!(manager.get(id).unwrap().state, SessionState::Failed);
        assert_eq!(manager.stop(id, "after TTL"), result);
        assert!(manager.has_cleanup_failure());
        manager.shutdown();
    }
}
