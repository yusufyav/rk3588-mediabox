//! The headless Stremio adapter (`media/stremio/adapter.py`).
//!
//! MediaBox's whole dependency on Stremio, and a data dependency only: an
//! HTTP API for accounts and addons, the addon protocol for content, and the
//! local streaming server for turning torrents into URLs. No page is opened
//! and no upstream script is run.

use super::addons::{AddonClient, addons_supporting, parse_manifest, parse_stream};
use super::api::{SessionStore, StoredSession, StremioApi};
use super::clock::{self, Moment};
use super::content::{self, Bucket, Group, Presets, Weights};
use super::library_state::{self, Record};
use super::local_search::{LocalSearch, MAX_RESULTS};
use super::models::{
    Addon, AddonCatalog, Meta, MetaPreview, ResolvedStream, SessionStatus, Stream, StreamKind,
    Subtitle,
};
use super::server::{StreamingServer, is_upstream};
use super::watched::{WatchedBitField, ordered_video_ids};
use crate::error::MediaError;
use crate::log;
use crate::py;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

const LOGGER: &str = "media.stremio.adapter";

/// The account's own library, as opposed to the appliance's manifest.
pub const STREMIO_LIBRARY_ADDON_ID: &str = "stremio.library";
/// stremio-core's `CATALOG_PREVIEW_SIZE`.
pub const CONTINUE_WATCHING_SIZE: usize = 100;

/// The longest a title's first reply waits for its addons.
pub const STREAM_FIRST_REPLY: f64 = 2.0;
/// The longest a reply waits for an addon a previous reply went out without.
pub const STREAM_DEADLINE: f64 = 6.0;
/// How long a title's source discovery is kept after its last ask: what its
/// addons answered, late or in time, is part of it until then.
pub const LATE_ANSWER_SECONDS: f64 = 120.0;
/// How long after a discovery began an addon still loading is reported as
/// timed out, so a discovery is complete in bounded time.
pub const STREAM_QUERY_BUDGET: f64 = 20.0;
/// Discoveries kept at once; the least recently asked goes first.
pub const STREAM_QUERIES_MAX: usize = 32;
/// How long a catalogue that just hung is left off the home screen.
pub const ADDON_PENALTY_SECONDS: f64 = 300.0;
/// How long the addon collection is reused before it is fetched again.
pub const ADDON_CACHE_SECONDS: f64 = 300.0;
/// How long the account's picture is kept.
pub const AVATAR_CACHE_SECONDS: f64 = 3600.0;
/// How long a subtitle addon whose answer cannot be a subtitle list is left
/// out of the subtitle search.
pub const SUBTITLE_ADDON_SUSPEND_SECONDS: f64 = 6.0 * 3600.0;
pub const HOME_ITEMS_PER_CATALOG: usize = 20;
pub const HOME_FAN_OUT: usize = 8;
pub const HOME_DEADLINE: f64 = 6.0;
pub const SEARCH_RESULTS_PER_CATALOG: usize = 20;
pub const META_CACHE_SECONDS: f64 = 600.0;
pub const META_CACHE_SIZE: usize = 64;
/// How long a catalogue page an addon answered is reused. The board asks a
/// catalogue's first page and keeps 20 titles of it; Discover opened after
/// the board asks the same page in full. Asked again from the network, it
/// waited out a stalled connection for 8-9 s while the page was already
/// here. Freshness: a catalogue older than this is asked again; the board
/// is re-read every time it opens, so a change shows within this long.
pub const CATALOG_CACHE_SECONDS: f64 = 300.0;
/// Pages kept at most; the oldest goes first.
pub const CATALOG_CACHE_SIZE: usize = 64;
pub const SEARCH_FAN_OUT: usize = 8;
pub const SEARCH_DEADLINE: f64 = 8.0;

/// The waits above, per adapter, so a test can shorten them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timings {
    pub stream_first_reply: f64,
    pub stream_deadline: f64,
    pub home_deadline: f64,
    pub search_deadline: f64,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            stream_first_reply: STREAM_FIRST_REPLY,
            stream_deadline: STREAM_DEADLINE,
            home_deadline: HOME_DEADLINE,
            search_deadline: SEARCH_DEADLINE,
        }
    }
}

/// The home surface's record of one catalogue that hung.
fn penalty_key(addon_id: &str, catalog_id: &str) -> String {
    format!("{addon_id}\n{catalog_id}")
}

/// A series episode id is `{seriesId}:{season}:{episode}`.
pub fn video_id_for(item_id: &str, season: i64, episode: i64) -> String {
    format!("{item_id}:{season}:{episode}")
}

/// A string, or nothing: numbers become strings, everything else is dropped.
fn text(value: Option<&Value>) -> Option<String> {
    match value {
        None | Some(Value::Null | Value::Object(_) | Value::Array(_) | Value::Bool(_)) => None,
        Some(value) => {
            let text = py::py_str(value);
            let stripped = py::strip(&text);
            (!stripped.is_empty()).then(|| stripped.to_string())
        }
    }
}

/// A position in milliseconds, or nothing; negative is "never written".
fn as_millis(value: Option<&Value>) -> Option<i64> {
    value.and_then(py::int_of).filter(|millis| *millis >= 0)
}

fn truthy(value: Option<&Value>) -> bool {
    value.is_some_and(py::truthy)
}

fn object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

/// stremio-core's `LibraryItem::is_in_continue_watching`, and `!is_live()`.
fn in_continue_watching(record: &Map<String, Value>, removed: bool, temp: bool) -> bool {
    let kind = record.get("type").and_then(Value::as_str);
    let live = object(record.get("behaviorHints")).and_then(|hints| hints.get("isLive"))
        == Some(&Value::Bool(true));
    if matches!(kind, Some("other" | "tv")) || live {
        return false;
    }
    let offset = object(record.get("state")).and_then(|state| as_millis(state.get("timeOffset")));
    (!removed || temp) && offset.unwrap_or(0) > 0
}

/// One library record in the catalogue preview shape, or nothing.
/// What an operation begun for one account returns once the account has
/// changed under it: its result belongs to no one now.
pub fn account_changed() -> MediaError {
    MediaError::new(
        "ACCOUNT_CHANGED",
        "the account changed while this was being fetched",
        409,
    )
}

pub fn library_preview(record: &Map<String, Value>) -> Option<Value> {
    let item_id = match record.get("_id") {
        Some(value) if py::truthy(value) => value,
        _ => record.get("id").filter(|value| py::truthy(value))?,
    };
    let name = record.get("name").filter(|value| py::truthy(value))?;
    let empty = Map::new();
    let state = object(record.get("state")).unwrap_or(&empty);
    let kind = match record.get("type") {
        Some(value) if py::truthy(value) => value.clone(),
        _ => json!("movie"),
    };
    let field = |key: &str| record.get(key).cloned().unwrap_or(Value::Null);
    Some(json!({
        "id": py::py_str(item_id),
        "type": kind,
        "name": py::py_str(name),
        "poster": field("poster"),
        "background": field("background"),
        "logo": field("logo"),
        "description": null,
        "releaseInfo": text(record.get("year")),
        "imdbRating": null,
        "genres": [],
        "addonId": STREMIO_LIBRARY_ADDON_ID,
        "state": {
            "timeOffset": as_millis(state.get("timeOffset")),
            "duration": as_millis(state.get("duration")),
            "lastWatched": text(state.get("lastWatched")),
            "timesWatched": as_millis(state.get("timesWatched")).unwrap_or(0),
            "added": text(record.get("_ctime")),
            "inLibrary": !truthy(record.get("removed")) && !truthy(record.get("temp")),
        },
    }))
}

/// How far a title has been watched, from its record and, for a series, the
/// episode list its watched bits index.
pub fn watch_state_of(record: Option<&Map<String, Value>>, meta: Option<&Meta>) -> Value {
    let empty = Map::new();
    let state = record
        .and_then(|record| object(record.get("state")))
        .unwrap_or(&empty);
    let removed = record.is_none_or(|record| truthy(record.get("removed")));
    let temp = record.is_some_and(|record| truthy(record.get("temp")));
    let watched = match meta.filter(|meta| !meta.videos.is_empty()) {
        Some(meta) => WatchedBitField::parse(
            state.get("watched").and_then(Value::as_str),
            ordered_video_ids(&meta.videos),
        )
        .watched_ids(),
        None => Vec::new(),
    };
    json!({
        "known": record.is_some(),
        "inLibrary": record.is_some() && !removed && !temp,
        "videoId": text(state.get("video_id")),
        "timeOffset": as_millis(state.get("timeOffset")),
        "duration": as_millis(state.get("duration")),
        "timesWatched": as_millis(state.get("timesWatched")).unwrap_or(0),
        "flaggedWatched": as_millis(state.get("flaggedWatched")).is_some_and(|n| n != 0),
        "lastWatched": text(state.get("lastWatched")),
        "watched": watched,
    })
}

/// The account surface the adapter uses (`StremioAPI`). A test hands in its
/// own; the defaults are an account with nothing in it.
pub trait Account: Send + Sync {
    fn session(&self) -> StoredSession {
        StoredSession::default()
    }
    fn login(
        &self,
        _email: Option<&Value>,
        _password: Option<&Value>,
    ) -> Result<StoredSession, MediaError> {
        Err(MediaError::upstream("login is not available"))
    }
    fn logout(&self) {}
    /// Whether the session outlives this process.
    fn session_saved(&self) -> bool {
        true
    }
    fn get_user(&self) -> Result<Option<Map<String, Value>>, MediaError> {
        Ok(None)
    }
    fn addon_collection(&self) -> Result<Vec<Map<String, Value>>, MediaError> {
        Ok(Vec::new())
    }
    fn library(&self) -> Result<Vec<Map<String, Value>>, MediaError> {
        Ok(Vec::new())
    }
    fn library_item(&self, _item_id: &str) -> Result<Option<Map<String, Value>>, MediaError> {
        Ok(None)
    }
    fn datastore_put(&self, _changes: Vec<Value>) -> Result<(), MediaError> {
        Ok(())
    }
    /// [`Self::library_item`] as the account `auth_key` names; an account
    /// with one session only (a test's) reads its own.
    fn library_item_as(
        &self,
        _auth_key: Option<&str>,
        item_id: &str,
    ) -> Result<Option<Map<String, Value>>, MediaError> {
        self.library_item(item_id)
    }
    /// [`Self::datastore_put`] to the account `auth_key` names.
    fn datastore_put_as(
        &self,
        _auth_key: Option<&str>,
        changes: Vec<Value>,
    ) -> Result<(), MediaError> {
        self.datastore_put(changes)
    }
    /// The `premiumPrefs` field `field` (`catalogWeights`, `streamPresets`)
    /// of the account `auth_key` names replaced with `value`.
    fn save_premium_prefs(
        &self,
        _auth_key: &str,
        _field: &str,
        _value: Value,
    ) -> Result<(), MediaError> {
        Err(MediaError::upstream("the account cannot be written"))
    }
    fn timeout_seconds(&self) -> f64 {
        15.0
    }
}

impl Account for StremioApi {
    fn session(&self) -> StoredSession {
        self.store.get()
    }
    fn login(
        &self,
        email: Option<&Value>,
        password: Option<&Value>,
    ) -> Result<StoredSession, MediaError> {
        StremioApi::login(self, email, password)
    }
    fn logout(&self) {
        StremioApi::logout(self);
    }
    fn session_saved(&self) -> bool {
        self.store.saved()
    }
    fn get_user(&self) -> Result<Option<Map<String, Value>>, MediaError> {
        StremioApi::get_user(self)
    }
    fn addon_collection(&self) -> Result<Vec<Map<String, Value>>, MediaError> {
        StremioApi::addon_collection(self)
    }
    fn library(&self) -> Result<Vec<Map<String, Value>>, MediaError> {
        StremioApi::library(self)
    }
    fn library_item(&self, item_id: &str) -> Result<Option<Map<String, Value>>, MediaError> {
        StremioApi::library_item(self, item_id)
    }
    fn datastore_put(&self, changes: Vec<Value>) -> Result<(), MediaError> {
        StremioApi::datastore_put(self, changes)
    }
    fn library_item_as(
        &self,
        auth_key: Option<&str>,
        item_id: &str,
    ) -> Result<Option<Map<String, Value>>, MediaError> {
        StremioApi::library_item_as(self, auth_key, item_id)
    }
    fn datastore_put_as(
        &self,
        auth_key: Option<&str>,
        changes: Vec<Value>,
    ) -> Result<(), MediaError> {
        StremioApi::datastore_put_as(self, auth_key, changes)
    }
    fn save_premium_prefs(
        &self,
        auth_key: &str,
        field: &str,
        value: Value,
    ) -> Result<(), MediaError> {
        StremioApi::save_premium_prefs(self, auth_key, field, value)
    }
    fn timeout_seconds(&self) -> f64 {
        self.timeout_seconds
    }
}

/// The addon protocol surface the adapter uses (`AddonClient`).
pub trait AddonSource: Send + Sync {
    fn catalog(
        &self,
        _addon: &Addon,
        _type_name: &str,
        _catalog_id: &str,
        _extra: &[(String, String)],
    ) -> Result<Vec<MetaPreview>, MediaError> {
        Ok(Vec::new())
    }
    fn meta(
        &self,
        _addon: &Addon,
        _type_name: &str,
        _item_id: &str,
    ) -> Result<Option<Meta>, MediaError> {
        Ok(None)
    }
    fn streams(
        &self,
        _addon: &Addon,
        _type_name: &str,
        _item_id: &str,
    ) -> Result<Vec<Stream>, MediaError> {
        Ok(Vec::new())
    }
    fn subtitles(
        &self,
        _addon: &Addon,
        _type_name: &str,
        _item_id: &str,
        _extra: &[(String, String)],
    ) -> Result<Vec<Subtitle>, MediaError> {
        Ok(Vec::new())
    }
}

