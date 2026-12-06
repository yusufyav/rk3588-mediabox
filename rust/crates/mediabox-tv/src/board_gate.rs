//! The board's first presentation from the home screen (`App::open_media_from_home`):
//! the home screen stays until the board's first screen is in -- its shelves,
//! whether "İzlemeye devam edin" is there, "Günün Seçimi", the first screen's
//! posters that are on disk -- and never longer than `WAIT`. The keys pressed
//! meanwhile are the board's, played on it once it is up, in order, once.
//!
//! What is decided here is only that; what the board is made of is the
//! application's (`App::board_first_screen`).

use std::time::{Duration, Instant};

use mediabox_core::InputAction;

/// The longest the home screen stays after the board is asked for: a
/// catalogue or a library held up on the network does not hold the board.
pub const WAIT: Duration = Duration::from_millis(1200);

/// Keys kept for the board while it comes; more than this is not a viewer
/// waiting for it.
const KEYS: usize = 16;

/// What the board's first screen is waiting on, as the application reads it.
pub struct FirstScreen<'a> {
    /// The plan of catalogues has come (or the board already has shelves).
    pub planned: bool,
    /// The library has answered, empty or failed included: not yet is not empty.
    pub library: bool,
    /// The first shelves on the screen and "Günün Seçimi"'s catalogues: each
    /// has answered or still shows what it had.
    pub catalogues: &'a [bool],
}

/// Whether the first screen is in: everything it is waiting on, and every
/// picture it shows that is not to be waited for or is here (`settled`).
pub fn ready(screen: &FirstScreen, mut settled: impl Iterator<Item = bool>) -> bool {
    screen.planned && screen.library && screen.catalogues.iter().all(|done| *done) && settled.all(|done| done)
}

/// The keys kept, counted each way: as far as they can take the remote.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Reach {
    pub up: usize,
    pub down: usize,
    pub left: usize,
    pub right: usize,
}

#[derive(Default)]
pub struct Gate {
    since: Option<Instant>,
    keys: Vec<InputAction>,
}

/// What a key pressed while the board is asked for comes to.
#[derive(Debug, PartialEq, Eq)]
pub enum Press {
    /// The board's: kept for it.
    Held,
    /// Back: the board is not waited for any more, and the key is spent.
    Cancelled,
    /// Not the board's to keep (it is not waited for, or the key is the
    /// volume's): acted on as it is. A key other than these also ends the
    /// wait first.
    Pass,
}

/// What the gate says when asked again.
#[derive(Debug, PartialEq, Eq)]
pub enum Settle {
    /// Nothing is waited for.
    Idle,
    /// Still waiting.
    Wait,
    /// The screen under it changed: the board is not put up over it.
    Cancelled,
    /// Put the board up, then play these keys on it.
    Up { ready: bool, waited: Duration, keys: Vec<InputAction> },
}

impl Gate {
    pub fn begin(&mut self, now: Instant) {
        self.since = Some(now);
        self.keys.clear();
    }

    pub fn waiting(&self) -> bool {
        self.since.is_some()
    }

    /// Ends the wait, with whatever keys it had. True when it was waiting.
    pub fn cancel(&mut self) -> bool {
        self.keys.clear();
        self.since.take().is_some()
    }

    pub fn press(&mut self, action: InputAction) -> Press {
        if self.since.is_none() {
            return Press::Pass;
        }
        match action {
            InputAction::Up | InputAction::Down | InputAction::Left | InputAction::Right | InputAction::Ok => {
                if self.keys.len() < KEYS {
                    self.keys.push(action);
                }
                Press::Held
            }
            InputAction::VolumeUp | InputAction::VolumeDown | InputAction::Mute => Press::Pass,
            InputAction::Back => {
                self.cancel();
                Press::Cancelled
            }
            _ => {
                self.cancel();
                Press::Pass
            }
        }
    }

    /// How far the keys kept will take the remote from where the board
    /// starts, each way. The screen shows all of the way there (the strip
    /// glides), so all of it is the first screen.
    pub fn reach(&self) -> Reach {
        let count = |action: InputAction| self.keys.iter().filter(|key| **key == action).count();
        Reach {
            up: count(InputAction::Up),
            down: count(InputAction::Down),
            left: count(InputAction::Left),
            right: count(InputAction::Right),
        }
    }

