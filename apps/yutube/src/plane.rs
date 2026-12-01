//! Video plane: the YouTube video goes from MPP to a display plane, not through the GPU.
//!
//! WebKit's video sink is ours (WEBKIT_GST_CUSTOM_VIDEO_SINK=westerossink, gst/gstyutubeplane.c
//! in the web process): WebKit never gets a frame, so the page draws nothing where the video
//! is, and a user style sheet makes the player's backgrounds transparent. The sink sends every
//! decoded MPP frame (an NV12 dma-buf) over a unix socket (YUTUBE_PLANE_SOCK); a user script
//! reports the <video> element's box (`set_rect`). Here each frame becomes a
//! GdkDmabufTexture on a GtkPicture inside a GtkGraphicsOffload right under the WebView: GTK
//! attaches the dma-buf to a Wayland subsurface below the window, and weston scans it out on
//! a VOP2 plane under the page. No copy, no conversion, no GPU drawing of the video.
//!
//! The holder is a GtkOverlay: its base is a GtkFixed with the offload (placed at the hole),
//! the WebView is the overlay on top. The holder moves where the view moves (`outer`).
use gtk::prelude::*;
use gtk::{gdk, glib};
use std::cell::RefCell;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;

const MAGIC: u32 = 0x3150_5459;
const HOLDER_NAME: &str = "yutube-plane";

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct Msg {
    magic: u32,
    kind: u32,
    id: u64,
    width: u32,
    height: u32,
    fourcc: u32,
    n_planes: u32,
    stride: [u32; 3],
    offset: [u32; 3],
    modifier: u64,
    rect: [i32; 4],
}

struct Plane {
    under: gtk::Overlay,
    offload: gtk::GraphicsOffload,
    picture: gtk::Picture,
    active: u64,
    rect: [f64; 4],
    match_view_size: bool,
    /// The frame's size (width, height); 0 until the first frame.
    size: (u32, u32),
    frames: u64,
    failed: u64,
    /// Frames of an older connection given back unshown while a newer one holds the plane.
    stale: u64,
    /// Frame messages received from the sinks (IPC received).
    received: u64,
    suspended: bool,
    shown_at: Option<std::time::Instant>,
}

thread_local! {
    static PLANE: RefCell<Option<Plane>> = const { RefCell::new(None) };
}

pub fn socket_path() -> Option<String> {
    std::env::var("YUTUBE_PLANE_SOCK").ok().filter(|s| !s.is_empty())
}

pub fn enabled() -> bool {
    socket_path().is_some()
}

/// The widget that carries the view and its overlays.
pub fn outer(view: &impl IsA<gtk::Widget>) -> gtk::Widget {
    match view.parent().and_then(|p| p.downcast::<gtk::Overlay>().ok()) {
        Some(o) if o.widget_name() == HOLDER_NAME => o.upcast(),
        _ => view.clone().upcast(),
    }
}

