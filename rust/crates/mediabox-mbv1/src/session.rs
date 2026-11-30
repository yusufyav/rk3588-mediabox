//! A player's side of one MBV1 connection.
//!
//! What a player owes the wire is what vo_mediabox and mediabox-live do: a
//! frame's buffer is kept until the interface releases that frame's id, and
//! nothing held is let go early -- any held frame may be the one the panel is
//! scanning out, and only the interface knows which. Released early, the
//! decoder could draw the next picture into a buffer still on the
//! television.
//!
//! The held buffer is `T`, whatever keeps it out of the decoder's pool (a
//! `gst::Sample`, a `gst::Buffer`, an mpv image reference); dropping it is
//! giving it back. The session drops a `T` only when:
//!
//! * the interface releases its id;
//! * the interface has gone and a later interface proved the panel clean,
//!   or the player stopped ([`ScanoutProof`]; a closed socket alone is not
//!   proof that the panel no longer scans these buffers out);
//! * the frame was never sent ([`Submit::Full`], [`Submit::Stale`],
//!   [`Submit::Gone`] hand it back to the caller instead).
//!
//! Dropping the [`Session`] itself does not drop held frames: it says `STOP`,
//! closes its writing side and leaves them with the release reader, which
//! gives each back on its `RELEASE` or all of them when the interface closes
//! the connection. A sink torn down while the panel still shows its last
//! frame therefore cannot let the decoder reuse that buffer (CR-10).
//!
//! Generations (CR-08). The wire carries none (a frame is its id on its
//! connection), and the interface serves one player at a time, so an older
//! connection never competes with a newer one for the plane. Within a
//! connection, a player's streams (a seek, new caps, the next video) are
//! told apart by a [`Generation`]: [`Session::begin`] opens one,
//! [`Session::stop`] ends it, and a frame submitted with an ended generation
//! is refused, never sent -- a frame decoded while the player was being
//! stopped does not reach the panel after the `STOP`.

use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::transport;
use crate::wire::{self, FrameDescriptor, HdrStatic, Kind, REPLY};

#[derive(Clone, Debug)]
pub struct SessionConfig {
    /// Frames with the interface at once. vo_mediabox: 4; mediabox-live: 6
    /// (two committed, one waiting for its vblank, one release on the wire,
    /// and timed frames sent two refreshes ahead).
    pub in_flight: usize,
    /// How long a frame waits for a release when all are out before it is
    /// not sent: two fields at 50 Hz, as both players.
    pub full_wait: Duration,
    /// How long `stop` waits for every frame to come back.
    pub stop_wait: Duration,
    /// How long one `sendmsg` may block (SO_SNDTIMEO): an interface that has
    /// stopped reading must not hang the player's streaming thread.
    pub send_timeout: Duration,
    /// Frames still held when the interface goes are given back on proof
    /// that the panel no longer scans them out, never on a timer (CR-17;
    /// see [`ScanoutProof`]). One proof per player, shared by its sessions
    /// one after another.
    pub proof: Arc<ScanoutProof>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            in_flight: 6,
            full_wait: Duration::from_millis(40),
            stop_wait: Duration::from_millis(500),
            send_timeout: Duration::from_millis(200),
            proof: ScanoutProof::new(),
        }
    }
}

/// Proof that frames held for an interface that went are no longer scanned
/// out (CR-17).
///
/// A closed socket is not that proof, and neither is a time: mediabox-tv
/// keeps its DRM file in systemd's fd store across a restart, so a killed
/// interface's framebuffers -- and the player's buffers in them -- stay on
/// the panel until the next instance closes that file (measured on the
/// RK3588: plane off 1098 ms after a SIGKILL, the socket gone at 88 ms).
/// The interface reads nothing from a player until no video plane holds a
/// framebuffer of a process before it (mediabox-tv `Sink::check_clean`), so
/// the first RELEASE on a later connection is the proof: everything an
/// earlier interface scanned out is off the panel. Until then, or until the
/// player stops for good ([`ScanoutProof::abandon`]: nothing it decodes any
/// more can be drawn into them), they stay held.
///
/// No wire change: a RELEASE is what the interface always sends.
#[derive(Debug, Default)]
pub struct ScanoutProof {
    /// Confirmations so far, and whether the player gave up.
    state: Mutex<(u64, bool)>,
    changed: Condvar,
}

