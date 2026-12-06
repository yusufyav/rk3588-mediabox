//! The account's content settings and stream presets, as stremio-core keeps
//! them (`types/content_settings`, `types/stream_presets`,
//! `models/ctx/update_content_settings.rs`, `update_stream_presets.rs`).
//!
//! Content settings are, per group, each catalogue's (or, for streams, each
//! addon's) place, whether it is hidden and the title it was renamed to. The
//! account keeps them as `premiumPrefs.catalogWeights`: per group, a list in
//! order of weight ids -- an id is where the entry stood in the default order,
//! plus one, negative when hidden, with the title beside it when it has one.
//!
//! Stream presets are named include/exclude word lists. The account keeps
//! them all (`premiumPrefs.streamPresets`); which one is on is this device's.

use std::collections::HashMap;
use std::fmt;

use serde_json::{Map, Value, json};

use super::models::{Addon, AddonCatalog, Stream};

const WEIGHT_ID_BASE: usize = 1;

const LAST_VIDEOS_IDS: &str = "lastVideosIds";
const CALENDAR_VIDEOS_IDS: &str = "calendarVideosIds";
const SEARCH: &str = "search";

// ---------------------------------------------------------------- catalogues

/// `ManifestCatalog::has_required_extra`.
fn has_required_extra(catalog: &AddonCatalog) -> bool {
    !catalog.extra_required.is_empty()
}

/// `ManifestCatalog::any_extra_names_supported`.
fn any_extra_supported(catalog: &AddonCatalog, names: &[&str]) -> bool {
    catalog
        .extra_supported
        .iter()
        .any(|name| names.contains(&name.as_str()))
}

/// `ManifestCatalog::are_extra_names_supported`: every name is supported and
/// every required extra is one of them.
fn extra_names_supported(catalog: &AddonCatalog, names: &[&str]) -> bool {
    names
        .iter()
        .all(|name| catalog.extra_supported.iter().any(|held| held == name))
        && catalog
            .extra_required
            .iter()
            .all(|required| names.contains(&required.as_str()))
}

/// `ManifestCatalog::extra_name_required`.
fn extra_name_required(catalog: &AddonCatalog, name: &str) -> bool {
    catalog.extra_required.iter().any(|held| held == name)
}

/// A manifest's catalogues as stremio-core reads them: each (id, type) once,
/// the first kept (`ManifestCatalogUniqueVecAdapter`).
fn unique_catalogs(addon: &Addon) -> Vec<&AddonCatalog> {
    let mut seen: Vec<&AddonCatalog> = Vec::new();
    for catalog in &addon.catalogs {
        if !seen
            .iter()
            .any(|held| held.id == catalog.id && held.kind == catalog.kind)
        {
            seen.push(catalog);
        }
    }
    seen
}

fn offers_catalogs(addon: &Addon) -> bool {
    addon
        .resources
        .iter()
        .any(|resource| resource == "catalog" || resource == "meta")
}

/// A catalogue of the board (`collect_new_catalogs_from_profile`,
/// `board_plan`): not a "last videos" or calendar catalogue, and asked with
/// no extra at all.
pub fn is_board_catalog(catalog: &AddonCatalog) -> bool {
    !any_extra_supported(catalog, &[LAST_VIDEOS_IDS, CALENDAR_VIDEOS_IDS])
        && !has_required_extra(catalog)
}

/// The board's catalogues before settings that came before required extras
/// were left out (`is_legacy_board_catalog`).
fn is_legacy_board_catalog(catalog: &AddonCatalog) -> bool {
    !any_extra_supported(catalog, &[LAST_VIDEOS_IDS, CALENDAR_VIDEOS_IDS])
        && !extra_name_required(catalog, SEARCH)
}

/// A catalogue searched by the search page.
pub fn is_search_catalog(catalog: &AddonCatalog) -> bool {
    extra_names_supported(catalog, &[SEARCH])
}

/// The board's catalogues in the collection's order (`board_plan` before its
/// settings): every catalogue an addon with catalogues or metadata asks with
/// no extra, of any type.
pub fn board_catalogs(addons: &[Addon]) -> Vec<(&Addon, &AddonCatalog)> {
    addons
        .iter()
        .filter(|addon| offers_catalogs(addon))
        .flat_map(|addon| {
            unique_catalogs(addon)
                .into_iter()
                .filter(|catalog| is_board_catalog(catalog))
                .map(move |catalog| (addon, catalog))
        })
        .collect()
}

