//! The box, as the power policy needs it (`power::Port`): who has the display,
//! what Kodi and the browser are doing, and the television over HDMI-CEC.

use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mediabox_core::{ActiveSource, TvPower};
use serde_json::{Value, json};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1::{self, ExtIdleNotificationV1},
    ext_idle_notifier_v1::ExtIdleNotifierV1,
};

use crate::daemon::AppState;
use crate::kodi::KodiClient;
use crate::power::{Evidence, Owner, Port, Power, Unable};

const BROWSER_UNIT: &str = "mediabox-browser.service";
/// The browser unit's RuntimeDirectory, where its compositor listens.
const BROWSER_RUNTIME: &str = "/run/mediabox-browser";
/// Five pictures a second or more is a video; a page's one or two are not.
const DECODING_OVER: Duration = Duration::from_secs(2);
const DECODING: u64 = 10;
/// Chromium holds no inhibitor for a video without sound, and one it decodes
/// itself moves no decoder either. Drawing one costs 18-46 % of a core at
/// 25 Hz and still 2.4-3.7 % at one picture a second, against 0-1 % for a page
/// that lies still. A page that keeps moving cannot be told from one, so it is
/// taken as playing too.
const BROWSER_OVER: Duration = Duration::from_secs(10);
const PAGE_AT_WORK: Duration = Duration::from_millis(150);
const RETRY: Duration = Duration::from_secs(2);

/// The follower of one owner, and how to end it.
enum Follower {
    Kodi(tokio::task::JoinHandle<()>),
    Browser(Arc<Mutex<Option<UnixStream>>>),
}

pub struct DaemonPort {
    pub state: Arc<AppState>,
    follower: Mutex<Option<Follower>>,
}

impl DaemonPort {
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state, follower: Mutex::new(None) }
    }
}