impl AddonSource for AddonClient {
    fn catalog(
        &self,
        addon: &Addon,
        type_name: &str,
        catalog_id: &str,
        extra: &[(String, String)],
    ) -> Result<Vec<MetaPreview>, MediaError> {
        AddonClient::catalog(self, addon, type_name, catalog_id, extra)
    }
    fn meta(
        &self,
        addon: &Addon,
        type_name: &str,
        item_id: &str,
    ) -> Result<Option<Meta>, MediaError> {
        AddonClient::meta(self, addon, type_name, item_id)
    }
    fn streams(
        &self,
        addon: &Addon,
        type_name: &str,
        item_id: &str,
    ) -> Result<Vec<Stream>, MediaError> {
        AddonClient::streams(self, addon, type_name, item_id)
    }
    fn subtitles(
        &self,
        addon: &Addon,
        type_name: &str,
        item_id: &str,
        extra: &[(String, String)],
    ) -> Result<Vec<Subtitle>, MediaError> {
        AddonClient::subtitles(self, addon, type_name, item_id, extra)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CatalogRow {
    pub addon_id: String,
    pub addon_name: String,
    pub catalog_id: String,
    pub kind: String,
    pub name: String,
    /// The title the account gave the catalogue (its content settings,
    /// stremio-core-web's `catalog_title` of the board), drawn instead of
    /// its own name.
    pub title: Option<String>,
    pub items: Vec<MetaPreview>,
    /// Why this catalogue has nothing to show, when it failed.
    pub error: Option<String>,
}

impl CatalogRow {
    pub fn as_json(&self) -> Value {
        json!({
            "addonId": self.addon_id,
            "addonName": self.addon_name,
            "catalogId": self.catalog_id,
            "type": self.kind,
            "name": self.name,
            "title": self.title,
            "items": self.items.iter().map(MetaPreview::as_json).collect::<Vec<_>>(),
            "error": self.error,
        })
    }
}

/// A catalogue of the board, and the title the account gave it.
type BoardJob = (Addon, AddonCatalog, Option<String>);

/// (addon transport URL, type, item): one request in flight.
type AskKey = (String, String, String);
/// (query, type, item): one title's source discovery.
type QueryKey = (String, String, String);

/// One title's source discovery: the request each addon has in it, by
/// transport URL.
#[derive(Debug)]
struct StreamQuery {
    /// Unique per discovery opened (`State::next_query_id`).
    id: u64,
    asks: HashMap<String, Arc<StreamAsk>>,
    started: f64,
    touched: f64,
    /// A reply has gone out for it.
    replied: bool,
}

/// What one ask of a discovery answers.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamListing {
    /// Every addon's answer so far, in addon order.
    pub streams: Vec<Stream>,
    /// The ids of the addons still loading.
    pub loading: Vec<String>,
    /// `{id, name, state, count}` per addon; `state` is `loading`, `ok`,
    /// `error` or `timeout`.
    pub addons: Vec<Value>,
    /// No addon is loading: asking again changes nothing.
    pub complete: bool,
    /// Seconds since the discovery began.
    pub elapsed: f64,
}

#[derive(Debug, Default)]
struct AskState {
    done: bool,
    /// What the addon answered; `None` until then, and if it failed.
    streams: Option<Vec<Stream>>,
    finished_at: Option<f64>,
    /// A reply went out without this answer.
    outlived: bool,
}

/// One addon's request for one title's streams, which may outlive the reply
/// it was made for. Its state changes only under the adapter's lock.
#[derive(Debug)]
struct StreamAsk {
    key: AskKey,
    state: Mutex<AskState>,
}

impl StreamAsk {
    fn state(&self) -> MutexGuard<'_, AskState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[derive(Default)]
struct State {
    /// The account's picture, when it was read, and for which sign-in.
    avatar: Option<(Option<String>, f64, String)>,
    addons: Arc<Vec<Addon>>,
    addons_fetched_at: Option<f64>,
    /// The collection's reads, numbered as they begin, and the number of
    /// the one kept: a read that began before the one kept is not kept.
    addons_asked: u64,
    addons_kept: u64,
    /// Catalogues (addon, catalogue) that just hung on the home screen, and
    /// when.
    home_failures: HashMap<String, f64>,
    /// Requests in flight, shared by every discovery that wants them.
    stream_asks: HashMap<AskKey, Arc<StreamAsk>>,
    stream_queries: HashMap<QueryKey, StreamQuery>,
    meta_cache: HashMap<(String, String), (f64, Meta)>,
    /// Catalogue pages by addon transport URL (which carries the account's
    /// addon configuration), type, catalogue and extras: one account's or
    /// configuration's page is never another's.
    catalog_cache: HashMap<CatalogKey, (f64, Arc<Vec<MetaPreview>>)>,
    /// A catalogue page being fetched, shared by everyone who asks for it
    /// meanwhile: one request, one answer.
    catalog_inflight: HashMap<CatalogKey, Arc<CatalogFetch>>,
    /// Which account (sign-in) the cached and in-flight work belongs to.
    /// Bumped on every sign-in and sign-out: work begun under an older one
    /// may finish, but neither publishes nor caches anything.
    account_generation: u64,
    /// Sign-ins and sign-outs under way. While one is, the addon list is
    /// neither read from nor written to the cache: what a read gets is the
    /// account as it is at that moment, and nothing of it outlives the
    /// change (`end_account_change`).
    account_changing: u32,
    /// The id the next source discovery is given: a discovery that was
    /// evicted and opened again is a new one, and the old one's callers
    /// never write into it.
    next_query_id: u64,
    /// Subtitle addons left out: id -> (until, why).
    subtitle_suspended: HashMap<String, (f64, String)>,
    /// What each subtitle addon did on the last search, in order.
    subtitle_sources: Vec<Value>,
    /// The account's content settings and stream presets, as built for the
    /// addon collection that is kept.
    content: Option<ContentState>,
}

impl State {
    /// How many addons the account has, once its list has been read.
    fn addons_held(&self) -> Option<usize> {
        self.addons_fetched_at.map(|_| self.addons.len())
    }
}

/// The account's content settings and stream presets (stremio-core's
/// `Ctx::content_settings` and `Ctx::stream_presets`), built for one account
/// and one addon collection.
#[derive(Clone, Default)]
pub struct ContentState {
    generation: u64,
    addons: Arc<Vec<Addon>>,
    pub uid: Option<String>,
    /// `features.catalogWeights` (or a premium account): the content can be
    /// arranged, and is as the account arranged it.
    pub arranging: bool,
    /// `features.streamPresets` (or a premium account).
    pub presets_on: bool,
    pub bucket: Bucket,
    pub presets: Presets,
}

/// What the account's own record says that the content settings read.
struct AccountPrefs {
    uid: Option<String>,
    arranging: bool,
    presets_on: bool,
    /// `premiumPrefs.catalogWeights`, when the account has kept any.
    weights: Option<Weights>,
    /// `premiumPrefs.streamPresets`, when the account has kept any.
    presets: Option<HashMap<String, content::Preset>>,
}

impl AccountPrefs {
    /// `Profile::has_feature`: a premium account has every feature, any
    /// other the ones its `features` name.
    fn read(user: &Map<String, Value>, now: Moment) -> AccountPrefs {
        let premium = user
            .get("premiumExpire")
            .and_then(Value::as_str)
            .and_then(clock::parse_iso)
            .is_some_and(|until| until > now);
        let features = user.get("features").and_then(Value::as_object);
        let feature = |name: &str| {
            premium
                || features
                    .and_then(|features| features.get(name))
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
        };
        let prefs = user.get("premiumPrefs").and_then(Value::as_object);
        let field = |name: &str| {
            prefs
                .and_then(|prefs| prefs.get(name))
                .filter(|value| !value.is_null())
        };
        AccountPrefs {
            uid: text(user.get("_id")),
            arranging: feature("catalogWeights"),
            presets_on: feature("streamPresets"),
            weights: field("catalogWeights").and_then(Weights::parse),
            presets: field("streamPresets").and_then(content::parse_presets),
        }
    }
}

/// How a row names the installation its catalogue is asked of (stremio-core
/// asks each by its own `transport_url`; one addon may be installed from two
/// addresses): `id#mark`, the mark standing for the address. The same name
/// whatever else is installed and in whatever order, so a name handed out
/// before another installation came or went still names this one. The
/// address itself is not handed out: it may carry the addon's own key.
/// [`HeadlessStremio::addon_by_id_for`] reads it back.
fn addon_ref(addon: &Addon) -> String {
    format!("{}#{}", addon.id, address_mark(&addon.transport_url))
}

/// An address as [`addon_ref`] marks it: its FNV-1a hash, the same in every
/// run.
fn address_mark(address: &str) -> String {
    let hash = address.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{hash:016x}")
}

/// The content settings for `addons` (`update_content_settings` on the
/// account's coming in and on `ProfileChanged`; `update_stream_presets`
/// likewise). `previous` is what was built for this account before.
fn build_content(
    generation: u64,
    addons: Arc<Vec<Addon>>,
    previous: Option<ContentState>,
    prefs: Option<AccountPrefs>,
    chosen: Option<(String, String)>,
) -> ContentState {
    let Some(prefs) = prefs else {
        return ContentState {
            generation,
            addons,
            ..ContentState::default()
        };
    };
    let previous = previous.filter(|held| held.uid == prefs.uid);
    let bucket = if !prefs.arranging {
        Bucket::default()
    } else if let Some(mut weights) = prefs.weights {
        // The account's weights are read onto the collection afresh: each
        // entry is where the weights put it, a new one at its group's end.
        let mut bucket = Bucket::new(prefs.uid.clone());
        let found = content::collect_new(&bucket, &addons);
        bucket.add_new(found);
        weights.migrate_board(&addons);
        bucket.apply_weights(&weights);
        bucket
    } else {
        // None kept on the account: what was arranged here, less what is no
        // longer installed, and what is new at the end.
        let mut bucket = previous
            .as_ref()
            .map(|held| held.bucket.clone())
            .filter(|bucket| bucket.uid == prefs.uid)
            .unwrap_or_else(|| Bucket::new(prefs.uid.clone()));
        bucket.remove_unavailable(&addons);
        let found = content::collect_new(&bucket, &addons);
        bucket.add_new(found);
        bucket
    };
    let presets = if !prefs.presets_on {
        Presets::default()
    } else {
        let fresh = previous.is_none();
        let mut presets = previous
            .map(|held| held.presets)
            .unwrap_or_else(|| Presets::new(prefs.uid.clone()));
        if let Some(kept) = prefs.presets {
            presets.update_from_api(kept);
        }
        // The one this device had on, read back after a restart.
        if fresh
            && let Some((uid, id)) = chosen
            && prefs.uid.as_deref() == Some(uid.as_str())
            && let Some(preset) = presets.presets.get_mut(&id)
        {
            preset.selected = true;
        }
        presets
    };
    ContentState {
        generation,
        addons,
        uid: prefs.uid,
        arranging: prefs.arranging,
        presets_on: prefs.presets_on,
        bucket,
        presets,
    }
}

/// A change to the content settings (`UpdateContentPosition`,
/// `UpdateContentVisibility`, `UpdateContentTitle`).
pub enum ContentChange {
    Position(usize),
    Visible(bool),
    Title(Option<String>),
}

/// A change to the stream presets (`CreateStreamPreset`,
/// `DeleteStreamPreset`, `SelectStreamPreset`).
pub enum PresetChange {
    Create {
        name: String,
        include: Vec<String>,
        exclude: Vec<String>,
    },
    Delete(String),
    Select(String),
}

/// (addon transport URL, the page's request URL): what the addon is
/// actually asked, extras normalised as the request encodes them.
type CatalogKey = (String, String);

/// One catalogue page being fetched.
#[derive(Default)]
struct CatalogFetch {
    answer: Mutex<Option<Result<Arc<Vec<MetaPreview>>, MediaError>>>,
    ready: Condvar,
}

struct Shared {
    state: Mutex<State>,
    /// Told whenever one addon's stream request finishes.
    stream_answered: Condvar,
    status: Mutex<StatusRead>,
    /// Told whenever a read of the account's status finishes.
    status_read: Condvar,
}

/// An account as `account_mark` names it.
type Mark = (u64, Option<String>);

/// The account's status as last read, and the reads: numbered as they begin,
/// one at a time.
#[derive(Default)]
struct StatusRead {
    begun: u64,
    finished: u64,
    /// What the last read that succeeded found, for which account, and which
    /// read it was.
    known: Option<(Mark, u64, SessionStatus)>,
    /// What the last read was refused with, likewise.
    failed: Option<(Mark, u64, MediaError)>,
    /// The local streaming server's version as last read: no account's.
    server_version: Option<String>,
}

/// One read of the status under way. Finished when dropped, however the read
/// ends, so that no one waits for a read that is gone.
struct StatusTurn<'a> {
    shared: &'a Shared,
    turn: u64,
    found: Option<(Mark, Result<SessionStatus, MediaError>)>,
}

impl Drop for StatusTurn<'_> {
    fn drop(&mut self) {
        let mut read = self
            .shared
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        read.finished = self.turn;
        match self.found.take() {
            Some((mark, Ok(status))) => {
                read.server_version = status.streaming_server_version.clone();
                read.known = Some((mark, self.turn, status));
            }
            Some((mark, Err(error))) => read.failed = Some((mark, self.turn, error)),
            None => {}
        }
        drop(read);
        self.shared.status_read.notify_all();
    }
}

/// How long a caller waits for a read of the status before it is told what is
/// known: online the read takes 3 to 325 ms (measured on the Plus). Longer
/// while nothing is known of the account yet.
const STATUS_WAIT: Duration = Duration::from_millis(500);
const FIRST_STATUS_WAIT: Duration = Duration::from_secs(3);
/// How long one read may take in all: Stremio is asked twice and the local
/// server once, fifteen seconds each.
const STATUS_READ_SECONDS: f64 = 60.0;

pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// The request for one addon's streams: one still in flight for the same
/// addon (by its transport URL, which carries the account's own
/// configuration) and item, or a new one, recorded under the caller's lock.
/// True when it is new and has yet to be started (`start_ask`).
fn claim_ask(
    state: &mut State,
    addon: &Addon,
    type_name: &str,
    target: &str,
) -> (Arc<StreamAsk>, bool) {
    let key = (
        addon.transport_url.clone(),
        type_name.to_string(),
        target.to_string(),
    );
    if let Some(held) = state.stream_asks.get(&key)
        && !held.state().done
    {
        return (Arc::clone(held), false);
    }
    let ask = Arc::new(StreamAsk {
        key: key.clone(),
        state: Mutex::default(),
    });
    state.stream_asks.insert(key, Arc::clone(&ask));
    (ask, true)
}

fn monotonic() -> f64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_secs_f64()
        + 1000.0
}

/// What the adapter is built from (`HeadlessStremio.__init__`).
#[derive(Debug, Clone)]
pub struct StremioConfig {
    pub streaming_server_url: String,
    pub api_url: String,
    pub session_path: Option<String>,
    pub timeout_seconds: f64,
    /// What an addon may be (the public rules of the media source policy).
    pub source_policy: crate::security::SourcePolicy,
}

impl Default for StremioConfig {
    fn default() -> Self {
        Self {
            streaming_server_url: "http://127.0.0.1:11470".into(),
            api_url: super::api::DEFAULT_API_URL.into(),
            session_path: None,
            timeout_seconds: 15.0,
            source_policy: crate::security::SourcePolicy::default(),
        }
    }
}

/// `os.path.dirname`.
fn dirname(path: &str) -> &str {
    let head = &path[..path.rfind('/').map_or(0, |at| at + 1)];
    if !head.is_empty() && !head.bytes().all(|b| b == b'/') {
        head.trim_end_matches('/')
    } else {
        head
    }
}

/// See [`HeadlessStremio::content_listing`].
fn content_listing(held: &ContentState) -> Value {
    let mut items = Vec::new();
    for group in content::GROUPS {
        for (key, entry) in held.bucket.ordered(group) {
            let Some(addon) = held
                .addons
                .iter()
                .find(|addon| addon.transport_url == key.transport_url)
            else {
                continue;
            };
            let catalog = match (key.kind.as_deref(), key.id.as_deref()) {
                (Some(kind), Some(id)) => match addon
                    .catalogs
                    .iter()
                    .find(|catalog| catalog.id == id && catalog.kind == kind)
                {
                    Some(catalog) => Some(catalog),
                    None => continue,
                },
                _ => None,
            };
            items.push(json!({
                "key": key.to_string(),
                "group": group.name(),
                "addonId": addon.id,
                "addonName": addon.name,
                "logo": addon.logo,
                "catalogId": catalog.map(|catalog| catalog.id.clone()),
                "type": catalog.map(|catalog| catalog.kind.clone()),
                "name": catalog.and_then(|catalog| catalog.name.clone()),
                "title": entry.title,
                "position": entry.position,
                "hidden": entry.hidden,
            }));
        }
    }
    let mut presets: Vec<(&String, &content::Preset)> = held.presets.presets.iter().collect();
    presets.sort_by(|a, b| a.1.name.cmp(&b.1.name).then_with(|| a.0.cmp(b.0)));
    json!({
        // Whose settings these are: a change is asked of this account.
        "uid": held.uid,
        "arranging": held.arranging,
        "presetsOn": held.presets_on,
        "items": items,
        "presets": presets
            .into_iter()
            .map(|(id, preset)| json!({
                "id": id,
                "name": preset.name,
                "include": preset.include,
                "exclude": preset.exclude,
                "selected": preset.selected,
            }))
            .collect::<Vec<_>>(),
    })
}

pub struct HeadlessStremio {
    pub api: Arc<dyn Account>,
    pub addons_client: Arc<dyn AddonSource>,
    pub server: StreamingServer,
    pub local_search: LocalSearch,
    pub timings: Timings,
    clock: Clock,
    shared: Arc<Shared>,
    /// Where this device's own stream preset is kept: beside the session.
    preset_path: Option<String>,
    /// The stream last played of each title's video (`last_used`).
    last_used: super::last_used::LastUsed,
    /// Held by whoever builds or changes the content settings, from reading
    /// them to the account having been told: one change at a time, and none
    /// lost to a rebuild that read the account before it.
    content_writes: Arc<Mutex<()>>,
    /// Which state of the content settings an answer shows, rising with each
    /// one kept here (a change the account took, a fresh read of it). Moved
    /// and read with `content_writes` held.
    content_revision: Arc<std::sync::atomic::AtomicU64>,
    /// Which run of the worker the revisions are counted in.
    content_instance: String,
    /// One lock per stripe of (account, title): a read-modify-write of one
    /// record holds its stripe from the read to the write. Fixed in number,
    /// so the map of locks never grows.
    record_locks: Arc<[Mutex<()>; RECORD_LOCK_STRIPES]>,
}

/// A user id and its sign-in, as `playedKey` and the session carry them
/// (`account_token`).
fn account_token(uid: Option<&str>, epoch: &str) -> String {
    crate::digest::digest(&["account", uid.unwrap_or(""), epoch])
}

/// Stripes of the record locks.
pub const RECORD_LOCK_STRIPES: usize = 64;

impl HeadlessStremio {
    pub fn new(config: &StremioConfig) -> Self {
        Self::with_clock(config, Arc::new(monotonic))
    }

    pub fn with_clock(config: &StremioConfig, clock: Clock) -> Self {
        let mut api = StremioApi::new(
            &config.api_url,
            SessionStore::new(config.session_path.as_deref()),
        );
        api.timeout_seconds = config.timeout_seconds;
        let mut server = StreamingServer::new(&config.streaming_server_url);
        server.timeout_seconds = config.timeout_seconds;
        // The feed the search box suggests from, and this device's stream
        // preset, kept beside the session file.
        let beside = |name: &str| {
            config
                .session_path
                .as_deref()
                .filter(|path| !path.is_empty())
                .map(|path| {
                    let directory = dirname(path);
                    if directory.is_empty() {
                        name.to_string()
                    } else {
                        format!("{directory}/{name}")
                    }
                })
        };
        let feed = beside("search-feed.json");
        let preset_path = beside("stream-preset.json");
        let last_used = super::last_used::LastUsed::new(beside("stremio-streams.json"));
        // Bound to the account signed in now, before any column is keyed:
        // the first play of this sign-in does not start another
        // (`LastUsed::adopt`).
        last_used.adopt(api.session().user_id.as_deref());
        Self {
            api: Arc::new(api),
            addons_client: Arc::new(AddonClient {
                timeout_seconds: config.timeout_seconds,
                policy: config.source_policy.public_only(),
            }),
            server,
            local_search: LocalSearch::new(feed),
            timings: Timings::default(),
            clock,
            record_locks: Arc::new(std::array::from_fn(|_| Mutex::new(()))),
            preset_path,
            last_used,
            content_writes: Arc::new(Mutex::new(())),
            content_revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            // This run of the worker: revisions of two runs are not compared.
            content_instance: format!(
                "{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |since| since.as_nanos())
            ),
            shared: Arc::new(Shared {
                state: Mutex::default(),
                stream_answered: Condvar::new(),
                status: Mutex::default(),
                status_read: Condvar::new(),
            }),
        }
    }

