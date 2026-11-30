use super::*;
use crate::wire::{Colour, FrameDescriptor, Message};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;

pub(crate) fn memfd(name: &str, size: i64) -> OwnedFd {
    let name = std::ffi::CString::new(name).unwrap();
    // SAFETY: a NUL-terminated name; the result is checked and owned.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0, "memfd_create: {}", io::Error::last_os_error());
    // SAFETY: just created, owned by nothing else.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: a valid descriptor.
    assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), size) }, 0);
    fd
}

pub(crate) fn inode(fd: BorrowedFd<'_>) -> (u64, u64) {
    // SAFETY: a zeroed stat filled by fstat on a valid descriptor.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) }, 0);
    (stat.st_dev as u64, stat.st_ino as u64)
}

fn is_open(fd: RawFd) -> bool {
    // SAFETY: F_GETFD only asks; a closed number answers EBADF.
    unsafe { libc::fcntl(fd, libc::F_GETFD) >= 0 }
}

fn frame(planes: u32) -> FrameDescriptor {
    FrameDescriptor {
        id: 7,
        fourcc: u32::from_le_bytes(*b"NV12"),
        width: 64,
        height: 32,
        planes,
        pitches: [64, 64, 0, 0],
        offsets: [0, 64 * 32, 0, 0],
        modifier: 0,
        colour: Colour { encoding: 1, full_range: false, eotf: 0 },
        display: (64, 32),
        due_ns: Some(123),
    }
}

