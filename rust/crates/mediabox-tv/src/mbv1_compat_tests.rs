//! The shared MBV1 crate (rust/crates/mediabox-mbv1) against this reader:
//! every message a player sends through it is read here as the interface
//! reads mpv's and the live player's, and this side's RELEASE gives the
//! player's buffer back. Tests only; the interface's own code is unchanged.

use super::*;
use mediabox_mbv1::wire::{self as mbv1, Colour as WireColour, FrameDescriptor, HdrStatic as WireHdr, Kind};
use mediabox_mbv1::{Session, SessionConfig, Submit};
use std::os::fd::{AsFd, FromRawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug)]
struct Buffer(Arc<AtomicUsize>);

impl Drop for Buffer {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn server(name: &str) -> (Server, PathBuf) {
    let path = std::env::temp_dir().join(format!("mbv1compat-{}-{name}.sock", std::process::id()));
    (Server::bind(&path).unwrap(), path)
}

/// Pump until something arrives (the server is non-blocking).
fn pump(server: &mut Server) -> Vec<Incoming> {
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        let got = server.pump();
        if !got.is_empty() {
            return got;
        }
        assert!(Instant::now() < until, "nothing arrived");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn memfd() -> OwnedFd {
    // SAFETY: a NUL-terminated name; the result is checked and owned.
    let fd = unsafe { libc::memfd_create(c"frame".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0);
    // SAFETY: just created, owned by nothing else.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

#[test]
fn a_frame_sent_through_the_shared_crate_is_read_as_the_interface_reads_mpvs() {
    let (mut server, path) = server("frame");
    let session: Session<Buffer> = Session::connect(&path, SessionConfig::default()).unwrap();
    assert!(server.pump().is_empty()); // accepted
    let back = Arc::new(AtomicUsize::new(0));
    let fd = memfd();
    let generation = session.begin();
    let sent = FrameDescriptor {
        fourcc: DrmFourcc::Nv15 as u32,
        width: 3840,
        height: 2160,
        pitches: [4800, 4800, 0, 0],
        offsets: [0, 4800 * 2160, 0, 0],
        modifier: 0,
        colour: WireColour { encoding: 2, full_range: false, eotf: 2 },
        display: (3840, 2160),
        due_ns: Some(123_456_789),
        ..FrameDescriptor::default()
    };
    let Submit::Sent(id) = session.submit(generation, sent, &[fd.as_fd(), fd.as_fd()], Buffer(back.clone())).unwrap() else {
        panic!()
    };
    let got = pump(&mut server);
    let [Incoming::Frame { id: read_id, frame, display, fds, due_ns }] = got.as_slice() else { panic!("not one frame") };
    assert_eq!(*read_id, id);
    assert_eq!(frame.fourcc, DrmFourcc::Nv15);
    assert_eq!((frame.width, frame.height, frame.planes), (3840, 2160, 2));
    assert_eq!((frame.pitches, frame.offsets, frame.modifier), (sent.pitches, sent.offsets, 0));
    assert_eq!((frame.colour.encoding, frame.colour.range, frame.colour.eotf), (2, 0, 2));
    assert_eq!(*display, (3840, 2160));
    assert_eq!(fds.len(), 2);
    assert_eq!(*due_ns, Some(123_456_789));

    // This side's RELEASE gives the player's buffer back.
    assert_eq!(back.load(Ordering::SeqCst), 0);
    server.release(id);
    assert!(session.drain(Duration::from_secs(2)));
    assert_eq!(back.load(Ordering::SeqCst), 1);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn every_colour_case_reads_as_the_plane_properties_it_sets() {
    let (mut server, path) = server("colour");
    let session: Session<Buffer> = Session::connect(&path, SessionConfig::default()).unwrap();
    server.pump();
    let back = Arc::new(AtomicUsize::new(0));
    let fd = memfd();
    let generation = session.begin();
    for (encoding, full) in [(0u8, false), (0, true), (1, false), (1, true)] {
        let frame = FrameDescriptor {
            fourcc: DrmFourcc::Nv12 as u32,
            width: 1920,
            height: 1080,
            pitches: [1920, 1920, 0, 0],
            offsets: [0, 1920 * 1080, 0, 0],
            colour: WireColour { encoding, full_range: full, eotf: 0 },
            ..FrameDescriptor::default()
        };
        let Submit::Sent(id) = session.submit(generation, frame, &[fd.as_fd(), fd.as_fd()], Buffer(back.clone())).unwrap() else {
            panic!()
        };
        let got = pump(&mut server);
        let [Incoming::Frame { frame, due_ns, .. }] = got.as_slice() else { panic!() };
        assert_eq!((frame.colour.encoding, frame.colour.range), (u64::from(encoding), u64::from(full)));
        assert_eq!(*due_ns, None, "an untimed FRAME");
        server.release(id);
    }
    assert!(session.drain(Duration::from_secs(2)));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn hdr_no_picture_and_stop_read_as_their_kinds() {
    let (mut server, path) = server("control");
    let player = std::os::unix::net::UnixStream::connect(&path).unwrap();
    server.pump();
    let hdr = WireHdr { eotf: 2, primaries: [34000, 16000, 13250, 34500, 7500, 3000, 15635, 16450], max_luminance: 1000, min_luminance: 50, max_cll: 900, max_fall: 300 };
    for bytes in [hdr.encode(), mbv1::control(Kind::NoPicture), mbv1::control(Kind::Stop)] {
        mediabox_mbv1::transport::send(player.as_fd(), bytes.as_bytes(), &[]).unwrap();
    }
    let mut got = Vec::new();
    while got.len() < 3 {
        got.extend(pump(&mut server));
    }
    let Incoming::Hdr(read) = &got[0] else { panic!() };
    assert_eq!(
        (read.eotf, read.primaries, read.max_luminance, read.min_luminance, read.max_cll, read.max_fall),
        (2, hdr.primaries, 1000, 50, 900, 300)
    );
    assert!(matches!(got[1], Incoming::NoPicture));
    assert!(matches!(got[2], Incoming::Stop));
    drop(player);
    assert!(matches!(pump(&mut server).as_slice(), [Incoming::Gone]));
    let _ = std::fs::remove_file(&path);
}

/// Read every RELEASE the interface has written so far (non-blocking).
fn read_releases(player: &std::os::unix::net::UnixStream) -> Vec<u64> {
    use std::io::Read;
    player.set_nonblocking(true).unwrap();
    let mut ids = Vec::new();
    let mut reply = [0u8; 16];
    let mut reader = player;
    loop {
        match reader.read_exact(&mut reply) {
            Ok(()) => ids.push(mbv1::decode_release(&reply).unwrap()),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return ids,
            Err(e) => panic!("{e}"),
        }
    }
}

#[test]
fn a_release_the_socket_cannot_take_is_written_later_in_order() {
    // CR-09: the interface used to drop a RELEASE on EAGAIN, and the player
    // then held that buffer out of its decoder's pool for good.
    let (mut server, path) = server("backpressure");
    let player = std::os::unix::net::UnixStream::connect(&path).unwrap();
    server.pump();
    // The player reads nothing: releases go until the socket is full.
    let mut id = 0u64;
    while !server.wants_write() {
        id += 1;
        server.release(id);
        assert!(id < 1_000_000, "the socket never filled");
    }
    let accepted = id;
    // Owed now, not lost: forty more while the socket stays full.
    for _ in 0..40 {
        id += 1;
        server.release(id);
    }
    assert!(server.wants_write());
    // The player reads; the interface writes the rest when it can (POLLOUT).
    let mut got = Vec::new();
    for _ in 0..1000 {
        got.extend(read_releases(&player));
        server.flush_releases();
        if !server.wants_write() && got.len() as u64 == id {
            break;
        }
    }
    got.extend(read_releases(&player));
    assert_eq!(got.len() as u64, id, "{} written at first, {} in all", accepted, id);
    assert!(got.iter().copied().eq(1..=id), "out of order or repeated");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_player_that_never_reads_its_releases_is_disconnected_not_queued_for_ever() {
    let (mut server, path) = server("overflow");
    let _player = std::os::unix::net::UnixStream::connect(&path).unwrap();
    server.pump();
    let mut id = 0;
    while !server.wants_write() {
        id += 1;
        server.release(id);
    }
    for _ in 0..=mediabox_mbv1::transport::RELEASE_BACKLOG {
        id += 1;
        server.release(id);
    }
    assert!(matches!(server.pump().as_slice(), [Incoming::Gone]));
    assert!(!server.connected());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn releases_owed_to_one_player_never_reach_the_next() {
    let (mut server, path) = server("next");
    let first = std::os::unix::net::UnixStream::connect(&path).unwrap();
    server.pump();
    let mut id = 0;
    while !server.wants_write() {
        id += 1;
        server.release(id);
    }
    server.release(999_999);
    drop(first);
    assert!(matches!(pump(&mut server).as_slice(), [Incoming::Gone]));
    let second = std::os::unix::net::UnixStream::connect(&path).unwrap();
    server.pump();
    assert!(server.connected());
    server.flush_releases();
    assert!(read_releases(&second).is_empty(), "the first player's releases went to the second");
    server.release(1);
    assert_eq!(read_releases(&second), vec![1]);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_frame_split_across_reads_is_read_whole_by_the_interface() {
    let (mut server, path) = server("split");
    let player = std::os::unix::net::UnixStream::connect(&path).unwrap();
    server.pump();
    let fd = memfd();
    let frame = FrameDescriptor {
        id: 5,
        fourcc: DrmFourcc::Nv12 as u32,
        width: 1920,
        height: 1080,
        planes: 1,
        pitches: [1920, 0, 0, 0],
        due_ns: Some(42),
        ..FrameDescriptor::default()
    };
    let bytes = frame.encode();
    let bytes = bytes.as_bytes();
    mediabox_mbv1::transport::send(player.as_fd(), &bytes[..30], &[fd.as_fd()]).unwrap();
    assert!(server.pump().is_empty());
    mediabox_mbv1::transport::send(player.as_fd(), &bytes[30..88], &[]).unwrap();
    assert!(server.pump().is_empty());
    mediabox_mbv1::transport::send(player.as_fd(), &bytes[88..], &[]).unwrap();
    let got = pump(&mut server);
    let [Incoming::Frame { id, due_ns, fds, .. }] = got.as_slice() else { panic!("not one frame") };
    assert_eq!((*id, *due_ns, fds.len()), (5, Some(42), 1));
    let _ = std::fs::remove_file(&path);
}
