//! The live monitor, the player's side: what only the player can see of a
//! channel's health, written for the interface (`mediabox-tv`, key M on live
//! television) to put beside what only it can see -- the panel.
//!
//! - The broadcast's clock: every chunk of the stream is stamped with the
//!   broadcaster's time (`stamp`); how early the earliest chunk of the last
//!   two seconds came against its stamp is where the broadcast's present is
//!   on the pipeline's clock (`edge_ns`). A picture is live when it is shown
//!   at its PTS on that clock (ISO/IEC 13818-1 2.4.2, STC = PTS).
//! - The sound as it reaches the sound sink: every buffer is to begin where
//!   the one before ended. A gap is sound missing, an overlap sound doubled.
//! - The sound device, from the kernel (`/proc/asound/.../status`): how much
//!   sound was queued at the least (`delay`), and every time the device was
//!   started again (`trigger_time` changed): an underrun (XRUN) recovered by
//!   alsasink, or the device opened again -- either one heard as a break.
//! - The sound clock: the sink plays by the device's clock, slaved to the
//!   pipeline's (`slave-method` resample for PCM, skew for a bitstream).
//!   The pipeline's clock now less the sound clock now is how late the
//!   sound plays against its schedule.
//!
//! - The sound's diagnosis (`sound_diag`): every layer the sound passes
//!   counted apart, the decoded PCM measured before the viewer's volume,
//!   and each loss or silence of 200 ms or more one record of the window
//!   it was in (`INCIDENTS`), with a cause only where the counts show one.
//!
//! Written to `PATH` every `PERIOD`; cumulative counters, the reader takes
//! differences.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

pub const PATH: &str = "/run/mediabox-live/health.json";
/// The sound's incidents, one JSON line each; the older half dropped past
/// `INCIDENTS_BYTES`.
pub const INCIDENTS: &str = "/run/mediabox-live/sound-incidents.jsonl";
const INCIDENTS_BYTES: u64 = 512 << 10;
pub const PERIOD: std::time::Duration = std::time::Duration::from_millis(250);
/// How far back the broadcast's present is looked for.
const EDGE_WINDOW_NS: u64 = 2_000_000_000;
/// A sound buffer this far off where the one before ended is a break: the
/// stream's PTS are 90 kHz exact, the parsers' durations sample-exact.
const AUDIO_TOLERANCE_NS: i64 = 2_000_000;

#[derive(Default)]
pub struct Health {
    edge: Mutex<Edge>,
    audio: Mutex<AudioFlow>,
    /// The pipeline's latency the sinks wait by, this channel's.
    pub latency_ns: AtomicI64,
    /// Pictures the player did not send: late, out of order, not a dma-buf.
    pub video_dropped: AtomicU64,
    /// The sound sink's `ts-offset`, for how early sound reaches it.
    pub audio_offset_ns: AtomicI64,
    lead: Mutex<Lead>,
    /// audiobasesink saying it repaired the sound (`sink_said`), past the
    /// first second of a channel: samples dropped as late, timestamps that
    /// jumped (silence or sound lost between).
    pub sink_late: AtomicU64,
    pub sink_discont: AtomicU64,
    demux: Mutex<DemuxLate>,
    /// The pipeline's base time, ns, for the streaming threads.
    pub base_ns: AtomicU64,
    /// tsdemux's time for a sound PES less the reader's for it, ns: the
    /// worst this channel (`sound_map`).
    map: Mutex<(u64, i64)>,
    map_said: Mutex<u64>,
    /// tsdemux's PES matched to the reader's records (`sound_map`).
    map_match: Mutex<crate::sound_map::SoundMatch>,
    ts: Mutex<Ts>,
    /// Buffers a source refused: the sound's (`route_sound`) and the
    /// stream's; and elements that would not go down. Each said once a
    /// channel on stderr, every one on the timeline.
    pub sound_push_errors: AtomicU64,
    pub ts_push_errors: AtomicU64,
    pub teardown_errors: AtomicU64,
    /// Opens of the sound device that failed under a playing channel
    /// (`Engine::reopen_audio_sink`), each attempt; and whether the device
    /// is given up on -- every attempt failed, no sound until it is asked
    /// open again.
    pub sink_open_failures: AtomicU64,
    pub sink_given_up: AtomicBool,
    push_said: Mutex<(u64, u8)>,
    sound: Mutex<crate::sound_diag::Diag>,
    /// The sound device was opened by us and has not started since: its next
    /// start is ours, however long the first sound took to come, not an XRUN.
    /// (By the time since the open, 1.5 s, a reload during a channel change
    /// was called an XRUN: the first sound came 2.5 s on, the PCM going OPEN
    /// -> RUNNING with no XRUN state, one trigger_time. FAZ 2E, 10 of 10.)
    /// The first open is not counted: its start is not a restart.
    opened_not_started: AtomicBool,
    /// Pictures the plane gave back because the interface still held every
    /// buffer (`plane::Plane::dropped_full`), set by the reporter.
    pub plane_full_dropped: AtomicU64,
}


/// The transport stream reader's counts (`es::Counts`): the channels before
/// this one summed, and this one's; each kind of event said once a channel.
#[derive(Default)]
struct Ts {
    generation: u64,
    before: crate::es::Counts,
    now: crate::es::Counts,
    state: Option<crate::es::SoundState>,
    /// The sound's codec as its PMT names it.
    codec: Option<crate::es::Codec>,
    told: u32,
}

