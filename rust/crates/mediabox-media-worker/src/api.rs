//! The worker's HTTP surface under `/media` (`media/api.py`).
//!
//! The dispatcher is the reference's, branch for branch, so a request is
//! answered by the same rule in the same order: ownership of the path, the
//! method, the JSON body of a POST, then the route.
//!
//! The subtitle routes (`/media/subtitles/...`) are the subtitle service's
//! (`subtitles::service`): a session is registered with it when it is made
//! and forgotten when it is stopped or deleted, and its syncs stop with the
//! worker.

use crate::body::Chunks;
use crate::cancel::Cancel;
use crate::config::MediaCoreConfig;
use crate::error::MediaError;
use crate::inspector::MediaInfo;
use crate::library::Library;
use crate::log;
use crate::policy::{
    CapabilityProfile, PlaybackDecision, PlayerAudio, PreviewDecision, decide, decide_preview,
    for_a_player_that_does_its_own_audio, get_profile, rank_sources,
};
use crate::proxy::gateway::SourceGateway;
use crate::proxy::relay::{Relay, Relayed};
use crate::proxy::{MediaSession, SessionManager, SessionManagerConfig, SessionMode, SessionState};
use crate::py;
use crate::security::{LocalPaths, SourcePolicy, validate_source_url};
use crate::stremio::adapter::Timings;
use crate::stremio::{HeadlessStremio, ResolvedStream, StremioConfig};
use crate::subtitles::opensubtitles::OpenSubtitlesCom;
use crate::subtitles::runner::Engine;
use crate::subtitles::service::{ServiceConfig, SubtitleService};
use serde_json::{Map, Value, json};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub const MOUNT: &str = "/media";
pub const MAX_BODY_BYTES: usize = 256 * 1024;

pub(crate) fn route_segments(path: &str) -> Option<Vec<String>> {
    let relative = path.strip_prefix(MOUNT)?;
    if !relative.is_empty() && !relative.starts_with('/') {
        return None;
    }
    Some(
        relative
            .split('/')
            .filter(|part| !part.is_empty())
            .map(py::unquote)
            .collect(),
    )
}

/// Sources ranked in one request; each costs a probe.
pub const MAX_RANK_SOURCES: usize = 12;

/// How long the body of a relayed source may go quiet before it is resumed.
pub const RELAY_READ_TIMEOUT_SECONDS: f64 = 30.0;

const LOGGER: &str = "media.api";

/// Reads whose answer belongs to the signed-in account: its addons, catalogues,
/// library, titles and sources. One that began before a sign-in or sign-out is
/// not answered with what it gathered.
const ACCOUNT_READS: &[&str] = &[
    "home", "library", "search", "discover", "suggest", "catalog", "meta", "state", "streams",
    "content",
];

/// Whether a GET is one of the account's reads: `ACCOUNT_READS`, and the
/// subtitle routes but a session's own file and sync job (which are the
/// session's, whatever account is signed in).
fn account_read(parts: &[&str]) -> bool {
    match parts {
        ["subtitles", "file" | "sync", ..] => false,
        ["subtitles", ..] => true,
        [head, ..] => ACCOUNT_READS.contains(head),
        [] => false,
    }
}

/// One answer: a whole body, or a stream produced while it is sent.
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub stream: Option<Box<dyn Chunks>>,
}

impl std::fmt::Debug for Response {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Response")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .field("body", &String::from_utf8_lossy(&self.body))
            .field("stream", &self.stream.is_some())
            .finish()
    }
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

fn session_stop_response(stopped: &Value) -> Response {
    let status = if stopped.get("error").is_some() {
        500
    } else {
        200
    };
    json_response(status, stopped)
}

/// JSON response with the worker's stable media API headers.
pub fn json_response(status: u16, payload: &Value) -> Response {
    let body = serde_json::to_vec(payload).expect("a JSON value always serializes");
    Response {
        status,
        headers: vec![
            (
                "Content-Type".into(),
                "application/json; charset=utf-8".into(),
            ),
            ("Content-Length".into(), body.len().to_string()),
            ("X-Content-Type-Options".into(), "nosniff".into()),
            ("Cache-Control".into(), "no-store".into()),
        ],
        body,
        stream: None,
    }
}

/// The media type of a kept subtitle, by its extension (`_SUBTITLE_TYPES`).
fn subtitle_type(extension: &str) -> &'static str {
    match extension {
        "srt" => "application/x-subrip",
        "vtt" => "text/vtt",
        "ass" | "ssa" => "text/x-ssa",
        _ => "text/plain",
    }
}

/// How a source is opened for its bytes (`relay` in the reference): the
/// source, the player's Range. A test hands in its own.
pub type RelayFn = Arc<dyn Fn(&str, Option<&str>) -> Result<Relayed, MediaError> + Send + Sync>;
/// How a validated source is probed (`inspect` in the reference).
pub type InspectFn = Arc<dyn Fn(&str) -> Result<MediaInfo, MediaError> + Send + Sync>;

pub struct MediaCore {
    pub config: MediaCoreConfig,
    pub profile: CapabilityProfile,
    pub library: Library,
    pub stremio: Arc<HeadlessStremio>,
    pub source_policy: SourcePolicy,
    pub sessions: SessionManager,
    /// How ffprobe and ffmpeg read a source: never the source URL itself.
    pub gateway: Arc<SourceGateway>,
    pub relay: RelayFn,
    pub inspector: InspectFn,
    pub subtitles: Arc<SubtitleService>,
    probes: ProbeGate,
    stopping: Arc<AtomicBool>,
    cancellation: Cancel,
    shutdown_done: std::sync::Mutex<bool>,
}

/// Who a probe is for. The interface asks for plans in the background while
/// someone moves through a film's sources, and never takes one back; a film
/// being opened must not wait behind those, let alone be refused by them.
#[derive(Clone, Copy)]
enum ProbeFor {
    Plan = 0,
    Play = 1,
}

/// How many probes run at once, each two ffprobe children: two for plans and
/// inspections, one more kept for opening a film. A probe beyond that waits
/// for a place -- the Python worker never refused one -- and stops waiting
/// when the request is cancelled or the worker shuts down.
struct ProbeGate {
    running: std::sync::Mutex<[usize; 2]>,
    freed: std::sync::Condvar,
}

const PROBE_PLACES: [usize; 2] = [2, 1];

struct ProbePlace<'a> {
    gate: &'a ProbeGate,
    lane: usize,
}

impl ProbeGate {
    fn new() -> Self {
        Self {
            running: std::sync::Mutex::new([0; 2]),
            freed: std::sync::Condvar::new(),
        }
    }

