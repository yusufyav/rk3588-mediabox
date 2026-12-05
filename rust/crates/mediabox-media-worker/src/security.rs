//! What the worker may be pointed at (`media/proxy/security.py`).
//!
//! A source URL comes from a third-party addon and is handed to ffprobe and
//! ffmpeg on a machine inside somebody's home network:
//!
//! * only http and https reach a session; `file:` only under an explicit
//!   allowlist; everything else (`magnet:`, `data:`, ...) is refused;
//! * loopback, link-local and cloud-metadata destinations are refused unless
//!   the origin is the configured streaming server;
//! * session ids are fixed-shape tokens, so no path becomes a file path.
//!
//! Address classification follows Python's `ipaddress` (3.13), including its
//! rule that an IPv4-mapped IPv6 address is judged as the IPv4 address it maps.

use crate::error::MediaError;
use crate::py;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};

/// Schemes a session may be created for.
pub const STREAM_SCHEMES: [&str; 2] = ["http", "https"];

pub fn validate_session_id(value: &str) -> Result<&str, MediaError> {
    if crate::digest::valid_key(value) {
        Ok(value)
    } else {
        Err(MediaError::invalid_request(
            "session id must be 32 lowercase hexadecimal characters",
        ))
    }
}

/// Which paths of an allowed local origin a source may name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalPaths {
    /// The streaming server's media: `/{infoHash}/{fileIdx}` and `/yt/{id}`,
    /// the two shapes the worker builds itself (`StreamingServer::torrent_url`,
    /// `youtube_url`). `/settings` and the rest of its API are not media.
    StreamingMedia,
    /// Every path. The worker never configures one: it stands in for a
    /// public server in tests, where every server is on the loopback.
    Any,
}

/// Where a media session may read from.
#[derive(Debug, Clone)]
pub struct SourcePolicy {
    /// Origins allowed to be loopback, each with the paths it may serve:
    /// normally exactly the local streaming server's media.
    pub allowed_local_origins: BTreeMap<String, LocalPaths>,
    /// Absolute path prefixes a `file:` source may live under. Empty
    /// disables local files, which is the default.
    pub allowed_file_prefixes: Vec<String>,
    /// False only in tests: resolving names makes validation depend on DNS.
    pub resolve_names: bool,
    /// RFC 1918 and the other private ranges. An addon on the same LAN is
    /// unusual but legitimate for a home media setup.
    pub allow_private: bool,
    pub extra_denied_hosts: BTreeSet<String>,
}

impl Default for SourcePolicy {
    fn default() -> Self {
        Self {
            allowed_local_origins: BTreeMap::new(),
            allowed_file_prefixes: Vec::new(),
            resolve_names: true,
            allow_private: true,
            extra_denied_hosts: BTreeSet::new(),
        }
    }
}

/// An address as `ipaddress.ip_address` reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpLiteral {
    V4(Ipv4Addr),
    V6 {
        address: Ipv6Addr,
        scope: Option<String>,
    },
}

/// `ipaddress.ip_address(text)`, or `None` where it raises `ValueError`.
pub fn parse_ip(text: &str) -> Option<IpLiteral> {
    if let Some(v4) = parse_ipv4(text) {
        return Some(IpLiteral::V4(v4));
    }
    let (address, scope) = match text.split_once('%') {
        Some((address, scope)) if !scope.is_empty() && !scope.contains('%') => {
            (address, Some(scope.to_string()))
        }
        Some(_) => return None,
        None => (text, None),
    };
    // Python reads the embedded IPv4 of an IPv6 literal by the same strict
    // rules as a plain one.
    if let Some((_, tail)) = address.rsplit_once(':')
        && tail.contains('.')
        && parse_ipv4(tail).is_none()
    {
        return None;
    }
    address
        .parse::<Ipv6Addr>()
        .ok()
        .map(|address| IpLiteral::V6 { address, scope })
}

