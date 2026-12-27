use crate::output::Output;
use crate::fan::FanController;
use crate::held_film::HeldFilm;
use crate::kodi::KodiClient;
use crate::leds::LedController;
use crate::lifecycle::{ApplicationManager, KodiLifecycle, SurfaceManager};
use crate::media::MediaClient;
use crate::player::{PlayerManager, Playing};
use crate::cec::CecTarget;
use mediabox_cec::Adapter;
use mediabox_core::{
    CecStatus, InputMode, InputSource, PowerAction, Request, Response, ServiceHealth, Surface,
    SystemStatus,
};
use mediabox_input::{InputManager, KodiRoute, RouteDecision};
use serde_json::{Value, json};
use std::io;
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

const MAX_REQUEST_BYTES: usize = 64 * 1024;

pub struct CecRuntime {
    /// Every adapter on the board, each configured as a playback device.
    /// All of them are listened to; a command is sent down one only.
    pub adapters: Vec<Arc<Adapter>>,
    /// What to report when there is no adapter at all.
    pub unavailable: CecStatus,
    /// Where a command goes: the selected output's transmitter's adapter,
    /// resolved when the command is sent (`crate::cec`).
    pub target: Arc<dyn Fn() -> CecTarget + Send + Sync>,
    /// The HDMI-CEC panel and what this boot has done (`crate::cec::Policy`).
    pub policy: Arc<crate::cec::Policy>,
    /// What this daemon was asked to do to the machine, for a stop whose
    /// reason systemd's queue does not say.
    pub requested: std::sync::Mutex<Option<PowerAction>>,
}

/// Said by every refusal that is CEC being off, on every interface.
pub const CEC_DISABLED: &str = "HDMI-CEC ayarlardan kapatıldı";

impl CecRuntime {
    /// The adapter a command goes down, or why none may: the selected
    /// output's, never merely the first one that is live.
    pub fn adapter(&self) -> Result<Arc<Adapter>, String> {
        let chosen = self.adapter_quiet();
        match (&chosen, (self.target)()) {
            (Ok(adapter), CecTarget::Adapter { confidence, .. }) => eprintln!(
                "mediaboxd-rs: CEC target {} ({confidence:?}, selected output)",
                adapter.path().display()
            ),
            (Err(why), _) => eprintln!("mediaboxd-rs: CEC not sent: {why}"),
            _ => {}
        }
        chosen
    }

    /// The same answer, without a line in the journal: for the policy's own
    /// sends, which ask on every message from the television.
    pub fn adapter_quiet(&self) -> Result<Arc<Adapter>, String> {
        crate::cec::choose(&self.adapters, &(self.target)())
    }

    /// Every adapter told what the kept settings make it: released with CEC
    /// off, a playback device with or without the remote's passthrough
    /// otherwise. Blocking: a claim waits for the bus.
    pub fn apply_claim(&self) -> Vec<String> {
        let claim = self.policy.claim();
        self.adapters
            .iter()
            .filter_map(|adapter| match adapter.claim(claim) {
                Ok(_) => None,
                Err(error) => Some(format!("{}: {error}", adapter.path().display())),
            })
            .collect()
    }

    pub fn status(&self) -> CecStatus {
        let mut status = self.adapter_status();
        status.settings = self.policy.settings();
        status.session = self.policy.session();
        if !status.settings.enabled {
            status.available = false;
            status.error = Some(CEC_DISABLED.into());
        }
        status
    }

    fn adapter_status(&self) -> CecStatus {
        if self.adapters.is_empty() {
            return self.unavailable.clone();
        }
        let target = (self.target)();
        match crate::cec::choose(&self.adapters, &target) {
            Ok(adapter) => adapter.status(),
            Err(why) => {
                let selected = match &target {
                    CecTarget::Adapter { path, .. } => self
                        .adapters
                        .iter()
                        .find(|adapter| adapter.path() == path.as_path())
                        .map(|adapter| adapter.status()),
                    CecTarget::Refused(_) => None,
                };
                CecStatus {
                    available: false,
                    error: Some(why),
                    ..selected.unwrap_or_default()
                }
            }
        }
    }
}

pub struct AppState {
    pub kodi: Arc<KodiClient>,
    pub lifecycle: KodiLifecycle,
    pub cec: CecRuntime,
    pub input: InputManager,
    pub media: Arc<MediaClient>,
    pub surface: SurfaceManager,
    /// What this box can run. The launcher is driven from here.
    pub applications: ApplicationManager,
    /// The interface's own player: a film inside the application rather than
    /// another application in front of it.
    pub player: Arc<PlayerManager>,
    /// What subtitles that film has, which one is on, and its timing.
    pub subtitles: Arc<crate::subtitles::Subtitles>,
    /// The board's two indicator lights. Here rather than in the interface
    /// because `/sys/class/leds` is root's, and the unit that draws the
    /// television mounts /sys read-only.
    pub leds: LedController,
    /// The display setting: the kept one, bound to the display it was made
    /// on, and a new one on trial. The observer says what the display is and
    /// offers; the owner says what it committed; the daemon keeps the choice
    /// and the clock.
    pub output: Arc<Output>,
    /// The fan's curve for the next boot. The kernel drives the fan; this
    /// only writes the overlay it reads at boot, which is /boot's and root's.
    pub fan: FanController,
    /// The wired ports and an address written by hand on trial. Here for the
    /// radio's reason: /etc/netplan and networkd are root's.
    pub ethernet: Arc<crate::ethernet::Ethernet>,
    /// Sound: the kept setting, checked against the devices found now, and
    /// put into effect on the playing film and the softvol control.
    pub audio: Arc<crate::audio::Audio>,
    /// How each film ends, here or in Kodi: the one authority on it, and the
    /// one writer of where it got to on the account (`crate::playback`).
    pub playback: Arc<crate::playback::Supervisor>,
    /// Live television: the DVB receiver's process, started and stopped here.
    pub live: Arc<crate::live::LiveManager>,
    /// When the panel rests.
    pub power: Arc<crate::power::Power>,
    /// Player, FIFO and the single USB receiver form one channel-change
    /// transaction. Rapid key presses must not run those transactions at once.
    pub live_change: Arc<tokio::sync::Mutex<()>>,
    /// Where Kodi sends its JSON-RPC notifications (TCP, loopback).
    pub kodi_events: std::net::SocketAddr,
}

impl AppState {
    pub async fn handle(&self, request: Request) -> Response {
        if is_use(&request) {
            self.power.used();
        }
        match request {
            Request::Status => Response::success(self.status().await),
            Request::System => Response::success(system_snapshot()),
            Request::Diagnostics => Response::success(crate::system::diagnostics()),
            Request::KodiStatus => Response::success(self.kodi.status().await),
            Request::KodiPlayPause => result(self.kodi.play_pause().await),
            Request::KodiStop => result(self.kodi.stop().await),
            Request::KodiSeek { seconds } => result(self.kodi.seek_relative(seconds).await),
            Request::KodiOpen {
                url,
                resume_seconds,
            } => result(self.kodi.open(&url, resume_seconds).await),
            Request::KodiRestart => match self.lifecycle.restart().await {
                Ok(()) => Response::success(json!({"restarted":true})),
                Err(error) => Response::failure("KODI_LIFECYCLE_ERROR", error.to_string()),
            },
            Request::CecStatus => Response::success(self.cec.status()),
            Request::CecSettingsSet { settings } => self.cec_settings_set(settings).await,
            Request::CecDevices => {
                if !self.cec.policy.enabled() {
                    return Response::failure("CEC_DISABLED", CEC_DISABLED);
                }
                let adapter = match self.cec.adapter() {
                    Ok(adapter) => adapter,
                    Err(why) => return Response::failure("CEC_UNAVAILABLE", why),
                };
                match tokio::task::spawn_blocking(move || adapter.discover_devices()).await {
                    Ok(Ok(devices)) => Response::success(devices),
                    Ok(Err(error)) => Response::failure("CEC_ERROR", error.to_string()),
                    Err(error) => Response::failure("INTERNAL_ERROR", error.to_string()),
                }
            }
            Request::CecActiveSource => {
                let answer = cec_action(&self.cec, |adapter| adapter.active_source()).await;
                if answer.ok {
                    self.cec.policy.session_update(|session| {
                        session.active_source = mediabox_core::ActiveSource::Us
                    });
                }
                answer
            }
            Request::CecWakeTv => cec_action(&self.cec, |adapter| adapter.wake_tv()).await,
            Request::CecStandbyTv => cec_action(&self.cec, |adapter| adapter.standby_tv()).await,
            Request::PowerStatus => Response::success(self.power.status(self.can_sleep())),
            Request::PowerSettingsChange { change } => match self.power.set(change) {
                Ok(()) => Response::success(self.power.status(self.can_sleep())),
                Err((code, why)) => Response::failure(code, why),
            },
            Request::PowerActivity { ago_ms } => {
                self.power.interface_used(std::time::Duration::from_millis(ago_ms));
                Response::success(json!({"accepted": true}))
            }
            Request::LedsStatus => Response::success(self.leds.status()),
            Request::LedsSet { mode } => match self.leds.set(mode) {
                Ok(status) => Response::success(status),
                Err(error) => Response::failure("LED_ERROR", error),
            },
            Request::OutputStatus => Response::success(self.output.status()),
            Request::OutputTry { resolution, colour } => {
                let holds = self.surface.status().await.active == mediabox_core::Surface::Ui;
                match self.output.try_setting(resolution, colour, holds) {
                    Ok(status) => Response::success(status),
                    Err(error) => Response::failure("OUTPUT_REFUSED", error),
                }
            }
            Request::OutputKeep { trial } => match self.output.keep(trial) {
                Ok(status) => Response::success(status),
                Err(error) => Response::failure("OUTPUT_REFUSED", error),
            },
            Request::OutputRevert { trial } => match self.output.revert(trial) {
                Ok(status) => Response::success(status),
                Err(error) => Response::failure("OUTPUT_REFUSED", error),
            },
            Request::OutputContentMatching { enabled } => match self.output.set_matching(enabled) {
                Ok(status) => Response::success(status),
                Err(error) => Response::failure("OUTPUT_REFUSED", error),
            },
            Request::OutputDisplaySync { enabled } => match self.output.set_display_sync(enabled) {
                Ok(status) => Response::success(status),
                Err(error) => Response::failure("OUTPUT_REFUSED", error),
            },
            Request::EthernetStatus => Response::success(self.ethernet.status()),
            Request::EthernetTry { interface, config } => {
                ethernet_result(self.ethernet.try_config(&interface, config).await)
            }
            Request::EthernetKeep => ethernet_result(self.ethernet.keep().await),
            Request::EthernetRevert => ethernet_result(self.ethernet.revert().await),
            Request::AudioStatus => Response::success(self.audio_status().await),
            // One transaction each (`audio::Audio::change`): kept only once
            // the player put it in force, nothing changed when it did not.
            Request::AudioSet { setting } => match self.audio.change(&*self.player, crate::audio::Want::Setting(setting)).await {
                Ok(_) => Response::success(self.audio_status().await),
                Err(error) => Response::failure(error.code(), error.message()),
            },
            Request::AudioVolume { volume, step, muted, toggle_mute } => {
                use crate::audio::VolumeChange;
                let change = match (volume, step, muted, toggle_mute) {
                    (Some(volume), None, None, false) => VolumeChange::Set(volume),
                    (None, Some(step), None, false) => VolumeChange::Step(step),
                    (None, None, Some(muted), false) => VolumeChange::Mute(muted),
                    (None, None, None, true) => VolumeChange::ToggleMute,
                    _ => {
                        return Response::failure(
                            "INVALID_REQUEST",
                            "volume, step, muted ya da toggle_mute: yalnızca biri",
                        );
                    }
                };
                match self.audio.change(&*self.player, crate::audio::Want::Volume(change)).await {
                    Ok(_) => Response::success(self.audio_status().await),
                    Err(error) => Response::failure(error.code(), error.message()),
                }
            }
            Request::FanStatus => Response::success(self.fan.status()),
            Request::FanCurveSet { profile, points } => {
                match self.fan.resolve(profile, points) {
                    Ok(curve) => fan_result(self.fan.set(curve)),
                    Err(error) => Response::failure(error.code(), error.to_string()),
                }
            }
            Request::FanCurveReset => fan_result(self.fan.reset()),
            Request::MediaStatus => media_result(self.media.status().await),
            Request::MediaCapabilities => media_result(self.media.capabilities().await),
            Request::MediaHome => media_result(self.media.home().await),
            Request::MediaHomeCatalogs => media_result(self.media.home_catalogs().await),
            Request::MediaCatalog {
                media_type,
                id,
                addon_id,
                limit,
                extra,
            } => media_result(
                self.media
                    .catalog(&media_type, &id, addon_id.as_deref(), limit, &extra)
                    .await,
            ),
            Request::MediaDiscover => media_result(self.media.discover().await),
            Request::MediaMeta { media_type, id } => {
                media_result(self.media.meta(&media_type, &id).await)
            }
            Request::MediaSubtitles {
                media_type,
                id,
                video_id,
            } => media_result(
                self.media
                    .subtitles(&media_type, &id, video_id.as_deref())
                    .await,
            ),
            Request::MediaLibrary => media_result(self.media.library().await),
            Request::MediaLibraryItem { id } => media_result(self.media.library_item(&id).await),
            Request::MediaResolve { stream } => media_result(self.media.resolve(stream).await),
            Request::MediaStreamPlan { stream } => {
                media_result(self.media.stream_plan(stream, &self.here_audio()).await)
            }
            Request::MediaPlayOnKodi {
                url,
                stream,
                start_seconds,
                watch,
            } => self.play_on_kodi(url, stream, start_seconds, watch).await,
            Request::MediaPlayHere {
                url,
                stream,
                start_seconds,
                title,
                duration_seconds,
                watch,
            } => {
                self.play_here(url, stream, start_seconds, title, duration_seconds, watch)
                    .await
            }
            Request::LivePlayHere { service_id, source, title } => {
                self.play_live(service_id, source, title).await
            }
            Request::LiveChannels => Response::success(self.live.channels()),
            Request::LiveReceiver => {
                let link = mediabox_core::usblink::link();
                let (present, speed) = match link {
                    mediabox_core::usblink::Link::Absent => (false, None),
                    mediabox_core::usblink::Link::Slow(speed) | mediabox_core::usblink::Link::Ready(speed) => (true, Some(speed)),
                };
                Response::success(serde_json::json!({
                    "present": present,
                    "speed_mbps": speed,
                    "usable": matches!(link, mediabox_core::usblink::Link::Ready(_)),
                    "problem": mediabox_core::usblink::problem(link),
                    "startup": self.live.startup_status(),
                }))
            }
            Request::LiveTkgsUpdate => match self.live.update_tkgs().await {
                Ok(value) => Response::success(value),
                Err(error) => Response::failure("tkgs_update_failed", error),
            },
            Request::LiveTkgsProgress => Response::success(self.live.setup_progress()),
            Request::LiveTkgsCancel => Response::success(json!({"cancelled": self.live.cancel_setup()})),
            Request::LiveTkgsOrderingSet { hd_first } => match self.live.set_tkgs_ordering(hd_first) {
                Ok(value) => Response::success(value),
                Err(error) => Response::failure("tkgs_ordering_failed", error),
            },
            Request::LiveChannelsClear => match self.live.clear_channels().await {
                Ok(value) => Response::success(value),
                Err(error) => Response::failure("live_scan_failed", error),
            },
            Request::LiveSignal { source } => match self.live.probe_signal(source).await {
                Ok(value) => Response::success(value),
                Err(error) => Response::failure("live_scan_failed", error),
            },
            Request::LiveDiseqcSet { port } => match self.live.set_diseqc_port(port) {
                Ok(value) => Response::success(value),
                Err(error) => Response::failure("live_scan_failed", error),
            },
            Request::LiveSatelliteScan { add_only, free_only, scrambled_only, keep } => match self.live.scan_satellite(crate::live::ScanFilter { free_only, scrambled_only, keep }, add_only).await {
                Ok(value) => Response::success(value),
                Err(error) => Response::failure("live_scan_failed", error),
            },
            Request::LiveScan { source, free_only, scrambled_only, keep } => match self.live.scan_transponder(source, crate::live::ScanFilter { free_only, scrambled_only, keep }).await {
                Ok(value) => Response::success(value),
                Err(error) => Response::failure("live_scan_failed", error),
            },
            Request::LiveTkgsModeSet { off } => match self.live.set_tkgs_mode(off) {
                Ok(value) => Response::success(value),
                Err(error) => Response::failure("tkgs_mode_failed", error),
            },
            Request::LiveStartupPolicySet { policy } => match self.live.set_startup_policy(policy) {
                Ok(value) => Response::success(value),
                Err(error) => Response::failure("live_startup_policy_failed", error),
            },
            Request::LiveSignalToleranceSet { tolerance } => match self.live.set_signal_tolerance(tolerance) {
                Ok(value) => Response::success(value),
                Err(error) => Response::failure("live_signal_tolerance_failed", error),
            },
            Request::LiveTkgsCategoriesSet { shown } => match self.live.set_tkgs_categories(shown) {
                Ok(value) => Response::success(value),
                Err(error) => Response::failure("tkgs_categories_failed", error),
            },
            Request::LiveGuide { from, to } => Response::success(self.live.guide_window(from, to)),
            Request::MediaHandoffToKodi => self.handoff_to_kodi().await,
            Request::MediaStatusHere => {
                // The player's own answer, and the control plane's on which
                // film this is and how the last one ended.
                let mut status = self.player.status().await;
                let playback = self.playback.status();
                status["film"] = playback["film"].clone();
                // Which title it is: the interface puts its page under a film
                // it did not start, for Back to land on.
                status["watch"] = playback["watch"].clone();
                status["finished"] = playback["finished"].clone();
                // Live television: where the receiver is in its life, and
                // what it says about the signal and the stream.
                // Only while it is the one playing, or its receiver is coming
                // or going: a film after it does not carry it.
                let between = matches!(
                    self.live.lifecycle(),
                    crate::live::Lifecycle::Starting | crate::live::Lifecycle::Stopping
                );
                if !playback["live"].is_null() || between {
                    status["live"] = self.live.status();
                }
                // Carried and fetched subtitles in one list, each saying
                // where it came from and how it is timed.
                let tracks = status["tracks"].as_array().cloned().unwrap_or_default();
                status["subtitles"] = self.subtitles.unified(&tracks);
                // Why nothing is on although a language was asked for, and
                // which providers are not taking part.
                status["subtitle_status"] = self.subtitles.status();
                // The settings panel's own.
                if let (Some(status), Value::Object(kept)) =
                    (status.as_object_mut(), self.subtitles.preferences().as_settings())
                {
                    status.extend(kept);
                }
                Response::success(status)
            }
            Request::SubtitleSettings => Response::success(self.subtitles.preferences().as_settings()),
            Request::AudioLanguageSet { language } => {
                let Some(kept) = self.subtitles.set_audio_language(&language).await else {
                    return Response::failure("INVALID_REQUEST", "ses dili tanınmadı");
                };
                Response::success(json!({
                    "applying": kept.applying,
                    "unsaved": kept.unsaved,
                    "language": self.subtitles.preferences().audio_language(),
                }))
            }
            Request::SubtitlePreferenceSet { language } => {
                let kept = self.subtitles.set_preference(language).await;
                Response::success(json!({"applying": kept.applying, "unsaved": kept.unsaved}))
            }
            Request::SubtitleAutoSyncSet { enabled } => {
                let kept = self.subtitles.set_auto_sync(enabled).await;
                Response::success(json!({"applying": kept.applying, "unsaved": kept.unsaved, "enabled": enabled}))
            }
            Request::SubtitleShowIncompatibleSet { enabled } => {
                let kept = self.subtitles.set_show_incompatible(enabled).await;
                Response::success(json!({"applying": kept.applying, "unsaved": kept.unsaved, "enabled": enabled}))
            }
            Request::MediaSubtitleTextHere => Response::success(self.subtitles.text().await),
            Request::MediaTransportHere { action } => {
                use mediabox_core::TransportAction;
                let moved = match action {
                    TransportAction::SubtitleChoose { ref id, confirmed, download } => {
                        self.subtitles.choose(id, confirmed, download.unwrap_or(confirmed)).await
                    }
                    TransportAction::SubtitleAutoSync => self.subtitles.auto_sync().await,
                    TransportAction::Subtitle { id } => {
                        // mpv's own answer, not only that it answered.
                        let pick = self.player.select_subtitle((id >= 0).then_some(id));
                        self.subtitles.choose_track(id, pick).await
                    }
                    TransportAction::SubtitleDelay { .. } => {
                        self.subtitles.delay_moved();
                        self.player.transport(action).await
                    }
                    _ => self.player.transport(action).await,
                };
                Response::success(json!({"moved": moved}))
            }
            Request::MediaStopHereIf { pid } => {
                // Read before the stop: a film started after the check has a
                // player of its own, which the check refuses.
                let film = self.playback.current(crate::playback::PlayerKind::Here);
                // The stop is intended before mpv is told to quit, as in
                // `stop_here_with`: the follower, woken by the socket closing,
                // finds it so. Only once the player is known to be `pid`'s.
                let stopped = self
                    .player
                    .stop_film_of(pid, || {
                        if let Some(film) = film {
                            self.playback.intend(film, crate::playback::Intent::Stop);
                        }
                    })
                    .await;
                if stopped.is_some() {
                    self.output.content_handover_failed();
                    if let Some(film) = film {
                        self.playback.finish(film, crate::playback::Signal::Gone);
                    } else if let Some(session_id) = stopped.as_ref().and_then(|playing| playing.session_id()) {
                        self.stop_session(session_id).await;
                    }
                }
                Response::success(json!({"stopped": stopped.is_some()}))
            }
            Request::MediaStopHere => {
                // Back has the last word over a film still opening: whatever
                // step its start is on, it puts nothing on (`play_here`).
                self.playback.call_off_starts();
                let stopped = self.stop_here(crate::playback::Intent::Stop).await;
                Response::success(json!({"stopped": stopped.is_some()}))
            }
            Request::SurfaceStatus => Response::success(self.surface.status().await),
            Request::Applications => Response::success(self.applications.status().await),
            Request::ApplicationLaunch { id } => match self.applications.launch(&id).await {
                Ok(status) => {
                    if id != crate::lifecycle::IDLE {
                        remember(crate::owner::DisplayOwner::MediaBox);
                    }
                    Response::success(status)
                }
                Err(error) => Response::failure("APPLICATION_ERROR", error.to_string()),
            },
            Request::BrowserOpen { url } => match self.applications.browser_open(&url).await {
                Ok(status) => Response::success(status),
                Err(error) => Response::failure("APPLICATION_ERROR", error.to_string()),
            },
            Request::SurfaceSwitch { target } => match self.switch_surface(target).await {
                Ok(status) => Response::success(status),
                Err(error) => Response::failure("SURFACE_ERROR", error.to_string()),
            },
            Request::DisplayOwner => Response::success(self.display_owner_status().await),
            Request::DisplayOwnerSet { owner } => match crate::owner::DisplayOwner::parse(&owner) {
                Some(wanted) => match self.set_display_owner(wanted).await {
                    Ok(status) => Response::success(status),
                    Err(error) => Response::failure("DISPLAY_OWNER_ERROR", error.to_string()),
                },
                None => Response::failure(
                    "DISPLAY_OWNER_ERROR",
                    format!("bilinmeyen sahip '{owner}'; mediabox veya screenbridge"),
                ),
            },
            Request::OpenSubtitlesSetup { api_key, username, password } => media_result(
                self.media
                    .opensubtitles(
                        "setup",
                        json!({"apiKey": api_key.expose(), "username": username, "password": password.expose()}),
                    )
                    .await,
            ),
            Request::OpenSubtitlesAccountRemove { username } => {
                media_result(self.media.opensubtitles("remove", json!({"username": username})).await)
            }
            Request::OpenSubtitlesUse { enabled, account } => media_result(
                self.media
                    .opensubtitles("use", json!({"enabled": enabled, "account": account}))
                    .await,
            ),
            Request::MediaLogin { email, password } => {
                media_result(self.media.login(&email, password.expose()).await)
            }
            Request::MediaLogout => media_result(self.media.logout().await),
            Request::MediaSearch { query } => media_result(self.media.search(&query).await),
            Request::MediaSuggest { query } => media_result(self.media.suggest(&query).await),
            Request::MediaInspect { url } => media_result(self.media.inspect(&url).await),
            Request::MediaStreams {
                media_type,
                id,
                video_id,
                query,
            } => media_result(
                self.media
                    .streams(&media_type, &id, video_id.as_deref(), query.as_deref())
                    .await,
            ),
            Request::MediaWatchState { media_type, id } => {
                media_result(self.media.watch_state(&media_type, &id).await)
            }
            Request::MediaAccount { action, change } => {
                media_result(self.media.account(action.path(), change).await)
            }
            Request::MediaContent => media_result(self.media.content().await),
            Request::MediaContentChange { change } => {
                media_result(self.media.content_change(change).await)
            }
            Request::MediaPresetCreate { change } => {
                media_result(self.media.preset_create(change).await)
            }
            Request::MediaPresetSelect { id, uid } => {
                media_result(self.media.preset_select(&id, uid.as_deref()).await)
            }
            Request::MediaPresetDelete { id, uid } => {
                media_result(self.media.preset_delete(&id, uid.as_deref()).await)
            }
            Request::MediaPolicy { url } => {
                media_result(self.media.policy(&url, &self.here_audio()).await)
            }
            Request::MediaSessions => media_result(self.media.sessions().await),
            Request::MediaSessionStart { url } => {
                media_result(self.media.session_start(&url).await)
            }
            Request::MediaSessionStop { id } => media_result(self.media.session_stop(&id).await),
            Request::InputInject { action, pressed, source } => {
                let source = source.unwrap_or(InputSource::Api);
                if self.power.pressed(action, pressed, source == InputSource::Cec) {
                    return Response::success(json!({"accepted": true, "action": action, "route": "wake"}));
                }
                let decision = self.input.publish(action, source, pressed, None);
                if let Err(error) = apply_kodi_route(&self.kodi, decision).await {
                    return Response::failure("INPUT_ROUTE_ERROR", error);
                }
                Response::success(
                    json!({"accepted":true,"action":action,"route":format!("{decision:?}")}),
                )
            }
            Request::InputMonitor => {
                Response::failure("PROTOCOL_ERROR", "input.monitor akış komutudur")
            }
            Request::SystemPower { action } => {
                *self.cec.requested.lock().expect("power request") = Some(action);
                Self::system_power(action).await
            }

            // The radios. Every one of these shells out as root — rfkill,
            // netplan, bluetoothctl — which is exactly why they are here and
            // not in the interface.
            Request::WifiStatus => Response::success(crate::wireless::wifi_status().await),
            Request::WifiScan { cached } => radio(crate::wireless::wifi_scan(cached).await),
            Request::WifiConnect { ssid, psk, hidden } => {
                radio(crate::wireless::wifi_connect(&ssid, psk.as_deref(), hidden).await)
            }
            Request::WifiDisconnect => radio(crate::wireless::wifi_disconnect().await),
            Request::WifiForget { ssid } => radio(crate::wireless::wifi_forget(&ssid).await),
            Request::WifiPower { on } => radio(crate::wireless::wifi_power(on).await),

            Request::BluetoothStatus => {
                Response::success(crate::wireless::bluetooth_status().await)
            }
            Request::BluetoothScan { stop } => radio(crate::wireless::bluetooth_scan(stop).await),
            Request::BluetoothPower { on } => radio(crate::wireless::bluetooth_power(on).await),
            Request::BluetoothPair { address } => {
                radio(crate::wireless::bluetooth_pair(&address).await)
            }
            Request::BluetoothConnect { address } => {
                radio(crate::wireless::bluetooth_connect(&address).await)
            }
            Request::BluetoothDisconnect { address } => {
                radio(crate::wireless::bluetooth_disconnect(&address).await)
            }
            Request::BluetoothRemove { address } => {
                radio(crate::wireless::bluetooth_remove(&address).await)
            }
        }
    }

