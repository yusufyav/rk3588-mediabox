//! Log lines on stderr, which journald stamps and keeps.
//!
//! The Python worker logged `<time> <LEVEL> <logger>: <message>` through
//! `logging`; the logger names are kept so a journal reads the same. The time
//! is left to journald.

use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Level {
    Debug = 10,
    Info = 20,
    Warning = 30,
    Error = 40,
    Critical = 50,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warning => "WARNING",
            Level::Error => "ERROR",
            Level::Critical => "CRITICAL",
        }
    }

    /// `getattr(logging, name.upper(), logging.INFO)` for the names the
    /// `--log-level` option can usefully take.
    pub fn from_name(name: &str) -> Level {
        match name.to_uppercase().as_str() {
            "DEBUG" | "NOTSET" => Level::Debug,
            "WARNING" | "WARN" => Level::Warning,
            "ERROR" => Level::Error,
            "CRITICAL" | "FATAL" => Level::Critical,
            _ => Level::Info,
        }
    }
}

static THRESHOLD: AtomicU8 = AtomicU8::new(Level::Info as u8);

pub fn set_level(level: Level) {
    THRESHOLD.store(level as u8, Ordering::Relaxed);
}

pub fn log(level: Level, logger: &str, message: &str) {
    record(level, logger, message);
    if level as u8 >= THRESHOLD.load(Ordering::Relaxed) {
        eprintln!("{} {logger}: {message}", level.name());
    }
}

pub fn info(logger: &str, message: &str) {
    log(Level::Info, logger, message);
}

pub fn warning(logger: &str, message: &str) {
    log(Level::Warning, logger, message);
}

pub fn error(logger: &str, message: &str) {
    log(Level::Error, logger, message);
}

thread_local! {
    /// Lines logged on this thread while [`capture`] runs, for tests that
    /// assert what was said (the reference's `assertLogs`).
    static CAPTURED: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

fn record(level: Level, logger: &str, message: &str) {
    CAPTURED.with(|captured| {
        if let Some(lines) = captured.borrow_mut().as_mut() {
            lines.push(format!("{}:{logger}:{message}", level.name()));
        }
    });
}

/// Runs `body` and returns what it logged on this thread, as
/// `LEVEL:logger:message` lines, whatever the threshold.
pub fn capture<T>(body: impl FnOnce() -> T) -> (T, Vec<String>) {
    CAPTURED.with(|captured| *captured.borrow_mut() = Some(Vec::new()));
    let result = body();
    let lines = CAPTURED.with(|captured| captured.borrow_mut().take().unwrap_or_default());
    (result, lines)
}