    fn now(&self) -> f64 {
        (self.clock)()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Installs a collection as if it had just been fetched.
    pub fn set_addons(&self, addons: Vec<Addon>) {
        let now = self.now();
        let mut state = self.lock();
        state.addons = Arc::new(addons);
        state.addons_fetched_at = Some(now);
    }

    // ------------------------------------------------------------- session

    /// The account's status, read whole under one account: if the account
    /// changes while it is read, it is read again for the new one, and what
    /// was read of the one before is not answered.
    pub fn session_status(&self) -> Result<SessionStatus, MediaError> {
        for _ in 0..3 {
            match self.session_status_for(self.account_generation()) {
                Err(error) if error.code == "ACCOUNT_CHANGED" => continue,
                answer => return answer,
            }
        }
        Err(account_changed())
    }

    /// The account's status without waiting for the internet: read afresh
    /// behind the caller, who takes it if it comes within `STATUS_WAIT` and
    /// what is known otherwise, marked `pending`. While a read is already
    /// under way what is known is answered at once. `session_status` asks
    /// Stremio and waits; asked every few seconds by the television, it held
    /// the machine's own readings for as long as the internet was away.
    pub fn session_status_now(self: &Arc<Self>) -> Result<SessionStatus, MediaError> {
        let asked = std::time::Instant::now();
        let mut awaited = None;
        for _ in 0..3 {
            let mark = self.account_mark();
            let mut read = self.status_lock();
            let joined = awaited.is_none() && read.begun != read.finished;
            let turn = *awaited.get_or_insert_with(|| {
                if !joined {
                    self.begin_status_read(&mut read);
                }
                read.begun
            });
            let known = read.known.as_ref().is_some_and(|(of, ..)| *of == mark);
            if !(joined && known) {
                let wait = if known { STATUS_WAIT } else { FIRST_STATUS_WAIT };
                read = self
                    .shared
                    .status_read
                    .wait_timeout_while(read, wait.saturating_sub(asked.elapsed()), |read| {
                        read.finished < turn
                    })
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0;
            }
            let answer = match (&read.known, &read.failed) {
                (Some((of, found, status)), _) if *of == mark => Ok(SessionStatus {
                    pending: *found < turn,
                    ..status.clone()
                }),
                (_, Some((of, found, error))) if *of == mark && *found == turn => {
                    Err(error.clone())
                }
                _ => Ok(self.session_status_held(read.server_version.clone())),
            };
            drop(read);
            // The account may have changed while this waited: what was found
            // for the one before is not answered.
            if self.same_account_mark(&mark).is_ok() {
                return answer;
            }
        }
        Err(account_changed())
    }

    fn status_lock(&self) -> MutexGuard<'_, StatusRead> {
        self.shared
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The turn is the read's whether or not a thread could be had for it: one
    /// that could not is finished at once, having found nothing.
    fn begin_status_read(self: &Arc<Self>, read: &mut StatusRead) {
        let turn = read.begun + 1;
        let worker = Arc::clone(self);
        // Not the caller's to cancel: the worker's shutdown ends it, and its
        // own limit.
        let spawned = crate::cancel::Cancel::current()
            .root()
            .until(crate::body::wall() + STATUS_READ_SECONDS)
            .spawn(
                std::thread::Builder::new().name("account-status".into()),
                move || worker.read_status(turn),
            );
        read.begun = turn;
        if spawned.is_err() {
            read.finished = turn;
        }
    }

    fn read_status(&self, turn: u64) {
        let mut reading = StatusTurn {
            shared: &self.shared,
            turn,
            found: None,
        };
        for _ in 0..3 {
            let mark = self.account_mark();
            let answer = self.session_status_for(mark.0);
            if self.same_account_mark(&mark).is_ok() {
                reading.found = Some((mark, answer));
                return;
            }
        }
    }

    /// What is held in memory of the account, before Stremio has answered for
    /// it. Asks no one.
    fn session_status_held(&self, server_version: Option<String>) -> SessionStatus {
        let stored = self.api.session();
        let saved = self.api.session_saved();
        let state = self.lock();
        SessionStatus {
            authenticated: stored.auth_key.as_deref().is_some_and(|key| !key.is_empty()),
            avatar: state
                .avatar
                .as_ref()
                .filter(|(_, _, key)| Some(key) == stored.auth_key.as_ref())
                .and_then(|(avatar, _, _)| avatar.clone()),
            user_id: stored.user_id,
            email: stored.email,
            addon_count: state.addons_held(),
            streaming_server_reachable: server_version.is_some(),
            streaming_server_version: server_version,
            api_reachable: false,
            notes: vec!["neither Stremio nor the local streaming server has answered yet".into()],
            saved,
            pending: true,
        }
    }

    fn session_status_for(&self, generation: u64) -> Result<SessionStatus, MediaError> {
        let stored = self.api.session();
        let mut notes = Vec::new();
        let mut api_reachable = true;
        let addons = match self.addons_for(generation, false) {
            Ok(addons) => Some(addons.len()),
            Err(error) if is_upstream(&error) => {
                api_reachable = false;
                notes.push(format!("the Stremio API is unreachable: {}", error.message));
                // Unreachable is not "no addons": the list read before.
                self.lock().addons_held()
            }
            Err(error) => return Err(error),
        };
        let avatar = self.account_avatar(stored.auth_key.as_deref())?;
        let version = self.server.version()?;
        if version.is_none() {
            notes.push(
                "the local streaming server is not answering; addon-hosted streams still play, torrents do not"
                    .into(),
            );
        }
        let signed_in = stored
            .auth_key
            .as_deref()
            .is_some_and(|key| !key.is_empty());
        if !signed_in {
            notes.push(
                "no Stremio account is signed in; Stremio's default addon collection is in use"
                    .into(),
            );
        }
        self.same_account(generation)?;
        // The session it was read under is still the one signed in.
        if self.api.session().auth_key != stored.auth_key {
            return Err(account_changed());
        }
        Ok(SessionStatus {
            authenticated: signed_in,
            user_id: stored.user_id.clone(),
            email: stored.email.clone(),
            avatar,
            addon_count: addons,
            streaming_server_reachable: version.is_some(),
            streaming_server_version: version,
            api_reachable,
            notes,
            saved: self.api.session_saved(),
            pending: false,
        })
    }

    /// The account's picture, read from Stremio at most once an hour.
    pub fn account_avatar(&self, auth_key: Option<&str>) -> Result<Option<String>, MediaError> {
        let Some(auth_key) = auth_key.filter(|key| !key.is_empty()) else {
            self.lock().avatar = None;
            return Ok(None);
        };
        let now = self.now();
        let cached = self.lock().avatar.clone();
        if let Some((avatar, at, key)) = &cached
            && key == auth_key
            && now - at < AVATAR_CACHE_SECONDS
        {
            return Ok(avatar.clone());
        }
        let avatar = match self.api.get_user() {
            Ok(user) => user
                .and_then(|user| {
                    user.get("avatar")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .map(|avatar| py::strip(&avatar).to_string())
                .filter(|avatar| !avatar.is_empty()),
            // Unreachable is not "no picture": keep what was read before.
            Err(error) if is_upstream(&error) => cached
                .filter(|(_, _, key)| key == auth_key)
                .and_then(|(avatar, _, _)| avatar),
            Err(error) => return Err(error),
        };
        self.lock().avatar = Some((avatar.clone(), now, auth_key.to_string()));
        Ok(avatar)
    }

    pub fn login(
        &self,
        email: Option<&Value>,
        password: Option<&Value>,
    ) -> Result<SessionStatus, MediaError> {
        self.begin_account_change();
        let changed = self.api.login(email, password);
        if changed.is_ok() {
            // Another sign-in: the streams played before are not this one's.
            self.last_used.reset(self.api.session().user_id.as_deref());
        }
        self.end_account_change();
        changed?;
        self.session_status()
    }

    pub fn logout(&self) -> Result<SessionStatus, MediaError> {
        self.begin_account_change();
        self.api.logout();
        self.last_used.reset(None);
        self.end_account_change();
        self.session_status()
    }

    // -------------------------------------------------------------- addons

    /// The account changed (sign-in, sign-out): nothing the previous one
    /// fetched or asked is kept, and nothing still under way for it is
    /// published or cached when it finishes.
    /// A sign-in or sign-out begins: nothing kept for the account before is
    /// left to a read that begins while it is under way, and nothing read
    /// meanwhile is kept.
    fn begin_account_change(&self) {
        self.invalidate_addons();
        self.lock().account_changing += 1;
    }

    /// The change is over: what was read during it, or begun before it,
    /// is neither kept nor answered.
    /// Over and moved on in one hold of the state: no change is let through
    /// between the session being the new account's and the generation
    /// saying so.
    fn end_account_change(&self) {
        let mut state = self.lock();
        state.account_changing = state.account_changing.saturating_sub(1);
        Self::invalidate(&mut state);
    }

    pub fn invalidate_addons(&self) {
        Self::invalidate(&mut self.lock());
    }

    fn invalidate(state: &mut State) {
        state.account_generation += 1;
        state.addons = Arc::default();
        state.addons_fetched_at = None;
        state.catalog_cache.clear();
        state.catalog_inflight.clear();
        state.stream_queries.clear();
        state.stream_asks.clear();
        state.meta_cache.clear();
        state.home_failures.clear();
        state.subtitle_suspended.clear();
        state.subtitle_sources.clear();
        state.content = None;
    }

    /// Which account the worker is on: moves on every sign-in and sign-out.
    /// An operation takes it when it begins and publishes nothing once it
    /// has moved.
    pub fn account_generation(&self) -> u64 {
        self.lock().account_generation
    }

    /// What a read for the account is checked against when it is answered:
    /// the generation, and the session it was begun under. A sign-out clears
    /// the session before the change is over; a read that began before that
    /// and ends after it is the previous account's even within one generation.
    pub fn account_mark(&self) -> (u64, Option<String>) {
        (self.account_generation(), self.api.session().auth_key)
    }

    /// Whether a sign-in or sign-out is under way.
    pub fn account_changing(&self) -> bool {
        self.lock().account_changing > 0
    }

    /// Whether the account is still the one `mark` was taken under.
    pub fn same_account_mark(&self, mark: &(u64, Option<String>)) -> Result<(), MediaError> {
        self.same_account(mark.0)?;
        if self.api.session().auth_key != mark.1 {
            return Err(account_changed());
        }
        Ok(())
    }

    /// Whether `generation` is still the account's; an error otherwise, so
    /// that what was gathered for the previous account reaches no one.
    pub fn same_account(&self, generation: u64) -> Result<(), MediaError> {
        if self.lock().account_generation == generation {
            Ok(())
        } else {
            Err(account_changed())
        }
    }

    /// The installed addons. A list fetched while the account changed is
    /// returned to the caller that asked for it and kept by no one. No
    /// production path calls this: every read done for the account goes
    /// through `addons_for`, which refuses a list of an account that is gone.
    pub fn addons(&self, refresh: bool) -> Result<Arc<Vec<Addon>>, MediaError> {
        self.load_addons(self.account_generation(), refresh)
            .map(|(addons, _)| addons)
    }

    /// The installed addons of the account `generation` names; an error once
    /// the account has changed, whether the list was kept or fetched.
    fn addons_for(&self, generation: u64, refresh: bool) -> Result<Arc<Vec<Addon>>, MediaError> {
        match self.load_addons(generation, refresh)? {
            (addons, true) => Ok(addons),
            (_, false) => Err(account_changed()),
        }
    }

    /// The addon list and whether it still is the account's.
    fn load_addons(
        &self,
        generation: u64,
        refresh: bool,
    ) -> Result<(Arc<Vec<Addon>>, bool), MediaError> {
        let now = self.now();
        let asked = {
            let mut state = self.lock();
            if state.account_generation != generation {
                return Err(account_changed());
            }
            let fresh = state.account_changing == 0
                && !state.addons.is_empty()
                && state
                    .addons_fetched_at
                    .is_some_and(|at| now - at < ADDON_CACHE_SECONDS);
            if fresh && !refresh {
                return Ok((Arc::clone(&state.addons), true));
            }
            state.addons_asked += 1;
            state.addons_asked
        };
        let entries = self.api.addon_collection()?;
        let mut parsed = Vec::new();
        for entry in entries {
            match (entry.get("manifest"), entry.get("transportUrl")) {
                (Some(Value::Object(manifest)), Some(Value::String(transport))) => {
                    parsed.push(parse_manifest(transport, manifest));
                }
                _ => continue,
            }
        }
        let parsed = Arc::new(parsed);
        let mut state = self.lock();
        // The account changed while this was asked: the answer is the old
        // account's and is kept by no one.
        if state.account_generation != generation {
            return Ok((parsed, false));
        }
        if state.account_changing > 0 {
            // Read during a sign-in or sign-out: answered, never kept.
            return Ok((parsed, true));
        }
        // A read begun before the one kept answered later: what is kept is
        // newer, and is the answer.
        if asked < state.addons_kept {
            return Ok((Arc::clone(&state.addons), true));
        }
        state.addons = Arc::clone(&parsed);
        state.addons_fetched_at = Some(now);
        state.addons_kept = asked;
        Ok((parsed, true))
    }

    pub fn addon_by_id(&self, addon_id: &str) -> Result<Addon, MediaError> {
        self.addon_by_id_for(self.account_generation(), addon_id)
    }

    /// `addon_id` as [`addon_ref`] names an installation: the manifest id
    /// alone its first installation, `id#address` the one installed from
    /// that address.
    fn addon_by_id_for(&self, generation: u64, addon_id: &str) -> Result<Addon, MediaError> {
        let (id, address) = match addon_id.rsplit_once('#') {
            Some((id, address)) => (id, Some(address)),
            None => (addon_id, None),
        };
        self.addons_for(generation, false)?
            .iter()
            .filter(|addon| addon.id == id)
            .find(|addon| address.is_none_or(|address| address == address_mark(&addon.transport_url)))
            .cloned()
            .ok_or_else(|| {
                MediaError::not_found(format!(
                    "no installed addon with id {}",
                    py::repr_str(addon_id)
                ))
            })
    }

    // ---------------------------------------------------- content settings

    /// The account's content settings and stream presets for the addon
    /// collection the account `generation` names: kept while the collection
    /// is, built afresh -- the account's own record read again -- when the
    /// collection was.
    pub fn content(&self) -> Result<ContentState, MediaError> {
        self.content_for(self.account_generation())
    }

    fn content_for(&self, generation: u64) -> Result<ContentState, MediaError> {
        let addons = self.addons_for(generation, false)?;
        if let Some(held) = self.content_held(generation, &addons) {
            return Ok(held);
        }
        let _writes = self
            .content_writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.content_built(generation, Some(addons), false)
    }

    fn content_held(&self, generation: u64, addons: &Arc<Vec<Addon>>) -> Option<ContentState> {
        let state = self.lock();
        state
            .content
            .as_ref()
            .filter(|held| held.generation == generation && Arc::ptr_eq(&held.addons, addons))
            .cloned()
    }

    /// [`Self::content_for`] with `content_writes` held.
    ///
    /// `fresh`: the account read again even where its settings are held, and
    /// nothing built if it cannot be -- what a change is made on: the
    /// account's settings as they are now, another device's changes since
    /// in them, so sending the whole of them back does not undo those.
    ///
    /// The collection, with `content_writes` held: `fresh`, read again here
    /// (a change, which keeps it); otherwise the newest the worker holds
    /// now, which is the one any change before this was made on -- `addons`
    /// taken before the lock, or read, only where it holds none. Nothing is
    /// asked of the network for a read while the lock is held, so no read
    /// waits behind another read's slow collection.
    fn content_built(
        &self,
        generation: u64,
        addons: Option<Arc<Vec<Addon>>>,
        fresh: bool,
    ) -> Result<ContentState, MediaError> {
        let addons = if fresh {
            self.addons_for(generation, true)?
        } else {
            let newest = {
                let state = self.lock();
                // Kept (an empty collection is one too), not merely empty.
                (state.account_generation == generation && state.addons_fetched_at.is_some())
                    .then(|| Arc::clone(&state.addons))
            };
            match newest.or(addons) {
                Some(addons) => addons,
                None => self.addons_for(generation, false)?,
            }
        };
        if !fresh && let Some(held) = self.content_held(generation, &addons) {
            return Ok(held);
        }
        let previous = {
            let state = self.lock();
            state
                .content
                .clone()
                .filter(|held| held.generation == generation)
        };
        let signed_in = self
            .api
            .session()
            .auth_key
            .is_some_and(|key| !key.is_empty());
        let prefs = if !signed_in {
            None
        } else {
            match self.api.get_user() {
                Ok(user) => user.map(|user| AccountPrefs::read(&user, clock::now())),
                Err(error) if fresh => return Err(error),
                Err(error) => {
                    // Unread: what was known of the account stands, and so
                    // does what was arranged here.
                    log::info(
                        LOGGER,
                        &format!("The account's content settings were not read: {}", error.message),
                    );
                    previous.as_ref().map(|held| AccountPrefs {
                        uid: held.uid.clone(),
                        arranging: held.arranging,
                        presets_on: held.presets_on,
                        weights: None,
                        presets: None,
                    })
                }
            }
        };
        let built = build_content(generation, addons, previous, prefs, self.chosen_preset());
        let mut state = self.lock();
        if state.account_generation != generation {
            return Err(account_changed());
        }
        // Read during a sign-in or sign-out: answered, never kept.
        if state.account_changing == 0 {
            state.content = Some(built.clone());
            self.content_revision
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(built)
    }

    /// The content settings as the settings page lists them (stremio-core-
    /// web's `Ctx::content_settings` and `stream_presets`): each group's
    /// entries in order, each with the addon and the catalogue it stands
    /// for; the presets by name.
    /// Read after any change under way: a change being sent holds
    /// `content_writes`, and a listing read meanwhile would be the one from
    /// before it, answered after it.
    pub fn content_listing(&self) -> Result<Value, MediaError> {
        let generation = self.account_generation();
        // Read as any read is, outside the lock: kept while it is fresh,
        // asked again once it is not.
        let addons = self.addons_for(generation, false)?;
        let _writes = self
            .content_writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let held = self.content_built(generation, Some(addons), false)?;
        let mut answer = content_listing(&held);
        answer["revision"] = json!(self.revision());
        answer["instance"] = json!(self.content_instance);
        Ok(answer)
    }

    fn revision(&self) -> u64 {
        self.content_revision
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// `changed` kept, if the settings are still the account `generation`'s:
    /// once the account has taken it, so nothing reads a change it may
    /// refuse (the board, the search and the streams read these).
    fn content_commit(&self, generation: u64, changed: impl FnOnce(&mut ContentState)) {
        let mut state = self.lock();
        if state.account_generation != generation {
            return;
        }
        if let Some(content) = state
            .content
            .as_mut()
            .filter(|content| content.generation == generation)
        {
            changed(content);
            self.content_revision
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// One change to the content settings, sent to the account
    /// (`catalog_weights_sync_effects`) and kept here once it took it. One
    /// it refused is not kept (stremio-core keeps it until the account is
    /// read again, and says so), and is said so.
    ///
    /// `expect`: the account the change was made in (the `uid` of the
    /// listing it was made on); refused if another is signed in by now, or
    /// nobody is.
    pub fn change_content(
        &self,
        key: &str,
        change: ContentChange,
        expect: &str,
    ) -> Result<Value, MediaError> {
        let generation = self.account_generation();
        let _writes = self
            .content_writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // The collection read again with the account, both once no other
        // change is under way: a change is made on both as they are now
        // (another device may have changed either).
        let held = self.content_built(generation, None, true)?;
        if held.uid.as_deref() != Some(expect) {
            return Err(account_changed());
        }
        if !held.arranging {
            return Err(MediaError::new(
                "FEATURE_UNAVAILABLE",
                "The account cannot arrange its content",
                403,
            ));
        }
        let Some(key) = content::Key::parse(key) else {
            return Err(MediaError::invalid_request("no such content entry"));
        };
        // Made on a copy: `content_writes` keeps any other change out until
        // this one is kept or dropped.
        let (auth_key, bucket) = {
            let state = self.lock();
            let auth_key = self.account_key(&state, generation)?;
            let Some(content) = state
                .content
                .as_ref()
                .filter(|content| content.generation == generation)
            else {
                return Err(account_changed());
            };
            let mut bucket = content.bucket.clone();
            let changed = match change {
                ContentChange::Position(position) => bucket.move_to(&key, position),
                ContentChange::Visible(visible) => bucket.set_visible(&key, visible),
                ContentChange::Title(title) => bucket.set_title(&key, title),
            };
            if !changed {
                return Err(MediaError::invalid_request("no such content entry"));
            }
            (auth_key, bucket)
        };
        let synced = self.api.save_premium_prefs(
            &auth_key,
            "catalogWeights",
            bucket.to_weights().as_json(),
        );
        if synced.is_ok() {
            self.content_commit(generation, |content| content.bucket = bucket);
        }
        self.content_answer(generation, synced)
    }

    /// The key of the account `generation` names, read under the state
    /// lock: no sign-in or sign-out can begin while it is held, and none is
    /// under way, so the session is that account's.
    fn account_key(&self, state: &State, generation: u64) -> Result<String, MediaError> {
        if state.account_generation != generation || state.account_changing > 0 {
            return Err(account_changed());
        }
        self.api
            .session()
            .auth_key
            .filter(|key| !key.is_empty())
            .ok_or_else(|| MediaError::upstream("nobody is signed in"))
    }

    /// One change to the stream presets. A new one and a removed one are
    /// sent to the account; which one is on is this device's alone.
    ///
    /// `expect`: as [`Self::change_content`].
    pub fn change_presets(
        &self,
        change: PresetChange,
        expect: &str,
    ) -> Result<Value, MediaError> {
        let generation = self.account_generation();
        let _writes = self
            .content_writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A preset turned over is this device's alone: made on the settings
        // held here, asking nothing of the account or the addons (only if
        // none are held yet are they read). A new one, or one removed, on
        // the collection and the account as they are now.
        let sends = !matches!(change, PresetChange::Select(_));
        let held_here = (!sends)
            .then(|| {
                let state = self.lock();
                state
                    .content
                    .clone()
                    .filter(|held| state.account_generation == generation && held.generation == generation)
            })
            .flatten();
        let held = match held_here {
            Some(held) => held,
            None => self.content_built(generation, None, sends)?,
        };
        if held.uid.as_deref() != Some(expect) {
            return Err(account_changed());
        }
        if !held.presets_on {
            return Err(MediaError::new(
                "FEATURE_UNAVAILABLE",
                "The account cannot keep stream presets",
                403,
            ));
        }
        let (auth_key, presets, send, chosen) = {
            let state = self.lock();
            let auth_key = if matches!(change, PresetChange::Select(_)) {
                // Not sent: this device's alone.
                if state.account_generation != generation {
                    return Err(account_changed());
                }
                String::new()
            } else {
                self.account_key(&state, generation)?
            };
            let Some(content) = state
                .content
                .as_ref()
                .filter(|content| content.generation == generation)
            else {
                return Err(account_changed());
            };
            let mut presets = content.presets.clone();
            let (changed, send) = match change {
                PresetChange::Create {
                    name,
                    include,
                    exclude,
                } => (presets.create(name, include, exclude), true),
                PresetChange::Delete(id) => (presets.delete(&id), true),
                PresetChange::Select(id) => (presets.select(&id), false),
            };
            if !changed {
                return Err(MediaError::invalid_request("no such stream preset"));
            }
            let chosen = presets.active().map(|(id, _)| id.clone());
            let send = send.then(|| presets.as_json());
            (auth_key, presets, send, chosen)
        };
        let synced = match send {
            Some(presets) => self
                .api
                .save_premium_prefs(&auth_key, "streamPresets", presets),
            None => Ok(()),
        };
        if synced.is_ok() {
            self.keep_chosen_preset(held.uid.as_deref(), chosen.as_deref());
            self.content_commit(generation, |content| content.presets = presets);
        }
        self.content_answer(generation, synced)
    }

    fn content_answer(
        &self,
        generation: u64,
        synced: Result<(), MediaError>,
    ) -> Result<Value, MediaError> {
        let held = {
            let state = self.lock();
            if state.account_generation != generation {
                return Err(account_changed());
            }
            state.content.clone().unwrap_or_default()
        };
        let mut answer = content_listing(&held);
        answer["revision"] = json!(self.revision());
        answer["instance"] = json!(self.content_instance);
        match synced {
            Ok(()) => answer["synced"] = Value::Bool(true),
            Err(error) => {
                log::info(
                    LOGGER,
                    &format!("The account did not take the change: {}", error.message),
                );
                answer["synced"] = Value::Bool(false);
            }
        }
        Ok(answer)
    }

    /// This device's preset as it was last left: (account, preset).
    fn chosen_preset(&self) -> Option<(String, String)> {
        let text = std::fs::read_to_string(self.preset_path.as_deref()?).ok()?;
        let value: Value = serde_json::from_str(&text).ok()?;
        Some((
            value.get("uid")?.as_str()?.to_string(),
            value.get("id")?.as_str()?.to_string(),
        ))
    }

    fn keep_chosen_preset(&self, uid: Option<&str>, id: Option<&str>) {
        let Some(path) = self.preset_path.as_deref() else {
            return;
        };
        let written = match (uid, id) {
            (Some(uid), Some(id)) => {
                let partial = format!("{path}.partial");
                std::fs::write(&partial, json!({"uid": uid, "id": id}).to_string())
                    .and_then(|()| std::fs::rename(&partial, path))
            }
            _ => match std::fs::remove_file(path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                other => other,
            },
        };
        if let Err(error) = written {
            log::info(LOGGER, &format!("This device's stream preset was not kept: {error}"));
        }
    }

    // ----------------------------------------------------------- catalogue

    pub fn catalog(
        &self,
        type_name: &str,
        catalog_id: &str,
        addon_id: Option<&str>,
        extra: &[(String, String)],
        limit: Option<usize>,
    ) -> Result<Vec<MetaPreview>, MediaError> {
        let generation = self.account_generation();
        let candidates: Vec<Addon> = match addon_id.filter(|id| !id.is_empty()) {
            Some(addon_id) => vec![self.addon_by_id_for(generation, addon_id)?],
            None => self
                .addons_for(generation, false)?
                .iter()
                .filter(|addon| {
                    addon
                        .catalogs
                        .iter()
                        .any(|c| c.kind == type_name && c.id == catalog_id)
                })
                .cloned()
                .collect(),
        };
        if candidates.is_empty() {
            return Err(MediaError::not_found(format!(
                "no installed addon offers the {type_name}/{catalog_id} catalogue"
            )));
        }
        let mut errors = Vec::new();
        let cut = |items: &[MetaPreview]| -> Vec<MetaPreview> {
            match limit.filter(|limit| *limit > 0) {
                Some(limit) => items.iter().take(limit).cloned().collect(),
                None => items.to_vec(),
            }
        };
        for addon in &candidates {
            let key: CatalogKey = (
                addon.transport_url.clone(),
                crate::stremio::addons::resource_url(
                    addon, "catalog", type_name, catalog_id, extra,
                ),
            );
            match self.catalog_page(generation, key, addon, type_name, catalog_id, extra) {
                Ok(items) => return Ok(cut(&items)),
                Err(error) if is_upstream(&error) => {
                    errors.push(format!("{}: {}", addon.name, error.message));
                }
                Err(error) => return Err(error),
            }
        }
        Err(MediaError::upstream(format!(
            "the {type_name}/{catalog_id} catalogue could not be fetched"
        ))
        .with_details(json!({"errors": errors})))
    }

    /// One catalogue page: kept, being fetched by someone else (whose answer
    /// is waited for), or fetched here. Only a page fetched under the
    /// account `generation` names, while it still is the account, and
    /// answered successfully is kept or returned.
    fn catalog_page(
        &self,
        generation: u64,
        key: CatalogKey,
        addon: &Addon,
        type_name: &str,
        catalog_id: &str,
        extra: &[(String, String)],
    ) -> Result<Arc<Vec<MetaPreview>>, MediaError> {
        let (fetch, fetching) = {
            let mut state = self.lock();
            if state.account_generation != generation {
                return Err(account_changed());
            }
            if state.account_changing > 0 {
                // During a sign-in or sign-out nothing is kept or shared:
                // the page is asked of the account as it is now.
                drop(state);
                return self
                    .addons_client
                    .catalog(addon, type_name, catalog_id, extra)
                    .map(Arc::new);
            }
            if let Some((at, items)) = state.catalog_cache.get(&key)
                && self.now() - at < CATALOG_CACHE_SECONDS
            {
                return Ok(Arc::clone(items));
            }
            match state.catalog_inflight.get(&key) {
                Some(fetch) => (Arc::clone(fetch), false),
                None => {
                    let fetch = Arc::new(CatalogFetch::default());
                    state
                        .catalog_inflight
                        .insert(key.clone(), Arc::clone(&fetch));
                    (fetch, true)
                }
            }
        };
        if !fetching {
            let mut answer = fetch.answer.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(answer) = answer.as_ref() {
                    return answer.clone();
                }
                if crate::cancel::Cancel::current().stopped() {
                    return Err(MediaError::shutting_down());
                }
                answer = fetch
                    .ready
                    .wait_timeout(answer, Duration::from_millis(100))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }
        let mut answer = self
            .addons_client
            .catalog(addon, type_name, catalog_id, extra)
            .map(Arc::new);
        {
            let now = self.now();
            let mut state = self.lock();
            if state.account_generation != generation {
                // Asked for the previous account: neither kept nor handed to
                // anyone still waiting for it.
                answer = Err(account_changed());
            }
            if state
                .catalog_inflight
                .get(&key)
                .is_some_and(|held| Arc::ptr_eq(held, &fetch))
            {
                state.catalog_inflight.remove(&key);
            }
            if let Ok(items) = &answer
                && state.account_changing == 0
            {
                state.catalog_cache.insert(key, (now, Arc::clone(items)));
                if state.catalog_cache.len() > CATALOG_CACHE_SIZE
                    && let Some(oldest) = state
                        .catalog_cache
                        .iter()
                        .min_by(|a, b| a.1.0.total_cmp(&b.1.0))
                        .map(|(key, _)| key.clone())
                {
                    state.catalog_cache.remove(&oldest);
                }
            }
        }
        *fetch.answer.lock().unwrap_or_else(|e| e.into_inner()) = Some(answer.clone());
        fetch.ready.notify_all();
        answer
    }

    /// Catalogue rows for a home surface, gathered from every addon at once,
    /// in the order the manifests declare them. A failing addon costs its own
    /// rows; one that hangs past the deadline is left off for a while.
    pub fn home(&self, types: &[String]) -> Result<Vec<CatalogRow>, MediaError> {
        let generation = self.account_generation();
        let (jobs, titles): (Vec<(Addon, AddonCatalog)>, Vec<Option<String>>) = self
            .home_selection(generation, types)?
            .into_iter()
            .filter(|(addon, catalog, _)| !self.home_penalised(&addon.id, &catalog.id))
            .map(|(addon, catalog, title)| ((addon, catalog), title))
            .unzip();

        let client = Arc::clone(&self.addons_client);
        let clock = Arc::clone(&self.clock);
        let ask = move |addon: &Addon, catalog: &AddonCatalog| {
            let began = clock();
            let answered = client.catalog(addon, &catalog.kind, &catalog.id, &[]);
            log::info(
                LOGGER,
                &format!(
                    "Home row {}/{} took {:.0} ms",
                    addon.id,
                    catalog.id,
                    (clock() - began) * 1000.0
                ),
            );
            answered
        };
        let deadline = self.timings.home_deadline;
        let (results, answered) = self.fan_out(&jobs, Arc::new(ask), HOME_FAN_OUT, deadline);

        for (index, done) in answered.iter().enumerate() {
            let (addon, catalog) = &jobs[index];
            if let Some(Err(error)) = &results[index] {
                log::info(
                    LOGGER,
                    &format!(
                        "Home row {}/{} unavailable: {}",
                        addon.id, catalog.id, error.message
                    ),
                );
            }
            if !done {
                log::info(
                    LOGGER,
                    &format!(
                        "Home row {}/{} did not answer within {deadline:.0}s",
                        addon.id, catalog.id
                    ),
                );
                let now = self.now();
                let mut state = self.lock();
                if state.account_generation == generation && state.account_changing == 0 {
                    state
                        .home_failures
                        .insert(penalty_key(&addon.id, &catalog.id), now);
                }
            }
        }
        self.same_account(generation)?;

        let mut rows = Vec::new();
        for (((addon, catalog), result), title) in jobs.into_iter().zip(results).zip(titles) {
            let Some(Ok(mut items)) = result else {
                continue;
            };
            if items.is_empty() {
                continue;
            }
            items.truncate(HOME_ITEMS_PER_CATALOG);
            rows.push(CatalogRow {
                name: catalog
                    .name
                    .clone()
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| format!("{} {}", addon.name, catalog.kind)),
                title,
                addon_id: addon.id,
                addon_name: addon.name,
                catalog_id: catalog.id,
                kind: catalog.kind,
                items,
                error: None,
            });
        }
        Ok(rows)
    }

    /// The board's catalogues (stremio-core's `board_plan`): every catalogue
    /// an addon with catalogues or metadata asks with no extra, other than
    /// "last videos" and calendar ones, less those the account hid, in the
    /// order it arranged them (the collection's, where it arranged nothing);
    /// with the title it gave each. Of the wanted types, when some are.
    fn home_selection(
        &self,
        generation: u64,
        types: &[String],
    ) -> Result<Vec<BoardJob>, MediaError> {
        let held = self.content_for(generation)?;
        let bucket = &held.bucket;
        let mut plan: Vec<(usize, BoardJob)> =
            content::board_catalogs(&held.addons)
                .into_iter()
                .filter(|(_, catalog)| types.is_empty() || types.contains(&catalog.kind))
                .filter(|(addon, catalog)| !bucket.catalog_hidden(Group::Board, addon, catalog))
                .map(|(addon, catalog)| {
                    (
                        bucket.catalog_position(Group::Board, addon, catalog),
                        (
                            addon.clone(),
                            catalog.clone(),
                            bucket.catalog_title(Group::Board, addon, catalog),
                        ),
                    )
                })
                .collect();
        plan.sort_by_key(|(position, _)| *position);
        Ok(plan.into_iter().map(|(_, job)| job).collect())
    }

    /// The rows of a home surface without their items, for a caller that
    /// asks each catalogue itself and shows each as it comes (stremio-core's
    /// board: one loadable per catalogue). No catalogue is left out for
    /// having been slow: a slow one is late, it does not hold the others.
    pub fn home_catalogs(&self, types: &[String]) -> Result<Vec<Value>, MediaError> {
        let generation = self.account_generation();
        let plan = self
            .home_selection(generation, types)?
            .into_iter()
            .map(|(addon, catalog, title)| {
                json!({
                    "addonId": addon_ref(&addon),
                    // The installation, whatever else is installed: what a
                    // choice kept of this catalogue names it by.
                    "addonMark": address_mark(&addon.transport_url),
                    "addonName": addon.name,
                    "catalogId": catalog.id,
                    "type": catalog.kind,
                    "name": catalog
                        .name
                        .clone()
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| format!("{} {}", addon.name, catalog.kind)),
                    "title": title,
                })
            })
            .collect();
        self.same_account(generation)?;
        Ok(plan)
    }

    /// Every searchable catalogue asked once, all at the same time. A
    /// catalogue that answered with nothing is left out; one that failed or
    /// did not answer keeps its row with the reason.
    pub fn search(
        &self,
        query: Option<&str>,
        types: Option<&[String]>,
    ) -> Result<Vec<CatalogRow>, MediaError> {
        let Some(query) = query.filter(|q| !py::strip(q).is_empty()) else {
            return Err(MediaError::invalid_request("a search needs a query"));
        };
        let text: String = py::strip(query).chars().take(200).collect();
        let wanted = types.filter(|types| !types.is_empty());
        let generation = self.account_generation();
        // The searchable catalogues (each asked with the search alone), less
        // those the account hid from the search, in the order it arranged
        // them; each row titled as the board titles it (stremio-core-web
        // serialises the search with the board's titles).
        let held = self.content_for(generation)?;
        let bucket = &held.bucket;
        let mut ranked = Vec::new();
        for addon in held.addons.iter() {
            let mut seen: Vec<(&str, &str)> = Vec::new();
            for catalog in &addon.catalogs {
                if seen.contains(&(catalog.id.as_str(), catalog.kind.as_str())) {
                    continue;
                }
                seen.push((catalog.id.as_str(), catalog.kind.as_str()));
                if content::is_search_catalog(catalog)
                    && wanted.is_none_or(|w| w.contains(&catalog.kind))
                    && !bucket.catalog_hidden(Group::Search, addon, catalog)
                {
                    ranked.push((
                        bucket.catalog_position(Group::Search, addon, catalog),
                        (addon.clone(), catalog.clone()),
                        bucket.catalog_title(Group::Board, addon, catalog),
                    ));
                }
            }
        }
        ranked.sort_by_key(|(position, _, _)| *position);
        let (jobs, titles): (Vec<(Addon, AddonCatalog)>, Vec<Option<String>>) = ranked
            .into_iter()
            .map(|(_, job, title)| (job, title))
            .unzip();
        let client = Arc::clone(&self.addons_client);
        let extra = vec![("search".to_string(), text)];
        let ask = move |addon: &Addon, catalog: &AddonCatalog| {
            client.catalog(addon, &catalog.kind, &catalog.id, &extra)
        };
        let (results, answered) = self.fan_out(
            &jobs,
            Arc::new(ask),
            SEARCH_FAN_OUT,
            self.timings.search_deadline,
        );

        let mut rows = Vec::new();
        for ((((addon, catalog), result), done), title) in
            jobs.into_iter().zip(results).zip(answered).zip(titles)
        {
            let mut error = None;
            let mut items = Vec::new();
            match result {
                _ if !done => error = Some("yanıt vermedi".to_string()),
                Some(Err(failure)) => {
                    log::info(
                        LOGGER,
                        &format!(
                            "Search on {}/{} failed: {}",
                            addon.id, catalog.id, failure.message
                        ),
                    );
                    error = Some("yanıt vermedi".to_string());
                }
                Some(Ok(found)) => items = found,
                None => {}
            }
            if items.is_empty() && error.is_none() {
                continue;
            }
            items.truncate(SEARCH_RESULTS_PER_CATALOG);
            rows.push(CatalogRow {
                name: catalog
                    .name
                    .clone()
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| format!("{} {}", addon.name, catalog.kind)),
                title,
                addon_id: addon.id,
                addon_name: addon.name,
                catalog_id: catalog.id,
                kind: catalog.kind,
                items,
                error,
            });
        }
        self.same_account(generation)?;
        Ok(rows)
    }

    /// What Discover can browse: every catalogue whose required extras can
    /// all be given their first option, with the extras that can be chosen
    /// (those with options, less `skip`).
    pub fn discover_catalogs(&self) -> Result<Vec<Value>, MediaError> {
        let generation = self.account_generation();
        // What the account hid from the board is not browsed either
        // (`catalog_with_filters`, `selectable_update`).
        let held = self.content_for(generation)?;
        let mut found = Vec::new();
        for addon in held.addons.iter() {
            'catalogs: for catalog in &addon.catalogs {
                if held.bucket.catalog_hidden(Group::Board, addon, catalog) {
                    continue;
                }
                let mut defaults = Map::new();
                for name in &catalog.extra_required {
                    let Some(first) = catalog.options_for(name).first() else {
                        continue 'catalogs;
                    };
                    defaults.insert(name.clone(), Value::String(first.clone()));
                }
                let extra: Vec<Value> = catalog
                    .extra_options
                    .iter()
                    .filter(|(name, options)| name != "skip" && !options.is_empty())
                    .map(|(name, options)| {
                        json!({
                            "name": name,
                            "required": catalog.extra_required.contains(name),
                            "options": options,
                        })
                    })
                    .collect();
                found.push(json!({
                    // As the board names it, so a row's "see all" finds it.
                    "addonId": addon_ref(addon),
                    "addonName": addon.name,
                    "type": catalog.kind,
                    "id": catalog.id,
                    "name": catalog.name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| catalog.id.clone()),
                    "pages": catalog.extra_supported.iter().any(|name| name == "skip"),
                    "defaults": defaults,
                    "extra": extra,
                }));
            }
        }
        self.same_account(generation)?;
        Ok(found)
    }

    /// What the search box offers while it is typed into; no addon is asked.
    pub fn suggest(&self, query: &str) -> Vec<Value> {
        let query: String = query.chars().take(200).collect();
        self.local_search
            .suggest(&query, MAX_RESULTS)
            .iter()
            .map(|found| found.as_json())
            .collect()
    }

    /// Runs `ask` for every job, `width` at a time, until the deadline. A job
    /// not finished by then is `None` with `answered` false; its worker
    /// finishes into a channel nobody reads.
    #[allow(clippy::type_complexity)]
    fn fan_out(
        &self,
        jobs: &[(Addon, AddonCatalog)],
        ask: Arc<
            dyn Fn(&Addon, &AddonCatalog) -> Result<Vec<MetaPreview>, MediaError> + Send + Sync,
        >,
        width: usize,
        deadline_seconds: f64,
    ) -> (Vec<Option<Result<Vec<MetaPreview>, MediaError>>>, Vec<bool>) {
        let mut results: Vec<Option<Result<Vec<MetaPreview>, MediaError>>> =
            (0..jobs.len()).map(|_| None).collect();
        let mut answered = vec![false; jobs.len()];
        if jobs.is_empty() {
            return (results, answered);
        }
        let jobs = Arc::new(jobs.to_vec());
        let next = Arc::new(AtomicUsize::new(0));
        let (sender, receiver) = mpsc::channel();
        let deadline = self.now() + deadline_seconds;
        let began = std::time::Instant::now();
        let cancel = crate::cancel::StopOnDrop(crate::cancel::Cancel::current().child());
        for slot in 0..width.min(jobs.len()) {
            let jobs = Arc::clone(&jobs);
            let next = Arc::clone(&next);
            let sender = sender.clone();
            let ask = Arc::clone(&ask);
            let task_cancel = cancel.0.clone();
            let spawned = cancel.0.spawn(
                std::thread::Builder::new().name(format!("fan-out-{slot}")),
                move || {
                    loop {
                        if task_cancel.stopped() {
                            return;
                        }
                        let index = next.fetch_add(1, Ordering::SeqCst);
                        let Some((addon, catalog)) = jobs.get(index) else {
                            return;
                        };
                        let result = catch_unwind(AssertUnwindSafe(|| ask(addon, catalog)))
                            .unwrap_or_else(|_| Err(MediaError::internal()));
                        if sender.send((index, result)).is_err() {
                            return;
                        }
                    }
                },
            );
            if spawned.is_err() {
                log::warning(LOGGER, "A fan-out worker could not be started");
            }
        }
        drop(sender);
        let mut remaining = jobs.len();
        while remaining > 0 {
            let left =
                (deadline - self.now()).min(deadline_seconds - began.elapsed().as_secs_f64());
            if left <= 0.0 || cancel.0.stopped() {
                break;
            }
            match receiver.recv_timeout(Duration::from_secs_f64(left.min(0.02))) {
                Ok((index, result)) => {
                    results[index] = Some(result);
                    answered[index] = true;
                    remaining -= 1;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => break,
            }
        }
        (results, answered)
    }

    pub fn meta(&self, type_name: &str, item_id: &str) -> Result<Meta, MediaError> {
        let key = (type_name.to_string(), item_id.to_string());
        let generation = self.account_generation();
        {
            let state = self.lock();
            if state.account_changing == 0
                && let Some((at, meta)) = state.meta_cache.get(&key)
                && self.now() - at < META_CACHE_SECONDS
            {
                return Ok(meta.clone());
            }
        }
        let found = self.meta_uncached(generation, type_name, item_id)?;
        let now = self.now();
        let mut state = self.lock();
        if state.account_generation != generation {
            return Err(account_changed());
        }
        if state.account_changing > 0 {
            // Read during a sign-in or sign-out: answered, never kept.
            return Ok(found);
        }
        state.meta_cache.insert(key, (now, found.clone()));
        if state.meta_cache.len() > META_CACHE_SIZE
            && let Some(oldest) = state
                .meta_cache
                .iter()
                .min_by(|a, b| {
                    a.1.0
                        .partial_cmp(&b.1.0)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(key, _)| key.clone())
        {
            state.meta_cache.remove(&oldest);
        }
        Ok(found)
    }

    fn meta_uncached(
        &self,
        generation: u64,
        type_name: &str,
        item_id: &str,
    ) -> Result<Meta, MediaError> {
        let addons = self.addons_for(generation, false)?;
        for addon in addons_supporting(&addons, "meta", type_name, Some(item_id)) {
            match self.addons_client.meta(addon, type_name, item_id) {
                Ok(Some(found)) => return Ok(found),
                Ok(None) => {}
                Err(error) if is_upstream(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Err(MediaError::not_found(format!(
            "no addon has metadata for {type_name}/{item_id}"
        )))
    }

    /// How far this title has been watched, as the account records it: the
    /// record and, for a series, its episode list, read at the same time.
    pub fn watch_state(
        self: &Arc<Self>,
        type_name: &str,
        item_id: &str,
    ) -> Result<Value, MediaError> {
        enum Read {
            Record(Result<Option<Map<String, Value>>, MediaError>),
            Meta(Result<Box<Meta>, MediaError>),
        }
        let (sender, receiver) = mpsc::channel();
        let cancel = crate::cancel::StopOnDrop(crate::cancel::Cancel::current().child());
        let mut expected = 1;
        {
            let api = Arc::clone(&self.api);
            let sender = sender.clone();
            let item_id = item_id.to_string();
            let _ = cancel.0.spawn(std::thread::Builder::new(), move || {
                let _ = sender.send(Read::Record(api.library_item(&item_id)));
            });
        }
        if type_name == "series" {
            expected += 1;
            let adapter = Arc::clone(self);
            let sender = sender.clone();
            let (type_name, item_id) = (type_name.to_string(), item_id.to_string());
            let _ = cancel.0.spawn(std::thread::Builder::new(), move || {
                let _ = sender.send(Read::Meta(adapter.meta(&type_name, &item_id).map(Box::new)));
            });
        }
        drop(sender);
        let wait = Duration::from_secs_f64(self.api.timeout_seconds() + 1.0);
        let until = std::time::Instant::now() + wait;
        let mut record = None;
        let mut meta = None;
        let mut errors = Vec::new();
        while expected > 0 {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() || cancel.0.stopped() {
                break;
            }
            let received = receiver.recv_timeout(left.min(Duration::from_millis(20)));
            if matches!(received, Err(mpsc::RecvTimeoutError::Timeout)) {
                continue;
            }
            expected -= 1;
            match received {
                Ok(Read::Record(Ok(found))) => record = found,
                Ok(Read::Record(Err(error))) if is_upstream(&error) => errors.push(error.message),
                Ok(Read::Meta(Ok(found))) => meta = Some(*found),
                Ok(Read::Meta(Err(error))) if is_upstream(&error) || error.code == "NOT_FOUND" => {
                    errors.push(error.message);
                }
                Ok(Read::Record(Err(error)) | Read::Meta(Err(error))) => {
                    log::error(
                        LOGGER,
                        &format!("Watch state read failed: {}", error.message),
                    );
                }
                Err(_) => break,
            }
        }
        if record.is_none() && !errors.is_empty() {
            return Err(
                MediaError::upstream("the account's record of this title is unavailable")
                    .with_details(json!({"errors": errors})),
            );
        }
        Ok(watch_state_of(record.as_ref(), meta.as_ref()))
    }

    // ------------------------------------------------ the account's record

    /// Where playback has got to, written as stremio-core writes it.
    #[allow(clippy::too_many_arguments)]
    pub fn record_progress(
        &self,
        type_name: &str,
        item_id: &str,
        video_id: Option<&str>,
        time_ms: i64,
        duration_ms: i64,
        seek: bool,
        closed: bool,
        name: &str,
        poster: Option<&str>,
    ) -> Result<Value, MediaError> {
        if time_ms < 0 || duration_ms < 0 {
            return Err(MediaError::invalid_request("a position cannot be negative"));
        }
        let target = video_id.unwrap_or(item_id).to_string();
        self.change_record(
            type_name,
            item_id,
            name,
            poster,
            true,
            true,
            |record, meta, now| {
                library_state::progress(record, meta, &target, time_ms, duration_ms, seek, now);
                if closed {
                    library_state::closed(record, meta, now);
                }
                Ok(())
            },
        )
    }

    /// A film, an episode, or a whole season, marked watched or not.
    #[allow(clippy::too_many_arguments)]
    pub fn mark_watched(
        &self,
        type_name: &str,
        item_id: &str,
        watched: bool,
        video_id: Option<&str>,
        season: Option<i64>,
        name: &str,
        poster: Option<&str>,
    ) -> Result<Value, MediaError> {
        self.change_record(
            type_name,
            item_id,
            name,
            poster,
            true,
            true,
            |record, meta, now| {
                let Some(meta) = meta.filter(|_| video_id.is_some() || season.is_some()) else {
                    library_state::mark_title_watched(record, watched, now);
                    return Ok(());
                };
                if let Some(season) = season {
                    let videos: Vec<_> = meta
                        .videos
                        .iter()
                        .filter(|v| v.season == Some(season))
                        .cloned()
                        .collect();
                    library_state::mark_videos_watched(
                        record,
                        meta,
                        &videos,
                        watched,
                        now,
                        Some(season),
                    );
                    return Ok(());
                }
                let wanted = video_id.unwrap_or_default();
                let Some(video) = meta.videos.iter().find(|v| v.id == wanted).cloned() else {
                    return Err(MediaError::not_found(format!(
                        "{item_id} has no episode {wanted}"
                    )));
                };
                library_state::mark_videos_watched(record, meta, &[video], watched, now, None);
                Ok(())
            },
        )
    }

    pub fn set_in_library(
        &self,
        type_name: &str,
        item_id: &str,
        in_library: bool,
        name: &str,
        poster: Option<&str>,
    ) -> Result<Value, MediaError> {
        self.change_record(
            type_name,
            item_id,
            name,
            poster,
            false,
            true,
            |record, _, _| {
                library_state::set_in_library(record, in_library);
                Ok(())
            },
        )
    }

    /// Out of "Devam Et": the position is cleared and nothing else is.
    pub fn rewind(&self, type_name: &str, item_id: &str) -> Result<Value, MediaError> {
        self.change_record(
            type_name,
            item_id,
            "",
            None,
            false,
            false,
            |record, _, _| {
                library_state::rewind(record);
                Ok(())
            },
        )
    }

    /// Read the title's record, change it, write it back, and say how it now
    /// stands. A title the account has never seen gets the record
    /// stremio-core makes for one: temporary and removed.
    /// The stripe one (account, title) record is changed under.
    fn record_lock(&self, auth_key: Option<&str>, item_id: &str) -> &Mutex<()> {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        auth_key.hash(&mut hasher);
        item_id.hash(&mut hasher);
        &self.record_locks[(hasher.finish() as usize) % RECORD_LOCK_STRIPES]
    }

    #[allow(clippy::too_many_arguments)]
    fn change_record(
        &self,
        type_name: &str,
        item_id: &str,
        name: &str,
        poster: Option<&str>,
        needs_meta: bool,
        create: bool,
        change: impl FnOnce(&mut Record, Option<&Meta>, Moment) -> Result<(), MediaError>,
    ) -> Result<Value, MediaError> {
        if item_id.is_empty() {
            return Err(MediaError::invalid_request("a title id is required"));
        }
        // The account is the one signed in now; the read and the write are
        // both made as it, so a sign-out or a change of account between
        // them never writes this change into another account. The stripe
        // is held from the read to the write: two changes to one title in
        // this worker never read the same old record.
        let auth_key = self.api.session().auth_key;
        let _turn = self
            .record_lock(auth_key.as_deref(), item_id)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let found = self.api.library_item_as(auth_key.as_deref(), item_id)?;
        let mut meta = None;
        if needs_meta && type_name == "series" {
            meta = Some(self.meta(type_name, item_id)?);
        }
        let now = clock::now();
        let mut record = match found {
            Some(record) => record,
            None if !create => {
                return Err(MediaError::not_found(format!(
                    "the account has no record of {item_id}"
                )));
            }
            None => {
                let mut name = name.to_string();
                let mut poster = poster.map(str::to_string);
                if let Some(meta) = &meta {
                    if name.is_empty() {
                        name = meta.name.clone();
                    }
                    if poster.as_deref().is_none_or(str::is_empty) {
                        poster = meta.poster.clone();
                    }
                }
                let name = if name.is_empty() {
                    item_id.to_string()
                } else {
                    name
                };
                library_state::new_record(item_id, type_name, &name, poster.as_deref(), now)
            }
        };
        change(&mut record, meta.as_ref(), now)?;
        library_state::touched(&mut record, now);
        // Signed out, or into another account, since the read: the change
        // belonged to that session and is not written into this one.
        if self.api.session().auth_key != auth_key {
            return Err(MediaError::new(
                "ACCOUNT_CHANGED",
                "the Stremio account changed while the title was being updated",
                409,
            ));
        }
        self.api
            .datastore_put_as(auth_key.as_deref(), vec![Value::Object(record.clone())])?;
        if type_name == "series" && meta.is_none() {
            meta = match self.meta(type_name, item_id) {
                Ok(found) => Some(found),
                Err(error) if is_upstream(&error) || error.code == "NOT_FOUND" => None,
                Err(error) => return Err(error),
            };
        }
        Ok(watch_state_of(Some(&record), meta.as_ref()))
    }

    // ------------------------------------------------------------- streams

    /// Every way to watch one item, from every addon that offers one.
    pub fn streams(
        &self,
        type_name: &str,
        item_id: &str,
        video_id: Option<&str>,
    ) -> Result<Vec<Stream>, MediaError> {
        Ok(self.stream_listing(type_name, item_id, video_id)?.0)
    }

    /// As [`Self::streams`], with the ids of the addons still loading, for a
    /// caller that names no query of its own.
    pub fn stream_listing(
        &self,
        type_name: &str,
        item_id: &str,
        video_id: Option<&str>,
    ) -> Result<(Vec<Stream>, Vec<String>), MediaError> {
        let listing = self.stream_query(type_name, item_id, video_id, None)?;
        Ok((listing.streams, listing.loading))
    }

    /// One step of a title's source discovery (stremio-core's
    /// `ResourceLoadable` per addon, kept by the media core).
    ///
    /// `query` names the discovery: the page that opened the title makes one
    /// and sends it with every ask. Within a query every addon is asked once;
    /// what it answered, or that it failed, is kept for as long as the query
    /// lives, so the listing of a query only ever grows and an addon that
    /// answered is never asked again by it. A new query (the title opened
    /// again, another episode) asks every addon afresh, sharing a request
    /// still in flight rather than sending a second one. A caller that names
    /// no query has one per title.
    ///
    /// The first ask of a named query waits up to `stream_first_reply` for
    /// the first addon with sources (of no query, for every addon); each
    /// later ask waits up to `stream_deadline` for the next of
    /// those still loading. An addon still loading `STREAM_QUERY_BUDGET`
    /// after the query began is reported as timed out, and the query is
    /// complete when no addon is loading.
    /// A stream the viewer started plays for a title's video (`watch`: its
    /// type, id and video; `played`: the column's `playedKey`): the one last
    /// used of it, for the account the play began under (`account`, its
    /// generation when the session was made). Under another, nothing is
    /// kept. True when it was kept.
    pub fn record_stream_played(
        &self,
        watch: &Map<String, Value>,
        played: &Map<String, Value>,
        account: &str,
        order: (u64, u64),
    ) -> bool {
        let text = |key: &str| watch.get(key).and_then(Value::as_str).filter(|v| !v.is_empty());
        let Some(id) = text("id") else { return false };
        let video = text("videoId").unwrap_or(id);
        let mtime = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |since| since.as_secs_f64());
        let Some(used) = super::last_used::played(id, video, played, order, mtime) else {
            return false;
        };
        // The column it was chosen from was this account's too.
        let listed = played.get("account").and_then(Value::as_str);
        // Held while it is kept: a sign-in or sign-out waits for it, and
        // one that came first is seen.
        let state = self.lock();
        let uid = self.api.session().user_id;
        let now = account_token(uid.as_deref(), &self.last_used.epoch());
        if state.account_changing > 0 || account != now || listed != Some(now.as_str()) {
            return false;
        }
        self.last_used.record(uid.as_deref(), used);
        drop(state);
        true
    }

    /// Which account and sign-in a play or a column is under, the same
    /// across restarts of this worker (a generation is not) and another
    /// after a sign-out, even into the same account.
    pub fn account_token(&self) -> String {
        account_token(self.api.session().user_id.as_deref(), &self.last_used.epoch())
    }


    /// The column's `playedKey`s, its stream last played of this video and
    /// the videos each stream was last played for. A series' episodes are
    /// walked back in stremio-core's order, its record asked for when the
    /// video has no stream of its own and another of the title has.
    pub fn last_used_marks(
        &self,
        type_name: &str,
        item_id: &str,
        video_id: Option<&str>,
        streams: &[Stream],
    ) -> (Vec<Option<super::last_used::Key>>, Option<usize>, Vec<Vec<String>>) {
        use super::last_used::{Key, mark};
        let keys: Vec<Option<Key>> = streams.iter().map(Key::of).collect();
        let target = video_id.filter(|v| !v.is_empty()).unwrap_or(item_id);
        let uid = self.api.session().user_id;
        // One moment's streams of the title, for the mark and the progress.
        let title = self.last_used.of_title(uid.as_deref(), item_id);
        let last = super::last_used::own(&title, target).or_else(|| {
            if title.is_empty() {
                return None;
            }
            let videos = self
                .meta(type_name, item_id)
                .map(|meta| super::last_used::sorted_video_ids(&meta.videos))
                .unwrap_or_default();
            super::last_used::last_for(&title, target, &videos)
        });
        let marked = last.and_then(|used| mark(&keys, &used));
        let used_for = super::last_used::used_for(&title, &keys);
        (keys, marked, used_for)
    }

    pub fn stream_query(
        &self,
        type_name: &str,
        item_id: &str,
        video_id: Option<&str>,
        query: Option<&str>,
    ) -> Result<StreamListing, MediaError> {
        let target = video_id.filter(|v| !v.is_empty()).unwrap_or(item_id);
        let generation = self.account_generation();
        // The addons with streams for it, less those the account hid from
        // the streams, in the order it arranged them (stremio-core-web's
        // `serialize_meta_details`); none asked that is not shown.
        let arranged = self.content_for(generation)?;
        let mut addons: Vec<Addon> =
            addons_supporting(&arranged.addons, "stream", type_name, Some(target))
                .into_iter()
                .filter(|addon| !arranged.bucket.addon_hidden(Group::Streams, addon))
                .cloned()
                .collect();
        addons.sort_by_key(|addon| arranged.bucket.addon_position(Group::Streams, addon));
        let titles: Vec<Option<String>> = addons
            .iter()
            .map(|addon| arranged.bucket.addon_title(Group::Streams, addon))
            .collect();
        let presets_on = arranged.presets_on;
        let presets = arranged.presets;
        let key: QueryKey = (
            query.unwrap_or("").chars().take(128).collect(),
            type_name.to_string(),
            target.to_string(),
        );

        // The query, and the request each addon has in it -- chosen under one
        // lock, so two asks of one query always share one request per addon.
        let (asks, first, started, id, to_start) = {
            let now = self.now();
            let mut state = self.lock();
            // A discovery is kept between asks; none is begun or joined
            // while the account is changing -- asked again after it.
            if state.account_generation != generation || state.account_changing > 0 {
                return Err(account_changed());
            }
            state
                .stream_queries
                .retain(|_, held| now - held.touched < LATE_ANSWER_SECONDS);
            if !state.stream_queries.contains_key(&key)
                && state.stream_queries.len() >= STREAM_QUERIES_MAX
                && let Some(oldest) = state
                    .stream_queries
                    .iter()
                    .min_by(|a, b| a.1.touched.total_cmp(&b.1.touched))
                    .map(|(key, _)| key.clone())
            {
                state.stream_queries.remove(&oldest);
            }
            if !state.stream_queries.contains_key(&key) {
                state.next_query_id += 1;
                let id = state.next_query_id;
                state.stream_queries.insert(
                    key.clone(),
                    StreamQuery {
                        id,
                        asks: HashMap::new(),
                        started: now,
                        touched: now,
                        replied: false,
                    },
                );
            }
            let (first, started, id, known) = {
                let held = state.stream_queries.get_mut(&key).expect("just inserted");
                held.touched = now;
                let id = held.id;
                let known: Vec<Option<Arc<StreamAsk>>> = addons
                    .iter()
                    .map(|addon| held.asks.get(&addon.transport_url).cloned())
                    .collect();
                (!held.replied, held.started, id, known)
            };
            let mut to_start = Vec::new();
            let asks: Vec<Arc<StreamAsk>> = addons
                .iter()
                .zip(known)
                .map(|(addon, known)| {
                    known.unwrap_or_else(|| {
                        let (ask, new) = claim_ask(&mut state, addon, type_name, target);
                        if new {
                            to_start.push((addon.clone(), Arc::clone(&ask)));
                        }
                        ask
                    })
                })
                .collect();
            let held = state.stream_queries.get_mut(&key).expect("held above");
            for (addon, ask) in addons.iter().zip(&asks) {
                held.asks
                    .entry(addon.transport_url.clone())
                    .or_insert_with(|| Arc::clone(ask));
            }
            (asks, first, started, id, to_start)
        };
        for (addon, ask) in to_start {
            self.start_ask(&addon, type_name, target, ask);
        }

        let timed_out = |now: f64| now - started >= STREAM_QUERY_BUDGET;
        let wait = if first {
            self.timings.stream_first_reply
        } else {
            self.timings.stream_deadline
        };
        let mut state = self.lock();
        // A later ask waits for the next of the addons that were loading when
        // the last reply went out, not for all of them.
        let earlier: Vec<Arc<StreamAsk>> = if first || timed_out(self.now()) {
            Vec::new()
        } else {
            asks.iter()
                .filter(|ask| !ask.state().done)
                .cloned()
                .collect()
        };
        // No ask waits past the query's own budget: one begun just before it
        // ends answers when it ends.
        let budget_end = started + STREAM_QUERY_BUDGET;
        let deadline = (self.now() + wait).min(budget_end);
        let began = std::time::Instant::now();
        // A caller that names its query asks again while addons load, so its
        // first reply goes out with the first addon that has sources, as
        // stremio-web draws each addon's streams the moment they arrive. One
        // that names none is answered once: it waits for every addon.
        let polled = query.is_some();
        let settled = |asks: &[Arc<StreamAsk>], earlier: &[Arc<StreamAsk>]| {
            asks.iter().all(|ask| ask.state().done)
                || (first
                    && polled
                    && asks.iter().any(|ask| {
                        let state = ask.state();
                        state.done && state.streams.as_ref().is_some_and(|s| !s.is_empty())
                    }))
                || (!first && (earlier.is_empty() || earlier.iter().any(|ask| ask.state().done)))
        };
        while !settled(&asks, &earlier) {
            let left = (deadline - self.now()).min(wait - began.elapsed().as_secs_f64());
            if left <= 0.0 || crate::cancel::Cancel::current().stopped() {
                break;
            }
            state = self
                .shared
                .stream_answered
                .wait_timeout(state, Duration::from_secs_f64(left.min(0.02)))
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
        let all_done = asks.iter().all(|ask| ask.state().done);
        // The discovery this ask was in may have been evicted and opened
        // again meanwhile: the new one is not this ask's to change.
        let still_ours = state
            .stream_queries
            .get(&key)
            .is_some_and(|held| held.id == id);
        if still_ours && query.is_none() && (all_done || timed_out(self.now())) {
            // A caller with no query of its own opens the title afresh once
            // the opening it was in has nothing more to give.
            state.stream_queries.remove(&key);
        } else if still_ours && let Some(held) = state.stream_queries.get_mut(&key) {
            held.replied = true;
        }
        drop(state);

        let now = self.now();
        let mut found = Vec::new();
        let mut loading = Vec::new();
        let mut states = Vec::new();
        // Addon order, not answer order.
        for (position, (addon, ask)) in addons.iter().zip(&asks).enumerate() {
            let mut held = ask.state();
            // An answer that came after the budget ended is a timeout, and
            // stays one: a query that said so does not take it back.
            let late = held.finished_at.is_some_and(|at| at > budget_end);
            let status = if !held.done {
                if timed_out(now) {
                    "timeout"
                } else {
                    held.outlived = true;
                    loading.push(addon.id.clone());
                    "loading"
                }
            } else if late {
                "timeout"
            } else if held.streams.is_some() {
                "ok"
            } else {
                "error"
            };
            let mut streams = if status == "ok" {
                held.streams.clone().unwrap_or_default()
            } else {
                Vec::new()
            };
            drop(held);
            // The preset this device has on, if the account keeps presets:
            // each addon's streams filtered and sorted by it
            // (`format_sorting_update`).
            if presets_on {
                content::apply_preset(&mut streams, &presets);
            }
            // The addon under the title the account gave it
            // (`useStreamsByAddon`).
            let name = titles[position]
                .clone()
                .unwrap_or_else(|| addon.name.clone());
            states.push(json!({
                "id": addon.id,
                "name": name,
                "state": status,
                "count": streams.len(),
            }));
            // Every addon's streams as it sent them, none dropped for being
            // another addon's too: stremio-web groups them by addon and
            // shows each group whole (`useStreamsGroups`).
            for mut stream in streams {
                stream.addon_name = Some(name.clone());
                stream.addon_order = Some(position as i64);
                stream.addon_key = Some(address_mark(&addon.transport_url));
                found.push(stream);
            }
        }
        for id in &loading {
            log::info(
                LOGGER,
                &format!("Streams from {id} did not answer within {wait:.0}s; still loading"),
            );
        }
        self.same_account(generation)?;
        Ok(StreamListing {
            streams: found,
            complete: loading.is_empty(),
            loading,
            addons: states,
            elapsed: now - started,
        })
    }

    /// Starts the request `claim_ask` made for one addon's streams. Answers
    /// are kept by the queries that asked, not here.
    fn start_ask(&self, addon: &Addon, type_name: &str, target: &str, ask: Arc<StreamAsk>) {
        let key = ask.key.clone();
        // Named for the addon's id: its transport URL carries the account's
        // own tokens and does not belong in a thread name.
        let thread_name: String = format!("streams-{}", addon.id).chars().take(60).collect();
        let client = Arc::clone(&self.addons_client);
        let shared = Arc::clone(&self.shared);
        let clock = Arc::clone(&self.clock);
        let addon = addon.clone();
        let (type_name, target) = (type_name.to_string(), target.to_string());
        let running = Arc::clone(&ask);
        let run = move || {
            let answered = catch_unwind(AssertUnwindSafe(|| {
                client.streams(&addon, &type_name, &target)
            }));
            let streams = match answered {
                Ok(Ok(streams)) => Some(streams),
                Ok(Err(error)) if is_upstream(&error) => {
                    log::info(
                        LOGGER,
                        &format!("Streams from {} unavailable: {}", addon.id, error.message),
                    );
                    None
                }
                Ok(Err(error)) => {
                    log::info(
                        LOGGER,
                        &format!("Streams from {} failed: {}", addon.id, error.message),
                    );
                    None
                }
                Err(_) => {
                    log::info(LOGGER, &format!("Streams from {} failed", addon.id));
                    None
                }
            };
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let outlived = {
                let mut held = running.state();
                held.streams = streams;
                held.finished_at = Some(clock());
                held.done = true;
                held.outlived
            };
            if state
                .stream_asks
                .get(&running.key)
                .is_some_and(|current| Arc::ptr_eq(current, &running))
            {
                state.stream_asks.remove(&running.key);
            }
            drop(state);
            shared.stream_answered.notify_all();
            if outlived {
                log::info(
                    LOGGER,
                    &format!(
                        "Streams from {} answered late, kept by the queries that asked",
                        addon.id
                    ),
                );
            }
        };
        // Late addon replies intentionally outlive the HTTP request, but
        // are owned by the worker's root cancellation scope.
        let cancel = crate::cancel::Cancel::current().root();
        if let Err(error) = cancel.spawn(std::thread::Builder::new().name(thread_name), run) {
            log::warning(
                LOGGER,
                &format!("A stream request could not be started: {error}"),
            );
            let mut state = self.lock();
            {
                let mut held = ask.state();
                held.done = true;
                held.finished_at = Some(self.now());
            }
            if state
                .stream_asks
                .get(&key)
                .is_some_and(|current| Arc::ptr_eq(current, &ask))
            {
                state.stream_asks.remove(&key);
            }
        }
    }

    /// Whether the home surface is leaving this catalogue out for now. Only
    /// the catalogue that hung is left out: the addon's others answered.
    pub fn home_penalised(&self, addon_id: &str, catalog_id: &str) -> bool {
        let key = penalty_key(addon_id, catalog_id);
        let now = self.now();
        let mut state = self.lock();
        let Some(at) = state.home_failures.get(&key).copied() else {
            return false;
        };
        if now - at >= ADDON_PENALTY_SECONDS {
            state.home_failures.remove(&key);
            return false;
        }
        true
    }

    pub fn resolve(&self, stream: &Stream) -> Result<ResolvedStream, MediaError> {
        self.server.resolve(stream, true)
    }

    /// Resolve a stream given as the wire descriptor a client held on to.
    pub fn resolve_descriptor(&self, descriptor: &Value) -> Result<ResolvedStream, MediaError> {
        let Value::Object(descriptor) = descriptor else {
            return Err(MediaError::invalid_request(
                "a stream descriptor must be an object",
            ));
        };
        let stream = parse_stream(
            descriptor,
            descriptor.get("addonId").and_then(Value::as_str),
        );
        if stream.kind == StreamKind::Unknown {
            return Err(MediaError::invalid_request(
                "that stream descriptor offers nothing playable",
            ));
        }
        self.resolve(&stream)
    }

    // ----------------------------------------------------------- subtitles

    /// Subtitles from every subtitle addon, a dead endpoint left out for a
    /// while. The subtitle routes that use this are WP-04's.
    pub fn subtitles(
        &self,
        type_name: &str,
        item_id: &str,
        video_id: Option<&str>,
        extra: &[(String, String)],
    ) -> Result<Vec<Subtitle>, MediaError> {
        let target = video_id.filter(|v| !v.is_empty()).unwrap_or(item_id);
        let mut found = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut sources: Vec<(String, Value)> = Vec::new();
        let mut note =
            |id: &str, value: Value| match sources.iter_mut().find(|(known, _)| known == id) {
                Some(entry) => entry.1 = value,
                None => sources.push((id.to_string(), value)),
            };
        // The addons, what is learnt of them and what is found are all the
        // account's that was signed in when the search began.
        let generation = self.account_generation();
        let collection = self.addons_for(generation, false)?;
        for addon in addons_supporting(&collection, "subtitles", type_name, Some(target)) {
            let now = self.now();
            let suspended = self.lock().subtitle_suspended.get(&addon.id).cloned();
            if let Some((_, why)) = suspended.filter(|(until, _)| *until > now) {
                note(
                    &addon.id,
                    json!({"id": addon.id, "name": addon.name, "state": "suspended", "reason": why}),
                );
                continue;
            }
            match self
                .addons_client
                .subtitles(addon, type_name, target, extra)
            {
                Ok(subtitles) => {
                    let mut state = self.lock();
                    if state.account_generation == generation && state.account_changing == 0 {
                        state.subtitle_suspended.remove(&addon.id);
                    }
                    drop(state);
                    note(
                        &addon.id,
                        json!({"id": addon.id, "name": addon.name, "state": "ok", "count": subtitles.len()}),
                    );
                    for subtitle in subtitles {
                        if seen.insert(subtitle.url.clone()) {
                            found.push(subtitle);
                        }
                    }
                }
                Err(error) if is_upstream(&error) => match dead_subtitle_answer(&error) {
                    Some(why) => {
                        let mut state = self.lock();
                        if state.account_generation == generation && state.account_changing == 0 {
                            state.subtitle_suspended.insert(
                                addon.id.clone(),
                                (now + SUBTITLE_ADDON_SUSPEND_SECONDS, why.clone()),
                            );
                        }
                        drop(state);
                        log::warning(
                            LOGGER,
                            &format!(
                                "Subtitles from {} unavailable ({why}): left out of the subtitle search for {} s",
                                addon.id, SUBTITLE_ADDON_SUSPEND_SECONDS as i64
                            ),
                        );
                        note(
                            &addon.id,
                            json!({"id": addon.id, "name": addon.name, "state": "suspended", "reason": why}),
                        );
                    }
                    None => {
                        log::info(
                            LOGGER,
                            &format!("Subtitles from {} unavailable: {}", addon.id, error.message),
                        );
                        note(
                            &addon.id,
                            json!({"id": addon.id, "name": addon.name, "state": "failed", "reason": "unreachable"}),
                        );
                    }
                },
                Err(error) => return Err(error),
            }
        }
        let mut state = self.lock();
        if state.account_generation != generation {
            return Err(account_changed());
        }
        if state.account_changing > 0 {
            return Ok(found);
        }
        state.subtitle_sources = sources.into_iter().map(|(_, value)| value).collect();
        Ok(found)
    }

    /// What each subtitle addon did on the last search, for diagnostics.
    pub fn subtitle_sources(&self) -> Vec<Value> {
        self.lock().subtitle_sources.clone()
    }

    // ------------------------------------------------------------- library

    pub fn library(&self) -> Result<Vec<Map<String, Value>>, MediaError> {
        self.api.library()
    }

    /// The account's library and its "Devam Et", from one read of it: the
    /// library without removed or temporary records, newest `lastWatched`
    /// first; "Devam Et" by `is_in_continue_watching`, newest `_mtime`
    /// first, 100 of them.
    pub fn library_listing(&self) -> Result<(Vec<Value>, Vec<Value>), MediaError> {
        let mut library: Vec<(String, Value)> = Vec::new();
        let mut watching: Vec<(String, Value)> = Vec::new();
        for record in self.library()? {
            let Some(preview) = library_preview(&record) else {
                continue;
            };
            let removed = truthy(record.get("removed"));
            let temp = truthy(record.get("temp"));
            if !removed && !temp {
                let key = preview["state"]["lastWatched"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                library.push((key, preview.clone()));
            }
            if in_continue_watching(&record, removed, temp) {
                watching.push((text(record.get("_mtime")).unwrap_or_default(), preview));
            }
        }
        library.sort_by(|a, b| b.0.cmp(&a.0));
        watching.sort_by(|a, b| b.0.cmp(&a.0));
        Ok((
            library.into_iter().map(|(_, preview)| preview).collect(),
            watching
                .into_iter()
                .take(CONTINUE_WATCHING_SIZE)
                .map(|(_, preview)| preview)
                .collect(),
        ))
    }
}

/// Why an addon's subtitle answer says the endpoint itself is gone, or
/// `None` when the failure may be the network's (no status, a 5xx, 408, 429).
pub fn dead_subtitle_answer(error: &MediaError) -> Option<String> {
    let status = error.details.as_ref()?.get("status")?.as_i64()?;
    if status < 400 {
        return Some("not-json".into());
    }
    if status < 500 && status != 408 && status != 429 {
        return Some(format!("http-{status}"));
    }
    None
}