    fn enter(&self, probe: ProbeFor, stopped: impl Fn() -> bool) -> Option<ProbePlace<'_>> {
        let lane = probe as usize;
        let mut running = self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if stopped() {
                return None;
            }
            if running[lane] < PROBE_PLACES[lane] {
                running[lane] += 1;
                return Some(ProbePlace { gate: self, lane });
            }
            running = self
                .freed
                .wait_timeout(running, std::time::Duration::from_millis(100))
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

impl Drop for ProbePlace<'_> {
    fn drop(&mut self) {
        let mut running = self
            .gate
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        running[self.lane] -= 1;
        self.gate.freed.notify_all();
    }
}

fn caller_gave_up() -> MediaError {
    MediaError::session(
        "CALLER_GAVE_UP",
        "the caller stopped waiting before the session was made",
        Some(504),
    )
}

/// Margin a probe's grant outlives its two ffprobe passes by.
const PROBE_GRANT_MARGIN_SECONDS: f64 = 15.0;

/// One inspection through the gateway: ffprobe is given a loopback address
/// that answers for this probe only, and the address is revoked when the
/// probe returns, whatever it returned. What the answer says of its input
/// (its source, its warnings, an error's text) names the source, never the
/// address.
pub fn inspect_through(
    gateway: &Arc<SourceGateway>,
    url: &str,
    ffprobe: &crate::inspector::FFprobeConfig,
) -> Result<MediaInfo, MediaError> {
    inspect_through_cancellable(gateway, url, ffprobe, &|| false)
}

