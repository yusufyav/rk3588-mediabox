//! The catalogue, which is an application of the box rather than its home.
//!
//! This is what is behind the "Filmler ve Diziler" tile, laid out as the
//! reference's board: a column of places down the left, the search box across
//! the top, and a shelf per catalogue under it -- "İzlemeye devam edin" first,
//! every poster named, "Tümünü Gör" at the end of each shelf.
//!
//! The focus model is the same structural one as everywhere else: a row, a
//! column, and one remembered column per row, so walking down a shelf and back
//! up again lands where it started. Left off the first poster is the column of
//! places; Up off the first shelf is the search box.

use std::rc::Rc;

use slint::VecModel;

use crate::RailModel;
use crate::images::ImageManager;
use crate::screens::shelves::Shelves;
use crate::state::{Item, More, Shelf};

/// The places down the left, in the reference's order. The reference also has
/// a calendar and its addons there; this box has neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Board,
    Discover,
    Library,
    Settings,
}

pub const PLACES: [Place; 4] = [Place::Board, Place::Discover, Place::Library, Place::Settings];

impl Place {
    /// The mark, by its name in the reference's icon set.
    pub fn icon(self) -> &'static str {
        match self {
            Place::Board => "home",
            Place::Discover => "discover",
            Place::Library => "library",
            Place::Settings => "settings",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    Shelves,
    Places,
    Search,
    /// "Günün Seçimi" over the shelves: its buttons and its pager.
    Spotlight,
}

/// What the remote can be on in the spotlight, in the order its page puts
/// them: the slide's title (its logo, a link to the title's page), its
/// actions, then the `Pager`'s controls with a segment for each slide.
/// Left and Right walk the actions and the pager; the title is above the
/// actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpotButton {
    Title,
    Watch,
    Library,
    Trailer,
    Previous,
    /// The pager's segment of this slide (`onSelect`).
    Segment(usize),
    Next,
    Pause,
}

impl SpotButton {
    /// One of the slide's own actions, under its title.
    fn is_action(self) -> bool {
        matches!(self, SpotButton::Watch | SpotButton::Library | SpotButton::Trailer)
    }
}

/// The spotlight's carousel (`useCarousel`): the slide on, and whether it
/// has stopped turning -- by a hand on its controls, or by the remote coming
/// into it (`onFocus={pause}`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Carousel {
    pub slides: usize,
    pub index: usize,
    pub paused: bool,
    /// The buttons the slide on has, in order.
    pub buttons: Vec<SpotButton>,
    pub focus: usize,
}

pub struct Media {
    shelves: Shelves,
    pub zone: Zone,
    pub place: usize,
    /// Whether the viewer has moved yet. Until they have, the remote is put
    /// on the first poster the moment there is one.
    moved: bool,
    /// Whether the board has been put on the panel since it was last opened.
    /// Until it has, the shelves answering decide where the remote starts;
    /// after, what the viewer is looking at keeps its place.
    presented: bool,
    /// The focused poster's menu, when it is open: the line the remote is on.
    pub menu: Option<usize>,
    /// The title the open menu is of: a load that takes it from under the
    /// menu closes the menu, and nothing it offers is done to another.
    menu_of: Option<String>,
    /// "Günün Seçimi", while it is on the board.
    pub spot: Option<Carousel>,
}

/// What the menu of a poster on "İzlemeye devam edin" offers, as the
/// reference's board does for it (LibItem, with no player link and not
/// removable there): its details, and "Vazgeç" -- off the shelf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAct {
    Details,
    Dismiss,
}

pub const MENU: [MenuAct; 2] = [MenuAct::Details, MenuAct::Dismiss];

impl MenuAct {
    pub fn label(self) -> &'static str {
        match self {
            MenuAct::Details => "Ayrıntılar",
            MenuAct::Dismiss => "Vazgeç",
        }
    }
}

impl Media {
    pub fn new() -> Self {
        Self {
            shelves: Shelves::new(),
            zone: Zone::Shelves,
            place: 0,
            moved: false,
            presented: false,
            menu: None,
            menu_of: None,
            spot: None,
        }
    }

