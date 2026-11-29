//! YuTube medya çekirdeği v0: yerel WebM (VP9/AV1 + Opus) dosyasını gerçek bir
//! Wayland yüzeyinde oynatır ve ölçüm kaydı üretir.
//!
//! Hat: filesrc ! matroskademux ! {video: queue ! parse ! decoder [! dönüşüm] ! sink}
//!                              {audio: queue ! opusdec ! audioconvert ! audioresample ! alsasink}
//!
//! Hata politikası:
//! - auto kipinde donanım çözücü yoksa ya da ilk video karesi sink'e varmadan
//!   önce hata (ör. caps müzakeresi) olursa hat yıkılır ve yazılım çözücüyle
//!   baştan kurulur. Bu tek seferlik ve kayıt altındadır.
//! - İlk kare sink'e vardıktan sonra gelen her hata "midstream" sayılır: hat
//!   durdurulur, rapor yazılır, süreç 3 koduyla çıkar. Otomatik kurtarma yoktur.

#![recursion_limit = "256"]

use gst::prelude::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Auto,
    Hw,
    Sw,
}

/// Donanım çözücüden sonra video yolunun nasıl kurulacağı.
#[derive(Clone, Copy, PartialEq, Debug)]
enum HwPath {
    /// nvXdec ! CUDAMemory ! cudadownload ! sistem belleği ! sink (açık GPU->sistem aktarımı)
    Download,
    /// nvXdec ! GLMemory ! glimagesink (CUDA-GL birlikte çalışma, GPU belleğinde kalır)
    Gl,
    /// vulkanXdec ! vulkancolorconvert ! vulkansink (GPU belleğinde kalır)
    Vulkan,
}

/// Sistem belleğindeki karelerin hangi sink'e gideceği (sw ve hw download).
#[derive(Clone, Copy, PartialEq, Debug)]
enum SinkKind {
    /// glimagesink, EGL/Wayland, masaüstü GL: GPU'ya yükleme sink içinde.
    Gl,
    /// waylandsink: KWin shm yalnız RGB biçimleri kabul ettiği için BGRx'e dönüşüm gerekir.
    Wayland,
    /// fakesink: sunum yok (ekransız hedef, salt çözme doğrulaması).
    Fake,
    /// gtk4paintablesink: masaüstü demosunun penceresi içinde (yalnız `desktop` özelliği).
    #[cfg(feature = "desktop")]
    Gtk4,
}

/// Donanım çözücü ailesi. Seçim fabrika + şablon caps ön denetimi, ardından gerçek müzakere.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Backend {
    /// NVIDIA NVDEC (nvcodec): --hw-path gl|download|vulkan
    Nvdec,
    /// Rockchip MPP (gstreamer-rockchip mppvideodec)
    Mpp,
    /// V4L2 stateless (v4l2codecs: v4l2slvp9dec / v4l2slav1dec)
    V4l2Sl,
    /// V4L2 stateful (v4l2vp9dec / v4l2av1dec)
    V4l2,
}

/// Otomatik sıra (araştırma §10.2: MPP/V4L2 -> NVDEC -> yazılım; Vulkan otomatikte yok).
const AUTO_BACKENDS: [Backend; 4] = [Backend::Mpp, Backend::V4l2Sl, Backend::V4l2, Backend::Nvdec];

#[derive(Clone, Copy, PartialEq, Debug)]
enum AudioOut {
    Alsa,
    /// audioconvert ! fakesink: ses aygıtına dokunmaz (paylaşılan hedef)
    Fake,
    /// volume ! alsasink: masaüstü demosu (ses düzeyi/sessiz `vol` öğesinde).
    #[cfg(feature = "desktop")]
    Desktop,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Hw(Backend),
    Sw,
}

impl Kind {
    fn is_hw(&self) -> bool {
        matches!(self, Kind::Hw(_))
    }
    fn label(&self) -> String {
        match self {
            Kind::Hw(b) => format!("hw-{b:?}").to_lowercase(),
            Kind::Sw => "sw".into(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Codec {
    Vp9,
    Av1,
}

#[derive(Clone)]
struct Args {
    input: PathBuf,
    mode: Mode,
    hw_path: HwPath,
    sink: SinkKind,
    out: PathBuf,
    inject_neg_fail: bool,
    error_after: Option<i32>,
    timeout_s: u64,
    audio_device: Option<String>,
    /// alsasink provide-clock (false = kontrol: sistem saati)
    audio_provide_clock: bool,
    /// AV1 yazılım çözücüsü zorlaması (dav1ddec | av1dec); yoksa dav1ddec > av1dec
    sw_av1: Option<String>,
    dav1d_threads: Option<u32>,
    dav1d_max_frame_delay: Option<i64>,
    eos_grace_ms: u64,
    /// pipeline.set_latency (varsayılan 50 ms; 0 = v0 davranışı). Ses sink saati PLAYING sonrası
    /// 22-43 ms boyunca 0'da kalıyor (v0.1, tüm ses saatli koşular); kare 0 bu sürede ses başlamadan commit ediliyordu (v0.1 ölçümü).
    start_latency_ms: u64,
    /// "default" | "explicit" | "platform:rk3588-mpp-av1" (rapora yazılır)
    start_latency_source: &'static str,
    /// Yazılım çözücüden sonra queue (kare sayısı; 0 = yok). Sink'in saat beklemesini çözücü
    /// iş parçacığından ayırır.
    post_dec_queue: Option<u32>,
    post_dec_queue_source: &'static str,
    /// Deneysel: video sink (iç GstBaseSink) ts-offset, ns. Negatif = daha erken teslim.
    video_ts_offset_ns: i64,
    /// Deneysel: iç video sink show-preroll-frame (None = öğe varsayılanı)
    show_preroll: Option<bool>,
    /// None = otomatik (AUTO_BACKENDS sırası)
    hw_backend: Option<Backend>,
    audio: AudioOut,
    /// fakesink sync (true: saat hızında oynatma; false: salt çözme hızı)
    fake_sync: bool,
}

fn usage() -> ! {
    eprintln!(
        "kullanım: yutube-media-v0 --input FILE.webm --out DIR [--mode auto|hw|sw]\n\
         \x20   [--hw-path gl|download|vulkan] [--sink gl|wayland] [--inject-hw-negotiation-failure]\n\
         \x20   [--error-after-frames N] [--timeout-s S] [--audio-device ALSA_DEV]\n\
         \x20   [--audio-provide-clock true|false] [--sw-av1-decoder dav1ddec|av1dec]\n\
         \x20   [--dav1d-threads N] [--dav1d-max-frame-delay N] [--eos-grace-ms MS] [--start-latency-ms MS] [--post-decode-queue N]\n\
         \x20   [--video-ts-offset-ms MS] [--show-preroll-frame true|false]\n\
         \x20   [--hw-backend auto|nvdec|mpp|v4l2sl|v4l2] [--sink gl|wayland|fake]\n\
         \x20   [--audio alsa|fake] [--fake-sync true|false]"
    );
    std::process::exit(64);
}

/// CLI varsayılanları (parse_args ve masaüstü demosu ortak kullanır).
fn default_args() -> Args {
    Args {
        input: PathBuf::new(),
        mode: Mode::Auto,
        hw_path: HwPath::Gl,
        sink: SinkKind::Gl,
        out: PathBuf::new(),
        inject_neg_fail: false,
        error_after: None,
        timeout_s: 40,
        audio_device: None,
        audio_provide_clock: true,
        sw_av1: None,
        dav1d_threads: None,
        dav1d_max_frame_delay: None,
        eos_grace_ms: 300,
        start_latency_ms: 50,
        start_latency_source: "default",
        post_dec_queue: None,
        post_dec_queue_source: "default",
        video_ts_offset_ns: 0,
        show_preroll: None,
        hw_backend: None,
        audio: AudioOut::Alsa,
        fake_sync: true,
    }
}

fn parse_args() -> Args {
    let mut a = default_args();
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut v = || it.next().unwrap_or_else(|| usage());
        match k.as_str() {
            "--input" => a.input = v().into(),
            "--out" => a.out = v().into(),
            "--mode" => {
                a.mode = match v().as_str() {
                    "auto" => Mode::Auto,
                    "hw" => Mode::Hw,
                    "sw" => Mode::Sw,
                    _ => usage(),
                }
            }
            "--hw-path" => {
                a.hw_path = match v().as_str() {
                    "download" => HwPath::Download,
                    "gl" => HwPath::Gl,
                    "vulkan" => HwPath::Vulkan,
                    _ => usage(),
                }
            }
            "--sink" => {
                a.sink = match v().as_str() {
                    "gl" => SinkKind::Gl,
                    "wayland" => SinkKind::Wayland,
                    "fake" => SinkKind::Fake,
                    _ => usage(),
                }
            }
            "--inject-hw-negotiation-failure" => a.inject_neg_fail = true,
            "--error-after-frames" => a.error_after = Some(v().parse().unwrap_or_else(|_| usage())),
            "--timeout-s" => a.timeout_s = v().parse().unwrap_or_else(|_| usage()),
            "--audio-device" => a.audio_device = Some(v()),
            "--audio-provide-clock" => {
                a.audio_provide_clock = match v().as_str() {
                    "true" => true,
                    "false" => false,
                    _ => usage(),
                }
            }
            "--sw-av1-decoder" => a.sw_av1 = Some(v()),
            "--dav1d-threads" => a.dav1d_threads = Some(v().parse().unwrap_or_else(|_| usage())),
            "--dav1d-max-frame-delay" => {
                a.dav1d_max_frame_delay = Some(v().parse().unwrap_or_else(|_| usage()))
            }
            "--post-decode-queue" => {
                a.post_dec_queue = Some(v().parse().unwrap_or_else(|_| usage()));
                a.post_dec_queue_source = "explicit";
            }
            "--hw-backend" => {
                a.hw_backend = match v().as_str() {
                    "auto" => None,
                    "nvdec" => Some(Backend::Nvdec),
                    "mpp" => Some(Backend::Mpp),
                    "v4l2sl" => Some(Backend::V4l2Sl),
                    "v4l2" => Some(Backend::V4l2),
                    _ => usage(),
                }
            }
            "--audio" => {
                a.audio = match v().as_str() {
                    "alsa" => AudioOut::Alsa,
                    "fake" => AudioOut::Fake,
                    _ => usage(),
                }
            }
            "--fake-sync" => {
                a.fake_sync = match v().as_str() {
                    "true" => true,
                    "false" => false,
                    _ => usage(),
                }
            }
            "--video-ts-offset-ms" => {
                let ms: f64 = v().parse().unwrap_or_else(|_| usage());
                a.video_ts_offset_ns = (ms * 1e6).round() as i64;
            }
            "--show-preroll-frame" => {
                a.show_preroll = Some(match v().as_str() {
                    "true" => true,
                    "false" => false,
                    _ => usage(),
                })
            }
            "--start-latency-ms" => {
                a.start_latency_ms = v().parse().unwrap_or_else(|_| usage());
                a.start_latency_source = "explicit";
            }
            "--eos-grace-ms" => a.eos_grace_ms = v().parse().unwrap_or_else(|_| usage()),
            _ => usage(),
        }
    }
    if a.input.as_os_str().is_empty() || a.out.as_os_str().is_empty() {
        usage();
    }
    a
}

fn realtime_ns() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) };
    ts.tv_sec * 1_000_000_000 + ts.tv_nsec
}

