//! YuTube's native host, experimental (Phase 04): a film in a window of the
//! interface, or the whole panel, played by a separate player over MBV1.
//!
//! The shape is live television's. The interface keeps the display (it is
//! the only DRM master; YuTube's Weston path is not used); the player is
//! another process that decodes and hands its frames to the interface's
//! video plane (rust/crates/mediabox-gst-mbv1, `mbv1-play`); this screen is
//! Slint, drawn by the interface, with a hole where the film is
//! (`platform::set_video_area`).
//!
//! Opened only on a box that names a player command in
//! MEDIABOX_TV_YUTUBE_LAB (a `sh -c` line: the player and its file), with
//! the Y key on the home screen; nothing in the menus leads here and no
//! product screen changes. The player speaks lines: it reads `play`,
//! `pause`, `toggle`, `seek <+/-seconds>`, `refresh` and `quit` on its standard input
//! and writes `pos <ms> <duration ms> <playing|paused|ended> <frames sent>`
//! on its standard output.

use std::io::{BufRead, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mediabox_core::InputAction;

pub const ENV: &str = "MEDIABOX_TV_YUTUBE_LAB";

/// The controls beside the window, in focus order.
pub const CONTROLS: [&str; 5] = ["Oynat / Duraklat", "10 sn geri", "10 sn ileri", "Tam ekran", "Ana menü"];

/// The film's window, as fractions of the panel (x, y, width, height): the
/// left of the screen under the title, the controls to its right. The same
/// fractions on every panel; the film is fitted inside at its own aspect.
pub const WINDOW: [f32; 4] = [0.05, 0.16, 0.60, 0.60];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub position_ms: u64,
    pub duration_ms: u64,
    pub state: String,
    pub sent: u64,
    /// The player has gone (ended, failed or was told to quit).
    pub exited: bool,
}

/// What a key or a click asks of the screen.
#[derive(Debug, PartialEq, Eq)]
pub enum Effect {
    Nothing,
    Paint,
    /// Leave for the home screen (the player is told to quit first).
    Leave,
}

pub struct Lab {
    child: Child,
    stdin: Option<ChildStdin>,
    status: Arc<Mutex<Status>>,
    pub fullscreen: bool,
    pub focus: usize,
}

impl Lab {
    /// Start the player named in `command`; `changed` is called (from the
    /// reader thread) whenever it says something.
    pub fn open(command: &str, changed: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or_else(|| std::io::Error::other("no stdout"))?;
        let status = Arc::new(Mutex::new(Status { state: "açılıyor".into(), ..Status::default() }));
        let theirs = Arc::clone(&status);
        std::thread::Builder::new().name("yutube-lab".into()).spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some(read) = parse(&line) {
                    *theirs.lock().unwrap_or_else(|e| e.into_inner()) = read;
                    changed();
                }
            }
            theirs.lock().unwrap_or_else(|e| e.into_inner()).exited = true;
            changed();
        })?;
        Ok(Self { child, stdin, status, fullscreen: false, focus: 0 })
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn tell(&mut self, line: &str) {
        if let Some(stdin) = self.stdin.as_mut()
            && writeln!(stdin, "{line}").and_then(|()| stdin.flush()).is_err()
        {
            self.stdin = None;
        }
    }

    /// The film to the window or the whole panel. The interface places a
    /// film when a frame arrives, so a paused or ended one is asked to send
    /// its frame again (`refresh`; the player ignores it while playing).
    fn toggle_fullscreen(&mut self) {
        self.fullscreen = !self.fullscreen;
        self.tell("refresh");
    }

    /// Where the film goes: the window, or the whole panel.
    pub fn area(&self) -> Option<[f32; 4]> {
        (!self.fullscreen).then_some(WINDOW)
    }

    /// The control at `index`, as a press of Ok on it.
    pub fn activate(&mut self, index: usize) -> Effect {
        self.focus = index.min(CONTROLS.len() - 1);
        match self.focus {
            0 => self.tell("toggle"),
            1 => self.tell("seek -10"),
            2 => self.tell("seek +10"),
            3 => self.toggle_fullscreen(),
            _ => return Effect::Leave,
        }
        Effect::Paint
    }

    /// A key on the screen. Home, Power and the volume never come here.
    pub fn key(&mut self, action: InputAction) -> Effect {
        use InputAction::*;
        match action {
            Up if !self.fullscreen => {
                self.focus = self.focus.saturating_sub(1);
                Effect::Paint
            }
            Down if !self.fullscreen => {
                self.focus = (self.focus + 1).min(CONTROLS.len() - 1);
                Effect::Paint
            }
            Ok if self.fullscreen => {
                self.tell("toggle");
                Effect::Paint
            }
            Ok => self.activate(self.focus),
            Left | SeekBackward => {
                self.tell("seek -10");
                Effect::Paint
            }
            Right | SeekForward => {
                self.tell("seek +10");
                Effect::Paint
            }
            PlayPause => {
                self.tell("toggle");
                Effect::Paint
            }
            Play => {
                self.tell("play");
                Effect::Paint
            }
            Pause => {
                self.tell("pause");
                Effect::Paint
            }
            Menu => {
                self.toggle_fullscreen();
                Effect::Paint
            }
            // Back takes the whole panel back to the window first, as a
            // player's full screen is left on every television.
            Back if self.fullscreen => {
                self.toggle_fullscreen();
                Effect::Paint
            }
            Back | Stop => Effect::Leave,
            _ => Effect::Nothing,
        }
    }

    /// Tell the player to quit and let it go; it is reaped (killed if it has
    /// not gone in 3 s) on a thread of its own, so the interface does not
    /// wait. Its STOP takes the film off the plane before it exits.
    pub fn close(mut self) {
        self.tell("quit");
        drop(self.stdin.take());
        let mut child = self.child;
        let _ = std::thread::Builder::new().name("yutube-lab-reap".into()).spawn(move || {
            let until = Instant::now() + Duration::from_secs(3);
            while Instant::now() < until {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            eprintln!("mediabox-tv.yutube-lab the player did not quit; killed");
            let _ = child.kill();
            let _ = child.wait();
        });
    }
}

