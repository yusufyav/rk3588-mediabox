//! The element: a GstVideoSink whose `show_frame` hands the frame's
//! dma-bufs to the interface (mediabox_mbv1::Session) and keeps the
//! GstBuffer -- and with it the decoder's buffer, out of its pool -- until
//! the interface releases it.
//!
//! Timing is GStreamer's own: the base sink waits on the pipeline clock and
//! hands each buffer over `render-delay` before it is due (34 ms by default,
//! two refreshes at 60 Hz, as mediabox-live sends its frames); the frame
//! goes as FRAME_TIMED with its due time on CLOCK_MONOTONIC (crate::clock),
//! and the interface puts it up at that vblank. Late buffers are dropped by
//! the base sink's QoS (max-lateness, 20 ms for a video sink) before they get
//! here. With `sync=false` there is no due time and frames go as FRAME, up
//! at the next vblank.
//!
//! A frame not sent (all buffers out, not dma-buf, the interface away) is
//! returned as GST_BASE_SINK_FLOW_DROPPED (GST_FLOW_CUSTOM_SUCCESS), which
//! the base sink counts as dropped and reports in QoS -- never as rendered.
//! During pre-roll the same return would end the state change
//! (gst_base_sink_do_preroll treats anything but OK as failure); the class's
//! preroll is wrapped to take it as OK there (`preroll`, below).

use std::io::Write;
use std::os::fd::BorrowedFd;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;
use gst_base::prelude::*;
use gst_base::subclass::prelude::*;
use gst_video::subclass::prelude::*;
use mediabox_mbv1::wire::{FrameDescriptor, HdrStatic};
use mediabox_mbv1::{Generation, ScanoutProof, Session, SessionConfig, Submit};

use crate::describe::{self, Described, NotScanout};

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new("mediaboxmbv1sink", gst::DebugColorFlags::empty(), Some("MediaBox video plane over MBV1"))
});

/// GST_BASE_SINK_FLOW_DROPPED (gstbasesink.h): not rendered, counted as
/// dropped. gstreamer-base-rs has the constant for the transform and the
/// parser, not for the sink.
const DROPPED: gst::FlowSuccess = gst::FlowSuccess::CustomSuccess;

/// Two refreshes at 60 Hz: how far ahead of its due time a frame is sent.
const DEFAULT_RENDER_DELAY: gst::ClockTime = gst::ClockTime::from_mseconds(34);
/// How often a lost interface is tried again.
const RECONNECT_EVERY: Duration = Duration::from_millis(500);

#[derive(Default, Clone, Copy, Debug)]
struct Counters {
    received: u64,
    sent: u64,
    not_dmabuf: u64,
    bad_layout: u64,
    dropped_full: u64,
    stale: u64,
    no_interface: u64,
    reconnects: u64,
    lost: u64,
}

struct Trace(std::io::BufWriter<std::fs::File>);

impl Trace {
    fn open() -> Option<Self> {
        let path = std::env::var_os("MEDIABOX_MBV1_TRACE")?;
        std::fs::File::create(path).ok().map(|file| Self(std::io::BufWriter::new(file)))
    }

    /// `<CLOCK_MONOTONIC us> <event> <id> <pts us> <due us>`: S sent, D not
    /// sent (id 0); joined to mediabox-tv's MEDIABOX_TV_FRAME_TRACE by id.
    fn event(&mut self, event: char, id: u64, pts: Option<gst::ClockTime>, due: Option<u64>) {
        let _ = writeln!(
            self.0,
            "{} {event} {id} {} {}",
            crate::clock::monotonic_ns() / 1000,
            pts.map_or(-1, |pts| pts.useconds() as i64),
            due.map_or(-1, |due| (due / 1000) as i64)
        );
    }
}

