//! The player YuTube's native host drives (mediabox-tv's
//! src/screens/yutube_lab.rs): one local file through the board's decoder
//! into mediaboxmbv1sink, commanded line by line.
//!
//!   mbv1-play <file>
//!     stdin:  play | pause | toggle | seek <+/-seconds> | refresh | quit
//!     stdout: pos <ms> <duration ms> <playing|paused|ended> <frames sent>
//!             four times a second
//!
//! Ends on `quit` or a closed stdin: the pipeline to NULL, whose STOP takes
//! the film off the interface's plane before the process goes.

use std::io::{BufRead, Write};
use std::sync::mpsc;
use std::time::Duration;

use gst::prelude::*;

fn chain(file: &str) -> String {
    let demux = match file.rsplit('.').next() {
        Some("mp4" | "mov") => "qtdemux",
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
    format!("filesrc location=\"{file}\" ! {demux} ! {parse} ! mppvideodec ! mediaboxmbv1sink name=sink")
}

enum Event {
    Line(String),
    Closed,
}

fn main() {
    let file = std::env::args().nth(1).expect("mbv1-play <file>");
    gst::init().unwrap();
    gstmediaboxmbv1::register(None).unwrap();
    let pipeline = gst::parse::launch(&chain(&file)).unwrap().downcast::<gst::Pipeline>().unwrap();
    let sink = pipeline.by_name("sink").unwrap();
    if pipeline.set_state(gst::State::Playing).is_err() {
        eprintln!("mbv1-play: the pipeline did not start");
        std::process::exit(1);
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if tx.send(Event::Line(line)).is_err() {
                return;
            }
        }
        let _ = tx.send(Event::Closed);
    });
    let bus = pipeline.bus().unwrap();
    let mut ended = false;
    let mut out = std::io::stdout().lock();
    loop {
        // The bus: the end, or an error that ends the player.
        while let Some(message) = bus.pop() {
            match message.view() {
                gst::MessageView::Eos(_) => ended = true,
                gst::MessageView::Error(e) => {
                    eprintln!("mbv1-play: {} ({:?})", e.error(), e.debug());
                    let _ = pipeline.set_state(gst::State::Null);
                    std::process::exit(2);
                }
                _ => {}
            }
        }
        let playing = pipeline.current_state() == gst::State::Playing;
        let position = pipeline.query_position::<gst::ClockTime>().map_or(0, |p| p.mseconds());
        let duration = pipeline.query_duration::<gst::ClockTime>().map_or(0, |d| d.mseconds());
        let sent = sink.property::<gst::Structure>("mbv1-stats").get::<u64>("sent").unwrap_or(0);
        let state = if ended { "ended" } else if playing { "playing" } else { "paused" };
        if writeln!(out, "pos {position} {duration} {state} {sent}").and_then(|()| out.flush()).is_err() {
            break;
        }
        let command = match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Event::Line(line)) => line,
            Ok(Event::Closed) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
        };
        let mut words = command.split_whitespace();
        match (words.next(), words.next()) {
            (Some("play"), _) => {
                let _ = pipeline.set_state(gst::State::Playing);
            }
            (Some("pause"), _) => {
                let _ = pipeline.set_state(gst::State::Paused);
            }
            (Some("toggle"), _) => {
                let target = if playing { gst::State::Paused } else { gst::State::Playing };
                let _ = pipeline.set_state(target);
            }
            (Some("seek"), Some(by)) => {
                let Ok(by) = by.parse::<i64>() else { continue };
                let to = (position as i64 + by * 1000).clamp(0, duration.saturating_sub(500) as i64);
                if pipeline
                    .seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, gst::ClockTime::from_mseconds(to as u64))
                    .is_ok()
                {
                    ended = false;
                }
            }
            // The window moved while nothing plays: the interface places a
            // film where it is told when a frame arrives, so the frame on the
            // panel is sent again -- an accurate flushing seek to where it is,
            // which pre-rolls that same frame.
            (Some("refresh"), _) if !playing || ended => {
                let at = if ended { duration.saturating_sub(20) } else { position };
                let _ = pipeline.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, gst::ClockTime::from_mseconds(at));
            }
            (Some("refresh"), _) => {}
            (Some("quit"), _) => break,
            _ => eprintln!("mbv1-play: what is {command:?}?"),
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
}