/// Python's IPv4 parser: four decimal octets, no leading zeros, none above 255.
fn parse_ipv4(text: &str) -> Option<Ipv4Addr> {
    let octets: Vec<&str> = text.split('.').collect();
    if octets.len() != 4 {
        return None;
    }
    let mut parsed = [0u8; 4];
    for (slot, octet) in parsed.iter_mut().zip(octets) {
        if octet.is_empty() || octet.len() > 3 || !octet.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if octet.len() > 1 && octet.starts_with('0') {
            return None;
        }
        *slot = octet.parse().ok()?;
    }
    Some(Ipv4Addr::from(parsed))
}

fn in_v4(address: Ipv4Addr, network: [u8; 4], prefix: u32) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    (u32::from(address) & mask) == (u32::from(Ipv4Addr::from(network)) & mask)
}

fn in_v6(address: Ipv6Addr, network: &str, prefix: u32) -> bool {
    let network: Ipv6Addr = network.parse().expect("a literal network");
    let mask = if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix)
    };
    (u128::from(address) & mask) == (u128::from(network) & mask)
}

/// The properties `validate_source_url` and the bind check ask of an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AddressClass {
    pub loopback: bool,
    pub link_local: bool,
    pub multicast: bool,
    pub reserved: bool,
    pub unspecified: bool,
    pub private: bool,
}

fn classify_v4(address: Ipv4Addr) -> AddressClass {
    const PRIVATE: [([u8; 4], u32); 14] = [
        ([0, 0, 0, 0], 8),
        ([10, 0, 0, 0], 8),
        ([127, 0, 0, 0], 8),
        ([169, 254, 0, 0], 16),
        ([172, 16, 0, 0], 12),
        ([192, 0, 0, 0], 24),
        ([192, 0, 0, 170], 31),
        ([192, 0, 2, 0], 24),
        ([192, 168, 0, 0], 16),
        ([198, 18, 0, 0], 15),
        ([198, 51, 100, 0], 24),
        ([203, 0, 113, 0], 24),
        ([240, 0, 0, 0], 4),
        ([255, 255, 255, 255], 32),
    ];
    const PRIVATE_EXCEPTIONS: [([u8; 4], u32); 2] = [([192, 0, 0, 9], 32), ([192, 0, 0, 10], 32)];
    AddressClass {
        loopback: in_v4(address, [127, 0, 0, 0], 8),
        link_local: in_v4(address, [169, 254, 0, 0], 16),
        multicast: in_v4(address, [224, 0, 0, 0], 4),
        reserved: in_v4(address, [240, 0, 0, 0], 4),
        unspecified: u32::from(address) == 0,
        private: PRIVATE.iter().any(|(n, p)| in_v4(address, *n, *p))
            && !PRIVATE_EXCEPTIONS
                .iter()
                .any(|(n, p)| in_v4(address, *n, *p)),
    }
}

fn classify_v6(address: Ipv6Addr) -> AddressClass {
    if let Some(mapped) = ipv4_mapped(address) {
        return classify_v4(mapped);
    }
    const PRIVATE: [(&str, u32); 11] = [
        ("::1", 128),
        ("::", 128),
        ("::ffff:0:0", 96),
        ("64:ff9b:1::", 48),
        ("100::", 64),
        ("2001::", 23),
        ("2001:db8::", 32),
        ("2002::", 16),
        ("3fff::", 20),
        ("fc00::", 7),
        ("fe80::", 10),
    ];
    const PRIVATE_EXCEPTIONS: [(&str, u32); 6] = [
        ("2001:1::1", 128),
        ("2001:1::2", 128),
        ("2001:3::", 32),
        ("2001:4:112::", 48),
        ("2001:20::", 28),
        ("2001:30::", 28),
    ];
    const RESERVED: [(&str, u32); 15] = [
        ("::", 8),
        ("100::", 8),
        ("200::", 7),
        ("400::", 6),
        ("800::", 5),
        ("1000::", 4),
        ("4000::", 3),
        ("6000::", 3),
        ("8000::", 3),
        ("a000::", 3),
        ("c000::", 3),
        ("e000::", 4),
        ("f000::", 5),
        ("f800::", 6),
        ("fe00::", 9),
    ];
    AddressClass {
        loopback: u128::from(address) == 1,
        link_local: in_v6(address, "fe80::", 10),
        multicast: in_v6(address, "ff00::", 8),
        reserved: RESERVED.iter().any(|(n, p)| in_v6(address, n, *p)),
        unspecified: u128::from(address) == 0,
        private: PRIVATE.iter().any(|(n, p)| in_v6(address, n, *p))
            && !PRIVATE_EXCEPTIONS
                .iter()
                .any(|(n, p)| in_v6(address, n, *p)),
    }
}

