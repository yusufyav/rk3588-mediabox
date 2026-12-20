//! The one name lookup every connection of the worker makes.
//!
//! `getaddrinfo` is called directly rather than through `ToSocketAddrs`
//! because what to do next depends on *which* failure it was, and std hands
//! that back only as `gai_strerror` text — translated into the board's
//! language. The return code says it plainly:
//!
//! * `EAI_AGAIN` — the resolver could not get an answer this time (a server
//!   that did not reply, a SERVFAIL from the stub).
//! * `EAI_SYSTEM` with `errno` `EBUSY`, `EAGAIN` or `EINTR`. glibc returns
//!   `EBUSY` for a module `/etc/nsswitch.conf` names and the system does not
//!   have (`nss/getaddrinfo.c`), when no other module answered: the installer
//!   keeps that line to modules that are present (`packaging/mediabox-nss-hosts`),
//!   and on a board installed before it `EBUSY` hides the `EAI_AGAIN` of
//!   `dns`. Any other `errno` (`EACCES`, `EPERM`, ...) is the system's answer.
//! * `EAI_NONAME`, `EAI_NODATA` — the name has no address. Reported with
//!   `ErrorKind::NotFound`, so a caller that retries transport failures can
//!   tell that asking again changes nothing.
//! * anything else is a failure asking again does not cure.
//!
//! A transient failure is asked once more only when it came back fast — a
//! quick SERVFAIL, a lost reply the stub already retried — never after the
//! resolver spent its own timeout: glibc has already asked `attempts` times by
//! then, and a second full round would only double what the caller waits. It
//! is not asked once the caller's deadline would be passed, nor once the
//! caller stopped wanting the answer (`still_wanted`).

use std::ffi::CString;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::time::{Duration, Instant};

const LOGGER: &str = "media.dns";

/// How long a transient failure waits before the one retry: long enough for
/// the stub to have the upstream's next answer, short against the opening
/// budgets that wait on it (`proxy::relay` 20 s, the HTTP client's own).
const RETRY_AFTER: Duration = Duration::from_millis(400);

/// A transient failure slower than this was the resolver's own timeout, not a
/// quick refusal: it is not asked again.
const FAST_FAILURE: Duration = Duration::from_secs(2);

/// The addresses `host` resolves to, each with `port`; one more ask after a
/// fast transient failure, while the current cancellation scope runs.
pub fn lookup(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    lookup_until(host, port, None, &|| true)
}

/// As [`lookup`], the second ask also bounded by `deadline` and by
/// `still_wanted` (the caller still waits for the answer).
pub fn lookup_until(
    host: &str,
    port: u16,
    deadline: Option<Instant>,
    still_wanted: &dyn Fn() -> bool,
) -> io::Result<Vec<SocketAddr>> {
    let asked = Instant::now();
    match getaddrinfo(host, port) {
        Err(Failure {
            transient: true,
            error,
        }) => {
            let took = asked.elapsed();
            let cancel = crate::cancel::Cancel::current();
            let fits = deadline.is_none_or(|until| Instant::now() + RETRY_AFTER + took < until);
            if took >= FAST_FAILURE || !fits || cancel.stopped() || !still_wanted() {
                return Err(error);
            }
            crate::log::info(
                LOGGER,
                &format!("{host}: transient lookup failure ({error}), asking once more"),
            );
            cancel.sleep(RETRY_AFTER);
            let passed = deadline.is_some_and(|until| Instant::now() >= until);
            if passed || cancel.stopped() || !still_wanted() {
                return Err(error);
            }
            match getaddrinfo(host, port) {
                Ok(found) => {
                    crate::log::info(LOGGER, &format!("{host}: resolved on the second ask"));
                    Ok(found)
                }
                Err(again) => Err(again.error),
            }
        }
        other => other.map_err(|failure| failure.error),
    }
}

struct Failure {
    transient: bool,
    error: io::Error,
}

