//! The Stremio streaming server, used as a resolver rather than as a player
//! (`media/stremio/server.py`).
//!
//! It is the one component that can turn a torrent into an HTTP URL, and that
//! is as far as it goes: MediaBox never hands a magnet link or an info hash
//! to a player, only the URL the server exposes for it. Its transcoding
//! endpoints are not used; transcoding is the policy's decision.

use super::models::{ResolvedStream, Stream, StreamKind};
use crate::error::MediaError;
use crate::http;
use crate::py;
use serde_json::{Map, Value, json};

/// Peer discovery bounds handed to the engine, the server's own defaults.
pub const PEER_SEARCH_MIN: i64 = 40;
pub const PEER_SEARCH_MAX: i64 = 150;

pub(crate) fn is_upstream(error: &MediaError) -> bool {
    error.code == "UPSTREAM_FAILED"
}

#[derive(Debug, Clone, PartialEq)]
pub struct TorrentStats {
    pub info_hash: String,
    pub name: Option<String>,
    pub swarm_size: Option<i64>,
    pub peers: Option<i64>,
    pub connection_tries: Option<i64>,
    pub downloaded: Option<i64>,
    pub download_speed: Option<f64>,
    pub sources: Vec<Map<String, Value>>,
}

impl TorrentStats {
    pub fn as_json(&self) -> Value {
        json!({
            "infoHash": self.info_hash,
            "name": self.name,
            "swarmSize": self.swarm_size,
            "peers": self.peers,
            "connectionTries": self.connection_tries,
            "downloaded": self.downloaded,
            "downloadSpeed": self.download_speed,
            "sources": self.sources.iter().cloned().map(Value::Object).collect::<Vec<_>>(),
        })
    }

    /// True once the engine has actually tried to reach a peer. A tracker or
    /// the DHT answering is a list, not contact; the difference separates "no
    /// seeders" from "outbound BitTorrent is blocked".
    pub fn has_peer_contact(&self) -> bool {
        let nonzero = |value: Option<i64>| value.is_some_and(|v| v != 0);
        nonzero(self.connection_tries) || nonzero(self.peers) || nonzero(self.downloaded)
    }
}

fn shown(value: Option<i64>) -> String {
    py::show(value)
}

/// A small, bounded client for the local streaming server.
#[derive(Debug, Clone)]
pub struct StreamingServer {
    pub base_url: String,
    pub timeout_seconds: f64,
}