/// /proc/self/status: VmHWM (tepe RSS) ve VmRSS, kB.
fn proc_mem() -> Value {
    let st = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let get = |k: &str| {
        st.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
    };
    json!({"VmHWM": get("VmHWM:"), "VmRSS": get("VmRSS:")})
}

fn mono_ns() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec * 1_000_000_000 + ts.tv_nsec
}

fn cpu_ns() -> (i64, i64) {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let f = |t: libc::timeval| t.tv_sec * 1_000_000_000 + t.tv_usec * 1000;
    (f(ru.ru_utime), f(ru.ru_stime))
}

/// GstMemory'nin allocator mem_type dizgesi (ör. "SystemMemory", "CUDAMemory", "GLMemory").
fn mem_type(buf: &gst::BufferRef) -> String {
    if buf.n_memory() == 0 {
        return "none".into();
    }
    (0..buf.n_memory())
        .map(|i| mem_type_one(buf.peek_memory(i)))
        .collect::<Vec<_>>()
        .join("+")
}

fn mem_type_one(mem: &gst::MemoryRef) -> String {
    match mem.allocator() {
        Some(alloc) => unsafe {
            let p = (*alloc.as_ptr()).mem_type;
            if p.is_null() {
                "null".into()
            } else {
                std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        },
        None => "no-allocator".into(),
    }
}

#[derive(Default)]
struct FrameRec {
    pts: i64,
    rt: i64,
    arrive_rt: i64,
    arrive_mono: i64,
}

#[derive(Default)]
struct QosRec {
    ts_rt: i64,
    jitter: i64,
    proportion: f64,
    mono: i64,
}

#[derive(Default)]
struct Shared {
    pdq_info: Option<Value>,
    dec_first_buf: Option<Value>,
    decoder_info: Option<Value>,
    sink_info: Option<Value>,
    sw_choice: Option<String>,
    /// glimagesink client-draw: (monotonic ns, PTS ns) — çizimin hemen ardından swap/commit gelir
    draws: Vec<(i64, i64)>,
    t0_mono: i64,
    codec: Option<String>,
    decoder: Option<String>,
    sink: Option<String>,
    hw_unavailable: Option<String>,
    first_dec_out_ns: Option<i64>,
    first_sink_ns: Option<i64>,
    first_qos_ns: Option<i64>,
    first_audio_ns: Option<i64>,
    dec_src_caps: Option<String>,
    dec_src_mem: BTreeMap<String, u64>,
    sink_caps: Vec<String>,
    sink_mem: BTreeMap<String, u64>,
    transfers: u64,
    transfer_bytes: u64,
    frames: Vec<FrameRec>,
    qos: Vec<QosRec>,
    audio_caps: Option<String>,
    audio_bufs: u64,
    audio_samples: u64,
    audio_rate: u64,
    audio_first_rt: Option<i64>,
    audio_last_end_rt: i64,
    audio_lead_min: Option<i64>,
    audio_discont: u64,
}

type S = Arc<Mutex<Shared>>;

fn rel(s: &S) -> i64 {
    mono_ns() - s.lock().unwrap().t0_mono
}

fn running_time(pad: &gst::Pad, pts: gst::ClockTime) -> Option<i64> {
    let ev = pad.sticky_event::<gst::event::Segment>(0)?;
    let seg = ev.segment().downcast_ref::<gst::ClockTime>()?.clone();
    seg.to_running_time(pts).map(|t| t.nseconds() as i64)
}

fn clock_rt(el: &gst::Element) -> Option<i64> {
    let clock = el.clock()?;
    let base = el.base_time()?;
    let now = clock.time();
    Some(now.nseconds() as i64 - base.nseconds() as i64)
}

fn make(name: &str) -> Result<gst::Element, String> {
    gst::ElementFactory::make(name)
        .build()
        .map_err(|e| format!("öğe oluşturulamadı: {name}: {e}"))
}

fn hw_decoder_name(codec: Codec, path: HwPath) -> &'static str {
    match (codec, path) {
        (Codec::Vp9, HwPath::Vulkan) => "vulkanvp9dec",
        (Codec::Av1, HwPath::Vulkan) => "vulkanav1dec",
        (Codec::Vp9, _) => "nvvp9dec",
        (Codec::Av1, _) => "nvav1dec",
    }
}

fn backend_decoder_name(b: Backend, codec: Codec, path: HwPath) -> &'static str {
    match (b, codec) {
        (Backend::Nvdec, _) => hw_decoder_name(codec, path),
        (Backend::Mpp, _) => "mppvideodec",
        (Backend::V4l2Sl, Codec::Vp9) => "v4l2slvp9dec",
        (Backend::V4l2Sl, Codec::Av1) => "v4l2slav1dec",
        (Backend::V4l2, Codec::Vp9) => "v4l2vp9dec",
        (Backend::V4l2, Codec::Av1) => "v4l2av1dec",
    }
}