    /// Restart or shut the appliance down.
    ///
    /// The only place in this daemon that does either. `systemctl` is spelled out
    /// and the verb comes from a two-valued enum, so there is no path from a
    /// request body to an arbitrary command — the request cannot even name one.
    ///
    /// systemd-logind used to do this by itself, on a key event from the HDMI
    /// block's CEC remote-control device. That is switched off on the appliance
    /// now (a udev rule drops the `power-switch` tag, and a logind drop-in ignores
    /// the power and reboot keys), which is what makes this the only route and
    /// makes it worth having.
    async fn system_power(action: PowerAction) -> Response {
        let verb = action.verb();
        eprintln!("mediaboxd.power request verb={verb}");
        match tokio::time::timeout(
            std::time::Duration::from_secs(20),
            tokio::process::Command::new("/usr/bin/systemctl")
                .arg(verb)
                .output(),
        )
        .await
        {
            Ok(Ok(output)) if output.status.success() => {
                Response::success(json!({"action": action, "accepted": true}))
            }
            Ok(Ok(output)) => Response::failure(
                "POWER_ERROR",
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ),
            Ok(Err(error)) => Response::failure("POWER_ERROR", error.to_string()),
            Err(_) => Response::failure("POWER_ERROR", "systemctl zaman aşımı"),
        }
    }