fn getaddrinfo(host: &str, port: u16) -> Result<Vec<SocketAddr>, Failure> {
    let name = CString::new(host).map_err(|_| Failure {
        transient: false,
        error: io::Error::new(io::ErrorKind::InvalidInput, "host name contains a NUL byte"),
    })?;
    // SAFETY: a zeroed addrinfo is the documented "no hints" value; the
    // fields set below are the only ones getaddrinfo reads from hints.
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_family = libc::AF_UNSPEC;
    hints.ai_socktype = libc::SOCK_STREAM;
    let mut list: *mut libc::addrinfo = std::ptr::null_mut();
    // SAFETY: `name` and `hints` outlive the call; `list` receives a list
    // freed below with freeaddrinfo, on every path that got one.
    let code = unsafe { libc::getaddrinfo(name.as_ptr(), std::ptr::null(), &hints, &mut list) };
    if code != 0 {
        // errno is read before anything else can touch it.
        let os = io::Error::last_os_error();
        return Err(failure(code, os));
    }
    let mut found = Vec::new();
    let mut entry = list;
    while !entry.is_null() {
        // SAFETY: every entry of a list getaddrinfo returned is valid until
        // freeaddrinfo, and ai_addr points at a sockaddr of ai_family.
        unsafe {
            let info = &*entry;
            if !info.ai_addr.is_null() {
                match info.ai_family {
                    libc::AF_INET
                        if info.ai_addrlen as usize >= std::mem::size_of::<libc::sockaddr_in>() =>
                    {
                        let v4 = &*(info.ai_addr as *const libc::sockaddr_in);
                        let ip = Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr));
                        found.push(SocketAddr::V4(SocketAddrV4::new(ip, port)));
                    }
                    libc::AF_INET6
                        if info.ai_addrlen as usize
                            >= std::mem::size_of::<libc::sockaddr_in6>() =>
                    {
                        let v6 = &*(info.ai_addr as *const libc::sockaddr_in6);
                        let ip = Ipv6Addr::from(v6.sin6_addr.s6_addr);
                        found.push(SocketAddr::V6(SocketAddrV6::new(
                            ip,
                            port,
                            v6.sin6_flowinfo,
                            v6.sin6_scope_id,
                        )));
                    }
                    _ => {}
                }
            }
            entry = info.ai_next;
        }
    }
    // SAFETY: `list` came from a successful getaddrinfo and is freed once.
    unsafe { libc::freeaddrinfo(list) };
    Ok(found)
}

fn failure(code: libc::c_int, os: io::Error) -> Failure {
    let (transient, error) = match code {
        libc::EAI_AGAIN => (
            true,
            io::Error::new(
                io::ErrorKind::TimedOut,
                "no answer from the resolver this time (EAI_AGAIN)",
            ),
        ),
        libc::EAI_SYSTEM => (
            matches!(
                os.raw_os_error(),
                Some(libc::EBUSY | libc::EAGAIN | libc::EINTR)
            ),
            os,
        ),
        libc::EAI_NONAME => (
            false,
            io::Error::new(io::ErrorKind::NotFound, "no such name (EAI_NONAME)"),
        ),
        libc::EAI_NODATA => (
            false,
            io::Error::new(
                io::ErrorKind::NotFound,
                "the name has no address (EAI_NODATA)",
            ),
        ),
        libc::EAI_FAIL => (
            false,
            io::Error::other("the resolver refused or failed for good (EAI_FAIL)"),
        ),
        libc::EAI_MEMORY => (
            false,
            io::Error::new(io::ErrorKind::OutOfMemory, "EAI_MEMORY"),
        ),
        other => (
            false,
            io::Error::other(format!("getaddrinfo error {other}")),
        ),
    };
    Failure { transient, error }
}

/// The addresses only, as the source policy checks them.
pub fn addresses(host: &str) -> io::Result<Vec<IpAddr>> {
    Ok(lookup(host, 0)?
        .into_iter()
        .map(|address| address.ip())
        .collect())
}
