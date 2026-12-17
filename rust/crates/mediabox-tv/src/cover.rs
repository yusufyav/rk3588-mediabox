//! What covers the interface while nobody is using the box, and the input that
//! takes it away.
//!
//! When is the daemon's to say (mediaboxd-rs, `power`): this keeps no waits.
//! It holds the input devices, so it tells the daemon that they are in use --
//! that, and never which key -- and it draws the cover it is asked for. The
//! first press on a covered panel takes the cover away and does nothing else:
//! whoever pressed it could not see what was under it.

use std::time::{Duration, Instant};

use crate::gamepad::Pad;
use crate::pointer::Motion;

/// How often the daemon is told while somebody goes on using the box. Its
/// shortest wait is five minutes, and a cover that comes this much early is
/// refused below.
const TELL_EVERY: Duration = Duration::from_secs(10);
/// A pointer counts as moved once it has gone this far from where it was, in
/// libinput's own pixels, within [`MOVING`]. A mouse lying on a desk reports a
/// count one way and the next one back for hours.
const MOVED: f32 = 6.0;
const MOVING: Duration = Duration::from_secs(1);
/// After the cover has gone, what a pointer goes on doing belongs to the hand
/// that took it away: the rest of a flick of the wheel.
const SETTLE: Duration = Duration::from_millis(400);
/// A controller's held button or stick says itself again at most this far
/// apart (`gamepad`), and one that says the same thing without end is a stick
/// that does not come back to its middle.
const PAD_AGAIN: Duration = Duration::from_millis(2200);
const PAD_STUCK: Duration = Duration::from_secs(60);
/// While a sleeping display wakes the cover stays, and every press lands on
/// it. The daemon says when it is back; one that says nothing is not waited
/// for longer than this.
const WAKING: Duration = Duration::from_secs(8);
/// How often a press on a sleeping display is said again.
const TELL_WAKING: Duration = Duration::from_secs(1);

/// What an input comes to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Input {
    /// The daemon is to be told.
    pub tell: bool,
    /// It landed on the cover, and goes no further.
    pub spent: bool,
    /// The cover goes now.
    pub lift: bool,
}

#[derive(Default)]
pub struct Cover {
    covered: bool,
    /// The display under the cover sleeps too, and since when it was asked
    /// back.
    asleep: bool,
    waking: Option<Instant>,
    last: Option<Instant>,
    told: Option<Instant>,
    uncovered: Option<Instant>,
    /// Where a pointer has got to since it last rested.
    travel: (f32, f32),
    travelling: Option<Instant>,
    /// Where an absolute pointer was.
    placed: Option<(f32, f32)>,
    /// What a controller is saying, since when and when last.
    pad: Option<(Pad, Instant, Instant)>,
    /// What of it took the cover away, and when: spent until it is let go, and
    /// a stick pushed to a corner says two things at once.
    pad_spent: Option<(std::mem::Discriminant<Pad>, Instant)>,
}

impl Cover {
    pub fn covered(&self) -> bool {
        self.covered
    }

    /// Covered, unless somebody has used the interface within `after`: the
    /// daemon had not heard of it yet. Answers whether it is.
    pub fn cover(&mut self, after: Duration, asleep: bool, now: Instant) -> bool {
        if self.idle(now).is_some_and(|idle| idle < after) {
            return false;
        }
        self.covered = true;
        self.asleep = asleep;
        self.waking = None;
        self.travelling = None;
        true
    }

    /// How long ago somebody last used the interface.
    pub fn idle(&self, now: Instant) -> Option<Duration> {
        self.last.map(|last| now.saturating_duration_since(last))
    }

    pub fn uncover(&mut self, now: Instant) {
        self.asleep = false;
        self.waking = None;
        if std::mem::replace(&mut self.covered, false) {
            self.uncovered = Some(now);
        }
    }

    /// Somebody used the box through the daemon, which knows.
    pub fn elsewhere(&mut self, now: Instant) {
        self.last = Some(now);
    }

