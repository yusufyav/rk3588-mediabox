//! The service against a local stand-in for Google's endpoints: what it
//! sends, how often, and what it makes of each kind of answer. The replies
//! here are fixtures; they exist only in this test.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use yutube_service::auth::{Client, Credentials};
use yutube_service::client::{Cancel, Config, Endpoints, Retry, SearchFilter, Service};
use yutube_service::error::{Bucket, Error, Unavailable};

#[derive(Clone)]
struct Reply {
    status: u16,
    body: String,
    delay: Duration,
}

fn ok(body: &str) -> Reply {
    Reply {
        status: 200,
        body: body.into(),
        delay: Duration::ZERO,
    }
}

type Handler = Arc<dyn Fn(&str, &str, &str) -> Reply + Send + Sync>;

/// (method, path+query, the auth header kind) of every request seen.
type Log = Arc<Mutex<Vec<(String, String, String)>>>;

async fn serve(handler: Handler) -> (String, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let log: Log = Arc::default();
    let seen = log.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let handler = handler.clone();
            let seen = seen.clone();
            tokio::spawn(async move {
                loop {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if sock.read(&mut byte).await.unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(byte[0]);
                    }
                    let head = String::from_utf8_lossy(&head).to_string();
                    let mut lines = head.lines();
                    let mut first = lines.next().unwrap().split(' ');
                    let (method, path) = (
                        first.next().unwrap().to_string(),
                        first.next().unwrap().to_string(),
                    );
                    let mut length = 0;
                    let mut auth = "none".to_string();
                    for l in lines {
                        let lower = l.to_ascii_lowercase();
                        if let Some(v) = lower.strip_prefix("content-length:") {
                            length = v.trim().parse().unwrap();
                        }
                        if lower.starts_with("x-goog-api-key:") {
                            auth = "key".into();
                        }
                        if lower.starts_with("authorization: bearer") {
                            auth = l.split(' ').nth(2).unwrap_or("").to_string();
                        }
                    }
                    let mut body = vec![0u8; length];
                    sock.read_exact(&mut body).await.unwrap();
                    seen.lock()
                        .unwrap()
                        .push((method.clone(), path.clone(), auth.clone()));
                    let r = handler(&method, &path, &auth);
                    tokio::time::sleep(r.delay).await;
                    let out = format!(
                        "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                        r.status,
                        r.body.len(),
                        r.body
                    );
                    if sock.write_all(out.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (base, log)
}

fn config(base: &str) -> Config {
    Config {
        endpoints: Endpoints {
            api: format!("{base}/youtube/v3"),
            token: format!("{base}/token"),
            feeds: format!("{base}/feeds/videos.xml"),
        },
        retry: Retry {
            attempts: 3,
            first: Duration::from_millis(10),
            cap: Duration::from_millis(50),
        },
        timeout: Duration::from_secs(2),
        ..Config::default()
    }
}

fn account() -> Credentials {
    Credentials::Account {
        client: Client {
            id: "client".into(),
            secret: None,
        },
        refresh: "refresh".into(),
        api_key: None,
    }
}

const SEARCH: &str = r#"{"nextPageToken":"CBkQAA","pageInfo":{"totalResults":1000},"items":[
 {"id":{"videoId":"aaaaaaaaaaa"},"snippet":{"title":"Rock &amp; Roll","channelId":"UCaaaaaaaaaaaaaaaaaaaaaa","channelTitle":"A","publishedAt":"2026-11-01T00:00:00Z","liveBroadcastContent":"none","thumbnails":{"high":{"url":"https://i.ytimg.com/vi/aaaaaaaaaaa/hqdefault.jpg","width":480,"height":360}}}},
 {"id":{"videoId":"bad"},"snippet":{"title":"broken id"}},
 {"id":{"videoId":"bbbbbbbbbbb"},"snippet":{"title":"Two","channelId":"UCbbbbbbbbbbbbbbbbbbbbbb","channelTitle":"B","publishedAt":"2026-11-02T00:00:00Z","thumbnails":{"high":{"url":"https://evil.example/x.jpg"}}}}]}"#;

const VIDEOS: &str = r#"{"items":[
 {"id":"aaaaaaaaaaa","snippet":{"title":"Rock &amp; Roll","channelId":"UCaaaaaaaaaaaaaaaaaaaaaa"},"contentDetails":{"duration":"PT1H2M3S"},"statistics":{"viewCount":"12345"},"status":{"embeddable":true},"player":{"embedWidth":"480","embedHeight":"270"}},
 {"id":"bbbbbbbbbbb","snippet":{"title":"Two","liveBroadcastContent":"live"},"contentDetails":{"duration":"P0D"},"statistics":{"viewCount":"7"}}]}"#;