/// One bit per kind of `es::Event`, for saying each once a channel.
fn kind(event: &crate::es::Event) -> u32 {
    use crate::es::Event::*;
    1 << match event {
        TransportError { .. } => 0,
        Scrambled { .. } => 1,
        ContinuityLoss { .. } => 2,
        DuplicateMismatch { .. } => 3,
        Duplicate { .. } => 4,
        ExcessiveDuplicate { .. } => 5,
        MalformedAdaptation { .. } => 6,
        MalformedPes { .. } => 7,
        ForeignPes { .. } => 8,
        InvalidTimestamp { .. } => 9,
        AnnouncedDiscontinuity { .. } => 10,
        TimeBaseDiscontinuity { .. } => 11,
        Recovered { .. } => 12,
        PsiError { .. } => 13,
        PmtVersion { .. } => 14,
        PcrPidChanged { .. } => 15,
        SoundReset { .. } => 16,
        SoundChosen { .. } => 17,
        ChoiceRefused { .. } => 18,
    }
}

/// How far behind its PTS each stream comes out of the demultiplexer, this
/// channel's worst: the least latency the sinks can wait by and still have
/// it before its time (a sound PES comes out only once the next one starts).
#[derive(Default)]
struct DemuxLate {
    generation: u64,
    audio: Option<i64>,
    video: Option<i64>,
}

/// How long before it plays a sound buffer reached the sink.
#[derive(Default)]
struct Lead {
    least: Option<i64>,
    /// Buffers that came after their time: the device played silence for
    /// them and the sink then dropped them.
    late: u64,
}

#[derive(Default)]
struct Edge {
    generation: u64,
    /// (arrived, arrived - stamp), ns on the running time.
    window: VecDeque<(u64, i64)>,
}

#[derive(Default)]
struct AudioFlow {
    generation: u64,
    /// When this channel's first sound came.
    since: Option<std::time::Instant>,
    end_ns: Option<u64>,
    buffers: u64,
    gaps: u64,
    gap_ns: u64,
    overlaps: u64,
    overlap_ns: u64,
}

impl Health {
    /// A sound buffer reached the sink `lead` ns before it is to play
    /// (its running time + latency + offset, less the running time now).
    pub fn audio_lead(&self, lead: i64) {
        let settled = self.settled();
        let mut l = self.lead.lock().unwrap_or_else(|p| p.into_inner());
        l.least = Some(l.least.map_or(lead, |x| x.min(lead)));
        if lead < 0 && settled {
            l.late += 1;
            self.sound().c.sink_behind += 1;
            mediabox_core::timeline!("audio-late", "lead_ms={:.1}", lead as f64 / 1e6);
            eprintln!("mediabox-live: ses çalınacağı andan {:.1} ms sonra geldi", -lead as f64 / 1e6);
        }
    }

    /// Past the first second of the channel's sound: what the sink does
    /// with a channel's first buffers (clipping to the segment, the first
    /// resync) is its start, not a break.
    fn settled(&self) -> bool {
        self.audio.lock().unwrap_or_else(|p| p.into_inner()).since.is_some_and(|at| at.elapsed() >= std::time::Duration::from_secs(1))
    }

    /// One of audiobasesink's own debug lines, from `gst::log` (only those
    /// of `gst_audio_base_sink_render` and `..._get_alignment` reach here).
    pub fn sink_said(&self, message: &str) {
        if !self.settled() {
            return;
        }
        if message.starts_with("dropping late sample") {
            self.sink_late.fetch_add(1, Ordering::Relaxed);
            self.sound().c.sink_late += 1;
            mediabox_core::timeline!("audio-sink-late", "");
            eprintln!("mediabox-live: ses aygıtı geç örnek attı (duyulur kesik)");
        } else if message.starts_with("Unexpected discontinuity") {
            self.sink_discont.fetch_add(1, Ordering::Relaxed);
            // How far the sink jumped to resync, as it says: each one
            // classified, one of an event's length recorded.
            let incident = self.sound().sink_discont(mediabox_core::timeline::now_ns(), crate::sound_diag::discont_ns(message));
            self.incidents(incident.into_iter().collect());
            mediabox_core::timeline!("audio-sink-discont", "{message}");
            eprintln!("mediabox-live: ses aygıtı: {message}");
        }
    }

    /// A buffer of channel `generation` left the demultiplexer `late` ns
    /// after its PTS on the running time.
    pub fn demuxed(&self, generation: u64, audio: bool, late: i64) {
        let mut d = self.demux.lock().unwrap_or_else(|p| p.into_inner());
        if d.generation != generation {
            *d = DemuxLate { generation, ..DemuxLate::default() };
        }
        let worst = if audio { &mut d.audio } else { &mut d.video };
        if worst.is_none_or(|w| late > w) {
            *worst = Some(late);
            mediabox_core::timeline!("demux-late", "gen={generation} kind={} ms={:.1}", if audio { "audio" } else { "video" }, late as f64 / 1e6);
        }
    }

    /// tsdemux put a sound PES `diff` ns from where the reader put it. The
    /// first two seconds of a channel are left out: tsdemux's first PES and
    /// the reader's first whole one are not the same PES. Said on the
    /// timeline once a second, the worst kept for the report.
    pub fn sound_map(&self, diff: i64) {
        let generation = self.demux.lock().unwrap_or_else(|p| p.into_inner()).generation;
        let since = self.audio.lock().unwrap_or_else(|p| p.into_inner()).since;
        if since.is_none_or(|at| at.elapsed() < std::time::Duration::from_secs(2)) {
            return;
        }
        let mut m = self.map.lock().unwrap_or_else(|p| p.into_inner());
        if m.0 != generation {
            *m = (generation, 0);
        }
        if diff.abs() > m.1.abs() {
            m.1 = diff;
        }
        let now = mediabox_core::timeline::now_ns();
        let mut said = self.map_said.lock().unwrap_or_else(|p| p.into_inner());
        if now >= *said + 1_000_000_000 {
            *said = now;
            mediabox_core::timeline!("sound-map", "gen={generation} diff_us={}", diff / 1000);
        }
    }

