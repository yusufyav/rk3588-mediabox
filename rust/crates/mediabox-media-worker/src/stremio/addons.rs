//! The Stremio addon protocol, spoken directly (`media/stremio/addons.py`).
//!
//! An addon is an HTTP service that answers under its transport URL:
//!
//! ```text
//! /manifest.json
//! /catalog/{type}/{id}.json           (+ /{extra}.json)
//! /meta/{type}/{id}.json
//! /stream/{type}/{id}.json
//! /subtitles/{type}/{id}.json         (+ /{extra}.json)
//! ```
//!
//! That is the whole data plane of Stremio. No page is rendered and no
//! script is run.

use super::models::{
    Addon, AddonCatalog, Meta, MetaPreview, ProviderDetails, Stream, StreamKind, Subtitle,
    SubtitleSource, Video,
};
use crate::error::MediaError;
use crate::http;
use crate::py;
use crate::security::SourcePolicy;
use serde_json::{Map, Value};

pub const MANIFEST_SUFFIX: &str = "/manifest.json";

/// The addon's base, i.e. its transport URL without `/manifest.json`.
pub fn base_url_of(transport_url: &str) -> String {
    let url = py::strip(transport_url);
    match url.strip_suffix(MANIFEST_SUFFIX) {
        Some(base) => base.to_string(),
        None => url.trim_end_matches('/').to_string(),
    }
}

/// What a `for entry in value` over a JSON value visits: a list's items, an
/// object's keys, a string's characters. Anything else visits nothing (the
/// reference raised there, and its callers dropped the answer).
fn entries(value: Option<&Value>) -> Vec<Value> {
    match value {
        Some(Value::Array(items)) => items.clone(),
        Some(Value::Object(map)) => map.keys().cloned().map(Value::String).collect(),
        Some(Value::String(text)) => text.chars().map(|c| Value::String(c.to_string())).collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn strings(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(text)) => vec![text.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

/// A stripped non-empty string, or a number as `str()` prints it.
pub(crate) fn text(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) if !py::strip(text).is_empty() => {
            Some(py::strip(text).to_string())
        }
        Some(Value::Number(number)) => Some(py::number_text(number)),
        _ => None,
    }
}

/// An integer, or a string of one; a bool or a float is none.
pub(crate) fn int(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text)) => py::parse_int(text),
        _ => None,
    }
}

fn dedup(items: Vec<String>) -> Vec<String> {
    let mut seen: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        if !seen.contains(&item) {
            seen.push(item);
        }
    }
    seen
}

/// Turn a manifest into an [`Addon`], including per-resource scoping.
pub fn parse_manifest(transport_url: &str, manifest: &Map<String, Value>) -> Addon {
    let mut resources = Vec::new();
    let mut resource_types = Vec::new();
    let mut resource_id_prefixes = Vec::new();
    for entry in entries(manifest.get("resources")) {
        match &entry {
            Value::String(name) => resources.push(name.clone()),
            Value::Object(entry) => {
                let Some(name) = text(entry.get("name")) else {
                    continue;
                };
                resources.push(name.clone());
                let types = strings(entry.get("types"));
                if !types.is_empty() {
                    resource_types.retain(|(known, _): &(String, Vec<String>)| *known != name);
                    resource_types.push((name.clone(), types));
                }
                let prefixes = strings(entry.get("idPrefixes"));
                if !prefixes.is_empty() {
                    resource_id_prefixes
                        .retain(|(known, _): &(String, Vec<String>)| *known != name);
                    resource_id_prefixes.push((name, prefixes));
                }
            }
            _ => {}
        }
    }

    let mut catalogs = Vec::new();
    for entry in entries(manifest.get("catalogs")) {
        let Value::Object(entry) = entry else {
            continue;
        };
        let Some(kind) = text(entry.get("type")) else {
            continue;
        };
        let Some(id) = text(entry.get("id")) else {
            continue;
        };
        let mut supported = strings(entry.get("extraSupported"));
        let mut required = strings(entry.get("extraRequired"));
        let mut options = Vec::new();
        for extra in entries(entry.get("extra")) {
            let Value::Object(extra) = extra else {
                continue;
            };
            let Some(name) = text(extra.get("name")) else {
                continue;
            };
            supported.push(name.clone());
            if extra.get("isRequired").is_some_and(py::truthy) {
                required.push(name.clone());
            }
            let values = strings(extra.get("options"));
            if !values.is_empty() {
                options.push((name, dedup(values)));
            }
        }
        catalogs.push(AddonCatalog {
            kind,
            id,
            name: text(entry.get("name")),
            extra_supported: dedup(supported),
            extra_required: dedup(required),
            extra_options: options,
        });
    }

    Addon {
        transport_url: transport_url.to_string(),
        base_url: base_url_of(transport_url),
        id: text(manifest.get("id")).unwrap_or_else(|| transport_url.to_string()),
        name: text(manifest.get("name")).unwrap_or_else(|| "addon".to_string()),
        version: text(manifest.get("version")),
        description: text(manifest.get("description")),
        logo: text(manifest.get("logo")),
        resources: dedup(resources),
        types: strings(manifest.get("types")),
        id_prefixes: strings(manifest.get("idPrefixes")),
        catalogs,
        resource_types,
        resource_id_prefixes,
    }
}