fn codec_caps_name(codec: Codec) -> &'static str {
    match codec {
        Codec::Vp9 => "video/x-vp9",
        Codec::Av1 => "video/x-av1",
    }
}

/// Ön denetim: fabrika kayıtlı mı ve sink şablonu codec caps'iyle kesişiyor mu.
/// Destek ilanı DEĞİLDİR; gerçek müzakere oynatma denemesinde sınanır.
fn probe_backend(b: Backend, codec: Codec, path: HwPath) -> Result<String, String> {
    let dn = backend_decoder_name(b, codec, path);
    let Some(f) = gst::ElementFactory::find(dn) else {
        return Err(format!("{dn}: fabrika kayıtlı değil"));
    };
    let want: gst::Caps = codec_caps_name(codec).parse().unwrap();
    let ok = f
        .static_pad_templates()
        .iter()
        .any(|t| t.direction() == gst::PadDirection::Sink && t.caps().can_intersect(&want));
    if ok {
        Ok(format!(
            "{dn}: kayıtlı, sink şablonu {} kabul ediyor",
            codec_caps_name(codec)
        ))
    } else {
        Err(format!(
            "{dn}: kayıtlı ama sink şablonu {} içermiyor",
            codec_caps_name(codec)
        ))
    }
}

/// Dosyanın video codec'ini kısa bir demux ön yüklemesiyle bulur (oynatma yok).
fn detect_codec(input: &std::path::Path) -> Option<Codec> {
    let p = gst::Pipeline::new();
    let src = gst::ElementFactory::make("filesrc")
        .property("location", input.to_str()?)
        .build()
        .ok()?;
    let demux = make("matroskademux").ok()?;
    let fake = make("fakesink").ok()?;
    p.add_many([&src, &demux, &fake]).ok()?;
    src.link(&demux).ok()?;
    let found: Arc<Mutex<Option<Codec>>> = Arc::new(Mutex::new(None));
    let f2 = found.clone();
    let fk = fake.downgrade();
    demux.connect_pad_added(move |_, pad| {
        if let Some(c) = pad.current_caps().and_then(|c| codec_of(&c)) {
            *f2.lock().unwrap() = Some(c);
            if let Some(fk) = fk.upgrade() {
                let _ = pad.link(&fk.static_pad("sink").unwrap());
            }
        }
    });
    let _ = p.set_state(gst::State::Paused);
    let bus = p.bus()?;
    let _ = bus.timed_pop_filtered(
        gst::ClockTime::from_seconds(3),
        &[gst::MessageType::AsyncDone, gst::MessageType::Error],
    );
    let _ = p.set_state(gst::State::Null);
    let c = *found.lock().unwrap();
    c
}

/// Yazılım çözücü seçimi. AV1: zorlanmadıysa dav1ddec (kayıtlıysa), yoksa av1dec.
/// Seçimin nedeni rapora yazılır; dav1d yoksa bu satır tanıdır.
fn sw_decoder_name(codec: Codec, args: &Args) -> (String, String) {
    match codec {
        Codec::Vp9 => ("vp9dec".into(), "VP9 yazılım: vp9dec".into()),
        Codec::Av1 => {
            if let Some(n) = &args.sw_av1 {
                return (n.clone(), format!("--sw-av1-decoder {n} ile zorlandı"));
            }
            if gst::ElementFactory::find("dav1ddec").is_some() {
                ("dav1ddec".into(), "dav1ddec kayıtlı: tercih edildi".into())
            } else {
                (
                    "av1dec".into(),
                    "dav1ddec kayıtlı değil (GST_PLUGIN_PATH'te libgstdav1d.so yok): av1dec (libaom) kullanıldı".into(),
                )
            }
        }
    }
}

/// Video dalı öğe zinciri. Son öğe sink'tir.
fn build_video_chain(codec: Codec, kind: Kind, args: &Args) -> Result<Vec<gst::Element>, String> {
    let mut v = vec![
        make("queue")?,
        make(match codec {
            Codec::Vp9 => "vp9parse",
            Codec::Av1 => "av1parse",
        })?,
    ];
    let caps = |s: &str| -> Result<gst::Element, String> {
        let c: gst::Caps = s
            .parse()
            .map_err(|_| format!("caps ayrıştırılamadı: {s}"))?;
        gst::ElementFactory::make("capsfilter")
            .property("caps", c)
            .build()
            .map_err(|e| e.to_string())
    };
    let nthreads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    // Kasıtlı, gerçek çalışma zamanı müzakere hatası: P012_LE NVDEC şablonunda var
    // (statik bağlantı geçer) ama 8 bit akış için üretilemez.
    let inj = if args.inject_neg_fail {
        ",format=P012_LE"
    } else {
        ""
    };
    let sysmem_sink =
        |v: &mut Vec<gst::Element>, cpu_convert: bool| -> Result<&'static str, String> {
            Ok(match args.sink {
                SinkKind::Gl => "glimagesink",
                SinkKind::Fake => "fakesink",
                #[cfg(feature = "desktop")]
                SinkKind::Gtk4 => "gtk4paintablesink",
                SinkKind::Wayland => {
                    if cpu_convert {
                        let vc = make("videoconvert")?;
                        vc.set_property("n-threads", nthreads as u32);
                        v.push(vc);
                    }
                    v.push(caps("video/x-raw,format=BGRx")?);
                    "waylandsink"
                }
            })
        };
    let sink_name;
    match kind {
        Kind::Sw => {
            let (dn, _why) = sw_decoder_name(codec, args);
            let dec = make(&dn)?;
            if dn == "dav1ddec" {
                if let Some(t) = args.dav1d_threads {
                    dec.set_property("n-threads", t);
                }
                if let Some(d) = args.dav1d_max_frame_delay {
                    dec.set_property("max-frame-delay", d);
                }
            }
            if dec.find_property("threads").is_some() {
                dec.set_property_from_str("threads", &nthreads.to_string());
            }
            v.push(dec);
            let qn = args
                .post_dec_queue
                .unwrap_or_else(|| default_post_dec_queue(&dn));
            if qn > 0 {
                let q = gst::ElementFactory::make("queue")
                    .property("name", "pdq")
                    .property("max-size-buffers", qn)
                    .property("max-size-bytes", 0u32)
                    .property("max-size-time", 0u64)
                    .build()
                    .map_err(|e| e.to_string())?;
                v.push(q);
            }
            sink_name = sysmem_sink(&mut v, true)?;
        }
        Kind::Hw(b) if b != Backend::Nvdec => {
            // MPP / V4L2: çözücü çıkışı doğrudan sink'e (fakesink'te DMABuf/caps olduğu gibi görülür).
            v.push(make(backend_decoder_name(b, codec, args.hw_path))?);
            // Yalnız açıkça verilirse (--post-decode-queue N): varsayılan kuyruksuz kalır.
            if let Some(qn) = args.post_dec_queue.filter(|n| *n > 0) {
                let q = gst::ElementFactory::make("queue")
                    .property("name", "pdq")
                    .property("max-size-buffers", qn)
                    .property("max-size-bytes", 0u32)
                    .property("max-size-time", 0u64)
                    .build()
                    .map_err(|e| e.to_string())?;
                v.push(q);
            }
            sink_name = match args.sink {
                SinkKind::Fake => "fakesink",
                SinkKind::Gl => "glimagesink",
                SinkKind::Wayland => "waylandsink",
                #[cfg(feature = "desktop")]
                SinkKind::Gtk4 => "gtk4paintablesink",
            };
        }
        Kind::Hw(_) => {
            let name = hw_decoder_name(codec, args.hw_path);
            v.push(make(name)?);
            match args.hw_path {
                HwPath::Download => {
                    v.push(caps(&format!("video/x-raw(memory:CUDAMemory){inj}"))?);
                    if args.sink == SinkKind::Wayland {
                        // Renk dönüşümü GPU'da, indirme BGRx olarak.
                        v.push(make("cudaconvert")?);
                        v.push(caps("video/x-raw(memory:CUDAMemory),format=BGRx")?);
                    }
                    let dl = make("cudadownload")?;
                    dl.set_property("name", "transfer");
                    v.push(dl);
                    v.push(caps("video/x-raw")?);
                    sink_name = sysmem_sink(&mut v, false)?;
                }
                HwPath::Gl => {
                    v.push(caps(&format!("video/x-raw(memory:GLMemory){inj}"))?);
                    sink_name = match args.sink {
                        SinkKind::Fake => "fakesink",
                        // gtk4paintablesink GLMemory'yi yalnız RGBA/RGB alır: dönüşüm GPU'da.
                        #[cfg(feature = "desktop")]
                        SinkKind::Gtk4 => {
                            v.push(make("glcolorconvert")?);
                            v.push(caps("video/x-raw(memory:GLMemory),format=RGBA")?);
                            "gtk4paintablesink"
                        }
                        _ => "glimagesink",
                    };
                }
                HwPath::Vulkan => {
                    v.push(make("vulkancolorconvert")?);
                    sink_name = "vulkansink";
                }
            }
        }
    }
    if let Some(n) = args.error_after {
        let id = gst::ElementFactory::make("identity")
            .property("error-after", n)
            .build()
            .map_err(|e| e.to_string())?;
        v.push(id);
    }
    let sink = make(sink_name)?;
    sink.set_property("name", "vsink");
    if sink_name == "fakesink" {
        // Video sink gibi davran: saate göre teslim, geç kareyi QoS ile düşür.
        sink.set_property("sync", args.fake_sync);
        sink.set_property("qos", true);
        sink.set_property("max-lateness", 20_000_000i64);
        sink.set_property("enable-last-sample", false);
    }
    v.push(sink);
    Ok(v)
}

