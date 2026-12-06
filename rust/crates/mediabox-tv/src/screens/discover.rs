//! Discover: every installed catalogue, browsed with its own filters.
//!
//! The reference's Discover, read out of stremio-core's `CatalogWithFilters`
//! rather than remembered:
//!
//! - the catalogues are the installed ones whose required extras can all be
//!   given a value, in the order the addons are installed; the media core
//!   decides which those are and says which filters each one takes;
//! - the types are the types those catalogues are for, films first, then
//!   series, channels and TV, anything else after;
//! - choosing a type opens its first catalogue; choosing a catalogue opens it
//!   on its defaults (the first option of each required extra);
//! - a filter that is not required can also be "Tümü", which leaves it out;
//! - the next page is asked for with `skip` equal to everything loaded so
//!   far, and a page that comes back empty is the end of the catalogue.
//!
//! On the panel: the filters along the top, a grid of posters under them, and
//! the focused title's record beside the grid.

use std::collections::BTreeMap;

use crate::model::DiscoverCatalog;
use crate::state::Item;

/// Across the grid: the reference's seven, measured off its Discover at 4K.
/// Fixed rather than measured on the panel: the focus model is a grid, and a
/// grid that reflowed would move a title out from under the remote.
pub const COLUMNS: usize = 7;

/// stremio-core's `TYPE_PRIORITIES`: films, series, channels, TV, then the
/// rest, and "other" last of all.
fn priority(kind: &str) -> i32 {
    match kind {
        "movie" => 4,
        "series" => 3,
        "channel" => 2,
        "tv" => 1,
        "other" => i32::MIN,
        _ => 0,
    }
}



fn extra_label(name: &str) -> String {
    match name {
        "genre" => "Tür".into(),
        "year" => "Yıl".into(),
        "sort" => "Sıra".into(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        }
    }
}

/// A value an extra can take, as it is shown. Genres are the catalogue's
/// English words and the product is Turkish; everything else is shown as the
/// addon wrote it.
fn option_label(extra: &str, value: &str) -> String {
    if extra == "genre" {
        crate::detail::genre_in_turkish(value)
    } else {
        value.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Zone {
    /// The places down the left.
    Places,
    /// The search box across the top.
    Search,
    Filters,
    Grid,
    /// The buttons along the bottom of the record beside the grid.
    Panel,
}

/// The buttons under the focused title's record, in the reference's order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Trailer,
    Library,
    Watched,
    Show,
}

pub const BUTTONS: [Button; 4] = [Button::Trailer, Button::Library, Button::Watched, Button::Show];

/// One of the dropdowns along the top, as it is drawn.
#[derive(Debug, Clone, PartialEq)]
pub struct Filter {
    pub label: String,
    pub options: Vec<String>,
    pub selected: usize,
}

impl Filter {
    pub fn value(&self) -> String {
        self.options.get(self.selected).cloned().unwrap_or_default()
    }
}

/// What a page request is for.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub generation: u64,
    pub kind: String,
    pub id: String,
    pub addon_id: String,
    pub extra: BTreeMap<String, String>,
}

pub struct Discover {
    /// Posters across a row of the grid: the viewport's (`Metrics`),
    /// `COLUMNS` until it has said.
    pub columns: usize,
    pub catalogs: Vec<DiscoverCatalog>,
    /// The media core has said which catalogues there are (none, maybe).
    pub catalogs_known: bool,
    pub kind: String,
    /// The catalogue shown, as an index into `catalogs`.
    pub catalog: usize,
    /// The extras chosen, the required ones' defaults included.
    pub extra: BTreeMap<String, String>,

    pub items: Vec<Item>,
    loaded: usize,
    pub loading: bool,
    pub ended: bool,
    pub error: Option<String>,
    /// Bumped whenever what is shown changes, so a page for something the
    /// viewer has since changed away from is dropped rather than drawn.
    pub generation: u64,

    pub zone: Zone,
    pub filter: usize,
    /// The open dropdown's highlighted option.
    pub picker: Option<usize>,
    pub index: usize,
    /// The place the remote is on, down the left; 1 is Discover.
    pub place: usize,
    /// The button the remote is on, under the record.
    pub button: usize,
    /// Where Right off the places goes back to.
    returns_to: Zone,
    /// A catalogue asked for by "Tümünü Gör" before the list of catalogues
    /// has arrived: opened as soon as it does.
    wanted: Option<(String, String, String)>,
}

