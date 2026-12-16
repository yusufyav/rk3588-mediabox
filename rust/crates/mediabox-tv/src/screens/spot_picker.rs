//! "Günün Seçimi katalogları": the spotlight's catalogue picker, as
//! stremio-web's `CatalogPicker` -- its header and "Varsayılanı kullan", the
//! search, the tray of the chosen ones and every board catalogue under its
//! addon, three to a row -- and `useBoardSpotlight`'s rules for choosing:
//! at most three, never none, the defaults when none are chosen.
//!
//! The remote walks it a row at a time: the header's two buttons, the
//! search, the tray's remove buttons, then the cards. Ok on a card chooses
//! it or lets it go; Back closes the picker (or stops typing first).

use crate::prefs::{CatalogKey, SPOTLIGHT_MAX};

/// A catalogue it lists: a board shelf that is a catalogue.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub key: CatalogKey,
    pub title: String,
    pub addon: String,
    /// The board shelf it is.
    pub shelf: usize,
    /// One of the defaults (`catalog.default`).
    pub default: bool,
}

/// What the remote can be on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Reset,
    Close,
    Search,
    /// The remove button of the tray's chip at this place.
    Remove(usize),
    /// The card of this entry.
    Card(usize),
}

/// What a press asks of the application.
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    Moved,
    Unchanged,
    Close,
    /// Keep these as the spotlight's catalogues (empty: the defaults).
    Keep(Vec<CatalogKey>),
    /// `nudge`: no room for another (false), or the last one (true).
    Nudge(bool),
}

#[derive(Debug, Clone, Default)]
pub struct SpotPicker {
    pub row: usize,
    pub column: usize,
    pub query: String,
    pub editing: bool,
}

/// A row of a group's grid, or its heading, laid out: in rem from the top
/// of the picker's body (`.groups`).
#[derive(Debug, Clone, PartialEq)]
pub struct Placed {
    pub entry: Option<usize>,
    /// The heading's addon and count, for a heading.
    pub heading: Option<(String, usize)>,
    pub x: f32,
    pub y: f32,
}

/// The body's measures (`CatalogGroups`, measured at 1920): its width less
/// the scrollbar, three columns 1.25rem apart, a 16:9 picture over a
/// caption of 0.7rem and a 1rem line; a heading 1.25rem over and 0.9rem
/// under its line.
pub const BODY_W: f32 = 830.0 / 15.0;
pub const GAP: f32 = 1.25;
pub const CARD_W: f32 = (BODY_W - 2.0 * GAP) / 3.0;
pub const ART_H: f32 = CARD_W * 9.0 / 16.0;
pub const CARD_H: f32 = ART_H + 0.7 + 19.0 / 15.0;
pub const HEADING_H: f32 = 1.25 + 19.0 / 15.0 + 0.9;

impl SpotPicker {
    /// The groups the query leaves: each addon's catalogues in board order,
    /// the addons in the order their first catalogue comes.
    pub fn groups(&self, entries: &[Entry]) -> Vec<(String, Vec<usize>)> {
        let query = self.query.trim().to_lowercase();
        let mut groups: Vec<(String, String, Vec<usize>)> = Vec::new();
        for (at, entry) in entries.iter().enumerate() {
            if !format!("{} {}", entry.title, entry.addon).to_lowercase().contains(&query) {
                continue;
            }
            match groups.iter_mut().find(|(id, _, _)| *id == entry.key.addon) {
                Some((_, _, list)) => list.push(at),
                None => groups.push((entry.key.addon.clone(), entry.addon.clone(), vec![at])),
            }
        }
        groups.into_iter().map(|(_, name, list)| (name, list)).collect()
    }

    /// Where each heading and card is, and the body's height.
    pub fn place(&self, entries: &[Entry]) -> (Vec<Placed>, f32) {
        let mut out = Vec::new();
        let mut y = 0.0;
        for (name, list) in self.groups(entries) {
            out.push(Placed { entry: None, heading: Some((name, list.len())), x: 0.0, y });
            y += HEADING_H;
            for (k, at) in list.iter().enumerate() {
                let (row, col) = (k / 3, k % 3);
                out.push(Placed {
                    entry: Some(*at),
                    heading: None,
                    x: col as f32 * (CARD_W + GAP),
                    y: y + row as f32 * (CARD_H + GAP),
                });
            }
            let rows = list.len().div_ceil(3);
            y += rows as f32 * CARD_H + rows.saturating_sub(1) as f32 * GAP;
        }
        (out, y)
    }