// ------------------------------------------------------------------- keys

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Group {
    Board,
    Search,
    Streams,
}

pub const GROUPS: [Group; 3] = [Group::Board, Group::Search, Group::Streams];

impl Group {
    pub fn name(self) -> &'static str {
        match self {
            Group::Board => "Board",
            Group::Search => "Search",
            Group::Streams => "Streams",
        }
    }

    fn parse(text: &str) -> Option<Group> {
        GROUPS.into_iter().find(|group| group.name() == text)
    }
}

/// `ContentSettingsKey`: the group, the addon's transport URL and, for a
/// catalogue, its type and id. Written `Group|url|type|id`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Key {
    pub group: Group,
    pub transport_url: String,
    pub kind: Option<String>,
    pub id: Option<String>,
}

impl Key {
    pub fn catalog(group: Group, addon: &Addon, catalog: &AddonCatalog) -> Key {
        Key {
            group,
            transport_url: addon.transport_url.clone(),
            kind: Some(catalog.kind.clone()),
            id: Some(catalog.id.clone()),
        }
    }

    pub fn addon(group: Group, addon: &Addon) -> Key {
        Key {
            group,
            transport_url: addon.transport_url.clone(),
            kind: None,
            id: None,
        }
    }

    pub fn parse(text: &str) -> Option<Key> {
        let mut parts = text.split('|');
        let group = Group::parse(parts.next()?)?;
        let transport_url = parts.next().filter(|url| !url.is_empty())?.to_string();
        let kind = parts.next().map(str::to_string);
        let id = parts.next().map(str::to_string);
        Some(Key {
            group,
            transport_url,
            kind,
            id,
        })
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = vec![self.group.name(), self.transport_url.as_str()];
        parts.extend(self.kind.as_deref());
        parts.extend(self.id.as_deref());
        f.write_str(&parts.join("|"))
    }
}

/// `ContentSettings`: an entry's place in its group, from zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub group: Group,
    pub position: usize,
    pub hidden: bool,
    pub title: Option<String>,
}

// ---------------------------------------------------------------- weights

/// `CatalogWeight`: `12`, or `[12, "title"]`; negative when hidden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Weight {
    pub id: i32,
    pub title: Option<String>,
}

impl Weight {
    fn hidden(&self) -> bool {
        self.id < 0
    }

    fn with_id(&self, id: i32) -> Weight {
        Weight {
            id: if self.hidden() { -id } else { id },
            title: self.title.clone(),
        }
    }

    fn parse(value: &Value) -> Option<Weight> {
        match value {
            Value::Number(number) => Some(Weight {
                id: i32::try_from(number.as_i64()?).ok()?,
                title: None,
            }),
            Value::Array(pair) if pair.len() == 2 => Some(Weight {
                id: i32::try_from(pair[0].as_i64()?).ok()?,
                title: Some(pair[1].as_str()?.to_string()),
            }),
            _ => None,
        }
    }

    fn as_json(&self) -> Value {
        match &self.title {
            Some(title) => json!([self.id, title]),
            None => json!(self.id),
        }
    }
}

/// `CatalogWeights`: one list per group.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Weights {
    pub board: Vec<Weight>,
    pub search: Vec<Weight>,
    pub streams: Vec<Weight>,
}

impl Weights {
    /// The account's `premiumPrefs.catalogWeights`, if it is one. A list the
    /// account does not carry is an empty one; a weight that is no weight
    /// makes the whole of it unreadable, as it would stremio-core's.
    pub fn parse(value: &Value) -> Option<Weights> {
        let object = value.as_object()?;
        let group = |name: &str| -> Option<Vec<Weight>> {
            match object.get(name) {
                None | Some(Value::Null) => Some(Vec::new()),
                Some(Value::Array(items)) => items.iter().map(Weight::parse).collect(),
                Some(_) => None,
            }
        };
        Some(Weights {
            board: group("board")?,
            search: group("search")?,
            streams: group("streams")?,
        })
    }