    /// `ready`: the first screen is in; `deadline`: WAIT is over; `home`: the
    /// home screen is still the screen the board was asked from.
    pub fn settle(&mut self, ready: bool, deadline: bool, home: bool) -> Settle {
        let Some(since) = self.since else {
            return Settle::Idle;
        };
        if !home {
            self.cancel();
            return Settle::Cancelled;
        }
        if !ready && !deadline {
            return Settle::Wait;
        }
        self.since = None;
        Settle::Up { ready, waited: since.elapsed(), keys: std::mem::take(&mut self.keys) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(planned: bool, library: bool, catalogues: &[bool]) -> FirstScreen<'_> {
        FirstScreen { planned, library, catalogues }
    }

    /// A board already in (the warm path): up at once, nothing waited for.
    #[test]
    fn a_board_that_is_in_goes_up_at_once() {
        assert!(ready(&screen(true, true, &[true, true, true]), [true, true].into_iter()));
        let mut gate = Gate::default();
        assert_eq!(gate.settle(true, false, true), Settle::Idle);
        assert_eq!(gate.press(InputAction::Down), Press::Pass);
    }

    /// Nothing missing from the first screen is waved through: not the plan,
    /// not the library, not a catalogue, not a picture on disk.
    #[test]
    fn a_first_screen_missing_anything_is_not_ready() {
        let all = [true, true, true];
        assert!(!ready(&screen(false, true, &all), std::iter::empty()));
        assert!(!ready(&screen(true, false, &all), std::iter::empty()));
        assert!(!ready(&screen(true, true, &[true, false, true]), std::iter::empty()));
        assert!(!ready(&screen(true, true, &all), [true, false, true].into_iter()));
        assert!(ready(&screen(true, true, &[]), std::iter::empty()));
    }

    #[test]
    fn it_waits_until_ready_or_the_deadline() {
        let mut gate = Gate::default();
        gate.begin(Instant::now());
        assert_eq!(gate.settle(false, false, true), Settle::Wait);
        assert!(gate.waiting());
        match gate.settle(false, true, true) {
            Settle::Up { ready, keys, .. } => {
                assert!(!ready);
                assert!(keys.is_empty());
            }
            other => panic!("{other:?}"),
        }
        // Once up, a late answer does not put it up again.
        assert_eq!(gate.settle(true, false, true), Settle::Idle);
        assert!(!gate.waiting());
    }

    /// The keys pressed while it comes are played on the board, in order,
    /// once.
    #[test]
    fn keys_kept_are_played_once_in_order() {
        let mut gate = Gate::default();
        gate.begin(Instant::now());
        for key in [InputAction::Down, InputAction::Right, InputAction::Right, InputAction::Ok] {
            assert_eq!(gate.press(key), Press::Held);
        }
        assert_eq!(gate.press(InputAction::VolumeUp), Press::Pass);
        assert_eq!(gate.reach(), Reach { down: 1, right: 2, ..Reach::default() });
        match gate.settle(true, false, true) {
            Settle::Up { ready: true, keys, .. } => assert_eq!(
                keys,
                vec![InputAction::Down, InputAction::Right, InputAction::Right, InputAction::Ok]
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(gate.settle(true, false, true), Settle::Idle);
        assert_eq!(gate.reach(), Reach::default());
    }

    /// Back stays on the home screen, and nothing answering later puts the
    /// board up; another key ends the wait and is acted on.
    #[test]
    fn back_and_other_keys_end_the_wait() {
        let mut gate = Gate::default();
        gate.begin(Instant::now());
        gate.press(InputAction::Down);
        assert_eq!(gate.press(InputAction::Back), Press::Cancelled);
        assert!(!gate.waiting());
        assert_eq!(gate.settle(true, false, true), Settle::Idle);

        gate.begin(Instant::now());
        assert_eq!(gate.press(InputAction::Home), Press::Pass);
        assert!(!gate.waiting());
        assert_eq!(gate.settle(true, true, true), Settle::Idle);
    }

    /// Another screen came up meanwhile (another account signed in, the home
    /// screen left): the board is not put over it, and its keys go nowhere.
    #[test]
    fn a_changed_screen_or_account_takes_the_wait_and_its_keys() {
        let mut gate = Gate::default();
        gate.begin(Instant::now());
        gate.press(InputAction::Right);
        assert_eq!(gate.settle(true, false, false), Settle::Cancelled);
        assert_eq!(gate.reach(), Reach::default());
        assert_eq!(gate.settle(true, false, true), Settle::Idle);

        gate.begin(Instant::now());
        gate.press(InputAction::Down);
        assert!(gate.cancel());
        assert_eq!(gate.reach(), Reach::default());
        assert_eq!(gate.settle(true, true, true), Settle::Idle);
    }
}