    /// The spotlight's slides and the buttons of the one on, or none. A new
    /// set of slides starts at the first; the same set keeps its place.
    pub fn set_spotlight(&mut self, slides: usize, buttons: Vec<SpotButton>) {
        if slides == 0 {
            self.spot = None;
            if self.zone == Zone::Spotlight {
                self.zone = if self.shelves.is_empty() { Zone::Search } else { Zone::Shelves };
            }
            return;
        }
        let spot = self.spot.get_or_insert_with(Carousel::default);
        if spot.slides != slides {
            spot.index = spot.index.min(slides - 1);
        }
        spot.slides = slides;
        // The remote stays on the button it is on, wherever the new set puts
        // it -- a slide without a trailer has one button fewer.
        let was = spot.buttons.get(spot.focus).copied();
        spot.focus = was
            .and_then(|was| buttons.iter().position(|b| *b == was))
            .unwrap_or_else(|| spot.focus.min(buttons.len().saturating_sub(1)));
        spot.buttons = buttons;
    }

    /// `go(index ± 1)`: by a hand (stopping it) or by the pager's fill.
    pub fn turn(&mut self, by: i32, manual: bool) -> bool {
        let Some(spot) = self.spot.as_mut() else {
            return false;
        };
        let n = spot.slides as i32;
        spot.index = (((spot.index as i32 + by) % n) + n) as usize % spot.slides;
        if manual {
            spot.paused = true;
        }
        true
    }

    /// The button the remote is on in the spotlight.
    pub fn spot_button(&self) -> Option<SpotButton> {
        if self.zone != Zone::Spotlight {
            return None;
        }
        self.spot.as_ref().and_then(|spot| spot.buttons.get(spot.focus).copied())
    }

    /// `go(slide)` from the pager's segment: that slide, stopped.
    pub fn show_slide(&mut self, slide: usize) -> bool {
        let Some(spot) = self.spot.as_mut() else {
            return false;
        };
        spot.index = slide.min(spot.slides.saturating_sub(1));
        spot.paused = true;
        true
    }

    fn into_spotlight(&mut self) -> bool {
        match self.spot.as_mut() {
            Some(spot) => {
                spot.paused = true;
                // Onto "İzle", the slide's first action.
                if let Some(at) = spot.buttons.iter().position(|b| *b == SpotButton::Watch) {
                    spot.focus = at;
                }
                self.zone = Zone::Spotlight;
                true
            }
            None => false,
        }
    }

    pub fn rails(&self) -> Rc<VecModel<RailModel>> {
        self.shelves.rails.clone()
    }

    /// The shelf the remote is on, or was last on.
    pub fn row(&self) -> usize {
        self.shelves.row
    }

    pub fn column(&self) -> usize {
        self.shelves.column()
    }

    pub fn columns(&self) -> Vec<i32> {
        self.shelves.columns()
    }

    pub fn focused(&self) -> Option<&Item> {
        if self.zone != Zone::Shelves {
            return None;
        }
        self.shelves.focused()
    }

    /// The poster at `row`, `column` of the board, wherever the remote is:
    /// what a pointer's long press is on before it moves any focus.
    pub fn item_at(&self, row: usize, column: usize) -> Option<&Item> {
        self.shelves.item_at(row, column)
    }

    /// The shelf and title at a place (`Shelves::identity`).
    pub fn identity(&self, row: usize, column: usize) -> Option<String> {
        self.shelves.identity(row, column)
    }

    /// Where "Tümünü Gör" leads, when the remote is on it.
    pub fn focused_more(&self) -> Option<&More> {
        if self.zone != Zone::Shelves {
            return None;
        }
        self.shelves.focused_more()
    }

    /// The place the remote is on, in the column down the left.
    /// The remote onto what a pointer is over: a poster of a shelf, a place,
    /// the search box. Nothing under a poster's open menu.
    pub fn point(&mut self, target: super::CatalogTarget) -> crate::pointer::Aim {
        use super::CatalogTarget;
        use crate::pointer::Aim;
        if self.menu.is_some() {
            return Aim::Refused;
        }
        let zone = self.zone;
        let aim = match target {
            CatalogTarget::Shelf(row, column) => {
                let aim = self.shelves.point(row, column);
                if aim.taken() {
                    self.zone = Zone::Shelves;
                }
                aim
            }
            CatalogTarget::Place(at) => {
                let aim = Aim::set(&mut self.place, at, at < PLACES.len());
                if aim.taken() {
                    self.zone = Zone::Places;
                }
                aim
            }
            CatalogTarget::SearchBox => {
                self.zone = Zone::Search;
                Aim::Here
            }
            CatalogTarget::Item(_) => Aim::Refused,
        };
        if aim == Aim::Here && zone != self.zone {
            return Aim::Moved;
        }
        if aim.taken() {
            self.moved = true;
        }
        aim
    }