    pub fn as_json(&self) -> Value {
        let list = |weights: &[Weight]| weights.iter().map(Weight::as_json).collect::<Vec<_>>();
        json!({
            "board": list(&self.board),
            "search": list(&self.search),
            "streams": list(&self.streams),
        })
    }

    fn of(&self, group: Group) -> &Vec<Weight> {
        match group {
            Group::Board => &self.board,
            Group::Search => &self.search,
            Group::Streams => &self.streams,
        }
    }

    /// `migrate_board_required_extra_catalogs`: board weights written while
    /// catalogues with required extras (other than search) were still on the
    /// board, mapped onto the board as it is now. Weights that already fit,
    /// or that fit neither, are left as they are.
    pub fn migrate_board(&mut self, addons: &[Addon]) {
        let keys = |legacy: bool| -> Vec<Key> {
            addons
                .iter()
                .filter(|addon| offers_catalogs(addon))
                .flat_map(|addon| {
                    unique_catalogs(addon)
                        .into_iter()
                        .filter(move |catalog| {
                            if legacy {
                                is_legacy_board_catalog(catalog)
                            } else {
                                is_board_catalog(catalog)
                            }
                        })
                        .map(move |catalog| Key::catalog(Group::Board, addon, catalog))
                })
                .collect()
        };
        let legacy = keys(true);
        let current = keys(false);
        if legacy == current
            || self.board.is_empty()
            || has_weight_ids(&self.board, current.len())
            || !has_weight_ids(&self.board, legacy.len())
        {
            return;
        }
        let board: Vec<Weight> = self
            .board
            .iter()
            .filter_map(|weight| {
                let old = &legacy[weight_index(weight)? - 1];
                let now = current.iter().position(|key| key == old)? + WEIGHT_ID_BASE;
                Some(weight.with_id(i32::try_from(now).ok()?))
            })
            .collect();
        if board.len() == current.len() {
            self.board = board;
        }
    }
}

/// Whether the weights are exactly the ids 1..=count, each once.
fn has_weight_ids(weights: &[Weight], count: usize) -> bool {
    if weights.len() != count {
        return false;
    }
    let mut seen = vec![false; count + WEIGHT_ID_BASE];
    weights.iter().all(|weight| {
        weight_index(weight).is_some_and(|id| {
            if id < WEIGHT_ID_BASE || id > count || seen[id] {
                return false;
            }
            seen[id] = true;
            true
        })
    })
}

fn weight_index(weight: &Weight) -> Option<usize> {
    usize::try_from(weight.id.checked_abs()?).ok()
}

// ----------------------------------------------------------------- bucket

/// `ContentSettingsBucket`: every entry, and the weight id each was given
/// when it came in (its identity in the account's weights).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bucket {
    pub uid: Option<String>,
    pub items: HashMap<Key, Entry>,
    weight_ids: HashMap<Key, i32>,
}

impl Bucket {
    pub fn new(uid: Option<String>) -> Bucket {
        Bucket {
            uid,
            ..Bucket::default()
        }
    }

    pub fn get(&self, key: &Key) -> Option<&Entry> {
        self.items.get(key)
    }

    pub fn catalog_hidden(&self, group: Group, addon: &Addon, catalog: &AddonCatalog) -> bool {
        self.get(&Key::catalog(group, addon, catalog))
            .is_some_and(|entry| entry.hidden)
    }

    pub fn catalog_position(&self, group: Group, addon: &Addon, catalog: &AddonCatalog) -> usize {
        self.get(&Key::catalog(group, addon, catalog))
            .map_or(0, |entry| entry.position)
    }

    pub fn catalog_title(
        &self,
        group: Group,
        addon: &Addon,
        catalog: &AddonCatalog,
    ) -> Option<String> {
        self.get(&Key::catalog(group, addon, catalog))
            .and_then(|entry| entry.title.clone())
    }

    pub fn addon_hidden(&self, group: Group, addon: &Addon) -> bool {
        self.get(&Key::addon(group, addon))
            .is_some_and(|entry| entry.hidden)
    }

    pub fn addon_position(&self, group: Group, addon: &Addon) -> usize {
        self.get(&Key::addon(group, addon))
            .map_or(0, |entry| entry.position)
    }