#[derive(Default)]
struct State {
    session: Option<Arc<Session<gst::Buffer>>>,
    /// One for every session of this run, one after another: frames held
    /// for an interface that went go back when a later one proves the
    /// panel clean, or when this sink stops (CR-17).
    proof: Arc<ScanoutProof>,
    generation: Option<Generation>,
    described: Option<Described>,
    /// What the interface was last told the picture is.
    hdr_sent: Option<HdrStatic>,
    said_not_dmabuf: bool,
    said_full: bool,
    last_try: Option<Instant>,
    /// FLUSH_STARTs seen (seeks).
    flushes: u64,
    counters: Counters,
    trace: Option<Trace>,
}

struct Settings {
    socket: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self { socket: mediabox_mbv1::SOCKET.into() }
    }
}

#[derive(Default)]
pub struct Imp {
    settings: Mutex<Settings>,
    state: Mutex<State>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Imp {
    fn connect(&self, state: &mut State) -> Result<(), std::io::Error> {
        let socket = lock(&self.settings).socket.clone();
        state.last_try = Some(Instant::now());
        let config = SessionConfig { proof: Arc::clone(&state.proof), ..SessionConfig::default() };
        let session = Arc::new(Session::connect(&socket, config)?);
        state.generation = Some(session.begin());
        state.session = Some(session);
        state.hdr_sent = None;
        gst::info!(CAT, imp = self, "connected to {socket}");
        Ok(())
    }

    /// The interface is gone: say so once, drop the session (its frames went
    /// with the interface) and try again on later frames.
    fn lost(&self, state: &mut State, why: &str) {
        if state.session.take().is_some() {
            state.counters.lost += 1;
            gst::element_imp_warning!(self, gst::ResourceError::Write, ("MediaBox arayüzü bağlantısı koptu: {}", why));
        }
        state.generation = None;
    }

    fn timing(&self, pts: Option<gst::ClockTime>) -> Option<u64> {
        let obj = self.obj();
        if !obj.is_sync() {
            return None;
        }
        let pts = pts?;
        let clock = obj.clock()?;
        let base_time = obj.base_time()?;
        let segment = obj.segment();
        let segment = segment.downcast_ref::<gst::format::Time>()?;
        let running_time = segment.to_running_time(pts)?;
        let timing = crate::clock::Timing {
            base_time: base_time.nseconds(),
            running_time: running_time.nseconds(),
            latency: obj.latency().nseconds(),
            ts_offset: obj.ts_offset(),
        };
        let clock_now = clock.time().nseconds();
        crate::clock::due_monotonic(timing, clock_now, crate::clock::monotonic_ns())
    }

    fn stats(&self) -> gst::Structure {
        let state = lock(&self.state);
        let c = state.counters;
        let session = state.session.as_ref().map(|session| session.stats()).unwrap_or_default();
        gst::Structure::builder("mbv1-stats")
            .field("received", c.received)
            .field("sent", c.sent)
            .field("not-dmabuf", c.not_dmabuf)
            .field("bad-layout", c.bad_layout)
            .field("dropped-full", c.dropped_full)
            .field("stale", c.stale)
            .field("no-interface", c.no_interface)
            .field("reconnects", c.reconnects)
            .field("lost", c.lost)
            .field("flushes", state.flushes)
            .field("held", session.held as u64)
            .field("released", session.released)
            .field("unknown-releases", session.unknown_releases)
            .build()
    }

    fn drop_frame(&self, state: &mut State, pts: Option<gst::ClockTime>) -> Result<gst::FlowSuccess, gst::FlowError> {
        if let Some(trace) = state.trace.as_mut() {
            trace.event('D', 0, pts, None);
        }
        Ok(DROPPED)
    }

    fn show(&self, buffer: &gst::Buffer) -> Result<gst::FlowSuccess, gst::FlowError> {
        let mut state = lock(&self.state);
        state.counters.received += 1;
        let pts = buffer.pts();
        let Some(described) = state.described.clone() else {
            gst::element_imp_error!(self, gst::CoreError::Negotiation, ("a buffer before its caps"));
            return Err(gst::FlowError::NotNegotiated);
        };
        let planes = match describe::planes(&described, buffer) {
            Ok(planes) => planes,
            Err(NotScanout::NotDmabuf) => {
                state.counters.not_dmabuf += 1;
                if !std::mem::replace(&mut state.said_not_dmabuf, true) {
                    // Said, not hidden: a frame in system memory cannot go on
                    // the plane without a copy, and this element copies nothing.
                    gst::element_imp_warning!(
                        self,
                        gst::StreamError::Format,
                        ("kare dma-buf değil; video düzlemine kopyasız gidemez, atlanıyor")
                    );
                }
                return self.drop_frame(&mut state, pts);
            }
            Err(NotScanout::Layout(why)) => {
                state.counters.bad_layout += 1;
                gst::warning!(CAT, imp = self, "frame layout: {why}");
                return self.drop_frame(&mut state, pts);
            }
        };

        if state.session.as_ref().is_some_and(|session| session.is_gone()) {
            self.lost(&mut state, "arayüz soketi kapattı");
        }
        if state.session.is_none() {
            if state.last_try.is_some_and(|at| at.elapsed() < RECONNECT_EVERY) {
                state.counters.no_interface += 1;
                return self.drop_frame(&mut state, pts);
            }
            match self.connect(&mut state) {
                Ok(()) => state.counters.reconnects += 1,
                Err(error) => {
                    gst::debug!(CAT, imp = self, "interface still away: {error}");
                    state.counters.no_interface += 1;
                    return self.drop_frame(&mut state, pts);
                }
            }
        }
        let session = Arc::clone(state.session.as_ref().expect("connected above"));
        let generation = state.generation.expect("begun with the session");
        if state.hdr_sent != Some(described.hdr) {
            if let Err(error) = session.send_hdr(&described.hdr) {
                self.lost(&mut state, &error.to_string());
                return self.drop_frame(&mut state, pts);
            }
            state.hdr_sent = Some(described.hdr);
        }
        let due = self.timing(pts);
        let frame = FrameDescriptor {
            fourcc: described.fourcc,
            width: described.width,
            height: described.height,
            pitches: planes.pitches,
            offsets: planes.offsets,
            modifier: described.modifier,
            colour: described.colour,
            display: described.display,
            due_ns: due,
            ..FrameDescriptor::default()
        };
        // SAFETY: the descriptors are the dma-bufs of `buffer`'s memories
        // (describe::planes), and `buffer` -- borrowed by this call, its
        // clone moved into the session -- keeps them open past the send.
        let fds: Vec<BorrowedFd<'_>> =
            planes.fds[..planes.count].iter().map(|fd| unsafe { BorrowedFd::borrow_raw(*fd) }).collect();
        // Not under the state lock: a full interface makes this wait up to
        // two fields for a release, and the stats must stay readable.
        drop(state);
        let result = session.submit(generation, frame, &fds, buffer.clone());
        let mut state = lock(&self.state);
        match result {
            Ok(Submit::Sent(id)) => {
                state.counters.sent += 1;
                if let Some(trace) = state.trace.as_mut() {
                    trace.event('S', id, pts, due);
                }
                if std::mem::replace(&mut state.said_full, false) {
                    gst::info!(CAT, imp = self, "the interface gives frames back again");
                }
                Ok(gst::FlowSuccess::Ok)
            }
            Ok(Submit::Full(_)) => {
                state.counters.dropped_full += 1;
                if !std::mem::replace(&mut state.said_full, true) {
                    gst::warning!(CAT, imp = self, "every frame is with the interface; this one is not shown");
                }
                self.drop_frame(&mut state, pts)
            }
            Ok(Submit::Stale(_)) => {
                state.counters.stale += 1;
                self.drop_frame(&mut state, pts)
            }
            Ok(Submit::Gone(_)) => {
                self.lost(&mut state, "arayüz gitti");
                self.drop_frame(&mut state, pts)
            }
            Err(error) => {
                self.lost(&mut state, &error.to_string());
                self.drop_frame(&mut state, pts)
            }
        }
    }
}

#[glib::object_subclass]
impl ObjectSubclass for Imp {
    const NAME: &'static str = "MediaboxMbv1Sink";
    type Type = MbvSink;
    type ParentType = gst_video::VideoSink;

