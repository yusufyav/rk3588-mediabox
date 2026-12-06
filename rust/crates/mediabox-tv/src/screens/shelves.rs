//! Rows of posters, one per catalogue: the shape the catalogue screen and the
//! search results share.
//!
//! The focus model is the structural one used everywhere else: a row, a
//! column, and one remembered column per row, so walking down a shelf and back
//! up again lands where it started. The Slint models are kept beside the data
//! rather than rebuilt from it, so a picture arriving changes one tile rather
//! than every shelf on the panel.

use std::rc::Rc;

use slint::{Model, ModelRc, VecModel};

use crate::board_gate::Reach;
use crate::images::{ImageManager, Key};
use crate::state::{Item, POSTER_WIDTH, Shelf};
use crate::{PosterItem, RailModel};

/// How far either side of the focused poster is worth having ready.
///
/// Asymmetric was wrong, and the reason is where the rail puts the focus. It
/// pins the focused poster to the left edge and scrolls the strip under it --
/// so everything visible is ahead of the focus, and two behind was plenty --
/// *until the end of the strip*, where the scroll clamps and the focus walks
/// rightwards across a stationary rail instead. At the far end of a long
/// catalogue the focus sits at the right of the screen with seven posters
/// visible to its left, of which five were outside the window and had their
/// artwork taken away: the row emptied itself as the viewer arrived at it.
///
/// Nine posters fit across the panel at the reference's card width, and at
/// the end of a shelf -- on its "Tümünü Gör" -- the nine before it are all on
/// the panel, so the window is ten either way. That is one screenful behind
/// and one ahead, which is what "nearly visible" means on a rail that can
/// scroll both ways.
const BEHIND: usize = 10;
const AHEAD: usize = 10;

pub struct Shelves {
    pub shelves: Vec<Shelf>,
    /// Which shelf the remote is on.
    pub row: usize,
    columns: Vec<usize>,

    pub rails: Rc<VecModel<RailModel>>,
    tiles: Vec<Rc<VecModel<PosterItem>>>,
}