    /// The spotlight's button a pointer is over: the remote onto it, as Up
    /// into the spotlight goes -- the carousel stopped (`onFocus={pause}`).
    pub fn point_spot(&mut self, button: SpotButton) -> crate::pointer::Aim {
        use crate::pointer::Aim;
        if self.menu.is_some() {
            return Aim::Refused;
        }
        let zone = self.zone;
        let Some(spot) = self.spot.as_mut() else {
            return Aim::Refused;
        };
        let Some(at) = spot.buttons.iter().position(|b| *b == button) else {
            return Aim::Refused;
        };
        let aim = Aim::set(&mut spot.focus, at, true);
        spot.paused = true;
        self.zone = Zone::Spotlight;
        self.moved = true;
        if zone != self.zone {
            return Aim::Moved;
        }
        aim
    }

    /// A line of the open menu a pointer is over.
    pub fn point_menu(&mut self, line: usize) -> crate::pointer::Aim {
        match self.menu.as_mut() {
            Some(at) => crate::pointer::Aim::set(at, line, line < MENU.len()),
            None => crate::pointer::Aim::Refused,
        }
    }

    /// A poster's menu is open over the board.
    pub fn modal(&self) -> bool {
        self.menu.is_some()
    }

    pub fn focused_place(&self) -> Option<Place> {
        (self.zone == Zone::Places).then(|| PLACES.get(self.place).copied())?
    }

    /// Rebuilds the shelves, keeping the remote on the same title if it is
    /// still there. Nothing to stand on is the search box.
    pub fn set_shelves(&mut self, shelves: Vec<Shelf>) {
        self.shelves.set(shelves);
        // Shelves come one by one now, each in its place. Until the viewer has
        // moved, the remote is on the board's first poster, whichever shelf
        // answered first; once they have, it stays on the shelf and title it
        // is on (`Shelves::set`).
        // Once the board is on the panel, a shelf answering does not move
        // the remote from the title it is on: only a remote on nothing (no
        // shelf had anything when it went up) is put on the first poster.
        if !self.moved && (!self.presented || self.shelves.focused().is_none()) {
            self.shelves.to_top();
        }
        if self.menu.is_some() && self.focused().map(|item| &item.id) != self.menu_of.as_ref() {
            self.close_menu();
        }
        if self.shelves.is_empty() && self.zone == Zone::Shelves {
            self.zone = Zone::Search;
        } else if !self.shelves.is_empty() && !self.moved {
            self.zone = Zone::Shelves;
        }
    }

    /// Back on the board: the remote goes to its top, on the first poster.
    /// False when it is already there, which is the board's way out.
    pub fn back_step(&mut self) -> bool {
        if self.shelves.is_empty() {
            return false;
        }
        let moved = self.shelves.to_top();
        let elsewhere = self.zone != Zone::Shelves;
        self.zone = Zone::Shelves;
        self.place = 0;
        moved || elsewhere
    }

    /// The board is about to be opened: not on the panel yet.
    pub fn unpresent(&mut self) {
        self.presented = false;
    }

    /// The board is on the panel (`paint_media`).
    pub fn present(&mut self) {
        self.presented = true;
    }

    pub fn presented(&self) -> bool {
        self.presented
    }

    /// The posters the board's first screen shows (`Shelves::first_screen`).
    pub fn first_screen_posters(&self, reach: crate::board_gate::Reach) -> impl Iterator<Item = &str> {
        self.shelves.first_screen(reach)
    }

    /// The first screen's tiles with a poster and no picture in the model.
    pub fn first_screen_shelves(&self, reach: crate::board_gate::Reach) -> Vec<String> {
        self.shelves.first_screen_shelves(reach)
    }

    pub fn first_screen_empty(&self, reach: crate::board_gate::Reach) -> Vec<(usize, usize, String)> {
        self.shelves.first_screen_empty(reach)
    }

    /// The shelves as the board shows them.
    pub fn shown(&self) -> &[Shelf] {
        &self.shelves.shelves
    }

    /// Coming to the board from anywhere else: on the shelves, where the
    /// remote last was on them, not on the place that led away from it.
    pub fn arrive(&mut self) {
        self.zone = if self.shelves.is_empty() { Zone::Search } else { Zone::Shelves };
        self.place = 0;
    }

