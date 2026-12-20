//! Talking to the control plane.
//!
//! mediaboxd-rs is the only thing this interface talks to. Not the media
//! worker, not the streaming server, not Kodi: those are all loopback services
//! the daemon owns, and going round it would mean reimplementing decisions it
//! already makes.
//!
//! The transport is the daemon's own socket rather than its HTTP listener: one
//! line of JSON in, one line of JSON out, over /run/mediabox/mediaboxd.sock.
//! That is what mediaboxctl uses, and the request vocabulary is a closed enum
//! in mediabox-core, so there is no way to ask for something that is not a
//! command.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

pub const DEFAULT_SOCKET: &str = "/run/mediabox/mediaboxd.sock";

/// The daemon refuses a request over 64 KiB, so a reply larger than that is a
/// bug on one side or the other rather than something to keep reading.
const MAX_LINE: u64 = 1024 * 1024;

/// How long the questions asked on a timer wait for their answer. Measured on
/// the Plus they take 20 to 110 ms; these are where a control plane that has
/// stopped answering is told from a slow one, so that what asks every second
/// does not leave a thread behind for each time it asked.
const CAPTION_DEADLINE: Duration = Duration::from_secs(3);
const FILM_DEADLINE: Duration = Duration::from_secs(10);
/// `status` asks Kodi (2 s) and the media worker (30 s) in turn, and answers
/// without them: longer than both, so a worker that hangs does not take the
/// machine's own readings with it.
const MACHINE_DEADLINE: Duration = Duration::from_secs(40);

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Malformed(serde_json::Error),
    /// The daemon answered, and the answer was no.
    Refused {
        code: String,
        message: String,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "denetim düzlemine ulaşılamadı: {e}"),
            Error::Malformed(e) => write!(f, "yanıt çözülemedi: {e}"),
            Error::Refused { message, .. } => write!(f, "{message}"),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Malformed(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone)]
pub struct Client {
    socket: PathBuf,
}

impl Client {
    pub fn new(socket: impl AsRef<Path>) -> Self {
        Self {
            socket: socket.as_ref().to_path_buf(),
        }
    }

