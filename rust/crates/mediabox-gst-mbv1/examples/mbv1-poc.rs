//! A scripted player for mediaboxmbv1sink on the board: pause, resume,
//! seek, end of stream and one file after another, each step stamped on
//! CLOCK_MONOTONIC (the clock of the interface's frame trace) with the
//! sink's counters, so a step can be found in the trace.
//!
//!   mbv1-poc <step>...
//!     open:<file>   a new pipeline for <file> (the one before stopped: STOP)
//!     play:<s>      PLAYING for <s> seconds
//!     pause:<s>     PAUSED for <s> seconds
//!     seek:<s>      flushing, key-unit seek to <s> seconds
//!     eos           play until the end of the stream
//!     stop          to NULL
//!
//! The plugin is registered from this binary; no plugin path needed for it,
//! only for mppvideodec.

use std::time::Duration;

use gst::prelude::*;

fn mono_us() -> u64 {
    gstmediaboxmbv1::clock::monotonic_ns() / 1000
}

fn stats(sink: &gst::Element) -> String {
    let s = sink.property::<gst::Structure>("mbv1-stats");
    let base = sink.property::<gst::Structure>("stats");
    let get = |name: &str| s.get::<u64>(name).unwrap_or(0);
    format!(
        "sent={} released={} held={} full={} stale={} lost={} reconnects={} no_interface={} rendered={} dropped={}",
        get("sent"),
        get("released"),
        get("held"),
        get("dropped-full"),
        get("stale"),
        get("lost"),
        get("reconnects"),
        get("no-interface"),
        base.get::<u64>("rendered").unwrap_or(0),
        base.get::<u64>("dropped").unwrap_or(0)
    )
}

fn chain(file: &str) -> String {
    let demux = match file.rsplit('.').next() {
        Some("mp4") => "qtdemux",
        Some("webm" | "mkv") => "matroskademux",
        Some("ts") => "tsdemux",
        other => panic!("no demuxer for {other:?}"),
    };
    let name = file.rsplit('/').next().unwrap_or(file);
    let parse = if name.starts_with("hevc") {
        "h265parse"
    } else if name.starts_with("vp9") {
        "vp9parse"
    } else if name.starts_with("av1") {
        "av1parse"
    } else {
        "h264parse"
    };
    format!("filesrc location={file} ! {demux} ! {parse} ! mppvideodec ! mediaboxmbv1sink name=sink")
}

/// Wait `seconds`, reporting what the bus says; false at EOS or error.
fn run_for(pipeline: &gst::Pipeline, seconds: f64) -> bool {
    let bus = pipeline.bus().unwrap();
    let until = std::time::Instant::now() + Duration::from_secs_f64(seconds);
    while let Some(left) = until.checked_duration_since(std::time::Instant::now()) {
        let Some(message) = bus.timed_pop(gst::ClockTime::from_nseconds(left.as_nanos() as u64)) else { break };
        match message.view() {
            gst::MessageView::Eos(_) => {
                println!("{} event eos", mono_us());
                return false;
            }
            gst::MessageView::Error(e) => {
                println!("{} event error {} ({:?})", mono_us(), e.error(), e.debug());
                return false;
            }
            gst::MessageView::Warning(w) => println!("{} event warning {}", mono_us(), w.error()),
            _ => {}
        }
    }
    true
}

fn main() {
    gst::init().unwrap();
    gstmediaboxmbv1::register(None).unwrap();
    let mut current: Option<(gst::Pipeline, gst::Element)> = None;
    for step in std::env::args().skip(1) {
        let (verb, arg) = step.split_once(':').unwrap_or((step.as_str(), ""));
        let at = mono_us();
        match verb {
            "open" => {
                if let Some((pipeline, sink)) = current.take() {
                    pipeline.set_state(gst::State::Null).unwrap();
                    println!("{} closed {}", mono_us(), stats(&sink));
                }
                let pipeline = gst::parse::launch(&chain(arg)).unwrap().downcast::<gst::Pipeline>().unwrap();
                let sink = pipeline.by_name("sink").unwrap();
                pipeline.set_state(gst::State::Paused).unwrap();
                let (ok, state, _) = pipeline.state(gst::ClockTime::from_seconds(10));
                println!("{at} open {arg} -> {state:?} {ok:?}");
                current = Some((pipeline, sink));
            }
            "play" | "pause" => {
                let (pipeline, sink) = current.as_ref().expect("open first");
                let target = if verb == "play" { gst::State::Playing } else { gst::State::Paused };
                pipeline.set_state(target).unwrap();
                println!("{at} {verb} {arg}");
                let going = run_for(pipeline, arg.parse().unwrap());
                println!("{} after-{verb} {}", mono_us(), stats(sink));
                if !going {
                    break;
                }
            }
            "seek" => {
                let (pipeline, sink) = current.as_ref().expect("open first");
                let to = gst::ClockTime::from_seconds_f64(arg.parse().unwrap());
                pipeline.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, to).unwrap();
                let (ok, state, _) = pipeline.state(gst::ClockTime::from_seconds(10));
                println!("{at} seek {arg} -> {state:?} {ok:?} done {}", mono_us());
                println!("{} after-seek {}", mono_us(), stats(sink));
            }
            "eos" => {
                let (pipeline, sink) = current.as_ref().expect("open first");
                pipeline.set_state(gst::State::Playing).unwrap();
                println!("{at} eos-wait");
                while run_for(pipeline, 1.0) {}
                println!("{} after-eos {}", mono_us(), stats(sink));
            }
            "stop" => {
                if let Some((pipeline, sink)) = current.take() {
                    let before = stats(&sink);
                    pipeline.set_state(gst::State::Null).unwrap();
                    println!("{at} stop before {before}");
                    println!("{} stopped", mono_us());
                }
            }
            other => panic!("unknown step {other}"),
        }
    }
    if let Some((pipeline, sink)) = current.take() {
        pipeline.set_state(gst::State::Null).unwrap();
        println!("{} end {}", mono_us(), stats(&sink));
    }
}