fn ipv4_mapped(address: Ipv6Addr) -> Option<Ipv4Addr> {
    let segments = address.segments();
    (segments[..5] == [0; 5] && segments[5] == 0xffff).then(|| {
        Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            segments[6] as u8,
            (segments[7] >> 8) as u8,
            segments[7] as u8,
        )
    })
}

pub fn classify(address: &IpAddr) -> AddressClass {
    match address {
        IpAddr::V4(v4) => classify_v4(*v4),
        IpAddr::V6(v6) => classify_v6(*v6),
    }
}

fn is_metadata_service(address: &IpAddr, scoped: bool) -> bool {
    match address {
        IpAddr::V4(v4) => *v4 == Ipv4Addr::new(169, 254, 169, 254),
        IpAddr::V6(v6) => {
            !scoped
                && *v6
                    == "fd00:ec2::254"
                        .parse::<Ipv6Addr>()
                        .expect("a literal address")
        }
    }
}

/// Resolves a host name to its addresses: the system resolver in the
/// worker, a table in a test.
pub type NameResolver<'r> = &'r dyn Fn(&str) -> io::Result<Vec<IpAddr>>;

/// `getaddrinfo(host)`, the addresses only.
pub fn system_addresses(host: &str) -> io::Result<Vec<IpAddr>> {
    Ok((host, 0u16)
        .to_socket_addrs()?
        .map(|address| address.ip())
        .collect())
}

/// The addresses a host names: itself when it is a literal, else what the
/// resolver says. A name that does not resolve reaches nothing and is not a
/// policy violation — whatever the resolver's error (`gaierror`, `EBUSY`) —
/// so it yields no address rather than an error.
fn addresses_for(host: &str, policy: &SourcePolicy, resolve: NameResolver) -> Vec<(IpAddr, bool)> {
    match parse_ip(host) {
        Some(IpLiteral::V4(v4)) => return vec![(IpAddr::V4(v4), false)],
        Some(IpLiteral::V6 { address, scope }) => {
            return vec![(IpAddr::V6(address), scope.is_some())];
        }
        None => {}
    }
    if !policy.resolve_names {
        return Vec::new();
    }
    match resolve(host) {
        Ok(found) => found.into_iter().map(|address| (address, false)).collect(),
        Err(error) => {
            crate::log::info(
                "media.proxy.security",
                &format!("Source host {host:?} could not be resolved during validation: {error}"),
            );
            Vec::new()
        }
    }
}

/// Whether `path` is one the streaming server serves media at:
/// `/{infoHash}/{fileIdx}` (hexadecimal, then a decimal index) or
/// `/yt/{id}` (one segment).
pub fn streaming_media_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        ["yt", id] => !id.is_empty() && id.len() <= 192,
        [hash, index] => {
            (1..=40).contains(&hash.len())
                && hash.bytes().all(|b| b.is_ascii_hexdigit())
                && (1..=4).contains(&index.len())
                && index.bytes().all(|b| b.is_ascii_digit())
        }
        _ => false,
    }
}

/// The local origin `url` may reach, if its origin is allowed and its path
/// is one that origin's grant covers.
pub fn local_grant(url: &str, policy: &SourcePolicy) -> Option<String> {
    let parsed = py::urlsplit(url).ok()?;
    let origin = parsed.origin();
    match policy.allowed_local_origins.get(&origin)? {
        LocalPaths::Any => Some(origin),
        LocalPaths::StreamingMedia if streaming_media_path(&parsed.path) => Some(origin),
        LocalPaths::StreamingMedia => None,
    }
}