fn install_video_probes(s: &S, chain: &[gst::Element], kind: Kind) {
    // Çözücü çıkışı: ilk caps ve bellek türü.
    let dec = &chain[2];
    let dsrc = dec.static_pad("src").unwrap();
    {
        let s = s.clone();
        dsrc.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            if let Some(gst::PadProbeData::Buffer(ref b)) = info.data {
                let mt = mem_type(b);
                let t = rel(&s);
                let mut g = s.lock().unwrap();
                if g.first_dec_out_ns.is_none() {
                    g.first_dec_out_ns = Some(t);
                    g.dec_src_caps = pad.current_caps().map(|c| c.to_string());
                    g.dec_first_buf = Some(json!({
                        "n_memory": b.n_memory(),
                        "memory_types": (0..b.n_memory()).map(|i| mem_type_one(b.peek_memory(i))).collect::<Vec<_>>(),
                        "size": b.size(),
                        "metas": b.iter_meta::<gst::Meta>().map(|m| m.api().name().to_string()).collect::<Vec<_>>(),
                    }));
                }
                *g.dec_src_mem.entry(mt).or_default() += 1;
            }
            gst::PadProbeReturn::Ok
        });
    }
    // Açık GPU->sistem belleği aktarımı: cudadownload çıkışındaki her buffer.
    if kind.is_hw() {
        if let Some(dl) = chain.iter().find(|e| e.name() == "transfer") {
            let s = s.clone();
            dl.static_pad("src")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                    if let Some(gst::PadProbeData::Buffer(ref b)) = info.data {
                        let mut g = s.lock().unwrap();
                        g.transfers += 1;
                        g.transfer_bytes += b.size() as u64;
                    }
                    gst::PadProbeReturn::Ok
                });
        }
    }
    // Sink girişi: varış zamanı, running time, bellek türü, caps.
    let sink = chain.last().unwrap();
    let spad = sink.static_pad("sink").unwrap();
    {
        let s = s.clone();
        spad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            if let Some(gst::PadProbeData::Buffer(ref b)) = info.data {
                let mt = mem_type(b);
                let el = pad.parent_element().unwrap();
                let now_rt = clock_rt(&el).unwrap_or(-1);
                let pts = b.pts();
                let rt = pts.and_then(|p| running_time(pad, p)).unwrap_or(-1);
                let t = rel(&s);
                let caps = pad.current_caps().map(|c| c.to_string());
                let mut g = s.lock().unwrap();
                if g.first_sink_ns.is_none() {
                    g.first_sink_ns = Some(t);
                }
                if let Some(c) = caps {
                    if g.sink_caps.last() != Some(&c) {
                        g.sink_caps.push(c);
                    }
                }
                *g.sink_mem.entry(mt).or_default() += 1;
                g.frames.push(FrameRec {
                    pts: pts.map(|p| p.nseconds() as i64).unwrap_or(-1),
                    rt,
                    arrive_rt: now_rt,
                    arrive_mono: mono_ns(),
                });
            }
            gst::PadProbeReturn::Ok
        });
    }
    // Sink'in her render sonrası yukarı gönderdiği QoS olayı: jitter = gerçek
    // teslim anı - planlanan saat anı (pipeline saatine göre).
    {
        let s = s.clone();
        spad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_, info| {
            if let Some(gst::PadProbeData::Event(ref ev)) = info.data {
                if let gst::EventView::Qos(q) = ev.view() {
                    let (_t, prop, diff, ts) = q.get();
                    let t = rel(&s);
                    let mut g = s.lock().unwrap();
                    if g.first_qos_ns.is_none() {
                        g.first_qos_ns = Some(t);
                    }
                    g.qos.push(QosRec {
                        ts_rt: ts.map(|x| x.nseconds() as i64).unwrap_or(-1),
                        jitter: diff,
                        proportion: prop,
                        mono: mono_ns(),
                    });
                }
            }
            gst::PadProbeReturn::Ok
        });
    }
}

fn build_audio_chain(args: &Args) -> Result<Vec<gst::Element>, String> {
    let sink = match args.audio {
        AudioOut::Alsa => {
            let s = make("alsasink")?;
            if let Some(d) = &args.audio_device {
                s.set_property("device", d);
            }
            s.set_property("provide-clock", args.audio_provide_clock);
            s
        }
        #[cfg(feature = "desktop")]
        AudioOut::Desktop => {
            // alsasink (CLI'nin ses yolu; masaüstünde "default" PipeWire'a gider). pipewiresink 1.6.11
            // bu uygulamada PAUSED->PLAYING geçişinden dönmedi (GST_STATES izi, demo sonuçlarında).
            let s = make("alsasink")?;
            s.set_property("name", "asink");
            return Ok(vec![
                make("queue")?,
                make("opusdec")?,
                make("audioconvert")?,
                make("audioresample")?,
                gst::ElementFactory::make("volume")
                    .property("name", "vol")
                    .build()
                    .map_err(|e| e.to_string())?,
                s,
            ]);
        }
        AudioOut::Fake => {
            // Ses fakesink'i video fakesink ile aynı senkronla: --fake-sync false iken
            // demux ses dalı tarafından gerçek zamana bağlanmaz (salt çözme hızı ölçümü).
            let s = make("fakesink")?;
            s.set_property("sync", args.fake_sync);
            s
        }
    };
    sink.set_property("name", "asink");
    Ok(vec![
        make("queue")?,
        make("opusdec")?,
        make("audioconvert")?,
        make("audioresample")?,
        sink,
    ])
}

