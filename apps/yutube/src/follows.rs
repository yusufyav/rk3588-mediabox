//! Takip Ettiklerim: Google hesabı ve geliştirici kaydı olmadan YEREL kanal takibi.
//! Yeni videolar yalnız YouTube'un açık Atom kanal akışından alınır:
//!   https://www.youtube.com/feeds/videos.xml?channel_id=<UC…>
//!   (https://developers.google.com/youtube/data/guides/push_notifications)
//! İçe aktarma: Google Takeout "YouTube ve YouTube Music → abonelikler" CSV'si (tek seferlik kopya;
//! hesaba bir şey yazılmaz). Saf mantık; ağ ve arayüz desktop.rs'de.
use serde_json::{json, Value};

use super::search::plain;
use super::youtube;

pub const FEED_BASE: &str = "https://www.youtube.com/feeds/videos.xml?channel_id=";
pub const MAX_CHANNELS: usize = 500;
pub const MAX_VIDEOS: usize = 1000;
pub const REFRESH_CONCURRENCY: usize = 4;
pub const REFRESH_TIMEOUT_S: u32 = 10;

#[derive(Debug, Clone, PartialEq)]
pub struct Channel {
    pub id: String,
    pub title: String,
    pub added_unix: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Video {
    pub video_id: String,
    pub channel_id: String,
    pub channel_title: String,
    pub title: String,
    pub published: String,
    pub published_unix: i64,
}

pub fn valid_channel_id(id: &str) -> bool {
    id.len() == 24
        && id.starts_with("UC")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Kanal kimliği ya da açık /channel/UC… adresi → kimlik. @ad, /c/, /user/ çözülmez
/// (kimliğe çevirmek sayfa kazıması ya da API gerektirir).
pub fn parse_channel(input: &str) -> Result<String, String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("Kanal adresi ya da kimliği girin".into());
    }
    if valid_channel_id(s) {
        return Ok(s.to_string());
    }
    let with_scheme = if s.contains("://") {
        s.to_string()
    } else {
        format!("https://{s}")
    };
    let uri = gtk::glib::Uri::parse(&with_scheme, gtk::glib::UriFlags::NONE)
        .map_err(|_| "Geçerli bir kanal adresi değil".to_string())?;
    let scheme = uri.scheme().to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return Err("Yalnız youtube.com kanal adresleri".into());
    }
    if uri.userinfo().is_some() || !(uri.port() == -1 || uri.port() == 443 || uri.port() == 80) {
        return Err("Geçerli bir kanal adresi değil".into());
    }
    let host = uri
        .host()
        .map(|h| h.to_ascii_lowercase())
        .unwrap_or_default();
    let host = host.trim_end_matches('.');
    if !["youtube.com", "www.youtube.com", "m.youtube.com"].contains(&host) {
        return Err(format!("{host} bir YouTube adresi değil"));
    }
    let path = uri.path().to_string();
    let segs: Vec<&str> = path.split('/').filter(|x| !x.is_empty()).collect();
    match segs.as_slice() {
        ["channel", id, ..] if valid_channel_id(id) => Ok(id.to_string()),
        ["channel", ..] => Err("Kanal kimliği geçersiz (UC ile başlayan 24 karakter)".into()),
        [h, ..] if h.starts_with('@') => Err(
            "@ad biçimi çözülemiyor; kanalın youtube.com/channel/UC… adresini ya da kimliğini girin".into(),
        ),
        ["c", ..] | ["user", ..] => Err(
            "Eski /c/ ve /user/ adresleri çözülemiyor; youtube.com/channel/UC… adresini girin".into(),
        ),
        _ => Err("Kanal adresi değil (youtube.com/channel/UC… bekleniyor)".into()),
    }
}

/// Akış adresi yalnız sabit resmî alan adı + doğrulanmış kimlikten kurulur.
pub fn feed_url(channel_id: &str) -> Option<String> {
    valid_channel_id(channel_id).then(|| format!("{FEED_BASE}{channel_id}"))
}

fn tag<'a>(block: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}");
    let mut from = 0;
    while let Some(i) = block[from..].find(&open) {
        let start = from + i;
        let after = &block[start + open.len()..];
        // tam ad eşleşmesi: "<title" ile "<titleX" ayrımı
        if !after.starts_with('>') && !after.starts_with(' ') && !after.starts_with('/') {
            from = start + open.len();
            continue;
        }
        let gt = after.find('>')?;
        if after[..gt].ends_with('/') {
            return Some("");
        }
        let body = &after[gt + 1..];
        let close = format!("</{name}>");
        let end = body.find(&close)?;
        return Some(&body[..end]);
    }
    None
}

