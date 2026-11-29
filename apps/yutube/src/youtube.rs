//! YouTube bağlantısı doğrulama ve standart izleme adresine çevirme. Ağ isteği yapmaz;
//! açma eyleminden (desktop.rs) ayrıdır, ileride aynı pencerede resmî oynatıcıya geçerken
//! de kullanılabilir.
//!
//! Kabul edilen biçimler (yalnız HTTPS, kullanıcı bilgisi yok, port yok ya da 443):
//!   https://www.youtube.com/watch?v=ID   (youtube.com, www., m. ana makineleri)
//!   https://youtu.be/ID
//!   https://www.youtube.com/shorts/ID
//!   https://www.youtube.com/live/ID
//! ID tam 11 karakter [A-Za-z0-9_-]. `t` / `start` zaman damgası (90, 90s, 1m30s, 1h2m3s)
//! korunur ve `t=<saniye>s` olarak yazılır. Çıktı: https://www.youtube.com/watch?v=ID[&t=Ns]
use gtk::glib;

#[derive(Debug, Clone, PartialEq)]
pub struct WatchUrl {
    pub video_id: String,
    pub start_s: Option<u64>,
    pub kind: &'static str,
}

impl WatchUrl {
    pub fn canonical(&self) -> String {
        match self.start_s {
            Some(t) if t > 0 => {
                format!("https://www.youtube.com/watch?v={}&t={}s", self.video_id, t)
            }
            _ => format!("https://www.youtube.com/watch?v={}", self.video_id),
        }
    }
}

const WATCH_HOSTS: [&str; 3] = ["youtube.com", "www.youtube.com", "m.youtube.com"];
const SHORT_HOST: &str = "youtu.be";

fn valid_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// "90", "90s", "1m30s", "1h2m3s" → saniye. Başka her şey geçersiz.
fn parse_time(s: &str) -> Option<u64> {
    if s.is_empty() || s.len() > 16 {
        return None;
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        return s.parse().ok();
    }
    let (mut total, mut num, mut seen) = (0u64, String::new(), String::new());
    for c in s.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let mul = match c {
            'h' => 3600,
            'm' => 60,
            's' => 1,
            _ => return None,
        };
        if num.is_empty() || seen.contains(c) {
            return None;
        }
        seen.push(c);
        total = total.checked_add(num.parse::<u64>().ok()?.checked_mul(mul)?)?;
        num.clear();
    }
    num.is_empty().then_some(total)
}

fn query_params(q: Option<&str>) -> Vec<(String, String)> {
    q.unwrap_or("")
        .split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            let dec = |x: &str| {
                glib::Uri::unescape_string(x.replace('+', " ").as_str(), None::<&str>)
                    .map(|g| g.to_string())
                    .unwrap_or_default()
            };
            (dec(k), dec(v))
        })
        .collect()
}

