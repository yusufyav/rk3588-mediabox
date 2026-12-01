//! The signed-in account's own YouTube lists (home, history, subscriptions,
//! library, Watch Later, liked, a playlist), read with the session the in-app
//! Google sign-in (`yt_web_signin`) left in this application's WebKit store.
//!
//! The session's cookies are read through WebKit's cookie manager, inside this
//! process, for each request; they are not copied, kept, logged or sent
//! anywhere but https://www.youtube.com (no redirect is followed). Requests are
//! `youtubei/v1` calls signed the way youtube.com's own page signs them
//! (SAPISIDHASH). Reads, and the watch page's own account actions when the
//! viewer presses them (like, subscribe, save): a write is never taken as done
//! on its answer; the state shown is read again from the watch page.
//!
//! Fail closed: an answer is handed on only when it is of the generation the
//! request started in, YouTube says it is signed in (`loggedOut: false`) and
//! names the account (`datasyncId`) the earlier answers named. Signing out, or
//! another account, aborts the requests in flight and drops their answers.

use std::cell::{Cell, RefCell};

use gtk::glib;
use serde_json::{json, Value};
use webkit::prelude::*;

use super::account::{valid_channel_id, valid_resource_id};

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
    /// What the same entry carries for its card, as YouTube words it; None
    /// where the entry does not say (nothing is filled in or guessed).
    /// The thumbnail is an https://i.ytimg.com address, the avatar a
    /// yt3.ggpht.com / yt3.googleusercontent.com one.
    pub thumb: Option<String>,
    /// The badge on the thumbnail: a duration, "CANLI", a list's size.
    pub badge: Option<String>,
    pub views: Option<String>,
    pub published: Option<String>,
    pub avatar: Option<String>,
    /// How much of it the account has watched (percent): YouTube's red bar on the card.
    pub progress: Option<u8>,
}

/// One of the home page's own category chips.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chip {
    pub title: String,
    /// The continuation that reloads the list for it; None for the chip the
    /// page opened on.
    pub token: Option<String>,
    pub selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Page {
    /// Every entry YouTube sent, in its order: none dropped, none made up.
    pub items: Vec<Item>,
    /// Where the main list's next page starts; opaque.
    pub next: Option<String>,
    /// The list's category chips, when the answer has a chip bar.
    pub chips: Vec<Chip>,
}

/// The watch page's own answer (`next`) for one video: what YouTube shows
/// under and beside the player.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Watch {
    pub title: String,
    pub channel: String,
    pub avatar: Option<String>,
    pub subscribers: Option<String>,
    pub views: Option<String>,
    pub published: Option<String>,
    pub description: String,
    /// The related videos YouTube lists beside the player, in its order.
    pub related: Vec<Item>,
    /// The video's chapters (start in milliseconds, title), as its player bar marks them.
    pub chapters: Vec<(u64, String)>,
    /// The uploader's channel id, when the answer names a valid one.
    pub channel_id: Option<String>,
    /// The account's rating ("like", "dislike", "none"), only in a signed-in answer.
    pub rating: Option<String>,
    /// Whether the account is subscribed to the uploader, only in a signed-in answer.
    pub subscribed: Option<bool>,
}

