//! Reading a connector's modes and properties off the display device without
//! ever taking the display.
//!
//! Opening a DRM primary node when nobody is master makes the opener master
//! (`drm_master_open`, drivers/gpu/drm/drm_auth.c). Gate 0 measured windows of
//! 1.4 to 5.0 seconds with no master while the display changed hands, and a
//! process that becomes master in one of them is a process the next owner's
//! `SET_MASTER` fails against. So an observer that wants the kernel's own mode
//! list or the connector's properties asks for them this way, and no other
//! (Gate 0, AM-2):
//!
//! 1. take the display transition lock, shared and without waiting -- a
//!    transition in progress is a reason to come back later, not to wait,
//!    and a shared hold is never mistaken for a transition;
//! 2. check, just before opening, that a DRM master exists (debugfs `clients`)
//!    -- and if none does, defer;
//! 3. open the primary node read-only, as a non-master client (a master
//!    exists, so the kernel does not hand this one the role);
//! 4. check again that this process is not master -- if a master vanished in
//!    the instant between (2) and (3), close at once and defer;
//! 5. read with `GETRESOURCES`, `GETCONNECTOR` asking for at least one mode (a
//!    zero count asks for a forced probe) and `GETPROPERTY`; set nothing;
//! 6. close, and let the lock go.
//!
//! debugfs is no stable interface. Where the display stack allows it
//! ([`crate::stack::Stack::master_by_ioctl`]) the kernel itself is asked in (4),
//! and a table that cannot be read whole in (2) is no reason to defer: the node
//! is opened, and closed at once if that made this process master.
//!
//! Never `open`, become master, `DROP_MASTER`. And never a descriptor kept
//! between queries.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::source::{EnumProperty, PropertySignature};
use mediabox_core::ModeTiming;

/// One mode as `GETCONNECTOR` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelMode {
    pub timing: ModeTiming,
    pub preferred: bool,
}

/// What a query of one connector read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectorQuery {
    pub connector: String,
    pub connected: bool,
    pub modes: Vec<KernelMode>,
    pub properties: PropertySignature,
}

/// The answer to a query: read, or not read and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "query", rename_all = "snake_case")]
pub enum Query {
    Done(ConnectorQuery),
    Deferred { reason: String },
}

/// What the query needs from the machine. The production implementation is
/// [`System`]; the tests put a fake in its place and count what it was asked.
pub trait Access {
    /// Take the transition lock without waiting. `Ok(None)` when it is held
    /// by somebody else: a transition is running.
    fn lock_transition(&self) -> Result<Option<Box<dyn std::any::Any>>, String>;
    /// The display device's debugfs `clients` table.
    fn clients(&self) -> Result<String, String>;
    /// Whether a table that cannot be read stops the query (`false`), or the
    /// kernel is asked on the open descriptor, with [`Access::holds_master`].
    fn asks_kernel(&self) -> bool {
        false
    }
    /// Whether `fd` is the DRM master, by the kernel.
    fn holds_master(&self, _fd: &OwnedFd) -> Result<bool, String> {
        Err("not asked here".into())
    }
    /// Open the primary node, read-only.
    fn open_primary(&self) -> Result<OwnedFd, String>;
    /// Read one connector on an open descriptor.
    fn read_connector(&self, fd: &OwnedFd, connector: &str) -> Result<ConnectorQuery, String>;
    /// The mode the CRTC behind one connector runs; `None` when it is off.
    fn read_mode(&self, _fd: &OwnedFd, _connector: &str) -> Result<Option<ModeTiming>, String> {
        Err("not read here".into())
    }
}

/// Where the columns of the `clients` table are, by its header, counted from
/// the end of a row. The first column is a command name that can contain
/// spaces; none after it can, a client's own name included
/// (`drm_validate_value_string`, drivers/gpu/drm/drm_ioctl.c).
///
/// `command pid dev master a uid magic` up to Linux 6.12, where `pid` became
/// `tgid`; 7.3 has `name id` after them.
struct Columns {
    count: usize,
    pid: usize,
    master: usize,
}