/// Wrap the player view once, with an optional video plane underneath it.
pub fn holder(view: &impl IsA<gtk::Widget>, match_view_size: bool) -> gtk::Overlay {
    if let Ok(holder) = outer(view).downcast::<gtk::Overlay>() {
        return holder;
    }
    let ov = gtk::Overlay::new();
    ov.set_widget_name(HOLDER_NAME);
    ov.set_hexpand(true);
    ov.set_vexpand(true);
    if !enabled() {
        ov.set_child(Some(view));
        return ov;
    }
    let picture = gtk::Picture::new();
    // Fill: the whole frame always goes to the subsurface (YouTube sizes the <video> box to
    // the video's shape). A partly shown frame makes GTK compute a viewport source that can
    // fall outside the buffer, which Weston ends the client for.
    picture.set_content_fit(gtk::ContentFit::Fill);
    picture.set_can_shrink(true);
    let offload = gtk::GraphicsOffload::new(Some(&picture));
    // No black background subsurface: GTK 4.18 sends it a viewport source outside its 1x1
    // buffer after some resizes (measured: wp_viewport error 2 on the fourth full-screen switch).
    offload.set_black_background(false);
    offload.set_visible(false);
    offload.set_halign(gtk::Align::Start);
    offload.set_valign(gtk::Align::Start);
    offload.set_can_target(false);
    // The video sits as an overlay child of an empty box: overlay children are not measured,
    // so the video's size never becomes the layout's (a stale full-screen size would make the
    // window larger than the screen, which Weston ends the client for).
    let under = gtk::Overlay::new();
    under.set_child(Some(&gtk::Box::new(gtk::Orientation::Vertical, 0)));
    under.add_overlay(&offload);
    under.set_can_target(false);
    // The rectangle is clamped to the holder; when the holder changes size (full screen),
    // the video is placed again. GTK drops a widget's tick callbacks when it is unrealized,
    // which moving the holder (the mini player) does: the watch is set up again on every map,
    // else the video stayed at its old size (measured on the Plus: a 1812x1019 crop in the
    // mini player's 384x216).
    let tick: std::rc::Rc<std::cell::RefCell<Option<gtk::TickCallbackId>>> = Default::default();
    let watch = move |u: &gtk::Overlay| {
        if let Some(id) = tick.borrow_mut().take() {
            id.remove();
        }
        let last = std::cell::Cell::new((0, 0));
        let id = u.add_tick_callback(move |u, _| {
            let now = (u.width(), u.height());
            if now != last.get() {
                last.set(now);
                PLANE.with(|p| {
                    if let Some(pl) = p.borrow().as_ref() {
                        place(pl);
                    }
                });
            }
            glib::ControlFlow::Continue
        });
        tick.borrow_mut().replace(id);
    };
    watch(&under);
    under.connect_map(move |u| watch(u));
    ov.set_child(Some(&under));
    ov.add_overlay(view);
    // The watch layout sizes the native holder. WebKit's previous natural
    // size must not enlarge it while returning from fullscreen.
    ov.set_measure_overlay(view, !match_view_size);
    // GTK (gskoffload.c) raises an offloaded video above the window whenever nothing drawn
    // after it overlaps it, and nothing turns that off. Over a raised video YouTube's controls,
    // drawn in the page, never show (Plus, GDK_DEBUG=offload and the VOP2 state: a 720p video
    // attached above on every frame, the window's plane under it; a 1080p one lowered because
    // the page overlapped it, its controls shown). One pixel at 1 % black at the centre, always
    // inside the fitted video, keeps it under the page on every frame.
    let keep = gtk::Picture::for_paintable(&gdk::MemoryTexture::new(
        1,
        1,
        gdk::MemoryFormat::R8g8b8a8Premultiplied,
        &glib::Bytes::from_static(&[0, 0, 0, 3]),
        4,
    ));
    keep.set_halign(gtk::Align::Center);
    keep.set_valign(gtk::Align::Center);
    keep.set_can_target(false);
    keep.set_can_focus(false);
    keep.set_focusable(false);
    ov.add_overlay(&keep);
    PLANE.with(|p| {
        *p.borrow_mut() = Some(Plane {
            under,
            offload,
            picture,
            active: 0,
            rect: [0.0; 4],
            match_view_size,
            size: (0, 0),
            frames: 0,
            failed: 0,
            stale: 0,
            received: 0,
            suspended: false,
            shown_at: None,
        })
    });
    ov
}

fn place(pl: &Plane) {
    let (aw, ah) = (pl.under.width() as f64, pl.under.height() as f64);
    // The native watch page publishes its viewport after the controls have
    // adopted it. A resize can reach GTK and WebKit in either order.
    if pl.match_view_size && ((pl.rect[2] - aw).abs() > 2.0 || (pl.rect[3] - ah).abs() > 2.0) {
        pl.offload.set_visible(false);
        return;
    }
    // Where YouTube's player draws the video: the frame fitted into the player, centred
    // (the embedded player fills the view). The page's own rectangle says only whether the
    // video is shown: read inside the player's frame, it lagged a resize (full screen kept
    // 1812x1019 of 2560x1440 on the Plus, the rest black).
    let [x, y, w, h] = match (pl.size, pl.rect) {
        ((fw, fh), [_, _, rw, rh]) if fw > 0 && fh > 0 && rw > 0.0 && rh > 0.0 && aw > 0.0 && ah > 0.0 => {
            let s = (aw / fw as f64).min(ah / fh as f64);
            let (w, h) = (fw as f64 * s, fh as f64 * s);
            [((aw - w) / 2.0).floor(), ((ah - h) / 2.0).floor(), w.floor(), h.floor()]
        }
        _ => pl.rect,
    };
    // Inside the holder: the video is never clipped (a clipped subsurface is not offloaded).
    let (x, y) = (x.round().max(0.0), y.round().max(0.0));
    let w = if aw > 0.0 { w.round().min(aw - x) } else { w.round() };
    let h = if ah > 0.0 { h.round().min(ah - y) } else { h.round() };
    if w < 2.0 || h < 2.0 || pl.active == 0 || pl.suspended {
        pl.offload.set_visible(false);
        return;
    }
    // Filled and inset on all four sides: an overlay child gets its natural size otherwise,
    // and the picture's is the frame's (1280x720), larger than the mini player's box (measured
    // on the Plus: a 1280x720 crop in a 413x216 holder).
    pl.offload.set_margin_start(x as i32);
    pl.offload.set_margin_top(y as i32);
    if aw > 0.0 && ah > 0.0 {
        pl.offload.set_halign(gtk::Align::Fill);
        pl.offload.set_valign(gtk::Align::Fill);
        pl.offload.set_margin_end((aw - x - w).max(0.0) as i32);
        pl.offload.set_margin_bottom((ah - y - h).max(0.0) as i32);
        pl.offload.set_size_request(-1, -1);
    } else {
        pl.offload.set_size_request(w as i32, h as i32);
    }
    pl.offload.set_visible(true);
}