impl ScanoutProof {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    fn lock(&self) -> MutexGuard<'_, (u64, bool)> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A connection got its first RELEASE: the interface serving it found
    /// the panel clean.
    pub fn confirm(&self) {
        self.lock().0 += 1;
        self.changed.notify_all();
    }

    /// The player stops: what it held for a gone interface can go back.
    pub fn abandon(&self) {
        self.lock().1 = true;
        self.changed.notify_all();
    }

    pub fn confirmations(&self) -> u64 {
        self.lock().0
    }

    /// Waits for a confirmation after `seen`, or the player giving up.
    /// Whether it was a confirmation.
    fn wait_after(&self, seen: u64) -> bool {
        let mut state = self.lock();
        while state.0 <= seen && !state.1 {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.0 > seen
    }
}

/// A player's stream within the connection (see the module's notes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Generation(u64);

impl Generation {
    pub fn get(self) -> u64 {
        self.0
    }
}

/// What became of a submitted frame. Everything but `Sent` hands the held
/// buffer back: it was never on the panel.
#[derive(Debug)]
pub enum Submit<T> {
    /// Sent with this id; held until released.
    Sent(u64),
    /// Every buffer was out and none came back within `full_wait`.
    Full(T),
    /// Its generation was ended by a `STOP`, or none was begun.
    Stale(T),
    /// The interface has gone, or the session was closed.
    Gone(T),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionStats {
    pub sent: u64,
    pub released: u64,
    pub dropped_full: u64,
    pub refused_stale: u64,
    /// Releases of ids not held: a fault of the interface, counted.
    pub unknown_releases: u64,
    /// Replies that were not a release.
    pub bad_replies: u64,
    /// Frames still held when the interface went: given back with it.
    pub dropped_with_interface: u64,
    pub held: usize,
    pub stops: u64,
}

struct Held<T> {
    id: u64,
    _buffer: T,
}

struct State<T> {
    held: Vec<Held<T>>,
    gone: bool,
    closed: bool,
    /// The generation frames are admitted for; 0 is none.
    generation: u64,
    last_generation: u64,
    next_id: u64,
    /// A STOP went and no frame since: the picture is already off.
    stopped: bool,
    stats: SessionStats,
}

struct Shared<T> {
    state: Mutex<State<T>>,
    released: Condvar,
}

impl<T> Shared<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn wait_until<'a>(&'a self, mut state: MutexGuard<'a, State<T>>, deadline: Instant, done: impl Fn(&State<T>) -> bool) -> MutexGuard<'a, State<T>> {
        while !done(&state) && !state.gone {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            state = self.released.wait_timeout(state, left).unwrap_or_else(|poisoned| poisoned.into_inner()).0;
        }
        state
    }
}

pub struct Session<T: Send + 'static> {
    stream: UnixStream,
    shared: Arc<Shared<T>>,
    config: SessionConfig,
}