    pub fn addon_title(&self, group: Group, addon: &Addon) -> Option<String> {
        self.get(&Key::addon(group, addon))
            .and_then(|entry| entry.title.clone())
    }

    fn weight_id(&self, key: &Key, entry: &Entry) -> i32 {
        self.weight_ids
            .get(key)
            .copied()
            .unwrap_or_else(|| weight_id_at(entry.position))
    }

    /// A group's entries in their order; entries at one place in the order
    /// their weight ids give (stremio-core leaves that to its map).
    pub fn ordered(&self, group: Group) -> Vec<(&Key, &Entry)> {
        let mut entries: Vec<(&Key, &Entry)> = self
            .items
            .iter()
            .filter(|(_, entry)| entry.group == group)
            .collect();
        entries.sort_by_key(|(key, entry)| (entry.position, self.weight_id(key, entry).saturating_abs()));
        entries
    }

    /// `to_catalog_weights`.
    pub fn to_weights(&self) -> Weights {
        let group = |group: Group| -> Vec<Weight> {
            self.ordered(group)
                .into_iter()
                .map(|(key, entry)| {
                    let id = self.weight_id(key, entry).saturating_abs();
                    Weight {
                        id: if entry.hidden { -id } else { id },
                        title: entry.title.clone(),
                    }
                })
                .collect()
        };
        Weights {
            board: group(Group::Board),
            search: group(Group::Search),
            streams: group(Group::Streams),
        }
    }

    /// `update_from_catalog_weights`: each weight to the entry that has its
    /// id -- its place is the weight's, so is whether it is hidden, and its
    /// title when the weight has one. A group the account has no weights
    /// for is left as it is.
    pub fn apply_weights(&mut self, weights: &Weights) {
        for group in GROUPS {
            let list = weights.of(group);
            if list.is_empty() {
                continue;
            }
            for (index, weight) in list.iter().enumerate() {
                let wanted = weight.id.saturating_abs();
                let found = self
                    .items
                    .iter()
                    .filter(|(_, entry)| entry.group == group)
                    .map(|(key, entry)| (key.clone(), self.weight_id(key, entry).saturating_abs()))
                    .filter(|(_, id)| *id == wanted)
                    .map(|(key, _)| key)
                    .min_by_key(Key::to_string);
                let Some(key) = found else {
                    continue;
                };
                if let Some(entry) = self.items.get_mut(&key) {
                    entry.position = index;
                    entry.hidden = weight.hidden();
                    if let Some(title) = &weight.title {
                        entry.title = Some(title.clone());
                    }
                }
                self.weight_ids.insert(key, wanted);
            }
        }
    }

    /// `add_new_catalogs_with_weights`: the entries not yet here, each at
    /// the end of its group, in the order they were found, with the next
    /// weight id of its group.
    pub fn add_new(&mut self, found: Vec<(Key, Entry)>) {
        let mut found = found;
        found.sort_by_key(|(_, entry)| (entry.group, entry.position));
        for (key, mut entry) in found {
            if self.items.contains_key(&key) {
                continue;
            }
            let size = self
                .items
                .values()
                .filter(|held| held.group == entry.group)
                .count();
            entry.position = size;
            self.weight_ids
                .insert(key.clone(), weight_id_at(size));
            self.items.insert(key, entry);
        }
    }

    /// `remove_catalogs_where`: the entries, and the places of each group
    /// closed up after them.
    fn remove_where(&mut self, mut remove: impl FnMut(&Key) -> bool) {
        let gone: Vec<Key> = self.items.keys().filter(|key| remove(key)).cloned().collect();
        if gone.is_empty() {
            return;
        }
        for key in &gone {
            self.items.remove(key);
            self.weight_ids.remove(key);
        }
        for group in GROUPS {
            let order: Vec<Key> = self
                .ordered(group)
                .into_iter()
                .map(|(key, _)| key.clone())
                .collect();
            for (place, key) in order.into_iter().enumerate() {
                if let Some(entry) = self.items.get_mut(&key) {
                    entry.position = place;
                }
                self.weight_ids.insert(key, weight_id_at(place));
            }
        }
    }