fn install_audio_probe(s: &S, sink: &gst::Element) {
    let s = s.clone();
    sink.static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            if let Some(gst::PadProbeData::Buffer(ref b)) = info.data {
                let el = pad.parent_element().unwrap();
                let now_rt = clock_rt(&el);
                let rt = b.pts().and_then(|p| running_time(pad, p));
                let t = rel(&s);
                let caps = pad.current_caps();
                let mut g = s.lock().unwrap();
                if g.first_audio_ns.is_none() {
                    g.first_audio_ns = Some(t);
                    g.audio_caps = caps.as_ref().map(|c| c.to_string());
                    if let Some(st) = caps.as_ref().and_then(|c| c.structure(0)) {
                        g.audio_rate = st.get::<i32>("rate").unwrap_or(0) as u64;
                    }
                }
                let ch = caps
                    .as_ref()
                    .and_then(|c| c.structure(0))
                    .and_then(|st| st.get::<i32>("channels").ok())
                    .unwrap_or(1) as u64;
                // audioconvert sonrası biçim S16/F32 olabilir; örnek sayısı = bayt / (kanal * örnek boyu)
                let bps = caps
                    .as_ref()
                    .and_then(|c| c.structure(0))
                    .and_then(|st| st.get::<String>("format").ok())
                    .map(|f| match f.as_str() {
                        "S16LE" | "S16BE" => 2,
                        "F64LE" => 8,
                        _ => 4,
                    })
                    .unwrap_or(4);
                g.audio_bufs += 1;
                g.audio_samples += b.size() as u64 / (ch * bps);
                if b.flags().contains(gst::BufferFlags::DISCONT) {
                    g.audio_discont += 1;
                }
                if let Some(rt) = rt {
                    if g.audio_first_rt.is_none() {
                        g.audio_first_rt = Some(rt);
                    }
                    let end = rt + b.duration().map(|d| d.nseconds() as i64).unwrap_or(0);
                    g.audio_last_end_rt = g.audio_last_end_rt.max(end);
                    if let Some(n) = now_rt {
                        let lead = rt - n;
                        g.audio_lead_min =
                            Some(g.audio_lead_min.map_or(lead, |m: i64| m.min(lead)));
                    }
                }
            }
            gst::PadProbeReturn::Ok
        });
}

/// Yazılım çözücü sonrası kuyruk varsayılanı (kare), v0.2 ölçümü (4K60, GL + Opus):
/// av1dec (libaom): 0 -> 490/600, 2 -> 598/600, 8 -> 600/600/599; 8.
/// vp9dec (libvpx): 0 -> 599/599/600 (çözücü QoS düşmesi), 2 -> 600 x3 (+~25 MB tepe RSS); 2.
/// dav1ddec: 0 -> 600 x3, 8 fayda yok; 0.
/// RK3588 + gerçek MPP backend + AV1 için platform ayarı (v0.5 ölçümü, fakesink; bkz. rapor).
/// Yalnız bu üçlüde ve yalnız kullanıcı ilgili bayrağı açıkça vermediyse uygulanır.
/// Yazılım fallback denemesi platform değerini taşımaz (her deneme `args`'ın kendi kopyasıyla kurulur).
const RK3588_MPP_AV1_START_LATENCY_MS: u64 = 100;
const RK3588_MPP_AV1_POST_DEC_QUEUE: u32 = 4;

fn is_rk3588() -> bool {
    std::fs::read("/proc/device-tree/compatible")
        .map(|c| c.split(|b| *b == 0).any(|s| s == b"rockchip,rk3588"))
        .unwrap_or(false)
}

/// Denemeye özgü argümanlar: platform ayarı uygunsa ve açık değer yoksa uygulanır.
fn attempt_args(args: &Args, kind: Kind, codec: Option<Codec>, rk3588: bool) -> Args {
    let mut a = args.clone();
    if kind == Kind::Hw(Backend::Mpp) && codec == Some(Codec::Av1) && rk3588 {
        if a.start_latency_source != "explicit" {
            a.start_latency_ms = RK3588_MPP_AV1_START_LATENCY_MS;
            a.start_latency_source = "platform:rk3588-mpp-av1";
        }
        if a.post_dec_queue_source != "explicit" {
            a.post_dec_queue = Some(RK3588_MPP_AV1_POST_DEC_QUEUE);
            a.post_dec_queue_source = "platform:rk3588-mpp-av1";
        }
    }
    a
}

fn default_post_dec_queue(decoder: &str) -> u32 {
    match decoder {
        "av1dec" => 8,
        "vp9dec" => 2,
        _ => 0,
    }
}

/// Öğenin fabrika/eklenti kimliği ve ilgili özellikleri.
fn element_info(e: &gst::Element) -> Value {
    let f = e.factory();
    let plugin = f.as_ref().and_then(|f| f.plugin());
    let mut props = serde_json::Map::new();
    for p in [
        "threads",
        "n-threads",
        "max-frame-delay",
        "provide-clock",
        "sync",
        "qos",
        "max-lateness",
        "ts-offset",
        "show-preroll-frame",
        "max-size-buffers",
    ] {
        if let Some(ps) = e.find_property(p) {
            let v = e.property_value(p);
            let _ = ps;
            props.insert(p.into(), json!(format!("{v:?}")));
        }
    }
    json!({
        "factory": f.as_ref().map(|f| f.name().to_string()),
        "long_name": f.as_ref().and_then(|f| f.metadata("long-name").map(|s| s.to_string())),
        "plugin": plugin.as_ref().map(|p| p.plugin_name().to_string()),
        "plugin_version": plugin.as_ref().map(|p| p.version().to_string()),
        "plugin_filename": plugin.as_ref().and_then(|p| p.filename()).map(|p| p.display().to_string()),
        "props": props,
    })
}

/// glimagesink çizim kancası: hangi PTS'nin çizildiğini çizim anında kaydeder.
/// Sinyal false döndürür; varsayılan çizim değişmez.
fn install_draw_hook(s: &S, sink: &gst::Element) {
    let inner = inner_sink(sink);
    if inner.find_property("handle-events").is_none()
        || inner
            .factory()
            .map(|f| f.name() != "glimagesinkelement")
            .unwrap_or(true)
    {
        return;
    }
    let s = s.clone();
    inner.connect("client-draw", false, move |vals| {
        let pts = vals
            .get(2)
            .and_then(|v| v.get::<gst::Sample>().ok())
            .and_then(|smp| smp.buffer().and_then(|b| b.pts()))
            .map(|p| p.nseconds() as i64)
            .unwrap_or(-1);
        s.lock().unwrap().draws.push((mono_ns(), pts));
        Some(false.to_value())
    });
}

fn codec_of(caps: &gst::CapsRef) -> Option<Codec> {
    match caps.structure(0)?.name().as_str() {
        "video/x-vp9" => Some(Codec::Vp9),
        "video/x-av1" => Some(Codec::Av1),
        _ => None,
    }
}

enum Outcome {
    Eos(Value),
    /// İlk kare sink'e varmadan önceki hata (müzakere, eksik çözücü).
    EarlyError(String, Value),
    /// İlk kareden sonraki hata. Kurtarma yapılmaz.
    MidstreamError(String, Value),
    Timeout(Value),
}

fn pctl(v: &mut [i64], p: f64) -> Option<i64> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    let i = ((p / 100.0) * (v.len() - 1) as f64).round() as usize;
    Some(v[i])
}

/// glimagesink bir bin'dir; sayaçlar içindeki gerçek sink öğesindedir.
fn inner_sink(el: &gst::Element) -> gst::Element {
    if el.find_property("stats").is_none() {
        if let Some(p) = el.find_property("sink") {
            if p.value_type().is_a(gst::Element::static_type()) {
                if let Some(i) = el.property::<Option<gst::Element>>("sink") {
                    return i;
                }
            }
        }
    }
    el.clone()
}

fn stats_struct(el: &gst::Element) -> Value {
    let el = &inner_sink(el);
    if el.find_property("stats").is_none() {
        return Value::Null;
    }
    let st = el.property::<gst::Structure>("stats");
    let mut m = serde_json::Map::new();
    for (k, v) in st.iter() {
        let val = if let Ok(x) = v.get::<u64>() {
            json!(x)
        } else if let Ok(x) = v.get::<f64>() {
            json!(x)
        } else {
            json!(format!("{v:?}"))
        };
        m.insert(k.to_string(), val);
    }
    Value::Object(m)
}

