//! Normalized Stremio types (`media/stremio/models.py`).
//!
//! These are the shapes the rest of MediaBox sees, not the wire format: an
//! addon may send anything, and an interface must not have to know which
//! addon it came from. Each `as_json` writes the reference's keys in the
//! reference's order.

use serde_json::{Map, Value, json};

fn strings(items: &[String]) -> Value {
    Value::Array(items.iter().cloned().map(Value::String).collect())
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AddonCatalog {
    pub kind: String,
    pub id: String,
    pub name: Option<String>,
    /// Extra properties the catalogue accepts, e.g. `search`, `genre`, `skip`.
    pub extra_supported: Vec<String>,
    pub extra_required: Vec<String>,
    /// The values an extra can take, where the manifest lists them.
    pub extra_options: Vec<(String, Vec<String>)>,
}

impl AddonCatalog {
    pub fn supports_search(&self) -> bool {
        self.extra_supported.iter().any(|name| name == "search")
    }

    pub fn options_for(&self, name: &str) -> &[String] {
        self.extra_options
            .iter()
            .find(|(extra, _)| extra == name)
            .map_or(&[], |(_, options)| options.as_slice())
    }

    pub fn as_json(&self) -> Value {
        json!({
            "type": self.kind,
            "id": self.id,
            "name": self.name,
            "extraSupported": strings(&self.extra_supported),
            "extraRequired": strings(&self.extra_required),
        })
    }
}

/// One installed addon and what it can answer.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Addon {
    pub transport_url: String,
    pub base_url: String,
    pub id: String,
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    /// The manifest's `logo`: the addon's picture where its catalogues and
    /// streams are listed in the settings.
    pub logo: Option<String>,
    pub resources: Vec<String>,
    pub types: Vec<String>,
    pub id_prefixes: Vec<String>,
    pub catalogs: Vec<AddonCatalog>,
    /// Per-resource overrides, when the manifest gives a resource its own
    /// `types` / `idPrefixes` instead of inheriting the manifest's.
    pub resource_types: Vec<(String, Vec<String>)>,
    pub resource_id_prefixes: Vec<(String, Vec<String>)>,
}

fn lookup<'a>(table: &'a [(String, Vec<String>)], key: &str) -> Option<&'a [String]> {
    table
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, values)| values.as_slice())
}

impl Addon {
    pub fn supports(&self, resource: &str, type_name: &str, item_id: Option<&str>) -> bool {
        if !self.resources.iter().any(|r| r == resource) {
            return false;
        }
        let types = lookup(&self.resource_types, resource).unwrap_or(&self.types);
        if !types.is_empty() && !types.iter().any(|t| t == type_name) {
            return false;
        }
        let prefixes = lookup(&self.resource_id_prefixes, resource).unwrap_or(&self.id_prefixes);
        if let Some(item_id) = item_id.filter(|id| !id.is_empty())
            && !prefixes.is_empty()
            && !prefixes.iter().any(|p| item_id.starts_with(p.as_str()))
        {
            return false;
        }
        true
    }

    pub fn as_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "version": self.version,
            "description": self.description,
            "transportUrl": self.transport_url,
            "resources": strings(&self.resources),
            "types": strings(&self.types),
            "idPrefixes": strings(&self.id_prefixes),
            "catalogs": self.catalogs.iter().map(AddonCatalog::as_json).collect::<Vec<_>>(),
        })
    }
}

/// A catalogue entry: enough to draw a row, not enough to play anything.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MetaPreview {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub poster: Option<String>,
    pub background: Option<String>,
    pub logo: Option<String>,
    pub description: Option<String>,
    pub release_info: Option<String>,
    pub imdb_rating: Option<String>,
    pub genres: Vec<String>,
    pub addon_id: Option<String>,
    pub runtime: Option<String>,
    pub cast: Vec<String>,
    pub director: Vec<String>,
    pub trailer: Option<String>,
}

impl MetaPreview {
    pub fn as_json(&self) -> Value {
        json!({
            "id": self.id,
            "type": self.kind,
            "name": self.name,
            "poster": self.poster,
            "background": self.background,
            "logo": self.logo,
            "description": self.description,
            "releaseInfo": self.release_info,
            "imdbRating": self.imdb_rating,
            "genres": strings(&self.genres),
            "addonId": self.addon_id,
            "runtime": self.runtime,
            "cast": strings(&self.cast),
            "director": strings(&self.director),
            "trailer": self.trailer,
        })
    }
}

/// One episode / chapter of a series-like item.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Video {
    pub id: String,
    pub title: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub released: Option<String>,
    pub overview: Option<String>,
    pub thumbnail: Option<String>,
}

impl Video {
    pub fn with_id(id: &str) -> Self {
        Self {
            id: id.to_string(),
            ..Self::default()
        }
    }

