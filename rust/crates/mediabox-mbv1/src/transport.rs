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

/// What one read of the socket gave.
#[derive(Debug)]
pub enum Received {
    /// `len` bytes of the buffer, and the descriptors that came with them.
    Message(usize, Vec<OwnedFd>),
    /// Nothing waiting (a non-blocking socket).
    Nothing,
    /// The other end has gone.
    Closed,
}

/// Read one player message as mediabox-tv does: 88 bytes with whatever
/// descriptors came, then the 8 more of a `FRAME_TIMED`, which came in the
/// same `sendmsg` and so are already there.
pub fn recv(socket: BorrowedFd<'_>, bytes: &mut [u8; TIMED]) -> io::Result<Received> {
    let mut iov = libc::iovec { iov_base: bytes.as_mut_ptr().cast(), iov_len: MESSAGE };
    let mut control = [0u64; 8];
    // SAFETY: a zeroed msghdr pointing at `iov` (MESSAGE bytes of `bytes`)
    // and `control`, both alive until recvmsg returns.
    let read = unsafe {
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
                io::ErrorKind::WouldBlock => return Ok(Received::Nothing),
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
            // closed with `fds`, and the message is refused by the caller.
            return Err(io::Error::new(io::ErrorKind::InvalidData, "MBV1 descriptors truncated"));
        }
        (read, fds)
    };
    let (mut read, fds) = read;
    if read == 0 {
        return Ok(Received::Closed);
    }
    let kind = u32::from_le_bytes(bytes[4..8].try_into().expect("4 bytes"));
    if read == MESSAGE && kind == Kind::FrameTimed as u32 {
        // SAFETY: the 8 bytes after MESSAGE in `bytes`, alive for the call.
        let more = unsafe { libc::recv(socket.as_raw_fd(), bytes[MESSAGE..].as_mut_ptr().cast(), TIMED - MESSAGE, libc::MSG_DONTWAIT) };
        if more > 0 {
            read += more as usize;
        }
    }
    Ok(Received::Message(read, fds))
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

/// The interface's side of releases: a frame's release is owed to the
/// player until it is written, so one the socket cannot take now waits here
/// rather than being lost (a player that never hears of it holds that buffer
/// out of its decoder's pool for good).
#[derive(Debug, Default)]
pub struct ReleaseQueue {
    owed: std::collections::VecDeque<u64>,
}

impl ReleaseQueue {
    pub fn push(&mut self, id: u64) {
        self.owed.push_back(id);
    }

    /// Releases still owed.
    pub fn len(&self) -> usize {
        self.owed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.owed.is_empty()
    }

    /// Write what the socket takes, in order; how many went. What it cannot
    /// take yet stays queued (wait for POLLOUT and flush again). An error is
    /// the connection's end, and the queue is dropped with it.
    pub fn flush(&mut self, socket: BorrowedFd<'_>) -> io::Result<usize> {
        let mut sent = 0;
        while let Some(&id) = self.owed.front() {
            match send_reply(socket, &wire::release(id))? {
                ReplySent::Sent => {
                    self.owed.pop_front();
                    sent += 1;
                }
                ReplySent::WouldBlock => break,
            }
        }
        Ok(sent)
    }
}

#[cfg(test)]
#[path = "transport_tests.rs"]
pub(crate) mod tests;