impl Discover {
    pub fn new() -> Self {
        Self {
            columns: COLUMNS,
            catalogs: Vec::new(),
            catalogs_known: false,
            kind: String::new(),
            catalog: 0,
            extra: BTreeMap::new(),
            items: Vec::new(),
            loaded: 0,
            loading: false,
            ended: false,
            error: None,
            generation: 0,
            zone: Zone::Grid,
            filter: 0,
            picker: None,
            index: 0,
            place: 1,
            button: 3,
            returns_to: Zone::Grid,
            wanted: None,
        }
    }

    /// Opens a particular catalogue: the reference's "Tümünü Gör" on a board
    /// shelf. Returns its first page when the catalogues are known; otherwise
    /// it is opened when they arrive.
    /// Back on this page: an open list closes, then the remote goes to the
    /// top of the page, then to the page's own mark down the left. False
    /// from the mark, which is the board's to answer.
    pub fn back_step(&mut self) -> bool {
        if self.close_picker() {
            return true;
        }
        match self.zone {
            Zone::Places => false,
            Zone::Grid | Zone::Panel if self.index > 0 => {
                self.index = 0;
                self.zone = Zone::Grid;
                true
            }
            _ => self.to_places(),
        }
    }

    /// Coming to Discover from anywhere else: on the grid, or on the filters
    /// while it is empty, never on the place that led away from it.
    pub fn arrive(&mut self) {
        self.picker = None;
        self.zone = if self.items.is_empty() { Zone::Filters } else { Zone::Grid };
        self.place = 1;
    }

    pub fn show(&mut self, addon_id: &str, kind: &str, id: &str) -> Option<Request> {
        self.zone = Zone::Grid;
        self.picker = None;
        let found = self.find(addon_id, kind, id);
        match found {
            Some(index) => {
                self.wanted = None;
                if index == self.catalog && !self.items.is_empty() {
                    return None;
                }
                self.kind = kind.to_string();
                self.open_catalog(index)
            }
            None => {
                self.wanted = Some((addon_id.into(), kind.into(), id.into()));
                None
            }
        }
    }

    pub fn types(&self) -> Vec<String> {
        let mut kinds: Vec<String> = Vec::new();
        for catalog in &self.catalogs {
            if !kinds.contains(&catalog.kind) {
                kinds.push(catalog.kind.clone());
            }
        }
        kinds.sort_by_key(|kind| std::cmp::Reverse(priority(kind)));
        kinds
    }

    /// The catalogues of the type shown, as indices into `catalogs`.
    pub fn of_kind(&self) -> Vec<usize> {
        (0..self.catalogs.len())
            .filter(|index| self.catalogs[*index].kind == self.kind)
            .collect()
    }

    pub fn current(&self) -> Option<&DiscoverCatalog> {
        self.catalogs.get(self.catalog)
    }

    /// The media core's list of catalogues. Keeps what is shown if it is still
    /// there; otherwise opens the first type's first catalogue. Returns the
    /// first page to ask for, when one is owed.
    pub fn take_catalogs(&mut self, catalogs: Vec<DiscoverCatalog>) -> Option<Request> {
        self.catalogs_known = true;
        let shown = self
            .current()
            .map(|c| (c.addon_id.clone(), c.kind.clone(), c.id.clone()));
        self.catalogs = catalogs;
        // What is shown, where that catalogue is in the new list, or
        // nowhere: nothing in the new list is taken for what is shown for
        // being in the same place, and the titles on the grid stay only
        // under their own catalogue.
        self.catalog = shown
            .as_ref()
            .and_then(|(addon, kind, id)| self.find(addon, kind, id))
            .unwrap_or(usize::MAX);
        if let Some((addon, kind, id)) = self.wanted.take() {
            if self.find(&addon, &kind, &id).is_some() {
                return self.show(&addon, &kind, &id);
            }
        }
        if self.catalog != usize::MAX {
            return None;
        }
        match self.types().into_iter().next() {
            Some(kind) => self.open_kind(kind),
            None => {
                // No catalogue left: nothing on the grid, and a page still
                // on its way for what was shown is dropped when it lands.
                self.reload();
                None
            }
        }
    }