    pub fn as_json(&self) -> Value {
        json!({
            "id": self.id,
            "title": self.title,
            "season": self.season,
            "episode": self.episode,
            "released": self.released,
            "overview": self.overview,
            "thumbnail": self.thumbnail,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Meta {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub poster: Option<String>,
    pub background: Option<String>,
    pub logo: Option<String>,
    pub description: Option<String>,
    pub release_info: Option<String>,
    pub runtime: Option<String>,
    pub imdb_rating: Option<String>,
    pub genres: Vec<String>,
    pub cast: Vec<String>,
    pub director: Vec<String>,
    pub writer: Vec<String>,
    pub videos: Vec<Video>,
    /// The title's trailer, as a YouTube id.
    pub trailer: Option<String>,
    pub addon_id: Option<String>,
}

impl Meta {
    pub fn as_json(&self) -> Value {
        json!({
            "id": self.id,
            "type": self.kind,
            "name": self.name,
            "poster": self.poster,
            "background": self.background,
            "logo": self.logo,
            "description": self.description,
            "releaseInfo": self.release_info,
            "runtime": self.runtime,
            "imdbRating": self.imdb_rating,
            "genres": strings(&self.genres),
            "cast": strings(&self.cast),
            "director": strings(&self.director),
            "writer": strings(&self.writer),
            "trailer": self.trailer,
            "videos": self.videos.iter().map(Video::as_json).collect::<Vec<_>>(),
            "addonId": self.addon_id,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamKind {
    /// A playable URL the addon supplies directly.
    Url,
    /// A torrent, which only the streaming server can turn into a URL.
    Torrent,
    Youtube,
    /// A link into somebody else's app or website. Never playable here.
    External,
    #[default]
    Unknown,
}

impl StreamKind {
    pub fn value(self) -> &'static str {
        match self {
            StreamKind::Url => "url",
            StreamKind::Torrent => "torrent",
            StreamKind::Youtube => "youtube",
            StreamKind::External => "external",
            StreamKind::Unknown => "unknown",
        }
    }
}

/// One way to watch one item, as the addon described it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Stream {
    pub kind: StreamKind,
    pub addon_id: Option<String>,
    /// The addon's display name, filled in by whoever asked the addon.
    pub addon_name: Option<String>,
    /// Where that addon sits in the person's collection, from zero.
    pub addon_order: Option<i64>,
    /// Which installation of an addon sent it, the same whatever the
    /// collection's order or the name the account gives the addon: its
    /// address's mark (`adapter::address_mark`).
    pub addon_key: Option<String>,
    pub name: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub url: Option<String>,
    pub info_hash: Option<String>,
    pub file_idx: Option<i64>,
    pub yt_id: Option<String>,
    pub external_url: Option<String>,
    pub announce: Vec<String>,
    pub behavior_hints: Map<String, Value>,
    /// Subtitles the addon attached to this very stream.
    pub subtitles: Vec<Subtitle>,
}

impl Stream {
    /// A stable id for this stream, used for ranking tiebreaks and logs.
    pub fn identity(&self) -> String {
        fn present(value: &Option<String>) -> Option<&str> {
            value.as_deref().filter(|v| !v.is_empty())
        }
        if self.kind == StreamKind::Url
            && let Some(url) = present(&self.url)
        {
            return format!("url:{url}");
        }
        if self.kind == StreamKind::Torrent
            && let Some(hash) = present(&self.info_hash)
        {
            let index = self
                .file_idx
                .map_or_else(|| "-".to_string(), |i| i.to_string());
            return format!("torrent:{hash}:{index}");
        }
        if self.kind == StreamKind::Youtube
            && let Some(id) = present(&self.yt_id)
        {
            return format!("yt:{id}");
        }
        if let Some(external) = present(&self.external_url) {
            return format!("external:{external}");
        }
        format!(
            "unknown:{}",
            present(&self.name).or(present(&self.title)).unwrap_or("")
        )
    }

    pub fn is_playable(&self) -> bool {
        matches!(
            self.kind,
            StreamKind::Url | StreamKind::Torrent | StreamKind::Youtube
        )
    }

    pub fn as_json(&self) -> Value {
        json!({
            "kind": self.kind.value(),
            "identity": self.identity(),
            "addonId": self.addon_id,
            "addonName": self.addon_name,
            "addonOrder": self.addon_order,
            "addonKey": self.addon_key,
            "name": self.name,
            "title": self.title,
            "description": self.description,
            "url": self.url,
            "infoHash": self.info_hash,
            "fileIdx": self.file_idx,
            "ytId": self.yt_id,
            "externalUrl": self.external_url,
            "behaviorHints": Value::Object(self.behavior_hints.clone()),
            "playable": self.is_playable(),
            "subtitles": self.subtitles.iter().map(Subtitle::as_wire).collect::<Vec<_>>(),
        })
    }
}

/// A stream turned into something ffprobe and a player can open.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ResolvedStream {
    pub stream: Stream,
    pub url: String,
    pub via: String,
    /// True when the streaming server has to stay up for this URL to work.
    pub needs_streaming_server: bool,
    pub notes: Vec<String>,
}

impl ResolvedStream {
    pub fn as_json(&self) -> Value {
        json!({
            "stream": self.stream.as_json(),
            "url": self.url,
            "via": self.via,
            "needsStreamingServer": self.needs_streaming_server,
            "notes": strings(&self.notes),
        })
    }
}

/// Where an external subtitle came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SubtitleSource {
    /// `stream.subtitles` on the stream descriptor.
    Stream,
    /// A subtitle addon's `/subtitles/` answer.
    #[default]
    Addon,
    /// A subtitle provider the media core asks itself.
    Provider,
    /// A file on the appliance.
    Local,
}

impl SubtitleSource {
    pub fn value(self) -> &'static str {
        match self {
            SubtitleSource::Stream => "stream_external",
            SubtitleSource::Addon => "addon_external",
            SubtitleSource::Provider => "provider_external",
            SubtitleSource::Local => "local",
        }
    }
}

/// A search result's own metadata, as the provider wrote it.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderDetails {
    pub subtitle_id: Option<String>,
    pub file_id: Option<i64>,
    pub release: Option<String>,
    pub fps: Option<f64>,
    pub nb_cd: Option<i64>,
    pub files: i64,
    pub hearing_impaired: bool,
    pub foreign_parts_only: bool,
    pub from_trusted: bool,
    pub ratings: Option<f64>,
    pub download_count: Option<i64>,
    pub ai_translated: bool,
    pub machine_translated: bool,
}

impl Default for ProviderDetails {
    fn default() -> Self {
        Self {
            subtitle_id: None,
            file_id: None,
            release: None,
            fps: None,
            nb_cd: None,
            files: 1,
            hearing_impaired: false,
            foreign_parts_only: false,
            from_trusted: false,
            ratings: None,
            download_count: None,
            ai_translated: false,
            machine_translated: false,
        }
    }
}

impl ProviderDetails {
    pub fn as_json(&self) -> Value {
        json!({
            "subtitleId": self.subtitle_id,
            "fileId": self.file_id,
            "release": self.release,
            "fps": self.fps,
            "nbCd": self.nb_cd,
            "files": self.files,
            "hearingImpaired": self.hearing_impaired,
            "foreignPartsOnly": self.foreign_parts_only,
            "fromTrusted": self.from_trusted,
            "ratings": self.ratings,
            "downloadCount": self.download_count,
            "aiTranslated": self.ai_translated,
            "machineTranslated": self.machine_translated,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Subtitle {
    pub id: String,
    pub url: String,
    pub language: Option<String>,
    pub addon_id: Option<String>,
    pub source: SubtitleSource,
    /// What the addon calls it: a release name, a provider, "Forced".
    pub label: Option<String>,
    /// The addon said this was matched to the file by its hash.
    pub hash_match: bool,
    pub provider: Option<String>,
    pub provider_name: Option<String>,
    pub details: Option<ProviderDetails>,
}

impl Subtitle {
    pub fn as_json(&self) -> Value {
        json!({
            "id": self.id,
            "url": self.url,
            "language": self.language,
            "addonId": self.addon_id,
            "source": self.source.value(),
            "label": self.label,
            "hashMatch": self.hash_match,
            "provider": self.provider,
            "providerName": self.provider_name,
            "details": self.details.as_ref().map(ProviderDetails::as_json),
        })
    }

    /// The Stremio shape, for putting back on a stream descriptor.
    pub fn as_wire(&self) -> Value {
        let mut wire = json!({"id": self.id, "url": self.url, "lang": self.language});
        if let Some(label) = self.label.as_deref().filter(|l| !l.is_empty()) {
            wire["label"] = Value::String(label.to_string());
        }
        wire
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SessionStatus {
    pub authenticated: bool,
    pub user_id: Option<String>,
    pub email: Option<String>,
    /// None: no list has been read yet, which is not none installed.
    pub addon_count: Option<usize>,
    pub streaming_server_reachable: bool,
    pub streaming_server_version: Option<String>,
    pub api_reachable: bool,
    pub notes: Vec<String>,
    /// The picture the account has on Stremio, when it has one.
    pub avatar: Option<String>,
    /// Whether it outlives this process (`SessionStore::saved`). Told only
    /// when it does not.
    pub saved: bool,
    /// Whether it is what was known before, the read asked for having not
    /// come back yet. Told only when it is.
    pub pending: bool,
}

impl SessionStatus {
    pub fn as_json(&self) -> Value {
        let mut status = json!({
            "authenticated": self.authenticated,
            "userId": self.user_id,
            "email": self.email,
            "avatar": self.avatar,
            "addonCount": self.addon_count,
            "streamingServer": {
                "reachable": self.streaming_server_reachable,
                "version": self.streaming_server_version,
            },
            "apiReachable": self.api_reachable,
            "notes": strings(&self.notes),
        });
        if !self.saved {
            status["sessionSaved"] = Value::Bool(false);
        }
        if self.pending {
            status["pending"] = Value::Bool(true);
        }
        status
    }
}