/// The layout is about to change (full screen): the video is taken off its subsurface until
/// the new size has settled. A subsurface that is resized while GTK lays the window out again
/// gets clipped and re-attached with a viewport source outside its buffer, and Weston ends the
/// client for that (measured on the Plus: wp_viewport error 2 on the fourth switch).
pub fn suspend(ms: u64) {
    PLANE.with(|p| {
        if let Some(pl) = p.borrow_mut().as_mut() {
            pl.suspended = true;
            place(pl);
        }
    });
    glib::timeout_add_local_once(std::time::Duration::from_millis(ms), || {
        PLANE.with(|p| {
            if let Some(pl) = p.borrow_mut().as_mut() {
                pl.suspended = false;
                place(pl);
            }
        });
    });
}

/// Where the video is, in the view's logical pixels (from the page's <video> box).
pub fn set_rect(r: [f64; 4]) {
    PLANE.with(|p| {
        if let Some(pl) = p.borrow_mut().as_mut() {
            if pl.rect != r {
                pl.rect = r;
                place(pl);
                super::log_line(serde_json::json!({"event": "plane-rect", "rect": r}));
            }
        }
    });
}

/// The frame's modifier as the compositor takes it. MPP frames are linear; YUTUBE_PLANE_MODIFIER
/// (hex) overrides it for acceptance runs.
fn modifier(m: u64) -> u64 {
    std::env::var("YUTUBE_PLANE_MODIFIER")
        .ok()
        .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
        .unwrap_or(m)
}

/// A frame the window holds: its descriptor and the sink to tell when it is done with it.
/// Given back once, whoever asks first; later asks do nothing.
#[derive(Clone)]
struct Held(Arc<std::sync::Mutex<Option<(OwnedFd, Arc<OwnedFd>, u64)>>>);

impl Held {
    fn new(fd: OwnedFd, sock: Arc<OwnedFd>, id: u64) -> Self {
        Held(Arc::new(std::sync::Mutex::new(Some((fd, sock, id)))))
    }
    fn give_back(&self) {
        let taken = self.0.lock().map(|mut g| g.take()).unwrap_or(None);
        if let Some((fd, sock, id)) = taken {
            drop(fd);
            release(&sock, id);
        }
    }
}

/// Which sink the plane shows. Every sink (one per video WebKit plays) is its own connection,
/// numbered in the order they connect; the newest connection takes the plane, an older one
/// gets it back only once the plane is free again (the newer sink said "clear" or went away).
/// Without this, two sinks sending at once (an ad and the film, or a video that had not yet
/// stopped when the next one started) took the plane from each other on every frame.
fn takes_plane(active: u64, conn: u64) -> bool {
    active == 0 || conn >= active
}

fn release(sock: &Arc<OwnedFd>, id: u64) {
    let b = id.to_ne_bytes();
    unsafe {
        libc::send(
            sock.as_raw_fd(),
            b.as_ptr() as *const libc::c_void,
            b.len(),
            libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
        );
    }
}

