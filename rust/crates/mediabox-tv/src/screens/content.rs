//! "Ayarlar > İçerik": stremio-web's `Settings/Content` -- "İçeriği
//! düzenleyin" (`ContentSettings`: the Board / Search / Streams tabs over a
//! sortable list of each group's catalogues, each with its handle, its
//! picture, its name, which can be changed, and whether it is shown) and
//! "Akışları süz" (`StreamFilterPresets`: the presets, and the form that
//! makes one).
//!
//! What is listed is the media core's (`MediaContent`); every change is
//! sent to it, which keeps it on the account, and its answer is listed
//! again. The remote walks the page a line at a time:
//!
//! * a tab, a catalogue's handle, its name or its switch: Ok on a tab shows
//!   its group; on the handle the catalogue is taken up, Up and Down move it
//!   and Ok puts it down there (Back puts it back); on the name it is typed
//!   over, the reset mark taking the name back and the check keeping it; on
//!   the switch it is shown or hidden;
//! * a preset (Ok turns it on or off) and its "Sil";
//! * "Yeni Ön Ayar Oluştur", and the form it opens.

use serde_json::Value;

use crate::state::catalog_title;

/// stremio-web's `useContentSettings` `GROUPS`, under their labels: the
/// reference's Turkish has only "Pano"; "Search" and "Streams" are untranslated
/// there, and so here.
pub const GROUPS: [(&str, &str); 3] = [("Board", "Pano"), ("Search", "Search"), ("Streams", "Streams")];

/// `CreatePreset`'s `COMMON_INCLUDE_TAGS` and `COMMON_EXCLUDE_TAGS`.
pub const COMMON_INCLUDE: [&str; 4] = ["4k", "1080p", "bluray", "720p"];
pub const COMMON_EXCLUDE: [&str; 4] = ["cam", "hdts", "telesync", "screener"];

/// How many of a group's entries the list shows at once: `.sortable-list`
/// is at most 28rem, an item 3.5rem.
pub const LIST_ROWS: usize = 8;

// ------------------------------------------------------------------ listing

/// A catalogue -- or, for streams, an addon -- as the media core lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub key: String,
    pub group: String,
    pub addon_id: String,
    pub addon_name: String,
    pub logo: Option<String>,
    pub catalog_id: Option<String>,
    pub kind: Option<String>,
    pub name: Option<String>,
    pub title: Option<String>,
    pub hidden: bool,
}