impl Columns {
    /// Of a header that is not known: the table as it was up to 6.12.
    const PLAIN: Columns = Columns { count: 7, pid: 6, master: 4 };

    /// `None` when `header` is not one this knows how to read.
    fn of(header: &str) -> Option<Columns> {
        let names: Vec<&str> = header.split_whitespace().collect();
        let from_end = |wanted: &[&str]| {
            let mut at = names.iter().enumerate().filter(|(_, name)| wanted.contains(name)).map(|(index, _)| names.len() - index);
            at.next().filter(|_| at.next().is_none())
        };
        let (pid, master) = (from_end(&["pid", "tgid"])?, from_end(&["master"])?);
        (names[0] == "command" && pid < names.len()).then_some(Columns { count: names.len(), pid, master })
    }
}

/// One row of the `clients` table.
pub(crate) struct Client {
    pub(crate) command: String,
    pub(crate) pid: u32,
    pub(crate) master: bool,
}

/// The rows of a `clients` table.
pub(crate) fn clients(table: &str) -> impl Iterator<Item = Client> + '_ {
    let mut rows = table.lines();
    let columns = rows.next().and_then(Columns::of).unwrap_or(Columns::PLAIN);
    rows.filter_map(move |row| {
        let fields: Vec<&str> = row.split_whitespace().collect();
        if fields.len() < columns.count {
            return None;
        }
        let n = fields.len();
        Some(Client {
            command: fields[..n + 1 - columns.count].join(" "),
            pid: fields[n - columns.pid].parse().ok()?,
            master: match fields[n - columns.master] {
                "y" => true,
                "n" => false,
                _ => return None,
            },
        })
    })
}

/// Why a table with no master in it may be one that was misread: its header,
/// where that is not known. For the end of a message.
pub(crate) fn unknown_header(table: &str) -> String {
    match table.lines().next() {
        Some(header) if Columns::of(header).is_none() => {
            format!(" (unknown clients header: {})", header.split_whitespace().collect::<Vec<_>>().join(" "))
        }
        _ => String::new(),
    }
}

/// Is any client of this device master? `None` when the table cannot be read.
pub fn master_exists(table: &str) -> Option<bool> {
    if !table.lines().next()?.contains("master") {
        return None;
    }
    Some(clients(table).any(|client| client.master))
}

/// Whether the table can be taken at its word: a header that is known, and
/// every row under it read.
fn whole(table: &str) -> bool {
    table.lines().next().and_then(Columns::of).is_some()
        && clients(table).count() == table.lines().skip(1).filter(|row| !row.trim().is_empty()).count()
}

/// Whether `pid` holds master on this device, by the same table.
pub fn is_master(table: &str, pid: u32) -> bool {
    clients(table).any(|client| client.pid == pid && client.master)
}

/// Read `connector` under the rules above.
pub fn query(access: &dyn Access, connector: &str) -> Query {
    match guarded(access, |fd| access.read_connector(fd, connector)) {
        Ok(result) => Query::Done(result),
        Err(reason) => Query::Deferred { reason },
    }
}

/// The mode `connector` is driven at now, read under the same rules: from
/// its CRTC, without a probe and without being master.
pub fn current_mode(access: &dyn Access, connector: &str) -> Result<Option<ModeTiming>, String> {
    guarded(access, |fd| access.read_mode(fd, connector))
}