fn run_attempt(args: &Args, kind: Kind, attempt_dir: &std::path::Path) -> Outcome {
    let s: S = Arc::new(Mutex::new(Shared::default()));
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("filesrc")
        .property("location", args.input.to_str().unwrap())
        .build()
        .unwrap();
    let demux = make("matroskademux").expect("matroskademux yüklenemedi");
    if args.start_latency_ms > 0 {
        pipeline.set_latency(gst::ClockTime::from_mseconds(args.start_latency_ms));
    }
    pipeline.add_many([&src, &demux]).unwrap();
    src.link(&demux).unwrap();

    let pw = pipeline.downgrade();
    let s2 = s.clone();
    let args_c = args.clone();
    demux.connect_pad_added(move |_demux, pad| {
        let Some(pipeline) = pw.upgrade() else { return };
        let caps = pad
            .current_caps()
            .or_else(|| Some(pad.query_caps(None)))
            .unwrap();
        let name = caps
            .structure(0)
            .map(|s| s.name().to_string())
            .unwrap_or_default();
        let a = args_c.clone();
        let post_err = |msg: String| {
            let st = gst::Structure::builder("yutube-error")
                .field("reason", &msg)
                .build();
            let _ = pipeline.post_message(gst::message::Application::new(st));
        };
        let chain = if let Some(codec) = codec_of(&caps) {
            {
                let mut g = s2.lock().unwrap();
                g.codec = Some(name.clone());
            }
            if let Kind::Hw(b) = kind {
                if let Err(r) = probe_backend(b, codec, a.hw_path) {
                    let r = format!("donanım çözücü uygun değil: {r}");
                    s2.lock().unwrap().hw_unavailable = Some(r.clone());
                    post_err(r);
                    return;
                }
            }
            match build_video_chain(codec, kind, &a) {
                Ok(c) => {
                    c[2].set_property("name", "vdec");
                    let mut g = s2.lock().unwrap();
                    g.decoder = c[2].factory().map(|f| f.name().to_string());
                    g.decoder_info = Some(element_info(&c[2]));
                    g.sink_info = Some(element_info(&inner_sink(c.last().unwrap())));
                    if !kind.is_hw() {
                        g.sw_choice = Some(sw_decoder_name(codec, &a).1);
                    }
                    g.sink = c.last().unwrap().factory().map(|f| f.name().to_string());
                    drop(g);
                    install_video_probes(&s2, &c, kind);
                    install_draw_hook(&s2, c.last().unwrap());
                    // Deneysel zamanlama/preroll ayarları iç GstBaseSink öğesinde.
                    let inner = inner_sink(c.last().unwrap());
                    if a.video_ts_offset_ns != 0 {
                        inner.set_property("ts-offset", a.video_ts_offset_ns);
                    }
                    if let Some(sp) = a.show_preroll {
                        inner.set_property("show-preroll-frame", sp);
                    }
                    let mut g = s2.lock().unwrap();
                    g.sink_info = Some(element_info(&inner));
                    g.pdq_info = c.iter().find(|e| e.name() == "pdq").map(element_info);
                    c
                }
                Err(e) => return post_err(e),
            }
        } else if name == "audio/x-opus" {
            match build_audio_chain(&a) {
                Ok(c) => {
                    install_audio_probe(&s2, c.last().unwrap());
                    c
                }
                Err(e) => return post_err(e),
            }
        } else {
            return;
        };
        pipeline.add_many(&chain).unwrap();
        if let Err(e) = gst::Element::link_many(&chain) {
            return post_err(format!("zincir bağlanamadı ({name}): {e}"));
        }
        // Sink'ten yukarı doğru: GL/Vulkan bağlam sorguları sink hazırken yapılsın.
        for e in chain.iter().rev() {
            e.sync_state_with_parent().unwrap();
        }
        let sinkpad = chain[0].static_pad("sink").unwrap();
        if let Err(e) = pad.link(&sinkpad) {
            post_err(format!(
                "demux bağlantısı {}: {e:?} caps={caps}",
                pad.name()
            ));
        }
    });

    let bus = pipeline.bus().unwrap();
    let (u0, s0) = cpu_ns();
    let t0 = mono_ns();
    s.lock().unwrap().t0_mono = t0;
    // Önce PAUSED: bütün sink'ler (ses dahil) ön yüklensin, saat seçimi ses
    // sink'ini görsün; ASYNC_DONE sonrası PLAYING.
    let rt_mono_start = (realtime_ns(), mono_ns());
    let _ = pipeline.set_state(gst::State::Paused);
    let mut play_requested_ns: Option<i64> = None;
    let mut qos_by_src: BTreeMap<String, (u64, u64)> = BTreeMap::new();

    let mut audio_samples: Vec<Value> = vec![];
    let mut last_sample = Instant::now() - Duration::from_secs(1);
    let mut async_done_ns = None;
    let mut playing_ns = None;
    let mut qos_msgs = 0u64;
    let mut pdq_peak = 0u32;
    let mut pdq_n = 0u64;
    let mut warnings: Vec<String> = vec![];
    let deadline = Instant::now() + Duration::from_secs(args.timeout_s);
    let mut latency: Option<(i64, i64)> = None;
    let mut clock_name = None;

    let result: Result<(), (bool, String)> = loop {
        if Instant::now() > deadline {
            break Err((false, "timeout".into()));
        }
        // PLAYING isteğinden sonraki ilk 300 ms'de 2 ms, sonra 100 ms aralıkla örnek.
        let dense = play_requested_ns.map_or(true, |p| mono_ns() - t0 - p < 300_000_000);
        let period = if dense {
            Duration::from_millis(2)
        } else {
            Duration::from_millis(100)
        };
        if last_sample.elapsed() >= period {
            last_sample = Instant::now();
            if let Some(asink) = pipeline.by_name("asink") {
                let pos = asink
                    .query_position::<gst::ClockTime>()
                    .map(|p| p.nseconds() as i64);
                let crt = clock_rt(pipeline.upcast_ref());
                let clk = pipeline.clock().map(|c| c.time().nseconds() as i64);
                let base = pipeline.base_time().map(|b| b.nseconds() as i64);
                let pdq_level = pipeline
                    .by_name("pdq")
                    .map(|q| q.property::<u32>("current-level-buffers"));
                if let Some(l) = pdq_level {
                    pdq_peak = pdq_peak.max(l);
                    pdq_n += 1;
                }
                audio_samples.push(json!({"mono_rel_ns": mono_ns() - t0, "mono_ns": mono_ns(), "pdq_level": pdq_level,
                    "clock_rt_ns": crt, "clock_time_ns": clk, "base_time_ns": base,
                    "audio_pos_ns": pos, "state": format!("{:?}", pipeline.current_state())}));
            }
        }
        // İlk kare öncesi müzakere hatası gözlemi. Ses dalı ön yüklenip
        // demux'u bloke ettiğinde not-negotiated bus'a hata olarak çıkmayabilir;
        // çözücü src pad'inin son akış sonucu doğrudan okunur.
        if s.lock().unwrap().first_sink_ns.is_none() {
            if let Some(vdec) = pipeline.by_name("vdec") {
                let pad = vdec.static_pad("src").unwrap();
                let lf = pad.last_flow_result();
                if lf == Err(gst::FlowError::NotNegotiated) {
                    let peer = pad
                        .peer()
                        .map(|p| p.query_caps(None).to_string())
                        .unwrap_or_default();
                    break Err((false, format!("çözücü çıkışı müzakere edilemedi: vdec src last_flow=not-negotiated; aşağı akış caps={peer}")));
                }
            }
            if mono_ns() - t0 > 5_000_000_000 {
                break Err((false, "ilk video karesi 5 sn içinde sink'e varmadı".into()));
            }
        }
        let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(if dense { 1 } else { 20 }))
        else {
            continue;
        };
        use gst::MessageView as M;
        match msg.view() {
            M::Eos(_) => break Ok(()),
            M::Error(e) => {
                let first = s.lock().unwrap().first_sink_ns.is_some();
                let src = e
                    .src()
                    .map(|s| s.path_string().to_string())
                    .unwrap_or_default();
                break Err((first, format!("{src}: {} ({:?})", e.error(), e.debug())));
            }
            M::Application(a) => {
                if let Some(st) = a.structure() {
                    if st.name() == "yutube-error" {
                        let first = s.lock().unwrap().first_sink_ns.is_some();
                        break Err((first, st.get::<String>("reason").unwrap_or_default()));
                    }
                }
            }
            M::Warning(w) => warnings.push(format!("{}: {:?}", w.error(), w.debug())),
            M::Qos(q) => {
                qos_msgs += 1;
                let (processed, dropped) = q.stats();
                let name = msg.src().map(|s| s.name().to_string()).unwrap_or_default();
                let e = qos_by_src.entry(name).or_default();
                e.0 = e.0.max(processed.value() as u64);
                e.1 = e.1.max(dropped.value() as u64);
            }
            M::AsyncDone(_) => {
                if async_done_ns.is_none() {
                    async_done_ns = Some(mono_ns() - t0);
                    play_requested_ns = Some(mono_ns() - t0);
                    let _ = pipeline.set_state(gst::State::Playing);
                    let mut q = gst::query::Latency::new();
                    if pipeline.query(&mut q) {
                        let (_live, min, max) = q.result();
                        latency = Some((
                            min.nseconds() as i64,
                            max.map(|m| m.nseconds() as i64).unwrap_or(-1),
                        ));
                    }
                }
            }
            M::StateChanged(sc) => {
                if msg.src() == Some(pipeline.upcast_ref())
                    && sc.current() == gst::State::Playing
                    && playing_ns.is_none()
                {
                    playing_ns = Some(mono_ns() - t0);
                    clock_name = pipeline
                        .clock()
                        .map(|c| format!("{} ({})", c.name(), c.type_().name()));
                }
            }
            _ => {}
        }
    };
    let wall = mono_ns() - t0;
    let (u1, s1) = cpu_ns();
    // EOS sonrası sınırlı bekleme: son karelerin compositor geri bildirimi gelsin.
    if result.is_ok() && args.eos_grace_ms > 0 {
        std::thread::sleep(Duration::from_millis(args.eos_grace_ms));
    }
    let rt_mono_end = (realtime_ns(), mono_ns());
    let end_clock = pipeline
        .clock()
        .map(|c| format!("{} ({})", c.name(), c.type_().name()));

    // Sayaçlar EOS'ta, hat NULL'a geçmeden okunur.
    let vsink_stats = pipeline
        .by_name("vsink")
        .map(|e| stats_struct(&e))
        .unwrap_or(Value::Null);
    let asink_stats = pipeline
        .by_name("asink")
        .map(|e| stats_struct(&e))
        .unwrap_or(Value::Null);
    let audio_final_pos = pipeline
        .by_name("asink")
        .and_then(|e| e.query_position::<gst::ClockTime>())
        .map(|p| p.nseconds() as i64);
    let _ = pipeline.set_state(gst::State::Null);

    let g = s.lock().unwrap();
    // Ham kayıtlar
    let mut fcsv = String::from("idx,pts_ns,rt_ns,arrive_rt_ns,lead_ns,arrive_mono_ns\n");
    for (i, f) in g.frames.iter().enumerate() {
        fcsv += &format!(
            "{i},{},{},{},{},{}\n",
            f.pts,
            f.rt,
            f.arrive_rt,
            f.rt - f.arrive_rt,
            f.arrive_mono
        );
    }
    let _ = std::fs::write(attempt_dir.join("video-sink-arrivals.csv"), fcsv);
    let mut qcsv = String::from("idx,ts_rt_ns,jitter_ns,proportion,mono_ns\n");
    for (i, q) in g.qos.iter().enumerate() {
        qcsv += &format!("{i},{},{},{},{}\n", q.ts_rt, q.jitter, q.proportion, q.mono);
    }
    let _ = std::fs::write(attempt_dir.join("video-sink-qos.csv"), qcsv);
    let mut dcsv = String::from("idx,mono_ns,pts_ns\n");
    for (i, (m, p)) in g.draws.iter().enumerate() {
        dcsv += &format!("{i},{m},{p}\n");
    }
    let _ = std::fs::write(attempt_dir.join("gl-client-draw.csv"), dcsv);
    let _ = std::fs::write(
        attempt_dir.join("audio-position.json"),
        serde_json::to_string_pretty(&audio_samples).unwrap(),
    );

    // Özetler
    let mut jit: Vec<i64> = g.qos.iter().map(|q| q.jitter).collect();
    let mut abs_jit: Vec<i64> = jit.iter().map(|x| x.abs()).collect();
    let late_over_1frame = g.qos.iter().filter(|q| q.jitter > 16_666_667).count();
    let mut qint: Vec<i64> = g.qos.windows(2).map(|w| w[1].mono - w[0].mono).collect();
    let mut leads: Vec<i64> = g.frames.iter().map(|f| f.rt - f.arrive_rt).collect();
    // Ses saati ilerleme hızı: (audio_pos farkı) / (monotonic fark), ilk ve son geçerli örnek
    let valid: Vec<(i64, i64)> = audio_samples
        .iter()
        .filter_map(|v| Some((v["mono_rel_ns"].as_i64()?, v["audio_pos_ns"].as_i64()?)))
        .filter(|(_, p)| *p > 0)
        .collect();
    let audio_rate_vs_mono = if valid.len() > 2 {
        let (m0, p0) = valid[1];
        let (m1, p1) = valid[valid.len() - 2];
        if m1 > m0 {
            Some((p1 - p0) as f64 / (m1 - m0) as f64)
        } else {
            None
        }
    } else {
        None
    };
    let pos_monotonic = valid.windows(2).all(|w| w[1].1 >= w[0].1);
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
    let mut alsa_modules: Vec<String> = maps
        .lines()
        .filter_map(|l| l.split_whitespace().nth(5))
        .filter(|p| p.contains("alsa-lib") || p.contains("libasound"))
        .map(|s| s.to_string())
        .collect();
    alsa_modules.sort();
    alsa_modules.dedup();

    let report = json!({
        "input": args.input,
        "kind": format!("{kind:?}"),
        "hw_path": if matches!(kind, Kind::Hw(Backend::Nvdec)) { json!(format!("{:?}", args.hw_path)) } else { Value::Null },
        "decoder_first_buffer": g.dec_first_buf,
        "host_arch": std::env::consts::ARCH,
        "gst_version": gst::version_string().to_string(),
        "codec_caps": g.codec,
        "decoder": g.decoder,
        "decoder_info": g.decoder_info,
        "video_sink_info": g.sink_info,
        "sw_decoder_choice": g.sw_choice,
        "gl_client_draws": g.draws.len(),
        "audio_provide_clock": args.audio_provide_clock,
        "eos_grace_ms": args.eos_grace_ms,
        "post_decode_queue_arg": args.post_dec_queue,
        "post_decode_queue_source": args.post_dec_queue_source,
        "start_latency_source": args.start_latency_source,
        "post_decode_queue_info": g.pdq_info,
        "post_decode_queue_peak_level": pdq_peak,
        "post_decode_queue_level_samples": pdq_n,
        "video_ts_offset_ns": args.video_ts_offset_ns,
        "show_preroll_frame_arg": args.show_preroll,
        "proc_status_mem_kb": proc_mem(),
        "forced_latency_ns": (args.start_latency_ms * 1_000_000) as i64,
        "t0_mono_ns": g.t0_mono,
        "video_sink": g.sink,
        "hw_unavailable": g.hw_unavailable,
        "clock_at_playing": clock_name,
        "clock_at_end": end_clock,
        "realtime_mono_pairs_ns": [rt_mono_start, rt_mono_end],
        "qos_messages_by_src": qos_by_src.iter().map(|(k, (p, d))| (k.clone(), json!({"processed": p, "dropped": d}))).collect::<serde_json::Map<_, _>>(),
        "latency_ns": latency.map(|(a, b)| json!({"min": a, "max": b})),
        "startup_ns": {
            "playing_state": playing_ns, "play_requested_after_preroll": play_requested_ns, "async_done_preroll": async_done_ns,
            "first_decoder_output": g.first_dec_out_ns, "first_video_sink_arrival": g.first_sink_ns,
            "first_video_qos_after_render": g.first_qos_ns, "first_audio_sink_arrival": g.first_audio_ns,
        },
        "decoder_src": {"caps": g.dec_src_caps, "memory_types": g.dec_src_mem},
        "video_sink_in": {"caps": g.sink_caps, "memory_types": g.sink_mem, "buffers": g.frames.len()},
        "explicit_gpu_to_sys_transfers": {"buffers": g.transfers, "bytes": g.transfer_bytes},
        "video_sink_stats_at_end": vsink_stats,
        "gst_gl_api": std::env::var("GST_GL_API").ok(),
        "qos_messages_on_bus": qos_msgs,
        // Not: QoS "diff" = sink'in saat beklemesine girdiği an - planlanan an.
        // Negatif = erken geldi. Render doğruluğu DEĞİLDİR; teslim zamanı
        // Wayland commit izinden (analyze.py) hesaplanır.
        "video_sink_qos_diff": {
            "events": g.qos.len(),
            "diff_p50_ns": pctl(&mut jit, 50.0), "diff_p99_ns": pctl(&mut jit.clone(), 99.0),
            "diff_min_ns": jit.first(), "diff_max_ns": jit.last(),
            "abs_diff_p50_ns": pctl(&mut abs_jit, 50.0), "abs_diff_p99_ns": pctl(&mut abs_jit.clone(), 99.0),
            "late_over_16_7ms": late_over_1frame,
            "qos_event_interval_p50_ns": pctl(&mut qint, 50.0), "qos_event_interval_p99_ns": pctl(&mut qint.clone(), 99.0),
            "qos_event_interval_max_ns": qint.last(),
        },
        "video_arrival_lead_ns": {"p1": pctl(&mut leads, 1.0), "p50": pctl(&mut leads.clone(), 50.0), "min": leads.first()},
        "audio": {
            "caps": g.audio_caps, "buffers": g.audio_bufs, "samples": g.audio_samples, "rate": g.audio_rate,
            "first_rt_ns": g.audio_first_rt, "last_end_rt_ns": g.audio_last_end_rt,
            "arrival_lead_min_ns": g.audio_lead_min, "discont_buffers": g.audio_discont,
            "sink_stats_at_end": asink_stats, "final_position_ns": audio_final_pos,
            "position_samples": valid.len(), "position_monotonic": pos_monotonic,
            "position_rate_vs_monotonic": audio_rate_vs_mono,
            "alsa_modules_loaded": alsa_modules,
        },
        "warnings": warnings,
        "wall_ns": wall,
        "cpu_ns": {"user": u1 - u0, "sys": s1 - s0, "total": (u1 - u0) + (s1 - s0)},
        "cpu_pct_of_one_core": ((u1 - u0 + s1 - s0) as f64) * 100.0 / wall as f64,
    });
    drop(g);
    match result {
        Ok(()) => Outcome::Eos(report),
        Err((_, r)) if r == "timeout" => Outcome::Timeout(report),
        Err((false, r)) => Outcome::EarlyError(r, report),
        Err((true, r)) => Outcome::MidstreamError(r, report),
    }
}