pub fn parse(input: &str) -> Result<WatchUrl, String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("Bağlantı boş".into());
    }
    if s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Bağlantıda boşluk veya kontrol karakteri var".into());
    }
    // Şemasız yapıştırma ("youtu.be/…") HTTPS sayılır; başka şema kabul edilmez.
    let with_scheme = if s.contains("://") {
        s.to_string()
    } else {
        format!("https://{s}")
    };
    let uri = glib::Uri::parse(&with_scheme, glib::UriFlags::NONE)
        .map_err(|_| "Geçerli bir adres değil".to_string())?;
    if uri.scheme().to_ascii_lowercase() != "https" {
        return Err("Yalnız https:// YouTube bağlantıları desteklenir".into());
    }
    if uri.userinfo().is_some()
        || with_scheme
            .split("://")
            .nth(1)
            .map(|r| r.split('/').next().unwrap_or("").contains('@'))
            .unwrap_or(false)
    {
        return Err("Kullanıcı bilgisi içeren bağlantılar kabul edilmez".into());
    }
    if !(uri.port() == -1 || uri.port() == 443) {
        return Err("Standart dışı port içeren bağlantılar kabul edilmez".into());
    }
    let host = uri
        .host()
        .map(|h| h.to_ascii_lowercase())
        .ok_or("Adreste ana makine yok")?;
    let host = host.strip_suffix('.').unwrap_or(&host).to_string();
    let path = uri.path().to_string();
    let params = query_params(uri.query().as_deref());
    let get = |k: &str| {
        params
            .iter()
            .find(|(pk, _)| pk == k)
            .map(|(_, v)| v.clone())
    };
    let start = match get("t").or_else(|| get("start")) {
        Some(t) => Some(parse_time(&t).ok_or("Zaman damgası geçersiz (ör. 90, 90s, 1m30s)")?),
        None => None,
    };
    let segs: Vec<&str> = path.split('/').filter(|x| !x.is_empty()).collect();
    let (id, kind) = if host == SHORT_HOST {
        match segs.as_slice() {
            [id] => (id.to_string(), "youtu.be"),
            _ => return Err("youtu.be bağlantısında video kimliği yok".into()),
        }
    } else if WATCH_HOSTS.contains(&host.as_str()) {
        match segs.as_slice() {
            ["watch"] => (get("v").ok_or("watch bağlantısında v= yok")?, "watch"),
            ["shorts", id] => (id.to_string(), "shorts"),
            ["live", id] => (id.to_string(), "live"),
            _ => {
                return Err(
                    "Desteklenmeyen YouTube adresi (watch, shorts, live veya youtu.be)".into(),
                )
            }
        }
    } else {
        return Err(format!("{host} bir YouTube adresi değil"));
    };
    if !valid_id(&id) {
        return Err("Video kimliği geçersiz (11 karakter: harf, rakam, - veya _)".into());
    }
    Ok(WatchUrl {
        video_id: id,
        start_s: start,
        kind,
    })
}

impl WatchUrl {
    /// Ağ isteği olmadan kısa gösterim: "youtu.be/ID" ve varsa başlangıç konumu.
    pub fn short(&self) -> String {
        match self.start_s {
            Some(t) if t > 0 => {
                format!("youtu.be/{} · {}:{:02}'den", self.video_id, t / 60, t % 60)
            }
            _ => format!("youtu.be/{}", self.video_id),
        }
    }
}