    /// `remove_catalogs_unavailable_in_profile` and
    /// `remove_orphaned_catalog_entries`: the entries of addons no longer
    /// installed, of catalogues an addon no longer has, and of board
    /// catalogues that now need an extra.
    pub fn remove_unavailable(&mut self, addons: &[Addon]) {
        self.remove_where(|key| {
            let Some(addon) = addons
                .iter()
                .find(|addon| addon.transport_url == key.transport_url)
            else {
                return true;
            };
            let (Some(kind), Some(id)) = (key.kind.as_deref(), key.id.as_deref()) else {
                return false;
            };
            match addon
                .catalogs
                .iter()
                .find(|catalog| catalog.id == id && catalog.kind == kind)
            {
                None => true,
                Some(catalog) => key.group == Group::Board && has_required_extra(catalog),
            }
        });
    }

    /// `update_content_settings`, `UpdateContentPosition`: the entry moved to
    /// `position` of its group, the others closing up around it. A place
    /// past the end is the end.
    pub fn move_to(&mut self, key: &Key, position: usize) -> bool {
        let Some(group) = self.items.get(key).map(|entry| entry.group) else {
            return false;
        };
        let mut order: Vec<Key> = self
            .ordered(group)
            .into_iter()
            .map(|(held, _)| held.clone())
            .filter(|held| held != key)
            .collect();
        order.insert(position.min(order.len()), key.clone());
        for (place, held) in order.iter().enumerate() {
            if let Some(entry) = self.items.get_mut(held) {
                entry.position = place;
            }
        }
        true
    }

    /// `UpdateContentVisibility`.
    pub fn set_visible(&mut self, key: &Key, visible: bool) -> bool {
        match self.items.get_mut(key) {
            Some(entry) => {
                entry.hidden = !visible;
                true
            }
            None => false,
        }
    }

    /// `UpdateContentTitle`: `None` takes the title back to the addon's.
    pub fn set_title(&mut self, key: &Key, title: Option<String>) -> bool {
        match self.items.get_mut(key) {
            Some(entry) => {
                entry.title = title;
                true
            }
            None => false,
        }
    }
}

fn weight_id_at(position: usize) -> i32 {
    i32::try_from(position + WEIGHT_ID_BASE).unwrap_or(i32::MAX)
}

/// `collect_new_catalogs_from_profile`: what each group has that the bucket
/// does not, in the collection's order -- the board's catalogues, the
/// searchable ones, and the addons with streams.
pub fn collect_new(bucket: &Bucket, addons: &[Addon]) -> Vec<(Key, Entry)> {
    let mut found = Vec::new();
    let add = |found: &mut Vec<(Key, Entry)>, group: Group, keys: Vec<Key>| {
        let fresh = keys
            .into_iter()
            .filter(|key| !bucket.items.contains_key(key));
        for (position, key) in fresh.enumerate() {
            found.push((
                key,
                Entry {
                    group,
                    position,
                    hidden: false,
                    title: None,
                },
            ));
        }
    };
    let board = board_catalogs(addons)
        .into_iter()
        .map(|(addon, catalog)| Key::catalog(Group::Board, addon, catalog))
        .collect();
    add(&mut found, Group::Board, board);
    let search = addons
        .iter()
        .flat_map(|addon| {
            unique_catalogs(addon)
                .into_iter()
                .filter(|catalog| is_search_catalog(catalog))
                .map(move |catalog| Key::catalog(Group::Search, addon, catalog))
        })
        .collect();
    add(&mut found, Group::Search, search);
    let streams = addons
        .iter()
        .filter(|addon| addon.resources.iter().any(|resource| resource == "stream"))
        .map(|addon| Key::addon(Group::Streams, addon))
        .collect();
    add(&mut found, Group::Streams, streams);
    found
}

// ---------------------------------------------------------------- presets

/// `StreamPreset`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preset {
    pub name: String,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub selected: bool,
}