/// The signed-in account, as its menu names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub handle: String,
    pub name: String,
    pub photo: Option<String>,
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
    /// Signed out (`public`), the list as youtube.com shows it to anyone (a public chart).
    pub async fn playlist(
        &self,
        net: &webkit::NetworkSession,
        id: &str,
        next: Option<&str>,
        public: bool,
    ) -> Result<Page, ListError> {
        if !playlist_id_ok(id) {
            return Err(ListError::Malformed);
        }
        let fields = browse_fields(&format!("VL{id}"), next);
        let v = if public {
            self.call_public("browse", fields).await?
        } else {
            self.call(net, "browse", fields).await?
        };
        parse_page(&v)
    }

    /// One page of the search results for `query`, as youtube.com's own search asks for them
    /// (or of `next`, its continuation). `live` keeps only live streams (the page's filter).
    pub async fn search(
        &self,
        net: &webkit::NetworkSession,
        query: &str,
        live: bool,
        next: Option<&str>,
    ) -> Result<Page, ListError> {
        let fields = match next {
            Some(t) => json!({ "continuation": t }),
            None if live => json!({ "query": query, "params": "EgJAAQ%3D%3D" }),
            None => json!({ "query": query }),
        };
        let v = self.call(net, "search", fields).await?;
        parse_page(&v)
    }

    /// The subscriptions in youtube.com's side menu (`guide`): each channel with its picture
    /// and whether it has something new (the blue dot), in the menu's order.
    /// Signed out (`public`), the menu youtube.com shows to anyone: no subscriptions.
    pub async fn guide(
        &self,
        net: &webkit::NetworkSession,
        public: bool,
    ) -> Result<(Vec<GuideSub>, Vec<GuideLink>), ListError> {
        let v = if public {
            self.call_public("guide", json!({})).await?
        } else {
            self.call(net, "guide", json!({})).await?
        };
        Ok((parse_guide_subs(&v), parse_guide_explore(&v)))
    }

    /// One page of a channel's videos (its "Videolar" tab; a destination page such as
    /// Müzik its own home, `videos` false), or of `next`. Signed out (`public`) unsigned.
    pub async fn channel(
        &self,
        net: &webkit::NetworkSession,
        id: &str,
        next: Option<&str>,
        videos: bool,
        public: bool,
    ) -> Result<Page, ListError> {
        if !super::account::valid_channel_id(id) {
            return Err(ListError::Malformed);
        }
        let fields = match next {
            Some(t) => json!({ "continuation": t }),
            None if videos => json!({ "browseId": id, "params": CHANNEL_VIDEOS }),
            None => json!({ "browseId": id }),
        };
        let v = if public {
            self.call_public("browse", fields).await?
        } else {
            self.call(net, "browse", fields).await?
        };
        parse_page(&v)
    }

    /// The watch page's answer for one video: its details and the related
    /// videos. A read, as the page's own; nothing is played or recorded.
    pub async fn watch(&self, net: &webkit::NetworkSession, video_id: &str) -> Result<Watch, ListError> {
        if !video_id_ok(video_id) {
            return Err(ListError::Malformed);
        }
        let v = self.call(net, "next", json!({ "videoId": video_id })).await?;
        parse_watch(&v)
    }

    /// The signed-in account as its menu names it: the channel's handle
    /// ("@ad", lower-cased: what the Data API account is compared with), the
    /// account's name and picture.
    pub async fn handle(&self, net: &webkit::NetworkSession) -> Result<Option<Header>, ListError> {
        let v = self.call(net, "account/account_menu", json!({})).await?;
        let r = &v["actions"][0]["openPopupAction"]["popup"]["multiPageMenuRenderer"]["header"]
            ["activeAccountHeaderRenderer"];
        let h = text(&r["channelHandle"]).trim().to_lowercase();
        if h.is_empty() {
            return Ok(None);
        }
        Ok(Some(Header {
            handle: h,
            name: text(&r["accountName"]).trim().to_string(),
            photo: avatar_url(&r["accountPhoto"]["thumbnails"]),
        }))
    }

    /// The like button: "like", "dislike" or "none" (taking the rating back), as the watch
    /// page sends it. Only when the viewer presses it.
    pub async fn rate(&self, net: &webkit::NetworkSession, video_id: &str, to: &str) -> Result<(), ListError> {
        let ep = match to {
            "like" => "like/like",
            "dislike" => "like/dislike",
            "none" => "like/removelike",
            _ => return Err(ListError::Malformed),
        };
        if !video_id_ok(video_id) {
            return Err(ListError::Malformed);
        }
        self.call_as(net, ep, json!({ "target": { "videoId": video_id } }), true)
            .await
            .map(|_| ())
    }

    /// Subscribe to, or unsubscribe from, one channel. Only when the viewer presses it.
    pub async fn subscribe(&self, net: &webkit::NetworkSession, channel_id: &str, on: bool) -> Result<(), ListError> {
        if !valid_channel_id(channel_id) {
            return Err(ListError::Malformed);
        }
        let ep = if on { "subscription/subscribe" } else { "subscription/unsubscribe" };
        self.call_as(net, ep, json!({ "channelIds": [channel_id] }), true)
            .await
            .map(|_| ())
    }

    /// The Save dialog's lists for one video, as youtube.com opens it. A read.
    pub async fn save_targets(&self, net: &webkit::NetworkSession, video_id: &str) -> Result<Vec<SaveTarget>, ListError> {
        if !video_id_ok(video_id) {
            return Err(ListError::Malformed);
        }
        let v = self
            .call_as(net, "playlist/get_add_to_playlist", json!({ "videoIds": [video_id] }), true)
            .await?;
        parse_save_targets(&v)
    }

    /// Put one video in, or take it out of, one of the account's lists (Watch Later is
    /// "WL"). Only when the viewer ticks it. Done only when YouTube says it succeeded.
    pub async fn edit_playlist(&self, net: &webkit::NetworkSession, list: &str, video_id: &str, add: bool) -> Result<(), ListError> {
        if !video_id_ok(video_id) || !playlist_id_ok(list) {
            return Err(ListError::Malformed);
        }
        let action = if add {
            json!({ "action": "ACTION_ADD_VIDEO", "addedVideoId": video_id })
        } else {
            json!({ "action": "ACTION_REMOVE_VIDEO_BY_VIDEO_ID", "removedVideoId": video_id })
        };
        let v = self
            .call_as(net, "browse/edit_playlist", json!({ "playlistId": list, "actions": [action] }), true)
            .await?;
        if v["status"].as_str() == Some("STATUS_SUCCEEDED") {
            Ok(())
        } else {
            Err(ListError::Malformed)
        }
    }

    /// The watch page as youtube.com shows it to nobody in particular: no cookie, no
    /// authorization, so nothing of an account is sent, read or written. For a viewer
    /// without a YouTube session.
    pub async fn watch_public(&self, video_id: &str) -> Result<Watch, ListError> {
        if !video_id_ok(video_id) {
            return Err(ListError::Malformed);
        }
        let v = self.call_public("next", json!({ "videoId": video_id })).await?;
        parse_watch(&v)
    }

    /// An unsigned `youtubei/v1/<endpoint>` call: no cookie and no authorization header go
    /// with it (this session keeps no cookie jar).
    async fn call_public(&self, endpoint: &str, fields: Value) -> Result<Value, ListError> {
        let start = self.generation.get();
        let url = format!("{ORIGIN}/youtubei/v1/{endpoint}?prettyPrint=false");
        let msg = webkit::soup::Message::new("POST", &url).map_err(|_| ListError::Malformed)?;
        msg.set_flags(webkit::soup::MessageFlags::NO_REDIRECT);
        let body = request_body(fields);
        msg.set_request_body_from_bytes(
            Some("application/json"),
            Some(&glib::Bytes::from(body.as_bytes())),
        );
        let r = self
            .http
            .send_and_read_future(&msg, glib::Priority::DEFAULT)
            .await;
        if self.generation.get() != start {
            return Err(ListError::Cancelled);
        }
        let status = glib::translate::IntoGlib::into_glib(msg.status()) as u32;
        let bytes = r.map_err(|_| ListError::Network)?;
        if status != 200 {
            return Err(ListError::Http(status));
        }
        serde_json::from_slice(&bytes).map_err(|_| ListError::Malformed)
    }

    /// One signed `youtubei/v1/<endpoint>` read, answered only if it is of
    /// this generation and of this session's account.
    async fn call(
        &self,
        net: &webkit::NetworkSession,
        endpoint: &str,
        fields: Value,
    ) -> Result<Value, ListError> {
        self.call_as(net, endpoint, fields, false).await
    }

    /// One signed call. A `write` goes out only once a read of this session has named the
    /// account, and with the cookies of that same sign-in; its answer may leave out whose it
    /// is (YouTube's action answers do), but one that names another account or nobody fails.
    async fn call_as(
        &self,
        net: &webkit::NetworkSession,
        endpoint: &str,
        fields: Value,
        write: bool,
    ) -> Result<Value, ListError> {
        if self.signing_out.get() {
            return Err(ListError::SignedOut);
        }
        if write && (self.server_account.borrow().is_none() || self.account.borrow().is_none()) {
            return Err(ListError::Unverified);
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
            None if write => {}
            None => return Err(ListError::Unverified),
            Some(true) => {}
        }
        let who = match server_account(&v) {
            Some(w) => w,
            None if write => return Ok(v),
            None => return Err(ListError::Unverified),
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

/// The "Videolar" tab of a channel page, as youtube.com asks for it.
const CHANNEL_VIDEOS: &str = "EgZ2aWRlb3PyBgQKAjoA";

/// One channel in the side menu's subscriptions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuideSub {
    pub id: String,
    pub title: String,
    pub thumb: Option<String>,
    pub new: bool,
}

/// One entry of the side menu's "Keşfet" (a destination page: Müzik, Canlı, Oyun).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuideLink {
    pub id: String,
    pub title: String,
    /// YouTube's own icon name for it (MUSIC_CAIRO, LIVE_CAIRO, GAMING_LOGO_CAIRO…).
    pub icon: String,
}

