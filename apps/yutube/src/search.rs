//! YouTube Data API v3 search.list (yalnız belgelenmiş uç nokta).
//! https://developers.google.com/youtube/data/reference/rest/v3/search/list
//! İstek: part=snippet, type=video, videoEmbeddable=true, maxResults=25, q=<kodlanmış sorgu>.
//! API anahtarı adres yerine `X-goog-api-key` başlığıyla gönderilir (adres/log içine girmez).
//! Yanıttaki kimlikler mevcut youtube::parse ile doğrulanır; metinler düz metne çevrilir.
use gtk::glib;
use serde_json::Value;

use super::youtube as youtube_inner;

pub const ENDPOINT: &str = "https://www.googleapis.com/youtube/v3/search";
pub const TIMEOUT_S: u32 = 10;
pub const MAX_QUERY_CHARS: usize = 200;

#[derive(Debug, Clone, Default)]
pub struct Hit {
    pub video_id: String,
    pub title: String,
    pub channel: String,
    /// What the answer itself carries for the card, as it was sent (no value is made up;
    /// a field the answer lacks stays None and the card leaves it out): the thumbnail
    /// (https://i.ytimg.com only), the badge on it (duration, LIVE, a list's size), the
    /// view count and the publish time as YouTube words them, the channel's picture.
    pub thumb: Option<String>,
    pub badge: Option<String>,
    pub views: Option<String>,
    pub published: Option<String>,
    pub avatar: Option<String>,
    /// How much of it the account has watched (percent), as YouTube's red bar shows it.
    pub progress: Option<u8>,
    /// A playlist (a Mix, a chart) rather than a video: the card opens the list.
    pub playlist: bool,
}

pub fn request_url(base: &str, query: &str) -> String {
    format!(
        "{base}?part=snippet&type=video&videoEmbeddable=true&maxResults=25&q={}",
        glib::Uri::escape_string(query, None, false)
    )
}

pub fn browser_url(query: &str) -> String {
    if query.trim().is_empty() {
        "https://www.youtube.com/".into()
    } else {
        format!(
            "https://www.youtube.com/results?search_query={}",
            glib::Uri::escape_string(query.trim(), None, false)
        )
    }
}

/// API metinleri HTML varlıklarıyla gelir (&amp; &#39; …). Düz metne çevir; kontrol karakterlerini at.
pub fn plain(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let end = tail.find(';').filter(|&e| e <= 10);
        let decoded = end.and_then(|e| {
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
    out.chars().filter(|c| !c.is_control()).take(200).collect()
}

/// (sonuçlar, atlanan geçersiz öğe sayısı) ya da kullanıcıya gösterilecek hata.
pub fn parse_response(status: u32, body: &[u8]) -> Result<(Vec<Hit>, usize), String> {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if status != 200 {
        let reason = v["error"]["errors"][0]["reason"]
            .as_str()
            .or_else(|| v["error"]["status"].as_str())
            .unwrap_or("");
        let human = match reason {
            "quotaExceeded" | "dailyLimitExceeded" | "rateLimitExceeded" => {
                "API kotası aşıldı".to_string()
            }
            "keyInvalid" | "badRequest" if reason == "keyInvalid" => {
                "API anahtarı geçersiz".to_string()
            }
            "accessNotConfigured" | "PERMISSION_DENIED" => {
                "projede YouTube Data API etkin değil ya da erişim reddedildi".to_string()
            }
            _ => plain(v["error"]["message"].as_str().unwrap_or("sunucu hatası")),
        };
        let r = if reason.is_empty() {
            String::new()
        } else {
            format!(" {reason}")
        };
        return Err(format!("Arama başarısız: {human} (HTTP {status}{r})"));
    }
    let Some(items) = v["items"].as_array() else {
        return Err("Arama yanıtı anlaşılamadı".into());
    };
    let (mut hits, mut bad) = (vec![], 0);
    for it in items {
        let id = it["id"]["videoId"].as_str().unwrap_or("");
        let kind_ok = it["id"]["kind"].as_str() == Some("youtube#video");
        match youtube_inner::parse(&format!("https://youtu.be/{id}")) {
            Ok(w) if kind_ok && w.video_id == id => hits.push(Hit {
                video_id: w.video_id,
                title: plain(it["snippet"]["title"].as_str().unwrap_or("(başlıksız)")),
                channel: plain(it["snippet"]["channelTitle"].as_str().unwrap_or("")),
                ..Default::default()
            }),
            _ => bad += 1,
        }
    }
    Ok((hits, bad))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_encoding() {
        let u = request_url(ENDPOINT, "çiğ köfte & ünlü/?#=");
        assert!(u.starts_with("https://www.googleapis.com/youtube/v3/search?part=snippet&type=video&videoEmbeddable=true&maxResults=25&q="));
        assert!(
            u.ends_with("q=%C3%A7i%C4%9F%20k%C3%B6fte%20%26%20%C3%BCnl%C3%BC%2F%3F%23%3D"),
            "{u}"
        );
        assert!(!u.contains("key="));
        assert_eq!(
            browser_url("a b&c"),
            "https://www.youtube.com/results?search_query=a%20b%26c"
        );
    }

    #[test]
    fn entities_plain() {
        assert_eq!(
            plain("<b>A</b> &amp; &#39;B&#39; &quot;C&quot; &#x41; &bogus; x&y"),
            "<b>A</b> & 'B' \"C\" A &bogus; x&y"
        );
        assert_eq!(plain("a\u{0}\nb"), "ab");
    }

    #[test]
    fn response_items() {
        let body = br#"{"items":[
          {"id":{"kind":"youtube#video","videoId":"jNQXAC9IVRw"},"snippet":{"title":"Me at the zoo","channelTitle":"jawed"}},
          {"id":{"kind":"youtube#video","videoId":"../evil/xx"},"snippet":{"title":"x","channelTitle":"y"}},
          {"id":{"kind":"youtube#channel","channelId":"UC123"},"snippet":{"title":"c","channelTitle":"c"}},
          {"id":{"kind":"youtube#video","videoId":"M7lc1UVf-VE"},"snippet":{"title":"A &amp; B","channelTitle":"G"}}]}"#;
        let (h, bad) = parse_response(200, body).unwrap();
        assert_eq!(h.len(), 2);
        assert_eq!(bad, 2);
        assert_eq!(h[1].title, "A & B");
        assert_eq!(parse_response(200, br#"{"items":[]}"#).unwrap().0.len(), 0);
    }

    #[test]
    fn response_errors() {
        let e = parse_response(
            403,
            br#"{"error":{"code":403,"message":"quota","errors":[{"reason":"quotaExceeded"}]}}"#,
        )
        .unwrap_err();
        assert!(e.contains("kota") && e.contains("403"), "{e}");
        let e = parse_response(400, br#"{"error":{"code":400,"message":"API key not valid.","errors":[{"reason":"badRequest"}]}}"#).unwrap_err();
        assert!(e.contains("API key not valid"), "{e}");
        assert!(parse_response(200, b"<html>").is_err());
    }
}
