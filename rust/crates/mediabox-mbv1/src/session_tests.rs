use super::*;
use crate::transport::{Received, recv};
use crate::transport::tests::memfd;
use crate::wire::{Colour, Message, TIMED};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A held buffer that counts its return to the decoder.
#[derive(Debug)]
struct Buffer(Arc<AtomicUsize>);

impl Drop for Buffer {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn frame() -> FrameDescriptor {
    FrameDescriptor {
        fourcc: u32::from_le_bytes(*b"NV12"),
        width: 64,
        height: 32,
        pitches: [64, 64, 0, 0],
        offsets: [0, 2048, 0, 0],
        colour: Colour { encoding: 1, full_range: false, eotf: 0 },
        display: (64, 32),
        due_ns: Some(1_000),
        ..FrameDescriptor::default()
    }
}

fn config() -> SessionConfig {
    SessionConfig {
        in_flight: 3,
        full_wait: Duration::from_millis(30),
        stop_wait: Duration::from_millis(300),
        send_timeout: Duration::from_millis(100),
        proof: ScanoutProof::new(),
    }
}

/// The interface's end: reads player messages, replies by hand.
struct Interface {
    stream: UnixStream,
}

impl Interface {
    fn read(&self) -> (Message, Vec<OwnedFd>) {
        let mut bytes = [0u8; TIMED];
        match recv(self.stream.as_fd(), &mut bytes).unwrap() {
            Received::Message(len, fds) => (wire::decode(&bytes[..len], fds.len()).unwrap(), fds),
            other => panic!("{other:?}"),
        }
    }

