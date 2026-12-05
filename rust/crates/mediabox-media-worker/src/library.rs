//! The appliance's own library (`media/library.py`).
//!
//! The manifest is operator-supplied configuration, not addon data, so it is
//! read strictly: an entry that does not parse is dropped rather than guessed
//! at, and every source keeps the shape an addon stream has, so one renderer
//! draws a library title and a catalogue title the same way.

use crate::log;
use crate::py;
use serde_json::{Value, json};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Mutex;

/// The library "addon": a library title is not from Cinemeta, and saying so
/// keeps the two apart on screen.
pub const LIBRARY_ADDON_ID: &str = "mediabox.library";
pub const LIBRARY_ADDON_NAME: &str = "MediaBox Library";

pub const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const ALLOWED_SCHEMES: [&str; 3] = ["http", "https", "file"];

const LOGGER: &str = "media.library";

/// The manifest could not be read for a reason the reference does not catch
/// (a source URL `urlsplit` refuses, a `sources` value that is a number): the
/// request asking for it fails with a 500, and the next one reads again.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ManifestFault(pub String);

fn text(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(raw)) => Some(py::strip(raw))
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(py::strip)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibrarySource {
    pub identity: String,
    pub name: String,
    pub title: Option<String>,
    pub url: String,
}

impl LibrarySource {
    /// The shape an addon stream has, so one renderer draws both.
    pub fn as_stream(&self) -> Value {
        json!({
            "kind": "http",
            "identity": self.identity,
            "addonId": LIBRARY_ADDON_ID,
            "name": self.name,
            "title": self.title,
            "description": null,
            "url": self.url,
            "infoHash": null,
            "fileIdx": null,
            "ytId": null,
            "externalUrl": null,
            "behaviorHints": {},
            "playable": true,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryItem {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub poster: Option<String>,
    pub background: Option<String>,
    pub logo: Option<String>,
    pub description: Option<String>,
    pub release_info: Option<String>,
    pub runtime: Option<String>,
    pub genres: Vec<String>,
    pub sources: Vec<LibrarySource>,
}

impl LibraryItem {
    pub fn as_preview(&self) -> Value {
        json!({
            "id": self.id,
            "type": self.kind,
            "name": self.name,
            "poster": self.poster,
            "background": self.background,
            "logo": self.logo,
            "description": self.description,
            "releaseInfo": self.release_info,
            "imdbRating": null,
            "genres": self.genres,
            "addonId": LIBRARY_ADDON_ID,
        })
    }

    pub fn as_meta(&self) -> Value {
        let mut meta = self.as_preview();
        let object = meta.as_object_mut().expect("a preview is an object");
        object.insert("runtime".into(), json!(self.runtime));
        object.insert("cast".into(), json!([]));
        object.insert("director".into(), json!([]));
        object.insert("writer".into(), json!([]));
        object.insert("videos".into(), json!([]));
        meta
    }
}

fn parse_source(
    entry: &Value,
    item_id: &str,
    index: usize,
) -> Result<Option<LibrarySource>, ManifestFault> {
    let Value::Object(entry) = entry else {
        return Ok(None);
    };
    let Some(url) = text(entry.get("url")) else {
        return Ok(None);
    };
    // Checked here so a bad manifest fails at load rather than at play time;
    // the full destination policy still runs when a session is created.
    let scheme = py::urlsplit(&url)
        .map_err(|error| ManifestFault(error.to_string()))?
        .scheme;
    if !ALLOWED_SCHEMES.contains(&scheme.as_str()) {
        log::warning(
            LOGGER,
            &format!("Library source {url:?} for {item_id:?} has an unusable scheme"),
        );
        return Ok(None);
    }
    Ok(Some(LibrarySource {
        identity: text(entry.get("identity"))
            .unwrap_or_else(|| format!("library:{item_id}:{index}")),
        name: text(entry.get("name")).unwrap_or_else(|| "Yerel kaynak".into()),
        title: text(entry.get("title")),
        url,
    }))
}

/// `entry.get("sources") or []`, iterated as Python iterates it: a list by
/// its items, a string or an object by elements that are never a source, a
/// truthy number as the `TypeError` the reference raises.
fn raw_sources(value: Option<&Value>) -> Result<Vec<Value>, ManifestFault> {
    match value {
        Some(Value::Array(items)) => Ok(items.clone()),
        Some(Value::String(text)) => {
            Ok(text.chars().map(|c| Value::String(c.to_string())).collect())
        }
        Some(Value::Object(map)) => Ok(map.keys().map(|key| Value::String(key.clone())).collect()),
        Some(other) if py::truthy(other) => {
            Err(ManifestFault(format!("'{other}' object is not iterable")))
        }
        _ => Ok(Vec::new()),
    }
}

fn parse_item(entry: &Value) -> Result<Option<LibraryItem>, ManifestFault> {
    let Value::Object(map) = entry else {
        return Ok(None);
    };
    let (Some(item_id), Some(name)) = (text(map.get("id")), text(map.get("name"))) else {
        return Ok(None);
    };
    let mut sources = Vec::new();
    for (index, raw) in raw_sources(map.get("sources"))?.iter().enumerate() {
        if let Some(source) = parse_source(raw, &item_id, index)? {
            sources.push(source);
        }
    }
    if sources.is_empty() {
        // A library entry with nothing to play is a broken entry, and showing
        // it would be the placeholder catalogue this product must not have.
        log::warning(
            LOGGER,
            &format!("Library entry {item_id:?} has no usable source and was dropped"),
        );
        return Ok(None);
    }
    Ok(Some(LibraryItem {
        id: item_id,
        kind: text(map.get("type")).unwrap_or_else(|| "movie".into()),
        name,
        poster: text(map.get("poster")),
        background: text(map.get("background")),
        logo: text(map.get("logo")),
        description: text(map.get("description")),
        release_info: text(map.get("releaseInfo")),
        runtime: text(map.get("runtime")),
        genres: string_list(map.get("genres")),
        sources,
    }))
}

#[derive(Debug, Default)]
struct Cache {
    items: Vec<LibraryItem>,
    stamp: Option<(i128, u64)>,
    loaded: bool,
}

/// The manifest, re-read when it changes on disk: its stamp is
/// `(mtime_ns, size)`.
#[derive(Debug)]
pub struct Library {
    path: Option<PathBuf>,
    cache: Mutex<Cache>,
}

impl Library {
    pub fn new(path: Option<&str>) -> Self {
        Self {
            path: path.filter(|path| !path.is_empty()).map(PathBuf::from),
            cache: Mutex::default(),
        }
    }

    pub fn configured(&self) -> bool {
        self.path.is_some()
    }

    pub fn items(&self) -> Result<Vec<LibraryItem>, ManifestFault> {
        let Some(path) = &self.path else {
            return Ok(Vec::new());
        };
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(_) => {
                *cache = Cache {
                    items: Vec::new(),
                    stamp: None,
                    loaded: true,
                };
                return Ok(Vec::new());
            }
        };
        let stamp = (
            i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec()),
            metadata.size(),
        );
        if cache.loaded && cache.stamp == Some(stamp) {
            return Ok(cache.items.clone());
        }
        let items = self.read(metadata.size())?;
        *cache = Cache {
            items: items.clone(),
            stamp: Some(stamp),
            loaded: true,
        };
        Ok(items)
    }

    pub fn get(&self, item_id: &str) -> Result<Option<LibraryItem>, ManifestFault> {
        Ok(self.items()?.into_iter().find(|item| item.id == item_id))
    }

    fn read(&self, size: u64) -> Result<Vec<LibraryItem>, ManifestFault> {
        let path = self
            .path
            .as_ref()
            .expect("only a configured library is read");
        let shown = path.display();
        if size > MAX_MANIFEST_BYTES {
            log::error(
                LOGGER,
                &format!("Library manifest {shown} is too large to read"),
            );
            return Ok(Vec::new());
        }
        let document: Value = match std::fs::read(path)
            .map_err(|error| error.to_string())
            .and_then(|bytes| String::from_utf8(bytes).map_err(|error| error.to_string()))
            .and_then(|text| serde_json::from_str(&text).map_err(|error| error.to_string()))
        {
            Ok(document) => document,
            Err(error) => {
                log::error(
                    LOGGER,
                    &format!("Library manifest {shown} could not be read: {error}"),
                );
                return Ok(Vec::new());
            }
        };
        let entries = match &document {
            Value::Object(map) => map.get("items").cloned().unwrap_or(Value::Null),
            other => other.clone(),
        };
        let Value::Array(entries) = entries else {
            log::error(
                LOGGER,
                &format!("Library manifest {shown} has no items array"),
            );
            return Ok(Vec::new());
        };
        let mut unique: Vec<LibraryItem> = Vec::new();
        for entry in &entries {
            let Some(item) = parse_item(entry)? else {
                continue;
            };
            if unique.iter().any(|kept| kept.id == item.id) {
                log::warning(
                    LOGGER,
                    &format!(
                        "Library entry {:?} is declared twice; keeping the first",
                        item.id
                    ),
                );
                continue;
            }
            unique.push(item);
        }
        Ok(unique)
    }

    /// The library as one home-surface row, in the catalogue row shape.
    pub fn as_row(&self) -> Result<Value, ManifestFault> {
        let items: Vec<Value> = self.items()?.iter().map(LibraryItem::as_preview).collect();
        Ok(json!({
            "addonId": LIBRARY_ADDON_ID,
            "addonName": LIBRARY_ADDON_NAME,
            "catalogId": "library",
            "type": "library",
            "name": "Kitaplık",
            "items": items,
        }))
    }

    /// `{"configured", "items"}` as `/media/status` reports the library.
    pub fn status(&self) -> Result<Value, ManifestFault> {
        Ok(json!({"configured": self.configured(), "items": self.items()?.len()}))
    }
}