impl StreamingServer {
    pub fn new(base_url: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            timeout_seconds: 10.0,
        }
    }

    /// The server's own API: its configured origin only, never a redirect
    /// away from it.
    fn access(&self) -> http::Access {
        http::Access::StreamingServer {
            origin: self.base_url.clone(),
        }
    }

    /// For a resolved stream URL: the server's role for its own media paths,
    /// the public rules for anything else (an addon's direct link).
    fn access_for(&self, url: &str) -> http::Access {
        let own = url.strip_prefix(&self.base_url).is_some_and(|rest| {
            crate::security::streaming_media_path(rest.split('?').next().unwrap_or(""))
        });
        if own {
            self.access()
        } else {
            http::Access::Public(crate::security::SourcePolicy::default())
        }
    }

    pub fn settings(&self) -> Result<Map<String, Value>, MediaError> {
        Ok(
            match http::get_json(
                &format!("{}/settings", self.base_url),
                self.timeout_seconds,
                &self.access(),
            )? {
                Value::Object(map) => map,
                _ => Map::new(),
            },
        )
    }

    pub fn version(&self) -> Result<Option<String>, MediaError> {
        let settings = match self.settings() {
            Ok(settings) => settings,
            Err(error) if is_upstream(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(settings
            .get("values")
            .and_then(|values| values.get("serverVersion"))
            .and_then(Value::as_str)
            .map(str::to_string))
    }

    pub fn reachable(&self) -> Result<bool, MediaError> {
        match self.settings() {
            Ok(_) => Ok(true),
            Err(error) if is_upstream(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Ask the engine to exist. Idempotent on the server's side.
    pub fn create_torrent(&self, info_hash: &str, announce: &[String]) -> Result<(), MediaError> {
        let info_hash = validate_info_hash(info_hash)?;
        let mut sources = vec![format!("dht:{info_hash}")];
        sources.extend(announce.iter().map(|item| {
            if item.starts_with("tracker:") {
                item.clone()
            } else {
                format!("tracker:{item}")
            }
        }));
        let body = json!({
            "torrent": {"infoHash": info_hash},
            "peerSearch": {"sources": sources, "min": PEER_SEARCH_MIN, "max": PEER_SEARCH_MAX},
        });
        match http::post_json(
            &format!("{}/{info_hash}/create", self.base_url),
            &body,
            self.timeout_seconds,
            &self.access(),
        ) {
            Ok(_) => Ok(()),
            // The server answers with an empty body, which is not JSON. That
            // is success, not failure.
            Err(error) if is_upstream(&error) && error.message.contains("did not return JSON") => {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    pub fn torrent_stats(&self, info_hash: &str) -> Result<Option<TorrentStats>, MediaError> {
        let info_hash = validate_info_hash(info_hash)?;
        let payload = match http::get_json(
            &format!("{}/{info_hash}/stats.json", self.base_url),
            self.timeout_seconds,
            &self.access(),
        ) {
            Ok(payload) => payload,
            Err(error) if is_upstream(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let Value::Object(payload) = payload else {
            return Ok(None);
        };
        if payload.is_empty() {
            return Ok(None);
        }
        let sources = match payload.get("sources") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|i| i.as_object().cloned())
                .collect(),
            _ => Vec::new(),
        };
        Ok(Some(TorrentStats {
            name: payload
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string),
            swarm_size: as_int(payload.get("swarmSize")),
            peers: as_int(payload.get("peers")),
            connection_tries: as_int(payload.get("connectionTries")),
            downloaded: as_int(payload.get("downloaded")),
            download_speed: payload.get("downloadSpeed").and_then(Value::as_f64),
            sources,
            info_hash,
        }))
    }

    /// The HTTP URL the engine serves one file of a torrent at.
    pub fn torrent_url(
        &self,
        info_hash: &str,
        file_idx: Option<i64>,
        announce: &[String],
    ) -> Result<String, MediaError> {
        let info_hash = validate_info_hash(info_hash)?;
        let index = file_idx.unwrap_or(0);
        if !(0..=4096).contains(&index) {
            return Err(MediaError::invalid_request("fileIdx is out of range"));
        }
        let mut url = format!("{}/{info_hash}/{index}", self.base_url);
        if !announce.is_empty() {
            let pairs: Vec<(&str, &str)> = announce
                .iter()
                .take(16)
                .map(|item| ("tr", item.as_str()))
                .collect();
            url = format!("{url}?{}", py::urlencode(&pairs));
        }
        Ok(url)
    }

    pub fn youtube_url(&self, yt_id: &str) -> Result<String, MediaError> {
        if yt_id.is_empty() || yt_id.chars().count() > 64 || yt_id.contains(['/', '?', '#', '&']) {
            return Err(MediaError::invalid_request("that is not a YouTube id"));
        }
        Ok(format!("{}/yt/{}", self.base_url, py::quote(yt_id, "")))
    }

    /// Turn a Stremio stream descriptor into something openable.
    pub fn resolve(
        &self,
        stream: &Stream,
        create_torrent: bool,
    ) -> Result<ResolvedStream, MediaError> {
        let present = |value: &Option<String>| {
            value
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        if stream.kind == StreamKind::Url
            && let Some(url) = present(&stream.url)
        {
            return Ok(ResolvedStream {
                stream: stream.clone(),
                url,
                via: "addon".into(),
                ..ResolvedStream::default()
            });
        }
        if stream.kind == StreamKind::Torrent
            && let Some(info_hash) = present(&stream.info_hash)
        {
            let mut notes = Vec::new();
            if create_torrent && let Err(error) = self.create_torrent(&info_hash, &stream.announce)
            {
                if !is_upstream(&error) {
                    return Err(error);
                }
                notes.push(format!(
                    "the engine could not be created: {}",
                    error.message
                ));
            }
            if let Some(stats) = self.torrent_stats(&info_hash)?
                && !stats.has_peer_contact()
            {
                notes.push(format!(
                    "the engine has made no peer contact yet (swarmSize={}, connectionTries={}, downloaded={})",
                    shown(stats.swarm_size),
                    shown(stats.connection_tries),
                    shown(stats.downloaded)
                ));
            }
            return Ok(ResolvedStream {
                stream: stream.clone(),
                url: self.torrent_url(&info_hash, stream.file_idx, &stream.announce)?,
                via: "streaming-server:torrent".into(),
                needs_streaming_server: true,
                notes,
            });
        }
        if stream.kind == StreamKind::Youtube
            && let Some(yt_id) = present(&stream.yt_id)
        {
            return Ok(ResolvedStream {
                stream: stream.clone(),
                url: self.youtube_url(&yt_id)?,
                via: "streaming-server:youtube".into(),
                needs_streaming_server: true,
                notes: Vec::new(),
            });
        }
        Err(MediaError::invalid_request(
            if stream.kind == StreamKind::External {
                "this stream is not playable on the appliance: it only offers a link to another application"
            } else {
                "this stream descriptor offers nothing playable"
            },
        ))
    }

    /// The OpenSubtitles hash and size of a file the server is serving,
    /// asked of the server (the hash reads the file's last 64 KiB, a piece
    /// only the engine knows how to fetch without disturbing playback).
    pub fn opensub_hash(&self, video_url: &str) -> Result<Option<(String, i64)>, MediaError> {
        let url = format!(
            "{}/opensubHash?videoUrl={}",
            self.base_url,
            py::quote(video_url, "")
        );
        let payload = match http::get_json(&url, self.timeout_seconds, &self.access()) {
            Ok(payload) => payload,
            Err(error) if is_upstream(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some(result) = payload.get("result").and_then(Value::as_object) else {
            return Ok(None);
        };
        match (result.get("hash"), result.get("size")) {
            (Some(Value::String(digest)), Some(Value::Number(size))) => {
                Ok(size.as_i64().map(|size| (digest.to_lowercase(), size)))
            }
            _ => Ok(None),
        }
    }

    /// One bounded range request, to see whether a resolved URL answers.
    pub fn probe_reachable(
        &self,
        url: &str,
        timeout_seconds: Option<f64>,
    ) -> Result<(bool, Option<u16>), MediaError> {
        let answered = http::request(
            url,
            &http::Request {
                headers: vec![("Range".into(), "bytes=0-1023".into())],
                timeout_seconds: timeout_seconds
                    .filter(|t| *t > 0.0)
                    .unwrap_or(self.timeout_seconds),
                max_bytes: 4096,
                access: self.access_for(url),
                ..http::Request::default()
            },
        );
        match answered {
            Ok(response) => Ok((response.status < 400, Some(response.status))),
            Err(error) if is_upstream(&error) => Ok((false, None)),
            Err(error) => Err(error),
        }
    }
}

pub fn validate_info_hash(value: &str) -> Result<String, MediaError> {
    let text = py::strip(value).to_lowercase();
    if text.chars().count() != 40 || !text.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(MediaError::invalid_request(
            "infoHash must be 40 hexadecimal characters",
        ));
    }
    Ok(text)
}

/// An int or a float, truncated; a bool or anything else is none.
fn as_int(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(number)) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|f| f.is_finite())
                .map(|f| f.trunc() as i64)
        }),
        _ => None,
    }
}
