//! Game controllers, for "Oyun kumandası desteğini etkinleştir".
//!
//! libinput leaves joysticks alone, so the platform's seat never sees one:
//! this reads them from their evdev nodes itself, and turns what they do into
//! what stremio-web's `GamepadProvider` turns a browser gamepad into -- the
//! same buttons, the same sticks, the same timing:
//!
//! - A, B, X, Y, LB and RB (`buttons[0..6]` of the standard mapping) while
//!   their state changes, and again every 250 ms while it does not;
//! - each stick past a 0.05 dead zone, a step every `100 + 2000 * (1 - |axis|)`
//!   ms -- the further it is pushed, the faster.
//!
//! What a press does is the interface's (`App::gamepad`), and only while the
//! setting is on. Nothing is grabbed: another program can read the same
//! controller.

use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

/// What a controller said, in stremio-web's names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pad {
    A,
    B,
    X,
    Y,
    /// The left shoulder (`buttonLT`, the standard mapping's 4).
    Lb,
    /// The right shoulder (`buttonRT`, 5).
    Rb,
    /// The left stick (`analog`), or the directional pad.
    Move(i32, i32),
    /// The right stick (`analogRight`).
    Right(i32, i32),
    /// Everything let go.
    Rest,
}

/// `BTN_SOUTH`, `BTN_EAST`, `BTN_X` (`BTN_NORTH`), `BTN_Y` (`BTN_WEST`),
/// `BTN_TL`, `BTN_TR` (include/uapi/linux/input-event-codes.h), in the order
/// of the standard mapping's first six buttons. The kernel's xpad driver
/// names an Xbox pad's X and Y `BTN_X` and `BTN_Y`.
const BUTTONS: [(u16, Pad); 6] =
    [(304, Pad::A), (305, Pad::B), (307, Pad::X), (308, Pad::Y), (310, Pad::Lb), (311, Pad::Rb)];

const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const ABS_RX: u16 = 3;
const ABS_RY: u16 = 4;
const ABS_HAT0X: u16 = 16;
const ABS_HAT0Y: u16 = 17;

/// stremio-web's `deadZone` and `maxSpeed`, and its button repeat.
const DEAD_ZONE: f32 = 0.05;
const MAX_SPEED_MS: f32 = 100.0;
const BUTTON_REPEAT: Duration = Duration::from_millis(250);
/// requestAnimationFrame's pace, at which it reads a controller.
const FRAME: Duration = Duration::from_millis(16);