/// `{"search": "dune", "skip": "20"}` -> `search=dune&skip=20`, path-encoded,
/// keys sorted so the same query always makes the same URL. Values are as
/// `str()` printed them; an empty one is left out.
pub fn encode_extra(extra: &[(String, String)]) -> String {
    let mut sorted: Vec<&(String, String)> = extra.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    sorted
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(key, value)| format!("{}={}", py::quote(key, ""), py::quote(value, "")))
        .collect::<Vec<_>>()
        .join("&")
}

pub fn resource_url(
    addon: &Addon,
    resource: &str,
    type_name: &str,
    item_id: &str,
    extra: &[(String, String)],
) -> String {
    let mut path = format!(
        "{}/{resource}/{}/{}",
        addon.base_url,
        py::quote(type_name, ""),
        py::quote(item_id, "")
    );
    let encoded = encode_extra(extra);
    if !encoded.is_empty() {
        path = format!("{path}/{encoded}");
    }
    format!("{path}.json")
}

/// `strings(a) or strings(b)`.
fn strings_or(entry: &Map<String, Value>, first: &str, second: &str) -> Vec<String> {
    let found = strings(entry.get(first));
    if found.is_empty() {
        strings(entry.get(second))
    } else {
        found
    }
}

fn text_or(entry: &Map<String, Value>, first: &str, second: &str) -> Option<String> {
    text(entry.get(first)).or_else(|| text(entry.get(second)))
}

pub fn meta_preview(entry: &Map<String, Value>, addon_id: Option<&str>) -> Option<MetaPreview> {
    let id = text(entry.get("id"))?;
    let kind = text(entry.get("type"))?;
    Some(MetaPreview {
        name: text(entry.get("name")).unwrap_or_else(|| id.clone()),
        poster: text(entry.get("poster")),
        background: text(entry.get("background")),
        logo: text(entry.get("logo")),
        description: text(entry.get("description")),
        release_info: text_or(entry, "releaseInfo", "year"),
        imdb_rating: text(entry.get("imdbRating")),
        genres: strings_or(entry, "genres", "genre"),
        addon_id: addon_id.map(str::to_string),
        runtime: text(entry.get("runtime")),
        cast: strings(entry.get("cast")),
        director: strings(entry.get("director")),
        trailer: trailer(entry),
        id,
        kind,
    })
}

fn video(entry: &Map<String, Value>) -> Option<Video> {
    let id = text(entry.get("id"))?;
    let episode = int(entry.get("episode"))
        .filter(|n| *n != 0)
        .or_else(|| int(entry.get("number")));
    Some(Video {
        id,
        title: text_or(entry, "title", "name"),
        season: int(entry.get("season")),
        // `_int(episode) or _int(number)`: an episode 0 falls through too.
        episode,
        released: text(entry.get("released")),
        overview: text_or(entry, "overview", "description"),
        thumbnail: text(entry.get("thumbnail")),
    })
}

/// The title's trailer as a YouTube id: `trailerStreams[].ytId` first, then
/// the older `trailers[].source`.
fn trailer(entry: &Map<String, Value>) -> Option<String> {
    for (key, field) in [("trailerStreams", "ytId"), ("trailers", "source")] {
        let Some(Value::Array(items)) = entry.get(key) else {
            continue;
        };
        for item in items {
            if let Some(found) = item.as_object().and_then(|item| text(item.get(field))) {
                return Some(found);
            }
        }
    }
    None
}

pub fn parse_meta(entry: &Map<String, Value>, addon_id: Option<&str>) -> Option<Meta> {
    let id = text(entry.get("id"))?;
    let kind = text(entry.get("type"))?;
    let videos = match entry.get("videos") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_object)
            .filter_map(video)
            .collect(),
        _ => Vec::new(),
    };
    Some(Meta {
        name: text(entry.get("name")).unwrap_or_else(|| id.clone()),
        poster: text(entry.get("poster")),
        background: text(entry.get("background")),
        logo: text(entry.get("logo")),
        description: text(entry.get("description")),
        release_info: text_or(entry, "releaseInfo", "year"),
        runtime: text(entry.get("runtime")),
        imdb_rating: text(entry.get("imdbRating")),
        genres: strings_or(entry, "genres", "genre"),
        cast: strings(entry.get("cast")),
        director: strings(entry.get("director")),
        writer: strings(entry.get("writer")),
        trailer: trailer(entry),
        videos,
        addon_id: addon_id.map(str::to_string),
        id,
        kind,
    })
}