const TOKEN: &str = r#"{"access_token":"fresh","token_type":"Bearer","expires_in":3600,"scope":"https://www.googleapis.com/auth/youtube.readonly"}"#;

fn route(path: &str) -> Reply {
    if path.starts_with("/youtube/v3/search") {
        ok(SEARCH)
    } else if path.starts_with("/youtube/v3/videos") {
        ok(VIDEOS)
    } else {
        Reply {
            status: 404,
            body: "{}".into(),
            delay: Duration::ZERO,
        }
    }
}

#[tokio::test]
async fn a_search_is_typed_checked_completed_and_then_cached() {
    let (base, log) = serve(Arc::new(|_, p, _| route(p))).await;
    let svc = Service::new(config(&base), Credentials::ApiKey("k".into())).unwrap();
    let page = svc
        .search(
            "rock & roll",
            &SearchFilter::default(),
            None,
            &Cancel::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        page.items.len(),
        2,
        "the entry with a broken id is left out"
    );
    let a = &page.items[0];
    assert_eq!(
        (a.title.as_str(), a.duration_s, a.views),
        ("Rock & Roll", Some(3723), Some(12345))
    );
    assert!(
        page.items[1].thumbnail.is_none(),
        "a picture from another host is not taken"
    );
    assert_eq!(page.next.as_deref(), Some("CBkQAA"));
    {
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert!(log[0].1.contains("q=rock%20%26%20roll"));
        assert!(
            log.iter().all(|r| r.2 == "key"),
            "the key goes in a header, never the URL"
        );
        assert!(!log[0].1.contains("key="));
    }
    svc.search(
        "rock & roll",
        &SearchFilter::default(),
        None,
        &Cancel::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        log.lock().unwrap().len(),
        2,
        "the same search again is answered from the cache"
    );
    assert_eq!(svc.quota_left(Bucket::Search), 99);
    assert_eq!(svc.quota_left(Bucket::Units), 9_999);
}

#[tokio::test]
async fn an_expired_token_is_refreshed_once_and_the_call_repeated() {
    let issued = Arc::new(Mutex::new(0));
    let (base, log) = serve(Arc::new(move |_, p, auth| {
        if p == "/token" {
            let mut n = issued.lock().unwrap();
            *n += 1;
            // The first token Google hands out is already dead by the time it is used.
            if *n == 1 {
                ok(&TOKEN.replace("fresh", "stale"))
            } else {
                ok(TOKEN)
            }
        } else if auth != "fresh" {
            Reply {
                status: 401,
                body: "{}".into(),
                delay: Duration::ZERO,
            }
        } else {
            route(p)
        }
    }))
    .await;
    let svc = Service::new(config(&base), account()).unwrap();
    let d = svc.video("aaaaaaaaaaa", &Cancel::new()).await.unwrap();
    assert!(d.embeddable);
    assert_eq!(d.aspect, Some(480.0 / 270.0));
    assert_eq!(svc.stats().refreshed, 2);
    let seen: Vec<(String, String)> = log
        .lock()
        .unwrap()
        .iter()
        .map(|r| (r.1.clone(), r.2.clone()))
        .collect();
    let kinds: Vec<&str> = seen
        .iter()
        .map(|(p, a)| if p == "/token" { "token" } else { a.as_str() })
        .collect();
    assert_eq!(kinds, ["token", "stale", "token", "fresh"]);
}