impl SourcePolicy {
    /// The same policy with no local grant: what a hop that left its
    /// source's origin, or a public addon, is held to. A [`LocalPaths::Any`]
    /// origin stands in for a public server, so it stays reachable as one.
    pub fn public_only(&self) -> SourcePolicy {
        SourcePolicy {
            allowed_local_origins: self
                .allowed_local_origins
                .iter()
                .filter(|(_, paths)| **paths == LocalPaths::Any)
                .map(|(origin, paths)| (origin.clone(), *paths))
                .collect(),
            ..self.clone()
        }
    }
}

/// Whether a connection for `target`, in a chain that started at `root`,
/// may go to a local address: `target` is on a local origin whose grant
/// covers its path, and that origin is where the chain started (or stands
/// in for a public server). A public source never reaches a local origin.
pub fn local_reach(root: &str, target: &str, policy: &SourcePolicy) -> bool {
    let Some(origin) = local_grant(target, policy) else {
        return false;
    };
    policy.allowed_local_origins.get(&origin) == Some(&LocalPaths::Any)
        || local_grant(root, policy).as_deref() == Some(origin.as_str())
}

/// `url` if a media session may be created for it, else `INVALID_REQUEST`.
pub fn validate_source_url<'a>(url: &'a str, policy: &SourcePolicy) -> Result<&'a str, MediaError> {
    validate_source_url_with(url, policy, &system_addresses)
}

/// [`validate_source_url`] with the resolver given: the same function, so a
/// test can make the resolver fail the way an appliance's did.
pub fn validate_source_url_with<'a>(
    url: &'a str,
    policy: &SourcePolicy,
    resolve: NameResolver,
) -> Result<&'a str, MediaError> {
    if url.is_empty() {
        return Err(MediaError::invalid_request(
            "source must be a non-empty string",
        ));
    }
    if url.chars().count() > 4096 {
        return Err(MediaError::invalid_request(
            "source is longer than the media core accepts",
        ));
    }
    if url.contains(['\r', '\n', '\0']) {
        return Err(MediaError::invalid_request(
            "source contains forbidden control characters",
        ));
    }

    // Python's `urlsplit` raises `ValueError` on a malformed bracketed host;
    // nothing in the reference catches it, so it surfaces as a 500.
    let parsed = py::urlsplit(url).map_err(|_| MediaError::internal())?;

    if parsed.scheme == "file" {
        local_file(url, policy)?;
        return Ok(url);
    }

    if !STREAM_SCHEMES.contains(&parsed.scheme.as_str()) {
        return Err(MediaError::invalid_request(
            "source scheme must be one of ('http', 'https'); magnet and torrent links are \
             resolved by the streaming server, never played directly",
        ));
    }

    let Some(host) = parsed.hostname() else {
        return Err(MediaError::invalid_request("source must include a host"));
    };
    if policy.extra_denied_hosts.contains(&host.to_lowercase()) {
        return Err(MediaError::invalid_request(
            "this host is not an allowed media source",
        ));
    }

    // A local origin is allowed for the paths its grant covers; any other
    // path of it is judged as every source is, and the loopback is refused.
    if local_grant(url, policy).is_some() {
        return Ok(url);
    }

    for (address, scoped) in addresses_for(&host, policy, resolve) {
        check_destination(&address, scoped, policy)?;
    }
    Ok(url)
}

// ------------------------------------------------------------- local files

/// A `file:` source, decided: the allowed root it lives under and its path
/// below that root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFile {
    pub root: PathBuf,
    pub relative: PathBuf,
}

impl LocalFile {
    pub fn path(&self) -> PathBuf {
        self.root.join(&self.relative)
    }
}