    /// A key or a button went down.
    pub fn press(&mut self, now: Instant) -> Input {
        self.last = Some(now);
        let spent = self.covered;
        let lift = spent && {
            let asked = *self.waking.get_or_insert(now);
            !self.asleep || now.saturating_duration_since(asked) >= WAKING
        };
        let every = if spent && self.asleep { TELL_WAKING } else { TELL_EVERY };
        let first = spent && self.waking == Some(now);
        let tell = first || lift || self.told.is_none_or(|told| now.duration_since(told) >= every);
        if tell {
            self.told = Some(now);
        }
        Input { tell, spent, lift }
    }

    /// A pointer's button or a turn of its wheel.
    pub fn pointer(&mut self, now: Instant) -> Input {
        let settling = self.settling(now);
        let input = self.press(now);
        Input { spent: input.spent || settling, ..input }
    }

    fn settling(&self, now: Instant) -> bool {
        self.uncovered.is_some_and(|at| now.saturating_duration_since(at) < SETTLE)
    }

    pub fn motion(&mut self, motion: Motion, now: Instant) -> Input {
        if self.travelling.is_none_or(|since| now.duration_since(since) > MOVING) {
            self.travelling = Some(now);
            self.travel = (0.0, 0.0);
        }
        let (dx, dy) = match motion {
            Motion::Relative(dx, dy) => (dx, dy),
            // Fractions of the panel, taken as of a 1920-wide one.
            Motion::Absolute(x, y) => {
                let was = self.placed.replace((x, y)).unwrap_or((x, y));
                ((x - was.0) * 1920.0, (y - was.1) * 1080.0)
            }
        };
        self.travel = (self.travel.0 + dx, self.travel.1 + dy);
        if self.travel.0.hypot(self.travel.1) < MOVED {
            return Input { spent: self.covered, ..Input::default() };
        }
        self.travel = (0.0, 0.0);
        self.pointer(now)
    }

    pub fn pad(&mut self, pad: Pad, now: Instant) -> Input {
        if pad == Pad::Rest {
            self.pad_spent = None;
            return Input { spent: true, ..Input::default() };
        }
        let same = self
            .pad
            .filter(|(held, _, last)| *held == pad && now.duration_since(*last) < PAD_AGAIN);
        let since = same.map_or(now, |(_, since, _)| since);
        self.pad = Some((pad, since, now));
        if now.duration_since(since) >= PAD_STUCK {
            return Input { spent: self.covered, ..Input::default() };
        }
        let kind = std::mem::discriminant(&pad);
        let held = self.pad_spent.is_some_and(|(of, at)| of == kind && now.duration_since(at) < PAD_STUCK);
        let input = self.press(now);
        if input.spent && !held {
            self.pad_spent = Some((kind, now));
        }
        Input { spent: input.spent || held, ..input }
    }
}

/// Where the clock stands in the `minute`th minute: the fractions of the room
/// it has across and down. Every place is far from the one before it, and no
/// two of a day's first hours are the same.
pub fn place(minute: u64) -> (f32, f32) {
    // The plastic number's sequence: even cover in two dimensions.
    const A: f64 = 0.754_877_666_246_692_7;
    const B: f64 = 0.569_840_290_998_053_2;
    let at = |step: f64| (0.5 + step * minute as f64).fract() as f32;
    (at(A), at(B))
}

#[cfg(test)]
mod tests {
    use super::*;

    const AFTER: Duration = Duration::from_secs(300);

    fn secs(start: Instant, seconds: f64) -> Instant {
        start + Duration::from_secs_f64(seconds)
    }

    #[test]
    fn the_press_that_takes_the_cover_away_does_nothing_else() {
        let start = Instant::now();
        let mut cover = Cover::default();
        assert!(cover.cover(AFTER, false, start), "nobody has touched it since it started");
        assert_eq!(cover.press(start), Input { tell: true, spent: true, lift: true });
        cover.uncover(start);
        assert_eq!(cover.press(secs(start, 0.1)), Input::default());
    }

    #[test]
    fn a_cover_asked_for_over_a_press_the_daemon_has_not_heard_of_is_refused() {
        let start = Instant::now();
        let mut cover = Cover::default();
        assert!(cover.press(start).tell);
        assert!(!cover.press(secs(start, 8.0)).tell, "not at every key");
        assert!(!cover.cover(AFTER, false, secs(start, 300.5)), "used 292 s ago");
        assert!(!cover.covered());
        assert!(cover.cover(AFTER, false, secs(start, 308.1)));
        assert!(cover.press(secs(start, 309.0)).tell, "waking is always said");
    }

