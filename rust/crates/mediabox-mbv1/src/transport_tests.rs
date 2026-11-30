use super::*;
use crate::wire::{Colour, FrameDescriptor, Message};
use std::time::Duration;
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
        queue.push(id).unwrap();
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
    queue.push(1).unwrap();
    assert!(queue.flush(interface.as_fd()).is_err());
    assert_eq!(queue.len(), 1);
}

/// Send `bytes` as several `sendmsg`s cut at `cuts`, the descriptors with
/// the first piece only, as the kernel would hand a message over in parts.
fn send_in_pieces(socket: &UnixStream, bytes: &[u8], cuts: &[usize], fds: &[BorrowedFd<'_>]) {
    let mut start = 0;
    for (i, &end) in cuts.iter().chain(std::iter::once(&bytes.len())).enumerate() {
        send(socket.as_fd(), &bytes[start..end], if i == 0 { fds } else { &[] }).unwrap();
        start = end;
    }
}

fn poll_all(receiver: &mut Receiver, socket: &UnixStream) -> Vec<(Vec<u8>, Vec<OwnedFd>)> {
    match receiver.poll(socket.as_fd()).unwrap() {
        Polled::Messages(m) => m,
        Polled::Closed(m) => m,
    }
}

#[test]
fn a_timed_frame_split_into_four_reads_is_one_message_with_its_descriptors() {
    let (player, interface) = UnixStream::pair().unwrap();
    interface.set_nonblocking(true).unwrap();
    let luma = memfd("luma", 4096);
    let chroma = memfd("chroma", 4096);
    let message = frame(2).encode();
    let bytes = message.as_bytes();
    let mut receiver = Receiver::new();
    // Each piece arrives before the next is sent.
    let cuts = [5usize, 45, 88];
    let mut start = 0;
    for (i, &end) in cuts.iter().chain(std::iter::once(&bytes.len())).enumerate() {
        let fds = [luma.as_fd(), chroma.as_fd()];
        send(player.as_fd(), &bytes[start..end], if i == 0 { &fds } else { &[] }).unwrap();
        start = end;
        let got = poll_all(&mut receiver, &interface);
        if end < bytes.len() {
            assert!(got.is_empty(), "whole after {end} bytes?");
            assert_eq!(receiver.partial(), end);
        } else {
            assert_eq!(got.len(), 1);
            let (message, fds) = &got[0];
            assert_eq!(wire::decode(message, fds.len()), Ok(Message::Frame(frame(2))));
            assert_eq!(inode(fds[0].as_fd()), inode(luma.as_fd()));
            assert_eq!(inode(fds[1].as_fd()), inode(chroma.as_fd()));
        }
    }
}

#[test]
fn the_88_plus_8_of_a_timed_frame_arriving_apart_is_not_lost() {
    // mediabox-tv's old reader took the 8 with MSG_DONTWAIT and, if they were
    // not there yet, threw the frame away and read the rest as the next one.
    let (player, interface) = UnixStream::pair().unwrap();
    interface.set_nonblocking(true).unwrap();
    let fd = memfd("f", 4096);
    let mut receiver = Receiver::new();
    let message = frame(1).encode();
    send(player.as_fd(), &message.as_bytes()[..88], &[fd.as_fd()]).unwrap();
    assert!(poll_all(&mut receiver, &interface).is_empty());
    send(player.as_fd(), crate::wire::control(Kind::Stop).as_bytes(), &[]).unwrap();
    // The STOP's bytes are not the frame's: a player that does this is out of
    // step itself, and the reader says so rather than mixing them.
    let error = receiver.poll(interface.as_fd()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn the_last_8_bytes_arriving_late_complete_the_frame() {
    let (player, interface) = UnixStream::pair().unwrap();
    interface.set_nonblocking(true).unwrap();
    let fd = memfd("f", 4096);
    let mut receiver = Receiver::new();
    let message = frame(1).encode();
    send(player.as_fd(), &message.as_bytes()[..88], &[fd.as_fd()]).unwrap();
    assert!(poll_all(&mut receiver, &interface).is_empty());
    send(player.as_fd(), &message.as_bytes()[88..], &[]).unwrap();
    let got = poll_all(&mut receiver, &interface);
    assert_eq!(got.len(), 1);
    assert_eq!(wire::decode(&got[0].0, got[0].1.len()), Ok(Message::Frame(frame(1))));
}

#[test]
fn messages_read_in_one_go_keep_each_their_own_descriptors() {
    let (player, interface) = UnixStream::pair().unwrap();
    interface.set_nonblocking(true).unwrap();
    let a = memfd("a", 4096);
    let b = memfd("b", 4096);
    send(player.as_fd(), crate::wire::HdrStatic { eotf: 2, ..Default::default() }.encode().as_bytes(), &[]).unwrap();
    send(player.as_fd(), frame(1).encode().as_bytes(), &[a.as_fd()]).unwrap();
    send_in_pieces(&player, FrameDescriptor { id: 8, ..frame(1) }.encode().as_bytes(), &[30], &[b.as_fd()]);
    send(player.as_fd(), crate::wire::control(Kind::Stop).as_bytes(), &[]).unwrap();
    let got = poll_all(&mut Receiver::new(), &interface);
    assert_eq!(got.len(), 4);
    assert!(matches!(wire::decode(&got[0].0, 0), Ok(Message::Hdr(_))));
    assert_eq!(inode(got[1].1[0].as_fd()), inode(a.as_fd()));
    assert_eq!(inode(got[2].1[0].as_fd()), inode(b.as_fd()));
    assert!(matches!(wire::decode(&got[2].0, 1), Ok(Message::Frame(FrameDescriptor { id: 8, .. }))));
    assert_eq!(wire::decode(&got[3].0, 0), Ok(Message::Stop));
}

#[test]
fn a_stream_out_of_step_ends_the_connection_and_leaks_no_descriptor() {
    let (player, interface) = UnixStream::pair().unwrap();
    interface.set_nonblocking(true).unwrap();
    let fd = memfd("f", 4096);
    let mut bad = [0u8; 88];
    bad[0..4].copy_from_slice(b"XXXX");
    send(player.as_fd(), &bad, &[fd.as_fd()]).unwrap();
    let mut receiver = Receiver::new();
    let error = receiver.poll(interface.as_fd()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(receiver.partial(), 0);
    // Only this process's own copy is open: the one received was closed.
    assert_eq!(open_copies_of(&fd), 1);
}

#[test]
fn descriptors_in_the_middle_of_a_message_are_refused_and_closed() {
    let (player, interface) = UnixStream::pair().unwrap();
    interface.set_nonblocking(true).unwrap();
    let fd = memfd("f", 4096);
    let message = frame(1).encode();
    send(player.as_fd(), &message.as_bytes()[..20], &[]).unwrap();
    let mut receiver = Receiver::new();
    assert!(poll_all(&mut receiver, &interface).is_empty());
    send(player.as_fd(), &message.as_bytes()[20..], &[fd.as_fd()]).unwrap();
    let error = receiver.poll(interface.as_fd()).unwrap_err();
    assert!(error.to_string().contains("DescriptorsMidMessage"), "{error}");
    drop(receiver);
    assert_eq!(open_copies_of(&fd), 1);
}

#[test]
fn a_message_cut_off_by_the_peer_going_is_dropped_with_its_descriptors() {
    let (player, interface) = UnixStream::pair().unwrap();
    interface.set_nonblocking(true).unwrap();
    let fd = memfd("f", 4096);
    send(player.as_fd(), &frame(1).encode().as_bytes()[..50], &[fd.as_fd()]).unwrap();
    drop(player);
    let mut receiver = Receiver::new();
    let Polled::Closed(whole) = receiver.poll(interface.as_fd()).unwrap() else { panic!("not closed") };
    assert!(whole.is_empty());
    assert_eq!(receiver.partial(), 0);
    assert_eq!(open_copies_of(&fd), 1);
}

/// How many descriptors in this process name the same file as `fd`.
fn open_copies_of(fd: &OwnedFd) -> usize {
    let want = inode(fd.as_fd());
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<RawFd>().ok())
        .filter(|&raw| {
            // SAFETY: fstat on a number that may be closed: it fails, no harm.
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            unsafe { libc::fstat(raw, &mut stat) == 0 && (stat.st_dev as u64, stat.st_ino as u64) == want }
        })
        .count()
}

#[test]
fn under_backpressure_every_frame_arrives_whole_in_order_with_its_descriptor() {
    let (player, interface) = UnixStream::pair().unwrap();
    interface.set_nonblocking(true).unwrap();
    let fds: Vec<OwnedFd> = (0..4).map(|i| memfd(&format!("f{i}"), 4096)).collect();
    let want: Vec<(u64, u64)> = (0..400).map(|n| inode(fds[n % 4].as_fd())).collect();
    let sender = std::thread::spawn(move || {
        for n in 0..400u64 {
            let message = FrameDescriptor { id: n + 1, due_ns: (n % 3 != 0).then_some(n), ..frame(1) }.encode();
            // Some messages in pieces, as a full socket can take them.
            let cuts: &[usize] = if n % 5 == 0 { &[1, 50] } else { &[] };
            send_in_pieces(&player, message.as_bytes(), cuts, &[fds[(n % 4) as usize].as_fd()]);
        }
        drop(player);
        fds
    });
    let mut receiver = Receiver::new();
    let mut got = Vec::new();
    loop {
        // A slow reader: the sender blocks on a full socket meanwhile.
        std::thread::sleep(Duration::from_micros(300));
        match receiver.poll(interface.as_fd()).unwrap() {
            Polled::Messages(m) => got.extend(m),
            Polled::Closed(m) => {
                got.extend(m);
                break;
            }
        }
    }
    let _keep = sender.join().unwrap();
    assert_eq!(got.len(), 400);
    for (n, (bytes, fds)) in got.iter().enumerate() {
        let Ok(Message::Frame(f)) = wire::decode(bytes, fds.len()) else { panic!("message {n}") };
        assert_eq!(f.id, n as u64 + 1);
        assert_eq!(inode(fds[0].as_fd()), want[n]);
    }
}

#[test]
fn a_short_release_write_is_carried_on_not_torn() {
    let mut queue = ReleaseQueue::default();
    queue.push(0x1122_3344_5566_7788).unwrap();
    queue.push(2).unwrap();
    let mut out = Vec::new();
    // A socket that takes five bytes at a time, then refuses once.
    let mut calls = 0;
    let sent = queue
        .flush_with(|bytes| {
            calls += 1;
            if calls == 3 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let n = bytes.len().min(5);
            out.extend_from_slice(&bytes[..n]);
            Ok(n)
        })
        .unwrap();
    assert_eq!((sent, queue.len(), out.len()), (0, 2, 10));
    let sent = queue
        .flush_with(|bytes| {
            let n = bytes.len().min(5);
            out.extend_from_slice(&bytes[..n]);
            Ok(n)
        })
        .unwrap();
    assert_eq!((sent, queue.len()), (2, 0));
    assert_eq!(out.len(), 32);
    assert_eq!(wire::decode_release(&out[..16]), Ok(0x1122_3344_5566_7788));
    assert_eq!(wire::decode_release(&out[16..]), Ok(2));
}

#[test]
fn the_release_queue_is_bounded() {
    let mut queue = ReleaseQueue::default();
    for id in 0..RELEASE_BACKLOG as u64 {
        queue.push(id).unwrap();
    }
    assert_eq!(queue.push(999), Err(Backlog));
    assert_eq!(queue.len(), RELEASE_BACKLOG);
}
