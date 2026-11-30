//! The service itself: asks YouTube's documented endpoints, asynchronously,
//! with a ledger that stops before the day's quota is spent, a short cache
//! for what was just asked, retries with backoff for what is worth retrying,
//! and a cancel the interface pulls when the user has moved on.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::Notify;

use crate::auth::{self, AccessToken, Credentials};
use crate::error::{self, Bucket, Error, Unavailable};
use crate::model::{self, Channel, Comment, Page, Video, VideoDetail};
use crate::quota::{Call, Ledger, Limits};

/// A request the caller may give up on. Cloned into the request; `cancel`
/// from anywhere ends it with `Error::Cancelled` at its next await.
#[derive(Clone, Default)]
pub struct Cancel {
    flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }

    /// Runs `work` unless and until cancelled.
    pub async fn run<T>(&self, work: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
        if self.is_cancelled() {
            return Err(Error::Cancelled);
        }
        tokio::select! {
            r = work => r,
            () = self.cancelled() => Err(Error::Cancelled),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Endpoints {
    pub api: String,
    pub token: String,
    /// The public channel feeds: `<feeds>?channel_id=UC…`.
    pub feeds: String,
}

impl Endpoints {
    pub fn youtube() -> Self {
        Endpoints {
            api: "https://www.googleapis.com/youtube/v3".into(),
            token: auth::TOKEN_ENDPOINT.into(),
            feeds: "https://www.youtube.com/feeds/videos.xml".into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Retry {
    pub attempts: u32,
    pub first: Duration,
    pub cap: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Retry {
            attempts: 3,
            first: Duration::from_millis(500),
            cap: Duration::from_secs(8),
        }
    }
}

impl Retry {
    /// Exponential, with up to a quarter of jitter so devices that failed
    /// together do not retry together; a server's Retry-After wins.
    pub fn delay(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        if let Some(after) = retry_after {
            return after.min(self.cap);
        }
        let base = self
            .first
            .saturating_mul(1 << attempt.min(16))
            .min(self.cap);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        base + base.mul_f64(f64::from(nanos % 1000) / 4000.0)
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub endpoints: Endpoints,
    pub limits: Limits,
    pub retry: Retry,
    pub timeout: Duration,
    /// How long an answer is reused for the same request. Short: YouTube's
    /// policies allow keeping API data only as long as it stays fresh.
    pub cache_for: Duration,
    /// Atom feeds fetched at once when building the subscription feed.
    pub feed_concurrency: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            endpoints: Endpoints::youtube(),
            limits: Limits::default(),
            retry: Retry::default(),
            timeout: Duration::from_secs(10),
            cache_for: Duration::from_secs(600),
            feed_concurrency: 4,
        }
    }
}

/// Search filters YouTube's search.list takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Order {
    #[default]
    Relevance,
    Date,
    ViewCount,
    Rating,
}

#[derive(Debug, Clone, Default)]
pub struct SearchFilter {
    pub order: Order,
    /// Only live broadcasts happening now.
    pub live_now: bool,
    /// any | short (< 4 min) | medium | long (> 20 min)
    pub duration: Option<&'static str>,
}

/// How many calls went out, per kind, and what came back: the evidence a
/// test or a report reads.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stats {
    pub sent: u32,
    pub cached: u32,
    pub retried: u32,
    pub refreshed: u32,
}

struct State {
    token: Option<(AccessToken, Instant)>,
    ledger: Ledger,
    cache: HashMap<String, (Instant, Vec<u8>)>,
    stats: Stats,
}

pub struct Service {
    http: reqwest::Client,
    config: Config,
    credentials: Credentials,
    state: Mutex<State>,
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn page_param(page: Option<&str>) -> Result<String, Error> {
    match page {
        None => Ok(String::new()),
        Some(p) if model::valid_token(p) => Ok(format!("&pageToken={}", enc(p))),
        Some(_) => Err(Error::Malformed("page token".into())),
    }
}

/// Who a request must be made as.
#[derive(Clone, Copy, PartialEq)]
enum As {
    /// Public data: the API key when there is one, else the account.
    Anyone,
    /// The signed-in account's own data.
    Account,
    /// A change to the account's data: needs the write scope.
    Writer,
}

impl Service {
    pub fn new(config: Config, credentials: Credentials) -> Result<Self, Error> {
        let http = reqwest::Client::builder()
            .timeout(config.timeout)
            .user_agent("YuTube/0.7 (MediaBox)")
            .build()
            .map_err(|e| Error::Network(e.to_string().chars().take(80).collect()))?;
        Ok(Service {
            http,
            state: Mutex::new(State {
                token: None,
                ledger: Ledger::new(config.limits.clone()),
                cache: HashMap::new(),
                stats: Stats::default(),
            }),
            config,
            credentials,
        })
    }

    pub fn signed_in(&self) -> bool {
        self.credentials.signed_in()
    }

    pub fn stats(&self) -> Stats {
        self.state.lock().unwrap().stats.clone()
    }

    pub fn quota_left(&self, bucket: Bucket) -> u32 {
        self.state.lock().unwrap().ledger.left(bucket, unix_now())
    }

    /// A valid access token for the account, refreshed when it is about to
    /// run out (or when `force`, after a 401).
    async fn bearer(&self, force: bool) -> Result<(String, bool), Error> {
        let Credentials::Account {
            client, refresh, ..
        } = &self.credentials
        else {
            return Err(Error::Unavailable(Unavailable::SignedOut));
        };
        if !force {
            let state = self.state.lock().unwrap();
            if let Some((t, at)) = &state.token
                && at.elapsed() + Duration::from_secs(60) < Duration::from_secs(t.expires_in_s)
            {
                return Ok((t.token.clone(), t.write));
            }
        }
        let reply = self
            .http
            .post(&self.config.endpoints.token)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(auth::refresh_form(client, refresh))
            .send()
            .await
            .map_err(transport)?;
        let status = reply.status().as_u16();
        let raw = reply.bytes().await.map_err(transport)?;
        let token = auth::parse_token(status, &raw)?;
        let out = (token.token.clone(), token.write);
        let mut state = self.state.lock().unwrap();
        state.stats.refreshed += 1;
        state.token = Some((token, Instant::now()));
        Ok(out)
    }

    /// One documented API call: `path_query` after the API base. Answers for
    /// reads are cached by the request; writes never are.
    async fn call(
        &self,
        call: Call,
        who: As,
        method: reqwest::Method,
        path_query: &str,
        body: Option<String>,
    ) -> Result<Vec<u8>, Error> {
        let url = format!("{}/{path_query}", self.config.endpoints.api);
        let cacheable = method == reqwest::Method::GET;
        if cacheable {
            let mut state = self.state.lock().unwrap();
            let fresh = state
                .cache
                .get(&url)
                .filter(|(at, _)| at.elapsed() < self.config.cache_for)
                .map(|(_, b)| b.clone());
            if let Some(raw) = fresh {
                state.stats.cached += 1;
                return Ok(raw);
            }
        }
        let api_key = match &self.credentials {
            Credentials::ApiKey(k) => Some(k.clone()),
            Credentials::Account { api_key, .. } => api_key.clone(),
            Credentials::None => None,
        };
        if who == As::Anyone && api_key.is_none() && !self.credentials.signed_in() {
            return Err(Error::Unavailable(Unavailable::NoCredentials));
        }
        if who != As::Anyone && !self.credentials.signed_in() {
            return Err(Error::Unavailable(Unavailable::SignedOut));
        }
        let mut refreshed = false;
        let mut attempt = 0;
        loop {
            self.state.lock().unwrap().ledger.charge(call, unix_now())?;
            let mut request = self.http.request(method.clone(), &url);
            match (&api_key, who) {
                (Some(k), As::Anyone) => request = request.header("x-goog-api-key", k),
                _ => {
                    let (token, write) = self.bearer(false).await?;
                    if who == As::Writer && !write {
                        return Err(Error::Unavailable(Unavailable::WriteScope));
                    }
                    request = request.bearer_auth(token);
                }
            }
            if let Some(b) = &body {
                request = request
                    .header("content-type", "application/json")
                    .body(b.clone());
            }
            self.state.lock().unwrap().stats.sent += 1;
            let outcome = match request.send().await {
                Err(e) => Err(transport(e)),
                Ok(reply) => {
                    let status = reply.status().as_u16();
                    let after = reply
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok())
                        .map(Duration::from_secs);
                    let raw = reply.bytes().await.map_err(transport)?.to_vec();
                    if (200..300).contains(&status) {
                        Ok(raw)
                    } else {
                        let v = serde_json::from_slice(&raw).unwrap_or(serde_json::Value::Null);
                        Err(error::classify(status, &v, after, call.bucket()))
                    }
                }
            };
            match outcome {
                Ok(raw) => {
                    if cacheable {
                        self.state
                            .lock()
                            .unwrap()
                            .cache
                            .insert(url, (Instant::now(), raw.clone()));
                    }
                    return Ok(raw);
                }
                Err(Error::Unauthorized)
                    if !refreshed
                        && self.credentials.signed_in()
                        && (who != As::Anyone || api_key.is_none()) =>
                {
                    refreshed = true;
                    self.bearer(true).await?;
                }
                Err(Error::Quota(bucket)) => {
                    self.state
                        .lock()
                        .unwrap()
                        .ledger
                        .exhaust(bucket, unix_now());
                    return Err(Error::Quota(bucket));
                }
                Err(e) if e.transient() && attempt + 1 < self.config.retry.attempts => {
                    let after = if let Error::RateLimited(a) = e {
                        a
                    } else {
                        None
                    };
                    tokio::time::sleep(self.config.retry.delay(attempt, after)).await;
                    attempt += 1;
                    self.state.lock().unwrap().stats.retried += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn get(
        &self,
        call: Call,
        who: As,
        path_query: &str,
        cancel: &Cancel,
    ) -> Result<Vec<u8>, Error> {
        cancel
            .run(self.call(call, who, reqwest::Method::GET, path_query, None))
            .await
    }

    /// search.list for videos, each then completed with its duration and
    /// views from one videos.list call.
    pub async fn search(
        &self,
        query: &str,
        filter: &SearchFilter,
        page: Option<&str>,
        cancel: &Cancel,
    ) -> Result<Page<Video>, Error> {
        let q: String = query.trim().chars().take(200).collect();
        if q.is_empty() {
            return Ok(Page {
                items: vec![],
                next: None,
                total: Some(0),
            });
        }
        let order = match filter.order {
            Order::Relevance => "relevance",
            Order::Date => "date",
            Order::ViewCount => "viewCount",
            Order::Rating => "rating",
        };
        let mut pq = format!(
            "search?part=snippet&type=video&maxResults=25&order={order}&q={}{}",
            enc(&q),
            page_param(page)?
        );
        if filter.live_now {
            pq += "&eventType=live";
        }
        if let Some(d) = filter
            .duration
            .filter(|d| ["any", "short", "medium", "long"].contains(d))
        {
            pq += &format!("&videoDuration={d}");
        }
        let mut found =
            model::parse_search(&self.get(Call::Search, As::Anyone, &pq, cancel).await?)?;
        self.complete(&mut found.items, cancel).await?;
        Ok(found)
    }

    /// Duration and views for cards, in one videos.list call per 50.
    pub async fn complete(&self, videos: &mut [Video], cancel: &Cancel) -> Result<(), Error> {
        for chunk in videos.chunks_mut(50) {
            let ids: Vec<&str> = chunk.iter().map(|v| v.id.as_str()).collect();
            let details = self.videos(&ids, cancel).await?;
            for v in chunk.iter_mut() {
                if let Some(d) = details.iter().find(|d| d.video.id == v.id) {
                    v.duration_s = d.video.duration_s;
                    v.views = d.video.views;
                    v.live = d.video.live;
                }
            }
        }
        Ok(())
    }

    /// videos.list: what a watch page shows.
    pub async fn videos(&self, ids: &[&str], cancel: &Cancel) -> Result<Vec<VideoDetail>, Error> {
        let ids: Vec<&str> = ids
            .iter()
            .copied()
            .filter(|i| model::valid_video_id(i))
            .take(50)
            .collect();
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let pq = format!(
            "videos?part=snippet,contentDetails,statistics,player,status&maxWidth=1920&maxResults=50&id={}",
            ids.join(",")
        );
        model::parse_videos(&self.get(Call::List, As::Anyone, &pq, cancel).await?)
    }

    pub async fn video(&self, id: &str, cancel: &Cancel) -> Result<VideoDetail, Error> {
        self.videos(&[id], cancel)
            .await?
            .into_iter()
            .next()
            .ok_or(Error::NotFound)
    }

    pub async fn channel(&self, id: &str, cancel: &Cancel) -> Result<Channel, Error> {
        if !model::valid_channel_id(id) {
            return Err(Error::NotFound);
        }
        let pq = format!("channels?part=snippet,statistics,contentDetails&id={id}");
        model::parse_channels(&self.get(Call::List, As::Anyone, &pq, cancel).await?)?
            .into_iter()
            .next()
            .ok_or(Error::NotFound)
    }

    /// A playlist's videos (a channel's uploads, a list of the account's).
    pub async fn playlist(
        &self,
        id: &str,
        page: Option<&str>,
        cancel: &Cancel,
    ) -> Result<Page<Video>, Error> {
        if !model::valid_token(id) {
            return Err(Error::NotFound);
        }
        let pq = format!(
            "playlistItems?part=snippet&maxResults=50&playlistId={}{}",
            enc(id),
            page_param(page)?
        );
        model::parse_playlist_items(&self.get(Call::List, As::Anyone, &pq, cancel).await?)
    }

    /// The channels the signed-in account subscribes to.
    pub async fn subscriptions(
        &self,
        page: Option<&str>,
        cancel: &Cancel,
    ) -> Result<Page<Channel>, Error> {
        let pq = format!(
            "subscriptions?part=snippet&mine=true&maxResults=50&order=alphabetical{}",
            page_param(page)?
        );
        model::parse_subscriptions(&self.get(Call::List, As::Account, &pq, cancel).await?)
    }

    pub async fn comments(
        &self,
        video: &str,
        page: Option<&str>,
        cancel: &Cancel,
    ) -> Result<Page<Comment>, Error> {
        if !model::valid_video_id(video) {
            return Err(Error::NotFound);
        }
        let pq = format!(
            "commentThreads?part=snippet&maxResults=20&order=relevance&textFormat=plainText&videoId={video}{}",
            page_param(page)?
        );
        model::parse_comment_threads(&self.get(Call::List, As::Anyone, &pq, cancel).await?)
    }

    /// The account's own rating of a video: like | dislike | none.
    pub async fn rating(&self, video: &str, cancel: &Cancel) -> Result<&'static str, Error> {
        if !model::valid_video_id(video) {
            return Err(Error::NotFound);
        }
        let raw = cancel
            .run(self.call(
                Call::List,
                As::Account,
                reqwest::Method::GET,
                &format!("videos/getRating?id={video}"),
                None,
            ))
            .await?;
        model::parse_rating(&raw, video)
    }

    /// Like, dislike or clear: a change to the account, made only on the
    /// user's own action.
    pub async fn rate(&self, video: &str, rating: &str, cancel: &Cancel) -> Result<(), Error> {
        if !model::valid_video_id(video) || !["like", "dislike", "none"].contains(&rating) {
            return Err(Error::Malformed("rating".into()));
        }
        let pq = format!("videos/rate?id={video}&rating={rating}");
        cancel
            .run(self.call(
                Call::Write,
                As::Writer,
                reqwest::Method::POST,
                &pq,
                Some(String::new()),
            ))
            .await
            .map(|_| ())
    }

    /// The newest videos of the channels the account subscribes to, from each
    /// channel's public feed: real subscriptions, real uploads, newest
    /// first. This is the Subscriptions page, not YouTube's personal home.
    pub async fn subscription_feed(
        &self,
        max_channels: usize,
        cancel: &Cancel,
    ) -> Result<Vec<Video>, Error> {
        let mut channels = vec![];
        let mut page = None;
        loop {
            let p = self.subscriptions(page.as_deref(), cancel).await?;
            channels.extend(p.items);
            page = p.next;
            if page.is_none() || channels.len() >= max_channels {
                break;
            }
        }
        channels.truncate(max_channels);
        let mut videos = vec![];
        for group in channels.chunks(self.config.feed_concurrency.max(1)) {
            let fetches = group.iter().map(|c| self.channel_feed(&c.id, cancel));
            for r in futures_join(fetches).await {
                // One channel's feed failing leaves the others standing.
                match r {
                    Ok(v) => videos.extend(v),
                    Err(Error::Cancelled) => return Err(Error::Cancelled),
                    Err(_) => {}
                }
            }
        }
        videos.sort_by(|a, b| b.published.cmp(&a.published));
        videos.dedup_by(|a, b| a.id == b.id);
        Ok(videos)
    }

    /// A channel's public Atom feed (no quota; YouTube documents it for push
    /// notifications).
    pub async fn channel_feed(&self, channel: &str, cancel: &Cancel) -> Result<Vec<Video>, Error> {
        if !model::valid_channel_id(channel) {
            return Err(Error::NotFound);
        }
        let url = format!("{}?channel_id={channel}", self.config.endpoints.feeds);
        let work = async {
            let reply = self.http.get(&url).send().await.map_err(transport)?;
            let status = reply.status().as_u16();
            if status != 200 {
                return Err(if status == 404 {
                    Error::NotFound
                } else {
                    Error::Server(status)
                });
            }
            let text = reply.text().await.map_err(transport)?;
            model::parse_channel_feed(&text, channel)
        };
        cancel.run(work).await
    }

    /// What the documented services do not give, said as such.
    pub fn home(&self) -> Result<Page<Video>, Error> {
        Err(Error::Unavailable(Unavailable::PersonalHome))
    }

    pub fn history(&self) -> Result<Page<Video>, Error> {
        Err(Error::Unavailable(Unavailable::WatchHistory))
    }

    pub fn watch_later(&self) -> Result<Page<Video>, Error> {
        Err(Error::Unavailable(Unavailable::WatchLater))
    }

    pub fn related(&self, _video: &str) -> Result<Page<Video>, Error> {
        Err(Error::Unavailable(Unavailable::Related))
    }
}

/// All of a handful of futures, in order (no extra crate for a join).
async fn futures_join<F: Future>(futures: impl Iterator<Item = F>) -> Vec<F::Output> {
    let handles: Vec<_> = futures.map(Box::pin).collect();
    let mut out = Vec::with_capacity(handles.len());
    let mut pending: Vec<_> = handles.into_iter().map(Some).collect();
    let mut results: Vec<Option<F::Output>> = (0..pending.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut done = true;
        for (i, slot) in pending.iter_mut().enumerate() {
            if let Some(f) = slot {
                match f.as_mut().poll(cx) {
                    std::task::Poll::Ready(v) => {
                        results[i] = Some(v);
                        *slot = None;
                    }
                    std::task::Poll::Pending => done = false,
                }
            }
        }
        if done {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    out.extend(
        results
            .into_iter()
            .map(|r| r.expect("every future finished")),
    );
    out
}

fn transport(e: reqwest::Error) -> Error {
    if e.is_timeout() {
        Error::Timeout
    } else {
        // Only the kind: a URL may carry a query, never print it.
        let kind = if e.is_connect() {
            "bağlantı"
        } else if e.is_request() {
            "istek"
        } else if e.is_body() || e.is_decode() {
            "gövde"
        } else {
            "aktarım"
        };
        Error::Network(kind.into())
    }
}