/// Classify one stream descriptor by what it actually offers: a `url` beats
/// an `infoHash`, which beats a `ytId`, which beats an `externalUrl`.
pub fn parse_stream(entry: &Map<String, Value>, addon_id: Option<&str>) -> Stream {
    let url = text(entry.get("url"));
    let info_hash = text(entry.get("infoHash"));
    let yt_id = text(entry.get("ytId"));
    let external = text(entry.get("externalUrl"));
    let kind = if url.is_some() {
        StreamKind::Url
    } else if info_hash.is_some() {
        StreamKind::Torrent
    } else if yt_id.is_some() {
        StreamKind::Youtube
    } else if external.is_some() {
        StreamKind::External
    } else {
        StreamKind::Unknown
    };

    let hints = entry.get("behaviorHints").and_then(Value::as_object);
    let mut announce = Vec::new();
    if let Some(hints) = hints {
        announce.extend(strings(hints.get("announce")));
    }
    announce.extend(strings(entry.get("announce")));
    announce.extend(
        strings(entry.get("sources"))
            .into_iter()
            .filter_map(|item| item.strip_prefix("tracker:").map(str::to_string)),
    );

    Stream {
        kind,
        addon_id: addon_id.map(str::to_string),
        name: text(entry.get("name")),
        title: text_or(entry, "title", "description"),
        description: text(entry.get("description")),
        url,
        info_hash: info_hash.map(|hash| hash.to_lowercase()),
        file_idx: int(entry.get("fileIdx")),
        yt_id,
        external_url: external,
        announce: dedup(announce),
        behavior_hints: hints.cloned().unwrap_or_default(),
        subtitles: parse_subtitles(
            entry.get("subtitles"),
            addon_id,
            SubtitleSource::Stream,
            None,
        ),
        ..Stream::default()
    }
}

/// One subtitle descriptor: `{id, url, lang}` and whatever else it says. A
/// hash match is only what the addon said (`hashMatch: true` or `m: "h"`).
pub fn parse_subtitle(
    entry: &Value,
    addon_id: Option<&str>,
    source: SubtitleSource,
    addon_name: Option<&str>,
) -> Option<Subtitle> {
    let entry = entry.as_object()?;
    let url = text(entry.get("url"))?;
    let label = text(entry.get("label"))
        .or_else(|| text(entry.get("name")))
        .or_else(|| text(entry.get("title")))
        .or_else(|| text(entry.get("origin")));
    let matched = entry.get("hashMatch") == Some(&Value::Bool(true))
        || entry.get("m").and_then(Value::as_str) == Some("h");
    let from_addon = source == SubtitleSource::Addon;
    // What an addon says of the release the subtitle was timed to: the frame
    // rate in thousandths (`fpsMilli`, 0 when the uploader gave none) and the
    // release's name. The same fields as a provider's search, ranked and
    // pre-filtered the same way; without them, nothing is known.
    let fps = entry
        .get("fpsMilli")
        .and_then(Value::as_f64)
        .filter(|milli| *milli > 0.0)
        .map(|milli| milli / 1000.0);
    let release = text(entry.get("movieReleaseName"));
    let details = (fps.is_some() || release.is_some()).then(|| ProviderDetails {
        release,
        fps,
        ..ProviderDetails::default()
    });
    Some(Subtitle {
        id: text(entry.get("id")).unwrap_or_else(|| url.clone()),
        url,
        language: text_or(entry, "lang", "language"),
        addon_id: addon_id.map(str::to_string),
        source,
        label,
        hash_match: matched,
        provider: if from_addon {
            provider_id(addon_name)
        } else {
            None
        },
        provider_name: if from_addon {
            addon_name.and_then(|name| text(Some(&Value::String(name.to_string()))))
        } else {
            None
        },
        details,
    })
}

pub fn parse_subtitles(
    entries: Option<&Value>,
    addon_id: Option<&str>,
    source: SubtitleSource,
    addon_name: Option<&str>,
) -> Vec<Subtitle> {
    let Some(Value::Array(entries)) = entries else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| parse_subtitle(entry, addon_id, source, addon_name))
        .collect()
}

/// Provider ids the media core gives its own subtitle providers.
pub const RESERVED_PROVIDERS: [&str; 1] = ["opensubtitles_com"];