impl<T: Send + 'static> Session<T> {
    /// Connect to the interface at `path`.
    pub fn connect(path: impl AsRef<Path>, config: SessionConfig) -> io::Result<Self> {
        Self::from_stream(UnixStream::connect(path)?, config)
    }

    /// A session on a connected stream (a test's socketpair, or a socket the
    /// caller connected itself). Starts the release reader.
    pub fn from_stream(stream: UnixStream, config: SessionConfig) -> io::Result<Self> {
        stream.set_nonblocking(false)?;
        stream.set_write_timeout(Some(config.send_timeout).filter(|t| !t.is_zero()))?;
        let reader = stream.try_clone()?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                held: Vec::new(),
                gone: false,
                closed: false,
                generation: 0,
                last_generation: 0,
                next_id: 1,
                stopped: false,
                stats: SessionStats::default(),
            }),
            released: Condvar::new(),
        });
        let theirs = Arc::clone(&shared);
        let proof = Arc::clone(&config.proof);
        std::thread::Builder::new().name("mbv1-release".into()).spawn(move || read_releases(reader, theirs, proof))?;
        Ok(Self { stream, shared, config })
    }

    /// Open a new stream generation; frames of the one before are refused
    /// from here on.
    pub fn begin(&self) -> Generation {
        let mut state = self.shared.lock();
        state.last_generation += 1;
        state.generation = state.last_generation;
        Generation(state.generation)
    }

    /// The generation frames are admitted for now, if any.
    pub fn current(&self) -> Option<Generation> {
        let state = self.shared.lock();
        (state.generation != 0).then_some(Generation(state.generation))
    }

    /// Send `frame` (its id is assigned here) with one descriptor per plane,
    /// keeping `buffer` until the interface releases it.
    pub fn submit(&self, generation: Generation, mut frame: FrameDescriptor, fds: &[BorrowedFd<'_>], buffer: T) -> io::Result<Submit<T>> {
        frame.planes = fds.len() as u32;
        frame.validate().map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let mut state = self.shared.lock();
        if state.gone || state.closed {
            return Ok(Submit::Gone(buffer));
        }
        if state.generation != generation.0 {
            state.stats.refused_stale += 1;
            return Ok(Submit::Stale(buffer));
        }
        if state.held.len() >= self.config.in_flight {
            let deadline = Instant::now() + self.config.full_wait;
            let limit = self.config.in_flight;
            state = self.shared.wait_until(state, deadline, |state| state.held.len() < limit);
        }
        if state.gone {
            return Ok(Submit::Gone(buffer));
        }
        // A stop may have come while this waited.
        if state.generation != generation.0 {
            state.stats.refused_stale += 1;
            return Ok(Submit::Stale(buffer));
        }
        if state.held.len() >= self.config.in_flight {
            state.stats.dropped_full += 1;
            return Ok(Submit::Full(buffer));
        }
        frame.id = state.next_id;
        // Sent with the state locked: the release reader cannot see this id
        // come back before it is held.
        match transport::send(self.stream.as_fd(), frame.encode().as_bytes(), fds) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                // SO_SNDTIMEO ran out with nothing written: the interface is
                // not reading. The frame goes; the connection stays.
                state.stats.dropped_full += 1;
                return Ok(Submit::Full(buffer));
            }
            Err(error) => {
                // Torn, or the peer gone: the stream is over.
                state.gone = true;
                self.shared.released.notify_all();
                drop(state);
                let _ = self.stream.shutdown(std::net::Shutdown::Write);
                return Err(error);
            }
        }
        state.next_id += 1;
        state.stopped = false;
        state.stats.sent += 1;
        state.held.push(Held { id: frame.id, _buffer: buffer });
        Ok(Submit::Sent(frame.id))
    }

    /// What the picture is (sent when it changes).
    pub fn send_hdr(&self, hdr: &HdrStatic) -> io::Result<()> {
        self.control(hdr.encode().as_bytes())
    }

    /// The programme has no picture until the next `STOP`.
    pub fn no_picture(&self) -> io::Result<()> {
        self.control(wire::control(Kind::NoPicture).as_bytes())
    }

    fn control(&self, bytes: &[u8]) -> io::Result<()> {
        let state = self.shared.lock();
        if state.gone {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "the interface has gone"));
        }
        transport::send(self.stream.as_fd(), bytes, &[])
    }

    /// End the current generation, take the picture off (`STOP`) and wait up
    /// to `stop_wait` for every frame to come back. How many are still held:
    /// they stay held (see the module's notes). The session goes on; the next
    /// stream calls `begin`.
    pub fn stop(&self) -> usize {
        let mut state = self.shared.lock();
        state.generation = 0;
        if state.gone {
            return 0;
        }
        state.stats.stops += 1;
        if let Err(error) = transport::send(self.stream.as_fd(), wire::control(Kind::Stop).as_bytes(), &[]) {
            if error.kind() != io::ErrorKind::WouldBlock {
                state.gone = true;
            }
            return state.held.len();
        }
        state.stopped = true;
        let deadline = Instant::now() + self.config.stop_wait;
        let state = self.shared.wait_until(state, deadline, |state| state.held.is_empty());
        state.held.len()
    }

    /// A seek or a flush: end the current generation and take its frames off
    /// the interface (`STOP`), without waiting for them to come back -- the
    /// caller is the application thread in a seek. Frames of the ended
    /// generation still being submitted are refused (`Submit::Stale`); the
    /// ones the interface had waiting for their vblank are given back by its
    /// STOP and never shown. The next stream calls `begin`.
    ///
    /// The wire has no message that drops waiting frames but keeps the last
    /// one up, so the panel shows the veil (black) until the first frame
    /// after the seek; a FLUSH kind is proposed in the Phase 04 report.
    pub fn interrupt(&self) {
        let mut state = self.shared.lock();
        state.generation = 0;
        if state.gone || state.closed || state.stopped {
            return;
        }
        state.stats.stops += 1;
        match transport::send(self.stream.as_fd(), wire::control(Kind::Stop).as_bytes(), &[]) {
            Ok(()) => state.stopped = true,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => {
                state.gone = true;
                self.shared.released.notify_all();
            }
        }
    }

    /// From here on nothing is sent; frames already sent stay held until
    /// released.
    pub fn close(&self) {
        let mut state = self.shared.lock();
        state.closed = true;
        state.generation = 0;
    }

    pub fn held(&self) -> usize {
        self.shared.lock().held.len()
    }

    pub fn is_gone(&self) -> bool {
        self.shared.lock().gone
    }

    pub fn stats(&self) -> SessionStats {
        let state = self.shared.lock();
        SessionStats { held: state.held.len(), ..state.stats }
    }

    /// Wait up to `within` for every held frame to be released or the
    /// interface to go; whether none is held.
    pub fn drain(&self, within: Duration) -> bool {
        let state = self.shared.lock();
        let state = self.shared.wait_until(state, Instant::now() + within, |state| state.held.is_empty());
        state.held.is_empty()
    }
}

