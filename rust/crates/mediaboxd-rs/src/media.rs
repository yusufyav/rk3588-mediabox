//! Typed client for the local-only Python media worker.

use reqwest::{Client, StatusCode, Url};
use serde_json::{Value, json};
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("gecersiz media worker endpoint'i: {0}")]
    InvalidEndpoint(String),
    #[error("media worker baglanti hatasi: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("media worker HTTP {status}: {body}")]
    Http { status: StatusCode, body: String },
    #[error("media worker gecersiz yanit verdi: {0}")]
    InvalidResponse(String),
}

pub struct MediaClient {
    endpoint: Url,
    client: Client,
    timeout: Duration,
}

/// How the interface's own player runs the sound, for the worker to choose
/// its audio track by and to say what becomes of it: the formats its sound
/// setting passes through as they are (mpv's names), its Dolby Digital
/// encoder (`lavcac3enc`) if on, and the viewer's "Tercih edilen ses dili".
#[derive(Debug, Clone, Default)]
pub struct HereAudio {
    pub passthrough: Vec<String>,
    pub ac3_encode: Option<mediabox_core::Ac3Encode>,
    pub language: Option<String>,
    /// The HDR formats a film can go out in on the display plugged in now
    /// (`OutputOffer::hdr_film_formats`); `None` where the worker's profile
    /// has them itself, and nothing is said.
    pub hdr_formats: Option<Vec<&'static str>>,
}

impl HereAudio {
    fn with(&self, mut body: Value) -> Value {
        body["passthrough"] = json!(self.passthrough);
        body["ac3Encode"] = match &self.ac3_encode {
            Some(encode) => json!({"minChannels": encode.min_channels, "kbps": encode.kbps}),
            None => Value::Null,
        };
        if let Some(language) = &self.language {
            body["language"] = json!(language);
        }
        if let Some(formats) = &self.hdr_formats {
            body["display"] = json!({"hdrFormats": formats});
        }
        body
    }
}

