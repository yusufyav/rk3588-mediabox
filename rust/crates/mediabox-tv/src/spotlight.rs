//! "Günün Seçimi", the board's spotlight, by stremio-core's rules
//! (`models/common/board.rs`) on the board's plan (`state::plan_catalogues`:
//! every catalogue, whether it has answered or not): which catalogues it
//! takes its titles from, which titles, and which of those catalogues' rows
//! it stands in for.

use crate::prefs::{CatalogKey, SPOTLIGHT_MAX, Spotlight};
use crate::state::{More, Shelf};

/// `SPOTLIGHT_ITEMS_COUNT`: the most titles it shows.
pub const ITEMS: usize = 6;

/// `SPOTLIGHT_DEFAULT_TYPES`.
const DEFAULT_TYPES: [&str; 2] = ["movie", "series"];

/// The catalogue a shelf is, when it is one.
pub fn key(shelf: &Shelf) -> Option<CatalogKey> {
    match &shelf.more {
        Some(More::Catalogue { addon_id, kind, id }) => {
            Some(CatalogKey { addon: addon_id.clone(), kind: kind.clone(), id: id.clone() })
        }
        _ => None,
    }
}

/// `default_spotlight_requests`: the board's first film catalogue and its
/// first series one; failing both, its first catalogue.
pub fn defaults(shelves: &[Shelf]) -> Vec<usize> {
    let catalogues: Vec<(usize, CatalogKey)> =
        shelves.iter().enumerate().filter_map(|(at, shelf)| key(shelf).map(|key| (at, key))).collect();
    let found: Vec<usize> = DEFAULT_TYPES
        .iter()
        .filter_map(|kind| catalogues.iter().find(|(_, key)| key.kind == *kind).map(|(at, _)| *at))
        .collect();
    if found.is_empty() { catalogues.first().map(|(at, _)| *at).into_iter().collect() } else { found }
}

/// `spotlight_requests_from_plan`: the chosen catalogues that are on the
/// board, at most three, in the order chosen; none of them, the defaults.
pub fn picks(shelves: &[Shelf], spotlight: &Spotlight) -> Vec<usize> {
    let mut chosen: Vec<usize> = Vec::new();
    for wanted in &spotlight.catalogs {
        if let Some(at) = find(shelves, wanted)
            && !chosen.contains(&at)
        {
            chosen.push(at);
        }
    }
    chosen.truncate(SPOTLIGHT_MAX);
    if chosen.is_empty() { defaults(shelves) } else { chosen }
}

/// The catalogue a kept choice names. The plan names each by its
/// installation (`id#mark`, `state::plan_catalogues`), and a choice made of
/// it is that, found only where that installation is still on the plan
/// (stremio-core keeps a choice only where the plan has the same request).
/// A choice kept by the id alone, before installations were told apart,
/// names the catalogue only where one installation of the addon has it:
/// of two, which one it was is not known.
fn find(shelves: &[Shelf], wanted: &CatalogKey) -> Option<usize> {
    let keys: Vec<Option<CatalogKey>> = shelves.iter().map(key).collect();
    if let Some(at) = keys.iter().position(|held| held.as_ref() == Some(wanted)) {
        return Some(at);
    }
    if wanted.addon.contains('#') {
        return None;
    }
    let alike: Vec<usize> = keys
        .iter()
        .enumerate()
        .filter(|(_, held)| {
            held.as_ref().is_some_and(|held| {
                held.kind == wanted.kind
                    && held.id == wanted.id
                    && crate::state::addon_base(&held.addon) == wanted.addon
            })
        })
        .map(|(at, _)| at)
        .collect();
    match alike.as_slice() {
        [one] => Some(*one),
        _ => None,
    }
}

/// How a catalogue of the plan has answered in this load
/// (`CatalogPage::content`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Waiting,
    Ready,
    Failed,
}

/// `spotlight_items`: the titles of the chosen catalogues up to the first
/// that has not answered yet (`take_while(spotlight_page_answered)`: a slow
/// first one is not overtaken by the next), merged; (shelf, title) pairs.
/// `answers` is by place in `shelves`.
pub fn slides(shelves: &[Shelf], picks: &[usize], answers: &[Answer]) -> Vec<(usize, usize)> {
    let answer = |at: usize| answers.get(at).copied().unwrap_or(Answer::Waiting);
    let answered: Vec<usize> = picks.iter().copied().take_while(|at| answer(*at) != Answer::Waiting).collect();
    merge(shelves, &answered, answers)
}

/// `merge_spotlight_items`: a title in turn from each catalogue that
/// answered with titles (`Loadable::Ready`), only those with a backdrop,
/// none twice, six at most -- (shelf, title) pairs.
fn merge(shelves: &[Shelf], picks: &[usize], answers: &[Answer]) -> Vec<(usize, usize)> {
    let picks: Vec<usize> =
        picks.iter().copied().filter(|at| answers.get(*at) == Some(&Answer::Ready)).collect();
    let mut cursors = vec![0usize; picks.len()];
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    while out.len() < ITEMS {
        let mut turn = Vec::new();
        for (slot, shelf) in picks.iter().enumerate() {
            let items = &shelves[*shelf].items;
            while cursors[slot] < items.len() {
                let at = cursors[slot];
                cursors[slot] += 1;
                let item = &items[at];
                if item.background.as_deref().is_some_and(|url| !url.is_empty()) && seen.insert(item.id.clone()) {
                    turn.push((*shelf, at));
                    break;
                }
            }
        }
        if turn.is_empty() {
            break;
        }
        out.extend(turn);
    }
    out.truncate(ITEMS);
    out
}

/// `spotlight_hides_row`: with the spotlight's rows switched off, which
/// chosen catalogues' rows are not on the board -- one still loading, one
/// that answered with a title among those merged from every chosen one that
/// answered (not only those up to the first still loading); never one that
/// failed. Places in `shelves`.
pub fn hidden_rows(shelves: &[Shelf], picks: &[usize], answers: &[Answer], spotlight: &Spotlight) -> Vec<usize> {
    if !spotlight.enabled || spotlight.show_rows {
        return Vec::new();
    }
    let merged = merge(shelves, picks, answers);
    picks
        .iter()
        .copied()
        .filter(|at| match answers.get(*at).copied().unwrap_or(Answer::Waiting) {
            Answer::Waiting => true,
            Answer::Failed => false,
            Answer::Ready => merged.iter().any(|(shelf, _)| shelf == at),
        })
        .collect()
}

/// What "Günün Seçimi katalogları" says (`SpotlightSettings`): the one
/// catalogue's name, or how many (`SETTINGS_SPOTLIGHT_CATALOGS`); nothing
/// while the board has not come.
pub fn value(shelves: &[Shelf], picks: &[usize]) -> String {
    match picks {
        [one] => shelves[*one].title.clone(),
        _ if shelves.is_empty() => String::new(),
        many => format!("{} katalog", many.len()),
    }
}
