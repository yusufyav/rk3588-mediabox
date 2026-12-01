//! YuTube masaüstü 0.1: tek GTK4 penceresinde yerel dosya oynatıcı.
//!
//! Medya hattı CLI ile aynıdır: `detect_codec` → `probe_backend` → `build_video_chain` /
//! `build_audio_chain` → donanım çözücü ilk kareden önce başarısız olursa yazılım fallback'i.
//! Video `gtk4paintablesink` → bu penceredeki `GtkPicture`; ses `volume ! alsasink`.
//!
//! 0.1 ürün dilimi: sürükle-bırak, boş durumda örnekler ve son oynatılanlar, son konumdan
//! devam / baştan oynat, odak duyarlı klavye, sürükleme sırasında geri çekilmeyen zaman çubuğu.
//! Kalıcı veri `YUTUBE_STATE_DIR/recent.json` (başlatıcı `/var/tmp/yutube/state` verir).
//!
//! UI thread'i bloke edilmez: codec tespiti `gio::spawn_blocking`, durum geçişleri ve seek
//! `call_async`, NULL'a iniş ayrı thread. gtk4paintablesink yalnız son kareyi tutar.
//!
//! `YUTUBE_DESKTOP_AUTOTEST=<dizin>` + `YUTUBE_AUTOTEST_SCENARIO=main|resume|fallback`:
//! kabul akışı. Fare/klavye/sürükle-bırak adımlarında uygulama yalnız hedef koordinatı
//! (`input-request`) yazar; olayı dış sürücü (tests/ui_driver.py, uinput) gerçek girdi olarak
//! üretir ve uygulama etkisini kendi işleyicilerinden kaydeder.
use super::*;
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

#[path = "account.rs"]
mod account;
#[path = "follows.rs"]
mod follows;
#[path = "search.rs"]
mod search;
#[path = "plane.rs"]
mod plane;
#[path = "web_osd.rs"]
mod web_osd;
#[path = "yt_lists.rs"]
mod yt_lists;

#[derive(Clone, Copy, PartialEq, Debug)]
enum AcctPhase {
    Idle,
    Waiting,
    Exchanging,
    Connected,
}

/// Hesap oturumu: yalnız RAM. Token, kod, state ve doğrulayıcı loglanmaz ve diske yazılmaz.
/// İzleme sayfasındaki hesap durumu. None = henüz hesaptan okunmadı.
#[derive(Default)]
struct VState {
    video_id: String,
    channel_id: String,
    rating: Option<String>,
    sub_id: Option<Option<String>>,
    busy_like: bool,
    busy_sub: bool,
    busy_comment: bool,
    lists: Vec<SaveRow>,
    lists_loaded: bool,
    likes: Option<u64>,
    /// none | live | upcoming (videos.list liveBroadcastContent)
    live: String,
    /// The actions go through the YouTube session (youtubei), not the Data API account.
    yt: bool,
}

struct SaveRow {
    id: String,
    title: String,
    /// Some(Some(öğe kimliği)) = listede; Some(None) = değil; None = bilinmiyor.
    item: Option<Option<String>>,
    busy: bool,
}

/// 1234 → "1,2 B", 1234567 → "1,2 Mn" (Türkçe kısaltma).
fn fmt_count(n: u64) -> String {
    let f = |x: f64, u: &str| {
        let s = format!("{x:.1}").replace('.', ",");
        format!("{} {u}", s.trim_end_matches(",0"))
    };
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => f(n as f64 / 1e3, "B"),
        1_000_000..=999_999_999 => f(n as f64 / 1e6, "Mn"),
        _ => f(n as f64 / 1e9, "Mr"),
    }
}

struct AccountState {
    gen: u64,
    phase: AcctPhase,
    server: Option<webkit::soup::Server>,
    timeout: Option<glib::SourceId>,
    cancel: Option<gio::Cancellable>,
    session: Option<webkit::soup::Session>,
    attempt: Option<account::Attempt>,
    redirect: String,
    token: Option<String>,
    expires_at_ms: i64,
    /// Kayıtlı oturum (yenileme anahtarı). Dosyada 0600; loglanmaz.
    refresh: Option<String>,
    write: bool,
    refreshing: bool,
    pending: Vec<Box<dyn FnOnce(&P)>>,
    subs: Vec<account::Sub>,
    next_page: Option<String>,
}

impl Default for AccountState {
    fn default() -> Self {
        AccountState {
            gen: 0,
            phase: AcctPhase::Idle,
            server: None,
            timeout: None,
            cancel: None,
            session: None,
            attempt: None,
            redirect: String::new(),
            token: None,
            expires_at_ms: 0,
            refresh: None,
            write: false,
            refreshing: false,
            pending: vec![],
            subs: vec![],
            next_page: None,
        }
    }
}
#[path = "youtube.rs"]
mod youtube;
use webkit::prelude::*;

/// Gömülü oynatıcının kök adresi: uygulama kimliği (dev.yutube.Desktop) alan adı biçiminde.
/// Sarıcı sayfa bu taban adresle yüklenir; tarayıcı motoru gömme isteğine Referer olarak bunu koyar.
const WEB_ORIGIN: &str = "https://dev.yutube.desktop";
const WEB_READY_TIMEOUT_MS: i64 = 25_000;

struct WebState {
    view: webkit::WebView,
    osd: Option<Rc<web_osd::Osd>>,
    native_watch: bool,
    url: String,
    video_id: String,
    opened_ms: i64,
    ready: bool,
    state: i64,
    t: f64,
    error: Option<i64>,
}

/// What full-screen video hid and changed, to put back.
struct WebFs {
    hidden: Vec<gtk::Widget>,
    margins: Vec<(gtk::Widget, [i32; 4])>,
    made_fullscreen: bool,
    watch_height: i32,
}

/// Görünümü bulunduğu kaptan (tam panel ya da mini) çıkar.
fn detach_view(view: &webkit::WebView) {
    let w = plane::outer(view);
    if let Some(b) = w.parent().and_then(|p| p.downcast::<gtk::Box>().ok()) {
        b.remove(&w);
    }
}

/// RGA çözücüsünün okuduğu <video> boyutu dosyası (açılışta kurulur).
fn vbox_file() -> Option<PathBuf> {
    std::env::var_os("YUTUBE_VIDEO_BOX").map(PathBuf::from)
}

fn embed_html(w: &youtube::WatchUrl, no_referrer: bool) -> String {
    // Video kimliği youtube.rs'de [A-Za-z0-9_-]{11} olarak doğrulandı; sayfaya güvenle girer.
    let referrer = if no_referrer {
        "no-referrer"
    } else {
        "strict-origin-when-cross-origin"
    };
    let start = w.start_s.unwrap_or(0);
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><meta name="referrer" content="{referrer}">
<style>html,body{{margin:0;height:100%;background:#000;overflow:hidden}}#p{{width:100%;height:100%;display:block}}</style></head>
<body><div id="p"></div><script>
function post(o){{window.webkit.messageHandlers.yutube.postMessage(JSON.stringify(o));}}
var player=null;
var ready=false, captionRequest=0, captionsOn=false, captionsPending=false;
function captionTrack(){{
  try {{ return player.getOption('captions','track') || {{}}; }} catch(e) {{ return {{}}; }}
}}
function toggleCaptions(){{
  var request=++captionRequest;
  if(captionsOn||captionsPending){{
    captionsOn=false;
    captionsPending=false;
    player.setOption('captions','track',{{}});
    player.unloadModule('captions');
    post({{ev:'cc',on:false}});
    return;
  }}
  captionsPending=true;
  player.loadModule('captions');
  function selectTrack(attempts){{
    if(request!==captionRequest)return;
    var tracks=[];
    try {{ tracks=player.getOption('captions','tracklist') || []; }} catch(e) {{}}
    var lang=(navigator.language||'').split('-')[0];
    var track=tracks.find(function(t){{return t.languageCode===lang;}})||tracks[0]||captionTrack();
    if(track.languageCode){{
      player.setOption('captions','track',{{languageCode:track.languageCode}});
      captionsOn=true;
      captionsPending=false;
      post({{ev:'cc',on:true,lang:track.languageCode,tracks:tracks.length}});
    }} else if(attempts>0){{
      setTimeout(function(){{selectTrack(attempts-1);}},250);
    }} else {{
      captionsPending=false;
      post({{ev:'cc',tracks:0}});
    }}
  }}
  setTimeout(function(){{selectTrack(7);}},250);
}}
function tick(){{
  if(!ready)return;
  post({{ev:'tick',t:player.getCurrentTime(),duration:player.getDuration(),
    state:player.getPlayerState(),muted:player.isMuted(),volume:player.getVolume(),
    rate:player.getPlaybackRate(),rates:player.getAvailablePlaybackRates(),
    cc:captionsOn}});
}}
function onYouTubeIframeAPIReady(){{
  player=new YT.Player('p',{{width:'100%',height:'100%',videoId:'{id}',
    playerVars:{{autoplay:1,playsinline:1,controls:0,start:{start},origin:'{origin}'}},
    events:{{onReady:function(e){{ready=true;post({{ev:'ready'}});e.target.playVideo();if(e.target.isMuted())e.target.unMute();tick();}},
      onStateChange:function(e){{if(e.data==1&&!window.__yutubeUnmuted){{window.__yutubeUnmuted=true;if(player.isMuted())player.unMute();}}post({{ev:'state',state:e.data,t:player.getCurrentTime()}});}},
      onPlaybackRateChange:function(e){{post({{ev:'rate',rate:e.data}});}},
      onError:function(e){{post({{ev:'error',code:e.data}});}}}}}});
  setInterval(tick,1000);
}}
var s=document.createElement('script');s.src='https://www.youtube.com/iframe_api';
s.onerror=function(){{post({{ev:'api-load-error'}});}};document.head.appendChild(s);
</script></body></html>"#,
        id = w.video_id,
        origin = WEB_ORIGIN
    )
}

/// Yalnız test kipi: sarıcı sayfanın kendisi (oynatıcı değil) jestsiz gezinme dener.
/// "popup" → window.open, "scheme" → vnd.youtube:, "top" → başka https sitesine üst gezinme.
fn nav_probe_script(kind: &str) -> String {
    let js = match kind {
        "popup" => "window.open('https://www.example.com/yutube-popup-probe','_blank');",
        "scheme" => "location.href='vnd.youtube:jNQXAC9IVRw';",
        "top" => "location.href='https://www.example.com/yutube-top-probe';",
        "loopback" => "LOOPBACK",
        _ => "",
    };
    let loop_js;
    let js = if js == "LOOPBACK" {
        let u = test_env("YUTUBE_TEST_LOOPBACK_URL").unwrap_or_default();
        let u: String = u
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || ":/.-_".contains(*c))
            .collect();
        loop_js = format!("location.href='{u}top-navigation';");
        loop_js.as_str()
    } else {
        js
    };
    format!("<script>setTimeout(function(){{ try {{ {js} }} catch(e) {{}} post({{ev:'nav-probe-done',kind:'{kind}'}}); }}, 4000);</script></body>")
}

/// Test kancaları (alternatif uç, Referer'sız kimlik, gezinme denemeleri, bekçiyi kapatma):
/// yalnız `test-transport` özelliğiyle derlenen ayrı test ikilisinde ve otomatik test kipinde okunur.
/// Üretim ikilisinde bu işlev her zaman None döner; ortam değişkeni verilse de etkisi yoktur.
#[cfg(feature = "test-transport")]
fn test_env(name: &str) -> Option<String> {
    std::env::var_os("YUTUBE_DESKTOP_AUTOTEST")?;
    std::env::var(name).ok()
}

#[cfg(not(feature = "test-transport"))]
fn test_env(_name: &str) -> Option<String> {
    None
}

/// Üretim ikilisi yalnız Google uçlarını kullanır. Kontrollü uç yalnız test ikilisinde derlenir.
fn acct_endpoints() -> account::Endpoints {
    #[cfg(feature = "test-transport")]
    if let Some(b) = test_env("YUTUBE_TEST_GOOGLE_BASE") {
        if b.starts_with("http://127.0.0.1:") {
            return account::Endpoints::controlled(&b);
        }
    }
    account::Endpoints::production()
}

fn web_error_text(code: i64) -> String {
    let m = match code {
        2 => "Geçersiz oynatıcı parametresi".to_string(),
        5 => "Video bu oynatıcıda oynatılamadı".to_string(),
        100 => "Video bulunamadı, kaldırılmış ya da özel".to_string(),
        101 | 150 => "Video sahibi YuTube içinde (gömülü) oynatmaya izin vermiyor".to_string(),
        153 => "Oynatıcı istemci kimliğini (Referer) doğrulayamadı".to_string(),
        _ => "Oynatıcı hatası".to_string(),
    };
    format!("⚠ {m} ({code}). Tarayıcıda açabilirsiniz.")
}

const APP_ID: &str = "dev.yutube.Desktop";
const RECENT_MAX: usize = 20;
/// Bu kadar ilerlemiş ve sona bu kadar uzak değilse kaldığı yerden devam edilmez.
const RESUME_MIN_NS: u64 = 3_000_000_000;
const RESUME_TAIL_NS: u64 = 3_000_000_000;
const SAVE_EVERY_MS: i64 = 10_000;

/// Ayrıntılı tanılama (adres, video kimliği, Referer, web olayları) yalnız açık test/hata ayıklama
/// kipinde: YUTUBE_DESKTOP_AUTOTEST=<dizin> ya da YUTUBE_DEBUG=1. Normal üründe hiçbir şey yazılmaz.
fn diag_enabled() -> bool {
    std::env::var_os("YUTUBE_DESKTOP_AUTOTEST").is_some()
        || std::env::var_os("YUTUBE_DEBUG").is_some()
}

fn log_line(v: Value) {
    if !diag_enabled() {
        return;
    }
    let line = v.to_string();
    eprintln!("[yutube] {line}");
    if let Some(d) = std::env::var_os("YUTUBE_DESKTOP_AUTOTEST") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(std::path::Path::new(&d).join("autotest.jsonl"))
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// Durum geçişi ana thread dışında (önizlemede ölçüldü: ana thread'den senkron
/// PAUSED→PLAYING, gtk4paintablesink ile futex_wait'te kilitlendi).
fn set_state_async(p: &gst::Pipeline, st: gst::State) {
    p.call_async(move |p| {
        if p.set_state(st).is_err() {
            log_line(json!({"event": "set-state-failed", "target": format!("{st:?}")}));
        }
    });
}

fn fmt_time(ns: u64) -> String {
    let s = ns / 1_000_000_000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------- son oynatılanlar

#[derive(Clone, Debug, PartialEq)]
struct Recent {
    path: PathBuf,
    position_ns: u64,
    duration_ns: Option<u64>,
    opened_unix: u64,
}

fn state_file() -> Option<PathBuf> {
    std::env::var_os("YUTUBE_STATE_DIR").map(|d| PathBuf::from(d).join("recent.json"))
}

fn load_recents() -> Vec<Recent> {
    let Some(f) = state_file() else { return vec![] };
    let Ok(text) = std::fs::read_to_string(&f) else {
        return vec![];
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        log_line(json!({"event": "recent-load-error", "file": f, "reason": "json çözülemedi"}));
        return vec![];
    };
    v["items"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|e| {
                    Some(Recent {
                        path: PathBuf::from(e["path"].as_str()?),
                        position_ns: e["position_ns"].as_u64().unwrap_or(0),
                        duration_ns: e["duration_ns"].as_u64(),
                        opened_unix: e["opened_unix"].as_u64().unwrap_or(0),
                    })
                })
                .take(RECENT_MAX)
                .collect()
        })
        .unwrap_or_default()
}

/// Atomik yazım: geçici dosya + fsync + rename. Yarım yazılmış dosya bırakmaz.
fn save_recents(items: &[Recent], why: &str) {
    let Some(f) = state_file() else { return };
    let v = json!({"version": 1, "items": items.iter().map(|r| json!({
        "path": r.path, "position_ns": r.position_ns, "duration_ns": r.duration_ns, "opened_unix": r.opened_unix})).collect::<Vec<_>>()});
    let r = (|| -> std::io::Result<()> {
        use std::io::Write;
        std::fs::create_dir_all(f.parent().unwrap())?;
        let tmp = f.with_extension("json.tmp");
        let mut h = std::fs::File::create(&tmp)?;
        h.write_all(serde_json::to_string_pretty(&v).unwrap().as_bytes())?;
        h.sync_all()?;
        std::fs::rename(&tmp, &f)
    })();
    log_line(
        json!({"event": "recent-saved", "why": why, "items": items.len(),
        "first": items.first().map(|r| json!({"path": r.path, "position_ns": r.position_ns})), "ok": r.is_ok(),
        "err": r.err().map(|e| e.to_string())}),
    );
}

// ---------------------------------------------------------------- oynatıcı

struct Ui {
    window: gtk::ApplicationWindow,
    stack: gtk::Stack,
    picture: gtk::Picture,
    play: gtk::Button,
    scale: gtk::Scale,
    pos: gtk::Label,
    dur: gtk::Label,
    mute: gtk::ToggleButton,
    volume: gtk::Scale,
    status: gtk::Label,
    empty_status: gtk::Label,
    home: gtk::Button,
    recent_box: gtk::Box,
    recent_list: gtk::ListBox,
    clear_btn: gtk::Button,
    resume_bar: gtk::Box,
    resume_label: gtk::Label,
    restart_btn: gtk::Button,
    sample_buttons: Vec<(String, gtk::Button)>,
    drag_source_widget: Option<gtk::Label>,
    yt_toggle: gtk::Button,
    yt_reveal: gtk::Revealer,
    yt_entry: gtk::Entry,
    yt_paste: gtk::Button,
    yt_open: gtk::Button,
    yt_status: gtk::Label,
    yt_watch: gtk::Button,
    web_box: gtk::Box,
    web_comments: gtk::Button,
    comments_scroll: gtk::ScrolledWindow,
    comments_list: gtk::ListBox,
    info_box: gtk::Box,
    info_title: gtk::Label,
    info_channel: gtk::Label,
    info_sub: gtk::Button,
    info_like: gtk::Button,
    info_save: gtk::MenuButton,
    save_box: gtk::Box,
    info_status: gtk::Label,
    comment_entry: gtk::Entry,
    comment_send: gtk::Button,
    mini: gtk::Box,
    mini_box: gtk::Box,
    mini_title: gtk::Label,
    web_auto: gtk::CheckButton,
    web_status: gtk::Label,
    web_fallback: gtk::Button,
    yt_queue_add: gtk::Button,
    queue_box: gtk::Box,
    queue_title: gtk::Label,
    queue_list: gtk::ListBox,
    queue_next: gtk::Button,
    queue_clear: gtk::Button,
    web_next: gtk::Button,
    search_entry: gtk::Entry,
    search_live: gtk::CheckButton,
    search_btn: gtk::Button,
    search_web: gtk::Button,
    search_status: gtk::Label,
    search_grid: gtk::FlowBox,
    grid_title: gtk::Label,
    content_stack: gtk::Stack,
    nav: gtk::ListBox,
    top_signin: gtk::Button,
    top_acct: gtk::MenuButton,
    top_web_label: gtk::Label,
    top_web_btn: gtk::Button,
    welcome_status: gtk::Label,
    side_box: gtk::Box,
    /// The watch page sidebar's width now (youtube.com's rule, `watch_sidebar_width`).
    side_scroll_w: Rc<Cell<i32>>,
    nav_subs: gtk::ListBox,
    nav_subs_head: gtk::Label,
    top_acct_label: gtk::Label,
    info_share: gtk::Button,
    info_avatar: gtk::Image,
    info_dislike: gtk::Button,
    info_desc: gtk::Label,
    info_more: gtk::Button,
    acct_status: gtk::Label,
    acct_connect: gtk::Button,
    acct_cancel: gtk::Button,
    acct_subs: gtk::Button,
    acct_lists: gtk::Button,
    acct_feed: gtk::Button,
    acct_web: gtk::Button,
    acct_web_status: gtk::Label,
    signin_box: gtk::Box,
    lists_list: gtk::ListBox,
    acct_logout: gtk::Button,
    acct_perms: gtk::Button,
    subs_list: gtk::ListBox,
    subs_more: gtk::Button,
    follow_toggle: gtk::Button,
    follow_reveal: gtk::Revealer,
    follow_entry: gtk::Entry,
    follow_add: gtk::Button,
    follow_refresh: gtk::Button,
    follow_import: gtk::Button,
    follow_status: gtk::Label,
    follow_title: gtk::Label,
    follow_chan_list: gtk::ListBox,
    follow_filter: gtk::Entry,
    follow_list: gtk::ListBox,
    follow_videos_note: gtk::Label,
    /// The home page's category chips (from YouTube's own answer).
    chip_scroll: gtk::ScrolledWindow,
    chip_box: gtk::Box,
    nav_scroll: gtk::ScrolledWindow,
    top_avatar: gtk::Image,
    comment_row: gtk::Box,
    info_subs: gtk::Label,
    info_stats: gtk::Label,
    info_like_count: gtk::Label,
}

#[derive(Default)]
struct Session {
    path: PathBuf,
    codec: Option<Codec>,
    plan: Vec<Kind>,
    idx: usize,
    pipeline: Option<gst::Pipeline>,
    watch: Option<gst::bus::BusWatchGuard>,
    first_frame: Arc<AtomicBool>,
    prerolled: bool,
    eos: bool,
    started_ms: i64,
    pending_seek: Option<(u64, &'static str)>,
    duration: Option<u64>,
    generation: u64,
    resume_from: Option<u64>,
    last_save_ms: i64,
    stopping: Vec<std::thread::JoinHandle<()>>,
}

/// The next page of the account list on screen.
struct YtCursor {
    /// `feed_gen` of the page it belongs to.
    gen: u64,
    /// `Lists::generation` (the account) it belongs to.
    lists_gen: u64,
    feed: Option<yt_lists::Feed>,
    playlist: Option<String>,
    token: String,
    /// Library: the playlists shown so far (the grid is redrawn with them).
    lists: Vec<(String, String, Option<u64>)>,
}

struct Player {
    ui: Ui,
    s: RefCell<Session>,
    recents: RefCell<Vec<Recent>>,
    dragging: Cell<bool>,
    programmatic: Cell<bool>,
    last_drag_log_ms: Cell<i64>,
    /// Son işaretçi konumu (pencere koordinatı); test kalibrasyonu için.
    last_pointer: Cell<Option<(f64, f64)>>,
    web: RefCell<Option<WebState>>,
    /// Oturumluk izleme sırası: yalnız bellekte; diske, geçmişe ve normal loglara yazılmaz.
    queue: RefCell<Vec<youtube::WatchUrl>>,
    /// Arama: yalnız bu oturumun belleği (sorgu geçmişi tutulmaz). Nesil sayacı eski yanıtları eler.
    search_gen: Cell<u64>,
    search_cancel: RefCell<Option<gio::Cancellable>>,
    search_session: RefCell<Option<webkit::soup::Session>>,
    search_hits: RefCell<Vec<search::Hit>>,
    search_rows: RefCell<Vec<(gtk::Button, gtk::Button)>>,
    /// Arama sonucundan gelen başlıklar (video kimliği → "başlık — kanal"); sıra satırları için.
    titles: RefCell<std::collections::HashMap<String, String>>,
    acct: RefCell<AccountState>,
    acct_cfg: Option<account::ClientConfig>,
    acct_ep: account::Endpoints,
    /// Kanal video listesi isteklerinin nesli (eski kanal yanıtı yenisini ezmez).
    channel_gen: Cell<u64>,
    /// Takip Ettiklerim: kanal listesi ve son videolar (follows.json); ağ yalnız Yenile ile.
    follow_channels: RefCell<Vec<follows::Channel>>,
    follow_videos: RefCell<Vec<follows::Video>>,
    follow_refreshed: Cell<Option<i64>>,
    follow_gen: Cell<u64>,
    auto_last: RefCell<Option<String>>,
    /// Oynatıcı tam ekrandayken: pencerenin önceki içeriği ve görünümün geri döneceği kutu.
    web_fs: RefCell<Option<WebFs>>,
    comments_gen: Cell<u64>,
    vinfo: RefCell<VState>,
    save_btns: RefCell<Vec<(String, gtk::CheckButton)>>,
    save_updating: Cell<bool>,
    feed_gen: Cell<u64>,
    thumb_session: RefCell<Option<webkit::soup::Session>>,
    thumb_gen: Cell<u64>,
    thumb_ok: Cell<u64>,
    thumb_fail: Cell<u64>,
    nav_mode: RefCell<String>,
    nav_subs_all: Cell<bool>,
    card_meta: RefCell<Vec<(String, gtk::Label, gtk::Label, String)>>,
    side_ids: RefCell<Vec<String>>,
    /// The open video's chapter starts (ms), from its watch page.
    chapters: RefCell<Vec<u64>>,
    /// The videos watched before the open one, latest last (Shift+P goes back).
    web_back: RefCell<Vec<String>>,
    web_net: RefCell<Option<webkit::NetworkSession>>,
    tele_filter: RefCell<Option<webkit::UserContentFilter>>,
    yt_signed: Cell<Option<bool>>,
    /// The signed-in account's own lists, through the WebKit session.
    yt_lists: yt_lists::Lists,
    /// The YouTube channel handle of the web session / of the Data API
    /// account: the Data API's personal pages run only for the same account.
    web_handle: RefCell<Option<String>>,
    oauth_handle: RefCell<Option<String>>,
    /// The channel the Data API's personal requests are bound to now.
    oauth_bound: RefCell<Option<String>>,
    /// Card thumbnails of the page on screen; aborted when the page changes.
    card_thumbs: RefCell<Option<webkit::soup::Session>>,
    /// Where the account list on screen continues ("Daha fazla göster").
    yt_cursor: RefCell<Option<YtCursor>>,
    yt_more: RefCell<Option<gtk::Box>>,
    signin_closing: Cell<bool>,
    follow_session: RefCell<Option<webkit::soup::Session>>,
    follow_rows: RefCell<Vec<(String, gtk::Button, gtk::Button)>>,
    /// Thumbnail height of the grid's cards, from the grid's width (logical pixels).
    card_h: Cell<i32>,
    /// The next page was asked for with the remote on its button.
    more_focus: Cell<bool>,
    /// The next-page button while its page is being read.
    more_loading: RefCell<Option<gtk::Widget>>,
    /// The web search on screen (query, live only): its next page is asked for with it.
    yt_query: RefCell<Option<(String, bool)>>,
    /// The side menu's subscriptions from youtube.com's `guide` (the web session's).
    yt_guide: RefCell<Vec<yt_lists::GuideSub>>,
    /// The side menu's "Keşfet" pages from the same answer.
    yt_explore: RefCell<Vec<yt_lists::GuideLink>>,
    /// The channel whose videos are on the grid (its continuation follows it).
    yt_channel: RefCell<Option<String>>,
    /// Library: the thumbnail and badge each playlist entry carried.
    list_meta: RefCell<std::collections::HashMap<String, (Option<String>, Option<String>)>>,
    /// The side menu as icons with a word under each (YouTube's mini guide).
    nav_compact: Cell<bool>,
}

type P = Rc<Player>;

impl Player {
    fn desktop_args(&self, path: &std::path::Path) -> Args {
        let mut a = default_args();
        a.input = path.to_path_buf();
        a.sink = SinkKind::Gtk4;
        a.audio = AudioOut::Desktop;
        a.hw_path = match std::env::var("YUTUBE_HW_PATH").as_deref() {
            Ok("gl") => HwPath::Gl,
            _ => HwPath::Download,
        };
        if let Ok(m) = std::env::var("YUTUBE_MODE") {
            a.mode = match m.as_str() {
                "sw" => Mode::Sw,
                "hw" => Mode::Hw,
                _ => Mode::Auto,
            };
        }
        a
    }

    fn set_status(&self, msg: &str) {
        self.ui.status.set_label(msg);
        self.ui.status.set_visible(!msg.is_empty());
    }

    fn file_label(path: &std::path::Path) -> String {
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string())
    }

    fn pipeline(&self) -> Option<gst::Pipeline> {
        self.s.borrow().pipeline.clone()
    }

    fn position(&self) -> Option<u64> {
        self.pipeline()
            .and_then(|p| p.query_position::<gst::ClockTime>())
            .map(|x| x.nseconds())
    }

    // ------------------------------------------------ son oynatılanlar

    /// Açık dosyanın konumunu listeye işler ve diske yazar (kapanış, dosya değişimi,
    /// duraklatma, EOS, 10 sn'lik periyot). Her karede yazılmaz.
    fn record_progress(&self, why: &str) {
        let (path, dur, eos, prerolled) = {
            let s = self.s.borrow();
            (s.path.clone(), s.duration, s.eos, s.prerolled)
        };
        if path.as_os_str().is_empty() || !prerolled {
            return;
        }
        let pos = if eos { 0 } else { self.position().unwrap_or(0) };
        {
            let mut r = self.recents.borrow_mut();
            if let Some(e) = r.iter_mut().find(|e| e.path == path) {
                e.position_ns = pos;
                if dur.is_some() {
                    e.duration_ns = dur;
                }
            }
        }
        self.s.borrow_mut().last_save_ms = glib::monotonic_time() / 1000;
        save_recents(&self.recents.borrow(), why);
    }

    fn touch_recent(&self, path: &std::path::Path) -> Option<u64> {
        let mut r = self.recents.borrow_mut();
        let prev = r.iter().position(|e| e.path == path).map(|i| r.remove(i));
        let resume = prev.as_ref().and_then(|e| {
            let d = e.duration_ns?;
            (e.position_ns >= RESUME_MIN_NS && e.position_ns + RESUME_TAIL_NS < d)
                .then_some(e.position_ns)
        });
        r.insert(
            0,
            Recent {
                path: path.to_path_buf(),
                position_ns: prev.as_ref().map(|e| e.position_ns).unwrap_or(0),
                duration_ns: prev.and_then(|e| e.duration_ns),
                opened_unix: now_unix(),
            },
        );
        r.truncate(RECENT_MAX);
        drop(r);
        save_recents(&self.recents.borrow(), "open");
        resume
    }

    fn remove_recent(&self, path: &std::path::Path) {
        self.recents.borrow_mut().retain(|e| e.path != path);
        save_recents(&self.recents.borrow(), "remove-missing");
    }

    fn clear_recents(self: &P) {
        self.recents.borrow_mut().clear();
        save_recents(&[], "clear");
        log_line(json!({"event": "recent-cleared"}));
        self.refresh_recents();
    }

    fn recent_rows(&self) -> Vec<(PathBuf, gtk::ListBoxRow)> {
        let mut v = vec![];
        let mut ch = self.ui.recent_list.first_child();
        while let Some(w) = ch {
            if let Ok(r) = w.clone().downcast::<gtk::ListBoxRow>() {
                if let Some(path) =
                    unsafe { r.data::<PathBuf>("yutube-path").map(|d| d.as_ref().clone()) }
                {
                    v.push((path, r));
                }
            }
            ch = w.next_sibling();
        }
        v
    }

    fn refresh_recents(self: &P) {
        let list = &self.ui.recent_list;
        while let Some(c) = list.first_child() {
            list.remove(&c);
        }
        let items = self.recents.borrow().clone();
        self.ui.recent_box.set_visible(!items.is_empty());
        for e in items {
            let row = gtk::ListBoxRow::new();
            let b = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            b.set_margin_top(8);
            b.set_margin_bottom(8);
            b.set_margin_start(12);
            b.set_margin_end(12);
            let name = gtk::Label::new(Some(&Self::file_label(&e.path)));
            name.set_xalign(0.0);
            name.set_hexpand(true);
            name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            let exists = e.path.is_file();
            let detail = if !exists {
                "Bulunamadı".to_string()
            } else {
                match e.duration_ns {
                    Some(d) if e.position_ns >= 1_000_000_000 => {
                        format!("{} / {}", fmt_time(e.position_ns), fmt_time(d))
                    }
                    Some(d) => fmt_time(d),
                    None => String::new(),
                }
            };
            let info = gtk::Label::new(Some(&detail));
            info.add_css_class("dim-label");
            info.add_css_class("numeric");
            b.append(&name);
            if exists {
                b.append(&info);
            } else {
                // Yalnız renge bağlı değil: uyarı simgesi + kalın metin; seçili/üzerinde satırda renk satırdan gelir.
                let miss = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                miss.add_css_class("yutube-missing");
                miss.append(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
                miss.append(&gtk::Label::new(Some("Bulunamadı")));
                b.append(&miss);
            }
            row.set_child(Some(&b));
            row.set_tooltip_text(Some(&e.path.display().to_string()));
            unsafe { row.set_data("yutube-path", e.path.clone()) };
            list.append(&row);
        }
    }

    // ------------------------------------------------ hat yaşam döngüsü

    fn stop_pipeline(&self, s: &mut Session) {
        s.watch = None;
        if let Some(p) = s.pipeline.take() {
            let path = s.path.clone();
            let h = std::thread::spawn(move || {
                let r = p.set_state(gst::State::Null);
                log_line(
                    json!({"event": "pipeline-null", "file": path, "result": format!("{r:?}")}),
                );
            });
            s.stopping.push(h);
        }
        s.generation += 1;
        s.prerolled = false;
    }

    fn teardown(&self, why: &str) {
        self.record_progress(why);
        let mut s = self.s.borrow_mut();
        self.stop_pipeline(&mut s);
    }

    fn go_home(self: &P) {
        self.stop_web("home");
        self.teardown("home");
        self.s.borrow_mut().path = PathBuf::new();
        self.ui.picture.set_paintable(gdk::Paintable::NONE);
        self.ui.window.set_title(Some("YuTube"));
        self.ui.empty_status.set_label("");
        self.ui.empty_status.set_visible(false);
        self.ui.resume_bar.set_visible(false);
        self.set_status("");
        self.refresh_recents();
        self.ui.stack.set_visible_child_name("empty");
        self.ui.home.set_visible(false);
        // The remote needs somewhere to be: the watch page that had the focus is gone. The
        // guide's chosen row takes it (as youtube.com's back button lands on the page left).
        if gtk::prelude::GtkWindowExt::focus(&self.ui.window).is_none_or(|f| !f.is_mapped()) {
            let row = self.ui.nav.selected_row().or_else(|| self.ui.nav.row_at_index(0));
            if let Some(r) = row {
                glib::idle_add_local_once(move || {
                    r.grab_focus();
                });
            }
        }
        log_line(json!({"event": "home"}));
    }

    /// Yeni dosya: önceki hattın konumunu yaz, kapat, codec'i UI dışında bul, planı kur.
    fn open(self: &P, path: PathBuf, via: &str) {
        self.stop_web("local-open");
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        self.teardown("file-change");
        let name = Self::file_label(&path);
        log_line(json!({"event": "open", "file": path, "via": via}));
        if !path.is_file() {
            let known = self.recents.borrow().iter().any(|e| e.path == path);
            if known {
                self.remove_recent(&path);
            }
            let msg = if known {
                format!("{name} artık bulunamıyor; son oynatılanlardan kaldırıldı")
            } else {
                format!("{name} bulunamadı")
            };
            log_line(
                json!({"event": "error", "stage": "missing", "file": path, "message": msg, "removed_from_recent": known}),
            );
            self.s.borrow_mut().path = PathBuf::new();
            self.show_error(&msg);
            return;
        }
        self.ui.window.set_title(Some(&format!("{name} — YuTube")));
        self.set_status("");
        self.ui.empty_status.set_visible(false);
        self.ui.picture.set_paintable(gdk::Paintable::NONE);
        self.ui.scale.set_sensitive(false);
        self.ui.resume_bar.set_visible(false);
        self.update_time(0, None);
        let resume = self.touch_recent(&path);
        {
            let mut s = self.s.borrow_mut();
            s.path = path.clone();
            s.duration = None;
            s.eos = false;
            s.resume_from = resume;
        }
        let gen = self.s.borrow().generation;
        let me = self.clone();
        glib::spawn_future_local(async move {
            let p2 = path.clone();
            let codec = gio::spawn_blocking(move || detect_codec(&p2))
                .await
                .ok()
                .flatten();
            if me.s.borrow().generation != gen {
                return;
            }
            let Some(codec) = codec else {
                let msg = format!("{name}: açılamadı (WebM VP9/AV1 video akışı bulunamadı)");
                log_line(
                    json!({"event": "error", "stage": "detect", "file": path, "message": msg}),
                );
                me.remove_recent(&path);
                me.s.borrow_mut().path = PathBuf::new();
                me.show_error(&msg);
                return;
            };
            let args = me.desktop_args(&path);
            let hw: Vec<Kind> = AUTO_BACKENDS
                .iter()
                .filter(|b| probe_backend(**b, codec, args.hw_path).is_ok())
                .map(|b| Kind::Hw(*b))
                .collect();
            let plan: Vec<Kind> = match args.mode {
                Mode::Sw => vec![Kind::Sw],
                Mode::Hw => hw.clone(),
                Mode::Auto => hw.iter().copied().chain([Kind::Sw]).collect(),
            };
            log_line(
                json!({"event": "plan", "codec": format!("{codec:?}"), "hw_path": format!("{:?}", args.hw_path),
                "plan": plan.iter().map(|k| k.label()).collect::<Vec<_>>(), "resume_from_ns": resume}),
            );
            {
                let mut s = me.s.borrow_mut();
                s.codec = Some(codec);
                s.plan = plan;
                s.idx = 0;
            }
            me.start_attempt();
        });
    }

    /// Hata: dosya açma eylemi erişilebilir kalsın. Hat yoksa başlangıç sayfası + mesaj.
    fn show_error(self: &P, msg: &str) {
        if self.pipeline().is_some() {
            self.set_status(msg);
        } else {
            self.refresh_recents();
            self.ui.stack.set_visible_child_name("empty");
            self.ui.home.set_visible(false);
            self.ui.window.set_title(Some("YuTube"));
            self.ui.empty_status.set_label(msg);
            self.ui.empty_status.set_visible(true);
            self.set_status(msg);
        }
        self.ui.play.set_icon_name("media-playback-start-symbolic");
    }

    fn start_attempt(self: &P) {
        let (path, codec, kind) = {
            let s = self.s.borrow();
            match s.plan.get(s.idx) {
                Some(k) => (s.path.clone(), s.codec.unwrap(), *k),
                None => {
                    let name = Self::file_label(&s.path);
                    drop(s);
                    self.show_error(&format!("{name}: uygun çözücü yok"));
                    return;
                }
            }
        };
        let name = Self::file_label(&path);
        let args = attempt_args(&self.desktop_args(&path), kind, Some(codec), is_rk3588());
        let chain = match build_video_chain(codec, kind, &args) {
            Ok(c) => c,
            Err(e) => return self.attempt_failed(&e),
        };
        let audio = match build_audio_chain(&args) {
            Ok(c) => c,
            Err(e) => return self.attempt_failed(&e),
        };
        chain[2].set_property("name", "vdec");
        let sink = chain.last().unwrap().clone();
        let paintable = sink.property::<gdk::Paintable>("paintable");
        self.ui.picture.set_paintable(Some(&paintable));

        let pipeline = gst::Pipeline::new();
        let src = gst::ElementFactory::make("filesrc")
            .property("location", path.to_str().unwrap_or_default())
            .build()
            .unwrap();
        let demux = match make("matroskademux") {
            Ok(d) => d,
            Err(e) => return self.attempt_failed(&e),
        };
        if args.start_latency_ms > 0 {
            pipeline.set_latency(gst::ClockTime::from_mseconds(args.start_latency_ms));
        }
        pipeline.add_many([&src, &demux]).unwrap();
        pipeline.add_many(&chain).unwrap();
        src.link(&demux).unwrap();
        if let Err(e) = gst::Element::link_many(&chain) {
            return self.attempt_failed(&format!("video zinciri bağlanamadı: {e}"));
        }
        let audio_pending = Arc::new(Mutex::new(Some(audio)));
        let vhead = chain[0].static_pad("sink").unwrap();
        let pw = pipeline.downgrade();
        demux.connect_pad_added(move |_, pad| {
            let Some(pipeline) = pw.upgrade() else { return };
            let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
            if codec_of(&caps).is_some() {
                if !vhead.is_linked() {
                    let _ = pad.link(&vhead);
                }
            } else if caps
                .structure(0)
                .map(|s| s.name() == "audio/x-opus")
                .unwrap_or(false)
            {
                if let Some(a) = audio_pending.lock().unwrap().take() {
                    pipeline.add_many(&a).unwrap();
                    let _ = gst::Element::link_many(&a);
                    for e in a.iter().rev() {
                        let _ = e.sync_state_with_parent();
                    }
                    let _ = pad.link(&a[0].static_pad("sink").unwrap());
                }
            }
        });

        let first = Arc::new(AtomicBool::new(false));
        let f2 = first.clone();
        let dec_name = chain[2]
            .factory()
            .map(|f| f.name().to_string())
            .unwrap_or_default();
        let kind_label = kind.label();
        sink.static_pad("sink").unwrap().add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            if !f2.swap(true, Ordering::SeqCst) {
                let (mem, pts) = match &info.data {
                    Some(gst::PadProbeData::Buffer(b)) => (mem_type(b), b.pts().map(|t| t.nseconds())),
                    _ => (String::new(), None),
                };
                log_line(json!({"event": "first-frame", "attempt": kind_label, "decoder": dec_name, "pts_ns": pts,
                    "sink_caps": pad.current_caps().map(|c| c.to_string()), "memory": mem}));
            }
            gst::PadProbeReturn::Ok
        });

        let gen = {
            let mut s = self.s.borrow_mut();
            s.first_frame = first;
            s.prerolled = false;
            s.eos = false;
            s.pending_seek = None;
            s.started_ms = glib::monotonic_time() / 1000;
            s.generation += 1;
            s.generation
        };
        let me = Rc::downgrade(self);
        let watch = pipeline
            .bus()
            .unwrap()
            .add_watch_local(move |_, msg| {
                if let Some(me) = me.upgrade() {
                    if me.s.borrow().generation == gen {
                        me.on_message(msg);
                    }
                }
                glib::ControlFlow::Continue
            })
            .expect("bus watch");
        log_line(
            json!({"event": "attempt", "file": name, "attempt": kind.label(), "decoder": chain[2].factory().map(|f| f.name().to_string()),
            "elements": chain.iter().map(|e| e.factory().map(|f| f.name().to_string()).unwrap_or_default()).collect::<Vec<_>>()}),
        );
        {
            let mut s = self.s.borrow_mut();
            s.pipeline = Some(pipeline.clone());
            s.watch = Some(watch);
        }
        self.ui.stack.set_visible_child_name("video");
        self.ui.home.set_visible(true);
        self.ui.picture.grab_focus();
        set_state_async(&pipeline, gst::State::Paused);
    }

    fn attempt_failed(self: &P, reason: &str) {
        let (kind, more, first, name) = {
            let s = self.s.borrow();
            (
                s.plan.get(s.idx).copied(),
                s.idx + 1 < s.plan.len(),
                s.first_frame.load(Ordering::SeqCst),
                Self::file_label(&s.path),
            )
        };
        if let Some(k) = kind {
            if k.is_hw() && more && !first {
                log_line(json!({"event": "fallback", "from": k.label(), "reason": reason}));
                {
                    // Fallback'te kayıt yazılmaz: konum henüz yok.
                    let mut s = self.s.borrow_mut();
                    self.stop_pipeline(&mut s);
                    s.idx += 1;
                }
                return self.start_attempt();
            }
        }
        log_line(json!({"event": "error", "attempt": kind.map(|k| k.label()), "message": reason}));
        {
            let mut s = self.s.borrow_mut();
            self.stop_pipeline(&mut s);
            s.path = PathBuf::new();
        }
        self.ui.scale.set_sensitive(false);
        self.show_error(&format!("{name}: oynatılamadı — {reason}"));
    }

    fn on_message(self: &P, msg: &gst::Message) {
        use gst::MessageView as M;
        match msg.view() {
            M::Error(e) => {
                let src = msg.src().map(|s| s.name().to_string()).unwrap_or_default();
                self.attempt_failed(&format!("{src}: {}", e.error()));
            }
            M::Application(a) => {
                if let Some(st) = a.structure() {
                    if st.name() == "yutube-error" {
                        let r = st.get::<String>("reason").unwrap_or_default();
                        self.attempt_failed(&r);
                    }
                }
            }
            M::Eos(_) => {
                self.s.borrow_mut().eos = true;
                if let Some(p) = self.pipeline() {
                    set_state_async(&p, gst::State::Paused);
                }
                self.ui.play.set_icon_name("media-playback-start-symbolic");
                self.set_status("Bitti");
                let d = self.s.borrow().duration;
                if let Some(d) = d {
                    self.programmatic.set(true);
                    self.ui.scale.set_value(d as f64 / 1e9);
                    self.programmatic.set(false);
                    self.update_time(d, Some(d));
                }
                log_line(json!({"event": "eos", "file": self.s.borrow().path}));
                self.record_progress("eos");
            }
            M::AsyncDone(_) => {
                let p = self.pipeline();
                if !self.s.borrow().prerolled {
                    self.s.borrow_mut().prerolled = true;
                    if let Some(p) = &p {
                        let d = p.query_duration::<gst::ClockTime>().map(|d| d.nseconds());
                        self.s.borrow_mut().duration = d;
                        self.ui.scale.set_range(0.0, d.unwrap_or(0) as f64 / 1e9);
                        self.ui.scale.set_sensitive(d.is_some());
                        self.update_time(0, d);
                        let resume = self.s.borrow_mut().resume_from.take();
                        log_line(
                            json!({"event": "prerolled", "duration_ns": d, "resume_from_ns": resume}),
                        );
                        match resume {
                            Some(t) => {
                                // Kaldığı yerden: seek ve PLAYING aynı sıralı çağrıda.
                                self.s.borrow_mut().pending_seek = Some((t, "resume"));
                                self.ui.resume_label.set_label(&format!(
                                    "Kaldığınız yerden devam: {}",
                                    fmt_time(t)
                                ));
                                self.ui.resume_bar.set_visible(true);
                                p.call_async(move |p| {
                                    let _ = p.seek_simple(
                                        gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                                        gst::ClockTime::from_nseconds(t),
                                    );
                                    let _ = p.set_state(gst::State::Playing);
                                });
                                let bar = self.ui.resume_bar.downgrade();
                                glib::timeout_add_local_once(Duration::from_secs(12), move || {
                                    if let Some(b) = bar.upgrade() {
                                        b.set_visible(false);
                                    }
                                });
                            }
                            None => set_state_async(p, gst::State::Playing),
                        }
                        return;
                    }
                }
                let pending = self.s.borrow_mut().pending_seek.take();
                if let (Some((t, src)), Some(p)) = (pending, p) {
                    let pos = p.query_position::<gst::ClockTime>().map(|x| x.nseconds());
                    log_line(
                        json!({"event": "seek-done", "source": src, "target_ns": t, "position_ns": pos,
                        "error_ms": pos.map(|x| (x as i64 - t as i64) as f64 / 1e6)}),
                    );
                }
            }
            M::StateChanged(sc) => {
                if msg
                    .src()
                    .map(|s| s.type_() == gst::Pipeline::static_type())
                    .unwrap_or(false)
                {
                    let playing = sc.current() == gst::State::Playing;
                    self.ui.play.set_icon_name(if playing {
                        "media-playback-pause-symbolic"
                    } else {
                        "media-playback-start-symbolic"
                    });
                    log_line(json!({"event": "state", "state": format!("{:?}", sc.current())}));
                }
            }
            _ => {}
        }
    }

    fn toggle_play(self: &P, source: &str) {
        let Some(p) = self.pipeline() else { return };
        let (_, cur, pending) = p.state(gst::ClockTime::ZERO);
        let target = if pending != gst::State::VoidPending {
            pending
        } else {
            cur
        };
        log_line(json!({"event": "toggle-play", "source": source, "from": format!("{target:?}")}));
        if target == gst::State::Playing {
            set_state_async(&p, gst::State::Paused);
            self.record_progress("pause");
        } else {
            let was_eos = std::mem::replace(&mut self.s.borrow_mut().eos, false);
            self.set_status("");
            if was_eos {
                self.s.borrow_mut().pending_seek = Some((0, "replay"));
                p.call_async(|p| {
                    let _ = p.seek_simple(
                        gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                        gst::ClockTime::ZERO,
                    );
                    let _ = p.set_state(gst::State::Playing);
                });
            } else {
                set_state_async(&p, gst::State::Playing);
            }
        }
    }

    fn seek(&self, target_ns: u64, source: &'static str) {
        let Some(p) = self.pipeline() else { return };
        let target_ns = match self.s.borrow().duration {
            Some(d) => target_ns.min(d),
            None => target_ns,
        };
        p.call_async(move |p| {
            let r = p.seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                gst::ClockTime::from_nseconds(target_ns),
            );
            if r.is_err() {
                log_line(json!({"event": "seek-failed", "target_ns": target_ns}));
            }
        });
        let was_eos = {
            let mut s = self.s.borrow_mut();
            s.pending_seek = Some((target_ns, source));
            std::mem::replace(&mut s.eos, false)
        };
        if was_eos {
            self.set_status("");
        }
        log_line(json!({"event": "seek-request", "source": source, "target_ns": target_ns}));
    }

    fn update_time(&self, pos: u64, dur: Option<u64>) {
        self.ui.pos.set_label(&fmt_time(pos));
        self.ui
            .dur
            .set_label(&dur.map(fmt_time).unwrap_or_else(|| "0:00".into()));
    }

    fn tick(self: &P) {
        let Some(p) = self.pipeline() else { return };
        let dur = self.s.borrow().duration;
        let now = glib::monotonic_time() / 1000;
        if self.dragging.get() {
            // Sürüklerken tutamaç kullanıcıda: oynatma konumu ona yazılmaz.
            let v = self.ui.scale.value();
            self.update_time((v * 1e9) as u64, dur);
            if now - self.last_drag_log_ms.get() >= 300 {
                self.last_drag_log_ms.set(now);
                log_line(
                    json!({"event": "drag-hold", "scale_s": v, "playback_s": self.position().map(|x| x as f64 / 1e9)}),
                );
            }
            return;
        }
        let (first, started, prerolled, busy) = {
            let s = self.s.borrow();
            (
                s.first_frame.load(Ordering::SeqCst),
                s.started_ms,
                s.prerolled,
                s.pending_seek.is_some() || s.eos,
            )
        };
        if !first && !prerolled && started > 0 && now - started > 5000 {
            self.s.borrow_mut().started_ms = 0;
            let reason = p
                .by_name("vdec")
                .and_then(|d| d.static_pad("src"))
                .map(|pad| {
                    format!(
                        "ilk video karesi 5 sn içinde gelmedi (vdec last_flow={:?})",
                        pad.last_flow_result()
                    )
                })
                .unwrap_or_else(|| "ilk video karesi 5 sn içinde gelmedi".into());
            self.attempt_failed(&reason);
            return;
        }
        if busy {
            return;
        }
        if let Some(pos) = p.query_position::<gst::ClockTime>() {
            self.programmatic.set(true);
            self.ui.scale.set_value(pos.seconds_f64());
            self.programmatic.set(false);
            self.update_time(pos.nseconds(), dur);
        }
        if p.current_state() == gst::State::Playing
            && now - self.s.borrow().last_save_ms >= SAVE_EVERY_MS
        {
            self.record_progress("periodic");
        }
    }

    fn apply_volume(&self) {
        if let Some(v) = self.pipeline().and_then(|p| p.by_name("vol")) {
            v.set_property("volume", self.ui.volume.value());
            v.set_property("mute", self.ui.mute.is_active());
        }
    }

    /// Full-screen video: everything around the view is hidden and the window goes full
    /// screen; the view stays where it is. Moving it into another container would tear down
    /// the video plane's subsurface (plane.rs) and the page's GL surface on every switch.
    fn web_fullscreen(self: &P, view: &webkit::WebView, on: bool) {
        let Some((native_watch, osd)) = self.web.borrow().as_ref()
            .filter(|ws| &ws.view == view).map(|ws| (ws.native_watch, ws.osd.clone())) else {
            return;
        };
        if !on {
            if native_watch {
                web_osd::command(view, "window.__yutubeFullscreen?.(false);");
            }
            self.leave_web_fullscreen(view, native_watch);
            if let Some(osd) = osd {
                osd.set_fullscreen(false);
            }
            return;
        }
        if self.web_fs.borrow().is_some() {
            return;
        }
        let from_mini = self.ui.mini.is_visible();
        if from_mini {
            self.expand_web();
        }
        let win = &self.ui.window;
        let made_fullscreen = !win.is_fullscreen();
        if native_watch {
            web_osd::command(view, "window.__yutubeFullscreen?.(true);");
        }
        if !native_watch {
            plane::suspend(400);
        }
        let mut hidden: Vec<gtk::Widget> = Vec::new();
        let mut margins: Vec<(gtk::Widget, [i32; 4])> = Vec::new();
        let mut watch_height = -1;
        // The player box gives up its 16:9 size and fills the window.
        if let Some(b) = class_ancestor(&plane::outer(view), "yutube-video") {
            watch_height = b.height_request();
            b.add_css_class("yt-fs");
            b.set_size_request(-1, -1);
            b.set_halign(gtk::Align::Fill);
            b.set_valign(gtk::Align::Fill);
            b.set_vexpand(true);
        }
        let mut w: gtk::Widget = plane::outer(view);
        while let Some(parent) = w.parent() {
            if parent == *win.upcast_ref::<gtk::Widget>() {
                break;
            }
            margins.push((
                w.clone(),
                [w.margin_start(), w.margin_end(), w.margin_top(), w.margin_bottom()],
            ));
            w.set_margin_start(0);
            w.set_margin_end(0);
            w.set_margin_top(0);
            w.set_margin_bottom(0);
            if !parent.is::<gtk::Stack>() {
                let mut c = parent.first_child();
                while let Some(ch) = c {
                    c = ch.next_sibling();
                    if ch != w && ch.is_visible() {
                        ch.set_visible(false);
                        hidden.push(ch);
                    }
                }
            }
            if let Some(sc) = parent.downcast_ref::<gtk::ScrolledWindow>() {
                sc.vadjustment().set_value(0.0);
                sc.hadjustment().set_value(0.0);
            }
            w = parent;
        }
        // On the television the window is already full screen; only a window this made full
        // screen goes back.
        *self.web_fs.borrow_mut() = Some(WebFs {
            hidden, margins, made_fullscreen, watch_height,
        });
        if made_fullscreen {
            win.fullscreen();
        }
        view.grab_focus();
        if let Some(osd) = osd {
            osd.set_fullscreen(true);
        }
        log_line(json!({"event": "web-fullscreen", "on": true}));
    }

    fn leave_web_fullscreen(&self, view: &webkit::WebView, native_watch: bool) {
        let Some(fs) = self.web_fs.borrow_mut().take() else {
            return;
        };
        if !native_watch {
            plane::suspend(400);
        }
        if let Some(b) = class_ancestor(&plane::outer(view), "yutube-video") {
            b.remove_css_class("yt-fs");
            // Restore the watch height before showing its siblings. In the kiosk,
            // the window size is unchanged and an unconstrained frame in between
            // briefly stretches the WebView almost to the full screen height.
            let height = if native_watch && !fs.made_fullscreen { fs.watch_height } else { -1 };
            b.set_size_request(-1, height);
            b.set_vexpand(false);
            b.set_valign(gtk::Align::Start);
        }
        for (w, m) in fs.margins {
            w.set_margin_start(m[0]);
            w.set_margin_end(m[1]);
            w.set_margin_top(m[2]);
            w.set_margin_bottom(m[3]);
        }
        for w in fs.hidden {
            w.set_visible(true);
        }
        if fs.made_fullscreen {
            self.ui.window.unfullscreen();
        }
        log_line(json!({"event": "web-fullscreen", "on": false}));
    }

    fn toggle_web_fullscreen(self: &P, view: &webkit::WebView) {
        if self.web.borrow().as_ref().is_some_and(|ws| ws.native_watch && &ws.view == view) {
            let enter = self.web_fs.borrow().is_none();
            self.web_fullscreen(view, enter);
            return;
        }
        if self.web_fs.borrow().is_some() {
            web_osd::command(view, "if(document.fullscreenElement)document.exitFullscreen();");
            self.web_fullscreen(view, false);
        } else {
            web_osd::command(view, "const frame=player.getIframe?.()||player;if(!document.fullscreenElement)frame.requestFullscreen().catch(()=>{});");
            let (me, view) = (Rc::downgrade(self), view.downgrade());
            glib::timeout_add_local_once(std::time::Duration::from_millis(600), move || {
                if let (Some(me), Some(view)) = (me.upgrade(), view.upgrade()) {
                    me.web_fullscreen(&view, true);
                }
            });
        }
    }

    fn set_fullscreen(&self, on: bool, source: &str) {
        if on {
            self.ui.window.fullscreen();
        } else {
            self.ui.window.unfullscreen();
        }
        log_line(json!({"event": "fullscreen-request", "on": on, "source": source}));
    }

    /// Alanı doğrula; geçerliyse açılacak standart adresi göster. Ağ isteği yok.
    fn yt_validate(&self) -> Option<youtube::WatchUrl> {
        let text = self.ui.yt_entry.text().to_string();
        let st = &self.ui.yt_status;
        st.remove_css_class("error");
        st.remove_css_class("success");
        if text.trim().is_empty() {
            st.set_label("");
            self.ui.yt_open.set_sensitive(false);
            self.ui.yt_watch.set_sensitive(false);
            self.ui.yt_queue_add.set_sensitive(false);
            return None;
        }
        if text.split_whitespace().count() > 1 {
            // Birden çok bağlantı: yalnız sıraya eklenebilir (izle/aç tek bağlantı içindir).
            let (ok, bad) = youtube::parse_many(&text);
            self.ui.yt_open.set_sensitive(false);
            self.ui.yt_watch.set_sensitive(false);
            self.ui.yt_queue_add.set_sensitive(!ok.is_empty());
            if !bad.is_empty() {
                st.add_css_class("error");
            }
            st.set_label(&format!(
                "{} geçerli bağlantı{}",
                ok.len(),
                if bad.is_empty() {
                    String::new()
                } else {
                    format!(
                        ", {} geçersiz (ilk: {} — {})",
                        bad.len(),
                        bad[0].0,
                        bad[0].1
                    )
                }
            ));
            return None;
        }
        match youtube::parse(&text) {
            Ok(w) => {
                st.set_label(&format!("Açılacak: {}", w.canonical()));
                self.ui.yt_open.set_sensitive(true);
                self.ui.yt_watch.set_sensitive(true);
                self.ui.yt_queue_add.set_sensitive(true);
                Some(w)
            }
            Err(e) => {
                st.add_css_class("error");
                st.set_label(&format!("⚠ {e}"));
                self.ui.yt_open.set_sensitive(false);
                self.ui.yt_watch.set_sensitive(false);
                self.ui.yt_queue_add.set_sensitive(false);
                None
            }
        }
    }

    /// Kullanıcının açık eylemi: standart adresi sistem tarayıcısında aç (GIO; kabuk yok).
    /// Bu oynatıcı içinde oynatma değildir.
    fn yt_open_requested(self: &P, via: &str) {
        let Some(w) = self.yt_validate() else {
            log_line(
                json!({"event": "yt-open-rejected", "via": via, "status": self.ui.yt_status.label().to_string()}),
            );
            return;
        };
        log_line(
            json!({"event": "yt-open", "via": via, "url": w.canonical(), "kind": w.kind, "start_s": w.start_s}),
        );
        self.launch_in_browser(w.canonical(), via);
    }

    /// "YuTube'da izle": yerel oynatmayı durdur, yeni geçici oturumla resmî gömülü oynatıcıyı aç.
    /// Otomatik oynatma yok; oynatmayı kullanıcı oynatıcının kendi düğmesiyle başlatır.
    fn yt_watch_requested(self: &P, via: &str) {
        let Some(w) = self.yt_validate() else {
            log_line(
                json!({"event": "yt-watch-rejected", "via": via, "status": self.ui.yt_status.label().to_string()}),
            );
            return;
        };
        self.open_web(w, via);
    }

    /// "Sıraya ekle": alandaki bir ya da birden çok doğrulanmış bağlantıyı oturum sırasına ekler.
    /// Ağ isteği ve WebKit yok; başlık/küçük resim alınmaz.
    fn queue_add_requested(self: &P, via: &str) {
        let text = self.ui.yt_entry.text().to_string();
        let (ok, bad) = youtube::parse_many(&text);
        let (mut added, mut dup) = (0, 0);
        {
            let mut q = self.queue.borrow_mut();
            for w in ok {
                if q.iter().any(|x| x.canonical() == w.canonical()) || q.len() >= 50 {
                    dup += 1;
                } else {
                    q.push(w);
                    added += 1;
                }
            }
        }
        let st = &self.ui.yt_status;
        st.remove_css_class("error");
        st.remove_css_class("success");
        let mut msg = format!("Sıraya {added} bağlantı eklendi");
        if dup > 0 {
            msg += &format!(", {dup} zaten sırada");
        }
        if let Some((tok, e)) = bad.first() {
            msg += &format!("; {} reddedildi (ilk: {tok} — {e})", bad.len());
            st.add_css_class("error");
        } else if added > 0 {
            st.add_css_class("success");
        }
        st.set_label(&msg);
        if added > 0 && bad.is_empty() {
            self.ui.yt_entry.set_text("");
            st.set_label(&msg);
        }
        log_line(
            json!({"event": "queue-add", "via": via, "added": added, "duplicate": dup, "rejected": bad.len(),
            "queue": self.queue_ids()}),
        );
        self.refresh_queue();
    }

    fn queue_ids(&self) -> Vec<String> {
        self.queue
            .borrow()
            .iter()
            .map(|w| w.video_id.clone())
            .collect()
    }

    /// Sıradan bir öğeyi çıkarıp resmî oynatıcıda aç (varsa önceki web paneli önce kapanır).
    fn queue_open(self: &P, idx: usize, via: &str) {
        let w = {
            let mut q = self.queue.borrow_mut();
            if idx >= q.len() {
                return;
            }
            q.remove(idx)
        };
        log_line(
            json!({"event": "queue-open", "via": via, "video_id": w.video_id, "start_s": w.start_s, "left": self.queue_ids()}),
        );
        self.refresh_queue();
        self.open_web(w, via);
    }

    fn queue_remove(self: &P, idx: usize) {
        if idx < self.queue.borrow().len() {
            self.queue.borrow_mut().remove(idx);
        }
        log_line(json!({"event": "queue-remove", "index": idx, "queue": self.queue_ids()}));
        self.refresh_queue();
    }

    fn refresh_queue(self: &P) {
        let ui = &self.ui;
        while let Some(r) = ui.queue_list.first_child() {
            ui.queue_list.remove(&r);
        }
        let q = self.queue.borrow().clone();
        for (i, w) in q.iter().enumerate() {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.set_margin_start(6);
            row.set_margin_end(6);
            row.set_margin_top(3);
            row.set_margin_bottom(3);
            let name = match self.titles.borrow().get(&w.video_id) {
                Some(t) => format!("{} ({})", t, w.short()),
                None => w.short(),
            };
            let l = gtk::Label::new(Some(&format!("{}. {}", i + 1, name)));
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            l.set_hexpand(true);
            l.set_xalign(0.0);
            l.set_tooltip_text(Some(&w.canonical()));
            let watch = gtk::Button::with_label("İzle");
            let rm = gtk::Button::with_label("Çıkar");
            let p = self.clone();
            watch.connect_clicked(move |_| p.queue_open(i, "queue-row"));
            let p = self.clone();
            rm.connect_clicked(move |_| p.queue_remove(i));
            row.append(&l);
            row.append(&watch);
            row.append(&rm);
            ui.queue_list.append(&row);
        }
        ui.queue_box.set_visible(!q.is_empty());
        ui.queue_title
            .set_label(&format!("İzleme sırası ({}) — bu oturumda", q.len()));
        match q.first() {
            Some(w) => {
                ui.web_next.set_visible(true);
                ui.web_next.set_label(&format!("Sıradaki: {}", w.short()));
            }
            None => ui.web_next.set_visible(false),
        }
    }

    /// Test kipinde yerel kontrollü uç nokta kullanılabilir; ürün kipinde her zaman resmî uç nokta.
    fn search_endpoint() -> (String, bool) {
        if let Some(e) = test_env("YUTUBE_TEST_SEARCH_ENDPOINT").filter(|e| !e.is_empty()) {
            return (e, true);
        }
        (search::ENDPOINT.to_string(), false)
    }

    fn search_key() -> Option<String> {
        std::env::var("YUTUBE_YOUTUBE_API_KEY")
            .ok()
            .filter(|k| !k.trim().is_empty())
    }

    fn search_set_status(&self, msg: &str, err: bool) {
        let st = &self.ui.search_status;
        st.remove_css_class("error");
        if err {
            st.add_css_class("error");
        }
        st.set_label(msg);
        // youtube.com shows no counts ("37 video"): only loading, notices and problems.
        st.set_visible(!msg.is_empty() && !msg.starts_with(|c: char| c.is_ascii_digit()));
    }

    fn acct_token(&self) -> Option<String> {
        let a = self.acct.borrow();
        match (&a.token, a.phase) {
            (Some(t), AcctPhase::Connected) if glib::monotonic_time() / 1000 < a.expires_at_ms => {
                Some(t.clone())
            }
            _ => None,
        }
    }

    fn acct_set_status(&self, msg: &str, err: bool) {
        let st = &self.ui.acct_status;
        st.remove_css_class("error");
        if err {
            st.add_css_class("error");
        }
        st.set_label(msg);
        if msg != "Bağlı değil." {
            self.ui.welcome_status.set_label(msg);
        }
    }

    fn acct_refresh_ui(&self) {
        let ui = &self.ui;
        let a = self.acct.borrow();
        let phase = a.phase;
        let upgrade = phase == AcctPhase::Connected && !a.write;
        ui.acct_connect
            .set_sensitive(self.acct_cfg.is_some() && (phase == AcctPhase::Idle || upgrade));
        ui.acct_connect.set_label(if upgrade {
            "İzni genişlet…"
        } else {
            "Google ile bağlan"
        });
        ui.acct_cancel
            .set_visible(matches!(phase, AcctPhase::Waiting | AcctPhase::Exchanging));
        ui.acct_subs.set_sensitive(phase == AcctPhase::Connected);
        ui.acct_lists.set_sensitive(phase == AcctPhase::Connected);
        ui.acct_feed.set_sensitive(phase == AcctPhase::Connected);
        if phase != AcctPhase::Connected {
            while let Some(r) = ui.lists_list.first_child() {
                ui.lists_list.remove(&r);
            }
            ui.lists_list.set_visible(false);
        }
        ui.acct_logout.set_visible(phase == AcctPhase::Connected);
        // "Oturum aç" is the YouTube session, the one account authority.
        ui.top_signin
            .set_visible(self.yt_signed.get() != Some(true));
        ui.top_acct
            .set_visible(phase == AcctPhase::Connected || self.yt_signed.get() == Some(true));
        ui.subs_more
            .set_visible(phase == AcctPhase::Connected && a.next_page.is_some());
        ui.subs_list
            .set_visible(phase == AcctPhase::Connected && !a.subs.is_empty());
    }

    fn acct_session(&self) -> webkit::soup::Session {
        self.acct
            .borrow_mut()
            .session
            .get_or_insert_with(|| {
                let s = webkit::soup::Session::new();
                s.set_timeout(account::HTTP_TIMEOUT_S);
                s.set_user_agent("YuTube/0.7");
                s
            })
            .clone()
    }

    /// Bekleyen her şeyi kapat: dinleyici, zaman aşımı, istekler.
    fn acct_stop_attempt(a: &mut AccountState) {
        if let Some(sv) = a.server.take() {
            webkit::soup::prelude::ServerExt::disconnect(&sv);
        }
        if let Some(t) = a.timeout.take() {
            t.remove();
        }
        if let Some(c) = a.cancel.take() {
            c.cancel();
        }
        if let Some(s) = a.session.take() {
            s.abort();
        }
        a.attempt = None;
        a.redirect.clear();
    }

    /// Oturumu ve bekleyen denemeyi bellekten sil (iptal, bağlantıyı kaldır, çıkış, süresi dolma).
    /// Nesil artar: bundan önce başlamış her yanıt yok sayılır.
    fn acct_clear(self: &P, why: &str) {
        {
            let mut a = self.acct.borrow_mut();
            a.gen += 1;
            Self::acct_stop_attempt(&mut a);
            a.token = None;
            a.expires_at_ms = 0;
            a.refresh = None;
            a.write = false;
            a.refreshing = false;
            a.pending.clear();
            a.subs.clear();
            a.next_page = None;
            a.phase = AcctPhase::Idle;
        }
        self.oauth_handle.replace(None);
        self.oauth_bound.replace(None);
        self.channel_gen.set(self.channel_gen.get() + 1);
        self.render_subs();
        self.vinfo_reset();
        if why == "logout" {
            self.acct_forget_saved(why);
        }
        log_line(json!({"event": "acct-cleared", "why": why}));
        self.acct_refresh_ui();
    }

    fn acct_fail(self: &P, gen: u64, msg: &str) {
        if self.acct.borrow().gen != gen {
            return;
        }
        self.acct_clear("fail");
        self.acct_set_status(&format!("⚠ {msg}"), true);
    }

    /// "Google ile bağlan": 127.0.0.1 rastgele portta kısa ömürlü dinleyici + PKCE S256 + state.
    /// Sistem tarayıcısı yalnız bu tıkla açılır. Dinleyici ana döngüde, UI'yı bloke etmez.
    fn acct_connect_requested(self: &P) {
        let Some(cfg) = self.acct_cfg.clone() else {
            self.acct_set_status("Hesap bağlantısı bu derlemede yapılandırılmadı.", false);
            return;
        };
        // Televizyonda tarayıcı yok: Google'ın TV ve sınırlı girişli cihaz akışı (kod ile giriş).
        if std::env::var_os("YUTUBE_TV").is_some()
            && std::env::var_os("YUTUBE_TV_DEVICE_FLOW").is_some()
        {
            return self.acct_device_connect(cfg);
        }
        self.acct_clear("new-attempt");
        let attempt = match account::Attempt::new() {
            Ok(a) => a,
            Err(e) => return self.acct_set_status(&format!("⚠ {e}"), true),
        };
        let server = webkit::soup::Server::builder().build();
        if let Err(e) = server.listen_local(0, webkit::soup::ServerListenOptions::IPV4_ONLY) {
            return self.acct_set_status(
                &format!("⚠ Yerel dönüş dinleyicisi açılamadı: {}", e.message()),
                true,
            );
        }
        let port = server.uris().first().map(|u| u.port()).unwrap_or(-1);
        if !(1..=65535).contains(&port) {
            webkit::soup::prelude::ServerExt::disconnect(&server);
            return self.acct_set_status("⚠ Yerel dönüş dinleyicisi açılamadı.", true);
        }
        let redirect = account::redirect_uri(port as u16);
        let url = account::auth_url(&self.acct_ep, &cfg.client_id, &redirect, &attempt);
        let expected = attempt.state.clone();
        let gen = {
            let mut a = self.acct.borrow_mut();
            a.phase = AcctPhase::Waiting;
            a.redirect = redirect;
            a.attempt = Some(attempt);
            a.gen
        };
        let me = Rc::downgrade(self);
        let used = Rc::new(Cell::new(false));
        server.add_handler(None, move |_sv, msg, path, _| {
            let raw = msg.uri().and_then(|u| u.query()).map(|q| q.to_string());
            let cb = if used.get() {
                account::Callback::Malformed("tekrar kullanım")
            } else {
                account::parse_callback(path, raw.as_deref(), &expected)
            };
            let (code, page) = match &cb {
                account::Callback::Code(_) => (
                    200,
                    "YuTube'a bağlandı. Bu sekmeyi kapatıp YuTube'a dönebilirsiniz.",
                ),
                account::Callback::Malformed("yol eşleşmiyor") => (404, "Bulunamadı."),
                account::Callback::Malformed("tekrar kullanım") => {
                    (410, "Bu bağlantı denemesi zaten kullanıldı.")
                }
                account::Callback::Denied(_) => (200, "İzin verilmedi. YuTube'a dönebilirsiniz."),
                _ => (
                    400,
                    "Geçersiz yanıt; bağlantı iptal edildi. YuTube'a dönüp yeniden deneyin.",
                ),
            };
            msg.set_status(code, None);
            let html =
                format!("<!doctype html><meta charset=utf-8><title>YuTube</title><p>{page}</p>");
            msg.set_response(
                Some("text/html; charset=utf-8"),
                webkit::soup::MemoryUse::Copy,
                html.as_bytes(),
            );
            if code == 404 || code == 410 {
                return;
            }
            // Tek kullanım: yolun ilk isteği denemeyi bitirir; dinleyici ardından kapatılır.
            used.set(true);
            let Some(me) = me.upgrade() else { return };
            glib::idle_add_local_once(move || me.acct_on_callback(gen, cb));
        });
        let me = Rc::downgrade(self);
        let secs = Self::acct_callback_timeout_s();
        let to = glib::timeout_add_seconds_local(secs, move || {
            if let Some(me) = me.upgrade() {
                let waiting = {
                    let mut a = me.acct.borrow_mut();
                    if a.gen == gen {
                        a.timeout = None;
                    }
                    a.gen == gen && a.phase == AcctPhase::Waiting
                };
                if waiting {
                    log_line(json!({"event": "acct-timeout", "gen": gen}));
                    me.acct_fail(
                        gen,
                        &format!(
                            "Google'dan {secs} sn içinde yanıt gelmedi (zaman aşımı). Yeniden deneyin."
                        ),
                    );
                }
            }
            glib::ControlFlow::Break
        });
        {
            let mut a = self.acct.borrow_mut();
            a.server = Some(server);
            a.timeout = Some(to);
        }
        self.acct_set_status(
            "Tarayıcıda Google ile oturum açın ve YuTube'a izin verin… (bekleniyor)",
            false,
        );
        self.acct_refresh_ui();
        log_line(
            json!({"event": "acct-connect-start", "gen": gen, "listener_port": port, "controlled": self.acct_ep.controlled}),
        );
        self.acct_open_browser(url);
    }

    fn acct_callback_timeout_s() -> u32 {
        #[cfg(feature = "test-transport")]
        if let Some(s) = test_env("YUTUBE_TEST_OAUTH_TIMEOUT_S").and_then(|s| s.parse().ok()) {
            return s;
        }
        account::CALLBACK_TIMEOUT_S
    }

    /// Yetkilendirme sayfası: üretimde sistem tarayıcısı (adres loglanmaz). Test ikilisinde,
    /// kontrollü uçta tarayıcının yerine bir HTTP istemcisi yönlendirmeyi izler.
    fn acct_open_browser(self: &P, url: String) {
        #[cfg(feature = "test-transport")]
        if self.acct_ep.controlled {
            let s = webkit::soup::Session::new();
            s.set_timeout(30);
            if let Ok(m) = webkit::soup::Message::new("GET", &url) {
                glib::spawn_future_local(async move {
                    let r = s.send_and_read_future(&m, glib::Priority::DEFAULT).await;
                    log_line(json!({"event": "acct-test-browser-done", "ok": r.is_ok()}));
                });
            }
            return;
        }
        if std::env::var_os("YUTUBE_URI_LAUNCH_DRYRUN").is_some() {
            log_line(json!({"event": "acct-browser-dryrun"}));
            return;
        }
        // Televizyonda sistem tarayıcısı yok: Google'ın sayfası uygulamanın kendi görünümünde açılır.
        if std::env::var_os("YUTUBE_TV").is_some() {
            return self.acct_open_in_app(url);
        }
        let ctx = gtk::prelude::WidgetExt::display(&self.ui.window).app_launch_context();
        let me = self.clone();
        let gen = self.acct.borrow().gen;
        glib::spawn_future_local(async move {
            let r = gio::AppInfo::launch_default_for_uri_future(&url, Some(&ctx)).await;
            log_line(json!({"event": "acct-browser-launch", "ok": r.is_ok()}));
            if let Err(e) = r {
                me.acct_fail(gen, &format!("Tarayıcı açılamadı: {}", e.message()));
            }
        });
    }

    fn acct_on_callback(self: &P, gen: u64, cb: account::Callback) {
        let kind = match &cb {
            account::Callback::Code(_) => "code",
            account::Callback::Denied(_) => "denied",
            account::Callback::BadState => "bad-state",
            account::Callback::MissingState => "missing-state",
            account::Callback::Malformed(_) => "malformed",
        };
        let current = {
            let a = self.acct.borrow();
            a.gen == gen && a.phase == AcctPhase::Waiting
        };
        log_line(json!({"event": "acct-callback", "kind": kind, "gen": gen, "current": current}));
        if !current {
            return;
        }
        {
            let mut a = self.acct.borrow_mut();
            if let Some(sv) = a.server.take() {
                webkit::soup::prelude::ServerExt::disconnect(&sv);
            }
            if let Some(t) = a.timeout.take() {
                t.remove();
            }
        }
        self.ui.window.present();
        let code = match cb {
            account::Callback::Code(c) => c,
            account::Callback::Denied(e) => {
                return self.acct_fail(gen, &format!("Google izni verilmedi ({e})."))
            }
            account::Callback::BadState => {
                return self.acct_fail(gen, "Güvenlik denetimi (state) tutmadı; yanıt reddedildi.")
            }
            account::Callback::MissingState => {
                return self.acct_fail(gen, "Yanıtta güvenlik değeri (state) yok; reddedildi.")
            }
            account::Callback::Malformed(w) => {
                return self.acct_fail(gen, &format!("Geçersiz dönüş yanıtı ({w})."))
            }
        };
        let Some(cfg) = self.acct_cfg.clone() else {
            return;
        };
        let (verifier, redirect) = {
            let mut a = self.acct.borrow_mut();
            (a.attempt.take().map(|x| x.verifier), a.redirect.clone())
        };
        let Some(verifier) = verifier else { return };
        self.acct.borrow_mut().phase = AcctPhase::Exchanging;
        self.acct_set_status("Google yanıtı alındı; oturum açılıyor…", false);
        self.acct_refresh_ui();
        let form = account::token_form(&cfg, &code, &verifier, &redirect);
        let Ok(msg) = webkit::soup::Message::new("POST", &self.acct_ep.token) else {
            return;
        };
        msg.set_request_body_from_bytes(
            Some("application/x-www-form-urlencoded"),
            Some(&glib::Bytes::from(form.as_bytes())),
        );
        let session = self.acct_session();
        let cancel = gio::Cancellable::new();
        self.acct.borrow_mut().cancel = Some(cancel.clone());
        let me = self.clone();
        glib::spawn_future_local(async move {
            let r = session
                .send_and_read_future(&msg, glib::Priority::DEFAULT)
                .await;
            if me.acct.borrow().gen != gen || cancel.is_cancelled() {
                log_line(json!({"event": "acct-stale-ignored", "what": "token", "gen": gen}));
                return;
            }
            let status = glib::translate::IntoGlib::into_glib(msg.status()) as u32;
            let res = match r {
                Ok(b) => account::parse_token(status, &b),
                Err(e) if e.matches(gio::IOErrorEnum::TimedOut) => {
                    Err("Bağlantı başarısız: Google token isteği zaman aşımına uğradı.".into())
                }
                Err(e) => Err(format!("Bağlantı başarısız: {}", e.message())),
            };
            match res {
                Ok(t) => me.acct_connected(gen, t),
                Err(e) => {
                    log_line(json!({"event": "acct-token-error", "gen": gen, "status": status}));
                    me.acct_fail(gen, &e);
                }
            }
        });
    }

    /// TV girişi: kod al, ekranda adres ve kodu göster, Google'ın verdiği aralıkla yokla.
    fn acct_device_connect(self: &P, cfg: account::ClientConfig) {
        self.acct_clear("new-attempt");
        let gen = {
            let mut a = self.acct.borrow_mut();
            a.phase = AcctPhase::Waiting;
            a.gen
        };
        self.acct_set_status("Giriş kodu alınıyor…", false);
        self.acct_refresh_ui();
        let session = self.acct_session();
        let cancel = gio::Cancellable::new();
        self.acct.borrow_mut().cancel = Some(cancel.clone());
        let me = self.clone();
        let device_url = self.acct_ep.device.clone();
        let token_url = self.acct_ep.token.clone();
        glib::spawn_future_local(async move {
            let post = |url: &str, form: String| {
                let msg = webkit::soup::Message::new("POST", url).ok()?;
                msg.set_request_body_from_bytes(
                    Some("application/x-www-form-urlencoded"),
                    Some(&glib::Bytes::from(form.as_bytes())),
                );
                Some(msg)
            };
            let live = |me: &P| me.acct.borrow().gen == gen && !cancel.is_cancelled();
            let Some(msg) = post(&device_url, account::device_form(&cfg)) else {
                return;
            };
            let r = session
                .send_and_read_future(&msg, glib::Priority::DEFAULT)
                .await;
            if !live(&me) {
                return;
            }
            let status = glib::translate::IntoGlib::into_glib(msg.status()) as u32;
            let code = match r {
                Ok(b) => account::parse_device_code(status, &b),
                Err(e) => Err(format!("Oturum açılamadı: {}", e.message())),
            };
            let code = match code {
                Ok(c) => c,
                Err(e) => {
                    log_line(json!({"event": "acct-device-code-error", "status": status}));
                    return me.acct_fail(gen, &e);
                }
            };
            log_line(
                json!({"event": "acct-device-code", "url": code.verification_url,
                "expires_in_s": code.expires_in_s}),
            );
            me.acct_set_status(
                &format!(
                    "Telefonunuzda {} adresine gidin ve şu kodu girin:  {}",
                    code.verification_url.trim_start_matches("https://"),
                    code.user_code
                ),
                false,
            );
            let deadline = glib::monotonic_time() / 1000 + code.expires_in_s * 1000;
            let mut interval = code.interval_s;
            loop {
                glib::timeout_future_seconds(interval).await;
                if !live(&me) {
                    return;
                }
                if glib::monotonic_time() / 1000 > deadline {
                    return me.acct_fail(
                        gen,
                        "Oturum açılamadı: kodun süresi doldu; yeniden deneyin.",
                    );
                }
                let Some(msg) = post(
                    &token_url,
                    account::device_token_form(&cfg, &code.device_code),
                ) else {
                    return;
                };
                let r = session
                    .send_and_read_future(&msg, glib::Priority::DEFAULT)
                    .await;
                if !live(&me) {
                    return;
                }
                let status = glib::translate::IntoGlib::into_glib(msg.status()) as u32;
                let poll = match r {
                    Ok(b) => account::parse_device_poll(status, &b),
                    // Ağ hatası tek seferlik olabilir: bir sonraki aralıkta yeniden sorulur.
                    Err(_) => account::DevicePoll::Pending,
                };
                match poll {
                    account::DevicePoll::Pending => {}
                    account::DevicePoll::SlowDown => interval = (interval + 5).min(60),
                    account::DevicePoll::Token(t) => return me.acct_connected(gen, t),
                    account::DevicePoll::Fail(e) => {
                        log_line(json!({"event": "acct-device-error", "status": status}));
                        return me.acct_fail(gen, &e);
                    }
                }
            }
        });
    }

    /// Token alındı (masaüstü PKCE ya da TV cihaz akışı): oturumu kur, kaydet, sayfaları yükle.
    fn acct_connected(self: &P, gen: u64, t: account::Token) {
        {
            let mut a = self.acct.borrow_mut();
            a.token = Some(t.access);
            a.expires_at_ms = glib::monotonic_time() / 1000 + t.expires_in_s * 1000;
            a.phase = AcctPhase::Connected;
            a.cancel = None;
            a.refresh = t.refresh.clone();
            a.write = t.write;
        }
        if let Some(rt) = &t.refresh {
            self.acct_save_refresh(rt);
        }
        log_line(json!({"event": "acct-connected", "gen": gen, "expires_in_s": t.expires_in_s}));
        self.acct_set_status(
            if self.acct_ep.controlled {
                "Bağlı — kontrollü test kimliği, canlı Google hesabı değil. Salt okunur."
            } else {
                if self.acct.borrow().write {
                    "Google hesabı bağlı."
                } else {
                    "Google hesabı bağlı (salt okuma; yorumlar için “İzni genişlet…”)."
                }
            },
            false,
        );
        self.acct_refresh_ui();
        self.acct_load_subs(false);
        if std::env::var_os("YUTUBE_DESKTOP_AUTOTEST").is_none() {
            let row = self.ui.nav.row_at_index(0);
            self.ui.nav.select_row(row.as_ref());
            self.nav_go("home");
            self.acct_me();
        }
    }

    /// Yetkili GET (Bearer). Süresi dolmuşsa istek yapılmaz, oturum kapanır.
    fn acct_get(self: &P, url: &str) -> Option<(webkit::soup::Message, u64, gio::Cancellable)> {
        let Some(token) = self.acct_token() else {
            if self.acct.borrow().phase == AcctPhase::Connected {
                self.acct_expired();
            }
            return None;
        };
        let msg = webkit::soup::Message::new("GET", url).ok()?;
        if let Some(h) = msg.request_headers() {
            h.append("Authorization", &format!("Bearer {token}"));
        }
        let cancel = gio::Cancellable::new();
        self.acct.borrow_mut().cancel = Some(cancel.clone());
        Some((msg, self.acct.borrow().gen, cancel))
    }

    /// Abonelikler akışı (YouTube'daki "Abonelikler" sayfasının karşılığı): gerçek abonelik
    /// listesinin tamamı (Data API, sayfalı) → her kanalın YouTube'daki açık Atom akışı (kota yok,
    /// çerezsiz ayrı oturum) → tekilleştirilmiş, yeniden eskiye sıralı en fazla 100 video.
    /// Kişisel öneri DEĞİLDİR. Kanal kimlikleri ve adları loglanmaz (yalnız sayılar).
    fn acct_feed(self: &P) {
        if !self.oauth_personal_ok() {
            return self.oauth_refused("feed");
        }
        if self.acct.borrow().phase != AcctPhase::Connected {
            return;
        }
        let gen = self.feed_gen.get() + 1;
        self.feed_gen.set(gen);
        self.ui.acct_feed.set_sensitive(false);
        self.render_hits(vec![], 0, false);
        self.search_set_status("Abonelik akışı: abonelikler okunuyor…", false);
        log_line(json!({"event": "feed-start", "gen": gen}));
        self.acct_feed_collect(gen, None, vec![], 0);
    }

    fn acct_feed_collect(self: &P, gen: u64, page: Option<String>, mut acc: Vec<String>, n: usize) {
        let url = account::subscriptions_url(&self.acct_ep, page.as_deref());
        self.acct_call("GET", url, None, "feed-subs", move |me, st, b| {
            if me.feed_gen.get() != gen {
                return;
            }
            match account::parse_subscriptions(st, &b) {
                Ok((subs, next, _)) => {
                    acc.extend(subs.into_iter().map(|s| s.channel_id));
                    match next {
                        Some(nx) if n < 9 && acc.len() < follows::MAX_CHANNELS => {
                            me.search_set_status(
                                &format!("Abonelik akışı: {} abonelik okundu…", acc.len()),
                                false,
                            );
                            me.acct_feed_collect(gen, Some(nx), acc, n + 1)
                        }
                        _ => {
                            acc.sort();
                            acc.dedup();
                            me.acct_feed_fetch(gen, acc)
                        }
                    }
                }
                Err(e) => {
                    me.ui.acct_feed.set_sensitive(true);
                    let m = match e {
                        account::ApiError::Other(m) => m,
                        account::ApiError::Expired => "oturum sona erdi".into(),
                    };
                    me.search_set_status(&format!("⚠ Abonelikler okunamadı: {m}"), true);
                }
            }
        });
    }

    fn acct_feed_fetch(self: &P, gen: u64, ids: Vec<String>) {
        let total = ids.len();
        if total == 0 {
            self.ui.acct_feed.set_sensitive(true);
            return self.search_set_status("Abonelik yok.", false);
        }
        let session = webkit::soup::Session::new();
        session.set_timeout(follows::REFRESH_TIMEOUT_S);
        session.set_user_agent("YuTube/0.9");
        let queue = Rc::new(RefCell::new(std::collections::VecDeque::from(ids)));
        let videos: Rc<RefCell<Vec<follows::Video>>> = Rc::new(RefCell::new(vec![]));
        let stats = Rc::new(Cell::new((0usize, 0usize))); // (tamam, hata)
        let running = Rc::new(Cell::new(0usize));
        for _ in 0..follows::REFRESH_CONCURRENCY.min(total) {
            running.set(running.get() + 1);
            let (me, session, queue, videos, stats, running) = (
                self.clone(),
                session.clone(),
                queue.clone(),
                videos.clone(),
                stats.clone(),
                running.clone(),
            );
            glib::spawn_future_local(async move {
                loop {
                    let next = queue.borrow_mut().pop_front();
                    let Some(id) = next else { break };
                    let Some(url) = follows::feed_url(&id) else {
                        continue;
                    };
                    let Ok(msg) = webkit::soup::Message::new("GET", &url) else {
                        continue;
                    };
                    let r = session
                        .send_and_read_future(&msg, glib::Priority::DEFAULT)
                        .await;
                    if me.feed_gen.get() != gen {
                        break;
                    }
                    let status = glib::translate::IntoGlib::into_glib(msg.status()) as u32;
                    let (ok, bad) = stats.get();
                    match r {
                        Ok(b) if status == 200 => {
                            match follows::parse_feed(&String::from_utf8_lossy(&b), &id) {
                                Ok((_, vids, _)) => {
                                    follows::merge(&mut videos.borrow_mut(), vids);
                                    stats.set((ok + 1, bad));
                                }
                                Err(_) => stats.set((ok, bad + 1)),
                            }
                        }
                        _ => stats.set((ok, bad + 1)),
                    }
                    let (ok, bad) = stats.get();
                    me.search_set_status(
                        &format!("Abonelik akışı: {}/{total} kanal…", ok + bad),
                        false,
                    );
                }
                running.set(running.get() - 1);
                if running.get() == 0 && me.feed_gen.get() == gen {
                    let (ok, bad) = stats.get();
                    let vids = videos.borrow();
                    let hits: Vec<search::Hit> = vids
                        .iter()
                        .take(100)
                        .map(|v| search::Hit {
                            video_id: v.video_id.clone(),
                            title: v.title.clone(),
                            channel: format!(
                                "{} · {}",
                                v.channel_title,
                                v.published.chars().take(10).collect::<String>()
                            ),
                            ..Default::default()
                        })
                        .collect();
                    let n = hits.len();
                    log_line(
                        json!({"event": "feed-done", "gen": gen, "channels": total, "ok": ok, "failed": bad,
                        "videos": vids.len(), "shown": n,
                        "sorted_desc": vids.windows(2).all(|w| w[0].published_unix >= w[1].published_unix)}),
                    );
                    drop(vids);
                    me.render_hits(hits, 0, false);
                    let _ = (ok, n);
                    me.search_set_status(
                        &if bad > 0 {
                            format!("{bad} kanalın akışı alınamadı.")
                        } else {
                            String::new()
                        },
                        bad > 0,
                    );
                    me.ui.acct_feed.set_sensitive(true);
                }
            });
        }
    }

    /// Oynatıcı ve YouTube girişi için kalıcı, yalnız YuTube'a ait web oturumu
    /// ($YUTUBE_STATE_DIR/web, 0700). Tarayıcı profili/çerezi okunmaz ya da kopyalanmaz.
    /// Gömülü oynatıcı youtube.com çerezini üçüncü taraf bağlamında görmeli: ITP kapalı,
    /// çerez kabulü "her zaman" (yalnız bu oturumda; telemetri uçları ayrıca filtreyle engellenir).
    fn yt_web_session(&self) -> webkit::NetworkSession {
        if let Some(s) = self.web_net.borrow().as_ref() {
            return s.clone();
        }
        let dir = std::env::var_os("YUTUBE_STATE_DIR")
            .map(|d| PathBuf::from(d).join("web"))
            .filter(|_| test_env("YUTUBE_TEST_EPHEMERAL_WEB").is_none());
        let s = match &dir {
            Some(d) => {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::create_dir_all(d.join("data"));
                let _ = std::fs::create_dir_all(d.join("cache"));
                let _ = std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700));
                let s = webkit::NetworkSession::new(
                    Some(&d.join("data").display().to_string()),
                    Some(&d.join("cache").display().to_string()),
                );
                if let Some(cm) = s.cookie_manager() {
                    cm.set_persistent_storage(
                        &d.join("cookies.sqlite").display().to_string(),
                        webkit::CookiePersistentStorage::Sqlite,
                    );
                }
                s
            }
            None => webkit::NetworkSession::new_ephemeral(),
        };
        s.set_itp_enabled(false);
        if let Some(cm) = s.cookie_manager() {
            cm.set_accept_policy(webkit::CookieAcceptPolicy::Always);
        }
        log_line(json!({"event": "web-session", "persistent": dir.is_some()}));
        *self.web_net.borrow_mut() = Some(s.clone());
        s
    }

    /// Telemetri ve reklam uçları: WebKit içerik filtresi (istek ağa hiç çıkmaz). İzleme geçmişi ve
    /// kaldığın yer için gereken api/stats/watchtime ve api/stats/playback açık bırakılır.
    const TELEMETRY_PATTERNS: &'static [&'static str] = &[
        r"^https?://([^/]+\.)?doubleclick\.net/",
        r"^https?://([^/]+\.)?googleadservices\.com/",
        r"^https?://([^/]+\.)?googlesyndication\.com/",
        r"^https?://([^/]+\.)?google-analytics\.com/",
        r"^https?://([^/]+\.)?googletagmanager\.com/",
        r"^https?://([^/]+\.)?googletagservices\.com/",
        r"^https?://play\.google\.com/log",
        r"^https?://([^/]+\.)?youtube\.com/ptracking",
        r"^https?://([^/]+\.)?youtube\.com/api/stats/ads",
        r"^https?://([^/]+\.)?youtube\.com/api/stats/qoe",
        r"^https?://([^/]+\.)?youtube\.com/api/stats/atr",
        r"^https?://([^/]+\.)?youtube\.com/pagead/",
        r"^https?://([^/]+\.)?youtube\.com/pcs/activeview",
        r"^https?://([^/]+\.)?youtube\.com/generate_204",
        r"^https?://([^/]+\.)?youtube\.com/csi_204",
        r"^https?://([^/]+\.)?youtube\.com/youtubei/v1/log_event",
        r"^https?://www\.google\.com/pagead/",
        r"^https?://([^/]+\.)?youtube\.com/get_midroll_",
    ];

    fn telemetry_rules() -> String {
        let rules: Vec<Value> = Self::TELEMETRY_PATTERNS
            .iter()
            .map(|p| json!({"trigger": {"url-filter": p}, "action": {"type": "block"}}))
            .collect();
        Value::Array(rules).to_string()
    }

    fn is_telemetry_url(u: &str) -> bool {
        let host = glib::Uri::parse(u, glib::UriFlags::NONE)
            .ok()
            .and_then(|x| x.host())
            .map(|h| h.to_string())
            .unwrap_or_default();
        let path = glib::Uri::parse(u, glib::UriFlags::NONE)
            .ok()
            .map(|x| x.path().to_string())
            .unwrap_or_default();
        let hs = |d: &str| host == d || host.ends_with(&format!(".{d}"));
        hs("doubleclick.net")
            || hs("googleadservices.com")
            || hs("googlesyndication.com")
            || hs("google-analytics.com")
            || hs("googletagmanager.com")
            || hs("googletagservices.com")
            || (host == "play.google.com" && path.starts_with("/log"))
            || (hs("youtube.com")
                && [
                    "/ptracking",
                    "/api/stats/ads",
                    "/api/stats/qoe",
                    "/api/stats/atr",
                    "/pagead/",
                    "/pcs/activeview",
                    "/generate_204",
                    "/csi_204",
                    "/youtubei/v1/log_event",
                    "/get_midroll_",
                ]
                .iter()
                .any(|p| path.starts_with(p)))
            || (host == "www.google.com" && path.starts_with("/pagead/"))
    }

    /// Filtreyi bir kez derle (açılışta; ağ yok). Hazır olunca her yeni web görünümüne eklenir.
    fn telemetry_filter_init(self: &P) {
        let Some(dir) =
            std::env::var_os("YUTUBE_STATE_DIR").map(|d| PathBuf::from(d).join("web/filters"))
        else {
            return;
        };
        let _ = std::fs::create_dir_all(&dir);
        let store = webkit::UserContentFilterStore::new(&dir.display().to_string());
        let me = self.clone();
        let src = glib::Bytes::from_owned(Self::telemetry_rules().into_bytes());
        store.save("yutube-telemetry", &src, gio::Cancellable::NONE, move |r| {
            log_line(json!({"event": "telemetry-filter", "ok": r.is_ok(), "rules": Self::TELEMETRY_PATTERNS.len(),
                "error": r.as_ref().err().map(|e| e.message().to_string())}));
            if let Ok(f) = r {
                *me.tele_filter.borrow_mut() = Some(f);
            }
        });
    }

    /// YouTube oturumu açık mı: yalnız yerel çerez deposundan ad kontrolü (değer okunmaz/loglanmaz).
    fn yt_web_check(self: &P) {
        let s = self.yt_web_session();
        let Some(cm) = s.cookie_manager() else { return };
        // Çerez deposu yalnız kullanıcı tarafından okunabilir olsun.
        if let Some(d) = std::env::var_os("YUTUBE_STATE_DIR") {
            use std::os::unix::fs::PermissionsExt;
            let f = PathBuf::from(d).join("web/cookies.sqlite");
            if f.exists() {
                let _ = std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600));
            }
        }
        let me = self.clone();
        cm.cookies(
            "https://www.youtube.com/",
            gio::Cancellable::NONE,
            move |r| {
                let signed = r
                    .map(|v| {
                        v.into_iter().any(|mut c| {
                            matches!(
                                c.name().as_deref(),
                                Some("LOGIN_INFO") | Some("SAPISID") | Some("__Secure-3PAPISID")
                            )
                        })
                    })
                    .unwrap_or(false);
                let was = me.yt_signed.replace(Some(signed));
                let changed = was != Some(signed);
                me.ui.top_signin.set_visible(!signed);
                // The page on screen follows the session: the account's own
                // lists once signed in, the sign-in hint once signed out.
                let mode = me.nav_mode.borrow().clone();
                let on_page = Self::yt_page(&mode).is_some()
                    && me.ui.content_stack.visible_child_name().as_deref() != Some("tools")
                    // Only the browsing page is drawn again: a video opened meanwhile stays.
                    && me.ui.stack.visible_child_name().as_deref() == Some("empty");
                if signed && changed {
                    if on_page {
                        me.yt_show(&mode);
                    }
                    me.yt_fetch_handle();
                    me.yt_load_guide();
                } else if !signed && changed {
                    me.yt_guide.borrow_mut().clear();
                    me.yt_explore.borrow_mut().clear();
                    me.render_nav_subs();
                    me.ui.top_avatar.clear();
                    me.ui.top_acct_label.set_label("Google hesabı bağlı");
                    me.ui.top_acct
                        .set_visible(me.acct.borrow().phase == AcctPhase::Connected);
                    me.yt_lists.clear();
                    me.web_handle.replace(None);
                    me.yt_clear_personal();
                    me.acct_rebind();
                    // The page is drawn again without the session: the Data
                    // API account's, or the sign-in page.
                    if on_page {
                        me.nav_go(&mode);
                    }
                }
                log_line(json!({"event": "yt-web-state", "signed_in": signed}));
                // A video already open: its watch page answer follows the session now known.
                if changed && me.web.borrow().is_some() {
                    me.side_load("", "");
                }
                // Signed out: the menu youtube.com shows to anyone ("Keşfet").
                if changed && !signed {
                    me.yt_load_guide();
                }
                me.ui.acct_web_status.set_label(if signed {
                "YouTube oynatıcısı: hesabınla oturum açık (Premium ve geçmiş oynatıcıda çalışır)."
            } else {
                "YouTube oynatıcısı: oturum kapalı (Premium için “YouTube'a giriş yap…”)."
            });
                me.ui.acct_web.set_label(if signed {
                    "YouTube oturumunu kapat"
                } else {
                    "YouTube'a giriş yap…"
                });
                me.ui.top_web_label.set_label(if signed {
                    "Oynatıcı: YouTube oturumu açık (Premium ve geçmiş)."
                } else {
                    "Oynatıcı: YouTube oturumu kapalı. Premium için giriş yap."
                });
                me.ui.top_web_btn.set_label(if signed {
                    "Oynatıcıdan YouTube oturumunu kapat"
                } else {
                    "Oynatıcı için YouTube'a giriş yap…"
                });
            },
        );
    }

    fn yt_web_button(self: &P) {
        if self.yt_signed.get() == Some(true) {
            self.yt_web_signout("button");
        } else {
            self.yt_web_signin();
        }
    }

    /// Google'ın kendi giriş sayfası, YuTube'un kalıcı oturumunda. Yalnız Google/YouTube giriş
    /// alanlarına gezinme; youtube.com'a dönüldüğünde sayfa kapanır (YouTube web arayüzü gösterilmez).
    fn yt_web_signin(self: &P) {
        self.stop_web("signin");
        let s = self.yt_web_session();
        let view = webkit::WebView::builder().network_session(&s).build();
        view.set_hexpand(true);
        view.set_vexpand(true);
        let ok_host = |h: &str| {
            let sfx = |d: &str| h == d || h.ends_with(&format!(".{d}"));
            sfx("accounts.google.com")
                || sfx("accounts.youtube.com")
                || h == "www.youtube.com"
                || h == "youtube.com"
                || h == "m.youtube.com"
                || h == "consent.youtube.com"
                || h == "consent.google.com"
                || h == "myaccount.google.com"
                || h == "gds.google.com"
                || h.starts_with("accounts.google.")
                || h == "www.google.com"
                || h.starts_with("www.google.")
        };
        view.connect_decide_policy(move |_, decision, kind| {
            let Some(nd) = decision.downcast_ref::<webkit::NavigationPolicyDecision>() else { return false };
            let Some(na) = nd.navigation_action() else { return false };
            let uri = na.request().and_then(|r| r.uri()).map(|s| s.to_string()).unwrap_or_default();
            let u = glib::Uri::parse(&uri, glib::UriFlags::NONE).ok();
            let host = u.as_ref().and_then(|u| u.host()).map(|h| h.to_string()).unwrap_or_default();
            let https = uri.starts_with("https://") || uri == "about:blank";
            if kind == webkit::PolicyDecisionType::NewWindowAction || !https || !ok_host(&host) && uri != "about:blank" {
                decision.ignore();
                log_line(json!({"event": "signin-navigation-blocked", "host": host, "new_window": kind == webkit::PolicyDecisionType::NewWindowAction}));
                return true;
            }
            false
        });
        let me = Rc::downgrade(self);
        view.connect_load_changed(move |v, ev| {
            if ev != webkit::LoadEvent::Committed {
                return;
            }
            let uri = v.uri().map(|s| s.to_string()).unwrap_or_default();
            let host = glib::Uri::parse(&uri, glib::UriFlags::NONE)
                .ok()
                .and_then(|u| u.host())
                .map(|h| h.to_string())
                .unwrap_or_default();
            log_line(json!({"event": "signin-page", "host": host}));
            if host == "www.youtube.com" || host == "m.youtube.com" || host == "youtube.com" {
                v.stop_loading();
                // Görünüm kendi sinyalinin içinden yok edilmez (WebKit sonra ona erişir → çökme);
                // kapatma ana döngünün bir sonraki turuna ertelenir.
                if let Some(me) = me.upgrade() {
                    if !me.signin_closing.replace(true) {
                        glib::idle_add_local_once(move || me.yt_signin_close("returned"));
                    }
                }
            }
        });
        while let Some(c) = self.ui.signin_box.first_child() {
            self.ui.signin_box.remove(&c);
        }
        self.ui.signin_box.append(&view);
        self.ui.stack.set_visible_child_name("signin");
        self.ui.home.set_visible(true);
        view.load_uri("https://accounts.google.com/ServiceLogin?service=youtube&continue=https%3A%2F%2Fwww.youtube.com%2F");
        log_line(json!({"event": "signin-open"}));
    }

    /// Google izin sayfası uygulamanın içinde (televizyon). Kalıcı web oturumu kullanılır: aynı
    /// Google girişi YouTube oynatıcısının oturumunu da açar. Yalnız Google giriş alanlarına ve bu
    /// denemenin 127.0.0.1 dönüş adresine gidilir; dönüş gelince görünüm kapanır.
    fn acct_open_in_app(self: &P, url: String) {
        self.stop_web("oauth");
        let redirect = self.acct.borrow().redirect.clone();
        let s = self.yt_web_session();
        let view = webkit::WebView::builder().network_session(&s).build();
        view.set_hexpand(true);
        view.set_vexpand(true);
        let ok_host = |h: &str| {
            let sfx = |d: &str| h == d || h.ends_with(&format!(".{d}"));
            sfx("accounts.google.com")
                || sfx("accounts.youtube.com")
                || h == "consent.google.com"
                || h == "consent.youtube.com"
                || h == "myaccount.google.com"
                || h == "gds.google.com"
                || h.starts_with("accounts.google.")
                || h == "www.google.com"
                || h.starts_with("www.google.")
        };
        let back = redirect.clone();
        view.connect_decide_policy(move |_, decision, kind| {
            let Some(nd) = decision.downcast_ref::<webkit::NavigationPolicyDecision>() else {
                return false;
            };
            let Some(na) = nd.navigation_action() else {
                return false;
            };
            let uri = na
                .request()
                .and_then(|r| r.uri())
                .map(|s| s.to_string())
                .unwrap_or_default();
            let host = glib::Uri::parse(&uri, glib::UriFlags::NONE)
                .ok()
                .and_then(|u| u.host())
                .map(|h| h.to_string())
                .unwrap_or_default();
            let loopback = !back.is_empty() && uri.starts_with(&back);
            let https = uri.starts_with("https://") || uri == "about:blank";
            let allowed = loopback || (https && (ok_host(&host) || uri == "about:blank"));
            if kind == webkit::PolicyDecisionType::NewWindowAction || !allowed {
                decision.ignore();
                log_line(json!({"event": "oauth-navigation-blocked", "host": host}));
                return true;
            }
            false
        });
        let me = Rc::downgrade(self);
        let back = redirect.clone();
        view.connect_load_changed(move |v, ev| {
            if ev != webkit::LoadEvent::Finished {
                return;
            }
            let uri = v.uri().map(|s| s.to_string()).unwrap_or_default();
            if !back.is_empty() && uri.starts_with(&back) {
                if let Some(me) = me.upgrade() {
                    if !me.signin_closing.replace(true) {
                        glib::idle_add_local_once(move || me.yt_signin_close("oauth-returned"));
                    }
                }
            }
        });
        while let Some(c) = self.ui.signin_box.first_child() {
            self.ui.signin_box.remove(&c);
        }
        self.ui.signin_box.append(&view);
        self.ui.stack.set_visible_child_name("signin");
        self.ui.home.set_visible(true);
        view.load_uri(&url);
        view.grab_focus();
        log_line(json!({"event": "oauth-in-app-open"}));
    }

    fn yt_signin_close(self: &P, why: &str) {
        self.signin_closing.set(false);
        while let Some(c) = self.ui.signin_box.first_child() {
            self.ui.signin_box.remove(&c);
            // Son başvuru da ertelenerek bırakılır.
            glib::timeout_add_local_once(Duration::from_millis(500), move || drop(c));
        }
        log_line(json!({"event": "signin-close", "why": why}));
        if self.ui.stack.visible_child_name().as_deref() == Some("signin") {
            self.go_home();
            if self.acct.borrow().phase == AcctPhase::Connected {
                let mode = self.nav_mode.borrow().clone();
                self.nav_go(if mode.is_empty() || mode == "tools" {
                    "home"
                } else {
                    &mode
                });
            }
        }
        self.yt_web_check();
    }

    /// YouTube web oturumunu bu cihazdan sil (Google/YouTube çerezleri + oturum dizini).
    fn yt_web_signout(self: &P, why: &str) {
        // Nothing of the account stays on screen, and nothing new is asked
        // for, while the cookies go.
        self.yt_lists.begin_signout();
        self.yt_signed.set(None);
        self.web_handle.replace(None);
        self.yt_clear_personal();
        self.acct_rebind();
        self.search_set_status("YouTube oturumu kapatılıyor…", false);
        self.stop_web("yt-signout");
        let s = self.yt_web_session();
        let me = self.clone();
        let why = why.to_string();
        glib::spawn_future_local(async move {
            let (mut n, mut failed) = (0, 0);
            match s.cookie_manager() {
                None => failed += 1,
                Some(cm) => {
                    for u in [
                        "https://www.youtube.com/",
                        "https://youtube.com/",
                        "https://accounts.google.com/",
                        "https://www.google.com/",
                        "https://accounts.youtube.com/",
                    ] {
                        match cm.cookies_future(u).await {
                            Ok(cs) => {
                                for c in cs {
                                    match cm.delete_cookie_future(&c).await {
                                        Ok(_) => n += 1,
                                        Err(_) => failed += 1,
                                    }
                                }
                            }
                            Err(_) => failed += 1,
                        }
                    }
                    // Signed out only if nothing naming a session is left.
                    match cm.cookies_future("https://www.youtube.com/").await {
                        Ok(cs) => {
                            if cs.into_iter().any(|mut c| {
                                matches!(
                                    c.name().as_deref(),
                                    Some("LOGIN_INFO")
                                        | Some("SAPISID")
                                        | Some("__Secure-3PAPISID")
                                )
                            }) {
                                failed += 1;
                            }
                        }
                        Err(_) => failed += 1,
                    }
                }
            }
            log_line(
                json!({"event": "yt-web-signout", "why": why, "cookies_deleted": n,
                "ok": failed == 0, "failed": failed}),
            );
            me.yt_lists.end_signout();
            if failed > 0 {
                // Not shown as signed out: the session may still be there.
                me.yt_signed.set(Some(true));
                me.search_set_status("⚠ YouTube oturumu kapatılamadı: çerezler silinemedi.", true);
                me.yt_fetch_handle();
            }
            me.yt_web_check();
        });
    }

    /// Kayıtlı oturum dosyası: $YUTUBE_STATE_DIR/account.json (0600).
    fn acct_file() -> Option<PathBuf> {
        std::env::var_os("YUTUBE_STATE_DIR").map(|d| PathBuf::from(d).join("account.json"))
    }

    /// İstemci kimliğinin kısa SHA-256 parmak izi: başka istemciye ait kayıt kullanılmaz.
    fn acct_client_fp(&self) -> Option<String> {
        let c = self.acct_cfg.as_ref()?;
        glib::compute_checksum_for_string(glib::ChecksumType::Sha256, &c.client_id)
            .map(|s| s.chars().take(16).collect())
    }

    fn acct_save_refresh(&self, rt: &str) {
        let (Some(f), Some(fp)) = (Self::acct_file(), self.acct_client_fp()) else {
            return;
        };
        let v = json!({"version": 1, "client": fp, "refresh_token": rt});
        let r = (|| -> std::io::Result<()> {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::create_dir_all(f.parent().unwrap())?;
            let tmp = f.with_extension("json.tmp");
            let _ = std::fs::remove_file(&tmp);
            let mut h = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            h.write_all(v.to_string().as_bytes())?;
            h.sync_all()?;
            std::fs::rename(&tmp, &f)
        })();
        log_line(json!({"event": "acct-saved", "ok": r.is_ok()}));
    }

    fn acct_forget_saved(&self, why: &str) {
        if let Some(f) = Self::acct_file() {
            let existed = f.exists();
            let _ = std::fs::remove_file(&f);
            log_line(json!({"event": "acct-forgotten", "why": why, "existed": existed}));
        }
    }

    /// Açılış: kayıtlı oturum varsa bağlı say (ağ isteği yok; ilk hesap işleminde yenilenir).
    fn acct_load_saved(self: &P) {
        let (Some(f), Some(fp)) = (Self::acct_file(), self.acct_client_fp()) else {
            return;
        };
        let Ok(t) = std::fs::read_to_string(&f) else {
            return;
        };
        let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
        let rt = v["refresh_token"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() < 2048)
            .map(String::from);
        if v["client"].as_str() != Some(fp.as_str()) || rt.is_none() {
            log_line(
                json!({"event": "acct-saved-ignored", "client_match": v["client"].as_str() == Some(fp.as_str())}),
            );
            return;
        }
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600));
        }
        {
            let mut a = self.acct.borrow_mut();
            a.refresh = rt;
            a.phase = AcctPhase::Connected;
        }
        log_line(json!({"event": "acct-restored"}));
        self.acct_set_status("Google hesabı bağlı (bu cihazda kayıtlı oturum).", false);
        self.acct_refresh_ui();
    }

    fn acct_needs_refresh(&self) -> bool {
        let a = self.acct.borrow();
        a.phase == AcctPhase::Connected
            && a.refresh.is_some()
            && !(a.token.is_some() && glib::monotonic_time() / 1000 < a.expires_at_ms)
    }

    /// Erişim anahtarını kayıtlı oturumla yenile, sonra bekleyen işlemleri çalıştır.
    fn acct_refresh_then(self: &P, f: Box<dyn FnOnce(&P)>) {
        let start = {
            let mut a = self.acct.borrow_mut();
            a.pending.push(f);
            !std::mem::replace(&mut a.refreshing, true)
        };
        if !start {
            return;
        }
        let rt = self.acct.borrow().refresh.clone();
        let (Some(cfg), Some(rt)) = (self.acct_cfg.clone(), rt) else {
            let mut a = self.acct.borrow_mut();
            a.refreshing = false;
            a.pending.clear();
            return;
        };
        let Ok(msg) = webkit::soup::Message::new("POST", &self.acct_ep.token) else {
            let mut a = self.acct.borrow_mut();
            a.refreshing = false;
            a.pending.clear();
            return;
        };
        let form = account::refresh_form(&cfg, &rt);
        msg.set_request_body_from_bytes(
            Some("application/x-www-form-urlencoded"),
            Some(&glib::Bytes::from(form.as_bytes())),
        );
        let gen = self.acct.borrow().gen;
        self.acct_set_status("Google oturumu yenileniyor…", false);
        log_line(json!({"event": "acct-refresh-start", "gen": gen}));
        let session = self.acct_session();
        let me = self.clone();
        glib::spawn_future_local(async move {
            let r = session
                .send_and_read_future(&msg, glib::Priority::DEFAULT)
                .await;
            if me.acct.borrow().gen != gen {
                log_line(json!({"event": "acct-stale-ignored", "what": "refresh", "gen": gen}));
                return;
            }
            let status = glib::translate::IntoGlib::into_glib(msg.status()) as u32;
            let res = match r {
                Ok(b) => account::parse_token(status, &b),
                Err(e) => Err(e.message().to_string()),
            };
            match res {
                Ok(t) => {
                    let pending = {
                        let mut a = me.acct.borrow_mut();
                        a.token = Some(t.access);
                        a.expires_at_ms = glib::monotonic_time() / 1000 + t.expires_in_s * 1000;
                        a.refreshing = false;
                        a.write = t.write;
                        if t.refresh.is_some() {
                            a.refresh = t.refresh.clone();
                        }
                        std::mem::take(&mut a.pending)
                    };
                    if let Some(rt) = &t.refresh {
                        me.acct_save_refresh(rt);
                    }
                    log_line(
                        json!({"event": "acct-refreshed", "gen": gen, "expires_in_s": t.expires_in_s, "pending": pending.len()}),
                    );
                    me.acct_set_status(
                        if me.acct.borrow().write {
                            "Google hesabı bağlı."
                        } else {
                            "Google hesabı bağlı (salt okuma; yorumlar için “İzni genişlet…”)."
                        },
                        false,
                    );
                    me.acct_refresh_ui();
                    for f in pending {
                        f(&me);
                    }
                }
                Err(e) if status == 400 || status == 401 => {
                    log_line(
                        json!({"event": "acct-refresh-error", "gen": gen, "status": status, "invalid": true}),
                    );
                    me.acct_forget_saved("refresh-invalid");
                    me.acct_clear("refresh-invalid");
                    me.acct_set_status(
                        &format!("⚠ Kayıtlı oturum artık geçerli değil; “Google ile bağlan” ile yeniden bağlanın. ({e})"),
                        true,
                    );
                }
                Err(e) => {
                    log_line(
                        json!({"event": "acct-refresh-error", "gen": gen, "status": status, "invalid": false}),
                    );
                    {
                        let mut a = me.acct.borrow_mut();
                        a.refreshing = false;
                        a.pending.clear();
                    }
                    me.acct_set_status(&format!("⚠ Oturum yenilenemedi (ağ?): {e}"), true);
                }
            }
        });
    }

    fn acct_expired(self: &P) {
        if self.acct.borrow().refresh.is_some() {
            {
                let mut a = self.acct.borrow_mut();
                a.token = None;
                a.expires_at_ms = 0;
            }
            return self.acct_refresh_then(Box::new(|_| {}));
        }
        self.acct_clear("expired");
        self.acct_set_status(
            "⚠ Oturum sona erdi. Yeniden bağlanmak için “Google ile bağlan”.",
            true,
        );
    }

    fn acct_load_subs(self: &P, more: bool) {
        if !self.oauth_personal_ok() {
            return;
        }
        if self.acct_needs_refresh() {
            return self.acct_refresh_then(Box::new(move |p| p.acct_load_subs(more)));
        }
        let page = if more {
            self.acct.borrow().next_page.clone()
        } else {
            None
        };
        if more && page.is_none() {
            return;
        }
        let url = account::subscriptions_url(&self.acct_ep, page.as_deref());
        let Some((msg, gen, cancel)) = self.acct_get(&url) else {
            return;
        };
        if !more {
            {
                let mut a = self.acct.borrow_mut();
                a.subs.clear();
                a.next_page = None;
            }
            self.render_subs();
        }
        self.acct_set_status("Abonelikler yükleniyor…", false);
        let session = self.acct_session();
        let me = self.clone();
        glib::spawn_future_local(async move {
            let r = session
                .send_and_read_future(&msg, glib::Priority::DEFAULT)
                .await;
            if me.acct.borrow().gen != gen || cancel.is_cancelled() {
                log_line(
                    json!({"event": "acct-stale-ignored", "what": "subscriptions", "gen": gen}),
                );
                return;
            }
            let status = glib::translate::IntoGlib::into_glib(msg.status()) as u32;
            let res = match r {
                Ok(b) => account::parse_subscriptions(status, &b),
                Err(e) => Err(account::ApiError::Other(e.message().to_string())),
            };
            match res {
                Ok((subs, next, bad)) => {
                    let (n, more) = {
                        let mut a = me.acct.borrow_mut();
                        a.subs.extend(subs);
                        a.next_page = next;
                        (a.subs.len(), a.next_page.is_some())
                    };
                    log_line(
                        json!({"event": "acct-subs", "gen": gen, "total": n, "skipped": bad, "more": more}),
                    );
                    me.render_subs();
                    let tag = if me.acct_ep.controlled {
                        " — kontrollü test verisi"
                    } else {
                        ""
                    };
                    me.acct_set_status(
                        &if n == 0 {
                            format!("Abonelik bulunamadı{tag}.")
                        } else {
                            format!("Aboneliklerim: {n} kanal{tag}")
                        },
                        false,
                    );
                    me.acct_refresh_ui();
                }
                Err(account::ApiError::Expired) => me.acct_expired(),
                Err(account::ApiError::Other(m)) => {
                    log_line(json!({"event": "acct-subs-error", "gen": gen, "status": status}));
                    me.acct_set_status(&format!("⚠ Abonelikler alınamadı: {m}"), true);
                    me.acct_refresh_ui();
                }
            }
        });
    }

    fn render_subs(self: &P) {
        let list = &self.ui.subs_list;
        while let Some(r) = list.first_child() {
            list.remove(&r);
        }
        let subs = self.acct.borrow().subs.clone();
        for s in subs.iter() {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.set_margin_start(6);
            row.set_margin_end(6);
            row.set_margin_top(3);
            row.set_margin_bottom(3);
            let l = gtk::Label::new(Some(&s.title));
            l.set_xalign(0.0);
            l.set_hexpand(true);
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            let b = gtk::Button::with_label("Videolar");
            let me = self.clone();
            let (cid, title) = (s.channel_id.clone(), s.title.clone());
            b.connect_clicked(move |_| me.acct_open_channel(&cid, &title));
            row.append(&l);
            row.append(&b);
            list.append(&row);
        }
        list.set_visible(!subs.is_empty());
        self.render_channel_cards();
        self.render_nav_subs();
    }

    /// Listelerim: channels.list(mine) → beğenilenler; playlists.list(mine) → kendi listeleri.
    fn acct_load_lists(self: &P) {
        if !self.oauth_personal_ok() {
            return self.oauth_refused("lists");
        }
        if self.acct_needs_refresh() {
            return self.acct_refresh_then(Box::new(|p| p.acct_load_lists()));
        }
        let Some((m1, gen, cancel)) = self.acct_get(&account::my_channel_url(&self.acct_ep)) else {
            return;
        };
        let Some((m2, _, cancel2)) = self.acct_get(&account::my_playlists_url(&self.acct_ep))
        else {
            return;
        };
        self.acct_set_status("Listeler yükleniyor…", false);
        let session = self.acct_session();
        let me = self.clone();
        glib::spawn_future_local(async move {
            let r1 = session
                .send_and_read_future(&m1, glib::Priority::DEFAULT)
                .await;
            let r2 = session
                .send_and_read_future(&m2, glib::Priority::DEFAULT)
                .await;
            if me.acct.borrow().gen != gen || cancel.is_cancelled() || cancel2.is_cancelled() {
                log_line(json!({"event": "acct-stale-ignored", "what": "lists", "gen": gen}));
                return;
            }
            let st =
                |m: &webkit::soup::Message| glib::translate::IntoGlib::into_glib(m.status()) as u32;
            let likes = r1
                .map_err(|e| account::ApiError::Other(e.message().to_string()))
                .and_then(|b| account::parse_likes_playlist(st(&m1), &b));
            let lists = r2
                .map_err(|e| account::ApiError::Other(e.message().to_string()))
                .and_then(|b| account::parse_my_playlists(st(&m2), &b));
            let (likes, (lists, bad)) = match (likes, lists) {
                (Err(account::ApiError::Expired), _) | (_, Err(account::ApiError::Expired)) => {
                    return me.acct_expired()
                }
                (Err(account::ApiError::Other(m)), _) | (_, Err(account::ApiError::Other(m))) => {
                    log_line(
                        json!({"event": "acct-lists-error", "gen": gen, "status": [st(&m1), st(&m2)]}),
                    );
                    return me.acct_set_status(&format!("⚠ Listeler alınamadı: {m}"), true);
                }
                (Ok(l), Ok(p)) => (l, p),
            };
            log_line(
                json!({"event": "acct-lists", "gen": gen, "likes": likes.is_some(), "playlists": lists.len(), "skipped": bad}),
            );
            let ui = &me.ui;
            while let Some(r) = ui.lists_list.first_child() {
                ui.lists_list.remove(&r);
            }
            let mut rows: Vec<(String, String, Option<u64>)> = vec![];
            if let Some(l) = likes {
                rows.push((l, "Beğendiğim videolar".into(), None));
            }
            rows.extend(
                lists
                    .iter()
                    .map(|l| (l.id.clone(), l.title.clone(), Some(l.count))),
            );
            me.render_list_cards(&rows);
            for (id, title, count) in rows {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                row.set_margin_start(6);
                row.set_margin_end(6);
                row.set_margin_top(3);
                row.set_margin_bottom(3);
                let text = match count {
                    Some(n) => format!("{title} ({n} video)"),
                    None => title.clone(),
                };
                let l = gtk::Label::new(Some(&text));
                l.set_xalign(0.0);
                l.set_hexpand(true);
                l.set_ellipsize(gtk::pango::EllipsizeMode::End);
                let b = gtk::Button::with_label("Videolar");
                let m = me.clone();
                b.connect_clicked(move |_| m.acct_open_playlist(&id, &title));
                row.append(&l);
                row.append(&b);
                ui.lists_list.append(&row);
            }
            ui.lists_list
                .set_visible(ui.lists_list.first_child().is_some());
            me.acct_set_status(
                &format!("Listelerim: {} oynatma listesi + beğenilenler", lists.len()),
                false,
            );
        });
    }

    /// Bir oynatma listesinin ilk 25 videosu → sonuç satırları (İzle / Sıraya ekle).
    fn acct_open_playlist(self: &P, playlist_id: &str, title: &str) {
        if !self.oauth_personal_ok() {
            return self.oauth_refused("playlist");
        }
        if self.acct_needs_refresh() {
            let (a, b) = (playlist_id.to_string(), title.to_string());
            return self.acct_refresh_then(Box::new(move |p| p.acct_open_playlist(&a, &b)));
        }
        let cgen = self.channel_gen.get() + 1;
        self.channel_gen.set(cgen);
        let Some((msg, gen, cancel)) =
            self.acct_get(&account::playlist_items_url(&self.acct_ep, playlist_id))
        else {
            return;
        };
        self.render_hits(vec![], 0, self.acct_ep.controlled);
        self.search_set_status(&format!("Liste açılıyor: {title}…"), false);
        log_line(json!({"event": "acct-playlist-open", "gen": gen, "cgen": cgen}));
        let session = self.acct_session();
        let me = self.clone();
        let title = title.to_string();
        glib::spawn_future_local(async move {
            let r = session
                .send_and_read_future(&msg, glib::Priority::DEFAULT)
                .await;
            if me.acct.borrow().gen != gen || me.channel_gen.get() != cgen || cancel.is_cancelled()
            {
                log_line(
                    json!({"event": "acct-stale-ignored", "what": "playlist-open", "cgen": cgen}),
                );
                return;
            }
            let status = glib::translate::IntoGlib::into_glib(msg.status()) as u32;
            match r
                .map_err(|e| account::ApiError::Other(e.message().to_string()))
                .and_then(|b| account::parse_playlist_items(status, &b))
            {
                Ok((hits, bad)) => {
                    let n = hits.len();
                    log_line(
                        json!({"event": "acct-playlist-videos", "cgen": cgen, "results": n, "skipped": bad}),
                    );
                    me.render_hits(hits, bad, me.acct_ep.controlled);
                    me.search_set_status(&format!("Liste: {title} — {n} video"), false);
                }
                Err(account::ApiError::Expired) => me.acct_expired(),
                Err(account::ApiError::Other(m)) => {
                    log_line(
                        json!({"event": "acct-playlist-error", "cgen": cgen, "status": status}),
                    );
                    me.search_set_status(&format!("⚠ Liste videoları alınamadı: {m}"), true)
                }
            }
        });
    }

    /// Kanal → channels.list(contentDetails) → uploads → playlistItems.list → sonuç listesi
    /// (mevcut İzle / Sıraya ekle eylemleri).
    fn acct_open_channel(self: &P, channel_id: &str, title: &str) {
        if self.acct_needs_refresh() {
            let (a, b) = (channel_id.to_string(), title.to_string());
            return self.acct_refresh_then(Box::new(move |p| p.acct_open_channel(&a, &b)));
        }
        if !account::valid_channel_id(channel_id) {
            return;
        }
        let cgen = self.channel_gen.get() + 1;
        self.channel_gen.set(cgen);
        let url = account::channels_url(&self.acct_ep, channel_id);
        let Some((msg, gen, cancel)) = self.acct_get(&url) else {
            return;
        };
        self.render_hits(vec![], 0, self.acct_ep.controlled);
        self.search_set_status(&format!("Kanal açılıyor: {title}…"), false);
        log_line(json!({"event": "acct-channel-open", "gen": gen, "cgen": cgen}));
        let session = self.acct_session();
        let me = self.clone();
        let (cid, title) = (channel_id.to_string(), title.to_string());
        glib::spawn_future_local(async move {
            let stale = |me: &P| {
                me.acct.borrow().gen != gen || me.channel_gen.get() != cgen || cancel.is_cancelled()
            };
            let r = session
                .send_and_read_future(&msg, glib::Priority::DEFAULT)
                .await;
            if stale(&me) {
                log_line(json!({"event": "acct-stale-ignored", "what": "channel", "cgen": cgen}));
                return;
            }
            let status = glib::translate::IntoGlib::into_glib(msg.status()) as u32;
            let up = match r {
                Ok(b) => account::parse_uploads_playlist(status, &b, &cid),
                Err(e) => Err(account::ApiError::Other(e.message().to_string())),
            };
            let pl = match up {
                Ok(p) => p,
                Err(account::ApiError::Expired) => return me.acct_expired(),
                Err(account::ApiError::Other(m)) => {
                    return me.search_set_status(&format!("⚠ Kanal açılamadı: {m}"), true)
                }
            };
            let Some((msg2, _, cancel2)) =
                me.acct_get(&account::playlist_items_url(&me.acct_ep, &pl))
            else {
                return;
            };
            let r2 = session
                .send_and_read_future(&msg2, glib::Priority::DEFAULT)
                .await;
            if stale(&me) || cancel2.is_cancelled() {
                log_line(json!({"event": "acct-stale-ignored", "what": "playlist", "cgen": cgen}));
                return;
            }
            let status2 = glib::translate::IntoGlib::into_glib(msg2.status()) as u32;
            let res = r2
                .map_err(|e| account::ApiError::Other(e.message().to_string()))
                .and_then(|b| account::parse_playlist_items(status2, &b));
            match res {
                Ok((hits, bad)) => {
                    let n = hits.len();
                    log_line(
                        json!({"event": "acct-channel-videos", "cgen": cgen, "results": n, "skipped": bad}),
                    );
                    me.render_hits(hits, bad, me.acct_ep.controlled);
                    let tag = if me.acct_ep.controlled {
                        " (kontrollü test verisi)"
                    } else {
                        ""
                    };
                    me.search_set_status(&format!("Kanal: {title} — son {n} yükleme{tag}"), false);
                }
                Err(account::ApiError::Expired) => me.acct_expired(),
                Err(account::ApiError::Other(m)) => {
                    me.search_set_status(&format!("⚠ Kanal videoları alınamadı: {m}"), true)
                }
            }
        });
    }

    // ------------------------------------------------------------ Takip Ettiklerim (yerel)

    fn follows_file() -> Option<PathBuf> {
        std::env::var_os("YUTUBE_STATE_DIR").map(|d| PathBuf::from(d).join("follows.json"))
    }

    /// Açılışta yalnız diskten okunur; ağ isteği yok.
    fn follows_load(&self) {
        let Some(f) = Self::follows_file() else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(&f) else {
            return;
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            log_line(json!({"event": "follows-load-error"}));
            return;
        };
        let (c, vids, r) = follows::from_json(&v);
        log_line(json!({"event": "follows-loaded", "channels": c.len(), "videos": vids.len()}));
        *self.follow_channels.borrow_mut() = c;
        *self.follow_videos.borrow_mut() = vids;
        self.follow_refreshed.set(r);
    }

    /// Atomik yazım (geçici dosya + fsync + rename), recent.json ile aynı yöntem.
    fn follows_save(&self, why: &str) {
        let Some(f) = Self::follows_file() else {
            return;
        };
        let v = follows::to_json(
            &self.follow_channels.borrow(),
            &self.follow_videos.borrow(),
            self.follow_refreshed.get(),
        );
        let r = (|| -> std::io::Result<()> {
            use std::io::Write;
            std::fs::create_dir_all(f.parent().unwrap())?;
            let tmp = f.with_extension("json.tmp");
            let mut h = std::fs::File::create(&tmp)?;
            h.write_all(serde_json::to_string_pretty(&v).unwrap().as_bytes())?;
            h.sync_all()?;
            std::fs::rename(&tmp, &f)
        })();
        log_line(
            json!({"event": "follows-saved", "why": why, "channels": self.follow_channels.borrow().len(),
            "videos": self.follow_videos.borrow().len(), "ok": r.is_ok()}),
        );
    }

    fn follow_set_status(&self, msg: &str, err: bool) {
        let st = &self.ui.follow_status;
        st.remove_css_class("error");
        if err {
            st.add_css_class("error");
        }
        st.set_label(msg);
    }

    /// "Takip et": kanal kimliği ya da /channel/UC… adresi. Ağ isteği yok (ad, Yenile'de akıştan gelir).
    fn follow_add_requested(self: &P) {
        let text = self.ui.follow_entry.text().to_string();
        let id = match follows::parse_channel(&text) {
            Ok(id) => id,
            Err(e) => return self.follow_set_status(&format!("⚠ {e}"), true),
        };
        if self.follow_channels.borrow().iter().any(|c| c.id == id) {
            return self.follow_set_status("Bu kanal zaten takipte.", false);
        }
        if self.follow_channels.borrow().len() >= follows::MAX_CHANNELS {
            return self.follow_set_status("Takip sınırına ulaşıldı.", true);
        }
        self.follow_channels.borrow_mut().push(follows::Channel {
            id: id.clone(),
            title: id.clone(),
            added_unix: glib::real_time() / 1_000_000,
        });
        self.ui.follow_entry.set_text("");
        self.follows_save("add");
        log_line(
            json!({"event": "follow-add", "channel_id": id, "total": self.follow_channels.borrow().len()}),
        );
        self.follow_set_status("Kanal takibe eklendi. Yeni videolar için “Yenile”.", false);
        self.render_follow_channels();
        self.render_follow_videos();
    }

    fn follow_remove(self: &P, id: &str) {
        self.follow_channels.borrow_mut().retain(|c| c.id != id);
        self.follow_videos
            .borrow_mut()
            .retain(|v| v.channel_id != id);
        self.follows_save("remove");
        log_line(
            json!({"event": "follow-remove", "channel_id": id, "total": self.follow_channels.borrow().len()}),
        );
        self.follow_set_status(
            "Kanal takipten çıkarıldı (videoları da listeden kaldırıldı).",
            false,
        );
        self.render_follow_channels();
        self.render_follow_videos();
    }

    /// Takeout abonelik CSV'sini içe al (tek seferlik yerel kopya; Google hesabına yazılmaz).
    fn follows_import_file(self: &P, path: &std::path::Path) {
        let text = match std::fs::read(path) {
            Ok(b) if b.len() <= 4 * 1024 * 1024 => String::from_utf8_lossy(&b).to_string(),
            Ok(_) => return self.follow_set_status("⚠ Dosya çok büyük (en fazla 4 MB).", true),
            Err(e) => return self.follow_set_status(&format!("⚠ Dosya okunamadı: {e}"), true),
        };
        let existing: Vec<String> = self
            .follow_channels
            .borrow()
            .iter()
            .map(|c| c.id.clone())
            .collect();
        let r = follows::import_csv(&text, &existing, glib::real_time() / 1_000_000);
        let room = follows::MAX_CHANNELS.saturating_sub(existing.len());
        let added = r.channels.len().min(room);
        self.follow_channels
            .borrow_mut()
            .extend(r.channels.into_iter().take(added));
        if added > 0 {
            self.follows_save("import");
        }
        log_line(
            json!({"event": "follow-import", "added": added, "invalid": r.invalid, "duplicate": r.duplicate, "header": r.header}),
        );
        self.follow_set_status(
            &format!(
                "İçe aktarıldı: {added} kanal eklendi, {} zaten takipteydi, {} satır geçersiz. Yeni videolar için “Yenile”.",
                r.duplicate, r.invalid
            ),
            r.invalid > 0 && added == 0,
        );
        self.render_follow_channels();
        self.render_follow_videos();
    }

    fn follow_import_dialog(self: &P) {
        let dialog = gtk::FileDialog::builder()
            .title("Takeout abonelik dosyası (subscriptions.csv)")
            .modal(true)
            .build();
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("CSV"));
        filter.add_pattern("*.csv");
        filter.add_mime_type("text/csv");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        dialog.set_filters(Some(&filters));
        let me = self.clone();
        dialog.open(
            Some(&self.ui.window),
            gio::Cancellable::NONE,
            move |r| match r {
                Ok(f) => {
                    if let Some(p) = f.path() {
                        me.follows_import_file(&p);
                    }
                }
                Err(e) => {
                    if !e.matches(gtk::DialogError::Dismissed)
                        && !e.matches(gtk::DialogError::Cancelled)
                    {
                        me.follow_set_status(&format!("⚠ Dosya seçilemedi: {}", e.message()), true);
                    }
                }
            },
        );
    }

    /// "Yenile": her takip için resmî Atom akışı; en fazla REFRESH_CONCURRENCY eşzamanlı, kanal başına
    /// zaman aşımı; başarısız kanal diğerlerini durdurmaz. Yalnız kullanıcı basınca çalışır.
    fn follows_refresh(self: &P) {
        let ids: Vec<String> = self
            .follow_channels
            .borrow()
            .iter()
            .map(|c| c.id.clone())
            .collect();
        if ids.is_empty() {
            return self.follow_set_status("Önce bir kanal ekleyin.", false);
        }
        let gen = self.follow_gen.get() + 1;
        self.follow_gen.set(gen);
        let session = self
            .follow_session
            .borrow_mut()
            .get_or_insert_with(|| {
                let s = webkit::soup::Session::new();
                s.set_timeout(follows::REFRESH_TIMEOUT_S);
                s.set_user_agent("YuTube/0.8");
                s
            })
            .clone();
        let total = ids.len();
        let queue = Rc::new(RefCell::new(std::collections::VecDeque::from(ids)));
        let stats = Rc::new(RefCell::new((0usize, 0usize, Vec::<String>::new()))); // (tamam, yeni, hatalar)
        let running = Rc::new(Cell::new(0usize));
        self.ui.follow_refresh.set_sensitive(false);
        self.follow_set_status(&format!("Yenileniyor… 0/{total}"), false);
        log_line(json!({"event": "follows-refresh-start", "gen": gen, "channels": total}));
        for _ in 0..follows::REFRESH_CONCURRENCY.min(total) {
            running.set(running.get() + 1);
            let (me, session, queue, stats, running) = (
                self.clone(),
                session.clone(),
                queue.clone(),
                stats.clone(),
                running.clone(),
            );
            glib::spawn_future_local(async move {
                loop {
                    let next = queue.borrow_mut().pop_front();
                    let Some(id) = next else { break };
                    let Some(url) = follows::feed_url(&id) else {
                        continue;
                    };
                    let Ok(msg) = webkit::soup::Message::new("GET", &url) else {
                        continue;
                    };
                    let r = session
                        .send_and_read_future(&msg, glib::Priority::DEFAULT)
                        .await;
                    if me.follow_gen.get() != gen {
                        break;
                    }
                    let status = glib::translate::IntoGlib::into_glib(msg.status()) as u32;
                    let res = match r {
                        Ok(b) if status == 200 => {
                            follows::parse_feed(&String::from_utf8_lossy(&b), &id)
                        }
                        Ok(_) => Err(format!("HTTP {status}")),
                        Err(e) if e.matches(gio::IOErrorEnum::TimedOut) => {
                            Err("zaman aşımı".into())
                        }
                        Err(e) => Err(e.message().to_string()),
                    };
                    let still = me.follow_channels.borrow().iter().any(|c| c.id == id);
                    match res {
                        Ok((title, vids, bad)) if still => {
                            if !title.is_empty() {
                                if let Some(c) = me
                                    .follow_channels
                                    .borrow_mut()
                                    .iter_mut()
                                    .find(|c| c.id == id)
                                {
                                    c.title = title.clone();
                                }
                            }
                            let n = follows::merge(&mut me.follow_videos.borrow_mut(), vids);
                            let mut s = stats.borrow_mut();
                            s.0 += 1;
                            s.1 += n;
                            log_line(
                                json!({"event": "follow-feed", "channel_id": id, "status": status, "new": n, "skipped": bad}),
                            );
                        }
                        Ok(_) => {}
                        Err(e) => {
                            let name = me
                                .follow_channels
                                .borrow()
                                .iter()
                                .find(|c| c.id == id)
                                .map(|c| c.title.clone())
                                .unwrap_or(id.clone());
                            log_line(
                                json!({"event": "follow-feed-error", "channel_id": id, "status": status, "error": e}),
                            );
                            stats.borrow_mut().2.push(format!("{name}: {e}"));
                        }
                    }
                    let done = {
                        let s = stats.borrow();
                        s.0 + s.2.len()
                    };
                    me.follow_set_status(&format!("Yenileniyor… {done}/{total}"), false);
                }
                running.set(running.get() - 1);
                if running.get() == 0 && me.follow_gen.get() == gen {
                    let (ok, new, errs) = stats.borrow().clone();
                    me.follow_refreshed.set(Some(glib::real_time() / 1_000_000));
                    me.follows_save("refresh");
                    me.ui.follow_refresh.set_sensitive(true);
                    me.render_follow_channels();
                    me.render_follow_videos();
                    let mut msg = format!("Yenilendi: {ok}/{total} kanal, {new} yeni video.");
                    if !errs.is_empty() {
                        msg += &format!(" {} kanal alınamadı (ilk: {}).", errs.len(), errs[0]);
                    }
                    log_line(
                        json!({"event": "follows-refresh-done", "gen": gen, "ok": ok, "new": new, "failed": errs.len()}),
                    );
                    me.follow_set_status(&msg, !errs.is_empty() && ok == 0);
                }
            });
        }
    }

    fn render_follow_channels(self: &P) {
        let list = &self.ui.follow_chan_list;
        while let Some(r) = list.first_child() {
            list.remove(&r);
        }
        let chans = self.follow_channels.borrow().clone();
        for c in chans.iter() {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.set_margin_start(6);
            row.set_margin_end(6);
            row.set_margin_top(2);
            row.set_margin_bottom(2);
            let l = gtk::Label::new(Some(&c.title));
            l.set_xalign(0.0);
            l.set_hexpand(true);
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            l.set_tooltip_text(Some(&format!("https://www.youtube.com/channel/{}", c.id)));
            let rm = gtk::Button::with_label("Çıkar");
            let me = self.clone();
            let id = c.id.clone();
            rm.connect_clicked(move |_| me.follow_remove(&id));
            row.append(&l);
            row.append(&rm);
            list.append(&row);
        }
        list.set_visible(!chans.is_empty());
        self.ui.follow_title.set_label(&format!(
            "Takip Ettiklerim ({} kanal) — yalnız bu bilgisayarda",
            chans.len()
        ));
    }

    fn render_follow_videos(self: &P) {
        let list = &self.ui.follow_list;
        while let Some(r) = list.first_child() {
            list.remove(&r);
        }
        let q = self.ui.follow_filter.text().to_string();
        let all = self.follow_videos.borrow().clone();
        let shown: Vec<follows::Video> = follows::filter(&all, &q)
            .into_iter()
            .take(100)
            .cloned()
            .collect();
        let mut rows = vec![];
        for v in shown.iter() {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.set_margin_start(6);
            row.set_margin_end(6);
            row.set_margin_top(3);
            row.set_margin_bottom(3);
            let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
            text.set_hexpand(true);
            let t = gtk::Label::new(Some(&v.title));
            t.set_xalign(0.0);
            t.set_ellipsize(gtk::pango::EllipsizeMode::End);
            t.add_css_class("heading");
            let date = glib::DateTime::from_unix_local(v.published_unix)
                .ok()
                .and_then(|d| d.format("%d.%m.%Y").ok())
                .map(|s| s.to_string())
                .unwrap_or_default();
            let sub = gtk::Label::new(Some(&format!("{} · {date}", v.channel_title)));
            sub.set_xalign(0.0);
            sub.add_css_class("dim-label");
            text.append(&t);
            text.append(&sub);
            let watch = gtk::Button::with_label("İzle");
            let queue = gtk::Button::with_label("Sıraya ekle");
            let me = self.clone();
            let vv = v.clone();
            watch.connect_clicked(move |_| me.follow_video_action(&vv, true));
            let me = self.clone();
            let vv = v.clone();
            queue.connect_clicked(move |_| me.follow_video_action(&vv, false));
            row.append(&text);
            row.append(&watch);
            row.append(&queue);
            list.append(&row);
            rows.push((v.video_id.clone(), watch, queue));
        }
        list.set_visible(!shown.is_empty());
        let note = if all.is_empty() {
            if self.follow_channels.borrow().is_empty() {
                "Henüz takip yok. Kanal adresini (youtube.com/channel/UC…) ekleyin ya da Takeout CSV'sini içe aktarın.".to_string()
            } else {
                "Henüz video yok. “Yenile” ile takip ettiğiniz kanalların son videolarını alın."
                    .to_string()
            }
        } else if q.trim().is_empty() {
            format!(
                "{} video (en yeniler önce){}",
                all.len(),
                if all.len() > 100 {
                    "; ilk 100 gösteriliyor"
                } else {
                    ""
                }
            )
        } else {
            format!(
                "Takip listesinde “{}”: {} video (yalnız bu listede; YouTube araması değil)",
                q.trim(),
                follows::filter(&all, &q).len()
            )
        };
        self.ui.follow_videos_note.set_label(&note);
        *self.follow_rows.borrow_mut() = rows;
    }

    /// İzle → mevcut resmî panel (Play kullanıcıda). Sıraya ekle → yalnız bellek; ağ/WebKit yok.
    fn follow_video_action(self: &P, v: &follows::Video, watch: bool) {
        let Ok(w) = youtube::parse(&format!("https://youtu.be/{}", v.video_id)) else {
            return;
        };
        self.titles.borrow_mut().insert(
            v.video_id.clone(),
            format!("{} — {}", v.title, v.channel_title),
        );
        if watch {
            log_line(json!({"event": "follow-watch", "video_id": v.video_id}));
            self.open_web(w, "follow-watch");
            return;
        }
        let added = {
            let mut q = self.queue.borrow_mut();
            if q.iter().any(|x| x.video_id == w.video_id) || q.len() >= 50 {
                false
            } else {
                q.push(w);
                true
            }
        };
        log_line(
            json!({"event": "follow-queue", "video_id": v.video_id, "added": added, "queue": self.queue_ids()}),
        );
        self.follow_set_status(
            &if added {
                format!("Sıraya eklendi: {}", v.title)
            } else {
                format!("Zaten sırada: {}", v.title)
            },
            false,
        );
        self.refresh_queue();
    }

    /// youtube.com's own search through the signed-in session (`Lists::search`); its
    /// continuation is the grid's next page like any list's.
    fn yt_search(self: &P, q: String, via: &str) {
        let live = self.ui.search_live.is_active();
        self.search_gen.set(self.search_gen.get() + 1);
        if let Some(c) = self.search_cancel.borrow_mut().take() {
            c.cancel();
        }
        let gen = self.feed_gen.get() + 1;
        self.feed_gen.set(gen);
        self.yt_cursor.replace(None);
        self.render_hits(vec![], 0, false);
        self.ui.grid_title.set_label("");
        self.ui.chip_scroll.set_visible(false);
        self.search_set_status("Aranıyor…", false);
        log_line(json!({"event": "search-start", "via": via, "query_chars": q.chars().count(), "web": true}));
        self.yt_query.replace(Some((q.clone(), live)));
        self.yt_channel.replace(None);
        let net = self.yt_web_session();
        let me = self.clone();
        glib::spawn_future_local(async move {
            let r = me.yt_lists.search(&net, &q, live, None).await;
            if me.feed_gen.get() == gen {
                me.yt_render(gen, None, None, false, r);
            }
        });
    }

    fn search_keyless_notice(&self) {
        self.search_set_status("Aramak için sağ üstten oturum açın.", false);
    }

    /// Kullanıcının açık arama eylemi (Ara / Enter). Yazarken sorgu yok.
    fn search_requested(self: &P, via: &str) {
        if Self::search_key().is_none() && self.acct_needs_refresh() {
            let v = via.to_string();
            return self.acct_refresh_then(Box::new(move |p| p.search_requested(&v)));
        }
        let q: String = self
            .ui
            .search_entry
            .text()
            .trim()
            .chars()
            .take(search::MAX_QUERY_CHARS)
            .collect();
        if q.is_empty() {
            self.search_set_status("Aramak için bir şey yazın.", false);
            return;
        }
        // Misafir: geliştirici API anahtarı. Hesap bağlıysa ve anahtar yoksa: kullanıcı oturumu (Bearer).
        let bearer = self.acct_token();
        let key = Self::search_key();
        if key.is_none() && bearer.is_none() {
            // Signed in on YouTube itself: its own search, as the home page is read.
            if self.yt_signed.get() == Some(true) {
                return self.yt_search(q, via);
            }
            self.search_keyless_notice();
            log_line(json!({"event": "search-no-key", "via": via}));
            return;
        }
        let (base, controlled) = match (&key, &bearer) {
            (Some(_), _) => Self::search_endpoint(),
            _ => (
                format!("{}/search", self.acct_ep.api),
                self.acct_ep.controlled,
            ),
        };
        let gen = self.search_gen.get() + 1;
        self.search_gen.set(gen);
        if let Some(c) = self.search_cancel.borrow_mut().take() {
            c.cancel();
        }
        let cancel = gio::Cancellable::new();
        *self.search_cancel.borrow_mut() = Some(cancel.clone());
        // A list still being read does not draw over the results.
        self.feed_gen.set(self.feed_gen.get() + 1);
        self.yt_cursor.replace(None);
        self.render_hits(vec![], 0, controlled);
        self.ui.grid_title.set_label("");
        self.ui.chip_scroll.set_visible(false);
        self.search_set_status("Aranıyor…", false);
        let session = self
            .search_session
            .borrow_mut()
            .get_or_insert_with(|| {
                let s = webkit::soup::Session::new();
                s.set_timeout(search::TIMEOUT_S);
                s.set_user_agent("YuTube/0.6");
                s
            })
            .clone();
        let mut url = search::request_url(&base, &q);
        if self.ui.search_live.is_active() {
            url += "&eventType=live";
        }
        let Ok(msg) = webkit::soup::Message::new("GET", &url) else {
            self.search_set_status("Arama isteği oluşturulamadı.", true);
            return;
        };
        if let Some(h) = msg.request_headers() {
            match (&key, &bearer) {
                (Some(k), _) => h.append("X-goog-api-key", k),
                (None, Some(t)) => h.append("Authorization", &format!("Bearer {t}")),
                _ => {}
            }
        }
        let via_account = key.is_none();
        log_line(
            json!({"event": "search-start", "via": via, "gen": gen, "query_chars": q.chars().count(), "controlled": controlled}),
        );
        let me = self.clone();
        glib::spawn_future_local(async move {
            let started = glib::monotonic_time();
            let r = session
                .send_and_read_future(&msg, glib::Priority::DEFAULT)
                .await;
            let ms = (glib::monotonic_time() - started) / 1000;
            if me.search_gen.get() != gen || cancel.is_cancelled() {
                log_line(
                    json!({"event": "search-stale-ignored", "gen": gen, "current": me.search_gen.get(), "ms": ms}),
                );
                return;
            }
            let outcome = match r {
                Ok(bytes) => search::parse_response(
                    glib::translate::IntoGlib::into_glib(msg.status()) as u32,
                    &bytes,
                ),
                Err(e) if e.matches(gio::IOErrorEnum::TimedOut) => Err(format!(
                    "Arama {} sn içinde yanıt almadı (zaman aşımı). Ağ bağlantısını kontrol edin.",
                    search::TIMEOUT_S
                )),
                Err(e) => Err(format!("Arama yapılamadı: {}", e.message())),
            };
            match outcome {
                Ok((hits, bad)) => {
                    log_line(
                        json!({"event": "search-done", "gen": gen, "ms": ms, "results": hits.len(), "skipped": bad,
                        "ids": hits.iter().map(|h| h.video_id.clone()).collect::<Vec<_>>()}),
                    );
                    let n = hits.len();
                    me.render_hits(hits, bad, controlled);
                    let tag = match (controlled, via_account) {
                        (true, true) => {
                            " — hesap oturumuyla, kontrollü test yanıtı, canlı arama değil"
                        }
                        (true, false) => " — kontrollü test yanıtı, canlı arama değil",
                        (false, true) => " — hesap oturumuyla",
                        _ => "",
                    };
                    let skipped = if bad > 0 {
                        format!(" ({bad} geçersiz öğe atlandı)")
                    } else {
                        String::new()
                    };
                    if n == 0 {
                        me.search_set_status(&format!("Sonuç bulunamadı{skipped}{tag}."), false);
                    } else {
                        me.search_set_status(&format!("{n} sonuç{skipped}{tag}"), false);
                    }
                }
                Err(e) => {
                    log_line(json!({"event": "search-error", "gen": gen, "ms": ms, "message": e}));
                    me.search_set_status(&format!("⚠ {e}"), true);
                }
            }
        });
    }

    /// Kartlara gerçek ayrıntı: süre (küçük resim üstünde), görüntülenme ve "… önce" (videos.list,
    /// 50'lik gruplar, kota 1). Hesap bağlı değilse kartlar olduğu gibi kalır.
    fn enrich_cards(self: &P) {
        if self.acct.borrow().phase != AcctPhase::Connected {
            return;
        }
        let gen = self.thumb_gen.get();
        let ids: Vec<String> = self
            .card_meta
            .borrow()
            .iter()
            .map(|c| c.0.clone())
            .collect();
        for chunk in ids.chunks(50) {
            let url = account::details_url(&self.acct_ep, chunk);
            self.acct_call("GET", url, None, "card-details", move |me, st, b| {
                if me.thumb_gen.get() != gen {
                    return;
                }
                let Ok(ds) = account::parse_details(st, &b) else {
                    return;
                };
                let now = glib::real_time() / 1_000_000;
                for d in ds {
                    for (id, meta, dur, chan) in me.card_meta.borrow().iter() {
                        if *id != d.id {
                            continue;
                        }
                        // The channel sits before it on the same line.
                        let views = d.views.map(|v| format!("{} görüntülenme", fmt_count(v)));
                        let age = follows::iso_to_unix(&d.published).map(|t| account::ago(t, now));
                        let m = meta_line(chan, &stats_text(views.as_deref(), age.as_deref()));
                        meta.set_label(&m);
                        meta.set_visible(!m.is_empty());
                        match (d.live.as_str(), d.duration_s) {
                            ("live", _) => {
                                dur.set_label("CANLI");
                                dur.add_css_class("yt-live");
                                dur.set_visible(true);
                            }
                            (_, Some(s)) if s > 0 => {
                                dur.set_label(&account::fmt_duration(s));
                                dur.set_visible(true);
                            }
                            _ => {}
                        }
                    }
                }
            });
        }
    }

    /// İzleme sayfası sağ sütun: "Sırada" (izleme sırası), sonra YouTube oturumu açıksa izleme
    /// sayfasının kendi ilgili videoları (`watch_next`), değilse kanalın son yüklemeleri
    /// (Data API). Tıklayınca o video açılır.
    fn side_load(self: &P, channel_id: &str, channel_title: &str) {
        let vid = self.vinfo.borrow().video_id.clone();
        let box_ = &self.ui.side_box;
        while let Some(c) = box_.first_child() {
            box_.remove(&c);
        }
        self.side_ids.borrow_mut().clear();
        let q = self.queue.borrow().clone();
        if !q.is_empty() {
            let h = gtk::Label::new(Some("Sırada"));
            h.add_css_class("heading");
            h.set_xalign(0.0);
            box_.append(&h);
            for w in q.iter() {
                let title = self
                    .titles
                    .borrow()
                    .get(&w.video_id)
                    .cloned()
                    .unwrap_or_else(|| w.short());
                self.side_card(&w.video_id, &title, "İzleme sırası", "", None, None);
            }
        }
        if self.yt_signed.get() == Some(true) && !vid.is_empty() {
            // One answer for the page: the details too when no Data API account gave them.
            let fill = self.acct.borrow().phase != AcctPhase::Connected;
            return self.watch_next(&vid, fill, false);
        }
        // No YouTube session: the watch page youtube.com shows to anyone (no account sent).
        if self.yt_signed.get() == Some(false) && !vid.is_empty() {
            return self.watch_next(&vid, true, true);
        }
        if channel_id.is_empty() {
            return;
        }
        let head = gtk::Label::new(Some(&format!("{channel_title} adlı yükleyiciden")));
        head.add_css_class("heading");
        head.set_xalign(0.0);
        head.set_margin_top(8);
        box_.append(&head);
        let (cid, ctitle) = (channel_id.to_string(), channel_title.to_string());
        self.acct_call(
            "GET",
            account::channels_url(&self.acct_ep, channel_id),
            None,
            "side-channel",
            move |me, st, b| {
                if me.vinfo.borrow().video_id != vid {
                    return;
                }
                let Ok(pl) = account::parse_uploads_playlist(st, &b, &cid) else {
                    return;
                };
                let v2 = vid.clone();
                me.acct_call(
                    "GET",
                    account::playlist_items_url(&me.acct_ep, &pl),
                    None,
                    "side-uploads",
                    move |me, st, b| {
                        if me.vinfo.borrow().video_id != v2 {
                            return;
                        }
                        let Ok((hits, _)) = account::parse_playlist_items(st, &b) else {
                            return;
                        };
                        let mut n = 0;
                        for h in hits.iter().filter(|h| h.video_id != v2) {
                            me.side_card(&h.video_id, &h.title, &ctitle, "", None, None);
                            n += 1;
                        }
                        log_line(json!({"event": "side-loaded", "uploads": n}));
                    },
                );
            },
        );
    }

    /// The watch page's own answer (YouTube session, one read per video): the related videos
    /// YouTube lists beside the player and, with `fill`, the details under it. An answer for
    /// a video no longer open is dropped. Only counts are logged.
    fn watch_next(self: &P, vid: &str, fill: bool, public: bool) {
        let net = self.yt_web_session();
        let (me, vid) = (self.clone(), vid.to_string());
        glib::spawn_future_local(async move {
            let r = if public {
                me.yt_lists.watch_public(&vid).await
            } else {
                me.yt_lists.watch(&net, &vid).await
            };
            if me.vinfo.borrow().video_id != vid {
                return;
            }
            let w = match r {
                Ok(w) => {
                    me.chapters.replace(w.chapters.iter().map(|c| c.0).collect());
                    w
                }
                Err(yt_lists::ListError::Cancelled) => return,
                Err(e) => {
                    log_line(json!({"event": "watch-next", "result": format!("{e:?}")}));
                    if !public && matches!(
                        e,
                        yt_lists::ListError::SignedOut | yt_lists::ListError::AccountChanged
                    ) {
                        me.yt_session_lost(&e);
                    }
                    return;
                }
            };
            // No Data API account: the account's actions through the YouTube session, for what
            // this signed answer said of the account.
            if fill && !public {
                me.yt_vinfo_set(&w);
            }
            if fill {
                if !w.title.is_empty() {
                    me.ui.info_title.set_label(&w.title);
                    me.titles.borrow_mut().insert(vid.clone(), w.title.clone());
                    me.set_mini_title(&vid);
                }
                if !w.channel.is_empty() {
                    me.ui.info_channel.set_label(&w.channel);
                }
                me.ui.info_subs.set_label(w.subscribers.as_deref().unwrap_or(""));
                let stats: Vec<&str> = [w.views.as_deref(), w.published.as_deref()]
                    .into_iter()
                    .flatten()
                    .collect();
                me.ui.info_stats.set_label(&stats.join("  "));
                me.ui.info_stats.set_visible(!stats.is_empty());
                if let Some(a) = &w.avatar {
                    let pic = me.ui.info_avatar.clone();
                    me.load_image(&pic, a);
                }
                me.ui.info_desc.set_label(&w.description);
                me.ui.info_desc.set_visible(!w.description.is_empty());
                me.ui.info_more.set_visible(
                    w.description.lines().count() > 3 || w.description.chars().count() > 300,
                );
                me.ui.info_box.set_visible(true);
            }
            if !w.related.is_empty() {
                let head = gtk::Label::new(Some("İlgili videolar"));
                head.add_css_class("yt-side-head");
                head.set_xalign(0.0);
                head.set_margin_top(8);
                me.ui.side_box.append(&head);
            }
            for i in &w.related {
                let stats = stats_text(i.views.as_deref(), i.published.as_deref());
                me.side_card(
                    &i.id,
                    &i.title,
                    i.channel.as_deref().unwrap_or(""),
                    &stats,
                    i.thumb.as_deref(),
                    i.badge.as_deref(),
                );
            }
            log_line(json!({"event": "watch-next", "related": w.related.len(), "filled": fill, "public": public, "chapters": w.chapters.len()}));
        });
    }

    /// Sağ sütun kartı (YouTube'un 168×94 yan kartı): küçük resim (rozetiyle), başlık, kanal,
    /// "görüntülenme • zaman"; yanıtta olmayan satır yok.
    fn side_card(
        self: &P,
        video_id: &str,
        title: &str,
        sub: &str,
        stats: &str,
        thumb: Option<&str>,
        badge: Option<&str>,
    ) {
        let b = gtk::Button::new();
        b.add_css_class("flat");
        b.add_css_class("yt-card");
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        // The size is the sizer's: a 9:16 Short would make the picture as tall as its image.
        let sizer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        // youtube.com: 62.5 % of the sidebar (web_watch_compact_thumbnail_width_string), 16:9.
        let tw = (self.ui.side_scroll_w.get() * 5 / 8).max(168);
        sizer.set_size_request(tw, tw * 9 / 16);
        sizer.add_css_class("yt-side-sizer");
        let pic = gtk::Picture::new();
        pic.set_content_fit(gtk::ContentFit::Cover);
        pic.set_overflow(gtk::Overflow::Hidden);
        pic.add_css_class("yt-thumb");
        let ov = gtk::Overlay::new();
        ov.set_child(Some(&sizer));
        ov.add_overlay(&pic);
        // The picture draws itself unclipped; its parent cuts the round corners (youtube.com: 12 px).
        ov.set_overflow(gtk::Overflow::Hidden);
        ov.add_css_class("yt-thumb-clip");
        ov.set_valign(gtk::Align::Start);
        if let Some(t) = badge {
            let l = gtk::Label::new(Some(t));
            l.add_css_class("yt-duration");
            l.set_halign(gtk::Align::End);
            l.set_valign(gtk::Align::End);
            l.set_margin_end(4);
            l.set_margin_bottom(4);
            ov.add_overlay(&l);
        }
        let txt = gtk::Box::new(gtk::Orientation::Vertical, 2);
        txt.set_hexpand(true);
        let t = gtk::Label::new(Some(title));
        t.set_xalign(0.0);
        t.set_wrap(true);
        t.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        t.set_lines(2);
        t.set_ellipsize(gtk::pango::EllipsizeMode::End);
        t.set_max_width_chars(1);
        t.add_css_class("yt-title-s");
        txt.append(&t);
        for line in [sub, stats] {
            if line.is_empty() {
                continue;
            }
            let s = gtk::Label::new(Some(line));
            s.set_xalign(0.0);
            s.set_ellipsize(gtk::pango::EllipsizeMode::End);
            s.set_max_width_chars(1);
            s.add_css_class("yt-meta");
            txt.append(&s);
        }
        row.append(&ov);
        row.append(&txt);
        b.set_child(Some(&row));
        let me = self.clone();
        let (id, ttl) = (video_id.to_string(), title.to_string());
        b.connect_clicked(move |_| {
            if let Ok(w) = youtube::parse(&format!("https://youtu.be/{id}")) {
                me.titles.borrow_mut().insert(id.clone(), ttl.clone());
                me.open_web(w, "side");
            }
        });
        self.ui.side_box.append(&b);
        self.side_ids.borrow_mut().push(video_id.to_string());
        match thumb {
            Some(u) => self.load_thumb_url(&pic, u),
            None => self.load_thumb(&pic, video_id),
        }
    }

    /// Video kartları (YouTube düzeni): küçük resim, başlık (2 satır), kanal · tarih, Sıraya ekle.
    /// Küçük resimler yalnız kullanıcının açtığı liste için, çerezsiz ayrı oturumla i.ytimg.com'dan.
    fn render_hits(self: &P, hits: Vec<search::Hit>, _bad: usize, _controlled: bool) {
        self.render_cards(hits, false, true);
    }

    /// Kartsız ızgara: kartlar, küçük resim istekleri ve "Daha fazla göster" kalkar.
    fn cards_reset(&self) {
        self.more_loading.replace(None);
        let grid = &self.ui.search_grid;
        while let Some(c) = grid.first_child() {
            grid.remove(&c);
        }
        self.thumb_gen.set(self.thumb_gen.get() + 1);
        if let Some(s) = self.card_thumbs.borrow().as_ref() {
            s.abort();
        }
        self.card_meta.borrow_mut().clear();
        self.search_hits.borrow_mut().clear();
        self.search_rows.borrow_mut().clear();
        self.yt_more.replace(None);
    }

    /// `append`: sonraki sayfa mevcut kartların arkasına. `enrich`: Data API ayrıntısı
    /// (kişisel YouTube listeleri zaten ayrıntılı gelir; tekrar istenmez).
    ///
    /// Masaüstü YouTube kartı: 16:9 küçük resim (köşesinde süre rozeti), altında kanal resmi,
    /// iki satır başlık, kanal ve "görüntülenme • zaman". Yanıtta olmayan alan gösterilmez.
    /// Kartın genişliği ızgaranın (`grid_fit`), yüksekliği 16:9'dur.
    fn render_cards(self: &P, hits: Vec<search::Hit>, append: bool, enrich: bool) {
        let grid = &self.ui.search_grid;
        if let Some(m) = self.yt_more.take() {
            grid.remove(&m);
        }
        if !append {
            self.cards_reset();
        }
        let start = self.search_hits.borrow().len();
        let mut rows = vec![];
        for (j, h) in hits.iter().enumerate() {
            let i = start + j;
            let b = gtk::Button::new();
            b.add_css_class("flat");
            b.add_css_class("yt-card");
            let v = gtk::Box::new(gtk::Orientation::Vertical, 10);
            let (ov, pic) = self.card_picture();
            let dur = gtk::Label::new(h.badge.as_deref());
            dur.add_css_class("yt-duration");
            if matches!(h.badge.as_deref(), Some("CANLI") | Some("LIVE") | Some("CANLI YAYIN")) {
                dur.add_css_class("yt-live");
            }
            dur.set_halign(gtk::Align::End);
            dur.set_valign(gtk::Align::End);
            dur.set_margin_end(6);
            dur.set_margin_bottom(6);
            dur.set_visible(h.badge.is_some());
            ov.add_overlay(&dur);
            // youtube.com's red bar: how much of it this account has watched (as sent).
            if let Some(pc) = h.progress.filter(|p| *p > 0) {
                let bar = gtk::ProgressBar::new();
                bar.set_fraction(f64::from(pc) / 100.0);
                bar.add_css_class("yt-resume");
                bar.set_valign(gtk::Align::End);
                bar.set_can_target(false);
                ov.add_overlay(&bar);
            }
            let info = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            if let Some(a) = &h.avatar {
                let av = gtk::Image::new();
                av.set_pixel_size(36);
                av.set_overflow(gtk::Overflow::Hidden);
                av.set_valign(gtk::Align::Start);
                av.add_css_class("yt-avatar");
                info.append(&av);
                self.load_thumb_url(&av, a);
            }
            let txt = gtk::Box::new(gtk::Orientation::Vertical, 4);
            txt.set_hexpand(true);
            txt.set_margin_end(28);
            let t = gtk::Label::new(Some(&h.title));
            t.set_xalign(0.0);
            t.set_wrap(true);
            t.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            t.set_lines(2);
            t.set_ellipsize(gtk::pango::EllipsizeMode::End);
            t.set_max_width_chars(1);
            t.add_css_class("yt-title");
            // As on youtube.com today: the channel, then "▷ views" and the age, on one line.
            let line = meta_line(&h.channel, &stats_text(h.views.as_deref(), h.published.as_deref()));
            let stats = gtk::Label::new(Some(&line));
            stats.set_xalign(0.0);
            stats.set_ellipsize(gtk::pango::EllipsizeMode::End);
            stats.set_max_width_chars(1);
            stats.add_css_class("yt-meta");
            stats.set_visible(!line.is_empty());
            txt.append(&t);
            txt.append(&stats);
            info.append(&txt);
            v.append(&ov);
            v.append(&info);
            b.set_child(Some(&v));
            self.card_meta.borrow_mut().push((
                h.video_id.clone(),
                stats.clone(),
                dur.clone(),
                h.channel.clone(),
            ));
            // youtube.com's hover action on the thumbnail: add to the queue (OK opens the card).
            let q = icon_button(ico::QUEUE, 20, "Sıraya ekle");
            q.remove_css_class("flat");
            q.add_css_class("yt-queue");
            q.set_halign(gtk::Align::End);
            q.set_valign(gtk::Align::Start);
            q.set_margin_top(8);
            q.set_margin_end(8);
            // The ⋮ beside the title: the card's menu.
            let more = icon_button(ico::MORE, 20, "Diğer işlemler");
            more.add_css_class("yt-more");
            more.set_halign(gtk::Align::End);
            more.set_valign(gtk::Align::Start);
            more.set_margin_top(self.card_h.get() + 10);
            let card = gtk::Overlay::new();
            card.set_child(Some(&b));
            card.add_overlay(&q);
            card.add_overlay(&more);
            // A playlist card (a Mix, a chart): it opens the list; the queue and the video menu
            // are a video's. Its thumbnail stands on a stack, as youtube.com draws it.
            if h.playlist {
                q.set_visible(false);
                more.set_visible(false);
                ov.add_css_class("yt-stack");
            }
            let p = self.clone();
            b.connect_clicked(move |_| p.search_hit_action(i, true));
            let p = self.clone();
            q.connect_clicked(move |_| p.search_hit_action(i, false));
            let p = self.clone();
            let vid = h.video_id.clone();
            more.connect_clicked(move |m| p.card_menu(m, i, &vid));
            grid.insert(&card, -1);
            match &h.thumb {
                Some(u) => self.load_thumb_url(&pic, u),
                None if !h.playlist => self.load_thumb(&pic, &h.video_id),
                None => {}
            }
            rows.push((b, q));
        }
        self.search_hits.borrow_mut().extend(hits);
        self.search_rows.borrow_mut().extend(rows);
        grid.set_visible(!self.search_hits.borrow().is_empty());
        self.ui.content_stack.set_visible_child_name("grid");
        if enrich {
            self.enrich_cards();
        }
        // The remote keeps a place: on the first new card after a page pressed for, on the
        // first card when the page's own focus went with the cards it replaced.
        // Lost: nowhere, or on a widget no longer on screen (the button the page came for).
        let lost = gtk::prelude::GtkWindowExt::focus(&self.ui.window).is_none_or(|f| !f.is_mapped());
        let tv = std::env::var_os("YUTUBE_TV").is_some();
        let pressed = self.more_focus.replace(false);
        let target = if append && (pressed || (lost && tv)) {
            grid.child_at_index(start as i32)
        } else if !append && lost && tv {
            grid.child_at_index(0)
        } else {
            None
        };
        if let Some(c) = target {
            // Once the new cards have a place: focused before, the viewport scrolls nowhere.
            let w: gtk::Widget = match c.child().as_ref().and_then(card_button) {
                Some(b) => b.upcast(),
                None => c.upcast(),
            };
            glib::idle_add_local_once(move || {
                w.grab_focus();
                    });
        }
    }

    /// The card's ⋮ menu: what can be done with it here (queue, copy its link).
    fn card_menu(self: &P, at: &gtk::Button, idx: usize, video_id: &str) {
        let pop = gtk::Popover::new();
        pop.add_css_class("yt-menu");
        back_closes(&pop);
        pop.set_has_arrow(false);
        pop.set_halign(gtk::Align::End);
        let bx = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let entry = |path: &'static str, text: &str| {
            let b = gtk::Button::new();
            b.add_css_class("flat");
            b.add_css_class("yt-menu-item");
            let r = gtk::Box::new(gtk::Orientation::Horizontal, 16);
            r.append(&icon(path, 24));
            let l = gtk::Label::new(Some(text));
            l.set_xalign(0.0);
            r.append(&l);
            b.set_child(Some(&r));
            bx.append(&b);
            b
        };
        let q = entry(ico::QUEUE, "Sıraya ekle");
        // youtube.com's second entry, with a YouTube session only.
        let wl = (self.yt_signed.get() == Some(true)).then(|| entry(ico::CLOCK, "Daha sonra izle'ye kaydet"));
        let s = entry(ico::SHARE, "Bağlantıyı kopyala");
        pop.set_child(Some(&bx));
        pop.set_parent(at);
        let (p, pp) = (self.clone(), pop.clone());
        q.connect_clicked(move |_| {
            pp.popdown();
            p.search_hit_action(idx, false);
        });
        if let Some(wl) = wl {
            let (p, pp, id) = (self.clone(), pop.clone(), video_id.to_string());
            wl.connect_clicked(move |_| {
                pp.popdown();
                p.yt_watch_later(&id);
            });
        }
        let (p, pp, id) = (self.clone(), pop.clone(), video_id.to_string());
        s.connect_clicked(move |b| {
            pp.popdown();
            b.clipboard().set_text(&format!("https://youtu.be/{id}"));
            p.search_set_status("Bağlantı panoya kopyalandı", false);
        });
        // The menu is made for this press and goes when it closes.
        pop.connect_closed(|pop| {
            let pop = pop.clone();
            glib::idle_add_local_once(move || pop.unparent());
        });
        pop.popup();
        q.grab_focus();
    }

    /// A card's 16:9 picture, as tall as the grid's cards are now.
    /// The picture lies over a sizer: a picture asks for its image's own shape (a Short is
    /// 9:16) and would make every card of the row as tall; the sizer alone gives the size.
    fn card_picture(&self) -> (gtk::Overlay, gtk::Picture) {
        let sizer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        sizer.set_size_request(-1, self.card_h.get());
        sizer.set_hexpand(true);
        sizer.add_css_class("yt-sizer");
        let pic = gtk::Picture::new();
        pic.set_content_fit(gtk::ContentFit::Cover);
        pic.set_overflow(gtk::Overflow::Hidden);
        pic.add_css_class("yt-thumb");
        let ov = gtk::Overlay::new();
        ov.set_child(Some(&sizer));
        ov.add_overlay(&pic);
        (ov, pic)
    }

    /// The grid follows its own width (logical pixels, so the output's scale is in it): as
    /// many columns as cards of at least 300 fit, as on youtube.com, at most six; every
    /// thumbnail 16:9 of the column. Only a change of width touches the cards, and the cards
    /// on screen are resized, not made again.
    /// Up and Down in the grid, a row at a time: GTK's own line movement (FlowBox
    /// move-cursor) spun the main loop forever on a list page (caught on the Plus, the
    /// stack in g_sequence_iter_next under the key binding), and the process died.
    fn grid_step(&self, down: bool) -> glib::Propagation {
        let grid = &self.ui.search_grid;
        let Some(f) = gtk::prelude::GtkWindowExt::focus(&self.ui.window) else {
            return glib::Propagation::Proceed;
        };
        let child = match f.clone().downcast::<gtk::FlowBoxChild>() {
            Ok(c) => Some(c),
            Err(f) => f
                .ancestor(gtk::FlowBoxChild::static_type())
                .and_then(|w| w.downcast::<gtk::FlowBoxChild>().ok()),
        };
        let Some(child) = child.filter(|c| c.parent().as_ref() == Some(grid.upcast_ref())) else {
            return glib::Propagation::Proceed;
        };
        let cols = grid.max_children_per_line().max(1) as i32;
        let idx = child.index();
        let target = if down { idx + cols } else { idx - cols };
        if target < 0 {
            // Above the first row: the chips, as on youtube.com; else the search.
            let mut on = None;
            let mut c = self.ui.chip_box.first_child();
            while let Some(w) = c {
                if on.is_none() || w.has_css_class("yt-chip-on") {
                    on = Some(w.clone());
                }
                c = w.next_sibling();
            }
            match on.filter(|_| self.ui.chip_scroll.is_visible()) {
                Some(w) => w.grab_focus(),
                None => self.ui.search_entry.grab_focus(),
            };
            return glib::Propagation::Stop;
        }
        let mut t = grid.child_at_index(target);
        if t.is_none() && down {
            // A last row shorter than this one: its last card.
            let mut last = grid.last_child();
            while let Some(w) = &last {
                if w.is::<gtk::FlowBoxChild>() {
                    break;
                }
                last = w.prev_sibling();
            }
            t = last
                .and_then(|w| w.downcast::<gtk::FlowBoxChild>().ok())
                .filter(|l| l.index() / cols > idx / cols);
        }
        if let Some(t) = t {
            match t.child().as_ref().and_then(card_button) {
                Some(b) => b.grab_focus(),
                None => t.grab_focus(),
            };
        }
        glib::Propagation::Stop
    }

    /// Home and End in the grid: its first or last card (End on the last one asks for the
    /// next page, as scrolling to the end does).
    fn grid_edge(self: &P, end: bool) -> glib::Propagation {
        let grid = &self.ui.search_grid;
        let mut c = if end { grid.last_child() } else { grid.first_child() };
        while let Some(w) = &c {
            if let Some(fc) = w.downcast_ref::<gtk::FlowBoxChild>() {
                let focusable = fc.child().as_ref().and_then(card_button).map(|b| b.upcast::<gtk::Widget>());
                let at = focusable.unwrap_or_else(|| fc.clone().upcast());
                if at.grab_focus() {
                    break;
                }
            }
            c = if end { w.prev_sibling() } else { w.next_sibling() };
        }
        if end && self.yt_more.borrow().is_some() {
            self.more_focus.set(true);
            self.yt_more();
        }
        glib::Propagation::Stop
    }

    /// youtube.com's own rich-grid sizing (its desktop code, `_.Qb` with STANDARD sizing and
    /// the server's flags as of 2026-12: min item 310, max item 700, dynamic offset anchored
    /// at 1200 with 20 px per 100 px, never below -40): the gutter is 16 (8 under 600), the
    /// columns floor((W + gutter) / (310 + offset + gutter)), 1 to 6, at least 2 from 600 up.
    fn grid_fit(&self, width: i32) {
        let w = width - 48;
        if w <= 0 {
            return;
        }
        let gap = if w >= 600 { 16 } else { 8 };
        let offset = ((w as f64 - 1200.0) / 100.0 * 20.0).max(-40.0);
        let mut cols = (((w + gap) as f64 / (310.0 + offset + gap as f64)).floor() as i32).clamp(1, 6);
        if w >= 600 {
            cols = cols.max(2);
        }
        let content = w.min((700 + gap) * cols - gap);
        let card_w = ((content - gap * (cols - 1)) / cols).min(700);
        let grid = &self.ui.search_grid;
        if grid.column_spacing() != gap as u32 {
            grid.set_column_spacing(gap as u32);
        }
        let h = card_w * 9 / 16;
        if grid.max_children_per_line() != cols as u32 {
            grid.set_min_children_per_line(cols as u32);
            grid.set_max_children_per_line(cols as u32);
        }
        if h == self.card_h.get() {
            return;
        }
        self.card_h.set(h);
        let mut c = grid.first_child();
        while let Some(child) = c {
            if let Some(t) = find_class(&child, "yt-sizer") {
                t.set_size_request(-1, h);
            }
            if let Some(m) = find_class(&child, "yt-more") {
                m.set_margin_top(h + 10);
            }
            c = child.next_sibling();
        }
    }

    fn load_thumb(self: &P, pic: &gtk::Picture, vid: &str) {
        if !vid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return;
        }
        self.load_thumb_url(pic, &format!("https://i.ytimg.com/vi/{vid}/mqdefault.jpg"));
    }

    /// A card's picture from YouTube's own image hosts only (i.ytimg.com for thumbnails, the
    /// channel picture hosts for avatars), in the cookie-less card session: aborted with the
    /// page, and an answer for an earlier page is dropped.
    fn load_thumb_url(self: &P, pic: &impl IsA<gtk::Widget>, url: &str) {
        if !(yt_lists::ytimg_ok(url) || account::avatar_ok(url)) {
            return;
        }
        let gen = self.thumb_gen.get();
        let s = self
            .card_thumbs
            .borrow_mut()
            .get_or_insert_with(|| {
                // A page asks for dozens of thumbnails at once: libsoup's default of two
                // connections to a host fetched them two at a time. Six, as browsers.
                glib::Object::builder::<webkit::soup::Session>()
                    .property("max-conns", 24i32)
                    .property("max-conns-per-host", 6i32)
                    .property("timeout", 10u32)
                    .property("user-agent", "YuTube/0.9")
                    .build()
            })
            .clone();
        let Ok(msg) = webkit::soup::Message::new("GET", url) else {
            return;
        };
        let pic = pic.upcast_ref::<gtk::Widget>().downgrade();
        let me = self.clone();
        glib::spawn_future_local(async move {
            let r = s.send_and_read_future(&msg, glib::Priority::LOW).await;
            if me.thumb_gen.get() != gen {
                return;
            }
            let status = glib::translate::IntoGlib::into_glib(msg.status()) as u32;
            let (Ok(b), 200, Some(pic)) = (r, status, pic.upgrade()) else {
                me.thumb_fail.set(me.thumb_fail.get() + 1);
                return;
            };
            match gdk::Texture::from_bytes(&b) {
                Ok(t) => {
                    set_texture(&pic, &t);
                    me.thumb_ok.set(me.thumb_ok.get() + 1);
                }
                Err(_) => me.thumb_fail.set(me.thumb_fail.get() + 1),
            }
        });
    }

    /// Kanal / oynatma listesi kartı: yanıt küçük resim verdiyse o (rozetiyle), yoksa baş harf.
    fn text_card(
        self: &P,
        title: &str,
        subtitle: &str,
        thumb: Option<&str>,
        badge: Option<&str>,
    ) -> (gtk::Box, gtk::Button) {
        let card = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let b = gtk::Button::new();
        b.add_css_class("flat");
        b.add_css_class("yt-card");
        let v = gtk::Box::new(gtk::Orientation::Vertical, 10);
        match thumb {
            Some(u) => {
                let (ov, pic) = self.card_picture();
                if let Some(t) = badge {
                    let l = gtk::Label::new(Some(t));
                    l.add_css_class("yt-duration");
                    l.set_halign(gtk::Align::End);
                    l.set_valign(gtk::Align::End);
                    l.set_margin_end(6);
                    l.set_margin_bottom(6);
                    ov.add_overlay(&l);
                }
                v.append(&ov);
                self.load_thumb_url(&pic, u);
            }
            None => {
                let ph = gtk::Label::new(Some(
                    &title
                        .chars()
                        .find(|c| c.is_alphanumeric())
                        .map(|c| c.to_uppercase().to_string())
                        .unwrap_or_else(|| "▶".into()),
                ));
                ph.set_size_request(-1, self.card_h.get());
                ph.add_css_class("yt-thumb");
                ph.add_css_class("yt-sizer");
                ph.add_css_class("title-1");
                v.append(&ph);
            }
        }
        let t = gtk::Label::new(Some(title));
        t.set_xalign(0.0);
        t.set_wrap(true);
        t.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        t.set_lines(2);
        t.set_ellipsize(gtk::pango::EllipsizeMode::End);
        t.set_max_width_chars(1);
        t.add_css_class("yt-title");
        let s = gtk::Label::new(Some(subtitle));
        s.set_xalign(0.0);
        s.set_ellipsize(gtk::pango::EllipsizeMode::End);
        s.set_max_width_chars(1);
        s.add_css_class("yt-meta");
        v.append(&t);
        v.append(&s);
        b.set_child(Some(&v));
        card.append(&b);
        (card, b)
    }

    fn grid_clear(&self, title: &str) {
        self.cards_reset();
        self.ui.chip_scroll.set_visible(false);
        self.ui.grid_title.set_label(title);
        self.ui.content_stack.set_visible_child_name("grid");
    }

    /// Sağ üst "Oturum aç": YouTube oturumu (YuTube'un kendi oturumunda Google'ın giriş sayfası).
    /// Hesaba ait sayfaların tek otoritesi bu oturumdur.
    fn signin_all(self: &P) {
        if self.yt_signed.get() != Some(true) {
            self.yt_web_signin();
        }
    }

    /// Data API'nin kişisel işlevleri (abonelik, liste, beğeni, yorum…) yalnız YouTube oturumu
    /// açıkken ve Google bağlantısı aynı kanala aitken. Oturum kapalıyken eski Google
    /// bağlantısına geri dönülmez: kişisel içeriğin otoritesi YouTube oturumudur.
    fn oauth_personal_ok(&self) -> bool {
        if self.yt_signed.get() != Some(true) {
            return false;
        }
        let w = self.web_handle.borrow();
        let o = self.oauth_handle.borrow();
        matches!((&*w, &*o), (Some(a), Some(b)) if a == b)
    }

    fn oauth_refused(&self, what: &str) {
        log_line(json!({"event": "acct-personal-refused", "what": what}));
        self.acct_set_status(
            "Hesap işlemleri YouTube oturumuyla yapılır: Google bağlantısı bu oturumun kanalıyla eşleşmiyor ya da henüz doğrulanmadı.",
            true,
        );
    }

    /// Hesap durumu değişti: Data API'nin kişisel verisi yalnız aynı hesapsa kalır.
    /// Bağlantı değiştiyse önceki bağlantının her Data API isteği (bekleyen yenileme, yolda
    /// yanıt, zincirleme sayfa) burada biter: nesil artar, yanıtlar teslimde düşer.
    fn acct_rebind(self: &P) {
        if self.acct.borrow().phase != AcctPhase::Connected {
            return;
        }
        let bound = if self.oauth_personal_ok() {
            self.web_handle.borrow().clone()
        } else {
            None
        };
        if *self.oauth_bound.borrow() == bound {
            return;
        }
        self.oauth_bound.replace(bound.clone());
        {
            let mut a = self.acct.borrow_mut();
            a.gen += 1;
            a.refreshing = false;
            a.pending.clear();
            if let Some(c) = a.cancel.take() {
                c.cancel();
            }
        }
        self.channel_gen.set(self.channel_gen.get() + 1);
        log_line(json!({"event": "acct-rebind", "personal": bound.is_some()}));
        if bound.is_some() {
            self.acct_load_subs(false);
        } else {
            // Kanal eşleşmesi için kimlik yolda kaldıysa yeniden sorulur.
            if self.oauth_handle.borrow().is_none() {
                self.acct_me();
            }
            {
                let mut v = self.vinfo.borrow_mut();
                v.rating = None;
                v.sub_id = None;
                v.lists.clear();
                v.lists_loaded = false;
            }
            self.vinfo_render();
            {
                let mut a = self.acct.borrow_mut();
                a.subs.clear();
                a.next_page = None;
            }
            self.render_subs();
            while let Some(r) = self.ui.lists_list.first_child() {
                self.ui.lists_list.remove(&r);
            }
            self.ui.lists_list.set_visible(false);
            self.acct_refresh_ui();
        }
    }

    /// The side menu as YouTube's icon column (each icon with its word under it, no section
    /// headings or subscriptions) or at full width. The same rows are turned; none is made.
    fn nav_set_compact(&self, compact: bool) {
        self.nav_compact.set(compact);
        let nav = &self.ui.nav;
        if compact {
            nav.add_css_class("yt-nav-compact");
        } else {
            nav.remove_css_class("yt-nav-compact");
        }
        let mut i = 0;
        while let Some(r) = nav.row_at_index(i) {
            let key = r.widget_name();
            // youtube.com's icon column: Ana Sayfa, Abonelikler, Siz. The rest is in the
            // full guide (the menu button).
            r.set_visible(!compact || matches!(key.as_str(), "home" | "subs" | "lists"));
            // The subscriptions under "Abonelikler" are rows too; only their own layout.
            if key.starts_with("sub:") || key == "subs-more" || key.starts_with("exp:") {
                i += 1;
                continue;
            }
            if let Some(item) = r.child().and_then(|c| c.downcast::<gtk::Box>().ok()) {
                item.set_orientation(if compact {
                    gtk::Orientation::Vertical
                } else {
                    gtk::Orientation::Horizontal
                });
                item.set_spacing(if compact { 6 } else { 24 });
                if key == "lists" {
                    if let (Some(pl), Some(you)) = (
                        item.first_child(),
                        item.first_child().and_then(|w| w.next_sibling()),
                    ) {
                        pl.set_visible(!compact);
                        you.set_visible(compact);
                    }
                }
                if let Some(l) = item
                    .last_child()
                    .and_then(|l| l.downcast::<gtk::Label>().ok())
                {
                    if key == "lists" {
                        l.set_label(if compact { "Siz" } else { "Oynatma listeleri" });
                    }
                    l.set_xalign(if compact { 0.5 } else { 0.0 });
                    l.set_justify(if compact {
                        gtk::Justification::Center
                    } else {
                        gtk::Justification::Left
                    });
                    l.set_wrap(false);
                    l.set_max_width_chars(if compact { 10 } else { -1 });
                }
            }
            if let Some(h) = r.header() {
                h.set_visible(!compact);
            }
            i += 1;
        }
        self.ui.nav_subs_head.set_visible(false);
        self.ui.nav_subs.set_visible(false);
        // A size of its own: the grid beside it would squeeze it to its labels' ellipsis.
        self.ui
            .nav_scroll
            .set_size_request(if compact { 72 } else { 240 }, -1);
        log_line(json!({"event": "nav-layout", "compact": compact}));
    }

    /// Sol menü.
    fn nav_row(&self, key: &str) -> Option<gtk::ListBoxRow> {
        let mut i = 0;
        while let Some(r) = self.ui.nav.row_at_index(i) {
            if r.widget_name() == key {
                return Some(r);
            }
            i += 1;
        }
        None
    }

    /// The menu entries the account's own YouTube lists fill.
    fn yt_page(key: &str) -> Option<(yt_lists::Feed, &'static str)> {
        Some(match key {
            "home" => (yt_lists::Feed::Home, "Ana sayfa"),
            "subs" => (yt_lists::Feed::Subscriptions, "Abonelikler"),
            "history" => (yt_lists::Feed::History, "Geçmiş"),
            "lists" => (yt_lists::Feed::Library, "Oynatma listeleri"),
            "watch_later" => (yt_lists::Feed::WatchLater, "Daha sonra izle"),
            "liked" => (yt_lists::Feed::Liked, "Beğenilen videolar"),
            _ => return None,
        })
    }

    /// Nothing of the YouTube account stays on screen: its cards, their
    /// thumbnails, its playlists and the requests for more.
    fn yt_clear_personal(self: &P) {
        self.feed_gen.set(self.feed_gen.get() + 1);
        self.yt_cursor.replace(None);
        if Self::yt_page(&self.nav_mode.borrow()).is_some()
            || matches!(self.nav_mode.borrow().as_str(), "playlist")
        {
            self.cards_reset();
        }
        while let Some(r) = self.ui.lists_list.first_child() {
            self.ui.lists_list.remove(&r);
        }
        self.ui.lists_list.set_visible(false);
    }

    fn yt_show(self: &P, key: &str) {
        let Some((feed, title)) = Self::yt_page(key) else {
            return;
        };
        *self.nav_mode.borrow_mut() = key.to_string();
        self.grid_clear(title);
        if key == "home" {
            // youtube.com's home page has no heading: the chips are its top.
            self.ui.grid_title.set_label("");
        }
        let gen = self.feed_gen.get() + 1;
        self.feed_gen.set(gen);
        self.yt_cursor.replace(None);
        self.search_set_status(&format!("{title} yükleniyor…"), false);
        let net = self.yt_web_session();
        let me = self.clone();
        glib::spawn_future_local(async move {
            let r = me.yt_lists.page(&net, feed, None).await;
            if me.feed_gen.get() == gen {
                me.yt_render(gen, Some(feed), None, false, r);
            }
        });
    }

    /// The side menu as youtube.com lists it for this session: its subscriptions and its
    /// "Keşfet" pages. Signed out, the menu it shows to anyone (no account sent).
    fn yt_load_guide(self: &P) {
        let public = match self.yt_signed.get() {
            Some(true) => false,
            Some(false) => true,
            None => return,
        };
        let net = self.yt_web_session();
        let (me, lists_gen) = (self.clone(), self.yt_lists.generation());
        glib::spawn_future_local(async move {
            let r = me.yt_lists.guide(&net, public).await;
            log_line(json!({"event": "yt-guide", "public": public,
                "subs": r.as_ref().map(|s| s.0.len()).ok(), "explore": r.as_ref().map(|s| s.1.len()).ok()}));
            if let Ok((subs, explore)) = r {
                if lists_gen == me.yt_lists.generation() && me.yt_signed.get() == Some(!public) {
                    me.yt_guide.replace(subs);
                    me.yt_explore.replace(explore);
                    me.render_nav_subs();
                }
            }
        });
    }

    /// A channel from the side menu: its videos, as its "Videolar" tab on youtube.com; a
    /// "Keşfet" page (`videos` false) as its own home.
    fn yt_open_channel(self: &P, id: &str, title: &str, videos: bool) {
        self.grid_clear(title);
        *self.nav_mode.borrow_mut() = "channel".into();
        let gen = self.feed_gen.get() + 1;
        self.feed_gen.set(gen);
        self.yt_cursor.replace(None);
        self.yt_channel.replace(Some(id.to_string()));
        self.search_set_status(&format!("{title} yükleniyor…"), false);
        let net = self.yt_web_session();
        let public = self.yt_signed.get() != Some(true);
        let (me, id) = (self.clone(), id.to_string());
        glib::spawn_future_local(async move {
            let r = me.yt_lists.channel(&net, &id, None, videos, public).await;
            if me.feed_gen.get() == gen {
                me.yt_render(gen, None, None, false, r);
            }
        });
    }

    fn yt_open_playlist(self: &P, id: &str, title: &str) {
        self.ui.chip_scroll.set_visible(false);
        let gen = self.feed_gen.get() + 1;
        self.feed_gen.set(gen);
        self.yt_cursor.replace(None);
        self.cards_reset();
        self.search_set_status(&format!("Liste açılıyor: {title}…"), false);
        let net = self.yt_web_session();
        let (me, id) = (self.clone(), id.to_string());
        glib::spawn_future_local(async move {
            let r = me.yt_lists.playlist(&net, &id, None, me.yt_signed.get() != Some(true)).await;
            if me.feed_gen.get() == gen {
                me.yt_render(gen, None, Some(id), false, r);
            }
        });
    }

    /// Next page of the list on screen, on the viewer's request.
    fn yt_more(self: &P) {
        let Some((gen, lists_gen, feed, playlist, token)) =
            self.yt_cursor.borrow().as_ref().map(|c| {
                (
                    c.gen,
                    c.lists_gen,
                    c.feed,
                    c.playlist.clone(),
                    c.token.clone(),
                )
            })
        else {
            return;
        };
        // Another page, or another account, since: the continuation is not theirs.
        if gen != self.feed_gen.get() || lists_gen != self.yt_lists.generation() {
            self.yt_cursor.replace(None);
            return;
        }
        // The card is the request: while it is out there is none to press again.
        let Some(m) = self.yt_more.take() else {
            return;
        };
        // Pressed with the remote: the first new card takes the focus when it comes.
        let focused = m.parent().is_some_and(|c| c.has_focus()) || m.focus_child().is_some();
        self.more_focus.set(focused || self.more_focus.get());
        // The button stays where it is, saying so, until the page is here: removed now, the
        // remote's focus would have nowhere to be and the view would jump to the top.
        if let Some(b) = find_class(m.upcast_ref(), "yt-more-page").and_then(|w| w.downcast::<gtk::Button>().ok()) {
            b.set_label("Yükleniyor…");
        }
        self.more_loading.replace(Some(m.upcast()));
        self.search_set_status("Sonraki sayfa yükleniyor…", false);
        let net = self.yt_web_session();
        let me = self.clone();
        glib::spawn_future_local(async move {
            let r = match (&feed, &playlist) {
                (Some(f), _) => me.yt_lists.page(&net, *f, Some(&token)).await,
                (None, Some(id)) => me.yt_lists.playlist(&net, id, Some(&token), me.yt_signed.get() != Some(true)).await,
                (None, None) if me.yt_channel.borrow().is_some() => {
                    let id = me.yt_channel.borrow().clone().unwrap_or_default();
                    let public = me.yt_signed.get() != Some(true);
                    me.yt_lists.channel(&net, &id, Some(&token), true, public).await
                }
                (None, None) => match me.yt_query.borrow().clone() {
                    Some((q, live)) => me.yt_lists.search(&net, &q, live, Some(&token)).await,
                    None => return,
                },

            };
            if me.feed_gen.get() == gen {
                me.yt_render(gen, feed, playlist, true, r);
            }
        });
    }

    fn yt_render(
        self: &P,
        gen: u64,
        feed: Option<yt_lists::Feed>,
        playlist: Option<String>,
        append: bool,
        r: Result<yt_lists::Page, yt_lists::ListError>,
    ) {
        if let Some(w) = self.more_loading.take() {
            if w.parent().is_some() {
                self.ui.search_grid.remove(&w);
            }
        }
        // Only the list's key is logged: titles and ids are the account's.
        let key = feed
            .map(|f| f.name())
            .unwrap_or(if playlist.is_some() { "playlist" } else { "search" });
        let page = match r {
            Ok(p) => p,
            Err(yt_lists::ListError::Cancelled) => return,
            Err(e) => {
                log_line(json!({"event": "yt-page", "list": key, "result": format!("{e:?}")}));
                let transient = matches!(
                    e,
                    yt_lists::ListError::Network
                        | yt_lists::ListError::Http(_)
                        | yt_lists::ListError::Malformed
                );
                if append && transient && self.yt_cursor.borrow().is_some() {
                    // The same continuation can be asked for again.
                    self.yt_more_card();
                    self.search_set_status("⚠ Sonraki sayfa alınamadı: yeniden deneyin.", true);
                    return;
                }
                self.yt_cursor.replace(None);
                if matches!(
                    e,
                    yt_lists::ListError::SignedOut | yt_lists::ListError::AccountChanged
                ) {
                    self.yt_session_lost(&e);
                }
                self.search_set_status(
                    match e {
                        yt_lists::ListError::SignedOut => {
                            "YouTube oturumu kapalı: sağ üstten “Oturum aç”."
                        }
                        yt_lists::ListError::AccountChanged => {
                            "YouTube hesabı değişti: önceki hesabın listesi gösterilmez. Sayfayı yeniden açın."
                        }
                        yt_lists::ListError::Unverified => {
                            "YouTube yanıtı hangi hesaba ait olduğunu söylemedi: liste gösterilmedi."
                        }
                        _ => "⚠ Liste alınamadı.",
                    },
                    true,
                );
                return;
            }
        };
        let next = page.next.clone();
        let mut lists = if append {
            self.yt_cursor
                .borrow_mut()
                .take()
                .map(|c| c.lists)
                .unwrap_or_default()
        } else {
            vec![]
        };
        // The home page's own chips, when its answer has them (a chip's answer may not repeat
        // them: those on screen stay).
        if feed == Some(yt_lists::Feed::Home) && !append && !page.chips.is_empty() {
            self.render_chips(&page.chips);
        }
        let (shown, added) = if feed == Some(yt_lists::Feed::Library) {
            let before = lists.len();
            if !append {
                self.list_meta.borrow_mut().clear();
            }
            for i in page.items.iter().filter(|i| i.playlist) {
                if !lists.iter().any(|l| l.0 == i.id) {
                    lists.push((i.id.clone(), i.title.clone(), None));
                    self.list_meta
                        .borrow_mut()
                        .insert(i.id.clone(), (i.thumb.clone(), i.badge.clone()));
                }
            }
            self.render_list_cards(&lists);
            (lists.len(), lists.len() - before)
        } else {
            // History lists a video each time it was watched and a playlist
            // may hold a video twice: every entry the server sent stays. Only
            // the home and subscription grids repeat cards across pages.
            let keep_all = !matches!(
                feed,
                Some(yt_lists::Feed::Home) | Some(yt_lists::Feed::Subscriptions)
            );
            let hits: Vec<search::Hit> = {
                let on_screen = self.search_hits.borrow();
                page.items
                    .iter()
                    // Inside a playlist only its videos; elsewhere (home, a channel, Müzik) the
                    // playlists youtube.com mixes in are cards too.
                    .filter(|i| playlist.is_none() || !i.playlist)
                    .filter(|i| {
                        keep_all || !append || !on_screen.iter().any(|h| h.video_id == i.id)
                    })
                    .map(|i| search::Hit {
                        video_id: i.id.clone(),
                        title: i.title.clone(),
                        channel: match (&i.channel, &i.section) {
                            (Some(c), Some(s)) => format!("{c} · {s}"),
                            (Some(c), None) => c.clone(),
                            (None, Some(s)) => s.clone(),
                            (None, None) => String::new(),
                        },
                        thumb: i.thumb.clone(),
                        badge: i.badge.clone(),
                        views: i.views.clone(),
                        published: i.published.clone(),
                        avatar: i.avatar.clone(),
                        progress: i.progress,
                        playlist: i.playlist,
                    })
                    .collect()
            };
            let added = hits.len();
            self.render_cards(hits, append, false);
            (self.search_hits.borrow().len(), added)
        };
        log_line(
            json!({"event": "yt-page", "list": key, "append": append, "added": added,
            "shown": shown, "more": next.is_some()}),
        );
        let noun = if feed == Some(yt_lists::Feed::Library) {
            "oynatma listesi"
        } else {
            "video"
        };
        self.search_set_status(&format!("{shown} {noun}"), false);
        if let Some(token) = next {
            self.yt_cursor.replace(Some(YtCursor {
                gen,
                lists_gen: self.yt_lists.generation(),
                feed,
                playlist,
                token,
                lists,
            }));
            self.yt_more_card();
        }
    }

    /// Where the list goes on: loaded by itself when the grid is scrolled near its end (as on
    /// youtube.com), or with OK on this button.
    fn yt_more_card(self: &P) {
        let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
        card.set_valign(gtk::Align::Center);
        let b = gtk::Button::with_label("Daha fazla göster");
        b.add_css_class("yt-card");
        b.add_css_class("yt-more-page");
        b.set_halign(gtk::Align::Center);
        card.append(&b);
        let me = self.clone();
        b.connect_clicked(move |_| me.yt_more());
        self.ui.search_grid.insert(&card, -1);
        self.yt_more.replace(Some(card));
    }

    /// The home page's category chips, as its answer lists them; only chips that open here.
    fn render_chips(self: &P, chips: &[yt_lists::Chip]) {
        let bx = &self.ui.chip_box;
        while let Some(c) = bx.first_child() {
            bx.remove(&c);
        }
        for c in chips {
            let b = gtk::Button::with_label(&c.title);
            b.add_css_class("yt-chip");
            if c.selected {
                b.add_css_class("yt-chip-on");
            }
            let me = self.clone();
            let token = c.token.clone();
            b.connect_clicked(move |b| me.yt_chip(b, token.clone()));
            bx.append(&b);
        }
        self.ui.chip_scroll.set_visible(!chips.is_empty());
        log_line(json!({"event": "yt-chips", "count": chips.len()}));
    }

    /// A chip: the home list again for it (its continuation), the chip bar staying.
    fn yt_chip(self: &P, chip: &gtk::Button, token: Option<String>) {
        let Some(token) = token else {
            // The chip the page opened on: the page itself.
            return self.yt_show("home");
        };
        let mut c = self.ui.chip_box.first_child();
        while let Some(w) = c {
            w.remove_css_class("yt-chip-on");
            c = w.next_sibling();
        }
        chip.add_css_class("yt-chip-on");
        let gen = self.feed_gen.get() + 1;
        self.feed_gen.set(gen);
        self.yt_cursor.replace(None);
        self.cards_reset();
        self.search_set_status("Ana sayfa yükleniyor…", false);
        let net = self.yt_web_session();
        let me = self.clone();
        let feed = yt_lists::Feed::Home;
        glib::spawn_future_local(async move {
            let r = me.yt_lists.page(&net, feed, Some(&token)).await;
            if me.feed_gen.get() == gen {
                me.yt_render(gen, Some(feed), None, false, r);
            }
        });
    }

    /// Whose session it is: the Data API account is compared with it. Until
    /// YouTube names it again, no earlier name stands for it.
    fn yt_fetch_handle(self: &P) {
        self.web_handle.replace(None);
        self.acct_rebind();
        let net = self.yt_web_session();
        let me = self.clone();
        glib::spawn_future_local(async move {
            let h = me.yt_lists.handle(&net).await;
            log_line(
                json!({"event": "yt-web-handle", "known": matches!(h, Ok(Some(_))),
                "result": match &h { Ok(_) => "ok".to_string(), Err(e) => format!("{e:?}") }}),
            );
            match h {
                Ok(h) if me.yt_signed.get() == Some(true) => {
                    // The account's own name and picture at the top right (never logged).
                    if let Some(a) = &h {
                        me.ui.top_acct_label.set_label(&if a.name.is_empty() {
                            a.handle.clone()
                        } else {
                            format!("{}\n{}", a.name, a.handle)
                        });
                        if let Some(u) = &a.photo {
                            let pic = me.ui.top_avatar.clone();
                            me.load_image(&pic, u);
                        }
                        me.ui.top_acct.set_visible(true);
                    }
                    me.web_handle.replace(h.map(|a| a.handle));
                    me.acct_rebind();
                }
                Err(e @ yt_lists::ListError::SignedOut)
                | Err(e @ yt_lists::ListError::AccountChanged) => me.yt_session_lost(&e),
                _ => {}
            }
        });
    }

    /// YouTube answered for nobody, or for another account: nothing of the
    /// earlier account stays (cards, continuation, requests, channel match).
    fn yt_session_lost(self: &P, e: &yt_lists::ListError) {
        self.yt_lists.clear();
        self.yt_clear_personal();
        self.web_handle.replace(None);
        if *e == yt_lists::ListError::SignedOut && !self.yt_lists.signing_out() {
            self.yt_signed.set(Some(false));
            self.ui.top_signin.set_visible(true);
            self.ui.top_avatar.clear();
            self.ui
                .top_acct
                .set_visible(self.acct.borrow().phase == AcctPhase::Connected);
            self.acct_rebind();
        } else if *e == yt_lists::ListError::AccountChanged {
            self.yt_fetch_handle();
        } else {
            self.acct_rebind();
        }
    }

    fn nav_go(self: &P, key: &str) {
        *self.nav_mode.borrow_mut() = key.to_string();
        self.ui.chip_scroll.set_visible(false);
        log_line(json!({"event": "nav", "to": key}));
        if self.ui.stack.visible_child_name().as_deref() != Some("empty") {
            if !self.minimize_web() {
                self.go_home();
            }
        }
        // A list being read for the page left behind does not draw on this one.
        self.feed_gen.set(self.feed_gen.get() + 1);
        self.yt_cursor.replace(None);
        let need_acct = matches!(
            key,
            "home" | "subs" | "lists" | "liked" | "channels" | "history" | "watch_later"
        );
        // The account's pages come only from the app's own YouTube session;
        // without it, the sign-in page (no fallback to a Data API account).
        if need_acct && self.yt_signed.get() != Some(true) {
            self.ui.grid_title.set_label("");
            self.ui.content_stack.set_visible_child_name("welcome");
            return;
        }
        if Self::yt_page(key).is_some() {
            return self.yt_show(key);
        }
        match key {
            "channels" => {
                self.grid_clear("Kanallar");
                if self.oauth_personal_ok() {
                    self.acct_load_subs(false);
                } else {
                    self.oauth_refused("channels");
                }
            }
            "follows" => {
                self.grid_clear("Takip Ettiklerim — yerel liste (YouTube hesabından değil)");
                let hits: Vec<search::Hit> = self
                    .follow_videos
                    .borrow()
                    .iter()
                    .take(100)
                    .map(|v| search::Hit {
                        video_id: v.video_id.clone(),
                        title: v.title.clone(),
                        channel: format!(
                            "{} · {}",
                            v.channel_title,
                            v.published.chars().take(10).collect::<String>()
                        ),
                        ..Default::default()
                    })
                    .collect();
                let n = hits.len();
                self.render_hits(hits, 0, false);
                self.search_set_status(
                    &if n == 0 {
                        "Takip listesi boş ya da yenilenmedi (Yerel videolar ve hesap → Takip Ettiklerim).".to_string()
                    } else {
                        format!("{n} video (yerel takip listesi)")
                    },
                    false,
                );
            }
            _ => {
                self.ui.grid_title.set_label("Yerel videolar ve hesap");
                self.ui.content_stack.set_visible_child_name("tools");
            }
        }
    }

    /// Sol menü: kanal resimleriyle abonelikler (ilk 7; "Daha fazla göster"), youtube.com'daki
    /// gibi "Abonelikler"in hemen altında ve menünün kendi satırları olarak (kumandanın okları
    /// onlara da gider).
    fn render_nav_subs(self: &P) {
        let nav = &self.ui.nav;
        let mut i = 0;
        while let Some(r) = nav.row_at_index(i) {
            let n = r.widget_name();
            if n.starts_with("sub:") || n == "subs-more" || n.starts_with("exp:") {
                nav.remove(&r);
            } else {
                i += 1;
            }
        }
        self.ui.nav_subs_head.set_visible(false);
        // (channel id, name, picture, something new, from the Google link). The Google link's
        // list when it has one; otherwise youtube.com's own side menu for the web session.
        let oauth: Vec<(String, String, String, bool, bool)> = self
            .acct
            .borrow()
            .subs
            .iter()
            .map(|s| (s.channel_id.clone(), s.title.clone(), s.thumb.clone(), false, true))
            .collect();
        let subs = if oauth.is_empty() {
            self.yt_guide
                .borrow()
                .iter()
                .map(|g| (g.id.clone(), g.title.clone(), g.thumb.clone().unwrap_or_default(), g.new, false))
                .collect()
        } else {
            oauth
        };
        let Some(at) = self.nav_row("subs").map(|r| r.index() + 1) else {
            return;
        };
        let compact = self.nav_compact.get();
        let all = self.nav_subs_all.get();
        let mut k = 0;
        for (cid, title, thumb, new, via_oauth) in subs.iter().take(if all { usize::MAX } else { 7 }) {
            let item = gtk::Box::new(gtk::Orientation::Horizontal, 24);
            let pic = gtk::Image::new();
            pic.set_pixel_size(24);
            pic.set_overflow(gtk::Overflow::Hidden);
            pic.add_css_class("yt-avatar");
            let t = gtk::Label::new(Some(title));
            t.set_xalign(0.0);
            t.set_hexpand(true);
            t.set_ellipsize(gtk::pango::EllipsizeMode::End);
            item.append(&pic);
            item.append(&t);
            // youtube.com's blue dot: the channel has something new since the last visit.
            if *new {
                let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                dot.add_css_class("yt-new-dot");
                dot.set_size_request(4, 4);
                dot.set_valign(gtk::Align::Center);
                item.append(&dot);
            }
            let row = gtk::ListBoxRow::new();
            row.set_child(Some(&item));
            row.set_widget_name(&format!("sub:{}:{}", if *via_oauth { "g" } else { "w" }, cid));
            row.set_tooltip_text(Some(title));
            row.set_visible(!compact);
            nav.insert(&row, at + k);
            k += 1;
            if !thumb.is_empty() {
                self.load_image(&pic, thumb);
            }
        }
        if subs.len() > 7 {
            let l = gtk::Label::new(Some(if all { "Daha az göster" } else { "Daha fazla göster" }));
            l.set_xalign(0.0);
            l.set_margin_start(48);
            let row = gtk::ListBoxRow::new();
            row.set_child(Some(&l));
            row.set_widget_name("subs-more");
            row.set_visible(!compact);
            nav.insert(&row, at + k);
        }
        // youtube.com's "Keşfet": its destination pages, before this app's own section.
        let Some(at) = self.nav_row("channels").map(|r| r.index()) else {
            return;
        };
        for (k, e) in self.yt_explore.borrow().iter().enumerate() {
            let item = gtk::Box::new(gtk::Orientation::Horizontal, 24);
            let path = match e.icon.as_str() {
                "MUSIC_CAIRO" => ico::MUSIC,
                "LIVE_CAIRO" => ico::LIVE,
                "GAMING_LOGO_CAIRO" => ico::GAMING,
                _ => ico::CHANNELS,
            };
            item.append(&icon(path, 24));
            let t = gtk::Label::new(Some(&e.title));
            t.set_xalign(0.0);
            t.set_ellipsize(gtk::pango::EllipsizeMode::End);
            item.append(&t);
            let row = gtk::ListBoxRow::new();
            row.set_child(Some(&item));
            row.set_widget_name(&format!("exp:{}", e.id));
            row.set_tooltip_text(Some(&e.title));
            row.set_visible(!compact);
            nav.insert(&row, at + k as i32);
        }
    }

    /// A row of the side menu's subscriptions (or its "Daha fazla göster").
    fn nav_open_sub(self: &P, name: &str) {
        if name == "subs-more" {
            self.nav_subs_all.set(!self.nav_subs_all.get());
            return self.render_nav_subs();
        }
        if let Some(id) = name.strip_prefix("exp:") {
            let title = self.nav_row(name).and_then(|r| r.tooltip_text()).map(|t| t.to_string()).unwrap_or_default();
            if !self.minimize_web() && self.ui.stack.visible_child_name().as_deref() != Some("empty") {
                self.go_home();
            }
            return self.yt_open_channel(id, &title, false);
        }
        let Some((via, cid)) = name.strip_prefix("sub:").and_then(|r| r.split_once(':')) else {
            return;
        };
        let title = self
            .nav_row(name)
            .and_then(|r| r.tooltip_text())
            .map(|t| t.to_string())
            .unwrap_or_default();
        if !self.minimize_web() && self.ui.stack.visible_child_name().as_deref() != Some("empty") {
            self.go_home();
        }
        if via == "g" {
            self.grid_clear(&title);
            *self.nav_mode.borrow_mut() = "channel".into();
            self.acct_open_channel(cid, &title);
        } else {
            self.yt_open_channel(cid, &title, true);
        }
    }

    /// Kanal resmi / hesap resmi (yalnız YouTube resim alanları; çerezsiz oturum).
    fn load_image(self: &P, pic: &impl IsA<gtk::Widget>, url: &str) {
        if !account::avatar_ok(url) {
            return;
        }
        let s = self
            .thumb_session
            .borrow_mut()
            .get_or_insert_with(|| {
                // Shared with load_thumb_url: six connections a host, as browsers.
                glib::Object::builder::<webkit::soup::Session>()
                    .property("max-conns", 24i32)
                    .property("max-conns-per-host", 6i32)
                    .property("timeout", 10u32)
                    .property("user-agent", "YuTube/0.9")
                    .build()
            })
            .clone();
        let Ok(msg) = webkit::soup::Message::new("GET", url) else {
            return;
        };
        let pic = pic.upcast_ref::<gtk::Widget>().downgrade();
        glib::spawn_future_local(async move {
            let r = s.send_and_read_future(&msg, glib::Priority::LOW).await;
            let status = glib::translate::IntoGlib::into_glib(msg.status()) as u32;
            if let (Ok(b), 200, Some(pic)) = (r, status, pic.upgrade()) {
                if let Ok(t) = gdk::Texture::from_bytes(&b) {
                    set_texture(&pic, &t);
                }
            }
        });
    }

    /// Hesap menüsü başlığı: kanal adı ve @adı (channels.list mine, snippet).
    fn acct_me(self: &P) {
        self.acct_call(
            "GET",
            account::me_url(&self.acct_ep),
            None,
            "me",
            |me, st, b| {
                if let Ok((title, handle, _)) = account::parse_me(st, &b) {
                    let h = handle.trim().to_lowercase();
                    me.oauth_handle.replace((!h.is_empty()).then_some(h));
                    // The YouTube session names the account when it is open (the one authority).
                    if me.web_handle.borrow().is_none() {
                        me.ui.top_acct_label.set_label(&if handle.is_empty() {
                            title
                        } else {
                            format!("{title}\n{handle}")
                        });
                    }
                    log_line(json!({"event": "acct-me", "ok": true}));
                    me.acct_rebind();
                }
            },
        );
    }

    /// Kanallar sayfası: abonelik listesi kart olarak.
    fn render_channel_cards(self: &P) {
        if self.nav_mode.borrow().as_str() != "channels" {
            return;
        }
        let grid = &self.ui.search_grid;
        while let Some(c) = grid.first_child() {
            grid.remove(&c);
        }
        let (subs, more) = {
            let a = self.acct.borrow();
            (a.subs.clone(), a.next_page.is_some())
        };
        for s in subs.iter() {
            let (card, b) = self.text_card(&s.title, "Kanal", None, None);
            let me = self.clone();
            let (cid, title) = (s.channel_id.clone(), s.title.clone());
            b.connect_clicked(move |_| {
                me.ui.grid_title.set_label(&title);
                *me.nav_mode.borrow_mut() = "channel".into();
                me.acct_open_channel(&cid, &title)
            });
            grid.insert(&card, -1);
        }
        if more {
            let (card, b) = self.text_card("Daha fazla kanal", "Sonraki sayfa", None, None);
            let me = self.clone();
            b.connect_clicked(move |_| me.acct_load_subs(true));
            grid.insert(&card, -1);
        }
        grid.set_visible(true);
        self.ui.content_stack.set_visible_child_name("grid");
    }

    /// Oynatma listeleri sayfası: kartlar.
    fn render_list_cards(self: &P, rows: &[(String, String, Option<u64>)]) {
        if self.nav_mode.borrow().as_str() != "lists" {
            return;
        }
        self.cards_reset();
        let grid = &self.ui.search_grid;
        for (id, title, count) in rows {
            let sub = match count {
                Some(n) => format!("Oynatma listesi · {n} video"),
                None if id.starts_with("LL") => "Beğenilen videolar".into(),
                None => "Oynatma listesi".into(),
            };
            // The YouTube session's Library entry: its own thumbnail and size badge.
            let (thumb, badge) = self.list_meta.borrow().get(id).cloned().unwrap_or_default();
            let (card, b) = self.text_card(title, &sub, thumb.as_deref(), badge.as_deref());
            let me = self.clone();
            let (id, title) = (id.clone(), title.clone());
            b.connect_clicked(move |_| {
                me.ui.grid_title.set_label(&title);
                *me.nav_mode.borrow_mut() = "playlist".into();
                if me.yt_signed.get() == Some(true) {
                    me.yt_open_playlist(&id, &title)
                } else {
                    me.acct_open_playlist(&id, &title)
                }
            });
            grid.insert(&card, -1);
        }
        grid.set_visible(true);
        self.ui.content_stack.set_visible_child_name("grid");
    }

    /// Sonuç eylemi: İzle → mevcut resmî panel; Sıraya ekle → yalnız bellek (ağ/WebKit yok).
    fn search_hit_action(self: &P, idx: usize, watch: bool) {
        let Some(h) = self.search_hits.borrow().get(idx).cloned() else {
            return;
        };
        if h.playlist {
            if watch {
                log_line(json!({"event": "search-list", "index": idx}));
                self.grid_clear(&h.title);
                *self.nav_mode.borrow_mut() = "playlist".into();
                self.yt_open_playlist(&h.video_id, &h.title);
            }
            return;
        }
        let Ok(w) = youtube::parse(&format!("https://youtu.be/{}", h.video_id)) else {
            return;
        };
        let label = if h.channel.is_empty() {
            h.title.clone()
        } else {
            format!("{} — {}", h.title, h.channel)
        };
        self.titles.borrow_mut().insert(h.video_id.clone(), label);
        if watch {
            log_line(json!({"event": "search-watch", "index": idx, "video_id": h.video_id}));
            self.open_web(w, "search-watch");
        } else {
            let added = {
                let mut q = self.queue.borrow_mut();
                if q.iter().any(|x| x.video_id == w.video_id) || q.len() >= 50 {
                    false
                } else {
                    q.push(w);
                    true
                }
            };
            log_line(
                json!({"event": "search-queue", "index": idx, "video_id": h.video_id, "added": added, "queue": self.queue_ids()}),
            );
            self.search_set_status(
                &if added {
                    format!("Sıraya eklendi: {}", h.title)
                } else {
                    format!("Zaten sırada: {}", h.title)
                },
                false,
            );
            self.refresh_queue();
        }
    }

    fn open_web(self: &P, w: youtube::WatchUrl, via: &str) {
        // Shift+P's way back: the video this one replaces (not when going back itself).
        let cur = self.web.borrow().as_ref().map(|x| x.video_id.clone());
        if let Some(c) = cur.filter(|c| *c != w.video_id && via != "key-prev") {
            let mut b = self.web_back.borrow_mut();
            b.push(c);
            let n = b.len();
            if n > 50 {
                b.drain(..n - 50);
            }
        }
        self.chapters.borrow_mut().clear();
        self.teardown("web-open");
        self.s.borrow_mut().path = PathBuf::new();
        self.ui.picture.set_paintable(gdk::Paintable::NONE);
        self.stop_web("replace");
        *self.auto_last.borrow_mut() = None;
        let no_ref = test_env("YUTUBE_TEST_NO_REFERRER").is_some();
        let native_probe = cfg!(feature = "test-transport")
            && std::env::var_os("YUTUBE_TEST_NATIVE_WATCH").is_some();
        // The real watch player supplies the controls. The IFrame wrapper remains
        // available to the transport tests that exercise its origin and bridge.
        let native_watch = !cfg!(feature = "test-transport") || native_probe;
        let allowed_document = if native_watch {
            format!("https://www.youtube.com/watch?v={}", w.video_id)
        } else {
            format!("{WEB_ORIGIN}/")
        };
        let session = if native_probe {
            webkit::NetworkSession::new_ephemeral()
        } else {
            self.yt_web_session()
        };
        let ucm = webkit::UserContentManager::new();
        match self.tele_filter.borrow().as_ref() {
            _ if test_env("YUTUBE_TEST_NO_TELEMETRY_FILTER").is_some() => {
                log_line(json!({"event": "telemetry-filter-disabled-for-test"}))
            }
            Some(f) => ucm.add_filter(f),
            None => log_line(json!({"event": "telemetry-filter-not-ready"})),
        }
        ucm.register_script_message_handler("yutube", None);
        if native_watch {
            ucm.add_style_sheet(&webkit::UserStyleSheet::new(
                "html,body{overflow:hidden!important;background:transparent!important}
                 body:not([data-yutube-player-path]) > *,[data-yutube-player-path] > :not([data-yutube-player-path],#movie_player){visibility:hidden!important}
                 #cinematics,#cinematics-container{display:none!important}
                 [data-yutube-player-path]{background:transparent!important}
                 #movie_player{visibility:visible!important;position:fixed!important;inset:0!important;width:100vw!important;height:100vh!important;background:transparent!important}
                 #movie_player:not([data-yutube-ready]),#movie_player:not([data-yutube-ready]) *{visibility:hidden!important}
                 #movie_player .ytp-chrome-bottom{width:calc(100% - 24px)!important}
                 #movie_player .html5-video-container,#movie_player video{background:transparent!important}
                 #movie_player video{inset:0!important;width:100%!important;height:100%!important;object-fit:contain!important}
                 #movie_player .ytp-settings-menu{backdrop-filter:none!important;-webkit-backdrop-filter:none!important}",
                webkit::UserContentInjectedFrames::TopFrame,
                webkit::UserStyleLevel::User, &[], &[],
            ));
            ucm.add_script(&webkit::UserScript::new(
                include_str!("native_watch.js"),
                webkit::UserContentInjectedFrames::TopFrame,
                webkit::UserScriptInjectionTime::End, &[], &[],
            ));
        }
        if !native_watch {
            // youtube.com's watch player has none of the embedded player's own extras: the title bar
            // over the video (title, Watch later, Share), the YouTube button and watermark, the
            // "More videos" shelf on pause.
            ucm.add_style_sheet(&webkit::UserStyleSheet::new(
                ".ytp-chrome-top,.ytp-youtube-button,.ytp-watermark,.ytp-pause-overlay,.ytp-impression-link{display:none!important}",
                webkit::UserContentInjectedFrames::AllFrames,
                webkit::UserStyleLevel::User,
                &[],
                &[],
            ));
            // The keys reach the player as on youtube.com only when it has the focus: given to it
            // whenever its frame gets the focus and nothing in it has it.
            ucm.add_script(&webkit::UserScript::new(
                "(function(){if(!/(^|\\.)youtube(-nocookie)?\\.com$/.test(location.hostname))return;function f(){var p=document.getElementById('movie_player')||document.querySelector('.html5-video-player');if(!p)return;var a=document.activeElement;if(a&&a!==document.body&&a!==document.documentElement)return;p.focus({preventScroll:true});}window.addEventListener('focus',f);setInterval(function(){if(document.hasFocus())f();},500);})();",
                webkit::UserContentInjectedFrames::AllFrames,
                webkit::UserScriptInjectionTime::End,
                &[],
                &[],
            ));
        }
        if plane::enabled() {
            // Full screen too: WebKit paints the full-screen element and its ::backdrop black, an
            // opaque page over the plane (Plus, GDK_DEBUG=offload: in full screen only WebKit's
            // 2560x1440 layer was attached, the video's never; the screen black, the video playing).
            // The video is on a plane under the page: the page is transparent around it, and
            // the <video> element's box (CSS px of the player frame, which fills the view) says
            // where the plane goes.
            ucm.add_style_sheet(&webkit::UserStyleSheet::new(
                "html,body,.html5-video-player,.html5-video-container,video,:fullscreen,:-webkit-full-screen,iframe{background:transparent!important}::backdrop{background:transparent!important}",
                webkit::UserContentInjectedFrames::AllFrames,
                webkit::UserStyleLevel::User,
                &[],
                &[],
            ));
            let js = "(function(){if(!/(^|\\.)youtube(-nocookie)?\\.com$/.test(location.hostname))return;var l='';setInterval(function(){var v=document.querySelector('video');var r=v?v.getBoundingClientRect():null;var k=(r&&r.width>0&&r.height>0&&!v.hidden)?[r.left,r.top,r.width,r.height].map(function(x){return Math.round(x*100)/100;}).join(','):'0,0,0,0';if(k!==l){l=k;try{window.webkit.messageHandlers.yutube.postMessage(JSON.stringify({ev:'vrect',r:k}));}catch(e){}}},150);})();";
            if !native_watch {
                ucm.add_script(&webkit::UserScript::new(
                    js,
                    webkit::UserContentInjectedFrames::AllFrames,
                    webkit::UserScriptInjectionTime::End,
                    &[],
                    &[],
                ));
            }
        }
        if vbox_file().is_some() {
            let js = "(function(){if(!/(^|\\.)youtube(-nocookie)?\\.com$/.test(location.hostname))return;var lw=0,lh=0;setInterval(function(){var v=document.querySelector('video');if(!v)return;var r=v.getBoundingClientRect(),d=window.devicePixelRatio||1;var w=Math.round(r.width*d),h=Math.round(r.height*d);if(w!==lw||h!==lh){lw=w;lh=h;try{window.webkit.messageHandlers.yutube.postMessage(JSON.stringify({ev:'vbox',w:w,h:h}));}catch(e){}}},500);})();";
            ucm.add_script(&webkit::UserScript::new(
                js,
                webkit::UserContentInjectedFrames::AllFrames,
                webkit::UserScriptInjectionTime::End,
                &[],
                &[],
            ));
        }
        // Yalnız tanılama kipi: oynatıcı çerçevesindeki <video> öğesinin kare istatistiği (düşen kare
        // ölçümü). Normal üründe eklenmez.
        if diag_enabled() {
            let js = "setInterval(function(){try{var v=document.querySelector('video');if(!v||!v.getVideoPlaybackQuality)return;var q=v.getVideoPlaybackQuality();window.webkit.messageHandlers.yutube.postMessage(JSON.stringify({ev:'vq',vt:v.currentTime,w:v.videoWidth,h:v.videoHeight,total:q.totalVideoFrames,dropped:q.droppedVideoFrames}));}catch(e){}},2000);";
            ucm.add_script(&webkit::UserScript::new(
                js,
                webkit::UserContentInjectedFrames::AllFrames,
                webkit::UserScriptInjectionTime::End,
                &[],
                &[],
            ));
        }
        let me = Rc::downgrade(self);
        ucm.connect_script_message_received(Some("yutube"), move |manager, v| {
            if let Some(me) = me.upgrade() {
                let current = me.web.borrow().as_ref()
                    .and_then(|w| w.view.user_content_manager()).as_ref() == Some(manager);
                if current {
                    me.on_web_message(&v.to_str());
                }
            }
        });
        // Panel başına ayrı WebContext: panel kapanınca bağlam da düşer ve önbelleğe alınmış ya da
        // önceden ısıtılmış WebProcess kalmaz (0.4 ölçümü: paylaşılan bağlamda başka siteye gezinme
        // denemesinden sonra 1 WebProcess panelden sonra da yaşıyordu). DocumentViewer süreç ve sayfa
        // önbelleğini kapatır.
        let context = webkit::WebContext::new();
        context.set_cache_model(webkit::CacheModel::DocumentViewer);
        if let Some(d) = vbox_file().and_then(|f| f.parent().map(|d| d.to_path_buf())) {
            context.add_path_to_sandbox(&d, true);
        }
        // Gezinme bekçisi (web süreci uzantısı): ana çerçevenin köken dışı belge isteğini ağa
        // çıkmadan iptal eder. Yol: <sürüm>/lib/navguard. Test kipinde yeniden üretim için kapatılabilir.
        let guard_dir = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|b| b.join("../lib/navguard")))
            .and_then(|d| std::fs::canonicalize(d).ok());
        let guard_off = test_env("YUTUBE_TEST_DISABLE_NAVGUARD").is_some();
        match (&guard_dir, guard_off) {
            (Some(d), false) if d.join("libyutube-navguard.so").exists() => {
                context.set_web_process_extensions_directory(&d.display().to_string());
                context.set_web_process_extensions_initialization_user_data(
                    &(allowed_document.clone(), diag_enabled()).to_variant(),
                );
                log_line(json!({"event": "navguard", "loaded": true}));
            }
            _ => log_line(
                json!({"event": "navguard", "loaded": false, "disabled_for_test": guard_off}),
            ),
        }
        // Video kullanıcının tıklamasıyla açılır; YouTube'daki gibi hemen başlar (sesli otomatik oynatma
        // yalnız bu oynatıcı görünümünde serbest).
        let policies = webkit::WebsitePolicies::builder()
            .autoplay(webkit::AutoplayPolicy::Allow)
            .build();
        let view = webkit::WebView::builder()
            .web_context(&context)
            .network_session(&session)
            .user_content_manager(&ucm)
            .website_policies(&policies)
            .build();
        // Medya çözmeyi WebKitGPUProcess'e taşıma denemesi (yalnız test anahtarıyla).
        if test_env("YUTUBE_TEST_GPU_MEDIA").is_some() {
            if let (Some(st), Some(list)) = (
                webkit::prelude::WebViewExt::settings(&view),
                webkit::Settings::all_features(),
            ) {
                for i in 0..list.length() {
                    if let Some(ft) = list.get(i) {
                        let id = ft.identifier().map(|x| x.to_string()).unwrap_or_default();
                        if id.contains("GPUProcess") || id.contains("GPU") {
                            log_line(
                                json!({"event": "webkit-feature", "id": id, "enabled": st.is_feature_enabled(&ft)}),
                            );
                        }
                        if ft.identifier().as_deref() == Some("UseGPUProcessForMedia") {
                            st.set_feature_enabled(&ft, true);
                            log_line(
                                json!({"event": "gpu-media-feature", "enabled": st.is_feature_enabled(&ft)}),
                            );
                        }
                    }
                }
            }
        }
        view.set_hexpand(true);
        view.set_vexpand(true);
        // Kanıt: gömme ve API isteklerinin gerçekten giden Referer başlığı (yalnız adres yolu ve Referer).
        view.connect_resource_load_started(|_, res, req| {
            let u = req.uri().map(|s| s.to_string()).unwrap_or_default();
            // Filtreyi aşan bir telemetri isteği olursa kanıt olarak yalnız alan adı + yol kaydedilir.
            if Player::is_telemetry_url(&u) {
                let x = glib::Uri::parse(&u, glib::UriFlags::NONE).ok();
                log_line(json!({"event": "telemetry-leak", "host": x.as_ref().and_then(|x| x.host()).map(|h| h.to_string()),
                    "path": x.as_ref().map(|x| x.path().to_string())}));
            }
            if u.starts_with("https://www.youtube.com/embed/")
                || u.starts_with("https://www.youtube.com/iframe_api")
            {
                let path = u.split('?').next().unwrap_or("").to_string();
                res.connect_sent_request(move |_, rq, _| {
                    let r = rq
                        .http_headers()
                        .and_then(|h| h.one("Referer"))
                        .map(|s| s.to_string());
                    log_line(json!({"event": "web-request", "url": path, "referer": r}));
                });
            }
        });
        // Gezinme sınırı (0.4):
        //  * Yeni pencere/popup hiçbir zaman açılmaz. Kullanıcı jestiyle istenen ve YouTube adresi
        //    olarak doğrulanan bağlantı sistem tarayıcısına gider; başka her şey yalnız engellenir.
        //  * Her çerçevede yalnız https, about, blob ve data şemaları; diğerleri (http, file,
        //    intent, vnd.youtube, özel şemalar) istek çıkmadan engellenir.
        //  * Jestli gezinme izinli kökler (sarıcı sayfa, about:blank, youtube.com/embed/) dışına gidemez.
        //  * Ana çerçeve: WebKit gezinme kararında çerçeve ayrımı vermiyor (alt çerçevede de
        //    frame=null). Ayrım yanıt kararında güvenilir (is_main_frame_main_resource): ana çerçevenin
        //    ana belgesi sarıcı köken dışındaysa yanıt reddedilir, belge yüklenmez. Bu durumda isteğin
        //    kendisi çıkmış olabilir; load-changed ile ana çerçeve yüklemesi ayrıca durdurulur.
        let me = Rc::downgrade(self);
        let allowed_response = allowed_document.clone();
        view.connect_decide_policy(move |view, decision, kind| {
            if let Some(rd) = decision.downcast_ref::<webkit::ResponsePolicyDecision>() {
                if rd.is_main_frame_main_resource() {
                    let uri = rd.request().and_then(|r| r.uri()).map(|s| s.to_string()).unwrap_or_default();
                    if !uri.starts_with(&allowed_response) {
                        decision.ignore();
                        view.stop_loading();
                        log_line(json!({"event": "web-navigation-blocked", "rule": "main-frame-response",
                            "host": glib::Uri::parse(&uri, glib::UriFlags::NONE).ok().and_then(|u| u.host()).map(|h| h.to_string())}));
                        if let Some(me) = me.upgrade() {
                            me.web_error("⚠ Oynatıcı başka bir sayfaya geçmeye çalıştı; engellendi. Tarayıcıda açabilirsiniz.", None);
                        }
                        return true;
                    }
                }
                return false;
            }
            let Some(nd) = decision.downcast_ref::<webkit::NavigationPolicyDecision>() else { return false };
            let Some(na) = nd.navigation_action() else { return false };
            let uri = na.request().and_then(|r| r.uri()).map(|s| s.to_string()).unwrap_or_default();
            let scheme = uri.split(':').next().unwrap_or("").to_ascii_lowercase();
            let gesture = na.is_user_gesture();
            let new_window = kind == webkit::PolicyDecisionType::NewWindowAction;
            let allowed = uri.starts_with(&format!("{WEB_ORIGIN}/"))
                || uri == "about:blank"
                || (native_watch && uri.starts_with(&allowed_response))
                || uri.starts_with("https://www.youtube.com/embed/");
            // Yalnız test kipi: yerel loopback sayaç sunucusu https gibi ele alınır (dış trafik yok).
            let test_loopback = test_env("YUTUBE_TEST_LOOPBACK_URL").map(|l| !l.is_empty() && uri.starts_with(&l)).unwrap_or(false);
            let scheme_ok = matches!(scheme.as_str(), "https" | "about" | "blob" | "data") || test_loopback;
            let rule = if new_window {
                Some("new-window")
            } else if !scheme_ok {
                Some("scheme")
            } else if gesture && !allowed {
                Some("gesture-outside-allowlist")
            } else {
                None
            };
            let Some(rule) = rule else { return false };
            decision.ignore();
            let yt = youtube::parse(&uri).ok();
            log_line(json!({"event": "web-navigation-blocked", "rule": rule, "new_window": new_window, "gesture": gesture,
                "scheme": scheme, "youtube": yt.is_some(),
                "host": glib::Uri::parse(&uri, glib::UriFlags::NONE).ok().and_then(|u| u.host()).map(|h| h.to_string())}));
            // Oynatıcının kendi bağlantıları (başlık, logo): yalnız kullanıcı jestiyle ve YouTube adresiyse.
            if let (Some(w), true) = (yt, gesture) {
                if let Some(me) = me.upgrade() {
                    me.launch_in_browser(w.canonical(), "web-link");
                }
            }
            true
        });
        let me = Rc::downgrade(self);
        let allowed_load = allowed_document.clone();
        view.connect_load_changed(move |view, ev| {
            let uri = view.uri().map(|s| s.to_string()).unwrap_or_default();
            if matches!(ev, webkit::LoadEvent::Started | webkit::LoadEvent::Redirected)
                && !uri.is_empty()
                && !uri.starts_with(&allowed_load)
                && uri != "about:blank"
            {
                view.stop_loading();
                log_line(json!({"event": "web-navigation-blocked", "rule": "main-frame-load", "load_event": format!("{ev:?}"),
                    "host": glib::Uri::parse(&uri, glib::UriFlags::NONE).ok().and_then(|u| u.host()).map(|h| h.to_string())}));
                if let Some(me) = me.upgrade() {
                    me.web_error("⚠ Oynatıcı başka bir sayfaya geçmeye çalıştı; engellendi. Tarayıcıda açabilirsiniz.", None);
                }
            }
        });
        let me = Rc::downgrade(self);
        view.connect_load_failed(move |_, _, uri, err| {
            log_line(json!({"event": "web-load-failed", "uri_is_origin": uri.starts_with(WEB_ORIGIN), "error": err.to_string()}));
            if let Some(me) = me.upgrade() {
                if uri.starts_with(WEB_ORIGIN) {
                    me.web_error(&format!("⚠ Oynatıcı sayfası yüklenemedi: {err}. Tarayıcıda açabilirsiniz."), None);
                }
            }
            false
        });
        view.connect_web_process_terminated(|_, reason| {
            log_line(json!({"event": "web-process-terminated", "reason": format!("{reason:?}")}))
        });
        // YouTube oynatıcısının tam ekran düğmesi: görünüm pencerenin tek içeriği olur, pencere tam
        // ekrana geçer; çıkışta eski yerleşim geri gelir.
        let me = Rc::downgrade(self);
        view.connect_enter_fullscreen(move |v| {
            if let Some(me) = me.upgrade() {
                me.web_fullscreen(v, true);
            }
            true
        });
        let me = Rc::downgrade(self);
        view.connect_leave_fullscreen(move |v| {
            if let Some(me) = me.upgrade() {
                me.web_fullscreen(v, false);
            }
            true
        });
        if plane::enabled() {
            // The video is on a plane under the page: the page is transparent where WebKit
            // punches the video's hole.
            view.set_background_color(&gdk::RGBA::new(0.0, 0.0, 0.0, 0.0));
        }
        let holder = plane::holder(&view, native_watch);
        let osd = (!native_watch).then(|| {
            let (me, player_view) = (Rc::downgrade(self), view.downgrade());
            web_osd::Osd::new(&holder, &view, move || {
                if let (Some(me), Some(view)) = (me.upgrade(), player_view.upgrade()) {
                    me.toggle_web_fullscreen(&view);
                }
            })
        });
        self.ui.web_box.append(&holder);
        // Yalnız tanılama: YUTUBE_DEBUG_SEEK="<sonra_sn>:<hedef_sn>" → oynatıcıda seekTo (atlama testi).
        if diag_enabled() {
            if let Some((after, to)) = std::env::var("YUTUBE_DEBUG_SEEK").ok().and_then(|v| {
                let (a, b) = v.split_once(':')?;
                Some((a.parse::<u32>().ok()?, b.parse::<f64>().ok()?))
            }) {
                let v = view.clone();
                glib::timeout_add_seconds_local_once(after, move || {
                    log_line(json!({"event": "debug-seek", "to": to}));
                    v.evaluate_javascript(
                        &format!("player&&player.seekTo({to},true)"),
                        None,
                        None,
                        gio::Cancellable::NONE,
                        |_| {},
                    );
                });
            }
        }
        let url = w.canonical();
        *self.web.borrow_mut() = Some(WebState {
            view: view.clone(),
            osd,
            native_watch,
            url: url.clone(),
            video_id: w.video_id.clone(),
            opened_ms: glib::monotonic_time() / 1000,
            ready: false,
            state: -2,
            t: 0.0,
            error: None,
        });
        self.ui.web_status.remove_css_class("error");
        self.ui.web_status.set_label("Oynatıcı yükleniyor…");
        self.ui.window.set_title(Some("YouTube — YuTube"));
        self.ui.stack.set_visible_child_name("web");
        self.ui.home.set_visible(true);
        log_line(
            json!({"event": "web-open", "via": via, "video_id": w.video_id, "start_s": w.start_s, "kind": w.kind,
            "origin": if native_watch { "https://www.youtube.com" } else { WEB_ORIGIN },
            "native_watch": native_watch, "ephemeral": session.is_ephemeral(), "no_referrer_test": no_ref}),
        );
        if native_watch {
            view.load_uri(&url);
        } else {
            let mut html = embed_html(&w, no_ref);
            if let Some(probe) = test_env("YUTUBE_TEST_NAV_PROBE") {
                html = html.replace("</body>", &nav_probe_script(&probe));
            }
            view.load_html(&html, Some(&allowed_document));
        }
        view.grab_focus();
        self.vinfo_load();
    }

    /// Yetkili istek (GET/POST/DELETE). Gerekirse önce kayıtlı oturumla sessizce yenilenir.
    /// Nesil değiştiyse (çıkış, yeni bağlantı) yanıt yok sayılır. 401 → yenileme ya da oturum sonu.
    /// Log yalnız işlem adı ve HTTP durumu içerir (içerik yok).
    fn acct_call<F: FnOnce(&P, u32, Vec<u8>) + 'static>(
        self: &P,
        method: &'static str,
        url: String,
        body: Option<String>,
        what: &'static str,
        f: F,
    ) {
        if self.acct.borrow().phase != AcctPhase::Connected {
            return;
        }
        if self.acct_needs_refresh() {
            return self
                .acct_refresh_then(Box::new(move |p| p.acct_call(method, url, body, what, f)));
        }
        let Some(token) = self.acct_token() else {
            return self.acct_expired();
        };
        let Ok(msg) = webkit::soup::Message::new(method, &url) else {
            return;
        };
        if let Some(h) = msg.request_headers() {
            h.append("Authorization", &format!("Bearer {token}"));
        }
        if let Some(b) = &body {
            msg.set_request_body_from_bytes(
                Some("application/json"),
                Some(&glib::Bytes::from(b.as_bytes())),
            );
        }
        let gen = self.acct.borrow().gen;
        let session = self.acct_session();
        let me = self.clone();
        glib::spawn_future_local(async move {
            let r = session
                .send_and_read_future(&msg, glib::Priority::DEFAULT)
                .await;
            if me.acct.borrow().gen != gen {
                log_line(json!({"event": "acct-stale-ignored", "what": what}));
                return;
            }
            let (status, bytes) = match r {
                Ok(b) => (
                    glib::translate::IntoGlib::into_glib(msg.status()) as u32,
                    b.to_vec(),
                ),
                Err(_) => (0, vec![]),
            };
            if method != "GET" {
                log_line(json!({"event": "acct-write", "what": what, "status": status}));
            }
            if status == 401 {
                return me.acct_expired();
            }
            f(&me, status, bytes);
        });
    }

    fn vinfo_reset(&self) {
        *self.vinfo.borrow_mut() = VState::default();
        self.ui.info_box.set_visible(false);
        self.ui.info_desc.set_visible(true);
        self.ui.info_status.set_label("");
        self.ui.comment_entry.set_text("");
        self.ui.info_desc.set_label("");
        self.ui.info_avatar.set_paintable(gdk::Paintable::NONE);
        self.ui.info_subs.set_label("");
        self.ui.info_stats.set_label("");
        self.ui.info_stats.set_visible(false);
        self.ui.info_channel.set_label("");
        self.ui.info_more.set_visible(false);
    }

    /// The account's actions on the watch page (subscribe, rate, save, comment): shown only
    /// with the account that can do them. Share needs none.
    fn vinfo_actions(&self, on: bool) {
        let ui = &self.ui;
        for w in [
            ui.info_sub.upcast_ref::<gtk::Widget>(),
            ui.info_like.upcast_ref(),
            ui.info_dislike.upcast_ref(),
            ui.info_save.upcast_ref(),
            ui.comment_row.upcast_ref(),
        ] {
            w.set_visible(on);
        }
    }

    fn vinfo_status(&self, msg: &str, err: bool) {
        let s = &self.ui.info_status;
        if err {
            s.add_css_class("error");
        } else {
            s.remove_css_class("error");
        }
        s.set_label(msg);
    }

    fn vinfo_error(self: &P, what: &str, e: account::ApiError) {
        if let account::ApiError::Other(m) = e {
            log_line(json!({"event": "vinfo-error", "what": what}));
            self.vinfo_status(&format!("⚠ {what}: {m}"), true);
        }
    }

    /// The watch page's account state from its own signed answer (no Data API account):
    /// the actions are offered only for what YouTube said of this account.
    fn yt_vinfo_set(&self, w: &yt_lists::Watch) {
        {
            let mut v = self.vinfo.borrow_mut();
            v.yt = true;
            v.rating = w.rating.clone();
            v.channel_id = w.channel_id.clone().unwrap_or_default();
            v.sub_id = match (&w.channel_id, w.subscribed) {
                (Some(_), Some(true)) => Some(Some(String::new())),
                (Some(_), Some(false)) => Some(None),
                _ => None,
            };
            v.busy_like = false;
            v.busy_sub = false;
        }
        let v = self.vinfo.borrow();
        let ui = &self.ui;
        ui.info_like.set_visible(v.rating.is_some());
        ui.info_dislike.set_visible(v.rating.is_some());
        ui.info_sub.set_visible(v.sub_id.is_some());
        ui.info_save.set_visible(true);
        ui.comment_row.set_visible(false);
        drop(v);
        self.vinfo_render();
    }

    /// After a YouTube-session write: the watch page is read again and only what it says is
    /// shown; `ok` judges it. The write's own answer is never taken as done.
    fn yt_vinfo_reread(
        self: &P,
        vid: String,
        sent: Result<(), yt_lists::ListError>,
        ok: impl Fn(&yt_lists::Watch) -> bool + 'static,
        done: &'static str,
        fail: &'static str,
    ) {
        if sent == Err(yt_lists::ListError::Cancelled) {
            return;
        }
        if let Err(e @ (yt_lists::ListError::SignedOut | yt_lists::ListError::AccountChanged)) = &sent {
            return self.yt_session_lost(e);
        }
        let net = self.yt_web_session();
        let me = self.clone();
        glib::spawn_future_local(async move {
            let r = me.yt_lists.watch(&net, &vid).await;
            if me.vinfo.borrow().video_id != vid {
                return;
            }
            match r {
                Ok(w) => {
                    let good = sent.is_ok() && ok(&w);
                    log_line(json!({"event": "yt-write", "sent": sent.is_ok(), "confirmed": good}));
                    me.yt_vinfo_set(&w);
                    if good {
                        me.vinfo_status(done, false);
                    } else {
                        me.vinfo_status(&format!("⚠ {fail}"), true);
                    }
                }
                Err(yt_lists::ListError::Cancelled) => {}
                Err(e) => {
                    log_line(json!({"event": "yt-write", "sent": sent.is_ok(), "reread": format!("{e:?}")}));
                    if matches!(e, yt_lists::ListError::SignedOut | yt_lists::ListError::AccountChanged) {
                        return me.yt_session_lost(&e);
                    }
                    {
                        let mut v = me.vinfo.borrow_mut();
                        v.busy_like = false;
                        v.busy_sub = false;
                    }
                    me.vinfo_render();
                    me.vinfo_status(&format!("⚠ {fail}: durum okunamadı"), true);
                }
            }
        });
    }

    fn yt_rate(self: &P, target: &'static str) {
        let (vid, rating, busy) = {
            let v = self.vinfo.borrow();
            (v.video_id.clone(), v.rating.clone(), v.busy_like)
        };
        let Some(rating) = rating else { return };
        if busy || vid.is_empty() {
            return;
        }
        let new: &'static str = if rating == target { "none" } else { target };
        self.vinfo.borrow_mut().busy_like = true;
        self.vinfo_render();
        let (doing, done, fail) = match new {
            "like" => ("Beğeniliyor…", "✓ Beğenildi", "Beğenilemedi"),
            "dislike" => ("Kaydediliyor…", "✓ Beğenmediğin kaydedildi", "Kaydedilemedi"),
            _ => ("Geri alınıyor…", "✓ Geri alındı", "Geri alınamadı"),
        };
        self.vinfo_status(doing, false);
        let net = self.yt_web_session();
        let me = self.clone();
        glib::spawn_future_local(async move {
            let sent = me.yt_lists.rate(&net, &vid, new).await;
            if me.vinfo.borrow().video_id != vid {
                return;
            }
            me.yt_vinfo_reread(vid, sent, move |w| w.rating.as_deref() == Some(new), done, fail);
        });
    }

    fn yt_sub(self: &P) {
        let (vid, cid, sub, busy) = {
            let v = self.vinfo.borrow();
            (v.video_id.clone(), v.channel_id.clone(), v.sub_id.clone(), v.busy_sub)
        };
        let Some(sub) = sub else { return };
        if busy || cid.is_empty() {
            return;
        }
        let on = sub.is_none();
        self.vinfo.borrow_mut().busy_sub = true;
        self.vinfo_render();
        self.vinfo_status(if on { "Abone olunuyor…" } else { "Abonelikten çıkılıyor…" }, false);
        let (done, fail) = if on {
            ("✓ Abone olundu", "Abone olunamadı")
        } else {
            ("✓ Abonelikten çıkıldı", "Abonelikten çıkılamadı")
        };
        let net = self.yt_web_session();
        let me = self.clone();
        glib::spawn_future_local(async move {
            let sent = me.yt_lists.subscribe(&net, &cid, on).await;
            if me.vinfo.borrow().video_id != vid {
                return;
            }
            me.yt_vinfo_reread(vid, sent, move |w| w.subscribed == Some(on), done, fail);
        });
    }

    /// youtube.com's Save dialog through the YouTube session: the account's lists, Watch
    /// Later first, each ticked as YouTube says.
    fn yt_load_lists(self: &P) {
        let vid = self.vinfo.borrow().video_id.clone();
        if vid.is_empty() {
            return;
        }
        {
            let mut v = self.vinfo.borrow_mut();
            v.lists.clear();
            v.lists_loaded = false;
        }
        self.render_save();
        let net = self.yt_web_session();
        let me = self.clone();
        glib::spawn_future_local(async move {
            let r = me.yt_lists.save_targets(&net, &vid).await;
            if me.vinfo.borrow().video_id != vid {
                return;
            }
            me.yt_lists_set(r, None);
        });
    }

    /// The Save dialog's state as YouTube answered it; after a tick, whether it took.
    fn yt_lists_set(
        self: &P,
        r: Result<Vec<yt_lists::SaveTarget>, yt_lists::ListError>,
        after: Option<(String, bool, String)>,
    ) {
        match r {
            Ok(t) => {
                {
                    let mut v = self.vinfo.borrow_mut();
                    v.lists = t
                        .iter()
                        .map(|l| SaveRow {
                            id: l.id.clone(),
                            title: l.title.clone(),
                            item: Some(l.has.then(String::new)),
                            busy: false,
                        })
                        .collect();
                    v.lists_loaded = true;
                }
                self.render_save_later();
                if let Some((id, want, title)) = after {
                    let took = t.iter().any(|l| l.id == id && l.has == want);
                    log_line(json!({"event": "yt-write", "what": "save", "confirmed": took}));
                    match (took, want) {
                        (true, true) => self.vinfo_status(&format!("✓ “{title}” listesine eklendi"), false),
                        (true, false) => self.vinfo_status(&format!("✓ “{title}” listesinden çıkarıldı"), false),
                        (false, true) => self.vinfo_status(&format!("⚠ “{title}” listesine eklenemedi"), true),
                        (false, false) => self.vinfo_status(&format!("⚠ “{title}” listesinden çıkarılamadı"), true),
                    }
                }
            }
            Err(yt_lists::ListError::Cancelled) => {}
            Err(e) => {
                log_line(json!({"event": "yt-save-lists", "result": format!("{e:?}")}));
                if matches!(e, yt_lists::ListError::SignedOut | yt_lists::ListError::AccountChanged) {
                    return self.yt_session_lost(&e);
                }
                self.vinfo.borrow_mut().lists_loaded = true;
                self.render_save_later();
                self.vinfo_status("⚠ Listeler alınamadı", true);
            }
        }
    }

    /// A card's "Save to Watch later": added through the YouTube session, and said done only
    /// when the account's Watch Later then holds the video.
    fn yt_watch_later(self: &P, vid: &str) {
        if self.yt_signed.get() != Some(true) {
            return;
        }
        self.search_set_status("Daha sonra izle'ye kaydediliyor…", false);
        let net = self.yt_web_session();
        let (me, vid) = (self.clone(), vid.to_string());
        glib::spawn_future_local(async move {
            let sent = me.yt_lists.edit_playlist(&net, "WL", &vid, true).await;
            if let Err(e) = &sent {
                match e {
                    yt_lists::ListError::Cancelled => return,
                    yt_lists::ListError::SignedOut | yt_lists::ListError::AccountChanged => {
                        return me.yt_session_lost(e)
                    }
                    _ => {}
                }
            }
            let held = match me.yt_lists.save_targets(&net, &vid).await {
                Ok(t) => t.iter().any(|l| l.id == "WL" && l.has),
                Err(yt_lists::ListError::Cancelled) => return,
                Err(_) => false,
            };
            log_line(json!({"event": "yt-write", "what": "watch-later", "sent": sent.is_ok(), "confirmed": held}));
            if held {
                me.search_set_status("✓ Daha sonra izle'ye kaydedildi", false);
            } else {
                me.search_set_status("⚠ Daha sonra izle'ye kaydedilemedi", true);
            }
        });
    }

    fn yt_toggle_member(self: &P, pl: &str, want: bool) {
        let (vid, row) = {
            let v = self.vinfo.borrow();
            (
                v.video_id.clone(),
                v.lists.iter().find(|r| r.id == pl).map(|r| (r.title.clone(), r.item.clone(), r.busy)),
            )
        };
        let Some((title, Some(item), false)) = row else {
            return self.render_save_later();
        };
        if want == item.is_some() {
            return;
        }
        if let Some(r) = self.vinfo.borrow_mut().lists.iter_mut().find(|r| r.id == pl) {
            r.busy = true;
            r.item = None;
        }
        self.render_save_later();
        self.vinfo_status(&format!("“{title}” güncelleniyor…"), false);
        let net = self.yt_web_session();
        let (me, pl) = (self.clone(), pl.to_string());
        glib::spawn_future_local(async move {
            let sent = me.yt_lists.edit_playlist(&net, &pl, &vid, want).await;
            if me.vinfo.borrow().video_id != vid {
                return;
            }
            match &sent {
                Err(yt_lists::ListError::Cancelled) => return,
                Err(e @ (yt_lists::ListError::SignedOut | yt_lists::ListError::AccountChanged)) => {
                    return me.yt_session_lost(e);
                }
                _ => {}
            }
            // What the account's lists say now, whatever the write answered.
            let r = me.yt_lists.save_targets(&net, &vid).await;
            if me.vinfo.borrow().video_id != vid {
                return;
            }
            log_line(json!({"event": "yt-write", "what": "save", "sent": sent.is_ok()}));
            me.yt_lists_set(r, Some((pl, want, title)));
        });
    }

    fn vinfo_need_write(&self) {
        self.vinfo_status(
            "⚠ Bu işlem için geniş YouTube izni gerekiyor: başlangıç sayfasında “İzni genişlet…”.",
            true,
        );
    }

    /// İzleme sayfası: başlık, kanal, sayılar, beğeni ve abonelik durumu (hesap bağlıyken).
    fn vinfo_load(self: &P) {
        let Some(vid) = self.web.borrow().as_ref().map(|w| w.video_id.clone()) else {
            return;
        };
        if self.acct.borrow().phase != AcctPhase::Connected {
            // Without the Data API account: what the card said, then the watch page's own
            // answer through the YouTube session (side_load). No account action is offered:
            // none of them could be done.
            self.vinfo_reset();
            self.vinfo.borrow_mut().video_id = vid.clone();
            self.vinfo_actions(false);
            let card = self
                .search_hits
                .borrow()
                .iter()
                .find(|h| h.video_id == vid)
                .cloned();
            if let Some(h) = &card {
                self.ui.info_title.set_label(&h.title);
                let stats: Vec<&str> = [h.views.as_deref(), h.published.as_deref()]
                    .into_iter()
                    .flatten()
                    .collect();
                self.ui.info_channel.set_label(&h.channel);
                self.ui.info_stats.set_label(&stats.join("  "));
                self.ui.info_stats.set_visible(!stats.is_empty());
            }
            self.ui
                .info_box
                .set_visible(card.is_some() || self.yt_signed.get() == Some(true));
            self.side_load("", "");
            return;
        }
        self.vinfo_reset();
        self.vinfo_actions(true);
        self.vinfo.borrow_mut().video_id = vid.clone();
        self.ui.info_box.set_visible(true);
        self.ui.info_title.set_label("Video bilgisi yükleniyor…");
        self.ui.info_channel.set_label("");
        self.vinfo_render();
        let v2 = vid.clone();
        self.acct_call(
            "GET",
            account::video_info_url(&self.acct_ep, &vid),
            None,
            "video-info",
            move |me, st, b| {
                if me.vinfo.borrow().video_id != v2 {
                    return;
                }
                match account::parse_video_info(st, &b, &v2) {
                    Ok(i) => {
                        // As on youtube.com: the channel under the title, the views (and live
                        // state) at the head of the description; likes on the like button.
                        let mut stats = vec![];
                        if let Some(n) = i.views {
                            stats.push(format!("{} görüntüleme", fmt_count(n)));
                        }
                        match i.live.as_str() {
                            "live" => stats.push("CANLI".into()),
                            "upcoming" => stats.push("yakında canlı".into()),
                            _ => {}
                        }
                        me.ui.info_title.set_label(&i.title);
                        me.ui.info_channel.set_label(&i.channel_title);
                        me.ui.info_stats.set_label(&stats.join("  "));
                        me.ui.info_stats.set_visible(!stats.is_empty());
                        me.titles.borrow_mut().insert(v2.clone(), i.title.clone());
                        me.set_mini_title(&v2);
                        me.vinfo.borrow_mut().channel_id = i.channel_id.clone();
                        me.vinfo.borrow_mut().live = i.live.clone();
                        me.vinfo.borrow_mut().likes = i.likes;
                        me.ui.info_desc.set_label(&i.description);
                        me.ui.info_more.set_visible(i.description.lines().count() > 3 || i.description.chars().count() > 300);
                        if !i.channel_id.is_empty() {
                            let v3 = v2.clone();
                            me.acct_call("GET", account::channel_info_url(&me.acct_ep, &i.channel_id), None, "channel-info", move |me, st, b| {
                                if me.vinfo.borrow().video_id != v3 {
                                    return;
                                }
                                if let Ok((avatar, subs)) = account::parse_channel_info(st, &b) {
                                    if !avatar.is_empty() {
                                        let pic = me.ui.info_avatar.clone();
                                        me.load_image(&pic, &avatar);
                                    }
                                    if let Some(n) = subs {
                                        me.ui.info_subs.set_label(&format!("{} abone", fmt_count(n)));
                                    }
                                }
                            });
                        }
                        me.side_load(&i.channel_id, &i.channel_title);
                        log_line(json!({"event": "video-info", "live": i.live, "has_channel": !i.channel_id.is_empty()}));
                        me.vinfo_check_sub();
                    }
                    Err(e) => {
                        me.ui.info_title.set_label("");
                        me.vinfo_error("Video bilgisi alınamadı", e)
                    }
                }
                me.vinfo_render();
            },
        );
        self.vinfo_check_rating();
    }

    fn vinfo_check_rating(self: &P) {
        if !self.oauth_personal_ok() {
            return;
        }
        let vid = self.vinfo.borrow().video_id.clone();
        if vid.is_empty() {
            return;
        }
        let v2 = vid.clone();
        self.acct_call(
            "GET",
            account::rating_url(&self.acct_ep, &vid),
            None,
            "rating",
            move |me, st, b| {
                if me.vinfo.borrow().video_id != v2 {
                    return;
                }
                match account::parse_rating(st, &b, &v2) {
                    Ok(r) => {
                        log_line(json!({"event": "rating", "liked": r == "like"}));
                        me.vinfo.borrow_mut().rating = Some(r)
                    }
                    Err(e) => me.vinfo_error("Beğeni durumu alınamadı", e),
                }
                me.vinfo.borrow_mut().busy_like = false;
                me.vinfo_render();
            },
        );
    }

    fn vinfo_check_sub(self: &P) {
        if !self.oauth_personal_ok() {
            return;
        }
        let (vid, cid) = {
            let v = self.vinfo.borrow();
            (v.video_id.clone(), v.channel_id.clone())
        };
        if cid.is_empty() {
            return;
        }
        self.acct_call(
            "GET",
            account::sub_check_url(&self.acct_ep, &cid),
            None,
            "sub-check",
            move |me, st, b| {
                if me.vinfo.borrow().video_id != vid {
                    return;
                }
                match account::parse_id_list(st, &b) {
                    Ok(s) => {
                        log_line(json!({"event": "sub-state", "subscribed": s.is_some()}));
                        me.vinfo.borrow_mut().sub_id = Some(s)
                    }
                    Err(e) => me.vinfo_error("Abonelik durumu alınamadı", e),
                }
                me.vinfo.borrow_mut().busy_sub = false;
                me.vinfo_render();
            },
        );
    }

    fn vinfo_render(&self) {
        let v = self.vinfo.borrow();
        let ui = &self.ui;
        let liked = v.rating.as_deref() == Some("like");
        // The count is the video's; "liked" is the account's own rating (from the account).
        let n = v.likes.map(fmt_count).unwrap_or_default();
        ui.info_like_count.set_label(&n);
        ui.info_like_count.set_visible(!n.is_empty());
        for (b, on) in [
            (&ui.info_like, liked),
            (&ui.info_dislike, v.rating.as_deref() == Some("dislike")),
        ] {
            if on {
                b.add_css_class("yt-on");
            } else {
                b.remove_css_class("yt-on");
            }
        }
        ui.info_like
            .set_sensitive(v.rating.is_some() && !v.busy_like);
        ui.info_dislike
            .set_sensitive(v.rating.is_some() && !v.busy_like);
        let subbed = matches!(v.sub_id, Some(Some(_)));
        ui.info_sub.set_label(match v.sub_id {
            None => "Abone ol",
            Some(_) if subbed => "Abonelikten çık",
            Some(_) => "Abone ol",
        });
        ui.info_sub.set_sensitive(v.sub_id.is_some() && !v.busy_sub);
        if subbed {
            ui.info_sub.add_css_class("yt-subscribed");
        } else {
            ui.info_sub.remove_css_class("yt-subscribed");
        }
        ui.info_save.set_sensitive(!v.video_id.is_empty());
        ui.comment_send
            .set_sensitive(!v.video_id.is_empty() && !v.busy_comment);
    }

    fn vinfo_like(self: &P) {
        self.vinfo_rate("like");
    }

    /// Beğen / Beğenme: aynı düğmeye ikinci basış geri alır. Sonuç hesaptan yeniden okunur.
    fn vinfo_rate(self: &P, target: &'static str) {
        if self.vinfo.borrow().yt {
            return self.yt_rate(target);
        }
        if !self.oauth_personal_ok() {
            return self.oauth_refused("rate");
        }
        let (vid, rating, busy) = {
            let v = self.vinfo.borrow();
            (v.video_id.clone(), v.rating.clone(), v.busy_like)
        };
        let Some(rating) = rating else { return };
        if busy || vid.is_empty() {
            return;
        }
        if !self.acct.borrow().write {
            return self.vinfo_need_write();
        }
        let new: &'static str = if rating == target { "none" } else { target };
        self.vinfo.borrow_mut().busy_like = true;
        self.vinfo_render();
        let (doing, done, fail) = match (target, new) {
            ("like", "like") => ("Beğeniliyor…", "✓ Beğenildi", "Beğenilemedi"),
            ("dislike", "dislike") => (
                "Kaydediliyor…",
                "✓ Beğenmediğin kaydedildi",
                "Kaydedilemedi",
            ),
            _ => ("Geri alınıyor…", "✓ Geri alındı", "Geri alınamadı"),
        };
        self.vinfo_status(doing, false);
        let v2 = vid.clone();
        self.acct_call(
            "POST",
            account::rate_url(&self.acct_ep, &vid, new),
            None,
            "rate",
            move |me, st, b| {
                if me.vinfo.borrow().video_id != v2 {
                    return;
                }
                match account::parse_write(st, &b) {
                    Ok(_) => me.vinfo_status(done, false),
                    Err(e) => me.vinfo_error(fail, e),
                }
                // Gösterilen durum her zaman hesaptan yeniden okunur.
                me.vinfo_check_rating();
            },
        );
    }

    fn vinfo_sub(self: &P) {
        if self.vinfo.borrow().yt {
            return self.yt_sub();
        }
        if !self.oauth_personal_ok() {
            return self.oauth_refused("subscribe");
        }
        let (vid, cid, sub, busy) = {
            let v = self.vinfo.borrow();
            (
                v.video_id.clone(),
                v.channel_id.clone(),
                v.sub_id.clone(),
                v.busy_sub,
            )
        };
        let Some(sub) = sub else { return };
        if busy || cid.is_empty() {
            return;
        }
        if !self.acct.borrow().write {
            return self.vinfo_need_write();
        }
        self.vinfo.borrow_mut().busy_sub = true;
        self.vinfo_render();
        let subscribe = sub.is_none();
        self.vinfo_status(
            if subscribe {
                "Abone olunuyor…"
            } else {
                "Abonelikten çıkılıyor…"
            },
            false,
        );
        let done = move |me: &P, st: u32, b: Vec<u8>| {
            if me.vinfo.borrow().video_id != vid {
                return;
            }
            match account::parse_write(st, &b) {
                Ok(_) => me.vinfo_status(
                    if subscribe {
                        "✓ Abone olundu"
                    } else {
                        "✓ Abonelikten çıkıldı"
                    },
                    false,
                ),
                Err(e) => me.vinfo_error(
                    if subscribe {
                        "Abone olunamadı"
                    } else {
                        "Abonelikten çıkılamadı"
                    },
                    e,
                ),
            }
            me.vinfo_check_sub();
        };
        match sub {
            None => {
                let (url, body) = account::sub_insert(&self.acct_ep, &cid);
                self.acct_call("POST", url, Some(body), "subscribe", done);
            }
            Some(id) => {
                self.acct_call(
                    "DELETE",
                    account::sub_delete_url(&self.acct_ep, &id),
                    None,
                    "unsubscribe",
                    done,
                );
            }
        }
    }

    /// "Kaydet…" açılınca: kendi listeler + bu videonun her listedeki üyeliği (hesaptan).
    fn vinfo_load_lists(self: &P) {
        if self.vinfo.borrow().yt {
            return self.yt_load_lists();
        }
        if !self.oauth_personal_ok() {
            return self.oauth_refused("lists");
        }
        let vid = self.vinfo.borrow().video_id.clone();
        if vid.is_empty() {
            return;
        }
        self.vinfo.borrow_mut().lists.clear();
        self.vinfo.borrow_mut().lists_loaded = false;
        self.render_save();
        self.acct_call(
            "GET",
            account::my_playlists_url(&self.acct_ep),
            None,
            "save-lists",
            move |me, st, b| {
                if me.vinfo.borrow().video_id != vid {
                    return;
                }
                match account::parse_my_playlists(st, &b) {
                    Ok((lists, _)) => {
                        me.vinfo.borrow_mut().lists = lists
                            .iter()
                            .map(|l| SaveRow {
                                id: l.id.clone(),
                                title: l.title.clone(),
                                item: None,
                                busy: true,
                            })
                            .collect();
                        me.vinfo.borrow_mut().lists_loaded = true;
                        me.render_save();
                        for l in lists {
                            me.vinfo_check_member(&l.id);
                        }
                    }
                    Err(e) => me.vinfo_error("Listeler alınamadı", e),
                }
            },
        );
    }

    fn vinfo_check_member(self: &P, pl: &str) {
        if !self.oauth_personal_ok() {
            return;
        }
        let vid = self.vinfo.borrow().video_id.clone();
        let p2 = pl.to_string();
        self.acct_call(
            "GET",
            account::pl_member_url(&self.acct_ep, pl, &vid),
            None,
            "list-member",
            move |me, st, b| {
                if me.vinfo.borrow().video_id != vid {
                    return;
                }
                let r = account::parse_id_list(st, &b);
                {
                    let mut v = me.vinfo.borrow_mut();
                    if let Some(row) = v.lists.iter_mut().find(|r| r.id == p2) {
                        row.busy = false;
                        if let Ok(item) = &r {
                            row.item = Some(item.clone());
                        }
                    }
                }
                if let Err(e) = r {
                    me.vinfo_error("Liste durumu alınamadı", e);
                }
                me.render_save();
            },
        );
    }

    /// Kaydet açılır penceresi: liste kimlikleri değişmedikçe kutucuklar kalıcıdır; durum yerinde
    /// güncellenir (açıkken widget silmek açılır pencerede tıklamayı bozar).
    fn render_save(self: &P) {
        let v = self.vinfo.borrow();
        let ids: Vec<String> = v.lists.iter().map(|r| r.id.clone()).collect();
        let same = self
            .save_btns
            .borrow()
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>()
            == ids;
        if !same || ids.is_empty() {
            let b = &self.ui.save_box;
            while let Some(c) = b.first_child() {
                b.remove(&c);
            }
            self.save_btns.borrow_mut().clear();
            if ids.is_empty() {
                b.append(&gtk::Label::new(Some(if v.lists_loaded {
                    "Oynatma listen yok."
                } else {
                    "Listeler yükleniyor…"
                })));
            }
            for row in v.lists.iter() {
                let c = gtk::CheckButton::with_label(&row.title);
                let me = self.clone();
                let id = row.id.clone();
                c.connect_toggled(move |c| {
                    if !me.save_updating.get() {
                        me.vinfo_toggle_member(&id, c.is_active());
                    }
                });
                b.append(&c);
                self.save_btns.borrow_mut().push((row.id.clone(), c));
            }
        }
        self.save_updating.set(true);
        for (row, (_, c)) in v.lists.iter().zip(self.save_btns.borrow().iter()) {
            c.set_active(matches!(row.item, Some(Some(_))));
            // Pasif yapılmaz: odak açılır pencereden çıkarsa GTK pencereyi kapatır. Meşgulken gelen
            // tıklar vinfo_toggle_member'da yok sayılır ve durum geri yüklenir.
            c.set_sensitive(row.item.is_some());
        }
        self.save_updating.set(false);
    }

    fn vinfo_toggle_member(self: &P, pl: &str, want: bool) {
        if self.vinfo.borrow().yt {
            return self.yt_toggle_member(pl, want);
        }
        if !self.oauth_personal_ok() {
            return self.oauth_refused("playlist-member");
        }
        let (vid, row) = {
            let v = self.vinfo.borrow();
            (
                v.video_id.clone(),
                v.lists
                    .iter()
                    .find(|r| r.id == pl)
                    .map(|r| (r.title.clone(), r.item.clone(), r.busy)),
            )
        };
        let Some((title, Some(item), false)) = row else {
            return self.render_save_later();
        };
        if !self.acct.borrow().write {
            self.vinfo_need_write();
            return self.render_save_later();
        }
        if want == item.is_some() {
            return;
        }
        if let Some(r) = self
            .vinfo
            .borrow_mut()
            .lists
            .iter_mut()
            .find(|r| r.id == pl)
        {
            r.busy = true;
        }
        self.render_save_later();
        self.vinfo_status(&format!("“{title}” güncelleniyor…"), false);
        let p2 = pl.to_string();
        let v2 = vid.clone();
        let done = move |me: &P, st: u32, b: Vec<u8>| {
            if me.vinfo.borrow().video_id != v2 {
                return;
            }
            match account::parse_write(st, &b) {
                Ok(_) => me.vinfo_status(
                    &if want {
                        format!("✓ “{title}” listesine eklendi")
                    } else {
                        format!("✓ “{title}” listesinden çıkarıldı")
                    },
                    false,
                ),
                Err(e) => me.vinfo_error(
                    &if want {
                        format!("“{title}” listesine eklenemedi")
                    } else {
                        format!("“{title}” listesinden çıkarılamadı")
                    },
                    e,
                ),
            }
            me.vinfo_check_member(&p2);
        };
        match item {
            None => {
                let (url, body) = account::pl_insert(&self.acct_ep, pl, &vid);
                self.acct_call("POST", url, Some(body), "list-add", done);
            }
            Some(item) => self.acct_call(
                "DELETE",
                account::pl_delete_url(&self.acct_ep, &item),
                None,
                "list-remove",
                done,
            ),
        }
    }

    /// Sinyal işleyicisinin içinden düğmeleri yeniden kurma: bir sonraki döngüye ertele.
    fn render_save_later(self: &P) {
        let me = self.clone();
        glib::idle_add_local_once(move || me.render_save());
    }

    fn vinfo_comment(self: &P) {
        if !self.oauth_personal_ok() {
            return self.oauth_refused("comment");
        }
        let (vid, busy) = {
            let v = self.vinfo.borrow();
            (v.video_id.clone(), v.busy_comment)
        };
        if vid.is_empty() || busy {
            return;
        }
        let text = self.ui.comment_entry.text().trim().to_string();
        if text.is_empty() {
            return self.vinfo_status("Yorum boş.", true);
        }
        if text.chars().count() > account::MAX_COMMENT_CHARS {
            return self.vinfo_status("⚠ Yorum çok uzun (en fazla 10.000 karakter).", true);
        }
        if !self.acct.borrow().write {
            return self.vinfo_need_write();
        }
        self.vinfo.borrow_mut().busy_comment = true;
        self.vinfo_render();
        self.vinfo_status("Yorum gönderiliyor…", false);
        let (url, body) = account::comment_insert(&self.acct_ep, &vid, &text);
        self.acct_call("POST", url, Some(body), "comment", move |me, st, b| {
            me.vinfo.borrow_mut().busy_comment = false;
            if me.vinfo.borrow().video_id == vid {
                match account::parse_write(st, &b) {
                    Ok(_) => {
                        me.ui.comment_entry.set_text("");
                        me.vinfo_status("✓ Yorumun gönderildi", false);
                        me.load_comments();
                    }
                    // Hata: metin kutuda kalır, yeniden denenebilir.
                    Err(e) => me.vinfo_error("Yorum gönderilemedi", e),
                }
            }
            me.vinfo_render();
        });
    }

    /// Ana sayfaya dönerken oynatıcıyı kapatmadan mini görünüme al. Oynatıcı yoksa/hatalıysa false.
    /// Shift+N: the queue's next video, else the first video YouTube suggests beside this one.
    fn web_next(self: &P, via: &str) -> glib::Propagation {
        if !self.queue.borrow().is_empty() {
            self.queue_open(0, via);
            return glib::Propagation::Stop;
        }
        let cur = self.web.borrow().as_ref().map(|w| w.video_id.clone());
        let next = self
            .side_ids
            .borrow()
            .iter()
            .find(|i| Some(*i) != cur.as_ref())
            .cloned();
        match next.and_then(|n| youtube::parse(&format!("https://youtu.be/{n}")).ok()) {
            Some(w) => self.open_web(w, via),
            None => self.ui.web_status.set_label("Sıradaki video yok."),
        }
        glib::Propagation::Stop
    }

    /// Shift+P: the video watched before this one.
    fn web_prev(self: &P) -> glib::Propagation {
        let prev = self.web_back.borrow_mut().pop();
        match prev.and_then(|n| youtube::parse(&format!("https://youtu.be/{n}")).ok()) {
            Some(w) => self.open_web(w, "key-prev"),
            None => self.ui.web_status.set_label("Önceki video yok."),
        }
        glib::Propagation::Stop
    }

    /// Shift+?: youtube.com's keyboard shortcuts, as its own list groups them.
    fn shortcuts_help(self: &P) {
        const GROUPS: [(&str, &[(&str, &str)]); 3] = [
            (
                "Oynatma",
                &[
                    ("k / Boşluk", "Oynat / duraklat"),
                    ("j", "10 saniye geri sar"),
                    ("l", "10 saniye ileri sar"),
                    ("← / →", "5 saniye geri / ileri sar"),
                    ("Ctrl + ← / →", "Önceki / sonraki bölüm"),
                    (", / .", "Duraklatılmışken bir kare geri / ileri"),
                    ("< / >", "Oynatma hızını azalt / artır"),
                    ("0–9", "Videonun %0–90'ına git"),
                    ("Home / End", "Başa / sona git"),
                    ("Shift + N", "Sonraki video"),
                    ("Shift + P", "Önceki video"),
                ],
            ),
            (
                "Genel",
                &[
                    ("f", "Tam ekran"),
                    ("i", "Mini oynatıcı"),
                    ("m", "Sesi kapat / aç"),
                    ("↑ / ↓", "Sesi %5 artır / azalt"),
                    ("/", "Arama kutusuna git"),
                    ("Shift + ?", "Klavye kısayollarını göster"),
                ],
            ),
            ("Altyazılar", &[("c", "Altyazıları aç / kapat")]),
        ];
        let col = gtk::Box::new(gtk::Orientation::Vertical, 6);
        col.set_margin_top(20);
        col.set_margin_bottom(20);
        col.set_margin_start(24);
        col.set_margin_end(24);
        let head = gtk::Label::new(Some("Klavye kısayolları"));
        head.set_xalign(0.0);
        head.add_css_class("yt-page-title");
        col.append(&head);
        // One grid for every group, so the keys stand in one column.
        let grid = gtk::Grid::new();
        grid.set_column_spacing(48);
        grid.set_row_spacing(8);
        let mut row = 0;
        for (name, keys) in GROUPS {
            let h = gtk::Label::new(Some(name));
            h.set_xalign(0.0);
            h.set_margin_top(14);
            h.add_css_class("heading");
            grid.attach(&h, 0, row, 2, 1);
            row += 1;
            for (k, d) in keys.iter() {
                let kl = gtk::Label::new(Some(k));
                kl.set_xalign(0.0);
                kl.add_css_class("yt-kbd");
                let dl = gtk::Label::new(Some(d));
                dl.set_xalign(0.0);
                grid.attach(&dl, 0, row, 1, 1);
                grid.attach(&kl, 1, row, 1, 1);
                row += 1;
            }
        }
        col.append(&grid);
        let pop = gtk::Popover::new();
        pop.set_child(Some(&col));
        pop.set_has_arrow(false);
        pop.set_parent(&self.ui.stack);
        let w = self.ui.stack.width();
        pop.set_pointing_to(Some(&gdk::Rectangle::new(w / 2, 40, 1, 1)));
        pop.set_position(gtk::PositionType::Bottom);
        back_closes(&pop);
        pop.connect_closed(|p| p.unparent());
        pop.popup();
        log_line(json!({"event": "shortcuts-help"}));
    }

    fn minimize_web(self: &P) -> bool {
        // youtube.com's miniplayer, the video on its plane too: the holder is moved into the
        // mini box, and the plane follows it (plane.rs: the size watch is set up again on every
        // map, and the subsurface is filled and inset rather than given its natural size).
        let (view, id) = match self.web.borrow().as_ref() {
            Some(ws) if ws.ready && ws.error.is_none() => {
                if let Some(osd) = &ws.osd {
                    osd.set_watch(false);
                }
                (ws.view.clone(), ws.video_id.clone())
            }
            _ => return false,
        };
        // As for full screen: off its subsurface until the new size has settled.
        if plane::enabled() {
            plane::suspend(400);
        }
        detach_view(&view);
        self.ui.mini_box.append(&plane::outer(&view));
        self.set_mini_title(&id);
        self.ui.mini.set_visible(true);
        self.ui.window.set_title(Some("YuTube"));
        self.refresh_recents();
        self.ui.stack.set_visible_child_name("empty");
        self.ui.home.set_visible(false);
        log_line(json!({"event": "mini", "on": true, "video_id": id}));
        true
    }

    fn set_mini_title(&self, id: &str) {
        let t = self.titles.borrow().get(id).cloned().or_else(|| {
            self.follow_videos
                .borrow()
                .iter()
                .find(|v| v.video_id == id)
                .map(|v| v.title.clone())
        });
        self.ui
            .mini_title
            .set_label(&t.unwrap_or_else(|| id.to_string()));
    }

    /// Mini oynatıcıyı tam görünüme geri al (aynı web süreci, oynatma kesilmez).
    fn expand_web(self: &P) {
        let Some((view, osd)) = self.web.borrow().as_ref().map(|w| (w.view.clone(), w.osd.clone())) else {
            self.ui.mini.set_visible(false);
            return;
        };
        if plane::enabled() {
            plane::suspend(400);
        }
        detach_view(&view);
        self.ui.web_box.append(&plane::outer(&view));
        self.ui.mini.set_visible(false);
        self.ui.window.set_title(Some("YouTube — YuTube"));
        self.ui.stack.set_visible_child_name("web");
        self.ui.home.set_visible(true);
        if let Some(osd) = osd {
            osd.set_watch(true);
        }
        view.grab_focus();
        log_line(json!({"event": "mini", "on": false}));
    }

    fn clear_comments(&self) {
        while let Some(r) = self.ui.comments_list.first_child() {
            self.ui.comments_list.remove(&r);
        }
        self.ui.comments_scroll.set_visible(false);
        self.comments_gen.set(self.comments_gen.get() + 1);
    }

    /// Açık videonun yorumları (en alakalı 20 üst yorum, düz metin). Yalnız kullanıcı basınca.
    fn load_comments(self: &P) {
        if self.acct_needs_refresh() {
            return self.acct_refresh_then(Box::new(|p| p.load_comments()));
        }
        let Some(vid) = self.web.borrow().as_ref().map(|w| w.video_id.clone()) else {
            return;
        };
        if self.acct.borrow().phase != AcctPhase::Connected {
            self.ui
                .web_status
                .set_label("Yorumları okumak için başlangıç sayfasından Google ile bağlanın.");
            return;
        }
        self.clear_comments();
        let cg = self.comments_gen.get();
        let Some((msg, gen, cancel)) = self.acct_get(&account::comments_url(&self.acct_ep, &vid))
        else {
            return;
        };
        self.ui.web_status.set_label("Yorumlar yükleniyor…");
        log_line(json!({"event": "comments-open", "gen": gen}));
        let session = self.acct_session();
        let me = self.clone();
        glib::spawn_future_local(async move {
            let r = session
                .send_and_read_future(&msg, glib::Priority::DEFAULT)
                .await;
            let current = me
                .web
                .borrow()
                .as_ref()
                .map(|w| w.video_id == vid)
                .unwrap_or(false);
            if me.acct.borrow().gen != gen
                || me.comments_gen.get() != cg
                || cancel.is_cancelled()
                || !current
            {
                log_line(json!({"event": "acct-stale-ignored", "what": "comments"}));
                return;
            }
            let status = glib::translate::IntoGlib::into_glib(msg.status()) as u32;
            match r
                .map_err(|e| account::ApiError::Other(e.message().to_string()))
                .and_then(|b| account::parse_comments(status, &b))
            {
                Ok((cs, bad)) => {
                    log_line(json!({"event": "comments", "results": cs.len(), "skipped": bad}));
                    for c in &cs {
                        let row = gtk::Box::new(gtk::Orientation::Vertical, 2);
                        row.set_margin_start(10);
                        row.set_margin_end(10);
                        row.set_margin_top(6);
                        row.set_margin_bottom(6);
                        let mut head = c.author.clone();
                        if c.likes > 0 {
                            head += &format!(" · {} beğeni", c.likes);
                        }
                        if c.replies > 0 {
                            head += &format!(" · {} yanıt", c.replies);
                        }
                        let h = gtk::Label::new(Some(&head));
                        h.set_xalign(0.0);
                        h.add_css_class("dim-label");
                        let t = gtk::Label::new(Some(&c.text));
                        t.set_xalign(0.0);
                        t.set_wrap(true);
                        t.set_wrap_mode(gtk::pango::WrapMode::WordChar);
                        t.set_selectable(true);
                        row.append(&h);
                        row.append(&t);
                        me.ui.comments_list.append(&row);
                    }
                    me.ui.comments_scroll.set_visible(true);
                    me.ui.web_status.set_label(&if cs.is_empty() {
                        "Bu videoda yorum yok.".to_string()
                    } else {
                        format!("Yorumlar: en alakalı {} yorum (okuma)", cs.len())
                    });
                }
                Err(account::ApiError::Expired) => me.acct_expired(),
                Err(account::ApiError::Other(m)) => {
                    log_line(
                        json!({"event": "comments-error", "status": status, "reason": m.rsplit_once('(').map(|x| x.1.trim_end_matches(')').to_string())}),
                    );
                    let msg = if m.contains("insufficientPermissions") {
                        "⚠ Yorumlar için geniş YouTube izni gerekiyor: başlangıç sayfasında “İzni genişlet…”.".to_string()
                    } else {
                        format!("⚠ Yorumlar alınamadı: {m}")
                    };
                    me.ui.web_status.set_label(&msg);
                }
            }
        });
    }

    /// Kullanıcı "Otomatik sıradaki"yi açtıysa: bitince sıranın başını aynı oynatıcıda yükle.
    fn auto_next(self: &P) {
        let w = {
            let mut q = self.queue.borrow_mut();
            if q.is_empty() {
                return;
            }
            q.remove(0)
        };
        if self.web.borrow().as_ref().is_some_and(|ws| ws.native_watch) {
            self.open_web(w, "auto-next");
            self.refresh_queue();
            return;
        }
        let view = {
            let mut b = self.web.borrow_mut();
            let Some(ws) = b.as_mut() else { return };
            ws.video_id = w.video_id.clone();
            ws.url = w.canonical();
            ws.state = -1;
            ws.t = 0.0;
            ws.view.clone()
        };
        // Kimlik youtube.rs'de [A-Za-z0-9_-]{11} olarak doğrulandı.
        let js = format!(
            "++captionRequest;captionsOn=false;captionsPending=false;player.loadVideoById({{videoId:'{}',startSeconds:{}}}); true",
            w.video_id,
            w.start_s.unwrap_or(0)
        );
        view.evaluate_javascript(&js, None, None, gio::Cancellable::NONE, |r| {
            log_line(json!({"event": "auto-next-load", "ok": r.is_ok()}))
        });
        self.clear_comments();
        log_line(
            json!({"event": "auto-next-open", "video_id": w.video_id, "start_s": w.start_s, "left": self.queue_ids()}),
        );
        self.refresh_queue();
        self.set_mini_title(&w.video_id);
        self.vinfo_load();
        self.ui.web_status.remove_css_class("error");
        self.ui
            .web_status
            .set_label(&format!("Otomatik sıradaki: {}", w.short()));
    }

    /// Web medyasını sonlandır: web sürecini kapat ve görünümü kaldır (ses ve video biter).
    fn stop_web(&self, why: &str) {
        let Some(ws) = self.web.borrow_mut().take() else {
            return;
        };
        self.leave_web_fullscreen(&ws.view, ws.native_watch);
        ws.view.terminate_web_process();
        detach_view(&ws.view);
        self.ui.mini.set_visible(false);
        self.clear_comments();
        self.vinfo_reset();
        log_line(
            json!({"event": "web-stopped", "why": why, "video_id": ws.video_id, "last_state": ws.state, "last_t": ws.t, "ready": ws.ready}),
        );
    }

    fn web_error(&self, msg: &str, code: Option<i64>) {
        if let Some(ws) = self.web.borrow_mut().as_mut() {
            ws.error = Some(code.unwrap_or(-1));
            if let Some(osd) = &ws.osd {
                osd.set_ready(false);
            }
        }
        self.ui.web_status.add_css_class("error");
        self.ui.web_status.set_label(msg);
        log_line(json!({"event": "web-error-shown", "code": code, "message": msg}));
    }

    fn on_web_message(self: &P, text: &str) {
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let ev = v["ev"].as_str().unwrap_or("").to_string();
        if ev == "watch-fullscreen" {
            let view = self.web.borrow().as_ref()
                .filter(|ws| ws.native_watch && ws.ready)
                .map(|ws| ws.view.clone());
            if let Some(view) = view {
                self.toggle_web_fullscreen(&view);
            }
            return;
        }
        if ev == "watch-route" {
            let Some((view, url, video_id)) = self.web.borrow().as_ref()
                .filter(|w| w.native_watch)
                .map(|w| (w.view.clone(), w.url.clone(), w.video_id.clone()))
            else {
                return;
            };
            let uri = view.uri().unwrap_or_default();
            if uri.starts_with("https://www.youtube.com/watch?") {
                if let Ok(w) = youtube::parse(&uri) {
                    if w.video_id != video_id && Some(w.video_id.as_str()) == v["id"].as_str() {
                        self.open_web(w, "native-next");
                    }
                }
            } else if uri.starts_with("https://www.youtube.com/") {
                view.load_uri(&url);
            }
            return;
        }
        if ev == "vbox" {
            if let (Some(w), Some(h), Some(f)) = (v["w"].as_i64(), v["h"].as_i64(), vbox_file()) {
                if (16..=8192).contains(&w) && (16..=8192).contains(&h) {
                    let tmp = f.with_extension("tmp");
                    if std::fs::write(&tmp, format!("{w} {h}\n")).is_ok() {
                        let _ = std::fs::rename(&tmp, &f);
                    }
                    log_line(json!({"event": "video-box", "w": w, "h": h}));
                }
            }
            return;
        }
        if ev == "osd" {
            log_line(json!({"event": "osd", "shown": v["shown"], "bar": v["bar"]}));
            return;
        }
        if ev == "vrect" {
            let r: Vec<f64> = v["r"]
                .as_str()
                .unwrap_or("")
                .split(',')
                .filter_map(|x| x.parse().ok())
                .collect();
            if r.len() == 4 {
                if let Some(bar_width) = v["barWidth"].as_f64() {
                    log_line(json!({"event":"native-player-layout","rect":r,"bar_width":bar_width}));
                }
                let zoom = self
                    .web
                    .borrow()
                    .as_ref()
                    .map(|w| w.view.zoom_level())
                    .unwrap_or(1.0);
                plane::set_rect([r[0] * zoom, r[1] * zoom, r[2] * zoom, r[3] * zoom]);
            }
            return;
        }
        if ev == "vq" {
            log_line(
                json!({"event": "video-quality", "vt": v["vt"], "w": v["w"], "h": v["h"],
                "total": v["total"], "dropped": v["dropped"]}),
            );
            return;
        }
        let (state, t) = (v["state"].as_i64(), v["t"].as_f64());
        let mut status = None;
        {
            let mut w = self.web.borrow_mut();
            let Some(ws) = w.as_mut() else { return };
            if let Some(t) = t {
                ws.t = t;
            }
            match ev.as_str() {
                "ready" => {
                    ws.ready = true;
                    if let Some(osd) = &ws.osd {
                        osd.set_ready(ws.error.is_none());
                    }
                    status =
                        Some("Hazır — oynatmak için oynatıcıdaki ▶ düğmesine basın".to_string());
                }
                "state" | "tick" => {
                    if let Some(osd) = &ws.osd {
                        osd.update(&v);
                    }
                    if let Some(s) = state {
                        let changed = s != ws.state;
                        ws.state = s;
                        if changed || s == 1 {
                            status = match s {
                                1 => Some(format!("Oynatılıyor {}", fmt_time((ws.t * 1e9) as u64))),
                                2 => Some("Duraklatıldı".into()),
                                0 => Some(match self.queue.borrow().first() {
                                    Some(n) => format!("Bitti — sıradaki: {} (açmak için “Sıradaki” düğmesine basın)", n.short()),
                                    None => "Bitti".into(),
                                }),
                                3 => Some("Arabelleğe alınıyor…".into()),
                                _ => None,
                            };
                        }
                    }
                }
                _ => {}
            }
            if ws.error.is_some() {
                status = None;
            }
        }
        if ev != "tick" || state == Some(1) {
            log_line(
                json!({"event": "web-player", "ev": ev, "state": state, "t": t, "code": v["code"].as_i64(),
                    "muted": v["muted"], "duration": v["duration"], "volume": v["volume"],
                    "rate": v["rate"], "rates": v["rates"], "cc": v["cc"]}),
            );
        }
        let ended = matches!(ev.as_str(), "state" | "tick") && state == Some(0);
        if ended && self.ui.web_auto.is_active() && self.queue.borrow().is_empty() {
            let cur = self.web.borrow().as_ref().map(|w| w.video_id.clone());
            let next = self
                .side_ids
                .borrow()
                .iter()
                .find(|i| Some(*i) != cur.as_ref())
                .cloned();
            if let Some(w) =
                next.and_then(|n| youtube::parse(&format!("https://youtu.be/{n}")).ok())
            {
                self.queue.borrow_mut().push(w);
            }
        }
        if ended && self.ui.web_auto.is_active() && !self.queue.borrow().is_empty() {
            let last = self.web.borrow().as_ref().map(|w| w.video_id.clone());
            if self.auto_last.borrow().as_ref() != last.as_ref() {
                *self.auto_last.borrow_mut() = last;
                self.auto_next();
                return;
            }
        }
        match ev.as_str() {
            "error" => self.web_error(
                &web_error_text(v["code"].as_i64().unwrap_or(-1)),
                v["code"].as_i64(),
            ),
            "cc" => {
                log_line(json!({"event": "web-cc", "on": v["on"].as_bool(), "lang": v["lang"].as_str(), "tracks": v["tracks"].as_u64()}));
                self.ui.web_status.set_label(&match (v["on"].as_bool(), v["lang"].as_str()) {
                    (Some(true), Some(l)) => format!("Altyazılar açık ({l})"),
                    (Some(false), _) => "Altyazılar kapalı".to_string(),
                    _ => "Bu videoda altyazı yok".to_string(),
                });
            }
            "rate" => {
                if let Some(r) = v["rate"].as_f64() {
                    self.ui.web_status.set_label(&format!("Oynatma hızı: {r}x"));
                }
            }
            "api-load-error" => self.web_error(
                "⚠ YouTube oynatıcı arabirimi yüklenemedi (ağ?). Tarayıcıda açabilirsiniz.",
                None,
            ),
            _ => {
                if let Some(st) = status {
                    self.ui.web_status.remove_css_class("error");
                    self.ui.web_status.set_label(&st);
                }
            }
        }
    }

    fn web_tick(&self) {
        let timed_out = {
            let w = self.web.borrow();
            match w.as_ref() {
                Some(ws) => {
                    !ws.ready
                        && ws.error.is_none()
                        && glib::monotonic_time() / 1000 - ws.opened_ms > WEB_READY_TIMEOUT_MS
                }
                None => false,
            }
        };
        if timed_out {
            self.web_error("⚠ Oynatıcı 25 sn içinde yüklenemedi (ağ bağlantısını kontrol edin). Tarayıcıda açabilirsiniz.", None);
        }
    }

    /// Sistem tarayıcısında aç (GIO; kabuk yok). Durum her iki sayfanın satırına da yazılır.
    fn launch_in_browser(self: &P, url: String, via: &str) {
        log_line(json!({"event": "browser-open", "via": via, "url": url}));
        let show = |p: &P, msg: &str, err: bool| {
            for l in [&p.ui.yt_status, &p.ui.web_status] {
                l.remove_css_class("error");
                l.remove_css_class("success");
                l.add_css_class(if err { "error" } else { "success" });
                l.set_label(msg);
            }
        };
        if std::env::var_os("YUTUBE_URI_LAUNCH_DRYRUN").is_some() {
            show(self, &format!("(deneme kipi, açılmadı) {url}"), false);
            log_line(json!({"event": "yt-launch-dryrun", "url": url}));
            return;
        }
        let ctx = gtk::prelude::WidgetExt::display(&self.ui.window).app_launch_context();
        ctx.connect_launched(move |_, info, data| {
            let pid = glib::VariantDict::new(Some(data)).lookup::<i32>("pid").ok().flatten();
            log_line(json!({"event": "yt-launched", "app_id": info.id().map(|s| s.to_string()), "app_name": info.name().to_string(), "pid": pid}));
        });
        let me = self.clone();
        glib::spawn_future_local(async move {
            let r = gio::AppInfo::launch_default_for_uri_future(&url, Some(&ctx)).await;
            match &r {
                Ok(()) => show(
                    &me,
                    &format!("Tarayıcıda açıldı (YuTube içinde oynatılmıyor): {url}"),
                    false,
                ),
                Err(e) => show(&me, &format!("⚠ Tarayıcı açılamadı: {e}"), true),
            }
            log_line(
                json!({"event": "yt-launch-result", "url": url, "ok": r.is_ok(), "error": r.err().map(|e| e.to_string())}),
            );
        });
    }

    fn choose_file(self: &P) {
        let dialog = gtk::FileDialog::builder()
            .title("Video dosyası aç")
            .modal(true)
            .build();
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("WebM / Matroska"));
        for p in ["*.webm", "*.mkv"] {
            filter.add_pattern(p);
        }
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        dialog.set_filters(Some(&filters));
        // Son açılan (hâlâ var olan) dosyanın klasöründe başla; yoksa örnek klasörü.
        let folder = self
            .recents
            .borrow()
            .iter()
            .find(|r| r.path.is_file())
            .and_then(|r| r.path.parent().map(|d| d.to_path_buf()))
            .or_else(samples_dir);
        if let Some(d) = folder {
            dialog.set_initial_folder(Some(&gio::File::for_path(&d)));
        }
        let me = self.clone();
        dialog.open(Some(&self.ui.window), gio::Cancellable::NONE, move |r| {
            match r {
                Ok(f) => {
                    log_line(json!({"event": "file-dialog-result", "ok": true, "uri": f.uri().to_string(), "path": f.path()}));
                    match f.path() {
                        Some(path) => me.open(path, "file-dialog"),
                        None => me.show_error(&format!("Seçilen öğe yerel bir dosya değil: {}", f.uri())),
                    }
                }
                Err(e) => {
                    let dismissed = e.matches(gtk::DialogError::Dismissed)
                        || e.matches(gtk::DialogError::Cancelled)
                        || e.message() == "No file selected";
                    log_line(json!({"event": "file-dialog-result", "ok": false, "dismissed": dismissed, "error": e.to_string()}));
                    if !dismissed {
                        me.show_error(&format!("Dosya penceresi açılamadı: {e}"));
                    }
                }
            }
        });
    }

    fn save_window_png(&self, path: &std::path::Path) -> Result<(), String> {
        let w = &self.ui.window;
        let paintable = gtk::WidgetPaintable::new(Some(w));
        let snap = gtk::Snapshot::new();
        paintable.snapshot(&snap, w.width() as f64, w.height() as f64);
        let node = snap.to_node().ok_or("boş render düğümü")?;
        let renderer = w
            .native()
            .and_then(|n| n.renderer())
            .ok_or("renderer yok")?;
        renderer
            .render_texture(node, None)
            .save_to_png(path)
            .map_err(|e| e.to_string())
    }

    /// Widget'ın penceredeki noktası (mantıksal piksel). Tam ekranda pencere çıkışın başında.
    fn point_of(&self, w: &impl IsA<gtk::Widget>, fx: f32, fy: f32) -> Option<(f64, f64)> {
        let w = w.as_ref();
        let p = w.compute_point(
            &self.ui.window,
            &gtk::graphene::Point::new(w.width() as f32 * fx, w.height() as f32 * fy),
        )?;
        Some((p.x() as f64, p.y() as f64))
    }
}

/// Klavye: odaktaki denetim ve metin alanı önce gelir.
/// Odak, YouTube oynatıcısı dışındaki bir web sayfasında mı (Google giriş sayfası)? O zaman tuşlar
/// (Geri ve Ana menü dışında) sayfaya aittir: e-posta, şifre, Enter.
fn focus_in_other_web(p: &P) -> bool {
    let Some(f) = gtk::prelude::GtkWindowExt::focus(&p.ui.window) else {
        return false;
    };
    let view = if f.type_().is_a(webkit::WebView::static_type()) {
        Some(f)
    } else {
        f.ancestor(webkit::WebView::static_type())
    };
    let Some(view) = view else { return false };
    match p.web.borrow().as_ref() {
        Some(w) => view != *w.view.upcast_ref::<gtk::Widget>(),
        None => true,
    }
}

/// Material Design icons (Apache License 2.0), 24×24 path data. Drawn by GSK itself: the
/// runtime's gdk-pixbuf has no SVG loader registered, so themed SVG icons do not load.
mod ico {
    pub const MENU: &str = "M3 18h18v-2H3v2zm0-5h18v-2H3v2zm0-7v2h18V6H3z";
    pub const SEARCH: &str = "M15.5 14h-.79l-.28-.27C15.41 12.59 16 11.11 16 9.5 16 5.91 13.09 3 9.5 3S3 5.91 3 9.5 5.91 16 9.5 16c1.61 0 3.09-.59 4.23-1.57l.27.28v.79l5 4.99L20.49 19l-4.99-5zm-6 0C7.01 14 5 11.99 5 9.5S7.01 5 9.5 5 14 7.01 14 9.5 11.99 14 9.5 14z";
    pub const HOME: &str = "M12 5.69l5 4.5V18h-2v-6H9v6H7v-7.81l5-4.5M12 3L2 12h3v8h6v-6h2v6h6v-8h3L12 3z";
    pub const SUBS: &str = "M20 8H4V6h16v2zm-2-6H6v2h12V2zm4 10v8c0 1.1-.9 2-2 2H4c-1.1 0-2-.9-2-2v-8c0-1.1.9-2 2-2h16c1.1 0 2 .9 2 2zm-2 0H4v8h16v-8zm-10 7l6-3-6-3v6z";
    pub const YOU: &str = "M12 2C6.48 2 2 6.48 2 12s4.48 10 10 10 10-4.48 10-10S17.52 2 12 2zM7.07 18.28c.43-.9 3.05-1.78 4.93-1.78s4.51.88 4.93 1.78C15.57 19.36 13.86 20 12 20s-3.57-.64-4.93-1.72zm11.29-1.45c-1.43-1.74-4.9-2.33-6.36-2.33s-4.93.59-6.36 2.33C4.62 15.49 4 13.82 4 12c0-4.41 3.59-8 8-8s8 3.59 8 8c0 1.82-.62 3.49-1.64 4.83zM12 6c-1.94 0-3.5 1.56-3.5 3.5S10.06 13 12 13s3.5-1.56 3.5-3.5S13.94 6 12 6zm0 5c-.83 0-1.5-.67-1.5-1.5S11.17 8 12 8s1.5.67 1.5 1.5S12.83 11 12 11z";
    pub const HISTORY: &str = "M13 3c-4.97 0-9 4.03-9 9H1l3.89 3.89.07.14L9 12H6c0-3.87 3.13-7 7-7s7 3.13 7 7-3.13 7-7 7c-1.93 0-3.68-.79-4.94-2.06l-1.42 1.42C8.27 19.99 10.51 21 13 21c4.97 0 9-4.03 9-9s-4.03-9-9-9zm-1 5v5l4.28 2.54.72-1.21-3.5-2.08V8H12z";
    pub const PLAYLISTS: &str = "M3 10h11v2H3zm0-4h11v2H3zm0 8h7v2H3zm13-1v8l6-4z";
    pub const CLOCK: &str = "M11.99 2C6.47 2 2 6.48 2 12s4.47 10 9.99 10C17.52 22 22 17.52 22 12S17.52 2 11.99 2zM12 20c-4.42 0-8-3.58-8-8s3.58-8 8-8 8 3.58 8 8-3.58 8-8 8zm.5-13H11v6l5.25 3.15.75-1.23-4.5-2.67z";
    pub const LIKE: &str = "M9 21h9c.83 0 1.54-.5 1.84-1.22l3.02-7.05c.09-.23.14-.47.14-.73v-2c0-1.1-.9-2-2-2h-6.31l.95-4.57.03-.32c0-.41-.17-.79-.44-1.06L14.17 1 7.58 7.59C7.22 7.95 7 8.45 7 9v10c0 1.1.9 2 2 2zM9 9l4.34-4.34L12 10h9v2l-3 7H9V9zM1 9h4v12H1z";
    pub const DISLIKE: &str = "M15 3H6c-.83 0-1.54.5-1.84 1.22l-3.02 7.05c-.09.23-.14.47-.14.73v2c0 1.1.9 2 2 2h6.31l-.95 4.57-.03.32c0 .41.17.79.44 1.06L9.83 23l6.59-6.59c.36-.36.58-.86.58-1.41V5c0-1.1-.9-2-2-2zm0 12l-4.34 4.34L12 14H3v-2l3-7h9v10zm4-12h4v12h-4z";
    pub const CHANNELS: &str = "M16 11c1.66 0 2.99-1.34 2.99-3S17.66 5 16 5c-1.66 0-3 1.34-3 3s1.34 3 3 3zm-8 0c1.66 0 2.99-1.34 2.99-3S9.66 5 8 5C6.34 5 5 6.34 5 8s1.34 3 3 3zm0 2c-2.33 0-7 1.17-7 3.5V19h14v-2.5c0-2.33-4.67-3.5-7-3.5zm8 0c-.29 0-.62.02-.97.05 1.16.84 1.97 1.97 1.97 3.45V19h6v-2.5c0-2.33-4.67-3.5-7-3.5z";
    pub const BOOKMARK: &str = "M17 3H7c-1.1 0-1.99.9-1.99 2L5 21l7-3 7 3V5c0-1.1-.9-2-2-2zm0 15l-5-2.18L7 18V5h10v13z";
    pub const LOCAL: &str = "M4 6H2v14c0 1.1.9 2 2 2h14v-2H4V6zm16-4H8c-1.1 0-2 .9-2 2v12c0 1.1.9 2 2 2h12c1.1 0 2-.9 2-2V4c0-1.1-.9-2-2-2zm0 14H8V4h12v12zM12 5.5v9l6-4.5z";
    pub const MORE: &str = "M12 8c1.1 0 2-.9 2-2s-.9-2-2-2-2 .9-2 2 .9 2 2 2zm0 2c-1.1 0-2 .9-2 2s.9 2 2 2 2-.9 2-2-.9-2-2-2zm0 6c-1.1 0-2 .9-2 2s.9 2 2 2 2-.9 2-2-.9-2-2-2z";
    pub const MORE_H: &str = "M6 10c-1.1 0-2 .9-2 2s.9 2 2 2 2-.9 2-2-.9-2-2-2zm12 0c-1.1 0-2 .9-2 2s.9 2 2 2 2-.9 2-2-.9-2-2-2zm-6 0c-1.1 0-2 .9-2 2s.9 2 2 2 2-.9 2-2-.9-2-2-2z";
    pub const SHARE: &str = "M14 9V5l7 7-7 7v-4.1c-5 0-8.5 1.6-11 5.1 1-5 4-10 11-11z";
    pub const QUEUE: &str = "M14 10H3v2h11v-2zm0-4H3v2h11V6zm4 8v-4h-2v4h-4v2h4v4h2v-4h4v-2h-4zM3 16h7v-2H3v2z";
    // Material Design icons (Apache 2.0): music_note, sensors, videogame_asset.
    pub const MUSIC: &str = "M12 3v10.55c-.59-.34-1.27-.55-2-.55-2.21 0-4 1.79-4 4s1.79 4 4 4 4-1.79 4-4V7h4V3h-6z";
    pub const LIVE: &str = "M7.76 16.24C6.67 15.16 6 13.66 6 12s.67-3.16 1.76-4.24l1.42 1.42C8.45 9.9 8 10.9 8 12c0 1.1.45 2.1 1.17 2.83l-1.41 1.41zm8.48 0C17.33 15.16 18 13.66 18 12s-.67-3.16-1.76-4.24l-1.42 1.42C15.55 9.9 16 10.9 16 12c0 1.1-.45 2.1-1.17 2.83l1.41 1.41zM12 10c-1.1 0-2 .9-2 2s.9 2 2 2 2-.9 2-2-.9-2-2-2zm8 2c0 2.21-.9 4.21-2.35 5.65l1.42 1.42C20.88 17.26 22 14.76 22 12s-1.12-5.26-2.93-7.07l-1.42 1.42C19.1 7.79 20 9.79 20 12zM6.35 6.35L4.93 4.93C3.12 6.74 2 9.24 2 12s1.12 5.26 2.93 7.07l1.42-1.42C4.9 16.21 4 14.21 4 12s.9-4.21 2.35-5.65z";
    pub const GAMING: &str = "M21 6H3c-1.1 0-2 .9-2 2v8c0 1.1.9 2 2 2h18c1.1 0 2-.9 2-2V8c0-1.1-.9-2-2-2zm0 10H3V8h18v8zM6 15h2v-2h2v-2H8V9H6v2H4v2h2v2zm8.5-1a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3zm4-3a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3z";
    pub const CHEVRON: &str = "M10 6L8.59 7.41 13.17 12l-4.58 4.59L10 18l6-6z";
    pub const ACCOUNT: &str = "M12 12c2.21 0 4-1.79 4-4s-1.79-4-4-4-4 1.79-4 4 1.79 4 4 4zm0 2c-2.67 0-8 1.34-8 4v2h16v-2c0-2.66-5.33-4-8-4z";
}

thread_local! {
    static ICONS: RefCell<std::collections::HashMap<&'static str, Option<gdk::Texture>>> =
        RefCell::new(std::collections::HashMap::new());
}

/// One icon as an image of `size` logical pixels, light on YouTube's dark page. The path is
/// drawn once (at 4× for any output scale) and the texture shared.
fn icon(path: &'static str, size: i32) -> gtk::Image {
    let tex = ICONS.with(|m| {
        m.borrow_mut()
            .entry(path)
            .or_insert_with(|| {
                let p = gtk::gsk::Path::parse(path).ok()?;
                let snap = gtk::Snapshot::new();
                snap.scale(4.0, 4.0);
                snap.append_fill(
                    &p,
                    gtk::gsk::FillRule::Winding,
                    &gdk::RGBA::new(0.945, 0.945, 0.945, 1.0),
                );
                let node = snap.to_node()?;
                let r = gtk::gsk::CairoRenderer::new();
                r.realize(None::<&gdk::Surface>).ok()?;
                let t = r.render_texture(
                    &node,
                    Some(&gtk::graphene::Rect::new(0.0, 0.0, 96.0, 96.0)),
                );
                r.unrealize();
                Some(t)
            })
            .clone()
    });
    let img = gtk::Image::new();
    img.set_pixel_size(size);
    img.add_css_class("yt-icon");
    if let Some(t) = tex {
        img.set_paintable(Some(&t));
    }
    img
}

/// A flat button with one of the icons.
fn icon_button(path: &'static str, size: i32, tip: &str) -> gtk::Button {
    let b = gtk::Button::new();
    b.set_child(Some(&icon(path, size)));
    b.set_tooltip_text(Some(tip));
    b.add_css_class("flat");
    b.add_css_class("yt-icon-btn");
    b
}

/// A loaded image into a picture (as it is) or an image (at its pixel size).
fn set_texture(w: &gtk::Widget, t: &gdk::Texture) {
    if let Some(p) = w.downcast_ref::<gtk::Picture>() {
        p.set_paintable(Some(t));
    } else if let Some(i) = w.downcast_ref::<gtk::Image>() {
        i.set_paintable(Some(t));
    }
}

/// youtube.com's watch page sidebar width for a window (kevlar.js `NAP`, with the values its
/// ytcfg sends today: kevlar_watch_two_column_width_threshold 1000, kevlar_watch_secondary_width
/// 402, kevlar_watch_sidebar_width_percentage 0.275, kevlar_watch_page_horizontal_margin 16,
/// kevlar_watch_page_columns_top_padding 12, kevlar_watch_flexy_metadata_height 48,
/// kevlar_watch_sidebar_min_width 320, kevlar_watch_secondary_max_width 700,
/// web_watch_secondary_max_width_percent 0.35). The rest of the width is the player's column.
fn watch_sidebar_width(w: i32, h: i32) -> i32 {
    if w <= 0 || h <= 0 {
        return 0;
    }
    let (w, h) = (f64::from(w), f64::from(h));
    if w < 1000.0 {
        return 402;
    }
    let b = w * 0.275;
    let f = b + (w - (b + 3.0 * 16.0 + (h - (56.0 + 12.0 + 48.0)) / 0.5625)).max(0.0);
    f.max(320.0).min(700.0).min(w * 0.35).round() as i32
}

/// A card's statistics as youtube.com writes them next to the channel: "▷ 287 B" for the
/// views (the word dropped, the count as sent) and the age, apart. Only what was sent.
fn stats_text(views: Option<&str>, age: Option<&str>) -> String {
    let views = views.map(|v| {
        [" görüntüleme", " görüntülenme", " views"]
            .iter()
            .find_map(|s| v.strip_suffix(s))
            .map_or_else(|| v.to_string(), |n| format!("▷ {n}"))
    });
    [views.as_deref(), age]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("  ")
}

/// The line under a card's title: the channel, then its statistics.
fn meta_line(channel: &str, stats: &str) -> String {
    [channel, stats]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("   ")
}

/// The nearest widget above `w` with the CSS class.
fn class_ancestor(w: &gtk::Widget, class: &str) -> Option<gtk::Widget> {
    let mut p = w.parent();
    while let Some(x) = p {
        if x.has_css_class(class) {
            return Some(x);
        }
        p = x.parent();
    }
    None
}

/// The first widget under `w` (itself included) with the style class `class`.
fn find_class(w: &gtk::Widget, class: &str) -> Option<gtk::Widget> {
    if w.has_css_class(class) {
        return Some(w.clone());
    }
    let mut c = w.first_child();
    while let Some(x) = c {
        if let Some(f) = find_class(&x, class) {
            return Some(f);
        }
        c = x.next_sibling();
    }
    None
}

/// A menu (popover) is a surface of its own: the window's keys do not see what is pressed in
/// it. The remote's Back closes it, as Esc does, and presses nothing.
fn back_closes(pop: &gtk::Popover) {
    let keys = gtk::EventControllerKey::new();
    let p = pop.downgrade();
    keys.connect_key_pressed(move |_, key, code, _| {
        let back = key == gdk::Key::Back || code == 166 || code == 182 || key == gdk::Key::Escape;
        match p.upgrade() {
            Some(p) if back => {
                p.popdown();
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        }
    });
    pop.add_controller(keys);
}

/// The button a grid card opens with (watch, open, next page): never its queue button.
fn card_button(card: &gtk::Widget) -> Option<gtk::Button> {
    find_class(card, "yt-card").and_then(|w| w.downcast::<gtk::Button>().ok())
}

/// Tanılama: odaktaki öğenin görünen metni (düğme etiketi ya da içindeki ilk etiket).
fn widget_text(w: &gtk::Widget) -> Option<String> {
    if let Some(b) = w.downcast_ref::<gtk::Button>() {
        if let Some(l) = b.label() {
            return Some(l.to_string());
        }
    }
    let mut stack = vec![w.clone()];
    while let Some(x) = stack.pop() {
        if let Some(l) = x.downcast_ref::<gtk::Label>() {
            if !l.label().is_empty() {
                return Some(l.label().to_string());
            }
        }
        let mut c = x.last_child();
        while let Some(y) = c {
            c = y.prev_sibling();
            stack.push(y);
        }
    }
    None
}

/// MediaBox'a dönüş: YUTUBE_HANDBACK verilmişse o komut (ör. mediabox-handback) çalıştırılır.
/// Masaüstünde değişken yoktur; en üst düzeyde Geri işlevsizdir.
fn handback() -> bool {
    let Some(cmd) = std::env::var_os("YUTUBE_HANDBACK") else {
        return false;
    };
    let ok = std::process::Command::new(cmd)
        .stdin(std::process::Stdio::null())
        .spawn()
        .is_ok();
    log_line(json!({"event": "handback", "spawned": ok}));
    ok
}

/// Kumanda tuşları (MediaBox IR haritası: KEY_OK, KEY_BACK, KEY_MENU, oynatma ve ses tuşları).
/// Tuş kodu evdev+8: KEY_OK 352 → 360, KEY_BACK 158 → 166, KEY_MENU 139 → 147.
fn remote_key(p: &P, key: gdk::Key, code: u32) -> glib::Propagation {
    use gdk::Key;
    let web = p.web.borrow().as_ref().map(|w| w.view.clone());
    let js = |v: &webkit::WebView, js: &str| {
        v.evaluate_javascript(
            &format!("try{{const player=document.getElementById('movie_player')||window.player;if(player){{{js}}}}}catch(e){{}}"),
            None,
            None,
            gio::Cancellable::NONE,
            |_| {},
        )
    };
    // MediaBox arayüzüyle aynı kural (mediabox-tv/src/input.rs): Geri = KEY_BACK, KEY_EXIT (TV
    // kumandasının CEC "Exit"i) ve Esc; Ana menü = KEY_HOMEPAGE, KEY_HOME, KEY_ROOT_MENU (CEC "Root
    // Menu"), KEY_MENU. Esc ve Home yalnız televizyonda ve metin kutusu dışında.
    let tv = std::env::var_os("YUTUBE_TV").is_some();
    let in_text = gtk::prelude::GtkWindowExt::focus(&p.ui.window)
        .map(|f| {
            (f.type_().is_a(gtk::Text::static_type())
                || f.ancestor(gtk::Entry::static_type()).is_some()
                || f.type_().is_a(gtk::TextView::static_type()))
                // The player's own view keeps a GtkTextView inside: not a text field.
                && f.ancestor(webkit::WebView::static_type()).is_none()
        })
        .unwrap_or(false);
    let back =
        key == Key::Back || code == 166 || code == 182 || (tv && !in_text && key == Key::Escape);
    let home = key == Key::HomePage
        || key == Key::AudioMedia
        || code == 147
        || code == 626
        || (tv && !in_text && key == Key::Home);
    // OK: XKB'de KEY_OK'un sembolü yok; YuTube'un kendi katmanı onu Return yapar (build-yutube.sh).
    // Odak video panelindeyse OK oynat/duraklat'tır; başka yerde GTK Return ile etkinleştirir.
    let ok = code == 360
        || key == Key::Select
        || ((key == Key::Return || key == Key::KP_Enter)
            && std::env::var_os("YUTUBE_TV").is_some()
            && gtk::prelude::GtkWindowExt::focus(&p.ui.window)
                .map(|f| f.type_().is_a(webkit::WebView::static_type()))
                .unwrap_or(false));
    // Televizyonda üst çubuk ile sayfa arasında oklarla geçiş: GTK üst çubuktan aşağı inmez.
    if std::env::var_os("YUTUBE_TV").is_some() && p.web_fs.borrow().is_none() {
        let focus = gtk::prelude::GtkWindowExt::focus(&p.ui.window);
        let in_header = focus
            .as_ref()
            .map(|f| f.ancestor(gtk::HeaderBar::static_type()).is_some())
            .unwrap_or(false);
        let first_nav = p.ui.nav.row_at_index(0);
        let on_first_nav = match (&focus, &first_nav) {
            (Some(f), Some(r)) => f == r.upcast_ref::<gtk::Widget>(),
            _ => false,
        };
        if key == Key::Down && in_header && web.is_none() {
            if let Some(r) = first_nav {
                r.grab_focus();
            }
            return glib::Propagation::Stop;
        }
        if key == Key::Up && on_first_nav {
            p.ui.search_entry.grab_focus();
            return glib::Propagation::Stop;
        }
    }
    // Kumandanın arama tuşu (KEY_SEARCH 217 → 225, XF86Search): arama kutusuna git.
    if key == Key::Search || code == 225 {
        if p.web_fs.borrow().is_none() {
            p.ui.search_entry.grab_focus();
            log_line(json!({"event": "remote", "key": "search"}));
        }
        return glib::Propagation::Stop;
    }
    if home {
        log_line(json!({"event": "remote", "key": "home"}));
        handback();
        return glib::Propagation::Stop;
    }
    if back {
        log_line(json!({"event": "remote", "key": "back"}));
        // An open menu (account, a card's ⋮, Save) closes first; Back never leaves the
        // application, nor presses anything, while one is up.
        if let Some(pop) = gtk::prelude::GtkWindowExt::focus(&p.ui.window)
            .and_then(|f| f.ancestor(gtk::Popover::static_type()))
            .and_then(|w| w.downcast::<gtk::Popover>().ok())
        {
            pop.popdown();
            return glib::Propagation::Stop;
        }
        if p.web_fs.borrow().is_some() {
            if let Some(v) = web {
                v.evaluate_javascript(
                    "document.fullscreenElement&&document.exitFullscreen()",
                    None,
                    None,
                    gio::Cancellable::NONE,
                    |_| {},
                );
                p.web_fullscreen(&v, false);
            }
        } else if p.ui.stack.visible_child_name().as_deref() != Some("empty") {
            // As leaving youtube.com's watch page: the video goes on in the miniplayer (when it
            // cannot, the page ends it).
            if !p.minimize_web() {
                p.go_home();
            }
        } else if web.is_some() {
            // The miniplayer up over the browsing page: Back closes it.
            p.go_home();
        } else {
            handback();
        }
        return glib::Propagation::Stop;
    }
    // Google giriş sayfası gibi oynatıcı dışı bir sayfada Geri ve Ana menü dışındaki her tuş sayfanındır.
    if focus_in_other_web(p) {
        return glib::Propagation::Proceed;
    }
    if ok {
        let focus = gtk::prelude::GtkWindowExt::focus(&p.ui.window);
        if focus.as_ref().is_some_and(|f| f.is::<webkit::WebView>())
            && p.web.borrow().as_ref().is_some_and(|ws| ws.native_watch)
        {
            return glib::Propagation::Proceed;
        }
        log_line(json!({"event": "remote", "key": "ok",
            "focus": focus.as_ref().map(|f| f.type_().name().to_string())}));
        match (focus, &web) {
            (Some(f), Some(v)) if f.type_().is_a(webkit::WebView::static_type()) => js(
                v,
                "if(player.getPlayerState()==1)player.pauseVideo();else player.playVideo();",
            ),
            (Some(f), _) => {
                f.activate();
            }
            _ => {}
        }
        return glib::Propagation::Stop;
    }
    if let Some(v) = &web {
        let action = match key {
            Key::AudioPlay | Key::AudioPause => {
                Some("if(player.getPlayerState()==1)player.pauseVideo();else player.playVideo();")
            }
            Key::AudioRaiseVolume => {
                Some("player.unMute();player.setVolume(Math.min(100,player.getVolume()+5));")
            }
            Key::AudioLowerVolume => Some("player.setVolume(Math.max(0,player.getVolume()-5));"),
            Key::AudioMute => Some("if(player.isMuted())player.unMute();else player.mute();"),
            _ => None,
        };
        if let Some(a) = action {
            js(v, a);
            return glib::Propagation::Stop;
        }
    }
    glib::Propagation::Proceed
}

fn handle_key(p: &P, key: gdk::Key, mods: gdk::ModifierType) -> glib::Propagation {
    use gdk::Key;
    let focus = gtk::prelude::GtkWindowExt::focus(&p.ui.window);
    let is = |t: glib::Type| {
        focus
            .as_ref()
            .map(|f| f.type_().is_a(t) || f.ancestor(t).is_some())
            .unwrap_or(false)
    };
    // WebKitWebView keeps a GtkTextView of its own inside (measured: the player's view focused
    // in the miniplayer reports it): that is the player, not a text field.
    let in_text = (is(gtk::Text::static_type())
        || is(gtk::Entry::static_type())
        || is(gtk::TextView::static_type()))
        && !is(webkit::WebView::static_type());
    let on_button = is(gtk::Button::static_type()) || is(gtk::MenuButton::static_type())
        || is(gtk::ListBoxRow::static_type());
    let on_scale = is(gtk::Scale::static_type());
    if in_text || focus_in_other_web(p) {
        return glib::Propagation::Proceed;
    }
    if is(webkit::WebView::static_type())
        && p.web.borrow().as_ref().is_some_and(|ws| ws.native_watch)
        && matches!(key, Key::space | Key::k | Key::K | Key::j | Key::J | Key::l | Key::L
            | Key::m | Key::M | Key::c | Key::C | Key::Left | Key::Right
            | Key::Up | Key::Down | Key::Home | Key::End | Key::less | Key::greater
            | Key::comma | Key::period | Key::_0 | Key::_1 | Key::_2 | Key::_3 | Key::_4
            | Key::_5 | Key::_6 | Key::_7 | Key::_8 | Key::_9)
    {
        return glib::Propagation::Proceed;
    }
    let has_video = p.pipeline().is_some();
    // youtube.com's keyboard shortcuts (support.google.com/youtube/answer/7631406) beyond the
    // embedded player's own set, through the IFrame API's documented functions.
    let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
    let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
    match key {
        // "/": the search box; "?" (Shift+/): the list of shortcuts.
        Key::slash => {
            p.ui.search_entry.grab_focus();
            return glib::Propagation::Stop;
        }
        Key::question => {
            p.shortcuts_help();
            return glib::Propagation::Stop;
        }
        _ => {}
    }
    let web_view = p.web.borrow().as_ref().map(|w| w.view.clone());
    if let Some(view) = &web_view {
        let digit = match key {
            Key::_0 | Key::KP_0 => Some(0),
            Key::_1 | Key::KP_1 => Some(1),
            Key::_2 | Key::KP_2 => Some(2),
            Key::_3 | Key::KP_3 => Some(3),
            Key::_4 | Key::KP_4 => Some(4),
            Key::_5 | Key::KP_5 => Some(5),
            Key::_6 | Key::KP_6 => Some(6),
            Key::_7 | Key::KP_7 => Some(7),
            Key::_8 | Key::KP_8 => Some(8),
            Key::_9 | Key::KP_9 => Some(9),
            _ => None,
        };
        let chapters = || {
            p.chapters
                .borrow()
                .iter()
                .map(|ms| format!("{}", *ms as f64 / 1000.0))
                .collect::<Vec<_>>()
                .join(",")
        };
        let js: Option<String> = match key {
            _ if digit.is_some() => Some(format!(
                "player.seekTo(player.getDuration()*{}/10,true);",
                digit.unwrap_or(0)
            )),
            Key::End => Some("player.seekTo(Math.max(0,player.getDuration()-1),true);".into()),
            // Chapters (as the help page words it): the next one's start, the previous one's start.
            Key::Right if ctrl => Some(format!(
                "var c=[{}],t=player.getCurrentTime();for(var i=0;i<c.length;i++)if(c[i]>t+0.5){{player.seekTo(c[i],true);break;}}",
                chapters()
            )),
            Key::Left if ctrl => Some(format!(
                "var c=[{}],t=player.getCurrentTime(),k=-1;for(var i=0;i<c.length;i++)if(c[i]<=t+0.5)k=i;if(k>0)player.seekTo(c[k-1],true);else if(k==0)player.seekTo(c[0],true);",
                chapters()
            )),
            // Rates: the neighbour in the player's own list (getAvailablePlaybackRates).
            Key::greater => Some(
                "var r=player.getAvailablePlaybackRates(),i=r.indexOf(player.getPlaybackRate());if(i>=0&&i<r.length-1)player.setPlaybackRate(r[i+1]);".into(),
            ),
            Key::less => Some(
                "var r=player.getAvailablePlaybackRates(),i=r.indexOf(player.getPlaybackRate());if(i>0)player.setPlaybackRate(r[i-1]);".into(),
            ),
            // One frame while paused. The IFrame API does not tell the frame rate: 1/30 s.
            Key::period => Some(
                "if(player.getPlayerState()==2)player.seekTo(player.getCurrentTime()+1/30,true);".into(),
            ),
            Key::comma => Some(
                "if(player.getPlayerState()==2)player.seekTo(Math.max(0,player.getCurrentTime()-1/30),true);".into(),
            ),
            Key::c | Key::C if !shift => Some("toggleCaptions();".into()),
            Key::AudioStop => Some("player.stopVideo();".into()),
            _ => None,
        };
        if let Some(js) = js {
            view.evaluate_javascript(
                &format!("try{{const player=document.getElementById('movie_player')||window.player;if(player){{{js}}}}}catch(e){{}}"),
                None,
                None,
                gio::Cancellable::NONE,
                |_| {},
            );
            log_line(json!({"event": "web-key", "key": key.name().map(|n| n.to_string())}));
            return glib::Propagation::Stop;
        }
        match key {
            // Shift+N / the next-track key: the queue's next, else YouTube's first suggestion.
            Key::N if shift => return p.web_next("key-next"),
            Key::AudioNext => return p.web_next("key-media-next"),
            // Shift+P / the previous-track key: the video watched before this one.
            Key::P if shift => return p.web_prev(),
            Key::AudioPrev => return p.web_prev(),
            // i: the miniplayer.
            Key::i | Key::I => {
                if p.ui.mini.is_visible() {
                    p.expand_web();
                } else {
                    p.minimize_web();
                }
                return glib::Propagation::Stop;
            }
            _ => {}
        }
    }
    // YouTube oynatıcısı açıkken video tuşları oynatıcının resmî API'siyle uygulanır (iframe odağı
    // gerekmez). f/Esc aşağıda (tam ekran).
    let web_view = p.web.borrow().as_ref().map(|w| w.view.clone());
    if let Some(view) = web_view {
        let js = match key {
            Key::space | Key::k | Key::K if !on_button => {
                Some("if(player.getPlayerState()==1)player.pauseVideo();else player.playVideo();")
            }
            Key::Left if !on_scale => {
                Some("player.seekTo(Math.max(0,player.getCurrentTime()-5),true);")
            }
            Key::Right if !on_scale => Some("player.seekTo(player.getCurrentTime()+5,true);"),
            Key::j | Key::J => Some("player.seekTo(Math.max(0,player.getCurrentTime()-10),true);"),
            Key::l | Key::L => Some("player.seekTo(player.getCurrentTime()+10,true);"),
            Key::Up if !on_scale => {
                Some("player.unMute();player.setVolume(Math.min(100,player.getVolume()+5));")
            }
            Key::Down if !on_scale => Some("player.setVolume(Math.max(0,player.getVolume()-5));"),
            Key::m | Key::M => Some("if(player.isMuted())player.unMute();else player.mute();"),
            Key::Home => Some("player.seekTo(0,true);"),
            _ => None,
        };
        if let Some(js) = js {
            view.evaluate_javascript(
                &format!("try{{const player=document.getElementById('movie_player')||window.player;if(player){{{js}}}}}catch(e){{}}"),
                None,
                None,
                gio::Cancellable::NONE,
                |_| {},
            );
            log_line(json!({"event": "web-key", "key": key.name().map(|n| n.to_string())}));
            return glib::Propagation::Stop;
        }
    }
    match key {
        Key::space if !on_button && has_video => p.toggle_play("key-space"),
        Key::Left | Key::Right if !on_scale && has_video => {
            if let Some(pos) = p.position() {
                let d: i64 = if key == Key::Left {
                    -5_000_000_000
                } else {
                    5_000_000_000
                };
                p.seek(
                    (pos as i64 + d).max(0) as u64,
                    if key == Key::Left {
                        "key-left"
                    } else {
                        "key-right"
                    },
                );
            }
        }
        // f yalnız video oynarken tam ekranı açar/kapatır; oynatma yoksa işlevsizdir.
        // YouTube oynatıcısında: görünüm pencerenin tek içeriği olur (tam ekrandaysa çıkılır).
        Key::f | Key::F if p.web.borrow().is_some() => {
            let view = p.web.borrow().as_ref().map(|w| w.view.clone());
            if let Some(view) = view {
                p.toggle_web_fullscreen(&view);
            }
        }
        Key::f | Key::F => {
            let playing = p
                .pipeline()
                .map(|pl| pl.current_state() == gst::State::Playing)
                .unwrap_or(false);
            if p.ui.window.is_fullscreen() {
                p.set_fullscreen(false, "key-f");
            } else if playing {
                p.set_fullscreen(true, "key-f");
            }
        }
        Key::F11 => p.set_fullscreen(!p.ui.window.is_fullscreen(), "key-f11"),
        Key::Escape if p.web_fs.borrow().is_some() => {
            if let Some(v) = p.web.borrow().as_ref().map(|w| w.view.clone()) {
                v.evaluate_javascript(
                    "document.fullscreenElement&&document.exitFullscreen()",
                    None,
                    None,
                    gio::Cancellable::NONE,
                    |_| {},
                );
                p.web_fullscreen(&v, false);
            }
        }
        Key::Escape if p.ui.window.is_fullscreen() => p.set_fullscreen(false, "key-esc"),
        _ => return glib::Propagation::Proceed,
    }
    glib::Propagation::Stop
}

fn samples_dir() -> Option<PathBuf> {
    std::env::var_os("YUTUBE_SAMPLES_DIR").map(PathBuf::from)
}

fn build_ui(app: &gtk::Application, initial: Option<PathBuf>) {
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("YuTube")
        .default_width(1280)
        .default_height(800)
        .build();
    let header = gtk::HeaderBar::new();
    let home = gtk::Button::builder()
        .icon_name("go-home-symbolic")
        .tooltip_text("Başlangıç")
        .visible(false)
        .build();
    let open_btn = gtk::Button::builder()
        .icon_name("document-open-symbolic")
        .tooltip_text("Dosya aç")
        .build();
    // Local files are in the menu's "Yerel videolar" page ("Dosya aç…"), not on the bar.
    let _ = &open_btn;
    let fs_btn = gtk::Button::builder()
        .icon_name("view-fullscreen-symbolic")
        .tooltip_text("Tam ekran (F)")
        .build();
    header.pack_end(&fs_btn);
    // Televizyon (MediaBox): pencereyi kiosk kabuğu tam ekran yapar ve GTK tam ekranda başlık
    // çubuğunu gizler; arama ve hesap çubuğu bu yüzden içeriğin üstüne konur.
    let tv = std::env::var_os("YUTUBE_TV").is_some();
    if tv {
        // The remote has no pointer: the focus ring is how it is seen. GTK hides it when a
        // pointer event comes (the compositor's idle cursor under changing content).
        window.set_focus_visible(true);
        window.connect_focus_visible_notify(|w| {
            if !w.gets_focus_visible() {
                w.set_focus_visible(true);
            }
        });
        header.set_show_title_buttons(false);
        fs_btn.set_visible(false);
    } else {
        window.set_titlebar(Some(&header));
    }

    // ---- başlangıç sayfası
    let empty = gtk::Box::new(gtk::Orientation::Vertical, 16);
    empty.set_valign(gtk::Align::Center);
    empty.set_halign(gtk::Align::Center);
    empty.set_width_request(560);
    let empty_title = gtk::Label::new(Some("Bir video dosyası açın veya pencereye bırakın"));
    empty_title.add_css_class("title-2");
    empty_title.set_wrap(true);
    empty_title.set_justify(gtk::Justification::Center);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_halign(gtk::Align::Center);
    let empty_open = gtk::Button::with_label("Dosya aç…");
    empty_open.add_css_class("suggested-action");
    actions.append(&empty_open);
    let mut sample_buttons = vec![];
    if let Some(dir) = samples_dir() {
        for (label, file) in [
            ("Örnek: VP9", "vp9-opus.webm"),
            ("Örnek: AV1", "av1-opus.webm"),
        ] {
            let f = dir.join(file);
            if f.is_file() {
                let b = gtk::Button::with_label(label);
                b.set_tooltip_text(Some(&f.display().to_string()));
                actions.append(&b);
                sample_buttons.push((f.display().to_string(), b));
            }
        }
    }
    let empty_status = gtk::Label::new(None);
    empty_status.add_css_class("error");
    empty_status.set_wrap(true);
    empty_status.set_visible(false);
    let recent_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
    recent_box.set_margin_top(12);
    let recent_head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let recent_title = gtk::Label::new(Some("Son oynatılanlar"));
    recent_title.add_css_class("heading");
    recent_title.set_xalign(0.0);
    recent_title.set_hexpand(true);
    let clear_btn = gtk::Button::with_label("Temizle");
    clear_btn.add_css_class("flat");
    recent_head.append(&recent_title);
    recent_head.append(&clear_btn);
    let recent_list = gtk::ListBox::new();
    recent_list.add_css_class("boxed-list");
    recent_list.set_selection_mode(gtk::SelectionMode::None);
    recent_box.append(&recent_head);
    recent_box.append(&recent_list);
    empty.append(&empty_title);
    empty.append(&actions);
    // YouTube bağlantısı: dosya açmadan ayrı. Doğrulama youtube.rs'de, açma (sistem tarayıcısı) burada.
    let yt_toggle = gtk::Button::with_label("YouTube bağlantısı aç…");
    yt_toggle.set_halign(gtk::Align::Center);
    let yt_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let yt_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let yt_entry = gtk::Entry::builder()
        .placeholder_text("https://www.youtube.com/watch?v=…")
        .hexpand(true)
        .input_purpose(gtk::InputPurpose::Url)
        .build();
    let yt_paste = gtk::Button::with_label("Yapıştır");
    let yt_watch = gtk::Button::with_label("YuTube'da izle");
    yt_watch.add_css_class("suggested-action");
    yt_watch.set_sensitive(false);
    let yt_open = gtk::Button::with_label("Tarayıcıda aç");
    yt_open.set_sensitive(false);
    let yt_queue_add = gtk::Button::with_label("Sıraya ekle");
    yt_queue_add.set_sensitive(false);
    yt_row.append(&yt_entry);
    yt_row.append(&yt_paste);
    yt_row.append(&yt_watch);
    yt_row.append(&yt_queue_add);
    yt_row.append(&yt_open);
    let yt_status = gtk::Label::new(None);
    yt_status.set_xalign(0.0);
    yt_status.set_wrap(true);
    yt_status.set_selectable(true);
    // Uygulama içi arama (YouTube Data API v3 search.list); yalnız Ara/Enter ile.
    let search_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let search_entry = gtk::Entry::builder()
        .placeholder_text("YouTube'da ara…")
        .hexpand(true)
        .input_purpose(gtk::InputPurpose::FreeForm)
        .build();
    let search_btn = gtk::Button::with_label("Ara");
    search_btn.add_css_class("suggested-action");
    let search_web = gtk::Button::with_label("Tarayıcıda ara");
    // Yalnız şu an canlı yayınlar (search.list eventType=live).
    let search_live = gtk::CheckButton::with_label("Canlı");
    // Başlık çubuğu (YouTube düzeni): logo | arama | Oturum aç / hesap menüsü.
    // 60 characters where there is room, 20 at least: a fixed 60 made the bar alone 1142 logical
    // pixels wide (a desktop's fonts). On a 2560x1440 panel (1280x720 logical at scale 2) the
    // window then outgrew the screen, which Weston ends the client for (xdg_surface geometry
    // larger than the full-screen size; tests/check-yutube-tv-fit.sh).
    search_entry.set_width_chars(20);
    search_entry.set_max_width_chars(60);
    search_entry.set_hexpand(false);
    search_row.set_halign(gtk::Align::Center);
    search_btn.set_child(Some(&icon(ico::SEARCH, 24)));
    search_btn.remove_css_class("suggested-action");
    search_btn.add_css_class("yt-search-btn");
    search_entry.add_css_class("yt-search-entry");
    search_live.add_css_class("yt-live-toggle");
    search_btn.set_tooltip_text(Some("Ara"));
    search_live.set_tooltip_text(Some("Yalnız şu an canlı yayınlar"));
    let search_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    search_box.add_css_class("linked");
    search_box.add_css_class("yt-search");
    search_box.append(&search_entry);
    search_box.append(&search_btn);
    search_row.append(&search_box);
    search_row.append(&search_live);
    let _ = &search_web;
    header.set_title_widget(Some(&search_row));
    let logo = gtk::Label::new(None);
    logo.set_markup(
        "<span foreground='#ff0033' weight='heavy'>▶</span> <span weight='heavy'>YuTube</span>",
    );
    logo.add_css_class("yt-logo");
    logo.set_margin_start(6);
    logo.set_margin_end(12);
    // YouTube's bar: the menu button and the brand on the left (the side menu between its
    // icon column and its full width), the search in the middle, the account on the right.
    let menu_btn = icon_button(ico::MENU, 24, "Menü");
    header.pack_start(&menu_btn);
    // The brand is the way home, as on youtube.com (the separate home button stays unpacked).
    let logo_btn = gtk::Button::new();
    logo_btn.set_child(Some(&logo));
    logo_btn.add_css_class("flat");
    logo_btn.add_css_class("yt-logo-btn");
    logo_btn.set_tooltip_text(Some("YuTube Ana Sayfa"));
    header.pack_start(&logo_btn);
    let top_signin = gtk::Button::new();
    {
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        b.append(&icon(ico::YOU, 24));
        b.append(&gtk::Label::new(Some("Oturum aç")));
        top_signin.set_child(Some(&b));
    }
    top_signin.add_css_class("yt-signin");
    let acct_pop_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    acct_pop_box.set_margin_start(12);
    acct_pop_box.set_margin_end(12);
    acct_pop_box.set_margin_top(12);
    acct_pop_box.set_margin_bottom(12);
    let top_acct_label = gtk::Label::new(Some("Google hesabı bağlı"));
    top_acct_label.add_css_class("heading");
    top_acct_label.set_xalign(0.0);
    let top_web_label = gtk::Label::new(None);
    top_web_label.set_xalign(0.0);
    top_web_label.set_wrap(true);
    top_web_label.set_max_width_chars(40);
    let top_web_btn = gtk::Button::with_label("Oynatıcı için YouTube'a giriş yap…");
    let top_perms = gtk::Button::with_label("Google'daki izni yönet…");
    top_perms.add_css_class("flat");
    let top_logout = gtk::Button::with_label("Bu cihazda çıkış yap");
    top_logout.add_css_class("destructive-action");
    acct_pop_box.append(&top_acct_label);
    acct_pop_box.append(&top_web_label);
    acct_pop_box.append(&top_web_btn);
    acct_pop_box.append(&top_perms);
    acct_pop_box.append(&top_logout);
    let acct_pop = gtk::Popover::new();
    back_closes(&acct_pop);
    acct_pop.set_halign(gtk::Align::End);
    acct_pop.set_has_arrow(false);
    acct_pop.add_css_class("yt-menu");
    acct_pop.set_child(Some(&acct_pop_box));
    let top_acct = gtk::MenuButton::new();
    // The account's picture once its menu names it; the generic figure until then.
    let top_avatar = gtk::Image::new();
    top_avatar.set_pixel_size(32);
    top_avatar.set_overflow(gtk::Overflow::Hidden);
    top_avatar.add_css_class("yt-avatar");
    let top_acct_face = gtk::Overlay::new();
    let top_acct_icon = icon(ico::ACCOUNT, 32);
    top_acct_face.set_child(Some(&top_acct_icon));
    top_acct_face.add_overlay(&top_avatar);
    top_acct.set_child(Some(&top_acct_face));
    top_acct.add_css_class("flat");
    top_acct.add_css_class("circular");
    top_acct.set_tooltip_text(Some("Hesap"));
    top_acct.set_popover(Some(&acct_pop));
    top_acct.set_visible(false);
    header.pack_end(&top_acct);
    header.pack_end(&top_signin);
    let search_status = gtk::Label::new(None);
    search_status.set_xalign(0.0);
    search_status.set_wrap(true);
    // Video ızgarası (YouTube düzeni).
    let search_grid = gtk::FlowBox::new();
    search_grid.set_selection_mode(gtk::SelectionMode::None);
    search_grid.set_homogeneous(true);
    search_grid.set_min_children_per_line(1);
    search_grid.set_max_children_per_line(6);
    search_grid.set_column_spacing(16);
    search_grid.set_row_spacing(40);
    search_grid.set_valign(gtk::Align::Start);
    search_grid.set_visible(false);
    // OK/Enter on a card (the arrows focus the FlowBoxChild) does what a
    // click on the card does: its first button (watch, open, next page),
    // never the queue button beside the title. A mouse click reaches the
    // button itself; the grid is not activated by a single click as well.
    search_grid.set_activate_on_single_click(false);
    search_grid.connect_child_activated(|_, child| {
        if let Some(b) = child.child().as_ref().and_then(card_button) {
            b.emit_clicked();
        }
    });
    // Google hesabı (salt okunur): bağlan / iptal / Aboneliklerim / bağlantıyı kaldır.
    let acct_head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let acct_title = gtk::Label::new(Some("Google hesabı"));
    acct_title.add_css_class("heading");
    acct_title.set_xalign(0.0);
    acct_title.set_hexpand(true);
    let acct_connect = gtk::Button::with_label("Google ile bağlan");
    let acct_cancel = gtk::Button::with_label("İptal");
    acct_cancel.set_visible(false);
    let acct_subs = gtk::Button::with_label("Aboneliklerim");
    acct_subs.set_sensitive(false);
    // Beğendiğim videolar + kendi oynatma listelerim (youtube.readonly).
    let acct_lists = gtk::Button::with_label("Listelerim");
    acct_lists.set_sensitive(false);
    let acct_feed = gtk::Button::with_label("Abonelik akışı");
    acct_feed.set_sensitive(false);
    let lists_list = gtk::ListBox::new();
    lists_list.set_selection_mode(gtk::SelectionMode::None);
    lists_list.add_css_class("boxed-list");
    lists_list.set_visible(false);
    let acct_logout = gtk::Button::with_label("Bu cihazda çıkış yap");
    acct_logout.set_tooltip_text(Some(
        "Bu cihazdaki oturumu (kayıtlı oturum dosyası dahil) siler. Google'daki uygulama iznini değiştirmez.",
    ));
    // Google tarafındaki izin: ayrı ve açık kullanıcı eylemi; Google'ın kendi hesap ayarları sayfası.
    let acct_perms = gtk::Button::with_label("Google'daki izni yönet…");
    acct_perms.set_tooltip_text(Some(account::GOOGLE_PERMISSIONS_URL));
    acct_logout.set_visible(false);
    acct_head.append(&acct_title);
    acct_head.append(&acct_connect);
    acct_head.append(&acct_cancel);
    acct_head.append(&acct_logout);
    acct_head.append(&acct_perms);
    // What the account opens, on a row of its own: on one row with the title and the account
    // actions it was 1103 logical pixels wide signed in, and the home page outgrew a 1280-wide
    // television layout (tests/check-yutube-tv-fit.sh).
    let acct_actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    acct_actions.append(&acct_subs);
    acct_actions.append(&acct_feed);
    acct_actions.append(&acct_lists);
    let acct_status = gtk::Label::new(None);
    acct_status.set_xalign(0.0);
    acct_status.set_wrap(true);
    let acct_note = gtk::Label::new(Some(
        "Google hesabı: abonelikler, listeler, beğeni, abonelik ve yorum işlemleri (youtube.force-ssl). “Bu cihazda çıkış yap” bu cihazdaki oturumları siler; Google'daki uygulama izni için “Google'daki izni yönet…”.",
    ));
    acct_note.set_xalign(0.0);
    acct_note.set_wrap(true);
    acct_note.add_css_class("dim-label");
    let subs_list = gtk::ListBox::new();
    subs_list.set_selection_mode(gtk::SelectionMode::None);
    subs_list.add_css_class("boxed-list");
    subs_list.set_visible(false);
    let subs_scroll = gtk::ScrolledWindow::builder()
        .child(&subs_list)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(220)
        .build();
    let subs_more = gtk::Button::with_label("Daha fazla abonelik");
    subs_more.set_visible(false);
    subs_more.set_halign(gtk::Align::Start);
    // Hesap beta'sı (0.7): kod korunur; geliştirici istemci kimliği yapılandırılmadıysa bölüm gizli.
    let acct_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
    acct_box.append(&acct_head);
    acct_box.append(&acct_actions);
    acct_box.append(&acct_status);
    // YouTube oynatıcı oturumu: Premium ve geçmiş, resmî oynatıcıda yalnız oturum açıkken çalışır.
    let acct_web_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let acct_web_status = gtk::Label::new(Some("YouTube oynatıcısı: denetleniyor…"));
    acct_web_status.set_xalign(0.0);
    acct_web_status.set_hexpand(true);
    acct_web_status.set_wrap(true);
    let acct_web = gtk::Button::with_label("YouTube'a giriş yap…");
    acct_web_row.append(&acct_web_status);
    acct_web_row.append(&acct_web);
    acct_box.append(&acct_web_row);
    acct_box.append(&acct_note);
    acct_box.append(&subs_scroll);
    acct_box.append(&subs_more);
    acct_box.append(&lists_list);
    acct_box.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    acct_box.set_visible(account::ClientConfig::from_env().is_some());
    yt_box.append(&acct_box);
    yt_box.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    yt_box.append(&yt_row);
    yt_box.append(&yt_status);
    // Oturumluk izleme sırası (yalnız bellek).
    let queue_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let queue_head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let queue_title = gtk::Label::new(None);
    queue_title.set_hexpand(true);
    queue_title.set_xalign(0.0);
    queue_title.add_css_class("heading");
    let queue_next = gtk::Button::with_label("Sıradakini izle");
    let queue_clear = gtk::Button::with_label("Sırayı temizle");
    queue_head.append(&queue_title);
    queue_head.append(&queue_next);
    queue_head.append(&queue_clear);
    let queue_list = gtk::ListBox::new();
    queue_list.set_selection_mode(gtk::SelectionMode::None);
    queue_list.add_css_class("boxed-list");
    queue_box.append(&queue_head);
    queue_box.append(&queue_list);
    queue_box.set_visible(false);
    yt_box.append(&queue_box);
    let yt_reveal = gtk::Revealer::builder()
        .child(&yt_box)
        .reveal_child(false)
        .build();
    // Takip Ettiklerim (yerel kanal takibi; hesap/geliştirici kaydı yok).
    let follow_toggle = gtk::Button::with_label("Takip Ettiklerim…");
    follow_toggle.set_halign(gtk::Align::Center);
    let follow_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let follow_head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let follow_title = gtk::Label::new(Some("Takip Ettiklerim"));
    follow_title.add_css_class("heading");
    follow_title.set_xalign(0.0);
    follow_title.set_hexpand(true);
    follow_title.set_wrap(true);
    let follow_refresh = gtk::Button::with_label("Yenile");
    follow_refresh.add_css_class("suggested-action");
    let follow_import = gtk::Button::with_label("Takeout CSV içe aktar…");
    follow_head.append(&follow_title);
    follow_head.append(&follow_refresh);
    follow_head.append(&follow_import);
    let follow_add_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let follow_entry = gtk::Entry::builder()
        .placeholder_text("Kanal adresi (youtube.com/channel/UC…) veya kanal kimliği")
        .hexpand(true)
        .input_purpose(gtk::InputPurpose::Url)
        .build();
    let follow_add = gtk::Button::with_label("Takip et");
    follow_add_row.append(&follow_entry);
    follow_add_row.append(&follow_add);
    let follow_status = gtk::Label::new(None);
    follow_status.set_xalign(0.0);
    follow_status.set_wrap(true);
    let follow_note = gtk::Label::new(Some(
        "Yerel takip: liste yalnız bu bilgisayarda tutulur, Google hesabına abonelik yazılmaz. Yeni videolar yalnız “Yenile” ile YouTube'un açık kanal akışından alınır.",
    ));
    follow_note.set_xalign(0.0);
    follow_note.set_wrap(true);
    follow_note.add_css_class("dim-label");
    let follow_chan_list = gtk::ListBox::new();
    follow_chan_list.set_selection_mode(gtk::SelectionMode::None);
    follow_chan_list.add_css_class("boxed-list");
    follow_chan_list.set_visible(false);
    let follow_chan_scroll = gtk::ScrolledWindow::builder()
        .child(&follow_chan_list)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(150)
        .build();
    let follow_filter = gtk::Entry::builder()
        .placeholder_text("Takip listesinde ara (yerel)")
        .hexpand(true)
        .build();
    let follow_videos_note = gtk::Label::new(None);
    follow_videos_note.set_xalign(0.0);
    follow_videos_note.set_wrap(true);
    let follow_list = gtk::ListBox::new();
    follow_list.set_selection_mode(gtk::SelectionMode::None);
    follow_list.add_css_class("boxed-list");
    follow_list.set_visible(false);
    let follow_scroll = gtk::ScrolledWindow::builder()
        .child(&follow_list)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(380)
        .build();
    follow_box.append(&follow_head);
    follow_box.append(&follow_add_row);
    follow_box.append(&follow_status);
    follow_box.append(&follow_note);
    follow_box.append(&follow_chan_scroll);
    follow_box.append(&follow_filter);
    follow_box.append(&follow_videos_note);
    follow_box.append(&follow_scroll);
    let follow_reveal = gtk::Revealer::builder()
        .child(&follow_box)
        .reveal_child(false)
        .build();
    let toggles = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    toggles.set_halign(gtk::Align::Center);
    toggles.append(&follow_toggle);
    toggles.append(&yt_toggle);
    empty.append(&toggles);
    empty.append(&follow_reveal);
    empty.append(&yt_reveal);
    empty.append(&empty_status);
    empty.append(&recent_box);
    // Yalnız otomatik testte: sürükle-bırak olay yolunu gerçek işaretçiyle sınamak için kaynak.
    let drag_source_widget = std::env::var_os("YUTUBE_DESKTOP_AUTOTEST")
        .and(std::env::var_os("YUTUBE_AUTOTEST_DRAG_FILE"))
        .map(|f| {
            let l = gtk::Label::new(Some(&format!(
                "[test sürükleme kaynağı] {}",
                PathBuf::from(&f)
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
            )));
            l.set_margin_top(24);
            l.add_css_class("yutube-test-source");
            let ds = gtk::DragSource::new();
            ds.set_actions(gdk::DragAction::COPY);
            let file = gio::File::for_path(&f);
            ds.connect_prepare(move |_, _, _| {
                log_line(json!({"event": "test-drag-prepare"}));
                Some(gdk::ContentProvider::for_value(
                    &gdk::FileList::from_array(&[file.clone()]).to_value(),
                ))
            });
            l.add_controller(ds);
            empty.append(&l);
            l
        });

    // ---- video sayfası
    let picture = gtk::Picture::new();
    picture.set_content_fit(gtk::ContentFit::Contain);
    picture.set_hexpand(true);
    picture.set_vexpand(true);
    picture.set_focusable(true);
    let resume_bar = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    resume_bar.set_margin_start(10);
    resume_bar.set_margin_end(10);
    resume_bar.set_margin_top(6);
    resume_bar.set_margin_bottom(6);
    resume_bar.set_visible(false);
    let resume_label = gtk::Label::new(None);
    resume_label.set_xalign(0.0);
    let restart_btn = gtk::Button::with_label("Baştan oynat");
    resume_bar.append(&resume_label);
    resume_bar.append(&restart_btn);
    let video_bg = gtk::Box::new(gtk::Orientation::Vertical, 0);
    video_bg.append(&picture);
    video_bg.add_css_class("yutube-video");
    let play = gtk::Button::builder()
        .icon_name("media-playback-start-symbolic")
        .tooltip_text("Oynat/duraklat (Boşluk)")
        .build();
    let pos = gtk::Label::new(Some("0:00"));
    let dur = gtk::Label::new(Some("0:00"));
    pos.add_css_class("numeric");
    dur.add_css_class("numeric");
    let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.1);
    scale.set_draw_value(false);
    // Odaktaki zaman çubuğunda yön tuşları da 5 sn atlar (genel kısayolla aynı).
    scale.set_increments(5.0, 10.0);
    scale.set_hexpand(true);
    scale.set_sensitive(false);
    let mute = gtk::ToggleButton::builder()
        .icon_name("audio-volume-high-symbolic")
        .tooltip_text("Sessiz")
        .build();
    let volume = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.05);
    volume.set_value(1.0);
    volume.set_draw_value(false);
    volume.set_width_request(110);
    let status = gtk::Label::new(None);
    status.set_visible(false);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    status.set_max_width_chars(48);
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    bar.set_margin_start(8);
    bar.set_margin_end(8);
    bar.set_margin_top(6);
    bar.set_margin_bottom(6);
    for w in [
        play.upcast_ref::<gtk::Widget>(),
        pos.upcast_ref(),
        scale.upcast_ref(),
        dur.upcast_ref(),
        status.upcast_ref(),
        mute.upcast_ref(),
        volume.upcast_ref(),
    ] {
        bar.append(w);
    }
    let video_page = gtk::Box::new(gtk::Orientation::Vertical, 0);
    video_page.append(&resume_bar);
    video_page.append(&video_bg);
    video_page.append(&bar);

    let stack = gtk::Stack::new();
    // Başlangıç sayfası uzayabilir (takip/arama listeleri): kaydırılabilir.
    let empty_scroll = gtk::ScrolledWindow::builder()
        .child(&empty)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    // YouTube düzeni: sol menü | üstte arama, altta içerik (video ızgarası ya da yerel/hesap sayfası).
    let nav = gtk::ListBox::new();
    nav.add_css_class("navigation-sidebar");
    nav.set_selection_mode(gtk::SelectionMode::Single);
    for (key, label, icon_path) in [
        ("home", "Ana Sayfa", ico::HOME),
        ("subs", "Abonelikler", ico::SUBS),
        ("history", "Geçmiş", ico::HISTORY),
        ("lists", "Oynatma listeleri", ico::PLAYLISTS),
        ("watch_later", "Daha sonra izle", ico::CLOCK),
        ("liked", "Beğendiğim videolar", ico::LIKE),
        ("channels", "Kanallar", ico::CHANNELS),
        ("follows", "Takip Ettiklerim", ico::BOOKMARK),
        ("tools", "Yerel videolar", ico::LOCAL),
    ] {
        // An icon with its word: under it in the icon column, beside it at full width
        // (Player::nav_set_compact turns the same row).
        let item = gtk::Box::new(gtk::Orientation::Horizontal, 24);
        item.append(&icon(icon_path, 24));
        // "Oynatma listeleri" is "Siz" in the icon column, as on youtube.com.
        if key == "lists" {
            let you = icon(ico::YOU, 24);
            you.set_visible(false);
            item.append(&you);
        }
        let l = gtk::Label::new(Some(label));
        l.set_xalign(0.0);
        l.set_ellipsize(gtk::pango::EllipsizeMode::End);
        item.append(&l);
        let row = gtk::ListBoxRow::new();
        row.set_child(Some(&item));
        row.set_widget_name(key);
        nav.append(&row);
    }
    // Section headings are the list's headers, not rows: the arrows move
    // from item to item and never stop on a heading. A row keeps the heading
    // it was given; GTK asks again on every change of the list and no new
    // widget is made for it.
    nav.set_header_func(|row, before| {
        let name = row.widget_name();
        let after_exp = before.is_some_and(|b| b.widget_name().starts_with("exp:"));
        let heading = match name.as_str() {
            "history" => "Siz",
            "channels" => "YuTube",
            // youtube.com's section of destination pages.
            n if n.starts_with("exp:") && !after_exp => "Keşfet",
            _ => return row.set_header(gtk::Widget::NONE),
        };
        if row.header().is_some() {
            return;
        }
        let l = gtk::Label::new(Some(heading));
        l.set_xalign(0.0);
        l.add_css_class("dim-label");
        l.add_css_class("caption-heading");
        l.add_css_class("yt-nav-heading");
        l.set_margin_top(12);
        l.set_margin_start(12);
        row.set_header(Some(&l));
    });
    let nav_col = gtk::Box::new(gtk::Orientation::Vertical, 4);
    nav_col.append(&nav);
    let nav_subs_head = gtk::Label::new(Some("Abonelikler"));
    nav_subs_head.add_css_class("heading");
    nav_subs_head.set_xalign(0.0);
    nav_subs_head.set_margin_start(24);
    nav_subs_head.set_margin_top(12);
    let nav_subs = gtk::ListBox::new();
    nav_subs.add_css_class("navigation-sidebar");
    nav_subs.set_selection_mode(gtk::SelectionMode::None);
    nav_subs_head.set_visible(false);
    nav_col.append(&nav_subs_head);
    nav_col.append(&nav_subs);
    let nav_scroll = gtk::ScrolledWindow::builder()
        .child(&nav_col)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.set_hexpand(true);
    search_row.set_margin_start(16);
    search_row.set_margin_end(16);
    search_row.set_margin_top(10);
    search_status.set_margin_start(16);
    search_status.set_margin_end(16);
    let grid_title = gtk::Label::new(None);
    grid_title.set_xalign(0.0);
    grid_title.add_css_class("yt-page-title");
    // Empty (the home page, a search), it takes no room: the chips or the cards are the top.
    grid_title.connect_label_notify(|l| l.set_visible(!l.label().is_empty()));
    grid_title.set_visible(false);
    grid_title.set_margin_start(16);
    let grid_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    grid_box.set_margin_start(24);
    grid_box.set_margin_end(24);
    grid_box.set_margin_bottom(16);
    grid_box.append(&search_grid);
    let grid_scroll = gtk::ScrolledWindow::builder()
        .child(&grid_box)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .build();
    let content_stack = gtk::Stack::new();
    content_stack.add_named(&grid_scroll, Some("grid"));
    content_stack.add_named(&empty_scroll, Some("tools"));
    let welcome = gtk::Box::new(gtk::Orientation::Vertical, 16);
    welcome.set_valign(gtk::Align::Center);
    welcome.set_halign(gtk::Align::Center);
    let w_logo = gtk::Label::new(None);
    w_logo.set_markup("<span size='xx-large' foreground='#ff0033' weight='heavy'>▶</span> <span size='xx-large' weight='heavy'>YuTube</span>");
    let w_title = gtk::Label::new(Some("Videolarını izlemek için oturum aç"));
    w_title.add_css_class("title-1");
    w_title.set_wrap(true);
    w_title.set_justify(gtk::Justification::Center);
    let w_text = gtk::Label::new(Some("Abonelikler, oynatma listeleri, beğenilenler ve Premium oynatma Google hesabınla gelir.\nYouTube'un telemetri ve reklam istekleri YuTube'da kapalıdır."));
    w_text.set_justify(gtk::Justification::Center);
    w_text.set_wrap(true);
    w_text.add_css_class("dim-label");
    let w_signin = gtk::Button::with_label("Oturum aç");
    w_signin.add_css_class("suggested-action");
    w_signin.add_css_class("pill");
    w_signin.set_halign(gtk::Align::Center);
    let welcome_status = gtk::Label::new(None);
    welcome_status.set_wrap(true);
    welcome_status.set_max_width_chars(60);
    welcome_status.set_justify(gtk::Justification::Center);
    let w_local = gtk::Button::with_label("Yerel video aç…");
    w_local.add_css_class("flat");
    w_local.set_halign(gtk::Align::Center);
    welcome.append(&w_logo);
    welcome.append(&w_title);
    welcome.append(&w_text);
    welcome.append(&w_signin);
    welcome.append(&welcome_status);
    welcome.append(&w_local);
    content_stack.add_named(&welcome, Some("welcome"));
    content_stack.set_visible_child_name("tools");
    content_stack.set_vexpand(true);
    // The home page's chips, from its own answer (Player::render_chips); hidden elsewhere.
    let chip_box = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    // youtube.com's chip bar (ytd-feed-filter-chip-bar-renderer): 12 px above the chips, and
    // the grid 24 px below the bar's 56; the chips start where the cards do.
    chip_box.set_margin_start(24);
    chip_box.set_margin_end(24);
    chip_box.set_margin_top(8);
    chip_box.set_margin_bottom(28);
    let chip_scroll = gtk::ScrolledWindow::builder()
        .child(&chip_box)
        .hscrollbar_policy(gtk::PolicyType::External)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .build();
    chip_scroll.set_visible(false);
    content.append(&search_status);
    content.append(&grid_title);
    content.append(&chip_scroll);
    content.append(&content_stack);
    let browse = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    browse.append(&nav_scroll);
    browse.append(&content);
    stack.add_named(&browse, Some("empty"));
    stack.add_named(&video_page, Some("video"));
    // Resmî gömülü oynatıcı sayfası: durum satırı + ayrı "Tarayıcıda aç" + kapat; altında WebView.
    // İzleme sayfası (youtube.com düzeni): solda video, altında başlık, kanal satırı (resim, ad,
    // abone sayısı, Abone ol; sağda hap biçimli eylemler) ve açıklama kutusu; sağda ilgili videolar.
    let web_page = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let web_status = gtk::Label::new(None);
    web_status.set_xalign(0.0);
    web_status.set_wrap(true);
    web_status.set_visible(false);
    // Only a problem is shown above the title (the player itself shows its time and state).
    web_status.connect_label_notify(|l| l.set_visible(l.has_css_class("error")));
    let web_fallback = gtk::Button::with_label("Tarayıcıda aç");
    let web_close = gtk::Button::with_label("Kapat");
    // Sıradaki öğeyi açık kullanıcı eylemiyle aç.
    let web_next = gtk::Button::with_label("Sıradaki");
    web_next.set_visible(false);
    // Kullanıcı açarsa: bitince sıradaki aynı oynatıcıda yüklenir (varsayılan kapalı).
    let web_auto = gtk::CheckButton::with_label("Otomatik sıradaki");
    // Yorumlar (okuma): Google hesabı bağlıyken commentThreads.list.
    let web_comments = gtk::Button::with_label("Yorumlar");
    // The page's other actions, in the ⋯ menu as on youtube.com.
    let web_menu_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    for w in [
        web_comments.upcast_ref::<gtk::Widget>(),
        web_next.upcast_ref(),
        web_auto.upcast_ref(),
        web_fallback.upcast_ref(),
        web_close.upcast_ref(),
    ] {
        w.add_css_class("yt-menu-item");
        if let Some(b) = w.downcast_ref::<gtk::Button>() {
            b.add_css_class("flat");
        }
        web_menu_box.append(w);
    }
    let web_menu_pop = gtk::Popover::new();
    back_closes(&web_menu_pop);
    web_menu_pop.set_child(Some(&web_menu_box));
    web_menu_pop.set_has_arrow(false);
    web_menu_pop.set_halign(gtk::Align::End);
    web_menu_pop.add_css_class("yt-menu");
    let web_menu = gtk::MenuButton::new();
    web_menu.set_child(Some(&icon(ico::MORE_H, 24)));
    web_menu.set_popover(Some(&web_menu_pop));
    web_menu.set_tooltip_text(Some("Diğer işlemler"));
    web_menu.add_css_class("yt-pill");
    web_menu.add_css_class("yt-round");
    let web_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    web_box.add_css_class("yutube-video");
    // Its size is the one asked for below, not the page's: the web view inside would
    // otherwise stretch it down to the bottom of the window.
    web_box.set_vexpand(false);
    web_box.set_valign(gtk::Align::Start);
    // youtube.com's watch page margins (kevlar_watch_page_horizontal_margin 16,
    // kevlar_watch_page_columns_top_padding 12): 16 px left, between the columns and right.
    let watch_row = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    watch_row.set_vexpand(true);
    watch_row.set_margin_start(16);
    watch_row.set_margin_end(16);
    watch_row.set_margin_top(12);
    let watch_left = gtk::Box::new(gtk::Orientation::Vertical, 0);
    watch_left.set_hexpand(true);
    watch_left.append(&web_box);
    let side_w = Rc::new(Cell::new(402));
    let side_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    side_box.set_margin_bottom(24);
    let side_scroll = gtk::ScrolledWindow::builder()
        .child(&side_box)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .min_content_width(402)
        .build();
    side_scroll.set_size_request(402, -1);
    // Its width is youtube.com's (watch_sidebar_width below), not what its cards would take.
    side_scroll.set_hexpand(false);
    // YouTube'daki gibi: video sütun genişliğinde 16:9 (görünür alanı aşmadan); başlık, açıklama ve
    // yorumlar altında kaydırılır. Açıklama uzadıkça video küçülmez.
    let watch_scroll = gtk::ScrolledWindow::builder()
        .child(&watch_left)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .hexpand(true)
        .vexpand(true)
        .build();
    {
        let vb = web_box.clone();
        let side = side_scroll.clone();
        let row = watch_row.downgrade();
        let (sbox, sw) = (side_box.clone(), side_w.clone());
        watch_scroll.add_tick_callback(move |w, _| {
            if let Some(win) = w.root() {
                let f = watch_sidebar_width(win.width(), win.height());
                if f > 0 && side.width_request() != f {
                    side.set_size_request(f, -1);
                    sw.set(f);
                    // The related thumbnails follow (62.5 % of the sidebar).
                    let tw = (f * 5 / 8).max(168);
                    let mut c = sbox.first_child();
                    while let Some(x) = c {
                        if let Some(s) = find_class(&x, "yt-side-sizer") {
                            s.set_size_request(tw, tw * 9 / 16);
                        }
                        c = x.next_sibling();
                    }
                }
            }
            // youtube.com's watch page (ytd-watch-flexy): the player is 16:9 at the primary
            // column's width, no taller than the view less the 48 px it keeps below the player
            // (kevlar_watch_flexy_metadata_height 48)
            // for the title; held at that height it is narrower, still 16:9.
            let (wd, vh) = (w.width(), w.height());
            // Full screen: the view has the whole window (Player::web_fullscreen), asked for
            // in so many pixels as before; an expand alone left the page at its old size.
            if vh > 0 && vb.has_css_class("yt-fs") {
                if vb.height_request() != vh || vb.width_request() != -1 {
                    vb.set_size_request(-1, vh);
                }
                return glib::ControlFlow::Continue;
            }
            if wd > 0 && vh > 0 {
                // The scroll allocation can still be fullscreen for one tick
                // after the watch layout restores the sidebar and margins.
                let wd = match (w.root(), row.upgrade()) {
                    (Some(win), Some(row)) if side.is_visible() => {
                        let width = win.width() - row.margin_start() - row.margin_end()
                            - row.spacing() - side.width_request();
                        if width > 0 { wd.min(width) } else { wd }
                    }
                    _ => wd,
                };
                let cap = (vh - 48).max(180);
                let h = (((wd as f64) * 9.0 / 16.0).round() as i32).min(cap);
                // Only a height: any width asked for is the window's minimum, and read while the
                // layout changes (leaving full screen: 1440 high, 2560 wide) it made the window
                // 3223 px wide on a 2560 px screen, which the kiosk ends the client for (Plus:
                // "xdg_surface geometry (3223 x 1440) is larger than the configured fullscreen
                // state"). Held at the height, the player pillarboxes the video in its width.
                if vb.height_request() != h || vb.width_request() != -1 {
                    vb.set_size_request(-1, h);
                    vb.set_halign(gtk::Align::Fill);
                }
            }
            glib::ControlFlow::Continue
        });
    }
    watch_row.append(&watch_scroll);
    watch_row.append(&side_scroll);
    web_page.append(&watch_row);
    let info_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    info_box.set_margin_top(12);
    info_box.set_margin_bottom(24);
    info_box.set_visible(false);
    let info_title = gtk::Label::new(None);
    info_title.set_xalign(0.0);
    info_title.set_wrap(true);
    info_title.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    info_title.add_css_class("yt-watch-title");
    let info_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    info_row.set_margin_top(8);
    let info_channel = gtk::Label::new(None);
    info_channel.set_xalign(0.0);
    info_channel.set_ellipsize(gtk::pango::EllipsizeMode::End);
    info_channel.add_css_class("yt-channel-name");
    let info_subs = gtk::Label::new(None);
    info_subs.set_xalign(0.0);
    info_subs.set_ellipsize(gtk::pango::EllipsizeMode::End);
    info_subs.add_css_class("yt-meta-s");
    let chan_col = gtk::Box::new(gtk::Orientation::Vertical, 0);
    chan_col.set_valign(gtk::Align::Center);
    chan_col.append(&info_channel);
    chan_col.append(&info_subs);
    let info_sub = gtk::Button::with_label("Abone ol");
    info_sub.add_css_class("yt-subscribe");
    info_sub.set_valign(gtk::Align::Center);
    info_sub.set_margin_start(16);
    let pill = |path: &'static str, text: &str| -> (gtk::Button, gtk::Label) {
        let b = gtk::Button::new();
        let r = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        r.append(&icon(path, 24));
        let l = gtk::Label::new(Some(text));
        l.set_visible(!text.is_empty());
        r.append(&l);
        b.set_child(Some(&r));
        b.add_css_class("yt-pill");
        b.set_valign(gtk::Align::Center);
        (b, l)
    };
    let (info_like, info_like_count) = pill(ico::LIKE, "");
    info_like.set_tooltip_text(Some("Beğen"));
    info_like.add_css_class("yt-pill-left");
    let (info_dislike, _) = pill(ico::DISLIKE, "");
    info_dislike.set_tooltip_text(Some("Beğenme"));
    info_dislike.add_css_class("yt-pill-right");
    let rate_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    rate_box.add_css_class("yt-rate");
    rate_box.set_valign(gtk::Align::Center);
    rate_box.append(&info_like);
    rate_box.append(&info_dislike);
    let (info_share, _) = pill(ico::SHARE, "Paylaş");
    let save_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
    save_box.set_margin_start(6);
    save_box.set_margin_end(6);
    save_box.set_margin_top(6);
    save_box.set_margin_bottom(6);
    let save_pop = gtk::Popover::new();
    back_closes(&save_pop);
    save_pop.set_child(Some(&save_box));
    save_pop.set_has_arrow(false);
    save_pop.add_css_class("yt-menu");
    let info_save = gtk::MenuButton::new();
    {
        let r = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        r.append(&icon(ico::BOOKMARK, 24));
        r.append(&gtk::Label::new(Some("Kaydet")));
        info_save.set_child(Some(&r));
    }
    info_save.set_popover(Some(&save_pop));
    info_save.add_css_class("yt-pill");
    info_save.set_valign(gtk::Align::Center);
    // youtube.com's owner avatar beside the title: 40 px whatever the picture's size.
    let info_avatar = gtk::Image::new();
    info_avatar.set_pixel_size(40);
    info_avatar.set_overflow(gtk::Overflow::Hidden);
    info_avatar.add_css_class("yt-avatar");
    info_avatar.set_valign(gtk::Align::Center);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    info_row.append(&info_avatar);
    info_row.append(&chan_col);
    info_row.append(&info_sub);
    info_row.append(&spacer);
    info_row.append(&rate_box);
    info_row.append(&info_share);
    info_row.append(&info_save);
    info_row.append(&web_menu);
    let info_status = gtk::Label::new(None);
    info_status.set_xalign(0.0);
    info_status.set_wrap(true);
    info_status.set_margin_top(6);
    let comment_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    comment_row.set_margin_top(16);
    let comment_entry = gtk::Entry::new();
    comment_entry.set_hexpand(true);
    comment_entry.set_placeholder_text(Some("Yorum ekleyin…"));
    comment_entry.add_css_class("yt-comment-entry");
    let comment_send = gtk::Button::with_label("Yorum yap");
    comment_send.add_css_class("yt-pill");
    comment_row.append(&comment_entry);
    comment_row.append(&comment_send);
    info_box.append(&web_status);
    info_box.append(&info_title);
    info_box.append(&info_row);
    info_box.append(&info_status);
    let desc_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
    desc_box.add_css_class("yt-desc");
    desc_box.set_margin_top(12);
    let info_stats = gtk::Label::new(None);
    info_stats.set_xalign(0.0);
    info_stats.set_wrap(true);
    info_stats.add_css_class("yt-desc-head");
    let info_desc = gtk::Label::new(None);
    info_desc.set_xalign(0.0);
    info_desc.set_wrap(true);
    info_desc.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    info_desc.set_lines(3);
    info_desc.set_ellipsize(gtk::pango::EllipsizeMode::End);
    info_desc.set_selectable(true);
    let info_more = gtk::Button::with_label("…daha fazla");
    info_more.add_css_class("flat");
    info_more.add_css_class("yt-more-link");
    info_more.set_halign(gtk::Align::Start);
    desc_box.append(&info_stats);
    desc_box.append(&info_desc);
    desc_box.append(&info_more);
    info_box.append(&desc_box);
    info_box.append(&comment_row);
    watch_left.append(&info_box);
    let comments_list = gtk::ListBox::new();
    comments_list.set_selection_mode(gtk::SelectionMode::None);
    comments_list.add_css_class("yt-comments");
    let comments_scroll = gtk::ScrolledWindow::builder()
        .child(&comments_list)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .min_content_height(240)
        .build();
    comments_scroll.set_visible(false);
    watch_left.append(&comments_scroll);
    stack.add_named(&web_page, Some("web"));
    // YouTube girişi: Google'ın kendi sayfası (YuTube'un kalıcı oturumunda).
    let signin_page = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let signin_bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    signin_bar.set_margin_start(10);
    signin_bar.set_margin_end(10);
    signin_bar.set_margin_top(6);
    signin_bar.set_margin_bottom(6);
    let signin_label = gtk::Label::new(Some(
        "YouTube'a giriş — Google'ın giriş sayfası. Giriş bitince bu sayfa kendiliğinden kapanır.",
    ));
    signin_label.set_xalign(0.0);
    signin_label.set_hexpand(true);
    signin_label.set_wrap(true);
    let signin_cancel = gtk::Button::with_label("İptal");
    signin_bar.append(&signin_label);
    signin_bar.append(&signin_cancel);
    let signin_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    signin_box.set_vexpand(true);
    signin_page.append(&signin_bar);
    signin_page.append(&signin_box);
    stack.add_named(&signin_page, Some("signin"));
    stack.set_visible_child_name("empty");
    // Mini oynatıcı: gezinirken aynı resmî oynatıcı sağ altta sürer; Büyüt ile tam görünüme döner.
    let mini = gtk::Box::new(gtk::Orientation::Vertical, 4);
    mini.add_css_class("yutube-mini");
    mini.set_halign(gtk::Align::End);
    mini.set_valign(gtk::Align::End);
    mini.set_margin_end(16);
    mini.set_margin_bottom(16);
    let mini_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    mini_box.set_size_request(384, 216);
    // 16:9 whatever the title row under it takes: the video fills this box.
    mini_box.set_hexpand(false);
    mini_box.set_halign(gtk::Align::Center);
    mini_box.add_css_class("yutube-video");
    let mini_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let mini_title = gtk::Label::new(None);
    mini_title.set_hexpand(true);
    mini_title.set_xalign(0.0);
    mini_title.set_max_width_chars(28);
    mini_title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let mini_expand = gtk::Button::with_label("Büyüt");
    let mini_close = gtk::Button::with_label("Kapat");
    mini_bar.append(&mini_title);
    mini_bar.append(&mini_expand);
    mini_bar.append(&mini_close);
    mini.append(&mini_box);
    mini.append(&mini_bar);
    mini.set_visible(false);
    let root = gtk::Overlay::new();
    if tv {
        let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
        column.append(&header);
        stack.set_vexpand(true);
        column.append(&stack);
        root.set_child(Some(&column));
    } else {
        root.set_child(Some(&stack));
    }
    root.add_overlay(&mini);
    window.set_child(Some(&root));

    // youtube.com's dark theme: the toolkit's dark variant under the page's own colours.
    if let Some(s) = gtk::Settings::default() {
        s.set_gtk_application_prefer_dark_theme(true);
    }
    let css = gtk::CssProvider::new();
    let osd_css = gtk::CssProvider::new();
    osd_css.load_from_string(web_osd::CSS);
    gtk::style_context_add_provider_for_display(
        &gtk::prelude::WidgetExt::display(&window),
        &osd_css,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    css.load_from_string(
        ".yutube-video { background: black; } .yt-desc { background: alpha(currentColor, 0.06); border-radius: 12px; padding: 10px 12px; } .yt-avatar { border-radius: 9999px; } .yt-duration { background: alpha(black, 0.8); color: white; font-weight: bold; font-size: 12px; padding: 1px 4px; border-radius: 4px; } .yt-live { background: #cc0000; } .navigation-sidebar row { padding: 9px 16px; border-radius: 10px; margin: 1px 8px; } .yt-thumb { border-radius: 12px; background: alpha(currentColor, 0.08); } .yt-card { padding: 0; } .yutube-mini { background: @window_bg_color; border-radius: 8px; padding: 6px; box-shadow: 0 2px 14px alpha(black, 0.55); } .yutube-drop { outline: 3px dashed @accent_color; outline-offset: -6px; } \
         .yutube-test-source { padding: 10px; border: 1px dashed alpha(currentColor, 0.4); } \
         .yutube-missing { color: @error_color; font-weight: bold; } \
         row:hover .yutube-missing, row:selected .yutube-missing, row:focus .yutube-missing, row:active .yutube-missing { color: inherit; } \
         row:hover .dim-label, row:selected .dim-label, row:focus .dim-label, row:active .dim-label { color: inherit; opacity: 1; } \
         .yt-title { font-weight: 600; font-size: 15px; } .yt-title-s { font-weight: 600; font-size: 13px; } .yt-meta { font-size: 13px; opacity: 0.72; } \
         flowboxchild { padding: 0; border-radius: 14px; } flowboxchild:focus-visible { outline: 3px solid @accent_color; outline-offset: 2px; } \
         .yt-queue { min-width: 28px; min-height: 28px; padding: 2px; } \
         .yt-chip { border-radius: 8px; padding: 4px 12px; background: alpha(currentColor, 0.1); font-weight: 600; } .yt-chip-on { background: @theme_fg_color; color: @theme_bg_color; } \
         .navigation-sidebar.yt-nav-compact row { padding: 14px 2px 10px 2px; margin: 0 4px; } .navigation-sidebar.yt-nav-compact row label { font-size: 10px; } \
         window, window.background { background: #0f0f0f; color: #f1f1f1; } window, popover { font-family: Roboto, Inter, sans-serif; } \
         headerbar { background: #0f0f0f; color: #f1f1f1; box-shadow: none; border: none; min-height: 56px; padding: 0 8px; } \
         .yt-logo { font-size: 20px; letter-spacing: -0.5px; margin-left: 8px; } \
         button.yt-logo-btn { padding: 0 4px; border-radius: 8px; background: none; box-shadow: none; } button.yt-logo-btn:focus-visible { outline: 2px solid #f1f1f1; } \
         .yt-icon-btn { min-width: 40px; min-height: 40px; padding: 0; border-radius: 9999px; background: none; color: #f1f1f1; } \
         .yt-icon-btn:hover, .yt-icon-btn:focus-visible { background: rgba(255,255,255,0.1); } \
         .yt-search entry, entry.yt-search-entry { background: #121212; color: #f1f1f1; border: 1px solid #303030; border-radius: 40px 0 0 40px; min-height: 38px; padding: 0 4px 0 16px; box-shadow: none; font-size: 16px; } \
         .yt-search entry:focus-within, entry.yt-search-entry:focus-within { border-color: #1c62b9; outline: none; } \
         button.yt-search-btn { background: #222222; border: 1px solid #303030; border-left: none; border-radius: 0 40px 40px 0; min-width: 64px; min-height: 38px; padding: 0; box-shadow: none; } \
         button.yt-search-btn:hover { background: #303030; } \
         checkbutton.yt-live-toggle { background: #272727; border-radius: 9999px; padding: 0 16px; min-height: 40px; margin-left: 12px; color: #f1f1f1; font-weight: 500; } \
         checkbutton.yt-live-toggle check { min-width: 0; min-height: 0; margin: 0; padding: 0; border: none; background: none; -gtk-icon-size: 0; opacity: 0; } \
         checkbutton.yt-live-toggle:checked { background: #f1f1f1; color: #0f0f0f; } checkbutton.yt-live-toggle:hover { background: #3f3f3f; } checkbutton.yt-live-toggle:checked:hover { background: #d9d9d9; } \
         button.yt-signin { background: none; border: 1px solid #3f3f3f; border-radius: 9999px; color: #3ea6ff; padding: 4px 12px 4px 8px; font-weight: 500; box-shadow: none; } \
         button.yt-signin:hover, button.yt-signin:focus-visible { background: #263850; border-color: transparent; } \
         menubutton.circular > button, menubutton > button.circular { padding: 0; border-radius: 9999px; background: none; } \
         scrolledwindow, viewport, .view, list, listview, flowbox { background: #0f0f0f; color: #f1f1f1; } \
         .navigation-sidebar { background: #0f0f0f; padding: 4px 0; } \
         .navigation-sidebar row { padding: 0 12px; min-height: 40px; border-radius: 10px; margin: 0 12px; color: #f1f1f1; font-size: 14px; } \
         .navigation-sidebar row:hover { background: #272727; } .navigation-sidebar row:selected { background: #272727; font-weight: 500; } \
         .navigation-sidebar row:focus-visible { outline: 2px solid #f1f1f1; outline-offset: -2px; } \
         .navigation-sidebar.yt-nav-compact row { padding: 16px 0 14px 0; margin: 0 4px; min-width: 64px; } .navigation-sidebar.yt-nav-compact row:selected { background: none; } \
         .navigation-sidebar.yt-nav-compact row:selected:hover, .navigation-sidebar.yt-nav-compact row:hover { background: #272727; } \
         .navigation-sidebar.yt-nav-compact row label { font-size: 10px; font-weight: 400; } \
         .yt-nav-heading { color: #f1f1f1; font-size: 16px; font-weight: 700; margin: 12px 0 4px 12px; padding-top: 12px; border-top: 1px solid rgba(255,255,255,0.2); } \
         separator { background: rgba(255,255,255,0.2); } \
         .yt-chip { border-radius: 8px; padding: 0 12px; min-height: 32px; background: #272727; color: #f1f1f1; font-weight: 500; font-size: 14px; border: none; box-shadow: none; } \
         .yt-chip:hover { background: #3f3f3f; } .yt-chip:focus-visible { outline: 2px solid #f1f1f1; outline-offset: 2px; } .yt-chip-on, .yt-chip-on:hover { background: #f1f1f1; color: #0f0f0f; } \
         flowboxchild { padding: 0; border-radius: 12px; background: none; } flowboxchild:focus-visible { outline: 3px solid #f1f1f1; outline-offset: 4px; } \
         button.yt-card { background: none; border: none; box-shadow: none; padding: 0; border-radius: 12px; } button.yt-card:hover { background: none; } button.yt-card:focus-visible { outline: 3px solid #f1f1f1; outline-offset: 4px; } \
         .yt-thumb { border-radius: 12px; background: #272727; } .yt-thumb-clip { border-radius: 12px; } .yt-stack { box-shadow: 0 -4px 0 -2px #3f3f3f, 0 -8px 0 -4px #2a2a2a; margin-top: 8px; } progressbar.yt-resume > trough { min-height: 4px; background: alpha(#717171, 0.6); border-radius: 0; } progressbar.yt-resume > trough > progress { min-height: 4px; background: #ff0033; border-radius: 0; } .yt-kbd { font-family: monospace; background: #272727; border-radius: 6px; padding: 2px 8px; } .yt-new-dot { background: #3ea6ff; border-radius: 9999px; min-width: 4px; min-height: 4px; } \
         .yt-title { font-weight: 500; font-size: 16px; color: #f1f1f1; } .yt-title-s { font-weight: 500; font-size: 14px; color: #f1f1f1; } \
         .yt-meta { font-size: 14px; color: #aaaaaa; } .yt-meta-s { font-size: 12px; color: #aaaaaa; } \
         .yt-duration { background: rgba(0,0,0,0.6); color: #ffffff; font-weight: 500; font-size: 12px; padding: 1px 4px; border-radius: 4px; } .yt-live { background: #cc0000; } \
         button.yt-queue { background: rgba(0,0,0,0.8); border-radius: 4px; min-width: 28px; min-height: 28px; padding: 0; opacity: 0; } \
         flowboxchild:hover button.yt-queue, flowboxchild:focus-within button.yt-queue { opacity: 1; } \
         button.yt-more { min-width: 36px; min-height: 36px; opacity: 0.0; } flowboxchild:hover button.yt-more, flowboxchild:focus-within button.yt-more, button.yt-more:focus-visible { opacity: 1; } \
         popover.yt-menu > contents { background: #282828; color: #f1f1f1; border-radius: 12px; padding: 8px 0; box-shadow: 0 4px 32px rgba(0,0,0,0.6); } \
         .yt-menu-item { padding: 8px 16px; border-radius: 0; min-height: 36px; color: #f1f1f1; font-size: 14px; } .yt-menu-item:hover, .yt-menu-item:focus-visible { background: #3e3e3e; } \
         .yt-watch-title { font-size: 20px; font-weight: 700; color: #f1f1f1; } \
         .yt-channel-name { font-size: 16px; font-weight: 500; color: #f1f1f1; } \
         button.yt-subscribe { background: #f1f1f1; color: #0f0f0f; border-radius: 9999px; padding: 0 16px; min-height: 36px; font-weight: 500; font-size: 14px; border: none; box-shadow: none; } \
         button.yt-subscribe:hover { background: #d9d9d9; } button.yt-subscribe.yt-subscribed { background: #272727; color: #f1f1f1; } \
         button.yt-pill, menubutton.yt-pill > button { background: #272727; color: #f1f1f1; border-radius: 9999px; padding: 0 16px 0 12px; min-height: 36px; font-weight: 500; font-size: 14px; border: none; box-shadow: none; margin-left: 8px; } \
         button.yt-pill:hover, menubutton.yt-pill > button:hover { background: #3f3f3f; } \
         menubutton.yt-round > button { padding: 0; min-width: 36px; } \
         .yt-rate button.yt-pill { margin-left: 0; } .yt-rate { margin-left: 8px; } \
         .yt-rate button.yt-pill-left { border-radius: 9999px 0 0 9999px; border-right: 1px solid rgba(255,255,255,0.2); padding: 0 12px 0 12px; } \
         .yt-rate button.yt-pill-right { border-radius: 0 9999px 9999px 0; padding: 0 12px; } \
         button.yt-pill.yt-on { background: #3f3f3f; } \
         .yt-desc { background: #272727; border-radius: 12px; padding: 12px; color: #f1f1f1; font-size: 14px; } \
         .yt-desc-head { font-weight: 500; font-size: 14px; } \
         button.yt-more-link { font-weight: 500; padding: 0; min-height: 0; color: #f1f1f1; } \
         entry.yt-comment-entry { background: none; border: none; border-bottom: 1px solid #717171; border-radius: 0; color: #f1f1f1; box-shadow: none; } \
         .yt-comments, .yt-comments row { background: #0f0f0f; color: #f1f1f1; } \
         popover > contents { background: #282828; color: #f1f1f1; } \
         .yutube-mini { background: #212121; border-radius: 12px; } \
         .yt-side-head { font-size: 16px; font-weight: 500; margin: 0 0 4px 0; } \
         .yt-page-title { font-size: 36px; font-weight: 700; margin: 4px 0 12px 8px; color: #f1f1f1; } \
         button.yt-card.yt-more-page { background: #272727; border-radius: 9999px; padding: 0 20px; min-height: 40px; font-weight: 500; font-size: 14px; color: #f1f1f1; } \
         button.yt-card.yt-more-page:hover, button.yt-card.yt-more-page:focus-visible { background: #3f3f3f; } \
         label.heading { color: #f1f1f1; }",
    );
    gtk::style_context_add_provider_for_display(
        &gtk::prelude::WidgetExt::display(&window),
        &css,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );

    let player: P = Rc::new(Player {
        ui: Ui {
            window: window.clone(),
            stack: stack.clone(),
            picture: picture.clone(),
            play: play.clone(),
            scale: scale.clone(),
            pos,
            dur,
            mute: mute.clone(),
            volume: volume.clone(),
            status,
            empty_status,
            home: home.clone(),
            recent_box,
            recent_list: recent_list.clone(),
            clear_btn: clear_btn.clone(),
            resume_bar,
            resume_label,
            restart_btn: restart_btn.clone(),
            sample_buttons: sample_buttons.clone(),
            drag_source_widget,
            yt_toggle: yt_toggle.clone(),
            yt_reveal: yt_reveal.clone(),
            yt_entry: yt_entry.clone(),
            yt_paste: yt_paste.clone(),
            yt_open: yt_open.clone(),
            yt_status: yt_status.clone(),
            yt_watch: yt_watch.clone(),
            web_box: web_box.clone(),
            web_comments: web_comments.clone(),
            comments_scroll: comments_scroll.clone(),
            comments_list: comments_list.clone(),
            info_box: info_box.clone(),
            info_title: info_title.clone(),
            info_channel: info_channel.clone(),
            info_sub: info_sub.clone(),
            info_like: info_like.clone(),
            info_save: info_save.clone(),
            save_box: save_box.clone(),
            info_status: info_status.clone(),
            comment_entry: comment_entry.clone(),
            comment_send: comment_send.clone(),
            mini: mini.clone(),
            mini_box: mini_box.clone(),
            mini_title: mini_title.clone(),
            web_auto: web_auto.clone(),
            web_status: web_status.clone(),
            web_fallback: web_fallback.clone(),
            yt_queue_add: yt_queue_add.clone(),
            queue_box,
            queue_title,
            queue_list,
            queue_next: queue_next.clone(),
            queue_clear: queue_clear.clone(),
            web_next: web_next.clone(),
            search_entry: search_entry.clone(),
            search_live: search_live.clone(),
            search_btn: search_btn.clone(),
            search_web: search_web.clone(),
            search_status,
            search_grid: search_grid.clone(),
            grid_title: grid_title.clone(),
            content_stack: content_stack.clone(),
            nav: nav.clone(),
            top_signin: top_signin.clone(),
            top_acct: top_acct.clone(),
            top_web_label: top_web_label.clone(),
            top_web_btn: top_web_btn.clone(),
            welcome_status: welcome_status.clone(),
            side_box: side_box.clone(),
            side_scroll_w: side_w.clone(),
            nav_subs: nav_subs.clone(),
            nav_subs_head: nav_subs_head.clone(),
            top_acct_label: top_acct_label.clone(),
            info_share: info_share.clone(),
            info_avatar: info_avatar.clone(),
            info_dislike: info_dislike.clone(),
            info_desc: info_desc.clone(),
            info_more: info_more.clone(),
            acct_status,
            acct_connect: acct_connect.clone(),
            acct_cancel: acct_cancel.clone(),
            acct_subs: acct_subs.clone(),
            acct_lists: acct_lists.clone(),
            acct_feed: acct_feed.clone(),
            acct_web: acct_web.clone(),
            acct_web_status: acct_web_status.clone(),
            signin_box: signin_box.clone(),
            lists_list: lists_list.clone(),
            acct_logout: acct_logout.clone(),
            acct_perms: acct_perms.clone(),
            subs_list,
            subs_more: subs_more.clone(),
            follow_toggle: follow_toggle.clone(),
            follow_reveal: follow_reveal.clone(),
            follow_entry: follow_entry.clone(),
            follow_add: follow_add.clone(),
            follow_refresh: follow_refresh.clone(),
            follow_import: follow_import.clone(),
            follow_status,
            follow_title,
            follow_chan_list,
            follow_filter: follow_filter.clone(),
            follow_list,
            follow_videos_note,
            chip_scroll: chip_scroll.clone(),
            chip_box: chip_box.clone(),
            nav_scroll: nav_scroll.clone(),
            top_avatar: top_avatar.clone(),
            comment_row: comment_row.clone(),
            info_subs: info_subs.clone(),
            info_stats: info_stats.clone(),
            info_like_count: info_like_count.clone(),
        },
        s: RefCell::new(Session::default()),
        recents: RefCell::new(load_recents()),
        dragging: Cell::new(false),
        programmatic: Cell::new(false),
        last_drag_log_ms: Cell::new(0),
        last_pointer: Cell::new(None),
        web: RefCell::new(None),
        queue: RefCell::new(Vec::new()),
        search_gen: Cell::new(0),
        search_cancel: RefCell::new(None),
        search_session: RefCell::new(None),
        search_hits: RefCell::new(Vec::new()),
        search_rows: RefCell::new(Vec::new()),
        titles: RefCell::new(std::collections::HashMap::new()),
        acct: RefCell::new(AccountState::default()),
        acct_cfg: account::ClientConfig::from_env(),
        acct_ep: acct_endpoints(),
        channel_gen: Cell::new(0),
        follow_channels: RefCell::new(Vec::new()),
        follow_videos: RefCell::new(Vec::new()),
        follow_refreshed: Cell::new(None),
        follow_gen: Cell::new(0),
        auto_last: RefCell::new(None),
        web_fs: RefCell::new(None),
        comments_gen: Cell::new(0),
        vinfo: RefCell::new(VState::default()),
        save_btns: RefCell::new(vec![]),
        save_updating: Cell::new(false),
        feed_gen: Cell::new(0),
        thumb_session: RefCell::new(None),
        thumb_gen: Cell::new(0),
        thumb_ok: Cell::new(0),
        thumb_fail: Cell::new(0),
        nav_mode: RefCell::new(String::new()),
        nav_subs_all: Cell::new(false),
        card_meta: RefCell::new(vec![]),
        side_ids: RefCell::new(vec![]),
        chapters: RefCell::new(vec![]),
        web_back: RefCell::new(vec![]),
        web_net: RefCell::new(None),
        tele_filter: RefCell::new(None),
        yt_signed: Cell::new(None),
        yt_lists: yt_lists::Lists::new(),
        web_handle: RefCell::new(None),
        oauth_handle: RefCell::new(None),
        oauth_bound: RefCell::new(None),
        card_thumbs: RefCell::new(None),
        yt_cursor: RefCell::new(None),
        yt_more: RefCell::new(None),
        signin_closing: Cell::new(false),
        follow_session: RefCell::new(None),
        follow_rows: RefCell::new(Vec::new()),
        card_h: Cell::new(180),
        more_focus: Cell::new(false),
        more_loading: RefCell::new(None),
        yt_query: RefCell::new(None),
        yt_guide: RefCell::new(vec![]),
        yt_explore: RefCell::new(vec![]),
        yt_channel: RefCell::new(None),
        list_meta: RefCell::new(std::collections::HashMap::new()),
        nav_compact: Cell::new(false),
    });
    player.nav_set_compact(true);
    {
        let p = Rc::downgrade(&player);
        menu_btn.connect_clicked(move |_| {
            if let Some(p) = p.upgrade() {
                p.nav_set_compact(!p.nav_compact.get());
            }
        });
        // youtube.com loads the next page when the list is scrolled near its end.
        let p = Rc::downgrade(&player);
        grid_scroll.vadjustment().connect_value_changed(move |a| {
            let Some(p) = p.upgrade() else { return };
            let near_end = a.value() + a.page_size() >= a.upper() - a.page_size() * 0.5;
            if near_end && p.yt_more.borrow().is_some() {
                p.yt_more();
            }
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let p = Rc::downgrade(&player);
        keys.connect_key_pressed(move |_, key, _, _| match (p.upgrade(), key) {
            (Some(p), gdk::Key::Down) => p.grid_step(true),
            (Some(p), gdk::Key::Up) => p.grid_step(false),
            (Some(p), gdk::Key::End) => p.grid_edge(true),
            (Some(p), gdk::Key::Home) => p.grid_edge(false),
            _ => glib::Propagation::Proceed,
        });
        player.ui.search_grid.add_controller(keys);
        // The guide as youtube.com chooses it (kevlar_persistent_guide_width_threshold 1312,
        // kevlar_mini_guide_width_threshold 791): full from 1312 px, the icon column below,
        // decided once from the first width the window is given (the window is always mapped,
        // whichever page is up); the menu button turns it after.
        let pw = Rc::downgrade(&player);
        player.ui.window.add_tick_callback(move |win, _| match pw.upgrade() {
            Some(p) if win.width() > 0 => {
                p.nav_set_compact(win.width() < 1312);
                glib::ControlFlow::Break
            }
            Some(_) => glib::ControlFlow::Continue,
            None => glib::ControlFlow::Break,
        });
        // The grid follows the width it is given (Player::grid_fit).
        let p = Rc::downgrade(&player);
        grid_scroll.add_tick_callback(move |w, _| match p.upgrade() {
            Some(p) => {
                p.grid_fit(w.width());
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
    }
    player.follows_load();
    // Telemetri filtresi derlenir; YouTube oynatıcı oturumu yalnız yerel çerez deposundan denetlenir.
    player.telemetry_filter_init();
    player.yt_web_check();
    // Kayıtlı oturum yalnız diskten okunur; Google'a ilk hesap işleminde gidilir.
    if player.acct_cfg.is_some() {
        player.acct_load_saved();
    }
    player.render_follow_channels();
    player.render_follow_videos();
    let p = player.clone();
    follow_toggle.connect_clicked(move |_| {
        let show = !p.ui.follow_reveal.reveals_child();
        p.ui.follow_reveal.set_reveal_child(show);
        log_line(json!({"event": "follow-panel", "open": show}));
    });
    let p = player.clone();
    follow_add.connect_clicked(move |_| p.follow_add_requested());
    let p = player.clone();
    follow_entry.connect_activate(move |_| p.follow_add_requested());
    let p = player.clone();
    follow_refresh.connect_clicked(move |_| p.follows_refresh());
    let p = player.clone();
    follow_import.connect_clicked(move |_| p.follow_import_dialog());
    let p = player.clone();
    follow_filter.connect_changed(move |_| p.render_follow_videos());
    if player.acct_cfg.is_none() {
        player.acct_set_status("Hesap bağlantısı bu derlemede yapılandırılmadı.", false);
    } else if player.acct.borrow().phase != AcctPhase::Connected {
        player.acct_set_status("Bağlı değil.", false);
    }
    player.acct_refresh_ui();
    {
        let connected = player.acct.borrow().phase == AcctPhase::Connected;
        let autotest = std::env::var_os("YUTUBE_DESKTOP_AUTOTEST").is_some();
        let row = if autotest {
            player.nav_row("tools")
        } else {
            player.ui.nav.row_at_index(0)
        };
        player.ui.nav.select_row(row.as_ref());
        if autotest {
            player.ui.content_stack.set_visible_child_name("tools");
        } else {
            // The home page: the account's own once the YouTube session is confirmed
            // (yt_web_check), the sign-in page until then.
            player.nav_go("home");
            if connected {
                player.acct_load_subs(false);
                player.acct_me();
            }
        }
    }
    let p = player.clone();
    acct_connect.connect_clicked(move |_| p.acct_connect_requested());
    let p = player.clone();
    acct_cancel.connect_clicked(move |_| {
        p.acct_clear("cancel");
        p.acct_set_status("Bağlanma iptal edildi.", false);
    });
    let p = player.clone();
    acct_subs.connect_clicked(move |_| p.acct_load_subs(false));
    let p = player.clone();
    acct_lists.connect_clicked(move |_| p.acct_load_lists());
    let p = player.clone();
    acct_feed.connect_clicked(move |_| p.acct_feed());
    let p = player.clone();
    subs_more.connect_clicked(move |_| p.acct_load_subs(true));
    let p = player.clone();
    acct_logout.connect_clicked(move |_| {
        p.acct_clear("logout");
        p.yt_web_signout("logout");
        p.acct_set_status(
            "Bu cihazda çıkış yapıldı: oturum ve istekler bellekten silindi. Google'daki uygulama izni değişmedi.",
            false,
        );
    });
    let p = player.clone();
    acct_perms.connect_clicked(move |_| {
        p.launch_in_browser(
            account::GOOGLE_PERMISSIONS_URL.to_string(),
            "google-permissions",
        )
    });
    if Player::search_key().is_none() {}
    log_line(
        json!({"event": "recent-loaded", "file": state_file(), "items": player.recents.borrow().len()}),
    );
    player.refresh_recents();

    let p = player.clone();
    open_btn.connect_clicked(move |_| p.choose_file());
    let p = player.clone();
    empty_open.connect_clicked(move |_| p.choose_file());
    for (f, b) in &sample_buttons {
        let p = player.clone();
        let f = PathBuf::from(f);
        b.connect_clicked(move |_| p.open(f.clone(), "sample-button"));
    }
    let p = player.clone();
    top_signin.connect_clicked(move |_| p.signin_all());
    let p = player.clone();
    w_signin.connect_clicked(move |_| p.signin_all());
    let p = player.clone();
    w_local.connect_clicked(move |_| {
        let row = p.nav_row("tools");
        p.ui.nav.select_row(row.as_ref());
        p.nav_go("tools");
    });
    let p = player.clone();
    let pop = acct_pop.clone();
    top_web_btn.connect_clicked(move |_| {
        pop.popdown();
        p.yt_web_button();
    });
    let pop = acct_pop.clone();
    let perms = acct_perms.clone();
    top_perms.connect_clicked(move |_| {
        pop.popdown();
        perms.emit_clicked();
    });
    let pop = acct_pop.clone();
    let lo = acct_logout.clone();
    top_logout.connect_clicked(move |_| {
        pop.popdown();
        lo.emit_clicked();
    });
    let p = player.clone();
    nav.connect_row_activated(move |_, row| {
        let n = row.widget_name();
        if n.starts_with("sub:") || n == "subs-more" || n.starts_with("exp:") {
            return p.nav_open_sub(n.as_str());
        }
        p.nav_go(n.as_str());
    });
    let p = player.clone();
    home.connect_clicked(move |_| {
        if !p.minimize_web() {
            p.go_home()
        }
    });
    let p = player.clone();
    logo_btn.connect_clicked(move |_| {
        if p.ui.stack.visible_child_name().as_deref() != Some("empty") && !p.minimize_web() {
            p.go_home();
        }
        p.nav_go("home");
    });
    let p = player.clone();
    web_comments.connect_clicked(move |_| p.load_comments());
    let p = player.clone();
    acct_web.connect_clicked(move |_| p.yt_web_button());
    let p = player.clone();
    signin_cancel.connect_clicked(move |_| p.yt_signin_close("cancel"));
    let p = player.clone();
    info_like.connect_clicked(move |_| p.vinfo_like());
    let p = player.clone();
    info_dislike.connect_clicked(move |_| p.vinfo_rate("dislike"));
    let d = info_desc.clone();
    info_more.connect_clicked(move |b| {
        let open = d.lines() == 3;
        d.set_lines(if open { -1 } else { 3 });
        d.set_ellipsize(if open {
            gtk::pango::EllipsizeMode::None
        } else {
            gtk::pango::EllipsizeMode::End
        });
        b.set_label(if open {
            "Daha az göster"
        } else {
            "…daha fazla"
        });
    });
    let p = player.clone();
    info_share.connect_clicked(move |b| {
        let id = p.vinfo.borrow().video_id.clone();
        if !id.is_empty() {
            b.clipboard().set_text(&format!("https://youtu.be/{id}"));
            p.vinfo_status("✓ Bağlantı panoya kopyalandı", false);
        }
    });
    let p = player.clone();
    info_sub.connect_clicked(move |_| p.vinfo_sub());
    let p = player.clone();
    comment_send.connect_clicked(move |_| p.vinfo_comment());
    let p = player.clone();
    comment_entry.connect_activate(move |_| p.vinfo_comment());
    let p = player.clone();
    save_pop.connect_show(move |_| p.vinfo_load_lists());
    let p = player.clone();
    mini_expand.connect_clicked(move |_| p.expand_web());
    let p = player.clone();
    mini_close.connect_clicked(move |_| p.stop_web("mini-close"));
    let p = player.clone();
    web_auto.connect_toggled(move |b| {
        log_line(json!({"event": "auto-next", "on": b.is_active(), "queue": p.queue_ids()}))
    });
    let p = player.clone();
    yt_toggle.connect_clicked(move |_| {
        let show = !p.ui.yt_reveal.reveals_child();
        p.ui.yt_reveal.set_reveal_child(show);
        if show {
            p.ui.yt_entry.grab_focus();
        }
        log_line(json!({"event": "yt-panel", "open": show}));
    });
    let p = player.clone();
    yt_entry.connect_changed(move |_| {
        p.yt_validate();
    });
    let p = player.clone();
    yt_entry.connect_activate(move |_| p.yt_watch_requested("entry-enter"));
    let p = player.clone();
    yt_open.connect_clicked(move |_| p.yt_open_requested("open-button"));
    let p = player.clone();
    yt_watch.connect_clicked(move |_| p.yt_watch_requested("watch-button"));
    let p = player.clone();
    web_fallback.connect_clicked(move |_| {
        let url = p.web.borrow().as_ref().map(|w| w.url.clone());
        if let Some(url) = url {
            p.launch_in_browser(url, "web-fallback");
        }
    });
    let p = player.clone();
    web_close.connect_clicked(move |_| p.go_home());
    let p = player.clone();
    search_btn.connect_clicked(move |_| p.search_requested("search-button"));
    let p = player.clone();
    search_entry.connect_activate(move |_| p.search_requested("search-enter"));
    let p = player.clone();
    search_web.connect_clicked(move |_| {
        let q = p.ui.search_entry.text().to_string();
        p.launch_in_browser(search::browser_url(&q), "search-browser");
    });
    let p = player.clone();
    yt_queue_add.connect_clicked(move |_| p.queue_add_requested("queue-add-button"));
    let p = player.clone();
    queue_next.connect_clicked(move |_| p.queue_open(0, "queue-next-home"));
    let p = player.clone();
    web_next.connect_clicked(move |_| p.queue_open(0, "queue-next-web"));
    let p = player.clone();
    queue_clear.connect_clicked(move |_| {
        p.queue.borrow_mut().clear();
        log_line(json!({"event": "queue-clear"}));
        p.refresh_queue();
    });
    let p = player.clone();
    yt_paste.connect_clicked(move |_| {
        let p = p.clone();
        let clip = gtk::prelude::WidgetExt::display(&p.ui.window).clipboard();
        glib::spawn_future_local(async move {
            match clip.read_text_future().await {
                Ok(Some(t)) => {
                    log_line(json!({"event": "yt-paste", "chars": t.chars().count()}));
                    p.ui.yt_entry.set_text(t.trim());
                    p.ui.yt_entry.grab_focus();
                }
                _ => {
                    p.ui.yt_status.set_label("Panoda metin yok");
                    log_line(json!({"event": "yt-paste", "empty": true}));
                }
            }
        });
    });
    let p = player.clone();
    clear_btn.connect_clicked(move |_| p.clear_recents());
    let p = player.clone();
    recent_list.connect_row_activated(move |_, row| {
        let path: Option<PathBuf> = unsafe {
            row.data::<PathBuf>("yutube-path")
                .map(|d| d.as_ref().clone())
        };
        if let Some(path) = path {
            p.open(path, "recent-row");
        }
    });
    let p = player.clone();
    restart_btn.connect_clicked(move |_| {
        p.ui.resume_bar.set_visible(false);
        p.seek(0, "restart-button");
        if let Some(pl) = p.pipeline() {
            set_state_async(&pl, gst::State::Playing);
        }
        p.ui.picture.grab_focus();
    });
    let p = player.clone();
    play.connect_clicked(move |_| p.toggle_play("play-button"));
    let p = player.clone();
    fs_btn.connect_clicked(move |_| {
        p.set_fullscreen(!p.ui.window.is_fullscreen(), "fullscreen-button")
    });
    let p = player.clone();
    mute.connect_toggled(move |b| {
        b.set_icon_name(if b.is_active() { "audio-volume-muted-symbolic" } else { "audio-volume-high-symbolic" });
        p.apply_volume();
        log_line(json!({"event": "mute", "on": b.is_active(),
            "element_mute": p.pipeline().and_then(|x| x.by_name("vol")).map(|v| v.property::<bool>("mute"))}));
    });
    let p = player.clone();
    volume.connect_value_changed(move |_| p.apply_volume());

    // Zaman çubuğu: ham işaretçi olayları (GestureClick sürüklemede iptal olur, GtkRange'in kendi
    // sürükleme hareketi diziyi sahiplenir). Basılıyken yalnız etiket; bırakınca tek seek.
    let legacy = gtk::EventControllerLegacy::new();
    legacy.set_propagation_phase(gtk::PropagationPhase::Capture);
    let p = player.clone();
    legacy.connect_event(move |_, ev| {
        match ev.event_type() {
            gdk::EventType::ButtonPress if p.ui.scale.is_sensitive() => {
                p.dragging.set(true);
                log_line(json!({"event": "scale-press", "scale_s": p.ui.scale.value()}));
            }
            gdk::EventType::ButtonRelease if p.dragging.get() => {
                p.dragging.set(false);
                let v = p.ui.scale.value();
                log_line(json!({"event": "scale-release", "scale_s": v}));
                p.seek((v.max(0.0) * 1e9) as u64, "scale-release");
            }
            _ => {}
        }
        glib::Propagation::Proceed
    });
    scale.add_controller(legacy);
    let p = player.clone();
    scale.connect_change_value(move |_, _, v| {
        // Klavye ile değişim (sürükleme dışında): doğrudan seek.
        if !p.dragging.get() && !p.programmatic.get() {
            p.seek((v.max(0.0) * 1e9) as u64, "scale-keyboard");
        }
        glib::Propagation::Proceed
    });

    // Video alanı: tık odağı alır (Boşluk/yön tuşları oynatıcıya), çift tık tam ekran.
    let click = gtk::GestureClick::new();
    let p = player.clone();
    click.connect_pressed(move |_, n, _, _| {
        p.ui.picture.grab_focus();
        if n == 2 {
            p.set_fullscreen(!p.ui.window.is_fullscreen(), "double-click");
        }
    });
    picture.add_controller(click);

    // Sürükle-bırak: pencerenin tamamı dosya kabul eder.
    let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
    let p = player.clone();
    drop.connect_enter(move |_, _, _| {
        p.ui.stack.add_css_class("yutube-drop");
        log_line(json!({"event": "drop-enter"}));
        gdk::DragAction::COPY
    });
    let p = player.clone();
    drop.connect_leave(move |_| p.ui.stack.remove_css_class("yutube-drop"));
    let p = player.clone();
    drop.connect_drop(move |_, value, x, y| {
        p.ui.stack.remove_css_class("yutube-drop");
        let files = value
            .get::<gdk::FileList>()
            .map(|l| l.files())
            .unwrap_or_default();
        let first = files.iter().find_map(|f| f.path());
        log_line(json!({"event": "drop", "x": x, "y": y, "files": files.len(), "path": first}));
        match first {
            Some(path) => {
                p.open(path, "drop");
                true
            }
            None => {
                p.show_error("Bırakılan öğe yerel bir dosya değil");
                false
            }
        }
    });
    drop.set_propagation_phase(gtk::PropagationPhase::Capture);
    window.add_controller(drop);

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let p = player.clone();
    keys.connect_key_pressed(move |_, key, code, mods| {
        if let Some(osd) = p.web.borrow().as_ref().and_then(|ws| ws.osd.clone()) {
            if p.ui.stack.visible_child_name().as_deref() == Some("web") {
                osd.activity("key");
            }
        }
        let r = match remote_key(&p, key, code) {
            glib::Propagation::Stop => glib::Propagation::Stop,
            _ => handle_key(&p, key, mods),
        };
        let focus = gtk::prelude::GtkWindowExt::focus(&p.ui.window);
        log_line(json!({"event": "key", "key": key.name().map(|s| s.to_string()), "handled": r == glib::Propagation::Stop,
            "focus": focus.as_ref().map(|f| f.type_().name().to_string()),
            "focus_text": focus.as_ref().and_then(widget_text)}));
        r
    });
    window.add_controller(keys);

    // Test kanıtı: işaretçi basışları pencere koordinatıyla.
    let presses = gtk::GestureClick::new();
    presses.set_propagation_phase(gtk::PropagationPhase::Capture);
    presses.connect_pressed(move |g, n, x, y| {
        let target = g
            .widget()
            .and_then(|w| w.pick(x, y, gtk::PickFlags::DEFAULT))
            .map(|w| w.type_().name().to_string());
        log_line(json!({"event": "pointer-press", "x": x, "y": y, "n": n, "target": target}));
    });
    window.add_controller(presses);
    let motion = gtk::EventControllerMotion::new();
    motion.set_propagation_phase(gtk::PropagationPhase::Capture);
    let p = player.clone();
    motion.connect_motion(move |_, x, y| p.last_pointer.set(Some((x, y))));
    let p = player.clone();
    motion.connect_enter(move |_, x, y| p.last_pointer.set(Some((x, y))));
    window.add_controller(motion);

    window.connect_fullscreened_notify(move |w| {
        log_line(json!({"event": "fullscreen", "on": w.is_fullscreen()}))
    });
    let p = player.clone();
    window.connect_close_request(move |w| {
        log_line(json!({"event": "close"}));
        p.acct_clear("close");
        p.follow_gen.set(p.follow_gen.get() + 1);
        if let Some(s) = p.follow_session.borrow_mut().take() {
            s.abort();
        }
        if let Some(s) = p.search_session.borrow_mut().take() {
            s.abort();
        }
        p.stop_web("close");
        p.teardown("close");
        let pending: Vec<_> = std::mem::take(&mut p.s.borrow_mut().stopping);
        if pending.iter().all(|h| h.is_finished()) {
            log_line(json!({"event": "closed", "pipelines_stopped": true}));
            return glib::Propagation::Proceed;
        }
        w.set_visible(false);
        let w = w.clone();
        let mut pending = Some(pending);
        glib::timeout_add_local(Duration::from_millis(20), move || {
            if pending.as_ref().unwrap().iter().all(|h| h.is_finished()) {
                for h in pending.take().unwrap() {
                    let _ = h.join();
                }
                log_line(json!({"event": "closed", "pipelines_stopped": true}));
                w.destroy();
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
        glib::Propagation::Stop
    });

    let p = Rc::downgrade(&player);
    glib::timeout_add_local(Duration::from_millis(100), move || match p.upgrade() {
        Some(p) => {
            p.web_tick();
            p.tick();
            glib::ControlFlow::Continue
        }
        None => glib::ControlFlow::Break,
    });

    window.present();
    // Televizyonda kumanda yan menünün ilk satırından başlar.
    if std::env::var_os("YUTUBE_TV").is_some() {
        if let Some(r) = player.ui.nav.row_at_index(0) {
            r.grab_focus();
        }
    }
    // Diagnostics only: how many video frames reached the screen, 5 s per line.
    //
    // The window's frame clock ticks at the output's refresh whether or not a video frame
    // changed (120 a second on a 120 Hz output while the video is 60), so its rate is reported
    // as `clock_fps` and never as the video's. A video frame is presented when the commit that
    // carries its texture is: GTK commits the video subsurface with the window, and Weston's
    // wp_presentation feedback for that commit arrives in the frame clock's timings. Frames
    // the window imported but replaced before a commit are `superseded` (never on screen).
    // `vblanks` counts presentation intervals in refresh periods: a steady 60 fps video on a
    // 120 Hz output is all 2s.
    if diag_enabled() {
        if let Some(fc) = window.frame_clock() {
            struct Present {
                t0: i64,
                ticks: u32,
                last_frames: u64,
                pending: std::collections::VecDeque<i64>,
                presented: u64,
                superseded: u64,
                unconfirmed: u64,
                last_present: i64,
                vblanks: [u32; 6],
                max_interval_us: i64,
            }
            let st = RefCell::new(Present {
                t0: glib::monotonic_time(),
                ticks: 0,
                last_frames: plane::frames(),
                pending: Default::default(),
                presented: 0,
                superseded: 0,
                unconfirmed: 0,
                last_present: 0,
                vblanks: [0; 6],
                max_interval_us: 0,
            });
            fc.connect_after_paint(move |fc| {
                let mut s = st.borrow_mut();
                s.ticks += 1;
                let frames = plane::frames();
                let new = frames.saturating_sub(s.last_frames);
                s.last_frames = frames;
                if new > 0 {
                    s.superseded += new - 1;
                    s.pending.push_back(fc.frame_counter());
                }
                while let Some(&counter) = s.pending.front() {
                    let Some(t) = fc.timings(counter) else {
                        s.pending.pop_front();
                        s.unconfirmed += 1;
                        continue;
                    };
                    if !t.is_complete() {
                        break;
                    }
                    s.pending.pop_front();
                    let p = t.presentation_time();
                    if p <= 0 {
                        s.unconfirmed += 1;
                        continue;
                    }
                    s.presented += 1;
                    if s.last_present > 0 {
                        let interval = p - s.last_present;
                        s.max_interval_us = s.max_interval_us.max(interval);
                        let refresh = t.refresh_interval();
                        if refresh > 0 {
                            let n = ((interval as f64 / refresh as f64).round() as usize).clamp(0, 5);
                            s.vblanks[n] += 1;
                        }
                    }
                    s.last_present = p;
                }
                let now = glib::monotonic_time();
                if now - s.t0 >= 5_000_000 {
                    let secs = (now - s.t0) as f64 / 1e6;
                    let r = |x: f64| (x * 10.0).round() / 10.0;
                    log_line(json!({"event": "video-present", "secs": r(secs),
                        "clock_fps": r(s.ticks as f64 / secs),
                        "presented": s.presented, "presented_fps": r(s.presented as f64 / secs),
                        "superseded": s.superseded, "unconfirmed": s.unconfirmed,
                        "vblanks": s.vblanks, "max_interval_ms": s.max_interval_us / 1000,
                        "plane": plane::stats()}));
                    s.t0 = now;
                    s.ticks = 0;
                    s.presented = 0;
                    s.superseded = 0;
                    s.unconfirmed = 0;
                    s.vblanks = [0; 6];
                    s.max_interval_us = 0;
                }
            });
        }
    }
    if let Some(f) = initial {
        // YouTube bağlantısı verildiyse resmî oynatıcıda aç (kullanıcının açık eylemi); değilse yerel dosya.
        let arg = f.to_string_lossy().to_string();
        match (arg.starts_with("http://") || arg.starts_with("https://"))
            .then(|| youtube::parse(&arg).ok())
            .flatten()
        {
            Some(w) => player.open_web(w, "argument"),
            None => player.open(f, "argument"),
        }
    }
    if let Some(dir) = std::env::var_os("YUTUBE_DESKTOP_AUTOTEST") {
        autotest::run(player.clone(), PathBuf::from(dir));
    }
}

/// Kabul akışı. Girdi adımları dış sürücüye (uinput) bırakılır; burada yalnız hedef ve etki.
mod autotest {
    use super::*;

    struct Ctx {
        p: P,
        dir: PathBuf,
        next_id: Cell<u64>,
        /// Çıkış (global) koordinatı = pencere koordinatı + ofset; gerçek işaretçiyle ölçülür.
        offset: Cell<Option<(f64, f64)>>,
    }

    async fn sleep(ms: u64) {
        glib::timeout_future(Duration::from_millis(ms)).await
    }

    impl Ctx {
        fn step(&self, name: &str, v: Value) {
            let mut v = v;
            v["step"] = json!(name);
            log_line(v);
        }
        fn state(&self) -> Option<String> {
            self.p
                .pipeline()
                .map(|pl| format!("{:?}", pl.current_state()))
        }
        fn visible(&self) -> Option<String> {
            self.p.ui.stack.visible_child_name().map(|s| s.to_string())
        }
        fn shot(&self, name: &str) {
            let path = self.dir.join(name);
            let mut r = self.p.save_window_png(&path);
            if r.is_err() {
                r = self.p.save_window_png(&path);
            }
            log_line(json!({"event": "screenshot", "path": path, "ok": r.is_ok(), "err": r.err()}));
        }
        /// Dış sürücüden gerçek girdi iste ve tamamlanmasını bekle.
        async fn input(&self, action: Value) -> bool {
            let id = self.next_id.get() + 1;
            self.next_id.set(id);
            let mut a = action;
            a["event"] = json!("input-request");
            a["id"] = json!(id);
            a["window_active"] = json!(self.p.ui.window.is_active());
            a["window_fullscreen"] = json!(self.p.ui.window.is_fullscreen());
            a["calibrated"] = json!(self.offset.get().is_some() || a["what"] == json!("calibrate"));
            a["window_size"] = json!([self.p.ui.window.width(), self.p.ui.window.height()]);
            log_line(a);
            let done = self.dir.join("input-done.jsonl");
            for _ in 0..300 {
                let hit = std::fs::read_to_string(&done)
                    .map(|t| {
                        t.lines().any(|l| {
                            serde_json::from_str::<Value>(l)
                                .map(|v| v["id"] == json!(id))
                                .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false);
                if hit {
                    sleep(150).await;
                    return true;
                }
                sleep(50).await;
            }
            log_line(json!({"event": "input-timeout", "id": id}));
            false
        }
        fn global(&self, p: (f64, f64)) -> Option<(f64, f64)> {
            self.offset.get().map(|o| (p.0 + o.0, p.1 + o.1))
        }
        /// Gerçek işaretçiyi bilinen çıkış noktalarına götür, pencerenin gördüğü konumdan ofseti ölç.
        async fn calibrate(&self) {
            let mut offs = vec![];
            for (gx, gy) in [(1097.0, 640.0), (1300.0, 700.0)] {
                self.p.last_pointer.set(None);
                self.input(json!({"action": "move", "x": gx, "y": gy, "what": "calibrate"}))
                    .await;
                sleep(150).await;
                if let Some((lx, ly)) = self.p.last_pointer.get() {
                    offs.push((gx - lx, gy - ly));
                }
            }
            let off = (offs.len() == 2
                && (offs[0].0 - offs[1].0).abs() < 2.0
                && (offs[0].1 - offs[1].1).abs() < 2.0)
                .then(|| offs[0]);
            self.offset.set(off);
            log_line(
                json!({"event": "calibrated", "samples": offs, "offset": off,
                "fullscreen": self.p.ui.window.is_fullscreen(), "maximized": self.p.ui.window.is_maximized()}),
            );
        }
        async fn click(&self, w: &impl IsA<gtk::Widget>, what: &str) -> bool {
            match self.p.point_of(w, 0.5, 0.5).and_then(|p| self.global(p)) {
                Some((x, y)) => {
                    self.input(json!({"action": "click", "x": x, "y": y, "what": what}))
                        .await
                }
                None => {
                    log_line(json!({"event": "input-no-target", "what": what}));
                    false
                }
            }
        }
        async fn key(&self, k: &str) -> bool {
            self.input(json!({"action": "key", "key": k})).await
        }
        async fn wait_playing(&self, secs: u64) -> bool {
            for _ in 0..secs * 10 {
                let ok = {
                    let s = self.p.s.borrow();
                    s.first_frame.load(Ordering::SeqCst) && s.pending_seek.is_none() && s.prerolled
                } && self
                    .p
                    .pipeline()
                    .map(|x| x.current_state() == gst::State::Playing)
                    .unwrap_or(false);
                if ok {
                    return true;
                }
                sleep(100).await;
            }
            false
        }
        async fn wait_state(&self, st: gst::State, secs: u64) -> bool {
            for _ in 0..secs * 10 {
                if self
                    .p
                    .pipeline()
                    .map(|x| x.current_state() == st)
                    .unwrap_or(false)
                {
                    return true;
                }
                sleep(100).await;
            }
            false
        }
        /// Kurulum (girdi testi değil): pencereyi büyüt ki hedefler ekranda kalsın, ofseti ölç.
        async fn setup_window(&self) {
            if self.p.ui.window.is_fullscreen() {
                self.p.set_fullscreen(false, "autotest-setup");
                sleep(800).await;
            }
            if !self.p.ui.window.is_maximized() {
                self.p.ui.window.maximize();
                for _ in 0..30 {
                    sleep(100).await;
                    if self.p.ui.window.is_maximized() {
                        break;
                    }
                }
                sleep(800).await;
            }
            self.calibrate().await;
        }
        fn frac_of_scale(&self) -> f32 {
            let (lo, hi) = (
                self.p.ui.scale.adjustment().lower(),
                self.p.ui.scale.adjustment().upper(),
            );
            if hi > lo {
                ((self.p.ui.scale.value() - lo) / (hi - lo)) as f32
            } else {
                0.0
            }
        }
        async fn drag_scale(&self, to: f32, hold_ms: u64, what: &str) {
            let f = self
                .p
                .point_of(
                    &self.p.ui.scale,
                    self.frac_of_scale().clamp(0.01, 0.99),
                    0.5,
                )
                .and_then(|p| self.global(p));
            let t = self
                .p
                .point_of(&self.p.ui.scale, to, 0.5)
                .and_then(|p| self.global(p));
            if let (Some(f), Some(t)) = (f, t) {
                self.input(json!({"action": "drag", "x0": f.0, "y0": f.1, "x1": t.0, "y1": t.1, "hold_ms": hold_ms, "what": what}))
                    .await;
            }
        }
    }

    fn yt_list_log(
        feed: yt_lists::Feed,
        r: &Result<yt_lists::Page, yt_lists::ListError>,
        page2: Option<usize>,
    ) {
        match r {
            Ok(p) => {
                let ids: std::collections::HashSet<&str> =
                    p.items.iter().map(|i| i.id.as_str()).collect();
                let sections: std::collections::HashSet<&str> = p
                    .items
                    .iter()
                    .filter_map(|i| i.section.as_deref())
                    .collect();
                log_line(
                    json!({"event": "yt-list", "feed": feed.name(), "result": "ok",
                    "items": p.items.len(), "distinct_ids": ids.len(), "sections": sections.len(),
                    "with_section": p.items.iter().filter(|i| i.section.is_some()).count(),
                    "next": p.next.is_some(), "page2_items": page2}),
                )
            }
            Err(e) => log_line(
                json!({"event": "yt-list", "feed": feed.name(), "result": format!("{e:?}")}),
            ),
        }
    }

    /// The account's own lists from this process, counts only. Read-only:
    /// nothing is written to the account or to the cookie store.
    async fn yt_lists_flow(c: &Rc<Ctx>) {
        for _ in 0..100 {
            if c.p.yt_signed.get().is_some() {
                break;
            }
            sleep(100).await;
        }
        let net = c.p.yt_web_session();
        let mut first_list = None;
        for feed in yt_lists::Feed::ALL {
            let r = c.p.yt_lists.page(&net, feed, None).await;
            if let Ok(p) = &r {
                if feed == yt_lists::Feed::Library {
                    first_list = p.items.iter().find(|i| i.playlist).map(|i| i.id.clone());
                }
            }
            let page2 = match &r {
                Ok(p)
                    if p.next.is_some()
                        && matches!(feed, yt_lists::Feed::Home | yt_lists::Feed::History) =>
                {
                    c.p.yt_lists
                        .page(&net, feed, p.next.as_deref())
                        .await
                        .ok()
                        .map(|q| q.items.len())
                }
                _ => None,
            };
            yt_list_log(feed, &r, page2);
        }
        // One of the account's playlists, opened by its id.
        let pl = match &first_list {
            Some(id) => match c.p.yt_lists.playlist(&net, id, None, false).await {
                Ok(p) => json!({"ok": true, "items": p.items.len(), "next": p.next.is_some()}),
                Err(e) => json!({"ok": false, "result": format!("{e:?}")}),
            },
            None => json!({"ok": false, "result": "no playlist"}),
        };
        log_line(json!({"event": "yt-list-playlist", "playlist": pl}));
        let h = c.p.yt_lists.handle(&net).await;
        log_line(
            json!({"event": "yt-list-handle", "known": matches!(h, Ok(Some(_))),
            "result": match &h { Ok(_) => "ok".to_string(), Err(e) => format!("{e:?}") }}),
        );
        log_line(
            json!({"event": "yt-list-account", "server_verified": c.p.yt_lists.server_verified()}),
        );

        // A clear() (account change) while the cookies are read: the answer
        // is dropped. Only memory is cleared; the store is not touched.
        let (p2, net2) = (c.p.clone(), net.clone());
        let raced = glib::spawn_future_local(async move {
            p2.yt_lists.page(&net2, yt_lists::Feed::History, None).await
        });
        sleep(5).await;
        c.p.yt_lists.clear();
        let raced = raced.await.ok().map(|r| match r {
            Ok(_) => "DELIVERED".to_string(),
            Err(e) => format!("{e:?}"),
        });
        log_line(json!({"event": "yt-list-race-clear", "result": raced}));

        // The menu, as the viewer uses it: a page, then "Daha fazla göster".
        for key in ["history", "subs"] {
            let row = c.p.nav_row(key);
            c.p.ui.nav.select_row(row.as_ref());
            c.p.nav_go(key);
            let _ = wait_grid(&c.p, 20).await;
            let first = c.p.search_hits.borrow().len();
            let more = c.p.yt_more.borrow().is_some();
            if more {
                c.p.yt_more();
                for _ in 0..200 {
                    if c.p.yt_more.borrow().is_some()
                        || !c.p.ui.search_status.label().ends_with('…')
                    {
                        break;
                    }
                    sleep(100).await;
                }
            }
            log_line(
                json!({"event": "yt-ui-page", "list": key, "first": first, "more": more,
                "after_more": c.p.search_hits.borrow().len(), "cards": grid_count(&c.p)}),
            );
        }

        // The page changes while a list is out: its answer does not draw.
        let row = c.p.nav_row("history");
        c.p.ui.nav.select_row(row.as_ref());
        c.p.nav_go("history");
        sleep(5).await;
        c.p.nav_go("follows");
        let local = c.p.search_hits.borrow().len();
        sleep(6000).await;
        log_line(
            json!({"event": "yt-ui-page-change", "mode": c.p.nav_mode.borrow().clone(),
            "cards_at_switch": local, "cards_after": c.p.search_hits.borrow().len()}),
        );

        // "Daha fazla göster" pressed twice: one request.
        c.p.nav_go("history");
        let _ = wait_grid(&c.p, 20).await;
        let appends = || {
            std::fs::read_to_string(c.dir.join("autotest.jsonl"))
                .map(|t| t.lines().filter(|l| l.contains("\"append\":true")).count())
                .unwrap_or(0)
        };
        let (before, first) = (appends(), c.p.search_hits.borrow().len());
        c.p.yt_more();
        c.p.yt_more();
        sleep(6000).await;
        log_line(
            json!({"event": "yt-ui-double-more", "requests": appends() - before,
            "first": first, "after": c.p.search_hits.borrow().len()}),
        );

        // Another account since the continuation was given: not asked for.
        let had = c.p.yt_cursor.borrow().is_some();
        c.p.yt_lists.clear();
        let before = appends();
        c.p.yt_more();
        sleep(3000).await;
        log_line(json!({"event": "yt-ui-stale-cursor", "had_cursor": had,
            "cursor_now": c.p.yt_cursor.borrow().is_some(), "requests": appends() - before}));
    }

    /// A Data API answer, or a token refresh, still out when the binding to
    /// the YouTube session's channel goes: dropped. Synthetic account and
    /// server (YUTUBE_TEST_GOOGLE_BASE); nothing is written anywhere.
    #[cfg(feature = "test-transport")]
    async fn acct_rebind_race_flow(c: &Rc<Ctx>) {
        let p = &c.p;
        for _ in 0..100 {
            if p.yt_signed.get().is_some() {
                break;
            }
            sleep(100).await;
        }
        let gen = p.acct.borrow().gen;
        p.acct_connected(
            gen,
            account::Token {
                access: "synthetic".into(),
                expires_in_s: 3600,
                refresh: Some("synthetic".into()),
                write: false,
            },
        );
        let bind = |on: bool| {
            p.yt_signed.set(Some(true));
            p.web_handle.replace(on.then(|| "@synthetic".to_string()));
            p.oauth_handle.replace(Some("@synthetic".into()));
            p.acct_rebind();
        };
        let snap = |what: &str| {
            let a = p.acct.borrow();
            log_line(json!({"event": "race", "case": what, "subs": a.subs.len(),
                "has_token": a.token.is_some(), "bound": p.oauth_bound.borrow().is_some()}));
        };
        // Control: bound all the while, the late answer is delivered.
        bind(true);
        sleep(4500).await;
        snap("bound-delivered");
        // The binding goes while the (3 s late) answer is out.
        bind(false);
        bind(true);
        sleep(500).await;
        bind(false);
        sleep(4500).await;
        snap("unbound-late-answer");
        // A token refresh out, with a request waiting on it, when it goes.
        bind(true);
        sleep(4500).await;
        p.acct.borrow_mut().token = None;
        p.acct_load_subs(false);
        sleep(500).await;
        bind(false);
        sleep(4500).await;
        snap("unbound-late-refresh");
        // Signed out of YouTube: no fallback to the Google account.
        p.yt_signed.set(Some(false));
        p.web_handle.replace(None);
        p.acct_rebind();
        p.nav_go("subs");
        log_line(
            json!({"event": "race", "case": "signed-out-nav", "personal_ok": p.oauth_personal_ok(),
            "page": p.ui.content_stack.visible_child_name().map(|s| s.to_string())}),
        );
    }

    /// Signed in, then a request cut off by a sign-out, then signed out.
    /// Signs the store out: runs only on a copy in RAM, never on the
    /// product's store, and only in the test binary.
    #[cfg(feature = "test-transport")]
    async fn yt_lists_signout_flow(c: &Rc<Ctx>) {
        let dir = std::env::var_os("YUTUBE_STATE_DIR").and_then(|d| std::fs::canonicalize(d).ok());
        let isolated = dir
            .as_ref()
            .is_some_and(|d| d.starts_with("/run/") || d.starts_with("/tmp/"));
        if !isolated {
            log_line(
                json!({"event": "yt-lists-signout-refused", "why": "state dir is not a copy in /run or /tmp"}),
            );
            return;
        }
        for _ in 0..100 {
            if c.p.yt_signed.get().is_some() {
                break;
            }
            sleep(100).await;
        }
        let net = c.p.yt_web_session();
        let r = c.p.yt_lists.page(&net, yt_lists::Feed::History, None).await;
        yt_list_log(yt_lists::Feed::History, &r, None);
        // The account's page on screen.
        let row = c.p.nav_row("history");
        c.p.ui.nav.select_row(row.as_ref());
        c.p.nav_go("history");
        let _ = wait_grid(&c.p, 20).await;
        let before = c.p.search_hits.borrow().len();
        let (p2, net2) = (c.p.clone(), net.clone());
        let inflight = glib::spawn_future_local(async move {
            p2.yt_lists.page(&net2, yt_lists::Feed::Home, None).await
        });
        sleep(5).await;
        c.p.yt_web_signout("autotest");
        // Cleared the moment sign-out begins, not when the cookies are gone.
        log_line(json!({"event": "yt-signout-ui", "cards_before": before,
            "cards_now": c.p.search_hits.borrow().len(), "grid": grid_count(&c.p),
            "more": c.p.yt_more.borrow().is_some(), "cursor": c.p.yt_cursor.borrow().is_some()}));
        // Asked for while the cookies go: refused.
        let during = c.p.yt_lists.page(&net, yt_lists::Feed::History, None).await;
        log_line(json!({"event": "yt-list-during-signout",
            "result": match &during { Ok(_) => "DELIVERED".to_string(), Err(e) => format!("{e:?}") }}));
        if let Ok(r) = inflight.await {
            log_line(
                json!({"event": "yt-list-inflight-at-signout", "result": match &r { Ok(_) => "DELIVERED".to_string(), Err(e) => format!("{e:?}") }}),
            );
        }
        for _ in 0..100 {
            if c.p.yt_signed.get() == Some(false) {
                break;
            }
            sleep(100).await;
        }
        for feed in [yt_lists::Feed::Home, yt_lists::Feed::History] {
            let r = c.p.yt_lists.page(&net, feed, None).await;
            yt_list_log(feed, &r, None);
        }
        log_line(
            json!({"event": "yt-signout-after", "signed": c.p.yt_signed.get(),
            "cards": c.p.search_hits.borrow().len(), "top_signin": c.p.ui.top_signin.is_visible()}),
        );
    }

    pub fn run(p: P, dir: PathBuf) {
        let scenario = std::env::var("YUTUBE_AUTOTEST_SCENARIO").unwrap_or_else(|_| "main".into());
        let c = Rc::new(Ctx {
            p,
            dir,
            next_id: Cell::new(0),
            offset: Cell::new(None),
        });
        glib::spawn_future_local(async move {
            sleep(1200).await;
            log_line(
                json!({"event": "autotest-start", "scenario": scenario, "window": [c.p.ui.window.width(), c.p.ui.window.height()]}),
            );
            match scenario.as_str() {
                "main" => main_flow(&c).await,
                "resume" => resume_flow(&c).await,
                "fallback" => fallback_flow(&c).await,
                "youtube" => youtube_flow(&c).await,
                "dialog" => dialog_flow(&c).await,
                "extdnd" => extdnd_flow(&c).await,
                "probe" => probe_flow(&c).await,
                "embed" => embed_flow(&c).await,
                "embed-noref" => embed_noref_flow(&c).await,
                "privacy" => privacy_flow(&c).await,
                "navprobe" => navprobe_flow(&c).await,
                "queue" => queue_flow(&c).await,
                "search" => search_flow(&c).await,
                "search-nokey" => search_nokey_flow(&c).await,
                "account" => account_flow(&c).await,
                "account-unconfigured" => account_unconfigured_flow(&c).await,
                "prod-isolation" => prod_isolation_flow(&c).await,
                "account-short" => account_short_flow(&c).await,
                "account-live" => account_live_flow(&c).await,
                "account-restore" => account_restore_flow(&c).await,
                "account-write" => account_write_flow(&c).await,
                "live-shorts" => live_shorts_flow(&c).await,
                "browse" => browse_flow(&c).await,
                "signin-probe" => signin_probe_flow(&c).await,
                "ui-shots" => ui_shots_flow(&c).await,
                "signin-return" => signin_return_flow(&c).await,
                "webkit-local" => webkit_local_flow(&c).await,
                "follows" => follows_flow(&c).await,
                "follows-reopen" => follows_reopen_flow(&c).await,
                "mini-auto" => mini_auto_flow(&c).await,
                "tv-fit" => tv_fit_flow(&c).await,
                "yt-lists" => yt_lists_flow(&c).await,
                // Signs the store out, and binds a synthetic Google account:
                // compiled into the test binary only.
                #[cfg(feature = "test-transport")]
                "yt-lists-signout" => yt_lists_signout_flow(&c).await,
                #[cfg(feature = "test-transport")]
                "acct-rebind-race" => acct_rebind_race_flow(&c).await,
                _ => {}
            }
            c.step("kapat", json!({}));
            c.p.ui.window.close();
        });
    }

    async fn main_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        c.step(
            "başlangıç",
            json!({"visible": c.visible(), "recents": p.recents.borrow().len(),
            "samples": p.ui.sample_buttons.iter().map(|(f, _)| f.clone()).collect::<Vec<_>>()}),
        );
        c.shot("01-start.png");

        // 1) Gerçek tık: Örnek VP9
        if let Some(b) =
            p.ui.sample_buttons
                .iter()
                .find(|(f, _)| f.contains("vp9"))
                .map(|(_, b)| b.clone())
        {
            c.click(&b, "sample-vp9").await;
        }
        let ok = c.wait_playing(10).await;
        c.step(
            "örnek-vp9-tık",
            json!({"playing": ok, "file": p.s.borrow().path}),
        );
        sleep(1500).await;
        c.shot("02-vp9-playing.png");

        // 2) Boşluk: duraklat / devam (odak video alanında)
        c.key("SPACE").await;
        let paused = c.wait_state(gst::State::Paused, 3).await;
        let a = p.position();
        sleep(700).await;
        c.step(
            "space-duraklat",
            json!({"paused": paused, "frozen": a == p.position(), "pos": a}),
        );
        c.key("SPACE").await;
        c.step(
            "space-devam",
            json!({"playing": c.wait_state(gst::State::Playing, 3).await}),
        );

        // 3) Zaman çubuğu: gerçek fare sürüklemesi, %70'te 1,2 sn tut
        sleep(500).await;
        c.drag_scale(0.70, 1200, "timeline").await;
        sleep(1200).await;
        c.step(
            "zaman-çubuğu-sürükle",
            json!({"state": c.state(), "pos": p.position()}),
        );

        // 4) Yön tuşları
        c.click(&p.ui.picture, "focus-video").await;
        c.drag_scale(0.30, 200, "timeline-mid").await;
        sleep(1000).await;
        c.click(&p.ui.picture, "focus-video").await;
        let before = p.position();
        c.key("LEFT").await;
        sleep(1200).await;
        let mid = p.position();
        c.key("RIGHT").await;
        sleep(1200).await;
        c.step(
            "yön-tuşları",
            json!({"before": before, "after_left": mid, "after_right": p.position()}),
        );

        // 5) Ses: gerçek tık sessiz düğmesi (iki kez); sonra odağı videoya geri ver
        c.click(&p.ui.mute, "mute").await;
        sleep(300).await;
        let m1 = p
            .pipeline()
            .and_then(|x| x.by_name("vol"))
            .map(|v| v.property::<bool>("mute"));
        c.click(&p.ui.mute, "mute").await;
        sleep(300).await;
        let m2 = p
            .pipeline()
            .and_then(|x| x.by_name("vol"))
            .map(|v| v.property::<bool>("mute"));
        c.step("sessiz-tık", json!({"after_first": m1, "after_second": m2}));
        // Odak düğmedeyken Boşluk düğmeyi etkinleştirir (odağa saygı): oynatma durumu değişmemeli,
        // sessiz düğmesi yeniden açılmalı.
        let st0 = c.state();
        c.key("SPACE").await;
        sleep(500).await;
        c.step("odak-düğmede-space", json!({"state_before": st0, "state_after": c.state(), "mute_now": p.ui.mute.is_active()}));
        c.click(&p.ui.mute, "mute-geri").await;
        c.click(&p.ui.picture, "focus-video").await;

        // 6) F11 tam ekrana girer, Esc çıkar (gerçek tuşlar)
        // Ortadan oynarken başla (önceki adımlar videoyu sona yaklaştırmış olabilir)
        c.drag_scale(0.15, 200, "timeline-before-fullscreen").await;
        sleep(800).await;
        if c.state().as_deref() != Some("Playing") {
            c.click(&p.ui.play, "play-button").await;
            c.wait_state(gst::State::Playing, 3).await;
        }
        c.click(&p.ui.picture, "focus-video").await;
        c.key("F11").await;
        sleep(1500).await;
        let after_f11 = p.ui.window.is_fullscreen();
        // Tam ekranda kısayollar (gerçek tuşlar)
        c.key("SPACE").await;
        let fs_paused = c.wait_state(gst::State::Paused, 3).await;
        c.key("SPACE").await;
        let fs_playing = c.wait_state(gst::State::Playing, 3).await;
        let fs_before = p.position();
        c.key("RIGHT").await;
        sleep(1200).await;
        c.step(
            "tam-ekran-kısayollar",
            json!({"fullscreen": p.ui.window.is_fullscreen(), "space_paused": fs_paused,
            "space_playing": fs_playing, "before_right": fs_before, "after_right": p.position()}),
        );
        c.shot("03-vp9-fullscreen.png");
        c.key("ESC").await;
        sleep(1500).await;
        c.step("f11-esc", json!({"after_f11_fullscreen": after_f11, "after_esc_fullscreen": p.ui.window.is_fullscreen()}));

        // 7) EOS: zaman çubuğunu sona yakın sürükle
        c.setup_window().await;
        if c.state().as_deref() != Some("Playing") {
            c.click(&p.ui.play, "play-button").await;
            c.wait_state(gst::State::Playing, 3).await;
        }
        c.drag_scale(0.93, 300, "timeline-end").await;
        let mut eos = false;
        for _ in 0..80 {
            sleep(100).await;
            if p.s.borrow().eos {
                eos = true;
                break;
            }
        }
        c.step(
            "eos",
            json!({"eos": eos, "status": p.ui.status.label().to_string()}),
        );

        // 8) Başlangıca dön (gerçek tık), son oynatılanlar
        sleep(500).await;
        c.click(&p.ui.home, "home").await;
        sleep(800).await;
        c.step("başlangıç-dönüş", json!({"visible": c.visible(),
            "recents": p.recents.borrow().iter().map(|r| json!({"path": r.path, "pos": r.position_ns})).collect::<Vec<_>>()}));

        // 9) Sürükle-bırak: test kaynağından başlangıç başlığına gerçek sürükleme
        if let Some(src) = p.ui.drag_source_widget.clone() {
            let s = p.point_of(&src, 0.5, 0.5).and_then(|x| c.global(x));
            let t = p.point_of(&p.ui.stack, 0.5, 0.2).and_then(|x| c.global(x));
            if let (Some(s), Some(t)) = (s, t) {
                c.input(json!({"action": "dnd", "x0": s.0, "y0": s.1, "x1": t.0, "y1": t.1, "what": "drag-source-to-window"}))
                    .await;
            }
        }
        let ok = c.wait_playing(10).await;
        c.step(
            "sürükle-bırak",
            json!({"playing": ok, "file": p.s.borrow().path}),
        );
        sleep(1500).await;
        c.shot("04-av1-dropped.png");

        // 10) AV1'i ~4,5 sn'de duraklat (gerçek Boşluk); kapanışta konum yazılır
        for _ in 0..60 {
            if p.position().unwrap_or(0) >= 4_500_000_000 {
                break;
            }
            sleep(100).await;
        }
        c.click(&p.ui.picture, "focus-video").await;
        c.key("SPACE").await;
        c.wait_state(gst::State::Paused, 3).await;
        c.step("av1-duraklat", json!({"pos": p.position()}));

        // 11) İkinci dosyaya geçiş ve geri (dosya değişiminde kayıt)
        if let Some(b) =
            p.ui.sample_buttons
                .iter()
                .find(|(f, _)| f.contains("vp9"))
                .map(|(_, b)| b.clone())
        {
            c.click(&p.ui.home, "home").await;
            sleep(600).await;
            c.click(&b, "sample-vp9-again").await;
            let ok = c.wait_playing(10).await;
            c.step("ikinci-dosya", json!({"playing": ok, "file": p.s.borrow().path,
                "av1_saved_ns": p.recents.borrow().iter().find(|r| r.path.to_string_lossy().contains("av1")).map(|r| r.position_ns)}));
        }

        // 12) Geçersiz dosya
        let bad = c.dir.join("gecersiz.webm");
        let _ = std::fs::write(&bad, b"bu bir video degil\n");
        p.open(bad, "autotest-invalid");
        sleep(2500).await;
        c.step(
            "geçersiz-dosya",
            json!({"visible": c.visible(), "message": p.ui.empty_status.label().to_string(),
            "pipeline": p.pipeline().is_some(), "recents": p.recents.borrow().len()}),
        );
        c.shot("05-invalid.png");
        // Hata sonrası dosya açma eylemi erişilebilir: örnek düğmesine gerçek tık
        if let Some(b) =
            p.ui.sample_buttons
                .iter()
                .find(|(f, _)| f.contains("vp9"))
                .map(|(_, b)| b.clone())
        {
            c.click(&b, "sample-after-error").await;
            let ok = c.wait_playing(10).await;
            c.step("hata-sonrası-aç", json!({"playing": ok}));
        }
    }

    async fn resume_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        let items: Vec<Value> = p
            .recents
            .borrow()
            .iter()
            .map(|r| json!({"path": r.path, "pos": r.position_ns, "exists": r.path.is_file()}))
            .collect();
        c.step("yeniden-açılış", json!({"recents": items}));
        c.shot("06-recents.png");
        // Artık olmayan girdi: satırına gerçek tık
        if let Some((path, row)) = p
            .recent_rows()
            .into_iter()
            .find(|(path, _)| !path.is_file())
        {
            if let Some(pt) = p.point_of(&row, 0.5, 0.5).and_then(|x| c.global(x)) {
                c.input(
                    json!({"action": "move", "x": pt.0, "y": pt.1, "what": "missing-row-hover"}),
                )
                .await;
                sleep(400).await;
                c.shot("06b-missing-hover.png");
            }
            c.click(&row, "missing-row").await;
            sleep(800).await;
            c.step("olmayan-dosya", json!({"path": path, "message": p.ui.empty_status.label().to_string(), "visible": c.visible(),
                "still_listed": p.recents.borrow().iter().any(|r| r.path == path)}));
        }
        // Devam: AV1 satırına gerçek tık
        let saved = p
            .recents
            .borrow()
            .iter()
            .find(|r| r.path.to_string_lossy().contains("av1"))
            .map(|r| r.position_ns);
        if let Some((_, row)) = p
            .recent_rows()
            .into_iter()
            .find(|(path, _)| path.to_string_lossy().contains("av1"))
        {
            c.click(&row, "recent-av1").await;
        }
        let ok = c.wait_playing(10).await;
        sleep(200).await;
        c.step("kaldığı-yerden", json!({"playing": ok, "saved_ns": saved, "position_ns": p.position(),
            "resume_bar": p.ui.resume_bar.is_visible(), "resume_label": p.ui.resume_label.label().to_string()}));
        c.shot("07-resumed.png");
        // Baştan oynat: gerçek tık
        c.click(&p.ui.restart_btn, "restart").await;
        sleep(1200).await;
        c.step("baştan-oynat", json!({"position_ns": p.position(), "state": c.state(), "resume_bar": p.ui.resume_bar.is_visible()}));
        // Başlangıç + Temizle: gerçek tık
        c.click(&p.ui.home, "home").await;
        sleep(800).await;
        c.click(&p.ui.clear_btn, "clear-recents").await;
        sleep(600).await;
        let on_disk = state_file().and_then(|f| std::fs::read_to_string(f).ok());
        c.step("temizle", json!({"recents_in_memory": p.recents.borrow().len(), "list_visible": p.ui.recent_box.is_visible(), "on_disk": on_disk}));
        c.shot("08-cleared.png");
    }

    /// Kurulum: kullanıcının başka bir yerden kopyalaması yerine (girdi testi değil). Pano URL
    /// içerince masaüstü bir açılır pencereyle odağı alabiliyor (0.2 ölçümü): etkinlik ölçülür,
    /// kaybolduysa gerçek Esc ile kapatılır ve sonuç kaydedilir.
    async fn set_clipboard(c: &Ctx, text: &str) {
        let p = &c.p;
        c.input(json!({"action": "probe-active", "what": "pano-öncesi"}))
            .await;
        gtk::prelude::WidgetExt::display(&p.ui.window)
            .clipboard()
            .set_text(text);
        sleep(700).await;
        let active_after_set = p.ui.window.is_active();
        if !active_after_set {
            c.input(json!({"action": "probe-active", "what": "pano-sonrası"}))
                .await;
        }
        let mut active_after_esc = None;
        if !active_after_set {
            c.key("ESC").await;
            sleep(600).await;
            active_after_esc = Some(p.ui.window.is_active());
        }
        log_line(
            json!({"event": "test-clipboard-set", "chars": text.chars().count(),
            "window_active_after_set": active_after_set, "window_active_after_esc": active_after_esc}),
        );
    }

    fn launches(c: &Ctx) -> usize {
        std::fs::read_to_string(c.dir.join("autotest.jsonl"))
            .map(|t| {
                t.lines()
                    .filter(|l| {
                        l.contains("\"event\":\"yt-launch-result\"")
                            || l.contains("\"event\":\"yt-launch-dryrun\"")
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    async fn youtube_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        let recent_before = state_file().and_then(|f| std::fs::read_to_string(f).ok());
        c.click(&p.ui.yt_toggle, "yt-toggle").await;
        sleep(600).await;
        c.step("yt-panel", json!({"revealed": p.ui.yt_reveal.reveals_child(), "focus_in_entry": p.ui.yt_entry.has_focus()}));
        let invalid = [
            (
                "benzer-alan-adı",
                "https://youtube.com.evil.example/watch?v=jNQXAC9IVRw",
            ),
            (
                "kullanıcı-bilgisi",
                "https://www.youtube.com@evil.example/watch?v=jNQXAC9IVRw",
            ),
            ("hatalı-kimlik", "https://youtu.be/jNQXAC9IVR"),
            ("http", "http://www.youtube.com/watch?v=jNQXAC9IVRw"),
        ];
        for (name, url) in invalid {
            set_clipboard(c, url).await;
            c.click(&p.ui.yt_paste, "yt-paste").await;
            sleep(500).await;
            let n0 = launches(c);
            c.click(&p.ui.yt_open, "yt-open-insensitive").await;
            c.click(&p.ui.yt_entry, "yt-entry").await;
            c.key("ENTER").await;
            sleep(600).await;
            c.step("yt-geçersiz", json!({"case": name, "entry": p.ui.yt_entry.text().to_string(),
                "status": p.ui.yt_status.label().to_string(), "open_sensitive": p.ui.yt_open.is_sensitive(),
                "launched": launches(c) - n0, "window_visible": p.ui.window.is_visible()}));
        }
        c.shot("01-youtube-gecersiz.png");
        // Metin alanına saygı: odak alandayken Boşluk alana yazılır
        c.click(&p.ui.yt_entry, "yt-entry").await;
        c.key("END").await;
        c.key("SPACE").await;
        sleep(300).await;
        c.step(
            "yt-alanda-space",
            json!({"entry_ends_with_space": p.ui.yt_entry.text().ends_with(' '),
            "status": p.ui.yt_status.label().to_string()}),
        );
        // Geçerli: Shorts + zaman damgası
        set_clipboard(
            c,
            "https://youtube.com/shorts/jNQXAC9IVRw?t=1m5s&feature=share",
        )
        .await;
        c.click(&p.ui.yt_paste, "yt-paste").await;
        sleep(500).await;
        c.step("yt-geçerli", json!({"status": p.ui.yt_status.label().to_string(), "open_sensitive": p.ui.yt_open.is_sensitive()}));
        c.shot("02-youtube-gecerli.png");
        let n0 = launches(c);
        c.click(&p.ui.yt_open, "yt-open").await;
        for _ in 0..100 {
            if launches(c) > n0 {
                break;
            }
            sleep(100).await;
        }
        sleep(500).await;
        let recent_after = state_file().and_then(|f| std::fs::read_to_string(f).ok());
        c.step("yt-açıldı", json!({"launch_results": launches(c) - n0, "status": p.ui.yt_status.label().to_string(),
            "recent_unchanged": recent_before == recent_after, "window_visible": p.ui.window.is_visible()}));
        // Tarayıcı öne gelmiş olabilir: pencereyi kendimize döndürmeden kapanışa geç.
    }

    async fn dialog_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        // 1) Klavye düzeni kalibrasyonu: aynı fiziksel tuşları kendi metin alanımıza yaz, sonucu oku.
        let candidates: [(&str, Vec<&str>); 2] = [
            (
                "tr-q",
                vec![
                    "A", "V", "1", "EQUAL", "O", "P", "U", "S", "SLASH", "W", "E", "B", "M",
                ],
            ),
            (
                "us",
                vec![
                    "A", "V", "1", "MINUS", "O", "P", "U", "S", "DOT", "W", "E", "B", "M",
                ],
            ),
        ];
        if !p.ui.yt_reveal.reveals_child() {
            c.click(&p.ui.yt_toggle, "yt-toggle").await;
            sleep(600).await;
        }
        let mut chosen: Option<Vec<&str>> = None;
        for (name, keys) in candidates.iter() {
            c.click(&p.ui.yt_entry, "yt-entry").await;
            c.key("CTRL+A").await;
            c.key("BACKSPACE").await;
            c.input(json!({"action": "type", "keys": keys})).await;
            sleep(300).await;
            let got = p.ui.yt_entry.text().to_string();
            c.step("klavye-eşleme", json!({"layout_guess": name, "typed": got}));
            if got == "av1-opus.webm" {
                chosen = Some(keys.clone());
                break;
            }
        }
        c.click(&p.ui.yt_entry, "yt-entry").await;
        c.key("CTRL+A").await;
        c.key("BACKSPACE").await;
        let Some(keys) = chosen else { return };
        // 2) Standart Dosya aç penceresi (KDE portal): örnek klasöründe açılır; adı yaz, Enter.
        let open_btn = {
            let mut found = None;
            let mut stack = vec![p.ui.stack.clone().upcast::<gtk::Widget>()];
            while let Some(w) = stack.pop() {
                if let Ok(b) = w.clone().downcast::<gtk::Button>() {
                    if b.label().map(|l| l == "Dosya aç…").unwrap_or(false) {
                        found = Some(b);
                    }
                }
                let mut ch = w.first_child();
                while let Some(x) = ch {
                    stack.push(x.clone());
                    ch = x.next_sibling();
                }
            }
            found
        };
        if let Some(b) = open_btn {
            c.click(&b, "dosya-aç").await;
        }
        sleep(3000).await;
        c.input(json!({"action": "probe-active", "what": "dosya-penceresi-açık"}))
            .await;
        c.input(json!({"action": "type", "keys": keys})).await;
        sleep(800).await;
        c.key("ENTER").await;
        sleep(1500).await;
        if !p.ui.window.is_active() && p.s.borrow().path.as_os_str().is_empty() {
            c.input(json!({"action": "probe-active", "what": "ilk-enter-sonrası"}))
                .await;
            c.key("ENTER").await;
        }
        let ok = c.wait_playing(15).await;
        c.step(
            "dosya-penceresinden-açıldı",
            json!({"playing": ok, "file": p.s.borrow().path}),
        );
        if !ok && !p.ui.window.is_active() {
            c.key("ESC").await;
            sleep(800).await;
        }
        sleep(800).await;
        c.shot("14-dosya-penceresi-sonrasi.png");
    }

    async fn extdnd_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        let pts: Vec<(f64, f64)> = [
            (0.15, 0.2),
            (0.85, 0.2),
            (0.15, 0.85),
            (0.85, 0.85),
            (0.5, 0.15),
        ]
        .iter()
        .filter_map(|(fx, fy)| p.point_of(&p.ui.stack, *fx, *fy).and_then(|x| c.global(x)))
        .collect();
        c.input(json!({"action": "external-dnd", "targets": pts, "what": "dış-gtk-süreci"}))
            .await;
        let ok = c.wait_playing(10).await;
        c.step(
            "dış-sürükle-bırak",
            json!({"playing": ok, "file": p.s.borrow().path}),
        );
        sleep(800).await;
        c.shot("04-dis-surukle-birak.png");
    }

    async fn probe_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        let mut reach = vec![];
        for (gx, gy) in [
            (2136.0, 71.0),
            (2180.0, 30.0),
            (2100.0, 120.0),
            (1900.0, 71.0),
            (2136.0, 300.0),
            (300.0, 71.0),
        ] {
            p.last_pointer.set(None);
            c.input(json!({"action": "move", "x": gx, "y": gy, "what": "probe"}))
                .await;
            sleep(200).await;
            reach.push(json!({"x": gx, "y": gy, "window_saw": p.last_pointer.get()}));
        }
        c.step("sağ-üst-hareket", json!({"points": reach}));
        // Sağ üstteki gerçek düğme: tam ekran
        let fs_btn = {
            let mut found = None;
            let mut stack = vec![p.ui.window.titlebar().unwrap().upcast::<gtk::Widget>()];
            while let Some(w) = stack.pop() {
                if let Ok(b) = w.clone().downcast::<gtk::Button>() {
                    if b.icon_name()
                        .map(|n| n == "view-fullscreen-symbolic")
                        .unwrap_or(false)
                    {
                        found = Some(b);
                    }
                }
                let mut ch = w.first_child();
                while let Some(x) = ch {
                    stack.push(x.clone());
                    ch = x.next_sibling();
                }
            }
            found
        };
        if let Some(b) = fs_btn {
            let at = p.point_of(&b, 0.5, 0.5).and_then(|x| c.global(x));
            c.click(&b, "sağ-üst-tam-ekran-düğmesi").await;
            sleep(1500).await;
            c.step(
                "sağ-üst-tık",
                json!({"at": at, "fullscreen": p.ui.window.is_fullscreen()}),
            );
            c.key("ESC").await;
            sleep(1200).await;
            c.step("esc", json!({"fullscreen": p.ui.window.is_fullscreen()}));
        }
    }

    fn webkit_procs() -> Vec<String> {
        std::fs::read_dir("/proc")
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .filter_map(|e| std::fs::read_link(e.path().join("exe")).ok())
                    .map(|p| p.display().to_string())
                    .filter(|p| p.contains("webkitgtk-6.0/WebKit"))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn web_snapshot(p: &P) -> Value {
        match p.web.borrow().as_ref() {
            Some(w) => {
                json!({"open": true, "ready": w.ready, "state": w.state, "t": w.t, "error": w.error, "video_id": w.video_id})
            }
            None => json!({"open": false}),
        }
    }

    async fn wait_web<F: Fn(&WebState) -> bool>(p: &P, secs: u64, f: F) -> bool {
        for _ in 0..secs * 10 {
            if p.web.borrow().as_ref().map(&f).unwrap_or(false) {
                return true;
            }
            sleep(100).await;
        }
        false
    }

    async fn yt_enter(c: &Ctx, url: &str) {
        let p = &c.p;
        if !p.ui.yt_reveal.reveals_child() {
            c.click(&p.ui.yt_toggle, "yt-toggle").await;
            sleep(600).await;
        }
        set_clipboard(c, url).await;
        c.click(&p.ui.yt_paste, "yt-paste").await;
        sleep(500).await;
    }

    async fn embed_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        let url = std::env::var("YUTUBE_AUTOTEST_EMBED_URL")
            .unwrap_or_else(|_| "https://www.youtube.com/watch?v=jNQXAC9IVRw".into());
        let recent_before = state_file().and_then(|f| std::fs::read_to_string(f).ok());
        yt_enter(c, &url).await;
        c.step("yt-hazır", json!({"status": p.ui.yt_status.label().to_string(), "watch_sensitive": p.ui.yt_watch.is_sensitive()}));
        c.click(&p.ui.yt_watch, "yt-watch").await;
        let ready = wait_web(p, 30, |w| w.ready || w.error.is_some()).await;
        sleep(3000).await;
        c.step("web-yüklendi", json!({"ready": ready, "web": web_snapshot(p), "status": p.ui.web_status.label().to_string(),
            "visible": c.visible(), "webkit_procs": webkit_procs().len()}));
        c.shot("10-web-hazir.png");
        // Kullanıcı Play eylemi: oynatıcının ortasındaki resmî ▶ düğmesine gerçek tık
        if !wait_web(p, 10, |w| w.state == 1).await {
            c.click(&p.ui.web_box, "web-play").await;
        }
        let playing = wait_web(p, 20, |w| w.state == 1).await;
        let t0 = p.web.borrow().as_ref().map(|w| w.t);
        sleep(6000).await;
        let t1 = p.web.borrow().as_ref().map(|w| w.t);
        c.step("web-oynatma", json!({"playing": playing, "t0": t0, "t1": t1,
            "advanced_s": t0.zip(t1).map(|(a, b)| b - a), "web": web_snapshot(p), "status": p.ui.web_status.label().to_string()}));
        c.shot("11-web-oynuyor.png");
        // Başlangıca dönüş: web medyası sonlanmalı
        c.click(&p.ui.home, "home").await;
        sleep(2000).await;
        c.step("web-kapandı", json!({"web": web_snapshot(p), "visible": c.visible(), "webkit_web_procs": webkit_procs().iter().filter(|x| x.contains("WebProcess")).count()}));
        // Yerel videoya dönüş
        if let Some(b) =
            p.ui.sample_buttons
                .iter()
                .find(|(f, _)| f.contains("vp9"))
                .map(|(_, b)| b.clone())
        {
            c.click(&b, "sample-vp9").await;
            let ok = c.wait_playing(10).await;
            sleep(1500).await;
            c.step("yerel-dönüş", json!({"playing": ok, "file": p.s.borrow().path, "pos": p.position(), "web": web_snapshot(p)}));
        }
        c.click(&p.ui.home, "home").await;
        sleep(800).await;
        // Olmayan/engelli video: hata + tarayıcı fallback'i
        let bad = std::env::var("YUTUBE_AUTOTEST_BLOCKED_URL")
            .unwrap_or_else(|_| "https://youtu.be/aaaaaaaaaaa".into());
        yt_enter(c, &bad).await;
        c.click(&p.ui.yt_watch, "yt-watch-blocked").await;
        let err = wait_web(p, 30, |w| w.error.is_some()).await;
        sleep(500).await;
        c.step("web-hata", json!({"error_shown": err, "web": web_snapshot(p), "status": p.ui.web_status.label().to_string(),
            "fallback_visible": p.ui.web_fallback.is_visible()}));
        c.shot("12-web-hata.png");
        let n0 = launches(c);
        c.click(&p.ui.web_fallback, "web-fallback").await;
        for _ in 0..100 {
            if launches(c) > n0 {
                break;
            }
            sleep(100).await;
        }
        sleep(800).await;
        c.step("tarayıcı-fallback", json!({"launch_results": launches(c) - n0, "status": p.ui.web_status.label().to_string()}));
        // Web sayfası açıkken başka süreçten yerel dosya bırak: web sonlanmalı, yerel oynamalı
        if !p.ui.window.is_active() {
            c.key("ESC").await;
            sleep(500).await;
        }
        c.setup_window().await;
        let pts: Vec<(f64, f64)> = [(0.15, 0.3), (0.85, 0.3), (0.15, 0.85), (0.85, 0.85)]
            .iter()
            .filter_map(|(fx, fy)| p.point_of(&p.ui.stack, *fx, *fy).and_then(|x| c.global(x)))
            .collect();
        c.input(
            json!({"action": "external-dnd", "targets": pts, "what": "web-açıkken-dış-sürükle"}),
        )
        .await;
        let ok = c.wait_playing(10).await;
        c.step("web-açıkken-yerel-dosya", json!({"playing": ok, "file": p.s.borrow().path, "web": web_snapshot(p), "visible": c.visible()}));
        let recent_after = state_file().and_then(|f| std::fs::read_to_string(f).ok());
        c.step("geçmiş", json!({"youtube_in_recent": recent_after.as_deref().map(|t| t.contains("youtube") || t.contains("youtu.be")),
            "changed_only_by_local": recent_before != recent_after}));
    }

    /// Bu süreç ve WebKit alt süreçlerinin açık INET soketleri (/proc/<pid>/fd → /proc/net/*).
    fn inet_sockets() -> Value {
        let mut inodes = std::collections::HashSet::new();
        for pid in std::iter::once("self".to_string()).chain(webkit_pids()) {
            if let Ok(d) = std::fs::read_dir(format!("/proc/{pid}/fd")) {
                for e in d.flatten() {
                    if let Ok(l) = std::fs::read_link(e.path()) {
                        let l = l.display().to_string();
                        if let Some(i) =
                            l.strip_prefix("socket:[").and_then(|x| x.strip_suffix(']'))
                        {
                            inodes.insert(i.to_string());
                        }
                    }
                }
            }
        }
        let mut found = vec![];
        for t in ["tcp", "tcp6", "udp", "udp6"] {
            if let Ok(txt) = std::fs::read_to_string(format!("/proc/net/{t}")) {
                for line in txt.lines().skip(1) {
                    let f: Vec<&str> = line.split_whitespace().collect();
                    if f.len() > 9 && inodes.contains(f[9]) {
                        found.push(format!("{t}:{}", f[2]));
                    }
                }
            }
        }
        json!({"count": found.len(), "remote": found})
    }

    fn webkit_pids() -> Vec<String> {
        std::fs::read_dir("/proc")
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .filter(|e| {
                        std::fs::read_link(e.path().join("exe"))
                            .map(|p| p.display().to_string().contains("webkitgtk-6.0/WebKit"))
                            .unwrap_or(false)
                    })
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Kullanıcı "YuTube'da izle" demeden önce: WebKit süreci yok, INET soketi yok.
    async fn privacy_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        sleep(1500).await;
        c.step("başlangıç", json!({"webkit_procs": webkit_procs().len(), "inet": inet_sockets(), "web": web_snapshot(p)}));
        if let Some(b) =
            p.ui.sample_buttons
                .iter()
                .find(|(f, _)| f.contains("vp9"))
                .map(|(_, b)| b.clone())
        {
            c.click(&b, "sample-vp9").await;
            let ok = c.wait_playing(10).await;
            sleep(3000).await;
            c.step("yerel-oynatma", json!({"playing": ok, "webkit_procs": webkit_procs().len(), "inet": inet_sockets()}));
        }
        c.click(&p.ui.home, "home").await;
        sleep(800).await;
        yt_enter(c, "https://www.youtube.com/watch?v=jNQXAC9IVRw").await;
        sleep(3000).await;
        c.step("url-yapıştırıldı", json!({"status": p.ui.yt_status.label().to_string(), "webkit_procs": webkit_procs().len(),
            "inet": inet_sockets(), "web": web_snapshot(p)}));
        c.click(&p.ui.yt_watch, "yt-watch").await;
        let ready = wait_web(p, 30, |w| w.ready || w.error.is_some()).await;
        c.step(
            "izle-sonrası",
            json!({"ready": ready, "webkit_procs": webkit_procs().len(), "inet": inet_sockets()}),
        );
        c.click(&p.ui.home, "home").await;
        sleep(2000).await;
        c.step("kapatıldı", json!({"web": web_snapshot(p), "webkit_procs": webkit_procs().len(), "inet": inet_sockets()}));
    }

    /// Sarıcı sayfadan jestsiz gezinme denemesi (YUTUBE_TEST_NAV_PROBE): engellenmeli, oynatıcı yerinde kalmalı.
    async fn navprobe_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        yt_enter(c, "https://www.youtube.com/watch?v=jNQXAC9IVRw").await;
        c.click(&p.ui.yt_watch, "yt-watch").await;
        let ready = wait_web(p, 30, |w| w.ready).await;
        sleep(7000).await;
        let blocked: Vec<Value> = std::fs::read_to_string(c.dir.join("autotest.jsonl"))
            .map(|t| {
                t.lines()
                    .filter(|l| l.contains("web-navigation-blocked"))
                    .filter_map(|l| serde_json::from_str(l).ok())
                    .collect()
            })
            .unwrap_or_default();
        let uri = p
            .web
            .borrow()
            .as_ref()
            .and_then(|w| w.view.uri())
            .map(|s| s.to_string());
        c.step("gezinme-denemesi", json!({"probe": std::env::var("YUTUBE_TEST_NAV_PROBE").ok(), "ready": ready, "blocked": blocked,
            "main_uri": uri, "web": web_snapshot(p), "status": p.ui.web_status.label().to_string(), "launches": launches(c)}));
        c.shot("20-gezinme-denemesi.png");
        // Deneme sonrası resmî oynatma sürüyor mu: gerçek Play tıkı ve ilerleyen zaman.
        if !wait_web(p, 10, |w| w.state == 1).await {
            c.click(&p.ui.web_box, "web-play-after-probe").await;
        }
        let playing = wait_web(p, 20, |w| w.state == 1).await;
        let t0 = p.web.borrow().as_ref().map(|w| w.t);
        sleep(5000).await;
        let t1 = p.web.borrow().as_ref().map(|w| w.t);
        c.step(
            "deneme-sonrası-oynatma",
            json!({"playing": playing, "t0": t0, "t1": t1, "web": web_snapshot(p)}),
        );
        c.click(&p.ui.home, "home").await;
        sleep(1500).await;
        c.step("kapatıldı", json!({"webkit_web_procs": webkit_procs().iter().filter(|x| x.contains("WebProcess")).count()}));
    }

    /// Sıra satırındaki düğme (idx. satır, etiket).
    fn queue_row_button(p: &P, idx: usize, label: &str) -> Option<gtk::Button> {
        let mut row = p.ui.queue_list.first_child();
        for _ in 0..idx {
            row = row.and_then(|r| r.next_sibling());
        }
        let mut stack = vec![row?];
        while let Some(w) = stack.pop() {
            if let Ok(b) = w.clone().downcast::<gtk::Button>() {
                if b.label().map(|l| l == label).unwrap_or(false) {
                    return Some(b);
                }
            }
            let mut ch = w.first_child();
            while let Some(x) = ch {
                stack.push(x.clone());
                ch = x.next_sibling();
            }
        }
        None
    }

    fn state_dir_mentions(ids: &[&str]) -> Value {
        let mut hits = vec![];
        if let Some(dir) = std::env::var_os("YUTUBE_STATE_DIR") {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let t = std::fs::read(e.path()).unwrap_or_default();
                let t = String::from_utf8_lossy(&t);
                for id in ids {
                    if t.contains(id) {
                        hits.push(format!("{}:{id}", e.file_name().to_string_lossy()));
                    }
                }
            }
        }
        json!(hits)
    }

    /// 0.5 kabulü: iki bağlantı sıraya → ilkini izle (Play, ilerleme) → EOS'ta kendiliğinden açılmaz
    /// → "Sıradaki" → ikinci video başlangıç konumuyla, Play, ilerleme → kapat → yerel VP9/AV1.
    async fn queue_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        let a = "https://www.youtube.com/watch?v=jNQXAC9IVRw";
        let b = std::env::var("YUTUBE_AUTOTEST_SECOND_URL")
            .unwrap_or_else(|_| "https://youtu.be/M7lc1UVf-VE?t=30".into());
        let ids = ["jNQXAC9IVRw", "M7lc1UVf-VE", "aaaaaaaaaaa"];
        // 1) Çoklu yapıştırma: iki geçerli + bir geçersiz; ekle
        yt_enter(
            c,
            &format!("{a}\n{b}\nhttps://youtube.com.evil.example/watch?v=jNQXAC9IVRw"),
        )
        .await;
        c.step("çoklu-doğrulama", json!({"status": p.ui.yt_status.label().to_string(), "add": p.ui.yt_queue_add.is_sensitive(),
            "watch": p.ui.yt_watch.is_sensitive()}));
        c.click(&p.ui.yt_queue_add, "queue-add").await;
        sleep(500).await;
        c.step(
            "sıraya-eklendi",
            json!({"status": p.ui.yt_status.label().to_string(), "queue": p.queue_ids(),
            "rows_visible": p.ui.queue_box.is_visible()}),
        );
        // 2) Üçüncü tek bağlantı ekle ve satırından çıkar
        yt_enter(c, "https://youtu.be/aaaaaaaaaaa").await;
        c.click(&p.ui.yt_queue_add, "queue-add-3").await;
        sleep(400).await;
        let n3 = p.queue.borrow().len();
        if let Some(rm) = queue_row_button(p, 2, "Çıkar") {
            c.click(&rm, "queue-remove-3").await;
            sleep(400).await;
        }
        sleep(1500).await;
        c.step(
            "eklendi-çıkarıldı",
            json!({"after_add": n3, "queue": p.queue_ids(), "webkit_procs": webkit_procs().len(),
            "inet": inet_sockets(), "state_dir_mentions": state_dir_mentions(&ids)}),
        );
        c.shot("30-sira.png");
        // 3) İlk öğe: satırdaki "İzle"
        if let Some(w) = queue_row_button(p, 0, "İzle") {
            c.click(&w, "queue-watch-1").await;
        }
        let ready = wait_web(p, 30, |w| w.ready || w.error.is_some()).await;
        sleep(2500).await;
        c.step("ilk-hazır", json!({"ready": ready, "web": web_snapshot(p), "queue": p.queue_ids(), "next_visible": p.ui.web_next.is_visible(),
            "next_label": p.ui.web_next.label().map(|s| s.to_string())}));
        if !wait_web(p, 10, |w| w.state == 1).await {
            c.click(&p.ui.web_box, "web-play-1").await;
        }
        let playing = wait_web(p, 20, |w| w.state == 1).await;
        let t0 = p.web.borrow().as_ref().map(|w| w.t);
        sleep(5000).await;
        let t1 = p.web.borrow().as_ref().map(|w| w.t);
        c.step(
            "ilk-oynatma",
            json!({"playing": playing, "t0": t0, "t1": t1, "web": web_snapshot(p)}),
        );
        c.shot("31-ilk-oynuyor.png");
        let ended = wait_web(p, 40, |w| w.state == 0).await;
        sleep(4000).await;
        c.step("ilk-bitti", json!({"ended": ended, "web": web_snapshot(p), "status": p.ui.web_status.label().to_string(),
            "queue": p.queue_ids(), "webkit_web_procs": webkit_procs().iter().filter(|x| x.contains("WebProcess")).count()}));
        c.shot("32-bitti-siradaki.png");
        // 4) Sıradaki (üst çubuk)
        c.click(&p.ui.web_next, "web-next").await;
        let ready2 = wait_web(p, 30, |w| {
            (w.ready || w.error.is_some()) && w.video_id != "jNQXAC9IVRw"
        })
        .await;
        sleep(3000).await;
        c.step("ikinci-hazır", json!({"ready": ready2, "web": web_snapshot(p), "queue": p.queue_ids(), "next_visible": p.ui.web_next.is_visible(),
            "webkit_web_procs": webkit_procs().iter().filter(|x| x.contains("WebProcess")).count()}));
        if !wait_web(p, 10, |w| w.state == 1).await {
            c.click(&p.ui.web_box, "web-play-2").await;
        }
        let playing2 = wait_web(p, 25, |w| w.state == 1).await;
        let u0 = p.web.borrow().as_ref().map(|w| w.t);
        sleep(6000).await;
        let u1 = p.web.borrow().as_ref().map(|w| w.t);
        c.step(
            "ikinci-oynatma",
            json!({"playing": playing2, "t0": u0, "t1": u1, "web": web_snapshot(p)}),
        );
        c.shot("33-ikinci-oynuyor.png");
        // 5) Kapat → yerel VP9 ve AV1
        c.click(&p.ui.home, "home").await;
        sleep(2000).await;
        c.step("web-kapandı", json!({"web": web_snapshot(p), "webkit_procs": webkit_procs().len(), "inet": inet_sockets()}));
        for want in ["vp9", "av1"] {
            if let Some(bt) =
                p.ui.sample_buttons
                    .iter()
                    .find(|(f, _)| f.contains(want))
                    .map(|(_, b)| b.clone())
            {
                c.click(&bt, "sample").await;
                let ok = c.wait_playing(10).await;
                sleep(1500).await;
                c.step("yerel-dönüş", json!({"want": want, "playing": ok, "file": p.s.borrow().path, "pos": p.position()}));
                c.click(&p.ui.home, "home").await;
                sleep(800).await;
            }
        }
        // 6) Sırayı temizle
        yt_enter(c, a).await;
        c.click(&p.ui.yt_queue_add, "queue-add-again").await;
        sleep(400).await;
        let before = p.queue.borrow().len();
        c.click(&p.ui.queue_clear, "queue-clear").await;
        sleep(400).await;
        let recent = state_file()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .unwrap_or_default();
        c.step("temizle-ve-disk", json!({"before_clear": before, "after_clear": p.queue.borrow().len(), "box_visible": p.ui.queue_box.is_visible(),
            "state_dir_mentions": state_dir_mentions(&ids), "recent_has_youtube": recent.contains("youtu")}));
    }

    fn fixture_requests() -> Vec<Value> {
        std::env::var("YUTUBE_TEST_SEARCH_LOG")
            .ok()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .map(|t| {
                t.lines()
                    .filter_map(|l| serde_json::from_str(l).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Gerçek girdiyle arama yaz: alana tık, panodan Ctrl+A/Ctrl+V (Enter ayrı).
    async fn search_type(c: &Ctx, q: &str) {
        let p = &c.p;
        set_clipboard(c, q).await;
        c.click(&p.ui.search_entry, "search-entry").await;
        sleep(200).await;
        c.key("CTRL+A").await;
        c.key("CTRL+V").await;
        sleep(300).await;
    }

    async fn search_wait(p: &P, secs: u64) -> String {
        for _ in 0..secs * 10 {
            let st = p.ui.search_status.label().to_string();
            if !st.starts_with("Aranıyor") && !st.is_empty() {
                return st;
            }
            sleep(100).await;
        }
        p.ui.search_status.label().to_string()
    }

    fn hit_titles(p: &P) -> Vec<String> {
        p.search_hits
            .borrow()
            .iter()
            .map(|h| format!("{} | {} | {}", h.video_id, h.title, h.channel))
            .collect()
    }

    async fn search_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        if !p.ui.yt_reveal.reveals_child() {
            c.click(&p.ui.yt_toggle, "yt-toggle").await;
            sleep(600).await;
        }
        c.step("başlangıç", json!({"status": p.ui.search_status.label().to_string(), "fixture_requests": fixture_requests().len(),
            "webkit_procs": webkit_procs().len(), "inet": inet_sockets()}));
        // 1) Yaz (gönderme yok): sorgu gitmemeli
        let q = "çiğ köfte & ünlü/?";
        search_type(c, q).await;
        sleep(1500).await;
        c.step("yazıldı-gönderilmedi", json!({"entry_matches": p.ui.search_entry.text() == q, "fixture_requests": fixture_requests().len(),
            "inet": inet_sockets()}));
        // 2) Enter ile ara
        c.key("ENTER").await;
        sleep(60).await;
        let loading = p.ui.search_status.label().to_string();
        let st = search_wait(p, 8).await;
        let req = fixture_requests();
        c.step("sonuçlar", json!({"loading_seen": loading, "status": st, "hits": hit_titles(p), "rows": p.search_rows.borrow().len(),
            "list_visible": p.ui.search_grid.is_visible(), "request": req.last(), "query_roundtrip_exact": req.last().map(|r| r["q"] == q)}));
        c.shot("40-arama-sonuclari.png");
        // 3) Sonuç 2 → Sıraya ekle: yeni istek ve WebKit yok
        let n_before = fixture_requests().len();
        let qb = p.search_rows.borrow().get(1).map(|r| r.1.clone());
        if let Some(b) = qb {
            c.click(&b, "result-2-queue").await;
        }
        sleep(1500).await;
        c.step("sıraya-ekle", json!({"queue": p.queue_ids(), "status": p.ui.search_status.label().to_string(),
            "fixture_requests_delta": fixture_requests().len() - n_before, "webkit_procs": webkit_procs().len(), "web": web_snapshot(p),
            "queue_row_title": p.ui.queue_list.first_child().and_then(|r| r.first_child()).and_then(|b| b.first_child())
                .and_then(|l| l.downcast::<gtk::Label>().ok()).map(|l| l.label().to_string())}));
        // 4) Sonuç 1 → İzle → resmî oynatıcı, gerçek Play
        let wb = p.search_rows.borrow().first().map(|r| r.0.clone());
        if let Some(b) = wb {
            c.click(&b, "result-1-watch").await;
        }
        let ready = wait_web(p, 30, |w| w.ready || w.error.is_some()).await;
        sleep(2500).await;
        c.step(
            "izle-hazır",
            json!({"ready": ready, "web": web_snapshot(p)}),
        );
        if !wait_web(p, 10, |w| w.state == 1).await {
            c.click(&p.ui.web_box, "web-play").await;
        }
        let playing = wait_web(p, 20, |w| w.state == 1).await;
        let t0 = p.web.borrow().as_ref().map(|w| w.t);
        sleep(5000).await;
        let t1 = p.web.borrow().as_ref().map(|w| w.t);
        c.step(
            "izle-oynatma",
            json!({"playing": playing, "t0": t0, "t1": t1, "web": web_snapshot(p)}),
        );
        c.shot("41-aramadan-oynuyor.png");
        c.click(&p.ui.home, "home").await;
        sleep(2000).await;
        c.step(
            "web-kapandı",
            json!({"web": web_snapshot(p), "webkit_procs": webkit_procs().len()}),
        );
        // 5) Yavaş eski yanıt yeni sonucu ezmemeli
        search_type(c, "yavaş").await;
        c.key("ENTER").await;
        sleep(300).await;
        let loading_slow = p.ui.search_status.label().to_string();
        c.shot("44-araniyor.png");
        search_type(c, "hızlı").await;
        c.key("ENTER").await;
        let st_fast = search_wait(p, 8).await;
        let fast_hits = hit_titles(p);
        sleep(4500).await;
        c.step("eski-yanıt", json!({"loading_during_slow": loading_slow, "status_after_fast": st_fast, "hits_after_fast": fast_hits, "hits_after_slow_window": hit_titles(p),
            "fixture_qs": fixture_requests().iter().map(|r| r["q"].clone()).collect::<Vec<_>>()}));
        // 6) Boş, hata, zaman aşımı
        for (qq, wait) in [("bos", 8u64), ("hata", 8), ("zamanasimi", 16)] {
            search_type(c, qq).await;
            c.key("ENTER").await;
            sleep(60).await;
            let st = search_wait(p, wait).await;
            c.step("durum", json!({"query": qq, "status": st, "rows": p.search_rows.borrow().len(), "error_class": p.ui.search_status.has_css_class("error")}));
            if qq == "hata" {
                c.shot("42-arama-hatasi.png");
            }
        }
        // 7) Tarayıcıda ara (ayrı kullanıcı eylemi; deneme kipi)
        search_type(c, "me at the zoo").await;
        let n0 = launches(c);
        c.click(&p.ui.search_web, "search-browser").await;
        sleep(800).await;
        c.step("tarayıcıda-ara", json!({"launches": launches(c) - n0}));
        let reqs = fixture_requests();
        c.step("istek-özeti", json!({"count": reqs.len(), "all_key_header": reqs.iter().all(|r| r["api_key_header_present"] == true),
            "any_key_in_url": reqs.iter().any(|r| r["key_in_url"] == true), "params": reqs.first().map(|r| r["params"].clone()),
            "paths": reqs.iter().map(|r| r["path"].as_str().unwrap_or("").to_string()).collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>()}));
    }

    async fn search_nokey_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        if !p.ui.yt_reveal.reveals_child() {
            c.click(&p.ui.yt_toggle, "yt-toggle").await;
            sleep(600).await;
        }
        c.step("anahtarsız-başlangıç", json!({"status": p.ui.search_status.label().to_string(), "key_env_set": std::env::var_os("YUTUBE_YOUTUBE_API_KEY").is_some()}));
        c.shot("43-anahtarsiz.png");
        search_type(c, "me at the zoo").await;
        c.key("ENTER").await;
        sleep(1500).await;
        c.step("anahtarsız-ara", json!({"status": p.ui.search_status.label().to_string(), "rows": p.search_rows.borrow().len(),
            "inet": inet_sockets(), "webkit_procs": webkit_procs().len()}));
        let n0 = launches(c);
        c.click(&p.ui.search_web, "search-browser").await;
        sleep(800).await;
        c.step("tarayıcıda-ara", json!({"launches": launches(c) - n0}));
    }

    fn mock_log() -> Vec<Value> {
        std::env::var("YUTUBE_TEST_GOOGLE_LOG")
            .ok()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .map(|t| {
                t.lines()
                    .filter_map(|l| serde_json::from_str(l).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn mock_count(ev: &str) -> usize {
        mock_log().iter().filter(|r| r["ev"] == ev).count()
    }

    fn set_mock_mode(m: &str) {
        if let Ok(f) = std::env::var("YUTUBE_TEST_GOOGLE_MODE_FILE") {
            let _ = std::fs::write(f, m);
        }
    }

    fn acct_snap(p: &P) -> Value {
        let a = p.acct.borrow();
        json!({"phase": format!("{:?}", a.phase), "has_token": a.token.is_some(), "subs": a.subs.iter().map(|s| s.title.clone()).collect::<Vec<_>>(),
            "more": a.next_page.is_some(), "listener_open": a.server.is_some(), "status": p.ui.acct_status.label().to_string(),
            "connect_sensitive": p.ui.acct_connect.is_sensitive(), "subs_sensitive": p.ui.acct_subs.is_sensitive()})
    }

    async fn wait_acct<F: Fn(&P) -> bool>(p: &P, secs: u64, f: F) -> bool {
        for _ in 0..secs * 10 {
            if f(p) {
                return true;
            }
            sleep(100).await;
        }
        false
    }

    fn idle(p: &P) -> bool {
        p.acct.borrow().phase == AcctPhase::Idle
    }

    fn connected_with_subs(p: &P) -> bool {
        let a = p.acct.borrow();
        a.phase == AcctPhase::Connected && p.ui.acct_status.label().starts_with("Aboneliklerim")
    }

    /// Bir kenar durumu: kip → Google ile bağlan → sonuç durumu (hata beklenir).
    async fn acct_case(c: &Ctx, mode: &str, secs: u64) -> Value {
        let p = &c.p;
        set_mock_mode(mode);
        let tok0 = mock_count("token");
        c.click(&p.ui.acct_connect, &format!("connect-{mode}"))
            .await;
        sleep(300).await;
        let ok = wait_acct(p, secs, |p| idle(p) || connected_with_subs(p)).await;
        sleep(300).await;
        json!({"mode": mode, "settled": ok, "acct": acct_snap(p), "token_requests_delta": mock_count("token") - tok0})
    }

    fn listener_port(c: &Ctx) -> Option<u64> {
        std::fs::read_to_string(c.dir.join("autotest.jsonl"))
            .ok()
            .and_then(|t| {
                t.lines()
                    .filter(|l| l.contains("acct-connect-start"))
                    .last()
                    .and_then(|l| serde_json::from_str::<Value>(l).ok())
                    .and_then(|v| v["listener_port"].as_u64())
            })
    }

    fn port_open(port: Option<u64>) -> Option<bool> {
        port.map(|pt| std::net::TcpStream::connect(("127.0.0.1", pt as u16)).is_ok())
    }

    /// Gerçek hesap: yalnız sayılar ve durum (abonelik adları/kimlikleri, token ve kod yazılmaz).
    fn acct_live_snap(p: &P) -> Value {
        let a = p.acct.borrow();
        json!({"phase": format!("{:?}", a.phase), "has_token": a.token.is_some(), "subs_count": a.subs.len(),
            "more": a.next_page.is_some(), "listener_open": a.server.is_some(),
            "status_prefix": p.ui.acct_status.label().chars().take(14).collect::<String>()})
    }

    fn vsnap(p: &P) -> Value {
        let v = p.vinfo.borrow();
        json!({"rating": v.rating, "subscribed": v.sub_id.as_ref().map(|s| s.is_some()),
            "busy": [v.busy_like, v.busy_sub, v.busy_comment],
            "lists": v.lists.iter().map(|r| json!({"title": r.title, "member": r.item.as_ref().map(|i| i.is_some()), "busy": r.busy})).collect::<Vec<_>>(),
            "like_label": p.ui.info_like.label().map(|s| s.to_string()), "sub_label": p.ui.info_sub.label().map(|s| s.to_string()),
            "title": p.ui.info_title.label().to_string(), "meta": p.ui.info_channel.label().to_string(),
            "status": p.ui.info_status.label().to_string(), "info_visible": p.ui.info_box.is_visible(),
            "pop": p.ui.info_save.popover().map(|x| x.is_visible())})
    }

    async fn wait_v<F: Fn(&VState) -> bool>(p: &P, secs: u64, f: F) -> bool {
        for _ in 0..secs * 10 {
            if f(&p.vinfo.borrow()) {
                return true;
            }
            sleep(100).await;
        }
        false
    }

    fn writes(c: &Ctx) -> Vec<Value> {
        let _ = c;
        mock_log()
            .into_iter()
            .filter(|r| r["ev"] == "write")
            .collect()
    }

    /// KONTROLLÜ (canlı hesap değil): izleme sayfasında Beğen/geri al, Abone ol/çık, Listeye kaydet/çıkar,
    /// yorum yaz ve sunucu hatasında görünümün gerçek durumla tutarlı kalması. Tıklar gerçek.
    async fn account_write_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        if !p.ui.yt_reveal.reveals_child() {
            c.click(&p.ui.yt_toggle, "yt-toggle").await;
            sleep(600).await;
        }
        set_mock_mode("ok");
        c.click(&p.ui.acct_connect, "connect").await;
        let ok = wait_acct(p, 15, connected_with_subs).await;
        c.step(
            "bağlandı",
            json!({"ok": ok, "write_scope": p.acct.borrow().write}),
        );
        if let Some(b) = list_row_button(&p.ui.subs_list, 0, "Videolar") {
            b.grab_focus();
            sleep(300).await;
            c.click(&b, "channel").await;
        }
        for _ in 0..80 {
            if !p.search_hits.borrow().is_empty() {
                break;
            }
            sleep(100).await;
        }
        let wb = p.search_rows.borrow().first().map(|r| r.0.clone());
        if let Some(b) = wb {
            b.grab_focus();
            sleep(300).await;
            c.click(&b, "watch").await;
        }
        let loaded = wait_v(p, 15, |v| v.rating.is_some() && v.sub_id.is_some()).await;
        sleep(500).await;
        c.step("bilgi", json!({"loaded": loaded, "v": vsnap(p)}));
        c.shot("90-izleme-hesap.png");
        // Beğen → geri al
        c.click(&p.ui.info_like, "like").await;
        let a = wait_v(p, 10, |v| {
            v.rating.as_deref() == Some("like") && !v.busy_like
        })
        .await;
        c.step("beğenildi", json!({"ok": a, "v": vsnap(p)}));
        c.click(&p.ui.info_like, "unlike").await;
        let a = wait_v(p, 10, |v| {
            v.rating.as_deref() == Some("none") && !v.busy_like
        })
        .await;
        c.step("beğeni-geri", json!({"ok": a, "v": vsnap(p)}));
        // Abone ol → çık
        c.click(&p.ui.info_sub, "subscribe").await;
        let a = wait_v(p, 10, |v| matches!(v.sub_id, Some(Some(_))) && !v.busy_sub).await;
        sleep(300).await;
        c.step("abone", json!({"ok": a, "v": vsnap(p)}));
        c.click(&p.ui.info_sub, "unsubscribe").await;
        let a = wait_v(p, 10, |v| v.sub_id == Some(None) && !v.busy_sub).await;
        c.step("abonelik-çık", json!({"ok": a, "v": vsnap(p)}));
        // Listeye kaydet → çıkar
        c.click(&p.ui.info_save, "save").await;
        let a = wait_v(p, 10, |v| {
            v.lists_loaded
                && !v.lists.is_empty()
                && v.lists.iter().all(|r| r.item.is_some() && !r.busy)
        })
        .await;
        sleep(400).await;
        c.step("listeler", json!({"ok": a, "v": vsnap(p)}));
        for (want, what) in [(true, "list-add"), (false, "list-remove")] {
            if let Some(cb) =
                p.ui.save_box
                    .first_child()
                    .and_then(|w| w.downcast::<gtk::CheckButton>().ok())
            {
                if !c.click(&cb, what).await {
                    cb.set_active(want);
                }
            }
            let a = wait_v(p, 10, |v| {
                v.lists
                    .first()
                    .map(|r| matches!(r.item, Some(Some(_))) == want && !r.busy)
                    .unwrap_or(false)
            })
            .await;
            sleep(300).await;
            c.step(what, json!({"ok": a, "v": vsnap(p)}));
        }
        c.key("ESC").await;
        sleep(400).await;
        // Yorum yaz
        type_into(
            c,
            &p.ui.comment_entry,
            "Kontrollü test yorumu — YuTube",
            "comment-entry",
        )
        .await;
        c.click(&p.ui.comment_send, "comment-send").await;
        let a = wait_v(p, 10, |v| !v.busy_comment).await;
        for _ in 0..50 {
            if p.ui.comments_scroll.is_visible() {
                break;
            }
            sleep(100).await;
        }
        sleep(500).await;
        let mut n = 0;
        let mut r = p.ui.comments_list.first_child();
        while let Some(w) = r {
            n += 1;
            r = w.next_sibling();
        }
        c.step("yorum", json!({"ok": a, "entry_cleared": p.ui.comment_entry.text().is_empty(), "comment_rows": n, "v": vsnap(p)}));
        c.shot("91-yorum-yazildi.png");
        // Sunucu hatası: görünüm gerçek durumda kalmalı; yeniden deneme çalışmalı
        set_mock_mode("write500");
        c.click(&p.ui.info_like, "like-fail").await;
        sleep(300).await;
        let a = wait_v(p, 10, |v| !v.busy_like).await;
        sleep(500).await;
        c.step("hata", json!({"settled": a, "v": vsnap(p)}));
        c.shot("92-hata-tutarli.png");
        set_mock_mode("ok");
        c.click(&p.ui.info_like, "like-retry").await;
        let a = wait_v(p, 10, |v| {
            v.rating.as_deref() == Some("like") && !v.busy_like
        })
        .await;
        c.step(
            "yeniden-dene",
            json!({"ok": a, "v": vsnap(p), "writes": writes(c)}),
        );
    }

    /// Gerçek hesap, salt okuma: "Canlı" filtreli arama → canlı yayın oynar; Shorts bağlantısı oynar.
    async fn live_shorts_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        if !p.ui.yt_reveal.reveals_child() {
            c.click(&p.ui.yt_toggle, "yt-toggle").await;
            sleep(600).await;
        }
        c.click(&p.ui.search_live, "live-filter").await;
        sleep(300).await;
        search_type(c, "lofi").await;
        c.key("ENTER").await;
        let st = search_wait(p, 20).await;
        c.step("canlı-arama", json!({"live_filter": p.ui.search_live.is_active(), "hits": p.search_hits.borrow().len(), "error": st.starts_with('⚠')}));
        let wb = p.search_rows.borrow().first().map(|r| r.0.clone());
        if let Some(b) = wb {
            b.grab_focus();
            sleep(300).await;
            c.click(&b, "live-watch").await;
            let ready = wait_web(p, 30, |w| w.ready || w.error.is_some()).await;
            let info = wait_v(p, 15, |v| !v.live.is_empty()).await;
            sleep(1500).await;
            if !wait_web(p, 10, |w| w.state == 1).await {
                c.click(&p.ui.web_box, "web-play").await;
            }
            let playing = wait_web(p, 25, |w| w.state == 1).await;
            let t0 = p.web.borrow().as_ref().map(|w| w.t);
            sleep(5000).await;
            let t1 = p.web.borrow().as_ref().map(|w| w.t);
            c.step("canlı-izle", json!({"ready": ready, "info": info, "live": p.vinfo.borrow().live, "meta_has_canli": p.ui.info_channel.label().contains("CANLI"), "playing": playing, "t0": t0, "t1": t1}));
            c.shot("93-canli-yayin.png");
        }
        c.click(&p.ui.home, "home").await;
        sleep(800).await;
        if let Some(b) =
            p.ui.mini
                .last_child()
                .and_then(|bar| list_row_button_w(&bar, "Kapat"))
        {
            c.click(&b, "mini-close").await;
            sleep(800).await;
        }
        if !p.ui.yt_reveal.reveals_child() {
            c.click(&p.ui.yt_toggle, "yt-toggle-2").await;
            sleep(600).await;
        }
        c.click(&p.ui.search_live, "live-filter-off").await;
        sleep(300).await;
        search_type(c, "#shorts").await;
        c.key("ENTER").await;
        let _ = search_wait(p, 20).await;
        let id = p.search_hits.borrow().first().map(|h| h.video_id.clone());
        c.step(
            "shorts-arama",
            json!({"hits": p.search_hits.borrow().len()}),
        );
        if let Some(id) = id {
            yt_enter(c, &format!("https://www.youtube.com/shorts/{id}")).await;
            c.click(&p.ui.yt_watch, "shorts-watch").await;
            let ready = wait_web(p, 30, |w| w.ready || w.error.is_some()).await;
            sleep(2000).await;
            if !wait_web(p, 10, |w| w.state == 1).await {
                c.click(&p.ui.web_box, "web-play").await;
            }
            let playing = wait_web(p, 25, |w| w.state == 1).await;
            let t0 = p.web.borrow().as_ref().map(|w| w.t);
            sleep(4000).await;
            let t1 = p.web.borrow().as_ref().map(|w| w.t);
            c.step("shorts-izle", json!({"ready": ready, "playing": playing, "t0": t0, "t1": t1, "web": web_snapshot(p)}));
        }
    }

    fn grid_count(p: &P) -> usize {
        let mut n = 0;
        let mut c = p.ui.search_grid.first_child();
        while let Some(w) = c {
            n += 1;
            c = w.next_sibling();
        }
        n
    }

    async fn nav_click(c: &Ctx, idx: i32, what: &str) {
        if let Some(r) = c.p.ui.nav.row_at_index(idx) {
            c.click(&r, what).await;
        }
    }

    async fn wait_grid(p: &P, secs: u64) -> bool {
        for _ in 0..secs * 10 {
            let st = p.ui.search_status.label();
            if grid_count(p) > 0 && !st.ends_with('…') || st.starts_with('⚠') {
                return true;
            }
            sleep(100).await;
        }
        false
    }

    fn first_card_button(p: &P) -> Option<gtk::Button> {
        let card = p.ui.search_grid.first_child()?;
        // FlowBoxChild → kart → kartı açan düğme
        card_button(&card)
    }

    /// YouTube düzeni: sol menüden Ana sayfa / Oynatma listeleri / Beğenilenler / Kanallar, üstten
    /// arama; kartlardan oynatma. Gerçek hesapta yalnız sayılar kaydedilir; ekran görüntüsü yalnız
    /// kontrollü (test verisi) kipte alınır.
    async fn browse_flow(c: &Ctx) {
        let p = &c.p;
        let controlled = p.acct_ep.controlled;
        c.setup_window().await;
        sleep(800).await;
        if p.acct.borrow().phase != AcctPhase::Connected {
            if !p.ui.yt_reveal.reveals_child() {
                c.click(&p.ui.yt_toggle, "yt-toggle").await;
                sleep(600).await;
            }
            set_mock_mode("ok");
            c.click(&p.ui.acct_connect, "connect").await;
            wait_acct(p, 15, connected_with_subs).await;
        }
        nav_click(c, 0, "nav-home").await;
        let ok = wait_grid(p, 90).await;
        sleep(3000).await;
        c.step("ana-sayfa", json!({"ok": ok, "cards": grid_count(p), "thumbs_ok": p.thumb_ok.get(), "thumbs_fail": p.thumb_fail.get(),
            "durations": p.card_meta.borrow().iter().filter(|c| c.2.is_visible()).count(),
            "meta_with_views": p.card_meta.borrow().iter().filter(|c| c.1.label().contains('▷')).count(),
            "title": p.ui.grid_title.label().to_string(), "error": p.ui.search_status.label().starts_with('⚠')}));
        if controlled {
            c.shot("95-ana-sayfa.png");
        }
        if let Some(b) = first_card_button(p) {
            c.click(&b, "card-watch").await;
            let ready = wait_web(p, 30, |w| w.ready || w.error.is_some()).await;
            sleep(2000).await;
            if !wait_web(p, 10, |w| w.state == 1).await {
                c.click(&p.ui.web_box, "web-play").await;
            }
            let playing = wait_web(p, 20, |w| w.state == 1).await;
            let t0 = p.web.borrow().as_ref().map(|w| w.t);
            sleep(4000).await;
            let t1 = p.web.borrow().as_ref().map(|w| w.t);
            for _ in 0..100 {
                if p.side_ids.borrow().len() > 1 {
                    break;
                }
                sleep(100).await;
            }
            sleep(1500).await;
            c.step("karttan-izle", json!({"ready": ready, "playing": playing, "t0": t0, "t1": t1, "side": p.side_ids.borrow().len(),
                "title": !p.ui.info_title.label().is_empty()}));
            if controlled {
                c.shot("95b-izleme-sayfasi.png");
            }
            c.click(&p.ui.web_comments, "comments-diag").await;
            sleep(2500).await;
            c.step("yorum-tıkla", json!({"visible": p.ui.comments_scroll.is_visible(), "status": p.ui.web_status.label().to_string()}));
            if controlled {
                c.shot("95c-yorum-tiklamasi.png");
            }
            c.click(&p.ui.home, "home-mini").await;
            sleep(1000).await;
            c.step("mini-ile-gezinme", json!({"mini": p.ui.mini.is_visible(), "page": p.ui.stack.visible_child_name().map(|s| s.to_string())}));
        }
        for what in ["lists", "liked", "channels"] {
            if let Some(r) = p.nav_row(what) {
                c.click(&r, what).await;
            }
            let ok = wait_grid(p, 30).await;
            sleep(1500).await;
            let n = grid_count(p);
            let mut opened = json!(null);
            if what != "liked" {
                if let Some(b) = first_card_button(p) {
                    c.click(&b, &format!("{what}-open")).await;
                    sleep(300).await;
                    let ok2 = wait_grid(p, 30).await;
                    sleep(1500).await;
                    opened = json!({"ok": ok2, "videos": p.search_hits.borrow().len(), "thumbs_ok": p.thumb_ok.get()});
                }
            }
            c.step(what, json!({"ok": ok, "cards": n, "opened": opened, "error": p.ui.search_status.label().starts_with('⚠')}));
            if controlled {
                c.shot(&format!("96-{what}.png"));
            }
        }
        search_type(c, "lofi").await;
        c.key("ENTER").await;
        let _ = search_wait(p, 15).await;
        sleep(2000).await;
        c.step("arama", json!({"cards": grid_count(p), "hits": p.search_hits.borrow().len(), "thumbs_ok": p.thumb_ok.get(), "thumbs_fail": p.thumb_fail.get()}));
        if controlled {
            c.shot("97-arama.png");
        }
    }

    /// YouTube giriş sayfası açılıyor mu (hiçbir bilgi girilmez; boş form, sonra İptal).
    async fn signin_probe_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        if !p.ui.yt_reveal.reveals_child() {
            c.click(&p.ui.yt_toggle, "yt-toggle").await;
            sleep(600).await;
        }
        sleep(800).await;
        c.step("önce", json!({"signed": p.yt_signed.get(), "button": p.ui.acct_web.label().map(|s| s.to_string()), "visible": p.ui.acct_web.is_mapped()}));
        p.ui.acct_web.grab_focus();
        sleep(300).await;
        c.click(&p.ui.acct_web, "yt-signin").await;
        sleep(9000).await;
        c.step(
            "giriş-sayfası",
            json!({"page": p.ui.stack.visible_child_name().map(|s| s.to_string())}),
        );
        c.shot("98-youtube-giris.png");
        p.yt_signin_close("probe-done");
        sleep(1000).await;
    }

    /// The window's minimum width against the smallest television layout: a 2560x1440 panel is
    /// 1280x720 logical at scale 2 (packaging/mediabox-display-scale), and Weston ends a client
    /// whose window is wider than the full-screen size it was given. Measured on the Plus with an
    /// HP X27q: 1290 logical pixels, signed in. The budget is three quarters of the width
    /// (YUTUBE_FIT_WIDTH, default 1280): after the fix the Plus measured up to 1094 signed in, with
    /// its own fonts and a real account's data, where this scenario measures 869 on a desktop.
    /// Every page of the stack counts, visible or not.
    async fn tv_fit_flow(c: &Ctx) {
        let p = &c.p;
        sleep(500).await;
        let width: i32 = std::env::var("YUTUBE_FIT_WIDTH")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1280);
        let Some(root) = p.ui.window.child() else {
            return;
        };
        for (state, signed_in) in [("signed-out", false), ("signed-in", true)] {
            p.ui.top_signin.set_visible(!signed_in);
            p.ui.top_acct.set_visible(signed_in);
            // The account row as signed in shows its actions instead of "connect".
            p.ui.acct_connect.set_visible(!signed_in);
            p.ui.acct_logout.set_visible(signed_in);
            sleep(200).await;
            let min = root.measure(gtk::Orientation::Horizontal, -1).0;
            c.step(
                "tv-fit",
                json!({"state": state, "min_width": min, "width": width, "budget": width * 3 / 4,
                    "ok": min <= width * 3 / 4}),
            );
        }
    }

    /// KONTROLLÜ: karşılama (oturum kapalı) → Oturum aç (üst) → Ana sayfa + hesap menüsü.
    async fn ui_shots_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        nav_click(c, 0, "nav-home").await;
        sleep(800).await;
        c.step(
            "karşılama",
            json!({"content": p.ui.content_stack.visible_child_name().map(|s| s.to_string()),
            "top_signin": p.ui.top_signin.is_visible(), "top_acct": p.ui.top_acct.is_visible()}),
        );
        c.shot("99a-karsilama.png");
        set_mock_mode("ok");
        c.click(&p.ui.top_signin, "top-signin").await;
        let ok = wait_acct(p, 15, connected_with_subs).await;
        sleep(500).await;
        nav_click(c, 0, "nav-home-2").await;
        let g = wait_grid(p, 60).await;
        sleep(3000).await;
        c.step("ana-sayfa", json!({"ok": ok, "grid": g, "cards": grid_count(p), "top_signin": p.ui.top_signin.is_visible(),
            "top_acct": p.ui.top_acct.is_visible(), "content": p.ui.content_stack.visible_child_name().map(|s| s.to_string())}));
        c.shot("99b-ana-sayfa.png");
        c.click(&p.ui.top_acct, "top-acct").await;
        sleep(800).await;
        c.shot("99c-hesap-menusu.png");
        c.key("ESC").await;
        sleep(300).await;
    }

    /// Giriş sayfası youtube.com'a döndüğünde kendiliğinden kapanır ve uygulama çalışmaya devam eder
    /// (oturumsuz test oturumu; bilgi girilmez: giriş sayfası doğrudan youtube.com'a yönlendirilir).
    async fn signin_return_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        p.yt_web_signin();
        sleep(4000).await;
        let v =
            p.ui.signin_box
                .first_child()
                .and_then(|w| w.downcast::<webkit::WebView>().ok());
        if let Some(v) = v {
            v.load_uri("https://www.youtube.com/");
        }
        for _ in 0..150 {
            if p.ui.stack.visible_child_name().as_deref() != Some("signin") {
                break;
            }
            sleep(100).await;
        }
        sleep(3000).await;
        c.step("dönüş", json!({"page": p.ui.stack.visible_child_name().map(|s| s.to_string()), "signin_children": p.ui.signin_box.first_child().is_some()}));
        // Kapandıktan sonra uygulama canlı mı: bir video açılıp oynatılır.
        yt_enter(c, "https://youtu.be/jNQXAC9IVRw").await;
        c.click(&p.ui.yt_watch, "watch").await;
        let ready = wait_web(p, 30, |w| w.ready || w.error.is_some()).await;
        sleep(1500).await;
        if !wait_web(p, 10, |w| w.state == 1).await {
            c.click(&p.ui.web_box, "web-play").await;
        }
        let playing = wait_web(p, 20, |w| w.state == 1).await;
        sleep(2000).await;
        c.step("sonra", json!({"ready": ready, "playing": playing}));
    }

    /// KONTROLLÜ: WebKit'te MSE olmayan düz <video> ile yerel VP9/AV1 örneği (yerel 127.0.0.1 sunucusu).
    /// Varsayılan WebKit korumalı alanı açık. İsteğe bağlı YUTUBE_TEST_GPU_MEDIA ile GPU süreci.
    async fn webkit_local_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        let Some(url) = test_env("YUTUBE_TEST_LOCAL_VIDEO_URL") else {
            c.step("yok", json!({"error": "YUTUBE_TEST_LOCAL_VIDEO_URL"}));
            return;
        };
        let view = webkit::WebView::builder()
            .network_session(&p.yt_web_session())
            .build();
        view.set_hexpand(true);
        view.set_vexpand(true);
        if test_env("YUTUBE_TEST_GPU_MEDIA").is_some() {
            if let (Some(st), Some(list)) = (
                webkit::prelude::WebViewExt::settings(&view),
                webkit::Settings::all_features(),
            ) {
                for i in 0..list.length() {
                    if let Some(ft) = list.get(i) {
                        if ft.identifier().as_deref() == Some("UseGPUProcessForMedia") {
                            st.set_feature_enabled(&ft, true);
                            log_line(
                                json!({"event": "gpu-media-feature", "enabled": st.is_feature_enabled(&ft)}),
                            );
                        }
                    }
                }
            }
        }
        let ucm = view.user_content_manager();
        let _ = &ucm;
        while let Some(ch) = p.ui.signin_box.first_child() {
            p.ui.signin_box.remove(&ch);
        }
        p.ui.signin_box.append(&view);
        p.ui.stack.set_visible_child_name("signin");
        let html = format!(
            r#"<!doctype html><html><body style="margin:0;background:#000"><video id="v" src="{url}" autoplay muted loop style="width:100%;height:100%"></video>
<script>setInterval(function(){{var v=document.getElementById('v');document.title=v.currentTime.toFixed(2)+'|'+v.videoWidth+'x'+v.videoHeight+'|'+(v.error?v.error.code:0);}},500);</script></body></html>"#
        );
        view.load_html(&html, Some("http://127.0.0.1/"));
        let mut t0 = None;
        for i in 0..40 {
            sleep(500).await;
            let t = view.title().map(|s| s.to_string()).unwrap_or_default();
            if i == 6 {
                t0 = Some(t.clone());
            }
        }
        let t1 = view.title().map(|s| s.to_string()).unwrap_or_default();
        c.step("yerel-video", json!({"title_t0": t0, "title_t1": t1}));
        p.ui.signin_box.remove(&view);
        sleep(500).await;
    }

    /// Kayıtlı oturum: yeniden açılışta giriş ekranı yok. Açılışta ağ yok; Aboneliklerim → sessiz
    /// yenileme → gerçek abonelikler → kanal.
    async fn account_restore_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        sleep(1500).await;
        c.step("açılış", json!({"acct": acct_live_snap(p), "inet": inet_sockets(), "webkit_procs": webkit_procs().len()}));
        if !p.ui.yt_reveal.reveals_child() {
            c.click(&p.ui.yt_toggle, "yt-toggle").await;
            sleep(600).await;
        }
        p.ui.acct_subs.grab_focus();
        sleep(400).await;
        c.click(&p.ui.acct_subs, "subs").await;
        let ok = wait_acct(p, 30, |p| connected_with_subs(p) || idle(p)).await;
        sleep(500).await;
        c.step("aboneliklerim", json!({"settled": ok, "connected_with_subs": connected_with_subs(p), "acct": acct_live_snap(p)}));
        let btn = list_row_button(&p.ui.subs_list, 0, "Videolar");
        if let Some(b) = btn {
            b.grab_focus();
            sleep(400).await;
            c.click(&b, "channel-videos").await;
            for _ in 0..150 {
                if !p.search_hits.borrow().is_empty() {
                    break;
                }
                sleep(100).await;
            }
            sleep(500).await;
        }
        c.step(
            "kanal-açıldı",
            json!({"channel_videos": p.search_hits.borrow().len()}),
        );
        let wb = p.search_rows.borrow().first().map(|r| r.0.clone());
        if let Some(b) = wb {
            b.grab_focus();
            sleep(400).await;
            c.click(&b, "watch").await;
            let ready = wait_web(p, 30, |w| w.ready || w.error.is_some()).await;
            sleep(1500).await;
            for _ in 0..100 {
                if p.vinfo.borrow().rating.is_some()
                    && !p.ui.info_desc.label().is_empty()
                    && p.ui.info_channel.label().contains("abone")
                {
                    break;
                }
                sleep(100).await;
            }
            c.step("izleme-sayfası", json!({"desc_chars": p.ui.info_desc.label().chars().count(), "more_visible": p.ui.info_more.is_visible(),
                "avatar": p.ui.info_avatar.paintable().is_some(), "subs_shown": p.ui.info_channel.label().contains("abone"),
                "dislike_label": p.ui.info_dislike.label().map(|s| s.to_string()), "like_has_count": p.ui.info_like.label().map(|s| s.contains('·')),
                "share": p.ui.info_share.is_visible(), "rating_known": p.vinfo.borrow().rating.is_some()}));
            let autoplay = p.web.borrow().as_ref().map(|w| w.state == 1);
            c.step(
                "otomatik-başlama",
                json!({"playing_without_click": autoplay}),
            );
            p.ui.web_comments.grab_focus();
            sleep(300).await;
            c.click(&p.ui.web_comments, "comments").await;
            sleep(1500).await;
            if !p.ui.comments_scroll.is_visible() && !p.ui.web_status.label().starts_with("Yorum") {
                log_line(json!({"event": "comments-click-no-effect"}));
                p.ui.web_comments.grab_focus();
                c.key("ENTER").await;
            }
            for _ in 0..100 {
                if p.ui.comments_scroll.is_visible() || p.ui.web_status.label().starts_with('⚠') {
                    break;
                }
                sleep(100).await;
            }
            sleep(500).await;
            let mut n = 0;
            let mut r = p.ui.comments_list.first_child();
            while let Some(w) = r {
                n += 1;
                r = w.next_sibling();
            }
            c.step("yorumlar", json!({"ready": ready, "rows": n, "error": p.ui.web_status.label().starts_with('⚠')}));
        }
        // Abonelik akışı (salt okuma)
        c.click(&p.ui.home, "home").await;
        sleep(800).await;
        if !p.ui.yt_reveal.reveals_child() {
            c.click(&p.ui.yt_toggle, "yt-toggle-2").await;
            sleep(600).await;
        }
        p.ui.acct_feed.grab_focus();
        sleep(400).await;
        c.click(&p.ui.acct_feed, "feed").await;
        for _ in 0..1200 {
            if p.ui.acct_feed.is_sensitive() && p.search_hits.borrow().len() > 25
                || p.ui.search_status.label().starts_with('⚠')
            {
                break;
            }
            sleep(100).await;
        }
        sleep(500).await;
        c.step("abonelik-akışı", json!({"rows": p.search_hits.borrow().len(), "error": p.ui.search_status.label().starts_with('⚠')}));
        let wb = p.search_rows.borrow().first().map(|r| r.0.clone());
        if let Some(b) = wb {
            b.grab_focus();
            sleep(400).await;
            c.click(&b, "feed-watch").await;
            let ready = wait_web(p, 30, |w| w.ready || w.error.is_some()).await;
            sleep(2000).await;
            if !wait_web(p, 10, |w| w.state == 1).await {
                c.click(&p.ui.web_box, "web-play").await;
            }
            let playing = wait_web(p, 20, |w| w.state == 1).await;
            let t0 = p.web.borrow().as_ref().map(|w| w.t);
            sleep(4000).await;
            let t1 = p.web.borrow().as_ref().map(|w| w.t);
            c.step(
                "akıştan-izle",
                json!({"ready": ready, "playing": playing, "t0": t0, "t1": t1}),
            );
        }
    }

    /// Canlı kabul: gerçek tıkla "Google ile bağlan" → kullanıcı Google ekranında onaylar → Aboneliklerim
    /// → ilk kanalın videoları. Ekran görüntüsü alınmaz (özel abonelik listesi).
    async fn account_live_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        if !p.ui.yt_reveal.reveals_child() {
            c.click(&p.ui.yt_toggle, "yt-toggle").await;
            sleep(600).await;
        }
        c.step("başlangıç", json!({"acct_visible": p.ui.acct_connect.is_visible() && p.ui.acct_connect.is_mapped(), "acct": acct_live_snap(p)}));
        c.click(&p.ui.acct_connect, "connect-live").await;
        sleep(1500).await;
        c.step("tarayıcıya-gönderildi", json!({"acct": acct_live_snap(p)}));
        let ok = wait_acct(p, 290, |p| idle(p) || connected_with_subs(p)).await;
        sleep(800).await;
        c.step("dönüş", json!({"settled": ok, "connected_with_subs": connected_with_subs(p), "acct": acct_live_snap(p)}));
        if !connected_with_subs(p) {
            return;
        }
        let btn = {
            let mut stack: Vec<gtk::Widget> = p.ui.subs_list.first_child().into_iter().collect();
            let mut found = None;
            while let Some(w) = stack.pop() {
                if let Ok(b) = w.clone().downcast::<gtk::Button>() {
                    found = Some(b);
                }
                let mut ch = w.first_child();
                while let Some(x) = ch {
                    stack.push(x.clone());
                    ch = x.next_sibling();
                }
            }
            found
        };
        // KDE odak koruması pencereyi öne getirmeyebilir: kullanıcı YuTube'a dönene kadar bekle.
        let mut active = false;
        for _ in 0..1200 {
            if p.ui.window.is_active() {
                active = true;
                break;
            }
            sleep(100).await;
        }
        sleep(800).await;
        // Dönüşte pencere küçülmüş/taşınmış olabilir: yeniden büyüt ve kalibre et.
        c.setup_window().await;
        for _ in 0..5 {
            if c.offset.get().is_some() {
                break;
            }
            sleep(1500).await;
            c.calibrate().await;
        }
        c.step(
            "pencereye-dönüş",
            json!({"window_active": active, "calibrated": c.offset.get().is_some(), "maximized": p.ui.window.is_maximized()}),
        );
        let n0 = p.search_hits.borrow().len();
        if let Some(b) = btn {
            b.grab_focus();
            sleep(400).await;
            c.click(&b, "channel-videos").await;
        }
        for _ in 0..150 {
            if !p.search_hits.borrow().is_empty() {
                break;
            }
            sleep(100).await;
        }
        sleep(500).await;
        c.step("kanal-açıldı", json!({"hits_before": n0, "channel_videos": p.search_hits.borrow().len(),
            "status_prefix": p.ui.search_status.label().chars().take(10).collect::<String>(), "acct": acct_live_snap(p)}));
        // Listelerim → Beğendiğim videolar → (varsa) ilk kendi listem
        p.ui.acct_lists.grab_focus();
        sleep(400).await;
        c.click(&p.ui.acct_lists, "lists").await;
        for _ in 0..150 {
            if p.ui.lists_list.first_child().is_some() || p.ui.acct_status.label().starts_with('⚠')
            {
                break;
            }
            sleep(100).await;
        }
        sleep(500).await;
        let mut rows = 0;
        let mut r = p.ui.lists_list.first_child();
        while let Some(w) = r {
            rows += 1;
            r = w.next_sibling();
        }
        c.step("listelerim", json!({"rows": rows, "status_prefix": p.ui.acct_status.label().chars().take(12).collect::<String>()}));
        for (i, what) in [(0usize, "likes"), (1, "own-list")] {
            if i >= rows {
                break;
            }
            let Some(b) = list_row_button(&p.ui.lists_list, i, "Videolar") else {
                break;
            };
            let before = p.channel_gen.get();
            b.grab_focus();
            sleep(400).await;
            c.click(&b, what).await;
            for _ in 0..150 {
                if p.channel_gen.get() != before
                    && (!p.search_hits.borrow().is_empty()
                        || p.ui.search_status.label().starts_with('⚠')
                        || p.ui.search_status.label().starts_with("Liste:"))
                {
                    break;
                }
                sleep(100).await;
            }
            sleep(500).await;
            c.step(
                "liste-açıldı",
                json!({"which": what, "videos": p.search_hits.borrow().len(),
                "error": p.ui.search_status.label().starts_with('⚠')}),
            );
        }
        // Hesap oturumuyla arama (API anahtarı yok) → ilk sonuç İzle → gerçek Play
        search_type(c, "me at the zoo").await;
        c.key("ENTER").await;
        let st = search_wait(p, 10).await;
        c.step("hesapla-arama", json!({"hits": p.search_hits.borrow().len(), "error": st.starts_with('⚠'), "status_prefix": st.chars().take(12).collect::<String>()}));
        let wb = p.search_rows.borrow().first().map(|r| r.0.clone());
        if let Some(b) = wb {
            b.grab_focus();
            sleep(400).await;
            c.click(&b, "search-watch").await;
            let ready = wait_web(p, 30, |w| w.ready || w.error.is_some()).await;
            sleep(2500).await;
            if !wait_web(p, 10, |w| w.state == 1).await {
                c.click(&p.ui.web_box, "web-play").await;
            }
            let playing = wait_web(p, 20, |w| w.state == 1).await;
            let t0 = p.web.borrow().as_ref().map(|w| w.t);
            sleep(5000).await;
            let t1 = p.web.borrow().as_ref().map(|w| w.t);
            c.step(
                "aramadan-izle",
                json!({"ready": ready, "playing": playing, "t0": t0, "t1": t1}),
            );
            c.click(&p.ui.web_comments, "comments").await;
            for _ in 0..100 {
                if p.ui.comments_scroll.is_visible() || p.ui.web_status.label().starts_with('⚠') {
                    break;
                }
                sleep(100).await;
            }
            sleep(500).await;
            let mut n = 0;
            let mut r = p.ui.comments_list.first_child();
            while let Some(w) = r {
                n += 1;
                r = w.next_sibling();
            }
            c.step("yorumlar", json!({"rows": n, "visible": p.ui.comments_scroll.is_visible(),
                "error": p.ui.web_status.label().starts_with('⚠'), "still_playing": p.web.borrow().as_ref().map(|w| w.state)}));
        }
    }

    async fn account_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        if !p.ui.yt_reveal.reveals_child() {
            c.click(&p.ui.yt_toggle, "yt-toggle").await;
            sleep(600).await;
        }
        c.step("başlangıç", json!({"acct": acct_snap(p), "mock_requests": mock_log().len(), "inet": inet_sockets(), "webkit_procs": webkit_procs().len()}));
        // A) Geçerli akış: bağlan → callback → token (PKCE) → abonelikler
        set_mock_mode("ok");
        c.click(&p.ui.acct_connect, "connect-ok").await;
        let ok = wait_acct(p, 15, connected_with_subs).await;
        sleep(500).await;
        let port = listener_port(c);
        let log = mock_log();
        c.step("bağlandı", json!({"ok": ok, "acct": acct_snap(p), "listener_port_open_after": port_open(port),
            "auth": log.iter().filter(|r| r["ev"] == "auth").last(), "token": log.iter().filter(|r| r["ev"] == "token").last(),
            "subs_api": log.iter().filter(|r| r["ev"] == "api").last()}));
        c.shot("50-abonelikler.png");
        c.click(&p.ui.subs_more, "subs-more").await;
        wait_acct(p, 8, |p| p.acct.borrow().subs.len() >= 3).await;
        sleep(300).await;
        c.step("daha-fazla", json!({"acct": acct_snap(p), "last_api": mock_log().iter().filter(|r| r["ev"] == "api").last()}));
        // B) Kanal → videolar → Sıraya ekle / İzle
        let first_row_btn = {
            let row = p.ui.subs_list.first_child();
            let mut found = None;
            let mut stack: Vec<gtk::Widget> = row.into_iter().collect();
            while let Some(w) = stack.pop() {
                if let Ok(b) = w.clone().downcast::<gtk::Button>() {
                    found = Some(b);
                }
                let mut ch = w.first_child();
                while let Some(x) = ch {
                    stack.push(x.clone());
                    ch = x.next_sibling();
                }
            }
            found
        };
        if let Some(b) = first_row_btn {
            c.click(&b, "channel-videos").await;
        }
        for _ in 0..80 {
            if !p.search_hits.borrow().is_empty() {
                break;
            }
            sleep(100).await;
        }
        sleep(300).await;
        c.step("kanal-videoları", json!({"hits": hit_titles(p), "status": p.ui.search_status.label().to_string(),
            "apis": mock_log().iter().filter(|r| r["ev"] == "api").map(|r| r["api"].clone()).collect::<Vec<_>>()}));
        c.shot("51-kanal-videolari.png");
        let n0 = mock_log().len();
        let qb = p.search_rows.borrow().get(1).map(|r| r.1.clone());
        if let Some(b) = qb {
            c.click(&b, "video-2-queue").await;
        }
        sleep(1200).await;
        c.step("sıraya-ekle", json!({"queue": p.queue_ids(), "mock_requests_delta": mock_log().len() - n0, "webkit_procs": webkit_procs().len(), "web": web_snapshot(p)}));
        let wb = p.search_rows.borrow().first().map(|r| r.0.clone());
        if let Some(b) = wb {
            c.click(&b, "video-1-watch").await;
        }
        let ready = wait_web(p, 30, |w| w.ready || w.error.is_some()).await;
        sleep(2500).await;
        if !wait_web(p, 10, |w| w.state == 1).await {
            c.click(&p.ui.web_box, "web-play").await;
        }
        let playing = wait_web(p, 20, |w| w.state == 1).await;
        let t0 = p.web.borrow().as_ref().map(|w| w.t);
        sleep(5000).await;
        let t1 = p.web.borrow().as_ref().map(|w| w.t);
        c.step(
            "izle",
            json!({"ready": ready, "playing": playing, "t0": t0, "t1": t1, "web": web_snapshot(p)}),
        );
        c.shot("52-kanaldan-oynuyor.png");
        c.click(&p.ui.home, "home").await;
        sleep(1500).await;
        // C) Hesap oturumuyla arama (Bearer; API anahtarı yok)
        search_type(c, "abonelik testi").await;
        c.key("ENTER").await;
        let st = search_wait(p, 8).await;
        c.step("hesapla-arama", json!({"status": st, "hits": hit_titles(p), "search_api": mock_log().iter().filter(|r| r["api"] == "search").last()}));
        // D) Bağlantıyı kaldır → bellek temiz; arama tekrar kapalı
        let n1 = mock_log().len();
        c.click(&p.ui.acct_logout, "logout").await;
        sleep(500).await;
        search_type(c, "çıkış sonrası").await;
        c.key("ENTER").await;
        sleep(800).await;
        c.step("bağlantıyı-kaldır", json!({"acct": acct_snap(p), "search_status": p.ui.search_status.label().to_string(), "mock_requests_delta": mock_log().len() - n1}));
        // E) Kenar durumları
        let mut cases = vec![];
        for (m, s) in [
            ("deny", 8u64),
            ("badstate", 8),
            ("nostate", 8),
            ("dupstate", 8),
            ("tokenerror", 8),
            ("hang", 10),
        ] {
            cases.push(acct_case(c, m, s).await);
            if m == "badstate" {
                c.shot("53-state-reddi.png");
            }
        }
        c.step("kenar-durumları", json!({"cases": cases}));
        // F) Yinelenen callback (tek kullanım): başarılı bağlantıdan 1,5 sn sonra aynı adres yeniden
        let dup = acct_case(c, "dup", 10).await;
        sleep(2500).await;
        c.step("yinelenen-callback", json!({"case": dup, "second_hit": mock_log().iter().filter(|r| r["ev"] == "duplicate-callback").last(), "acct": acct_snap(p)}));
        c.click(&p.ui.acct_logout, "logout-2").await;
        sleep(500).await;
        // G) İptal: kullanıcı tarayıcıdayken İptal; geç gelen callback kabul edilmez
        set_mock_mode("late");
        c.click(&p.ui.acct_connect, "connect-late").await;
        sleep(800).await;
        let port_before = port_open(listener_port(c));
        c.click(&p.ui.acct_cancel, "cancel").await;
        sleep(300).await;
        let port_after = port_open(listener_port(c));
        sleep(4000).await;
        c.step("iptal", json!({"acct": acct_snap(p), "listener_open_before_cancel": port_before, "listener_open_after_cancel": port_after,
            "late_callback": mock_log().iter().filter(|r| r["ev"] == "late-callback").last()}));
        // H) Eski deneme yeni oturumu kirletmez: A'nın token yanıtı yavaş; A iptal, B bağlanır
        set_mock_mode("slowtoken");
        let tok0 = mock_count("token");
        c.click(&p.ui.acct_connect, "connect-A-slow").await;
        wait_acct(p, 6, |p| p.acct.borrow().phase == AcctPhase::Exchanging).await;
        let a_phase = format!("{:?}", p.acct.borrow().phase);
        sleep(300).await;
        c.click(&p.ui.acct_cancel, "cancel-A").await;
        sleep(300).await;
        set_mock_mode("ok");
        c.click(&p.ui.acct_connect, "connect-B").await;
        let b_ok = wait_acct(p, 10, connected_with_subs).await;
        sleep(5000).await;
        let log = mock_log();
        let issued: Vec<Value> = log
            .iter()
            .filter(|r| r["ev"] == "token")
            .skip(tok0)
            .map(|r| r["issued"].clone())
            .collect();
        let used_after: Vec<Value> = log
            .iter()
            .filter(|r| r["ev"] == "api")
            .map(|r| r["token_no"].clone())
            .collect();
        let stale_events = std::fs::read_to_string(c.dir.join("autotest.jsonl"))
            .map(|t| {
                t.lines()
                    .filter(|l| l.contains("acct-stale-ignored"))
                    .count()
            })
            .unwrap_or(0);
        c.step("eski-deneme", json!({"a_phase_when_cancelled": a_phase, "b_connected": b_ok, "acct": acct_snap(p), "tokens_issued_since": issued,
            "last_api_token_no": used_after.last(), "stale_ignored_events": stale_events}));
        // I) Abonelik yüklenirken bağlantıyı kaldır → geç yanıt listeyi doldurmaz
        set_mock_mode("slowsubs");
        c.click(&p.ui.acct_subs, "subs-slow").await;
        sleep(400).await;
        c.click(&p.ui.acct_logout, "logout-during-load").await;
        sleep(4000).await;
        c.step(
            "yüklenirken-çıkış",
            json!({"acct": acct_snap(p), "rows": p.ui.subs_list.first_child().is_some()}),
        );
        // J) 401 → oturum sona erdi; 403 ve boş liste
        set_mock_mode("ok");
        c.click(&p.ui.acct_connect, "connect-for-errors").await;
        wait_acct(p, 10, connected_with_subs).await;
        let mut api_cases = vec![];
        for m in ["subs403", "subsempty", "api401"] {
            set_mock_mode(m);
            c.click(&p.ui.acct_subs, &format!("subs-{m}")).await;
            sleep(1500).await;
            api_cases.push(json!({"mode": m, "acct": acct_snap(p)}));
            if m == "subs403" {
                c.shot("54-abonelik-hatasi.png");
            }
        }
        c.step("api-hataları", json!({"cases": api_cases}));
        c.shot("55-oturum-sona-erdi.png");
        // K) Bağlıyken çıkış: kapanışta oturum ve istekler temizlenir (kapanış olayı loglanır)
        set_mock_mode("ok");
        c.click(&p.ui.acct_connect, "connect-before-exit").await;
        wait_acct(p, 10, connected_with_subs).await;
        c.step("çıkış-öncesi", json!({"acct": acct_snap(p)}));
    }

    fn app_log_events(c: &Ctx, ev: &str) -> Vec<Value> {
        std::fs::read_to_string(c.dir.join("autotest.jsonl"))
            .map(|t| {
                t.lines()
                    .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                    .filter(|v| v["event"] == ev)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Üretim ikilisi + bütün test ortam değişkenleri: yerel sayaca hiç istek gitmemeli, kimlik değişmemeli.
    async fn prod_isolation_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        if !p.ui.yt_reveal.reveals_child() {
            c.click(&p.ui.yt_toggle, "yt-toggle").await;
            sleep(600).await;
        }
        c.step("başlangıç", json!({"acct": acct_snap(p), "acct_endpoint_controlled": p.acct_ep.controlled, "acct_api": p.acct_ep.api,
            "search_endpoint": Player::search_endpoint(), "mock_requests": mock_log().len()}));
        // Arama: test uç değişkeni verildi; istek resmî uca gitmeli (sahte anahtar → Google hatası), sayaca değil.
        search_type(c, "sayac testi").await;
        c.key("ENTER").await;
        let st = search_wait(p, 15).await;
        c.step(
            "arama",
            json!({"status": st, "mock_requests": mock_log().len()}),
        );
        // Hesap: test tabanı verildi; yetki sayfası resmî Google adresi olmalı (deneme kipi: tarayıcı açılmaz).
        c.click(&p.ui.acct_connect, "connect").await;
        sleep(1500).await;
        let start = app_log_events(c, "acct-connect-start").last().cloned();
        let snap = acct_snap(p);
        c.click(&p.ui.acct_cancel, "cancel").await;
        sleep(500).await;
        c.step("hesap", json!({"connect_start": start, "while_waiting": snap, "after_cancel": acct_snap(p),
            "browser_dryrun": app_log_events(c, "acct-browser-dryrun").len(), "mock_requests": mock_log().len()}));
        // Kimlik: Referer'sız ve bekçisiz test değişkenleri üretimde etkisiz olmalı.
        yt_enter(c, "https://www.youtube.com/watch?v=jNQXAC9IVRw").await;
        c.click(&p.ui.yt_watch, "yt-watch").await;
        let ready = wait_web(p, 30, |w| w.ready || w.error.is_some()).await;
        sleep(1500).await;
        c.step("kimlik", json!({"ready": ready, "web": web_snapshot(p), "web_open": app_log_events(c, "web-open").last(),
            "referers": app_log_events(c, "web-request").iter().map(|v| json!([v["url"], v["referer"]])).collect::<Vec<_>>(),
            "navguard": app_log_events(c, "navguard").last()}));
        c.click(&p.ui.home, "home").await;
        sleep(1500).await;
        c.step(
            "sayaç-son",
            json!({"mock_requests": mock_log().len(), "webkit_procs": webkit_procs().len()}),
        );
    }

    /// Kısa kontrollü kullanıcı akışı (TEST ikilisi): bağlan → abonelikler → kanal → sıraya ekle →
    /// izle → bu cihazda çıkış → Google'daki izni yönet (deneme kipi).
    async fn account_short_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        if !p.ui.yt_reveal.reveals_child() {
            c.click(&p.ui.yt_toggle, "yt-toggle").await;
            sleep(600).await;
        }
        set_mock_mode("ok");
        c.click(&p.ui.acct_connect, "connect").await;
        let ok = wait_acct(p, 15, connected_with_subs).await;
        let log = mock_log();
        c.step("bağlandı", json!({"ok": ok, "acct": acct_snap(p), "listener_port_open_after": port_open(listener_port(c)),
            "auth_checks": log.iter().filter(|r| r["ev"] == "auth").last().map(|r| r["checks"].clone()),
            "token_checks": log.iter().filter(|r| r["ev"] == "token").last().map(|r| r["checks"].clone())}));
        let btn = p.ui.subs_list.first_child().and_then(|r| {
            let mut st = vec![r];
            let mut f = None;
            while let Some(w) = st.pop() {
                if let Ok(b) = w.clone().downcast::<gtk::Button>() {
                    f = Some(b);
                }
                let mut ch = w.first_child();
                while let Some(x) = ch {
                    st.push(x.clone());
                    ch = x.next_sibling();
                }
            }
            f
        });
        if let Some(b) = btn {
            c.click(&b, "channel-videos").await;
        }
        for _ in 0..80 {
            if !p.search_hits.borrow().is_empty() {
                break;
            }
            sleep(100).await;
        }
        sleep(300).await;
        c.step(
            "kanal",
            json!({"hits": hit_titles(p), "status": p.ui.search_status.label().to_string()}),
        );
        let n0 = mock_log().len();
        let qb = p.search_rows.borrow().get(1).map(|r| r.1.clone());
        if let Some(b) = qb {
            c.click(&b, "queue").await;
        }
        sleep(800).await;
        c.step("sıraya-ekle", json!({"queue": p.queue_ids(), "mock_delta": mock_log().len() - n0, "webkit_procs": webkit_procs().len()}));
        let wb = p.search_rows.borrow().first().map(|r| r.0.clone());
        if let Some(b) = wb {
            c.click(&b, "watch").await;
        }
        let ready = wait_web(p, 30, |w| w.ready || w.error.is_some()).await;
        sleep(2500).await;
        if !wait_web(p, 10, |w| w.state == 1).await {
            c.click(&p.ui.web_box, "web-play").await;
        }
        let playing = wait_web(p, 20, |w| w.state == 1).await;
        let t0 = p.web.borrow().as_ref().map(|w| w.t);
        sleep(4000).await;
        let t1 = p.web.borrow().as_ref().map(|w| w.t);
        c.step(
            "izle",
            json!({"ready": ready, "playing": playing, "t0": t0, "t1": t1}),
        );
        c.click(&p.ui.home, "home").await;
        sleep(1500).await;
        let n1 = mock_log().len();
        c.click(&p.ui.acct_logout, "logout-this-device").await;
        sleep(800).await;
        c.step(
            "bu-cihazda-çıkış",
            json!({"acct": acct_snap(p), "label": p.ui.acct_logout.label().map(|s| s.to_string()),
            "mock_delta": mock_log().len() - n1, "webkit_procs": webkit_procs().len()}),
        );
        c.shot("60-cihazda-cikis.png");
        let l0 = launches(c);
        c.click(&p.ui.acct_perms, "google-permissions").await;
        sleep(800).await;
        c.step("google-izni", json!({"launches": launches(c) - l0, "url": app_log_events(c, "yt-launch-dryrun").last().map(|v| v["url"].clone()),
            "mock_delta": mock_log().len() - n1}));
    }

    fn list_row_button(list: &gtk::ListBox, idx: usize, label: &str) -> Option<gtk::Button> {
        let mut row = list.first_child();
        for _ in 0..idx {
            row = row.and_then(|r| r.next_sibling());
        }
        let mut stack = vec![row?];
        while let Some(w) = stack.pop() {
            if let Ok(b) = w.clone().downcast::<gtk::Button>() {
                if b.label().map(|l| l == label).unwrap_or(false) {
                    return Some(b);
                }
            }
            let mut ch = w.first_child();
            while let Some(x) = ch {
                stack.push(x.clone());
                ch = x.next_sibling();
            }
        }
        None
    }

    async fn type_into(c: &Ctx, entry: &gtk::Entry, text: &str, what: &str) {
        set_clipboard(c, text).await;
        c.click(entry, what).await;
        sleep(200).await;
        c.key("CTRL+A").await;
        c.key("CTRL+V").await;
        sleep(300).await;
    }

    fn follow_snap(p: &P) -> Value {
        let vids = p.follow_videos.borrow();
        let sorted = vids
            .windows(2)
            .all(|w| w[0].published_unix >= w[1].published_unix);
        let mut ids: Vec<&str> = vids.iter().map(|v| v.video_id.as_str()).collect();
        ids.sort();
        ids.dedup();
        let per: Vec<Value> = p
            .follow_channels
            .borrow()
            .iter()
            .map(|c| {
                json!({"id": c.id, "title": c.title,
            "videos": vids.iter().filter(|v| v.channel_id == c.id).count()})
            })
            .collect();
        json!({"channels": per, "videos": vids.len(), "unique_ids": ids.len(), "sorted_desc": sorted,
            "rows": p.follow_rows.borrow().len(), "status": p.ui.follow_status.label().to_string(),
            "note": p.ui.follow_videos_note.label().to_string(),
            "newest": vids.first().map(|v| json!([v.title, v.channel_title, v.published])),
            "follows_json_exists": Player::follows_file().map(|f| f.exists())})
    }

    /// 0.8 kabulü: iki kamuya açık kanal → açık Yenile (canlı Atom) → yerel filtre → İzle/Play →
    /// Sıraya ekle → CSV içe alma → Çıkar.
    async fn follows_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        sleep(1500).await;
        c.step("açılış", json!({"inet": inet_sockets(), "webkit_procs": webkit_procs().len(), "follow": follow_snap(p)}));
        c.click(&p.ui.follow_toggle, "follow-toggle").await;
        sleep(700).await;
        type_into(
            c,
            &p.ui.follow_entry,
            "https://www.youtube.com/@GoogleDevelopers",
            "follow-entry",
        )
        .await;
        c.key("ENTER").await;
        sleep(400).await;
        let bad = p.ui.follow_status.label().to_string();
        type_into(
            c,
            &p.ui.follow_entry,
            "https://www.youtube.com/channel/UC4QobU6STFB0P71PMvOGN5A",
            "follow-entry",
        )
        .await;
        c.key("ENTER").await;
        sleep(400).await;
        type_into(
            c,
            &p.ui.follow_entry,
            "UC_x5XG1OV2P6uZZ5FSM9Ttw",
            "follow-entry",
        )
        .await;
        c.click(&p.ui.follow_add, "follow-add").await;
        sleep(400).await;
        type_into(
            c,
            &p.ui.follow_entry,
            "youtube.com/channel/UC4QobU6STFB0P71PMvOGN5A/videos",
            "follow-entry",
        )
        .await;
        c.key("ENTER").await;
        sleep(400).await;
        let dup = p.ui.follow_status.label().to_string();
        sleep(1000).await;
        c.step("kanallar-eklendi", json!({"rejected_handle": bad, "duplicate": dup, "inet": inet_sockets(),
            "webkit_procs": webkit_procs().len(), "feed_events": app_log_events(c, "follow-feed").len(), "follow": follow_snap(p)}));
        // Açık Yenile → canlı Atom akışları
        c.click(&p.ui.follow_refresh, "refresh").await;
        for _ in 0..400 {
            if p.ui.follow_status.label().starts_with("Yenilendi") {
                break;
            }
            sleep(100).await;
        }
        sleep(500).await;
        c.step("yenilendi", json!({"follow": follow_snap(p), "feeds": app_log_events(c, "follow-feed"), "errors": app_log_events(c, "follow-feed-error")}));
        c.shot("70-takip-listesi.png");
        // Yerel filtre
        type_into(c, &p.ui.follow_filter, "zoo", "filter").await;
        sleep(500).await;
        let filtered: Vec<String> = p.follow_rows.borrow().iter().map(|r| r.0.clone()).collect();
        c.step("yerel-filtre", json!({"query": "zoo", "rows": filtered, "note": p.ui.follow_videos_note.label().to_string()}));
        c.shot("71-yerel-filtre.png");
        // İzle → resmî panel, gerçek Play
        let wb = p.follow_rows.borrow().first().map(|r| r.1.clone());
        if let Some(b) = wb {
            c.click(&b, "follow-watch").await;
        }
        let ready = wait_web(p, 30, |w| w.ready || w.error.is_some()).await;
        sleep(2500).await;
        if !wait_web(p, 10, |w| w.state == 1).await {
            c.click(&p.ui.web_box, "web-play").await;
        }
        let playing = wait_web(p, 20, |w| w.state == 1).await;
        let t0 = p.web.borrow().as_ref().map(|w| w.t);
        sleep(5000).await;
        let t1 = p.web.borrow().as_ref().map(|w| w.t);
        c.step(
            "izle",
            json!({"ready": ready, "playing": playing, "t0": t0, "t1": t1, "web": web_snapshot(p)}),
        );
        c.shot("72-takipten-oynuyor.png");
        c.click(&p.ui.home, "home").await;
        sleep(2000).await;
        c.step(
            "panel-kapandı",
            json!({"webkit_procs": webkit_procs().len(), "web": web_snapshot(p)}),
        );
        // Filtreyi temizle → başka bir videoyu sıraya ekle (ağ/WebKit yok)
        c.click(&p.ui.follow_filter, "filter").await;
        c.key("CTRL+A").await;
        c.key("BACKSPACE").await;
        sleep(500).await;
        let feeds0 = app_log_events(c, "follow-feed").len();
        let target = p
            .follow_rows
            .borrow()
            .iter()
            .find(|r| r.0 != "jNQXAC9IVRw")
            .map(|r| (r.0.clone(), r.2.clone()));
        if let Some((_, b)) = &target {
            c.click(b, "follow-queue").await;
        }
        sleep(1000).await;
        c.step("sıraya-ekle", json!({"target": target.as_ref().map(|t| t.0.clone()), "queue": p.queue_ids(), "status": p.ui.follow_status.label().to_string(),
            "webkit_procs": webkit_procs().len(), "new_feed_requests": app_log_events(c, "follow-feed").len() - feeds0}));
        // CSV içe alma (sentetik dosya; dosya penceresi yerine aynı içe alma işlevi)
        if let Ok(csv) = std::env::var("YUTUBE_AUTOTEST_CSV") {
            p.follows_import_file(std::path::Path::new(&csv));
            sleep(500).await;
            c.step(
                "csv-içe-alma",
                json!({"status": p.ui.follow_status.label().to_string(), "follow": follow_snap(p)}),
            );
        }
        // Son eklenen kanalı satırındaki Çıkar ile kaldır (gerçek tık)
        let n = p.follow_channels.borrow().len();
        if n > 2 {
            if let Some(b) = list_row_button(&p.ui.follow_chan_list, n - 1, "Çıkar") {
                c.click(&b, "follow-remove").await;
                sleep(600).await;
            }
        }
        c.step("çıkar", json!({"follow": follow_snap(p)}));
    }

    fn mini_snap(p: &P) -> Value {
        let in_mini = p.web.borrow().as_ref().map(|w| {
            w.view
                .parent()
                .map(|x| x == p.ui.mini_box.clone().upcast::<gtk::Widget>())
        });
        json!({"mini_visible": p.ui.mini.is_visible(), "view_in_mini": in_mini, "page": p.ui.stack.visible_child_name().map(|s| s.to_string()),
            "mini_title": p.ui.mini_title.label().to_string(), "web": web_snapshot(p), "queue": p.queue_ids(),
            "webkit_web_procs": webkit_procs().iter().filter(|x| x.contains("WebProcess")).count()})
    }

    /// 0.9: izle → Play → Otomatik sıradaki → Başlangıç (mini sürer) → bitiş → sıradaki aynı oynatıcıda
    /// → Büyüt → tekrar mini → mini Kapat.
    async fn mini_auto_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        yt_enter(
            c,
            "https://youtu.be/jNQXAC9IVRw?t=10\nhttps://youtu.be/M7lc1UVf-VE?t=30",
        )
        .await;
        c.click(&p.ui.yt_queue_add, "queue-add").await;
        sleep(500).await;
        if let Some(w) = queue_row_button(p, 0, "İzle") {
            c.click(&w, "queue-watch-1").await;
        }
        let ready = wait_web(p, 30, |w| w.ready || w.error.is_some()).await;
        sleep(2500).await;
        if !wait_web(p, 10, |w| w.state == 1).await {
            c.click(&p.ui.web_box, "web-play").await;
        }
        let playing = wait_web(p, 20, |w| w.state == 1).await;
        c.click(&p.ui.web_auto, "auto-next").await;
        sleep(300).await;
        c.step("oynuyor", json!({"ready": ready, "playing": playing, "auto": p.ui.web_auto.is_active(), "mini": mini_snap(p)}));
        c.click(&p.ui.home, "home-mini").await;
        sleep(800).await;
        let t0 = p.web.borrow().as_ref().map(|w| w.t);
        sleep(3000).await;
        let t1 = p.web.borrow().as_ref().map(|w| w.t);
        c.step("mini", json!({"t0": t0, "t1": t1, "mini": mini_snap(p)}));
        c.shot("80-mini-oynatici.png");
        let switched = wait_web(p, 40, |w| w.video_id == "M7lc1UVf-VE").await;
        let playing2 = wait_web(p, 20, |w| w.video_id == "M7lc1UVf-VE" && w.state == 1).await;
        let u0 = p.web.borrow().as_ref().map(|w| w.t);
        sleep(4000).await;
        let u1 = p.web.borrow().as_ref().map(|w| w.t);
        c.step("otomatik-sıradaki", json!({"switched": switched, "playing": playing2, "t0": u0, "t1": u1, "status": p.ui.web_status.label().to_string(), "mini": mini_snap(p)}));
        c.shot("81-mini-otomatik-siradaki.png");
        if let Some(b) =
            p.ui.mini
                .last_child()
                .and_then(|bar| list_row_button_w(&bar, "Büyüt"))
        {
            c.click(&b, "mini-expand").await;
        }
        sleep(800).await;
        let v0 = p.web.borrow().as_ref().map(|w| w.t);
        sleep(3000).await;
        let v1 = p.web.borrow().as_ref().map(|w| w.t);
        c.step("büyüt", json!({"t0": v0, "t1": v1, "mini": mini_snap(p)}));
        c.shot("82-buyutuldu.png");
        c.click(&p.ui.home, "home-mini-2").await;
        sleep(800).await;
        if let Some(b) =
            p.ui.mini
                .last_child()
                .and_then(|bar| list_row_button_w(&bar, "Kapat"))
        {
            c.click(&b, "mini-close").await;
        }
        sleep(2000).await;
        c.step(
            "mini-kapat",
            json!({"mini": mini_snap(p), "webkit_procs": webkit_procs().len()}),
        );
    }

    fn list_row_button_w(root: &gtk::Widget, label: &str) -> Option<gtk::Button> {
        let mut stack = vec![root.clone()];
        while let Some(w) = stack.pop() {
            if let Ok(b) = w.clone().downcast::<gtk::Button>() {
                if b.label().map(|l| l == label).unwrap_or(false) {
                    return Some(b);
                }
            }
            let mut ch = w.first_child();
            while let Some(x) = ch {
                stack.push(x.clone());
                ch = x.next_sibling();
            }
        }
        None
    }

    /// Yeniden açılış (aynı durum dizini): takipler ve videolar diskten gelir; ağ yok.
    async fn follows_reopen_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        sleep(3000).await;
        c.step("yeniden-açılış", json!({"inet": inet_sockets(), "webkit_procs": webkit_procs().len(), "follow": follow_snap(p),
            "feed_requests": app_log_events(c, "follow-feed").len()}));
        c.click(&p.ui.follow_toggle, "follow-toggle").await;
        sleep(800).await;
        c.shot("73-yeniden-acilis.png");
    }

    async fn account_unconfigured_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        if !p.ui.yt_reveal.reveals_child() {
            c.click(&p.ui.yt_toggle, "yt-toggle").await;
            sleep(600).await;
        }
        let before = inet_sockets();
        c.click(&p.ui.acct_connect, "connect-unconfigured").await;
        sleep(800).await;
        c.step("yapılandırılmamış", json!({"acct": acct_snap(p), "client_id_env": std::env::var_os("YUTUBE_GOOGLE_OAUTH_CLIENT_ID").is_some(),
            "inet_before": before, "inet_after": inet_sockets(), "launches": launches(c)}));
        c.shot("56-yapilandirilmamis.png");
    }

    async fn embed_noref_flow(c: &Ctx) {
        let p = &c.p;
        c.setup_window().await;
        yt_enter(c, "https://www.youtube.com/watch?v=jNQXAC9IVRw").await;
        c.click(&p.ui.yt_watch, "yt-watch-noref").await;
        let err = wait_web(p, 30, |w| w.error.is_some() || w.ready).await;
        sleep(4000).await;
        c.step("referer-yok", json!({"settled": err, "web": web_snapshot(p), "status": p.ui.web_status.label().to_string()}));
        c.shot("13-web-153.png");
    }

    async fn fallback_flow(c: &Ctx) {
        // YUTUBE_HW_PATH=gl: NVDEC GL yolu bu makinede ilk kareyi vermiyor → gerçek fallback.
        let p = &c.p;
        c.setup_window().await;
        let files: Vec<(String, gtk::Button)> = p.ui.sample_buttons.clone();
        for (f, b) in files {
            c.click(&b, "sample").await;
            let ok = c.wait_playing(15).await;
            sleep(1500).await;
            c.step(
                "fallback-oynat",
                json!({"file": f, "playing": ok, "pos": p.position()}),
            );
            c.key("SPACE").await;
            let paused = c.wait_state(gst::State::Paused, 3).await;
            c.key("RIGHT").await;
            sleep(1500).await;
            c.step(
                "fallback-duraklat-seek",
                json!({"paused": paused, "pos": p.position()}),
            );
            c.key("SPACE").await;
            let mut eos = false;
            for _ in 0..120 {
                sleep(100).await;
                if p.s.borrow().eos {
                    eos = true;
                    break;
                }
            }
            c.step("fallback-eos", json!({"eos": eos}));
            c.click(&p.ui.home, "home").await;
            sleep(800).await;
        }
    }
}

pub fn run() -> glib::ExitCode {
    // NVIDIA donanım çözücüleri, aynı öncelikteki yazılım çözücülerin (libvpx vp9dec) önüne geçer.
    // Ortam değişkeni WebKit'in web süreçlerine de geçer (YouTube oynatması GStreamer ile çözülür).
    // Kullanıcı kendi değerini verdiyse ona dokunulmaz.
    if std::env::var_os("GST_PLUGIN_FEATURE_RANK").is_none() {
        // Tek iş parçacıklı açılış anı: başka iş parçacığı henüz yok.
        #[allow(unused_unsafe)]
        unsafe {
            std::env::set_var(
                "GST_PLUGIN_FEATURE_RANK",
                "nvvp9dec:MAX,nvav1dec:MAX,nvh264dec:MAX,nvh265dec:MAX",
            );
        }
    }
    // RK3588 RGA çözücüsü (yutubemppdec) kareyi <video> öğesinin ekrandaki boyutuna ölçekler;
    // boyut bu dosyadan okunur. Dizin web sürecinin korumalı alanına salt okunur eklenir.
    if std::env::var_os("YUTUBE_VIDEO_BOX").is_none() {
        let dir = glib::user_runtime_dir().join(format!("yutube-vbox-{}", std::process::id()));
        use std::os::unix::fs::DirBuilderExt;
        if std::fs::DirBuilder::new().mode(0o700).create(&dir).is_ok() || dir.is_dir() {
            #[allow(unused_unsafe)]
            unsafe {
                std::env::set_var("YUTUBE_VIDEO_BOX", dir.join("box"));
            }
        }
    }
    // Video plane (YUTUBE_PLANE=1): WebKit's video sink is ours (westerossink), frames go to a
    // plane under the page (plane.rs). The socket sits in the sandboxed directory above.
    if std::env::var("YUTUBE_PLANE").as_deref() == Ok("1") && std::env::var_os("YUTUBE_PLANE_SOCK").is_none() {
        if let Some(d) = std::env::var_os("YUTUBE_VIDEO_BOX").and_then(|b| PathBuf::from(b).parent().map(|d| d.to_path_buf())) {
            #[allow(unused_unsafe)]
            unsafe {
                std::env::set_var("YUTUBE_PLANE_SOCK", d.join("plane.sock"));
                std::env::set_var("WEBKIT_GST_CUSTOM_VIDEO_SINK", "westerossink");
                // The plane sink takes 8-bit NV12/NV16: MPP gives 10-bit streams as 8-bit.
                std::env::set_var("GST_MPP_DEC_DISABLE_NV12_10", "1");
            }
        }
    }
    // libyutube-noopaque.so is for this process only (plane.rs); WebKit's processes do not
    // inherit it.
    if std::env::var("LD_PRELOAD").is_ok_and(|v| v.contains("libyutube-noopaque")) {
        #[allow(unused_unsafe)]
        unsafe {
            std::env::remove_var("LD_PRELOAD");
        }
    }
    gst::init().expect("gst init");
    plane::start();
    let initial = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(move |app| build_ui(app, initial.clone()));
    app.run_with_args::<&str>(&[])
}

#[cfg(test)]
mod tests {
    use super::{meta_line, stats_text, watch_sidebar_width};

    #[test]
    fn watch_sidebar_as_youtube_sizes_it() {
        // The reference recording: a 2560 CSS px window, sidebar measured about 692.
        assert_eq!(watch_sidebar_width(2560, 1440), 700);
        assert_eq!(watch_sidebar_width(1920, 1080), 528);
        assert_eq!(watch_sidebar_width(1280, 720), 352);
        assert_eq!(watch_sidebar_width(900, 600), 402);
    }

    #[test]
    fn card_stats_as_youtube_writes_them() {
        assert_eq!(
            stats_text(Some("287 B görüntüleme"), Some("10 ay önce")),
            "▷ 287 B  10 ay önce"
        );
        assert_eq!(stats_text(Some("1,2 Mn görüntülenme"), None), "▷ 1,2 Mn");
        // A text without the known word is kept as sent; nothing is made up.
        assert_eq!(stats_text(Some("İzlenme yok"), None), "İzlenme yok");
        assert_eq!(stats_text(None, Some("2 gün önce")), "2 gün önce");
        assert_eq!(stats_text(None, None), "");
        assert_eq!(meta_line("sakamoto films", "▷ 287 B"), "sakamoto films   ▷ 287 B");
        assert_eq!(meta_line("", ""), "");
    }
}
