//! Google hesabı (OAuth 2.0 masaüstü uygulaması akışı) ve YouTube Data API v3 okuma çağrıları.
//! Saf mantık: PKCE, state, adres kurma, callback ayrıştırma, yanıt ayrıştırma. Ağ ve arayüz
//! desktop.rs'de. Başvuru:
//!   https://developers.google.com/identity/protocols/oauth2/native-app
//!   https://developers.google.com/youtube/data/reference/rest/v3/subscriptions/list
//!   https://developers.google.com/youtube/data/reference/rest/v3/channels/list
//!   https://developers.google.com/youtube/data/reference/rest/v3/playlistItems/list
use gtk::glib;
use serde_json::Value;

use super::search::{plain, Hit};
use super::youtube;

/// İstenen kapsam: YouTube hesabını yönetme (yorum okuma/yazma, beğeni, abonelik). Kullanıcı açıkça seçti.
pub const SCOPE: &str = "https://www.googleapis.com/auth/youtube.force-ssl";
/// Eski kayıtlı oturumlar salt okuma kapsamıyla gelebilir; kabul edilir ama yazma yapılamaz.
pub const READ_SCOPE: &str = "https://www.googleapis.com/auth/youtube.readonly";
fn write_scope(s: &str) -> bool {
    s == SCOPE || s == "https://www.googleapis.com/auth/youtube"
}
/// Kullanıcının tarayıcıda izin vermesi için bekleme süresi; sonra dinleyici kapanır.
pub const CALLBACK_TIMEOUT_S: u32 = 180;
pub const HTTP_TIMEOUT_S: u32 = 15;
pub const CALLBACK_PATH: &str = "/";

/// Üretim uçları. Kontrollü test uçları yalnız `test-transport` özelliğiyle derlenen test
/// ikilisinde vardır (normal ürün ikilisinde kod yolu yoktur).
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub auth: String,
    pub token: String,
    /// TV ve sınırlı girişli cihaz akışı (RFC 8628): kod isteği.
    pub device: String,
    pub api: String,
    pub controlled: bool,
}

impl Endpoints {
    pub fn production() -> Self {
        Endpoints {
            auth: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token: "https://oauth2.googleapis.com/token".into(),
            device: "https://oauth2.googleapis.com/device/code".into(),
            api: "https://www.googleapis.com/youtube/v3".into(),
            controlled: false,
        }
    }

    #[cfg(feature = "test-transport")]
    pub fn controlled(base: &str) -> Self {
        let b = base.trim_end_matches('/');
        Endpoints {
            auth: format!("{b}/o/oauth2/v2/auth"),
            token: format!("{b}/token"),
            device: format!("{b}/device/code"),
            api: format!("{b}/youtube/v3"),
            controlled: true,
        }
    }
}

/// Geliştiriciye ait istemci yapılandırması (ortamdan). Secret, Google'ın masaüstü istemcilerinde
/// gizli sayılmaz ama yine de loglanmaz; yoksa token isteğinde gönderilmez.
#[derive(Clone)]
pub struct ClientConfig {
    pub client_id: String,
    pub client_secret: Option<String>,
}

impl ClientConfig {
    pub fn from_env() -> Option<Self> {
        let id = std::env::var("YUTUBE_GOOGLE_OAUTH_CLIENT_ID").ok()?;
        let id = id.trim().to_string();
        if id.is_empty() {
            return None;
        }
        let secret = std::env::var("YUTUBE_GOOGLE_OAUTH_CLIENT_SECRET")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Some(ClientConfig {
            client_id: id,
            client_secret: secret,
        })
    }
}

/// Çekirdeğin CSPRNG'si (getrandom(2)); kısa okuma ve EINTR ele alınır.
pub fn random_bytes(n: usize) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; n];
    let mut off = 0;
    while off < n {
        let r = unsafe { libc::getrandom(buf[off..].as_mut_ptr().cast(), n - off, 0) };
        if r < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("güvenli rastgele sayı alınamadı: {e}"));
        }
        off += r as usize;
    }
    Ok(buf)
}

pub fn b64url(data: &[u8]) -> String {
    glib::base64_encode(data)
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

/// RFC 7636: code_challenge = BASE64URL(SHA256(ASCII(code_verifier))).
pub fn pkce_challenge(verifier: &str) -> String {
    let hex = glib::compute_checksum_for_data(glib::ChecksumType::Sha256, verifier.as_bytes())
        .map(|g| g.to_string())
        .unwrap_or_default();
    let bytes: Vec<u8> = (0..hex.len() / 2)
        .filter_map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok())
        .collect();
    b64url(&bytes)
}

/// Tek bir bağlanma denemesinin sırları (yalnız RAM; loglanmaz).
pub struct Attempt {
    pub state: String,
    pub verifier: String,
}

impl Attempt {
    pub fn new() -> Result<Self, String> {
        Ok(Attempt {
            state: b64url(&random_bytes(32)?),
            verifier: b64url(&random_bytes(32)?),
        })
    }
}

fn enc(s: &str) -> String {
    glib::Uri::escape_string(s, None, false).to_string()
}