fn inspect_through_cancellable(
    gateway: &Arc<SourceGateway>,
    url: &str,
    ffprobe: &crate::inspector::FFprobeConfig,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<MediaInfo, MediaError> {
    if cancelled() {
        return Err(MediaError::shutting_down());
    }
    let ttl = std::time::Duration::from_secs_f64(
        // The headers and the frames, and the container's own colours.
        ffprobe.timeout_seconds.max(0.0) * if ffprobe.container_colours { 3.0 } else { 2.0 }
            + PROBE_GRANT_MARGIN_SECONDS,
    );
    let grant = gateway.register(url, Some(ttl))?;
    match crate::inspector::inspect_cancellable(grant.url(), ffprobe, cancelled) {
        Ok(mut info) => {
            info.source_url = url.to_string();
            for warning in &mut info.warnings {
                *warning = grant.scrub(warning);
            }
            Ok(info)
        }
        Err(mut error) => {
            error.message = grant.scrub(&error.message);
            if let Some(details) = error.details.take() {
                let text = grant.scrub(&details.to_string());
                error.details = serde_json::from_str(&text).ok().map(Box::new);
            }
            Err(error)
        }
    }
}

impl MediaCore {
    /// An unknown capability profile name is an error, as `get_profile`'s
    /// `KeyError` was.
    pub fn new(mut config: MediaCoreConfig) -> Result<Self, String> {
        let profile = get_profile(config.capability_profile.as_deref()).ok_or_else(|| {
            format!(
                "unknown capability profile: {}",
                config.capability_profile.as_deref().unwrap_or("")
            )
        })?;
        if profile.name != crate::policy::DEFAULT_PROFILE_NAME {
            config.ffprobe.container_colours = true;
        }
        let library = Library::new(config.library_path.as_deref());
        let source_policy = SourcePolicy {
            // The streaming server is local for its media paths only.
            allowed_local_origins: [(
                config
                    .streaming_server_url
                    .trim_end_matches('/')
                    .to_string(),
                LocalPaths::StreamingMedia,
            )]
            .into_iter()
            .collect(),
            allowed_file_prefixes: config.allowed_file_prefixes.clone(),
            ..SourcePolicy::default()
        };
        let stremio = Arc::new(HeadlessStremio::new(&StremioConfig {
            streaming_server_url: config.streaming_server_url.clone(),
            api_url: config.stremio_api_url.clone(),
            session_path: config.session_state_path.clone(),
            timeout_seconds: 15.0,
            source_policy: source_policy.clone(),
        }));
        let relay = Arc::new(Relay::new(source_policy.clone()));
        let gateway = SourceGateway::start(Arc::clone(&relay), RELAY_READ_TIMEOUT_SECONDS)
            .map_err(|error| format!("the source gateway could not start: {}", error.message))?;
        let sessions = SessionManager::new(SessionManagerConfig {
            source_policy: source_policy.clone(),
            ffmpeg: config.ffmpeg.clone(),
            idle_timeout_seconds: config.idle_timeout_seconds,
            base_url: config.base_url.clone(),
            gateway: Some(Arc::clone(&gateway)),
            ..SessionManagerConfig::default()
        });
        let engine = match &config.subtitle_engine {
            Some(program) => Engine {
                program: program.clone(),
            },
            None => Engine::current()
                .map_err(|error| format!("the subtitle engine cannot be found: {error}"))?,
        };
        let alive_sessions = sessions.clone();
        let subtitles = SubtitleService::new(
            ServiceConfig {
                root: config.subtitle_cache_dir.clone(),
                base_url: if config.loopback_base_url.is_empty() {
                    config.base_url.clone()
                } else {
                    config.loopback_base_url.clone()
                },
                streaming_server_url: config.streaming_server_url.clone(),
                ffmpeg: config.ffmpeg.binary.clone(),
                max_bytes: config.subtitle_sync_max_bytes,
                policy: source_policy.clone(),
                gateway: Some(Arc::clone(&gateway)),
                engine,
                opensubtitles: Some(Arc::new(OpenSubtitlesCom::networked(
                    config.opensubtitles.clone().unwrap_or_default(),
                    config.subtitle_cache_dir.as_deref().map(Path::new),
                ))),
            },
            Some(Arc::clone(&stremio)),
            Arc::new(move |session_id| {
                alive_sessions.get(session_id).is_ok_and(|session| {
                    matches!(session.state, SessionState::Created | SessionState::Running)
                })
            }),
        )
        .map_err(|error| format!("the subtitle cache cannot be used: {error}"))?;
        let subtitles = Arc::new(subtitles);
        let weak_subtitles = Arc::downgrade(&subtitles);
        sessions.on_end(move |id| {
            if let Some(subtitles) = weak_subtitles.upgrade() {
                subtitles.forget(id);
            }
        });
        let ffprobe = config.ffprobe.clone();
        let probes = Arc::clone(&gateway);
        let stopping = Arc::new(AtomicBool::new(false));
        let probe_stopping = Arc::clone(&stopping);
        Ok(Self {
            config,
            profile,
            library,
            stremio,
            source_policy,
            sessions,
            gateway,
            relay: Arc::new(move |url, range| relay.relay(url, range, RELAY_READ_TIMEOUT_SECONDS)),
            inspector: Arc::new(move |url| {
                inspect_through_cancellable(&probes, url, &ffprobe, &|| {
                    probe_stopping.load(Ordering::Acquire) || Cancel::current().stopped()
                })
            }),
            subtitles,
            probes: ProbeGate::new(),
            stopping,
            cancellation: Cancel::default(),
            shutdown_done: std::sync::Mutex::new(false),
        })
    }

    /// A provider built like [`Self::new`]'s, with the adapter's waits
    /// replaced; for tests that need a faster adapter.
    pub fn stremio_timings(&self) -> Timings {
        self.stremio.timings
    }

    pub fn owns(&self, path: &str) -> bool {
        path == MOUNT || path.starts_with(&format!("{MOUNT}/"))
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    pub(crate) fn request_cancel(&self) -> Cancel {
        self.cancellation.child()
    }

    pub(crate) fn wait_for_background(&self) {
        self.cancellation.wait_for_tasks();
    }

    pub(crate) fn begin_shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
        self.cancellation.stop();
    }

    pub fn shutdown(&self) {
        self.begin_shutdown();
        let mut done = self.shutdown_done.lock().unwrap_or_else(|e| e.into_inner());
        if *done {
            return;
        }
        // Close session admission before clearing contexts. A creator
        // holding the manager lock either publishes before this or fails.
        self.sessions.shutdown();
        self.subtitles.shutdown();
        self.gateway.shutdown();
        self.subtitles.join_jobs();
        self.cancellation.wait_for_tasks();
        *done = true;
    }

    pub fn inspect_url(&self, url: &str) -> Result<MediaInfo, MediaError> {
        self.inspect_for(url, ProbeFor::Plan, None)
    }

    /// `answer_by`: the caller's deadline, seconds since the epoch. Past it,
    /// no probe is started and none is waited for: its answer would go to
    /// nobody and hold up the openings behind it.
    fn inspect_for(
        &self,
        url: &str,
        probe: ProbeFor,
        answer_by: Option<f64>,
    ) -> Result<MediaInfo, MediaError> {
        let current = Cancel::current();
        if current.root_id() != self.cancellation.root_id() {
            return self
                .cancellation
                .linked(&current)
                .scope(|| self.inspect_for(url, probe, answer_by));
        }
        let _probe = current.track().map_err(|_| MediaError::shutting_down())?;
        validate_source_url(url, &self.source_policy)?;
        if current.stopped() {
            return Err(MediaError::shutting_down());
        }
        let late = || answer_by.is_some_and(|by| crate::body::wall() > by);
        let Some(_place) = self.probes.enter(probe, || {
            current.stopped() || self.stopping.load(Ordering::Acquire) || late()
        }) else {
            return Err(if late() {
                caller_gave_up()
            } else {
                MediaError::shutting_down()
            });
        };
        match answer_by {
            // The probe itself stops at the caller's deadline: the inspector
            // asks `Cancel::current()`, which is this.
            Some(by) => current
                .until(by)
                .scope(|| (self.inspector)(url))
                .map_err(|error| if late() { caller_gave_up() } else { error }),
            None => (self.inspector)(url),
        }
    }

    /// Everything the appliance knows about one source, in one answer.
    pub fn plan(
        &self,
        url: &str,
        preferred_language: Option<&str>,
        player: &Map<String, Value>,
    ) -> Result<Value, MediaError> {
        let info = self.inspect_url(url)?;
        let profile = self.profile_for(player)?;
        let decision = decide(&info, &profile, preferred_language);
        let preview = decide_preview(&info, &self.profile);
        Ok(json!({
            "media": info.as_json(),
            "playback": decision.as_json(),
            "preview": preview.as_json(),
        }))
    }

    /// The profile, as the asking player runs the sound: what it passes
    /// through, and from how many channels it encodes AC-3 itself.
    fn profile_for(&self, body: &Map<String, Value>) -> Result<CapabilityProfile, MediaError> {
        let profile = match body.get("display").and_then(|display| display.get("hdrFormats")).and_then(Value::as_array) {
            Some(formats) => {
                let formats: Vec<&str> = formats.iter().filter_map(Value::as_str).collect();
                crate::policy::with_display(self.profile.clone(), &formats)
            }
            None => self.profile.clone(),
        };
        let passthrough = match body.get("passthrough") {
            None | Some(Value::Null) => return Ok(profile),
            Some(Value::Array(items)) if items.iter().all(Value::is_string) => items,
            Some(_) => {
                return Err(MediaError::invalid_request(
                    "passthrough must be a list of codec names",
                ));
            }
        };
        let player = match body.get("ac3Encode") {
            None | Some(Value::Null) => PlayerAudio {
                encode_min_channels: None,
                encode_kbps: None,
            },
            Some(encode) => {
                let (minimum, kbps) = match encode {
                    Value::Object(encode) => (encode.get("minChannels"), encode.get("kbps")),
                    _ => (None, None),
                };
                let minimum = minimum
                    .and_then(Value::as_i64)
                    .filter(|_| minimum.is_some_and(|m| m.is_i64() || m.is_u64()))
                    .filter(|m| (2..=6).contains(m))
                    .ok_or_else(|| {
                        MediaError::invalid_request("ac3Encode.minChannels must be 2 to 6")
                    })?;
                let kbps = match kbps {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(
                        value
                            .as_i64()
                            .filter(|_| value.is_i64() || value.is_u64())
                            .filter(|k| (32..=640).contains(k))
                            .ok_or_else(|| {
                                MediaError::invalid_request("ac3Encode.kbps must be 32 to 640")
                            })?,
                    ),
                };
                PlayerAudio {
                    encode_min_channels: Some(minimum),
                    encode_kbps: kbps,
                }
            }
        };
        // mpv's `dts-hd` is the same track as ffprobe's `dts`, sent whole.
        let codecs = passthrough
            .iter()
            .filter_map(Value::as_str)
            .map(|codec| if codec == "dts-hd" { "dts" } else { codec }.to_string())
            .collect();
        // A player that sends its sound setting is the appliance's own,
        // which decodes in software what the hardware does not.
        let mut profile = crate::policy::for_the_appliance_player(profile);
        profile.audio.passthrough_codecs = codecs;
        profile.audio.player = Some(player);
        Ok(profile)
    }

    /// One request without a query string or headers.
    pub fn handle(&self, method: &str, path: &str, body: Option<&[u8]>) -> Response {
        self.handle_request(method, path, "", body, &[])
    }

    /// One request: `path` and `query` as `urlsplit` gives them, `body` only
    /// when the request carried one, `headers` with lower-cased names.
    pub fn handle_request(
        &self,
        method: &str,
        path: &str,
        query: &str,
        body: Option<&[u8]>,
        headers: &[(String, String)],
    ) -> Response {
        let current = Cancel::current();
        if current.root_id() != self.cancellation.root_id() {
            // Direct in-process consumers share the same worker lifetime
            // as HTTP callers, while retaining any outer cancellation.
            return self
                .cancellation
                .linked(&current)
                .scope(|| self.handle_request(method, path, query, body, headers));
        }
        if self.is_stopping() {
            let error = MediaError::shutting_down();
            return json_response(error.status, &error.as_json());
        }
        let Ok(_request) = current.track() else {
            let error = MediaError::shutting_down();
            return json_response(error.status, &error.as_json());
        };
        match self.route(method, path, query, body, headers) {
            Ok(response) => response,
            Err(error) => {
                if error.code == "INTERNAL_ERROR" {
                    log::error(
                        LOGGER,
                        &format!("Unhandled media-core failure for {method} {path}"),
                    );
                }
                json_response(error.status, &error.as_json())
            }
        }
    }

    fn route(
        &self,
        method: &str,
        path: &str,
        query: &str,
        body: Option<&[u8]>,
        headers: &[(String, String)],
    ) -> Result<Response, MediaError> {
        if !self.owns(path) {
            return Err(MediaError::not_found("not a media-core path"));
        }
        let parts = route_segments(path).expect("owned path");
        let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
        let params = py::parse_qs(query);
        match method {
            "GET" if account_read(&parts) => {
                // What the account sees, read for the account that was signed
                // in when the request began: answered only if it still is.
                // What it gathered is never answered. A read the session
                // changed under while a sign-in or sign-out is still under way
                // is read again, as the account is now (reads during a change
                // take it as it is); one that a finished change crossed is
                // refused, and its caller asks again under the new account.
                for _ in 0..3 {
                    let mark = self.stremio.account_mark();
                    let response = self.get(&parts, &params, headers);
                    match self.stremio.same_account_mark(&mark) {
                        Ok(()) => return response,
                        Err(_) if self.stremio.account_changing() => continue,
                        Err(error) => return Err(error),
                    }
                }
                Err(crate::stremio::adapter::account_changed())
            }
            "GET" => self.get(&parts, &params, headers),
            "POST" => {
                let body = json_body(body)?;
                self.post(&parts, &body)
            }
            "DELETE" => self.delete(&parts),
            _ => Err(MediaError::new(
                "METHOD_NOT_ALLOWED",
                "Method is not allowed on the media core",
                405,
            )),
        }
    }

    fn get(
        &self,
        parts: &[&str],
        params: &Params,
        headers: &[(String, String)],
    ) -> Result<Response, MediaError> {
        let Some(head) = parts.first().copied() else {
            return Ok(json_response(
                200,
                &json!({"mount": MOUNT, "profile": self.profile.name}),
            ));
        };
        let n = parts.len();
        match (head, n) {
            ("status", 1) => Ok(json_response(200, &self.status()?)),
            ("capabilities", 1) => Ok(json_response(200, &self.profile.as_json())),
            ("home", 2) if parts[1] == "catalogs" => {
                // Every type, as the board has them, unless some are asked.
                let types = split_csv(values(params, "type"));
                Ok(json_response(
                    200,
                    &json!({"catalogs": self.stremio.home_catalogs(&types)?}),
                ))
            }
            ("home", 1) => {
                let types = split_csv(values(params, "type"));
                let mut rows: Vec<Value> = self
                    .stremio
                    .home(&types)?
                    .iter()
                    .map(|row| row.as_json())
                    .collect();
                // The appliance's own titles lead: they are certain to play.
                let library = self.library.as_row().map_err(|fault| internal(&fault.0))?;
                if library["items"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
                {
                    rows.insert(0, library);
                }
                Ok(json_response(200, &json!({"rows": rows})))
            }
            ("library", 1) => {
                // Two libraries, kept apart: the appliance's manifest, and
                // the account's library, which may fail without taking the
                // manifest down with it.
                let (stremio, continue_watching) = match self.stremio.library_listing() {
                    Ok(found) => found,
                    Err(error) if error.code == "UPSTREAM_FAILED" => {
                        log::info(
                            LOGGER,
                            &format!("Stremio library unavailable: {}", error.message),
                        );
                        (Vec::new(), Vec::new())
                    }
                    Err(error) => return Err(error),
                };
                let items = self.library.items().map_err(|fault| internal(&fault.0))?;
                Ok(json_response(
                    200,
                    &json!({
                        "configured": self.library.configured(),
                        "items": items.iter().map(|item| item.as_preview()).collect::<Vec<_>>(),
                        "stremio": stremio,
                        "continueWatching": continue_watching,
                    }),
                ))
            }
            ("library", 2) => {
                let item = self
                    .library
                    .get(parts[1])
                    .map_err(|fault| internal(&fault.0))?;
                let Some(item) = item else {
                    return Err(MediaError::not_found("no such library item"));
                };
                Ok(json_response(
                    200,
                    &json!({
                        "meta": item.as_meta(),
                        "streams": item.sources.iter().map(|source| source.as_stream()).collect::<Vec<_>>(),
                        "playable": item.sources.len(),
                    }),
                ))
            }
            ("search", 1) => {
                let Some(query) = one(params, "q") else {
                    return Err(MediaError::invalid_request("q is required"));
                };
                let types = split_csv(values(params, "type"));
                let types = (!types.is_empty()).then_some(types);
                let rows = self.stremio.search(Some(query), types.as_deref())?;
                Ok(json_response(
                    200,
                    &json!({"query": query, "rows": rows.iter().map(|row| row.as_json()).collect::<Vec<_>>()}),
                ))
            }
            ("discover", 1) => Ok(json_response(
                200,
                &json!({"catalogs": self.stremio.discover_catalogs()?}),
            )),
            ("content", 1) => {
                let listing = self.stremio.content_listing()?;
                Ok(json_response(200, &listing))
            }
            ("suggest", 1) => {
                let query = one(params, "q").unwrap_or("");
                Ok(json_response(
                    200,
                    &json!({"query": query, "items": self.stremio.suggest(query)}),
                ))
            }
            ("catalog", 3) => {
                let extra: Vec<(String, String)> = params
                    .iter()
                    .filter(|(key, values)| key != "addon" && key != "limit" && !values.is_empty())
                    .map(|(key, values)| (key.clone(), values[0].clone()))
                    .collect();
                let items = self.stremio.catalog(
                    parts[1],
                    parts[2],
                    one(params, "addon"),
                    &extra,
                    int_param(params, "limit")?,
                )?;
                Ok(json_response(
                    200,
                    &json!({"items": items.iter().map(|item| item.as_json()).collect::<Vec<_>>()}),
                ))
            }
            ("meta", 3) => Ok(json_response(
                200,
                &json!({"meta": self.stremio.meta(parts[1], parts[2])?.as_json()}),
            )),
            ("state", 3) => Ok(json_response(
                200,
                &json!({"state": self.stremio.watch_state(parts[1], parts[2])?}),
            )),
            ("streams", 3) => {
                // The account the column is read under (`playedKey`).
                let account = self.stremio.account_token();
                let listing = self.stremio.stream_query(
                    parts[1],
                    parts[2],
                    one(params, "videoId"),
                    one(params, "query"),
                )?;
                let streams = &listing.streams;
                // stremio-core-web's `lastUsed` and the videos behind its
                // `progress` (`serialize_meta_details`).
                let (keys, last, used_for) =
                    self.stremio
                        .last_used_marks(parts[1], parts[2], one(params, "videoId"), streams);
                let described: Vec<Value> = streams
                    .iter()
                    .enumerate()
                    .map(|(at, stream)| {
                        let mut described = stream.as_json();
                        // Handed back when it is played (`/media/played`).
                        if let Some(key) = keys.get(at).and_then(Option::as_ref) {
                            let mut played = key.as_json();
                            // Whose column it is: played under another
                            // account, it is not kept.
                            played["account"] = json!(account);
                            described["playedKey"] = played;
                        }
                        if last == Some(at) {
                            described["lastUsed"] = Value::Bool(true);
                        }
                        if let Some(videos) = used_for.get(at).filter(|videos| !videos.is_empty()) {
                            described["usedFor"] = json!(videos);
                        }
                        described
                    })
                    .collect();
                Ok(json_response(
                    200,
                    &json!({
                        "streams": described,
                        "playable": streams.iter().filter(|stream| stream.is_playable()).count(),
                        "loading": listing.loading,
                        "addons": listing.addons,
                        "complete": listing.complete,
                        "elapsed": listing.elapsed,
                    }),
                ))
            }
            ("subtitles", 3) if parts[1] == "file" => {
                let (body, extension) = self.subtitles.file(parts[2])?;
                Ok(Response {
                    status: 200,
                    headers: vec![
                        (
                            "Content-Type".into(),
                            format!("{}; charset=utf-8", subtitle_type(&extension)),
                        ),
                        ("Content-Length".into(), body.len().to_string()),
                        ("X-Content-Type-Options".into(), "nosniff".into()),
                        ("Cache-Control".into(), "no-store".into()),
                    ],
                    body,
                    stream: None,
                })
            }
            ("subtitles", 3) if parts[1] == "sync" => {
                Ok(json_response(200, &self.subtitles.job(parts[2])?))
            }
            ("subtitles", 2) if parts[1] == "providers" => Ok(json_response(
                200,
                &json!({"providers": self.subtitles.providers()}),
            )),
            ("subtitles", 2) if parts[1] == "opensubtitles" => {
                Ok(json_response(200, &self.subtitles.opensubtitles_settings()))
            }
            ("subtitles", 3) => {
                let extra: Vec<(String, String)> = params
                    .iter()
                    .filter(|(key, values)| key != "videoId" && !values.is_empty())
                    .map(|(key, values)| (key.clone(), values[0].clone()))
                    .collect();
                let subtitles =
                    self.stremio
                        .subtitles(parts[1], parts[2], one(params, "videoId"), &extra)?;
                Ok(json_response(
                    200,
                    &json!({"subtitles": subtitles.iter().map(|s| s.as_json()).collect::<Vec<_>>()}),
                ))
            }
            ("session", 1) => Ok(json_response(
                200,
                &json!({"sessions": self.sessions.list()}),
            )),
            ("session", 2) => {
                let range = headers
                    .iter()
                    .find(|(name, _)| name == "range")
                    .map(|(_, value)| value.as_str());
                self.serve_session(parts[1], range)
            }
            ("session", 3) if parts[2] == "status" => {
                Ok(json_response(200, &self.sessions.get(parts[1])?.as_json()))
            }
            _ => Err(MediaError::not_found("no such media-core endpoint")),
        }
    }

    fn status(&self) -> Result<Value, MediaError> {
        let library = self.library.status().map_err(|fault| internal(&fault.0))?;
        Ok(json!({
            "available": true,
            "provider": self.stremio.session_status_now()?.as_json(),
            // OpenSubtitles.com as the settings set it up; no key, no password.
            "opensubtitles": self.subtitles.opensubtitles_settings(),
            "capabilityProfile": self.profile.name,
            "sessions": self.sessions.active().len(),
            "library": library,
            "torrentNetwork": {
                "status": self.config.torrent_network_status,
                "directHttpAvailable": true,
            },
        }))
    }

    fn serve_session(
        &self,
        session_id: &str,
        range_header: Option<&str>,
    ) -> Result<Response, MediaError> {
        let session = self.sessions.get(session_id)?;
        if !session.state.is_live() {
            // An address that has been let go is an error for the player to
            // report, never an end of file it mistakes for the film's end.
            return Err(MediaError::session(
                "SESSION_STOPPED",
                format!(
                    "this media session has ended ({})",
                    session
                        .stop_reason
                        .as_deref()
                        .filter(|r| !r.is_empty())
                        .unwrap_or("stopped")
                ),
                Some(410),
            ));
        }
        if session.mode == SessionMode::Direct {
            // The bytes come through here, over the loopback, with ranges
            // passed both ways: the appliance's own player has no TLS.
            let url = session.playback_url.clone().unwrap_or_default();
            let cancel = self.sessions.stream_cancel(session_id)?;
            let (status, headers, chunks) = cancel.scope(|| (self.relay)(&url, range_header))?;
            return Ok(Response {
                status,
                headers,
                body: Vec::new(),
                stream: Some(self.sessions.read_direct(session_id, chunks)?),
            });
        }
        let stream = self.sessions.attach(session_id)?;
        let content_type = if session.argv.join(" ").contains("matroska") {
            "video/x-matroska"
        } else {
            "video/mp4"
        };
        Ok(Response {
            status: 200,
            headers: vec![
                ("Content-Type".into(), content_type.into()),
                ("Cache-Control".into(), "no-store".into()),
                ("X-Content-Type-Options".into(), "nosniff".into()),
                // A live muxer: no length, no seeking.
                ("Accept-Ranges".into(), "none".into()),
                ("Connection".into(), "close".into()),
            ],
            body: Vec::new(),
            stream: Some(stream),
        })
    }

    fn post(&self, parts: &[&str], body: &Map<String, Value>) -> Result<Response, MediaError> {
        if parts.first() == Some(&"account") && parts.len() == 2 {
            return self.account(parts[1], body);
        }
        let Some(head) = parts.first().copied() else {
            return Err(MediaError::not_found("no such media-core endpoint"));
        };
        match (head, parts.len()) {
            ("login", 1) => {
                let empty = Value::String(String::new());
                let status = self.stremio.login(
                    Some(body.get("email").unwrap_or(&empty)),
                    Some(body.get("password").unwrap_or(&empty)),
                )?;
                Ok(json_response(200, &status.as_json()))
            }
            ("logout", 1) => {
                let status = self.stremio.logout()?;
                Ok(json_response(200, &status.as_json()))
            }
            ("resolve", 1) => Ok(json_response(200, &self.resolve_from_body(body)?.as_json())),
            ("inspect", 1) => {
                let url = self.source_from_body(body)?;
                Ok(json_response(
                    200,
                    &json!({"media": self.inspect_url(&url)?.as_json()}),
                ))
            }
            ("plan", 1) => {
                let url = self.source_from_body(body)?;
                let language = body.get("language").and_then(Value::as_str);
                Ok(json_response(200, &self.plan(&url, language, body)?))
            }
            ("rank", 1) => Ok(json_response(200, &self.rank(body)?)),
            ("content", 1) => {
                use crate::stremio::adapter::ContentChange;
                let Some(key) = body.get("key").and_then(Value::as_str) else {
                    return Err(MediaError::invalid_request("key is required"));
                };
                // One change a request: a place, a visibility, or a title
                // (null takes the title back to the catalogue's own).
                let change = if let Some(position) = body.get("position") {
                    let Some(position) = position.as_u64().and_then(|p| usize::try_from(p).ok())
                    else {
                        return Err(MediaError::invalid_request("position is a place from zero"));
                    };
                    ContentChange::Position(position)
                } else if let Some(visible) = body.get("visible") {
                    let Some(visible) = visible.as_bool() else {
                        return Err(MediaError::invalid_request("visible is true or false"));
                    };
                    ContentChange::Visible(visible)
                } else if let Some(title) = body.get("title") {
                    match title {
                        Value::Null => ContentChange::Title(None),
                        Value::String(title) => ContentChange::Title(Some(title.clone())),
                        _ => return Err(MediaError::invalid_request("title is text or null")),
                    }
                } else {
                    return Err(MediaError::invalid_request(
                        "one of position, visible and title is required",
                    ));
                };
                let expect = account_expected(body)?;
                Ok(json_response(200, &self.stremio.change_content(key, change, expect)?))
            }
            ("presets", 1) => {
                use crate::stremio::adapter::PresetChange;
                let words = |name: &str| -> Result<Vec<String>, MediaError> {
                    match body.get(name) {
                        None | Some(Value::Null) => Ok(Vec::new()),
                        Some(Value::Array(items)) => items
                            .iter()
                            .map(|item| {
                                item.as_str().map(str::to_string).ok_or_else(|| {
                                    MediaError::invalid_request(format!("{name} is a list of words"))
                                })
                            })
                            .collect(),
                        Some(_) => Err(MediaError::invalid_request(format!(
                            "{name} is a list of words"
                        ))),
                    }
                };
                let Some(name) = body.get("name").and_then(Value::as_str) else {
                    return Err(MediaError::invalid_request("name is required"));
                };
                let change = PresetChange::Create {
                    name: name.to_string(),
                    include: words("include")?,
                    exclude: words("exclude")?,
                };
                let expect = account_expected(body)?;
                Ok(json_response(200, &self.stremio.change_presets(change, expect)?))
            }
            // A preset turned over, or removed: its id in the body, as an id
            // may be anything a name was (`.` too, which no path keeps).
            ("presets", 2) if parts[1] == "select" || parts[1] == "delete" => {
                use crate::stremio::adapter::PresetChange;
                let Some(id) = body.get("id").and_then(Value::as_str) else {
                    return Err(MediaError::invalid_request("id is required"));
                };
                let change = if parts[1] == "select" {
                    PresetChange::Select(id.to_string())
                } else {
                    PresetChange::Delete(id.to_string())
                };
                let expect = account_expected(body)?;
                Ok(json_response(200, &self.stremio.change_presets(change, expect)?))
            }
            // A stream the viewer started is playing: the one last used of
            // its title's video, under the account the session was made for.
            ("played", 1) => {
                let order = body.get("order");
                let (Some(Value::Object(watch)), Some(Value::Object(played)), Some(account), Some(run), Some(film)) = (
                    body.get("watch"),
                    body.get("played"),
                    body.get("account").and_then(Value::as_str),
                    order.and_then(|order| order.get("run")).and_then(Value::as_u64),
                    order.and_then(|order| order.get("film")).and_then(Value::as_u64),
                ) else {
                    return Err(MediaError::invalid_request("watch, played, account and order are required"));
                };
                // Its place in the order plays were accepted (`order`): told
                // late, an earlier play does not take a later one's place.
                let kept = self.stremio.record_stream_played(watch, played, account, (run, film));
                Ok(json_response(200, &json!({"kept": kept})))
            }
            ("session", 1) => {
                let (session, created) = self.create_session(body)?;
                Ok(json_response(if created { 201 } else { 200 }, &session))
            }
            ("subtitles", 2) if parts[1] == "prepare" => {
                Ok(json_response(200, &self.subtitles.prepare(body)?))
            }
            ("subtitles", 2) if parts[1] == "load" => {
                Ok(json_response(200, &self.subtitles.load(body)?))
            }
            ("subtitles", 2) if parts[1] == "sync" => {
                Ok(json_response(202, &self.subtitles.sync(body)?))
            }
            // OpenSubtitles.com from the settings: the key, an account added
            // or taken away, which one is used. A key or a password is read
            // here and never answered back.
            ("subtitles", 3) if parts[1] == "opensubtitles" => {
                let text = |name: &str| body.get(name).and_then(Value::as_str).unwrap_or_default().to_string();
                let answer = match parts[2] {
                    "setup" => self.subtitles.opensubtitles_setup(&text("apiKey"), &text("username"), &text("password"))?,
                    "remove" => self.subtitles.opensubtitles_remove_account(&text("username"))?,
                    "use" => {
                        let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                        let active = body.get("account").and_then(Value::as_str).filter(|name| !name.is_empty());
                        self.subtitles.opensubtitles_use(enabled, active)?
                    }
                    _ => return Err(MediaError::not_found("no such OpenSubtitles.com setting")),
                };
                Ok(json_response(200, &answer))
            }
            ("session", 3) if parts[2] == "release" => {
                Ok(json_response(200, &self.sessions.release(parts[1])?))
            }
            ("session", 3) if parts[2] == "stop" => {
                let stopped = self.sessions.stop(parts[1], "requested");
                self.subtitles.forget(parts[1]);
                Ok(session_stop_response(&stopped))
            }
            _ => Err(MediaError::not_found("no such media-core endpoint")),
        }
    }

    /// Changes to the account's record of a title.
    fn account(&self, action: &str, body: &Map<String, Value>) -> Result<Response, MediaError> {
        let (Some(Value::String(type_name)), Some(Value::String(item_id))) =
            (body.get("type"), body.get("id"))
        else {
            return Err(MediaError::invalid_request("type and id are required"));
        };
        if item_id.is_empty() {
            return Err(MediaError::invalid_request("type and id are required"));
        }
        let text = |key: &str| body.get(key).and_then(Value::as_str);
        let name = text("name").unwrap_or("");
        let poster = text("poster");
        let video_id = text("videoId");
        let flag = |key: &str| body.get(key).is_some_and(py::truthy);
        let state = match action {
            "progress" => self.stremio.record_progress(
                type_name,
                item_id,
                video_id,
                as_millis_body(body.get("timeMs"))?,
                as_millis_body(body.get("durationMs"))?,
                flag("seek"),
                flag("closed"),
                name,
                poster,
            )?,
            "watched" => {
                let season = body
                    .get("season")
                    .filter(|s| s.is_i64() || s.is_u64())
                    .and_then(Value::as_i64);
                self.stremio.mark_watched(
                    type_name,
                    item_id,
                    flag("watched"),
                    video_id,
                    season,
                    name,
                    poster,
                )?
            }
            "library" => {
                self.stremio
                    .set_in_library(type_name, item_id, flag("inLibrary"), name, poster)?
            }
            "rewind" => self.stremio.rewind(type_name, item_id)?,
            _ => return Err(MediaError::not_found("no such account action")),
        };
        Ok(json_response(200, &json!({"state": state})))
    }

    fn delete(&self, parts: &[&str]) -> Result<Response, MediaError> {
        if parts.len() == 2 && parts[0] == "session" {
            let stopped = self.sessions.stop(parts[1], "requested");
            self.subtitles.forget(parts[1]);
            return Ok(session_stop_response(&stopped));
        }
        Err(MediaError::not_found("no such media-core endpoint"))
    }

    fn resolve_from_body(&self, body: &Map<String, Value>) -> Result<ResolvedStream, MediaError> {
        match body.get("stream") {
            Some(stream @ Value::Object(_)) => self.stremio.resolve_descriptor(stream),
            _ => Err(MediaError::invalid_request(
                "resolve needs a stream descriptor",
            )),
        }
    }

    fn source_from_body(&self, body: &Map<String, Value>) -> Result<String, MediaError> {
        if let Some(Value::String(url)) = body.get("url")
            && !url.is_empty()
        {
            return Ok(validate_source_url(url, &self.source_policy)?.to_string());
        }
        if let Some(stream @ Value::Object(_)) = body.get("stream") {
            let resolved = self.stremio.resolve_descriptor(stream)?;
            return Ok(validate_source_url(&resolved.url, &self.source_policy)?.to_string());
        }
        Err(MediaError::invalid_request(
            "a url or a stream descriptor is required",
        ))
    }

    /// Rank several renditions of one title. A source that cannot be probed
    /// is reported, not dropped.
    fn rank(&self, body: &Map<String, Value>) -> Result<Value, MediaError> {
        let entries = match body.get("sources") {
            Some(Value::Array(entries)) if !entries.is_empty() => entries,
            _ => {
                return Err(MediaError::invalid_request(
                    "rank needs a non-empty sources array",
                ));
            }
        };
        if entries.len() > MAX_RANK_SOURCES {
            return Err(MediaError::invalid_request(format!(
                "at most {MAX_RANK_SOURCES} sources may be ranked at once"
            )));
        }
        let mut probed = Vec::new();
        let mut failures = Vec::new();
        for entry in entries {
            let attempt = (|| -> Result<(String, MediaInfo), MediaError> {
                let (identity, url) = match entry {
                    Value::String(url) => (url.clone(), url.clone()),
                    Value::Object(object) => {
                        let identity = object.get("identity").filter(|i| py::truthy(i));
                        if let Some(Value::String(url)) = object.get("url") {
                            (
                                identity.map(py::py_str).unwrap_or_else(|| url.clone()),
                                url.clone(),
                            )
                        } else if let Some(stream @ Value::Object(_)) = object.get("stream") {
                            let resolved = self.stremio.resolve_descriptor(stream)?;
                            (
                                identity
                                    .map(py::py_str)
                                    .unwrap_or_else(|| resolved.stream.identity()),
                                resolved.url,
                            )
                        } else {
                            return Err(MediaError::invalid_request(
                                "a source needs a url or a stream descriptor",
                            ));
                        }
                    }
                    _ => {
                        return Err(MediaError::invalid_request(
                            "a source must be a URL or an object",
                        ));
                    }
                };
                Ok((identity, self.inspect_url(&url)?))
            })();
            match attempt {
                Ok(found) => probed.push(found),
                Err(error) => {
                    failures.push(json!({"source": entry, "error": error.as_json()["error"]}))
                }
            }
        }
        let language = body.get("language").and_then(Value::as_str);
        // Ranked as the asking player plays: a body with the player's sound
        // setting is the appliance's own player (`profile_for`).
        let profile = self.profile_for(body)?;
        let ranked = rank_sources(probed, &profile, language);
        Ok(json!({
            "ranked": ranked.iter().map(|item| item.as_json()).collect::<Vec<_>>(),
            "best": ranked.first().map(|item| item.as_json()),
            "unprobed": failures,
        }))
    }

    fn create_session(&self, body: &Map<String, Value>) -> Result<(Value, bool), MediaError> {
        // The account the play begins under: what it plays is kept as the
        // one last used only under the same (`/media/played`).
        let account = self.stremio.account_token();
        let answer_by = match body.get("answerBy") {
            None | Some(Value::Null) => None,
            Some(Value::Number(number)) => number.as_f64(),
            Some(_) => {
                return Err(MediaError::invalid_request(
                    "answerBy must be seconds since the epoch",
                ));
            }
        };
        let gave_up = || -> Result<MediaError, MediaError> {
            let owner = owner(body.get("owner"))?;
            log::warning(
                LOGGER,
                &format!(
                    "media session for {} not made: its caller gave up",
                    owner.unwrap_or("None")
                ),
            );
            Ok(caller_gave_up())
        };
        // Before anything is asked of anyone: a torrent is not resolved, a
        // source not probed, for a caller who has already gone.
        if answer_by.is_some_and(|by| crate::body::wall() > by) {
            return Err(gave_up()?);
        }
        // Resolving a torrent asks the streaming server, maybe twice: those
        // requests stop at the caller's deadline too.
        let resolved = match answer_by {
            Some(by) => Cancel::current()
                .until(by)
                .scope(|| self.source_from_body(body)),
            None => self.source_from_body(body),
        };
        let url = match resolved {
            Ok(url) => url,
            Err(_) if answer_by.is_some_and(|by| crate::body::wall() > by) => {
                return Err(gave_up()?);
            }
            Err(error) => return Err(error),
        };
        // Take a place before the probe when one is free. At capacity, only a
        // source which may reuse a live session is worth probing; the exact
        // source+mode decision is made atomically by `create_admitted` below.
        let reservation = match self.subtitles.reserve_context() {
            Ok(reservation) => Some(reservation),
            Err(_) if self.sessions.has_live_source(&url) => None,
            Err(error) => return Err(error),
        };
        let info = match self.inspect_for(&url, ProbeFor::Play, answer_by) {
            Ok(info) => info,
            Err(error) if error.code == "CALLER_GAVE_UP" => return Err(gave_up()?),
            Err(error) => return Err(error),
        };
        let profile = self.profile_for(body)?;
        let mut decision = decide(
            &info,
            &profile,
            body.get("language").and_then(Value::as_str),
        );
        // The appliance's own player handles sound itself.
        if body.get("audio").and_then(Value::as_str) == Some("player") {
            decision = for_a_player_that_does_its_own_audio(decision);
        }
        // The probe can outlast the caller: past its own deadline, no
        // session is made for it, held by an owner who never learns its id.
        if answer_by.is_some_and(|by| crate::body::wall() > by) {
            return Err(gave_up()?);
        }
        let start_seconds = as_float(body.get("startSeconds"))?;
        let owner = owner(body.get("owner"))?;
        let stream = body.get("stream").and_then(Value::as_object);
        let (session, created) = self.sessions.create_admitted(
            &url,
            &decision,
            start_seconds,
            None,
            owner,
            |session| {
                if self.is_stopping() || Cancel::current().stopped() {
                    return Err(MediaError::shutting_down());
                }
                let reservation = match reservation {
                    Some(reservation) => reservation,
                    None => self.subtitles.reserve_context_without_reaping()?,
                };
                reservation.commit(&session.session_id, &url, Some(&info), stream)
            },
        )?;
        if self.is_stopping() || Cancel::current().stopped() {
            if created {
                self.sessions.cancel_unclaimed_creation(&session.session_id);
            }
            return Err(MediaError::shutting_down());
        }
        let preview = decide_preview(&info, &self.profile);
        let mut payload = session.as_json();
        payload["account"] = json!(account);
        payload["media"] = info.as_json();
        payload["playback"] = decision.as_json();
        payload["preview"] = preview.as_json();
        payload["handoff"] = self.handoff_payload(&session, &decision, &preview, &info);
        Ok((payload, created))
    }

    /// Everything a preview -> television handoff needs, and nothing more.
    fn handoff_payload(
        &self,
        session: &MediaSession,
        decision: &PlaybackDecision,
        preview: &PreviewDecision,
        info: &MediaInfo,
    ) -> Value {
        let mut kodi_url = session.playback_url.clone();
        if let Some(url) = &session.playback_url
            && !self.config.loopback_base_url.is_empty()
            && !self.config.base_url.is_empty()
            && !url.is_empty()
            && url.starts_with(&self.config.base_url)
        {
            kodi_url = Some(format!(
                "{}{}",
                self.config.loopback_base_url.trim_end_matches('/'),
                &url[self.config.base_url.len()..]
            ));
        }
        let reasons: Vec<Value> = decision
            .reasons
            .iter()
            .chain(&decision.video.reasons)
            .chain(&decision.audio.reasons)
            .map(|reason| reason.as_json())
            .collect();
        json!({
            "sourceIdentity": session.source,
            "resolvedInput": info.source_url,
            "playbackUrl": session.playback_url,
            "kodiPlaybackUrl": kodi_url,
            "selectedTracks": session.selected_tracks(),
            "previewMode": preview.mode.value(),
            "kodiMode": decision.mode.value(),
            "resumeSeconds": 0.0,
            "reasons": reasons,
        })
    }
}

type Params = Vec<(String, Vec<String>)>;

fn values<'a>(params: &'a Params, key: &str) -> &'a [String] {
    params
        .iter()
        .find(|(name, _)| name == key)
        .map_or(&[], |(_, values)| values.as_slice())
}