/// `read` on the primary node, under the rules above; why not, otherwise.
fn guarded<T>(access: &dyn Access, read: impl FnOnce(&OwnedFd) -> Result<T, String>) -> Result<T, String> {
    let defer = Err;
    let _lock = match access.lock_transition() {
        Ok(Some(lock)) => lock,
        Ok(None) => return defer("DRM query deferred: a display transition is in progress".into()),
        Err(error) => return defer(format!("DRM query deferred: transition lock: {error}")),
    };
    let asks_kernel = access.asks_kernel();
    let table = access.clients();
    let in_doubt = asks_kernel && !table.as_ref().is_ok_and(|table| whole(table));
    match table.map(|table| (master_exists(&table), unknown_header(&table))) {
        Ok((Some(true), _)) => {}
        _ if in_doubt => {}
        Ok((Some(false), why)) => return defer(format!("DRM query deferred: no active master{why}")),
        Ok((None, _)) => return defer("DRM query deferred: the clients table is not readable as one".into()),
        Err(error) => return defer(format!("DRM query deferred: clients: {error}")),
    }
    let fd = match access.open_primary() {
        Ok(fd) => fd,
        Err(error) => return defer(format!("DRM query deferred: open: {error}")),
    };
    // The one race left: a master that went away between the check and the
    // open. Then this descriptor is master, and is closed before it does
    // anything at all.
    let me = std::process::id();
    let mine = match asks_kernel {
        true => access.holds_master(&fd),
        false => access.clients().map(|table| is_master(&table, me)),
    };
    match mine {
        Ok(false) => {}
        Ok(true) => {
            drop(fd);
            return defer("DRM query deferred: the master went away as the device was opened; closed at once".into());
        }
        Err(error) => {
            drop(fd);
            return defer(format!("DRM query deferred: clients after open: {error}"));
        }
    }
    let read = read(&fd);
    drop(fd);
    read.map_err(|error| format!("DRM query failed: {error}"))
}

// ------------------------------------------------------------ the system

/// The machine itself.
pub struct System {
    pub transition_lock: PathBuf,
    pub clients: PathBuf,
    pub primary: PathBuf,
    /// [`crate::stack::Stack::master_by_ioctl`].
    pub master_by_ioctl: bool,
}