fn xml_text(s: &str) -> String {
    let s = s.trim();
    let s = s
        .strip_prefix("<![CDATA[")
        .and_then(|x| x.strip_suffix("]]>"))
        .map(|x| x.to_string())
        .unwrap_or_else(|| plain(s));
    s.chars().filter(|c| !c.is_control()).take(200).collect()
}

pub fn iso_to_unix(s: &str) -> Option<i64> {
    gtk::glib::DateTime::from_iso8601(s, None)
        .ok()
        .map(|d| d.to_unix())
}

/// Atom akışı → (kanal başlığı, videolar, atlanan). Yalnız istenen kanala ait, kimliği
/// doğrulanmış girdiler alınır.
pub fn parse_feed(xml: &str, channel_id: &str) -> Result<(String, Vec<Video>, usize), String> {
    if !xml.contains("<feed") {
        return Err("akış biçimi tanınmadı".into());
    }
    let head = xml.split("<entry").next().unwrap_or("");
    let feed_title = tag(head, "title").map(xml_text).unwrap_or_default();
    let (mut out, mut bad) = (vec![], 0);
    for part in xml.split("<entry").skip(1) {
        let Some(end) = part.find("</entry>") else {
            bad += 1;
            continue;
        };
        let e = &part[..end];
        let vid = tag(e, "yt:videoId")
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        let cid = tag(e, "yt:channelId")
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        let published = tag(e, "published")
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        let ok_vid = youtube::parse(&format!("https://youtu.be/{vid}"))
            .map(|w| w.video_id == vid)
            .unwrap_or(false);
        let Some(pu) = iso_to_unix(&published) else {
            bad += 1;
            continue;
        };
        if !ok_vid || cid != channel_id {
            bad += 1;
            continue;
        }
        let author = tag(e, "author").and_then(|a| tag(a, "name")).map(xml_text);
        out.push(Video {
            video_id: vid,
            channel_id: cid,
            channel_title: author
                .filter(|a| !a.is_empty())
                .unwrap_or_else(|| feed_title.clone()),
            title: tag(e, "title")
                .map(xml_text)
                .unwrap_or_else(|| "(başlıksız)".into()),
            published,
            published_unix: pu,
        });
    }
    Ok((feed_title, out, bad))
}

/// Basit CSV satır ayrıştırma (RFC 4180 tırnakları, "" kaçışı).
fn csv_fields(line: &str) -> Vec<String> {
    let (mut out, mut cur, mut q) = (vec![], String::new(), false);
    let mut it = line.chars().peekable();
    while let Some(c) = it.next() {
        match (c, q) {
            ('"', true) if it.peek() == Some(&'"') => {
                cur.push('"');
                it.next();
            }
            ('"', _) => q = !q,
            (',', false) => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

#[derive(Debug, Default, PartialEq)]
pub struct ImportReport {
    pub channels: Vec<Channel>,
    pub invalid: usize,
    pub duplicate: usize,
    pub header: bool,
}

/// Takeout abonelik CSV'si: başlık + "Kanal kimliği, Kanal URL'si, Kanal adı" sütunları
/// (İngilizce: "Channel Id,Channel Url,Channel Title"; dil sürümüne göre başlık değişir, sütun sırası
/// aynıdır). Kimlik 1. sütundan; yoksa 2. sütundaki /channel/UC… adresinden alınır. Başlık satırı ve
/// boş satırlar sayılmaz. `existing` içindeki ve dosya içindeki tekrarlar `duplicate` sayılır.
pub fn import_csv(text: &str, existing: &[String], now_unix: i64) -> ImportReport {
    let mut r = ImportReport::default();
    let mut seen: Vec<String> = existing.to_vec();
    for (i, raw) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = raw.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let f = csv_fields(line);
        let id = f
            .first()
            .map(|s| s.trim().to_string())
            .filter(|s| valid_channel_id(s))
            .or_else(|| f.get(1).and_then(|u| parse_channel(u).ok()));
        let Some(id) = id else {
            if i == 0 {
                r.header = true;
            } else {
                r.invalid += 1;
            }
            continue;
        };
        if seen.contains(&id) {
            r.duplicate += 1;
            continue;
        }
        seen.push(id.clone());
        let title = f
            .get(2)
            .map(|t| xml_text(t))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| id.clone());
        r.channels.push(Channel {
            id,
            title,
            added_unix: now_unix,
        });
    }
    r
}

/// Yeni videoları ekle; video kimliğine göre tekilleştir; yeni → eski sırala; üst sınırı uygula.
/// Dönen değer: listeye yeni giren video sayısı.
pub fn merge(videos: &mut Vec<Video>, fresh: Vec<Video>) -> usize {
    let mut added = 0;
    for v in fresh {
        match videos.iter_mut().find(|x| x.video_id == v.video_id) {
            Some(x) => *x = v,
            None => {
                videos.push(v);
                added += 1;
            }
        }
    }
    videos.sort_by(|a, b| {
        b.published_unix
            .cmp(&a.published_unix)
            .then(a.video_id.cmp(&b.video_id))
    });
    videos.truncate(MAX_VIDEOS);
    added
}

/// Yerel filtre (yalnız takip edilen kanalların saklanan videoları; genel YouTube araması değil).
pub fn filter<'a>(videos: &'a [Video], q: &str) -> Vec<&'a Video> {
    let words: Vec<String> = q.split_whitespace().map(|w| w.to_lowercase()).collect();
    videos
        .iter()
        .filter(|v| {
            let hay = format!("{} {}", v.title, v.channel_title).to_lowercase();
            words.iter().all(|w| hay.contains(w))
        })
        .collect()
}