    #[test]
    fn every_press_lands_on_the_cover_until_a_sleeping_display_is_back() {
        let start = Instant::now();
        let mut cover = Cover::default();
        assert!(cover.cover(AFTER, true, start));
        assert_eq!(cover.press(start), Input { tell: true, spent: true, lift: false });
        assert_eq!(cover.press(secs(start, 0.4)), Input { tell: false, spent: true, lift: false });
        assert!(cover.press(secs(start, 1.5)).tell, "asked again");
        // The daemon never said: not covered for ever.
        assert!(cover.press(secs(start, 8.5)).lift);
        cover.uncover(secs(start, 8.5));
        assert!(!cover.press(secs(start, 9.0)).spent);
    }

    #[test]
    fn a_mouse_that_lies_still_is_nobody() {
        let start = Instant::now();
        let mut cover = Cover::default();
        for tick in 0..4000 {
            let by = if tick % 2 == 0 { 1.0 } else { -1.0 };
            let input = cover.motion(Motion::Relative(by, 0.0), secs(start, tick as f64 * 0.1));
            assert_eq!(input, Input::default());
        }
        assert!(cover.cover(AFTER, false, secs(start, 400.0)));
        // A hand on it.
        assert!(!cover.motion(Motion::Relative(3.0, 0.0), secs(start, 401.0)).tell);
        let moved = cover.motion(Motion::Relative(4.0, 1.0), secs(start, 401.1));
        assert_eq!(moved, Input { tell: true, spent: true, lift: true });
        cover.uncover(secs(start, 401.1));
        // Still the same flick of the hand.
        assert!(cover.pointer(secs(start, 401.2)).spent);
        assert!(!cover.pointer(secs(start, 402.0)).spent);
        let mut cover = Cover::default();
        cover.motion(Motion::Absolute(0.5, 0.5), start);
        assert!(cover.motion(Motion::Absolute(0.6, 0.5), secs(start, 0.1)).tell);
    }

    #[test]
    fn a_held_button_is_one_press_and_a_stick_that_drifts_is_nobody() {
        let start = Instant::now();
        let mut cover = Cover::default();
        assert!(cover.cover(AFTER, false, start));
        assert!(cover.pad(Pad::A, start).spent);
        cover.uncover(start);
        for tick in 1..8 {
            assert!(cover.pad(Pad::A, secs(start, tick as f64 * 0.25)).spent, "held since");
        }
        assert!(!cover.pad(Pad::B, secs(start, 2.1)).spent);
        cover.pad(Pad::Rest, secs(start, 2.2));
        assert!(!cover.pad(Pad::A, secs(start, 2.3)).spent, "let go and pressed again");
        // A stick pushed to a corner is one movement.
        let mut cover = Cover::default();
        assert!(cover.cover(AFTER, false, start));
        assert!(cover.pad(Pad::Move(1, 0), start).lift);
        cover.uncover(start);
        assert!(cover.pad(Pad::Move(0, 1), start).spent);
        assert!(cover.pad(Pad::Move(1, 0), secs(start, 1.9)).spent);
        // A stick leaning on its stop says the same thing for hours.
        let mut cover = Cover::default();
        for tick in 0..3000 {
            cover.pad(Pad::Move(1, 0), secs(start, tick as f64 * 2.0));
        }
        assert!(cover.cover(AFTER, false, secs(start, 6000.0)));
        assert!(cover.pad(Pad::A, secs(start, 6001.0)).spent);
    }

    #[test]
    fn the_clock_is_never_where_it_was_a_minute_ago() {
        for minute in 0..1440 {
            let ((x, y), (a, b)) = (place(minute), place(minute + 1));
            assert!((0.0..1.0).contains(&x) && (0.0..1.0).contains(&y));
            assert!((x - a).abs() > 0.2 && (y - b).abs() > 0.2, "{minute}");
        }
    }
}