    /// A catalogue by its addon, type and id. The media core names an
    /// addon's installation (`id#mark`); a name kept from before it did (the
    /// id alone) still finds the catalogue where one installation has it.
    fn find(&self, addon: &str, kind: &str, id: &str) -> Option<usize> {
        let matches = |c: &&DiscoverCatalog| c.kind == kind && c.id == id;
        if let Some(index) = self.catalogs.iter().position(|c| matches(&c) && c.addon_id == addon) {
            return Some(index);
        }
        if addon.contains('#') {
            return None;
        }
        let alike: Vec<usize> = self
            .catalogs
            .iter()
            .enumerate()
            .filter(|(_, c)| matches(c) && crate::state::addon_base(&c.addon_id) == addon)
            .map(|(index, _)| index)
            .collect();
        match alike.as_slice() {
            [one] => Some(*one),
            _ => None,
        }
    }

    fn open_kind(&mut self, kind: String) -> Option<Request> {
        self.kind = kind;
        let first = *self.of_kind().first()?;
        self.open_catalog(first)
    }

    fn open_catalog(&mut self, index: usize) -> Option<Request> {
        let catalog = self.catalogs.get(index)?;
        self.catalog = index;
        self.extra = catalog.defaults.clone();
        self.reload()
    }

    fn reload(&mut self) -> Option<Request> {
        // A page still on its way is for what was shown before; the new
        // generation is what drops it when it lands.
        self.generation += 1;
        self.loading = false;
        self.items.clear();
        self.loaded = 0;
        self.ended = false;
        self.error = None;
        self.index = 0;
        self.page()
    }

    /// The next page, where what is shown is within `rows` rows of the end
    /// of what is loaded: a pointer moved the grid there, and the focus
    /// stayed behind.
    pub fn more_near(&mut self, shown: usize, rows: usize) -> Option<Request> {
        if shown + self.columns * rows >= self.items.len() {
            self.page()
        } else {
            None
        }
    }

    /// The next page, if there is one and none is on its way.
    fn page(&mut self) -> Option<Request> {
        if self.loading || self.ended {
            return None;
        }
        let catalog = self.current()?;
        let mut extra = self.extra.clone();
        if self.loaded > 0 {
            if !catalog.pages {
                return None;
            }
            extra.insert("skip".into(), self.loaded.to_string());
        }
        let request = Request {
            generation: self.generation,
            kind: catalog.kind.clone(),
            id: catalog.id.clone(),
            addon_id: catalog.addon_id.clone(),
            extra,
        };
        self.loading = true;
        Some(request)
    }

    /// The account changed: its catalogues and pages are dropped, and a page
    /// or list still on its way for it is dropped when it lands.
    pub fn forget(&mut self) {
        self.generation += 1;
        self.catalogs.clear();
        self.catalogs_known = false;
        self.catalog = 0;
        self.extra.clear();
        self.items.clear();
        self.loaded = 0;
        self.loading = false;
        self.ended = false;
        self.error = None;
        self.index = 0;
        self.wanted = None;
    }

    /// A page, if it is still a page of what is shown.
    pub fn take_page(&mut self, generation: u64, items: Vec<Item>) {
        if generation != self.generation {
            return;
        }
        self.loading = false;
        if items.is_empty() {
            self.ended = true;
            return;
        }
        self.loaded += items.len();
        // A catalogue that pages can send a title again on the next page;
        // it is shown once.
        for item in items {
            if !self.items.iter().any(|held| held.id == item.id) {
                self.items.push(item);
            }
        }
        if !self.current().is_some_and(|c| c.pages) {
            self.ended = true;
        }
    }

    pub fn fail(&mut self, generation: u64, why: &str) {
        if generation != self.generation {
            return;
        }
        self.loading = false;
        self.error = Some(why.to_string());
    }

    /// Tries the page that failed again.
    pub fn retry(&mut self) -> Option<Request> {
        self.error.take()?;
        self.page()
    }