impl Preset {
    fn parse(value: &Value) -> Option<Preset> {
        let object = value.as_object()?;
        let words = |name: &str| -> Option<Vec<String>> {
            match object.get(name) {
                None | Some(Value::Null) => Some(Vec::new()),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|item| item.as_str().map(str::to_string))
                    .collect(),
                Some(_) => None,
            }
        };
        Some(Preset {
            name: object.get("name")?.as_str()?.to_string(),
            include: words("include")?,
            exclude: words("exclude")?,
            selected: match object.get("selected") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(on)) => *on,
                Some(_) => return None,
            },
        })
    }

    /// What the account is sent. Which preset is on is this device's alone
    /// (stremio-core keeps it in the device's storage and keeps it across a
    /// re-read of the account): the account is never told one is on, or
    /// another device reading it back would turn it on there.
    fn as_json(&self) -> Value {
        json!({
            "name": self.name,
            "include": self.include,
            "exclude": self.exclude,
            "selected": false,
        })
    }
}

/// The account's `premiumPrefs.streamPresets`, if it is one.
pub fn parse_presets(value: &Value) -> Option<HashMap<String, Preset>> {
    value
        .as_object()?
        .iter()
        .map(|(id, preset)| Some((id.clone(), Preset::parse(preset)?)))
        .collect()
}

/// `StreamPresetsBucket`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Presets {
    pub uid: Option<String>,
    pub presets: HashMap<String, Preset>,
}

impl Presets {
    pub fn new(uid: Option<String>) -> Presets {
        Presets {
            uid,
            presets: HashMap::new(),
        }
    }

    /// What the account is sent: every preset as it is here.
    pub fn as_json(&self) -> Value {
        Value::Object(
            self.presets
                .iter()
                .map(|(id, preset)| (id.clone(), preset.as_json()))
                .collect::<Map<String, Value>>(),
        )
    }

    /// `generate_id`: the name, lower case, spaces made `_`; where that is
    /// taken, `_` and the number of presets. Where that is taken too (one
    /// named so), the next number that is not: stremio-core would put the
    /// new one in the other's place.
    fn generate_id(&self, name: &str) -> String {
        let id = name.to_lowercase().replace(' ', "_");
        if !self.presets.contains_key(&id) {
            return id;
        }
        (self.presets.len()..)
            .map(|n| format!("{id}_{n}"))
            .find(|held| !self.presets.contains_key(held))
            .unwrap_or(id)
    }

    /// `create_preset`: not made without a name.
    pub fn create(&mut self, name: String, include: Vec<String>, exclude: Vec<String>) -> bool {
        if name.trim().is_empty() {
            return false;
        }
        let id = self.generate_id(&name);
        self.presets.insert(
            id,
            Preset {
                name,
                include,
                exclude,
                selected: false,
            },
        );
        true
    }

    /// `delete_preset`.
    pub fn delete(&mut self, id: &str) -> bool {
        self.presets.remove(id).is_some()
    }

    /// `select_preset`: that one turned over, every other one off.
    pub fn select(&mut self, id: &str) -> bool {
        if !self.presets.contains_key(id) {
            return false;
        }
        for (held, preset) in self.presets.iter_mut() {
            if held == id {
                preset.selected = !preset.selected;
            } else {
                preset.selected = false;
            }
        }
        true
    }

    /// `update_from_api`: the account's presets, the one on here kept on.
    /// What the account says is on is not read: which one is on is this
    /// device's (see [`Preset::as_json`]); an account written before that
    /// may still say one is.
    pub fn update_from_api(&mut self, presets: HashMap<String, Preset>) {
        let selected = self.active().map(|(id, _)| id.clone());
        self.presets = presets;
        for preset in self.presets.values_mut() {
            preset.selected = false;
        }
        if let Some(id) = selected
            && let Some(preset) = self.presets.get_mut(&id)
        {
            preset.selected = true;
        }
    }

    /// `get_active_preset`: the one on. Where the account marked more than
    /// one, the first by id (stremio-core takes whichever its map gives).
    pub fn active(&self) -> Option<(&String, &Preset)> {
        self.presets
            .iter()
            .filter(|(_, preset)| preset.selected)
            .min_by(|a, b| a.0.cmp(b.0))
    }

    /// The presets as the settings list them: by id.
    pub fn listed(&self) -> Vec<(&String, &Preset)> {
        let mut listed: Vec<(&String, &Preset)> = self.presets.iter().collect();
        listed.sort_by(|a, b| a.0.cmp(b.0));
        listed
    }
}