/// Birden çok bağlantıyı (boşluk/satır sonuyla ayrılmış) ayrıştır: geçerliler ve (girdi, neden) retler.
pub fn parse_many(input: &str) -> (Vec<WatchUrl>, Vec<(String, String)>) {
    let (mut ok, mut bad) = (vec![], vec![]);
    for tok in input.split_whitespace().take(100) {
        match parse(tok) {
            Ok(w) => ok.push(w),
            Err(e) => bad.push((tok.chars().take(60).collect(), e)),
        }
    }
    (ok, bad)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(s: &str) -> String {
        parse(s).unwrap_or_else(|e| panic!("{s}: {e}")).canonical()
    }
    fn err(s: &str) {
        assert!(
            parse(s).is_err(),
            "kabul edilmemeliydi: {s} -> {:?}",
            parse(s)
        );
    }

    #[test]
    fn many_links() {
        let (ok, bad) = parse_many(
            "https://youtu.be/jNQXAC9IVRw\n https://www.youtube.com/watch?v=M7lc1UVf-VE&t=30s\thttps://evil.example/x youtube.com.evil.example/watch?v=jNQXAC9IVRw",
        );
        assert_eq!(ok.len(), 2);
        assert_eq!(ok[1].start_s, Some(30));
        assert_eq!(ok[1].short(), "youtu.be/M7lc1UVf-VE · 0:30'den");
        assert_eq!(bad.len(), 2);
        assert!(parse_many("   ").0.is_empty());
    }

    #[test]
    fn standard_forms() {
        let w = "https://www.youtube.com/watch?v=jNQXAC9IVRw";
        assert_eq!(ok("https://www.youtube.com/watch?v=jNQXAC9IVRw"), w);
        assert_eq!(
            ok("https://youtube.com/watch?v=jNQXAC9IVRw&feature=share"),
            w
        );
        assert_eq!(ok("https://m.youtube.com/watch?v=jNQXAC9IVRw"), w);
        assert_eq!(ok("https://youtu.be/jNQXAC9IVRw?si=abc"), w);
        assert_eq!(ok("https://www.youtube.com/shorts/jNQXAC9IVRw"), w);
        assert_eq!(
            ok("https://www.youtube.com/live/jNQXAC9IVRw?feature=shared"),
            w
        );
        assert_eq!(ok("youtu.be/jNQXAC9IVRw"), w);
        assert_eq!(ok("  https://WWW.YouTube.com./watch?v=jNQXAC9IVRw  "), w);
        assert_eq!(ok("https://www.youtube.com:443/watch?v=jNQXAC9IVRw"), w);
    }

    #[test]
    fn timestamps() {
        assert_eq!(
            ok("https://youtu.be/jNQXAC9IVRw?t=90"),
            "https://www.youtube.com/watch?v=jNQXAC9IVRw&t=90s"
        );
        assert_eq!(
            ok("https://www.youtube.com/watch?v=jNQXAC9IVRw&t=1m30s"),
            "https://www.youtube.com/watch?v=jNQXAC9IVRw&t=90s"
        );
        assert_eq!(
            ok("https://www.youtube.com/watch?t=1h2m3s&v=jNQXAC9IVRw"),
            "https://www.youtube.com/watch?v=jNQXAC9IVRw&t=3723s"
        );
        assert_eq!(
            ok("https://www.youtube.com/watch?v=jNQXAC9IVRw&start=15"),
            "https://www.youtube.com/watch?v=jNQXAC9IVRw&t=15s"
        );
        assert_eq!(
            ok("https://youtu.be/jNQXAC9IVRw?t=0"),
            "https://www.youtube.com/watch?v=jNQXAC9IVRw"
        );
        err("https://youtu.be/jNQXAC9IVRw?t=abc");
        err("https://youtu.be/jNQXAC9IVRw?t=1m1m");
        err("https://youtu.be/jNQXAC9IVRw?t=-5");
    }

    #[test]
    fn lookalike_hosts() {
        err("https://youtube.com.evil.example/watch?v=jNQXAC9IVRw");
        err("https://evilyoutube.com/watch?v=jNQXAC9IVRw");
        err("https://www.youtube.co/watch?v=jNQXAC9IVRw");
        err("https://youtu.be.example/jNQXAC9IVRw");
        err("https://www.xn--yutube-wqf.com/watch?v=jNQXAC9IVRw");
        err("https://www.youtube-nocookie.com/watch?v=jNQXAC9IVRw");
        err("https://music.youtube.com.attacker.net/watch?v=jNQXAC9IVRw");
    }

    #[test]
    fn userinfo_scheme_port() {
        err("https://www.youtube.com@evil.example/watch?v=jNQXAC9IVRw");
        err("https://user:pass@www.youtube.com/watch?v=jNQXAC9IVRw");
        err("https://evil.example@youtu.be/jNQXAC9IVRw");
        err("http://www.youtube.com/watch?v=jNQXAC9IVRw");
        err("javascript:alert(1)//www.youtube.com/watch?v=jNQXAC9IVRw");
        err("file:///www.youtube.com/watch?v=jNQXAC9IVRw");
        err("https://www.youtube.com:8443/watch?v=jNQXAC9IVRw");
        err("https://www.youtube.com/watch?v=jNQXAC9IVRw https://evil");
    }

    #[test]
    fn bad_ids_and_paths() {
        err("https://www.youtube.com/watch?v=jNQXAC9IVR");
        err("https://www.youtube.com/watch?v=jNQXAC9IVRww");
        err("https://www.youtube.com/watch?v=jNQXAC9IV%2Fw");
        err("https://www.youtube.com/watch?v=jNQXAC9IV$w");
        err("https://www.youtube.com/watch");
        err("https://youtu.be/");
        err("https://youtu.be/jNQXAC9IVRw/extra");
        err("https://www.youtube.com/channel/UC4QobU6STFB0P71PMvOGN5A");
        err("https://www.youtube.com/playlist?list=PL123");
        err("https://www.youtube.com/shorts/");
        err("");
    }
}