/// `%XX` decoded exactly once, to bytes: a name need not be UTF-8.
fn percent_decode_once(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (
                (bytes[index + 1] as char).to_digit(16),
                (bytes[index + 2] as char).to_digit(16),
            )
        {
            out.push((high * 16 + low) as u8);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    out
}

/// Where a `file:` URL points, decided once for every caller: the authority
/// is empty or `localhost`; the path is percent-decoded once; it is absolute,
/// carries no NUL and no `..`; and it lies under one of the allowed roots by
/// whole path components, so `/srv/media-other` is not under `/srv/media`.
/// Symbolic links are not followed here: [`open_local_file`] opens beneath
/// the root, which is where a link is held to it.
pub fn local_file(url: &str, policy: &SourcePolicy) -> Result<LocalFile, MediaError> {
    use std::os::unix::ffi::OsStrExt;
    if policy.allowed_file_prefixes.is_empty() {
        return Err(MediaError::invalid_request(
            "file sources are not enabled on this appliance",
        ));
    }
    let parsed = py::urlsplit(url).map_err(|_| MediaError::internal())?;
    if parsed.scheme != "file" {
        return Err(MediaError::invalid_request("source is not a file url"));
    }
    if !parsed.netloc.is_empty() && parsed.netloc != "localhost" {
        return Err(MediaError::invalid_request(
            "a file url may not name a host",
        ));
    }
    let decoded = percent_decode_once(&parsed.path);
    let traversal =
        || MediaError::invalid_request("file url must be an absolute path without traversal");
    if decoded.contains(&0) {
        return Err(traversal());
    }
    let path = Path::new(std::ffi::OsStr::from_bytes(&decoded));
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return Err(traversal());
    }
    if components.any(|part| !matches!(part, Component::Normal(_))) {
        return Err(traversal());
    }
    for prefix in &policy.allowed_file_prefixes {
        let root = Path::new(prefix);
        if !root.is_absolute() {
            continue;
        }
        if let Some(rest) = beneath_root(&decoded, root) {
            return Ok(LocalFile {
                root: root.to_path_buf(),
                relative: PathBuf::from(std::ffi::OsStr::from_bytes(rest)),
            });
        }
    }
    Err(MediaError::invalid_request(
        "file url is outside the allowed directories",
    ))
}

/// What `path` names beneath `root`, as `path`'s own bytes, when `path`
/// starts with `root`'s components: `//` and `/./` between them match as the
/// kernel reads them, and the rest is kept as written, because `Path` would
/// quietly drop a trailing `/` or `/.`, and `film.mkv/` is not `film.mkv` to
/// the kernel (ENOTDIR). `None` when `path` names `root` itself.
fn beneath_root<'a>(path: &'a [u8], root: &Path) -> Option<&'a [u8]> {
    use std::os::unix::ffi::OsStrExt;
    let separators = |bytes: &'a [u8]| -> &'a [u8] {
        let mut bytes = bytes;
        loop {
            bytes = &bytes[bytes.iter().take_while(|byte| **byte == b'/').count()..];
            match bytes {
                [b'.'] => bytes = &bytes[1..],
                [b'.', b'/', ..] => bytes = &bytes[2..],
                _ => return bytes,
            }
        }
    };
    let mut rest = path;
    for part in root.components() {
        let name = match part {
            Component::RootDir => continue,
            Component::Normal(name) => name.as_bytes(),
            _ => return None,
        };
        rest = separators(rest);
        let end = rest
            .iter()
            .position(|byte| *byte == b'/')
            .unwrap_or(rest.len());
        if &rest[..end] != name {
            return None;
        }
        rest = &rest[end..];
    }
    let rest = rest.strip_prefix(b"/")?;
    let rest = &rest[rest.iter().take_while(|byte| **byte == b'/').count()..];
    (!rest.is_empty()).then_some(rest)
}

/// An open regular file a `file:` source names, opened beneath its root.
///
/// Three steps, each on what the one before it returned:
///
/// 1. The root is opened as a directory descriptor, and the rest of the path
///    -- its bytes exactly as the URL gave them, so a trailing `/` or `/.`
///    means to the kernel what it means anywhere -- is resolved beneath it
///    by `openat2(O_PATH, RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)`: no `..`,
///    absolute symbolic link or `/proc` magic link leads out, and a rename
///    racing the walk is the kernel's to refuse. `O_PATH` opens nothing for
///    reading: a fifo or a device is never opened, only found.
/// 2. That descriptor is asked what it is (`fstat`): anything but a regular
///    file is refused here, before any readable open.
/// 3. The readable descriptor is opened through that one
///    (`/proc/self/fd/<n>`, which names the open file, not a path), so the
///    URL's path is never resolved a second time, and it is checked to be
///    the same inode on the same device.
///
/// A kernel or a seccomp filter that answers `openat2` with ENOSYS is
/// refused: there is no fallback. systemd's `RestrictSUIDSGID=` is such a
/// filter (it cannot read `openat2`'s flags out of their structure), so the
/// worker's unit cannot carry it (packaging/systemd/mediabox-media-worker.service).
pub fn open_local_file(
    url: &str,
    policy: &SourcePolicy,
) -> Result<(std::fs::File, LocalFile), MediaError> {
    let file = local_file(url, policy)?;
    let opened = open_beneath(&file.root, &file.relative, openat2_beneath)?;
    Ok((opened, file))
}