impl Port for DaemonPort {
    async fn owner(&self) -> Owner {
        // The gate says a handover begins just before it takes its lock.
        for _ in 0..120 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if !self.state.surface.changing() {
                break;
            }
        }
        match self.state.surface.status().await.active {
            mediabox_core::Surface::Ui => Owner::Interface,
            mediabox_core::Surface::Kodi => Owner::Kodi,
            mediabox_core::Surface::Idle => {
                if crate::daemon::unit_active(BROWSER_UNIT).await { Owner::Browser } else { Owner::Other }
            }
        }
    }

    fn can_sleep(&self) -> Result<(), Unable> {
        self.state.can_sleep()
    }

    async fn ask(&self, owner: Owner, wait: Duration) -> (Evidence, Duration) {
        if owner != Owner::Kodi {
            return (Evidence::Unknown, Duration::ZERO);
        }
        let evidence = kodi_evidence(&self.state.kodi).await;
        // Kodi says whether it has been idle for so many seconds, not for how
        // many: asked of twenty steps at once, in one call.
        let seconds = wait.as_secs().max(1);
        let steps: Vec<(u64, String)> = (1..=20)
            .map(|step| (seconds * step).div_ceil(20))
            .map(|step| (step, format!("System.IdleTime({step})")))
            .collect();
        let names: Vec<&str> = steps.iter().map(|(_, name)| name.as_str()).collect();
        let idle = self
            .state
            .kodi
            .call("XBMC.GetInfoBooleans", Some(json!({"booleans": names})))
            .await
            .ok()
            .and_then(|answer| {
                let mut idle = 0;
                for (step, name) in &steps {
                    if answer.get(name).and_then(Value::as_bool)? {
                        idle = *step;
                    }
                }
                Some(idle)
            });
        match idle {
            Some(idle) if idle >= seconds => (evidence, wait),
            Some(idle) => (evidence, Duration::from_secs(idle)),
            None => (Evidence::Unknown, Duration::ZERO),
        }
    }

    async fn busy(&self, owner: Owner) -> Option<&'static str> {
        if crate::power::sounding(Path::new("/proc/asound")) {
            return Some("ses çalıyor");
        }
        // A film the daemon before this one started has no record here, but its
        // player still answers.
        if owner == Owner::Interface && UnixStream::connect(self.state.player.socket()).is_ok() {
            let paused = self.state.player.property("pause").await == Some(Value::Bool(true));
            if !paused && self.state.player.property("eof-reached").await != Some(Value::Bool(true)) {
                return Some("film oynuyor");
            }
        }
        let pictures = || std::fs::read_to_string("/proc/interrupts").map(|text| crate::power::decoded(&text));
        let browser = if owner == Owner::Browser { Some(browser_accounts().await) } else { None };
        let page = || browser.as_ref().map(|file| file.as_deref().and_then(page_work));
        let (before, worked) = (pictures(), page());
        tokio::time::sleep(if browser.is_some() { BROWSER_OVER } else { DECODING_OVER }).await;
        match (worked, page()) {
            (None, _) => {}
            (Some(Some(before)), Some(Some(after))) if after.saturating_sub(before) < PAGE_AT_WORK => {}
            (Some(Some(_)), Some(Some(_))) => return Some("tarayıcıda hareket var"),
            _ => return Some("tarayıcı okunamıyor"),
        }
        match (before, pictures()) {
            (Ok(before), Ok(after)) if after.saturating_sub(before) >= DECODING => Some("video çözülüyor"),
            (Ok(_), Ok(_)) => None,
            _ => Some("video çözücüler okunamıyor"),
        }
    }

    async fn sleep(&self, still: impl Fn() -> bool + Send + 'static) -> Result<bool, String> {
        let state = Arc::clone(&self.state);
        let adapter = state.cec.adapter_quiet()?;
        blocking(move || {
            let policy = &state.cec.policy;
            let mut last = Err("gönderilemedi".to_string());
            for round in 0..crate::cec::SEND_ATTEMPTS {
                if round > 0 {
                    pause();
                }
                // Before it is sent: a daemon stopped in between leaves the
                // next one to ask the television which it was.
                policy.session_update(|session| session.rested = true);
                // Whether anybody is back is asked last.
                if state.can_sleep().is_err() || !still() {
                    // One that failed may have arrived all the same: then it
                    // counts as sent, and somebody who is back wakes it.
                    if round == 0 {
                        policy.session_update(|session| session.rested = false);
                    }
                    return Ok(round > 0);
                }
                last = crate::cec::Bus::standby(&adapter, mediabox_cec::policy::TV).map(|()| true);
                if last.is_ok() {
                    return last;
                }
            }
            policy.session_update(|session| session.rested = false);
            last
        })
        .await
    }

    async fn slept(&self) -> Option<bool> {
        let adapter = self.state.cec.adapter_quiet().ok()?;
        let power = blocking(move || crate::cec::Bus::power_status(&adapter)).await.ok()?;
        let slept = match power {
            TvPower::Standby => Some(true),
            TvPower::On => Some(false),
            TvPower::Unknown => None,
        };
        if slept == Some(false) {
            self.state.cec.policy.session_update(|session| session.rested = false);
        }
        slept
    }

    async fn wake(&self) -> Result<(), String> {
        // Taken to another input meanwhile, it is somebody else's picture.
        if self.state.cec.policy.session().active_source == ActiveSource::Other {
            self.state.cec.policy.session_update(|session| session.rested = false);
            return Ok(());
        }
        if !self.state.cec.policy.enabled() {
            return Err("HDMI-CEC kapalı".into());
        }
        let adapter = self.state.cec.adapter_quiet()?;
        blocking(move || {
            use crate::cec::Bus;
            crate::cec::attempt(|| adapter.wake(), &mut pause)?;
            crate::cec::attempt(|| Bus::active_source(&adapter), &mut pause)
        })
        .await?;
        self.state.cec.policy.session_update(|session| {
            session.rested = false;
            session.active_source = ActiveSource::Us;
        });
        Ok(())
    }

    fn follow(&self, owner: Owner, session: u64) {
        let mut follower = self.follower.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match follower.take() {
            Some(Follower::Kodi(task)) => task.abort(),
            Some(Follower::Browser(socket)) => {
                if let Some(socket) = socket.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take() {
                    let _ = socket.shutdown(std::net::Shutdown::Both);
                }
            }
            None => {}
        }
        let power = Arc::clone(&self.state.power);
        *follower = match owner {
            Owner::Kodi => Some(Follower::Kodi(tokio::spawn(follow_kodi(
                power,
                Arc::clone(&self.state.kodi),
                self.state.kodi_events,
                session,
            )))),
            Owner::Browser => {
                let socket = Arc::new(Mutex::new(None));
                let held = Arc::clone(&socket);
                let _ = std::thread::Builder::new()
                    .name("mediabox-browser-idle".into())
                    .spawn(move || follow_browser(&power, session, &held));
                Some(Follower::Browser(socket))
            }
            Owner::Interface | Owner::Other => None,
        };
    }
}

fn pause() {
    std::thread::sleep(Duration::from_millis(250));
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|error| Err(error.to_string()))
}

