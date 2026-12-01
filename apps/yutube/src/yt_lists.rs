//! The signed-in account's own YouTube lists (home, history, subscriptions,
//! library, Watch Later, liked, a playlist), read with the session the in-app
//! Google sign-in (`yt_web_signin`) left in this application's WebKit store.
//!
//! The session's cookies are read through WebKit's cookie manager, inside this
//! process, for each request; they are not copied, kept, logged or sent
//! anywhere but https://www.youtube.com (no redirect is followed). Requests are
//! read-only `youtubei/v1` calls signed the way youtube.com's own page signs
//! them (SAPISIDHASH).
//!
//! Fail closed: an answer is handed on only when it is of the generation the
//! request started in, YouTube says it is signed in (`loggedOut: false`) and
//! names the account (`datasyncId`) the earlier answers named. Signing out, or
//! another account, aborts the requests in flight and drops their answers.

use std::cell::{Cell, RefCell};

use gtk::glib;
use serde_json::{json, Value};
use webkit::prelude::*;

use super::account::valid_resource_id;

const ORIGIN: &str = "https://www.youtube.com";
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

    pub fn browse_id(self) -> &'static str {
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
    /// The heading the item stands under (history's "Bugün", "Dün").
    pub section: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Page {
    /// Every entry YouTube sent, in its order: none dropped, none made up.
    pub items: Vec<Item>,
    /// Where the main list's next page starts; opaque.
    pub next: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListError {
    /// No signed-in session, signing out, or YouTube answered it as nobody.
    SignedOut,
    /// Signed out, or another account, while the request was out.
    Cancelled,
    /// YouTube answered for another account than this session's earlier
    /// answers: nothing of either is handed on.
    AccountChanged,
    /// The answer does not say whose it is (no `loggedOut`/`datasyncId`).
    Unverified,
    Http(u32),
    Network,
    Malformed,
}

/// The lists of whichever account the WebKit store holds now.
pub struct Lists {
    http: webkit::soup::Session,
    generation: Cell<u64>,
    signing_out: Cell<bool>,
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
            signing_out: Cell::new(false),
            account: RefCell::new(None),
            server_account: RefCell::new(None),
        }
    }

    /// Account change: requests in flight end, their answers are dropped,
    /// the account is forgotten.
    pub fn clear(&self) {
        self.generation.set(self.generation.get() + 1);
        self.http.abort();
        self.account.replace(None);
        self.server_account.replace(None);
    }

    /// Sign-out begins: as `clear`, and no request starts until it is over.
    pub fn begin_signout(&self) {
        self.signing_out.set(true);
        self.clear();
    }

    pub fn end_signout(&self) {
        self.signing_out.set(false);
    }

    pub fn signing_out(&self) -> bool {
        self.signing_out.get()
    }

    /// Changes whenever the account is forgotten: a continuation of an
    /// earlier generation is not asked for.
    pub fn generation(&self) -> u64 {
        self.generation.get()
    }

    /// Whether YouTube has named the account it answers for.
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
        let v = self
            .call(net, "browse", browse_fields(feed.browse_id(), next))
            .await?;
        parse_page(&v)
    }

    /// One page of one of the account's playlists (an id from `Library`).
    pub async fn playlist(
        &self,
        net: &webkit::NetworkSession,
        id: &str,
        next: Option<&str>,
    ) -> Result<Page, ListError> {
        if !playlist_id_ok(id) {
            return Err(ListError::Malformed);
        }
        let v = self
            .call(net, "browse", browse_fields(&format!("VL{id}"), next))
            .await?;
        parse_page(&v)
    }

    /// The signed-in channel's handle ("@ad"), lower-cased: what the Data API
    /// account is compared with.
    pub async fn handle(&self, net: &webkit::NetworkSession) -> Result<Option<String>, ListError> {
        let v = self.call(net, "account/account_menu", json!({})).await?;
        let h = &v["actions"][0]["openPopupAction"]["popup"]["multiPageMenuRenderer"]["header"]
            ["activeAccountHeaderRenderer"]["channelHandle"];
        let h = text(h).trim().to_lowercase();
        Ok((!h.is_empty()).then_some(h))
    }

    /// One signed `youtubei/v1/<endpoint>` call, answered only if it is of
    /// this generation and of this session's account.
    async fn call(
        &self,
        net: &webkit::NetworkSession,
        endpoint: &str,
        fields: Value,
    ) -> Result<Value, ListError> {
        if self.signing_out.get() {
            return Err(ListError::SignedOut);
        }
        let start = self.generation.get();
        let Some(cm) = net.cookie_manager() else {
            return Err(ListError::SignedOut);
        };
        let cookies = cm
            .cookies_future(&format!("{ORIGIN}/"))
            .await
            .map_err(|_| ListError::SignedOut)?;
        // A sign-out or an account change while the cookies were read.
        if self.generation.get() != start || self.signing_out.get() {
            return Err(ListError::Cancelled);
        }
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
        let known = self.account.borrow().clone();
        match known {
            None => {
                self.account.replace(Some(account));
            }
            Some(k) if k != account => {
                self.clear();
                return Err(ListError::AccountChanged);
            }
            Some(_) => {}
        }

        let now = glib::real_time() / 1_000_000;
        let auth = format!(
            "SAPISIDHASH {now}_{}",
            sha1_hex(&format!("{now} {sapisid} {ORIGIN}"))
        );
        let body = request_body(fields);
        let url = format!("{ORIGIN}/youtubei/v1/{endpoint}?prettyPrint=false");
        let msg = webkit::soup::Message::new("POST", &url).map_err(|_| ListError::Malformed)?;
        // The credentials go to www.youtube.com and nowhere a redirect points.
        msg.set_flags(webkit::soup::MessageFlags::NO_REDIRECT);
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
        if self.generation.get() != start || self.signing_out.get() {
            return Err(ListError::Cancelled);
        }
        let status = glib::translate::IntoGlib::into_glib(msg.status()) as u32;
        let bytes = r.map_err(|_| ListError::Network)?;
        if status != 200 {
            return Err(ListError::Http(status));
        }
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| ListError::Malformed)?;
        match signed_in(&v) {
            Some(false) => {
                self.clear();
                return Err(ListError::SignedOut);
            }
            None => return Err(ListError::Unverified),
            Some(true) => {}
        }
        let Some(who) = server_account(&v) else {
            return Err(ListError::Unverified);
        };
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
        Ok(v)
    }
}