    /// Ok held on a poster of "İzlemeye devam edin": its menu, on its first
    /// line. No other poster on the board has one.
    pub fn open_menu(&mut self) -> bool {
        if let Some(item) = self.focused().filter(|item| item.continuing) {
            self.menu_of = Some(item.id.clone());
            self.menu = Some(0);
            return true;
        }
        false
    }

    pub fn close_menu(&mut self) -> bool {
        self.menu_of = None;
        self.menu.take().is_some()
    }

    pub fn focused_menu_act(&self) -> Option<MenuAct> {
        self.menu.and_then(|line| MENU.get(line).copied())
    }

    pub fn step(&mut self, dx: i32, dy: i32) -> bool {
        if let Some(line) = self.menu {
            let next = (line as i32 + dy).clamp(0, MENU.len() as i32 - 1) as usize;
            self.menu = Some(next);
            return next != line;
        }
        self.moved = true;
        match self.zone {
            Zone::Places => {
                if dx > 0 {
                    self.zone = if self.shelves.is_empty() { Zone::Search } else { Zone::Shelves };
                    return true;
                }
                if dy != 0 {
                    let next = (self.place as i32 + dy).clamp(0, PLACES.len() as i32 - 1) as usize;
                    let moved = next != self.place;
                    self.place = next;
                    return moved;
                }
                false
            }
            Zone::Spotlight => {
                let Some(spot) = self.spot.as_mut() else {
                    self.zone = Zone::Shelves;
                    return true;
                };
                let on = spot.buttons.get(spot.focus).copied();
                let find = |spot: &Carousel, b: SpotButton| spot.buttons.iter().position(|x| *x == b);
                if dx != 0 {
                    // From the title, Right is its first action and Left the
                    // places; along the row the title is not walked over.
                    if on == Some(SpotButton::Title) {
                        if dx > 0 {
                            if let Some(at) = find(spot, SpotButton::Watch).or_else(|| find(spot, SpotButton::Library)) {
                                spot.focus = at;
                                return true;
                            }
                            return false;
                        }
                        self.zone = Zone::Places;
                        self.place = 0;
                        return true;
                    }
                    let next = spot.focus as i32 + dx;
                    if next < 0 || spot.buttons.get(next as usize) == Some(&SpotButton::Title) {
                        self.zone = Zone::Places;
                        self.place = 0;
                        return true;
                    }
                    if (next as usize) < spot.buttons.len() {
                        spot.focus = next as usize;
                        return true;
                    }
                    return false;
                }
                if dy < 0 {
                    // Over the actions, the title; over the title or the
                    // pager, the search box.
                    if on.is_some_and(SpotButton::is_action) {
                        if let Some(at) = find(spot, SpotButton::Title) {
                            spot.focus = at;
                            return true;
                        }
                    }
                    self.zone = Zone::Search;
                    return true;
                }
                if dy > 0 && on == Some(SpotButton::Title) {
                    if let Some(at) = find(spot, SpotButton::Watch).or_else(|| find(spot, SpotButton::Library)) {
                        spot.focus = at;
                        return true;
                    }
                }
                if dy > 0 {
                    if let Some(first) = self.shelves.first_filled() {
                        self.shelves.row = first;
                        self.zone = Zone::Shelves;
                        return true;
                    }
                }
                false
            }
            Zone::Search => {
                if dx < 0 {
                    self.zone = Zone::Places;
                    self.place = 0;
                    return true;
                }
                if dy > 0 && self.into_spotlight() {
                    return true;
                }
                if dy > 0 {
                    if let Some(first) = self.shelves.first_filled() {
                        if self.shelves.row_len(self.shelves.row) == 0 {
                            self.shelves.row = first;
                        }
                        self.zone = Zone::Shelves;
                        return true;
                    }
                }
                false
            }
            Zone::Shelves => {
                if dy != 0 {
                    if self.shelves.step_row(dy) {
                        return true;
                    }
                    if dy < 0 {
                        if !self.into_spotlight() {
                            self.zone = Zone::Search;
                        }
                        return true;
                    }
                    return false;
                }
                if dx != 0 {
                    if self.shelves.step_column(dx) {
                        return true;
                    }
                    if dx < 0 {
                        // Off the first poster: the places, on the one this is.
                        self.zone = Zone::Places;
                        self.place = 0;
                        return true;
                    }
                }
                false
            }
        }
    }