fn on_msg(conn: u64, sock: Arc<OwnedFd>, m: Msg, fd: Option<OwnedFd>) {
    PLANE.with(|p| {
        let mut g = p.borrow_mut();
        let Some(pl) = g.as_mut() else {
            if m.kind == 1 {
                release(&sock, m.id);
            }
            return;
        };
        match m.kind {
            1 => {
                pl.received += 1;
                let Some(fd) = fd else {
                    release(&sock, m.id);
                    return;
                };
                if !takes_plane(pl.active, conn) {
                    // A frame of an earlier video while a later one plays: never shown, given back now.
                    drop(fd);
                    release(&sock, m.id);
                    pl.stale += 1;
                    if pl.stale == 1 || pl.stale % 300 == 0 {
                        super::log_line(serde_json::json!({"event": "plane-stale", "conn": conn,
                            "active": pl.active, "stale": pl.stale}));
                    }
                    return;
                }
                if pl.size != (m.width, m.height) {
                    pl.size = (m.width, m.height);
                    place(pl);
                }
                if pl.active != conn {
                    pl.active = conn;
                    place(pl);
                    super::log_line(serde_json::json!({"event": "plane-source", "conn": conn,
                        "w": m.width, "h": m.height, "fourcc": format!("{:08x}", m.fourcc)}));
                }
                let display = pl.picture.display();
                let raw: RawFd = fd.as_raw_fd();
                let mut b = gdk::DmabufTextureBuilder::new()
                    .set_display(&display)
                    .set_width(m.width)
                    .set_height(m.height)
                    .set_fourcc(m.fourcc)
                    .set_modifier(modifier(m.modifier))
                    .set_premultiplied(true)
                    .set_n_planes(m.n_planes.min(3));
                for i in 0..m.n_planes.min(3) {
                    b = unsafe { b.set_fd(i, raw) }
                        .set_stride(i, m.stride[i as usize])
                        .set_offset(i, m.offset[i as usize]);
                }
                // The frame goes back to the sink exactly once: from the texture's release function when
                // the texture was built, from here when it was not. GTK 4.18 sets the destroy notify
                // only once the texture exists (gdkdmabuftexture.c, gdk_dmabuf_texture_new_from_builder)
                // and gdk4-rs leaks the closure on an error, so without this a failed import kept the
                // MPP buffer and its descriptor for good and the sink stalled at YTP_MAX_HELD.
                let hold = Held::new(fd, sock.clone(), m.id);
                let h2 = hold.clone();
                let r = unsafe { b.build_with_release_func(move || h2.give_back()) };
                match r {
                    Ok(t) => {
                        pl.picture.set_paintable(Some(&t));
                        pl.frames += 1;
                        if pl.shown_at.is_none() {
                            pl.shown_at = Some(std::time::Instant::now());
                            super::log_line(serde_json::json!({"event": "plane-first-frame",
                                "rect": pl.rect, "stride": m.stride, "offset": m.offset}));
                        }
                    }
                    Err(e) => {
                        hold.give_back();
                        pl.failed += 1;
                        if pl.failed == 1 || pl.failed % 300 == 0 {
                            super::log_line(serde_json::json!({"event": "plane-texture-error",
                                "error": e.to_string(), "failed": pl.failed}));
                        }
                    }
                }
            }
            2 => {}
            _ => {
                if pl.active == conn {
                    pl.picture.set_paintable(gdk::Paintable::NONE);
                    pl.offload.set_visible(false);
                    pl.active = 0;
                    super::log_line(serde_json::json!({"event": "plane-clear", "conn": conn,
                        "frames": pl.frames}));
                }
            }
        }
    });
}

fn reader(conn: u64, sock: Arc<OwnedFd>) {
    let ctx = glib::MainContext::default();
    loop {
        let mut m = Msg::default();
        let mut cbuf = [0u8; 64];
        let mut iov = libc::iovec {
            iov_base: &mut m as *mut Msg as *mut libc::c_void,
            iov_len: std::mem::size_of::<Msg>(),
        };
        let mut h: libc::msghdr = unsafe { std::mem::zeroed() };
        h.msg_iov = &mut iov;
        h.msg_iovlen = 1;
        h.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
        h.msg_controllen = cbuf.len() as _;
        let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut h, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        let mut fd = None;
        if n > 0 {
            unsafe {
                let mut c = libc::CMSG_FIRSTHDR(&h);
                while !c.is_null() {
                    if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                        let p = libc::CMSG_DATA(c) as *const RawFd;
                        fd = Some(OwnedFd::from_raw_fd(std::ptr::read_unaligned(p)));
                    }
                    c = libc::CMSG_NXTHDR(&h, c);
                }
            }
        }
        if n <= 0 {
            let s = sock.clone();
            ctx.invoke(move || on_msg(conn, s, Msg { kind: 3, ..Default::default() }, None));
            return;
        }
        if n as usize != std::mem::size_of::<Msg>() || m.magic != MAGIC {
            continue;
        }
        let s = sock.clone();
        ctx.invoke(move || on_msg(conn, s, m, fd));
    }
}