#[tokio::test]
async fn a_revoked_session_says_sign_in_again() {
    let (base, _) = serve(Arc::new(|_, p, _| {
        if p == "/token" {
            Reply {
                status: 400,
                body: r#"{"error":"invalid_grant"}"#.into(),
                delay: Duration::ZERO,
            }
        } else {
            route(p)
        }
    }))
    .await;
    let svc = Service::new(config(&base), account()).unwrap();
    assert_eq!(
        svc.subscriptions(None, &Cancel::new()).await.unwrap_err(),
        Error::SignedOut
    );
}

#[tokio::test]
async fn server_errors_are_retried_with_backoff_and_then_given_up() {
    let n = Arc::new(Mutex::new(0));
    let count = n.clone();
    let (base, _) = serve(Arc::new(move |_, p, _| {
        let mut c = count.lock().unwrap();
        *c += 1;
        if *c <= 2 {
            Reply {
                status: 503,
                body: "{}".into(),
                delay: Duration::ZERO,
            }
        } else {
            route(p)
        }
    }))
    .await;
    let svc = Service::new(config(&base), Credentials::ApiKey("k".into())).unwrap();
    svc.video("aaaaaaaaaaa", &Cancel::new()).await.unwrap();
    assert_eq!(svc.stats().retried, 2);

    let (base, log) = serve(Arc::new(|_, _, _| Reply {
        status: 500,
        body: "{}".into(),
        delay: Duration::ZERO,
    }))
    .await;
    let svc = Service::new(config(&base), Credentials::ApiKey("k".into())).unwrap();
    assert_eq!(
        svc.video("aaaaaaaaaaa", &Cancel::new()).await.unwrap_err(),
        Error::Server(500)
    );
    assert_eq!(log.lock().unwrap().len(), 3, "three attempts, no more");
}

#[tokio::test]
async fn a_spent_quota_stops_further_calls_without_asking_youtube() {
    let (base, log) = serve(Arc::new(|_, _, _| Reply {
        status: 403,
        body: r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#.into(),
        delay: Duration::ZERO,
    }))
    .await;
    let svc = Service::new(config(&base), Credentials::ApiKey("k".into())).unwrap();
    let c = Cancel::new();
    assert_eq!(
        svc.search("x", &SearchFilter::default(), None, &c)
            .await
            .unwrap_err(),
        Error::Quota(Bucket::Search)
    );
    assert_eq!(
        svc.search("y", &SearchFilter::default(), None, &c)
            .await
            .unwrap_err(),
        Error::Quota(Bucket::Search)
    );
    assert_eq!(
        log.lock().unwrap().len(),
        1,
        "the second search never left the device"
    );
    assert_eq!(svc.quota_left(Bucket::Search), 0);
}

#[tokio::test]
async fn a_cancelled_request_ends_at_once() {
    let (base, _) = serve(Arc::new(|_, p, _| Reply {
        delay: Duration::from_secs(5),
        ..route(p)
    }))
    .await;
    let svc = Arc::new(Service::new(config(&base), Credentials::ApiKey("k".into())).unwrap());
    let cancel = Cancel::new();
    let c = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        c.cancel();
    });
    let t = Instant::now();
    assert_eq!(
        svc.video("aaaaaaaaaaa", &cancel).await.unwrap_err(),
        Error::Cancelled
    );
    assert!(
        t.elapsed() < Duration::from_millis(500),
        "{:?}",
        t.elapsed()
    );
}

