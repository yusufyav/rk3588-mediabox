//! The socket under MBV1: whole messages, descriptors with SCM_RIGHTS.
//!
//! The socket is a SOCK_STREAM unix socket (vo_mediabox, mediabox-live and
//! mediabox-tv all open it so), so nothing keeps messages apart but their
//! lengths. A message written only in part leaves the stream out of step for
//! good: every function here treats a short write as the end of the
//! connection rather than a frame lost, and says so.
//!
//! Descriptors are borrowed on the way out (the kernel duplicates them into
//! the receiver; the sender's stay the sender's) and owned on the way in
//! (`OwnedFd`, close-on-exec from the moment they arrive).

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

use crate::wire::{self, Kind, MAX_PLANES, MESSAGE, REPLY, TIMED};

/// A message went out short: the stream is out of step from here on.
fn torn(sent: usize, len: usize) -> io::Error {
    io::Error::new(io::ErrorKind::WriteZero, format!("MBV1 message torn: {sent} of {len} bytes written"))
}

/// Send one whole message and its descriptors.
///
/// `EINTR` is retried. `EAGAIN` (a non-blocking socket, or `SO_SNDTIMEO`
/// running out) is returned as `WouldBlock` with nothing written: the
/// caller decides whether that frame goes. A short write is an error.
pub fn send(socket: BorrowedFd<'_>, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<()> {
    if fds.len() > MAX_PLANES {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} descriptors, at most {MAX_PLANES}", fds.len())));
    }
    let raw: Vec<RawFd> = fds.iter().map(|fd| fd.as_raw_fd()).collect();
    let mut iov = libc::iovec { iov_base: bytes.as_ptr() as *mut libc::c_void, iov_len: bytes.len() };
    // Room for CMSG_SPACE(4 * sizeof(int)) = 32 on LP64, aligned for cmsghdr.
    let mut control = [0u64; 8];
    // SAFETY: a zeroed msghdr pointing at `iov` and `control`, both alive and
    // unmoved until sendmsg returns; the control buffer is written through
    // the CMSG macros, and CMSG_SPACE of at most four ints fits its 64 bytes.
    // The descriptors are only read by the kernel, which duplicates them.
    let sent = unsafe {
        let mut header: libc::msghdr = std::mem::zeroed();
        header.msg_iov = &mut iov;
        header.msg_iovlen = 1;
        if !raw.is_empty() {
            let size = std::mem::size_of_val(raw.as_slice()) as u32;
            debug_assert!(libc::CMSG_SPACE(size) as usize <= std::mem::size_of_val(&control));
            header.msg_control = control.as_mut_ptr().cast();
            header.msg_controllen = libc::CMSG_SPACE(size) as _;
            let cmsg = libc::CMSG_FIRSTHDR(&header);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(size) as _;
            std::ptr::copy_nonoverlapping(raw.as_ptr(), libc::CMSG_DATA(cmsg).cast::<RawFd>(), raw.len());
        }
        loop {
            let n = libc::sendmsg(socket.as_raw_fd(), &header, libc::MSG_NOSIGNAL);
            if n >= 0 {
                break n as usize;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    };
    if sent != bytes.len() {
        return Err(torn(sent, bytes.len()));
    }
    Ok(())
}

/// What one read of the socket gave (`recv`).
#[derive(Debug)]
pub enum Received {
    /// `len` bytes of the buffer, and the descriptors that came with them.
    Message(usize, Vec<OwnedFd>),
    /// Nothing waiting (a non-blocking socket).
    Nothing,
    /// The other end has gone.
    Closed,
}

/// One `recvmsg` of at most `buf.len()` bytes, with the descriptors that
/// came. Ok(None): nothing waiting. Ok(Some((0, _))): the peer has gone.
fn recv_some(socket: BorrowedFd<'_>, buf: &mut [u8]) -> io::Result<Option<(usize, Vec<OwnedFd>)>> {
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    let mut control = [0u64; 8];
    // SAFETY: a zeroed msghdr pointing at `iov` (`buf`, alive and exclusively
    // borrowed) and `control`, both alive until recvmsg returns; the cmsg
    // walk stays within `msg_controllen` as the kernel set it.
    unsafe {
        let mut header: libc::msghdr = std::mem::zeroed();
        header.msg_iov = &mut iov;
        header.msg_iovlen = 1;
        header.msg_control = control.as_mut_ptr().cast();
        header.msg_controllen = std::mem::size_of_val(&control) as _;
        let read = loop {
            // CLOEXEC on arrival: a descriptor must not reach a child.
            let n = libc::recvmsg(socket.as_raw_fd(), &mut header, libc::MSG_CMSG_CLOEXEC);
            if n >= 0 {
                break n as usize;
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => return Ok(None),
                _ => return Err(error),
            }
        };
        let mut fds = Vec::new();
        let mut cmsg = libc::CMSG_FIRSTHDR(&header);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let payload = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                for index in 0..payload / std::mem::size_of::<RawFd>() {
                    // SAFETY: the kernel installed this descriptor in this
                    // process for this message; nothing else owns it.
                    fds.push(OwnedFd::from_raw_fd(std::ptr::read_unaligned(data.add(index))));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&header, cmsg);
        }
        if header.msg_flags & libc::MSG_CTRUNC != 0 {
            // More descriptors than a frame can carry: those that came are
            // closed with `fds`; which message they belonged to is lost.
            return Err(io::Error::new(io::ErrorKind::InvalidData, "MBV1 descriptors truncated"));
        }
        Ok(Some((read, fds)))
    }
}