    /// Keep the HDMI-CEC panel and put it into effect now.
    ///
    /// The master switch and the remote are the adapters' claim, so a change
    /// to either releases or re-claims every adapter -- the change takes
    /// effect on the bus, not at the next boot. Nothing is sent to the
    /// television for it: AOSP's One Touch Play is a boot's, not a setting's.
    async fn cec_settings_set(&self, settings: mediabox_core::CecSettings) -> Response {
        let before = match self.cec.policy.set(settings) {
            Ok(before) => before,
            Err(crate::cec::SetError::Invalid(why)) => {
                return Response::failure("CEC_SETTINGS_INVALID", why);
            }
            Err(crate::cec::SetError::Write(why)) => {
                return Response::failure("CEC_SETTINGS_WRITE", why);
            }
        };
        let reclaim = before.enabled != settings.enabled
            || (settings.enabled && before.remote_control != settings.remote_control);
        if reclaim && !self.cec.adapters.is_empty() {
            let adapters = self.cec.adapters.clone();
            let policy = Arc::clone(&self.cec.policy);
            let claim = policy.claim();
            let failures = tokio::task::spawn_blocking(move || {
                adapters
                    .iter()
                    .filter_map(|adapter| match adapter.claim(claim) {
                        Ok(_) => None,
                        Err(error) => Some(format!("{}: {error}", adapter.path().display())),
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_else(|error| vec![error.to_string()]);
            eprintln!(
                "mediaboxd-rs: CEC {} (remote {}){}",
                if settings.enabled { "on" } else { "off" },
                if settings.remote_control { "on" } else { "off" },
                if failures.is_empty() { String::new() } else { format!(": {}", failures.join("; ")) }
            );
            if !settings.enabled {
                self.cec.policy.session_update(|session| {
                    session.active_source = mediabox_core::ActiveSource::Unknown
                });
            }
        }
        Response::success(self.cec.status())
    }

    /// One Touch Play at boot, beside the daemon rather than in front of it.
    ///
    /// Runs once a boot: a daemon restarted by a deploy finds this boot's
    /// session already done and sends nothing. A box that came up with the
    /// television's hotplug low waits a bounded time for an address and then
    /// gives up, saying why.
    pub fn cec_start(self: &Arc<Self>) {
        let plan = mediabox_cec::policy::start(&self.cec.policy.settings(), &self.cec.policy.session());
        if !plan.anything() {
            self.cec.policy.session_update(|session| session.start_done = true);
            return;
        }
        let state = Arc::clone(self);
        let spawned = std::thread::Builder::new().name("mediabox-cec-start".into()).spawn(move || {
            let cec = &state.cec;
            let report = crate::cec::run_start(
                plan,
                |round| {
                    let chosen = cec.adapter_quiet();
                    // An address the claim did not get is asked for again,
                    // twice in the whole wait.
                    if chosen.is_err() && (round == 5 || round == 15) {
                        for adapter in &cec.adapters {
                            let _ = adapter.recover(cec.policy.claim());
                        }
                    }
                    chosen
                },
                || cec.policy.enabled(),
                || std::thread::sleep(std::time::Duration::from_secs(1)),
                || std::thread::sleep(std::time::Duration::from_millis(250)),
            );
            match report {
                Ok(report) => {
                    eprintln!(
                        "mediaboxd-rs: CEC start tv={:?} woke={} active_source={}{}",
                        report.tv_power,
                        report.woke,
                        report.announced,
                        if report.notes.is_empty() { String::new() } else { format!(" ({})", report.notes.join("; ")) }
                    );
                    cec.policy.session_update(|session| {
                        session.tv_power_at_start = report.tv_power;
                        session.tv_power = report.tv_power;
                        session.woke_tv = report.woke;
                        if report.announced {
                            session.active_source = mediabox_core::ActiveSource::Us;
                        }
                        session.start_done = true;
                    });
                }
                Err(why) => {
                    eprintln!("mediaboxd-rs: CEC start skipped: {why}");
                    cec.policy.session_update(|session| session.start_done = true);
                }
            }
        });
        if let Err(error) = spawned {
            eprintln!("mediaboxd-rs: CEC start thread: {error}");
        }
    }

    /// At the daemon's stop, before the adapters are released: `<Standby>`
    /// if the box is powering off and the settings ask for it. Bounded to
    /// three seconds; a reboot and a restart of the daemon send nothing.
    pub async fn cec_shutdown(&self) {
        let jobs = match tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tokio::process::Command::new("/usr/bin/systemctl")
                .args(["list-jobs", "--no-legend", "--plain"])
                .output(),
        )
        .await
        {
            Ok(Ok(output)) if output.status.success() => {
                Some(String::from_utf8_lossy(&output.stdout).into_owned())
            }
            _ => None,
        };
        let requested = *self.cec.requested.lock().expect("power request");
        let stop = crate::cec::stop_reason(jobs.as_deref(), requested);
        let plan = mediabox_cec::policy::shutdown(
            &self.cec.policy.settings(),
            &self.cec.policy.session(),
            stop,
        );
        eprintln!(
            "mediaboxd-rs: CEC stop {stop:?} standby -> {:?} inactive_source={}",
            plan.standby, plan.inactive_source
        );
        if plan.standby.is_empty() && !plan.inactive_source {
            return;
        }
        let adapter = match self.cec.adapter() {
            Ok(adapter) => adapter,
            Err(_) => return,
        };
        let sent = tokio::task::spawn_blocking(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            crate::cec::run_shutdown(
                adapter.as_ref(),
                &plan,
                || std::time::Instant::now() < deadline,
                || std::thread::sleep(std::time::Duration::from_millis(200)),
            )
        })
        .await
        .unwrap_or_default();
        for (message, result) in sent {
            match result {
                Ok(()) => eprintln!("mediaboxd-rs: CEC {message}: sent"),
                Err(why) => eprintln!("mediaboxd-rs: CEC {message}: {why}"),
            }
        }
    }

    /// A message the selected adapter received, through the policy: the
    /// session follows what the bus said, and an answer is sent when one is
    /// owed. Called from the receive thread; sends go to a blocking task.
    pub fn cec_received(self: &Arc<Self>, adapter: &Arc<Adapter>, event: &mediabox_core::CecEvent) {
        if !mediabox_cec::policy::relevant(event.opcode) {
            return;
        }
        // Only the adapter the picture is on: another television on the
        // other socket is not this box's to answer.
        let Ok(selected) = self.cec.adapter_quiet() else { return };
        if !Arc::ptr_eq(&selected, adapter) {
            return;
        }
        let (physical, Some(logical)) = adapter.addresses() else { return };
        let settings = self.cec.policy.settings();
        let reactions = self.cec.policy.session_update(|session| {
            let reactions = mediabox_cec::policy::receive(&settings, session, logical, physical, event);
            if session.active_source == mediabox_core::ActiveSource::Other {
                session.rested = false;
            }
            (reactions, session.active_source)
        });
        let (reactions, source) = reactions;
        match source {
            // On another input it is awake, and this box has no business with
            // it: nothing is sent.
            mediabox_core::ActiveSource::Other => self.power.television_elsewhere(),
            // Somebody chose this box on the television.
            mediabox_core::ActiveSource::Us
                if reactions.contains(&mediabox_cec::policy::Reaction::AnnounceActiveSource)
                    && event.opcode != Some(mediabox_cec::policy::REQUEST_ACTIVE_SOURCE) =>
            {
                self.cec.policy.session_update(|session| session.rested = false);
                self.power.television_elsewhere();
                self.power.used();
            }
            _ => {}
        }
        for reaction in reactions {
            let state = Arc::clone(self);
            let adapter = Arc::clone(adapter);
            tokio::spawn(async move {
                use mediabox_cec::policy::Reaction;
                match reaction {
                    Reaction::AnnounceActiveSource => {
                        let _ = tokio::task::spawn_blocking(move || adapter.active_source()).await;
                    }
                    Reaction::ReportPowerOn(to) => {
                        let _ = tokio::task::spawn_blocking(move || adapter.report_power_on(to)).await;
                    }
                    Reaction::SourceLost => state.cec_source_lost().await,
                }
            });
        }
    }

    /// A key of the television's own remote arrived, decoded, from `adapter`.
    /// A television hands its remote to the device it is showing (CEC 1.4,
    /// CEC 13.13), so it is showing this box: often the only word there is of
    /// it, since a television on this input since before the box started says
    /// nothing. Another device's key says nothing of it. Answers whether the
    /// press is spent on waking the panel.
    pub fn cec_pressed(
        &self,
        adapter: &Arc<Adapter>,
        initiator: u8,
        action: mediabox_core::InputAction,
        pressed: bool,
    ) -> bool {
        if pressed
            && initiator == mediabox_cec::policy::TV
            && self.cec.adapter_quiet().is_ok_and(|selected| Arc::ptr_eq(&selected, adapter)) {
            self.cec.policy.session_update(|session| {
                session.active_source = mediabox_core::ActiveSource::Us
            });
        }
        self.power.pressed(action, pressed, true)
    }

    /// "Aktif HDMI kaynağı kaybedildiğinde: Beklemeye geç".
    ///
    /// This box has no sleep state of its own, so standby is what the
    /// lifecycle already does safely: the film here stops with its place
    /// written to the account, Kodi stops what it plays and gives the panel
    /// back, and the home screen is what is waiting when the television
    /// comes back to this input. Nothing is powered off.
    async fn cec_source_lost(&self) {
        eprintln!("mediaboxd-rs: CEC active source lost; standing by");
        if self.player.playing().await.is_some() {
            let _ = self.stop_here(crate::playback::Intent::Stop).await;
        }
        if self.surface.status().await.kodi_active {
            let _ = self.kodi.stop().await;
            if let Err(error) = self.switch_surface(Surface::Ui).await {
                eprintln!("mediaboxd-rs: CEC standby -> ui: {error}");
            }
        }
    }

    /// Hand the display to `target`, and point the input bus at whatever now
    /// owns it.
    ///
    /// These two belong together. While Kodi is on the television there is no
    /// browser to receive a remote press, so CEC has to drive the player
    /// directly; while the UI is up the opposite is true and the daemon must
    /// stay out of the way. Letting them drift apart is how a remote ends up
    /// controlling something nobody can see.
    pub async fn switch_surface(
        &self,
        target: Surface,
    ) -> Result<mediabox_core::SurfaceStatus, crate::lifecycle::LifecycleError> {
        let from_kodi = target == Surface::Ui && self.surface.status().await.kodi_active;
        let status = self.surface.switch(target).await?;
        // Back from Kodi, nothing it was playing is left running: a session
        // the media core opened for it (a remux, an audio transcode) would
        // otherwise go on until its idle timeout, and a player of ours that
        // somehow outlived the handover would hold the video plane.
        if from_kodi {
            self.stop_film_sessions().await;
            if self.player.playing().await.is_some() {
                self.player.stop().await;
            }
        }
        // Taking the panel is choosing to be the board's display owner, so it
        // is recorded. Idle is not that choice: it puts nothing on the screen
        // and leaves the recorded answer alone for whoever comes back to it.
        if target != Surface::Idle {
            remember(crate::owner::DisplayOwner::MediaBox);
        }
        self.input.set_mode(match target {
            Surface::Kodi => InputMode::KodiPlayback,
            Surface::Ui | Surface::Idle => InputMode::Ui,
        });
        Ok(status)
    }

    /// What the board is set to come up as, and what is on it now.
    pub async fn display_owner_status(&self) -> Value {
        let recorded = crate::owner::read();
        let surface = self.surface.status().await;
        json!({
            "owner": recorded.as_str(),
            "file": crate::owner::OWNER_FILE,
            "mediabox_on_display": surface.kodi_active || surface.ui_active,
            "screenbridge_active": unit_active(crate::owner::SCREENBRIDGE_UNIT).await,
        })
    }

    /// Hand the television to one product and remember that it was asked for.
    ///
    /// The order is the point, in both directions: whoever is holding the
    /// display lets go before the other one reaches for it, because DRM master
    /// cannot be held twice and the loser of a race does not degrade, it fails.
    /// Handing it to MediaBox goes through the ordinary surface switch, whose
    /// units already declare the interlock; handing it back stops every
    /// MediaBox surface first and only then starts the other product.
    ///
    /// The preference is written before the move rather than after, so a box
    /// that loses power midway comes back as the thing that was asked for.
    pub async fn set_display_owner(
        &self,
        wanted: crate::owner::DisplayOwner,
    ) -> Result<Value, crate::lifecycle::LifecycleError> {
        crate::owner::write(wanted).map_err(|error| {
            crate::lifecycle::LifecycleError::Failed(format!(
                "{} yazılamadı: {error}",
                crate::owner::OWNER_FILE
            ))
        })?;
        match wanted {
            crate::owner::DisplayOwner::MediaBox => {
                self.switch_surface(Surface::Ui).await?;
            }
            crate::owner::DisplayOwner::ScreenBridge => {
                self.surface.switch(Surface::Idle).await?;
                let output =
                    crate::lifecycle::systemctl(&["start", crate::owner::SCREENBRIDGE_UNIT])
                        .await?;
                if !output.status.success() {
                    return Err(crate::lifecycle::LifecycleError::Failed(
                        String::from_utf8_lossy(&output.stderr).trim().to_string(),
                    ));
                }
            }
        }
        Ok(self.display_owner_status().await)
    }

    /// Create a media session and put it on the television.
    ///
    /// The ordering is the whole point of routing this through the daemon: the
    /// television's previous film session is torn down first (`FILM_OWNERS`;
    /// an unheld preview is the worker's to reap), the display is taken back from the UI, and
    /// only then is Kodi asked to open the URL the media core produced. A
    /// failure anywhere after the session exists stops that session, so a
    /// refused `Player.Open` never leaves an ffmpeg running with no reader.
    /// Open it in the interface's own player.
    ///
    /// No display changes hands: the player is a window of the same
    /// compositor the catalogue is drawn on, so the film appears in front of
    /// the page it was chosen from and Back puts the page back.
    /// How the player will run the sound -- the sound plan the launcher
    /// renders, less passthrough and the encoder while the film is timed to
    /// the display (the launcher drops both then) -- and "Tercih edilen ses
    /// dili". The worker chooses the audio track by it and says what becomes
    /// of it.
    fn here_audio(&self) -> crate::media::HereAudio {
        let plan = self.audio.now().2;
        let timed = self.output.display_sync();
        crate::media::HereAudio {
            passthrough: if timed {
                Vec::new()
            } else {
                plan.passthrough.iter().map(|codec| codec.mpv().to_string()).collect()
            },
            ac3_encode: if timed { None } else { plan.ac3_encode },
            language: Some(self.subtitles.preferences().audio_language()),
            hdr_formats: self.output.hdr_film_formats(),
        }
    }

    async fn play_here(
        &self,
        url: Option<String>,
        stream: Option<Value>,
        start_seconds: u64,
        title: Option<String>,
        duration_seconds: Option<u64>,
        watch: Option<mediabox_core::WatchRef>,
    ) -> Response {
        if url.is_none() && stream.is_none() {
            return Response::failure("INVALID_REQUEST", "url veya stream alanı gerekli");
        }
        // Where a film is held for its display, the one playing now leaves its
        // own to this one: opened before the start, which calls off another
        // that is still being opened and has the same to leave.
        let mut opening = self.output.hdr_film_formats().is_some().then(|| self.output.film_opening());
        let starting = self.playback.begin_start();
        // The source column's mark of the stream, kept once it plays.
        let played = stream.as_ref().and_then(|stream| stream.get("playedKey")).cloned();
        // Whatever was playing is over, here or on Kodi.
        self.stop_here(crate::playback::Intent::Replace).await;
        self.stop_film_sessions().await;

        let here = self.here_audio();
        // The display is set for the film's colours before it is let go
        // (`follow_held_film`).
        let own_colours = here.hdr_formats.is_some();
        let again = here.hdr_formats.as_ref().is_some_and(Vec::is_empty).then(|| stream.clone());
        let mut created =
            while_opening(&mut opening, &starting, self.media.session_start_here(url.as_deref(), stream, start_seconds, &here))
                .await;
        // Refused for its HDR while the display had not been read: asked again
        // if it has been since, and otherwise that is what is said. Only a
        // profile that leaves HDR to the display gives that reason.
        if let (Some(stream), Err(error)) = (again, &created)
            && error.to_string().contains("HDR_FORMAT_UNSUPPORTED")
            && !starting.called_off()
        {
            let here = self.here_audio();
            if here.hdr_formats.as_ref().is_some_and(|formats| !formats.is_empty()) {
                let asked = self.media.session_start_here(url.as_deref(), stream, start_seconds, &here);
                created = while_opening(&mut opening, &starting, asked).await;
            }
        }
        if let Err(error) = &created
            && error.to_string().contains("HDR_FORMAT_UNSUPPORTED")
            && !self.output.display_read()
        {
            return Response::failure("DISPLAY_NOT_READ", DISPLAY_NOT_READ);
        }
        let session = match created {
            Ok(value) => value,
            Err(error) => {
                // A request this end gave up on may still be answered at the
                // other: the worker finishes its probe and creates the session,
                // held by the player, with an id nobody was told. Measured on
                // the Plus on 2026-10-16: created 17 s after the timeout, and
                // still held the next afternoon.
                tokio::spawn(sweep_stray_sessions(
                    Arc::clone(&self.media),
                    Arc::clone(&self.playback),
                    crate::playback::PlayerKind::Here,
                    STRAY_SWEEP_TICK,
                    STRAY_SWEEP_WINDOW,
                ));
                return Response::failure("MEDIA_WORKER_ERROR", error.to_string());
            }
        };
        let session_id = session
            .get("sessionId")
            .or_else(|| session.get("id"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if session_id.is_empty() {
            return Response::failure("MEDIA_WORKER_ERROR", "medya oturumu kimlik üretmedi");
        }
        // Back while the worker was opening the source: the session it made
        // goes, and nothing is put on the television.
        if starting.called_off() {
            self.stop_session(&session_id).await;
            return called_off();
        }
        // What Kodi would be given if the film is handed over later.
        let source = session
            .pointer("/handoff/kodiPlaybackUrl")
            .or_else(|| session.get("playbackUrl"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        // And where it comes from, which is not always the same thing: when
        // the film needs a transform, the address above is this core's own
        // proxy and only the upstream one can be given to a second player.
        let origin = session
            .pointer("/handoff/resolvedInput")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| url.clone())
            .unwrap_or_default();

        let local = self.media.session_url(&session_id);
        let subtitle_watch = watch.clone();
        let watch_kept = watch.clone();
        let playing = Playing {
            content: crate::player::Playback::Film { session_id: session_id.clone(), source: source.clone(), origin },
            title: title.filter(|title| !title.trim().is_empty()),
            duration: duration_seconds.filter(|seconds| *seconds > 0),
        };
        let kept = own_colours.then(|| playing.clone());
        let display_sync = self.output.display_sync();
        let audio_track = player_audio_track(&session);
        // Said before the player runs: its first picture, and that picture's
        // HDR, can be there before anything after this line is.
        let mut deciding = None;
        if let Err(error) = self
            .player
            .start(&local, start_seconds, playing, display_sync, audio_track, None, |film| {
                deciding = Some(self.output.film_deciding(film));
                if let Some(opening) = opening.as_mut() {
                    opening.numbered();
                }
            })
            .await
        {
            self.stop_session(&session_id).await;
            return Response::failure("PLAYER_FAILED", error);
        }
        // ... or while the player was being started.
        if starting.called_off() {
            self.player.stop().await;
            self.stop_session(&session_id).await;
            return called_off();
        }
        let film = self.playback.begin(crate::playback::Start {
            player: crate::playback::PlayerKind::Here,
            content: crate::playback::Content::Film { watch, session: Some(session_id.clone()) },
            duration: duration_seconds,
            position: start_seconds,
        });
        // It plays: the one last used of the title's video, in the order the
        // supervisor numbered it (`film`).
        if let (Some(played), Some(watch)) = (played, watch_kept.as_ref()) {
            let account = session.get("account").cloned().unwrap_or(Value::Null);
            tell_played(&self.media, watch.clone(), played, account, film);
        }
        tokio::spawn(crate::playback::follow_mpv(
            Arc::clone(&self.playback),
            Arc::clone(&self.player),
            film,
            self.player.film(),
            None,
        ));
        if let Some(kept) = kept
            && let Some(deciding) = deciding.take()
        {
            let told = crate::held_film::told(&session);
            let record = crate::film_record::FilmRecord {
                url: local,
                film: deciding.film(),
                playing: film,
                session_id: session_id.clone(),
                source,
                origin: kept.origin().unwrap_or_default().to_string(),
                title: kept.title,
                duration: kept.duration,
                position: start_seconds,
                watch: subtitle_watch.clone(),
                display_sync,
                told: told.curve.map(str::to_string),
                matrix: told.matrix,
                dvb_hlg: told.dvb_hlg,
                probed: probed_rate(&session),
                held: true,
                shown: None,
            };
            tokio::spawn(crate::held_film::follow_held_film(
                HeldFilm::new(Arc::clone(&self.player), Arc::clone(&self.output), deciding, opening.take(), record),
                Arc::clone(&self.playback),
            ));
        } else {
            tokio::spawn(follow_film(
                Arc::clone(&self.player),
                Arc::clone(&self.output),
                deciding.as_ref().map_or_else(|| self.player.film(), crate::output::FilmDeciding::film),
                None,
                probed_rate(&session),
                deciding,
            ));
        }
        self.subtitles
            .begin(self.player.film(), session_id.clone(), subtitle_watch, duration_seconds);
        Response::success(json!({
            "playing": "here",
            "film": film,
            "sessionId": session_id,
            "startSeconds": start_seconds,
        }))
    }

    /// At start, before anybody is served: the film a daemon before this one
    /// left playing, taken up where it is -- its picture, its sound and Back
    /// go on, and the display stays as it was set for it. True when there is
    /// one: the interface then has the display already.
    ///
    /// Only on a source whose display is set for each film
    /// (`OutputLink::hdr_film_resizes`): there the kept setting, put back
    /// under a film nobody remembers, takes its picture away.
    pub async fn adopt_film(&self) -> bool {
        // No board does: not so much as a file is looked for there.
        if !cfg!(target_arch = "x86_64") {
            return false;
        }
        let stack = mediabox_platform::Stack::discover(&mediabox_platform::Roots::system());
        stack.source.caps.hdr_film_resizes && self.take_up(self.player.records().read()).await
    }

    pub(crate) async fn take_up(&self, record: Option<crate::film_record::FilmRecord>) -> bool {
        let record = match record {
            Some(record) if self.player.plays(&record.url).await => record,
            other => {
                self.lost_film(other).await;
                return false;
            }
        };
        let (film, playing) = (record.film, record.playing);
        eprintln!("mediaboxd-rs: film {film}: playing since before this start; taken up, held={}", record.held);
        self.player.adopt(&record).await;
        if let Some(shown) = record.shown {
            self.output.film_adopted(film, shown.hdr, shown.cadence);
        }
        let position = self.player.position().await.unwrap_or(record.position);
        self.playback.adopt(playing, crate::playback::Start {
            player: crate::playback::PlayerKind::Here,
            content: crate::playback::Content::Film {
                watch: record.watch.clone(),
                session: Some(record.session_id.clone()),
            },
            duration: record.duration,
            position,
        });
        tokio::spawn(crate::playback::follow_mpv(
            Arc::clone(&self.playback),
            Arc::clone(&self.player),
            playing,
            film,
            None,
        ));
        let (session, watch, duration) = (record.session_id.clone(), record.watch.clone(), record.duration);
        if record.held {
            self.subtitles.begin(film, session, watch, duration);
        } else {
            self.subtitles.adopt(film, session, watch, duration);
        }
        tokio::spawn(crate::held_film::follow_held_film(
            HeldFilm::taken_up(Arc::clone(&self.player), Arc::clone(&self.output), record),
            Arc::clone(&self.playback),
        ));
        true
    }

    /// The player a daemon before this one left, where its film cannot be
    /// taken up: there is no record of it, or another film's, or it does not
    /// answer. Nobody could follow it or stop it later, so it does not stay,
    /// whether it answers or not; whoever watched is told, and the worker's
    /// sessions are let go.
    async fn lost_film(&self, record: Option<crate::film_record::FilmRecord>) {
        if self.player.unit_lives().await {
            // Its own word first; the record's only for one that is silent.
            let address = self.player.property("path").await;
            let number = match self.player.film_number().await {
                None if address.is_none() => record.as_ref().map(|record| record.playing),
                said => said,
            };
            eprintln!("mediaboxd-rs: a player nobody follows is running (film {number:?}); stopped");
            self.player.stop().await;
            if let Some(number) = number {
                self.playback.lost(number, "Denetim hizmeti yeniden başladı ve film sürdürülemedi.");
            }
            if let Some(session) = address.as_ref().and_then(Value::as_str).and_then(proxy_session) {
                self.stop_session(&session).await;
            }
        }
        if let Some(record) = record {
            self.stop_session(&record.session_id).await;
        }
        self.player.records().clear();
    }

    /// Live channel `epoch` (`service_id`) opened in the player: its display
    /// matched to the stream before it is let go (`live_gate`), in the
    /// background -- a newer channel ends it.
    fn open_live_gate(&self, rid: u64, epoch: u64, service_id: u16, playing: u64) {
        let io = self.live_gate(epoch, service_id, playing);
        tokio::spawn(async move {
            let started = std::time::Instant::now();
            mediabox_core::timeline!("gate-task", "rid={rid} epoch={epoch} film={} sid={service_id}", io.film);
            let end = crate::live_gate::open_channel(&io).await;
            mediabox_core::timeline!(
                "gate-end",
                "rid={rid} epoch={epoch} end={} ms={}",
                format!("{end:?}").replace(' ', ""),
                started.elapsed().as_millis()
            );
            if let crate::live_gate::End::Failed(code) = end {
                eprintln!("mediaboxd-rs: live channel {service_id} (epoch {epoch}) not opened: {code}");
            }
        });
    }

    fn live_gate(&self, epoch: u64, service_id: u16, playing: u64) -> LiveGate {
        LiveGate {
            player: Arc::clone(&self.player),
            output: Arc::clone(&self.output),
            live: Arc::clone(&self.live),
            playback: Arc::clone(&self.playback),
            live_change: Arc::clone(&self.live_change),
            film: self.player.film(),
            playing,
            epoch,
            service_id,
        }
    }

    /// The setting's plan on the devices found now tried as a change of the
    /// sound, in the background (`audio::reroute`): what a channel's start
    /// or change does for a route that was not put in force before.
    fn retry_route(&self) {
        let (audio, player, kodi) = (Arc::clone(&self.audio), Arc::clone(&self.player), Arc::clone(&self.kodi));
        tokio::spawn(async move { crate::audio::reroute(&audio, &*player, &kodi).await });
    }

    /// Live television here: one service of the receiver (or of its
    /// recording), in the interface's own player. Started in a film's order
    /// (`play_here`) and with Back having the same last word over it; what it
    /// has not got is a worker session, an account record or a Kodi handover.
    async fn play_live(
        &self,
        service_id: u16,
        source: mediabox_core::LiveSource,
        title: Option<String>,
    ) -> Response {
        if let Err(error) = source.validate() {
            return Response::failure("INVALID_REQUEST", error);
        }
        // This request on the timeline: every process's events after it,
        // up to the next one, are its opening.
        let rid = mediabox_core::timeline::now_ns();
        mediabox_core::timeline!("request", "rid={rid} sid={service_id}");
        let starting = self.playback.begin_start();
        let _change = self.live_change.lock().await;
        mediabox_core::timeline!(
            "request-locked",
            "rid={rid} reuse={}",
            u8::from(self.live.can_reuse(&source))
        );
        if starting.called_off() {
            return called_off_live(rid, "lock");
        }
        let here = crate::playback::PlayerKind::Here;
        // The channel already playing here, asked for again (a second press,
        // the web interface and the television both): nothing to open.
        if let Some(film) = self.playback.current(here)
            && self.playback.live(here) == Some(service_id)
            && self.live.can_reuse(&source)
            && self.player.answers().await
        {
            return Response::success(json!({
                "playing": "here",
                "film": film,
                "live": service_id,
                "continued": true,
            }));
        }
        // Live television already playing here: the next channel opens in
        // the same player. Its picture plane, its decoder and its sound
        // device stay; only the receiver's selection and the player's stream
        // change. A new player each time stopped and restarted the sound over
        // HDMI, and the receiver behind the television (its optical output, a
        // sound system) lost the start of every channel.
        if self.live.can_reuse(&source)
            && let Some(film) = self.playback.current(here)
            && self.playback.live(here).is_some()
            && self.player.answers().await
        {
            // A newer channel asked for while this one opens takes over at
            // once, as Android's tuner session does (TunerSessionWorker:
            // a tune drops what is pending and the middle ones are skipped
            // "to change to the last requested channel quickly"); before,
            // this one held the lock until its picture was up, and every
            // channel pressed through was shown in turn.
            match self
                .live
                .switch(rid, service_id, &source, true, || starting.called_off())
                .await
            {
                Err(error) if error == crate::live::CALLED_OFF => {
                    return called_off_live(rid, "switch");
                }
                Ok(()) => {
                    let fifo = self.live.fifo().display().to_string();
                    let title = title.clone().filter(|title| !title.trim().is_empty());
                    let epoch = self.player.next_epoch();
                    mediabox_core::timeline!("loadfile", "rid={rid} path={fifo} epoch={epoch}");
                    let loaded = self.player.reload_live(&fifo, service_id, title, epoch).await;
                    mediabox_core::timeline!(
                        "loadfile-done",
                        "rid={rid} ok={}",
                        u8::from(loaded.is_ok())
                    );
                    match loaded {
                        Ok(()) => {
                            self.playback.relabel_live(film, service_id);
                            self.retry_route();
                            // The display follows a channel whose rate is not
                            // the last one's before its first picture is
                            // shown (`live_gate`); the same rate lets it go
                            // at once. In the background: a newer channel
                            // takes over at once.
                            self.open_live_gate(rid, epoch, service_id, film);
                            self.live.playing();
                            return Response::success(json!({
                                "playing": "here",
                                "film": film,
                                "live": service_id,
                                "continued": true,
                            }));
                        }
                        Err(error) => {
                            eprintln!("mediaboxd-rs: live channel {service_id}: the running player did not open it ({error}); starting the player again");
                        }
                    }
                }
                Err(error) => {
                    eprintln!("mediaboxd-rs: live channel {service_id} not opened in the running player ({error})");
                }
            }
        }
        // A channel of the multiplex the receiver is already on: the
        // receiver stays, warm, and only the player is new. What a cold
        // start costs -- the receiver's process, the demodulator's 3.5 s
        // patch, the tune and the lock, 6 s in all on the Plus -- is not paid
        // again, and the display keeps its mode through the change.
        let warm = self.live.can_reuse(&source);
        let switched = if warm {
            self.output.content_handover();
            self.stop_here_keeping_receiver(crate::playback::Intent::Replace).await;
            // A new FIFO for the new player, named in the same selection the
            // receiver acts on: the name remembered here could be one the
            // receiver no longer writes (measured 2026-10-24: the interface
            // restarted, the receiver with it, and the player was started on
            // live-83.ts while the receiver wrote live.ts -- no picture).
            match self
                .live
                .switch(rid, service_id, &source, true, || starting.called_off())
                .await
            {
                Err(error) if error == crate::live::CALLED_OFF => {
                    return called_off_live(rid, "handover-switch");
                }
                Ok(()) => true,
                Err(error) => {
                    eprintln!("mediaboxd-rs: live channel change without a restart failed ({error}); starting the receiver again");
                    self.output.content_handover_failed();
                    false
                }
            }
        } else {
            false
        };
        if !switched {
            // Whatever was playing is over, here or on Kodi -- a film, or the
            // receiver on another service, whose cleanup is waited for.
            self.stop_here(crate::playback::Intent::Replace).await;
            self.stop_film_sessions().await;
            mediabox_core::timeline!("receiver-start", "rid={rid}");
            if let Err(error) = self.live.start(service_id, &source).await {
                return Response::failure("LIVE_FAILED", error);
            }
            mediabox_core::timeline!("receiver-up", "rid={rid}");
        }
        if starting.called_off() {
            self.live.stop().await;
            return called_off_live(rid, "receiver-start");
        }
        let playing = Playing {
            content: crate::player::Playback::Live { service_id },
            title: title.filter(|title| !title.trim().is_empty()),
            duration: None,
        };
        // The output's mode first, the decoders after, as a set-top box (and
        // Kodi) does. Started first and held while the display was matched,
        // the player opened its sound device on the old mode, lost it with the
        // mode change and either never got it back or, given it back late,
        // played a second behind the broadcast for the rest of the channel:
        // what it buffered while held (Plus, 2026-10-24). The channel's rate
        // is the one it had last time, or what the receiver reads from the
        // stream's SPS, which comes with the first GOP.
        //
        // Waited for while the receiver comes up (its boot, the lock), then
        // for up to 3 s of stream: nothing is lost by it, since the player
        // shows nothing before the first key frame and the SPS comes with
        // it. Given up on after 3 s in all, a channel's mode changed under
        // its first picture (TRT ULTRA, HEVC, cold, 2026-10-25).
        let film_next = self.player.film() + 1;
        let mut cadence = self.live.known_rate(service_id).and_then(mediabox_core::Cadence::from_fps);
        let mut streaming_since: Option<std::time::Instant> = None;
        for _ in 0..200 {
            if cadence.is_some() || starting.called_off() {
                break;
            }
            cadence = self.live.stream_rate(service_id).and_then(mediabox_core::Cadence::from_fps);
            let coming_up = matches!(
                self.live.receiver_state().as_deref(),
                Some("starting" | "waiting_for_player" | "tuning" | "reconnecting")
            );
            if cadence.is_none()
                && !coming_up
                && streaming_since.get_or_insert_with(std::time::Instant::now).elapsed() > std::time::Duration::from_secs(3)
            {
                break;
            }
            if cadence.is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
        mediabox_core::timeline!(
            "mode-match",
            "rid={rid} cadence={}",
            format!("{cadence:?}").replace(' ', "")
        );
        if let Some(cadence) = cadence {
            match self.output.content_start_request(film_next, cadence) {
                Ok((chosen, request)) if !chosen.applied => {
                    for _ in 0..50 {
                        if starting.called_off() || self.output.content_progress(request) != crate::output::ContentProgress::Pending {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                    // Committed before the player opens its sound device:
                    // the device opens on it (`PlayerManager::start`).
                    if self.output.content_progress(request) == crate::output::ContentProgress::Applied {
                        self.player.mode_applied(self.output.mode_generation());
                    }
                }
                Ok(_) => {}
                Err(why) => eprintln!("mediaboxd-rs: live channel {service_id}: display not matched: {why}"),
            }
        }
        if starting.called_off() {
            self.live.stop().await;
            return called_off_live(rid, "mode-match");
        }
        let fifo = self.live.fifo().display().to_string();
        let epoch = self.player.next_epoch();
        mediabox_core::timeline!("player-start", "rid={rid} path={fifo} epoch={epoch}");
        // Started on the sound plan in force, the route's own, and the
        // route applied only once the player says that plan's device is the
        // one it has open; no change of the sound in between.
        let started = self
            .player
            .start_live(&self.audio, &fifo, playing, self.output.display_sync(), epoch, || starting.called_off())
            .await;
        mediabox_core::timeline!(
            "player-started",
            "rid={rid} ok={}",
            u8::from(started.is_ok())
        );
        if let Err(error) = started {
            self.live.stop().await;
            if starting.called_off() {
                return called_off_live(rid, "player-start");
            }
            return Response::failure("PLAYER_FAILED", error);
        }
        // A route its change could not put in force -- a headset that would
        // not open, still found -- is tried again on the new player, as a
        // change of its own: the player plays the route meanwhile.
        self.retry_route();
        if starting.called_off() {
            self.player.stop().await;
            self.live.stop().await;
            return called_off_live(rid, "player-start");
        }
        let film = self.playback.begin(crate::playback::Start {
            player: crate::playback::PlayerKind::Here,
            content: crate::playback::Content::Live { service_id },
            duration: None,
            position: 0,
        });
        self.live.playing();
        // Its pictures are held until the display shows the stream's rate.
        self.open_live_gate(rid, epoch, service_id, film);
        let here = self.player.film();
        tokio::spawn(crate::playback::follow_mpv(
            Arc::clone(&self.playback),
            Arc::clone(&self.player),
            film,
            here,
            Some(Arc::clone(&self.live)),
        ));
        tokio::spawn(follow_film(Arc::clone(&self.player), Arc::clone(&self.output), here, Some(Arc::clone(&self.live)), None, None));
        tokio::spawn(follow_live(
            Arc::clone(&self.live),
            Arc::clone(&self.player),
            Arc::clone(&self.playback),
            film,
            here,
        ));
        Response::success(json!({
            "playing": "here",
            "film": film,
            "live": service_id,
        }))
    }

    /// Hand what is playing here to Kodi, at the second it had reached.
    ///
    /// Hand the film over by giving Kodi the source, and nothing else.
    ///
    /// Kodi is a player. It resolves, probes, seeks and decodes; the one thing
    /// it will not do is read a pipe somebody else is holding. Both of the
    /// ways this went wrong were ways of forgetting that.
    ///
    /// It used to end the session and ask the media core for a new one with
    /// `playing.source` as the source -- and that address is the core's own
    /// loopback, which it refuses by design:
    ///
    ///   POST /media/session -> 400
    ///   INVALID_REQUEST: loopback sources are only allowed for the
    ///   configured streaming server
    ///
    /// Because resolving and the handover ran at the same time, Kodi had
    /// already been started when the refusal came back: it lived 73 ms, the
    /// interface came back and the film was gone with no reason shown -- the
    /// notice belongs to the interface, which the handover restarts.
    ///
    /// Handing that same address to Kodi to *open* is no better, and it is
    /// the failure that looked like success. The transform is one ffmpeg
    /// writing one pipe, and Kodi opens a URL several times before it plays
    /// it -- mime type, CurlFile, file cache. Whichever reader ends up
    /// playing is not the one that got the container's header, so its ffmpeg
    /// probes bytes from the middle of a cluster:
    ///
    ///   Input #0, ac3, from 'http://127.0.0.1:8790/media/session/5b04df...'
    ///
    /// Kodi played the sound and showed no picture, with the session's id
    /// where the film's name belongs and no duration at all.
    ///
    /// So Kodi is given an address it can own. Measured on the Ultra, same
    /// remux, handed over as the source instead:
    ///
    ///   Input #0, matroska,webm, from 'https://.../To.Rome.with.Love.2012
    ///     .1080p.BluRay.REMUX.AVC.MULTi.DTS-HD.MA.5.1-4K4U.mkv'
    ///   duration 1:51:48, audio dtshd_ma 6ch, video on plane 75 as NV12
    ///
    /// -- the whole film, the real length, and Kodi decoding the DTS-HD the
    /// core would have transcoded for a lesser player.
    async fn handoff_to_kodi(&self) -> Response {
        let Some(playing) = self.player.playing().await else {
            return Response::failure("NOTHING_PLAYING", "burada oynayan bir şey yok");
        };
        // Asked before the player is stopped, because afterwards there is
        // nobody to ask.
        let at = self.player.position().await.unwrap_or(0);
        let crate::player::Playback::Film { source, origin, .. } = &playing.content else {
            return Response::failure("LIVE_NOT_HANDED_OVER", "canlı yayın Kodi'ye aktarılamaz");
        };
        if source.is_empty() {
            return Response::failure("NO_SOURCE", "bu kaynağın Kodi için adresi yok");
        }

        // Which address Kodi is given. Never one of ours: that is a live pipe
        // and Kodi is not a reader it can serve. When the film here is going
        // through one, Kodi gets the source instead and does its own work --
        // which for this remux means decoding DTS-HD MA itself, measured
        // below.
        let address = if is_proxy_address(source) {
            if origin.is_empty() {
                return Response::failure(
                    "NO_SOURCE",
                    "bu kaynak dönüştürülerek oynuyor ve Kodi için ayrı bir adresi yok",
                );
            }
            origin.clone()
        } else {
            source.clone()
        };

        // Nothing here belongs to Kodi, so all of it goes: the player and the
        // transform it was reading. The film itself goes on, and so does what
        // the account is told about it.
        let watch = self
            .playback
            .current(crate::playback::PlayerKind::Here)
            .and_then(|film| self.playback.watch(film));
        self.stop_here(crate::playback::Intent::Handover).await;

        let surface = match self.switch_surface(Surface::Kodi).await {
            Ok(status) => status,
            Err(error) => {
                let _ = self.switch_surface(Surface::Ui).await;
                return Response::failure("SURFACE_ERROR", error.to_string());
            }
        };
        if let Err(error) = self.await_kodi().await {
            let _ = self.switch_surface(Surface::Ui).await;
            return Response::failure("KODI_UNAVAILABLE", error);
        }
        match self.kodi.open(&address, at).await {
            Ok(_) => {
                self.follow_kodi(watch, None, playing.duration, at);
                Response::success(json!({
                    "playing": "kodi",
                    "surface": surface,
                    "playbackUrl": address,
                    "startSeconds": at,
                }))
            }
            Err(error) => {
                let _ = self.switch_surface(Surface::Ui).await;
                Response::failure("KODI_ERROR", error.to_string())
            }
        }
    }

    async fn play_on_kodi(
        &self,
        url: Option<String>,
        stream: Option<Value>,
        start_seconds: u64,
        watch: Option<mediabox_core::WatchRef>,
    ) -> Response {
        if url.is_none() && stream.is_none() {
            return Response::failure("INVALID_REQUEST", "url veya stream alanı gerekli");
        }
        let _starting = self.playback.begin_start();
        self.stop_film_sessions().await;
        let played = stream.as_ref().and_then(|stream| stream.get("playedKey")).cloned();

        // Resolving the stream and handing Kodi the display are independent
        // until the moment Kodi is asked to play, so they are done at the same
        // time rather than one after the other. Measured on the appliance: the
        // resolve is about six seconds of network — a debrid link and a probe —
        // and the handover about two and a half of stopping the interface and
        // starting Kodi. Run in sequence that is the whole eleven seconds
        // between pressing Play and seeing a picture; overlapped, the handover
        // is free.
        let resolve = async {
            match (url.as_deref(), stream) {
                (Some(url), _) => self.media.session_start_at(url, start_seconds).await,
                (None, Some(stream)) => {
                    self.media.session_start_stream(stream, start_seconds).await
                }
                (None, None) => unreachable!("guarded above"),
            }
        };
        let (created, handover) = tokio::join!(resolve, self.switch_surface(Surface::Kodi));
        let session = match created {
            Ok(value) => value,
            Err(error) => {
                // The display is already Kodi's by now, and Kodi with nothing
                // to play is not an answer: give the interface back so the
                // failure is read where it can be acted on.
                let _ = self.switch_surface(Surface::Ui).await;
                // As for a film here: a late answer is a session Kodi holds
                // and was never given.
                tokio::spawn(sweep_stray_sessions(
                    Arc::clone(&self.media),
                    Arc::clone(&self.playback),
                    crate::playback::PlayerKind::Kodi,
                    STRAY_SWEEP_TICK,
                    STRAY_SWEEP_WINDOW,
                ));
                return Response::failure("MEDIA_WORKER_ERROR", error.to_string());
            }
        };
        let session_id = session_id(&session).unwrap_or_default().to_string();
        // What Kodi opens: the source, resolved. The core is asked to resolve
        // and to say what is in the file; it is not asked to stand between
        // Kodi and the film. A transform it offers is for players that need
        // one -- the browser, and the interface's own -- and Kodi is not one
        // of those. See the note on `handoff_to_kodi` for what happens when
        // it is handed the transform instead.
        let resolved = session
            .pointer("/handoff/resolvedInput")
            .and_then(Value::as_str)
            .filter(|address| !address.is_empty())
            .map(str::to_owned);
        let kept = resolved.is_none().then(|| session_id.clone());
        let playback_url = match resolved {
            Some(address) => {
                // Nothing will read the transform, so it does not run.
                self.stop_session(&session_id).await;
                address
            }
            None => {
                let Some(address) = session
                    .pointer("/handoff/kodiPlaybackUrl")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    self.stop_session(&session_id).await;
                    return Response::failure(
                        "MEDIA_WORKER_ERROR",
                        "medya oturumu Kodi için oynatma URL'si üretmedi",
                    );
                };
                address
            }
        };

        let surface = match handover {
            Ok(status) => status,
            Err(error) => {
                self.stop_session(&session_id).await;
                return Response::failure("SURFACE_ERROR", error.to_string());
            }
        };
        if let Err(error) = self.await_kodi().await {
            self.stop_session(&session_id).await;
            return Response::failure("KODI_UNAVAILABLE", error);
        }
        match self.kodi.open(&playback_url, start_seconds).await {
            Ok(_) => {
                let told = watch.clone();
                let film = self.follow_kodi(watch, kept, None, start_seconds);
                // Kodi has it: the one last used of the title's video, in the
                // order the supervisor numbered it (`film`).
                if let (Some(played), Some(watch)) = (played, told) {
                    let account = session.get("account").cloned().unwrap_or(Value::Null);
                    tell_played(&self.media, watch, played, account, film);
                }
                Response::success(json!({
                    "session": session,
                    "surface": surface,
                    "playbackUrl": playback_url,
                    "startSeconds": start_seconds,
                }))
            }
            Err(error) => {
                self.stop_session(&session_id).await;
                Response::failure("KODI_ERROR", error.to_string())
            }
        }
    }
}

/// Where the control plane counts its runs (`this_run`).
const RUNS_FILE: &str = "/var/lib/mediabox/runs";

/// This run of the control plane, as the media core orders plays by it: a
/// number above every run's before it, counted on disk (and never below the
/// clock's seconds), and a play of a later run is a later play
/// (`tell_played`). Nothing when the count could not be kept: a number not
/// on disk could be another run's too, and plays are then not told.
fn this_run() -> Option<u64> {
    static RUN: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *RUN.get_or_init(|| {
        let kept = || -> std::io::Result<u64> {
            use std::io::Write;
            // No count yet is the first run; a count that cannot be read is
            // not taken for none.
            let before = match std::fs::read_to_string(RUNS_FILE) {
                Ok(text) => text.trim().parse::<u64>().map_err(|error| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, error)
                })?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
                Err(error) => return Err(error),
            };
            let seconds = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_secs());
            let run = (before + 1).max(seconds);
            // On disk before it is used: the file, its new name and the
            // directory that holds it.
            let partial = format!("{RUNS_FILE}.tmp");
            let mut file = std::fs::File::create(&partial)?;
            file.write_all(run.to_string().as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&partial, RUNS_FILE)?;
            let directory = std::path::Path::new(RUNS_FILE).parent().unwrap_or(std::path::Path::new("/"));
            std::fs::File::open(directory)?.sync_all()?;
            Ok(run)
        };
        match kept() {
            Ok(run) => Some(run),
            Err(error) => {
                eprintln!("mediaboxd-rs: this run's number was not kept, plays are not told: {error}");
                None
            }
        }
    })
}

/// A play accepted -- `film`, the supervisor's number for it, given as it
/// was accepted -- told to the media core with its place in the order plays
/// were accepted (this run, that number): told late, an earlier play does
/// not take a later one's place.
fn tell_played(media: &Arc<MediaClient>, watch: mediabox_core::WatchRef, played: Value, account: Value, film: u64) {
    let Some(run) = this_run() else { return };
    let media = Arc::clone(media);
    let order = json!({"run": run, "film": film});
    tokio::spawn(async move { media.stream_played(&watch, played, account, order).await });
}

/// Is this one of the media core's own session addresses?
///
/// Tested on the path rather than on the host: the core hands Kodi a loopback
/// rewrite of its own base URL, so the address the interface is playing and
/// the address Kodi is given are not spelled the same even though they are
/// the same proxy. `/media/session/<id>` is what they share.
fn is_proxy_address(address: &str) -> bool {
    reqwest::Url::parse(address)
        .map(|parsed| parsed.path().starts_with("/media/session/"))
        .unwrap_or(false)
}

/// The session one of those addresses is of.
fn proxy_session(address: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(address).ok()?;
    let id = parsed.path().strip_prefix("/media/session/")?.split('/').next()?;
    (!id.is_empty()).then(|| id.to_string())
}

/// A media session's id, as the core names it.
///
/// The core says `sessionId` (`MediaSession.as_dict`). Reading `id` instead
/// found nothing, so every sweep of the core's sessions stopped none of them,
/// and a session created for a request that had already timed out was held
/// by the player for as long as the worker ran.
fn session_id(session: &Value) -> Option<&str> {
    session
        .get("sessionId")
        .or_else(|| session.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

/// Who holds a session for the television's film. One film plays at a
/// time, here or on Kodi, so starting one -- or coming back from Kodi -- ends
/// these. A session nobody holds (`MediaSessionCreate`, a preview in the web
/// interface) is not the television's: the worker reaps it once nobody reads
/// it, and a film starting here does not end it.
const FILM_OWNERS: [&str; 2] = ["player", "kodi"];

/// How often, and for how long after a failed start, the core is looked at
/// for a session the player holds and is not playing. The worker refuses to
/// make a held session once the request's `answerBy` has passed (see
/// `MediaClient`), so a late one can only be the few milliseconds between that
/// check and the answer; the window is the 30 s timeout four times over.
const STRAY_SWEEP_TICK: std::time::Duration = std::time::Duration::from_secs(5);
const STRAY_SWEEP_WINDOW: std::time::Duration = std::time::Duration::from_secs(120);

/// The live sessions in a `GET /media/session` listing held by one of
/// `owners`, other than `keep`.
fn sessions_to_end<'a>(listing: &'a Value, owners: &[&str], keep: Option<&str>) -> Vec<&'a str> {
    let Some(sessions) = listing.get("sessions").and_then(Value::as_array) else {
        return Vec::new();
    };
    sessions
        .iter()
        .filter(|session| {
            let owner = session.get("owner").and_then(Value::as_str);
            let state = session.get("state").and_then(Value::as_str);
            owner.is_some_and(|owner| owners.contains(&owner))
                && matches!(state, Some("created" | "running"))
        })
        .filter_map(session_id)
        .filter(|id| Some(*id) != keep)
        .collect()
}

/// The owner the core records for sessions of `player`'s films.
/// A command only a person gives, whichever remote it came from. Films and
/// the waits they hold are not here: a film that begins says so itself, and
/// the next episode is nobody's press.
fn is_use(request: &Request) -> bool {
    matches!(
        request,
        Request::KodiPlayPause
            | Request::KodiStop
            | Request::KodiSeek { .. }
            | Request::KodiOpen { .. }
            | Request::ApplicationLaunch { .. }
            | Request::BrowserOpen { .. }
            | Request::SurfaceSwitch { .. }
            | Request::AudioVolume { .. }
            | Request::CecActiveSource
            | Request::CecWakeTv
            | Request::LivePlayHere { .. }
    )
}

fn owner_of(player: crate::playback::PlayerKind) -> &'static str {
    match player {
        crate::playback::PlayerKind::Here => "player",
        crate::playback::PlayerKind::Kodi => "kodi",
    }
}

/// End the sessions `player` holds and is not playing, for `window` and
/// until one whole look has been had after it.
///
/// Looked at every `tick`, and only between two readings of the starts that
/// agree with none under way: a film started meanwhile has a session before
/// it has a film, and is left alone. A look skipped for that is had again at
/// the next tick, past the window if need be (a start does not last; twice
/// the window is the most that is waited). The
/// film playing on `player` keeps its session; the other player's sessions
/// and those nobody holds are never touched. Returns how many were ended.
/// A start the viewer called off with Back, or a later start replaced.
fn called_off() -> Response {
    Response::failure("START_CALLED_OFF", "açılış geri alındı")
}

/// The audio track the worker chose, as mpv numbers it: mpv counts a file's
/// audio tracks from 1 in the order they are stored, which is the order of
/// `media.audio`. `None` leaves the choice to mpv (the file's default).
fn player_audio_track(session: &Value) -> Option<u32> {
    let chosen = session.pointer("/playback/audio/track/streamIndex")?.as_u64()?;
    let tracks = session.pointer("/media/audio")?.as_array()?;
    let position = tracks
        .iter()
        .position(|track| track.get("streamIndex").and_then(Value::as_u64) == Some(chosen))?;
    u32::try_from(position + 1).ok()
}

pub(crate) async fn sweep_stray_sessions(
    media: Arc<MediaClient>,
    playback: Arc<crate::playback::Supervisor>,
    player: crate::playback::PlayerKind,
    tick: std::time::Duration,
    window: std::time::Duration,
) -> usize {
    let owner = owner_of(player);
    let until = tokio::time::Instant::now() + window;
    let mut ended = 0;
    loop {
        tokio::time::sleep(tick).await;
        let before = playback.starts();
        let looked = match media.sessions().await {
            Ok(listing) => {
                let keep = playback.session(player);
                if before.1 != 0 || playback.starts() != before {
                    false
                } else {
                    for id in sessions_to_end(&listing, &[owner], keep.as_deref()) {
                        if media.session_stop(id).await.is_ok() {
                            eprintln!("mediaboxd-rs: media session {id} held by {owner} and not playing; ended");
                            ended += 1;
                        }
                    }
                    true
                }
            }
            // Nobody to ask is nothing to end; a worker that comes back has
            // started again with no sessions.
            Err(_) => true,
        };
        let now = tokio::time::Instant::now();
        if (looked && now >= until) || now >= until + window {
            return ended;
        }
    }
}

impl AppState {
    /// End the television's film sessions; see [`FILM_OWNERS`].
    async fn stop_film_sessions(&self) {
        let Ok(listing) = self.media.sessions().await else {
            return;
        };
        for id in sessions_to_end(&listing, &FILM_OWNERS, None) {
            let _ = self.media.session_stop(id).await;
        }
    }

    /// End the film playing here, for `intent`: the player, and then the
    /// film's record -- which writes the account and lets the session go.
    /// Decided here rather than waiting for the player's own word, which may
    /// never come from a player that is already gone.
    async fn stop_here(&self, intent: crate::playback::Intent) -> Option<crate::player::Playing> {
        self.stop_here_with(intent, false).await
    }

    /// The player only: a warm receiver stays for the channel after it.
    async fn stop_here_keeping_receiver(&self, intent: crate::playback::Intent) -> Option<crate::player::Playing> {
        self.stop_here_with(intent, true).await
    }

    async fn stop_here_with(&self, intent: crate::playback::Intent, keep_receiver: bool) -> Option<crate::player::Playing> {
        let film = self.playback.current(crate::playback::PlayerKind::Here);
        let live = !keep_receiver && self.playback.live(crate::playback::PlayerKind::Here).is_some();
        if !keep_receiver {
            self.output.content_handover_failed();
        }
        if let Some(film) = film {
            self.playback.intend(film, intent);
        }
        // Its follower sees `player.film()` move on here and leaves the
        // receiver alone (`playback::follow_mpv`).
        let stopped = self.player.stop().await;
        // Live television: the receiver goes with its player, and is waited
        // for -- its cleanup (22 kHz off, the LNB pins restored, MPEG out
        // off, the demodulator halted, the USB interface released) runs
        // before anything else starts. It is not kept in standby: booted and
        // locked, it went on powering the LNB with nobody watching, and the
        // LNB is shared, through a power-pass splitter, with the
        // television's own tuner (2026-10-25).
        if live || (!keep_receiver && stopped.as_ref().is_some_and(|playing| playing.live().is_some())) {
            self.live.stop().await;
        }
        match (film, &stopped) {
            (Some(film), _) => {
                self.playback.finish(film, crate::playback::Signal::Gone);
            }
            // A player nobody is following: its session still goes.
            (None, Some(playing)) => {
                if let Some(session_id) = playing.session_id() {
                    self.stop_session(session_id).await;
                }
            }
            (None, None) => {}
        }
        stopped
    }

    /// A film has started in Kodi: follow it until Kodi says how it ended.
    fn follow_kodi(
        &self,
        watch: Option<mediabox_core::WatchRef>,
        session: Option<String>,
        duration: Option<u64>,
        position: u64,
    ) -> u64 {
        let film = self.playback.begin(crate::playback::Start {
            player: crate::playback::PlayerKind::Kodi,
            content: crate::playback::Content::Film { watch, session },
            duration,
            position,
        });
        tokio::spawn(crate::playback::follow_kodi(
            Arc::clone(&self.playback),
            Arc::clone(&self.kodi),
            self.kodi_events,
            film,
        ));
        film
    }

    async fn stop_session(&self, id: &str) {
        if !id.is_empty() {
            let _ = self.media.session_stop(id).await;
        }
    }

    /// Kodi has just been started by systemd; its JSON-RPC listener comes up a
    /// few seconds after the process does.
    async fn await_kodi(&self) -> Result<(), String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut last = "Kodi JSON-RPC yanıt vermedi".to_string();
        while std::time::Instant::now() < deadline {
            match self.kodi.ping().await {
                Ok(true) => return Ok(()),
                Ok(false) => last = "Kodi JSON-RPC beklenmeyen yanıt verdi".into(),
                Err(error) => last = error.to_string(),
            }
            tokio::time::sleep(std::time::Duration::from_millis(750)).await;
        }
        Err(last)
    }

    async fn status(&self) -> SystemStatus {
        let kodi = self.kodi.status().await;
        let cec = self.cec.status();
        let system = system_snapshot();
        let media = match self.media.status().await {
            Ok(value) => value,
            Err(error) => {
                json!({"available":false,"error":{"code":"MEDIA_WORKER_UNAVAILABLE","message":error.to_string()}})
            }
        };
        let input_devices = mediabox_input::enumerate()
            .into_iter()
            .filter_map(|item| serde_json::to_value(item).ok())
            .collect();
        let services = vec![
            ServiceHealth {
                name: "mediaboxd-rs".into(),
                healthy: true,
                detail: None,
            },
            ServiceHealth {
                name: "kodi".into(),
                healthy: kodi.jsonrpc_reachable,
                detail: kodi.error.clone(),
            },
            ServiceHealth {
                name: "cec".into(),
                // Off by choice is not a fault.
                healthy: cec.available || !cec.settings.enabled,
                detail: cec.error.clone(),
            },
            ServiceHealth {
                name: "media-worker".into(),
                healthy: media.get("available").and_then(Value::as_bool) != Some(false),
                detail: media
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            },
        ];
        SystemStatus {
            version: env!("CARGO_PKG_VERSION").into(),
            hostname: string_field(&system, "hostname"),
            kernel: string_field(&system, "kernel"),
            architecture: std::env::consts::ARCH.into(),
            uptime_seconds: system
                .get("uptime_seconds")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            input_mode: self.input.mode(),
            input_devices,
            services,
            kodi,
            cec,
            media,
            surface: self.surface.status().await,
            leds: self.leds.status(),
            output: self.output.status(),
            fan: self.fan.status(),
            ethernet: self.ethernet.status(),
            audio: self.audio_status().await,
            live_receiver: self.live.receiver_settings(),
            power: self.power.status(self.can_sleep()),
        }
    }

    /// Sound as it is now: the devices, the kept setting, the plan in force
    /// -- the route, not what the setting would mean on the devices now,
    /// which differ while a change the player did not take is tried again
    /// -- what the film playing is sending, and a failed state if a change
    /// left one.
    async fn audio_status(&self) -> mediabox_core::AudioStatus {
        let audio = Arc::clone(&self.audio);
        let looked = tokio::task::spawn_blocking(move || {
            let (setting, devices, candidate) = audio.now();
            let plan = audio.route().map(|route| route.plan().clone()).unwrap_or(candidate);
            (setting, devices, plan, audio.fault())
        });
        let (setting, devices, plan, fault) = match looked.await {
            Ok(now) => now,
            Err(error) => {
                return mediabox_core::AudioStatus {
                    error: Some(error.to_string()),
                    ..Default::default()
                };
            }
        };
        mediabox_core::AudioStatus {
            setting,
            devices,
            plan: Some(plan),
            stream: self.player.audio_stream().await,
            error: fault,
        }
    }
}

fn string_field(value: &Value, field: &str) -> String {
    value
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string()
}

async fn cec_action<F>(runtime: &CecRuntime, action: F) -> Response
where
    F: FnOnce(&Adapter) -> Result<(), mediabox_cec::CecError> + Send + 'static,
{
    // The daemon's own lock, whatever an interface drew: with CEC off the
    // adapters are released, and nothing is sent even if one were not.
    if !runtime.policy.enabled() {
        return Response::failure("CEC_DISABLED", CEC_DISABLED);
    }
    let adapter = match runtime.adapter() {
        Ok(adapter) => adapter,
        Err(why) => return Response::failure("CEC_UNAVAILABLE", why),
    };
    match tokio::task::spawn_blocking(move || action(&adapter)).await {
        Ok(Ok(())) => Response::success(json!({"transmitted":true})),
        Ok(Err(error)) => Response::failure("CEC_ERROR", error.to_string()),
        Err(error) => Response::failure("INTERNAL_ERROR", error.to_string()),
    }
}

fn result(value: Result<Value, crate::kodi::KodiError>) -> Response {
    match value {
        Ok(value) => Response::success(value),
        Err(error) => Response::failure("KODI_ERROR", error.to_string()),
    }
}

/// A radio call's answer. The error is already a sentence a viewer can read —
/// and never carries what they typed.
fn radio(value: Result<Value, String>) -> Response {
    match value {
        Ok(value) => Response::success(value),
        Err(error) => Response::failure("RADIO_ERROR", error),
    }
}

fn media_result(value: Result<Value, crate::media::MediaError>) -> Response {
    match value {
        Ok(value) => Response::success(value),
        Err(error) => Response::failure("MEDIA_WORKER_ERROR", error.to_string()),
    }
}

pub async fn apply_kodi_route(kodi: &KodiClient, decision: RouteDecision) -> Result<(), String> {
    let RouteDecision::Kodi(route) = decision else {
        return Ok(());
    };
    let response = match route {
        KodiRoute::PlayPause => kodi.play_pause().await,
        KodiRoute::Play => kodi.set_playing(true).await,
        KodiRoute::Pause => kodi.set_playing(false).await,
        KodiRoute::Stop => kodi.stop().await,
        KodiRoute::Seek(seconds) => kodi.seek_relative(seconds).await,
        // Kodi Application.SetVolume supports increment/decrement and mute is a separate call.
        KodiRoute::VolumeUp => {
            kodi.call("Application.SetVolume", Some(json!({"volume":"increment"})))
                .await
        }
        KodiRoute::VolumeDown => {
            kodi.call("Application.SetVolume", Some(json!({"volume":"decrement"})))
                .await
        }
        KodiRoute::Mute => {
            kodi.call("Application.SetMute", Some(json!({"mute":"toggle"})))
                .await
        }
    };
    response.map(|_| ()).map_err(|error| error.to_string())
}

pub async fn serve_unix(listener: UnixListener, state: Arc<AppState>) -> io::Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            let _ = handle_unix(stream, state).await;
        });
    }
}