    /// A question asked again and again, or drawn from while it is fresh: one
    /// not answered by then is given up on, and the next one asked. A request
    /// that changes something, or that fans out to addons and radios, is not
    /// one of these: only its own answer says whether it was done.
    async fn ask(&self, deadline: Duration, request: Value) -> Result<Value> {
        match tokio::time::timeout(deadline, self.call(request)).await {
            Ok(answer) => answer,
            Err(_) => Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{} saniyede yanıt gelmedi", deadline.as_secs()),
            ))),
        }
    }

    /// One request, one connection. The daemon closes after answering anything
    /// but input_monitor, and holding a socket open across a Kodi handover only
    /// means discovering it is dead at the worst moment.
    pub async fn call(&self, request: Value) -> Result<Value> {
        let stream = UnixStream::connect(&self.socket).await?;
        let (read_half, mut write_half) = stream.into_split();

        let mut line = serde_json::to_vec(&request)?;
        line.push(b'\n');
        write_half.write_all(&line).await?;
        write_half.flush().await?;

        let mut reader = BufReader::new(read_half).take(MAX_LINE);
        let mut answer = String::new();
        reader.read_line(&mut answer).await?;

        let envelope: Envelope = serde_json::from_str(answer.trim_end())?;
        if envelope.ok {
            Ok(envelope.result.unwrap_or(Value::Null))
        } else {
            let error = envelope.error.unwrap_or(WireError {
                code: "UNKNOWN".into(),
                message: "denetim düzlemi bir neden bildirmedi".into(),
            });
            Err(Error::Refused {
                code: error.code,
                message: error.message,
            })
        }
    }

    pub async fn typed<T: DeserializeOwned>(&self, request: Value) -> Result<T> {
        let value = self.call(request).await?;
        Ok(serde_json::from_value(value)?)
    }

    pub async fn home_catalogs(&self) -> Result<crate::model::HomeCatalogs> {
        self.typed(json!({"command": "media_home_catalogs"})).await
    }

    /// The first `limit` items of one catalogue of the home surface.
    pub async fn catalog_row(
        &self,
        kind: &str,
        id: &str,
        addon_id: &str,
        limit: u32,
    ) -> Result<crate::model::CatalogItems> {
        self.typed(json!({
            "command": "media_catalog",
            "media_type": kind,
            "id": id,
            "addon_id": addon_id,
            "limit": limit,
        }))
        .await
    }

    pub async fn library(&self) -> Result<crate::model::LibraryListing> {
        self.typed(json!({"command": "media_library"})).await
    }

    pub async fn meta(&self, kind: &str, id: &str) -> Result<crate::model::MetaEnvelope> {
        self.typed(json!({"command": "media_meta", "media_type": kind, "id": id}))
            .await
    }

    pub async fn library_item(&self, id: &str) -> Result<crate::model::LibraryItemEnvelope> {
        self.typed(json!({"command": "media_library_item", "id": id}))
            .await
    }

    /// Kept as a raw value as well as a parsed one: the exact stream descriptor
    /// an addon sent is what has to be handed back when the viewer picks it,
    /// and a round trip through our own struct would drop the fields we do not
    /// model. A series is asked about the episode's own id, never about itself.
    /// `query` names the source discovery the ask belongs to (see
    /// `spawn_sources`).
    pub async fn streams(
        &self,
        kind: &str,
        id: &str,
        video_id: Option<&str>,
        query: Option<&str>,
    ) -> Result<Value> {
        let mut request = json!({"command": "media_streams", "media_type": kind, "id": id});
        if let Some(video) = video_id {
            request["video_id"] = json!(video);
        }
        if let Some(query) = query {
            request["query"] = json!(query);
        }
        self.call(request)
            .await
    }

    /// A change to the account's record of a title; the media core applies
    /// stremio-core's rules to it and answers with how the title now stands.
    pub async fn account(&self, action: &str, change: Value) -> Result<crate::model::TitleState> {
        self.typed::<crate::model::TitleStateEnvelope>(
            json!({"command": "media_account", "action": action, "change": change}),
        )
        .await
        .map(|envelope| envelope.state)
    }

    pub async fn watch_state(&self, kind: &str, id: &str) -> Result<crate::model::TitleState> {
        self.typed::<crate::model::TitleStateEnvelope>(
            json!({"command": "media_watch_state", "media_type": kind, "id": id}),
        )
        .await
        .map(|envelope| envelope.state)
    }

    pub async fn search(&self, query: &str) -> Result<crate::model::SearchResults> {
        self.typed(json!({"command": "media_search", "query": query}))
            .await
    }

    pub async fn discover(&self) -> Result<crate::model::DiscoverCatalogs> {
        self.typed(json!({"command": "media_discover"})).await
    }

    /// One page of a catalogue, with its extras: the filters chosen and, past
    /// the first page, `skip`.
    pub async fn catalog(
        &self,
        kind: &str,
        id: &str,
        addon_id: &str,
        extra: &std::collections::BTreeMap<String, String>,
    ) -> Result<crate::model::CatalogItems> {
        self.typed(json!({
            "command": "media_catalog",
            "media_type": kind,
            "id": id,
            "addon_id": addon_id,
            "extra": extra,
        }))
        .await
    }

    pub async fn suggest(&self, query: &str) -> Result<crate::model::Suggestions> {
        self.typed(json!({"command": "media_suggest", "query": query}))
            .await
    }

    pub async fn plan_for_stream(&self, stream: &Value) -> Result<crate::model::Plan> {
        self.typed(json!({"command": "media_stream_plan", "stream": stream}))
            .await
    }

    pub async fn plan_for_url(&self, url: &str) -> Result<crate::model::Plan> {
        self.typed(json!({"command": "media_policy", "url": url}))
            .await
    }

    pub async fn play_here(
        &self,
        url: Option<&str>,
        stream: Option<&Value>,
        start_seconds: u64,
        title: Option<&str>,
        duration_seconds: Option<u64>,
        watch: Option<&Value>,
    ) -> Result<Value> {
        let mut request = json!({"command": "media_play_here", "start_seconds": start_seconds});
        if let Some(watch) = watch {
            request["watch"] = watch.clone();
        }
        // What the catalogue knows and the player cannot: see the request's own
        // documentation. Sent at the start rather than asked for later, because
        // by the time anything is playing the answer is already needed.
        if let Some(title) = title.filter(|title| !title.trim().is_empty()) {
            request["title"] = json!(title);
        }
        if let Some(seconds) = duration_seconds.filter(|seconds| *seconds > 0) {
            request["duration_seconds"] = json!(seconds);
        }
        // The addon's stream goes with its URL: the control plane plays the
        // URL, and the stream is the one last used of the title's video.
        if let Some(url) = url {
            request["url"] = json!(url);
        }
        if let Some(stream) = stream {
            request["stream"] = stream.clone();
        }
        self.call(request).await
    }

    /// Opens a chosen source in Kodi, from `start_seconds`: the daemon
    /// resolves it and hands the television to Kodi at the same time, and
    /// stops this process as part of that, so nothing after this call is
    /// guaranteed to run. The same request the web interface's "Kodi'de oynat"
    /// sends.
    pub async fn play_on_kodi(
        &self,
        url: Option<&str>,
        stream: Option<&Value>,
        start_seconds: u64,
        watch: Option<&Value>,
    ) -> Result<Value> {
        let mut request = json!({"command": "media_play_on_kodi", "start_seconds": start_seconds});
        if let Some(watch) = watch {
            request["watch"] = watch.clone();
        }
        // The addon's stream goes with its URL: the control plane plays the
        // URL, and the stream is the one last used of the title's video.
        if let Some(url) = url {
            request["url"] = json!(url);
        }
        if let Some(stream) = stream {
            request["stream"] = stream.clone();
        }
        self.call(request).await
    }

    /// The interface's own player, while it is running. Stop first, because
    /// it is the one a remote reaches by pressing Back.
    /// Hands a film that is playing here over to Kodi, at the second it had
    /// reached. The daemon reads the position off the player, stops it
    /// cleanly, and only then starts Kodi — and it stops this process as part
    /// of handing the display over, so nothing after this call is guaranteed
    /// to run.
    pub async fn handoff_to_kodi(&self) -> Result<Value> {
        self.call(json!({"command": "media_handoff_to_kodi"})).await
    }

    pub async fn stop_here(&self) -> Result<Value> {
        self.call(json!({"command": "media_stop_here"})).await
    }

    /// Stop the player only if it is still process `pid` playing a film.
    pub async fn stop_here_if(&self, pid: u32) -> Result<Value> {
        self.call(json!({"command": "media_stop_here_if", "pid": pid})).await
    }

    pub async fn status_here(&self) -> Result<Value> {
        self.ask(FILM_DEADLINE, json!({"command": "media_status_here"})).await
    }

    /// The subtitle line on screen now, asked several times a second.
    pub async fn subtitle_text_here(&self) -> Result<Value> {
        self.ask(CAPTION_DEADLINE, json!({"command": "media_subtitle_text_here"})).await
    }

    /// The settings the control plane keeps for subtitles and sound, which it
    /// answers without its player. One from before it could is asked for the
    /// film's whole status, which has them too.
    pub async fn subtitle_settings(&self) -> Result<Value> {
        match self.ask(FILM_DEADLINE, json!({"command": "subtitle_settings"})).await {
            Err(Error::Refused { .. }) => self.status_here().await,
            answer => answer,
        }
    }

    /// One of them, chosen: answered once it is kept. Given up on as a
    /// question is, and then read back: the choices behind it are not to
    /// wait for ever. A control plane from before that puts it on the film
    /// first, which can take as long as the media worker does.
    pub async fn keep_setting(&self, request: Value) -> Result<Value> {
        self.ask(MACHINE_DEADLINE, request).await
    }

    pub async fn transport_here(&self, action: Value) -> Result<Value> {
        self.call(json!({"command": "media_transport_here", "action": action}))
            .await
    }

    /// Opens an address in the box's browser application. The control plane
    /// whitelists the scheme and starts the unit; this interface does not get
    /// to run a browser, and does not want to.
    pub async fn browser_open(&self, url: &str) -> Result<Value> {
        self.call(json!({"command": "browser_open", "url": url}))
            .await
    }

    pub async fn kodi_status(&self) -> Result<Value> {
        self.ask(MACHINE_DEADLINE, json!({"command": "kodi_status"})).await
    }

    pub async fn kodi_play_pause(&self) -> Result<Value> {
        self.call(json!({"command": "kodi_play_pause"})).await
    }

    pub async fn kodi_stop(&self) -> Result<Value> {
        self.call(json!({"command": "kodi_stop"})).await
    }

    pub async fn kodi_seek(&self, seconds: i64) -> Result<Value> {
        self.call(json!({"command": "kodi_seek", "seconds": seconds}))
            .await
    }

    pub async fn kodi_restart(&self) -> Result<Value> {
        self.call(json!({"command": "kodi_restart"})).await
    }

    /// CEC, which the daemon owns. This interface never opens /dev/cec0: one
    /// process may hold that adapter and it is not this one.
    pub async fn cec_wake_tv(&self) -> Result<Value> {
        self.call(json!({"command": "cec_wake_tv"})).await
    }

    pub async fn cec_standby_tv(&self) -> Result<Value> {
        self.call(json!({"command": "cec_standby_tv"})).await
    }

    /// The display setting: its status, a trial, keeping or taking back a
    /// trial, or the report of what this process put on the wire. Every one
    /// answers with the daemon's whole account of the display.
    pub async fn output(&self, request: &mediabox_core::Request) -> Result<Value> {
        self.call(serde_json::to_value(request)?).await
    }

    /// What this process committed to the display. Not a request: it has a
    /// type of its own, which only the daemon's local socket takes.
    pub async fn owner_report(&self, report: &mediabox_core::OwnerReport) -> Result<Value> {
        self.call(serde_json::to_value(report)?).await
    }

    /// Any request the daemon's own protocol type describes, as it is: the
    /// wired ports use this, and answer with their whole account.
    pub async fn request(&self, request: &mediabox_core::Request) -> Result<Value> {
        self.call(serde_json::to_value(request)?).await
    }

    /// Save a fan curve for the next boot. The daemon validates it and writes
    /// the overlay; the kernel's pwm-fan is what drives the fan either way.
    pub async fn fan_curve_set(&self, curve: &mediabox_core::FanCurve) -> Result<Value> {
        if curve.profile == mediabox_core::FanProfile::Custom {
            self.call(json!({
                "command": "fan_curve_set",
                "profile": curve.profile,
                "points": curve.points,
            }))
            .await
        } else {
            self.call(json!({"command": "fan_curve_set", "profile": curve.profile}))
                .await
        }
    }

    pub async fn fan_curve_reset(&self) -> Result<Value> {
        self.call(json!({"command": "fan_curve_reset"})).await
    }

    /// The live receiver's startup method, kept for the next receiver. The
    /// answer is the method as the daemon kept it.
    pub async fn live_startup_policy_set(&self, policy: mediabox_core::LiveReceiverStartupPolicy) -> Result<Value> {
        self.call(json!({"command": "live_startup_policy_set", "policy": policy})).await
    }

    /// The signal-loss tolerance, kept and in force at once. The answer is
    /// the tolerance as the daemon kept it.
    pub async fn live_signal_tolerance_set(&self, tolerance: mediabox_core::LiveSignalTolerance) -> Result<Value> {
        self.call(json!({"command": "live_signal_tolerance_set", "tolerance": tolerance})).await
    }

    /// Restart or shut the appliance down. Called from exactly one place — a
    /// confirmation the viewer moved the focus onto and pressed — and the
    /// request body is a two-valued enum on both sides of the socket.
    pub async fn system_power(&self, action: mediabox_core::PowerAction) -> Result<Value> {
        self.call(json!({"command": "system_power", "action": action}))
            .await
    }

    pub async fn status(&self) -> Result<Value> {
        self.ask(MACHINE_DEADLINE, json!({"command": "status"})).await
    }

    // ------------------------------------------------------------ the radios
    //
    // All of these are the daemon's: rfkill, netplan and bluetoothctl are
    // root's, and this process runs under a unit that mounts /sys read-only.
    // The passphrase travels the same way a Stremio password does — a field in
    // a JSON body over a socket owned by root, never a process argument and
    // never printed.

    pub async fn wifi_status(&self) -> Result<Value> {
        self.call(json!({"command": "wifi_status"})).await
    }

    /// `cached` answers from what the kernel already holds -- milliseconds --
    /// and is a real scan only when that is empty.
    pub async fn wifi_scan(&self, cached: bool) -> Result<Value> {
        self.call(json!({"command": "wifi_scan", "cached": cached})).await
    }

    pub async fn wifi_connect(&self, ssid: &str, psk: Option<&str>, hidden: bool) -> Result<Value> {
        let mut body = json!({"command": "wifi_connect", "ssid": ssid});
        if let Some(psk) = psk {
            body["psk"] = json!(psk);
        }
        if hidden {
            body["hidden"] = json!(true);
        }
        self.call(body).await
    }

    pub async fn wifi_disconnect(&self) -> Result<Value> {
        self.call(json!({"command": "wifi_disconnect"})).await
    }

    pub async fn wifi_forget(&self, ssid: &str) -> Result<Value> {
        self.call(json!({"command": "wifi_forget", "ssid": ssid}))
            .await
    }

    pub async fn wifi_power(&self, on: bool) -> Result<Value> {
        self.call(json!({"command": "wifi_power", "on": on})).await
    }

    pub async fn bluetooth_status(&self) -> Result<Value> {
        self.call(json!({"command": "bluetooth_status"})).await
    }

    /// Start a search, or with `stop` end it. Answers at once; what it finds
    /// comes with the looks that follow.
    pub async fn bluetooth_scan(&self, stop: bool) -> Result<Value> {
        self.call(json!({"command": "bluetooth_scan", "stop": stop})).await
    }

    pub async fn bluetooth_power(&self, on: bool) -> Result<Value> {
        self.call(json!({"command": "bluetooth_power", "on": on}))
            .await
    }

    pub async fn bluetooth_pair(&self, address: &str) -> Result<Value> {
        self.call(json!({"command": "bluetooth_pair", "address": address}))
            .await
    }

    pub async fn bluetooth_connect(&self, address: &str) -> Result<Value> {
        self.call(json!({"command": "bluetooth_connect", "address": address}))
            .await
    }

    pub async fn bluetooth_disconnect(&self, address: &str) -> Result<Value> {
        self.call(json!({"command": "bluetooth_disconnect", "address": address}))
            .await
    }

    pub async fn bluetooth_remove(&self, address: &str) -> Result<Value> {
        self.call(json!({"command": "bluetooth_remove", "address": address}))
            .await
    }

    /// What this box can run, and which of them owns the television.
    pub async fn applications(&self) -> Result<crate::model::DisplayStatus> {
        Ok(serde_json::from_value(self.ask(MACHINE_DEADLINE, json!({"command": "applications"})).await?)?)
    }

    /// Put one application on the television. This interface is itself one of
    /// them, so choosing another ends this process: the display changes hands.
    pub async fn application_launch(&self, id: &str) -> Result<Value> {
        self.call(json!({"command": "application_launch", "id": id}))
            .await
    }

    pub async fn diagnostics(&self) -> Result<Value> {
        self.ask(MACHINE_DEADLINE, json!({"command": "diagnostics"})).await
    }

    /// Sign in to a Stremio account.
    ///
    /// The password crosses this socket once and is not kept on either side:
    /// the media core exchanges it for an auth key, stores the key, and the
    /// interface forgets the password as soon as this returns. It is a field in
    /// a JSON body and never a process argument — nothing here builds a command
    /// line, so there is no `ps` output and no shell history to leak into.
    pub async fn media_login(&self, email: &str, password: &str) -> Result<Value> {
        self.call(json!({
            "command": "media_login",
            "email": email,
            "password": password,
        }))
        .await
    }

    pub async fn media_logout(&self) -> Result<Value> {
        self.call(json!({"command": "media_logout"})).await
    }
}