/// Why a connection's byte stream can no longer be trusted. Every case ends
/// the connection: the stream has no resynchronisation marker, and a frame
/// read from the wrong offset would put another buffer's descriptors on the
/// panel.
#[derive(Debug, PartialEq, Eq)]
pub enum Desync {
    /// The first four bytes of a message are not MBV1.
    Magic(u32),
    /// Descriptors arrived in the middle of a message, not with its start.
    DescriptorsMidMessage,
    /// More descriptors than a message may carry.
    TooManyDescriptors(usize),
}

/// What `Receiver::poll` found.
#[derive(Debug)]
pub enum Polled {
    /// Whole messages, in order, each with the descriptors sent with it.
    /// Bytes of a message not yet whole wait in the receiver.
    Messages(Vec<(Vec<u8>, Vec<OwnedFd>)>),
    /// The peer has gone (a message cut short by it is dropped, its
    /// descriptors closed), after the messages that were whole.
    Closed(Vec<(Vec<u8>, Vec<OwnedFd>)>),
}

/// A connection's reader: whole messages out of the byte stream, however the
/// kernel splits the reads, each with the descriptors that came with its
/// first byte.
///
/// Every `recvmsg` asks for no more than what is left of the message being
/// read (88 bytes until its kind is known, then up to its full length), so
/// it never takes bytes -- or the descriptors -- of the message after it.
/// That is what keeps a descriptor with its own message: the kernel attaches
/// SCM_RIGHTS to the first byte of the `sendmsg` that carried it, and a read
/// stops where descriptors of another send begin.
#[derive(Debug, Default)]
pub struct Receiver {
    buf: Vec<u8>,
    fds: Vec<OwnedFd>,
}

impl Receiver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes of a message read so far, not yet whole.
    pub fn partial(&self) -> usize {
        self.buf.len()
    }

    fn want(&self) -> usize {
        if self.buf.len() < 8 {
            return MESSAGE;
        }
        let kind = u32::from_le_bytes(self.buf[4..8].try_into().expect("4 bytes"));
        // An unknown kind is 88 bytes, as mediabox-tv has always read one.
        Kind::from_u32(kind).map_or(MESSAGE, Kind::wire_len)
    }

    /// Read everything waiting on a non-blocking `socket` (one read on a
    /// blocking one). An error is the connection's end: `Desync`, wrapped as
    /// `InvalidData`, or the socket's own.
    pub fn poll(&mut self, socket: BorrowedFd<'_>) -> io::Result<Polled> {
        // SAFETY: F_GETFL only reads the descriptor's flags.
        let blocking = unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_GETFL) } & libc::O_NONBLOCK == 0;
        self.read(socket, blocking)
    }

    /// `one`: stop at the first whole message.
    fn read(&mut self, socket: BorrowedFd<'_>, one: bool) -> io::Result<Polled> {
        let mut whole = Vec::new();
        loop {
            let want = self.want() - self.buf.len();
            let mut chunk = [0u8; TIMED];
            let Some((read, fds)) = recv_some(socket, &mut chunk[..want])? else {
                return Ok(Polled::Messages(whole));
            };
            if read == 0 {
                self.buf.clear();
                self.fds.clear();
                return Ok(Polled::Closed(whole));
            }
            if !fds.is_empty() {
                if !self.buf.is_empty() {
                    return Err(desync(Desync::DescriptorsMidMessage));
                }
                if fds.len() > MAX_PLANES {
                    return Err(desync(Desync::TooManyDescriptors(fds.len())));
                }
                self.fds = fds;
            }
            self.buf.extend_from_slice(&chunk[..read]);
            if self.buf.len() >= 4 {
                let magic = u32::from_le_bytes(self.buf[0..4].try_into().expect("4 bytes"));
                if magic != wire::MAGIC {
                    self.buf.clear();
                    self.fds.clear();
                    return Err(desync(Desync::Magic(magic)));
                }
            }
            if self.buf.len() >= 8 && self.buf.len() == self.want() {
                whole.push((std::mem::take(&mut self.buf), std::mem::take(&mut self.fds)));
                if one {
                    // On a blocking socket the next read would wait for a
                    // message nobody sent yet.
                    return Ok(Polled::Messages(whole));
                }
            }
        }
    }
}

fn desync(why: Desync) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("MBV1 stream out of step: {why:?}"))
}

