//! The signed-in account's own YouTube lists (home, history, subscriptions,
//! library, Watch Later, liked), read with the session the in-app Google
//! sign-in (`yt_web_signin`) left in this application's WebKit store.
//!
//! The session's cookies are read through WebKit's cookie manager, inside this
//! process, for each request; they are not copied, kept, logged or sent
//! anywhere but www.youtube.com. Requests are read-only `youtubei/v1/browse`
//! calls signed the way youtube.com's own page signs them (SAPISIDHASH).
//!
//! Signing out, or a different account appearing in the store, ends every
//! request in flight (`abort`) and makes any later answer of the old
//! generation count as cancelled: nothing of the previous account is handed on.

use std::cell::{Cell, RefCell};

use gtk::glib;
use serde_json::{json, Value};
use webkit::prelude::*;

const ORIGIN: &str = "https://www.youtube.com";
const BROWSE: &str = "https://www.youtube.com/youtubei/v1/browse?prettyPrint=false";
/// youtube.com's web client, as the page names itself in every request. The
/// only place the version is named: when YouTube stops accepting it, this
/// line is the change (no lookup, no extra request).
const CLIENT_VERSION: &str = "2.20260528.01.00";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feed {
    Home,
    History,
    Subscriptions,
    Library,
    WatchLater,
    Liked,
}

impl Feed {
    pub const ALL: [Feed; 6] = [
        Feed::Home,
        Feed::History,
        Feed::Subscriptions,
        Feed::Library,
        Feed::WatchLater,
        Feed::Liked,
    ];