#[derive(serde::Deserialize)]
struct Envelope {
    ok: bool,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<WireError>,
}

#[derive(serde::Deserialize)]
struct WireError {
    code: String,
    message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A control plane that takes the question and never answers it: the
    /// question ends, and says why.
    #[tokio::test]
    async fn a_question_never_answered_is_given_up_on() {
        let path = std::env::temp_dir().join(format!("mediabox-tv-rpc-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let held = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                open.push(stream);
            }
        });
        let client = Client::new(&path);
        match client.ask(Duration::from_millis(50), json!({"command": "status"})).await {
            Err(Error::Io(error)) => assert_eq!(error.kind(), std::io::ErrorKind::TimedOut),
            other => panic!("{other:?}"),
        }
        held.abort();
        let _ = std::fs::remove_file(&path);
    }

    /// A refusal reaches the screens as the daemon's own words: what a
    /// channel setup, HDMI-CEC, light or television command that failed says.
    #[tokio::test]
    async fn a_refusal_is_the_daemons_own_words() {
        let path = std::env::temp_dir().join(format!("mediabox-tv-refusal-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let daemon = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let answer = json!({"ok": false, "error": {"code": "live_scan_failed", "message": "liste yazılamadı"}});
            stream.get_mut().write_all(format!("{answer}\n").as_bytes()).await.unwrap();
        });
        let error = Client::new(&path).call(json!({"command": "live_diseqc_set", "port": 1})).await.unwrap_err();
        assert_eq!(error.to_string(), "liste yazılamadı");
        daemon.await.unwrap();
        let _ = std::fs::remove_file(&path);
    }

    /// The settings are read without the player where the control plane can,
    /// and from the film's status where it is too old to.
    #[tokio::test]
    async fn the_settings_are_read_from_either_control_plane() {
        use tokio::io::AsyncReadExt;
        for knows in [true, false] {
            let path = std::env::temp_dir().join(format!("mediabox-tv-settings-{knows}-{}.sock", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let daemon = tokio::spawn(async move {
                let mut asked = Vec::new();
                while asked.len() < if knows { 1 } else { 2 } {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut line = vec![0; 512];
                    let read = stream.read(&mut line).await.unwrap();
                    let command = serde_json::from_slice::<Value>(&line[..read]).unwrap()["command"].clone();
                    let answer = if command == "subtitle_settings" && !knows {
                        json!({"ok": false, "error": {"code": "INVALID_REQUEST", "message": "unknown variant"}})
                    } else {
                        json!({"ok": true, "result": {"audio_language": "tr"}})
                    };
                    stream.write_all(format!("{answer}\n").as_bytes()).await.unwrap();
                    asked.push(command);
                }
                asked
            });
            let settings = Client::new(&path).subtitle_settings().await.unwrap();
            assert_eq!(settings["audio_language"], "tr");
            let asked = daemon.await.unwrap();
            assert_eq!(asked[0], "subtitle_settings");
            assert_eq!(asked.get(1).is_some_and(|command| command == "media_status_here"), !knows);
            let _ = std::fs::remove_file(&path);
        }
    }
}