/// Read one player message, blocking or not: whole, or nothing. A thin
/// wrapper over a fresh `Receiver` for a caller that reads one message at a
/// time from a blocking socket; a non-blocking reader keeps its `Receiver`
/// across reads so a message split by the kernel is not lost.
pub fn recv(socket: BorrowedFd<'_>, bytes: &mut [u8; TIMED]) -> io::Result<Received> {
    let mut receiver = Receiver::new();
    loop {
        match receiver.read(socket, true)? {
            Polled::Messages(mut messages) if !messages.is_empty() => {
                let (message, fds) = messages.remove(0);
                bytes[..message.len()].copy_from_slice(&message);
                return Ok(Received::Message(message.len(), fds));
            }
            Polled::Messages(_) if receiver.partial() == 0 => return Ok(Received::Nothing),
            // Part of a message on a non-blocking socket: wait for the rest
            // here rather than drop it.
            Polled::Messages(_) => wait_readable(socket)?,
            Polled::Closed(_) => return Ok(Received::Closed),
        }
    }
}

fn wait_readable(socket: BorrowedFd<'_>) -> io::Result<()> {
    let mut fd = libc::pollfd { fd: socket.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd on the stack.
    if unsafe { libc::poll(&mut fd, 1, 1000) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

/// What became of a reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplySent {
    Sent,
    /// The socket's buffer is full: nothing was written, send it again when
    /// the socket is writable.
    WouldBlock,
}

/// Send one 16-byte reply. `EINTR` is retried; `EAGAIN` is reported, never
/// dropped; a short write or a closed peer is an error.
pub fn send_reply(socket: BorrowedFd<'_>, reply: &[u8; REPLY]) -> io::Result<ReplySent> {
    loop {
        // SAFETY: REPLY bytes of `reply`, alive for the call.
        let n = unsafe { libc::send(socket.as_raw_fd(), reply.as_ptr().cast(), REPLY, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
        if n >= 0 {
            return if n as usize == REPLY { Ok(ReplySent::Sent) } else { Err(torn(n as usize, REPLY)) };
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(ReplySent::WouldBlock),
            _ => return Err(error),
        }
    }
}

/// The most releases an interface may owe one player. A player holds at
/// most its in-flight frames (vo_mediabox 4, mediabox-live 6), so this many
/// unwritten means it has stopped reading: the connection ends rather than
/// the queue growing.
pub const RELEASE_BACKLOG: usize = 64;

/// The interface's side of releases: a frame's release is owed to the
/// player until it is written, so one the socket cannot take now waits here
/// rather than being lost (a player that never hears of it holds that buffer
/// out of its decoder's pool for good). One queue per connection: a new
/// connection starts with a new queue, so a release is never sent to a
/// player that did not send that frame.
#[derive(Debug, Default)]
pub struct ReleaseQueue {
    owed: std::collections::VecDeque<u64>,
    /// Bytes of the front release already written (a short write).
    written: usize,
}

/// More releases owed than `RELEASE_BACKLOG`: the player is not reading.
#[derive(Debug, PartialEq, Eq)]
pub struct Backlog;

impl ReleaseQueue {
    pub fn push(&mut self, id: u64) -> Result<(), Backlog> {
        if self.owed.len() >= RELEASE_BACKLOG {
            return Err(Backlog);
        }
        self.owed.push_back(id);
        Ok(())
    }

    /// Releases still owed (a partly written one included).
    pub fn len(&self) -> usize {
        self.owed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.owed.is_empty()
    }

    /// Whether to wait for POLLOUT.
    pub fn wants_write(&self) -> bool {
        !self.owed.is_empty()
    }

    /// Write what the socket takes, in order, never blocking; how many
    /// releases went whole. A short write is carried on from where it stopped;
    /// what the socket cannot take yet stays queued (wait for POLLOUT and
    /// flush again). An error is the connection's end.
    pub fn flush(&mut self, socket: BorrowedFd<'_>) -> io::Result<usize> {
        self.flush_with(|bytes| {
            // SAFETY: `bytes` is alive and readable for the call.
            let n = unsafe { libc::send(socket.as_raw_fd(), bytes.as_ptr().cast(), bytes.len(), libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
            if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n as usize) }
        })
    }

    /// `flush` over any writer (the tests' short and refusing ones).
    pub fn flush_with(&mut self, mut write: impl FnMut(&[u8]) -> io::Result<usize>) -> io::Result<usize> {
        let mut sent = 0;
        while let Some(&id) = self.owed.front() {
            let reply = wire::release(id);
            match write(&reply[self.written..]) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "MBV1 release: nothing written")),
                Ok(n) => {
                    self.written += n;
                    if self.written == REPLY {
                        self.owed.pop_front();
                        self.written = 0;
                        sent += 1;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            }
        }
        Ok(sent)
    }
}

#[cfg(test)]
#[path = "transport_tests.rs"]
pub(crate) mod tests;