/// Listen for the web process's video sink. Called once at start.
pub fn start() {
    let Some(path) = socket_path() else { return };
    let p = std::path::Path::new(&path);
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::remove_file(p);
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        super::log_line(serde_json::json!({"event": "plane-listen", "ok": false, "why": "socket"}));
        return;
    }
    let lfd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    a.sun_family = libc::AF_UNIX as _;
    let bytes = path.as_bytes();
    if bytes.len() >= a.sun_path.len() {
        return;
    }
    for (i, c) in bytes.iter().enumerate() {
        a.sun_path[i] = *c as _;
    }
    let ok = unsafe {
        libc::bind(
            lfd.as_raw_fd(),
            &a as *const libc::sockaddr_un as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_un>() as _,
        ) == 0
            && libc::listen(lfd.as_raw_fd(), 8) == 0
    };
    super::log_line(serde_json::json!({"event": "plane-listen", "ok": ok, "path": path}));
    if !ok {
        return;
    }
    std::thread::spawn(move || {
        let mut n = 0u64;
        loop {
            let c = unsafe {
                libc::accept4(lfd.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC)
            };
            if c < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            n += 1;
            let sock = Arc::new(unsafe { OwnedFd::from_raw_fd(c) });
            let conn = n;
            std::thread::spawn(move || reader(conn, sock));
        }
    });
}

/// Textures put on the plane so far (one per video frame the window imported).
pub fn frames() -> u64 {
    PLANE.with(|p| p.borrow().as_ref().map(|pl| pl.frames).unwrap_or(0))
}

/// For the 5 s diagnostics line.
pub fn stats() -> Option<serde_json::Value> {
    PLANE.with(|p| {
        p.borrow().as_ref().map(|pl| {
            serde_json::json!({"frames": pl.frames, "failed": pl.failed, "stale": pl.stale,
                "received": pl.received, "rect": pl.rect,
                "active": pl.active, "visible": pl.offload.is_visible()})
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (Arc<OwnedFd>, OwnedFd) {
        let mut sv = [0; 2];
        assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0, sv.as_mut_ptr()) }, 0);
        unsafe { (Arc::new(OwnedFd::from_raw_fd(sv[0])), OwnedFd::from_raw_fd(sv[1])) }
    }

    fn received(peer: &OwnedFd) -> Vec<u64> {
        let mut ids = vec![];
        loop {
            let mut b = [0u8; 8];
            let n = unsafe {
                libc::recv(peer.as_raw_fd(), b.as_mut_ptr() as *mut libc::c_void, 8, libc::MSG_DONTWAIT)
            };
            if n != 8 {
                return ids;
            }
            ids.push(u64::from_ne_bytes(b));
        }
    }

    fn frame_fd() -> OwnedFd {
        OwnedFd::from(std::fs::File::open("/dev/null").unwrap())
    }

    /// A texture that was built: its release gives the frame back, once.
    #[test]
    fn released_once_by_the_texture() {
        let (sock, peer) = pair();
        let h = Held::new(frame_fd(), sock, 7);
        let release_func = h.clone();
        release_func.give_back();
        h.give_back();
        assert_eq!(received(&peer), vec![7]);
    }

    /// A failed import: GTK never calls the release function, the error path gives it back.
    #[test]
    fn released_by_the_error_path_when_gtk_never_calls() {
        let (sock, peer) = pair();
        // The frame is the write end of a pipe: once its last owner closes
        // it, the read end sees end-of-file. (A descriptor number can be
        // reused at once by a parallel test; end-of-file cannot be faked.)
        let mut ends = [0; 2];
        assert_eq!(
            unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) },
            0
        );
        let (rd, wr) = unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
        let h = Held::new(wr, sock, 9);
        let _never_called = h.clone();
        h.give_back();
        assert_eq!(received(&peer), vec![9]);
        // The descriptor is closed with it.
        let mut b = [0u8; 1];
        let n = unsafe { libc::read(rd.as_raw_fd(), b.as_mut_ptr() as *mut libc::c_void, 1) };
        assert_eq!(n, 0);
    }
}

#[cfg(test)]
mod generation_tests {
    use super::takes_plane;

    #[test]
    fn a_free_plane_takes_any_sink() {
        assert!(takes_plane(0, 1));
        assert!(takes_plane(0, 5));
    }

    #[test]
    fn the_newest_sink_keeps_the_plane() {
        assert!(takes_plane(2, 2));
        assert!(takes_plane(2, 3));
        assert!(!takes_plane(3, 2), "a frame of an earlier video must not reach the plane");
    }
}