/// The destination pages of a `guide` answer: the channel entries of its titled sections
/// ("Keşfet"), in order. Other links (Premium, Music, Kids) are not pages of this app.
pub fn parse_guide_explore(v: &Value) -> Vec<GuideLink> {
    let mut out = vec![];
    for sec in v["items"].as_array().into_iter().flatten() {
        let s = &sec["guideSectionRenderer"];
        if text(&s["formattedTitle"]).trim().is_empty() {
            continue;
        }
        for it in s["items"].as_array().into_iter().flatten() {
            let g = &it["guideEntryRenderer"];
            let id = g["navigationEndpoint"]["browseEndpoint"]["browseId"].as_str().unwrap_or("");
            let title = text(&g["formattedTitle"]);
            if super::account::valid_channel_id(id) && !title.trim().is_empty() {
                out.push(GuideLink {
                    id: id.to_string(),
                    title: title.trim().to_string(),
                    icon: g["icon"]["iconType"].as_str().unwrap_or("").to_string(),
                });
            }
        }
    }
    out
}

/// The subscriptions section of a `guide` answer, the collapsed rest included.
pub fn parse_guide_subs(v: &Value) -> Vec<GuideSub> {
    let mut out = vec![];
    for sec in v["items"].as_array().into_iter().flatten() {
        let items = &sec["guideSubscriptionsSectionRenderer"]["items"];
        for it in items.as_array().into_iter().flatten() {
            let more = &it["guideCollapsibleEntryRenderer"]["expandableItems"];
            let entries: Vec<&Value> = match more.as_array() {
                Some(m) => m.iter().collect(),
                None => vec![it],
            };
            for e in entries {
                let g = &e["guideEntryRenderer"];
                let id = g["navigationEndpoint"]["browseEndpoint"]["browseId"].as_str().unwrap_or("");
                let title = text(&g["formattedTitle"]);
                if !super::account::valid_channel_id(id) || title.trim().is_empty() {
                    continue;
                }
                out.push(GuideSub {
                    id: id.to_string(),
                    title: title.trim().to_string(),
                    thumb: avatar_url(&g["thumbnail"]["thumbnails"]),
                    new: g["presentationStyle"].as_str()
                        == Some("GUIDE_ENTRY_PRESENTATION_STYLE_NEW_CONTENT"),
                });
            }
        }
    }
    out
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
    let results = &v["contents"]["twoColumnSearchResultsRenderer"]["primaryContents"];
    if results.is_object() {
        roots.push(results);
    }
    if let Some(tabs) = v["contents"]["twoColumnBrowseResultsRenderer"]["tabs"].as_array() {
        let selected = tabs
            .iter()
            .find(|t| t["tabRenderer"]["selected"].as_bool() == Some(true))
            .or_else(|| tabs.first());
        if let Some(t) = selected {
            roots.push(&t["tabRenderer"]["content"]);
        }
    }
    // A search continuation answers in `onResponseReceivedCommands`.
    for a in [&v["onResponseReceivedActions"], &v["onResponseReceivedCommands"]]
        .into_iter()
        .filter_map(Value::as_array)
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
        // The chip bar: in the grid's header on a first page, among the
        // reloaded items after a chip was chosen.
        let bar = &r["richGridRenderer"]["header"]["feedFilterChipBarRenderer"];
        if page.chips.is_empty() && bar.is_object() {
            page.chips = chips_of(bar);
        }
        for x in r.as_array().into_iter().flatten() {
            if page.chips.is_empty() && x["feedFilterChipBarRenderer"].is_object() {
                page.chips = chips_of(&x["feedFilterChipBarRenderer"]);
            }
        }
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

/// What one entry carries for its card besides id, title and channel.
#[derive(Default)]
struct Meta {
    thumb: Option<String>,
    badge: Option<String>,
    views: Option<String>,
    published: Option<String>,
    avatar: Option<String>,
    progress: Option<u8>,
}

fn some(s: String) -> Option<String> {
    let s = s.trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// A thumbnail address on YouTube's own image hosts: i.ytimg.com and its numbered
/// shards (i1–i9.ytimg.com, which serve the Mix and chart covers), https only.
pub fn ytimg_ok(u: &str) -> bool {
    let Some(rest) = u.strip_prefix("https://i") else {
        return false;
    };
    let rest = rest.strip_prefix(|c: char| c.is_ascii_digit()).unwrap_or(rest);
    rest.starts_with(".ytimg.com/")
}

/// The largest of `thumbnails` / `sources` YouTube offers for a card (720
/// pixels wide at most), served by i.ytimg.com.
fn thumb_url(list: &Value) -> Option<String> {
    let mut best: Option<(u64, &str)> = None;
    for t in list.as_array().into_iter().flatten() {
        let Some(u) = t["url"].as_str() else { continue };
        if !ytimg_ok(u) {
            continue;
        }
        let w = t["width"].as_u64().unwrap_or(0);
        if w <= 720 && best.map_or(true, |(bw, _)| w >= bw) {
            best = Some((w, u));
        }
    }
    best.map(|(_, u)| u.to_string())
}

/// A channel picture (yt3.ggpht.com, yt3.googleusercontent.com); YouTube
/// often writes it without the scheme.
fn avatar_url(list: &Value) -> Option<String> {
    let u = list.as_array()?.last()?["url"].as_str()?;
    let u = if let Some(rest) = u.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        u.to_string()
    };
    super::account::avatar_ok(&u).then_some(u)
}

/// The text of the badge over a lockup's thumbnail (duration, CANLI, "12 video").
fn lockup_badge(overlays: &Value) -> Option<String> {
    for o in overlays.as_array().into_iter().flatten() {
        let badges = o["thumbnailOverlayBadgeViewModel"]["thumbnailBadges"]
            .as_array()
            .or_else(|| o["thumbnailBottomOverlayViewModel"]["badges"].as_array());
        for b in badges.into_iter().flatten() {
            // The badge's text is a plain string here, not a text object.
            let t = &b["thumbnailBadgeViewModel"]["text"];
            if let Some(t) = some(t.as_str().map(str::to_string).unwrap_or_else(|| text(t))) {
                return Some(t);
            }
        }
    }
    None
}

/// The watched share a lockup's thumbnail shows (its red bar), in percent.
fn lockup_progress(overlays: &Value) -> Option<u8> {
    overlays.as_array().into_iter().flatten().find_map(|o| {
        o["thumbnailBottomOverlayViewModel"]["progressBar"]["thumbnailOverlayProgressBarViewModel"]
            ["startPercent"]
            .as_u64()
    }).map(|p| p.min(100) as u8)
}

/// The parts of a lockup's metadata row, as written ("1,2 Mn görüntüleme", "3 gün önce").
fn row_parts(rows: &Value, i: usize) -> Vec<String> {
    rows[i]["metadataParts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| some(text(&p["text"])))
        .collect()
}

fn push(
    page: &mut Page,
    id: &str,
    title: String,
    channel: String,
    playlist: bool,
    section: Option<&str>,
    meta: Meta,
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
        thumb: meta.thumb,
        badge: meta.badge,
        views: meta.views,
        published: meta.published,
        avatar: meta.avatar,
        progress: meta.progress,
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
                "compactVideoRenderer",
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
                    let mut meta = Meta {
                        thumb: thumb_url(&r["thumbnail"]["thumbnails"]),
                        badge: some(text(&r["lengthText"])).or_else(|| {
                            r["badges"].as_array().into_iter().flatten().find_map(|b| {
                                let b = &b["metadataBadgeRenderer"];
                                (b["style"].as_str() == Some("BADGE_STYLE_TYPE_LIVE_NOW"))
                                    .then(|| some(text(&b["label"])))
                                    .flatten()
                            })
                        }),
                        views: some(text(&r["shortViewCountText"]))
                            .or_else(|| some(text(&r["viewCountText"]))),
                        published: some(text(&r["publishedTimeText"])),
                        avatar: avatar_url(
                            &r["channelThumbnailSupportedRenderers"]
                                ["channelThumbnailWithLinkRenderer"]["thumbnail"]["thumbnails"],
                        ),
                        progress: r["thumbnailOverlays"].as_array().into_iter().flatten().find_map(|o| {
                            o["thumbnailOverlayResumePlaybackRenderer"]["percentDurationWatched"].as_u64()
                        }).map(|p| p.min(100) as u8),
                    };
                    // A playlist entry words both in one line: "1,2 Mn görüntüleme • 3 yıl önce".
                    if k == "playlistVideoRenderer" {
                        let parts: Vec<String> = r["videoInfo"]["runs"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|x| x["text"].as_str())
                            .map(str::trim)
                            .filter(|x| !x.is_empty() && *x != "•")
                            .map(str::to_string)
                            .collect();
                        meta.views = parts.first().cloned();
                        meta.published = parts.get(1).cloned();
                    }
                    push(page, id, title, channel, false, section, meta);
                    return;
                }
            }
            if let Some(r) = o.get("shortsLockupViewModel") {
                let id = r["onTap"]["innertubeCommand"]["reelWatchEndpoint"]["videoId"]
                    .as_str()
                    .unwrap_or("");
                let title = text(&r["overlayMetadata"]["primaryText"]);
                let meta = Meta {
                    thumb: thumb_url(&r["thumbnail"]["sources"]),
                    views: some(text(&r["overlayMetadata"]["secondaryText"])),
                    ..Meta::default()
                };
                push(page, id, title, String::new(), false, section, meta);
                return;
            }
            if let Some(l) = o.get("lockupViewModel") {
                let playlist = match l["contentType"].as_str() {
                    Some("LOCKUP_CONTENT_TYPE_VIDEO") => false,
                    // A course is a playlist (its id opens as one).
                    Some("LOCKUP_CONTENT_TYPE_PLAYLIST") | Some("LOCKUP_CONTENT_TYPE_COURSE") => {
                        true
                    }
                    // A station (a Mix, a radio: RD… ids) opens as a playlist on youtube.com too.
                    Some("LOCKUP_CONTENT_TYPE_STATION") => true,
                    // Podcasts, albums, anything new: not taken for a playlist.
                    _ => return,
                };
                let meta = &l["metadata"]["lockupMetadataViewModel"];
                let title = text(&meta["title"]);
                let rows = &meta["metadata"]["contentMetadataViewModel"]["metadataRows"];
                // The first metadata row names the channel (or the owner).
                let channel = text(&rows[0]["metadataParts"][0]["text"]);
                let image = &l["contentImage"];
                let card = if playlist {
                    let t = &image["collectionThumbnailViewModel"]["primaryThumbnail"]
                        ["thumbnailViewModel"];
                    Meta {
                        thumb: thumb_url(&t["image"]["sources"]),
                        badge: lockup_badge(&t["overlays"]),
                        // Its second row as written ("Bugün güncellendi").
                        published: some(row_parts(rows, 1).join(" • ")),
                        ..Meta::default()
                    }
                } else {
                    let t = &image["thumbnailViewModel"];
                    // The second row: views and age, as YouTube writes them.
                    let parts = row_parts(rows, 1);
                    Meta {
                        thumb: thumb_url(&t["image"]["sources"]),
                        badge: lockup_badge(&t["overlays"]),
                        views: parts.first().cloned(),
                        progress: lockup_progress(&t["overlays"]),
                        published: parts.get(1).cloned(),
                        avatar: avatar_url(
                            &meta["image"]["decoratedAvatarViewModel"]["avatar"]["avatarViewModel"]
                                ["image"]["sources"],
                        ),
                    }
                };
                // A playlist's first row names its owner and kind ("X · Oynatma listesi").
                let channel = if playlist { row_parts(rows, 0).join(" · ") } else { channel };
                let id = l["contentId"].as_str().unwrap_or("");
                push(page, id, title, channel, playlist, section, card);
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
            // Advertisements are not results.
            if o.contains_key("adSlotRenderer") || o.contains_key("searchPyvRenderer") {
                return;
            }
            // A chip bar is the list's categories, not its entries.
            if o.contains_key("feedFilterChipBarRenderer") {
                return;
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

/// The chips of a `feedFilterChipBarRenderer`: only those that can be
/// opened here (a continuation of this list) or the one already selected.
fn chips_of(bar: &Value) -> Vec<Chip> {
    bar["contents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let r = &c["chipCloudChipRenderer"];
            let title = some(text(&r["text"]))?;
            let token = r["navigationEndpoint"]["continuationCommand"]["token"]
                .as_str()
                .map(str::to_string);
            let selected = r["isSelected"].as_bool() == Some(true);
            (token.is_some() || selected).then_some(Chip {
                title,
                token,
                selected,
            })
        })
        .collect()
}

/// A `next` answer → the watch page: the primary and secondary info under
/// the player and the related list beside it.
/// The chapters the watch page's player bar carries (`multiMarkersPlayerBarRenderer`), in order.
fn chapters_of(v: &Value) -> Vec<(u64, String)> {
    let bar = &v["playerOverlays"]["playerOverlayRenderer"]["decoratedPlayerBarRenderer"]
        ["decoratedPlayerBarRenderer"]["playerBar"]["multiMarkersPlayerBarRenderer"]["markersMap"];
    let mut out: Vec<(u64, String)> = bar
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|m| m["value"]["chapters"].as_array().cloned().unwrap_or_default())
        .filter_map(|c| {
            let c = &c["chapterRenderer"];
            Some((c["timeRangeStartMillis"].as_u64()?, text(&c["title"])))
        })
        .collect();
    out.sort_by_key(|c| c.0);
    out.dedup_by_key(|c| c.0);
    out
}

pub fn parse_watch(v: &Value) -> Result<Watch, ListError> {
    let r = &v["contents"]["twoColumnWatchNextResults"];
    if !r.is_object() {
        return Err(ListError::Malformed);
    }
    let mut w = Watch::default();
    for c in r["results"]["results"]["contents"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let p = &c["videoPrimaryInfoRenderer"];
        if p.is_object() {
            w.title = text(&p["title"]);
            let vc = &p["viewCount"]["videoViewCountRenderer"];
            w.views = some(text(&vc["shortViewCount"])).or_else(|| some(text(&vc["viewCount"])));
            w.published = some(text(&p["relativeDateText"])).or_else(|| some(text(&p["dateText"])));
        }
        let s = &c["videoSecondaryInfoRenderer"];
        if s.is_object() {
            let o = &s["owner"]["videoOwnerRenderer"];
            w.channel = text(&o["title"]);
            w.avatar = avatar_url(&o["thumbnail"]["thumbnails"]);
            w.subscribers = some(text(&o["subscriberCountText"]));
            w.description = s["attributedDescription"]["content"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| text(&s["description"]));
        }
    }
    let mut page = Page::default();
    walk(
        &r["secondaryResults"]["secondaryResults"]["results"],
        &mut page,
        0,
        None,
        false,
    );
    w.related = page.items.into_iter().filter(|i| !i.playlist).collect();
    w.chapters = chapters_of(v);
    w.channel_id = channel_of(v);
    w.rating = rating_of(v);
    w.subscribed = subscribed_of(v);
    Ok(w)
}

/// The uploader under the player: its subscribe button's channel, else the owner's link.
fn channel_of(v: &Value) -> Option<String> {
    let s = secondary_info(v)?;
    [
        &s["subscribeButton"]["subscribeButtonRenderer"]["channelId"],
        &s["owner"]["videoOwnerRenderer"]["navigationEndpoint"]["browseEndpoint"]["browseId"],
    ]
    .into_iter()
    .filter_map(|x| x.as_str())
    .find(|id| valid_channel_id(id))
    .map(str::to_string)
}

fn secondary_info(v: &Value) -> Option<&Value> {
    v["contents"]["twoColumnWatchNextResults"]["results"]["results"]["contents"]
        .as_array()?
        .iter()
        .map(|c| &c["videoSecondaryInfoRenderer"])
        .find(|s| s.is_object())
}

/// The like button's state: its own entity, else the one entity the answer updates. Only
/// YouTube's three words are taken.
fn rating_of(v: &Value) -> Option<String> {
    let primary = v["contents"]["twoColumnWatchNextResults"]["results"]["results"]["contents"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| &c["videoPrimaryInfoRenderer"])
        .find(|p| p.is_object());
    let own = primary.and_then(|p| {
        p["videoActions"]["menuRenderer"]["topLevelButtons"]
            .as_array()?
            .iter()
            .map(|b| {
                &b["segmentedLikeDislikeButtonViewModel"]["likeButtonViewModel"]
                    ["likeButtonViewModel"]["likeStatusEntity"]["likeStatus"]
            })
            .find_map(|s| s.as_str())
    });
    let s = own.or_else(|| {
        let all: Vec<&str> = mutations(v)
            .filter_map(|m| m["payload"]["likeStatusEntity"]["likeStatus"].as_str())
            .collect();
        (all.len() == 1).then(|| all[0])
    })?;
    match s {
        "LIKE" => Some("like"),
        "DISLIKE" => Some("dislike"),
        "INDIFFERENT" => Some("none"),
        _ => None,
    }
    .map(str::to_string)
}

/// Subscribed to the uploader: its button's word, else the one subscription entity.
fn subscribed_of(v: &Value) -> Option<bool> {
    let s = secondary_info(v)?;
    s["subscribeButton"]["subscribeButtonRenderer"]["subscribed"]
        .as_bool()
        .or_else(|| {
            let all: Vec<bool> = mutations(v)
                .filter_map(|m| m["payload"]["subscriptionStateEntity"]["subscribed"].as_bool())
                .collect();
            (all.len() == 1).then(|| all[0])
        })
}

fn mutations(v: &Value) -> impl Iterator<Item = &Value> {
    v["frameworkUpdates"]["entityBatchUpdate"]["mutations"]
        .as_array()
        .into_iter()
        .flatten()
}

/// One playlist of the account in youtube.com's Save dialog (Watch Later among them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveTarget {
    pub id: String,
    pub title: String,
    /// The video is in it.
    pub has: bool,
}