/// The first value of `key`, unless it is empty.
fn one<'a>(params: &'a Params, key: &str) -> Option<&'a str> {
    values(params, key)
        .first()
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

fn split_csv(values: &[String]) -> Vec<String> {
    values
        .iter()
        .flat_map(|value| value.split(','))
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

/// The account a change to the content settings was made in (`uid`, as the
/// listing it was made on names it): a change says whose settings it is for.
fn account_expected(body: &Map<String, Value>) -> Result<&str, MediaError> {
    body.get("uid")
        .and_then(Value::as_str)
        .filter(|uid| !uid.is_empty())
        .ok_or_else(|| MediaError::invalid_request("uid is required: the account the change was made in"))
}

fn int_param(params: &Params, key: &str) -> Result<Option<usize>, MediaError> {
    let Some(value) = one(params, key) else {
        return Ok(None);
    };
    let parsed = py::parse_int(value)
        .ok_or_else(|| MediaError::invalid_request(format!("{key} must be an integer")))?;
    Ok((parsed > 0).then_some(parsed as usize))
}

fn as_millis_body(value: Option<&Value>) -> Result<i64, MediaError> {
    match value {
        Some(Value::Number(number)) => Ok(number
            .as_i64()
            .or_else(|| number.as_f64().map(|f| f.trunc() as i64))
            .unwrap_or(0)),
        _ => Err(MediaError::invalid_request(
            "times are milliseconds, as numbers",
        )),
    }
}

/// Who holds a session: a short name, or nobody.
fn owner(value: Option<&Value>) -> Result<Option<&str>, MediaError> {
    let refused = || MediaError::invalid_request("owner must be a short lower-case name");
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(name)) => {
            let bytes = name.as_bytes();
            let valid = !bytes.is_empty()
                && bytes.len() <= 32
                && bytes[0].is_ascii_lowercase()
                && bytes[1..]
                    .iter()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-');
            if valid {
                Ok(Some(name))
            } else {
                Err(refused())
            }
        }
        Some(_) => Err(refused()),
    }
}