    /// The rows the remote walks.
    pub fn rows(&self, entries: &[Entry], picks: usize) -> Vec<Vec<Target>> {
        let mut rows = vec![vec![Target::Reset, Target::Close], vec![Target::Search]];
        if picks > 1 {
            rows.push((0..picks).map(Target::Remove).collect());
        }
        for (_, list) in self.groups(entries) {
            for chunk in list.chunks(3) {
                rows.push(chunk.iter().map(|at| Target::Card(*at)).collect());
            }
        }
        rows
    }

    pub fn target(&self, entries: &[Entry], picks: usize) -> Option<Target> {
        let rows = self.rows(entries, picks);
        rows.get(self.row).and_then(|row| row.get(self.column.min(row.len().saturating_sub(1)))).copied()
    }

    /// Opened: on the first card, as `useInitialFocus` puts it past the
    /// header.
    pub fn open(entries: &[Entry], picks: usize) -> Self {
        let mut picker = Self::default();
        let rows = picker.rows(entries, picks);
        picker.row = rows.iter().position(|row| matches!(row.first(), Some(Target::Card(_)))).unwrap_or(1);
        picker
    }

    /// The rows changed under the remote (a chip went): it stays in them.
    pub fn settle(&mut self, entries: &[Entry], picks: usize) {
        let rows = self.rows(entries, picks);
        self.row = self.row.min(rows.len().saturating_sub(1));
        if let Some(row) = rows.get(self.row) {
            self.column = self.column.min(row.len().saturating_sub(1));
        }
    }

    pub fn step(&mut self, dx: i32, dy: i32, entries: &[Entry], picks: usize) -> Act {
        if self.editing {
            return Act::Unchanged;
        }
        let rows = self.rows(entries, picks);
        if dy != 0 {
            let next = self.row as i32 + dy.signum();
            if next < 0 || next >= rows.len() as i32 {
                return Act::Unchanged;
            }
            self.row = next as usize;
            self.column = self.column.min(rows[self.row].len().saturating_sub(1));
            return Act::Moved;
        }
        if dx != 0 {
            let len = rows.get(self.row).map_or(0, Vec::len) as i32;
            let next = self.column as i32 + dx.signum();
            if next < 0 || next >= len {
                return Act::Unchanged;
            }
            self.column = next as usize;
            return Act::Moved;
        }
        Act::Unchanged
    }

    /// Ok. `picks` are the entries in force, in order; `defaults` the
    /// default ones.
    pub fn select(&mut self, entries: &[Entry], picks: &[usize], defaults: &[usize]) -> Act {
        let keys = |list: &[usize]| list.iter().map(|at| entries[*at].key.clone()).collect::<Vec<_>>();
        match self.target(entries, picks.len()) {
            Some(Target::Close) => Act::Close,
            Some(Target::Reset) if picks != defaults => Act::Keep(Vec::new()),
            Some(Target::Reset) => Act::Unchanged,
            Some(Target::Search) => {
                self.editing = true;
                Act::Moved
            }
            Some(Target::Remove(place)) if picks.len() > 1 => {
                let kept: Vec<usize> = picks.iter().enumerate().filter(|(k, _)| *k != place).map(|(_, at)| *at).collect();
                Act::Keep(keys(&kept))
            }
            Some(Target::Remove(_)) => Act::Nudge(true),
            // `toggle`.
            Some(Target::Card(at)) => {
                let chosen = picks.contains(&at);
                if !chosen && picks.len() < SPOTLIGHT_MAX {
                    let mut kept = picks.to_vec();
                    kept.push(at);
                    Act::Keep(keys(&kept))
                } else if chosen && picks.len() > 1 {
                    let kept: Vec<usize> = picks.iter().copied().filter(|pick| *pick != at).collect();
                    Act::Keep(keys(&kept))
                } else {
                    Act::Nudge(chosen)
                }
            }
            None => Act::Unchanged,
        }
    }

    /// Back: out of the search first, then the picker.
    pub fn back(&mut self) -> Act {
        if self.editing {
            self.editing = false;
            return Act::Moved;
        }
        Act::Close
    }

    /// A letter while the search is being typed into; Backspace (U+0008)
    /// takes one off.
    pub fn typed(&mut self, letter: char) -> bool {
        if !self.editing {
            return false;
        }
        if letter == '\u{8}' {
            if self.query.pop().is_none() {
                return false;
            }
        } else if !letter.is_control() {
            self.query.push(letter);
        } else {
            return false;
        }
        self.row = 1;
        self.column = 0;
        true
    }
}
