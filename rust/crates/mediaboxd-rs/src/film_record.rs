//! The film playing here, written down for a control plane that starts again
//! under it.
//!
//! The player runs in a unit of its own and lives through a restart of this
//! daemon; what it plays, and what the display was set to for it, were in the
//! daemon's memory alone. On a source that shows an HDR film no other way
//! than by setting the whole display for it (`OutputLink::hdr_film_resizes`),
//! forgetting that puts the kept mode back under the film, takes its picture
//! off, and leaves its sound playing with nobody who can stop it. So it is
//! kept beside the player's socket, in `/run`, for as long as the film plays,
//! and taken up at the next start (`AppState::adopt_film`). Such a source's unit
//! keeps that directory through a restart
//! (packaging/systemd/intel/mediaboxd-rs.service.d).

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use mediabox_core::{Cadence, WatchRef};
use serde::{Deserialize, Serialize};

/// What the display was set for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    pub hdr: bool,
    pub cadence: Option<Cadence>,
    /// The file gave the rate; otherwise the frames shown are checked.
    pub sure: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilmRecord {
    /// The address the player was given: the player's own `path`, by which it
    /// is known to be this film's.
    pub url: String,
    /// The player's number for the film, and the supervisor's.
    pub film: u64,
    pub playing: u64,
    pub session_id: String,
    pub source: String,
    pub origin: String,
    pub title: Option<String>,
    pub duration: Option<u64>,
    pub position: u64,
    pub watch: Option<WatchRef>,
    pub display_sync: bool,
    /// What the worker said the film is (`held_film::Told`), and its rate.
    pub told: Option<String>,
    pub matrix: bool,
    pub dvb_hlg: bool,
    pub probed: Option<f64>,
    /// The film is still held for its display.
    pub held: bool,
    pub shown: Option<Shown>,
}

/// The record's file. One film plays here at a time, and has the one file.
#[derive(Debug, Clone)]
pub struct Records {
    path: PathBuf,
}

/// Held over every change of the file: a film's follower may still be running
/// when the next film has its record there.
static ONE: Mutex<()> = Mutex::new(());

fn one() -> MutexGuard<'static, ()> {
    ONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Records {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn read(&self) -> Option<FilmRecord> {
        serde_json::from_str(&std::fs::read_to_string(&self.path).ok()?).ok()
    }

    /// The addresses in it may carry a key: root's alone, from the start.
    ///
    /// Nothing is written unless `plays` still says the film is the one
    /// playing: asked under the lock, so a film that is over does not write
    /// over the one after it.
    pub fn write(&self, record: &FilmRecord, plays: impl FnOnce() -> bool) {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let _one = one();
        if !plays() {
            return;
        }
        let partial = self.path.with_extension("partial");
        let written = serde_json::to_vec(record).map_err(std::io::Error::from).and_then(|text| {
            let _ = std::fs::remove_file(&partial);
            let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&partial)?;
            file.write_all(&text)?;
            std::fs::rename(&partial, &self.path)
        });
        if let Err(error) = written {
            eprintln!("mediaboxd-rs: film {}: not written down for a restart: {error}", record.film);
        }
    }

    /// Whatever is written there, readable or not: no film plays.
    pub fn clear(&self) {
        let _one = one();
        let _ = std::fs::remove_file(&self.path);
    }

    /// Film `film` is over. Another's record is left alone.
    pub fn forget(&self, film: u64) {
        let _one = one();
        if self.read().is_some_and(|record| record.film == film) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}