    fn class_init(klass: &mut Self::Class) {
        // SAFETY: `klass` is this type's class structure, whose first member
        // is GstVideoSinkClass and so GstBaseSinkClass (repr(C) all the way
        // down); its parents' class_init have run, and nothing reads the
        // vfunc table while a class is being initialised.
        unsafe {
            let base = klass as *mut Self::Class as *mut gst_base::ffi::GstBaseSinkClass;
            (*base).preroll = Some(preroll);
        }
    }
}

/// The class's preroll: GstVideoSink's (which shows the pre-roll frame
/// through `show_frame`), with a dropped frame taken as pre-rolled. A frame
/// not shown at pre-roll is still the frame the pipeline pre-rolled on; failing
/// it would fail the state change (Phase 02's finding in gstyutubeplane.c).
unsafe extern "C" fn preroll(sink: *mut gst_base::ffi::GstBaseSink, buffer: *mut gst::ffi::GstBuffer) -> gst::ffi::GstFlowReturn {
    // SAFETY: called by GstBaseSink with a valid sink of this type and a
    // buffer it holds for the call; the parent class is GstVideoSinkClass,
    // registered for as long as this type is.
    unsafe {
        let parent = Imp::type_data().as_ref().parent_class() as *const gst_base::ffi::GstBaseSinkClass;
        let ret = match (*parent).preroll {
            Some(parent_preroll) => parent_preroll(sink, buffer),
            None => gst::ffi::GST_FLOW_OK,
        };
        if ret == gst::ffi::GST_FLOW_CUSTOM_SUCCESS { gst::ffi::GST_FLOW_OK } else { ret }
    }
}

impl ObjectImpl for Imp {
    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecString::builder("socket")
                    .nick("Socket")
                    .blurb("The interface's MBV1 socket")
                    .default_value(Some(mediabox_mbv1::SOCKET))
                    .mutable_ready()
                    .build(),
                glib::ParamSpecBoxed::builder::<gst::Structure>("mbv1-stats")
                    .nick("MBV1 statistics")
                    .blurb("Frames received, sent, released and why any were not sent")
                    .read_only()
                    .build(),
            ]
        });
        PROPERTIES.as_ref()
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        if pspec.name() == "socket" {
            lock(&self.settings).socket = value.get::<Option<String>>().ok().flatten().unwrap_or_else(|| mediabox_mbv1::SOCKET.into());
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        match pspec.name() {
            "socket" => lock(&self.settings).socket.to_value(),
            "mbv1-stats" => self.stats().to_value(),
            other => unreachable!("no property {other}"),
        }
    }

    fn constructed(&self) {
        self.parent_constructed();
        self.obj().set_render_delay(DEFAULT_RENDER_DELAY);
    }
}