/// Belgedeki loopback biçimi birebir: `http://127.0.0.1:port` (yol yok). Tarayıcı isteği "/" yoluna gelir.
pub fn redirect_uri(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// Kullanıcının Google hesabındaki üçüncü taraf erişim ayarları (native-app belgesindeki "Account Settings").
/// Doğrudan revoke uç noktası bilinçli olarak kullanılmaz: belgeye göre proje için verilen tüm
/// kapsamları ve projedeki tüm istemcilerin token'larını geçersiz kılar.
pub const GOOGLE_PERMISSIONS_URL: &str = "https://myaccount.google.com/permissions";

pub fn auth_url(ep: &Endpoints, client_id: &str, redirect: &str, a: &Attempt) -> String {
    format!(
        "{}?client_id={}&redirect_uri={}&response_type=code&scope={}&code_challenge={}&code_challenge_method=S256&state={}",
        ep.auth,
        enc(client_id),
        enc(redirect),
        enc(SCOPE),
        pkce_challenge(&a.verifier),
        enc(&a.state)
    ) + "&access_type=offline"
}

/// Kayıtlı oturumu yenileme isteği gövdesi (grant_type=refresh_token).
pub fn refresh_form(cfg: &ClientConfig, refresh: &str) -> String {
    let mut f = format!(
        "client_id={}&grant_type=refresh_token&refresh_token={}",
        enc(&cfg.client_id),
        enc(refresh)
    );
    if let Some(s) = &cfg.client_secret {
        f += &format!("&client_secret={}", enc(s));
    }
    f
}

pub fn token_form(cfg: &ClientConfig, code: &str, verifier: &str, redirect: &str) -> String {
    let mut f = format!(
        "code={}&client_id={}&redirect_uri={}&grant_type=authorization_code&code_verifier={}",
        enc(code),
        enc(&cfg.client_id),
        enc(redirect),
        enc(verifier)
    );
    if let Some(s) = &cfg.client_secret {
        f += &format!("&client_secret={}", enc(s));
    }
    f
}

/// TV akışının kapsamı. Google'ın sınırlı girişli cihaz akışında izin verdiği YouTube kapsamları
/// `youtube` ve `youtube.readonly`'dir (youtube.force-ssl değil); `youtube` yazma kapsamıdır.
pub const TV_SCOPE: &str = "https://www.googleapis.com/auth/youtube";

/// Cihaz kodu isteği gövdesi (client_id + scope).
pub fn device_form(cfg: &ClientConfig) -> String {
    format!("client_id={}&scope={}", enc(&cfg.client_id), enc(TV_SCOPE))
}

/// Cihaz kodu yanıtı. device_code gizli tutulur (loglanmaz).
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_url: String,
    pub expires_in_s: i64,
    pub interval_s: u32,
}

impl std::fmt::Debug for DeviceCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "DeviceCode(<gizli>, {}, {})",
            self.user_code, self.verification_url
        )
    }
}

pub fn parse_device_code(status: u32, body: &[u8]) -> Result<DeviceCode, String> {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if status != 200 {
        let e = v["error"].as_str().unwrap_or("");
        let human = match e {
            "invalid_client" | "unauthorized_client" => {
                "uygulama kimliği TV girişi için uygun değil (TVs and Limited Input devices istemcisi gerekir)"
            }
            "invalid_scope" => "YouTube izni bu giriş türünde istenemedi",
            _ => "giriş kodu alınamadı",
        };
        return Err(format!(
            "Oturum açılamadı: {human} (HTTP {status}{})",
            if e.is_empty() {
                String::new()
            } else {
                format!(" {e}")
            }
        ));
    }
    let device_code = v["device_code"].as_str().unwrap_or("").to_string();
    let user_code = v["user_code"].as_str().unwrap_or("").to_string();
    let url = v["verification_url"]
        .as_str()
        .or_else(|| v["verification_uri"].as_str())
        .unwrap_or("")
        .to_string();
    // Kullanıcıya gösterilecek değerler kısa ve düz olmalı; yalnız Google adresi kabul edilir.
    let url_ok = url.starts_with("https://www.google.com/device")
        || url.starts_with("https://google.com/device");
    let code_ok = !user_code.is_empty()
        && user_code.len() <= 32
        && user_code
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-');
    if device_code.is_empty() || device_code.len() > 2048 || !code_ok || !url_ok {
        return Err("Oturum açılamadı: giriş kodu yanıtı anlaşılamadı".into());
    }
    Ok(DeviceCode {
        device_code,
        user_code,
        verification_url: url,
        expires_in_s: v["expires_in"].as_i64().unwrap_or(1800).clamp(60, 3600),
        interval_s: v["interval"].as_u64().unwrap_or(5).clamp(1, 60) as u32,
    })
}

/// Yoklama isteği gövdesi.
pub fn device_token_form(cfg: &ClientConfig, device_code: &str) -> String {
    let mut f = format!(
        "client_id={}&device_code={}&grant_type={}",
        enc(&cfg.client_id),
        enc(device_code),
        enc("urn:ietf:params:oauth:grant-type:device_code")
    );
    if let Some(s) = &cfg.client_secret {
        f += &format!("&client_secret={}", enc(s));
    }
    f
}

#[derive(Debug)]
pub enum DevicePoll {
    /// Kullanıcı henüz kodu girmedi.
    Pending,
    /// Google daha seyrek sormamızı istedi.
    SlowDown,
    Token(Token),
    Fail(String),
}

pub fn parse_device_poll(status: u32, body: &[u8]) -> DevicePoll {
    if status != 200 {
        let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        match v["error"].as_str().unwrap_or("") {
            "authorization_pending" => return DevicePoll::Pending,
            "slow_down" => return DevicePoll::SlowDown,
            "access_denied" => return DevicePoll::Fail("Oturum açılamadı: izin verilmedi.".into()),
            "expired_token" => {
                return DevicePoll::Fail(
                    "Oturum açılamadı: kodun süresi doldu; yeniden deneyin.".into(),
                )
            }
            _ => {}
        }
    }
    match parse_token(status, body) {
        Ok(t) => DevicePoll::Token(t),
        Err(e) => DevicePoll::Fail(e),
    }
}

#[derive(Debug, PartialEq)]
pub enum Callback {
    Code(String),
    Denied(String),
    BadState,
    MissingState,
    Malformed(&'static str),
}

/// Ham sorgudan callback ayrıştırma. Yinelenen parametre, eksik/yanlış state reddedilir.
/// state karşılaştırması sabit zamanlıdır.
pub fn parse_callback(path: &str, raw_query: Option<&str>, expected_state: &str) -> Callback {
    if path != CALLBACK_PATH {
        return Callback::Malformed("yol eşleşmiyor");
    }
    let mut seen: Vec<(String, String)> = vec![];
    for kv in raw_query.unwrap_or("").split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        let dec = |x: &str| {
            glib::Uri::unescape_string(x.replace('+', " ").as_str(), None::<&str>)
                .map(|g| g.to_string())
        };
        let (Some(k), Some(v)) = (dec(k), dec(v)) else {
            return Callback::Malformed("kodlama bozuk");
        };
        if seen.iter().any(|(sk, _)| *sk == k) {
            return Callback::Malformed("yinelenen parametre");
        }
        seen.push((k, v));
    }
    let get = |k: &str| seen.iter().find(|(sk, _)| sk == k).map(|(_, v)| v.clone());
    let Some(state) = get("state") else {
        return Callback::MissingState;
    };
    let (a, b) = (state.as_bytes(), expected_state.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u8;
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    if diff != 0 || expected_state.is_empty() {
        return Callback::BadState;
    }
    if let Some(e) = get("error") {
        return Callback::Denied(plain(&e).chars().take(60).collect());
    }
    match get("code") {
        Some(c) if !c.is_empty() && c.len() < 2048 => Callback::Code(c),
        _ => Callback::Malformed("code yok"),
    }
}

/// Debug çıktısı token'ı göstermez.
impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Token(<gizli>, {} sn)", self.expires_in_s)
    }
}