impl AppState {
    /// Whether the television can be put to sleep for nobody using the box:
    /// over HDMI-CEC, and only while it is known to be showing this box. One
    /// that is on another input, or may be, is somebody else's picture.
    pub fn can_sleep(&self) -> Result<(), Unable> {
        let unsupported = |why: &str| Err(Unable::Unsupported(why.into()));
        if !self.cec.policy.enabled() {
            return unsupported("HDMI-CEC kapalı");
        }
        if self.cec.adapter_quiet().is_err() {
            return unsupported("HDMI-CEC kullanılamıyor");
        }
        match self.cec.policy.session().active_source {
            ActiveSource::Us => Ok(()),
            ActiveSource::Other => Err(Unable::NotNow("TV başka girişte".into())),
            ActiveSource::Unknown => Err(Unable::NotNow("TV girişi bilinmiyor".into())),
        }
    }
}

// -------------------------------------------------------------------- Kodi

/// What Kodi's own player list says. Its music counts: the television that
/// would go dark is the one it is heard from.
pub async fn kodi_evidence(kodi: &KodiClient) -> Evidence {
    let Ok(players) = kodi.active_players().await else { return Evidence::Unknown };
    for player in &players {
        if player.get("type").and_then(Value::as_str) == Some("picture") {
            return Evidence::Playing;
        }
        let Some(id) = player.get("playerid").and_then(Value::as_i64) else { return Evidence::Unknown };
        let speed = kodi
            .call("Player.GetProperties", Some(json!({"playerid": id, "properties": ["speed"]})))
            .await
            .ok()
            .and_then(|answer| answer.get("speed").and_then(Value::as_i64));
        match speed {
            Some(0) => {}
            Some(_) => return Evidence::Playing,
            None => return Evidence::Unknown,
        }
    }
    Evidence::Quiet
}

/// What one of Kodi's notifications means here.
#[derive(Debug, PartialEq, Eq)]
enum Said {
    Plays,
    /// Stopped or paused: the player list says whether anything is left.
    Look,
    /// Its screensaver went away, which only somebody's input does.
    Used,
    Nothing,
}

fn said(message: &Value) -> Said {
    match message.get("method").and_then(Value::as_str).unwrap_or_default() {
        "Player.OnPlay" | "Player.OnResume" | "Player.OnAVStart" => Said::Plays,
        "Player.OnPause" | "Player.OnStop" | "Player.OnSpeedChanged" => Said::Look,
        "GUI.OnScreensaverDeactivated" | "GUI.OnDPMSDeactivated" => Said::Used,
        _ => Said::Nothing,
    }
}

/// Asks Kodi what it plays, and says it unless a notification came first.
/// Answers whether that is known now.
async fn ask_kodi(power: &Power, kodi: &KodiClient, session: u64) -> bool {
    let asked = power.asking();
    let evidence = kodi_evidence(kodi).await;
    power.answered(asked, session, evidence) && evidence != Evidence::Unknown
}

async fn follow_kodi(power: Arc<Power>, kodi: Arc<KodiClient>, events: std::net::SocketAddr, session: u64) {
    use tokio::io::AsyncReadExt;
    const ASK_AGAIN_AT_MOST: Duration = Duration::from_secs(60);
    while power.session() == session {
        if let Ok(mut stream) = tokio::net::TcpStream::connect(events).await {
            // One that did not answer is asked again, less and less often:
            // it is taken as playing only for as long as it does not.
            let mut again = RETRY;
            let mut ask_at = tokio::time::Instant::now() + again;
            let mut answered = ask_kodi(&power, &kodi, session).await;
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let read = tokio::select! {
                    read = stream.read(&mut chunk) => read,
                    _ = tokio::time::sleep_until(ask_at), if !answered => {
                        answered = ask_kodi(&power, &kodi, session).await;
                        again = (again * 2).min(ASK_AGAIN_AT_MOST);
                        ask_at = tokio::time::Instant::now() + again;
                        continue;
                    }
                };
                let Ok(read @ 1..) = read else { break };
                buffer.extend_from_slice(&chunk[..read]);
                for message in crate::playback::split_json(&mut buffer) {
                    match said(&message) {
                        Said::Plays => {
                            power.app(session, Evidence::Playing);
                            answered = true;
                        }
                        Said::Look => {
                            answered = ask_kodi(&power, &kodi, session).await;
                            again = RETRY;
                            ask_at = tokio::time::Instant::now() + again;
                        }
                        Said::Used => power.used_in(session, Instant::now()),
                        Said::Nothing => {}
                    }
                }
            }
        }
        // Closed, or not listening yet: nothing is known of it.
        power.app(session, Evidence::Unknown);
        tokio::time::sleep(RETRY).await;
    }
}

// ----------------------------------------------------------------- browser