impl Shelves {
    pub fn new() -> Self {
        Self {
            shelves: Vec::new(),
            row: 0,
            columns: Vec::new(),
            rails: Rc::new(VecModel::default()),
            tiles: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.shelves.len()
    }

    pub fn row_len(&self, row: usize) -> usize {
        self.shelves.get(row).map(|shelf| shelf.items.len()).unwrap_or(0)
    }

    pub fn column(&self) -> usize {
        self.columns.get(self.row).copied().unwrap_or(0)
    }

    /// Back to the top: the first shelf with anything on it, and every shelf
    /// at its start. False when that is where the remote already is.
    pub fn to_top(&mut self) -> bool {
        let first = self.first_filled().unwrap_or(0);
        let at_top = self.row == first && self.columns.iter().all(|&column| column == 0);
        self.row = first;
        self.columns.iter_mut().for_each(|column| *column = 0);
        !at_top
    }

    /// The posters of the shelves' first screen: the shelf the remote is on
    /// and the two under it, from a poster before each one's place to the
    /// panel's edge -- and as many shelves down and posters along as the
    /// keys already pressed for it will take the remote, each way (`reach`).
    pub fn first_screen(&self, reach: Reach) -> impl Iterator<Item = &str> {
        self.first_window(reach).flat_map(move |(_, shelf, skip, take)| {
            shelf.items.iter().skip(skip).take(take).filter_map(|item| item.poster.as_deref())
        })
    }

    /// The shelves and posters `first_screen` covers: (row, shelf, first
    /// poster, how many). A board scrolled to its end shows the shelves
    /// above the remote's (as many as fill the panel, `FIRST_ROWS`), and a
    /// shelf scrolled to its end the posters before its place (`FIRST_POSTERS`).
    fn first_window(&self, reach: Reach) -> impl Iterator<Item = (usize, &Shelf, usize, usize)> {
        let top = self.row.saturating_sub(reach.up).min(self.shelves.len().saturating_sub(FIRST_ROWS));
        let rows = (self.row - top) + FIRST_ROWS + reach.down;
        self.shelves.iter().enumerate().skip(top).take(rows).map(move |(index, shelf)| {
            let column = self.columns.get(index).copied().unwrap_or(0);
            // The rail parks the remote's poster first, and stops at its
            // end (`Rail`'s `remote`): from a poster before it, or from the
            // last screenful's first.
            // Lefts kept take the place back as far: a poster before that.
            let skip = column
                .saturating_sub(1 + reach.left)
                .min(shelf.items.len().saturating_sub(FIRST_POSTERS));
            (index, shelf, skip, (column - skip) + FIRST_POSTERS + reach.right)
        })
    }

    /// What the shelves of `first_screen` are (`shelf_key`).
    pub fn first_screen_shelves(&self, reach: Reach) -> Vec<String> {
        self.first_window(reach).map(|(_, shelf, _, _)| shelf_key(shelf)).collect()
    }

    /// `first_screen`'s tiles whose model has no picture: (shelf, column, poster).
    pub fn first_screen_empty(&self, reach: Reach) -> Vec<(usize, usize, String)> {
        let mut empty = Vec::new();
        for (index, shelf, skip, take) in self.first_window(reach) {
            let Some(tiles) = self.tiles.get(index) else { continue };
            for (at, item) in shelf.items.iter().enumerate().skip(skip).take(take) {
                if let Some(url) = item.poster.as_deref()
                    && tiles.row_data(at).is_some_and(|tile| tile.art.size().width == 0)
                {
                    empty.push((index, at, url.to_string()));
                }
            }
        }
        empty
    }

    /// Every shelf's own remembered column, for each to be scrolled to its
    /// own: the one its artwork is loaded around.
    pub fn columns(&self) -> Vec<i32> {
        self.columns.iter().map(|&column| column as i32).collect()
    }

    /// The stops along a shelf: its titles, and "Tümünü Gör" after them when
    /// the shelf has one.
    fn stops(&self, row: usize) -> usize {
        let len = self.row_len(row);
        let more = self.shelves.get(row).is_some_and(|s| s.more.is_some());
        len + usize::from(more && len > 0)
    }

    /// Where "Tümünü Gör" leads, when the remote is on it.
    pub fn focused_more(&self) -> Option<&crate::state::More> {
        let shelf = self.shelves.get(self.row)?;
        (self.column() == shelf.items.len()).then_some(shelf.more.as_ref())?
    }

    pub fn focused(&self) -> Option<&Item> {
        self.shelves.get(self.row)?.items.get(self.column())
    }

    /// The poster at `row`, `column`, wherever the remote is.
    pub fn item_at(&self, row: usize, column: usize) -> Option<&Item> {
        self.shelves.get(row)?.items.get(column)
    }

    /// What is at a shelf's place, whatever row it is on now: the shelf
    /// (`shelf_key`) and its title there, or its "Tümünü Gör" past them.
    pub fn identity(&self, row: usize, column: usize) -> Option<String> {
        let shelf = self.shelves.get(row)?;
        let at = match shelf.items.get(column) {
            Some(item) => item.id.as_str(),
            None if column == shelf.items.len() && shelf.more.is_some() => "\u{1f}more",
            None => return None,
        };
        Some(format!("{}\u{1f}{at}", shelf_key(shelf)))
    }

    /// The first shelf with anything on it.
    pub fn first_filled(&self) -> Option<usize> {
        (0..self.len()).find(|row| self.row_len(*row) > 0)
    }

    pub fn is_empty(&self) -> bool {
        self.first_filled().is_none()
    }

    /// Rebuilds the shelves, keeping the remote on the same title if it is
    /// still there. A catalogue is re-read whenever its screen is opened, and
    /// focus that jumped each time would be unusable.
    ///
    /// A shelf is held by what it is, not by where it is: a catalogue that
    /// answers late is put in its place above the remote, and the remote
    /// stays on the shelf it was on, at the column it was at, rather than on
    /// whichever shelf now has that row number.
    pub fn set(&mut self, shelves: Vec<Shelf>) {
        // The same shelves in the same places -- the board's catalogues
        // filling in one by one -- change only what changed: a shelf that
        // answered gets its posters, every other shelf keeps its model and
        // the artwork already on it. Rebuilding every rail for each answer
        // is what made the interface redraw the whole board fifteen times.
        if self.same_places(&shelves) {
            self.refill(shelves);
            return;
        }
        // Shelves added or taken away -- the board's empty catalogues leaving
        // when its load is over, the library's shelf arriving -- with the
        // others in the same order: those others keep their models and
        // pictures, and only the ones added or taken away change.
        if self.reshape(&shelves) {
            self.refill(shelves);
            return;
        }
        let holding = self.focused().map(|item| item.id.clone());
        let holding_shelf = self.shelves.get(self.row).map(shelf_key);
        let columns: std::collections::HashMap<String, usize> = self
            .shelves
            .iter()
            .zip(&self.columns)
            .map(|(shelf, column)| (shelf_key(shelf), *column))
            .collect();

        self.shelves = shelves;
        if let Some(row) = holding_shelf.and_then(|key| {
            self.shelves
                .iter()
                .position(|shelf| shelf_key(shelf) == key)
        }) {
            self.row = row;
        }
        self.columns = self
            .shelves
            .iter()
            .map(|shelf| columns.get(&shelf_key(shelf)).copied().unwrap_or(0))
            .collect();
        self.columns.resize(self.len().max(1), 0);
        self.tiles.clear();

        let mut rails: Vec<RailModel> = Vec::with_capacity(self.shelves.len());
        for shelf in &self.shelves {
            let tiles: Vec<PosterItem> = shelf.items.iter().map(tile).collect();
            let model = Rc::new(VecModel::from(tiles));
            rails.push(RailModel {
                title: shelf.title.clone().into(),
                source: shelf.source.clone().into(),
                note: shelf.note.clone().into(),
                more: if shelf.more.is_some() { "Tümünü Gör".into() } else { Default::default() },
                items: ModelRc::from(model.clone()),
            });
            self.tiles.push(model);
        }
        self.rails.set_vec(rails);

        if self.row_len(self.row) == 0 {
            self.row = self.first_filled().unwrap_or(0);
        }
        if let Some(id) = holding {
            if let Some(column) = self
                .shelves
                .get(self.row)
                .and_then(|shelf| shelf.items.iter().position(|item| item.id == id))
            {
                self.columns[self.row] = column;
            }
        }
        self.clamp();
    }

    /// Whether `shelves` are the shelves shown, in the same order.
    fn same_places(&self, shelves: &[Shelf]) -> bool {
        !self.shelves.is_empty()
            && self.shelves.len() == shelves.len()
            && self.tiles.len() == shelves.len()
            && self
                .shelves
                .iter()
                .zip(shelves)
                .all(|(shown, new)| shelf_key(shown) == shelf_key(new))
    }

    /// Removes the shelves `shelves` no longer has and inserts the ones it
    /// adds, leaving every other shelf's models as they are, so that the
    /// shelves line up with `shelves` place for place. False, and nothing
    /// changed, when the shelves both have are in a different order.
    fn reshape(&mut self, shelves: &[Shelf]) -> bool {
        if self.shelves.is_empty() || self.tiles.len() != self.shelves.len() {
            return false;
        }
        let wanted: Vec<String> = shelves.iter().map(shelf_key).collect();
        let kept: Vec<String> = self
            .shelves
            .iter()
            .map(shelf_key)
            .filter(|key| wanted.contains(key))
            .collect();
        let common: Vec<&String> = wanted.iter().filter(|key| kept.contains(key)).collect();
        if common.len() != kept.len() || common.iter().zip(&kept).any(|(a, b)| *a != b) {
            return false;
        }
        let holding = self.shelves.get(self.row).map(shelf_key);
        self.columns.resize(self.shelves.len(), 0);
        for index in (0..self.shelves.len()).rev() {
            if !wanted.contains(&shelf_key(&self.shelves[index])) {
                self.shelves.remove(index);
                self.tiles.remove(index);
                self.columns.remove(index);
                self.rails.remove(index);
            }
        }
        for (index, shelf) in shelves.iter().enumerate() {
            if self.shelves.get(index).map(shelf_key).as_ref() == Some(&wanted[index]) {
                continue;
            }
            let tiles: Vec<PosterItem> = shelf.items.iter().map(tile).collect();
            let model = Rc::new(VecModel::from(tiles));
            self.rails.insert(
                index,
                RailModel {
                    title: shelf.title.clone().into(),
                    source: shelf.source.clone().into(),
                    note: shelf.note.clone().into(),
                    more: if shelf.more.is_some() {
                        "Tümünü Gör".into()
                    } else {
                        Default::default()
                    },
                    items: ModelRc::from(model.clone()),
                },
            );
            self.tiles.insert(index, model);
            self.shelves.insert(index, shelf.clone());
            self.columns.insert(index, 0);
        }
        if let Some(row) = holding.and_then(|key| wanted.iter().position(|held| *held == key)) {
            self.row = row;
        }
        true
    }

    /// Puts what each shelf now holds into the models already on the panel,
    /// writing only the tiles and rails that differ. A tile that is still
    /// the same title keeps its artwork.
    fn refill(&mut self, shelves: Vec<Shelf>) {
        let holding = self.focused().map(|item| item.id.clone());
        for (index, shelf) in shelves.iter().enumerate() {
            let tiles = &self.tiles[index];
            let count = shelf.items.len();
            for (column, item) in shelf.items.iter().enumerate() {
                let mut fresh = tile(item);
                match tiles.row_data(column) {
                    Some(old) => {
                        if old.id == fresh.id {
                            fresh.art = old.art.clone();
                        }
                        if old != fresh {
                            tiles.set_row_data(column, fresh);
                        }
                    }
                    None => tiles.push(fresh),
                }
            }
            while tiles.row_count() > count {
                tiles.remove(tiles.row_count() - 1);
            }
            if let Some(mut rail) = self.rails.row_data(index) {
                let more: slint::SharedString = if shelf.more.is_some() {
                    "Tümünü Gör".into()
                } else {
                    Default::default()
                };
                if rail.title != shelf.title.as_str()
                    || rail.source != shelf.source.as_str()
                    || rail.note != shelf.note.as_str()
                    || rail.more != more
                {
                    rail.title = shelf.title.clone().into();
                    rail.source = shelf.source.clone().into();
                    rail.note = shelf.note.clone().into();
                    rail.more = more;
                    self.rails.set_row_data(index, rail);
                }
            }
        }
        self.shelves = shelves;
        if self.row_len(self.row) == 0 {
            self.row = self.first_filled().unwrap_or(0);
        }
        if let Some(id) = holding
            && let Some(column) = self
                .shelves
                .get(self.row)
                .and_then(|shelf| shelf.items.iter().position(|item| item.id == id))
        {
            self.columns[self.row] = column;
        }
        self.clamp();
    }

    /// Empties it, and forgets where the remote was: a new set of results is
    /// not the old one moved.
    pub fn clear(&mut self) {
        self.set(Vec::new());
        self.row = 0;
        self.columns.iter_mut().for_each(|column| *column = 0);
    }

    fn clamp(&mut self) {
        let len = self.stops(self.row);
        if len > 0 {
            if let Some(slot) = self.columns.get_mut(self.row) {
                *slot = (*slot).min(len - 1);
            }
        }
    }

    /// The remote onto a poster a pointer is over -- or "Tümünü Gör", one
    /// past the shelf's last poster -- as Up, Down, Left and Right would put
    /// it there.
    pub fn point(&mut self, row: usize, column: usize) -> crate::pointer::Aim {
        use crate::pointer::Aim;
        if column >= self.stops(row) {
            return Aim::Refused;
        }
        if self.columns.len() <= row {
            self.columns.resize(row + 1, 0);
        }
        let mut place = (self.row, self.columns[row]);
        let aim = Aim::set(&mut place, (row, column), true);
        self.row = place.0;
        self.columns[row] = place.1;
        aim
    }

    /// Up or down a shelf, stepping over the ones that arrived empty. False
    /// when there is no shelf that way, so the caller can decide what is past
    /// the edge.
    pub fn step_row(&mut self, dy: i32) -> bool {
        let mut row = self.row as i32 + dy;
        while row >= 0 && (row as usize) < self.len() && self.row_len(row as usize) == 0 {
            row += dy.signum();
        }
        if row < 0 || row as usize >= self.len() || row as usize == self.row {
            return false;
        }
        self.row = row as usize;
        self.clamp();
        true
    }

    /// Along the shelf. False at either end.
    pub fn step_column(&mut self, dx: i32) -> bool {
        let len = self.stops(self.row);
        if len == 0 {
            return false;
        }
        let current = self.column() as i32;
        let next = (current + dx).clamp(0, len as i32 - 1);
        if next == current {
            return false;
        }
        self.columns[self.row] = next as usize;
        true
    }

    /// Asks for what the panel is showing and what it is about to, and hands
    /// over whatever has arrived. Everything outside the window is given an
    /// empty image, which is what keeps the whole catalogue off the GPU.
    ///
    /// `anchor` is the shelf the panel is centred on, which is the focused
    /// one; -1 when the remote is above the first. `shown` is the first
    /// poster a shelf a pointer moved along shows: its window is around what
    /// is on the panel rather than its remembered column.
    pub fn sync_artwork(
        &mut self,
        images: &mut ImageManager,
        anchor: i32,
        shown: &dyn Fn(usize) -> Option<usize>,
    ) {
        for (index, shelf) in self.shelves.iter().enumerate() {
            if shelf.items.is_empty() {
                continue;
            }
            // This shelf and the two either side of it. Further than that is
            // not about to be on the panel, and holding it would be holding
            // the catalogue.
            //
            // One either side was not enough for the same reason eight
            // posters are needed behind the focus: the screen shows three
            // rails at once, and at the bottom of the list the focus stops
            // moving the strip and walks down it, so the rail two above the
            // focused one is still in front of the viewer when its artwork is
            // taken away.
            let nearby = (index as i32 - anchor).abs() <= 2;
            // Nine posters fit across: the middle of what is shown.
            let centre = shown(index)
                .map(|first| first + 4)
                .unwrap_or_else(|| self.columns.get(index).copied().unwrap_or(0));
            let last = shelf.items.len() - 1;
            let from = centre.saturating_sub(BEHIND);
            let to = (centre + AHEAD).min(last);

            let Some(tiles) = self.tiles.get(index) else {
                continue;
            };

            for (column, item) in shelf.items.iter().enumerate() {
                let inside = nearby && column >= from && column <= to;
                let Some(mut tile) = tiles.row_data(column) else {
                    continue;
                };

                let wanted = if inside {
                    item.poster
                        .as_deref()
                        .map(|url| Key::new(url, POSTER_WIDTH))
                } else {
                    None
                };

                let art = match &wanted {
                    Some(key) => {
                        images.want(key);
                        images.get(key).unwrap_or_default()
                    }
                    None => slint::Image::default(),
                };

                // Only write back when it actually changed: set_row_data is
                // what makes Slint redraw the tile.
                let had = tile.art.size().width > 0;
                let has = art.size().width > 0;
                if had != has {
                    tile.art = art;
                    tiles.set_row_data(column, tile);
                }
            }
        }
    }
}

/// The most shelves the board's first screen shows at any interface zoom
/// (3 at 75 and 100 %, fewer above), and the most posters along a shelf
/// (`Metrics.row-items`: 10 at 75 %).
pub const FIRST_ROWS: usize = 3;
pub const FIRST_POSTERS: usize = 10;

/// The shelves a load brings while the board is on the panel, as they go
/// on it: the shelves in front of the viewer and above them -- `shown` up to
/// `through` -- stay in their places, each with what the load has for it (or
/// as it was, if the load left it off); a shelf the load puts before or
/// among them is not put there now; after them, the board is as the load
/// has it. What is held back is there the next time the board is opened.
/// A shelf in front that the load left off keeps its place and none of its
/// titles: they are no longer the shelf's, and are not there to be opened.
pub fn hold_viewport(shown: &[Shelf], next: Vec<Shelf>, through: usize) -> Vec<Shelf> {
    let head: Vec<String> = shown.iter().take(through + 1).map(shelf_key).collect();
    // A load with nothing yet (`App::show_board` holds only while it is on):
    // the shelves in front keep their places, and none of their titles.
    if next.is_empty() {
        return shown.iter().take(through + 1).map(|was| Shelf { items: Vec::new(), ..was.clone() }).collect();
    }
    let Some(last) = next.iter().rposition(|shelf| head.contains(&shelf_key(shelf))) else {
        return next;
    };
    let mut held: Vec<Shelf> = head
        .iter()
        .zip(shown)
        .map(|(key, was)| {
            next.iter().find(|shelf| shelf_key(shelf) == *key).cloned().unwrap_or_else(|| Shelf {
                items: Vec::new(),
                ..was.clone()
            })
        })
        .collect();
    held.extend(next.into_iter().skip(last + 1).filter(|shelf| !head.contains(&shelf_key(shelf))));
    held
}

fn tile(item: &Item) -> PosterItem {
    PosterItem {
        id: item.id.clone().into(),
        kind: item.kind.clone().into(),
        title: item.title.clone().into(),
        subtitle: item.year.clone().unwrap_or_default().into(),
        art: slint::Image::default(),
        hue: item.hue,
        progress: item.progress,
        local: item.local,
        // A board row's titles carry no watched badge: the reference's
        // catalogue previews have none, and its continuing ones (`LibItem`)
        // do not pass theirs on.
        watched: false,
        dismissable: item.continuing,
    }
}

/// What a shelf is, whatever row it is on: its catalogue, "İzlemeye devam
/// edin", or its title.
pub fn shelf_key(shelf: &Shelf) -> String {
    match &shelf.more {
        Some(crate::state::More::Catalogue { addon_id, kind, id }) => {
            format!("catalogue\n{addon_id}\n{kind}\n{id}")
        }
        Some(crate::state::More::Continuing) => "continuing".into(),
        None => format!("title\n{}", shelf.title),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn shelf(name: &str, count: usize) -> Shelf {
        Shelf {
            title: name.into(),
            source: String::new(),
            more: None,
            note: String::new(),
            items: (0..count)
                .map(|i| Item::stub(&format!("{name}-{i}")))
                .collect(),
        }
    }

    fn picture() -> slint::Image {
        slint::Image::from_rgba8(slint::SharedPixelBuffer::new(1, 1))
    }

    fn titles(shelves: &[Shelf]) -> Vec<&str> {
        shelves.iter().map(|shelf| shelf.title.as_str()).collect()
    }

    /// A board on the panel: a shelf answering late above the ones in front
    /// of the viewer ("İzlemeye devam edin") is held back, one of them ending
    /// empty stays, and below them the board is as the load has it.
    #[test]
    fn the_shelves_in_front_of_the_viewer_keep_their_places() {
        let shown = vec![shelf("a", 3), shelf("b", 0), shelf("c", 2), shelf("d", 2), shelf("e", 1), shelf("f", 1)];
        // "cw" comes before them, "b" ends empty and is left off, "f" is left
        // off below them, "g" comes after them; "a" answers anew.
        let next = vec![shelf("cw", 2), shelf("a", 4), shelf("c", 2), shelf("d", 2), shelf("e", 1), shelf("g", 1)];
        let held = hold_viewport(&shown, next, 3);
        assert_eq!(titles(&held), ["a", "b", "c", "d", "e", "g"]);
        assert_eq!(held[0].items.len(), 4, "a shelf in front keeps what the load brings it");
        assert_eq!(held[1].items.len(), 0, "one the load left off keeps its place, until the board is opened again");
    }

    /// The first screen of a board scrolled to its end: the shelves above
    /// the remote's that fill the panel, and the posters before its place
    /// on a shelf scrolled to its end, are covered as well as the ones
    /// after it; nowhere near an end, it is the remote's shelf on.
    #[test]
    fn the_first_screen_covers_what_a_board_at_its_end_shows() {
        let mut shelves = Shelves::new();
        shelves.set(vec![shelf("a", 20), shelf("b", 20), shelf("c", 20), shelf("d", 20), shelf("e", 100)]);
        let window = |shelves: &Shelves, down| -> Vec<(usize, usize, usize)> {
            shelves.first_window(Reach { down, ..Reach::default() }).map(|(row, _, skip, take)| (row, skip, take)).collect()
        };
        // On "b", column 4: from "b" down, from a poster before the place
        // through the screenful the rail parks at it (4 to 13).
        shelves.row = 1;
        shelves.columns[1] = 4;
        assert_eq!(window(&shelves, 0), [(1, 3, 11), (2, 0, 10), (3, 0, 10)]);
        // A Down kept for the board: one shelf more.
        assert_eq!(window(&shelves, 1).len(), 4);
        // Two Lefts and an Up kept: back to column 2, a poster before it,
        // and the shelf above.
        let back: Vec<(usize, usize, usize)> = shelves
            .first_window(Reach { up: 1, left: 2, ..Reach::default() })
            .map(|(row, _, skip, take)| (row, skip, take))
            .collect();
        assert_eq!(back[0], (0, 0, 10));
        assert_eq!(back[1], (1, 1, 13));
        // On the last shelf, at its "Tümünü Gör": the two shelves above it
        // are on the panel, and its last ten posters.
        shelves.row = 4;
        shelves.columns[4] = 100;
        assert_eq!(window(&shelves, 0), [(2, 0, 10), (3, 0, 10), (4, 90, 20)]);
    }

    /// A load with nothing for now while it is still on (the library has
    /// emptied "İzlemeye devam edin", the catalogue has not answered): the
    /// shelves in front keep their places and none of their titles.
    #[test]
    fn a_load_with_nothing_yet_keeps_the_places_in_front_empty() {
        let shown = vec![shelf("cw", 3), shelf("a", 2)];
        let held = hold_viewport(&shown, Vec::new(), 3);
        assert_eq!(titles(&held), ["cw", "a"]);
        assert!(held.iter().all(|shelf| shelf.items.is_empty()));
    }

    /// "İzlemeye devam edin" in front of the viewer, emptied by a late
    /// library answer while the catalogues stay: its place stays, and none
    /// of the titles it no longer has can be opened from it.
    #[test]
    fn a_shelf_in_front_the_load_left_off_keeps_its_place_and_not_its_titles() {
        let shown = vec![shelf("cw", 3), shelf("a", 2), shelf("b", 2)];
        let next = vec![shelf("a", 2), shelf("b", 2)];
        let held = hold_viewport(&shown, next, 3);
        assert_eq!(titles(&held), ["cw", "a", "b"]);
        assert!(held[0].items.is_empty(), "{:?}", held[0].items.len());
        assert_eq!(held[1].items.len(), 2);
    }

    /// Nothing on the panel yet, or none of it in the load (another account):
    /// the load's shelves as they are.
    #[test]
    fn with_nothing_to_hold_the_load_is_the_board() {
        let next = vec![shelf("cw", 1), shelf("a", 1)];
        assert_eq!(titles(&hold_viewport(&[], next.clone(), 3)), ["cw", "a"]);
        assert!(hold_viewport(&[], Vec::new(), 3).is_empty());
        assert_eq!(titles(&hold_viewport(&[shelf("x", 1)], next, 3)), ["cw", "a"]);
    }

    #[test]
    fn a_catalogue_that_answers_fills_its_own_shelf_and_no_other_is_rebuilt() {
        // The board as it is laid out before its catalogues answer: every
        // shelf in its place, the second still empty.
        let mut shelves = Shelves::new();
        shelves.set(vec![shelf("a", 3), shelf("b", 0), shelf("c", 2)]);
        let models: Vec<_> = shelves.tiles.iter().map(Rc::clone).collect();
        // A poster of the first shelf already has its picture.
        let mut first = shelves.tiles[0].row_data(1).unwrap();
        first.art = picture();
        shelves.tiles[0].set_row_data(1, first);
        shelves.step_column(1);

        shelves.set(vec![shelf("a", 3), shelf("b", 4), shelf("c", 2)]);

        for (index, model) in models.iter().enumerate() {
            assert!(
                Rc::ptr_eq(model, &shelves.tiles[index]),
                "shelf {index} kept its model"
            );
        }
        assert_eq!(shelves.rails.row_count(), 3);
        assert_eq!(
            shelves.tiles[1].row_count(),
            4,
            "the shelf that answered is filled"
        );
        assert!(
            shelves.tiles[0].row_data(1).unwrap().art.size().width > 0,
            "a poster already drawn keeps its picture"
        );
        assert_eq!(
            (shelves.row, shelves.column()),
            (0, 1),
            "the remote stays where it was"
        );

        // A different title in a place takes the place's picture away.
        let mut changed = shelf("a", 3);
        changed.items[1] = Item::stub("other");
        shelves.set(vec![changed, shelf("b", 4), shelf("c", 2)]);
        assert_eq!(shelves.tiles[0].row_data(1).unwrap().art.size().width, 0);
        assert_eq!(shelves.tiles[0].row_data(1).unwrap().id, "other");
    }

    #[test]
    fn a_shelf_taken_away_or_added_leaves_the_others_models_and_pictures() {
        let mut shelves = Shelves::new();
        shelves.set(vec![shelf("a", 3), shelf("b", 0), shelf("c", 2)]);
        let (a, c) = (Rc::clone(&shelves.tiles[0]), Rc::clone(&shelves.tiles[2]));
        let mut drawn = shelves.tiles[2].row_data(1).unwrap();
        drawn.art = picture();
        shelves.tiles[2].set_row_data(1, drawn);
        assert!(shelves.step_row(1), "onto c, past the empty b");
        assert_eq!(shelves.row, 2);

        // The load is over and the empty catalogue leaves the board.
        shelves.set(vec![shelf("a", 3), shelf("c", 2)]);
        assert_eq!(shelves.rails.row_count(), 2);
        assert!(Rc::ptr_eq(&a, &shelves.tiles[0]));
        assert!(Rc::ptr_eq(&c, &shelves.tiles[1]));
        assert!(shelves.tiles[1].row_data(1).unwrap().art.size().width > 0);
        assert_eq!(shelves.row, 1, "the remote stays on c");

        // A shelf arriving above keeps them too.
        shelves.set(vec![shelf("lib", 1), shelf("a", 3), shelf("c", 2)]);
        assert!(Rc::ptr_eq(&a, &shelves.tiles[1]));
        assert!(Rc::ptr_eq(&c, &shelves.tiles[2]));
        assert_eq!(shelves.row, 2, "still on c");
    }

    #[test]
    fn shelves_in_another_order_are_laid_out_again() {
        let mut shelves = Shelves::new();
        shelves.set(vec![shelf("a", 3), shelf("c", 2)]);
        let first = Rc::clone(&shelves.tiles[0]);
        shelves.set(vec![shelf("c", 2), shelf("a", 3)]);
        assert_eq!(shelves.rails.row_count(), 2);
        let replaced = !Rc::ptr_eq(&first, &shelves.tiles[0]);
        assert!(replaced, "a new layout, new models");
    }

    #[test]
    fn each_shelf_remembers_its_own_column() {
        let mut shelves = Shelves::new();
        shelves.set(vec![shelf("a", 9), shelf("b", 9)]);
        shelves.step_column(1);
        shelves.step_column(1);
        assert!(shelves.step_row(1));
        assert_eq!(shelves.column(), 0);
        assert!(shelves.step_row(-1));
        assert_eq!(shelves.column(), 2);
    }

    #[test]
    fn an_empty_shelf_is_stepped_over_and_the_edges_say_so() {
        let mut shelves = Shelves::new();
        shelves.set(vec![shelf("a", 3), shelf("empty", 0), shelf("c", 3)]);
        assert!(!shelves.step_row(-1), "nothing above the first shelf");
        assert!(shelves.step_row(1));
        assert_eq!(shelves.row, 2);
        assert!(!shelves.step_row(1), "nothing below the last shelf");
    }

    #[test]
    fn a_shelf_answering_above_keeps_the_remote_where_it_was() {
        let mut shelves = Shelves::new();
        shelves.set(vec![shelf("a", 9), shelf("c", 9)]);
        assert!(shelves.step_row(1));
        shelves.step_column(1);
        shelves.step_column(1);
        // "b" answered late and is put in its place, above the remote.
        shelves.set(vec![shelf("a", 9), shelf("b", 9), shelf("c", 9)]);
        assert_eq!((shelves.row, shelves.column()), (2, 2));
        assert_eq!(shelves.focused().map(|item| item.id.as_str()), Some("c-2"));
        // And when a shelf above goes, the remote follows its own.
        shelves.set(vec![shelf("b", 9), shelf("c", 9)]);
        assert_eq!((shelves.row, shelves.column()), (1, 2));
        assert_eq!(shelves.focused().map(|item| item.id.as_str()), Some("c-2"));
    }

    #[test]
    fn clearing_forgets_the_old_position() {
        let mut shelves = Shelves::new();
        shelves.set(vec![shelf("a", 9), shelf("b", 9)]);
        shelves.step_row(1);
        shelves.step_column(1);
        shelves.clear();
        shelves.set(vec![shelf("x", 4), shelf("y", 4)]);
        assert_eq!((shelves.row, shelves.column()), (0, 0));
    }

    #[test]
    fn right_past_the_last_title_is_see_all() {
        let mut shelves = Shelves::new();
        let mut row = shelf("a", 2);
        row.more = Some(crate::state::More::Continuing);
        shelves.set(vec![row]);
        assert!(shelves.step_column(1));
        assert!(shelves.focused_more().is_none());
        assert!(shelves.step_column(1));
        assert_eq!(shelves.focused_more(), Some(&crate::state::More::Continuing));
        assert!(shelves.focused().is_none());
        assert!(!shelves.step_column(1), "nothing past it");
    }
}

