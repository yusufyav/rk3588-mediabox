//! What can go wrong asking YouTube, sorted by what the application does
//! about it: wait and retry, sign in again, tell the user the day's quota is
//! spent, or say the thing is not available at all.

use std::fmt;
use std::time::Duration;

/// A feature YouTube's documented services do not offer. Shown as such in the
/// interface; never filled with something else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    /// The personalised home feed: `activities.list home` returns an empty
    /// list since 2016-09-12.
    PersonalHome,
    /// Watch history ("HL"): empty since 2016-09-12.
    WatchHistory,
    /// Watch Later ("WL"): empty since 2016-09-12.
    WatchLater,
    /// Recommendations for a video: `search.list relatedToVideoId` was
    /// removed on 2023-08-07.
    Related,
    /// Playing YouTube's media through our own pipeline: the Developer
    /// Policies forbid it without YouTube's written approval (III.D.7
    /// undocumented APIs, III.E.1 audiovisual content), and the streams
    /// need attestation (PO tokens) that this project does not bypass.
    NativePlayback,
    /// A write (rate, subscribe, comment) needs the write scope, which the
    /// saved session was not granted.
    WriteScope,
    /// No account is signed in on this device.
    SignedOut,
    /// No API key and no account: nothing to ask YouTube with.
    NoCredentials,
}

impl Unavailable {
    pub fn reason(self) -> &'static str {
        match self {
            Self::PersonalHome => "YouTube'un belgelenmiş API'si kişisel ana sayfayı vermiyor",
            Self::WatchHistory => "YouTube'un belgelenmiş API'si izleme geçmişini vermiyor",
            Self::WatchLater => "YouTube'un belgelenmiş API'si Daha Sonra İzle listesini vermiyor",
            Self::Related => "YouTube'un belgelenmiş API'si video önerilerini vermiyor",
            Self::NativePlayback => {
                "YouTube videolarının yerel oynatıcıyla oynatılması YouTube'un yazılı izni olmadan yapılamıyor"
            }
            Self::WriteScope => "bu cihazdaki oturuma yazma izni verilmemiş",
            Self::SignedOut => "bu cihazda Google hesabı bağlı değil",
            Self::NoCredentials => "API anahtarı ya da Google hesabı yapılandırılmamış",
        }
    }
}

/// The quota bucket a call is charged to (2026-06-01: search.list has its own).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Bucket {
    Search,
    Units,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// The day's quota is spent (by our own ledger, or YouTube said so).
    Quota(Bucket),
    /// Too fast; worth another try after a while.
    RateLimited(Option<Duration>),
    /// The access token is no longer good: refresh, or sign in again.
    Unauthorized,
    /// The session itself was revoked or never valid (invalid_grant).
    SignedOut,
    /// YouTube refused this request for a reason it named.
    Forbidden(String),
    NotFound,
    /// Not offered by YouTube's documented services, or not configured here.
    Unavailable(Unavailable),
    /// The network: DNS, connect, TLS, a reset.
    Network(String),
    Timeout,
    /// 5xx.
    Server(u16),
    /// A reply we could not read.
    Malformed(String),
    /// The caller no longer wants the answer.
    Cancelled,
}

impl Error {
    /// Whether the same request may succeed if it is sent again shortly.
    pub fn transient(&self) -> bool {
        matches!(
            self,
            Self::RateLimited(_) | Self::Network(_) | Self::Timeout | Self::Server(_)
        )
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Quota(Bucket::Search) => write!(f, "bugünkü arama kotası doldu"),
            Self::Quota(Bucket::Units) => write!(f, "bugünkü YouTube API kotası doldu"),
            Self::RateLimited(_) => write!(f, "YouTube çok sık istek yapıldığını bildirdi"),
            Self::Unauthorized => write!(f, "oturumun süresi doldu"),
            Self::SignedOut => write!(f, "Google oturumu geçersiz; yeniden giriş gerekli"),
            Self::Forbidden(why) => write!(f, "YouTube isteği reddetti ({why})"),
            Self::NotFound => write!(f, "bulunamadı ya da erişilemiyor"),
            Self::Unavailable(u) => write!(f, "{}", u.reason()),
            Self::Network(why) => write!(f, "ağ hatası ({why})"),
            Self::Timeout => write!(f, "YouTube zamanında yanıt vermedi"),
            Self::Server(s) => write!(f, "YouTube sunucu hatası (HTTP {s})"),
            Self::Malformed(why) => write!(f, "yanıt okunamadı ({why})"),
            Self::Cancelled => write!(f, "iptal edildi"),
        }
    }
}

impl std::error::Error for Error {}

/// A Google API error reply → what it means here. `retry_after` is the
/// server's Retry-After, when it sent one.
pub fn classify(
    status: u16,
    body: &serde_json::Value,
    retry_after: Option<Duration>,
    bucket: Bucket,
) -> Error {
    let reason = body["error"]["errors"][0]["reason"].as_str().unwrap_or("");
    match (status, reason) {
        (401, _) => Error::Unauthorized,
        (_, "quotaExceeded" | "dailyLimitExceeded") => Error::Quota(bucket),
        (429, _) | (_, "rateLimitExceeded" | "userRateLimitExceeded") => {
            Error::RateLimited(retry_after)
        }
        (404, _) | (_, "videoNotFound" | "channelNotFound" | "playlistNotFound") => Error::NotFound,
        (500..=599, _) => Error::Server(status),
        (_, "") => Error::Forbidden(format!("HTTP {status}")),
        (_, r) => Error::Forbidden(
            r.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(48)
                .collect(),
        ),
    }
}