async fn handle_unix(stream: UnixStream, state: Arc<AppState>) -> io::Result<()> {
    let peer = stream.peer_cred().ok().map(|credentials| credentials.uid());
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    let mut line = String::new();
    let count = read.read_line(&mut line).await?;
    if count == 0 {
        return Ok(());
    }
    if count > MAX_REQUEST_BYTES || !line.ends_with('\n') {
        return write_response(
            &mut write,
            &Response::failure("INVALID_REQUEST", "istek çok büyük veya satır sonu yok"),
        )
        .await;
    }
    // What the display's owner committed is not a request. It has a type of
    // its own, which only this socket parses -- the HTTP listeners take
    // `Request` and nothing else -- and only root may send it: the owner runs
    // as root, and nothing on the LAN can be it.
    if let Ok(serde_json::Value::Object(object)) = serde_json::from_str::<Value>(&line)
        && object.contains_key("report")
    {
        let response = match (peer, serde_json::from_value::<mediabox_core::OwnerReport>(Value::Object(object))) {
            (Some(0), Ok(report)) => match state.output.owner_report(report) {
                Ok(status) => Response::success(status),
                Err(error) => Response::failure("OUTPUT_REPORT_REFUSED", error),
            },
            (_, Err(error)) => Response::failure("INVALID_REQUEST", error.to_string()),
            (peer, Ok(_)) => Response::failure(
                "OUTPUT_REPORT_REFUSED",
                format!("ekran raporu yalnız root'tan kabul edilir (uid {peer:?})"),
            ),
        };
        return write_response(&mut write, &response).await;
    }
    let request: Request = match serde_json::from_str(&line) {
        Ok(value) => value,
        Err(error) => {
            return write_response(
                &mut write,
                &Response::failure("INVALID_REQUEST", error.to_string()),
            )
            .await;
        }
    };
    if request == Request::InputMonitor {
        let mut events = state.input.subscribe();
        write_response(&mut write, &Response::success(json!({"monitoring":true}))).await?;
        loop {
            match events.recv().await {
                Ok(event) => {
                    write
                        .write_all(
                            format!("{}\n", serde_json::to_string(&event).expect("event JSON"))
                                .as_bytes(),
                        )
                        .await?
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                    write
                        .write_all(
                            format!("{}\n", json!({"warning":"lagged","events":count})).as_bytes(),
                        )
                        .await?
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
            }
        }
    }
    write_response(&mut write, &state.handle(request).await).await
}

async fn write_response<W: AsyncWriteExt + Unpin>(
    write: &mut W,
    response: &Response,
) -> io::Result<()> {
    write
        .write_all(
            format!(
                "{}\n",
                serde_json::to_string(response).expect("response JSON")
            )
            .as_bytes(),
        )
        .await
}

pub fn system_snapshot() -> Value {
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .unwrap_or_else(|_| "unknown".into())
        .trim()
        .to_string();
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap_or_else(|_| "unknown".into())
        .trim()
        .to_string();
    let uptime_seconds = std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(0.0) as u64;
    json!({"hostname":hostname,"kernel":kernel,"architecture":std::env::consts::ARCH,"uptime_seconds":uptime_seconds})
}

fn ethernet_result(result: Result<mediabox_core::EthernetStatus, String>) -> Response {
    match result {
        Ok(status) => Response::success(status),
        Err(error) => Response::failure("ETHERNET_REFUSED", error),
    }
}

fn fan_result(result: Result<mediabox_core::FanStatus, crate::fan::FanError>) -> Response {
    match result {
        Ok(status) => Response::success(status),
        Err(error) => Response::failure(error.code(), error.to_string()),
    }
}

pub fn socket_is_live(path: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::{ApplicationManager, KodiLifecycle, SurfaceManager};
    use mediabox_core::{CecStatus, InputMode};
    use std::time::Duration;
    use tempfile::tempdir;

    /// The sound device is opened again after a re-match only when the mode
    /// is on and the film is the one it was matched for (FAZ 2E: it was sent
    /// whether the owner had applied the mode or not).
    /// Case 11: a change of HDMI-A-1 touches sound on HDMI-A-1's own
    /// device only: not a headset's, not an analogue output's, not another
    /// connector's.
    #[test]
    fn a_change_of_the_wire_touches_only_its_own_connectors_sound() {
        let plan = |device: Value| -> mediabox_core::AudioPlan {
            serde_json::from_value(json!({"device": device, "passthrough": [], "volume": 60, "muted": false})).unwrap()
        };
        let device = |kind: &str, connector: Option<&str>| {
            let mut device = json!({"id": kind, "label": kind, "kind": kind, "card_id": "c", "pcm": "p", "bitstream": false});
            if let Some(connector) = connector {
                device["connector"] = json!(connector);
            }
            device
        };
        assert!(route_touched(&plan(device("hdmi", Some("HDMI-A-1"))), "HDMI-A-1"));
        assert!(!route_touched(&plan(device("hdmi", Some("HDMI-A-2"))), "HDMI-A-1"));
        assert!(!route_touched(&plan(device("bluetooth", None)), "HDMI-A-1"));
        assert!(!route_touched(&plan(device("analog", None)), "HDMI-A-1"));
        assert!(!route_touched(&plan(Value::Null), "HDMI-A-1"));
    }

    #[test]
    fn a_rematch_reopens_the_sound_only_for_its_film_once_the_mode_is_on() {
        assert_eq!(after_rematch(true, true), AfterRematch::Reload);
        assert_eq!(after_rematch(false, true), AfterRematch::NotApplied);
        assert_eq!(after_rematch(true, false), AfterRematch::FilmChanged);
        assert_eq!(after_rematch(false, false), AfterRematch::FilmChanged);
    }

    /// One session as `MediaSession.as_dict` spells it, the fields the
    /// daemon reads and a few it does not.
    fn core_session(id: &str, owner: Option<&str>, state: &str) -> Value {
        json!({
            "sessionId": id, "source": "https://debrid.example/film.mkv",
            "mode": "Direct", "state": state, "pid": null, "clients": 0,
            "owner": owner, "playbackUrl": "https://debrid.example/film.mkv",
            "selectedTracks": {}, "videoCopied": true, "reasons": [], "stderr": null
        })
    }

    /// The remux played on the Plus on 2026-10-17: the plan chose its AC-3
    /// mix (stream 2, mpv's second audio track) over the TrueHD default.
    #[test]
    fn the_player_is_given_the_audio_track_the_plan_chose() {
        let audio = json!([
            {"streamIndex": 1, "codec": "truehd"}, {"streamIndex": 2, "codec": "ac3"},
            {"streamIndex": 3, "codec": "dts"}, {"streamIndex": 4, "codec": "ac3"}
        ]);
        let session = |chosen: Value| json!({
            "media": {"audio": audio.clone()},
            "playback": {"audio": {"action": "Passthrough", "track": chosen}}
        });
        assert_eq!(player_audio_track(&session(json!({"streamIndex": 2}))), Some(2));
        assert_eq!(player_audio_track(&session(json!({"streamIndex": 1}))), Some(1));
        // A video stream first does not shift mpv's audio numbering.
        let after_video = json!({
            "media": {"audio": [{"streamIndex": 1}, {"streamIndex": 2}]},
            "playback": {"audio": {"track": {"streamIndex": 2}}}
        });
        assert_eq!(player_audio_track(&after_video), Some(2));
        // No track, or one the listing does not have: mpv chooses.
        assert_eq!(player_audio_track(&session(Value::Null)), None);
        assert_eq!(player_audio_track(&session(json!({"streamIndex": 9}))), None);
    }

    /// What the worker is told the player passes through is the sound
    /// setting's choice, not what the television declares: the Plus's Sony
    /// declares AC-3, E-AC-3 and DTS, and the setting kept on it passes AC-3
    /// alone. A plan made against the declaration would choose E-AC-3 and
    /// DTS tracks the player then converts.
    #[test]
    fn the_worker_is_told_what_the_sound_setting_passes_through() {
        fn sony_hdmi() -> mediabox_core::AudioDevice {
            let sad = |coding: u8, name: &str, channels: u8, max_kbps: Option<u32>| mediabox_core::SadEntry {
                coding,
                name: name.into(),
                channels,
                rates: vec![48_000],
                max_kbps,
            };
            mediabox_core::AudioDevice {
                id: "display:fde80000.hdmi".into(),
                label: "HDMI-A-1 · SONY TV".into(),
                kind: mediabox_core::AudioKind::Hdmi,
                card_id: "rockchiphdmi0".into(),
                card_index: Some(1),
                pcm: "hdmi:CARD=rockchiphdmi0,DEV=0".into(),
                pcm_device: None,
                bitstream: true,
                connector: Some("HDMI-A-1".into()),
                display: true,
                sink: Some(mediabox_core::SinkAudio {
                    source: mediabox_core::CapsSource::Edid,
                    entries: vec![
                        sad(1, "LPCM", 6, None),
                        sad(2, "AC-3", 6, Some(640)),
                        sad(7, "DTS", 6, Some(1504)),
                        sad(10, "E-AC-3", 8, None),
                    ],
                    speakers: vec!["FL/FR".into(), "LFE".into(), "FC".into(), "RL/RR".into()],
                }),
            }
        }
        let told = |formats: &str| {
            let dir = tempdir().unwrap();
            let setting = dir.path().join("audio.json");
            std::fs::write(
                &setting,
                format!(r#"{{"schema":1,"device":{{"kind":"auto"}},"mode":"passthrough","formats":{formats},"ac3_transcode":true,"volume":100,"muted":false}}"#),
            )
            .unwrap();
            let mut state = Arc::try_unwrap(test_state(&dir)).ok().unwrap();
            state.audio = Arc::new(crate::audio::Audio::new(setting, || vec![sony_hdmi()], |_| {}));
            state.here_audio().passthrough
        };
        // The setting on the Plus: E-AC-3 and DTS turned off on purpose.
        assert_eq!(told(r#"["ac3"]"#), ["ac3"]);
        assert_eq!(told(r#"["ac3","eac3","dts"]"#), ["ac3", "eac3", "dts"]);
    }

    /// Who ends what: a film starting on the television ends the
    /// television's sessions (the player's and Kodi's); the sweep after a
    /// failed start ends only the player's, and never the one playing. A
    /// preview nobody holds, and a session already stopped, are neither's.
    #[test]
    fn film_sessions_and_strays_are_told_apart_by_owner() {
        let listing = json!({"sessions": [
            core_session("playing", Some("player"), "running"),
            core_session("stray", Some("player"), "running"),
            core_session("stopped", Some("player"), "stopped"),
            core_session("kodi", Some("kodi"), "running"),
            core_session("preview", None, "running"),
            core_session("starting", Some("player"), "created"),
        ]});
        assert_eq!(
            sessions_to_end(&listing, &FILM_OWNERS, None),
            ["playing", "stray", "kodi", "starting"]
        );
        // A film playing here -- seeking reads new ranges of the same session,
        // and the id does not change -- keeps its own; Kodi's and the
        // preview are not the player's.
        assert_eq!(
            sessions_to_end(&listing, &["player"], Some("playing")),
            ["stray", "starting"]
        );
        // Nothing playing here: after the player's stop its own session is
        // stopped too, and only the stray is left to end.
        let after_stop = json!({"sessions": [
            core_session("playing", Some("player"), "stopped"),
            core_session("stray", Some("player"), "running"),
            core_session("kodi", Some("kodi"), "running"),
            core_session("preview", None, "running"),
        ]});
        assert_eq!(sessions_to_end(&after_stop, &["player"], None), ["stray"]);
        assert!(sessions_to_end(&json!({}), &FILM_OWNERS, None).is_empty());
    }

    /// The media worker, as far as sessions go: a listing, a create that can
    /// be slower than the client, the bodies it was sent and the stops it was
    /// asked for. A create makes `late`, held by the body's owner.
    #[derive(Clone, Default)]
    struct SessionWorker {
        sessions: Arc<std::sync::Mutex<Vec<Value>>>,
        stopped: Arc<std::sync::Mutex<Vec<String>>>,
        created: Arc<std::sync::Mutex<Vec<Value>>>,
        create_after: Duration,
    }

    async fn serve_sessions(listener: tokio::net::TcpListener, worker: SessionWorker) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let worker = worker.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 16384];
                let mut used = 0;
                let (head, body) = loop {
                    let n = stream.read(&mut buffer[used..]).await.unwrap_or(0);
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
                    if n == 0 {
                        break (text, String::new());
                    }
                };
                let line = head.lines().next().unwrap_or_default().to_string();
                // The client asks for the listing with an empty query
                // (`GET /media/session? HTTP/1.1`), as the worker's log shows.
                let (status, answer) = if line.starts_with("GET /media/session ") || line.starts_with("GET /media/session?") {
                    ("200 OK", json!({"sessions": worker.sessions.lock().unwrap().clone()}))
                } else if line.starts_with("POST /media/session ") {
                    let asked: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    worker.created.lock().unwrap().push(asked.clone());
                    // The probe goes on whether or not anybody still waits.
                    tokio::time::sleep(worker.create_after).await;
                    let session = core_session("late", asked["owner"].as_str(), "running");
                    worker.sessions.lock().unwrap().push(session.clone());
                    ("201 Created", session)
                } else if let Some(rest) = line.strip_prefix("DELETE /media/session/") {
                    let id = rest.split(' ').next().unwrap_or_default().to_string();
                    for session in worker.sessions.lock().unwrap().iter_mut() {
                        if session["sessionId"] == id.as_str() {
                            session["state"] = json!("stopped");
                        }
                    }
                    worker.stopped.lock().unwrap().push(id.clone());
                    ("200 OK", json!({"sessionId": id, "state": "stopped"}))
                } else {
                    ("404 Not Found", json!({"error": {"code": "NOT_FOUND"}}))
                };
                let body = answer.to_string();
                let _ = stream
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            });
        }
    }

    /// A worker already holding `sessions`, slow to create by `create_after`,
    /// and a client that gives up after 150 ms.
    async fn session_rig(sessions: Vec<Value>, create_after: Duration) -> (SessionWorker, Arc<MediaClient>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let worker = SessionWorker { create_after, ..SessionWorker::default() };
        worker.sessions.lock().unwrap().extend(sessions);
        tokio::spawn(serve_sessions(listener, worker.clone()));
        let media = Arc::new(MediaClient::new(&format!("http://{address}"), Duration::from_millis(150)).unwrap());
        (worker, media)
    }

    fn quiet_playback() -> Arc<crate::playback::Supervisor> {
        Arc::new(crate::playback::Supervisor::new(|_| {}))
    }

    const TICK: Duration = Duration::from_millis(50);

    /// The night of 2026-10-16 on the Plus, in small: the start times out
    /// here, the worker creates the session afterwards, held by the player,
    /// and no film is started after it. The sweep ends it, and nothing else:
    /// not Kodi's session, not a preview.
    #[tokio::test]
    async fn a_session_created_after_the_start_gave_up_is_ended_without_a_new_film() {
        let (worker, media) = session_rig(
            vec![core_session("kodi", Some("kodi"), "running"), core_session("preview", None, "running")],
            Duration::from_millis(400),
        )
        .await;
        let playback = quiet_playback();
        assert!(media.session_start_here(Some("https://debrid.example/film.mkv"), None, 0, &Default::default()).await.is_err());
        let ended = sweep_stray_sessions(
            Arc::clone(&media),
            Arc::clone(&playback),
            crate::playback::PlayerKind::Here,
            TICK,
            Duration::from_millis(800),
        )
        .await;
        assert_eq!(ended, 1);
        assert_eq!(*worker.stopped.lock().unwrap(), ["late"]);
    }

    /// The same for Kodi's start, with a film playing here meanwhile: Kodi's
    /// late session is ended, the film here keeps its own, and the player's
    /// sessions are not Kodi's sweep's to end.
    #[tokio::test]
    async fn kodi_s_late_session_is_ended_and_the_film_here_is_left_alone() {
        let (worker, media) = session_rig(
            vec![core_session("here", Some("player"), "running"), core_session("preview", None, "running")],
            Duration::from_millis(400),
        )
        .await;
        let playback = quiet_playback();
        playback.begin(crate::playback::Start {
            player: crate::playback::PlayerKind::Here,
            content: crate::playback::Content::Film { watch: None, session: Some("here".into()) },
            duration: Some(6_000),
            position: 0,
        });
        assert!(media.session_start_at("https://debrid.example/film.mkv", 0).await.is_err());
        let ended = sweep_stray_sessions(
            Arc::clone(&media),
            Arc::clone(&playback),
            crate::playback::PlayerKind::Kodi,
            TICK,
            Duration::from_millis(800),
        )
        .await;
        assert_eq!(ended, 1);
        assert_eq!(*worker.stopped.lock().unwrap(), ["late"]);
    }

    /// The film playing keeps its session through a sweep -- paused, seeking
    /// (the same session, new ranges) or handed on -- here and on Kodi alike.
    #[tokio::test]
    async fn the_film_playing_keeps_its_session_through_a_sweep() {
        for (player, owner) in [(crate::playback::PlayerKind::Here, "player"), (crate::playback::PlayerKind::Kodi, "kodi")] {
            let (worker, media) = session_rig(
                vec![
                    core_session("playing", Some(owner), "running"),
                    core_session("stray", Some(owner), "running"),
                    core_session("preview", None, "running"),
                ],
                Duration::ZERO,
            )
            .await;
            let playback = quiet_playback();
            playback.begin(crate::playback::Start {
                player,
                content: crate::playback::Content::Film { watch: None, session: Some("playing".into()) },
                duration: Some(6_000),
                position: 1_200,
            });
            let ended = sweep_stray_sessions(media, Arc::clone(&playback), player, TICK, TICK).await;
            assert_eq!(ended, 1);
            assert_eq!(*worker.stopped.lock().unwrap(), ["stray"]);
            assert_eq!(playback.session(player).as_deref(), Some("playing"));
        }
    }

    /// A start under way for longer than the whole window: nothing is ended
    /// while it lasts, and the look it cost is had once it is over, after the
    /// window -- not dropped. A start that never ends is waited for no longer
    /// than twice the window.
    #[tokio::test]
    async fn a_look_skipped_for_a_start_is_had_after_it_even_past_the_window() {
        let (worker, media) = session_rig(vec![core_session("stray", Some("player"), "running")], Duration::ZERO).await;
        let playback = quiet_playback();
        let starting = playback.begin_start();
        let sweep = tokio::spawn(sweep_stray_sessions(
            Arc::clone(&media),
            Arc::clone(&playback),
            crate::playback::PlayerKind::Here,
            TICK,
            Duration::from_millis(300),
        ));
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert!(worker.stopped.lock().unwrap().is_empty(), "ended during a start");
        drop(starting);
        assert_eq!(sweep.await.unwrap(), 1);
        assert_eq!(*worker.stopped.lock().unwrap(), ["stray"]);

        let (worker, media) = session_rig(vec![core_session("stray", Some("player"), "running")], Duration::ZERO).await;
        let _forever = playback.begin_start();
        let started = std::time::Instant::now();
        let ended = sweep_stray_sessions(media, Arc::clone(&playback), crate::playback::PlayerKind::Here, TICK, Duration::from_millis(200)).await;
        assert_eq!(ended, 0);
        assert!(worker.stopped.lock().unwrap().is_empty());
        assert!(started.elapsed() < Duration::from_millis(700));
    }

    /// Every held start says when its answer stops being wanted, a second
    /// inside the client's timeout, so the worker makes no session for it
    /// afterwards. An unheld one (`MediaSessionCreate`) does not need to.
    #[tokio::test]
    async fn a_held_start_tells_the_worker_when_nobody_waits_any_more() {
        let (worker, media) = session_rig(Vec::new(), Duration::ZERO).await;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let _ = media.session_start_here(Some("https://debrid.example/a.mkv"), None, 0, &Default::default()).await;
        let _ = media.session_start_at("https://debrid.example/b.mkv", 0).await;
        let _ = media.session_start_stream(json!({"url": "https://debrid.example/c.mkv"}), 0).await;
        let _ = media.session_start("https://debrid.example/d.mkv").await;
        let created = worker.created.lock().unwrap().clone();
        assert_eq!(created.len(), 4);
        for held in &created[..3] {
            let by = held["answerBy"].as_f64().unwrap();
            // 150 ms timeout, less the second: already past by the time it
            // is read, which is what a worker reading it would do.
            assert!(by <= now + 0.15 && by > now - 2.0, "{held}");
            assert!(matches!(held["owner"].as_str(), Some("player" | "kodi")));
        }
        assert!(created[3].get("answerBy").is_none());
    }

    /// The player's start and its plans carry what the worker chooses the
    /// audio track by: the formats passed through, and the language.
    #[tokio::test]
    async fn the_players_start_carries_the_audio_language_and_formats() {
        let (worker, media) = session_rig(Vec::new(), Duration::ZERO).await;
        let here = crate::media::HereAudio {
            passthrough: vec!["ac3".into()],
            ac3_encode: Some(mediabox_core::Ac3Encode { kbps: None, min_channels: 3 }),
            language: Some("tr".into()),
            hdr_formats: None,
        };
        let _ = media.session_start_here(Some("https://debrid.example/a.mkv"), None, 0, &here).await;
        let _ = media
            .session_start_here(Some("https://debrid.example/b.mkv"), None, 0, &Default::default())
            .await;
        let created = worker.created.lock().unwrap().clone();
        assert_eq!(created[0]["passthrough"], json!(["ac3"]));
        assert_eq!(created[0]["ac3Encode"], json!({"minChannels": 3, "kbps": null}));
        // The encoder off says so: null, not absent.
        assert_eq!(created[1]["ac3Encode"], Value::Null);
        assert_eq!(created[0]["language"], json!("tr"));
        assert_eq!(created[0]["audio"], json!("player"));
    }

    /// Back while the worker is still opening the source: the start puts
    /// nothing on, and the session the worker makes afterwards goes.
    #[tokio::test]
    async fn back_while_a_film_opens_calls_the_opening_off() {
        let (worker, media) = session_rig(Vec::new(), Duration::from_millis(100)).await;
        let dir = tempdir().unwrap();
        let mut state = Arc::try_unwrap(test_state(&dir)).ok().unwrap();
        state.media = media;
        let state = Arc::new(state);
        let opening = tokio::spawn({
            let state = Arc::clone(&state);
            async move {
                state
                    .handle(Request::MediaPlayHere {
                        url: Some("https://debrid.example/a.mkv".into()),
                        stream: None,
                        start_seconds: 0,
                        title: None,
                        duration_seconds: None,
                        watch: None,
                    })
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(state.handle(Request::MediaStopHere).await.ok);
        let answer = opening.await.unwrap();
        assert!(!answer.ok);
        assert_eq!(answer.error.unwrap().code, "START_CALLED_OFF");
        assert_eq!(*worker.stopped.lock().unwrap(), ["late"]);
        assert!(state.player.playing().await.is_none());
    }

    #[tokio::test]
    async fn a_live_source_outside_the_band_starts_nothing() {
        let dir = tempdir().unwrap();
        let state = test_state(&dir);
        let answer = state
            .handle(Request::LivePlayHere {
                service_id: 10801,
                source: mediabox_core::LiveSource::Satellite {
                    frequency_khz: 9_000_000,
                    symbol_rate_ksps: 27_500,
                    polarisation: mediabox_core::SatellitePolarisation::Vertical,
                },
                title: None,
            })
            .await;
        assert!(!answer.ok);
        assert_eq!(answer.error.unwrap().code, "INVALID_REQUEST");
        assert_eq!(state.live.lifecycle(), crate::live::Lifecycle::Idle);
        assert!(state.playback.current(crate::playback::PlayerKind::Here).is_none());
        // Nothing live: the player's status carries no receiver.
        let status = state.handle(Request::MediaStatusHere).await;
        assert!(status.result.as_ref().unwrap().get("live").is_none());
    }

    /// "Tercih edilen ses dili": English until chosen, as Stremio's
    /// `audio_language`; kept canonical; nothing that is no language.
    #[tokio::test]
    async fn the_audio_language_is_english_until_chosen_and_kept_canonical() {
        let dir = tempdir().unwrap();
        let state = test_state(&dir);
        assert_eq!(state.here_audio().language.as_deref(), Some("en"));
        assert!(state.subtitles.set_audio_language("tur").await.is_some());
        assert_eq!(state.here_audio().language.as_deref(), Some("tr"));
        assert!(state.subtitles.set_audio_language(" ").await.is_none());
        assert!(state.subtitles.set_audio_language("und").await.is_none());
        assert_eq!(state.here_audio().language.as_deref(), Some("tr"));
    }

    /// `GET /media/session` as the worker answered it on the Plus on
    /// 2026-10-17, the source replaced: a session created for a play request
    /// that had timed out at this end, still held by the player hours later.
    #[test]
    fn the_core_s_session_listing_is_read_by_its_own_key() {
        let listing = json!({"sessions": [{
            "sessionId": "87649cc6000000000000000000000000",
            "source": "https://debrid.example/film.mkv",
            "mode": "Direct", "state": "running", "pid": null, "clients": 0,
            "createdAt": 7519.007373903, "startedAt": null, "lastSeen": 7519.007373903,
            "owner": "player", "stoppedAt": null, "exitCode": null, "stopReason": null,
            "playbackUrl": "https://debrid.example/film.mkv",
            "selectedTracks": {"video": {"streamIndex": 0, "codec": "h264", "action": "copy"},
                               "audio": {"streamIndex": 1, "codec": "aac", "action": "DecodeToPCM", "target": null}},
            "videoCopied": true, "reasons": [], "stderr": null
        }]});
        let ids: Vec<&str> = listing["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(session_id)
            .collect();
        assert_eq!(ids, ["87649cc6000000000000000000000000"]);
        // An older spelling still reads; nothing at all is not an id.
        assert_eq!(session_id(&json!({"id": "abc"})), Some("abc"));
        assert_eq!(session_id(&json!({"sessionId": ""})), None);
        assert_eq!(session_id(&json!({})), None);
    }

    /// Which handover a film gets is decided by this, and getting it wrong
    /// is either a 400 from the media core or a film with no picture.
    #[test]
    fn the_core_s_own_sessions_are_recognised_whatever_host_they_wear() {
        assert!(is_proxy_address(
            "http://127.0.0.1:8790/media/session/ddd28e498d739d04226cb16d2e9f4f59"
        ));
        assert!(is_proxy_address(
            "http://10.27.27.35:8790/media/session/ddd28e498d739d04226cb16d2e9f4f59"
        ));
        assert!(!is_proxy_address(
            "https://21-4.download.real-debrid.com/d/ZI6AQSXVDNJ2K/A%20Film.mkv"
        ));
        assert!(!is_proxy_address(
            "http://127.0.0.1:11470/hlsv2/abc/master.m3u8"
        ));
        assert!(!is_proxy_address(""));
    }

    /// A whole daemon state, pointed at `dir` for everything it keeps.
    fn test_state(dir: &tempfile::TempDir) -> Arc<AppState> {
        let media = Arc::new(MediaClient::new("http://127.0.0.1:9", Duration::from_millis(20)).unwrap());
        let player = Arc::new(PlayerManager::new("/bin/true", "/run/mediabox/player.sock"));
        Arc::new(AppState {
            kodi: Arc::new(
                KodiClient::new("http://127.0.0.1:9/jsonrpc", Duration::from_millis(20)).unwrap(),
            ),
            lifecycle: KodiLifecycle::new("kodi.service").unwrap(),
            cec: CecRuntime {
                adapters: Vec::new(),
                unavailable: CecStatus {
                    error: Some("testte kapalı".into()),
                    ..Default::default()
                },
                target: Arc::new(|| crate::cec::CecTarget::Refused("testte kapalı".into())),
                policy: Arc::new(crate::cec::Policy::load(
                    dir.path().join("cec.json"),
                    dir.path().join("cec-session.json"),
                    "test-boot",
                )),
                requested: std::sync::Mutex::new(None),
            },
            input: InputManager::new(InputMode::Ui),
            media: Arc::clone(&media),
            surface: SurfaceManager::new(
                "kodi.service",
                "mediabox-tv-ui.service",
                crate::transition::DisplayTransition::new(),
            )
            .unwrap(),
            // Never started in the tests; it exists so the state is whole.
            player: Arc::clone(&player),
            subtitles: crate::subtitles::Subtitles::new(media, player, dir.path().join("subtitles.json")),
            // Pointed at the empty temporary directory, so the test never
            // reaches the machine's own sysfs and reports no lights.
            leds: LedController::new(dir.path(), dir.path().join("leds")),
            output: Output::new(
                crate::output::Paths {
                    setting: dir.path().join("output.json"),
                    trial: dir.path().join("output-trial.json"),
                    plan: dir.path().join("output-plan"),
                    observer: dir.path().join("observer"),
                    matching: dir.path().join("output-content-matching"),
                    display_sync: dir.path().join("output-display-sync"),
                },
                || {},
            ),
            fan: FanController::new(crate::fan::FanPaths::under(dir.path())),
            ethernet: crate::ethernet::Ethernet::new(
                crate::ethernet::EthernetPaths::under(dir.path()),
                false,
            ),
            audio: Arc::new(crate::audio::Audio::new(dir.path().join("audio.json"), Vec::new, |_| {})),
            playback: Arc::new(crate::playback::Supervisor::new(|_| {})),
            live: Arc::new(crate::live::LiveManager::new(crate::live::LivePaths {
                binary: "/bin/false".into(),
                run_dir: dir.path().join("dvb"),
                recording: dir.path().join("recording.ts"),
                firmware_dir: dir.path().join("firmware"),
                guide_store: dir.path().join("live-guide.json"),
                settings: dir.path().join("live-receiver.json"),
            })),
            power: Arc::new(crate::power::Power::load(dir.path().join("power.json"))),
            live_change: Arc::new(tokio::sync::Mutex::new(())),
            kodi_events: "127.0.0.1:9".parse().unwrap(),
            applications: ApplicationManager::load(
                None,
                "kodi.service",
                "mediabox-tv-ui.service",
                crate::transition::DisplayTransition::new(),
            )
            .unwrap(),
        })
    }

    /// A live channel's opening acts for that channel only: a zap (a new
    /// epoch, the film number the same) or a stop (a new film) ends it.
    #[tokio::test]
    async fn a_live_opening_is_its_channels_only() {
        use crate::live_gate::GateIo;
        let dir = tempdir().unwrap();
        let state = test_state(&dir);
        let epoch = state.player.next_epoch();
        let gate = state.live_gate(epoch, 11701, 1);
        assert!(gate.current());
        state.player.next_epoch();
        assert!(!gate.current(), "a zap: same film, newer channel");
        let gate = LiveGate { epoch: state.player.epoch(), ..gate };
        assert!(gate.current());
        state.player.stop().await;
        assert!(!gate.current(), "stopped: another film");
    }

    /// A channel given up on its real parts: the film ends with the code in
    /// its end, as the interface and `media status` read it; not when a newer
    /// channel has taken over; and the lock a channel change holds keeps the
    /// two apart. The next film is another film.
    #[tokio::test]
    async fn a_live_channel_given_up_ends_its_film_with_the_code() {
        use crate::live_gate::GateIo;
        let dir = tempdir().unwrap();
        let state = test_state(&dir);
        let start = || crate::playback::Start {
            player: crate::playback::PlayerKind::Here,
            content: crate::playback::Content::Live { service_id: 11701 },
            duration: None,
            position: 0,
        };
        let film = state.playback.begin(start());
        let epoch = state.player.next_epoch();
        let gate = state.live_gate(epoch, 11701, film);
        // A zap in the middle of its change: waited for, then not touched.
        let change = state.live_change.clone().lock_owned().await;
        let waiting = tokio::spawn({
            let gate = state.live_gate(epoch, 11701, film);
            async move { gate.give_up("mode-failed").await }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished(), "a channel change holds the lock");
        state.player.next_epoch();
        drop(change);
        assert!(!waiting.await.unwrap(), "a newer channel took over");
        assert_eq!(state.playback.current(crate::playback::PlayerKind::Here), Some(film), "its film goes on");
        // Its own: the film ends, failed, with the code.
        let gate = LiveGate { epoch: state.player.epoch(), ..gate };
        assert!(gate.give_up("mode-timeout").await);
        assert_eq!(state.playback.current(crate::playback::PlayerKind::Here), None);
        let finished = state.playback.status()["finished"].clone();
        assert_eq!(finished["outcome"], "failed", "{finished}");
        assert!(finished["message"].as_str().unwrap().contains("mode-timeout"), "{finished}");
        // The next channel is a film of its own.
        let next = state.playback.begin(start());
        assert_ne!(next, film);
        assert_eq!(state.playback.current(crate::playback::PlayerKind::Here), Some(next));
    }

    /// A player that failed its channel by itself is gone when the control
    /// plane gives the channel up: the code is the player's own, read from
    /// its last health file, and only for that channel.
    #[test]
    fn a_player_gone_by_its_own_failure_says_why_in_its_health_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("health.json");
        let path = path.to_str().unwrap();
        std::fs::write(path, r#"{"gate":{"epoch":7,"open":false,"failed":"player-timeout"}}"#).unwrap();
        assert_eq!(player_failure(path, 7).as_deref(), Some("player-timeout"));
        assert_eq!(player_failure(path, 8), None, "another channel's");
        std::fs::write(path, r#"{"gate":{"epoch":7,"open":true,"failed":null}}"#).unwrap();
        assert_eq!(player_failure(path, 7), None);
        assert_eq!(player_failure(&format!("{path}.none"), 7), None);
    }

    #[tokio::test]
    async fn unix_socket_request_returns_structured_response() {
        let dir = tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let state = test_state(&dir);
        let task = tokio::spawn(serve_unix(listener, state));
        let mut stream = UnixStream::connect(&socket).await.unwrap();
        stream
            .write_all(b"{\"command\":\"system\"}\n")
            .await
            .unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).await.unwrap();
        let response: Response = serde_json::from_str(&line).unwrap();
        assert!(response.ok);
        task.abort();
    }

    #[test]
    fn nothing_a_controller_sends_can_say_what_the_display_hardware_is() {
        // The interface used to report the offer and the wire as a command
        // any client could send. There is no such command any more.
        assert!(serde_json::from_str::<Request>(
            r#"{"command":"output_report","offer":{},"wire":{"mode":"3840x2160p60"}}"#
        )
        .is_err());
        // What the owner committed is its own type, which `Request` -- all
        // the HTTP listeners parse -- is not.
        let report = mediabox_core::OwnerReport::Failed {
            identity: mediabox_core::DisplayIdentity::default(),
            trial: None,
            error: "x".into(),
        };
        let text = serde_json::to_string(&report).unwrap();
        assert!(serde_json::from_str::<Request>(&text).is_err());
    }

    #[tokio::test]
    async fn an_owner_report_from_anyone_but_root_is_refused() {
        if unsafe { libc::getuid() } == 0 {
            return; // the check is about the peer, and here the peer is root
        }
        let dir = tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let state = test_state(&dir);
        let task = tokio::spawn(serve_unix(listener, state));
        let mut stream = UnixStream::connect(&socket).await.unwrap();
        let report = mediabox_core::OwnerReport::Failed {
            identity: mediabox_core::DisplayIdentity::default(),
            trial: None,
            error: "x".into(),
        };
        stream
            .write_all(format!("{}\n", serde_json::to_string(&report).unwrap()).as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).await.unwrap();
        let response: Response = serde_json::from_str(&line).unwrap();
        assert!(!response.ok);
        assert_eq!(response.error.unwrap().code, "OUTPUT_REPORT_REFUSED");
        task.abort();
    }

    fn code(response: &Response) -> Option<&str> {
        response.error.as_ref().map(|error| error.code.as_str())
    }

    #[tokio::test]
    async fn the_receiver_s_startup_policy_is_the_daemon_s_to_keep() {
        let dir = tempdir().unwrap();
        let state = test_state(&dir);
        assert_eq!(state.status().await.live_receiver.startup_policy, mediabox_core::LiveReceiverStartupPolicy::FullInit);
        let policy = mediabox_core::LiveReceiverStartupPolicy::ResumeIfValid;
        let set = state.handle(Request::LiveStartupPolicySet { policy }).await;
        assert!(set.ok);
        assert_eq!(set.result.unwrap()["configured_startup_policy"], "resume_if_valid");
        assert_eq!(state.status().await.live_receiver.startup_policy, policy);
        let tolerance = mediabox_core::LiveSignalTolerance::High;
        let set = state.handle(Request::LiveSignalToleranceSet { tolerance }).await;
        assert!(set.ok);
        assert_eq!(set.result.unwrap()["signal_tolerance"], "high");
        assert_eq!(state.status().await.live_receiver, mediabox_core::LiveReceiverSettings { startup_policy: policy, signal_tolerance: tolerance });
        let receiver = state.handle(Request::LiveReceiver).await.result.unwrap();
        assert_eq!(receiver["startup"]["configured_startup_policy"], "resume_if_valid");
        assert!(receiver["startup"]["actual_startup_path"].is_null(), "no receiver has run");
    }

    #[tokio::test]
    async fn with_cec_off_every_cec_command_is_refused_by_the_daemon() {
        let dir = tempdir().unwrap();
        let state = test_state(&dir);
        // On, with no adapter: refused for the adapter, not for the switch.
        let on = state.handle(Request::CecWakeTv).await;
        assert_eq!(code(&on), Some("CEC_UNAVAILABLE"));
        let off = mediabox_core::CecSettings { enabled: false, ..Default::default() };
        assert!(state.handle(Request::CecSettingsSet { settings: off }).await.ok);
        for request in [
            Request::CecWakeTv,
            Request::CecStandbyTv,
            Request::CecActiveSource,
            Request::CecDevices,
        ] {
            let answer = state.handle(request.clone()).await;
            assert_eq!(code(&answer), Some("CEC_DISABLED"), "{request:?}");
        }
        // The status still answers, and says why.
        let status = state.cec.status();
        assert!(!status.available && !status.settings.enabled);
        assert_eq!(status.error.as_deref(), Some(CEC_DISABLED));
    }

    #[tokio::test]
    async fn turning_cec_back_on_brings_every_choice_back() {
        let dir = tempdir().unwrap();
        let state = test_state(&dir);
        let chosen = mediabox_core::CecSettings {
            wake_tv_on_start: true,
            active_source_on_start: true,
            restore_power_on_shutdown: true,
            power_target: mediabox_core::CecPowerTarget::TvAndAudioSystem,
            on_active_source_lost: mediabox_core::CecSourceLost::Standby,
            remote_control: false,
            ..Default::default()
        };
        assert!(state.handle(Request::CecSettingsSet { settings: chosen }).await.ok);
        let off = chosen.with(mediabox_core::CecChange::Enabled(false));
        assert!(state.handle(Request::CecSettingsSet { settings: off }).await.ok);
        // Kept on disk while off, as a later daemon reads it.
        let reread = crate::cec::Policy::load(
            dir.path().join("cec.json"),
            dir.path().join("cec-session.json"),
            "test-boot",
        );
        assert_eq!(reread.settings(), off);
        let on = state.cec.status().settings.with(mediabox_core::CecChange::Enabled(true));
        assert!(state.handle(Request::CecSettingsSet { settings: on }).await.ok);
        assert_eq!(state.cec.status().settings, chosen);
    }

    #[tokio::test]
    async fn a_contradictory_pair_is_refused_and_nothing_changes() {
        let dir = tempdir().unwrap();
        let state = test_state(&dir);
        let both = mediabox_core::CecSettings {
            standby_tv_on_shutdown: true,
            restore_power_on_shutdown: true,
            ..Default::default()
        };
        let answer = state.handle(Request::CecSettingsSet { settings: both }).await;
        assert_eq!(code(&answer), Some("CEC_SETTINGS_INVALID"));
        assert_eq!(state.cec.status().settings, mediabox_core::CecSettings::default());
        assert!(!dir.path().join("cec.json").exists());
    }

    #[tokio::test]
    async fn the_settings_request_is_on_the_wire_as_the_interfaces_send_it() {
        let parsed: Request = serde_json::from_str(
            r#"{"command":"cec_settings_set","settings":{"enabled":false,"power_target":"broadcast"}}"#,
        )
        .unwrap();
        let Request::CecSettingsSet { settings } = parsed else { panic!("{parsed:?}") };
        assert!(!settings.enabled && settings.remote_control);
        assert_eq!(settings.power_target, mediabox_core::CecPowerTarget::Broadcast);
    }

    #[tokio::test]
    async fn arbitrary_command_is_rejected_at_wire_boundary() {
        let parsed =
            serde_json::from_str::<Request>(r#"{"command":"exec","command_line":"reboot"}"#);
        assert!(parsed.is_err());
    }

    // FAZ 3E.1: a sound setting is kept only once the player put it in
    // force, one change at a time, end to end.

    fn tv() -> mediabox_core::AudioDevice {
        mediabox_core::AudioDevice {
            id: "display:fdea0000.hdmi".into(),
            label: "HDMI-A-2 · SONY TV".into(),
            kind: mediabox_core::AudioKind::Hdmi,
            card_id: "rockchiphdmi1".into(),
            card_index: Some(2),
            pcm: "hdmi:CARD=rockchiphdmi1,DEV=0".into(),
            pcm_device: None,
            bitstream: false,
            connector: Some("HDMI-A-2".into()),
            display: true,
            sink: None,
        }
    }

    fn buds() -> mediabox_core::AudioDevice {
        mediabox_core::AudioDevice {
            id: "bluetooth:20:AF:1B:19:E8:D2".into(),
            label: "Arctis GameBuds".into(),
            kind: mediabox_core::AudioKind::Bluetooth,
            card_id: "bluealsa".into(),
            card_index: None,
            pcm: "bluealsa:DEV=20:AF:1B:19:E8:D2,PROFILE=a2dp".into(),
            pcm_device: None,
            bitstream: false,
            connector: None,
            display: false,
            sink: None,
        }
    }

    fn choosing(device: &mediabox_core::AudioDevice) -> mediabox_core::AudioSetting {
        mediabox_core::AudioSetting { device: mediabox_core::AudioDeviceChoice::Device { id: device.id.clone() }, ..Default::default() }
    }

    /// Live television on with the television and the headset both there,
    /// the television chosen and kept in `<dir>/audio/audio.json`; the
    /// live player is the test's.
    async fn live_with_both(dir: &tempfile::TempDir) -> (Arc<AppState>, tokio::sync::mpsc::UnboundedReceiver<crate::player::fake::Request>, std::path::PathBuf) {
        let kept = dir.path().join("audio");
        std::fs::create_dir_all(&kept).unwrap();
        let setting = kept.join("audio.json");
        std::fs::write(&setting, choosing(&tv()).to_stored()).unwrap();
        let mut state = Arc::try_unwrap(test_state(dir)).ok().unwrap();
        state.audio = Arc::new(crate::audio::Audio::new(&setting, || vec![tv(), buds()], |_| {}));
        state.audio.restore();
        state.player = Arc::new(PlayerManager::new("/bin/true", dir.path().join("player.sock")));
        state.player.pretend_live().await;
        let inbox = crate::player::fake::live(&dir.path().join("player.sock"));
        (Arc::new(state), inbox, setting)
    }

    fn plan_device(status: &Response) -> Option<String> {
        status.result.as_ref()?.pointer("/plan/device/id")?.as_str().map(str::to_owned)
    }

    /// (3) A setting the live player cannot put in force: refused, not
    /// kept on disk nor in memory, the status still the plan in force.
    #[tokio::test]
    async fn a_sound_setting_the_player_cannot_put_in_force_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (state, mut inbox, setting) = live_with_both(&dir).await;
        let stored = std::fs::read_to_string(&setting).unwrap();
        tokio::spawn(async move {
            while let Some((_, answer)) = inbox.recv().await {
                let _ = answer.send(("ses aygıtı açılamadı".into(), Value::Null));
            }
        });
        let answer = state.handle(Request::AudioSet { setting: choosing(&buds()) }).await;
        assert!(!answer.ok, "{answer:?}");
        assert_eq!(std::fs::read_to_string(&setting).unwrap(), stored, "not written");
        assert_eq!(state.audio.setting(), choosing(&tv()), "not kept");
        assert_eq!(state.audio.active_device().map(|d| d.id), Some(tv().id));
        let status = state.handle(Request::AudioStatus).await;
        assert_eq!(plan_device(&status), Some(tv().id), "the status says the plan in force: {status:?}");
    }

    /// (4) Put in force and then not written down: the player put back on
    /// the plan before before the answer, nothing kept.
    #[tokio::test]
    async fn a_sound_setting_that_cannot_be_written_is_taken_back_from_the_player() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (state, inbox, setting) = live_with_both(&dir).await;
        let asked = crate::player::fake::opening_all(inbox);
        let kept = setting.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o555)).unwrap();
        let answer = state.handle(Request::AudioSet { setting: choosing(&buds()) }).await;
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!answer.ok, "{answer:?}");
        assert_eq!(state.audio.setting(), choosing(&tv()), "not kept");
        assert_eq!(state.audio.active_device().map(|d| d.id), Some(tv().id));
        let asked: Vec<Value> = asked.lock().unwrap().iter().map(crate::player::fake::device_of).collect();
        assert!(asked.last().is_none_or(|last| *last == json!(tv().pcm)), "the player left on the plan before: {asked:?}");
    }

    /// The live player's failed state -- neither the plan nor the one
    /// before in force -- is said as such, in the answer and the status,
    /// never as the route before kept.
    #[tokio::test]
    async fn a_failed_state_is_said_and_not_shown_as_the_route_before() {
        let dir = tempfile::tempdir().unwrap();
        let (state, mut inbox, setting) = live_with_both(&dir).await;
        let stored = std::fs::read_to_string(&setting).unwrap();
        tokio::spawn(async move {
            while let Some((_, answer)) = inbox.recv().await {
                let why = format!("{}: önceki ses aygıtı da açılamadı", mediabox_core::audio::LIVE_PLAN_FAILED_STATE);
                let _ = answer.send((why, Value::Null));
            }
        });
        let answer = state.handle(Request::AudioSet { setting: choosing(&buds()) }).await;
        assert_eq!(answer.error.as_ref().map(|e| e.code.as_str()), Some("AUDIO_FAILED_STATE"), "{answer:?}");
        assert_eq!(std::fs::read_to_string(&setting).unwrap(), stored, "not written");
        let status = state.handle(Request::AudioStatus).await;
        let error = status.result.as_ref().and_then(|r| r.get("error")).and_then(Value::as_str).unwrap_or_default().to_string();
        assert!(error.starts_with(mediabox_core::audio::LIVE_PLAN_FAILED_STATE), "the status says it: {status:?}");
    }

    /// (5) Two changes at once, the second asked while the first is with
    /// the player: what is kept is what the player was last given, and
    /// the second goes to the player only after the first is answered.
    #[tokio::test]
    async fn two_sound_changes_at_once_keep_what_the_player_was_given_last() {
        let dir = tempfile::tempdir().unwrap();
        let (state, mut inbox, setting) = live_with_both(&dir).await;
        let to_buds = {
            let state = Arc::clone(&state);
            tokio::spawn(async move { state.handle(Request::AudioSet { setting: choosing(&buds()) }).await })
        };
        // The first with the player, held there.
        let (first, first_answer) = inbox.recv().await.unwrap();
        let to_tv = {
            let state = Arc::clone(&state);
            tokio::spawn(async move { state.handle(Request::AudioSet { setting: choosing(&tv()) }).await })
        };
        let mut given = Vec::new();
        // The second, if it comes while the first is held: the bound is
        // only how long it is waited for, never what is concluded.
        let early = tokio::time::timeout(std::time::Duration::from_secs(1), inbox.recv()).await.ok().flatten();
        let came_early = early.is_some();
        if let Some((second, answer)) = early {
            given.push(crate::player::fake::device_of(&second));
            let _ = answer.send(("success".into(), crate::player::fake::device_of(&second)));
        }
        given.push(crate::player::fake::device_of(&first));
        let _ = first_answer.send(("success".into(), crate::player::fake::device_of(&first)));
        if !came_early {
            let (second, answer) = inbox.recv().await.unwrap();
            given.push(crate::player::fake::device_of(&second));
            let _ = answer.send(("success".into(), crate::player::fake::device_of(&second)));
        }
        assert!(to_buds.await.unwrap().ok);
        let to_tv = to_tv.await.unwrap();
        assert!(to_tv.ok, "{to_tv:?}");
        let kept = mediabox_core::AudioSetting::parse(&std::fs::read_to_string(&setting).unwrap()).unwrap();
        let kept_pcm = if kept == choosing(&tv()) { json!(tv().pcm) } else { json!(buds().pcm) };
        assert_eq!(given.last(), Some(&kept_pcm), "kept {kept:?}, the player given {given:?}");
        assert_eq!(state.audio.active_device().map(|d| json!(d.pcm)), Some(kept_pcm));
        assert!(!came_early, "the second went to the player while the first was there");
    }

    // FAZ 3E.2: a live player is started on the daemon's plan in force and
    // the route applied only once the player's open device is checked.

    /// Short bounds for a player in a test, which answers at once.
    const QUICK: (std::time::Duration, std::time::Duration) = (std::time::Duration::from_millis(500), std::time::Duration::from_millis(300));

    /// The headset chosen and kept, the devices found what `found` holds
    /// (the television alone at first): the route selected, nothing of ours
    /// playing, the players the test's (`fake::Sink`).
    fn headset_chosen(dir: &tempfile::TempDir) -> (Arc<AppState>, Arc<std::sync::Mutex<Vec<mediabox_core::AudioDevice>>>, Arc<crate::player::fake::Sink>) {
        let setting = dir.path().join("audio.json");
        std::fs::write(&setting, choosing(&buds()).to_stored()).unwrap();
        let found = Arc::new(std::sync::Mutex::new(vec![tv()]));
        let seen = Arc::clone(&found);
        let mut state = Arc::try_unwrap(test_state(dir)).ok().unwrap();
        state.audio = Arc::new(crate::audio::Audio::new(&setting, move || seen.lock().unwrap().clone(), |_| {}));
        state.audio.restore();
        state.player = Arc::new(PlayerManager::new("/bin/true", dir.path().join("player.sock")));
        (Arc::new(state), found, Arc::new(crate::player::fake::Sink::default()))
    }

    /// A live player started as `start_live` starts one, the launch the
    /// test's: a player on `sink`, started on the plan it is given -- as
    /// mediabox-live opens the plan in its environment and nothing else.
    /// The plan given is kept in `given`.
    async fn start_on(state: &AppState, sink: &Arc<crate::player::fake::Sink>, given: &std::sync::Mutex<Vec<mediabox_core::AudioPlan>>) -> Result<(), String> {
        let socket = state.player.socket().to_path_buf();
        let player = Arc::clone(&state.player);
        state
            .player
            .start_live_with(
                &state.audio,
                |plan| async move {
                    given.lock().unwrap().push(plan.clone());
                    crate::player::fake::sink_player(&socket, Arc::clone(sink), &plan);
                    player.pretend_live().await;
                    Ok(())
                },
                || false,
                QUICK,
            )
            .await
    }

    /// The device sound leaves on, as each says it: the player's open PCM,
    /// the route's, the status's plan, and the headset whose keys the
    /// keymap and the inputs give over (none for the television).
    async fn where_sound_is(state: &AppState, sink: &crate::player::fake::Sink) -> (Option<String>, Option<String>, Option<String>, Option<String>) {
        let status = state.handle(Request::AudioStatus).await;
        let shown = status.result.as_ref().and_then(|r| r.pointer("/plan/device/pcm")).and_then(Value::as_str).map(str::to_owned);
        let keys = crate::audio::headset_in_force(&state.audio).map(|label| {
            assert_eq!(label, buds().label);
            buds().pcm
        });
        (sink.opened.lock().unwrap().clone(), state.audio.active_device().map(|d| d.pcm), shown, keys)
    }

    fn all_on(device: &mediabox_core::AudioDevice) -> (Option<String>, Option<String>, Option<String>, Option<String>) {
        let pcm = Some(device.pcm.clone());
        let keys = (device.kind == mediabox_core::AudioKind::Bluetooth).then(|| device.pcm.clone());
        (pcm.clone(), pcm.clone(), pcm, keys)
    }

    /// (1) A headset whose change failed and which is still found, then a
    /// channel opened in a new player: the player is started on the route
    /// -- the television -- not on the candidate the headset makes, and the
    /// headset is tried again as a change of its own. Its sink, the route,
    /// the status and the keys say one device at every step. Started on the
    /// candidate, the player played the headset with the route, Kodi's
    /// keymap and the keys on the television.
    #[tokio::test]
    async fn a_headset_that_failed_and_is_still_found_is_not_where_the_next_player_starts() {
        let dir = tempfile::tempdir().unwrap();
        let (state, found, sink) = headset_chosen(&dir);
        let given = std::sync::Mutex::new(Vec::new());
        start_on(&state, &sink, &given).await.expect("started");
        assert_eq!(where_sound_is(&state, &sink).await, all_on(&tv()));
        // The headset comes and will not open: the change fails.
        found.lock().unwrap().push(buds());
        sink.refuses.lock().unwrap().push(buds().pcm);
        let change = state.audio.change(&*state.player, crate::audio::Want::Route).await;
        assert!(matches!(change, Err(crate::audio::ChangeError::NotApplied(_))), "{change:?}");
        assert_eq!(where_sound_is(&state, &sink).await, all_on(&tv()), "the route stays");
        // A channel in a new player.
        start_on(&state, &sink, &given).await.expect("started");
        assert_eq!(given.lock().unwrap()[1].device.as_ref().map(|d| d.id.clone()), Some(tv().id), "started on the route, not the candidate");
        assert_eq!(where_sound_is(&state, &sink).await, all_on(&tv()));
        // Tried again, as a channel's start does (`retry_route`): refused
        // again, then taken once the headset opens -- one device each time.
        crate::audio::reroute(&state.audio, &*state.player, &state.kodi).await;
        assert_eq!(where_sound_is(&state, &sink).await, all_on(&tv()));
        assert_eq!(sink.asked.lock().unwrap().len(), 2, "tried again on the new player");
        sink.refuses.lock().unwrap().clear();
        crate::audio::reroute(&state.audio, &*state.player, &state.kodi).await;
        assert_eq!(where_sound_is(&state, &sink).await, all_on(&buds()));
        assert!(matches!(state.audio.route(), Some(crate::audio::Route::Applied(_))));
    }

    /// (2) A player started while the route is selected and the devices
    /// found now make another candidate: it is given the route's plan,
    /// whole -- what its launch hands it decodes to that plan -- and the
    /// device it opens is that plan's.
    #[tokio::test]
    async fn a_new_live_player_opens_the_daemon_s_plan_whatever_the_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let (state, found, sink) = headset_chosen(&dir);
        // The headset found, no change run for it yet: the candidate moves,
        // the route does not.
        found.lock().unwrap().push(buds());
        let selected = state.audio.route().map(|route| route.plan().clone()).unwrap();
        assert_eq!(selected.device.as_ref().map(|d| d.id.clone()), Some(tv().id));
        assert_eq!(state.audio.now().2.device.map(|d| d.id), Some(buds().id), "the candidate is the headset");
        let given = std::sync::Mutex::new(Vec::new());
        start_on(&state, &sink, &given).await.expect("started");
        let given = given.lock().unwrap()[0].clone();
        assert_eq!(given, selected, "the route's plan, whole");
        let arg = crate::player::live_plan_arg(&given);
        let env = arg.strip_prefix(&format!("--setenv={}=", mediabox_core::audio::LIVE_PLAN_ENV)).unwrap();
        assert_eq!(mediabox_core::audio::plan_from_env(env), Ok(selected), "handed over whole");
        assert_eq!(where_sound_is(&state, &sink).await, all_on(&tv()));
        assert_eq!(state.audio.route(), Some(crate::audio::Route::Applied(given)));
    }

    /// (3) A headset comes while a player starts: its change waits for the
    /// start -- the plan the player was started on applied first -- and is
    /// then put to the new player. The last change made is where the
    /// daemon and the sink both are.
    #[tokio::test]
    async fn a_headset_coming_while_a_player_starts_waits_and_is_put_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let (state, found, sink) = headset_chosen(&dir);
        let (launching, launched) = tokio::sync::oneshot::channel::<()>();
        let (go, gone) = tokio::sync::oneshot::channel::<()>();
        let starting = {
            let state = Arc::clone(&state);
            let sink = Arc::clone(&sink);
            tokio::spawn(async move {
                let socket = state.player.socket().to_path_buf();
                let player = Arc::clone(&state.player);
                state
                    .player
                    .start_live_with(
                        &state.audio,
                        |plan| async move {
                            let _ = launching.send(());
                            let _ = gone.await;
                            crate::player::fake::sink_player(&socket, sink, &plan);
                            player.pretend_live().await;
                            Ok(())
                        },
                        || false,
                        QUICK,
                    )
                    .await
            })
        };
        launched.await.unwrap();
        found.lock().unwrap().push(buds());
        let mut change = {
            let state = Arc::clone(&state);
            tokio::spawn(async move { state.audio.change(&*state.player, crate::audio::Want::Route).await })
        };
        // While the player is being launched the change cannot run: the
        // bound is how long that is looked at, never what decides it.
        let early = tokio::time::timeout(std::time::Duration::from_millis(500), &mut change).await;
        assert!(early.is_err(), "the change ran during the start: {early:?}");
        assert!(sink.asked.lock().unwrap().is_empty());
        go.send(()).unwrap();
        starting.await.unwrap().expect("started");
        let change = change.await.unwrap();
        let change = change.expect("the headset put in force").expect("a change");
        assert_eq!(change.after.device.as_ref().map(|d| d.id.clone()), Some(buds().id));
        assert_eq!(where_sound_is(&state, &sink).await, all_on(&buds()));
        assert_eq!(*sink.asked.lock().unwrap(), vec![json!(buds().pcm)]);
    }

    /// (4) The player's socket up but not the plan's device open (a stand-in,
    /// or another device): no route applied and no success; the player is
    /// stopped. Nor a player whose socket never comes up.
    #[tokio::test]
    async fn a_player_that_did_not_open_the_plan_s_device_applies_no_route() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _found, sink) = headset_chosen(&dir);
        sink.refuses.lock().unwrap().push(tv().pcm);
        let given = std::sync::Mutex::new(Vec::new());
        let started = start_on(&state, &sink, &given).await;
        assert!(started.as_ref().is_err_and(|why| why.contains(&tv().pcm)), "{started:?}");
        assert!(matches!(state.audio.route(), Some(crate::audio::Route::Selected(_))), "{:?}", state.audio.route());
        assert!(state.player.playing().await.is_none(), "stopped");
        let socket = state.player.socket().to_path_buf();
        let silent = state
            .player
            .start_live_with(
                &state.audio,
                |_| async move {
                    // As `start` does: no socket left behind answers for it.
                    let _ = std::fs::remove_file(&socket);
                    Ok(())
                },
                || false,
                QUICK,
            )
            .await;
        assert!(silent.as_ref().is_err_and(|why| why.contains("soketi")), "{silent:?}");
        assert!(matches!(state.audio.route(), Some(crate::audio::Route::Selected(_))));
    }
}