    /// The reader's record of a sound PES start: what of tsdemux waited for
    /// it is measured now.
    pub fn sound_start(&self, generation: u64, at: u64) {
        let diffs = self.map_match.lock().unwrap_or_else(|p| p.into_inner()).reader(generation, at, mediabox_core::timeline::now_ns());
        for diff in diffs {
            self.sound_map(diff);
        }
    }

    /// tsdemux's sound PES at running time `theirs`: measured against the
    /// reader's record of it, or left waiting for that.
    pub fn sound_demuxed(&self, generation: u64, theirs: u64) {
        let (diff, unmatched) = {
            let mut m = self.map_match.lock().unwrap_or_else(|p| p.into_inner());
            let before = m.unmatched;
            let diff = m.demux(generation, theirs, mediabox_core::timeline::now_ns());
            (diff, (m.unmatched > before).then(|| m.last_unmatched.clone()).flatten())
        };
        if let Some(diff) = diff {
            self.sound_map(diff);
        }
        if let Some((theirs, ours)) = unmatched {
            mediabox_core::timeline!("sound-map-unmatched", "gen={generation} theirs={theirs}");
            if let Some(evidence) = crate::evidence::get() {
                evidence.map(generation, theirs, ours);
            }
        }
    }

    /// A source of channel `generation` refused a buffer (`what`: "sound" or
    /// "ts"). A source being taken down refuses with FLUSHING or EOS; that is
    /// counted too, the reason with it.
    pub fn push_failed(&self, generation: u64, what: &str, error: gst::FlowError) {
        let counter = if what == "sound" { &self.sound_push_errors } else { &self.ts_push_errors };
        counter.fetch_add(1, Ordering::Relaxed);
        mediabox_core::timeline!("push-failed", "gen={generation} what={what} error={error:?}");
        let bit = if what == "sound" { 1 } else { 2 };
        let mut said = self.push_said.lock().unwrap_or_else(|p| p.into_inner());
        if said.0 != generation {
            *said = (generation, 0);
        }
        if said.1 & bit == 0 {
            said.1 |= bit;
            eprintln!("mediabox-live: {what} kaynağı tamponu reddetti: {error:?} (kanalda ilk; sayısı health.json)");
        }
    }

    /// An element of a part being taken down would not go down.
    pub fn teardown_failed(&self, what: &str) {
        self.teardown_errors.fetch_add(1, Ordering::Relaxed);
        mediabox_core::timeline!("teardown-failed", "{what}");
        eprintln!("mediabox-live: söküm hatası: {what}");
    }

    /// What the transport stream reader saw in a piece of channel
    /// `generation`, and its counts so far. Every event goes on the
    /// timeline; the first of each kind in a channel, and the sound's state
    /// when it changes, on stderr -- no more, however broken the stream.
    pub fn ts(&self, generation: u64, events: &[crate::es::Event], counts: crate::es::Counts, state: Option<crate::es::SoundState>, codec: Option<crate::es::Codec>) {
        let mut ts = self.ts.lock().unwrap_or_else(|p| p.into_inner());
        if ts.generation != generation {
            ts.before = ts.before.plus(&ts.now);
            ts.now = crate::es::Counts::default();
            ts.generation = generation;
            ts.state = None;
            ts.told = 0;
        }
        ts.now = counts;
        ts.codec = codec;
        {
            use crate::es::Event::*;
            let mut d = self.sound();
            d.context.codec = codec.map(|c| c.name());
            for event in events {
                let pid = d.context.pid;
                let on_sound = |p: &u16| pid.is_none_or(|sound| sound == *p);
                match event {
                    TransportError { pid } if on_sound(pid) => d.c.ts_tei += 1,
                    ContinuityLoss { pid, .. } | DuplicateMismatch { pid } if on_sound(pid) => d.c.ts_cc_loss += 1,
                    Duplicate { pid } | ExcessiveDuplicate { pid } if on_sound(pid) => d.c.ts_duplicate += 1,
                    AnnouncedDiscontinuity { pid } if on_sound(pid) => d.c.ts_discontinuity += 1,
                    SoundReset { pid, .. } => {
                        d.c.ts_sound_resets += 1;
                        d.context.pid = Some(*pid);
                    }
                    _ => {}
                }
            }
        }
        for event in events {
            mediabox_core::timeline!("ts", "gen={generation} {event:?}");
            let bit = kind(event);
            if ts.told & bit == 0 {
                ts.told |= bit;
                eprintln!("mediabox-live: yayın akışı: {event:?} (kanalda ilk; sayıları health.json \"ts\")");
            }
        }
        if state != ts.state {
            if let Some(state) = state.filter(|s| *s != crate::es::SoundState::Playing) {
                eprintln!("mediabox-live: ses verilmiyor: {}", state.name());
            }
            mediabox_core::timeline!("sound-state", "gen={generation} state={}", state.map_or("none", |s| s.name()));
            ts.state = state;
        }
    }

    /// A chunk of channel `generation` arrived at `arrived` with the stamp
    /// `at` (both running time, ns).
    pub fn chunk(&self, generation: u64, arrived: u64, at: u64) {
        let mut edge = self.edge.lock().unwrap_or_else(|p| p.into_inner());
        if edge.generation != generation {
            edge.generation = generation;
            edge.window.clear();
        }
        edge.window.push_back((arrived, arrived as i64 - at as i64));
        while edge.window.front().is_some_and(|&(t, _)| t + EDGE_WINDOW_NS < arrived) {
            edge.window.pop_front();
        }
    }

    fn edge_ns(&self) -> Option<i64> {
        let edge = self.edge.lock().unwrap_or_else(|p| p.into_inner());
        edge.window.iter().map(|&(_, d)| d).min()
    }