/// `openat2(dirfd, path, how)` as `open_beneath` calls it; a parameter so a
/// test can stand in a kernel that answers ENOSYS.
#[doc(hidden)]
pub type Openat2 = fn(
    std::os::fd::BorrowedFd<'_>,
    &std::ffi::CStr,
    &libc::open_how,
) -> io::Result<std::os::fd::OwnedFd>;

/// The real `openat2`.
#[doc(hidden)]
pub fn openat2_beneath(
    dir: std::os::fd::BorrowedFd<'_>,
    path: &std::ffi::CStr,
    how: &libc::open_how,
) -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    // SAFETY: `openat2(dirfd, path, how, size)`: every pointer is valid for
    // the whole call and `size` is the size of the structure passed.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir.as_raw_fd(),
            path.as_ptr(),
            how as *const libc::open_how,
            std::mem::size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by `openat2` and is owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

/// The regular file `relative` names beneath `root`, open for reading; see
/// [`open_local_file`]. Public for its tests.
#[doc(hidden)]
pub fn open_beneath(
    root: &Path,
    relative: &Path,
    openat2: Openat2,
) -> Result<std::fs::File, MediaError> {
    use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let unreachable =
        || MediaError::new("SOURCE_UNREACHABLE", "the local file is unreachable", 502);
    let outside = || MediaError::invalid_request("file url leads outside the allowed directories");
    let not_regular = || MediaError::invalid_request("file url does not name a regular file");
    let root = std::ffi::CString::new(root.as_os_str().as_bytes()).map_err(|_| unreachable())?;
    let relative =
        std::ffi::CString::new(relative.as_os_str().as_bytes()).map_err(|_| unreachable())?;
    // SAFETY: `root` is a NUL-terminated path; the descriptor returned is
    // owned at once by an `OwnedFd`, which closes it.
    let root_fd = unsafe {
        libc::open(
            root.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return Err(unreachable());
    }
    // SAFETY: `root_fd` was just returned by `open` and is owned by nobody else.
    let root_fd = unsafe { OwnedFd::from_raw_fd(root_fd) };

    // 1. Found, not opened.
    // SAFETY: `open_how` is three integers; all-zero is its empty value.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_PATH | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_MAGICLINKS;
    let found =
        openat2(root_fd.as_fd(), &relative, &how).map_err(|error| match error.raw_os_error() {
            Some(libc::ENOSYS) => MediaError::new(
                "SOURCE_UNREACHABLE",
                "local files need openat2 (Linux 5.6 or later, and no seccomp filter that \
                 refuses it); they are not opened without it",
                502,
            ),
            Some(libc::EXDEV | libc::ELOOP) => outside(),
            _ => unreachable(),
        })?;

    // 2. What it is, before anything reads it.
    let identity =
        |fd: std::os::fd::BorrowedFd<'_>| -> Result<(libc::dev_t, libc::ino_t), MediaError> {
            // SAFETY: `stat` is plain data; all-zero is a valid value to fill.
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: a live descriptor and a `stat` to fill, for the call.
            if unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) } < 0 {
                return Err(unreachable());
            }
            if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
                return Err(not_regular());
            }
            Ok((stat.st_dev, stat.st_ino))
        };
    let wanted = identity(found.as_fd())?;

    // 3. Opened for reading through that descriptor, and the same inode.
    let reopen = std::ffi::CString::new(format!("/proc/self/fd/{}", found.as_raw_fd()))
        .map_err(|_| unreachable())?;
    // SAFETY: `reopen` is a NUL-terminated path; the descriptor returned is
    // owned at once by an `OwnedFd`.
    let readable = unsafe {
        libc::open(
            reopen.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOCTTY,
        )
    };
    if readable < 0 {
        return Err(unreachable());
    }
    // SAFETY: just returned by `open`, owned by nobody else.
    let readable = unsafe { OwnedFd::from_raw_fd(readable) };
    if identity(readable.as_fd())? != wanted {
        return Err(unreachable());
    }
    drop(found);
    Ok(std::fs::File::from(readable))
}