pub fn to_json(channels: &[Channel], videos: &[Video], refreshed_unix: Option<i64>) -> Value {
    json!({"version": 1,
        "channels": channels.iter().map(|c| json!({"id": c.id, "title": c.title, "added_unix": c.added_unix})).collect::<Vec<_>>(),
        "videos": videos.iter().map(|v| json!({"video_id": v.video_id, "channel_id": v.channel_id, "channel_title": v.channel_title,
            "title": v.title, "published": v.published, "published_unix": v.published_unix})).collect::<Vec<_>>(),
        "refreshed_unix": refreshed_unix})
}

/// Diskten yükleme: geçersiz kimlikli kayıtlar atlanır.
pub fn from_json(v: &Value) -> (Vec<Channel>, Vec<Video>, Option<i64>) {
    let channels: Vec<Channel> = v["channels"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|c| {
                    let id = c["id"].as_str()?;
                    valid_channel_id(id).then(|| Channel {
                        id: id.to_string(),
                        title: c["title"].as_str().unwrap_or(id).to_string(),
                        added_unix: c["added_unix"].as_i64().unwrap_or(0),
                    })
                })
                .take(MAX_CHANNELS)
                .collect()
        })
        .unwrap_or_default();
    let ids: Vec<&str> = channels.iter().map(|c| c.id.as_str()).collect();
    let videos: Vec<Video> = v["videos"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    let vid = x["video_id"].as_str()?;
                    let cid = x["channel_id"].as_str()?;
                    let ok = youtube::parse(&format!("https://youtu.be/{vid}"))
                        .map(|w| w.video_id == vid)
                        .unwrap_or(false);
                    (ok && ids.contains(&cid)).then(|| Video {
                        video_id: vid.into(),
                        channel_id: cid.into(),
                        channel_title: x["channel_title"].as_str().unwrap_or("").into(),
                        title: x["title"].as_str().unwrap_or("").into(),
                        published: x["published"].as_str().unwrap_or("").into(),
                        published_unix: x["published_unix"].as_i64().unwrap_or(0),
                    })
                })
                .take(MAX_VIDEOS)
                .collect()
        })
        .unwrap_or_default();
    (channels, videos, v["refreshed_unix"].as_i64())
}

#[cfg(test)]
mod tests {
    use super::*;
    const C1: &str = "UC4QobU6STFB0P71PMvOGN5A";
    const C2: &str = "UC_x5XG1OV2P6uZZ5FSM9Ttw";

    #[test]
    fn channel_inputs() {
        assert_eq!(parse_channel(C1).unwrap(), C1);
        assert_eq!(
            parse_channel(&format!("https://www.youtube.com/channel/{C1}")).unwrap(),
            C1
        );
        assert_eq!(
            parse_channel(&format!("youtube.com/channel/{C1}/videos?view=0")).unwrap(),
            C1
        );
        assert_eq!(
            parse_channel(&format!("http://www.youtube.com/channel/{C1}")).unwrap(),
            C1
        );
        assert!(parse_channel("@GoogleDevelopers").is_err());
        assert!(parse_channel("https://www.youtube.com/@GoogleDevelopers")
            .unwrap_err()
            .contains("@ad"));
        assert!(parse_channel(&format!("https://youtube.com.evil.example/channel/{C1}")).is_err());
        assert!(parse_channel(&format!("https://evil@www.youtube.com/channel/{C1}")).is_err());
        assert!(parse_channel("https://www.youtube.com/channel/UCshort").is_err());
        assert!(parse_channel(&format!("javascript:alert(1)//{C1}")).is_err());
        assert_eq!(
            feed_url(C1).unwrap(),
            format!("https://www.youtube.com/feeds/videos.xml?channel_id={C1}")
        );
        assert!(feed_url("UC../../x").is_none());
    }