pub struct Token {
    pub access: String,
    pub expires_in_s: i64,
    /// Yalnız ilk kod değişiminde (ve bazen yenilemede) gelir; loglanmaz.
    pub refresh: Option<String>,
    /// Yazma kapsamı verildi mi (yorum, beğeni, abonelik).
    pub write: bool,
}

pub fn parse_token(status: u32, body: &[u8]) -> Result<Token, String> {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if status != 200 {
        let e = v["error"].as_str().unwrap_or("");
        let human = match e {
            "invalid_grant" => "yetki kodu geçersiz ya da süresi dolmuş",
            "invalid_client" | "unauthorized_client" => {
                "uygulama kimliği Google tarafından reddedildi"
            }
            "access_denied" => "izin verilmedi",
            _ => "token alınamadı",
        };
        return Err(format!(
            "Bağlantı başarısız: {human} (HTTP {status}{})",
            if e.is_empty() {
                String::new()
            } else {
                format!(" {e}")
            }
        ));
    }
    let access = v["access_token"].as_str().unwrap_or("").to_string();
    let ty = v["token_type"].as_str().unwrap_or("");
    if access.is_empty() || !ty.eq_ignore_ascii_case("bearer") {
        return Err("Bağlantı başarısız: token yanıtı anlaşılamadı".into());
    }
    let scope_ok = v["scope"]
        .as_str()
        .map(|s| s.split(' ').any(|x| x == READ_SCOPE || write_scope(x)))
        .unwrap_or(true);
    if !scope_ok {
        return Err("Bağlantı başarısız: YouTube izni verilmedi".into());
    }
    Ok(Token {
        access,
        expires_in_s: v["expires_in"].as_i64().unwrap_or(3600).clamp(60, 86_400),
        write: v["scope"]
            .as_str()
            .map(|s| s.split(' ').any(write_scope))
            .unwrap_or(false),
        refresh: v["refresh_token"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() < 2048)
            .map(String::from),
    })
}

/// Data API hatası: 401 → oturum bitti, diğerleri okunur mesaj.
#[derive(Debug, PartialEq)]
pub enum ApiError {
    Expired,
    Other(String),
}

fn api_error(status: u32, v: &Value) -> ApiError {
    if status == 401 {
        return ApiError::Expired;
    }
    let reason = v["error"]["errors"][0]["reason"].as_str().unwrap_or("");
    let human = match reason {
        "quotaExceeded" | "rateLimitExceeded" => "API kotası aşıldı".to_string(),
        "commentsDisabled" => "bu videoda yorumlar kapalı".to_string(),
        "subscriptionForbidden" => "abonelik listesi gizli ya da erişilemiyor".to_string(),
        "insufficientPermissions" | "forbidden" => "izin yetersiz".to_string(),
        "accessNotConfigured" => "projede YouTube Data API etkin değil".to_string(),
        _ => plain(v["error"]["message"].as_str().unwrap_or("sunucu hatası")),
    };
    ApiError::Other(format!(
        "{human} (HTTP {status}{})",
        if reason.is_empty() {
            String::new()
        } else {
            format!(" {reason}")
        }
    ))
}

#[derive(Debug, Clone)]
pub struct Sub {
    pub channel_id: String,
    pub title: String,
    /// Kanal resmi (yalnız yt3.ggpht.com / yt3.googleusercontent.com https adresi).
    pub thumb: String,
}

/// Kanal resmi adresi: yalnız YouTube'un resim alanları.
pub fn avatar_ok(u: &str) -> bool {
    u.starts_with("https://yt3.ggpht.com/") || u.starts_with("https://yt3.googleusercontent.com/")
}

pub fn me_url(ep: &Endpoints) -> String {
    format!("{}/channels?part=snippet&mine=true", ep.api)
}

/// (kanal adı, @adı, resim)
pub fn parse_me(status: u32, body: &[u8]) -> Result<(String, String, String), ApiError> {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if status != 200 {
        return Err(api_error(status, &v));
    }
    let sn = &v["items"][0]["snippet"];
    let thumb = sn["thumbnails"]["default"]["url"].as_str().unwrap_or("");
    Ok((
        plain(sn["title"].as_str().unwrap_or("")),
        plain(sn["customUrl"].as_str().unwrap_or("")),
        if avatar_ok(thumb) {
            thumb.to_string()
        } else {
            String::new()
        },
    ))
}