impl<T: Send + 'static> Drop for Session<T> {
    /// `STOP` unless the interface has gone or a `stop` said it already, then close the writing side.
    /// Held frames stay with the release reader (module notes, CR-10); it
    /// ends when the interface closes the connection, as it does on reading
    /// the end of this side.
    fn drop(&mut self) {
        let said = {
            let mut state = self.shared.lock();
            state.closed = true;
            state.generation = 0;
            state.gone || state.stopped
        };
        if !said {
            let _ = transport::send(self.stream.as_fd(), wire::control(Kind::Stop).as_bytes(), &[]);
            let _ = self.drain(self.config.stop_wait);
        }
        let _ = self.stream.shutdown(std::net::Shutdown::Write);
    }
}

/// The release reader: one per connection, alive until the interface closes
/// its end. Gives each held buffer back on its RELEASE, and all of them when
/// the interface goes.
fn read_releases<T>(mut reader: UnixStream, shared: Arc<Shared<T>>, proof: Arc<ScanoutProof>) {
    let mut reply = [0u8; REPLY];
    let mut confirmed = false;
    loop {
        if reader.read_exact(&mut reply).is_err() {
            break;
        }
        let mut state = shared.lock();
        match wire::decode_release(&reply) {
            Ok(id) => match state.held.iter().position(|held| held.id == id) {
                Some(at) => {
                    // The buffer goes back to the decoder here.
                    state.held.remove(at);
                    state.stats.released += 1;
                    shared.released.notify_all();
                    if !std::mem::replace(&mut confirmed, true) {
                        proof.confirm();
                    }
                }
                None => state.stats.unknown_releases += 1,
            },
            Err(_) => state.stats.bad_replies += 1,
        }
    }
    // Gone: nothing more is sent, and whoever waits for a release is told.
    let seen = proof.confirmations();
    let mut state = shared.lock();
    state.gone = true;
    shared.released.notify_all();
    if state.held.is_empty() {
        return;
    }
    let held = state.held.len();
    drop(state);
    // Held until the panel is proven clean of them (`ScanoutProof`): the
    // socket closing is not the panel letting go of them.
    let gone_at = Instant::now();
    let proven = proof.wait_after(seen);
    eprintln!(
        "mbv1: {held} frame(s) held for the interface that went, given back after {} ms ({})",
        gone_at.elapsed().as_millis(),
        if proven { "the next interface found the panel clean" } else { "the player stopped" }
    );
    let mut state = shared.lock();
    state.stats.dropped_with_interface += state.held.len() as u64;
    state.held.clear();
    shared.released.notify_all();
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