/// Where the kernel keeps the browser's processor time: its unit has a login
/// session of its own (PAMName=), and its processes are in that one's group.
async fn browser_accounts() -> Option<PathBuf> {
    let answer =
        crate::lifecycle::systemctl(&["show", "--property=MainPID", "--value", BROWSER_UNIT]).await.ok()?;
    let pid: u32 = String::from_utf8_lossy(&answer.stdout).trim().parse().ok().filter(|pid| *pid > 1)?;
    let groups = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let group = groups.lines().find_map(|line| line.strip_prefix("0::/"))?;
    Some(Path::new("/sys/fs/cgroup").join(group).join("cpu.stat"))
}

fn page_work(file: &Path) -> Option<Duration> {
    let text = std::fs::read_to_string(file).ok()?;
    let used = text.lines().find_map(|line| line.strip_prefix("usage_usec "))?;
    used.trim().parse().ok().map(Duration::from_micros)
}

/// How long the compositor lets pass before it calls the browser idle. Not a
/// wait of the policy's: only how soon it is told the waits may begin, and
/// they are counted from the last use and not from then.
const BROWSER_QUIET: Duration = Duration::from_secs(10);

/// Follows the browser's compositor over its Wayland socket. `ext-idle-notify`
/// says `idled` when nobody has touched the seat for [`BROWSER_QUIET`] and no
/// client holds an idle inhibitor -- which is what Chromium takes while a
/// video plays -- and `resumed` at the first input or the first inhibitor.
fn follow_browser(power: &Arc<Power>, session: u64, held: &Mutex<Option<UnixStream>>) {
    let mut said = String::new();
    while power.session() == session {
        let why = match listen(power, session, held) {
            Ok(()) => "bağlantı kapandı".to_string(),
            Err(error) => error.to_string(),
        };
        power.app(session, Evidence::Unknown);
        if why != said {
            eprintln!("mediaboxd.power browser compositor: {why}");
            said = why;
        }
        std::thread::sleep(RETRY);
    }
}

fn listen(power: &Arc<Power>, session: u64, held: &Mutex<Option<UnixStream>>) -> io::Result<()> {
    let stream = UnixStream::connect(wayland_socket(Path::new(BROWSER_RUNTIME))?)?;
    *held.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(stream.try_clone()?);
    // The display changed hands before there was a socket to shut.
    if power.session() != session {
        return Ok(());
    }
    let connection = Connection::from_socket(stream).map_err(io::Error::other)?;
    let (globals, mut queue) = registry_queue_init::<Listener>(&connection).map_err(io::Error::other)?;
    let handle = queue.handle();
    let notifier: ExtIdleNotifierV1 = globals.bind(&handle, 1..=1, ()).map_err(io::Error::other)?;
    let seat: wl_seat::WlSeat = globals.bind(&handle, 1..=1, ()).map_err(io::Error::other)?;
    let _notification = notifier.get_idle_notification(BROWSER_QUIET.as_millis() as u32, &seat, &handle, ());
    let mut listener = Listener { power: Arc::clone(power), session };
    power.app(session, Evidence::InUse);
    loop {
        queue.blocking_dispatch(&mut listener).map_err(io::Error::other)?;
    }
}

fn wayland_socket(runtime: &Path) -> io::Result<PathBuf> {
    std::fs::read_dir(runtime)?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("wayland-") && !name.ends_with(".lock"))
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Wayland soketi yok"))
}

struct Listener {
    power: Arc<Power>,
    session: u64,
}

impl Dispatch<ExtIdleNotificationV1, ()> for Listener {
    fn event(
        listener: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => {
                let now = Instant::now();
                listener.power.quiet_since(listener.session, now.checked_sub(BROWSER_QUIET).unwrap_or(now));
            }
            ext_idle_notification_v1::Event::Resumed => listener.power.in_use(listener.session),
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Listener {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

wayland_client::delegate_noop!(Listener: ignore wl_seat::WlSeat);
wayland_client::delegate_noop!(Listener: ExtIdleNotifierV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kodis_notifications_are_read_for_what_they_say_of_playing() {
        let of = |method: &str| said(&json!({"jsonrpc": "2.0", "method": method}));
        assert_eq!(of("Player.OnPlay"), Said::Plays);
        assert_eq!(of("Player.OnResume"), Said::Plays);
        assert_eq!(of("Player.OnPause"), Said::Look);
        assert_eq!(of("Player.OnStop"), Said::Look);
        assert_eq!(of("GUI.OnScreensaverDeactivated"), Said::Used);
        assert_eq!(of("GUI.OnScreensaverActivated"), Said::Nothing);
        assert_eq!(said(&json!({"id": 1, "result": {}})), Said::Nothing);
    }
}