    /// The dropdowns along the top: type, catalogue, then the catalogue's own
    /// filters.
    pub fn filters(&self) -> Vec<Filter> {
        let mut filters = Vec::new();
        let types = self.types();
        filters.push(Filter {
            label: "İçerik".into(),
            options: types.iter().map(|kind| crate::state::type_name(kind)).collect(),
            selected: types.iter().position(|kind| *kind == self.kind).unwrap_or(0),
        });
        let of_kind = self.of_kind();
        filters.push(Filter {
            label: "Katalog".into(),
            options: of_kind
                .iter()
                .map(|index| {
                    let catalog = &self.catalogs[*index];
                    crate::state::catalog_name(&catalog.addon_id, &catalog.id, &catalog.name)
                })
                .collect(),
            selected: of_kind.iter().position(|index| *index == self.catalog).unwrap_or(0),
        });
        if let Some(catalog) = self.current() {
            for extra in &catalog.extra {
                let mut options: Vec<String> = Vec::new();
                if !extra.required {
                    options.push("Tümü".into());
                }
                options.extend(extra.options.iter().map(|value| option_label(&extra.name, value)));
                let chosen = self.extra.get(&extra.name);
                let selected = match chosen {
                    Some(value) => {
                        extra.options.iter().position(|o| o == value).unwrap_or(0)
                            + usize::from(!extra.required)
                    }
                    None => 0,
                };
                filters.push(Filter {
                    label: extra_label(&extra.name),
                    options,
                    selected,
                });
            }
        }
        filters
    }

    /// Chooses option `option` of filter `filter`. Returns the first page of
    /// what is now shown, when it changed.
    pub fn choose(&mut self, filter: usize, option: usize) -> Option<Request> {
        match filter {
            0 => {
                let kind = self.types().get(option)?.clone();
                if kind == self.kind {
                    return None;
                }
                self.open_kind(kind)
            }
            1 => {
                let index = *self.of_kind().get(option)?;
                if index == self.catalog {
                    return None;
                }
                self.open_catalog(index)
            }
            n => {
                let catalog = self.current()?;
                let extra = catalog.extra.get(n - 2)?.clone();
                let value = if extra.required {
                    extra.options.get(option).cloned()
                } else if option == 0 {
                    None
                } else {
                    extra.options.get(option - 1).cloned()
                };
                if extra.required && value.is_none() {
                    return None;
                }
                if self.extra.get(&extra.name) == value.as_ref() {
                    return None;
                }
                match value {
                    Some(value) => self.extra.insert(extra.name.clone(), value),
                    None => self.extra.remove(&extra.name),
                };
                self.reload()
            }
        }
    }

    pub fn focused(&self) -> Option<&Item> {
        if !matches!(self.zone, Zone::Grid | Zone::Panel) {
            return None;
        }
        self.items.get(self.index)
    }

    pub fn focused_button(&self) -> Option<Button> {
        (self.zone == Zone::Panel).then(|| BUTTONS.get(self.button).copied())?
    }

    /// The remote onto what a pointer is over: a poster of the grid, a
    /// place, the search box. Nothing under an open dropdown.
    pub fn point(&mut self, target: super::CatalogTarget) -> crate::pointer::Aim {
        use super::CatalogTarget;
        use crate::pointer::Aim;
        if self.picker.is_some() {
            return Aim::Refused;
        }
        let before = (self.zone.clone(), self.index, self.place);
        let (zone, allowed) = match target {
            CatalogTarget::Item(at) => {
                let allowed = at < self.items.len();
                if allowed {
                    self.index = at;
                }
                (Zone::Grid, allowed)
            }
            CatalogTarget::Place(at) => {
                let allowed = at < 4;
                if allowed {
                    self.place = at;
                }
                (Zone::Places, allowed)
            }
            CatalogTarget::SearchBox => (Zone::Search, true),
            CatalogTarget::Shelf(..) => (Zone::Grid, false),
        };
        if !allowed {
            return Aim::Refused;
        }
        if zone == Zone::Places && self.zone != Zone::Places {
            self.returns_to = self.zone.clone();
        }
        self.zone = zone;
        if before == (self.zone.clone(), self.index, self.place) {
            Aim::Here
        } else {
            Aim::Moved
        }
    }

    /// A dropdown along the top a pointer is over: the remote on it. Not
    /// while one is open.
    pub fn point_filter(&mut self, at: usize) -> crate::pointer::Aim {
        use crate::pointer::Aim;
        if self.picker.is_some() || at >= self.filters().len() {
            return Aim::Refused;
        }
        let mut place = (self.zone.clone(), self.filter);
        let aim = Aim::set(&mut place, (Zone::Filters, at), true);
        (self.zone, self.filter) = place;
        aim
    }