#[cfg(feature = "desktop")]
pub mod desktop;

#[allow(dead_code)]
fn main() {
    let args = parse_args();
    // NVDEC'in CUDA-GL birlikte çalışması masaüstü GL ister; EGL/Wayland'de
    // GStreamer varsayılanı GLES'tir. Yalnız bu süreç için.
    if std::env::var_os("GST_GL_API").is_none() {
        std::env::set_var("GST_GL_API", "opengl3");
    }
    gst::init().expect("gst init");
    std::fs::create_dir_all(&args.out).expect("out dizini");
    // Backend ön denetimi: codec'i bul, adayları fabrika + şablon caps ile süz.
    let codec = detect_codec(&args.input);
    let candidates: Vec<Backend> = match args.hw_backend {
        Some(b) => vec![b],
        None => AUTO_BACKENDS.to_vec(),
    };
    let mut probe = vec![];
    let mut hw_plan = vec![];
    for b in &candidates {
        let r = match codec {
            Some(c) => probe_backend(*b, c, args.hw_path),
            None => Err("codec bulunamadı".into()),
        };
        probe.push(json!({"backend": format!("{b:?}"), "ok": r.is_ok(), "detail": r.clone().unwrap_or_else(|e| e)}));
        // Açık seçimde ön denetim başarısız olsa da denenir (hata gerekçesi raporlansın).
        if r.is_ok() || args.hw_backend.is_some() {
            hw_plan.push(Kind::Hw(*b));
        }
    }
    eprintln!(
        "[yutube] codec={codec:?} backend ön denetimi: {}",
        serde_json::to_string(&probe).unwrap()
    );
    let plan: Vec<Kind> = match args.mode {
        Mode::Auto => hw_plan.iter().copied().chain([Kind::Sw]).collect(),
        Mode::Hw => {
            if hw_plan.is_empty() {
                // Hiç aday yoksa ilk adayı dene: gerekçeli erken hata üretir.
                vec![Kind::Hw(candidates[0])]
            } else {
                hw_plan.clone()
            }
        }
        Mode::Sw => vec![Kind::Sw],
    };
    let rk3588 = is_rk3588();
    let mut attempts = vec![];
    let mut code = 1;
    for (i, kind) in plan.iter().enumerate() {
        let dir = args.out.join(format!("attempt{i}-{}", kind.label()));
        std::fs::create_dir_all(&dir).unwrap();
        eprintln!("[yutube] deneme {i}: {kind:?}");
        let a = attempt_args(&args, *kind, codec, rk3588);
        eprintln!(
            "[yutube] deneme {i}: start_latency={} ms ({}), post_decode_queue={:?} ({})",
            a.start_latency_ms, a.start_latency_source, a.post_dec_queue, a.post_dec_queue_source
        );
        let out = run_attempt(&a, *kind, &dir);
        let (status, reason, rep) = match out {
            Outcome::Eos(r) => ("eos", None, r),
            Outcome::EarlyError(e, r) => ("early-error", Some(e), r),
            Outcome::MidstreamError(e, r) => ("midstream-error", Some(e), r),
            Outcome::Timeout(r) => ("timeout", None, r),
        };
        let _ = std::fs::write(
            dir.join("report.json"),
            serde_json::to_string_pretty(&rep).unwrap(),
        );
        attempts.push(json!({"attempt": i, "kind": format!("{kind:?}"), "status": status, "reason": reason, "dir": dir,
            "start_latency_ms": a.start_latency_ms, "start_latency_source": a.start_latency_source,
            "post_decode_queue": a.post_dec_queue, "post_decode_queue_source": a.post_dec_queue_source}));
        match status {
            "eos" => {
                code = 0;
                break;
            }
            "early-error" if kind.is_hw() && i + 1 < plan.len() => {
                eprintln!(
                    "[yutube] FALLBACK {} -> {}: {}",
                    kind.label(),
                    plan[i + 1].label(),
                    reason.unwrap_or_default()
                );
                continue;
            }
            "midstream-error" => {
                eprintln!(
                    "[yutube] çalışma ortası hata, kurtarma yok: {}",
                    reason.unwrap_or_default()
                );
                code = 3;
                break;
            }
            "timeout" => {
                code = 4;
                break;
            }
            _ => {
                eprintln!("[yutube] hata: {}", reason.unwrap_or_default());
                code = 2;
                break;
            }
        }
    }
    let summary = json!({"mode": format!("{:?}", args.mode), "codec": format!("{codec:?}"),
        "backend_probe": probe, "plan": plan.iter().map(|k| k.label()).collect::<Vec<_>>(),
        "attempts": attempts, "exit_code": code});
    let _ = std::fs::write(
        args.out.join("summary.json"),
        serde_json::to_string_pretty(&summary).unwrap(),
    );
    eprintln!("[yutube] {}", summary);
    std::process::exit(code);
}