impl Item {
    /// `useContentSettings`: the title it was given, or the addon's name and
    /// the catalogue's title (`catalogTitle(…, true)`, which is none for a
    /// catalogue with no name).
    pub fn label(&self) -> String {
        if let Some(title) = self.title.as_deref().filter(|title| !title.is_empty()) {
            return title.to_string();
        }
        match (self.catalog_id.as_deref(), self.name.as_deref(), self.kind.as_deref()) {
            (Some(id), Some(name), Some(kind)) if !name.is_empty() => format!(
                "{} - {}",
                self.addon_name,
                catalog_title(&self.addon_id, id, name, kind)
            ),
            _ => self.addon_name.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Preset {
    pub id: String,
    pub name: String,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub selected: bool,
}

/// What the media core answers for the content settings.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Listing {
    /// The account can arrange its content (`features.catalogWeights`).
    pub arranging: bool,
    /// The account keeps stream presets (`features.streamPresets`).
    pub presets_on: bool,
    pub items: Vec<Item>,
    /// By name, as `Ctx::stream_presets` lists them.
    pub presets: Vec<Preset>,
    /// The last change was kept on the account (`None` for a plain read).
    pub synced: Option<bool>,
    /// Which state of the settings this is, rising with each the media core
    /// kept: of two answers the later state is the one shown.
    pub revision: Option<u64>,
    /// The run of the media core the revision is counted in.
    pub instance: Option<String>,
    /// Whose settings these are: a change made on them is asked of this
    /// account, and refused if another is signed in by then.
    pub uid: Option<String>,
}

impl Listing {
    pub fn parse(value: &Value) -> Listing {
        let text = |value: &Value, name: &str| value.get(name).and_then(Value::as_str).map(str::to_string);
        let words = |value: &Value, name: &str| -> Vec<String> {
            value
                .get(name)
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(|item| item.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        let items = value
            .get("items")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(Item {
                            key: text(item, "key")?,
                            group: text(item, "group")?,
                            addon_id: text(item, "addonId").unwrap_or_default(),
                            addon_name: text(item, "addonName").unwrap_or_default(),
                            logo: text(item, "logo").filter(|logo| !logo.is_empty()),
                            catalog_id: text(item, "catalogId"),
                            kind: text(item, "type"),
                            name: text(item, "name"),
                            title: text(item, "title"),
                            hidden: item.get("hidden").and_then(Value::as_bool).unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let presets = value
            .get("presets")
            .and_then(Value::as_array)
            .map(|presets| {
                presets
                    .iter()
                    .filter_map(|preset| {
                        Some(Preset {
                            id: text(preset, "id")?,
                            name: text(preset, "name").unwrap_or_default(),
                            include: words(preset, "include"),
                            exclude: words(preset, "exclude"),
                            selected: preset.get("selected").and_then(Value::as_bool).unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Listing {
            arranging: value.get("arranging").and_then(Value::as_bool).unwrap_or(false),
            presets_on: value.get("presetsOn").and_then(Value::as_bool).unwrap_or(false),
            items,
            presets,
            synced: value.get("synced").and_then(Value::as_bool),
            revision: value.get("revision").and_then(Value::as_u64),
            instance: text(value, "instance"),
            uid: text(value, "uid"),
        }
    }

    /// The entry `key` moved to `position` of its group, the others closing
    /// up round it (`arrayMove`, and the media core's own move).
    pub fn move_key(&mut self, key: &str, position: usize) {
        let Some(group) = self.items.iter().find(|item| item.key == key).map(|item| item.group.clone()) else {
            return;
        };
        let places: Vec<usize> = (0..self.items.len()).filter(|at| self.items[*at].group == group).collect();
        let mut order: Vec<Item> = places.iter().map(|at| self.items[*at].clone()).collect();
        let Some(from) = order.iter().position(|item| item.key == key) else {
            return;
        };
        let item = order.remove(from);
        order.insert(position.min(order.len()), item);
        for (at, item) in places.into_iter().zip(order) {
            self.items[at] = item;
        }
    }

    /// A group's entries, in their order.
    pub fn group(&self, tab: usize) -> Vec<&Item> {
        let name = GROUPS.get(tab).map_or("", |(name, _)| *name);
        self.items.iter().filter(|item| item.group == name).collect()
    }
}

// ------------------------------------------------------------------- focus

/// A part of a catalogue's line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Handle,
    Label,
    Toggle,
    /// While its name is typed over: the field, the reset mark, the check.
    Input,
    Reset,
    Confirm,
}

/// A part of the preset form (`CreatePreset`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Name,
    IncludeInput,
    IncludeAdd,
    /// A tag under "Dahil Et": the common ones, then the ones typed.
    IncludeTag(usize),
    ExcludeInput,
    ExcludeAdd,
    ExcludeTag(usize),
    Cancel,
    Create,
}

/// What the remote is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Tab(usize),
    Item(usize, Part),
    /// A preset's line (`RadioButton`, and the line itself) or its "Sil".
    Preset(usize, bool),
    CreateButton,
    Form(Field),
}

/// The form being filled in.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Form {
    pub name: String,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    /// What is typed into "Dahil Et" and "Hariç Tut", not yet added.
    pub include_text: String,
    pub exclude_text: String,
}

impl Form {
    /// The custom tags (`!COMMON_…_TAGS.includes(tag)`) after the common ones.
    pub fn tags(&self, include: bool) -> Vec<String> {
        let (common, chosen) = if include {
            (&COMMON_INCLUDE[..], &self.include)
        } else {
            (&COMMON_EXCLUDE[..], &self.exclude)
        };
        common
            .iter()
            .map(|tag| tag.to_string())
            .chain(chosen.iter().filter(|tag| !common.contains(&tag.as_str())).cloned())
            .collect()
    }

    /// `disabled={!newPreset.name || (include.length === 0 && exclude.length === 0)}`.
    pub fn ready(&self) -> bool {
        !self.name.is_empty() && (!self.include.is_empty() || !self.exclude.is_empty())
    }
}

/// What the page asks of the application.
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    Moved,
    Unchanged,
    /// Left off the page: the menu.
    Out,
    Send(Change),
}

/// A change the media core is asked to make.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Position { key: String, position: usize },
    Visible { key: String, visible: bool },
    Title { key: String, title: Option<String> },
    Create { name: String, include: Vec<String>, exclude: Vec<String> },
    Select(String),
    Delete(String),
}

/// A catalogue dragged with a pointer (dnd-kit's `useSortable` with
/// `verticalListSortingStrategy`): it follows the arrow, the lines it
/// passes make room for it, and let go it glides into its place.
#[derive(Debug, Clone, PartialEq)]
pub struct Drag {
    /// Where it was taken up, and the group's order then.
    pub from: usize,
    pub order: Vec<String>,
    /// Where the arrow went down, and the dragged line's top now (rem from
    /// the group's first line).
    start: f32,
    pub top: f32,
    /// The place it would be put down at.
    pub over: usize,
    /// Let go: gliding into its place.
    pub dropping: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContentPage {
    pub tab: usize,
    pub focus: Focus,
    /// The first of the group's entries in the list's view.
    pub first: usize,
    /// A catalogue taken up by its handle: where it was, and the order of
    /// the group's keys while it is moved.
    pub moving: Option<(usize, Vec<String>)>,
    /// A catalogue's name being typed over: its line, and the text.
    pub editing: Option<(usize, String)>,
    pub form: Option<Form>,
    pub drag: Option<Drag>,
}

impl Default for ContentPage {
    fn default() -> Self {
        ContentPage {
            tab: 0,
            focus: Focus::Tab(0),
            first: 0,
            moving: None,
            editing: None,
            form: None,
            drag: None,
        }
    }
}

/// The lines of targets the remote walks, top to bottom.
fn lines(page: &ContentPage, listing: &Listing) -> Vec<Vec<Focus>> {
    let mut lines = Vec::new();
    if listing.arranging {
        lines.push((0..GROUPS.len()).map(Focus::Tab).collect());
        let count = listing.group(page.tab).len();
        for row in 0..count {
            let parts = if page.editing.as_ref().is_some_and(|(at, _)| *at == row) {
                vec![Part::Input, Part::Reset, Part::Confirm]
            } else {
                vec![Part::Handle, Part::Label, Part::Toggle]
            };
            lines.push(parts.into_iter().map(|part| Focus::Item(row, part)).collect());
        }
    }
    if listing.presets_on {
        for at in 0..listing.presets.len() {
            lines.push(vec![Focus::Preset(at, false), Focus::Preset(at, true)]);
        }
        match &page.form {
            None => lines.push(vec![Focus::CreateButton]),
            Some(form) => {
                lines.push(vec![Focus::Form(Field::Name)]);
                lines.push(vec![Focus::Form(Field::IncludeInput), Focus::Form(Field::IncludeAdd)]);
                lines.push((0..form.tags(true).len()).map(|k| Focus::Form(Field::IncludeTag(k))).collect());
                lines.push(vec![Focus::Form(Field::ExcludeInput), Focus::Form(Field::ExcludeAdd)]);
                lines.push((0..form.tags(false).len()).map(|k| Focus::Form(Field::ExcludeTag(k))).collect());
                lines.push(vec![Focus::Form(Field::Cancel), Focus::Form(Field::Create)]);
            }
        }
    }
    lines
}

fn find(lines: &[Vec<Focus>], focus: Focus) -> Option<(usize, usize)> {
    lines.iter().enumerate().find_map(|(line, targets)| {
        targets.iter().position(|held| *held == focus).map(|at| (line, at))
    })
}

impl ContentPage {
    /// Into the page from the menu: on the tab of the group shown, or on the
    /// first thing there is.
    pub fn enter(&mut self, listing: &Listing) -> bool {
        let lines = lines(self, listing);
        let Some(first) = lines.first().and_then(|line| line.first()).copied() else {
            return false;
        };
        self.focus = if listing.arranging { Focus::Tab(self.tab) } else { first };
        true
    }

    /// The listing changed under the remote: it stays on something there.
    pub fn settle(&mut self, listing: &Listing) {
        if self.tab >= GROUPS.len() {
            self.tab = 0;
        }
        let count = listing.group(self.tab).len();
        if self.editing.as_ref().is_some_and(|(row, _)| *row >= count) {
            self.editing = None;
        }
        if !listing.presets_on {
            self.form = None;
        }
        let lines = lines(self, listing);
        if find(&lines, self.focus).is_none() {
            let fallback = match self.focus {
                Focus::Item(row, part) if count > 0 => Some(Focus::Item(row.min(count - 1), match part {
                    Part::Input | Part::Reset | Part::Confirm => Part::Label,
                    part => part,
                })),
                Focus::Preset(at, delete) if !listing.presets.is_empty() => {
                    Some(Focus::Preset(at.min(listing.presets.len() - 1), delete))
                }
                Focus::Preset(..) => Some(Focus::CreateButton),
                Focus::Form(_) if self.form.is_none() => Some(Focus::CreateButton),
                Focus::Form(Field::IncludeTag(k)) => self.form.as_ref().map(|form| {
                    Focus::Form(Field::IncludeTag(k.min(form.tags(true).len() - 1)))
                }),
                Focus::Form(Field::ExcludeTag(k)) => self.form.as_ref().map(|form| {
                    Focus::Form(Field::ExcludeTag(k.min(form.tags(false).len() - 1)))
                }),
                _ => None,
            };
            self.focus = fallback
                .filter(|focus| find(&lines, *focus).is_some())
                .or_else(|| lines.first().and_then(|line| line.first()).copied())
                .unwrap_or(Focus::Tab(0));
        }
        self.keep_in_view(count);
    }

    /// The list scrolled so the line the remote is on is in it.
    fn keep_in_view(&mut self, count: usize) {
        let row = match (self.focus, &self.moving) {
            (Focus::Item(row, _), _) => Some(row),
            _ => None,
        };
        if let Some(row) = row {
            if row < self.first {
                self.first = row;
            } else if row >= self.first + LIST_ROWS {
                self.first = row + 1 - LIST_ROWS;
            }
        }
        self.first = self.first.min(count.saturating_sub(LIST_ROWS));
    }

    /// The group's keys in the order they are drawn: as moved, while one is.
    pub fn order(&self, listing: &Listing) -> Vec<String> {
        if let Some(drag) = &self.drag {
            return drag.order.clone();
        }
        match &self.moving {
            Some((_, order)) => order.clone(),
            None => listing.group(self.tab).iter().map(|item| item.key.clone()).collect(),
        }
    }

    /// Whether text typed now goes somewhere, and where.
    pub fn typing(&self) -> bool {
        matches!(
            self.focus,
            Focus::Item(_, Part::Input)
                | Focus::Form(Field::Name | Field::IncludeInput | Field::ExcludeInput)
        )
    }

    pub fn step(&mut self, dx: i32, dy: i32, listing: &Listing) -> Act {
        // A catalogue taken up moves with Up and Down, and nothing else.
        if let Some((_, order)) = self.moving.as_mut() {
            let Focus::Item(row, _) = self.focus else {
                return Act::Unchanged;
            };
            if dy == 0 {
                return Act::Unchanged;
            }
            let next = row as i32 + dy.signum();
            if next < 0 || next as usize >= order.len() {
                return Act::Unchanged;
            }
            order.swap(row, next as usize);
            self.focus = Focus::Item(next as usize, Part::Handle);
            let count = order.len();
            self.keep_in_view(count);
            return Act::Moved;
        }
        let lines = lines(self, listing);
        let Some((line, at)) = find(&lines, self.focus) else {
            return Act::Unchanged;
        };
        if dx != 0 {
            let next = at as i32 + dx.signum();
            if next < 0 {
                return Act::Out;
            }
            if next as usize >= lines[line].len() {
                return Act::Unchanged;
            }
            self.focus = lines[line][next as usize];
            return Act::Moved;
        }
        if dy == 0 {
            return Act::Unchanged;
        }
        let next = line as i32 + dy.signum();
        if next < 0 || next as usize >= lines.len() {
            return Act::Unchanged;
        }
        let target = &lines[next as usize];
        // A catalogue's part is kept from line to line, and the tab shown is
        // the one the tabs are entered on; elsewhere the same place on a
        // line like this one, or the line's first.
        self.focus = match (self.focus, target.first()) {
            (Focus::Item(_, part), Some(Focus::Item(row, _)))
                if matches!(part, Part::Handle | Part::Label | Part::Toggle) =>
            {
                let part = if target.contains(&Focus::Item(*row, part)) { part } else { Part::Label };
                Focus::Item(*row, part)
            }
            (_, Some(Focus::Item(row, _))) => Focus::Item(*row, Part::Toggle),
            (_, Some(Focus::Tab(_))) => Focus::Tab(self.tab),
            _ if target.len() == lines[line].len() => target[at],
            _ => target[0],
        };
        // Off the name being typed over: the edit is left as it was.
        if let Some((row, _)) = &self.editing
            && !matches!(self.focus, Focus::Item(at, _) if at == *row)
        {
            self.editing = None;
        }
        let count = listing.group(self.tab).len();
        self.keep_in_view(count);
        Act::Moved
    }

    /// Ok.
    pub fn select(&mut self, listing: &Listing) -> Act {
        let order = self.order(listing);
        let group = listing.group(self.tab);
        let item_at = |row: usize| order.get(row).and_then(|key| group.iter().find(|item| item.key == *key));
        match self.focus {
            Focus::Tab(tab) => {
                if tab == self.tab {
                    return Act::Unchanged;
                }
                self.tab = tab;
                self.first = 0;
                self.editing = None;
                Act::Moved
            }
            Focus::Item(row, Part::Handle) => match self.moving.take() {
                // Put down where it is (`onPositionChanged(id, newIndex)`).
                Some((from, order)) => {
                    if from == row {
                        return Act::Moved;
                    }
                    match order.get(row) {
                        Some(key) => Act::Send(Change::Position { key: key.clone(), position: row }),
                        None => Act::Moved,
                    }
                }
                None => {
                    self.editing = None;
                    self.moving = Some((row, order));
                    Act::Moved
                }
            },
            Focus::Item(row, Part::Label) => {
                let Some(item) = item_at(row) else {
                    return Act::Unchanged;
                };
                self.editing = Some((row, item.label()));
                self.focus = Focus::Item(row, Part::Input);
                Act::Moved
            }
            Focus::Item(row, Part::Toggle) => match item_at(row) {
                Some(item) => Act::Send(Change::Visible { key: item.key.clone(), visible: item.hidden }),
                None => Act::Unchanged,
            },
            // Enter in the field, or the check: the name kept
            // (`onConfirmLabel`).
            Focus::Item(row, Part::Input | Part::Confirm) => {
                let (Some(item), Some((_, text))) = (item_at(row), self.editing.take()) else {
                    return Act::Unchanged;
                };
                self.focus = Focus::Item(row, Part::Label);
                Act::Send(Change::Title { key: item.key.clone(), title: Some(text) })
            }
            // `onResetLabel`: the catalogue's own name back.
            Focus::Item(row, Part::Reset) => {
                let Some(item) = item_at(row) else {
                    return Act::Unchanged;
                };
                self.editing = None;
                self.focus = Focus::Item(row, Part::Label);
                Act::Send(Change::Title { key: item.key.clone(), title: None })
            }
            Focus::Preset(at, false) => match listing.presets.get(at) {
                Some(preset) => Act::Send(Change::Select(preset.id.clone())),
                None => Act::Unchanged,
            },
            Focus::Preset(at, true) => match listing.presets.get(at) {
                Some(preset) => Act::Send(Change::Delete(preset.id.clone())),
                None => Act::Unchanged,
            },
            Focus::CreateButton => {
                self.form = Some(Form::default());
                self.focus = Focus::Form(Field::Name);
                Act::Moved
            }
            Focus::Form(field) => {
                let act = self.press_form(field);
                self.keep_tag_focus();
                act
            }
        }
    }

    /// The remote on a tag that is still there: one removed from the end of
    /// its list leaves it on the tag before.
    fn keep_tag_focus(&mut self) {
        let Some(form) = &self.form else {
            return;
        };
        let (include, k) = match self.focus {
            Focus::Form(Field::IncludeTag(k)) => (true, k),
            Focus::Form(Field::ExcludeTag(k)) => (false, k),
            _ => return,
        };
        let count = form.tags(include).len();
        if k < count {
            return;
        }
        self.focus = match (include, count.checked_sub(1)) {
            (true, Some(last)) => Focus::Form(Field::IncludeTag(last)),
            (false, Some(last)) => Focus::Form(Field::ExcludeTag(last)),
            (true, None) => Focus::Form(Field::IncludeInput),
            (false, None) => Focus::Form(Field::ExcludeInput),
        };
    }

    fn press_form(&mut self, field: Field) -> Act {
        let Some(form) = self.form.as_mut() else {
            return Act::Unchanged;
        };
        match field {
            Field::Name => Act::Unchanged,
            // The field's form submitted: the tag added, the field emptied.
            Field::IncludeInput | Field::IncludeAdd => {
                let value = form.include_text.trim().to_string();
                if value.is_empty() || form.include.contains(&value) {
                    return Act::Unchanged;
                }
                form.include.push(value);
                form.include_text.clear();
                Act::Moved
            }
            Field::ExcludeInput | Field::ExcludeAdd => {
                let value = form.exclude_text.trim().to_string();
                if value.is_empty() || form.exclude.contains(&value) {
                    return Act::Unchanged;
                }
                form.exclude.push(value);
                form.exclude_text.clear();
                Act::Moved
            }
            // A common tag turned over; a custom one's remove mark.
            Field::IncludeTag(k) => {
                let Some(tag) = form.tags(true).get(k).cloned() else {
                    return Act::Unchanged;
                };
                match form.include.iter().position(|held| *held == tag) {
                    Some(at) => {
                        form.include.remove(at);
                    }
                    None => form.include.push(tag),
                }
                Act::Moved
            }
            Field::ExcludeTag(k) => {
                let Some(tag) = form.tags(false).get(k).cloned() else {
                    return Act::Unchanged;
                };
                match form.exclude.iter().position(|held| *held == tag) {
                    Some(at) => {
                        form.exclude.remove(at);
                    }
                    None => form.exclude.push(tag),
                }
                Act::Moved
            }
            Field::Cancel => {
                self.form = None;
                self.focus = Focus::CreateButton;
                Act::Moved
            }
            Field::Create => {
                if !form.ready() {
                    return Act::Unchanged;
                }
                let form = self.form.take().expect("held above");
                self.focus = Focus::CreateButton;
                Act::Send(Change::Create { name: form.name, include: form.include, exclude: form.exclude })
            }
        }
    }

    /// Back: a catalogue taken up goes back, a name stops being typed over,
    /// the form closes. False when there was none of those: the menu.
    pub fn back(&mut self) -> bool {
        if let Some((from, _)) = self.moving.take() {
            self.focus = Focus::Item(from, Part::Handle);
            return true;
        }
        if let Some((row, _)) = self.editing.take() {
            self.focus = Focus::Item(row, Part::Label);
            return true;
        }
        if self.form.is_some() {
            self.form = None;
            self.focus = Focus::CreateButton;
            return true;
        }
        false
    }

    /// A letter from the keyboard into the field the remote is on;
    /// Backspace (U+0008) takes one off.
    pub fn typed(&mut self, letter: char) -> bool {
        let text = match self.focus {
            Focus::Item(_, Part::Input) => self.editing.as_mut().map(|(_, text)| text),
            Focus::Form(Field::Name) => self.form.as_mut().map(|form| &mut form.name),
            Focus::Form(Field::IncludeInput) => self.form.as_mut().map(|form| &mut form.include_text),
            Focus::Form(Field::ExcludeInput) => self.form.as_mut().map(|form| &mut form.exclude_text),
            _ => None,
        };
        let Some(text) = text else {
            return false;
        };
        if letter == '\u{8}' {
            text.pop().is_some()
        } else if !letter.is_control() {
            text.push(letter);
            true
        } else {
            false
        }
    }

    /// A pointer pressed on the handle of line `row`, `y` rem under the
    /// list's top: that catalogue taken up.
    pub fn drag_take(&mut self, row: usize, y: f32, listing: &Listing) -> bool {
        if self.drag.is_some() || self.moving.is_some() || row >= listing.group(self.tab).len() {
            return false;
        }
        self.editing = None;
        self.focus = Focus::Item(row, Part::Handle);
        self.drag = Some(Drag {
            from: row,
            order: self.order(listing),
            start: self.first as f32 * 3.5 + y,
            top: row as f32 * 3.5,
            over: row,
            dropping: false,
        });
        true
    }

    /// The arrow, pressed, `y` rem under the list's top (`list_h` high): the
    /// dragged line follows it, kept in the list; at the list's edge the
    /// list scrolls on.
    pub fn drag_move(&mut self, y: f32, list_h: f32) -> bool {
        let first = self.first;
        let Some(drag) = self.drag.as_mut().filter(|drag| !drag.dropping) else {
            return false;
        };
        let count = drag.order.len();
        let mut first = first;
        if y < 0.5 && first > 0 {
            first -= 1;
        } else if y > list_h - 0.5 && first + LIST_ROWS < count {
            first += 1;
        }
        let now = first as f32 * 3.5 + y;
        let top = (drag.from as f32 * 3.5 + now - drag.start).clamp(0.0, count.saturating_sub(1) as f32 * 3.5);
        drag.top = top;
        drag.over = (((top + 1.75) / 3.5) as usize).min(count.saturating_sub(1));
        self.first = first;
        true
    }

    /// Let go (`onDragEnd`): it glides to its place, and is put there if it
    /// moved (`onPositionChanged(id, newIndex)`).
    pub fn drag_drop(&mut self) -> Option<Change> {
        let drag = self.drag.as_mut()?;
        drag.dropping = true;
        (drag.over != drag.from).then(|| Change::Position { key: drag.order[drag.from].clone(), position: drag.over })
    }

    /// In its place: the dragged catalogue and where it went.
    pub fn drag_end(&mut self) -> Option<(String, usize)> {
        let drag = self.drag.take()?;
        self.focus = Focus::Item(drag.over, Part::Handle);
        let count = drag.order.len();
        self.keep_in_view(count);
        Some((drag.order[drag.from].clone(), drag.over))
    }

    /// Where line `row` of the group is drawn, in rem from the group's first
    /// line: its own place, or -- while one is dragged -- the dragged one
    /// under the arrow and the ones it passed a line over or under.
    pub fn line_y(&self, row: usize) -> f32 {
        let base = row as f32 * 3.5;
        let Some(drag) = &self.drag else {
            return base;
        };
        let (from, over) = (drag.from, drag.over);
        if row == from {
            return if drag.dropping { over as f32 * 3.5 } else { drag.top };
        }
        if from < over && row > from && row <= over {
            return base - 3.5;
        }
        if over < from && row >= over && row < from {
            return base + 3.5;
        }
        base
    }

    /// The remote onto what a pointer is over; false when it is not there.
    pub fn point(&mut self, focus: Focus, listing: &Listing) -> bool {
        if self.moving.is_some() {
            return false;
        }
        let lines = lines(self, listing);
        if find(&lines, focus).is_none() {
            return false;
        }
        self.focus = focus;
        if let Some((row, _)) = &self.editing
            && !matches!(focus, Focus::Item(at, _) if at == *row)
        {
            self.editing = None;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn listing() -> Listing {
        Listing::parse(&json!({
            "arranging": true,
            "presetsOn": true,
            "items": [
                {"key": "Board|a|movie|top", "group": "Board", "addonId": "com.linvo.cinemeta", "addonName": "Cinemeta", "catalogId": "top", "type": "movie", "name": "Popular", "hidden": false},
                {"key": "Board|b|movie|x", "group": "Board", "addonId": "b", "addonName": "Public Domain Movies", "catalogId": "x", "type": "movie", "hidden": true},
                {"key": "Board|c|other|rd", "group": "Board", "addonId": "c", "addonName": "Torrentio RD", "catalogId": "rd", "type": "other", "name": "RealDebrid", "title": "Debrid", "hidden": false},
                {"key": "Streams|a", "group": "Streams", "addonId": "a", "addonName": "WatchHub", "hidden": false}
            ],
            "presets": [{"id": "best", "name": "Best", "include": ["4k"], "exclude": [], "selected": true}]
        }))
    }

    #[test]
    fn labels_are_the_reference_s() {
        let listing = listing();
        let labels: Vec<String> = listing.group(0).iter().map(|item| item.label()).collect();
        assert_eq!(labels, ["Cinemeta - Beğenilenler - Film", "Public Domain Movies", "Debrid"]);
        assert_eq!(listing.group(2)[0].label(), "WatchHub");
    }

    #[test]
    fn a_catalogue_is_taken_up_moved_and_put_down() {
        let listing = listing();
        let mut page = ContentPage::default();
        assert!(page.enter(&listing));
        assert_eq!(page.step(0, 1, &listing), Act::Moved);
        assert_eq!(page.focus, Focus::Item(0, Part::Toggle));
        page.step(-1, 0, &listing);
        page.step(-1, 0, &listing);
        assert_eq!(page.focus, Focus::Item(0, Part::Handle));
        assert_eq!(page.select(&listing), Act::Moved);
        assert_eq!(page.step(0, 1, &listing), Act::Moved);
        assert_eq!(page.step(0, 1, &listing), Act::Moved);
        assert_eq!(page.order(&listing)[2], "Board|a|movie|top");
        assert_eq!(
            page.select(&listing),
            Act::Send(Change::Position { key: "Board|a|movie|top".into(), position: 2 })
        );
        assert!(page.moving.is_none());
    }

    #[test]
    fn back_puts_a_taken_up_catalogue_back() {
        let listing = listing();
        let mut page = ContentPage { focus: Focus::Item(1, Part::Handle), ..ContentPage::default() };
        page.select(&listing);
        page.step(0, -1, &listing);
        assert!(page.back());
        assert_eq!(page.order(&listing)[0], "Board|a|movie|top");
        assert_eq!(page.focus, Focus::Item(1, Part::Handle));
    }

    #[test]
    fn the_switch_shows_or_hides() {
        let listing = listing();
        let mut page = ContentPage { focus: Focus::Item(1, Part::Toggle), ..ContentPage::default() };
        assert_eq!(
            page.select(&listing),
            Act::Send(Change::Visible { key: "Board|b|movie|x".into(), visible: true })
        );
    }

    #[test]
    fn a_name_is_typed_over_and_kept_or_reset() {
        let listing = listing();
        let mut page = ContentPage { focus: Focus::Item(2, Part::Label), ..ContentPage::default() };
        page.select(&listing);
        assert!(page.typing());
        assert!(page.typed('\u{8}'));
        assert!(page.typed('!'));
        assert_eq!(
            page.select(&listing),
            Act::Send(Change::Title { key: "Board|c|other|rd".into(), title: Some("Debri!".into()) })
        );
        page.focus = Focus::Item(2, Part::Label);
        page.select(&listing);
        page.step(1, 0, &listing);
        assert_eq!(page.focus, Focus::Item(2, Part::Reset));
        assert_eq!(page.select(&listing), Act::Send(Change::Title { key: "Board|c|other|rd".into(), title: None }));
    }

    #[test]
    fn a_preset_is_made_only_with_a_name_and_a_word() {
        let listing = listing();
        let mut page = ContentPage { focus: Focus::CreateButton, ..ContentPage::default() };
        page.select(&listing);
        assert_eq!(page.focus, Focus::Form(Field::Name));
        for letter in "HD".chars() {
            page.typed(letter);
        }
        page.focus = Focus::Form(Field::Create);
        assert_eq!(page.select(&listing), Act::Unchanged, "no word yet");
        page.focus = Focus::Form(Field::IncludeTag(1));
        page.select(&listing);
        page.focus = Focus::Form(Field::ExcludeInput);
        for letter in "ts".chars() {
            page.typed(letter);
        }
        page.select(&listing);
        assert_eq!(page.form.as_ref().unwrap().tags(false).last().unwrap(), "ts");
        page.focus = Focus::Form(Field::Create);
        assert_eq!(
            page.select(&listing),
            Act::Send(Change::Create { name: "HD".into(), include: vec!["1080p".into()], exclude: vec!["ts".into()] })
        );
    }

    #[test]
    fn the_list_keeps_the_line_in_view() {
        let mut items = Vec::new();
        for k in 0..12 {
            items.push(json!({"key": format!("Board|a|movie|{k}"), "group": "Board", "addonName": "A"}));
        }
        let listing = Listing::parse(&json!({"arranging": true, "items": items}));
        let mut page = ContentPage::default();
        page.enter(&listing);
        for _ in 0..10 {
            page.step(0, 1, &listing);
        }
        assert_eq!(page.focus, Focus::Item(9, Part::Toggle));
        assert_eq!(page.first, 2);
    }
}
