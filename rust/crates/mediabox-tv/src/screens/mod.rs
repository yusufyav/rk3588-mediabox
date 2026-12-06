//! The screens this interface has, as state rather than as drawing.
//!
//! Each of these is plain data and arithmetic: where the remote is, what it
//! means to move, what a press chooses. None of them talks to the control
//! plane, opens a socket or touches Slint, which is what makes the focus model
//! testable — and the focus model is the product on a television.

pub mod account;
pub mod audio;
pub mod content;
pub mod cooling;
pub mod ethernet;
pub mod output;
pub mod diagnostics;
pub mod discover;
pub mod library;
pub mod live;
pub mod media;
pub mod media_settings;
pub mod now_playing;
pub mod power;
pub mod search;
pub mod settings;
pub mod shelves;
pub mod spot_picker;
pub mod wireless;

/// The clock a timed question counts by -- a trial's countdown and the
/// guard before its answer is taken. The product reads the monotonic clock;
/// a test can hold it still (`hold_clock`), so a question painted twice is
/// the same question.
pub(crate) fn now() -> std::time::Instant {
    #[cfg(test)]
    if let Some(at) = HELD.with(std::cell::Cell::get) {
        return at;
    }
    std::time::Instant::now()
}

#[cfg(test)]
thread_local! {
    static HELD: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

/// The clock this test thread's timed questions read: held at `at`, or the
/// monotonic clock again with `None`.
#[cfg(test)]
pub(crate) fn hold_clock(at: Option<std::time::Instant>) {
    HELD.with(|held| held.set(at));
}

/// What a pointer is over on one of the catalogue's screens, as they draw
/// it: a place down the left, the search box across the top (both in the
/// shared frame, ui/chrome.slint), a poster of a grid, a poster of a shelf
/// (row, column; the column past the last poster is "Tümünü Gör").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogTarget {
    Place(usize),
    SearchBox,
    Item(usize),
    Shelf(usize, usize),
}