    fn release(&self, id: u64) {
        assert_eq!(transport::send_reply(self.stream.as_fd(), &wire::release(id)).unwrap(), transport::ReplySent::Sent);
    }
}

fn pair() -> (Session<Buffer>, Interface, Arc<AtomicUsize>) {
    let (player, interface) = UnixStream::pair().unwrap();
    (Session::from_stream(player, config()).unwrap(), Interface { stream: interface }, Arc::new(AtomicUsize::new(0)))
}

fn settle(what: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(2);
    while !what() {
        assert!(Instant::now() < until, "never settled");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_frame_is_held_until_its_release_and_only_then_given_back() {
    let (session, interface, back) = pair();
    let fd = memfd("f", 4096);
    let generation = session.begin();
    let Submit::Sent(id) = session.submit(generation, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap() else { panic!() };
    let (Message::Frame(sent), fds) = interface.read() else { panic!() };
    assert_eq!((sent.id, sent.planes, fds.len()), (id, 1, 1));
    assert_eq!(sent.due_ns, Some(1_000));
    assert_eq!((session.held(), back.load(Ordering::SeqCst)), (1, 0));

    interface.release(id);
    settle(|| back.load(Ordering::SeqCst) == 1);
    assert_eq!(session.held(), 0);
    assert_eq!(session.stats().released, 1);
}

#[test]
fn ids_are_unique_and_rising_on_the_connection() {
    let (session, interface, back) = pair();
    let fd = memfd("f", 4096);
    let generation = session.begin();
    let mut ids = Vec::new();
    for _ in 0..3 {
        let Submit::Sent(id) = session.submit(generation, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap() else { panic!() };
        ids.push(id);
        interface.read();
        interface.release(id);
    }
    assert_eq!(ids, vec![1, 2, 3]);
}

#[test]
fn an_unknown_or_repeated_release_gives_nothing_back() {
    let (session, interface, back) = pair();
    let fd = memfd("f", 4096);
    let generation = session.begin();
    let Submit::Sent(id) = session.submit(generation, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap() else { panic!() };
    interface.read();
    interface.release(id + 100);
    settle(|| session.stats().unknown_releases == 1);
    assert_eq!((session.held(), back.load(Ordering::SeqCst)), (1, 0));
    interface.release(id);
    interface.release(id);
    settle(|| session.stats().unknown_releases == 2);
    assert_eq!(back.load(Ordering::SeqCst), 1);
}

#[test]
fn all_out_the_new_frame_is_handed_back_and_the_held_ones_stay() {
    let (session, interface, back) = pair();
    let fd = memfd("f", 4096);
    let generation = session.begin();
    for _ in 0..3 {
        assert!(matches!(session.submit(generation, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap(), Submit::Sent(_)));
        interface.read();
    }
    let started = Instant::now();
    let Submit::Full(buffer) = session.submit(generation, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap() else { panic!() };
    assert!(started.elapsed() >= Duration::from_millis(25));
    // Handed back, not dropped inside: the caller decides.
    assert_eq!(back.load(Ordering::SeqCst), 0);
    drop(buffer);
    assert_eq!((back.load(Ordering::SeqCst), session.held()), (1, 3));
    assert_eq!(session.stats().dropped_full, 1);
}

#[test]
fn a_release_while_full_lets_the_waiting_frame_through() {
    let (session, interface, back) = pair();
    let fd = memfd("f", 4096);
    let generation = session.begin();
    for _ in 0..3 {
        session.submit(generation, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap();
        interface.read();
    }
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(5));
        interface.release(2);
        interface
    });
    let result = session.submit(generation, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap();
    assert!(matches!(result, Submit::Sent(4)), "{result:?}");
    drop(releaser.join().unwrap());
}

#[test]
fn stop_takes_the_picture_off_and_waits_for_every_frame() {
    let (session, interface, back) = pair();
    let fd = memfd("f", 4096);
    let generation = session.begin();
    for _ in 0..2 {
        session.submit(generation, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap();
        interface.read();
    }
    let interface = std::thread::spawn(move || {
        let (message, _) = interface.read();
        assert_eq!(message, Message::Stop);
        interface.release(1);
        interface.release(2);
        interface
    });
    assert_eq!(session.stop(), 0);
    assert_eq!(back.load(Ordering::SeqCst), 2);
    drop(interface.join().unwrap());
}

#[test]
fn after_stop_a_frame_of_the_old_generation_never_reaches_the_wire() {
    let (session, interface, back) = pair();
    let fd = memfd("f", 4096);
    let old = session.begin();
    let stopper = std::thread::spawn(move || {
        let (message, _) = interface.read();
        assert_eq!(message, Message::Stop);
        interface
    });
    session.stop();
    let interface = stopper.join().unwrap();
    // Decoded while the player was being stopped.
    let Submit::Stale(_) = session.submit(old, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap() else { panic!() };
    assert_eq!(session.stats().refused_stale, 1);
    // The next stream's frames go.
    let new = session.begin();
    assert!(new > old);
    let Submit::Sent(id) = session.submit(new, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap() else { panic!() };
    let (Message::Frame(sent), _) = interface.read() else { panic!("the stale frame was sent") };
    assert_eq!(sent.id, id);
    interface.stream.set_nonblocking(true).unwrap();
    let mut bytes = [0u8; TIMED];
    assert!(matches!(recv(interface.stream.as_fd(), &mut bytes).unwrap(), Received::Nothing));
}

#[test]
fn a_stop_that_comes_back_short_keeps_what_was_not_released() {
    let (session, interface, back) = pair();
    let fd = memfd("f", 4096);
    let generation = session.begin();
    for _ in 0..2 {
        session.submit(generation, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap();
        interface.read();
    }
    let interface = std::thread::spawn(move || {
        interface.read();
        interface.release(1);
        interface
    });
    // Frame 2 may still be on the panel: it is not let go on a timeout.
    assert_eq!(session.stop(), 1);
    assert_eq!(back.load(Ordering::SeqCst), 1);
    let interface = interface.join().unwrap();
    interface.release(2);
    settle(|| back.load(Ordering::SeqCst) == 2);
}

#[test]
fn the_interface_going_gives_everything_back_and_ends_the_session() {
    let (session, interface, back) = pair();
    let fd = memfd("f", 4096);
    let generation = session.begin();
    for _ in 0..3 {
        session.submit(generation, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap();
    }
    drop(interface);
    settle(|| session.is_gone());
    // Not at once, nor after a while: the socket closing is not the panel
    // letting go (CR-17). The player stopping is.
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(back.load(Ordering::SeqCst), 0);
    session.config.proof.abandon();
    settle(|| back.load(Ordering::SeqCst) == 3);
    assert_eq!(session.stats().dropped_with_interface, 3);
    let Submit::Gone(_) = session.submit(generation, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap() else { panic!() };
    assert_eq!(session.stop(), 0);
}

#[test]
fn a_session_dropped_with_frames_on_the_panel_keeps_them_until_released() {
    // CR-10: the sink is torn down while the panel still shows its frames.
    let (session, interface, back) = pair();
    let fd = memfd("f", 4096);
    let generation = session.begin();
    for _ in 0..2 {
        session.submit(generation, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap();
        interface.read();
    }
    let proof = Arc::clone(&session.config.proof);
    drop(session);
    // STOP was said and the writing side closed; nothing given back yet.
    let (message, _) = interface.read();
    assert_eq!(message, Message::Stop);
    let mut bytes = [0u8; TIMED];
    assert!(matches!(recv(interface.stream.as_fd(), &mut bytes).unwrap(), Received::Closed));
    assert_eq!(back.load(Ordering::SeqCst), 0);
    interface.release(1);
    settle(|| back.load(Ordering::SeqCst) == 1);
    // The interface closing its end does not give the rest back; the
    // next interface proving the panel clean, or the player stopping, does.
    drop(interface);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(back.load(Ordering::SeqCst), 1);
    proof.abandon();
    settle(|| back.load(Ordering::SeqCst) == 2);
}

#[test]
fn an_interface_that_stops_reading_does_not_hang_the_player() {
    let (session, interface, back) = pair();
    let fd = memfd("f", 4096);
    let generation = session.begin();
    // Never read: the socket's buffer fills and SO_SNDTIMEO runs out.
    let started = Instant::now();
    let mut full = 0;
    for _ in 0..10_000 {
        match session.submit(generation, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap() {
            Submit::Sent(id) => interface.release(id),
            Submit::Full(_) => {
                full += 1;
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(full, 1, "the buffer never filled");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(!session.is_gone());
}

#[test]
fn a_frame_with_no_descriptors_or_too_many_is_refused() {
    let (session, _interface, back) = pair();
    let fd = memfd("f", 4096);
    let generation = session.begin();
    let error = session.submit(generation, frame(), &[], Buffer(back.clone())).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    let five = [fd.as_fd(), fd.as_fd(), fd.as_fd(), fd.as_fd(), fd.as_fd()];
    assert!(session.submit(generation, frame(), &five, Buffer(back.clone())).is_err());
    assert_eq!(session.stats().sent, 0);
}

#[test]
fn a_stop_then_the_session_dropped_says_stop_once() {
    let (session, interface, _back) = pair();
    let stopper = std::thread::spawn(move || {
        assert_eq!(interface.read().0, Message::Stop);
        interface
    });
    session.stop();
    let interface = stopper.join().unwrap();
    drop(session);
    // Only the end of the stream follows: no second STOP.
    let mut bytes = [0u8; TIMED];
    assert!(matches!(recv(interface.stream.as_fd(), &mut bytes).unwrap(), Received::Closed));
}

#[test]
fn frames_held_when_the_interface_goes_stay_held_until_the_next_one_proves_the_panel_clean() {
    let (player, interface) = UnixStream::pair().unwrap();
    let interface = Interface { stream: interface };
    let proof = ScanoutProof::new();
    let with_proof = SessionConfig { proof: Arc::clone(&proof), ..config() };
    let session = Session::from_stream(player, with_proof.clone()).unwrap();
    let back = Arc::new(AtomicUsize::new(0));
    let fd = memfd("f", 4096);
    let generation = session.begin();
    session.submit(generation, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap();
    interface.read();
    drop(interface);
    settle(|| session.is_gone());
    // Nothing more is sent...
    assert!(matches!(session.submit(generation, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap(), Submit::Gone(_)));
    assert_eq!(back.load(Ordering::SeqCst), 1, "only the refused one is back");
    // ...and the held frame is not given back for time passing: the panel
    // may still show it.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(back.load(Ordering::SeqCst), 1, "given back on a timer");
    // The next interface: a connection that is only accepted, nothing
    // released yet, proves nothing.
    let (player, interface) = UnixStream::pair().unwrap();
    let interface = Interface { stream: interface };
    let next = Session::from_stream(player, with_proof).unwrap();
    let generation = next.begin();
    let next_back = Arc::new(AtomicUsize::new(0));
    next.submit(generation, frame(), &[fd.as_fd()], Buffer(next_back.clone())).unwrap();
    let _sent = interface.read();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(back.load(Ordering::SeqCst), 1);
    // Its first RELEASE: it found the panel clean. Now it goes back.
    interface.release(1);
    settle(|| back.load(Ordering::SeqCst) == 2);
    assert_eq!(proof.confirmations(), 1);
    assert_eq!(session.stats().dropped_with_interface, 1);
}

#[test]
fn frames_held_for_a_gone_interface_go_back_when_the_player_stops() {
    let (player, interface) = UnixStream::pair().unwrap();
    let proof = ScanoutProof::new();
    let session = Session::from_stream(player, SessionConfig { proof: Arc::clone(&proof), ..config() }).unwrap();
    let back = Arc::new(AtomicUsize::new(0));
    let fd = memfd("f", 4096);
    let generation = session.begin();
    session.submit(generation, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap();
    drop(interface);
    settle(|| session.is_gone());
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(back.load(Ordering::SeqCst), 0);
    proof.abandon();
    settle(|| back.load(Ordering::SeqCst) == 1);
    assert_eq!(proof.confirmations(), 0);
}

#[test]
fn an_interrupt_ends_the_generation_says_stop_and_does_not_wait() {
    let (session, interface, back) = pair();
    let fd = memfd("f", 4096);
    let before = session.begin();
    for _ in 0..2 {
        session.submit(before, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap();
        interface.read();
    }
    let started = Instant::now();
    session.interrupt();
    assert!(started.elapsed() < Duration::from_millis(20), "it waited");
    assert_eq!(interface.read().0, Message::Stop);
    // A frame of the stream before the seek, still on its way: never sent.
    let Submit::Stale(_) = session.submit(before, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap() else { panic!() };
    // The interface gives the two back for its STOP; the session keeps them
    // until then.
    assert_eq!(session.held(), 2);
    interface.release(1);
    interface.release(2);
    settle(|| session.held() == 0);
    // The stream after the seek goes.
    let after = session.begin();
    let Submit::Sent(3) = session.submit(after, frame(), &[fd.as_fd()], Buffer(back.clone())).unwrap() else { panic!() };
    assert!(matches!(interface.read().0, Message::Frame(_)));
    // A second interrupt with no frame since says STOP once only.
    session.interrupt();
    assert_eq!(interface.read().0, Message::Stop);
    session.interrupt();
    interface.stream.set_nonblocking(true).unwrap();
    let mut bytes = [0u8; TIMED];
    assert!(matches!(recv(interface.stream.as_fd(), &mut bytes).unwrap(), Received::Nothing));
}