#[test]
fn descriptors_cross_with_scm_rights_as_the_same_buffers() {
    let (player, interface) = UnixStream::pair().unwrap();
    let luma = memfd("luma", 4096);
    let chroma = memfd("chroma", 4096);
    let message = frame(2).encode();
    send(player.as_fd(), message.as_bytes(), &[luma.as_fd(), chroma.as_fd()]).unwrap();

    let mut bytes = [0u8; TIMED];
    let Received::Message(len, fds) = recv(interface.as_fd(), &mut bytes).unwrap() else { panic!("no message") };
    assert_eq!(len, TIMED);
    assert_eq!(fds.len(), 2);
    assert_eq!(wire::decode(&bytes[..len], fds.len()), Ok(Message::Frame(frame(2))));
    // The same open files, not copies, and close-on-exec on arrival.
    assert_eq!(inode(fds[0].as_fd()), inode(luma.as_fd()));
    assert_eq!(inode(fds[1].as_fd()), inode(chroma.as_fd()));
    for fd in &fds {
        // SAFETY: F_GETFD on an owned descriptor.
        assert_eq!(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
    }
    // The sender's stay the sender's; the receiver's close with its OwnedFd.
    let received: Vec<RawFd> = fds.iter().map(|fd| fd.as_raw_fd()).collect();
    drop(fds);
    assert!(received.iter().all(|fd| !is_open(*fd)));
    assert!(is_open(luma.as_raw_fd()) && is_open(chroma.as_raw_fd()));
}

#[test]
fn one_dma_buf_for_both_planes_is_sent_twice() {
    // vo_mediabox sends one descriptor per plane, the same object repeated.
    let (player, interface) = UnixStream::pair().unwrap();
    let both = memfd("nv12", 8192);
    send(player.as_fd(), frame(2).encode().as_bytes(), &[both.as_fd(), both.as_fd()]).unwrap();
    let mut bytes = [0u8; TIMED];
    let Received::Message(_, fds) = recv(interface.as_fd(), &mut bytes).unwrap() else { panic!() };
    assert_eq!(fds.len(), 2);
    assert_eq!(inode(fds[0].as_fd()), inode(fds[1].as_fd()));
}

#[test]
fn an_88_byte_message_then_a_timed_frame_read_apart() {
    // mediabox-tv's reader: 88 at a time, the 8 more only for FRAME_TIMED
    // (an HDR followed by a frame once came as one 96-byte read).
    let (player, interface) = UnixStream::pair().unwrap();
    let fd = memfd("f", 4096);
    send(player.as_fd(), crate::wire::HdrStatic { eotf: 2, ..Default::default() }.encode().as_bytes(), &[]).unwrap();
    send(player.as_fd(), frame(1).encode().as_bytes(), &[fd.as_fd()]).unwrap();
    send(player.as_fd(), crate::wire::control(Kind::Stop).as_bytes(), &[]).unwrap();
    let mut got = Vec::new();
    for _ in 0..3 {
        let mut bytes = [0u8; TIMED];
        let Received::Message(len, fds) = recv(interface.as_fd(), &mut bytes).unwrap() else { panic!() };
        got.push(wire::decode(&bytes[..len], fds.len()).unwrap());
    }
    assert!(matches!(got[0], Message::Hdr(_)));
    assert_eq!(got[1], Message::Frame(frame(1)));
    assert_eq!(got[2], Message::Stop);
}

#[test]
fn more_than_four_descriptors_are_refused_before_anything_is_written() {
    let (player, interface) = UnixStream::pair().unwrap();
    let fd = memfd("f", 4096);
    let five = [fd.as_fd(), fd.as_fd(), fd.as_fd(), fd.as_fd(), fd.as_fd()];
    let error = send(player.as_fd(), frame(4).encode().as_bytes(), &five).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    interface.set_nonblocking(true).unwrap();
    let mut bytes = [0u8; TIMED];
    assert!(matches!(recv(interface.as_fd(), &mut bytes).unwrap(), Received::Nothing));
}

#[test]
fn a_closed_peer_reads_as_closed_and_writes_as_an_error() {
    let (player, interface) = UnixStream::pair().unwrap();
    drop(player);
    let mut bytes = [0u8; TIMED];
    assert!(matches!(recv(interface.as_fd(), &mut bytes).unwrap(), Received::Closed));
    let error = send(interface.as_fd(), crate::wire::control(Kind::Stop).as_bytes(), &[]).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    let error = send_reply(interface.as_fd(), &wire::release(1)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
}

/// Fill `socket`'s send buffer until the kernel refuses more.
fn fill(socket: &UnixStream) -> usize {
    socket.set_nonblocking(true).unwrap();
    let mut written = 0;
    loop {
        match send_reply(socket.as_fd(), &wire::release(0)) {
            Ok(ReplySent::Sent) => written += 1,
            Ok(ReplySent::WouldBlock) => return written,
            Err(error) => panic!("{error}"),
        }
    }
}

#[test]
fn a_release_the_socket_cannot_take_is_owed_not_lost() {
    // CR-09: mediabox-tv's release drops a reply on EAGAIN with no word.
    let (player, interface) = UnixStream::pair().unwrap();
    let filler = fill(&interface);
    assert!(filler > 0);
    let mut queue = ReleaseQueue::default();
    for id in [11, 12, 13] {
        queue.push(id);
    }
    assert_eq!(queue.flush(interface.as_fd()).unwrap(), 0);
    assert_eq!(queue.len(), 3);

    // The player reads what was waiting; the owed releases then go, in order.
    let mut reader = player.try_clone().unwrap();
    let mut reply = [0u8; REPLY];
    for _ in 0..filler {
        std::io::Read::read_exact(&mut reader, &mut reply).unwrap();
    }
    assert_eq!(queue.flush(interface.as_fd()).unwrap(), 3);
    assert!(queue.is_empty());
    for id in [11, 12, 13] {
        std::io::Read::read_exact(&mut reader, &mut reply).unwrap();
        assert_eq!(wire::decode_release(&reply), Ok(id));
    }
}

#[test]
fn a_release_queue_to_a_gone_player_is_an_error() {
    let (player, interface) = UnixStream::pair().unwrap();
    drop(player);
    let mut queue = ReleaseQueue::default();
    queue.push(1);
    assert!(queue.flush(interface.as_fd()).is_err());
    assert_eq!(queue.len(), 1);
}
