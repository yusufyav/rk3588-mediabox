//! Suggestions while typing, as every Stremio client makes them
//! (`media/stremio/local_search.py`).
//!
//! No addon is asked while a query is typed. Cinemeta's `feed.json` is
//! fetched, indexed with the `localsearch` crate's arithmetic, and each
//! keystroke is answered from it, five at a time:
//!
//! - names are tokenised by replacing `:` and `,` with spaces, removing `-`,
//!   splitting on whitespace and lower-casing;
//! - a query token relates to every indexed token it prefixes and every
//!   token within one edit;
//! - each related token scores
//!   `(1 + tf-idf) * distance boost * prefix boost * document boost`;
//!   scores add up, the best are kept, and anything at or below 48% of the
//!   best is dropped.

use crate::error::MediaError;
use crate::http;
use crate::log;
use crate::py;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const LOGGER: &str = "media.stremio.local_search";

pub const FEED_URL: &str = "https://cinemeta-catalogs.strem.io/feed.json";
/// The feed is several megabytes; the shared ceiling is lower on purpose and
/// this is the one caller that needs more.
pub const FEED_MAX_BYTES: usize = 32 * 1024 * 1024;
/// How long a fetched feed is used before it is fetched again.
pub const FEED_MAX_AGE_SECONDS: f64 = 24.0 * 3600.0;
pub const FEED_TIMEOUT_SECONDS: f64 = 20.0;
/// stremio-web's search bar asks for this many.
pub const MAX_RESULTS: usize = 5;

const MAX_EDIT_DISTANCE: usize = 1;
const MAX_EDIT_DISTANCE_BOOST: f64 = 2.0;
const MAX_PREFIX_BOOST: f64 = 1.5;
const SCORE_THRESHOLD: f64 = 0.48;
const IMDB_RATING_WEIGHT: f64 = 0.5;
const POPULARITY_WEIGHT: f64 = 0.5;