struct Flock(OwnedFd);
impl Drop for Flock {
    fn drop(&mut self) {
        // SAFETY: a descriptor this value owns; closing it (next) would
        // release the lock anyway, this only makes the order explicit.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn open_raw(path: &Path, flags: libc::c_int) -> Result<OwnedFd, String> {
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| format!("{}: not a path", path.display()))?;
    // SAFETY: a valid C string; the result is checked before use.
    let fd = unsafe { libc::open(c.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(format!("{}: {}", path.display(), std::io::Error::last_os_error()));
    }
    // SAFETY: a descriptor just returned by open, owned from here on.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

impl Access for System {
    fn lock_transition(&self) -> Result<Option<Box<dyn std::any::Any>>, String> {
        // Read-only: the lock file is the control plane's; the observer does
        // not create it, and a missing one is reported, not made.
        let fd = open_raw(&self.transition_lock, libc::O_RDONLY)?;
        // Shared, not exclusive. A transition holds it exclusively, so this
        // still fails while one runs and keeps one from starting while the
        // node is open. But a shared hold is not a transition: whoever asks
        // "is somebody changing the display?" -- kodi.service's guard, when
        // Kodi ends by itself -- asks with a shared lock and gets it, and the
        // recovery this query happened to coincide with is not skipped.
        // SAFETY: a live descriptor owned above.
        let taken = unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0;
        Ok(taken.then(|| Box::new(Flock(fd)) as Box<dyn std::any::Any>))
    }

    fn clients(&self) -> Result<String, String> {
        std::fs::read_to_string(&self.clients)
            .map_err(|error| format!("{}: {error}", self.clients.display()))
    }

    fn asks_kernel(&self) -> bool {
        self.master_by_ioctl
    }

    fn holds_master(&self, fd: &OwnedFd) -> Result<bool, String> {
        holds_master(fd.as_raw_fd())
    }

    fn open_primary(&self) -> Result<OwnedFd, String> {
        open_raw(&self.primary, libc::O_RDONLY)
    }

    fn read_connector(&self, fd: &OwnedFd, connector: &str) -> Result<ConnectorQuery, String> {
        read_connector(fd.as_raw_fd(), connector)
    }

    fn read_mode(&self, fd: &OwnedFd, connector: &str) -> Result<Option<ModeTiming>, String> {
        read_mode(fd.as_raw_fd(), connector)
    }
}

// ------------------------------------------------------------ the ioctls
//
// include/uapi/drm/drm.h and drm_mode.h. The layouts are fixed ABI; the sizes
// are asserted below so a mistake is a build failure, not a wild write.

#[repr(C)]
#[derive(Default)]
struct CardRes {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

#[repr(C)]
#[derive(Default)]
struct GetConnector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    encoder_id: u32,
    connector_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ModeInfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    type_: u32,
    name: [u8; 32],
}

#[repr(C)]
struct GetProperty {
    values_ptr: u64,
    enum_blob_ptr: u64,
    prop_id: u32,
    flags: u32,
    name: [u8; 32],
    count_values: u32,
    count_enum_blobs: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PropertyEnum {
    value: u64,
    name: [u8; 32],
}

#[repr(C)]
#[derive(Default)]
struct GetEncoder {
    encoder_id: u32,
    encoder_type: u32,
    crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}

#[repr(C)]
struct Crtc {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: ModeInfo,
}

const _: () = assert!(std::mem::size_of::<GetEncoder>() == 20);
const _: () = assert!(std::mem::size_of::<Crtc>() == 104);
const _: () = assert!(std::mem::size_of::<CardRes>() == 64);
const _: () = assert!(std::mem::size_of::<GetConnector>() == 80);
const _: () = assert!(std::mem::size_of::<ModeInfo>() == 68);
const _: () = assert!(std::mem::size_of::<GetProperty>() == 64);
const _: () = assert!(std::mem::size_of::<PropertyEnum>() == 40);

/// `_IOWR('d', nr, size)` (asm-generic ioctl encoding, as on arm64 and x86).
const fn iowr(nr: u64, size: usize) -> libc::c_ulong {
    ((3u64 << 30) | ((size as u64) << 16) | ((b'd' as u64) << 8) | nr) as libc::c_ulong
}

const GETRESOURCES: libc::c_ulong = iowr(0xA0, std::mem::size_of::<CardRes>());
const GETCRTC: libc::c_ulong = iowr(0xA1, std::mem::size_of::<Crtc>());
const GETENCODER: libc::c_ulong = iowr(0xA6, std::mem::size_of::<GetEncoder>());
const GETCONNECTOR: libc::c_ulong = iowr(0xA7, std::mem::size_of::<GetConnector>());
const GETPROPERTY: libc::c_ulong = iowr(0xAA, std::mem::size_of::<GetProperty>());

/// `_IOW('d', 0x11, struct drm_auth)`; the struct is one `unsigned int`.
const AUTH_MAGIC: libc::c_ulong = ((1u64 << 30) | (4 << 16) | ((b'd' as u64) << 8) | 0x11) as libc::c_ulong;

/// Whether `fd` is the DRM master, as libdrm's `drmIsMaster` asks: only a
/// master may authenticate a client (`DRM_MASTER` on `DRM_IOCTL_AUTH_MAGIC`,
/// drivers/gpu/drm/drm_ioctl.c), so anybody else gets `EACCES`; and no client
/// has the magic 0, so a master gets `EINVAL` and nothing is authenticated.
fn holds_master(fd: i32) -> Result<bool, String> {
    let mut magic: u32 = 0;
    // SAFETY: the request reads the one `u32` it is given.
    if unsafe { libc::ioctl(fd, AUTH_MAGIC as _, &mut magic as *mut u32) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EACCES) => Ok(false),
        Some(libc::EINVAL) => Ok(true),
        _ => Err(error.to_string()),
    }
}

const PROP_ENUM: u32 = 1 << 3;
const MODE_TYPE_PREFERRED: u32 = 1 << 3;
const CONNECTED: u32 = 1;

fn ioctl<T>(fd: i32, request: libc::c_ulong, arg: &mut T) -> Result<(), String> {
    loop {
        // SAFETY: `arg` is a live, correctly sized #[repr(C)] struct for this
        // request (sizes asserted above); every pointer inside it points at a
        // buffer at least as long as the count beside it.
        let result = unsafe { libc::ioctl(fd, request as _, arg as *mut T) };
        if result == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if matches!(error.raw_os_error(), Some(libc::EINTR) | Some(libc::EAGAIN)) {
            continue;
        }
        return Err(error.to_string());
    }
}

/// `drm_connector_enum_list`, for the types a television is on.
fn connector_type_name(kind: u32) -> &'static str {
    match kind {
        10 => "DP",
        11 => "HDMI-A",
        12 => "HDMI-B",
        14 => "eDP",
        18 => "Writeback",
        _ => "Unknown",
    }
}

fn c_name(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|byte| *byte == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

const NO_MODE: ModeInfo = ModeInfo {
    clock: 0,
    hdisplay: 0,
    hsync_start: 0,
    hsync_end: 0,
    htotal: 0,
    hskew: 0,
    vdisplay: 0,
    vsync_start: 0,
    vsync_end: 0,
    vtotal: 0,
    vscan: 0,
    vrefresh: 0,
    flags: 0,
    type_: 0,
    name: [0; 32],
};

fn timing(mode: &ModeInfo) -> ModeTiming {
    ModeTiming::new(
        mode.clock,
        mode.hdisplay,
        mode.hsync_start,
        mode.hsync_end,
        mode.htotal,
        mode.hskew,
        mode.vdisplay,
        mode.vsync_start,
        mode.vsync_end,
        mode.vtotal,
        mode.vscan,
        mode.flags,
    )
}

/// The device's connectors.
fn connector_ids(fd: i32) -> Result<Vec<u32>, String> {
    let mut res = CardRes::default();
    ioctl(fd, GETRESOURCES, &mut res)?;
    let mut ids = vec![0u32; res.count_connectors as usize];
    let mut res2 = CardRes {
        connector_id_ptr: ids.as_mut_ptr() as u64,
        count_connectors: ids.len() as u32,
        ..Default::default()
    };
    ioctl(fd, GETRESOURCES, &mut res2)?;
    ids.truncate(res2.count_connectors.min(ids.len() as u32) as usize);
    Ok(ids)
}

/// One connector, its name and the counts of what it has, without a probe.
fn connector_head(fd: i32, id: u32) -> Result<(String, GetConnector), String> {
    // One mode's room, never zero -- zero asks for a probe.
    let mut one = [NO_MODE; 1];
    let mut head = GetConnector {
        connector_id: id,
        modes_ptr: one.as_mut_ptr() as u64,
        count_modes: 1,
        ..Default::default()
    };
    ioctl(fd, GETCONNECTOR, &mut head)?;
    Ok((format!("{}-{}", connector_type_name(head.connector_type), head.connector_type_id), head))
}

/// connector -> encoder -> CRTC -> its mode. None of the three asks for
/// master (drivers/gpu/drm/drm_ioctl.c: no flags on them).
fn read_mode(fd: i32, wanted: &str) -> Result<Option<ModeTiming>, String> {
    for id in connector_ids(fd)? {
        let (name, head) = connector_head(fd, id)?;
        if name != wanted {
            continue;
        }
        if head.encoder_id == 0 {
            return Ok(None);
        }
        let mut encoder = GetEncoder { encoder_id: head.encoder_id, ..Default::default() };
        ioctl(fd, GETENCODER, &mut encoder)?;
        if encoder.crtc_id == 0 {
            return Ok(None);
        }
        let mut crtc = Crtc {
            set_connectors_ptr: 0,
            count_connectors: 0,
            crtc_id: encoder.crtc_id,
            fb_id: 0,
            x: 0,
            y: 0,
            gamma_size: 0,
            mode_valid: 0,
            mode: NO_MODE,
        };
        ioctl(fd, GETCRTC, &mut crtc)?;
        return Ok((crtc.mode_valid != 0).then(|| timing(&crtc.mode)));
    }
    Err(format!("{wanted}: no such connector on this device"))
}

fn read_connector(fd: i32, wanted: &str) -> Result<ConnectorQuery, String> {
    for id in connector_ids(fd)? {
        let (name, mut head) = connector_head(fd, id)?;
        if name != wanted {
            continue;
        }
        // Second pass, sized from the first. The counts can only have grown
        // if the connector changed in between; then the kernel reports the
        // new count and copies nothing, and the read is retried once.
        for _ in 0..2 {
            let modes_len = (head.count_modes as usize).max(1);
            let mut modes = vec![NO_MODE; modes_len];
            let mut props = vec![0u32; head.count_props as usize];
            let mut values = vec![0u64; head.count_props as usize];
            let mut full = GetConnector {
                connector_id: id,
                modes_ptr: modes.as_mut_ptr() as u64,
                count_modes: modes_len as u32,
                props_ptr: props.as_mut_ptr() as u64,
                prop_values_ptr: values.as_mut_ptr() as u64,
                count_props: props.len() as u32,
                ..Default::default()
            };
            ioctl(fd, GETCONNECTOR, &mut full)?;
            if full.count_modes as usize > modes_len || full.count_props as usize > props.len() {
                head = full;
                continue;
            }
            modes.truncate(full.count_modes as usize);
            props.truncate(full.count_props as usize);
            return Ok(ConnectorQuery {
                connector: name,
                connected: full.connection == CONNECTED,
                modes: modes
                    .iter()
                    .map(|mode| KernelMode {
                        timing: timing(mode),
                        preferred: mode.type_ & MODE_TYPE_PREFERRED != 0,
                    })
                    .collect(),
                properties: property_signature(fd, &props)?,
            });
        }
        return Err(format!("{wanted}: its mode list kept changing while it was read"));
    }
    Err(format!("{wanted}: no such connector on this device"))
}

fn property_signature(fd: i32, props: &[u32]) -> Result<PropertySignature, String> {
    let mut signature = PropertySignature::default();
    for &prop_id in props {
        let mut head = GetProperty {
            values_ptr: 0,
            enum_blob_ptr: 0,
            prop_id,
            flags: 0,
            name: [0; 32],
            count_values: 0,
            count_enum_blobs: 0,
        };
        ioctl(fd, GETPROPERTY, &mut head)?;
        let name = c_name(&head.name);
        let wanted = matches!(
            name.as_str(),
            "color_format" | "color_depth" | "Colorspace" | "HDR_OUTPUT_METADATA" | "max bpc"
        );
        if !wanted {
            continue;
        }
        if name == "HDR_OUTPUT_METADATA" {
            signature.hdr_output_metadata = true;
            continue;
        }
        if name == "max bpc" {
            signature.max_bpc = true;
            continue;
        }
        let mut values = EnumProperty {
            present: true,
            values: Vec::new(),
        };
        if head.flags & PROP_ENUM != 0 && head.count_enum_blobs > 0 {
            let mut enums = vec![
                PropertyEnum {
                    value: 0,
                    name: [0; 32]
                };
                head.count_enum_blobs as usize
            ];
            let mut raw = vec![0u64; head.count_values as usize];
            let mut full = GetProperty {
                values_ptr: raw.as_mut_ptr() as u64,
                enum_blob_ptr: enums.as_mut_ptr() as u64,
                prop_id,
                flags: 0,
                name: [0; 32],
                count_values: raw.len() as u32,
                count_enum_blobs: enums.len() as u32,
            };
            ioctl(fd, GETPROPERTY, &mut full)?;
            enums.truncate((full.count_enum_blobs as usize).min(enums.len()));
            values.values = enums
                .iter()
                .map(|entry| (c_name(&entry.name), entry.value))
                .collect();
        }
        match name.as_str() {
            "color_format" => signature.color_format = values,
            "color_depth" => signature.color_depth = values,
            _ => signature.colorspace = values,
        }
    }
    Ok(signature.settled())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const WITH_MASTER: &str = "\
             command   pid dev master a   uid      magic
         mediabox-tv 37480 128   n    y     0          0
         mediabox-tv 37480   0   y    y     0          0
";
    const MASTERLESS: &str = "\
             command   pid dev master a   uid      magic
         mediabox-tv 37480 128   n    y     0          0
";

    #[test]
    fn the_clients_table_says_whether_there_is_a_master() {
        assert_eq!(master_exists(WITH_MASTER), Some(true));
        assert_eq!(master_exists(MASTERLESS), Some(false));
        assert_eq!(master_exists("garbage"), None);
        assert!(is_master(WITH_MASTER, 37480));
        assert!(!is_master(WITH_MASTER, 1));
        // A command name with a space in it.
        let spaced = "command pid dev master a uid magic\n  Xwayland helper  812   0   y    y     0   0\n";
        assert!(is_master(spaced, 812));
    }

    struct Fake {
        lock_free: bool,
        tables: RefCell<Vec<String>>,
        opened: Cell<u32>,
    }
    struct NoLock;
    impl Access for Fake {
        fn lock_transition(&self) -> Result<Option<Box<dyn std::any::Any>>, String> {
            Ok(self.lock_free.then(|| Box::new(NoLock) as Box<dyn std::any::Any>))
        }
        fn clients(&self) -> Result<String, String> {
            let mut tables = self.tables.borrow_mut();
            Ok(if tables.len() > 1 { tables.remove(0) } else { tables[0].clone() })
        }
        fn open_primary(&self) -> Result<OwnedFd, String> {
            self.opened.set(self.opened.get() + 1);
            // Any descriptor will do: nothing is read through it here.
            std::fs::File::open("/dev/null")
                .map(OwnedFd::from)
                .map_err(|error| error.to_string())
        }
        fn read_connector(&self, _: &OwnedFd, connector: &str) -> Result<ConnectorQuery, String> {
            Ok(ConnectorQuery {
                connector: connector.into(),
                connected: true,
                modes: Vec::new(),
                properties: PropertySignature::default(),
            })
        }
    }

    fn fake(lock_free: bool, tables: &[&str]) -> Fake {
        Fake {
            lock_free,
            tables: RefCell::new(tables.iter().map(|t| t.to_string()).collect()),
            opened: Cell::new(0),
        }
    }

    #[test]
    fn masterless_the_primary_node_is_not_opened() {
        let access = fake(true, &[MASTERLESS]);
        let result = query(&access, "HDMI-A-2");
        assert_eq!(
            result,
            Query::Deferred {
                reason: "DRM query deferred: no active master".into()
            }
        );
        assert_eq!(access.opened.get(), 0, "never opened without a master");
    }

    #[test]
    fn during_a_transition_the_primary_node_is_not_opened() {
        let access = fake(false, &[WITH_MASTER]);
        assert!(matches!(query(&access, "HDMI-A-2"), Query::Deferred { reason } if reason.contains("transition")));
        assert_eq!(access.opened.get(), 0);
    }

    #[test]
    fn with_a_master_the_connector_is_read_and_the_node_closed() {
        let access = fake(true, &[WITH_MASTER]);
        assert!(matches!(query(&access, "HDMI-A-2"), Query::Done(result) if result.connector == "HDMI-A-2"));
        assert_eq!(access.opened.get(), 1);
    }

    #[test]
    fn a_master_that_vanished_as_the_node_opened_makes_this_process_close_at_once() {
        let me = std::process::id();
        let became = format!(
            "command pid dev master a uid magic\n  observer {me}   0   y    y     0   0\n"
        );
        let access = fake(true, &[WITH_MASTER, &became]);
        assert!(matches!(query(&access, "HDMI-A-2"), Query::Deferred { reason } if reason.contains("closed at once")));
    }
}