/// YouTube's own word: `Some(true)` signed in, `Some(false)` answered as
/// nobody, `None` the answer does not say.
pub fn signed_in(v: &Value) -> Option<bool> {
    v["responseContext"]["mainAppWebResponseContext"]["loggedOut"]
        .as_bool()
        .map(|out| !out)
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

pub fn video_id_ok(id: &str) -> bool {
    id.len() == 11 && valid_resource_id(id) && !id.contains('.')
}

pub fn playlist_id_ok(id: &str) -> bool {
    (2..=64).contains(&id.len()) && valid_resource_id(id) && !id.contains('.')
}

fn browse_fields(browse_id: &str, next: Option<&str>) -> Value {
    match next {
        Some(t) => json!({ "continuation": t }),
        None => json!({ "browseId": browse_id }),
    }
}

fn request_body(fields: Value) -> String {
    let mut b = json!({
        "context": {"client": {"clientName": "WEB", "clientVersion": CLIENT_VERSION, "hl": "tr", "gl": "TR"}}
    });
    if let Value::Object(f) = fields {
        for (k, v) in f {
            b[k] = v;
        }
    }
    b.to_string()
}

/// A `browse` answer → one page, from its main list only: the selected tab's
/// content on a first page, the appended items on a continuation. Header,
/// side panels and menus are not read.
pub fn parse_page(v: &Value) -> Result<Page, ListError> {
    if !v.is_object() {
        return Err(ListError::Malformed);
    }
    let mut roots: Vec<&Value> = vec![];
    if let Some(tabs) = v["contents"]["twoColumnBrowseResultsRenderer"]["tabs"].as_array() {
        let selected = tabs
            .iter()
            .find(|t| t["tabRenderer"]["selected"].as_bool() == Some(true))
            .or_else(|| tabs.first());
        if let Some(t) = selected {
            roots.push(&t["tabRenderer"]["content"]);
        }
    }
    for a in v["onResponseReceivedActions"]
        .as_array()
        .into_iter()
        .flatten()
    {
        for k in [
            "appendContinuationItemsAction",
            "reloadContinuationItemsCommand",
        ] {
            if a[k]["continuationItems"].is_array() {
                roots.push(&a[k]["continuationItems"]);
            }
        }
    }
    if roots.is_empty() {
        return Err(ListError::Malformed);
    }
    let mut page = Page::default();
    for r in roots {
        walk(r, &mut page, 0, None, true);
    }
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

fn push(
    page: &mut Page,
    id: &str,
    title: String,
    channel: String,
    playlist: bool,
    section: Option<&str>,
) {
    let ok = if playlist {
        playlist_id_ok(id)
    } else {
        video_id_ok(id)
    };
    if !ok {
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

/// The arrays that are a page's main list: their continuation is the page's.
const LISTS: [&str; 3] = [
    "richGridRenderer",
    "sectionListRenderer",
    "playlistVideoListRenderer",
];

fn walk(v: &Value, page: &mut Page, depth: usize, section: Option<&str>, main_list: bool) {
    if depth > 64 {
        return;
    }
    match v {
        Value::Array(a) => a
            .iter()
            .for_each(|x| walk(x, page, depth + 1, section, main_list)),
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
                    let id = r["videoId"].as_str().unwrap_or("");
                    push(page, id, title, channel, false, section);
                    return;
                }
            }
            if let Some(r) = o.get("shortsLockupViewModel") {
                let id = r["onTap"]["innertubeCommand"]["reelWatchEndpoint"]["videoId"]
                    .as_str()
                    .unwrap_or("");
                let title = text(&r["overlayMetadata"]["primaryText"]);
                push(page, id, title, String::new(), false, section);
                return;
            }
            if let Some(l) = o.get("lockupViewModel") {
                let playlist = match l["contentType"].as_str() {
                    Some("LOCKUP_CONTENT_TYPE_VIDEO") => false,
                    // A course is a playlist (its id opens as one).
                    Some("LOCKUP_CONTENT_TYPE_PLAYLIST") | Some("LOCKUP_CONTENT_TYPE_COURSE") => {
                        true
                    }
                    // Podcasts, albums, anything new: not taken for a playlist.
                    _ => return,
                };
                let meta = &l["metadata"]["lockupMetadataViewModel"];
                let title = text(&meta["title"]);
                // The first metadata row names the channel (or the owner).
                let channel = text(
                    &meta["metadata"]["contentMetadataViewModel"]["metadataRows"][0]
                        ["metadataParts"][0]["text"],
                );
                let id = l["contentId"].as_str().unwrap_or("");
                push(page, id, title, channel, playlist, section);
                return;
            }
            if let Some(r) = o.get("continuationItemRenderer") {
                // Only the main list's own continuation: a shelf's is not the page's.
                if main_list && page.next.is_none() {
                    page.next = r["continuationEndpoint"]["continuationCommand"]["token"]
                        .as_str()
                        .or_else(|| {
                            r["button"]["buttonRenderer"]["command"]["continuationCommand"]["token"]
                                .as_str()
                        })
                        .map(str::to_string);
                }
            }
            // A section with its own heading (history's days).
            if let Some(r) = o.get("itemSectionRenderer") {
                let heading = text(&r["header"]["itemSectionHeaderRenderer"]["title"]);
                let here = if heading.is_empty() {
                    section.map(str::to_string)
                } else {
                    Some(heading)
                };
                walk(&r["contents"], page, depth + 1, here.as_deref(), false);
                return;
            }
            for k in LISTS {
                if let Some(r) = o.get(k) {
                    walk(&r["contents"], page, depth + 1, section, true);
                    return;
                }
            }
            for (k, x) in o {
                if k == "header"
                    || k == "menu"
                    || k.ends_with("Header")
                    || k == "continuationItemRenderer"
                {
                    continue;
                }
                walk(x, page, depth + 1, section, false);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(content: Value) -> Value {
        json!({"contents": {"twoColumnBrowseResultsRenderer": {"tabs": [
            {"tabRenderer": {"selected": true, "content": content}}
        ]}}})
    }

    fn video(id: &str) -> Value {
        json!({"videoRenderer": {"videoId": id, "title": {"simpleText": "v"}}})
    }

    #[test]
    fn signed_in_is_youtubes_word_or_nothing() {
        let out = json!({"responseContext": {"mainAppWebResponseContext": {"loggedOut": true}}});
        let inn = json!({"responseContext": {"mainAppWebResponseContext": {"loggedOut": false}}});
        assert_eq!(signed_in(&out), Some(false));
        assert_eq!(signed_in(&inn), Some(true));
        // No word, no content: fail closed.
        assert_eq!(signed_in(&json!({"contents": {}})), None);
        assert_eq!(server_account(&inn), None);
        assert_eq!(parse_page(&json!([1])), Err(ListError::Malformed));
        assert_eq!(
            parse_page(&json!({"responseContext": {}})),
            Err(ListError::Malformed)
        );
    }

    #[test]
    fn ids_are_checked_and_unknown_lockups_skipped() {
        let v = tab(json!({"richGridRenderer": {"contents": [
            video("aaaaaaaaaaa"),
            video("short"),
            video("../../etc/x"),
            {"lockupViewModel": {"contentId": "PLabc", "contentType": "LOCKUP_CONTENT_TYPE_PLAYLIST",
                "metadata": {"lockupMetadataViewModel": {"title": {"content": "L"}}}}},
            {"lockupViewModel": {"contentId": "PLcourse", "contentType": "LOCKUP_CONTENT_TYPE_COURSE",
                "metadata": {"lockupMetadataViewModel": {"title": {"content": "C"}}}}},
            {"lockupViewModel": {"contentId": "PLpod", "contentType": "LOCKUP_CONTENT_TYPE_PODCAST",
                "metadata": {"lockupMetadataViewModel": {"title": {"content": "P"}}}}},
            {"lockupViewModel": {"contentId": "x y", "contentType": "LOCKUP_CONTENT_TYPE_PLAYLIST"}}
        ]}}));
        let p = parse_page(&v).unwrap();
        let ids: Vec<&str> = p.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["aaaaaaaaaaa", "PLabc", "PLcourse"]);
        assert!(p.items[1].playlist && p.items[2].playlist);
    }

    #[test]
    fn only_the_main_list_gives_cards_and_continuation() {
        let mut v = tab(json!({"sectionListRenderer": {"contents": [
            {"itemSectionRenderer": {"contents": [
                {"shelfRenderer": {"content": {"horizontalListRenderer": {"items": [video("bbbbbbbbbbb")]}},
                    "continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "SHELF"}}}}}
            ]}},
            {"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "MAIN"}}}}
        ]}}));
        // A side panel and a header are not the list.
        v["contents"]["twoColumnBrowseResultsRenderer"]["secondaryContents"] =
            json!({"x": [video("ccccccccccc")]});
        v["header"] = json!({"x": [video("ddddddddddd")]});
        let p = parse_page(&v).unwrap();
        let ids: Vec<&str> = p.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["bbbbbbbbbbb"]);
        assert_eq!(p.next.as_deref(), Some("MAIN"));
        let c = json!({"onResponseReceivedActions": [{"appendContinuationItemsAction": {"continuationItems": [
            video("eeeeeeeeeee"),
            {"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "NEXT"}}}}
        ]}}]});
        let p = parse_page(&c).unwrap();
        assert_eq!(p.items.len(), 1);
        assert_eq!(p.next.as_deref(), Some("NEXT"));
    }

    #[test]
    fn history_keeps_every_entry_the_server_sent() {
        let day = |t: &str, ids: &[&str]| {
            json!({"itemSectionRenderer": {
                "header": {"itemSectionHeaderRenderer": {"title": {"runs": [{"text": t}]}}},
                "contents": ids.iter().map(|i| video(i)).collect::<Vec<_>>()
            }})
        };
        let v = tab(json!({"sectionListRenderer": {"contents": [
            day("Bugün", &["aaaaaaaaaaa", "bbbbbbbbbbb", "aaaaaaaaaaa"]),
            day("Dün", &["aaaaaaaaaaa"])
        ]}}));
        let p = parse_page(&v).unwrap();
        // Four watches sent, four kept, in order; none merged, none added.
        assert_eq!(p.items.len(), 4);
        assert_eq!(p.items[3].section.as_deref(), Some("Dün"));
    }

    #[test]
    fn server_account_is_hashed() {
        let a = json!({"responseContext": {"mainAppWebResponseContext": {"datasyncId": "1||"}}});
        let b = json!({"responseContext": {"mainAppWebResponseContext": {"datasyncId": "2||"}}});
        assert_ne!(server_account(&a), server_account(&b));
        assert!(!server_account(&a).unwrap().contains("1||"));
    }

    #[test]
    fn body_names_feed_or_continuation() {
        let b = request_body(browse_fields(Feed::History.browse_id(), None));
        assert!(b.contains("\"browseId\":\"FEhistory\"") && b.contains(CLIENT_VERSION));
        let c = request_body(browse_fields(Feed::History.browse_id(), Some("T")));
        assert!(c.contains("\"continuation\":\"T\"") && !c.contains("browseId"));
    }
}
