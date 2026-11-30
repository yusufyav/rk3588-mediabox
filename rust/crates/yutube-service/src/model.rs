//! What YouTube says, typed, and the readers that turn its JSON and Atom
//! replies into it. Every id is checked before it is believed; every text is
//! made plain (the API sends HTML entities) and bounded. Carried over from
//! apps/yutube (account.rs, search.rs, follows.rs) without glib.

use serde_json::Value;

use crate::error::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Live {
    None,
    Live,
    Upcoming,
}

impl Live {
    fn from_api(s: &str) -> Self {
        match s {
            "live" => Self::Live,
            "upcoming" => Self::Upcoming,
            _ => Self::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Thumbnail {
    pub url: String,
    pub width: u32,
    pub height: u32,
}

/// One video as a grid card or a result row shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Video {
    pub id: String,
    pub title: String,
    pub channel_id: String,
    pub channel_title: String,
    /// RFC 3339, as YouTube sent it.
    pub published: String,
    pub thumbnail: Option<Thumbnail>,
    pub live: Live,
    /// Filled from videos.list when asked (`Service::details`).
    pub duration_s: Option<u64>,
    pub views: Option<u64>,
}

/// The watch page's own description of a video.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoDetail {
    pub video: Video,
    pub description: String,
    pub likes: Option<u64>,
    pub comments: Option<u64>,
    pub embeddable: bool,
    /// The video's aspect, width/height, from the player's own size when
    /// YouTube gives it; vertical videos (Shorts) are below 1.
    pub aspect: Option<f32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Channel {
    pub id: String,
    pub title: String,
    pub avatar: Option<String>,
    pub subscribers: Option<u64>,
    /// The playlist holding every upload (`UU…`).
    pub uploads: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Comment {
    pub id: String,
    pub author: String,
    pub text: String,
    pub likes: u64,
    pub replies: u64,
    pub published: String,
}

/// One page of a list YouTube pages through, and where the next one starts.
#[derive(Debug, Clone, PartialEq)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next: Option<String>,
    /// What YouTube estimates the whole list holds, when it says.
    pub total: Option<u64>,
}

pub const MAX_TEXT: usize = 200;

pub fn valid_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn valid_channel_id(id: &str) -> bool {
    id.len() == 24
        && id.starts_with("UC")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Playlist, comment and page-token ids: bounded, URL-safe.
pub fn valid_token(id: &str) -> bool {
    (1..=256).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.=".contains(&b))
}

/// Pictures only from YouTube's own image hosts, over TLS.
pub fn image_ok(u: &str) -> bool {
    [
        "https://i.ytimg.com/",
        "https://i9.ytimg.com/",
        "https://yt3.ggpht.com/",
        "https://yt3.googleusercontent.com/",
    ]
    .iter()
    .any(|p| u.starts_with(p))
}

/// API texts arrive with HTML entities (&amp; &#39; …): plain text, no
/// control characters, at most `limit` characters.
pub fn plain(s: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let decoded = tail.find(';').filter(|&e| e <= 10).and_then(|e| {
            let ent = &tail[1..e];
            let c = match ent {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    u32::from_str_radix(&ent[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if ent.starts_with('#') => ent[1..].parse().ok().and_then(char::from_u32),
                _ => None,
            };
            c.map(|c| (c, e))
        });
        match decoded {
            Some((c, e)) => {
                out.push(c);
                rest = &tail[e + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out.chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(limit)
        .collect()
}

/// ISO 8601 duration (PT1H2M3S, P1DT2H) → seconds.
pub fn iso_duration(s: &str) -> Option<u64> {
    let s = s.strip_prefix('P')?;
    let (days, time) = s.split_once('T').unwrap_or((s, ""));
    let mut total = 0u64;
    if !days.is_empty() {
        total += days.strip_suffix('D')?.parse::<u64>().ok()? * 86_400;
    }
    let mut num = String::new();
    for c in time.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let n: u64 = num.parse().ok()?;
        num.clear();
        total += n * match c {
            'H' => 3600,
            'M' => 60,
            'S' => 1,
            _ => return None,
        };
    }
    num.is_empty().then_some(total)
}

fn count(v: &Value) -> Option<u64> {
    v.as_str().and_then(|s| s.parse().ok()).or(v.as_u64())
}

/// The largest thumbnail YouTube offers that comes from its own image host.
fn thumbnail(thumbs: &Value) -> Option<Thumbnail> {
    ["maxres", "standard", "high", "medium", "default"]
        .iter()
        .find_map(|k| {
            let t = &thumbs[*k];
            let url = t["url"].as_str().filter(|u| image_ok(u))?;
            Some(Thumbnail {
                url: url.to_string(),
                width: t["width"].as_u64().unwrap_or(0) as u32,
                height: t["height"].as_u64().unwrap_or(0) as u32,
            })
        })
}

fn next_token(v: &Value) -> Option<String> {
    v["nextPageToken"]
        .as_str()
        .filter(|t| valid_token(t))
        .map(String::from)
}

fn total(v: &Value) -> Option<u64> {
    v["pageInfo"]["totalResults"].as_u64()
}

fn video_from_snippet(id: &str, sn: &Value) -> Option<Video> {
    if !valid_video_id(id) {
        return None;
    }
    let cid = sn["channelId"].as_str().unwrap_or("");
    Some(Video {
        id: id.to_string(),
        title: plain(sn["title"].as_str().unwrap_or(""), MAX_TEXT),
        channel_id: if valid_channel_id(cid) {
            cid.to_string()
        } else {
            String::new()
        },
        channel_title: plain(sn["channelTitle"].as_str().unwrap_or(""), MAX_TEXT),
        published: sn["publishedAt"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(40)
            .collect(),
        thumbnail: thumbnail(&sn["thumbnails"]),
        live: Live::from_api(sn["liveBroadcastContent"].as_str().unwrap_or("none")),
        duration_s: None,
        views: None,
    })
}

fn body(raw: &[u8]) -> Result<Value, Error> {
    serde_json::from_slice(raw)
        .map_err(|e| Error::Malformed(e.to_string().chars().take(80).collect()))
}

/// search.list (type=video) → videos. Entries whose id does not check out
/// are left out, not shown broken.
pub fn parse_search(raw: &[u8]) -> Result<Page<Video>, Error> {
    let v = body(raw)?;
    let items = v["items"]
        .as_array()
        .ok_or_else(|| Error::Malformed("items".into()))?
        .iter()
        .filter_map(|it| video_from_snippet(it["id"]["videoId"].as_str()?, &it["snippet"]))
        .collect();
    Ok(Page {
        items,
        next: next_token(&v),
        total: total(&v),
    })
}

/// playlistItems.list → the videos it holds (a channel's uploads, a list).
pub fn parse_playlist_items(raw: &[u8]) -> Result<Page<Video>, Error> {
    let v = body(raw)?;
    let items = v["items"]
        .as_array()
        .ok_or_else(|| Error::Malformed("items".into()))?
        .iter()
        .filter_map(|it| {
            let sn = &it["snippet"];
            let id = sn["resourceId"]["videoId"].as_str()?;
            let mut video = video_from_snippet(id, sn)?;
            // In a playlist the snippet's channel is the list owner's; the
            // video's own channel is videoOwnerChannel*.
            if let Some(owner) = sn["videoOwnerChannelId"]
                .as_str()
                .filter(|c| valid_channel_id(c))
            {
                video.channel_id = owner.to_string();
                video.channel_title = plain(
                    sn["videoOwnerChannelTitle"].as_str().unwrap_or(""),
                    MAX_TEXT,
                );
            }
            Some(video)
        })
        .collect();
    Ok(Page {
        items,
        next: next_token(&v),
        total: total(&v),
    })
}

/// videos.list (snippet, contentDetails, statistics, player, status).
pub fn parse_videos(raw: &[u8]) -> Result<Vec<VideoDetail>, Error> {
    let v = body(raw)?;
    Ok(v["items"]
        .as_array()
        .ok_or_else(|| Error::Malformed("items".into()))?
        .iter()
        .filter_map(|it| {
            let mut video = video_from_snippet(it["id"].as_str()?, &it["snippet"])?;
            video.duration_s = it["contentDetails"]["duration"]
                .as_str()
                .and_then(iso_duration);
            video.views = count(&it["statistics"]["viewCount"]);
            let (w, h) = (
                count(&it["player"]["embedWidth"]),
                count(&it["player"]["embedHeight"]),
            );
            Some(VideoDetail {
                description: plain(it["snippet"]["description"].as_str().unwrap_or(""), 5000),
                likes: count(&it["statistics"]["likeCount"]),
                comments: count(&it["statistics"]["commentCount"]),
                embeddable: it["status"]["embeddable"].as_bool().unwrap_or(false),
                aspect: match (w, h) {
                    (Some(w), Some(h)) if w > 0 && h > 0 => Some(w as f32 / h as f32),
                    _ => None,
                },
                video,
            })
        })
        .collect())
}

/// channels.list (snippet, statistics, contentDetails).
pub fn parse_channels(raw: &[u8]) -> Result<Vec<Channel>, Error> {
    let v = body(raw)?;
    Ok(v["items"]
        .as_array()
        .ok_or_else(|| Error::Malformed("items".into()))?
        .iter()
        .filter_map(|it| {
            let id = it["id"].as_str().filter(|c| valid_channel_id(c))?;
            Some(Channel {
                id: id.to_string(),
                title: plain(it["snippet"]["title"].as_str().unwrap_or(""), MAX_TEXT),
                avatar: thumbnail(&it["snippet"]["thumbnails"]).map(|t| t.url),
                subscribers: count(&it["statistics"]["subscriberCount"]),
                uploads: it["contentDetails"]["relatedPlaylists"]["uploads"]
                    .as_str()
                    .filter(|p| valid_token(p))
                    .map(String::from),
            })
        })
        .collect())
}

/// subscriptions.list (mine=true) → the channels the account follows.
pub fn parse_subscriptions(raw: &[u8]) -> Result<Page<Channel>, Error> {
    let v = body(raw)?;
    let items = v["items"]
        .as_array()
        .ok_or_else(|| Error::Malformed("items".into()))?
        .iter()
        .filter_map(|it| {
            let sn = &it["snippet"];
            let id = sn["resourceId"]["channelId"]
                .as_str()
                .filter(|c| valid_channel_id(c))?;
            Some(Channel {
                id: id.to_string(),
                title: plain(sn["title"].as_str().unwrap_or(""), MAX_TEXT),
                avatar: thumbnail(&sn["thumbnails"]).map(|t| t.url),
                subscribers: None,
                uploads: None,
            })
        })
        .collect();
    Ok(Page {
        items,
        next: next_token(&v),
        total: total(&v),
    })
}

/// commentThreads.list → top-level comments.
pub fn parse_comment_threads(raw: &[u8]) -> Result<Page<Comment>, Error> {
    let v = body(raw)?;
    let items = v["items"]
        .as_array()
        .ok_or_else(|| Error::Malformed("items".into()))?
        .iter()
        .filter_map(|it| {
            let top = &it["snippet"]["topLevelComment"];
            let sn = &top["snippet"];
            Some(Comment {
                id: top["id"].as_str().filter(|i| valid_token(i))?.to_string(),
                author: plain(sn["authorDisplayName"].as_str().unwrap_or(""), MAX_TEXT),
                text: plain(
                    sn["textOriginal"]
                        .as_str()
                        .or(sn["textDisplay"].as_str())
                        .unwrap_or(""),
                    10_000,
                ),
                likes: sn["likeCount"].as_u64().unwrap_or(0),
                replies: it["snippet"]["totalReplyCount"].as_u64().unwrap_or(0),
                published: sn["publishedAt"]
                    .as_str()
                    .unwrap_or("")
                    .chars()
                    .take(40)
                    .collect(),
            })
        })
        .collect();
    Ok(Page {
        items,
        next: next_token(&v),
        total: total(&v),
    })
}

/// videos.getRating → like | dislike | none.
pub fn parse_rating(raw: &[u8], id: &str) -> Result<&'static str, Error> {
    let v = body(raw)?;
    let r = v["items"]
        .as_array()
        .and_then(|a| a.iter().find(|i| i["videoId"].as_str() == Some(id)))
        .and_then(|i| i["rating"].as_str())
        .unwrap_or("none");
    Ok(match r {
        "like" => "like",
        "dislike" => "dislike",
        _ => "none",
    })
}

fn tag<'a>(block: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}");
    let mut from = 0;
    while let Some(i) = block[from..].find(&open) {
        let start = from + i;
        let after = &block[start + open.len()..];
        if !after.starts_with(['>', ' ', '/']) {
            from = start + open.len();
            continue;
        }
        let gt = after.find('>')?;
        if after[..gt].ends_with('/') {
            return Some(&after[..gt]);
        }
        let inner = &after[gt + 1..];
        return Some(&inner[..inner.find(&format!("</{name}>"))?]);
    }
    None
}

fn attr<'a>(element: &'a str, name: &str) -> Option<&'a str> {
    let key = format!("{name}=\"");
    let at = element.find(&key)? + key.len();
    Some(&element[at..at + element[at..].find('"')?])
}

/// A channel's public Atom feed (feeds/videos.xml) → its latest videos. Only
/// entries of that channel with a valid id are kept.
pub fn parse_channel_feed(xml: &str, channel_id: &str) -> Result<Vec<Video>, Error> {
    if !xml.contains("<feed") {
        return Err(Error::Malformed("atom".into()));
    }
    let head = xml.split("<entry").next().unwrap_or("");
    let feed_title = tag(head, "title")
        .map(|t| plain(t.trim(), MAX_TEXT))
        .unwrap_or_default();
    Ok(xml
        .split("<entry")
        .skip(1)
        .filter_map(|part| {
            let e = &part[..part.find("</entry>")?];
            let id = tag(e, "yt:videoId")?.trim();
            if !valid_video_id(id) || tag(e, "yt:channelId")?.trim() != channel_id {
                return None;
            }
            let group = tag(e, "media:group").unwrap_or("");
            let thumb = tag(group, "media:thumbnail").and_then(|t| {
                let url = attr(t, "url").filter(|u| image_ok(u))?;
                Some(Thumbnail {
                    url: url.to_string(),
                    width: attr(t, "width").and_then(|w| w.parse().ok()).unwrap_or(0),
                    height: attr(t, "height").and_then(|h| h.parse().ok()).unwrap_or(0),
                })
            });
            let views = tag(group, "media:statistics")
                .and_then(|s| attr(s, "views"))
                .and_then(|v| v.parse().ok());
            Some(Video {
                id: id.to_string(),
                title: plain(tag(e, "title").unwrap_or("").trim(), MAX_TEXT),
                channel_id: channel_id.to_string(),
                channel_title: tag(e, "author")
                    .and_then(|a| tag(a, "name"))
                    .map(|n| plain(n.trim(), MAX_TEXT))
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| feed_title.clone()),
                published: tag(e, "published")
                    .unwrap_or("")
                    .trim()
                    .chars()
                    .take(40)
                    .collect(),
                thumbnail: thumb,
                live: Live::None,
                duration_s: None,
                views,
            })
        })
        .collect())
}