/// A subtitle addon's provider id, from its manifest name: lowercase words
/// joined by underscores ("Some Subs v3" -> "some_subs_v3").
pub fn provider_id(name: Option<&str>) -> Option<String> {
    let lowered = py::strip(name.unwrap_or("")).to_lowercase();
    let mut replaced = String::new();
    let mut in_run = false;
    for character in lowered.chars() {
        if character.is_ascii_digit() || character.is_ascii_lowercase() {
            replaced.push(character);
            in_run = false;
        } else if !in_run {
            replaced.push('_');
            in_run = true;
        }
    }
    let words = replaced.trim_matches('_').to_string();
    if words.is_empty() {
        return None;
    }
    if RESERVED_PROVIDERS.contains(&words.as_str()) {
        Some(format!("addon_{words}"))
    } else {
        Some(words)
    }
}

/// Talks the addon protocol. No state.
#[derive(Debug, Clone)]
pub struct AddonClient {
    pub timeout_seconds: f64,
    /// What an addon may be: a public server, checked on the address its
    /// name resolves to and on every redirect. An addon URL never gains a
    /// local origin's grant by naming it.
    pub policy: SourcePolicy,
}

impl Default for AddonClient {
    fn default() -> Self {
        Self {
            timeout_seconds: 15.0,
            policy: SourcePolicy::default(),
        }
    }
}

impl AddonClient {
    fn access(&self) -> http::Access {
        http::Access::Public(self.policy.public_only())
    }

    pub fn manifest(&self, transport_url: &str) -> Result<Addon, MediaError> {
        match http::get_addon_json(transport_url, self.timeout_seconds, &self.access())? {
            Value::Object(manifest) => Ok(parse_manifest(transport_url, &manifest)),
            _ => Err(MediaError::upstream(format!(
                "{} is not a Stremio manifest",
                http::redact(transport_url)
            ))),
        }
    }

    pub fn catalog(
        &self,
        addon: &Addon,
        type_name: &str,
        catalog_id: &str,
        extra: &[(String, String)],
    ) -> Result<Vec<MetaPreview>, MediaError> {
        let url = resource_url(addon, "catalog", type_name, catalog_id, extra);
        let Value::Object(payload) =
            http::get_addon_json(&url, self.timeout_seconds, &self.access())?
        else {
            return Err(MediaError::upstream(format!(
                "{} did not return a catalogue object",
                http::redact(&url)
            )));
        };
        // `metas: []` is a catalogue with nothing in it; no `metas`, or one
        // that is not a list, is not a catalogue at all, and is an error --
        // never an empty page, which would be kept as one (`catalog` in the
        // adapter). An entry that is not a title is left out and the rest
        // of the page stands.
        let Some(Value::Array(entries)) = payload.get("metas") else {
            return Err(MediaError::upstream(format!(
                "{} returned no catalogue list",
                http::redact(&url)
            )));
        };
        Ok(entries
            .iter()
            .filter_map(Value::as_object)
            .filter_map(|entry| meta_preview(entry, Some(&addon.id)))
            .collect())
    }

    pub fn meta(
        &self,
        addon: &Addon,
        type_name: &str,
        item_id: &str,
    ) -> Result<Option<Meta>, MediaError> {
        let url = resource_url(addon, "meta", type_name, item_id, &[]);
        let payload = http::get_addon_json(&url, self.timeout_seconds, &self.access())?;
        Ok(payload
            .get("meta")
            .and_then(Value::as_object)
            .and_then(|entry| parse_meta(entry, Some(&addon.id))))
    }

    pub fn streams(
        &self,
        addon: &Addon,
        type_name: &str,
        item_id: &str,
    ) -> Result<Vec<Stream>, MediaError> {
        let url = resource_url(addon, "stream", type_name, item_id, &[]);
        let payload = http::get_addon_json(&url, self.timeout_seconds, &self.access())?;
        let Some(Value::Array(entries)) = payload.get("streams") else {
            return Ok(Vec::new());
        };
        Ok(entries
            .iter()
            .filter_map(Value::as_object)
            .map(|entry| parse_stream(entry, Some(&addon.id)))
            .collect())
    }

    pub fn subtitles(
        &self,
        addon: &Addon,
        type_name: &str,
        item_id: &str,
        extra: &[(String, String)],
    ) -> Result<Vec<Subtitle>, MediaError> {
        let url = resource_url(addon, "subtitles", type_name, item_id, extra);
        let payload = http::get_addon_json(&url, self.timeout_seconds, &self.access())?;
        Ok(parse_subtitles(
            payload.get("subtitles"),
            Some(&addon.id),
            SubtitleSource::Addon,
            Some(&addon.name),
        ))
    }
}

pub fn addons_supporting<'a>(
    addons: &'a [Addon],
    resource: &str,
    type_name: &str,
    item_id: Option<&str>,
) -> Vec<&'a Addon> {
    addons
        .iter()
        .filter(|addon| addon.supports(resource, type_name, item_id))
        .collect()
}