fn as_float(value: Option<&Value>) -> Result<Option<f64>, MediaError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            let seconds = number.as_f64().unwrap_or(f64::NAN);
            if !(0.0..=604_800.0).contains(&seconds) {
                return Err(MediaError::invalid_request("startSeconds is out of range"));
            }
            Ok(Some(seconds))
        }
        Some(_) => Err(MediaError::invalid_request("startSeconds must be a number")),
    }
}

fn internal(detail: &str) -> MediaError {
    log::error(LOGGER, &format!("Unhandled media-core failure: {detail}"));
    MediaError::internal()
}

/// A POST body: nothing is `{}`, anything else must be one JSON object.
fn json_body(body: Option<&[u8]>) -> Result<Map<String, Value>, MediaError> {
    let Some(body) = body.filter(|body| !body.is_empty()) else {
        return Ok(Map::new());
    };
    if body.len() > MAX_BODY_BYTES {
        return Err(MediaError::invalid_request("request body is too large"));
    }
    // `json.loads` on bytes reads past a UTF-8 byte order mark.
    let body = body
        .strip_prefix(b"\xef\xbb\xbf".as_slice())
        .unwrap_or(body);
    let parsed: Value = serde_json::from_slice(body)
        .map_err(|_| MediaError::invalid_request("request body must be JSON"))?;
    match parsed {
        Value::Object(object) => Ok(object),
        _ => Err(MediaError::invalid_request(
            "request body must be a JSON object",
        )),
    }
}