#[tokio::test]
async fn the_subscription_feed_is_the_accounts_channels_newest_first() {
    let feed = |cid: &str, vid: &str, at: &str| {
        format!(
            r#"<feed><title>Ch {cid}</title><entry><yt:videoId>{vid}</yt:videoId><yt:channelId>{cid}</yt:channelId><title>V {vid}</title><published>{at}</published><author><name>Ch</name></author><media:group><media:thumbnail url="https://i.ytimg.com/vi/{vid}/hqdefault.jpg" width="480" height="360"/><media:statistics views="5"/></media:group></entry></feed>"#
        )
    };
    let (a, b) = ("UCaaaaaaaaaaaaaaaaaaaaaa", "UCbbbbbbbbbbbbbbbbbbbbbb");
    let fa = feed(a, "aaaaaaaaaaa", "2026-11-01T00:00:00+00:00");
    let fb = feed(b, "bbbbbbbbbbb", "2026-11-20T00:00:00+00:00");
    let (base, log) = serve(Arc::new(move |_, p, _| {
        if p == "/token" {
            ok(TOKEN)
        } else if p.starts_with("/youtube/v3/subscriptions") {
            ok(&format!(
                r#"{{"items":[{{"snippet":{{"title":"A","resourceId":{{"channelId":"{a}"}}}}}},{{"snippet":{{"title":"B","resourceId":{{"channelId":"{b}"}}}}}}]}}"#
            ))
        } else if p.ends_with(a) {
            ok(&fa)
        } else if p.ends_with(b) {
            ok(&fb)
        } else {
            route(p)
        }
    }))
    .await;
    let svc = Service::new(config(&base), account()).unwrap();
    let v = svc.subscription_feed(100, &Cancel::new()).await.unwrap();
    assert_eq!(
        v.iter().map(|v| v.id.as_str()).collect::<Vec<_>>(),
        ["bbbbbbbbbbb", "aaaaaaaaaaa"]
    );
    assert_eq!(v[0].views, Some(5));
    assert!(v[0].thumbnail.is_some());
    let log = log.lock().unwrap();
    assert!(
        log.iter()
            .any(|r| r.1.contains("mine=true") && r.2 == "fresh")
    );
}

#[tokio::test]
async fn what_youtube_does_not_give_is_said_and_nothing_is_sent() {
    let (base, log) = serve(Arc::new(|_, p, _| route(p))).await;
    let svc = Service::new(config(&base), Credentials::None).unwrap();
    let c = Cancel::new();
    assert_eq!(
        svc.home().unwrap_err(),
        Error::Unavailable(Unavailable::PersonalHome)
    );
    assert_eq!(
        svc.history().unwrap_err(),
        Error::Unavailable(Unavailable::WatchHistory)
    );
    assert_eq!(
        svc.watch_later().unwrap_err(),
        Error::Unavailable(Unavailable::WatchLater)
    );
    assert_eq!(
        svc.related("aaaaaaaaaaa").unwrap_err(),
        Error::Unavailable(Unavailable::Related)
    );
    assert_eq!(
        svc.search("x", &SearchFilter::default(), None, &c)
            .await
            .unwrap_err(),
        Error::Unavailable(Unavailable::NoCredentials)
    );
    assert_eq!(
        svc.subscriptions(None, &c).await.unwrap_err(),
        Error::Unavailable(Unavailable::SignedOut)
    );
    let key_only = Service::new(config(&base), Credentials::ApiKey("k".into())).unwrap();
    assert_eq!(
        key_only.rate("aaaaaaaaaaa", "like", &c).await.unwrap_err(),
        Error::Unavailable(Unavailable::SignedOut)
    );
    assert!(log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_read_only_session_cannot_like() {
    let (base, log) = serve(Arc::new(
        |_, p, _| if p == "/token" { ok(TOKEN) } else { route(p) },
    ))
    .await;
    let svc = Service::new(config(&base), account()).unwrap();
    assert_eq!(
        svc.rate("aaaaaaaaaaa", "like", &Cancel::new())
            .await
            .unwrap_err(),
        Error::Unavailable(Unavailable::WriteScope)
    );
    assert!(log.lock().unwrap().iter().all(|r| !r.1.contains("rate")));
}