    /// An option of the open dropdown.
    pub fn point_option(&mut self, at: usize) -> crate::pointer::Aim {
        let count = self
            .filters()
            .get(self.filter)
            .map_or(0, |filter| filter.options.len());
        match self.picker.as_mut() {
            Some(open) => crate::pointer::Aim::set(open, at, at < count),
            None => crate::pointer::Aim::Refused,
        }
    }

    /// A button under the focused title's record: only while there is a
    /// title for it to be about.
    pub fn point_button(&mut self, at: usize) -> crate::pointer::Aim {
        use crate::pointer::Aim;
        if self.picker.is_some() || at >= BUTTONS.len() || self.items.get(self.index).is_none() {
            return Aim::Refused;
        }
        let mut place = (self.zone.clone(), self.button);
        let aim = Aim::set(&mut place, (Zone::Panel, at), true);
        (self.zone, self.button) = place;
        aim
    }

    /// A dropdown is open over the page.
    pub fn modal(&self) -> bool {
        self.picker.is_some()
    }

    fn to_places(&mut self) -> bool {
        self.returns_to = self.zone.clone();
        self.zone = Zone::Places;
        self.place = 1;
        true
    }

    /// Moves the remote. Returns whether anything changed, and the next page
    /// when the remote has reached the last row.
    pub fn step(&mut self, dx: i32, dy: i32) -> (bool, Option<Request>) {
        if let Some(open) = self.picker {
            let count = self.filters().get(self.filter).map(|f| f.options.len()).unwrap_or(0);
            let next = (open as i32 + dy).clamp(0, count.saturating_sub(1) as i32) as usize;
            let moved = next != open && dy != 0;
            self.picker = Some(next);
            return (moved, None);
        }
        match self.zone {
            Zone::Places => {
                if dx > 0 {
                    self.zone = self.returns_to.clone();
                    if self.zone == Zone::Grid && self.items.is_empty() {
                        self.zone = Zone::Filters;
                    }
                    return (true, None);
                }
                let next = (self.place as i32 + dy).clamp(0, 3) as usize;
                let moved = next != self.place;
                self.place = next;
                (moved, None)
            }
            Zone::Search => {
                if dx < 0 {
                    return (self.to_places(), None);
                }
                if dy > 0 {
                    self.zone = Zone::Filters;
                    return (true, None);
                }
                (false, None)
            }
            Zone::Panel => {
                if dx != 0 {
                    let next = self.button as i32 + dx;
                    if next < 0 {
                        self.zone = Zone::Grid;
                        return (true, None);
                    }
                    let next = (next as usize).min(BUTTONS.len() - 1);
                    let moved = next != self.button;
                    self.button = next;
                    return (moved, None);
                }
                (false, None)
            }
            Zone::Filters => {
                if dy > 0 && !self.items.is_empty() {
                    self.zone = Zone::Grid;
                    return (true, None);
                }
                if dy < 0 {
                    self.zone = Zone::Search;
                    return (true, None);
                }
                if dx < 0 && self.filter == 0 {
                    return (self.to_places(), None);
                }
                if dx != 0 {
                    let count = self.filters().len() as i32;
                    let next = (self.filter as i32 + dx).clamp(0, count - 1) as usize;
                    if next != self.filter {
                        self.filter = next;
                        return (true, None);
                    }
                }
                (false, None)
            }
            Zone::Grid => {
                let len = self.items.len();
                if len == 0 {
                    self.zone = Zone::Filters;
                    return (true, None);
                }
                let column = self.index % self.columns;
                let row_end = (self.index - column + self.columns).min(len) - 1;
                if dx < 0 && column == 0 {
                    return (self.to_places(), None);
                }
                if dx > 0 && self.index == row_end {
                    // Right off the end of a row: the record's buttons, on
                    // "Göster", which is what Ok on the poster would do.
                    self.zone = Zone::Panel;
                    self.button = BUTTONS.len() - 1;
                    return (true, None);
                }
                let moved = if dy < 0 && self.index < self.columns {
                    self.zone = Zone::Filters;
                    true
                } else if dx != 0 {
                    // Left and right stay on their row.
                    let row_start = self.index - column;
                    let width = self.columns.min(len - row_start);
                    let next = (column as i32 + dx).clamp(0, width as i32 - 1) as usize;
                    let moved = row_start + next != self.index;
                    self.index = row_start + next;
                    moved
                } else if dy > 0 {
                    // Down into a shorter last row lands on its last title.
                    let next = self.index + self.columns;
                    let last_row_start = (len - 1) / self.columns * self.columns;
                    if next < len {
                        self.index = next;
                        true
                    } else if self.index < last_row_start {
                        self.index = len - 1;
                        true
                    } else {
                        false
                    }
                } else if dy < 0 {
                    self.index -= self.columns;
                    true
                } else {
                    false
                };
                // Within a row of the end, the next page: it is on the panel
                // by the time the remote gets there.
                let near_end = self.index + self.columns * 2 >= len;
                let request = if near_end { self.page() } else { None };
                (moved, request)
            }
        }
    }