    fn sound(&self) -> std::sync::MutexGuard<'_, crate::sound_diag::Diag> {
        self.sound.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The arrivals stepped later and the clock with them (`stamp`).
    pub fn clock_stepped(&self) {
        self.diagnose(|d| d.c.ts_arrival_steps += 1);
    }

    /// Every layer's sound counters, for the clock probe.
    pub fn probe_counters(&self) -> serde_json::Value {
        self.diagnose(|d| d.c.json())
    }

    /// Run `f` on the diagnosis and say what incidents came of it.
    pub fn diagnose<T>(&self, f: impl FnOnce(&mut crate::sound_diag::Diag) -> T) -> T {
        f(&mut self.sound())
    }

    /// Incidents: on the timeline, in `INCIDENTS`, and on stderr if the
    /// viewer would hear it -- one line each, of an event 200 ms or longer.
    pub fn incidents(&self, incidents: Vec<crate::sound_diag::Incident>) {
        for incident in incidents {
            let json = incident.json();
            mediabox_core::timeline!("sound-incident", "{json}");
            if let Some(evidence) = crate::evidence::get() {
                evidence.request(incident.kind.name(), incident.start_ns, incident.end_ns.unwrap_or(incident.start_ns), json.clone());
            }
            if incident.alarm {
                eprintln!(
                    "mediabox-live: ses olayı: {} {:.0} ms, neden {} (ayrıntı {INCIDENTS})",
                    incident.kind.name(),
                    incident.duration_ns as f64 / 1e6,
                    incident.cause.name()
                );
            }
            append_incident(&json);
        }
    }

    /// A buffer of decoded PCM of channel `generation`, before the volume.
    pub fn pcm(&self, generation: u64, format: Result<crate::sound_diag::PcmFormat, &'static str>, pts: Option<u64>, declared: Option<u64>, discont: bool, data: &[u8]) {
        let now = mediabox_core::timeline::now_ns();
        let incidents = self.sound().pcm(now, generation, format, pts, declared, discont, data);
        self.incidents(incidents);
    }

    /// The viewer's volume or mute.
    pub fn user(&self, gain: f64, muted: bool) {
        let incident = self.sound().user(mediabox_core::timeline::now_ns(), gain, muted);
        self.incidents(incident.into_iter().collect());
    }

    /// The sound device opened by us: on `device`, for `why`.
    pub fn sink_opened(&self, device: Option<String>, why: &str) {
        self.opened_not_started.store(why != "start", Ordering::Relaxed);
        mediabox_core::timeline!("sound-route", "why={why} device={device:?}");
        let mut d = self.sound();
        if why == "mode" {
            d.format_change(device);
        } else if why != "start" {
            d.route(device);
        } else {
            d.context.route = device;
        }
    }

    /// A sound buffer of channel `generation` on its way into the sink.
    pub fn audio(&self, generation: u64, pts: u64, duration: Option<u64>) {
        let mut flow = self.audio.lock().unwrap_or_else(|p| p.into_inner());
        if flow.generation != generation {
            // Counters run on; where the next buffer is to begin does not.
            flow.generation = generation;
            flow.end_ns = None;
            flow.since = Some(std::time::Instant::now());
        }
        flow.buffers += 1;
        if let Some(end) = flow.end_ns {
            let off = pts as i64 - end as i64;
            if off > AUDIO_TOLERANCE_NS {
                flow.gaps += 1;
                flow.gap_ns += off as u64;
                self.sink_off(off);
                mediabox_core::timeline!("audio-gap", "gen={generation} pts={pts} ms={:.1}", off as f64 / 1e6);
                eprintln!("mediabox-live: ses akışında {:.1} ms boşluk (pts {pts})", off as f64 / 1e6);
            } else if off < -AUDIO_TOLERANCE_NS {
                self.sink_off(off);
                flow.overlaps += 1;
                flow.overlap_ns += off.unsigned_abs();
                mediabox_core::timeline!("audio-overlap", "gen={generation} pts={pts} ms={:.1}", -off as f64 / 1e6);
                eprintln!("mediabox-live: ses akışında {:.1} ms örtüşme (pts {pts})", -off as f64 / 1e6);
            }
        }
        flow.end_ns = duration.map(|d| pts + d);
        self.sound().c.sink_buffers += 1;
    }

    fn sink_off(&self, off: i64) {
        let incident = self.sound().sink_off(mediabox_core::timeline::now_ns(), off);
        self.incidents(incident.into_iter().collect());
    }
}

/// One incident into `INCIDENTS`; past its bound the older half goes.
fn append_incident(json: &serde_json::Value) {
    use std::io::Write;
    let path = std::path::Path::new(INCIDENTS);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > INCIDENTS_BYTES)
        && let Ok(text) = std::fs::read_to_string(path)
    {
        let lines: Vec<&str> = text.lines().collect();
        let kept = lines[lines.len() / 2..].join("\n");
        let _ = std::fs::write(path, kept + "\n");
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{json}");
    }
}

/// The sound device's status in the kernel.
#[derive(Default)]
pub struct Device {
    path: Option<std::path::PathBuf>,
    params: Option<std::path::PathBuf>,
    trigger: Option<String>,
    pub restarts: u64,
    /// Of those, the ones the diagnosis has been told of.
    pub restarts_told: u64,
    /// Least sound queued in the device since the last report, frames.
    least: Option<u64>,
    rate: u64,
    buffer: u64,
    running: bool,
}

