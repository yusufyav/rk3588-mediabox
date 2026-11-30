//! Asks the real YouTube, through the service layer, with what the device
//! already holds (the owner's OAuth client and the saved session, or an API
//! key): the evidence that the native core gets live data. Prints counts,
//! ids, titles and quota -- never a token, key or the account's own lists.
//!
//!   yutube-probe [--config F] [--session F] search <query>... | video <id> | subs | feed | home
use std::path::PathBuf;
use std::time::Instant;

use serde_json::json;
use yutube_service::auth::Credentials;
use yutube_service::error::Bucket;
use yutube_service::{Cancel, Config, SearchFilter, Service};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut take = |flag: &str, default: &str| -> PathBuf {
        match args.iter().position(|a| a == flag) {
            Some(i) if i + 1 < args.len() => {
                let v = args.remove(i + 1);
                args.remove(i);
                PathBuf::from(v)
            }
            _ => PathBuf::from(default),
        }
    };
    let config = take("--config", "/etc/mediabox/yutube-google-oauth.conf");
    let session = take("--session", "/var/lib/mediabox-yutube/account.json");
    let creds = Credentials::from_device(&config, &session);
    println!("{}", json!({"credentials": format!("{creds:?}")}));
    let svc = Service::new(Config::default(), creds).expect("http client");
    let cancel = Cancel::new();
    let t = Instant::now();
    let out = match args.first().map(String::as_str) {
        Some("search") => {
            let q = args[1..].join(" ");
            match svc
                .search(&q, &SearchFilter::default(), None, &cancel)
                .await
            {
                Ok(p) => json!({
                    "query": q,
                    "total": p.total,
                    "next_page": p.next.is_some(),
                    "count": p.items.len(),
                    "items": p.items.iter().take(8).map(|v| json!({
                        "id": v.id, "title": v.title, "channel": v.channel_title,
                        "published": v.published, "duration_s": v.duration_s, "views": v.views,
                        "live": format!("{:?}", v.live), "thumb": v.thumbnail.as_ref().map(|t| format!("{}x{}", t.width, t.height)),
                    })).collect::<Vec<_>>(),
                }),
                Err(e) => json!({"query": q, "error": e.to_string(), "kind": format!("{e:?}")}),
            }
        }
        Some("video") => match svc.video(&args[1], &cancel).await {
            Ok(d) => {
                json!({"id": d.video.id, "title": d.video.title, "channel": d.video.channel_title,
                "duration_s": d.video.duration_s, "views": d.video.views, "likes": d.likes,
                "comments": d.comments, "embeddable": d.embeddable, "aspect": d.aspect,
                "playback_native": yutube_service::playback::resolve(&d, 0, yutube_service::playback::Want::Native, Default::default()).map(|_| ()).map_err(|e| e.to_string()).err(),
                "playback_embedded": format!("{:?}", yutube_service::playback::resolve(&d, 0, yutube_service::playback::Want::Embedded, Default::default()))})
            }
            Err(e) => json!({"error": e.to_string()}),
        },
        // The account's subscriptions are its own: only how many.
        Some("subs") => match svc.subscriptions(None, &cancel).await {
            Ok(p) => json!({"subscriptions_first_page": p.items.len(), "total": p.total}),
            Err(e) => json!({"error": e.to_string(), "kind": format!("{e:?}")}),
        },
        Some("feed") => match svc.subscription_feed(50, &cancel).await {
            Ok(v) => {
                json!({"feed_videos": v.len(), "newest": v.first().map(|v| v.published.clone())})
            }
            Err(e) => json!({"error": e.to_string(), "kind": format!("{e:?}")}),
        },
        Some("home") => json!({"home": svc.home().map(|_| ()).map_err(|e| e.to_string()).err()}),
        _ => json!({"usage": "search <q> | video <id> | subs | feed | home"}),
    };
    println!("{out}");
    println!(
        "{}",
        json!({"ms": t.elapsed().as_millis() as u64, "stats": format!("{:?}", svc.stats()),
        "search_left": svc.quota_left(Bucket::Search), "units_left": svc.quota_left(Bucket::Units)})
    );
}