    /// Ok on a filter opens its list, on the option it is showing.
    pub fn open_picker(&mut self) -> bool {
        if self.zone != Zone::Filters || self.picker.is_some() {
            return false;
        }
        let Some(filter) = self.filters().get(self.filter).cloned() else {
            return false;
        };
        if filter.options.len() < 2 {
            return false;
        }
        self.picker = Some(filter.selected);
        true
    }

    /// Ok in an open list: that option, and the list goes up.
    pub fn pick(&mut self) -> Option<Request> {
        let option = self.picker.take()?;
        self.choose(self.filter, option)
    }

    pub fn close_picker(&mut self) -> bool {
        self.picker.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::DiscoverExtra;

    fn catalog(addon: &str, kind: &str, id: &str, genres: &[&str], pages: bool) -> DiscoverCatalog {
        DiscoverCatalog {
            addon_id: addon.into(),
            addon_name: addon.to_uppercase(),
            kind: kind.into(),
            id: id.into(),
            name: id.into(),
            pages,
            defaults: BTreeMap::new(),
            extra: if genres.is_empty() {
                Vec::new()
            } else {
                vec![DiscoverExtra {
                    name: "genre".into(),
                    required: false,
                    options: genres.iter().map(|g| g.to_string()).collect(),
                }]
            },
        }
    }

    fn items(prefix: &str, n: usize) -> Vec<Item> {
        (0..n).map(|i| Item::stub(&format!("{prefix}{i}"))).collect()
    }

    fn opened() -> (Discover, Request) {
        let mut discover = Discover::new();
        let request = discover
            .take_catalogs(vec![
                catalog("b", "series", "top", &[], true),
                catalog("a", "movie", "top", &["Action", "Drama"], true),
                catalog("c", "movie", "new", &[], false),
            ])
            .expect("a first page");
        (discover, request)
    }

    /// A pointer on a poster of the grid, a place or the search box is the
    /// remote on it; past the grid is nothing; under an open dropdown
    /// nothing moves.
    /// A dropdown, its options while it is down, and the buttons under the
    /// record while there is a title.
    /// CR-01: what was asked under the account before is not drawn under the
    /// new one, and its catalogues go with it.
    #[test]
    fn forgetting_the_account_drops_the_page_on_its_way_and_the_catalogues() {
        let mut discover = Discover::new();
        discover.catalogs = vec![catalog("cinemeta", "movie", "top", &[], false)];
        let page = discover.reload().expect("a page is asked");
        assert!(discover.loading);
        discover.forget();
        assert!(!discover.loading && discover.catalogs.is_empty());
        discover.take_page(page.generation, items("tt888888", 1));
        assert!(
            discover.items.is_empty(),
            "the old account's page was drawn"
        );
        discover.fail(page.generation, "late");
        assert!(discover.error.is_none());
    }

    #[test]
    fn discover_s_dropdowns_and_buttons_take_the_pointer_in_turn() {
        use crate::pointer::Aim;
        let (mut discover, first) = opened();
        assert_eq!(discover.point_button(0), Aim::Refused, "no title yet");
        discover.take_page(first.generation, items("g", 3));
        let filters = discover.filters().len();
        assert_eq!(discover.point_filter(filters - 1), Aim::Moved);
        assert_eq!(
            (discover.zone.clone(), discover.filter),
            (Zone::Filters, filters - 1)
        );
        assert_eq!(discover.point_filter(filters), Aim::Refused);
        assert_eq!(discover.point_option(0), Aim::Refused, "nothing is down");
        discover.picker = Some(0);
        assert_eq!(
            discover.point_filter(0),
            Aim::Refused,
            "under the open list"
        );
        assert_eq!(
            discover.point_button(0),
            Aim::Refused,
            "under the open list"
        );
        let options = discover.filters()[discover.filter].options.len();
        assert_eq!(discover.point_option(options), Aim::Refused);
        discover.picker = None;
        assert_eq!(discover.point_button(3), Aim::Moved);
        assert_eq!(discover.focused_button(), Some(Button::Show));
        assert_eq!(discover.point_button(BUTTONS.len()), Aim::Refused);
    }

    #[test]
    fn a_pointer_walks_discover() {
        use crate::pointer::Aim;
        use crate::screens::CatalogTarget;
        let (mut discover, first) = opened();
        discover.take_page(first.generation, items("g", 5));
        assert_eq!(discover.point(CatalogTarget::Item(3)), Aim::Moved);
        assert_eq!((discover.zone.clone(), discover.index), (Zone::Grid, 3));
        assert_eq!(discover.point(CatalogTarget::Item(3)), Aim::Here);
        assert_eq!(discover.point(CatalogTarget::Item(5)), Aim::Refused);
        assert_eq!(discover.point(CatalogTarget::Place(0)), Aim::Moved);
        assert_eq!(discover.zone, Zone::Places);
        // Right off the places goes back where the pointer left.
        assert!(discover.step(1, 0).0);
        assert_eq!(discover.zone, Zone::Grid);
        assert_eq!(discover.point(CatalogTarget::SearchBox), Aim::Moved);
        discover.picker = Some(0);
        assert!(discover.modal());
        assert_eq!(
            discover.point(CatalogTarget::Item(0)),
            Aim::Refused,
            "under the dropdown"
        );
    }

    #[test]
    fn films_come_before_series_whatever_order_the_addons_are_in() {
        let (discover, request) = opened();
        assert_eq!(discover.types(), vec!["movie", "series"]);
        assert_eq!((request.addon_id.as_str(), request.kind.as_str(), request.id.as_str()), ("a", "movie", "top"));
        assert!(request.extra.is_empty(), "a catalogue opens on its defaults");
    }

    #[test]
    fn the_genre_filter_is_offered_only_by_a_catalogue_that_takes_one() {
        let (mut discover, _) = opened();
        let labels: Vec<String> = discover.filters().iter().map(|f| f.label.clone()).collect();
        assert_eq!(labels, vec!["İçerik", "Katalog", "Tür"]);
        assert_eq!(discover.filters()[2].options, vec!["Tümü", "Aksiyon", "Dram"]);
        discover.choose(1, 1);
        assert_eq!(discover.filters().len(), 2, "the second film catalogue takes no genre");
    }

    #[test]
    fn choosing_a_genre_asks_for_its_first_page_and_tumu_takes_it_away() {
        let (mut discover, _) = opened();
        discover.loading = false;
        let request = discover.choose(2, 2).expect("a new first page");
        assert_eq!(request.extra.get("genre").map(String::as_str), Some("Drama"));
        assert!(!request.extra.contains_key("skip"));
        discover.loading = false;
        let request = discover.choose(2, 0).expect("the catalogue without the genre");
        assert!(request.extra.is_empty());
    }

    #[test]
    fn a_new_type_opens_its_first_catalogue() {
        let (mut discover, _) = opened();
        discover.loading = false;
        let request = discover.choose(0, 1).expect("the series catalogue");
        assert_eq!((request.kind.as_str(), request.addon_id.as_str()), ("series", "b"));
    }

    #[test]
    fn the_next_page_skips_what_is_loaded_and_an_empty_page_ends_it() {
        let (mut discover, first) = opened();
        discover.take_page(first.generation, items("p1-", 12));
        discover.zone = Zone::Grid;
        let mut asked = None;
        for _ in 0..3 {
            let (_, request) = discover.step(0, 1);
            asked = asked.or(request);
        }
        let second = asked.expect("the second page, as the remote nears the end");
        assert_eq!(second.extra.get("skip").map(String::as_str), Some("12"));
        discover.take_page(second.generation, Vec::new());
        assert!(discover.ended);
        assert_eq!(discover.step(0, 1).1, None, "nothing after the end");
    }

    #[test]
    fn a_page_of_what_the_viewer_changed_away_from_is_dropped() {
        let (mut discover, first) = opened();
        discover.loading = false;
        discover.choose(2, 1);
        discover.take_page(first.generation, items("stale-", 5));
        assert!(discover.items.is_empty());
    }

    #[test]
    fn a_catalogue_that_does_not_page_is_one_page() {
        let (mut discover, _) = opened();
        discover.loading = false;
        let request = discover.choose(1, 1).unwrap();
        discover.take_page(request.generation, items("n", 20));
        assert!(discover.ended);
    }

    #[test]
    fn a_title_sent_again_on_the_next_page_is_shown_once() {
        let (mut discover, first) = opened();
        discover.take_page(first.generation, items("x", 3));
        discover.take_page(first.generation, items("x", 4));
        assert_eq!(discover.items.len(), 4);
    }

    #[test]
    fn up_from_the_first_row_is_the_filters_and_down_comes_back() {
        let (mut discover, first) = opened();
        discover.take_page(first.generation, items("g", 12));
        discover.zone = Zone::Grid;
        discover.step(1, 0);
        assert!(discover.step(0, -1).0);
        assert_eq!(discover.zone, Zone::Filters);
        assert!(discover.step(0, 1).0);
        assert_eq!((discover.zone.clone(), discover.index), (Zone::Grid, 1));
    }

    #[test]
    fn down_into_a_short_last_row_lands_on_its_last_title() {
        let (mut discover, first) = opened();
        // A full row and two over, whatever COLUMNS happens to be.
        discover.take_page(first.generation, items("g", COLUMNS + 2));
        discover.ended = true;
        discover.zone = Zone::Grid;
        discover.index = COLUMNS - 1;
        assert!(discover.step(0, 1).0);
        assert_eq!(discover.index, COLUMNS + 1);
    }

    #[test]
    fn the_picker_opens_on_what_is_chosen_and_back_closes_it_unchanged() {
        let (mut discover, _) = opened();
        discover.zone = Zone::Filters;
        discover.filter = 2;
        assert!(discover.open_picker());
        assert_eq!(discover.picker, Some(0));
        discover.step(0, 1);
        assert!(discover.close_picker());
        assert!(!discover.extra.contains_key("genre"));
    }

    #[test]
    fn a_failed_page_can_be_tried_again() {
        let (mut discover, first) = opened();
        discover.fail(first.generation, "zaman aşımı");
        assert!(discover.error.is_some());
        let again = discover.retry().expect("the same page");
        assert_eq!(again.extra, first.extra);
    }

    #[test]
    fn see_all_opens_that_catalogue_whenever_the_list_arrives() {
        let mut discover = Discover::new();
        assert!(discover.show("c", "movie", "new").is_none(), "nothing known yet");
        let request = discover
            .take_catalogs(vec![
                catalog("a", "movie", "top", &[], true),
                catalog("c", "movie", "new", &[], false),
            ])
            .expect("the wanted catalogue's first page");
        assert_eq!((request.addon_id.as_str(), request.id.as_str()), ("c", "new"));
        assert_eq!(discover.filters()[1].selected, 1);
    }

    #[test]
    fn the_places_search_and_record_buttons_are_reached_as_on_the_board() {
        let (mut discover, first) = opened();
        discover.take_page(first.generation, items("g", 12));
        discover.zone = Zone::Grid;
        assert!(discover.step(-1, 0).0);
        assert_eq!(discover.zone, Zone::Places);
        assert!(discover.step(1, 0).0);
        assert_eq!(discover.zone, Zone::Grid);
        for _ in 0..COLUMNS {
            discover.step(1, 0);
        }
        assert_eq!(discover.focused_button(), Some(Button::Show));
        assert!(discover.focused().is_some(), "the record is still the focused title's");
        discover.step(-1, 0);
        assert_eq!(discover.focused_button(), Some(Button::Watched));
        discover.zone = Zone::Filters;
        assert!(discover.step(0, -1).0);
        assert_eq!(discover.zone, Zone::Search);
    }
}