/// Whether one address may be a media source's destination: the per-address
/// half of `validate_source_url`, also asked of every address a relay
/// actually connects to, so a name that resolves differently at connect
/// time than it did at validation reaches nothing the policy refuses.
pub fn check_destination(
    address: &IpAddr,
    scoped: bool,
    policy: &SourcePolicy,
) -> Result<(), MediaError> {
    let class = classify(address);
    if is_metadata_service(address, scoped) {
        return Err(MediaError::invalid_request(
            "that address is a metadata service, not a media source",
        ));
    }
    if class.loopback {
        return Err(MediaError::invalid_request(
            "loopback sources are only allowed for the configured streaming server",
        ));
    }
    if class.link_local {
        return Err(MediaError::invalid_request(
            "link-local sources are not allowed",
        ));
    }
    if class.multicast || class.reserved || class.unspecified {
        return Err(MediaError::invalid_request(
            "that address is not a valid media source",
        ));
    }
    if class.private && !policy.allow_private {
        return Err(MediaError::invalid_request(
            "private-network sources are not allowed by this policy",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offline() -> SourcePolicy {
        SourcePolicy {
            resolve_names: false,
            ..SourcePolicy::default()
        }
    }

    fn refused(url: &str, policy: &SourcePolicy) -> String {
        validate_source_url(url, policy).expect_err(url).message
    }

    #[test]
    fn public_http_sources_pass() {
        let policy = offline();
        for url in [
            "https://example.org/film.mkv",
            "http://93.184.216.34/x",
            "http://[2606:4700::1]/x",
        ] {
            assert_eq!(validate_source_url(url, &policy).unwrap(), url);
        }
    }

    #[test]
    fn schemes_other_than_http_are_refused() {
        let policy = offline();
        for url in [
            "magnet:?xt=urn:btih:abc",
            "data:text/plain,x",
            "gopher://h/",
            "ftp://h/x",
        ] {
            assert!(
                refused(url, &policy)
                    .starts_with("source scheme must be one of ('http', 'https');"),
                "{url}"
            );
        }
    }

    #[test]
    fn internal_destinations_are_refused() {
        let policy = offline();
        let cases = [
            (
                "http://127.0.0.1:11470/x",
                "loopback sources are only allowed for the configured streaming server",
            ),
            (
                "http://[::1]/x",
                "loopback sources are only allowed for the configured streaming server",
            ),
            (
                "http://[::ffff:127.0.0.1]/x",
                "loopback sources are only allowed for the configured streaming server",
            ),
            (
                "http://169.254.169.254/latest",
                "that address is a metadata service, not a media source",
            ),
            (
                "http://[fd00:ec2::254]/",
                "that address is a metadata service, not a media source",
            ),
            ("http://169.254.1.1/", "link-local sources are not allowed"),
            (
                "http://[fe80::1%25eth0]/",
                "link-local sources are not allowed",
            ),
            (
                "http://224.0.0.1/",
                "that address is not a valid media source",
            ),
            (
                "http://240.0.0.1/",
                "that address is not a valid media source",
            ),
            (
                "http://0.0.0.0/",
                "that address is not a valid media source",
            ),
            ("http://[::]/", "that address is not a valid media source"),
        ];
        for (url, message) in cases {
            assert_eq!(refused(url, &policy), message, "{url}");
        }
    }

    #[test]
    fn the_streaming_server_is_the_one_local_origin_allowed() {
        let mut policy = offline();
        policy
            .allowed_local_origins
            .insert("http://127.0.0.1:11470".into(), LocalPaths::StreamingMedia);
        assert!(validate_source_url("http://127.0.0.1:11470/abc/0", &policy).is_ok());
        assert!(validate_source_url("http://127.0.0.1:11470/yt/dQw4w9WgXcQ", &policy).is_ok());
        assert!(validate_source_url("http://127.0.0.1:11471/abc/0", &policy).is_err());
        // The rest of its API is not media: judged as any source, refused.
        for path in [
            "/settings",
            "/abc/0/extra",
            "/abc/stats.json",
            "/yt/",
            "/xyz/0",
        ] {
            assert_eq!(
                refused(&format!("http://127.0.0.1:11470{path}"), &policy),
                "loopback sources are only allowed for the configured streaming server",
                "{path}"
            );
        }
    }

    #[test]
    fn private_networks_are_allowed_unless_the_policy_says_otherwise() {
        let mut policy = offline();
        assert!(validate_source_url("http://192.168.2.10/film.mkv", &policy).is_ok());
        policy.allow_private = false;
        assert_eq!(
            refused("http://192.168.2.10/film.mkv", &policy),
            "private-network sources are not allowed by this policy"
        );
        // 192.0.0.9 is one of the exceptions to 192.0.0.0/24.
        assert!(validate_source_url("http://192.0.0.9/x", &policy).is_ok());
    }

    #[test]
    fn file_sources_need_an_allowlist_and_no_traversal() {
        let mut policy = offline();
        assert_eq!(
            refused("file:///opt/a.mkv", &policy),
            "file sources are not enabled on this appliance"
        );
        policy
            .allowed_file_prefixes
            .push("/opt/rk3588-mediabox/assets/".into());
        assert!(validate_source_url("file:///opt/rk3588-mediabox/assets/a.mkv", &policy).is_ok());
        assert!(
            validate_source_url("file://localhost/opt/rk3588-mediabox/assets/a.mkv", &policy)
                .is_ok()
        );
        assert_eq!(
            refused("file://host/opt/rk3588-mediabox/assets/a.mkv", &policy),
            "a file url may not name a host"
        );
        assert_eq!(
            refused(
                "file:///opt/rk3588-mediabox/assets/../../etc/passwd",
                &policy
            ),
            "file url must be an absolute path without traversal"
        );
        assert_eq!(
            refused("file:///etc/passwd", &policy),
            "file url is outside the allowed directories"
        );
    }

    #[test]
    fn malformed_sources_are_refused() {
        let policy = offline();
        assert_eq!(refused("", &policy), "source must be a non-empty string");
        assert_eq!(
            refused(&format!("http://h/{}", "a".repeat(4096)), &policy),
            "source is longer than the media core accepts"
        );
        assert_eq!(
            refused("http://h/x\ny", &policy),
            "source contains forbidden control characters"
        );
        assert_eq!(refused("http:///x", &policy), "source must include a host");
        let mut denied = offline();
        denied.extra_denied_hosts.insert("bad.example".into());
        assert_eq!(
            refused("http://BAD.example/x", &denied),
            "this host is not an allowed media source"
        );
        assert_eq!(
            validate_source_url("http://[::1/x", &policy)
                .unwrap_err()
                .status,
            500
        );
    }

    #[test]
    fn literals_are_read_as_python_reads_them() {
        assert_eq!(
            parse_ip("192.168.0.1"),
            Some(IpLiteral::V4(Ipv4Addr::new(192, 168, 0, 1)))
        );
        for bad in [
            "01.2.3.4",
            "1.2.3",
            "256.0.0.1",
            "1.2.3.4.5",
            "::ffff:01.2.3.4",
            "fe80::1%",
            "fe80::1%a%b",
            "host",
        ] {
            assert_eq!(parse_ip(bad), None, "{bad}");
        }
        assert!(matches!(
            parse_ip("fe80::1%eth0"),
            Some(IpLiteral::V6 { scope: Some(_), .. })
        ));
    }

    #[test]
    fn session_ids_are_fixed_shape() {
        assert!(validate_session_id("0123456789abcdef0123456789abcdef").is_ok());
        assert!(validate_session_id("../x").is_err());
    }
}