/// `get_searchable_content`: the file name, the binge group, the
/// description and the name, lower-cased; nothing when none is there.
fn searchable(stream: &Stream) -> Option<String> {
    let hint = |name: &str| stream.behavior_hints.get(name).and_then(Value::as_str);
    let mut content = String::new();
    if let Some(filename) = hint("filename") {
        content.push_str(filename);
        content.push(' ');
    }
    if let Some(binge) = hint("bingeGroup") {
        content.push_str(binge);
        content.push(' ');
    }
    // `description`, which an addon may still send as `title`.
    if let Some(description) = stream.description.as_ref().or(stream.title.as_ref()) {
        content.push_str(description);
        content.push(' ');
    }
    if let Some(name) = &stream.name {
        content.push_str(name);
    }
    (!content.is_empty()).then(|| content.to_lowercase())
}

/// `matches_preset`.
fn matches(stream: &Stream, preset: &Preset) -> bool {
    let Some(content) = searchable(stream) else {
        return preset.include.is_empty() && preset.exclude.is_empty();
    };
    if preset
        .exclude
        .iter()
        .any(|word| content.contains(&word.to_lowercase()))
    {
        return false;
    }
    preset.include.is_empty()
        || preset
            .include
            .iter()
            .any(|word| content.contains(&word.to_lowercase()))
}