impl MediaClient {
    pub fn new(endpoint: &str, timeout: Duration) -> Result<Self, MediaError> {
        let endpoint =
            Url::parse(endpoint).map_err(|error| MediaError::InvalidEndpoint(error.to_string()))?;
        let loopback = endpoint
            .host_str()
            .and_then(|host| host.parse::<std::net::IpAddr>().ok())
            .is_some_and(|address| address.is_loopback());
        if endpoint.scheme() != "http"
            || !loopback
            || !matches!(endpoint.path(), "" | "/")
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(MediaError::InvalidEndpoint(
                "yalnizca path/query icermeyen loopback http origin kabul edilir".into(),
            ));
        }
        Ok(Self {
            endpoint,
            client: Client::builder().timeout(timeout).build()?,
            timeout,
        })
    }

    /// When a held session must have been answered by, as seconds since the
    /// epoch: a second inside this client's timeout. The worker makes no
    /// session for a request past it -- nobody is waiting for its id, and a
    /// session held by an owner who never learnt of it is never let go.
    fn answer_by(&self) -> f64 {
        let deadline = std::time::SystemTime::now() + self.timeout.saturating_sub(Duration::from_secs(1));
        deadline
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_secs_f64())
            .unwrap_or(0.0)
    }

    pub async fn status(&self) -> Result<Value, MediaError> {
        self.get(&["media", "status"], &[]).await
    }

    pub async fn capabilities(&self) -> Result<Value, MediaError> {
        self.get(&["media", "capabilities"], &[]).await
    }

    pub async fn home(&self) -> Result<Value, MediaError> {
        self.get(&["media", "home"], &[]).await
    }

    pub async fn home_catalogs(&self) -> Result<Value, MediaError> {
        self.get(&["media", "home", "catalogs"], &[]).await
    }

    pub async fn catalog(
        &self,
        media_type: &str,
        id: &str,
        addon_id: Option<&str>,
        limit: Option<u32>,
        extra: &std::collections::BTreeMap<String, String>,
    ) -> Result<Value, MediaError> {
        let limit = limit.map(|value| value.to_string());
        let mut query: Vec<(&str, &str)> = Vec::new();
        if let Some(addon) = addon_id {
            query.push(("addon", addon));
        }
        if let Some(limit) = limit.as_deref() {
            query.push(("limit", limit));
        }
        // The media core reads every other parameter as an extra.
        for (name, value) in extra {
            if name != "addon" && name != "limit" {
                query.push((name.as_str(), value.as_str()));
            }
        }
        self.get(&["media", "catalog", media_type, id], &query)
            .await
    }

    pub async fn meta(&self, media_type: &str, id: &str) -> Result<Value, MediaError> {
        self.get(&["media", "meta", media_type, id], &[]).await
    }

    pub async fn subtitles(
        &self,
        media_type: &str,
        id: &str,
        video_id: Option<&str>,
    ) -> Result<Value, MediaError> {
        let query: Vec<(&str, &str)> = video_id.map(|v| vec![("videoId", v)]).unwrap_or_default();
        self.get(&["media", "subtitles", media_type, id], &query)
            .await
    }

    /// A playing film's external subtitles, ranked; see
    /// `media/subtitles/service.py`.
    pub async fn subtitles_prepare(&self, body: Value) -> Result<Value, MediaError> {
        self.post(&["media", "subtitles", "prepare"], body).await
    }

    /// One of them, fetched by the worker and kept on its loopback.
    /// The direct providers' state, quota included, with no credential.
    pub async fn subtitles_providers(&self) -> Result<Value, MediaError> {
        self.get(&["media", "subtitles", "providers"], &[]).await
    }

    /// OpenSubtitles.com's settings, changed: `key`, `account`, `remove` or
    /// `use`. The worker checks with OpenSubtitles.com and answers the
    /// settings as they now are, with no key or password in them.
    pub async fn opensubtitles(&self, what: &str, body: Value) -> Result<Value, MediaError> {
        self.post(&["media", "subtitles", "opensubtitles", what], body).await
    }

    /// `confirmed` is the viewer's yes to a download of a provider's daily
    /// quota; the worker downloads nothing metered without it.
    pub async fn subtitles_load(&self, session: &str, candidate: &str, confirmed: bool) -> Result<Value, MediaError> {
        self.post(
            &["media", "subtitles", "load"],
            json!({"sessionId": session, "candidate": candidate, "confirmed": confirmed}),
        )
        .await
    }

    /// Start (or continue) working out where a loaded subtitle's lines go.
    pub async fn subtitles_sync(&self, body: Value) -> Result<Value, MediaError> {
        self.post(&["media", "subtitles", "sync"], body).await
    }

    pub async fn subtitles_job(&self, job: &str) -> Result<Value, MediaError> {
        self.get(&["media", "subtitles", "sync", job], &[]).await
    }

    pub async fn library(&self) -> Result<Value, MediaError> {
        self.get(&["media", "library"], &[]).await
    }

    pub async fn library_item(&self, id: &str) -> Result<Value, MediaError> {
        self.get(&["media", "library", id], &[]).await
    }

    pub async fn resolve(&self, stream: Value) -> Result<Value, MediaError> {
        self.post(&["media", "resolve"], json!({"stream": stream}))
            .await
    }

    /// The plan for the interface's own player, which plays the audio track
    /// chosen here.
    pub async fn stream_plan(&self, stream: Value, here: &HereAudio) -> Result<Value, MediaError> {
        self.post(&["media", "plan"], here.with(json!({"stream": stream})))
            .await
    }

    pub async fn session_start_stream(
        &self,
        stream: Value,
        start_seconds: u64,
    ) -> Result<Value, MediaError> {
        self.post(
            &["media", "session"],
            json!({"stream": stream, "startSeconds": start_seconds, "owner": "kodi", "answerBy": self.answer_by()}),
        )
        .await
    }

    pub async fn session_start_at(
        &self,
        url: &str,
        start_seconds: u64,
    ) -> Result<Value, MediaError> {
        self.post(
            &["media", "session"],
            json!({"url": url, "startSeconds": start_seconds, "owner": "kodi", "answerBy": self.answer_by()}),
        )
        .await
    }

    /// A session for the interface's own player, which handles sound itself
    /// by the appliance's sound setting: the core copies the sound rather
    /// than encoding it to AC-3 first (`for_a_player_that_does_its_own_audio`).
    pub async fn session_start_here(
        &self,
        url: Option<&str>,
        stream: Option<Value>,
        start_seconds: u64,
        here: &HereAudio,
    ) -> Result<Value, MediaError> {
        // Held by the player until the control plane lets it go: a paused
        // film reads nothing and still needs its address.
        let mut body = here.with(json!({
            "startSeconds": start_seconds,
            "audio": "player",
            "owner": "player",
            "answerBy": self.answer_by(),
        }));
        match (url, stream) {
            (Some(url), _) => body["url"] = json!(url),
            (None, Some(stream)) => body["stream"] = stream,
            (None, None) => {}
        }
        self.post(&["media", "session"], body).await
    }

    /// A stream the viewer started is playing (`played`: its `playedKey`
    /// from the source column, `watch`: the title's video): the one last
    /// used of it. `account` is the session's account (`account`): a play
    /// begun under another account is not kept.
    /// `order`: its place in the order plays were accepted
    /// (`daemon::tell_played`).
    pub async fn stream_played(&self, watch: &mediabox_core::WatchRef, played: Value, account: Value, order: Value) {
        let body = json!({"watch": watch, "played": played, "account": account, "order": order});
        if let Err(error) = self.post(&["media", "played"], body).await {
            eprintln!("mediaboxd-rs: the stream played was not kept: {error}");
        }
    }

    pub async fn search(&self, query: &str) -> Result<Value, MediaError> {
        self.get(&["media", "search"], &[("q", query)]).await
    }

    pub async fn discover(&self) -> Result<Value, MediaError> {
        self.get(&["media", "discover"], &[]).await
    }

    pub async fn suggest(&self, query: &str) -> Result<Value, MediaError> {
        self.get(&["media", "suggest"], &[("q", query)]).await
    }

    pub async fn inspect(&self, url: &str) -> Result<Value, MediaError> {
        self.post(&["media", "inspect"], json!({"url": url})).await
    }

    pub async fn streams(
        &self,
        media_type: &str,
        id: &str,
        video_id: Option<&str>,
        discovery: Option<&str>,
    ) -> Result<Value, MediaError> {
        let query: Vec<(&str, &str)> = video_id
            .map(|v| ("videoId", v))
            .into_iter()
            .chain(discovery.map(|q| ("query", q)))
            .collect();
        self.get(&["media", "streams", media_type, id], &query).await
    }

    pub async fn account(&self, action: &str, change: Value) -> Result<Value, MediaError> {
        self.post(&["media", "account", action], change).await
    }

    pub async fn content(&self) -> Result<Value, MediaError> {
        self.get(&["media", "content"], &[]).await
    }

    pub async fn content_change(&self, change: Value) -> Result<Value, MediaError> {
        self.post(&["media", "content"], change).await
    }

    pub async fn preset_create(&self, change: Value) -> Result<Value, MediaError> {
        self.post(&["media", "presets"], change).await
    }

    pub async fn preset_select(&self, id: &str, uid: Option<&str>) -> Result<Value, MediaError> {
        self.post(&["media", "presets", "select"], json!({"id": id, "uid": uid}))
            .await
    }

    /// The id in the body: a preset's id is made from its name, and a path
    /// keeps no segment that is `.` or `..`.
    pub async fn preset_delete(&self, id: &str, uid: Option<&str>) -> Result<Value, MediaError> {
        self.post(&["media", "presets", "delete"], json!({"id": id, "uid": uid}))
            .await
    }

    pub async fn watch_state(&self, media_type: &str, id: &str) -> Result<Value, MediaError> {
        self.get(&["media", "state", media_type, id], &[]).await
    }

    /// As [`MediaClient::stream_plan`], for a plain address.
    pub async fn policy(&self, url: &str, here: &HereAudio) -> Result<Value, MediaError> {
        self.post(&["media", "plan"], here.with(json!({"url": url})))
            .await
    }

    /// Where the worker serves this session's bytes.
    ///
    /// The player opens this rather than the source itself: it is built
    /// against the appliance's Rockchip ffmpeg, which carries no TLS and
    /// cannot open the HTTPS link the source actually lives at. The worker
    /// speaks HTTPS and relays, ranges and all.
    pub fn session_url(&self, id: &str) -> String {
        let mut url = self.endpoint.clone();
        url.set_path(&format!("media/session/{id}"));
        url.to_string()
    }

    pub async fn sessions(&self) -> Result<Value, MediaError> {
        self.get(&["media", "session"], &[]).await
    }

    pub async fn session_start(&self, url: &str) -> Result<Value, MediaError> {
        self.post(&["media", "session"], json!({"url": url})).await
    }

    /// The live bytes of one session, still as a streaming response so the
    /// relay above can copy them without buffering a whole film in memory.
    pub async fn session_stream(&self, id: &str) -> Result<reqwest::Response, MediaError> {
        Ok(self
            .client
            .get(self.url(&["media", "session", id])?)
            .send()
            .await?)
    }

    pub async fn session_stop(&self, id: &str) -> Result<Value, MediaError> {
        self.delete(&["media", "session", id]).await
    }

    /// Sign in to a Stremio account, so the box uses that account's addon
    /// collection instead of the default one.
    ///
    /// The credentials are forwarded to the media core over loopback and are
    /// never stored here: what is kept, by the core, is the auth key the login
    /// returns.
    pub async fn login(&self, email: &str, password: &str) -> Result<Value, MediaError> {
        self.post(
            &["media", "login"],
            json!({"email": email, "password": password}),
        )
        .await
    }

    pub async fn logout(&self) -> Result<Value, MediaError> {
        self.post(&["media", "logout"], json!({})).await
    }

    async fn get(&self, path: &[&str], query: &[(&str, &str)]) -> Result<Value, MediaError> {
        let mut url = self.url(path)?;
        url.query_pairs_mut().extend_pairs(query.iter().copied());
        let response = self.client.get(url).send().await?;
        Self::decode(response).await
    }

    async fn post(&self, path: &[&str], body: Value) -> Result<Value, MediaError> {
        let response = self.client.post(self.url(path)?).json(&body).send().await?;
        Self::decode(response).await
    }

    async fn delete(&self, path: &[&str]) -> Result<Value, MediaError> {
        let response = self.client.delete(self.url(path)?).send().await?;
        Self::decode(response).await
    }

    fn url(&self, path: &[&str]) -> Result<Url, MediaError> {
        let mut url = self.endpoint.clone();
        {
            let mut segments = url.path_segments_mut().map_err(|_| {
                MediaError::InvalidEndpoint("origin path segmentlerine donusturulemiyor".into())
            })?;
            segments.clear();
            segments.extend(path);
        }
        Ok(url)
    }

    async fn decode(response: reqwest::Response) -> Result<Value, MediaError> {
        let status = response.status();
        let bytes = response.bytes().await?;
        if !status.is_success() {
            return Err(MediaError::Http {
                status,
                body: String::from_utf8_lossy(&bytes).into_owned(),
            });
        }
        serde_json::from_slice(&bytes)
            .map_err(|error| MediaError::InvalidResponse(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn endpoint_must_be_a_loopback_origin() {
        assert!(MediaClient::new("http://127.0.0.1:8790", Duration::from_secs(1)).is_ok());
        assert!(MediaClient::new("http://192.0.2.1:8790", Duration::from_secs(1)).is_err());
        assert!(MediaClient::new("http://127.0.0.1:8790/media", Duration::from_secs(1)).is_err());
    }

    #[tokio::test]
    async fn search_is_encoded_and_sent_only_to_the_worker() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 2048];
            let size = stream.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..size]);
            assert!(request.starts_with("GET /media/search?q=Dune+Part+Two HTTP/1.1"));
            let body = br#"{"query":"Dune Part Two","rows":[]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
        });
        let client =
            MediaClient::new(&format!("http://{address}"), Duration::from_secs(1)).unwrap();
        let response = client.search("Dune Part Two").await.unwrap();
        assert_eq!(response["query"], "Dune Part Two");
        server.await.unwrap();
    }
}
