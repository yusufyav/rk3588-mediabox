//! mediaboxmbv1sink in a pipeline, against a stand-in for the interface
//! that reads MBV1 as mediabox-tv does and releases frames as a panel
//! scanning them out would: frame N when frame N+2 has arrived, all of them
//! on STOP.

use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gst::prelude::*;
use gst_allocators::prelude::*;
use mediabox_mbv1::transport::{self, Received};
use mediabox_mbv1::wire::{self, FrameDescriptor, HdrStatic, Message, TIMED};

const W: u32 = 64;
const H: u32 = 32;
const PERIOD: u64 = 1_000_000_000 / 60;

fn init() {
    gst::init().unwrap();
    let _ = gstmediaboxmbv1::register(None);
}

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    Frame(FrameDescriptor, usize),
    Hdr(HdrStatic),
    Stop,
    NoPicture,
    Subtitle,
    Closed,
}

/// The interface: one player at a time, as mediabox-tv.
struct Interface {
    path: PathBuf,
    seen: Arc<Mutex<Vec<Seen>>>,
    run: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Interface {
    fn start(name: &str, release: bool) -> Self {
        let path = std::env::temp_dir().join(format!("mbv1sink-{}-{name}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Self::start_at(path, release)
    }

    fn start_at(path: PathBuf, release: bool) -> Self {
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let run = Arc::new(AtomicBool::new(true));
        let (theirs, running) = (Arc::clone(&seen), Arc::clone(&run));
        let thread = std::thread::spawn(move || {
            while running.load(Ordering::SeqCst) {
                let Ok((client, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                };
                client.set_nonblocking(true).unwrap();
                let mut shown: Vec<u64> = Vec::new();
                loop {
                    if !running.load(Ordering::SeqCst) {
                        return;
                    }
                    let mut bytes = [0u8; TIMED];
                    match transport::recv(client.as_fd(), &mut bytes).unwrap() {
                        Received::Nothing => std::thread::sleep(Duration::from_millis(1)),
                        Received::Closed => {
                            theirs.lock().unwrap().push(Seen::Closed);
                            break;
                        }
                        Received::Message(len, fds) => {
                            let message = wire::decode(&bytes[..len], fds.len()).unwrap();
                            let seen = match message {
                                Message::Frame(frame) => {
                                    shown.push(frame.id);
                                    // Two on the panel: the one before goes back.
                                    if release && shown.len() > 2 {
                                        let id = shown.remove(0);
                                        transport::send_reply(client.as_fd(), &wire::release(id)).unwrap();
                                    }
                                    Seen::Frame(frame, fds.len())
                                }
                                Message::Stop => {
                                    if release {
                                        for id in shown.drain(..) {
                                            transport::send_reply(client.as_fd(), &wire::release(id)).unwrap();
                                        }
                                    }
                                    Seen::Stop
                                }
                                Message::Hdr(hdr) => Seen::Hdr(hdr),
                                Message::NoPicture => Seen::NoPicture,
                                Message::Subtitle(_) => Seen::Subtitle,
                            };
                            theirs.lock().unwrap().push(seen);
                        }
                    }
                }
            }
        });
        Self { path, seen, run, thread: Some(thread) }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn frames(&self) -> Vec<FrameDescriptor> {
        self.seen().into_iter().filter_map(|seen| if let Seen::Frame(frame, _) = seen { Some(frame) } else { None }).collect()
    }

    fn wait_for(&self, what: impl Fn(&[Seen]) -> bool) {
        let until = Instant::now() + Duration::from_secs(5);
        while !what(&self.seen()) {
            assert!(Instant::now() < until, "never: {:?}", self.seen());
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn shut(mut self) -> PathBuf {
        self.run.store(false, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
        let _ = std::fs::remove_file(&self.path);
        self.path.clone()
    }
}

fn memfd(size: usize) -> OwnedFd {
    // SAFETY: a NUL-terminated name; checked and owned.
    let fd = unsafe { libc::memfd_create(c"frame".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0);
    // SAFETY: just created.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: a valid descriptor.
    assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), size as i64) }, 0);
    fd
}

/// An NV12 frame in a dma-buf, as MPP hands it over: one memory, a meta.
fn dmabuf_frame(n: u64) -> gst::Buffer {
    let allocator = gst_allocators::DmaBufAllocator::new();
    let size = (W * H * 3 / 2) as usize;
    // SAFETY: the allocator takes ownership of the descriptor.
    let memory = unsafe { allocator.alloc_dmabuf(memfd(size), size) }.unwrap();
    let mut buffer = gst::Buffer::new();
    {
        let buffer = buffer.get_mut().unwrap();
        buffer.append_memory(memory);
        buffer.set_pts(gst::ClockTime::from_nseconds(n * PERIOD));
        buffer.set_duration(gst::ClockTime::from_nseconds(PERIOD));
        gst_video::VideoMeta::add_full(
            buffer,
            gst_video::VideoFrameFlags::empty(),
            gst_video::VideoFormat::Nv12,
            W,
            H,
            &[0, (W * H) as usize],
            &[W as i32, W as i32],
        )
        .unwrap();
    }
    buffer
}

fn system_frame(n: u64) -> gst::Buffer {
    let mut buffer = gst::Buffer::with_size((W * H * 3 / 2) as usize).unwrap();
    buffer.get_mut().unwrap().set_pts(gst::ClockTime::from_nseconds(n * PERIOD));
    buffer
}

struct Pipeline {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    sink: gst::Element,
}

fn pipeline(socket: &std::path::Path, colorimetry: &str, sync: bool) -> Pipeline {
    let pipeline = gst::Pipeline::new();
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "NV12")
        .field("width", W as i32)
        .field("height", H as i32)
        .field("framerate", gst::Fraction::new(60, 1))
        .field("colorimetry", colorimetry)
        .build();
    let src = gst_app::AppSrc::builder().caps(&caps).format(gst::Format::Time).build();
    let sink = gst::ElementFactory::make("mediaboxmbv1sink")
        .property("socket", socket.to_str().unwrap())
        .property("sync", sync)
        .build()
        .unwrap();
    pipeline.add_many([src.upcast_ref(), &sink]).unwrap();
    src.link(&sink).unwrap();
    Pipeline { pipeline, src, sink }
}

impl Pipeline {
    fn push(&self, buffers: impl IntoIterator<Item = gst::Buffer>) {
        for buffer in buffers {
            self.src.push_buffer(buffer).unwrap();
        }
    }

    /// Run to EOS; the messages on the bus by type.
    fn finish(&self) -> Vec<gst::Message> {
        self.src.end_of_stream().unwrap();
        let bus = self.pipeline.bus().unwrap();
        let mut messages = Vec::new();
        loop {
            let message = bus.timed_pop(gst::ClockTime::from_seconds(10)).expect("no EOS in 10 s");
            let end = matches!(message.view(), gst::MessageView::Eos(_) | gst::MessageView::Error(_));
            messages.push(message);
            if end {
                return messages;
            }
        }
    }

    fn base_stats(&self) -> (u64, u64) {
        let stats = self.sink.property::<gst::Structure>("stats");
        (stats.get::<u64>("rendered").unwrap(), stats.get::<u64>("dropped").unwrap())
    }

    fn mbv1(&self, field: &str) -> u64 {
        self.sink.property::<gst::Structure>("mbv1-stats").get::<u64>(field).unwrap()
    }
}

fn errors(messages: &[gst::Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|m| if let gst::MessageView::Error(e) = m.view() { Some(e.error().to_string()) } else { None })
        .collect()
}

fn warnings(messages: &[gst::Message]) -> usize {
    messages.iter().filter(|m| matches!(m.view(), gst::MessageView::Warning(_))).count()
}

#[test]
fn frames_go_on_the_plane_timed_a_period_apart_and_all_come_back() {
    init();
    let interface = Interface::start("timed", true);
    let p = pipeline(&interface.path, "bt709", true);
    p.pipeline.set_state(gst::State::Playing).unwrap();
    p.push((0..30).map(dmabuf_frame));
    let messages = p.finish();
    assert!(errors(&messages).is_empty(), "{:?}", errors(&messages));
    let (rendered, dropped) = p.base_stats();
    p.pipeline.set_state(gst::State::Null).unwrap();
    interface.wait_for(|seen| seen.contains(&Seen::Closed));

    let seen = interface.seen();
    // The curve first, once; the frames; STOP; the end of the connection.
    assert!(matches!(seen[0], Seen::Hdr(HdrStatic { eotf: 0, .. })));
    assert_eq!(seen.iter().filter(|s| matches!(s, Seen::Hdr(_))).count(), 1);
    assert_eq!(&seen[seen.len() - 2..], &[Seen::Stop, Seen::Closed]);
    assert_eq!(seen.iter().filter(|s| **s == Seen::Stop).count(), 1, "one STOP");

    let frames = interface.frames();
    // The pre-roll frame is shown at pre-roll (no clock yet: FRAME, now)
    // and again when playing (FRAME_TIMED): GstVideoSink's show-preroll-frame.
    assert_eq!(frames.len(), 31);
    assert_eq!(frames[0].due_ns, None);
    let timed: Vec<&FrameDescriptor> = frames[1..].iter().collect();
    assert!(timed.iter().all(|f| f.due_ns.is_some()));
    for pair in timed.windows(2) {
        let step = pair[1].due_ns.unwrap() as i64 - pair[0].due_ns.unwrap() as i64;
        assert!((step - PERIOD as i64).abs() < 50_000, "step {step}");
    }
    let ids: Vec<u64> = frames.iter().map(|f| f.id).collect();
    assert!(ids.windows(2).all(|w| w[1] == w[0] + 1));
    let first = frames[1];
    assert_eq!((first.width, first.height, first.planes), (W, H, 2));
    assert_eq!((first.pitches[0], first.pitches[1], first.offsets[1]), (W, W, W * H));
    assert_eq!((first.colour.encoding, first.colour.full_range), (1, false));
    assert_eq!(first.fourcc, u32::from_le_bytes(*b"NV12"));
    assert_eq!((rendered, dropped), (30, 0));
    interface.shut();
}

#[test]
fn the_four_colour_cases_reach_the_wire() {
    init();
    for (colorimetry, encoding, full) in [("2:4:0:0", 0, false), ("1:4:0:0", 0, true), ("bt709", 1, false), ("1:3:5:1", 1, true)] {
        let interface = Interface::start(&format!("colour{encoding}{full}"), true);
        let p = pipeline(&interface.path, colorimetry, false);
        p.pipeline.set_state(gst::State::Playing).unwrap();
        p.push((0..3).map(dmabuf_frame));
        p.finish();
        p.pipeline.set_state(gst::State::Null).unwrap();
        let frames = interface.frames();
        assert!(!frames.is_empty());
        for frame in frames {
            assert_eq!((frame.colour.encoding, frame.colour.full_range), (encoding, full), "{colorimetry}");
            assert_eq!(frame.due_ns, None, "sync=false: no due time");
        }
        interface.shut();
    }
}

#[test]
fn frames_not_in_dma_buf_are_dropped_said_once_and_pre_roll_still_completes() {
    // Phase 02: a dropped pre-roll frame ended the state change.
    init();
    let interface = Interface::start("sysmem", true);
    let p = pipeline(&interface.path, "bt709", true);
    p.pipeline.set_state(gst::State::Playing).unwrap();
    p.push((0..20).map(system_frame));
    let messages = p.finish();
    assert!(errors(&messages).is_empty(), "{:?}", errors(&messages));
    assert_eq!(warnings(&messages), 1);
    let (rendered, dropped) = p.base_stats();
    assert_eq!((rendered, dropped), (0, 20), "dropped, never reported rendered");
    assert_eq!(p.mbv1("not-dmabuf"), 21); // the pre-roll frame twice
    p.pipeline.set_state(gst::State::Null).unwrap();
    assert!(interface.frames().is_empty());
    interface.shut();
}

#[test]
fn with_every_buffer_out_new_frames_are_dropped_and_counted() {
    init();
    // An interface that never releases: six with it, the rest dropped.
    let interface = Interface::start("full", false);
    let p = pipeline(&interface.path, "bt709", false);
    p.pipeline.set_state(gst::State::Playing).unwrap();
    p.push((0..20).map(dmabuf_frame));
    let messages = p.finish();
    assert!(errors(&messages).is_empty());
    assert_eq!(interface.frames().len(), 6);
    assert_eq!(p.mbv1("sent"), 6);
    assert_eq!(p.mbv1("dropped-full"), 15);
    let (rendered, dropped) = p.base_stats();
    assert_eq!((rendered, dropped), (5, 15));
    p.pipeline.set_state(gst::State::Null).unwrap();
    interface.shut();
}

#[test]
fn no_interface_at_start_is_an_error_not_a_silent_black_screen() {
    init();
    let path = std::env::temp_dir().join(format!("mbv1sink-{}-nobody.sock", std::process::id()));
    let p = pipeline(&path, "bt709", true);
    assert!(p.pipeline.set_state(gst::State::Playing).is_err());
    let bus = p.pipeline.bus().unwrap();
    let error = bus.timed_pop_filtered(gst::ClockTime::from_seconds(2), &[gst::MessageType::Error]).unwrap();
    let gst::MessageView::Error(error) = error.view() else { unreachable!() };
    assert!(error.error().to_string().contains("MediaBox arayüzüne bağlanılamadı"), "{}", error.error());
    p.pipeline.set_state(gst::State::Null).unwrap();
}

#[test]
fn the_interface_going_and_coming_back_is_reconnected() {
    init();
    let interface = Interface::start("reconnect", true);
    let p = pipeline(&interface.path, "bt709", false);
    p.pipeline.set_state(gst::State::Playing).unwrap();
    p.push((0..5).map(dmabuf_frame));
    interface.wait_for(|seen| seen.iter().filter(|s| matches!(s, Seen::Frame(..))).count() >= 5);
    let path = interface.shut();
    // Frames while the interface is away: dropped, not an error.
    for n in 5..10 {
        p.push([dmabuf_frame(n)]);
        std::thread::sleep(Duration::from_millis(30));
    }
    let interface = Interface::start_at(path, true);
    std::thread::sleep(Duration::from_millis(600));
    for n in 10..20 {
        p.push([dmabuf_frame(n)]);
        std::thread::sleep(Duration::from_millis(5));
    }
    let messages = p.finish();
    assert!(errors(&messages).is_empty(), "{:?}", errors(&messages));
    assert!(warnings(&messages) >= 1, "the loss is said");
    assert_eq!(p.mbv1("reconnects"), 1);
    assert_eq!(p.mbv1("lost"), 1);
    // The new connection's frames start again from id 1, its first HDR first.
    let seen = interface.seen();
    assert!(matches!(seen[0], Seen::Hdr(_)));
    let frames = interface.frames();
    assert_eq!(frames.first().map(|f| f.id), Some(1));
    assert_eq!(frames.len(), 10);
    p.pipeline.set_state(gst::State::Null).unwrap();
    interface.shut();
}

#[test]
fn eos_leaves_the_last_frame_up_and_only_the_stop_takes_it_off() {
    init();
    let interface = Interface::start("eos", true);
    let p = pipeline(&interface.path, "bt709", false);
    p.pipeline.set_state(gst::State::Playing).unwrap();
    p.push((0..4).map(dmabuf_frame));
    p.finish();
    std::thread::sleep(Duration::from_millis(50));
    assert!(!interface.seen().contains(&Seen::Stop), "EOS is not a STOP");
    p.pipeline.set_state(gst::State::Null).unwrap();
    interface.wait_for(|seen| seen.contains(&Seen::Stop));
    interface.shut();
}

#[test]
fn a_pipeline_run_again_on_the_same_interface_is_a_new_session_each_time() {
    init();
    let interface = Interface::start("again", true);
    for _ in 0..3 {
        let p = pipeline(&interface.path, "bt709", false);
        p.pipeline.set_state(gst::State::Playing).unwrap();
        p.push((0..5).map(dmabuf_frame));
        p.finish();
        p.pipeline.set_state(gst::State::Null).unwrap();
    }
    interface.wait_for(|seen| seen.iter().filter(|s| **s == Seen::Closed).count() == 3);
    let seen = interface.seen();
    assert_eq!(seen.iter().filter(|s| **s == Seen::Stop).count(), 3);
    interface.shut();
}

#[test]
fn a_seek_takes_the_frames_before_it_off_and_only_frames_after_it_follow() {
    init();
    let interface = Interface::start("seek", true);
    let pipeline = gst::Pipeline::new();
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "NV12")
        .field("width", W as i32)
        .field("height", H as i32)
        .field("framerate", gst::Fraction::new(60, 1))
        .field("colorimetry", "bt709")
        .build();
    // A seekable source: the seek reaches it as seek-data, after the flush.
    let seeked = Arc::new(AtomicBool::new(false));
    let told = Arc::clone(&seeked);
    let src = gst_app::AppSrc::builder()
        .caps(&caps)
        .format(gst::Format::Time)
        .stream_type(gst_app::AppStreamType::Seekable)
        .callbacks(gst_app::AppSrcCallbacks::builder().seek_data(move |_, _| {
            told.store(true, Ordering::SeqCst);
            true
        }).build())
        .build();
    let sink = gst::ElementFactory::make("mediaboxmbv1sink")
        .property("socket", interface.path.to_str().unwrap())
        .property("sync", false)
        .build()
        .unwrap();
    pipeline.add_many([src.upcast_ref(), &sink]).unwrap();
    src.link(&sink).unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    for n in 0..5 {
        src.push_buffer(dmabuf_frame(n)).unwrap();
    }
    interface.wait_for(|seen| seen.iter().filter(|s| matches!(s, Seen::Frame(..))).count() >= 5);
    let before = interface.frames().len();

    pipeline.seek_simple(gst::SeekFlags::FLUSH, gst::ClockTime::from_seconds(30)).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while !seeked.load(Ordering::SeqCst) {
        assert!(Instant::now() < until, "the seek never reached the source");
        std::thread::sleep(Duration::from_millis(2));
    }
    for n in 1800..1805 {
        src.push_buffer(dmabuf_frame(n)).unwrap();
    }
    interface.wait_for(|seen| seen.iter().filter(|s| matches!(s, Seen::Frame(..))).count() >= before + 5);

    let seen = interface.seen();
    let stop = seen.iter().position(|s| *s == Seen::Stop).expect("the seek said STOP");
    let frames_before_stop = seen[..stop].iter().filter(|s| matches!(s, Seen::Frame(..))).count();
    let after: Vec<&Seen> = seen[stop + 1..].iter().collect();
    // Every frame sent before the seek came before its STOP; after it, the
    // curve again (the interface forgot it with the STOP) and the new frames.
    assert_eq!(frames_before_stop, before);
    assert!(matches!(after[0], Seen::Hdr(_)), "{after:?}");
    assert!(after.iter().filter(|s| matches!(s, Seen::Frame(..))).count() >= 5);
    assert_eq!(sink.property::<gst::Structure>("mbv1-stats").get::<u64>("flushes").unwrap(), 1);
    pipeline.set_state(gst::State::Null).unwrap();
    interface.shut();
}