/// One status line of the player's.
pub fn parse(line: &str) -> Option<Status> {
    let mut words = line.split_whitespace();
    if words.next()? != "pos" {
        return None;
    }
    let position_ms = words.next()?.parse().ok()?;
    let duration_ms = words.next()?.parse().ok()?;
    let state = words.next()?.to_string();
    let sent = words.next().and_then(|w| w.parse().ok()).unwrap_or(0);
    Some(Status { position_ms, duration_ms, state, sent, exited: false })
}

/// "1:05 / 1:15", as the film's own clock reads.
pub fn clock(status: &Status) -> String {
    let mmss = |ms: u64| format!("{}:{:02}", ms / 60_000, (ms / 1000) % 60);
    format!("{} / {}", mmss(status.position_ms), mmss(status.duration_ms))
}

/// What the screen says about the player.
pub fn state_text(status: &Status) -> String {
    if status.exited {
        return "Oynatıcı kapandı".into();
    }
    match status.state.as_str() {
        "playing" => "Oynatılıyor".into(),
        "paused" => "Duraklatıldı".into(),
        "ended" => "Bitti".into(),
        other => other.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_line_is_read() {
        assert_eq!(
            parse("pos 65000 75000 playing 3901"),
            Some(Status { position_ms: 65000, duration_ms: 75000, state: "playing".into(), sent: 3901, exited: false })
        );
        assert_eq!(parse("warning something"), None);
        assert_eq!(parse("pos x 1 playing"), None);
        assert_eq!(clock(&parse("pos 65000 75000 paused").unwrap()), "1:05 / 1:15");
    }

    fn lab() -> Lab {
        // A player that only reads its input: what the screen tells it is
        // not under test here.
        Lab::open("cat >/dev/null", || {}).unwrap()
    }

    #[test]
    fn up_down_and_ok_walk_the_controls_and_full_screen_takes_the_panel() {
        let mut lab = lab();
        assert_eq!(lab.area(), Some(WINDOW));
        assert_eq!(lab.key(InputAction::Down), Effect::Paint);
        assert_eq!(lab.key(InputAction::Down), Effect::Paint);
        assert_eq!(lab.key(InputAction::Down), Effect::Paint);
        assert_eq!(lab.focus, 3);
        assert_eq!(lab.key(InputAction::Ok), Effect::Paint);
        assert!(lab.fullscreen);
        assert_eq!(lab.area(), None);
        // In full screen Up and Down are nothing, Ok is play and pause.
        assert_eq!(lab.key(InputAction::Up), Effect::Nothing);
        // Back leaves the full screen first, then the screen.
        assert_eq!(lab.key(InputAction::Back), Effect::Paint);
        assert!(!lab.fullscreen);
        assert_eq!(lab.key(InputAction::Back), Effect::Leave);
        lab.close();
    }

    #[test]
    fn the_last_control_and_stop_leave() {
        let mut lab = lab();
        assert_eq!(lab.activate(4), Effect::Leave);
        assert_eq!(lab.key(InputAction::Stop), Effect::Leave);
        assert_eq!(lab.activate(99), Effect::Leave, "out of range is the last");
        lab.close();
    }

    #[test]
    fn a_player_that_exits_is_said_to_have_gone() {
        let (tx, rx) = std::sync::mpsc::channel();
        let lab = Lab::open("echo 'pos 1000 2000 playing 60'", move || {
            let _ = tx.send(());
        })
        .unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while !lab.status().exited {
            assert!(Instant::now() < until);
            let _ = rx.recv_timeout(Duration::from_millis(100));
        }
        let status = lab.status();
        assert_eq!((status.position_ms, status.sent), (1000, 60));
        assert_eq!(state_text(&status), "Oynatıcı kapandı");
        lab.close();
    }
}