pub fn valid_channel_id(id: &str) -> bool {
    id.len() == 24
        && id.starts_with("UC")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_playlist_id(id: &str) -> bool {
    (10..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn subscriptions_url(ep: &Endpoints, page: Option<&str>) -> String {
    let mut u = format!(
        "{}/subscriptions?part=snippet&mine=true&maxResults=50&order=alphabetical",
        ep.api
    );
    if let Some(p) = page {
        u += &format!("&pageToken={}", enc(p));
    }
    u
}

pub fn channels_url(ep: &Endpoints, channel_id: &str) -> String {
    format!(
        "{}/channels?part=contentDetails&id={}",
        ep.api,
        enc(channel_id)
    )
}

pub fn playlist_items_url(ep: &Endpoints, playlist_id: &str) -> String {
    format!(
        "{}/playlistItems?part=snippet&maxResults=25&playlistId={}",
        ep.api,
        enc(playlist_id)
    )
}

/// Bir yorum dizisinin üst yorumu (commentThreads.list, düz metin).
#[derive(Debug, Clone)]
pub struct Comment {
    pub author: String,
    pub text: String,
    pub likes: u64,
    pub replies: u64,
}

pub fn comments_url(ep: &Endpoints, video_id: &str) -> String {
    format!(
        "{}/commentThreads?part=snippet&maxResults=20&order=relevance&textFormat=plainText&videoId={}",
        ep.api,
        enc(video_id)
    )
}

/// (yorumlar, atlanan). Metin 1000 karakterle sınırlanır.
pub fn parse_comments(status: u32, body: &[u8]) -> Result<(Vec<Comment>, usize), ApiError> {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if status != 200 {
        return Err(api_error(status, &v));
    }
    let Some(items) = v["items"].as_array() else {
        return Err(ApiError::Other("yorum yanıtı anlaşılamadı".into()));
    };
    let (mut out, mut bad) = (vec![], 0);
    for it in items {
        let top = &it["snippet"]["topLevelComment"]["snippet"];
        match top["textDisplay"].as_str().or(top["textOriginal"].as_str()) {
            Some(t) if !t.trim().is_empty() => out.push(Comment {
                author: plain(top["authorDisplayName"].as_str().unwrap_or("")),
                text: t.trim().chars().take(1000).collect(),
                likes: top["likeCount"].as_u64().unwrap_or(0),
                replies: it["snippet"]["totalReplyCount"].as_u64().unwrap_or(0),
            }),
            _ => bad += 1,
        }
    }
    Ok((out, bad))
}

// ---- İzleme sayfası: video bilgisi ve hesaba yazan işlemler (youtube.force-ssl) ----

/// Abonelik / liste öğesi kimliği: URL'ye girmeden önce karakter kümesi denetimi.
pub fn valid_resource_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

#[derive(Debug, Clone, Default)]
pub struct VideoInfo {
    pub title: String,
    pub channel_id: String,
    pub channel_title: String,
    pub likes: Option<u64>,
    pub views: Option<u64>,
    /// none | live | upcoming
    pub live: String,
    pub description: String,
}

pub fn video_info_url(ep: &Endpoints, id: &str) -> String {
    format!("{}/videos?part=snippet,statistics&id={}", ep.api, enc(id))
}

pub fn parse_video_info(status: u32, body: &[u8], id: &str) -> Result<VideoInfo, ApiError> {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if status != 200 {
        return Err(api_error(status, &v));
    }
    let it = v["items"]
        .as_array()
        .and_then(|a| a.iter().find(|i| i["id"].as_str() == Some(id)))
        .ok_or_else(|| ApiError::Other("video bulunamadı ya da erişilemiyor".into()))?;
    let sn = &it["snippet"];
    let cid = sn["channelId"].as_str().unwrap_or("");
    let num = |k: &str| {
        it["statistics"][k]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .or(it["statistics"][k].as_u64())
    };
    Ok(VideoInfo {
        title: plain(sn["title"].as_str().unwrap_or("")),
        channel_id: if valid_channel_id(cid) {
            cid.into()
        } else {
            String::new()
        },
        channel_title: plain(sn["channelTitle"].as_str().unwrap_or("")),
        likes: num("likeCount"),
        views: num("viewCount"),
        live: sn["liveBroadcastContent"]
            .as_str()
            .unwrap_or("none")
            .to_string(),
        description: sn["description"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(5000)
            .collect(),
    })
}

pub fn rating_url(ep: &Endpoints, id: &str) -> String {
    format!("{}/videos/getRating?id={}", ep.api, enc(id))
}

/// like | dislike | none (bilinmeyen değer none sayılır).
pub fn parse_rating(status: u32, body: &[u8], id: &str) -> Result<String, ApiError> {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if status != 200 {
        return Err(api_error(status, &v));
    }
    let r = v["items"]
        .as_array()
        .and_then(|a| a.iter().find(|i| i["videoId"].as_str() == Some(id)))
        .and_then(|i| i["rating"].as_str())
        .unwrap_or("none");
    Ok(match r {
        "like" | "dislike" => r.to_string(),
        _ => "none".to_string(),
    })
}

/// rating: like | dislike | none
pub fn rate_url(ep: &Endpoints, id: &str, rating: &str) -> String {
    let r = match rating {
        "like" | "dislike" => rating,
        _ => "none",
    };
    format!("{}/videos/rate?id={}&rating={}", ep.api, enc(id), r)
}

pub fn channel_info_url(ep: &Endpoints, channel_id: &str) -> String {
    format!(
        "{}/channels?part=snippet,statistics&id={}",
        ep.api,
        enc(channel_id)
    )
}

/// (kanal resmi, abone sayısı; gizliyse None)
pub fn parse_channel_info(status: u32, body: &[u8]) -> Result<(String, Option<u64>), ApiError> {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if status != 200 {
        return Err(api_error(status, &v));
    }
    let it = &v["items"][0];
    let thumb = it["snippet"]["thumbnails"]["default"]["url"]
        .as_str()
        .unwrap_or("");
    let subs = if it["statistics"]["hiddenSubscriberCount"].as_bool() == Some(true) {
        None
    } else {
        it["statistics"]["subscriberCount"]
            .as_str()
            .and_then(|s| s.parse().ok())
    };
    Ok((
        if avatar_ok(thumb) {
            thumb.to_string()
        } else {
            String::new()
        },
        subs,
    ))
}

pub fn sub_check_url(ep: &Endpoints, channel_id: &str) -> String {
    format!(
        "{}/subscriptions?part=id&mine=true&forChannelId={}",
        ep.api,
        enc(channel_id)
    )
}

/// Bu kanala abonelik varsa abonelik kimliği.
pub fn parse_id_list(status: u32, body: &[u8]) -> Result<Option<String>, ApiError> {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if status != 200 {
        return Err(api_error(status, &v));
    }
    Ok(v["items"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|i| i["id"].as_str())
        .filter(|s| valid_resource_id(s))
        .map(String::from))
}

pub fn sub_insert(ep: &Endpoints, channel_id: &str) -> (String, String) {
    (
        format!("{}/subscriptions?part=snippet", ep.api),
        serde_json::json!({"snippet": {"resourceId": {"kind": "youtube#channel", "channelId": channel_id}}})
            .to_string(),
    )
}

pub fn sub_delete_url(ep: &Endpoints, sub_id: &str) -> String {
    format!("{}/subscriptions?id={}", ep.api, enc(sub_id))
}

pub fn pl_member_url(ep: &Endpoints, playlist_id: &str, video_id: &str) -> String {
    format!(
        "{}/playlistItems?part=id&maxResults=1&playlistId={}&videoId={}",
        ep.api,
        enc(playlist_id),
        enc(video_id)
    )
}

pub fn pl_insert(ep: &Endpoints, playlist_id: &str, video_id: &str) -> (String, String) {
    (
        format!("{}/playlistItems?part=snippet", ep.api),
        serde_json::json!({"snippet": {"playlistId": playlist_id,
            "resourceId": {"kind": "youtube#video", "videoId": video_id}}})
        .to_string(),
    )
}

pub fn pl_delete_url(ep: &Endpoints, item_id: &str) -> String {
    format!("{}/playlistItems?id={}", ep.api, enc(item_id))
}

pub const MAX_COMMENT_CHARS: usize = 10_000;

pub fn comment_insert(ep: &Endpoints, video_id: &str, text: &str) -> (String, String) {
    (
        format!("{}/commentThreads?part=snippet", ep.api),
        serde_json::json!({"snippet": {"videoId": video_id,
            "topLevelComment": {"snippet": {"textOriginal": text}}}})
        .to_string(),
    )
}

/// Yazma yanıtı: 200/204 başarı; 0 → bağlantı hatası; diğerleri API hatası.
pub fn parse_write(status: u32, body: &[u8]) -> Result<Value, ApiError> {
    if status == 0 {
        return Err(ApiError::Other("bağlantı hatası".into()));
    }
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if status == 200 || status == 204 {
        Ok(v)
    } else {
        Err(api_error(status, &v))
    }
}

/// Kart ayrıntıları (videos.list: süre, görüntülenme, yayın zamanı, canlı).
#[derive(Debug, Clone)]
pub struct Detail {
    pub id: String,
    pub duration_s: Option<u64>,
    pub views: Option<u64>,
    pub published: String,
    pub live: String,
}

pub fn details_url(ep: &Endpoints, ids: &[String]) -> String {
    let ids: Vec<String> = ids.iter().take(50).map(|i| enc(i)).collect();
    format!(
        "{}/videos?part=contentDetails,statistics,snippet&maxResults=50&id={}",
        ep.api,
        ids.join(",")
    )
}

/// ISO 8601 süre (PT1H2M3S, P1DT2H) → saniye.
pub fn iso_duration(s: &str) -> Option<u64> {
    let s = s.strip_prefix('P')?;
    let (days, time) = match s.split_once('T') {
        Some((d, t)) => (d, t),
        None => (s, ""),
    };
    let mut total = 0u64;
    if !days.is_empty() {
        total += days.strip_suffix('D')?.parse::<u64>().ok()? * 86_400;
    }
    let mut num = String::new();
    for c in time.chars() {
        if c.is_ascii_digit() {
            num.push(c);
        } else {
            let n: u64 = num.parse().ok()?;
            num.clear();
            total += n * match c {
                'H' => 3600,
                'M' => 60,
                'S' => 1,
                _ => return None,
            };
        }
    }
    num.is_empty().then_some(total)
}

pub fn parse_details(status: u32, body: &[u8]) -> Result<Vec<Detail>, ApiError> {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if status != 200 {
        return Err(api_error(status, &v));
    }
    Ok(v["items"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|it| {
                    let id = it["id"].as_str()?.to_string();
                    let views = it["statistics"]["viewCount"]
                        .as_str()
                        .and_then(|s| s.parse().ok());
                    Some(Detail {
                        id,
                        duration_s: it["contentDetails"]["duration"]
                            .as_str()
                            .and_then(iso_duration),
                        views,
                        published: it["snippet"]["publishedAt"]
                            .as_str()
                            .unwrap_or("")
                            .to_string(),
                        live: it["snippet"]["liveBroadcastContent"]
                            .as_str()
                            .unwrap_or("none")
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default())
}

pub fn fmt_duration(s: u64) -> String {
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m}:{sec:02}")
    }
}

/// "3 gün önce" (YouTube'un Türkçe biçimi).
pub fn ago(published_unix: i64, now_unix: i64) -> String {
    let d = (now_unix - published_unix).max(0);
    let (n, u) = match d {
        0..=59 => (d, "saniye"),
        60..=3599 => (d / 60, "dakika"),
        3600..=86_399 => (d / 3600, "saat"),
        86_400..=604_799 => (d / 86_400, "gün"),
        604_800..=2_591_999 => (d / 604_800, "hafta"),
        2_592_000..=31_535_999 => (d / 2_592_000, "ay"),
        _ => (d / 31_536_000, "yıl"),
    };
    format!("{n} {u} önce")
}

/// Kullanıcının kendi oynatma listesi (playlists.list mine=true).
#[derive(Debug, Clone)]
pub struct MyList {
    pub id: String,
    pub title: String,
    pub count: u64,
}

pub fn my_channel_url(ep: &Endpoints) -> String {
    format!("{}/channels?part=contentDetails&mine=true", ep.api)
}

pub fn my_playlists_url(ep: &Endpoints) -> String {
    format!(
        "{}/playlists?part=snippet,contentDetails&mine=true&maxResults=50",
        ep.api
    )
}

/// channels.list(mine) → beğenilen videolar listesi kimliği (yoksa None).
pub fn parse_likes_playlist(status: u32, body: &[u8]) -> Result<Option<String>, ApiError> {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if status != 200 {
        return Err(api_error(status, &v));
    }
    Ok(v["items"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|i| i["contentDetails"]["relatedPlaylists"]["likes"].as_str())
        // Kendi hesabında Google beğenilenleri kısa "LL" kimliğiyle verir.
        .filter(|p| *p == "LL" || valid_playlist_id(p))
        .map(String::from))
}

/// (listeler, atlanan)
pub fn parse_my_playlists(status: u32, body: &[u8]) -> Result<(Vec<MyList>, usize), ApiError> {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if status != 200 {
        return Err(api_error(status, &v));
    }
    let Some(items) = v["items"].as_array() else {
        return Err(ApiError::Other("liste yanıtı anlaşılamadı".into()));
    };
    let (mut out, mut bad) = (vec![], 0);
    for it in items {
        let id = it["id"].as_str().unwrap_or("");
        if valid_playlist_id(id) && it["kind"].as_str() == Some("youtube#playlist") {
            out.push(MyList {
                id: id.into(),
                title: plain(it["snippet"]["title"].as_str().unwrap_or("(adsız liste)")),
                count: it["contentDetails"]["itemCount"].as_u64().unwrap_or(0),
            });
        } else {
            bad += 1;
        }
    }
    Ok((out, bad))
}

/// (abonelikler, sonraki sayfa, atlanan)
pub fn parse_subscriptions(
    status: u32,
    body: &[u8],
) -> Result<(Vec<Sub>, Option<String>, usize), ApiError> {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if status != 200 {
        return Err(api_error(status, &v));
    }
    let Some(items) = v["items"].as_array() else {
        return Err(ApiError::Other("abonelik yanıtı anlaşılamadı".into()));
    };
    let (mut out, mut bad) = (vec![], 0);
    for it in items {
        let id = it["snippet"]["resourceId"]["channelId"]
            .as_str()
            .unwrap_or("");
        if valid_channel_id(id)
            && it["snippet"]["resourceId"]["kind"].as_str() == Some("youtube#channel")
        {
            out.push(Sub {
                channel_id: id.into(),
                title: plain(it["snippet"]["title"].as_str().unwrap_or("(adsız kanal)")),
                thumb: it["snippet"]["thumbnails"]["default"]["url"]
                    .as_str()
                    .filter(|u| avatar_ok(u))
                    .unwrap_or("")
                    .to_string(),
            });
        } else {
            bad += 1;
        }
    }
    let next = v["nextPageToken"]
        .as_str()
        .filter(|t| !t.is_empty() && t.len() < 256)
        .map(String::from);
    Ok((out, next, bad))
}

pub fn parse_uploads_playlist(
    status: u32,
    body: &[u8],
    channel_id: &str,
) -> Result<String, ApiError> {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if status != 200 {
        return Err(api_error(status, &v));
    }
    let it = v["items"]
        .as_array()
        .and_then(|a| a.iter().find(|i| i["id"].as_str() == Some(channel_id)));
    match it.and_then(|i| i["contentDetails"]["relatedPlaylists"]["uploads"].as_str()) {
        Some(p) if valid_playlist_id(p) => Ok(p.to_string()),
        _ => Err(ApiError::Other("kanalın yükleme listesi bulunamadı".into())),
    }
}

/// playlistItems → mevcut arama sonucu satırı (İzle / Sıraya ekle yeniden kullanılır).
pub fn parse_playlist_items(status: u32, body: &[u8]) -> Result<(Vec<Hit>, usize), ApiError> {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if status != 200 {
        return Err(api_error(status, &v));
    }
    let Some(items) = v["items"].as_array() else {
        return Err(ApiError::Other("video listesi anlaşılamadı".into()));
    };
    let (mut out, mut bad) = (vec![], 0);
    for it in items {
        let sn = &it["snippet"];
        let id = sn["resourceId"]["videoId"].as_str().unwrap_or("");
        match youtube::parse(&format!("https://youtu.be/{id}")) {
            Ok(w)
                if w.video_id == id
                    && sn["resourceId"]["kind"].as_str() == Some("youtube#video") =>
            {
                out.push(Hit {
                    video_id: w.video_id,
                    title: plain(sn["title"].as_str().unwrap_or("(başlıksız)")),
                    channel: plain(
                        sn["videoOwnerChannelTitle"]
                            .as_str()
                            .or(sn["channelTitle"].as_str())
                            .unwrap_or(""),
                    ),
                    ..Default::default()
                })
            }
            _ => bad += 1,
        }
    }
    Ok((out, bad))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_rfc7636_vector() {
        // RFC 7636 Ek B
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert_eq!(b64url(&[0xfb, 0xff]), "-_8");
    }

    #[test]
    fn random_and_attempt() {
        let a = Attempt::new().unwrap();
        let b = Attempt::new().unwrap();
        assert_eq!(a.state.len(), 43);
        assert_eq!(a.verifier.len(), 43);
        assert_ne!(a.state, b.state);
        assert_ne!(a.verifier, b.verifier);
        assert!(a
            .verifier
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'));
    }

    #[test]
    fn urls() {
        let ep = Endpoints::production();
        let a = Attempt {
            state: "S+/=".into(),
            verifier: "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".into(),
        };
        let u = auth_url(
            &ep,
            "123.apps.googleusercontent.com",
            &redirect_uri(41234),
            &a,
        );
        assert!(u.starts_with("https://accounts.google.com/o/oauth2/v2/auth?client_id=123.apps.googleusercontent.com&redirect_uri=http%3A%2F%2F127.0.0.1%3A41234&response_type=code&scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fyoutube.force-ssl&code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM&code_challenge_method=S256&state=S%2B%2F%3D"), "{u}");
        let cfg = ClientConfig {
            client_id: "id".into(),
            client_secret: None,
        };
        let f = token_form(&cfg, "4/a b", "v", "http://127.0.0.1:1");
        assert_eq!(f, "code=4%2Fa%20b&client_id=id&redirect_uri=http%3A%2F%2F127.0.0.1%3A1&grant_type=authorization_code&code_verifier=v");
        assert!(subscriptions_url(&ep, Some("P 2")).ends_with("&pageToken=P%202"));
        assert!(subscriptions_url(&ep, None).starts_with(
            "https://www.googleapis.com/youtube/v3/subscriptions?part=snippet&mine=true"
        ));
    }

    #[test]
    fn callback_cases() {
        let s = "abc";
        assert_eq!(
            parse_callback("/", Some("state=abc&code=4%2F0A&scope=x"), s),
            Callback::Code("4/0A".into())
        );
        assert_eq!(
            parse_callback("/", Some("error=access_denied&state=abc"), s),
            Callback::Denied("access_denied".into())
        );
        assert_eq!(
            parse_callback("/", Some("state=abd&code=x"), s),
            Callback::BadState
        );
        assert_eq!(
            parse_callback("/", Some("state=ab&code=x"), s),
            Callback::BadState
        );
        assert_eq!(
            parse_callback("/", Some("code=x"), s),
            Callback::MissingState
        );
        assert_eq!(parse_callback("/", None, s), Callback::MissingState);
        assert!(matches!(
            parse_callback("/", Some("state=abc&state=abc&code=x"), s),
            Callback::Malformed(_)
        ));
        assert!(matches!(
            parse_callback("/x", Some("state=abc&code=x"), s),
            Callback::Malformed(_)
        ));
        assert!(matches!(
            parse_callback("/", Some("state=abc"), s),
            Callback::Malformed(_)
        ));
        assert_eq!(
            parse_callback("/", Some("state=&code=x"), ""),
            Callback::BadState
        );
    }

    #[test]
    fn token_and_api() {
        let t = parse_token(200, br#"{"access_token":"at","token_type":"Bearer","expires_in":3599,"scope":"https://www.googleapis.com/auth/youtube.readonly"}"#).unwrap();
        assert_eq!(t.access, "at");
        assert!(parse_token(400, br#"{"error":"invalid_grant"}"#)
            .unwrap_err()
            .contains("invalid_grant"));
        assert!(parse_token(
            200,
            br#"{"access_token":"at","token_type":"Bearer","scope":"openid"}"#
        )
        .is_err());
        let (subs, next, bad) = parse_subscriptions(200, br#"{"nextPageToken":"P2","items":[
            {"snippet":{"title":"A &amp; B","resourceId":{"kind":"youtube#channel","channelId":"UC_x5XG1OV2P6uZZ5FSM9Ttw"}}},
            {"snippet":{"title":"bad","resourceId":{"kind":"youtube#channel","channelId":"../x"}}}]}"#).unwrap();
        assert_eq!((subs.len(), next.as_deref(), bad), (1, Some("P2"), 1));
        assert_eq!(subs[0].title, "A & B");
        assert_eq!(
            parse_subscriptions(401, b"{}").unwrap_err(),
            ApiError::Expired
        );
        assert!(
            matches!(parse_subscriptions(403, br#"{"error":{"errors":[{"reason":"subscriptionForbidden"}]}}"#), Err(ApiError::Other(m)) if m.contains("gizli"))
        );
        let ch = "UC_x5XG1OV2P6uZZ5FSM9Ttw";
        let body = format!(
            r#"{{"items":[{{"id":"{ch}","contentDetails":{{"relatedPlaylists":{{"uploads":"UU_x5XG1OV2P6uZZ5FSM9Ttw"}}}}}}]}}"#
        );
        assert_eq!(
            parse_uploads_playlist(200, body.as_bytes(), ch).unwrap(),
            "UU_x5XG1OV2P6uZZ5FSM9Ttw"
        );
        let (hits, bad) = parse_playlist_items(200, br#"{"items":[
            {"snippet":{"title":"V","videoOwnerChannelTitle":"C","resourceId":{"kind":"youtube#video","videoId":"jNQXAC9IVRw"}}},
            {"snippet":{"title":"X","resourceId":{"kind":"youtube#video","videoId":"bad"}}}]}"#).unwrap();
        assert_eq!((hits.len(), bad, hits[0].channel.as_str()), (1, 1, "C"));
    }

    #[test]
    fn my_lists_parse() {
        let ch = br#"{"items":[{"id":"UCxxxxxxxxxxxxxxxxxxxxxx","contentDetails":{"relatedPlaylists":{"likes":"LLabcdefghijklmnop","uploads":"UUabcdefghijklmnop"}}}]}"#;
        assert_eq!(
            parse_likes_playlist(200, ch).unwrap().as_deref(),
            Some("LLabcdefghijklmnop")
        );
        assert_eq!(parse_likes_playlist(200, br#"{"items":[]}"#).unwrap(), None);
        assert_eq!(
            parse_likes_playlist(
                200,
                br#"{"items":[{"contentDetails":{"relatedPlaylists":{"likes":"LL"}}}]}"#
            )
            .unwrap()
            .as_deref(),
            Some("LL")
        );
        assert_eq!(
            parse_likes_playlist(
                200,
                br#"{"items":[{"contentDetails":{"relatedPlaylists":{"likes":"L L"}}}]}"#
            )
            .unwrap(),
            None
        );
        let pl = br#"{"items":[{"kind":"youtube#playlist","id":"PLabcdefghijklmnop","snippet":{"title":"A &amp; B"},"contentDetails":{"itemCount":7}},
            {"kind":"youtube#playlist","id":"bad id!","snippet":{"title":"x"}}]}"#;
        let (l, bad) = parse_my_playlists(200, pl).unwrap();
        assert_eq!((l.len(), bad, l[0].count), (1, 1, 7));
        assert_eq!(l[0].title, "A & B");
        assert!(parse_my_playlists(401, b"{}").is_err());
    }

    #[test]
    fn comments_parse() {
        let b = br#"{"items":[{"snippet":{"totalReplyCount":2,"topLevelComment":{"snippet":{"authorDisplayName":"@a","textDisplay":" Merhaba <b> ","likeCount":5}}}},
            {"snippet":{"topLevelComment":{"snippet":{"textDisplay":"  "}}}}]}"#;
        let (c, bad) = parse_comments(200, b).unwrap();
        assert_eq!((c.len(), bad, c[0].likes, c[0].replies), (1, 1, 5, 2));
        assert_eq!(c[0].text, "Merhaba <b>");
        let e = parse_comments(
            403,
            br#"{"error":{"errors":[{"reason":"commentsDisabled"}]}}"#,
        )
        .unwrap_err();
        assert!(matches!(e, ApiError::Other(m) if m.contains("yorumlar kapalı")));
    }

    #[test]
    fn refresh_token_kept() {
        let t = parse_token(200, br#"{"access_token":"at","token_type":"Bearer","expires_in":3599,"refresh_token":"rt","scope":"https://www.googleapis.com/auth/youtube.readonly"}"#).unwrap();
        assert_eq!(t.refresh.as_deref(), Some("rt"));
        assert!(!format!("{t:?}").contains("rt\""));
        let t = parse_token(
            200,
            br#"{"access_token":"at","token_type":"Bearer","expires_in":3599}"#,
        )
        .unwrap();
        assert!(t.refresh.is_none());
    }

    #[test]
    fn write_api() {
        let ep = Endpoints::production();
        let b = br#"{"items":[{"id":"jNQXAC9IVRw","snippet":{"title":"Me at the zoo","channelId":"UC4QobU6STFB0P71PMvOGN5A","channelTitle":"jawed","liveBroadcastContent":"none"},"statistics":{"likeCount":"123","viewCount":"9"}}]}"#;
        let i = parse_video_info(200, b, "jNQXAC9IVRw").unwrap();
        assert_eq!(
            (i.likes, i.views, i.channel_id.len()),
            (Some(123), Some(9), 24)
        );
        assert!(parse_video_info(200, br#"{"items":[]}"#, "jNQXAC9IVRw").is_err());
        assert_eq!(
            parse_rating(200, br#"{"items":[{"videoId":"x","rating":"like"}]}"#, "x").unwrap(),
            "like"
        );
        assert_eq!(
            parse_rating(200, br#"{"items":[{"videoId":"x","rating":"weird"}]}"#, "x").unwrap(),
            "none"
        );
        assert_eq!(
            parse_id_list(200, br#"{"items":[{"id":"abc_DEF-1.2"}]}"#)
                .unwrap()
                .as_deref(),
            Some("abc_DEF-1.2")
        );
        assert_eq!(
            parse_id_list(200, br#"{"items":[{"id":"../x y"}]}"#).unwrap(),
            None
        );
        assert!(rate_url(&ep, "x", "none").ends_with("rating=none"));
        assert!(rate_url(&ep, "x", "dislike").ends_with("rating=dislike"));
        assert!(rate_url(&ep, "x", "&evil").ends_with("rating=none"));
        let (_, body) = comment_insert(&ep, "x", "a\"b");
        assert!(serde_json::from_str::<Value>(&body).is_ok());
        assert!(parse_write(204, b"").is_ok());
        assert!(matches!(parse_write(0, b""), Err(ApiError::Other(_))));
        assert_eq!(parse_write(401, b"{}").unwrap_err(), ApiError::Expired);
    }

    #[test]
    fn details() {
        assert_eq!(iso_duration("PT1H2M3S"), Some(3723));
        assert_eq!(iso_duration("PT45S"), Some(45));
        assert_eq!(iso_duration("P1DT1M"), Some(86_460));
        assert_eq!(iso_duration("P0D"), Some(0));
        assert_eq!(iso_duration("PT5X"), None);
        assert_eq!(fmt_duration(3723), "1:02:03");
        assert_eq!(fmt_duration(65), "1:05");
        assert_eq!(ago(0, 3 * 86_400), "3 gün önce");
        assert_eq!(ago(0, 90), "1 dakika önce");
        let b = br#"{"items":[{"id":"a","contentDetails":{"duration":"PT3M4S"},"statistics":{"viewCount":"12"},"snippet":{"publishedAt":"2026-11-01T00:00:00Z","liveBroadcastContent":"none"}}]}"#;
        let d = parse_details(200, b).unwrap();
        assert_eq!((d[0].duration_s, d[0].views), (Some(184), Some(12)));
    }

    #[test]
    fn device_code_parse_and_validate() {
        let ok = br#"{"device_code":"AH-1Ng","user_code":"GQVQ-JKEC","verification_url":"https://www.google.com/device","expires_in":1800,"interval":5}"#;
        let d = parse_device_code(200, ok).unwrap();
        assert_eq!(d.user_code, "GQVQ-JKEC");
        assert_eq!(d.verification_url, "https://www.google.com/device");
        assert_eq!(d.interval_s, 5);
        assert!(!format!("{d:?}").contains("AH-1Ng"));
        let evil = br#"{"device_code":"x","user_code":"GQVQ-JKEC","verification_url":"https://evil.example/device"}"#;
        assert!(parse_device_code(200, evil).is_err());
        let bad_client = br#"{"error":"invalid_client"}"#;
        assert!(parse_device_code(401, bad_client)
            .unwrap_err()
            .contains("TVs and Limited Input"));
        let form = device_form(&ClientConfig {
            client_id: "id".into(),
            client_secret: None,
        });
        assert!(form.contains("scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fyoutube"));
        assert!(!form.contains("force-ssl"));
    }

    #[test]
    fn device_poll_states() {
        assert!(matches!(
            parse_device_poll(428, br#"{"error":"authorization_pending"}"#),
            DevicePoll::Pending
        ));
        assert!(matches!(
            parse_device_poll(403, br#"{"error":"slow_down"}"#),
            DevicePoll::SlowDown
        ));
        assert!(matches!(
            parse_device_poll(403, br#"{"error":"access_denied"}"#),
            DevicePoll::Fail(_)
        ));
        assert!(matches!(
            parse_device_poll(400, br#"{"error":"expired_token"}"#),
            DevicePoll::Fail(_)
        ));
        let tok = br#"{"access_token":"a","token_type":"Bearer","expires_in":3599,"scope":"https://www.googleapis.com/auth/youtube","refresh_token":"r"}"#;
        match parse_device_poll(200, tok) {
            DevicePoll::Token(t) => assert!(t.write && t.refresh.is_some()),
            other => panic!("{other:?}"),
        }
        let f = device_token_form(
            &ClientConfig {
                client_id: "id".into(),
                client_secret: Some("s".into()),
            },
            "dc",
        );
        assert!(f.contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code"));
        assert!(f.contains("client_secret=s"));
    }
}