/// The Save dialog's lists (`playlist/get_add_to_playlist`), only those whose state is
/// one of YouTube's two words.
pub fn parse_save_targets(v: &Value) -> Result<Vec<SaveTarget>, ListError> {
    let r = v["contents"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| &c["addToPlaylistRenderer"]["playlists"])
        .find(|p| p.is_array())
        .ok_or(ListError::Malformed)?;
    Ok(r.as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let o = &p["playlistAddToOptionRenderer"];
            let id = o["playlistId"].as_str().filter(|id| playlist_id_ok(id))?;
            let has = match o["containsSelectedVideos"].as_str()? {
                "ALL" => true,
                "NONE" => false,
                _ => return None,
            };
            Some(SaveTarget {
                id: id.to_string(),
                title: some(text(&o["title"]))?,
                has,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guide_subscriptions() {
        let v = json!({"items": [
            {"guideSectionRenderer": {"items": []}},
            {"guideSubscriptionsSectionRenderer": {"items": [
                {"guideEntryRenderer": {"formattedTitle": {"simpleText": "Night in Osaka"},
                    "navigationEndpoint": {"browseEndpoint": {"browseId": "UCabcdefghijklmnopqrstuv"}},
                    "thumbnail": {"thumbnails": [{"url": "https://yt3.ggpht.com/a=s88"}]},
                    "presentationStyle": "GUIDE_ENTRY_PRESENTATION_STYLE_NEW_CONTENT"}},
                {"guideEntryRenderer": {"formattedTitle": {"simpleText": "Bad"},
                    "navigationEndpoint": {"browseEndpoint": {"browseId": "FEsubscriptions"}}}},
                {"guideCollapsibleEntryRenderer": {"expandableItems": [
                    {"guideEntryRenderer": {"formattedTitle": {"simpleText": "Soundeo"},
                        "navigationEndpoint": {"browseEndpoint": {"browseId": "UC0123456789012345678901"}}}}
                ]}}
            ]}}
        ]});
        let s = parse_guide_subs(&v);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].title, "Night in Osaka");
        assert!(s[0].new);
        assert_eq!(s[0].thumb.as_deref(), Some("https://yt3.ggpht.com/a=s88"));
        assert_eq!(s[1].id, "UC0123456789012345678901");
        assert!(!s[1].new && s[1].thumb.is_none());
    }

    #[test]
    fn watch_page_account_state() {
        let v = json!({"contents": {"twoColumnWatchNextResults": {"results": {"results": {"contents": [
            {"videoPrimaryInfoRenderer": {"videoActions": {"menuRenderer": {"topLevelButtons": [
                {"segmentedLikeDislikeButtonViewModel": {"likeButtonViewModel": {"likeButtonViewModel":
                    {"likeStatusEntity": {"likeStatus": "LIKE"}}}}}]}}}},
            {"videoSecondaryInfoRenderer": {"owner": {"videoOwnerRenderer": {"navigationEndpoint":
                {"browseEndpoint": {"browseId": "UCSMOQeBJ2RAnuFungnQOxLg"}}}},
                "subscribeButton": {"subscribeButtonRenderer": {"subscribed": true, "channelId": "UCSMOQeBJ2RAnuFungnQOxLg"}}}}
        ]}}}}});
        let w = parse_watch(&v).unwrap();
        assert_eq!(w.rating.as_deref(), Some("like"));
        assert_eq!(w.subscribed, Some(true));
        assert_eq!(w.channel_id.as_deref(), Some("UCSMOQeBJ2RAnuFungnQOxLg"));
        // Signed out: the button's entity says INDIFFERENT; a word YouTube did not send is
        // not made up, nor a state from two entities.
        let v = json!({"contents": {"twoColumnWatchNextResults": {"results": {"results": {"contents": [
            {"videoSecondaryInfoRenderer": {"owner": {"videoOwnerRenderer": {"navigationEndpoint":
                {"browseEndpoint": {"browseId": "FEnot"}}}}}}]}}}},
            "frameworkUpdates": {"entityBatchUpdate": {"mutations": [
                {"payload": {"likeStatusEntity": {"likeStatus": "SOMETHING"}}},
                {"payload": {"subscriptionStateEntity": {"subscribed": false}}},
                {"payload": {"subscriptionStateEntity": {"subscribed": true}}}]}}});
        let w = parse_watch(&v).unwrap();
        assert_eq!((w.rating, w.subscribed, w.channel_id), (None, None, None));
    }

    #[test]
    fn save_dialog_lists() {
        let v = json!({"contents": [{"addToPlaylistRenderer": {"playlists": [
            {"playlistAddToOptionRenderer": {"playlistId": "WL", "title": {"simpleText": "Daha sonra izle"}, "containsSelectedVideos": "NONE"}},
            {"playlistAddToOptionRenderer": {"playlistId": "PLabcdefghij", "title": {"runs": [{"text": "Dersler"}]}, "containsSelectedVideos": "ALL"}},
            {"playlistAddToOptionRenderer": {"playlistId": "PLbad.id", "title": {"simpleText": "x"}, "containsSelectedVideos": "ALL"}},
            {"playlistAddToOptionRenderer": {"playlistId": "PLsome", "title": {"simpleText": "y"}, "containsSelectedVideos": "SOME"}}
        ]}}]});
        let s = parse_save_targets(&v).unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!((s[0].id.as_str(), s[0].title.as_str(), s[0].has), ("WL", "Daha sonra izle", false));
        assert!(s[1].has);
        assert_eq!(parse_save_targets(&json!({})), Err(ListError::Malformed));
    }

    #[test]
    fn thumbnail_hosts() {
        assert!(ytimg_ok("https://i.ytimg.com/vi/x/hq.jpg"));
        assert!(ytimg_ok("https://i9.ytimg.com/s_p/RDCLAK5uy_x/mq.jpg"));
        assert!(!ytimg_ok("http://i.ytimg.com/vi/x/hq.jpg"));
        assert!(!ytimg_ok("https://i10.ytimg.com/x"));
        assert!(!ytimg_ok("https://i.ytimg.com.evil.example/x"));
        assert!(!ytimg_ok("https://img.ytimg.com/x"));
    }

    #[test]
    fn guide_explore_section() {
        let v = json!({"items": [
            {"guideSectionRenderer": {"items": [{"guideEntryRenderer": {"formattedTitle": {"simpleText": "Ana Sayfa"},
                "navigationEndpoint": {"browseEndpoint": {"browseId": "FEwhat_to_watch"}}}}]}},
            {"guideSectionRenderer": {"formattedTitle": {"simpleText": "Keşfet"}, "items": [
                {"guideEntryRenderer": {"formattedTitle": {"simpleText": "Müzik"}, "icon": {"iconType": "MUSIC_CAIRO"},
                    "navigationEndpoint": {"browseEndpoint": {"browseId": "UC-9-kyTW8ZkZNDHQJ6FgpwQ"}}}},
                {"guideEntryRenderer": {"formattedTitle": {"simpleText": "Hazır Oyunlar"},
                    "navigationEndpoint": {"browseEndpoint": {"browseId": "FEmini_app_destination"}}}}
            ]}},
            {"guideSectionRenderer": {"formattedTitle": {"simpleText": "YouTube'dan daha fazla içerik"}, "items": [
                {"guideEntryRenderer": {"formattedTitle": {"simpleText": "YouTube Music"},
                    "navigationEndpoint": {"urlEndpoint": {"url": "https://music.youtube.com/"}}}}
            ]}}
        ]});
        let e = parse_guide_explore(&v);
        assert_eq!(e.len(), 1);
        assert_eq!((e[0].title.as_str(), e[0].icon.as_str()), ("Müzik", "MUSIC_CAIRO"));
    }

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

    #[test]
    fn cards_carry_only_what_the_answer_has() {
        let v = tab(json!({"richGridRenderer": {
            "header": {"feedFilterChipBarRenderer": {"contents": [
                {"chipCloudChipRenderer": {"text": {"simpleText": "Tümü"}, "isSelected": true}},
                {"chipCloudChipRenderer": {"text": {"runs": [{"text": "Müzik"}]},
                    "navigationEndpoint": {"continuationCommand": {"token": "CHIP"}}}},
                {"chipCloudChipRenderer": {"text": {"simpleText": "Keşfet"},
                    "navigationEndpoint": {"browseEndpoint": {"browseId": "FEexplore"}}}}
            ]}},
            "contents": [
            {"videoRenderer": {"videoId": "aaaaaaaaaaa", "title": {"simpleText": "A"},
                "lengthText": {"simpleText": "12:34"},
                "shortViewCountText": {"simpleText": "1,2 Mn görüntüleme"},
                "publishedTimeText": {"simpleText": "3 gün önce"},
                "thumbnail": {"thumbnails": [
                    {"url": "https://i.ytimg.com/vi/aaaaaaaaaaa/hq.jpg", "width": 480},
                    {"url": "https://evil.example/x.jpg", "width": 640}]},
                "channelThumbnailSupportedRenderers": {"channelThumbnailWithLinkRenderer":
                    {"thumbnail": {"thumbnails": [{"url": "//yt3.ggpht.com/a"}]}}}}},
            {"lockupViewModel": {"contentId": "bbbbbbbbbbb", "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                "contentImage": {"thumbnailViewModel": {
                    "image": {"sources": [{"url": "https://i.ytimg.com/vi/b/1.jpg", "width": 360},
                                          {"url": "https://i.ytimg.com/vi/b/2.jpg", "width": 720}]},
                    "overlays": [{"thumbnailOverlayBadgeViewModel": {"thumbnailBadges": [
                        {"thumbnailBadgeViewModel": {"text": "3:05"}}]}}]}},
                "metadata": {"lockupMetadataViewModel": {"title": {"content": "B"},
                    "metadata": {"contentMetadataViewModel": {"metadataRows": [
                        {"metadataParts": [{"text": {"content": "Kanal"}}]},
                        {"metadataParts": [{"text": {"content": "5 B görüntüleme"}}, {"text": {"content": "1 yıl önce"}}]}
                    ]}}}}}},
            {"videoRenderer": {"videoId": "ccccccccccc", "title": {"simpleText": "C"}}}
        ]}}));
        let p = parse_page(&v).unwrap();
        let a = &p.items[0];
        assert_eq!(a.badge.as_deref(), Some("12:34"));
        assert_eq!(a.views.as_deref(), Some("1,2 Mn görüntüleme"));
        assert_eq!(a.published.as_deref(), Some("3 gün önce"));
        assert_eq!(a.thumb.as_deref(), Some("https://i.ytimg.com/vi/aaaaaaaaaaa/hq.jpg"));
        assert_eq!(a.avatar.as_deref(), Some("https://yt3.ggpht.com/a"));
        let b = &p.items[1];
        assert_eq!(b.channel.as_deref(), Some("Kanal"));
        assert_eq!(b.badge.as_deref(), Some("3:05"));
        assert_eq!(b.thumb.as_deref(), Some("https://i.ytimg.com/vi/b/2.jpg"));
        assert_eq!((b.views.as_deref(), b.published.as_deref()), (Some("5 B görüntüleme"), Some("1 yıl önce")));
        // Nothing the answer lacks is filled in.
        let c = &p.items[2];
        assert!(c.thumb.is_none() && c.badge.is_none() && c.views.is_none() && c.published.is_none());
        // Chips that cannot open here are not offered; the chips are not cards.
        let t: Vec<&str> = p.chips.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(t, vec!["Tümü", "Müzik"]);
        assert_eq!(p.chips[1].token.as_deref(), Some("CHIP"));
        assert_eq!(p.items.len(), 3);
    }

    #[test]
    fn search_results_and_their_continuation() {
        let v = json!({"contents": {"twoColumnSearchResultsRenderer": {"primaryContents": {"sectionListRenderer": {"contents": [
            {"itemSectionRenderer": {"contents": [
                {"adSlotRenderer": {"fulfillmentContent": {"videoRenderer": {"videoId": "AAAAAAAAAAA", "title": {"simpleText": "ad"}}}}},
                {"videoRenderer": {"videoId": "jNQXAC9IVRw", "title": {"runs": [{"text": "Me at the zoo"}]},
                    "ownerText": {"runs": [{"text": "jawed"}]}, "lengthText": {"simpleText": "0:19"}}}]}},
            {"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "S2"}}}}]}}}}});
        let p = parse_page(&v).unwrap();
        assert_eq!(p.items.len(), 1, "{:?}", p.items);
        assert_eq!(p.items[0].id, "jNQXAC9IVRw");
        assert_eq!(p.items[0].badge.as_deref(), Some("0:19"));
        assert_eq!(p.next.as_deref(), Some("S2"));
        let more = json!({"onResponseReceivedCommands": [{"appendContinuationItemsAction": {"continuationItems": [
            {"itemSectionRenderer": {"contents": [{"videoRenderer": {"videoId": "M7lc1UVf-VE", "title": {"simpleText": "b"}}}]}}]}}]});
        let p = parse_page(&more).unwrap();
        assert_eq!(p.items.len(), 1);
        assert_eq!(p.next, None);
    }

    #[test]
    fn watch_page_reads_details_and_related() {
        let v = json!({"contents": {"twoColumnWatchNextResults": {
            "results": {"results": {"contents": [
                {"videoPrimaryInfoRenderer": {"title": {"runs": [{"text": "T"}]},
                    "viewCount": {"videoViewCountRenderer": {"shortViewCount": {"simpleText": "10 B görüntüleme"}}},
                    "relativeDateText": {"simpleText": "2 hafta önce"}}},
                {"videoSecondaryInfoRenderer": {"owner": {"videoOwnerRenderer": {
                    "title": {"runs": [{"text": "K"}]}, "subscriberCountText": {"simpleText": "1 B abone"}}},
                    "attributedDescription": {"content": "D"}}}
            ]}},
            "secondaryResults": {"secondaryResults": {"results": [
                {"compactVideoRenderer": {"videoId": "ddddddddddd", "title": {"simpleText": "R"},
                    "longBylineText": {"runs": [{"text": "K2"}]}, "lengthText": {"simpleText": "1:00"}}},
                {"lockupViewModel": {"contentId": "PLx1", "contentType": "LOCKUP_CONTENT_TYPE_PLAYLIST"}},
                {"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "N"}}}}
            ]}}
        }}});
        let w = parse_watch(&v).unwrap();
        assert_eq!((w.title.as_str(), w.channel.as_str(), w.description.as_str()), ("T", "K", "D"));
        assert_eq!(w.subscribers.as_deref(), Some("1 B abone"));
        assert_eq!(w.views.as_deref(), Some("10 B görüntüleme"));
        assert_eq!(w.related.len(), 1);
        assert_eq!(w.related[0].badge.as_deref(), Some("1:00"));
        assert!(w.chapters.is_empty());
        assert_eq!(parse_watch(&json!({})), Err(ListError::Malformed));
    }

    #[test]
    fn watched_share_on_cards() {
        let v = tab(json!({"richGridRenderer": {"contents": [
            {"richItemRenderer": {"content": {"videoRenderer": {"videoId": "aaaaaaaaaaa",
                "title": {"runs": [{"text": "A"}]},
                "thumbnailOverlays": [{"thumbnailOverlayResumePlaybackRenderer": {"percentDurationWatched": 37}}]}}}},
            {"richItemRenderer": {"content": {"lockupViewModel": {"contentId": "bbbbbbbbbbb",
                "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                "metadata": {"lockupMetadataViewModel": {"title": {"content": "B"}}},
                "contentImage": {"thumbnailViewModel": {"overlays": [{"thumbnailBottomOverlayViewModel":
                    {"progressBar": {"thumbnailOverlayProgressBarViewModel": {"startPercent": 80}}}}]}}}}}},
            {"richItemRenderer": {"content": {"videoRenderer": {"videoId": "ccccccccccc",
                "title": {"runs": [{"text": "C"}]}}}}}
        ]}}));
        let p = parse_page(&v).unwrap();
        let got: Vec<Option<u8>> = p.items.iter().map(|i| i.progress).collect();
        assert_eq!(got, vec![Some(37), Some(80), None]);
    }

    #[test]
    fn watch_page_chapters() {
        let mut v = json!({"contents": {"twoColumnWatchNextResults": {}}});
        v["playerOverlays"] = json!({"playerOverlayRenderer": {"decoratedPlayerBarRenderer": {
            "decoratedPlayerBarRenderer": {"playerBar": {"multiMarkersPlayerBarRenderer": {"markersMap": [
                {"key": "DESCRIPTION_CHAPTERS", "value": {"chapters": [
                    {"chapterRenderer": {"title": {"simpleText": "B"}, "timeRangeStartMillis": 90000}},
                    {"chapterRenderer": {"title": {"simpleText": "A"}, "timeRangeStartMillis": 0}}
                ]}}
            ]}}}}}});
        let w = parse_watch(&v).unwrap();
        assert_eq!(w.chapters, vec![(0, "A".to_string()), (90000, "B".to_string())]);
    }
}