/// The `localsearch` crate's `DefaultTokenizer`.
pub fn tokenize(text: &str) -> Vec<String> {
    text.replace([':', ','], " ")
        .replace('-', "")
        .to_lowercase()
        .split(py::is_space)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Searchable {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub poster: Option<String>,
    pub imdb_rating: Option<f64>,
    pub popularity: Option<f64>,
    pub release_info: Option<String>,
}

impl Searchable {
    pub fn as_json(&self) -> Value {
        serde_json::json!({
            "id": self.id,
            "type": self.kind,
            "name": self.name,
            "poster": self.poster,
            "imdbRating": self.imdb_rating.map(py::format_g),
            "releaseInfo": self.release_info,
        })
    }
}

fn number(value: Option<&Value>) -> Option<f64> {
    value.and_then(py::float_of).filter(|n| n.is_finite())
}

fn python_text(value: &Value) -> String {
    py::py_str(value)
}

/// The feed's entries, less the ones without a name.
pub fn parse_feed(payload: &Value) -> Result<Vec<Searchable>, MediaError> {
    let Value::Array(entries) = payload else {
        return Err(MediaError::upstream("the search feed is not a list"));
    };
    let mut found = Vec::new();
    for entry in entries {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        let (Some(Value::String(id)), Some(Value::String(name)), Some(Value::String(kind))) =
            (entry.get("id"), entry.get("name"), entry.get("type"))
        else {
            continue;
        };
        if py::strip(name).is_empty() {
            continue;
        }
        let release = entry
            .get("releaseInfo")
            .filter(|r| !r.is_null() && r.as_str() != Some(""));
        found.push(Searchable {
            id: id.clone(),
            name: name.clone(),
            kind: kind.clone(),
            poster: entry
                .get("poster")
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
                .map(str::to_string),
            imdb_rating: number(entry.get("imdbRating")),
            popularity: number(entry.get("popularity")),
            release_info: release.map(python_text),
        });
    }
    Ok(found)
}

/// 0 or 1 when `b` is that many edits from `a`, otherwise nothing.
fn within_one_edit(a: &[char], b: &[char]) -> Option<usize> {
    if a == b {
        return Some(0);
    }
    let (la, lb) = (a.len(), b.len());
    if la.abs_diff(lb) > 1 {
        return None;
    }
    if la == lb {
        // A transposition is two edits under Levenshtein.
        let diffs = (0..la).filter(|&i| a[i] != b[i]).count();
        return (diffs == 1).then_some(1);
    }
    let (short, long) = if la < lb { (a, b) } else { (b, a) };
    let mut i = 0;
    while i < short.len() && short[i] == long[i] {
        i += 1;
    }
    (short[i..] == long[i + 1..]).then_some(1)
}

#[derive(Debug)]
pub struct Index {
    pub records: Vec<Searchable>,
    boosts: Vec<f64>,
    token_counts: Vec<usize>,
    /// token -> (document, occurrences), documents in first-seen order.
    postings: std::collections::HashMap<String, Vec<(usize, usize)>>,
    tokens: Vec<String>,
    by_length: std::collections::HashMap<usize, Vec<String>>,
}

impl Index {
    pub fn new(records: Vec<Searchable>) -> Self {
        let best_rating = records
            .iter()
            .map(|r| r.imdb_rating.unwrap_or(0.0))
            .fold(0.0, f64::max);
        let most_popular = records
            .iter()
            .map(|r| r.popularity.unwrap_or(0.0))
            .fold(0.0, f64::max);
        let mut boosts = Vec::with_capacity(records.len());
        let mut token_counts = Vec::with_capacity(records.len());
        let mut postings: std::collections::HashMap<String, Vec<(usize, usize)>> =
            std::collections::HashMap::new();
        for (doc_id, record) in records.iter().enumerate() {
            let rating_boost = match record.imdb_rating {
                Some(rating) if best_rating > 0.0 => {
                    (rating / best_rating * IMDB_RATING_WEIGHT).exp()
                }
                _ => 1.0,
            };
            let popularity_boost = record.popularity.map_or(1.0, |popularity| {
                (popularity / most_popular.max(1.0) * POPULARITY_WEIGHT).exp()
            });
            boosts.push(rating_boost * popularity_boost);
            let tokens = tokenize(&record.name);
            token_counts.push(tokens.len().max(1));
            for token in tokens {
                let counts = postings.entry(token).or_default();
                // Documents are indexed in order, so this one is the last.
                match counts.last_mut() {
                    Some((doc, count)) if *doc == doc_id => *count += 1,
                    _ => counts.push((doc_id, 1)),
                }
            }
        }
        let mut tokens: Vec<String> = postings.keys().cloned().collect();
        tokens.sort();
        let mut by_length: std::collections::HashMap<usize, Vec<String>> =
            std::collections::HashMap::new();
        for token in &tokens {
            by_length
                .entry(token.chars().count())
                .or_default()
                .push(token.clone());
        }
        Self {
            records,
            boosts,
            token_counts,
            postings,
            tokens,
            by_length,
        }
    }

    /// Related tokens in the order the reference visits them: by edit
    /// distance (shorter, equal, longer), then by prefix.
    fn related(&self, query_token: &str) -> Vec<(String, Option<usize>, Option<f64>)> {
        let mut related: Vec<(String, Option<usize>, Option<f64>)> = Vec::new();
        let mut slot: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        let query: Vec<char> = query_token.chars().collect();
        let length = query.len();
        for size in [length.wrapping_sub(1), length, length + 1] {
            for token in self.by_length.get(&size).into_iter().flatten() {
                let chars: Vec<char> = token.chars().collect();
                if let Some(distance) = within_one_edit(&query, &chars)
                    && distance <= MAX_EDIT_DISTANCE
                {
                    slot.insert(token.clone(), related.len());
                    related.push((token.clone(), Some(distance), None));
                }
            }
        }
        let start = self
            .tokens
            .partition_point(|token| token.as_str() < query_token);
        for token in &self.tokens[start..] {
            if !token.starts_with(query_token) {
                break;
            }
            let ratio = length as f64 / token.chars().count() as f64;
            match slot.get(token) {
                Some(&at) => related[at].2 = Some(ratio),
                None => related.push((token.clone(), None, Some(ratio))),
            }
        }
        related
    }

    pub fn search(&self, query: &str, max_results: usize) -> Vec<Searchable> {
        let mut scores: Vec<(usize, f64)> = Vec::new();
        let mut slot: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
        let documents = self.records.len() as f64;
        for query_token in tokenize(query) {
            for (token, distance, prefix_ratio) in self.related(&query_token) {
                let distance_boost = distance.map_or(1.0, |d| {
                    (MAX_EDIT_DISTANCE - d) as f64 * MAX_EDIT_DISTANCE_BOOST + 1.0
                });
                let prefix_boost = prefix_ratio.map_or(1.0, |r| r * MAX_PREFIX_BOOST + 1.0);
                let pairs = &self.postings[&token];
                let idf = (documents / pairs.len() as f64).log10();
                for &(doc_id, occurrences) in pairs {
                    let tf_idf = occurrences as f64 / self.token_counts[doc_id] as f64 * idf;
                    let score =
                        (1.0 + tf_idf) * distance_boost * prefix_boost * self.boosts[doc_id];
                    match slot.get(&doc_id) {
                        Some(&at) => scores[at].1 += score,
                        None => {
                            slot.insert(doc_id, scores.len());
                            scores.push((doc_id, score));
                        }
                    }
                }
            }
        }
        // Stable, highest first: equal scores keep the order they were met.
        scores.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scores.truncate(max_results);
        let Some(&(_, best)) = scores.first() else {
            return Vec::new();
        };
        let floor = best * SCORE_THRESHOLD;
        scores
            .into_iter()
            .filter(|(_, score)| *score > floor)
            .map(|(doc_id, _)| self.records[doc_id].clone())
            .collect()
    }
}

pub type Fetch = Arc<dyn Fn() -> Result<Value, MediaError> + Send + Sync>;
pub type WallClock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// The feed fetched from Cinemeta.
pub fn fetch_feed() -> Result<Value, MediaError> {
    let response = http::request(
        FEED_URL,
        &http::Request {
            max_bytes: FEED_MAX_BYTES,
            timeout_seconds: FEED_TIMEOUT_SECONDS,
            // Cinemeta: a public server, held to the public rules.
            access: http::Access::Public(crate::security::SourcePolicy::default()),
            ..http::Request::default()
        },
    )?;
    // A 2xx answer only: an ended redirect is not the feed.
    if !(200..300).contains(&response.status) {
        return Err(MediaError::upstream(format!(
            "{FEED_URL} returned HTTP {}",
            response.status
        )));
    }
    response.json()
}

fn wall_clock() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

#[derive(Default)]
struct State {
    index: Option<Arc<Index>>,
    fetched_at: Option<f64>,
    loading: bool,
    read_cache: bool,
}

/// The index, fetched once and kept, refreshed in the background. A
/// suggestion never waits for the network: until the feed has arrived the
/// answer is no suggestions.
#[derive(Clone)]
pub struct LocalSearch {
    cache_path: Option<String>,
    fetch: Fetch,
    clock: WallClock,
    state: Arc<Mutex<State>>,
}

impl LocalSearch {
    pub fn new(cache_path: Option<String>) -> Self {
        Self::with(cache_path, Arc::new(fetch_feed), Arc::new(wall_clock))
    }

    pub fn with(cache_path: Option<String>, fetch: Fetch, clock: WallClock) -> Self {
        Self {
            cache_path,
            fetch,
            clock,
            state: Arc::default(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn suggest(&self, query: &str, max_results: usize) -> Vec<Searchable> {
        self.ensure_fresh();
        let index = self.lock().index.clone();
        match index {
            Some(index) if !py::strip(query).is_empty() => index.search(query, max_results),
            _ => Vec::new(),
        }
    }

    fn ensure_fresh(&self) {
        {
            let mut state = self.lock();
            if !state.read_cache {
                state.read_cache = true;
                self.load_cache(&mut state);
            }
            let stale = state
                .fetched_at
                .is_none_or(|at| (self.clock)() - at >= FEED_MAX_AGE_SECONDS);
            if !stale || state.loading {
                return;
            }
            state.loading = true;
        }
        let worker = self.clone();
        // The refresh deliberately outlives the requesting keystroke,
        // but never the worker. Shutdown cancels and drains this task.
        let spawned = crate::cancel::Cancel::current().root().spawn(
            std::thread::Builder::new().name("local-search-feed".into()),
            move || worker.refresh(),
        );
        if spawned.is_err() {
            self.lock().loading = false;
        }
    }

    fn load_cache(&self, state: &mut State) {
        let Some(path) = &self.cache_path else {
            return;
        };
        let raw = match std::fs::read(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                log::info(
                    LOGGER,
                    &format!("The cached search feed is unusable: {error}"),
                );
                return;
            }
        };
        let payload: Value = match serde_json::from_slice(&raw) {
            Ok(payload) => payload,
            Err(error) => {
                log::info(
                    LOGGER,
                    &format!("The cached search feed is unusable: {error}"),
                );
                return;
            }
        };
        let fetched_at = match std::fs::metadata(path).and_then(|m| m.modified()) {
            Ok(modified) => modified
                .duration_since(UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64()),
            Err(error) => {
                log::info(
                    LOGGER,
                    &format!("The cached search feed is unusable: {error}"),
                );
                return;
            }
        };
        match parse_feed(&payload) {
            Ok(records) => {
                state.index = Some(Arc::new(Index::new(records)));
                state.fetched_at = Some(fetched_at);
            }
            Err(error) => log::info(
                LOGGER,
                &format!("The cached search feed is unusable: {}", error.message),
            ),
        }
    }

    fn refresh(&self) {
        let began = Instant::now();
        let fetched = (self.fetch)().and_then(|payload| {
            let records = parse_feed(&payload)?;
            Ok((payload, Index::new(records)))
        });
        let (payload, index) = match fetched {
            Ok(found) => found,
            Err(error) => {
                log::info(
                    LOGGER,
                    &format!("The search feed could not be fetched: {}", error.message),
                );
                self.lock().loading = false;
                return;
            }
        };
        if crate::cancel::Cancel::current().stopped() {
            self.lock().loading = false;
            return;
        }
        let titles = index.records.len();
        {
            let mut state = self.lock();
            state.index = Some(Arc::new(index));
            state.fetched_at = Some((self.clock)());
            state.loading = false;
        }
        log::info(
            LOGGER,
            &format!(
                "Search feed: {titles} titles indexed in {:.0} ms",
                began.elapsed().as_secs_f64() * 1000.0
            ),
        );
        if !crate::cancel::Cancel::current().stopped() {
            self.write_cache(&payload);
        }
    }

    fn write_cache(&self, payload: &Value) {
        let Some(path) = &self.cache_path else {
            return;
        };
        let partial = format!("{path}.partial");
        let written = std::fs::write(&partial, py::json_dumps_compact_ascii(payload))
            .and_then(|()| std::fs::rename(&partial, path));
        if let Err(error) = written {
            log::info(
                LOGGER,
                &format!("The search feed could not be cached: {error}"),
            );
        }
    }
}

#[cfg(test)]
mod lifetime_tests {
    use super::*;
    use crate::cancel::Cancel;
    use std::time::Duration;

    #[test]
    fn refresh_is_cancelled_and_drained_by_its_worker_root() {
        let root = Cancel::default();
        let (entered, ready) = std::sync::mpsc::channel();
        let fetch: Fetch = Arc::new(move || {
            entered.send(()).unwrap();
            let cancel = Cancel::current();
            let began = Instant::now();
            while !cancel.stopped() && began.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(cancel.stopped());
            Ok(serde_json::json!([
                {"id": "tt1", "name": "Test", "type": "movie"}
            ]))
        });
        let search = LocalSearch::with(None, fetch, Arc::new(wall_clock));
        root.child()
            .scope(|| assert!(search.suggest("Test", 5).is_empty()));
        ready.recv_timeout(Duration::from_secs(1)).unwrap();
        root.stop();
        root.wait_for_tasks();
        let state = search.lock();
        assert!(!state.loading);
        assert!(state.index.is_none(), "cancelled refresh must not publish");
    }
}