impl GstObjectImpl for Imp {}

impl ElementImpl for Imp {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "MediaBox video plane (MBV1)",
                "Sink/Video",
                "Puts dma-buf frames on the MediaBox interface's video plane, timed to its vblank",
                "MediaBox",
            )
        });
        Some(&*METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            // Preferred first: dma-buf by its caps (mppvideodec offers NV12 so),
            // then by DRM fourcc and modifier (GStreamer 1.24's DMA_DRM), then
            // plain raw video whose memory is checked frame by frame.
            let mut caps = gst_video::VideoCapsBuilder::new()
                .features([gst_allocators::CAPS_FEATURE_MEMORY_DMABUF])
                .format_list(describe::FORMATS)
                .build();
            let drm = gst::Caps::builder("video/x-raw")
                .features([gst_allocators::CAPS_FEATURE_MEMORY_DMABUF])
                .field("format", "DMA_DRM")
                .build();
            caps.merge(drm);
            caps.merge(gst_video::VideoCapsBuilder::new().format_list(describe::FORMATS).build());
            vec![gst::PadTemplate::new("sink", gst::PadDirection::Sink, gst::PadPresence::Always, &caps).unwrap()]
        });
        TEMPLATES.as_ref()
    }
}

impl BaseSinkImpl for Imp {
    fn start(&self) -> Result<(), gst::ErrorMessage> {
        let mut state = lock(&self.state);
        *state = State { trace: Trace::open(), ..State::default() };
        self.connect(&mut state).map_err(|error| {
            let socket = lock(&self.settings).socket.clone();
            gst::error_msg!(gst::ResourceError::OpenWrite, ("MediaBox arayüzüne bağlanılamadı ({}): {}", socket, error))
        })
    }