/// Record the display owner, and say so if it cannot be recorded.
///
/// Never fatal. Failing to write a preference must not fail the switch a
/// person just asked for; it means the next boot falls back to the safe
/// default, which is a worse answer than the right one but not a broken box.
fn remember(owner: crate::owner::DisplayOwner) {
    if let Err(error) = crate::owner::write(owner) {
        eprintln!(
            "mediaboxd-rs: {} yazılamadı ({error}); açılış tercihi değişmedi",
            crate::owner::OWNER_FILE
        );
    }
}

/// Whether a unit this product does not own is running.
pub(crate) async fn unit_active(unit: &str) -> bool {
    crate::lifecycle::systemctl(&["is-active", "--quiet", unit])
        .await
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// The receiver of a live film, while it plays: its service's name for the
/// interface once the stream says it, and a receiver that has gone while the
/// player did not notice -- held on its last frame, or on an open() of a
/// FIFO nobody will write -- is the end of the film: its source's word is
/// recorded and the player stopped, which `follow_mpv` takes from there.
async fn follow_live(
    live: Arc<crate::live::LiveManager>,
    player: Arc<PlayerManager>,
    playback: Arc<crate::playback::Supervisor>,
    film: u64,
    here: u64,
) {
    use std::time::{Duration, Instant};
    let mut named = false;
    let mut gone_since: Option<(Instant, bool)> = None;
    for tick in 0u64.. {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if player.film() != here {
            return;
        }
        // What the multiplex says of its channels and programmes is kept as
        // it arrives, every two seconds at most.
        if tick % 4 == 0 {
            live.absorb_guide();
        }
        let status = live.read_status();
        if !named && let Some(name) = status.as_ref().and_then(|s| s.get("service_name")).and_then(Value::as_str) {
            player.name_if_unnamed(here, name).await;
            named = true;
        }
        let state = status.as_ref().and_then(|s| s.get("state")).and_then(Value::as_str).map(str::to_owned);
        let finished = matches!(state.as_deref(), Some("ended" | "failed"));
        // Asked of systemd only now and then: a receiver killed outright
        // writes no last status.
        let gone = finished || (tick % 10 == 9 && !crate::live::LiveManager::unit_active().await);
        if !gone {
            continue;
        }
        let natural = status.as_ref().and_then(|s| s.get("end")).and_then(Value::as_str) == Some("recording_end");
        let (since, natural) = *gone_since.get_or_insert((Instant::now(), natural));
        // A recording's end leaves the player its buffer to play out.
        let grace = Duration::from_secs(if natural { 20 } else { 5 });
        if since.elapsed() > grace {
            if let Some(end) = live.final_end().await {
                playback.source_ended(film, end);
            }
            if player.film() == here {
                player.stop().await;
            }
            return;
        }
    }
}

/// The display matched again under a playing live channel. The mode change
/// stops the HDMI sound device's stream, and nothing says so: measured
/// 2026-10-25, TRT ULTRA's mode changed under it, alsasink posted no error
/// and the sound stayed off. The kernel stops it inside the mode's commit
/// (hdmi-codec.c `plugged_cb` on plug-in, `snd_pcm_stop(SETUP)`: the PCM
/// was in SETUP 40 ms before the commit returned, 2026-11-06), so once the
/// owner says the mode is on, the player opens its sound device again
/// (`ao-reload`) at once; the picture is not touched. Its answer comes when
/// the device is open, or given up on. A fixed 1.5 s wait used to come
/// first: 1.5 s more of no sound after every mode change.
/// A live request given up for a newer one, on the timeline.
fn called_off_live(rid: u64, at: &str) -> Response {
    mediabox_core::timeline!("cancel", "rid={rid} at={at}");
    called_off()
}

/// `work`, a step of opening a film, with the display kept for that film
/// (`Output::film_opening`) -- until the opening is called off: Back is
/// answered then, not when the step is over.
async fn while_opening<T>(
    opening: &mut Option<crate::output::Opening>,
    starting: &crate::playback::Starting<'_>,
    work: impl Future<Output = T>,
) -> T {
    let mut work = std::pin::pin!(work);
    while let Some(open) = opening.as_mut() {
        tokio::select! {
            done = &mut work => return done,
            () = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
        }
        if starting.called_off() {
            *opening = None;
        } else {
            open.say();
        }
    }
    work.await
}

pub(crate) async fn rematch_live(
    player: &PlayerManager,
    output: &crate::output::Output,
    film: u64,
    cadence: mediabox_core::Cadence,
) {
    let asked = output.content_start_request(film, cadence);
    mediabox_core::timeline!(
        "rematch-start",
        "film={film} already={}",
        u8::from(matches!(&asked, Ok((chosen, _)) if chosen.applied))
    );
    let request = match asked {
        Ok((chosen, _)) if chosen.applied => return,
        Ok((_, request)) => request,
        Err(why) => {
            eprintln!("mediaboxd-rs: film {film}: display not matched: {why}");
            return;
        }
    };
    settle_rematch(player, output, film, request).await;
}

/// A match sent under playing film `film` (`rematch_live`, or the one that
/// ends a display trial): waited for, and the sound device opened again on
/// the new mode.
async fn settle_rematch(player: &PlayerManager, output: &crate::output::Output, film: u64, request: u64) {
    use std::time::Duration;
    for _ in 0..50 {
        if player.film() != film || output.content_progress(request) != crate::output::ContentProgress::Pending {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let applied = output.content_progress(request) == crate::output::ContentProgress::Applied;
    mediabox_core::timeline!("rematch-applied", "film={film} ok={}", u8::from(applied));
    match after_rematch(applied, player.film() == film) {
        // The sound is opened again where every change of the wire has it
        // opened (`follow_output_modes`), from the owner's report: not a
        // second time here.
        AfterRematch::Reload => {}
        AfterRematch::FilmChanged => {}
        AfterRematch::NotApplied => {
            mediabox_core::timeline!("rematch-failed", "film={film} why=not-applied");
            eprintln!("mediaboxd-rs: film {film}: the owner did not report the matched mode in 5 s");
        }
    }
}

/// Where following the wire's changes is said (`follow_output_modes`).
pub const OUTPUT_SOUND_HEALTH: &str = "/run/mediabox/output-sound.json";

/// Why a change of the wire did not have the sound opened again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoundSkip {
    /// Nothing plays.
    NotPlaying,
    /// The channel is still opening: its gate checks its sound itself; or
    /// the film is still held, its sound not let go yet.
    Opening,
    /// The sound goes somewhere the change did not touch (a headset, a USB
    /// device, another connector's).
    OtherRoute,
}

/// Whether a change of `connector`'s wire touches sound going to `plan`'s
/// device: the device is that connector's own.
pub fn route_touched(plan: &mediabox_core::AudioPlan, connector: &str) -> bool {
    plan.device.as_ref().and_then(|device| device.connector.as_deref()) == Some(connector)
}

/// Every change of the wire its owner reports (`output::ModeApplied`) --
/// a film's match, a person's trial, its end kept or taken back or timed
/// out, a colour format -- has the live channel's or the let-go film's
/// sound opened again on it, at once and once
/// (`PlayerManager::make_sound_current`): the commit
/// stopped HDMI's sound stream and nothing else says so (measured
/// 2026-11-11: a trial's 60 Hz kept the channel silent for its 15 s).
pub async fn follow_output_modes(
    output: Arc<crate::output::Output>,
    player: Arc<PlayerManager>,
    audio: Arc<crate::audio::Audio>,
    health: std::path::PathBuf,
) {
    let mut modes = output.modes();
    let mut counts = OutputSoundHealth::default();
    while modes.changed().await.is_ok() {
        let Some(change) = modes.borrow_and_update().clone() else { continue };
        let received = std::time::Instant::now();
        counts.mode_changes += 1;
        player.mode_applied(change.generation);
        let outcome = follow_one(&player, &audio, &change).await;
        let ms = received.elapsed().as_millis() as u64;
        match &outcome {
            Ok(crate::player::SoundOutcome::Reloaded { generation }) => {
                counts.not_current_ms_last = ms;
                counts.not_current_ms_total += ms;
                eprintln!("mediaboxd-rs: output generation {}: sound opened again (after {generation}) in {ms} ms", change.generation);
            }
            Ok(crate::player::SoundOutcome::Failed(why)) => {
                counts.alarm = Some(format!("generation {}: {why}", change.generation));
                eprintln!("mediaboxd-rs: output generation {}: the sound was not opened again: {why}", change.generation);
            }
            Ok(other) => mediabox_core::timeline!("sound-follow", "gen={} outcome={other:?}", change.generation),
            Err(skip) => {
                *counts.skipped.entry(format!("{skip:?}")).or_default() += 1;
                mediabox_core::timeline!("sound-follow", "gen={} skipped={skip:?}", change.generation);
            }
        }
        counts.last = Some(change.current.clone());
        counts.follow = player.sound_follow();
        let (sound, mode) = player.sound_generations();
        counts.sound_current = sound >= mode;
        if let Ok(text) = serde_json::to_string_pretty(&counts) {
            let temporary = health.with_extension("json.tmp");
            if std::fs::write(&temporary, text).is_ok() {
                let _ = std::fs::rename(&temporary, &health);
            }
        }
    }
}

/// One change of the wire, followed: the sound made current, or why not.
///
/// A film too, once it is let go: one whose display changed under it (a
/// container that gives no rate, matched from frames shown; a trial; its end)
/// had mpv go on writing to the stream the commit stopped. Kodi, on the same
/// file (Ray Gunn, measured 2026-12-22), closes its sink on OnLostDisplay and
/// opens it again on OnResetDisplay. A film still held is not touched: its
/// device may be prepared as the commit goes in (measured), but nothing is
/// played on it until it is let go, after the mode is on.
async fn follow_one(
    player: &PlayerManager,
    audio: &crate::audio::Audio,
    change: &crate::output::ModeApplied,
) -> Result<crate::player::SoundOutcome, SoundSkip> {
    let Some(playing) = player.playing().await else {
        return Err(SoundSkip::NotPlaying);
    };
    let (film, epoch) = (player.film(), player.epoch());
    let opening = match playing.live() {
        Some(_) => !player.live_open(epoch),
        None => player.holding(),
    };
    if opening {
        return Err(SoundSkip::Opening);
    }
    if !route_touched(&audio.in_force(), &change.connector) {
        return Err(SoundSkip::OtherRoute);
    }
    Ok(player.make_sound_current(film, epoch).await)
}

/// The health file of following the wire (`OUTPUT_SOUND_HEALTH`).
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct OutputSoundHealth {
    pub mode_changes: u64,
    pub last: Option<String>,
    pub sound_current: bool,
    /// From the owner's report to the sound open again, ms: the last and
    /// all of them.
    pub not_current_ms_last: u64,
    pub not_current_ms_total: u64,
    pub skipped: std::collections::BTreeMap<String, u64>,
    pub alarm: Option<String>,
    pub follow: crate::player::SoundFollow,
}

/// The live player's health file (mediabox-live `health::PATH`).
const LIVE_HEALTH: &str = "/run/mediabox-live/health.json";

/// Why the live player failed channel `epoch` shut by itself, from its last
/// health file: its gate's `failed`, if the file is that channel's.
fn player_failure(path: &str, epoch: u64) -> Option<String> {
    let health: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let gate = health.get("gate")?;
    (gate.get("epoch").and_then(Value::as_u64) == Some(epoch)).then(|| gate.get("failed").and_then(Value::as_str).map(str::to_string)).flatten()
}

/// Live channel `epoch`'s opening, done with the daemon's own parts.
struct LiveGate {
    player: Arc<PlayerManager>,
    output: Arc<crate::output::Output>,
    live: Arc<crate::live::LiveManager>,
    playback: Arc<crate::playback::Supervisor>,
    live_change: Arc<tokio::sync::Mutex<()>>,
    /// The player's number for its film.
    film: u64,
    /// The film's number in the playback's supervisor.
    playing: u64,
    epoch: u64,
    service_id: u16,
}

impl crate::live_gate::GateIo for LiveGate {
    fn current(&self) -> bool {
        self.player.epoch() == self.epoch && self.player.film() == self.film
    }
    fn stream_rate(&self) -> Option<f64> {
        self.live.stream_rate(self.service_id)
    }
    fn has_picture(&self) -> Option<bool> {
        self.live.has_picture(self.service_id)
    }
    fn receiver_waiting(&self) -> bool {
        self.live.receiver_waiting()
    }
    async fn keep_waiting(&self) -> Result<(), String> {
        self.player.gate_wait(self.epoch).await
    }
    async fn player_gate(&self) -> Option<Value> {
        self.player
            .property("mediabox-gate")
            .await
            .filter(|gate| gate.get("epoch").and_then(Value::as_u64) == Some(self.epoch))
    }
    fn start_mode(&self, cadence: mediabox_core::Cadence) -> Result<(bool, u64), String> {
        self.output.content_start_request(self.film, cadence).map(|(chosen, request)| (chosen.applied, request))
    }
    fn mode_progress(&self, request: u64) -> crate::output::ContentProgress {
        self.output.content_progress(request)
    }
    fn mode_changed(&self) {
        self.player.mode_applied(self.output.mode_generation());
    }
    fn sound_current(&self) -> bool {
        self.player.sound_current()
    }
    async fn reload_sound(&self) -> Result<(), String> {
        self.player.reload_sound().await
    }
    async fn open(&self, outcome: &str) -> Result<(), String> {
        self.player.gate_open(self.epoch, outcome).await
    }
    fn matched(&self, cadence: mediabox_core::Cadence) {
        self.player.set_live_cadence(self.epoch, cadence);
    }
    /// Under the lock a channel change holds to the end: the channel is
    /// either still this one, and ended here, or a newer one, and not touched.
    /// The film ends as a player's own error does (`follow_mpv`); whichever
    /// of the two comes first stops the player and the receiver.
    async fn give_up(&self, code: &str) -> bool {
        let _change = self.live_change.lock().await;
        if !self.current() {
            return false;
        }
        mediabox_core::timeline!("gate-fail", "epoch={} code={code}", self.epoch);
        // A player gone already ended by its own word: its last health file
        // says why (`player-timeout`, `sound-failed`), and that is the code,
        // not what asking a player that is no more came to.
        let mut code = code.to_string();
        if let Err(why) = self.player.gate_fail(self.epoch, &code).await {
            eprintln!("mediaboxd-rs: live channel (epoch {}): the player did not take its failure: {why}", self.epoch);
            if let Some(own) = player_failure(LIVE_HEALTH, self.epoch) {
                code = own;
            }
        }
        mediabox_core::timeline!("gate-fail", "epoch={} code={code}", self.epoch);
        let signal = crate::playback::Signal::EndFile { reason: "error".into(), error: Some(format!("Kanal açılamadı ({code})")) };
        if self.playback.finish(self.playing, signal).is_some() && self.player.film() == self.film {
            self.player.stop().await;
            self.live.stop().await;
        }
        true
    }
    fn own_failure(&self) -> Option<String> {
        player_failure(LIVE_HEALTH, self.epoch)
    }
}

/// What a display re-match under a live channel goes on to, once the wait
/// for the owner is over: the sound device opened again only for the film
/// it was matched for, and only once the mode is on -- a mode that was not
/// applied has stopped nothing, and another film's mode is that film's.
#[derive(Debug, PartialEq, Eq)]
enum AfterRematch {
    Reload,
    NotApplied,
    FilmChanged,
}

fn after_rematch(applied: bool, same_film: bool) -> AfterRematch {
    match (same_film, applied) {
        (false, _) => AfterRematch::FilmChanged,
        (true, false) => AfterRematch::NotApplied,
        (true, true) => AfterRematch::Reload,
    }
}

/// The frame rate the worker's probe read from the film's file (ffprobe's
/// `r_frame_rate` of its default video track, else its first), from the
/// session's `media`.
///
/// A Matroska file without a default duration has mpv give no
/// `container-fps`. Ray Gunn (2026-12-22, HEVC 4K, E-AC-3): mpv none, ffprobe
/// 24/1 (its `avg_frame_rate` 293/12 = 24.417, the rate Kodi's demuxer takes
/// for Matroska and finds no mode for). Matched from frames shown instead,
/// the display changed 9 s into the film under its Dolby Digital; the Sony's
/// Kodi, never changing its mode, played it clean. From the probe it changes
/// once, held, before the film's sound is let go (the device may already be
/// open: measured, it was prepared as the commit went in, and played only
/// after). A probe can read a rate the frames do not keep (`r_frame_rate` is
/// the stream's time base guess); the frames shown are checked once after,
/// and a clearly other rate is matched then.
fn probed_rate(session: &Value) -> Option<f64> {
    // The track the worker decides by (`MediaInfo::primary_video`): the
    // default one, else the first.
    let tracks = session.get("media")?.get("video")?.as_array()?;
    let track = tracks
        .iter()
        .find(|track| track.get("default").and_then(Value::as_bool) == Some(true))
        .or_else(|| tracks.first())?;
    track.get("fps")?.as_f64()
}

/// Said when an HDR film is refused and no display has been read.
const DISPLAY_NOT_READ: &str =
    "Bu kaynak HDR; bağlı ekranın HDR gösterip göstermediği henüz okunamadı. Ekran açıkken yeniden deneyin.";

/// The display for the length of one film: matched to its frame rate before a
/// frame moves, and put back when it ends.
///
/// The player opens paused (`MEDIABOX_PLAYER_HOLD`). Its own reading of the
/// container -- `container-fps` -- is there as soon as the file is open,
/// before the first frame is shown, and the refresh is chosen from it by the
/// same offer every other display decision comes from
/// ([`mediabox_core::OutputOffer::content_mode`]); the interface, which holds
/// the display, commits it. The film is let go once the owner has reported
/// the mode committed and the television has had a moment to lock to it.
///
/// A container that does not say is matched, still held, from the worker's
/// probe of the file (`probed_rate`). One the probe could not read either (a
/// raw elementary stream, a live source) is
/// let go at once and measured instead: `estimated-vf-fps`, from frames the
/// player has actually shown, once a few seconds of them exist. The display
/// then changes under a playing film -- rarer, and later, but right.
///
/// Live television is not held and has no container rate: its display is
/// matched at its opening, before its first picture is shown
/// (`live_gate`), to the rate its receiver reads from the video's own
/// sequence parameter set (`mediabox_dvb::ts::VideoInfo`): for 1080i25 the
/// 50 fields a second MPP's deinterlacer puts out. Here only a change of
/// that rate while it plays is followed (`follow_live_format`).
///
/// Whatever happens, the film is let go: a player never stays held because
/// the display could not be matched.
async fn follow_film(
    player: Arc<PlayerManager>,
    output: Arc<crate::output::Output>,
    film: u64,
    receiver: Option<Arc<crate::live::LiveManager>>,
    probed: Option<f64>,
    // The owner keeps the film's HDR for the mode's commit while this is open.
    mut deciding: Option<crate::output::FilmDeciding>,
) {
    use std::time::Duration;
    // Live television: its display was matched at its opening, before its
    // first picture (`live_gate`); what is left is the stream changing its
    // format while it plays.
    if let Some(receiver) = receiver {
        follow_live_format(&player, &output, film, &receiver).await;
        output.content_end(film);
        return;
    }
    let tick = Duration::from_millis(100);
    let rate = |value: Option<Value>| value.and_then(|value| value.as_f64()).and_then(mediabox_core::Cadence::from_fps);
    let mut cadence = None;
    for _ in 0..80 {
        if player.film() != film {
            return;
        }
        if let Some(found) = rate(player.property("container-fps").await) {
            cadence = Some((found, "container-fps"));
            break;
        }
        // The file is open and its container gives no rate: the worker's
        // probe of the same file does, before a frame moves.
        if let Some(found) = probed.and_then(mediabox_core::Cadence::from_fps)
            && player.property("file-format").await.is_some()
        {
            cadence = Some((found, "the probe's r_frame_rate"));
            break;
        }
        tokio::time::sleep(tick).await;
    }
    if cadence.is_none() {
        drop(deciding.take());
        player.release(film).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        for _ in 0..40 {
            if player.film() != film {
                return;
            }
            if let Some(found) = rate(player.property("estimated-vf-fps").await) {
                cadence = Some((found, "estimated-vf-fps"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    match cadence {
        Some((cadence, from)) => {
            eprintln!("mediaboxd-rs: film {film}: {} fps from {from}", cadence.label());
            match output.content_start(film, cadence) {
                Ok(chosen) if !chosen.applied => {
                    // The owner commits on its next frame; the television
                    // then re-locks, which is a second or two of black.
                    for _ in 0..50 {
                        if player.film() != film || output.content_applied(film) {
                            break;
                        }
                        tokio::time::sleep(tick).await;
                    }
                    if output.content_applied(film) {
                        // The television re-locks to the new mode.
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                    } else {
                        eprintln!("mediaboxd-rs: film {film}: the owner did not report the matched mode");
                    }
                }
                Ok(_) => {}
                Err(why) => eprintln!("mediaboxd-rs: film {film}: display not matched: {why}"),
            }
        }
        None => eprintln!("mediaboxd-rs: film {film}: no frame rate to match"),
    }
    drop(deciding.take());
    player.release(film).await;
    if let Some((probed, "the probe's r_frame_rate")) = cadence {
        // Matched again only on a rate the frames keep: the same reading
        // three times running, a second apart. A film that ends meanwhile
        // goes on to its end below, where its display is put back.
        tokio::time::sleep(Duration::from_secs(3)).await;
        let mut seen: Option<(mediabox_core::Cadence, u32)> = None;
        for _ in 0..12 {
            if player.film() != film {
                break;
            }
            let shown = rate(player.property("estimated-vf-fps").await);
            seen = match (shown, seen) {
                (Some(shown), Some((before, count))) if shown == before => Some((shown, count + 1)),
                (Some(shown), _) => Some((shown, 1)),
                (None, _) => None,
            };
            if let Some((shown, 3)) = seen {
                if shown != probed && player.film() == film {
                    eprintln!(
                        "mediaboxd-rs: film {film}: the frames run at {} fps, not the probe's {}; matched again",
                        shown.label(),
                        probed.label()
                    );
                    rematch_live(&player, &output, film, shown).await;
                }
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    // Until it ends. The player going quiet twice running is the end too:
    // a film that finishes exits by itself and nobody calls stop.
    let mut silent = 0;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if player.film() != film {
            break;
        }
        if player.answers().await {
            silent = 0;
        } else {
            silent += 1;
            if silent >= 2 {
                break;
            }
        }
    }
    output.content_end(film);
}

/// A live channel as it plays: a stream that changes its rate (a
/// broadcaster's format change, say) gets the display matched again -- a
/// format change of its own, under a playing channel, apart from the
/// channel's opening. Until the channel ends, or the player goes quiet
/// twice running.
async fn follow_live_format(player: &PlayerManager, output: &crate::output::Output, film: u64, receiver: &crate::live::LiveManager) {
    use std::time::Duration;
    let mut silent = 0;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if player.film() != film {
            return;
        }
        let epoch = player.epoch();
        if let Some(opened) = player.live_cadence(epoch)
            && let Some(service_id) = receiver.live_service()
            && let Some(now) = receiver.stream_rate(service_id).and_then(mediabox_core::Cadence::from_fps)
            && now != opened
        {
            eprintln!("mediaboxd-rs: film {film}: the stream went from {} to {} fps while it played", opened.label(), now.label());
            mediabox_core::timeline!("format-change", "film={film} epoch={epoch} from={} to={}", opened.label(), now.label());
            player.set_live_cadence(epoch, now);
            rematch_live(player, output, film, now).await;
        }
        // A display trial that held the display under it has ended, and
        // the channel was matched again on the spot (`Output::rematch`).
        if let Some(request) = output.take_rematch(film) {
            mediabox_core::timeline!("rematch-start", "film={film} after=trial request={request}");
            settle_rematch(player, output, film, request).await;
        }
        if player.answers().await {
            silent = 0;
        } else {
            silent += 1;
            if silent >= 2 {
                return;
            }
        }
    }

}