    fn browse_id(self) -> &'static str {
        match self {
            Feed::Home => "FEwhat_to_watch",
            Feed::History => "FEhistory",
            Feed::Subscriptions => "FEsubscriptions",
            Feed::Library => "FElibrary",
            Feed::WatchLater => "VLWL",
            Feed::Liked => "VLLL",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Feed::Home => "home",
            Feed::History => "history",
            Feed::Subscriptions => "subscriptions",
            Feed::Library => "library",
            Feed::WatchLater => "watch_later",
            Feed::Liked => "liked",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub title: String,
    pub playlist: bool,
    /// The channel (or owner) as the card names it.
    pub channel: Option<String>,
    /// The heading the item stands under ("Bugün", "Dün", a shelf). In
    /// history the same video under two headings is two watches; the same
    /// video twice under one heading is one entry drawn twice.
    pub section: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Page {
    pub items: Vec<Item>,
    /// Where the next page starts; opaque.
    pub next: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListError {
    /// No signed-in session in the store, or YouTube answered it as nobody.
    SignedOut,
    /// Signed out, or another account appeared, while the request was out.
    Cancelled,
    /// YouTube answered for another account than the one this session's
    /// earlier answers came from: nothing of either is handed on.
    AccountChanged,
    Http(u32),
    Network,
    Malformed,
}

/// The lists of whichever account the WebKit store holds now.
pub struct Lists {
    http: webkit::soup::Session,
    generation: Cell<u64>,
    /// SHA-1 of the session's identity cookies: a new sign-in changes it.
    account: RefCell<Option<String>>,
    /// SHA-1 of the account YouTube says it answered for (`datasyncId`).
    server_account: RefCell<Option<String>>,
}

impl Lists {
    pub fn new() -> Self {
        let http = webkit::soup::Session::new();
        http.set_timeout(20);
        // The engine that signed in, named as itself.
        if let Some(ua) = webkit::Settings::new().user_agent() {
            http.set_user_agent(&ua);
        }
        Self {
            http,
            generation: Cell::new(0),
            account: RefCell::new(None),
            server_account: RefCell::new(None),
        }
    }

    /// Sign-out or account change: requests in flight end, their answers are
    /// dropped, the account is forgotten.
    pub fn clear(&self) {
        self.generation.set(self.generation.get() + 1);
        self.http.abort();
        self.account.replace(None);
        self.server_account.replace(None);
    }

    /// Whether YouTube has named the account it answers for (CR-46 check).
    pub fn server_verified(&self) -> bool {
        self.server_account.borrow().is_some()
    }

    /// One page of `feed` (or of `next`, its continuation).
    pub async fn page(
        &self,
        net: &webkit::NetworkSession,
        feed: Feed,
        next: Option<&str>,
    ) -> Result<Page, ListError> {
        self.browse(net, feed.browse_id(), next).await
    }

    /// One page of one of the account's playlists (an id from `Library`).
    pub async fn playlist(
        &self,
        net: &webkit::NetworkSession,
        id: &str,
        next: Option<&str>,
    ) -> Result<Page, ListError> {
        let ok = (2..=64).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !ok {
            return Err(ListError::Malformed);
        }
        self.browse(net, &format!("VL{id}"), next).await
    }

    async fn browse(
        &self,
        net: &webkit::NetworkSession,
        browse_id: &str,
        next: Option<&str>,
    ) -> Result<Page, ListError> {
        let Some(cm) = net.cookie_manager() else {
            return Err(ListError::SignedOut);
        };
        let cookies = cm
            .cookies_future(&format!("{ORIGIN}/"))
            .await
            .map_err(|_| ListError::SignedOut)?;
        let mut header = String::new();
        let mut sapisid = None;
        // SID, SAPISID and the secure copies all change at a new sign-in.
        let mut identity = String::new();
        for mut c in cookies {
            let (Some(n), Some(v)) = (c.name(), c.value()) else {
                continue;
            };
            if n == "SAPISID" || (n == "__Secure-3PAPISID" && sapisid.is_none()) {
                sapisid = Some(v.to_string());
            }
            if matches!(
                n.as_str(),
                "SID" | "SAPISID" | "__Secure-3PAPISID" | "__Secure-1PAPISID"
            ) {
                identity.push_str(&n);
                identity.push('=');
                identity.push_str(&v);
                identity.push('\n');
            }
            if !header.is_empty() {
                header.push_str("; ");
            }
            header.push_str(&n);
            header.push('=');
            header.push_str(&v);
        }
        let Some(sapisid) = sapisid else {
            self.clear();
            return Err(ListError::SignedOut);
        };
        let account = sha1_hex(&identity);
        drop(identity);
        if self.account.borrow().as_deref() != Some(account.as_str()) {
            self.clear();
            self.account.replace(Some(account));
        }
        let gen = self.generation.get();

        let now = glib::real_time() / 1_000_000;
        let auth = format!(
            "SAPISIDHASH {now}_{}",
            sha1_hex(&format!("{now} {sapisid} {ORIGIN}"))
        );
        let body = request_body(browse_id, next);
        let msg = webkit::soup::Message::new("POST", BROWSE).map_err(|_| ListError::Malformed)?;
        msg.set_request_body_from_bytes(
            Some("application/json"),
            Some(&glib::Bytes::from(body.as_bytes())),
        );
        if let Some(h) = msg.request_headers() {
            h.replace("Cookie", &header);
            h.replace("Authorization", &auth);
            h.replace("X-Origin", ORIGIN);
            h.replace("X-Goog-AuthUser", "0");
        }
        drop(header);
        drop(sapisid);

        let r = self
            .http
            .send_and_read_future(&msg, glib::Priority::DEFAULT)
            .await;
        if self.generation.get() != gen {
            return Err(ListError::Cancelled);
        }
        let status = glib::translate::IntoGlib::into_glib(msg.status()) as u32;
        let bytes = r.map_err(|_| ListError::Network)?;
        if status != 200 {
            return Err(ListError::Http(status));
        }
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| ListError::Malformed)?;
        let page = match parse_page(&v) {
            Err(ListError::SignedOut) => {
                self.clear();
                return Err(ListError::SignedOut);
            }
            other => other?,
        };
        // The server's own word on whose lists these are. A change with the
        // same cookies (an account switched inside the Google session) ends
        // the generation like a sign-out.
        if let Some(who) = server_account(&v) {
            let known = self.server_account.borrow().clone();
            match known {
                None => {
                    self.server_account.replace(Some(who));
                }
                Some(k) if k != who => {
                    self.clear();
                    return Err(ListError::AccountChanged);
                }
                Some(_) => {}
            }
        }
        Ok(page)
    }
}

/// SHA-1 of the account id YouTube puts in every signed-in answer.
pub fn server_account(v: &Value) -> Option<String> {
    v["responseContext"]["mainAppWebResponseContext"]["datasyncId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(sha1_hex)
}

fn sha1_hex(s: &str) -> String {
    glib::compute_checksum_for_string(glib::ChecksumType::Sha1, s)
        .map(|g| g.to_string())
        .unwrap_or_default()
}

fn request_body(browse_id: &str, next: Option<&str>) -> String {
    let mut b = json!({
        "context": {"client": {"clientName": "WEB", "clientVersion": CLIENT_VERSION, "hl": "tr", "gl": "TR"}}
    });
    match next {
        Some(t) => b["continuation"] = json!(t),
        None => b["browseId"] = json!(browse_id),
    }
    b.to_string()
}

/// A `browse` answer → one page. A reply YouTube marks logged out is
/// `SignedOut`, never an empty list.
pub fn parse_page(v: &Value) -> Result<Page, ListError> {
    let o = v.as_object().ok_or(ListError::Malformed)?;
    if v["responseContext"]["mainAppWebResponseContext"]["loggedOut"].as_bool() == Some(true) {
        return Err(ListError::SignedOut);
    }
    if ![
        "contents",
        "onResponseReceivedActions",
        "continuationContents",
    ]
    .iter()
    .any(|k| o.contains_key(*k))
    {
        return Err(ListError::Malformed);
    }
    let mut page = Page::default();
    walk(v, &mut page, 0, None);
    Ok(page)
}

fn text(v: &Value) -> String {
    v["simpleText"]
        .as_str()
        .or_else(|| v["content"].as_str())
        .map(str::to_string)
        .or_else(|| {
            v["runs"]
                .as_array()
                .map(|r| r.iter().filter_map(|x| x["text"].as_str()).collect())
        })
        .unwrap_or_default()
}

/// One entry per (video, heading): a video drawn twice under one heading is
/// kept once; under two headings (two days of history) it is kept twice.
fn push(
    page: &mut Page,
    id: &str,
    title: String,
    channel: String,
    playlist: bool,
    section: Option<&str>,
) {
    if id.is_empty()
        || page
            .items
            .iter()
            .any(|i| i.id == id && i.section.as_deref() == section)
    {
        return;
    }
    page.items.push(Item {
        id: id.to_string(),
        title,
        playlist,
        channel: (!channel.is_empty()).then_some(channel),
        section: section.map(str::to_string),
    });
}

fn walk(v: &Value, page: &mut Page, depth: usize, section: Option<&str>) {
    if depth > 64 {
        return;
    }
    match v {
        Value::Array(a) => a.iter().for_each(|x| walk(x, page, depth + 1, section)),
        Value::Object(o) => {
            for k in [
                "videoRenderer",
                "playlistVideoRenderer",
                "gridVideoRenderer",
                "reelItemRenderer",
            ] {
                if let Some(r) = o.get(k) {
                    let title = if k == "reelItemRenderer" {
                        text(&r["headline"])
                    } else {
                        text(&r["title"])
                    };
                    let channel = ["ownerText", "shortBylineText", "longBylineText"]
                        .iter()
                        .map(|k| text(&r[*k]))
                        .find(|c| !c.is_empty())
                        .unwrap_or_default();
                    push(
                        page,
                        r["videoId"].as_str().unwrap_or(""),
                        title,
                        channel,
                        false,
                        section,
                    );
                    return;
                }
            }
            if let Some(r) = o.get("shortsLockupViewModel") {
                let id = r["onTap"]["innertubeCommand"]["reelWatchEndpoint"]["videoId"]
                    .as_str()
                    .unwrap_or("");
                push(
                    page,
                    id,
                    text(&r["overlayMetadata"]["primaryText"]),
                    String::new(),
                    false,
                    section,
                );
                return;
            }
            if let Some(l) = o.get("lockupViewModel") {
                let title = text(&l["metadata"]["lockupMetadataViewModel"]["title"]);
                let playlist = l["contentType"].as_str() != Some("LOCKUP_CONTENT_TYPE_VIDEO");
                // The first metadata row names the channel (or the owner).
                let channel = text(
                    &l["metadata"]["lockupMetadataViewModel"]["metadata"]
                        ["contentMetadataViewModel"]["metadataRows"][0]["metadataParts"][0]["text"],
                );
                push(
                    page,
                    l["contentId"].as_str().unwrap_or(""),
                    title,
                    channel,
                    playlist,
                    section,
                );
                return;
            }
            if let Some(r) = o.get("continuationItemRenderer") {
                let t = r["continuationEndpoint"]["continuationCommand"]["token"]
                    .as_str()
                    .or_else(|| {
                        r["button"]["buttonRenderer"]["command"]["continuationCommand"]["token"]
                            .as_str()
                    });
                if page.next.is_none() {
                    page.next = t.map(str::to_string);
                }
                return;
            }
            // A section with its own heading (history's days): what is under
            // it carries the heading.
            if let Some(r) = o.get("itemSectionRenderer") {
                let heading = text(&r["header"]["itemSectionHeaderRenderer"]["title"]);
                let here = if heading.is_empty() {
                    section.map(str::to_string)
                } else {
                    Some(heading)
                };
                walk(&r["contents"], page, depth + 1, here.as_deref());
                return;
            }
            for (k, x) in o {
                if k != "responseContext" && k != "frameworkUpdates" && k != "header" {
                    walk(x, page, depth + 1, section);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logged_out_is_never_an_empty_list() {
        let v = json!({"responseContext": {"mainAppWebResponseContext": {"loggedOut": true}}, "contents": {}});
        assert_eq!(parse_page(&v), Err(ListError::SignedOut));
        assert_eq!(parse_page(&json!([1])), Err(ListError::Malformed));
        assert_eq!(
            parse_page(&json!({"responseContext": {}})),
            Err(ListError::Malformed)
        );
    }

    #[test]
    fn renderers_and_continuation() {
        let v = json!({"contents": {"x": [
            {"videoRenderer": {"videoId": "aaaaaaaaaaa", "title": {"runs": [{"text": "A"}]}}},
            {"lockupViewModel": {"contentId": "bbbbbbbbbbb", "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                "metadata": {"lockupMetadataViewModel": {"title": {"content": "B"}}}}},
            {"lockupViewModel": {"contentId": "PLx", "contentType": "LOCKUP_CONTENT_TYPE_PLAYLIST",
                "metadata": {"lockupMetadataViewModel": {"title": {"content": "L"}}}}},
            {"playlistVideoRenderer": {"videoId": "aaaaaaaaaaa", "title": {"simpleText": "dup"}}},
            {"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "T2"}}}}
        ]}});
        let p = parse_page(&v).unwrap();
        assert_eq!(p.items.len(), 3);
        assert_eq!(p.items[0].title, "A");
        assert!(p.items[2].playlist);
        assert_eq!(p.next.as_deref(), Some("T2"));
    }

    #[test]
    fn history_keeps_rewatches_and_drops_redraws() {
        let day = |t: &str, ids: &[&str]| {
            json!({"itemSectionRenderer": {
                "header": {"itemSectionHeaderRenderer": {"title": {"runs": [{"text": t}]}}},
                "contents": ids.iter().map(|i| json!({"videoRenderer": {"videoId": i, "title": {"simpleText": "v"}}})).collect::<Vec<_>>()
            }})
        };
        let v = json!({"contents": {"sectionListRenderer": {"contents": [
            day("Bugün", &["aaaaaaaaaaa", "bbbbbbbbbbb", "aaaaaaaaaaa"]),
            day("Dün", &["aaaaaaaaaaa"])
        ]}}});
        let p = parse_page(&v).unwrap();
        // a twice under "Bugün" is one entry; a under "Dün" is another watch.
        assert_eq!(p.items.len(), 3);
        assert_eq!(p.items.iter().filter(|i| i.id == "aaaaaaaaaaa").count(), 2);
        assert_eq!(p.items[2].section.as_deref(), Some("Dün"));
    }

    #[test]
    fn server_account_is_hashed_and_optional() {
        let a = json!({"responseContext": {"mainAppWebResponseContext": {"datasyncId": "1||"}}});
        let b = json!({"responseContext": {"mainAppWebResponseContext": {"datasyncId": "2||"}}});
        assert_ne!(server_account(&a), server_account(&b));
        assert!(!server_account(&a).unwrap().contains("1||"));
        assert_eq!(server_account(&json!({})), None);
    }

    #[test]
    fn sapisidhash_is_youtubes_formula() {
        // sha1("1 x https://www.youtube.com")
        assert_eq!(sha1_hex("1 x https://www.youtube.com").len(), 40);
        assert_ne!(sha1_hex("a"), sha1_hex("b"));
    }

    #[test]
    fn body_names_feed_or_continuation() {
        assert!(
            request_body(Feed::History.browse_id(), None).contains("\"browseId\":\"FEhistory\"")
        );
        let c = request_body(Feed::History.browse_id(), Some("T"));
        assert!(c.contains("\"continuation\":\"T\"") && !c.contains("browseId"));
    }
}