/// Watch for controllers, and read every one that comes, for as long as the
/// interface runs. `emit` is called off the event loop.
pub fn spawn(emit: impl Fn(Pad) + Send + Sync + 'static) {
    let emit = std::sync::Arc::new(emit);
    let _ = std::thread::Builder::new().name("mediabox-tv-gamepad".into()).spawn(move || {
        let mut reading = std::collections::HashSet::new();
        loop {
            if let Ok(entries) = std::fs::read_dir("/dev/input") {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !name.starts_with("event") || reading.contains(&name) {
                        continue;
                    }
                    let Some(pad) = Controller::open(&name) else {
                        continue;
                    };
                    reading.insert(name.clone());
                    eprintln!("mediabox-tv.gamepad {name}: {}", pad.title);
                    let emit = emit.clone();
                    let _ = std::thread::Builder::new()
                        .name("mediabox-tv-gamepad-read".into())
                        .spawn(move || pad.run(&*emit));
                }
            }
            // A controller that went away is read again when it comes back.
            reading.retain(|name| std::path::Path::new("/dev/input").join(name).exists());
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

/// `EVIOCGBIT(ev, len)`.
fn eviocgbit(ev: u16, len: usize) -> libc::c_ulong {
    (2 << 30) | ((len as libc::c_ulong) << 16) | ((b'E' as libc::c_ulong) << 8) | (0x20 + ev as libc::c_ulong)
}

/// `EVIOCGABS(abs)`: the axis' `input_absinfo` (six 32-bit numbers).
fn eviocgabs(abs: u16) -> libc::c_ulong {
    (2 << 30) | (24 << 16) | ((b'E' as libc::c_ulong) << 8) | (0x40 + abs as libc::c_ulong)
}

/// `EVIOCGNAME(len)`.
fn eviocgname(len: usize) -> libc::c_ulong {
    (2 << 30) | ((len as libc::c_ulong) << 16) | ((b'E' as libc::c_ulong) << 8) | 0x06
}

struct Axis {
    min: i32,
    max: i32,
    value: i32,
}

impl Axis {
    /// -1 to 1, as the browser reports it.
    fn unit(&self) -> f32 {
        if self.max <= self.min {
            return 0.0;
        }
        let mid = (self.max as f32 + self.min as f32) / 2.0;
        let half = (self.max as f32 - self.min as f32) / 2.0;
        ((self.value as f32 - mid) / half).clamp(-1.0, 1.0)
    }
}

struct Controller {
    file: File,
    title: String,
    axes: std::collections::HashMap<u16, Axis>,
}

impl Controller {
    /// A node that is a game controller: it has a south face button.
    fn open(name: &str) -> Option<Self> {
        let file = File::open(std::path::Path::new("/dev/input").join(name)).ok()?;
        let fd = file.as_raw_fd();
        let mut keys = [0u8; 96];
        if unsafe { libc::ioctl(fd, eviocgbit(EV_KEY, keys.len()) as _, keys.as_mut_ptr()) } < 0 {
            return None;
        }
        let has = |code: u16| keys[(code / 8) as usize] & (1 << (code % 8)) != 0;
        if !has(304) {
            return None;
        }
        let mut title = [0u8; 128];
        unsafe { libc::ioctl(fd, eviocgname(title.len()) as _, title.as_mut_ptr()) };
        let title = String::from_utf8_lossy(&title).trim_end_matches('\0').to_string();
        let mut axes = std::collections::HashMap::new();
        for code in [ABS_X, ABS_Y, ABS_RX, ABS_RY, ABS_HAT0X, ABS_HAT0Y] {
            let mut info = [0i32; 6];
            if unsafe { libc::ioctl(fd, eviocgabs(code) as _, info.as_mut_ptr()) } >= 0 && info[2] > info[1] {
                axes.insert(code, Axis { value: info[0], min: info[1], max: info[2] });
            }
        }
        // Read without blocking: the loop below keeps the browser's pace.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        Some(Self { file, title, axes })
    }

    fn run(mut self, emit: &dyn Fn(Pad)) {
        let mut buttons = 0u32;
        let mut rested = true;
        let mut last_buttons = 0u32;
        let mut last_press = Instant::now() - BUTTON_REPEAT;
        let mut left_timer = Instant::now() - Duration::from_secs(10);
        let mut right_timer = Instant::now() - Duration::from_secs(10);
        let mut event = [0u8; 24];
        loop {
            loop {
                match self.file.read(&mut event) {
                    Ok(24) => {}
                    Ok(_) => return emit(Pad::Rest),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    // Unplugged.
                    Err(_) => return emit(Pad::Rest),
                }
                let kind = u16::from_ne_bytes([event[16], event[17]]);
                let code = u16::from_ne_bytes([event[18], event[19]]);
                let value = i32::from_ne_bytes([event[20], event[21], event[22], event[23]]);
                match kind {
                    EV_KEY => {
                        if let Some(bit) = BUTTONS.iter().position(|(button, _)| *button == code) {
                            if value != 0 {
                                buttons |= 1 << bit;
                            } else {
                                buttons &= !(1 << bit);
                            }
                        }
                    }
                    EV_ABS => {
                        if let Some(axis) = self.axes.get_mut(&code) {
                            axis.value = value;
                        }
                    }
                    _ => {}
                }
            }

            let now = Instant::now();
            // `processButton`: a change, or a quarter of a second since the
            // last time the buttons were read out.
            if buttons != last_buttons || now.duration_since(last_press) > BUTTON_REPEAT {
                last_press = now;
                last_buttons = buttons;
                for (bit, (_, pad)) in BUTTONS.iter().enumerate() {
                    if buttons & (1 << bit) != 0 {
                        emit(*pad);
                    }
                }
            }

            let unit = |code: u16| self.axes.get(&code).map_or(0.0, Axis::unit);
            let due = |timer: Instant, value: f32| {
                now.duration_since(timer).as_secs_f32() * 1000.0 > MAX_SPEED_MS + (2000.0 - value.abs() * 2000.0)
            };
            // The left stick, and the directional pad with it: a hat is all
            // the way over or not at all.
            let mut moved = false;
            for (x, y) in [(unit(ABS_X), unit(ABS_Y)), (unit(ABS_HAT0X), unit(ABS_HAT0Y))] {
                for (value, step) in [(x, Pad::Move(x.signum() as i32, 0)), (y, Pad::Move(0, y.signum() as i32))] {
                    if value.abs() > DEAD_ZONE && due(left_timer, value) {
                        emit(step);
                        moved = true;
                    }
                }
            }
            if moved {
                left_timer = now;
            }
            let mut turned = false;
            for (value, step) in [
                (unit(ABS_RX), Pad::Right(unit(ABS_RX).signum() as i32, 0)),
                (unit(ABS_RY), Pad::Right(0, unit(ABS_RY).signum() as i32)),
            ] {
                if value.abs() > DEAD_ZONE && due(right_timer, value) {
                    emit(step);
                    turned = true;
                }
            }
            if turned {
                right_timer = now;
            }
            let resting = buttons == 0
                && [ABS_X, ABS_Y, ABS_HAT0X, ABS_HAT0Y, ABS_RX, ABS_RY]
                    .into_iter()
                    .all(|axis| unit(axis).abs() <= DEAD_ZONE);
            if resting && !std::mem::replace(&mut rested, resting) {
                emit(Pad::Rest);
            }
            rested = resting;
            std::thread::sleep(FRAME);
        }
    }
}