impl Device {
    /// For the ALSA name the sink opens ("hdmi:CARD=rockchiphdmi0,DEV=0",
    /// "hw:1,0"). `number`: the kernel's for that PCM, where the name does
    /// not have it.
    pub fn for_name(name: &str, number: Option<u32>) -> Self {
        let (card, dev) = card_and_device(name);
        let dev = number.or(dev);
        let Some(card) = card else { return Self::default() };
        let base = std::path::PathBuf::from(format!("/proc/asound/{card}/pcm{}p/sub0", dev.unwrap_or(0)));
        Self { path: Some(base.join("status")), params: Some(base.join("hw_params")), ..Self::default() }
    }

    /// The device's state for the clock probe: restarts, least queued
    /// since the last report (frames), rate, buffer.
    pub fn probe(&self) -> serde_json::Value {
        serde_json::json!({ "restarts": self.restarts, "least": self.least, "rate": self.rate, "buffer": self.buffer, "running": self.running })
    }

    /// Read the status once; often (every few ms), as a queue running low
    /// lasts a moment.
    pub fn sample(&mut self) {
        let Some(path) = &self.path else { return };
        let Ok(text) = std::fs::read_to_string(path) else {
            self.running = false;
            return;
        };
        let field = |name: &str| {
            text.lines().find_map(|line| line.strip_prefix(name).map(|rest| rest.trim_start_matches([' ', ':', '\t']).trim().to_string()))
        };
        self.running = field("state").is_some_and(|s| s == "RUNNING");
        if !self.running {
            return;
        }
        if let Some(trigger) = field("trigger_time") {
            if self.trigger.as_ref().is_some_and(|t| *t != trigger) {
                self.restarts += 1;
                mediabox_core::timeline!("audio-restart", "trigger={trigger}");
                eprintln!("mediabox-live: ses aygıtı yeniden başladı (XRUN ya da yeniden açılış), trigger_time {trigger}");
            }
            self.trigger = Some(trigger);
        }
        if let Some(delay) = field("delay").and_then(|d| d.parse::<u64>().ok()) {
            self.least = Some(self.least.map_or(delay, |l| l.min(delay)));
        }
        if self.rate == 0
            && let Some(params) = self.params.as_ref().and_then(|p| std::fs::read_to_string(p).ok())
        {
            let value = |name: &str| {
                params.lines().find_map(|l| l.strip_prefix(name)).and_then(|r| r.trim_start_matches([' ', ':']).split_whitespace().next()?.parse::<u64>().ok())
            };
            self.rate = value("rate").unwrap_or(0);
            self.buffer = value("buffer_size").unwrap_or(0);
        }
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn status_path(&self) -> Option<&std::path::Path> {
        self.path.as_deref()
    }

    /// The least queued since the report before, ms, without taking it.
    fn least_ms(&self) -> Option<f64> {
        let least = self.least?;
        (self.rate > 0).then(|| least as f64 * 1000.0 / self.rate as f64)
    }

    fn take_least_ms(&mut self) -> Option<f64> {
        let least = self.least.take()?;
        (self.rate > 0).then(|| least as f64 * 1000.0 / self.rate as f64)
    }
}

fn card_and_device(name: &str) -> (Option<String>, Option<u32>) {
    let rest = name.split_once(':').map_or(name, |(_, rest)| rest);
    let mut card = None;
    let mut dev = None;
    for (i, part) in rest.split(',').enumerate() {
        match part.split_once('=') {
            Some(("CARD", v)) => card = Some(v.to_string()),
            Some(("DEV", v)) => dev = v.parse().ok(),
            Some(_) => {}
            None if i == 0 => card = Some(part.to_string()),
            None if i == 1 => dev = part.parse().ok(),
            None => {}
        }
    }
    // A card by number is /proc/asound/cardN.
    let card = card.map(|c| if c.chars().all(|ch| ch.is_ascii_digit()) { format!("card{c}") } else { c });
    (card, dev)
}

/// What is written for the interface.
pub struct Report {
    /// The opening gate of the channel (`gate::Gate::snapshot`).
    pub gate: serde_json::Value,
    /// Where each channel's pictures ended (`ledger`).
    pub ledger: serde_json::Value,
    /// The sound clock's controller (`audio_clock::Stats`).
    pub audio_clock: serde_json::Value,
    /// The process's CPU, memory and queues (`process`).
    pub process: serde_json::Value,
    pub at_ns: u64,
    pub generation: u64,
    /// The broadcast's present on the running time is the stamp plus this.
    pub edge_ns: Option<i64>,
    /// A picture of PTS p is due at base + p + this (latency + offset).
    pub video_due_ns: i64,
    /// A sound sample of PTS p plays at base + p + this + audio_late_ns.
    pub audio_due_ns: i64,
    /// Pipeline clock now less the sound clock now: how late the sound
    /// device plays against its schedule. None: no sound playing.
    pub audio_late_ns: Option<i64>,
    pub audio_buffers: u64,
    pub audio_gaps: u64,
    pub audio_gap_ms: f64,
    pub audio_overlaps: u64,
    pub audio_overlap_ms: f64,
    pub audio_restarts: u64,
    /// Least sound queued in the device since the report before, ms.
    pub audio_queue_least_ms: Option<f64>,
    pub audio_queue_ms: Option<f64>,
    pub video_dropped: u64,
    pub audio_lead_least_ms: Option<f64>,
    pub audio_late: u64,
    pub sink_late: u64,
    pub sink_discont: u64,
    pub audio_demux_late_ms: Option<f64>,
    pub video_demux_late_ms: Option<f64>,
    pub sound_map_ms: f64,
    /// tsdemux's sound PES matched to the reader's, left unmatched (never
    /// measured against another PES), and waiting: every channel so far.
    pub sound_map_matched: u64,
    pub sound_map_unmatched: u64,
    pub sound_map_pending: u64,
    /// The transport stream reader's counts, every channel so far.
    pub ts: crate::es::Counts,
    /// The sound against its PMT (`es::SoundState`), this channel's.
    pub sound_state: &'static str,
    pub sound_codec: Option<&'static str>,
    pub sound_push_errors: u64,
    pub ts_push_errors: u64,
    pub teardown_errors: u64,
    pub sink_open_failures: u64,
    /// "open", or "given-up": the sound device could not be opened again.
    pub sound_device: &'static str,
    /// The sound's diagnosis (`sound_diag::Diag::json`) and its incidents.
    pub sound: serde_json::Value,
    pub sound_incidents: u64,
    pub plane_full_dropped: u64,
}

impl Health {
    pub fn report(
        &self,
        generation: u64,
        video_due_ns: i64,
        audio_due_ns: i64,
        audio_late_ns: Option<i64>,
        device: &mut Device,
    ) -> Report {
        let (lead_least, late) = {
            let mut l = self.lead.lock().unwrap_or_else(|p| p.into_inner());
            (l.least.take(), l.late)
        };
        // Read on its own: a guard taken inside the struct below would live
        // to the end of it, and a second lock of the same mutex there waited
        // on the first for ever -- and the demultiplexer with it (2026-11-02).
        let (audio_demux_late, video_demux_late) = {
            let d = self.demux.lock().unwrap_or_else(|p| p.into_inner());
            (d.audio, d.video)
        };
        let map_diff = self.map.lock().unwrap_or_else(|p| p.into_inner()).1;
        let (map_matched, map_unmatched, map_pending) = {
            let mut m = self.map_match.lock().unwrap_or_else(|p| p.into_inner());
            m.expire(mediabox_core::timeline::now_ns());
            (m.matched, m.unmatched, m.pending() as u64)
        };
        let (ts, sound_state, sound_codec) = {
            let t = self.ts.lock().unwrap_or_else(|p| p.into_inner());
            (t.before.plus(&t.now), t.state.map_or("none", |s| s.name()), t.codec.map(|c| c.name()))
        };
        let (sound, sound_incidents) = {
            let now = mediabox_core::timeline::now_ns();
            let mut incidents = Vec::new();
            let mut d = self.sound();
            if d.context.generation != generation {
                d.new_channel(generation, now);
            }
            while device.restarts_told < device.restarts {
                device.restarts_told += 1;
                let ours = self.opened_not_started.swap(false, Ordering::Relaxed);
                incidents.push(d.device_restart(now, ours));
            }
            d.c.video_dropped = self.video_dropped.load(Ordering::Relaxed);
            d.c.plane_full_dropped = self.plane_full_dropped.load(Ordering::Relaxed);
            let playing = sound_state != "absent-from-pmt";
            incidents.extend(d.tick(now, playing, device.least_ms()));
            let json = d.json(now);
            let count = d.incidents;
            drop(d);
            self.incidents(incidents);
            (json, count)
        };
        let flow = self.audio.lock().unwrap_or_else(|p| p.into_inner());
        Report {
            gate: serde_json::Value::Null,
            ledger: serde_json::Value::Null,
            audio_clock: serde_json::Value::Null,
            process: serde_json::Value::Null,
            sound,
            sound_incidents,
            plane_full_dropped: self.plane_full_dropped.load(Ordering::Relaxed),
            sound_map_ms: map_diff as f64 / 1e6,
            sound_map_matched: map_matched,
            sound_map_unmatched: map_unmatched,
            sound_map_pending: map_pending,
            ts,
            sound_state,
            sound_codec,
            sound_push_errors: self.sound_push_errors.load(Ordering::Relaxed),
            ts_push_errors: self.ts_push_errors.load(Ordering::Relaxed),
            teardown_errors: self.teardown_errors.load(Ordering::Relaxed),
            sink_open_failures: self.sink_open_failures.load(Ordering::Relaxed),
            sound_device: if self.sink_given_up.load(Ordering::Relaxed) { "given-up" } else { "open" },
            audio_lead_least_ms: lead_least.map(|l| l as f64 / 1e6),
            audio_late: late,
            sink_late: self.sink_late.load(Ordering::Relaxed),
            sink_discont: self.sink_discont.load(Ordering::Relaxed),
            audio_demux_late_ms: audio_demux_late.map(|l| l as f64 / 1e6),
            video_demux_late_ms: video_demux_late.map(|l| l as f64 / 1e6),
            at_ns: mediabox_core::timeline::now_ns(),
            generation,
            edge_ns: self.edge_ns(),
            video_due_ns,
            audio_due_ns,
            audio_late_ns,
            audio_buffers: flow.buffers,
            audio_gaps: flow.gaps,
            audio_gap_ms: flow.gap_ns as f64 / 1e6,
            audio_overlaps: flow.overlaps,
            audio_overlap_ms: flow.overlap_ns as f64 / 1e6,
            audio_restarts: device.restarts,
            audio_queue_least_ms: device.take_least_ms(),
            audio_queue_ms: (device.rate > 0).then(|| device.buffer as f64 * 1000.0 / device.rate as f64),
            video_dropped: self.video_dropped.load(Ordering::Relaxed),
        }
    }
}

/// The counts that are faults, as they stood when channel `generation`
/// started (its first report), and this channel's share of them.
fn this_channel(r: &Report) -> serde_json::Value {
    static START: Mutex<Option<(u64, [u64; 10])>> = Mutex::new(None);
    let now = [
        r.audio_gaps,
        r.audio_overlaps,
        r.audio_late,
        r.sink_late,
        r.sink_discont,
        r.audio_restarts,
        r.sound_incidents,
        r.video_dropped,
        r.plane_full_dropped,
        r.ts.cc_loss,
    ];
    let mut start = START.lock().unwrap_or_else(|p| p.into_inner());
    if start.is_none_or(|(generation, _)| generation != r.generation) {
        *start = Some((r.generation, now));
    }
    let base = start.map_or(now, |(_, base)| base);
    let d = |i: usize| now[i].saturating_sub(base[i]);
    serde_json::json!({
        "generation": r.generation,
        "audio_gaps": d(0), "audio_overlaps": d(1), "audio_late": d(2), "sink_late": d(3),
        "sink_discont": d(4), "audio_restarts": d(5), "sound_incidents": d(6),
        "video_dropped": d(7), "plane_full_dropped": d(8), "cc_loss": d(9),
    })
}

pub fn write(report: &Report) {
    let r = report;
    let mut json = serde_json::json!({
        "at_ns": r.at_ns, "generation": r.generation, "edge_ns": r.edge_ns,
        "video_due_ns": r.video_due_ns, "audio_due_ns": r.audio_due_ns, "audio_late_ns": r.audio_late_ns,
        "audio_buffers": r.audio_buffers, "audio_gaps": r.audio_gaps, "audio_gap_ms": r.audio_gap_ms,
        "audio_overlaps": r.audio_overlaps, "audio_overlap_ms": r.audio_overlap_ms,
        "audio_restarts": r.audio_restarts, "audio_queue_least_ms": r.audio_queue_least_ms,
        "audio_queue_ms": r.audio_queue_ms, "video_dropped": r.video_dropped,
        "audio_lead_least_ms": r.audio_lead_least_ms, "audio_late": r.audio_late,
        "sink_late": r.sink_late, "sink_discont": r.sink_discont,
        "audio_demux_late_ms": r.audio_demux_late_ms, "video_demux_late_ms": r.video_demux_late_ms,
        "sound_map_ms": r.sound_map_ms, "sound_map_matched": r.sound_map_matched,
        "sound_map_unmatched": r.sound_map_unmatched, "sound_map_pending": r.sound_map_pending,
        "sound_state": r.sound_state, "sound_codec": r.sound_codec,
    });
    // Apart: in one json! the macro runs past its recursion limit.
    json["ts"] = serde_json::json!({
            "tei": r.ts.tei, "scrambled": r.ts.scrambled, "cc_loss": r.ts.cc_loss,
            "duplicate": r.ts.duplicate, "duplicate_excess": r.ts.duplicate_excess,
            "adaptation_bad": r.ts.adaptation_bad, "pes_bad": r.ts.pes_bad, "pes_foreign": r.ts.pes_foreign,
            "timestamp_bad": r.ts.timestamp_bad, "discontinuity_announced": r.ts.discontinuity_announced,
            "timebase_discontinuity": r.ts.timebase_discontinuity, "recovered": r.ts.recovered,
            "pid_reset": r.ts.pid_reset, "pmt_changes": r.ts.pmt_changes,
            "pcr_pid_changes": r.ts.pcr_pid_changes, "psi_bad": r.ts.psi_bad,
            "chosen": r.ts.chosen, "choice_refused": r.ts.choice_refused,
        });
    json["sound_push_errors"] = r.sound_push_errors.into();
    json["ts_push_errors"] = r.ts_push_errors.into();
    json["teardown_errors"] = r.teardown_errors.into();
    json["sink_open_failures"] = r.sink_open_failures.into();
    json["sound_device"] = r.sound_device.into();
    json["sound"] = r.sound.clone();
    json["plane_full_dropped"] = r.plane_full_dropped.into();
    json["gate"] = r.gate.clone();
    json["ledger"] = r.ledger.clone();
    json["audio_clock"] = r.audio_clock.clone();
    json["process"] = r.process.clone();
    // Every count above runs for the life of the process, through every
    // channel change: a fault is never taken back by the next channel.
    // This channel's own share is apart, from where they stood at its start.
    json["counts_are"] = "since-start".into();
    json["this_channel"] = this_channel(r);
    let Ok(json) = serde_json::to_vec(&json) else { return };
    let path = std::path::Path::new(PATH);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let temporary = path.with_extension("json.tmp");
    if std::fs::write(&temporary, json).is_ok() {
        let _ = std::fs::rename(&temporary, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first start after we opened the device is ours, however long the
    /// first sound took; any other start is an XRUN, however soon after.
    #[test]
    fn the_first_start_after_an_open_is_not_an_xrun() {
        let health = Health::default();
        let mut device = Device::default();
        let xruns = |health: &Health| health.sound().c.alsa_xruns;
        health.sink_opened(Some("hw:1,0".into()), "start");
        device.restarts = 1;
        health.report(1, 0, 0, None, &mut device);
        assert_eq!(xruns(&health), 1, "started again with no open of ours");
        health.sink_opened(Some("hw:1,0".into()), "reopen");
        // A channel change under it: the first sound 2.5 s on, on the Plus.
        std::thread::sleep(std::time::Duration::from_millis(1_600));
        device.restarts = 2;
        health.report(1, 0, 0, None, &mut device);
        assert_eq!(xruns(&health), 1, "the reopened device's first start");
        device.restarts = 3;
        health.report(1, 0, 0, None, &mut device);
        assert_eq!(xruns(&health), 2, "the start after that");
    }

    #[test]
    fn alsa_names_find_their_proc_status() {
        assert_eq!(card_and_device("hdmi:CARD=rockchiphdmi0,DEV=0"), (Some("rockchiphdmi0".into()), Some(0)));
        assert_eq!(card_and_device("hw:1,0"), (Some("card1".into()), Some(0)));
        assert_eq!(card_and_device("hdmi:CARD=rockchiphdmi0,DEV=0,AES0=0x06"), (Some("rockchiphdmi0".into()), Some(0)));
    }

    #[test]
    fn a_missing_sound_buffer_is_a_gap_and_a_doubled_one_an_overlap() {
        let health = Health::default();
        health.audio(1, 0, Some(24_000_000));
        health.audio(1, 24_000_000, Some(24_000_000));
        health.audio(1, 72_000_000, Some(24_000_000));
        health.audio(1, 80_000_000, Some(24_000_000));
        let flow = health.audio.lock().unwrap();
        assert_eq!((flow.gaps, flow.gap_ns, flow.overlaps, flow.overlap_ns), (1, 24_000_000, 1, 16_000_000));
    }
}

/// Faults made on purpose to show the monitor sees them, and only for that:
/// MEDIABOX_LIVE_FAULT, comma-separated -- `skip=N` leaves out every Nth
/// picture, `audio-drop=N` every Nth sound buffer, `audio-stall=MS` holds
/// the sound for MS every five seconds, `video-late=MS` / `audio-late=MS`
/// shift a sink; for the sound's diagnosis, one fault a layer:
/// `ts-drop=N` every Nth packet of the sound's PID kept from the reader,
/// `pts-jump=MS` a frame's PTS moved on by MS every ten seconds,
/// `pcm-zero=MS` MS of the decoder's output made zero every ten seconds.
/// Unset, none. Only a build with the `fault-injection` feature reads it;
/// a product build has `Faults::NONE` as a constant, so its branches go.
#[derive(Default, Debug, Clone, Copy)]
pub struct Faults {
    pub skip: u64,
    pub audio_drop: u64,
    pub audio_stall_ms: u64,
    pub video_late_ms: i64,
    pub audio_late_ms: i64,
    pub ts_drop: u64,
    pub pts_jump_ms: u64,
    pub pcm_zero_ms: u64,
    /// A plan's device opened ahead of its turn said not to open.
    pub prepare_fail: bool,
    /// ... said open this much later than it did.
    pub prepare_delay_ms: u64,
    /// The end of a sound part playing out before a plan's part, held this
    /// long at the selector: the plan's deadline before the part's turn.
    pub hold_eos_ms: u64,
    /// After a plan's part took the sound, an open of the device asked for
    /// before it, come late.
    pub stale_reopen: bool,
}

impl Faults {
    /// A compile-time constant, so a product build's fault branches are
    /// gone even where the faults are read from a closure's captures.
    pub const ON: bool = cfg!(feature = "fault-injection");

    #[cfg(not(feature = "fault-injection"))]
    pub const NONE: Self = Self {
        skip: 0,
        audio_drop: 0,
        audio_stall_ms: 0,
        video_late_ms: 0,
        audio_late_ms: 0,
        ts_drop: 0,
        pts_jump_ms: 0,
        pcm_zero_ms: 0,
        prepare_fail: false,
        prepare_delay_ms: 0,
        hold_eos_ms: 0,
        stale_reopen: false,
    };

    #[cfg(not(feature = "fault-injection"))]
    #[inline(always)]
    pub fn get(_: &std::sync::OnceLock<Self>) -> Self {
        Self::NONE
    }

    #[cfg(feature = "fault-injection")]
    pub fn get(cell: &std::sync::OnceLock<Self>) -> Self {
        *cell.get_or_init(Self::from_env)
    }

    #[cfg(feature = "fault-injection")]
    fn from_env() -> Self {
        let mut f = Self::default();
        let Ok(spec) = std::env::var("MEDIABOX_LIVE_FAULT") else { return f };
        for part in spec.split(',') {
            let Some((k, v)) = part.split_once('=') else { continue };
            let n = v.trim().parse::<i64>().unwrap_or(0);
            match k.trim() {
                "skip" => f.skip = n.max(0) as u64,
                "audio-drop" => f.audio_drop = n.max(0) as u64,
                "audio-stall" => f.audio_stall_ms = n.max(0) as u64,
                "video-late" => f.video_late_ms = n,
                "audio-late" => f.audio_late_ms = n,
                "ts-drop" => f.ts_drop = n.max(0) as u64,
                "pts-jump" => f.pts_jump_ms = n.max(0) as u64,
                "pcm-zero" => f.pcm_zero_ms = n.max(0) as u64,
                "prepare-fail" => f.prepare_fail = n > 0,
                "prepare-delay" => f.prepare_delay_ms = n.max(0) as u64,
                "hold-eos" => f.hold_eos_ms = n.max(0) as u64,
                "stale-reopen" => f.stale_reopen = n > 0,
                _ => {}
            }
        }
        eprintln!("mediabox-live: BİLEREK KUSUR (monitör sınaması): {f:?}");
        f
    }
}

/// The process's own CPU time (user and system, clock ticks), resident
/// memory and threads, from /proc/self: read by the health thread, the
/// streaming threads not touched.
pub fn process() -> serde_json::Value {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    // After the command's closing parenthesis: state is field 3, utime 14,
    // stime 15, num_threads 20 (proc(5)).
    let fields: Vec<&str> = stat.rsplit_once(')').map_or(vec![], |(_, rest)| rest.split_whitespace().collect());
    let field = |n: usize| fields.get(n - 3).and_then(|v| v.parse::<u64>().ok());
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let resident = statm.split_whitespace().nth(1).and_then(|v| v.parse::<u64>().ok());
    // SAFETY: plain queries of the system's constants.
    let (tick, page) = unsafe { (libc::sysconf(libc::_SC_CLK_TCK), libc::sysconf(libc::_SC_PAGESIZE)) };
    serde_json::json!({
        "cpu_ticks": field(14).zip(field(15)).map(|(u, s)| u + s),
        "ticks_per_s": tick,
        "rss_kb": resident.map(|p| p * page.max(0) as u64 / 1024),
        "threads": field(20),
    })
}