/// `compare_by_preset`: by the first include word each has, one with none
/// after one with any.
fn compare(a: &Stream, b: &Stream, preset: &Preset) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (searchable(a), searchable(b)) {
        (Some(a), Some(b)) => {
            let place = |content: &str| {
                preset
                    .include
                    .iter()
                    .position(|word| content.contains(&word.to_lowercase()))
            };
            match (place(&a), place(&b)) {
                (Some(a), Some(b)) => a.cmp(&b),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// `filter_streams_by_preset` then `sort_streams_by_preset`, on one addon's
/// streams: nothing when no preset is on.
pub fn apply_preset(streams: &mut Vec<Stream>, presets: &Presets) {
    let Some((_, preset)) = presets.active() else {
        return;
    };
    streams.retain(|stream| matches(stream, preset));
    streams.sort_by(|a, b| compare(a, b, preset));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog(kind: &str, id: &str, supported: &[&str], required: &[&str]) -> AddonCatalog {
        AddonCatalog {
            kind: kind.into(),
            id: id.into(),
            name: Some(id.into()),
            extra_supported: supported.iter().map(|s| s.to_string()).collect(),
            extra_required: required.iter().map(|s| s.to_string()).collect(),
            extra_options: Vec::new(),
        }
    }

    fn addon(url: &str, resources: &[&str], catalogs: Vec<AddonCatalog>) -> Addon {
        Addon {
            transport_url: url.into(),
            base_url: url.into(),
            id: url.into(),
            name: url.into(),
            version: None,
            description: None,
            logo: None,
            resources: resources.iter().map(|s| s.to_string()).collect(),
            types: Vec::new(),
            id_prefixes: Vec::new(),
            catalogs,
            resource_types: Vec::new(),
            resource_id_prefixes: Vec::new(),
        }
    }

    fn addons() -> Vec<Addon> {
        vec![
            addon(
                "https://a/manifest.json",
                &["catalog", "meta", "stream"],
                vec![
                    catalog("movie", "top", &["genre", "search"], &[]),
                    catalog("series", "top", &["genre"], &[]),
                    catalog("movie", "byGenre", &["genre"], &["genre"]),
                    catalog("series", "last", &["lastVideosIds"], &[]),
                ],
            ),
            addon(
                "https://b/manifest.json",
                &["catalog", "stream"],
                vec![
                    catalog("other", "rd", &[], &[]),
                    catalog("movie", "find", &["search"], &["search"]),
                ],
            ),
        ]
    }

    fn bucket() -> Bucket {
        let mut bucket = Bucket::new(Some("u".into()));
        let found = collect_new(&bucket, &addons());
        bucket.add_new(found);
        bucket
    }

    fn names(bucket: &Bucket, group: Group) -> Vec<String> {
        bucket
            .ordered(group)
            .into_iter()
            .map(|(key, entry)| {
                format!(
                    "{}{}",
                    key.id.clone().unwrap_or_else(|| key.transport_url.clone()),
                    if entry.hidden { "-" } else { "" }
                )
            })
            .collect()
    }

    #[test]
    fn the_groups_are_stremio_core_s() {
        let bucket = bucket();
        // No required extra, no last videos; every type.
        assert_eq!(names(&bucket, Group::Board), ["top", "top", "rd"]);
        // Searchable, and needing nothing but the search.
        assert_eq!(names(&bucket, Group::Search), ["top", "find"]);
        assert_eq!(
            names(&bucket, Group::Streams),
            ["https://a/manifest.json", "https://b/manifest.json"]
        );
    }

    #[test]
    fn weights_round_trip_by_identity() {
        let mut bucket = bucket();
        let rd = Key::parse("Board|https://b/manifest.json|other|rd").unwrap();
        assert!(bucket.move_to(&rd, 0));
        assert!(bucket.set_visible(&rd, false));
        assert!(bucket.set_title(&rd, Some("Debrid".into())));
        let weights = bucket.to_weights();
        assert_eq!(
            weights.as_json()["board"],
            json!([[-3, "Debrid"], 1, 2]),
            "an entry keeps the id of where it first stood"
        );
        // A fresh bucket reads the account's weights back to the same order.
        let mut again = Bucket::new(Some("u".into()));
        let found = collect_new(&again, &addons());
        again.add_new(found);
        again.apply_weights(&Weights::parse(&weights.as_json()).unwrap());
        assert_eq!(names(&again, Group::Board), ["rd-", "top", "top"]);
        assert_eq!(again.get(&rd).unwrap().title.as_deref(), Some("Debrid"));
    }

    #[test]
    fn a_move_past_the_end_is_the_end() {
        let mut bucket = bucket();
        let top = Key::parse("Board|https://a/manifest.json|movie|top").unwrap();
        assert!(bucket.move_to(&top, 99));
        assert_eq!(bucket.get(&top).unwrap().position, 2);
    }

    #[test]
    fn keys_read_back() {
        for text in [
            "Board|https://a/manifest.json|movie|top",
            "Streams|https://a/manifest.json",
        ] {
            assert_eq!(Key::parse(text).unwrap().to_string(), text);
        }
        assert!(Key::parse("Nothing|https://a").is_none());
    }

    #[test]
    fn an_uninstalled_addon_leaves_and_the_rest_close_up() {
        let mut bucket = bucket();
        let rest: Vec<Addon> = addons().into_iter().take(1).collect();
        bucket.remove_unavailable(&rest);
        assert_eq!(names(&bucket, Group::Board), ["top", "top"]);
        assert_eq!(names(&bucket, Group::Streams), ["https://a/manifest.json"]);
    }

    fn stream(name: &str, description: &str) -> Stream {
        Stream {
            name: Some(name.into()),
            description: Some(description.into()),
            ..Stream::default()
        }
    }

    #[test]
    fn a_preset_filters_then_sorts_by_its_first_word() {
        let mut presets = Presets::new(None);
        assert!(presets.create("Best".into(), vec!["2160p".into(), "1080p".into()], vec!["cam".into()]));
        assert!(presets.select("best"));
        let mut streams = vec![
            stream("A", "Film 1080p"),
            stream("B", "Film 720p"),
            stream("C", "Film 2160p CAM"),
            stream("D", "Film 2160p"),
        ];
        apply_preset(&mut streams, &presets);
        let left: Vec<_> = streams.iter().map(|s| s.name.clone().unwrap()).collect();
        assert_eq!(left, ["D", "A"]);
    }

    #[test]
    fn selecting_turns_over_and_ids_do_not_clash() {
        let mut presets = Presets::new(None);
        assert!(!presets.create("  ".into(), vec![], vec![]));
        assert!(presets.create("My Set".into(), vec!["4k".into()], vec![]));
        assert!(presets.create("My Set".into(), vec!["1080p".into()], vec![]));
        let ids: Vec<_> = presets.listed().into_iter().map(|(id, _)| id.clone()).collect();
        assert_eq!(ids, ["my_set", "my_set_1"]);
        assert!(presets.select("my_set"));
        assert!(presets.active().is_some());
        assert!(presets.select("my_set"));
        assert!(presets.active().is_none());
    }
}