    fn stop(&self) -> Result<(), gst::ErrorMessage> {
        let mut state = lock(&self.state);
        if let Some(session) = state.session.take() {
            // STOP, and up to 500 ms for every frame to come back. What has
            // not come back stays held by the session's release reader until
            // it does or the interface goes (mediabox_mbv1::session, CR-10).
            let left = session.stop();
            let stats = session.stats();
            gst::info!(
                CAT,
                imp = self,
                "stopped: {:?} session {:?}{}",
                state.counters,
                stats,
                if left > 0 { " (frames still on the panel stay held)" } else { "" }
            );
        }
        state.generation = None;
        // Nothing this sink decodes any more can be drawn into frames held
        // for an interface that went: they can go back (CR-17).
        state.proof.abandon();
        if let Some(mut trace) = state.trace.take() {
            let _ = trace.0.flush();
        }
        Ok(())
    }

    /// A seek or a flush: the frames sent for the stream before it must not
    /// be shown after it. FLUSH_START ends the session's generation and takes
    /// the waiting frames off the interface (`Session::interrupt`, no wait --
    /// this is the seeking thread); a frame of the old stream still in
    /// `show_frame` is then refused as stale. FLUSH_STOP opens the next
    /// generation, on the streaming thread, before the first buffer after it.
    fn event(&self, event: gst::Event) -> bool {
        match event.view() {
            gst::EventView::FlushStart(_) => {
                let session = {
                    let mut state = lock(&self.state);
                    state.flushes += 1;
                    // The interface forgets the curve with its STOP.
                    state.hdr_sent = None;
                    if let Some(trace) = state.trace.as_mut() {
                        trace.event('F', 0, None, None);
                    }
                    state.session.clone()
                };
                if let Some(session) = session {
                    session.interrupt();
                }
            }
            gst::EventView::FlushStop(_) => {
                let mut state = lock(&self.state);
                if let Some(session) = state.session.clone() {
                    state.generation = Some(session.begin());
                }
            }
            _ => {}
        }
        self.parent_event(event)
    }

    fn set_caps(&self, caps: &gst::Caps) -> Result<(), gst::LoggableError> {
        let described = describe::describe(caps).map_err(|why| gst::loggable_error!(CAT, "{why}"))?;
        gst::info!(CAT, imp = self, "{caps} -> {described:?}");
        lock(&self.state).described = Some(described);
        Ok(())
    }
}

impl VideoSinkImpl for Imp {
    fn show_frame(&self, buffer: &gst::Buffer) -> Result<gst::FlowSuccess, gst::FlowError> {
        self.show(buffer)
    }
}

glib::wrapper! {
    pub struct MbvSink(ObjectSubclass<Imp>) @extends gst_video::VideoSink, gst_base::BaseSink, gst::Element, gst::Object;
}