    #[test]
    fn atom() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns:yt="http://www.youtube.com/xml/schemas/2015" xmlns="http://www.w3.org/2005/Atom">
 <link rel="self" href="x"/><id>yt:channel:{c}</id><yt:channelId>{c}</yt:channelId>
 <title>jawed &amp; co</title><author><name>jawed</name></author>
 <entry><id>yt:video:jNQXAC9IVRw</id><yt:videoId>jNQXAC9IVRw</yt:videoId><yt:channelId>{c}</yt:channelId>
  <title>Me at the zoo &lt;b&gt;</title><author><name>jawed</name></author><published>2005-04-24T03:31:52+00:00</published></entry>
 <entry><yt:videoId>bad</yt:videoId><yt:channelId>{c}</yt:channelId><title>x</title><published>2020-01-01T00:00:00+00:00</published></entry>
 <entry><yt:videoId>M7lc1UVf-VE</yt:videoId><yt:channelId>UCaaaaaaaaaaaaaaaaaaaaaa</yt:channelId><title>baska kanal</title><published>2020-01-01T00:00:00+00:00</published></entry>
</feed>"#,
            c = C1
        );
        let (t, v, bad) = parse_feed(&xml, C1).unwrap();
        assert_eq!(t, "jawed & co");
        assert_eq!(v.len(), 1);
        assert_eq!(bad, 2);
        assert_eq!(v[0].title, "Me at the zoo <b>");
        assert_eq!(v[0].published_unix, 1114313512);
        assert!(parse_feed("<html>", C1).is_err());
    }

    #[test]
    fn takeout_csv() {
        let csv = format!("\u{feff}Channel Id,Channel Url,Channel Title\r\n{C1},http://www.youtube.com/channel/{C1},jawed\r\n,http://www.youtube.com/channel/{C2},\"Google, for \"\"Developers\"\"\"\r\nbozuk,satır,x\r\n{C1},http://www.youtube.com/channel/{C1},jawed tekrar\r\n\r\nUCbbbbbbbbbbbbbbbbbbbbbb,x,önceden var\r\n");
        let r = import_csv(&csv, &["UCbbbbbbbbbbbbbbbbbbbbbb".to_string()], 7);
        assert!(r.header);
        assert_eq!(r.channels.len(), 2);
        assert_eq!(r.channels[1].id, C2);
        assert_eq!(r.channels[1].title, "Google, for \"Developers\"");
        assert_eq!((r.invalid, r.duplicate), (1, 2));
        let tr = import_csv(
            &format!("Kanal Kimliği,Kanal URL'si,Kanal Başlığı\n{C2},x,y\n"),
            &[],
            0,
        );
        assert!(tr.header && tr.channels.len() == 1);
    }

    #[test]
    fn merge_filter_store() {
        let v = |id: &str, t: i64, title: &str| Video {
            video_id: id.into(),
            channel_id: C1.into(),
            channel_title: "jawed".into(),
            title: title.into(),
            published: String::new(),
            published_unix: t,
        };
        let mut all = vec![v("jNQXAC9IVRw", 10, "Me at the zoo")];
        let n = merge(
            &mut all,
            vec![
                v("M7lc1UVf-VE", 20, "Yeni"),
                v("jNQXAC9IVRw", 10, "Me at the zoo (güncel)"),
            ],
        );
        assert_eq!(n, 1);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].video_id, "M7lc1UVf-VE");
        assert_eq!(all[1].title, "Me at the zoo (güncel)");
        assert_eq!(filter(&all, "ZOO jawed").len(), 1);
        assert_eq!(filter(&all, "").len(), 2);
        let ch = vec![Channel {
            id: C1.into(),
            title: "jawed".into(),
            added_unix: 1,
        }];
        let (c2, v2, r) = from_json(&to_json(&ch, &all, Some(5)));
        assert_eq!((c2, v2.len(), r), (ch, 2, Some(5)));
        let (_, v3, _) = from_json(&to_json(&[], &all, None));
        assert!(v3.is_empty(), "takipte olmayan kanalın videoları yüklenmez");
    }
}