    /// Artwork around what is on the panel: the focused shelf and its
    /// column, or -- where a pointer moved the board or a shelf -- what it
    /// shows (`crate::pointer::Views`).
    pub fn sync_artwork(&mut self, images: &mut ImageManager, views: &crate::pointer::Views) {
        use crate::pointer::Zone;
        // Three shelves fit down the panel: the middle one of those shown.
        let anchor = views
            .first(Zone::Shelves, -1)
            .map_or(self.shelves.row as i32, |first| first as i32 + 1);
        let shown = |row: usize| {
            i32::try_from(row)
                .ok()
                .and_then(|lane| views.first(Zone::Shelves, lane))
        };
        self.shelves.sync_artwork(images, anchor, &shown);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shelf(name: &str, count: usize) -> Shelf {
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

    /// Once the board is on the panel, a shelf answering does not move the
    /// remote off the title it is on, moved or not; opened again, the board
    /// starts on its first poster.
    #[test]
    fn a_board_on_the_panel_keeps_the_remote_on_its_title() {
        let mut media = Media::new();
        media.set_shelves(vec![shelf("imdb", 5)]);
        media.set_shelves(vec![shelf("top", 5), shelf("imdb", 5)]);
        media.present();
        assert_eq!(media.focused().map(|i| i.id.as_str()), Some("top-0"));
        media.set_shelves(vec![shelf("cw", 5), shelf("top", 5), shelf("imdb", 5)]);
        assert_eq!(media.focused().map(|i| i.id.as_str()), Some("top-0"));
        media.unpresent();
        media.set_shelves(vec![shelf("cw", 5), shelf("top", 5), shelf("imdb", 5)]);
        assert_eq!(media.focused().map(|i| i.id.as_str()), Some("cw-0"));
    }

    /// Shelves answering one by one: until the viewer moves, the remote is
    /// on the board's first poster, whichever shelf answered first; after,
    /// on the shelf and title the viewer chose, wherever shelves land.
    #[test]
    fn late_shelves_keep_the_top_until_the_viewer_moves_then_their_place() {
        let mut media = Media::new();
        media.set_shelves(vec![shelf("imdb", 5)]);
        media.set_shelves(vec![shelf("top", 5), shelf("imdb", 5)]);
        assert_eq!(media.focused().map(|i| i.id.as_str()), Some("top-0"));
        assert!(media.step(0, 1));
        assert!(media.step(1, 0));
        assert_eq!(media.focused().map(|i| i.id.as_str()), Some("imdb-1"));
        media.set_shelves(vec![shelf("cw", 5), shelf("top", 5), shelf("imdb", 5)]);
        assert_eq!(media.focused().map(|i| i.id.as_str()), Some("imdb-1"));
    }

    /// A poster's menu open, and a load that takes its title away and puts
    /// another in its place: the menu closes, and "Vazgeç" is not there to
    /// be done to the title that came into the place.
    #[test]
    fn a_menu_whose_title_a_load_takes_away_closes() {
        let mut media = Media::new();
        let continuing = |ids: &[&str]| {
            let mut cw = shelf("c", 0);
            cw.items = ids
                .iter()
                .map(|id| {
                    let mut item = Item::stub(id);
                    item.continuing = true;
                    item
                })
                .collect();
            cw
        };
        media.set_shelves(vec![continuing(&["a", "b"]), shelf("x", 3)]);
        assert!(media.open_menu());
        media.set_shelves(vec![continuing(&["a", "b", "z"]), shelf("x", 3)]);
        assert!(media.modal(), "its title is still there: the menu stays");
        media.set_shelves(vec![continuing(&["b"]), shelf("x", 3)]);
        assert_eq!(media.focused().map(|item| item.id.as_str()), Some("b"));
        assert!(!media.modal(), "the menu of a title gone stays open over another");
        assert_eq!(media.focused_menu_act(), None);
    }

    /// A pointer on a poster is the remote on it, one past the last is
    /// "Tümünü Gör" only where a shelf has one, and a place or the search
    /// box is the frame's; under a poster's menu nothing moves.
    /// The cross on a "İzlemeye devam edin" poster is the menu's "Vazgeç"
    /// and nothing else; the menu mark opens the menu and nothing else --
    /// what Ok on the poster would do (its details) is neither. Back (the
    /// menu's ground) closes the menu.
    #[test]
    fn a_poster_s_cross_and_menu_mark_reach_its_menu_not_its_details() {
        use crate::pointer::Aim;
        use crate::screens::CatalogTarget;
        let mut media = Media::new();
        let mut continuing = shelf("c", 2);
        continuing
            .items
            .iter_mut()
            .for_each(|item| item.continuing = true);
        media.set_shelves(vec![continuing, shelf("b", 3)]);
        // The mark: onto the poster, then its menu, on "Ayrıntılar".
        assert!(media.point(CatalogTarget::Shelf(0, 1)).taken());
        assert!(media.open_menu());
        assert_eq!(media.focused_menu_act(), Some(MenuAct::Details));
        assert!(media.modal());
        // The cross: the menu's "Vazgeç", under the focus for Ok.
        let dismiss = MENU
            .iter()
            .position(|act| *act == MenuAct::Dismiss)
            .unwrap();
        assert_eq!(media.point_menu(dismiss), Aim::Moved);
        assert_eq!(media.focused_menu_act(), Some(MenuAct::Dismiss));
        assert_eq!(media.point_menu(MENU.len()), Aim::Refused);
        assert_eq!(
            media.point(CatalogTarget::Shelf(1, 0)),
            Aim::Refused,
            "the board is under the menu"
        );
        assert!(media.close_menu(), "Back closes it");
        assert_eq!(media.point_menu(0), Aim::Refused, "no menu, no lines");
        // A poster that is not carrying on has no menu to open.
        assert!(media.point(CatalogTarget::Shelf(1, 0)).taken());
        assert!(!media.open_menu());
    }

    #[test]
    fn a_pointer_walks_the_board() {
        use crate::pointer::Aim;
        use crate::screens::CatalogTarget;
        let mut media = Media::new();
        media.set_shelves(vec![shelf("a", 4), shelf("b", 3)]);
        assert_eq!(media.point(CatalogTarget::Shelf(1, 2)), Aim::Moved);
        assert_eq!(
            (media.zone, media.row(), media.column()),
            (Zone::Shelves, 1, 2)
        );
        assert_eq!(media.point(CatalogTarget::Shelf(1, 2)), Aim::Here);
        assert_eq!(
            media.point(CatalogTarget::Shelf(1, 3)),
            Aim::Refused,
            "no Tümünü Gör on this shelf"
        );
        assert_eq!(media.point(CatalogTarget::Shelf(7, 0)), Aim::Refused);
        assert_eq!(media.point(CatalogTarget::Place(2)), Aim::Moved);
        assert_eq!(media.focused_place(), Some(Place::Library));
        assert_eq!(media.point(CatalogTarget::Place(4)), Aim::Refused);
        assert_eq!(media.point(CatalogTarget::SearchBox), Aim::Moved);
        assert_eq!(media.zone, Zone::Search);
        assert_eq!(
            media.point(CatalogTarget::Item(0)),
            Aim::Refused,
            "the board has no grid"
        );
        media.menu = Some(0);
        assert!(media.modal());
        assert_eq!(
            media.point(CatalogTarget::Shelf(0, 0)),
            Aim::Refused,
            "under the menu"
        );
    }

    #[test]
    fn focus_starts_on_the_first_shelf_that_has_anything() {
        let mut media = Media::new();
        media.set_shelves(vec![shelf("empty", 0), shelf("a", 4)]);
        assert_eq!(media.row(), 1);
        assert!(media.focused().is_some());
    }

    #[test]
    fn an_empty_shelf_is_stepped_over() {
        let mut media = Media::new();
        media.set_shelves(vec![shelf("a", 3), shelf("empty", 0), shelf("c", 3)]);
        assert!(media.step(0, 1));
        assert_eq!(media.row(), 2);
    }

    /// The reference's board: the search box above the shelves, the places
    /// down the left.
    #[test]
    fn up_off_the_first_shelf_is_search_and_left_off_the_first_poster_is_the_places() {
        let mut media = Media::new();
        media.set_shelves(vec![shelf("a", 3), shelf("b", 3)]);
        assert!(media.step(0, -1));
        assert_eq!(media.zone, Zone::Search);
        assert!(media.step(0, 1));
        assert!(media.focused().is_some());
        assert!(media.step(-1, 0));
        assert_eq!(media.focused_place(), Some(Place::Board));
        assert!(media.step(0, 1));
        assert_eq!(media.focused_place(), Some(Place::Discover));
        assert!(media.step(1, 0));
        assert_eq!(media.zone, Zone::Shelves);
    }

    #[test]
    fn each_shelf_remembers_its_own_column() {
        let mut media = Media::new();
        media.set_shelves(vec![shelf("a", 9), shelf("b", 9)]);
        media.step(1, 0);
        media.step(1, 0);
        assert_eq!(media.column(), 2);
        media.step(0, 1);
        assert_eq!(media.column(), 0);
        media.step(0, -1);
        assert_eq!(media.column(), 2);
    }

    #[test]
    fn the_column_never_points_past_a_shorter_shelf() {
        let mut media = Media::new();
        media.set_shelves(vec![shelf("a", 9), shelf("b", 2)]);
        for _ in 0..8 {
            media.step(1, 0);
        }
        media.step(0, 1);
        assert!(media.column() < 2);
        assert!(media.focused().is_some());
    }

    #[test]
    fn focus_never_steps_off_the_catalogue() {
        let mut media = Media::new();
        media.set_shelves(vec![shelf("a", 3), shelf("b", 3)]);
        for _ in 0..10 {
            media.step(0, 1);
        }
        assert_eq!(media.row(), 1);
        for _ in 0..10 {
            media.step(0, -1);
        }
        assert_eq!(media.zone, Zone::Search, "the search box is the top of this screen");
    }

    #[test]
    fn a_refreshed_catalogue_keeps_the_remote_on_the_same_title() {
        let mut media = Media::new();
        media.set_shelves(vec![shelf("a", 9)]);
        media.step(1, 0);
        media.step(1, 0);
        let id = media.focused().unwrap().id.clone();

        let mut moved = shelf("a", 9);
        moved.items.insert(0, Item::stub("newcomer"));
        media.set_shelves(vec![moved]);
        assert_eq!(media.focused().unwrap().id, id);
    }

    /// The catalogue arrives after the screen opens: the remote goes to its
    /// first poster, not to the search box it had to stand on meanwhile.
    #[test]
    fn a_catalogue_that_arrives_late_gets_the_remote() {
        let mut media = Media::new();
        media.set_shelves(Vec::new());
        assert_eq!(media.zone, Zone::Search);
        media.set_shelves(vec![shelf("a", 3)]);
        assert!(media.focused().is_some());
    }

    /// Left for another place from the column down the left, and back: the
    /// remote is on the shelves again, where it was.
    #[test]
    fn arriving_again_is_on_the_shelves_not_the_place_that_led_away() {
        let mut media = Media::new();
        media.set_shelves(vec![shelf("a", 3)]);
        media.step(1, 0);
        media.step(-1, 0);
        media.step(-1, 0);
        media.step(0, 2);
        assert_eq!(media.zone, Zone::Places);
        media.arrive();
        assert_eq!(media.zone, Zone::Shelves);
        assert_eq!(media.column(), 0);
    }

    /// The viewer's rule: Back anywhere on the board goes to its top first,
    /// and only Back at the top leaves.
    #[test]
    fn back_goes_to_the_top_of_the_board_before_it_leaves() {
        let mut media = Media::new();
        media.set_shelves(vec![shelf("a", 9), shelf("b", 9)]);
        media.step(1, 0);
        media.step(1, 0);
        media.step(0, 1);
        media.step(1, 0);
        assert!(media.back_step());
        assert_eq!((media.row(), media.column(), media.zone), (0, 0, Zone::Shelves));
        media.step(0, 1);
        assert_eq!(media.column(), 0, "every shelf is back at its start");
        media.step(0, -1);
        assert!(!media.back_step(), "at the top, Back is the way out");
    }

    /// The reference's long press on a "İzlemeye devam edin" poster.
    #[test]
    fn only_a_poster_on_the_continuing_shelf_has_a_menu() {
        let mut media = Media::new();
        let mut continuing = shelf("c", 2);
        continuing.items.iter_mut().for_each(|item| item.continuing = true);
        media.set_shelves(vec![continuing, shelf("a", 3)]);
        assert!(media.open_menu());
        assert_eq!(media.focused_menu_act(), Some(MenuAct::Details));
        assert!(media.step(0, 1));
        assert_eq!(media.focused_menu_act(), Some(MenuAct::Dismiss));
        assert!(!media.step(0, 1));
        assert!(media.close_menu());
        media.step(0, 1);
        assert!(!media.open_menu());
    }
}
