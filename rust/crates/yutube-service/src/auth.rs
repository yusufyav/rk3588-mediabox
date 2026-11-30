//! What the service asks YouTube with: the owner's API key, or the Google
//! account signed in on this device. Both come from where the product already
//! keeps them -- /etc/mediabox/yutube-google-oauth.conf (read the way
//! packaging/mediabox-yutube reads it: three keys, never run as shell) and the
//! session apps/yutube saved in $STATE/account.json (0600). Nothing here is
//! ever printed: the Debug forms say only that a secret exists.

use std::fmt;
use std::path::Path;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::Error;

pub const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
pub const READ_SCOPE: &str = "https://www.googleapis.com/auth/youtube.readonly";

fn write_scope(s: &str) -> bool {
    s == "https://www.googleapis.com/auth/youtube.force-ssl"
        || s == "https://www.googleapis.com/auth/youtube"
}

#[derive(Clone, PartialEq)]
pub struct Client {
    pub id: String,
    pub secret: Option<String>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Client(<id>, secret: {})", self.secret.is_some())
    }
}

impl Client {
    /// The short fingerprint apps/yutube stores beside a refresh token, so a
    /// session made with another client is never used with this one.
    pub fn fingerprint(&self) -> String {
        Sha256::digest(self.id.as_bytes())
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

#[derive(Clone, Default)]
pub struct DeviceConfig {
    pub api_key: Option<String>,
    pub client: Option<Client>,
}

impl fmt::Debug for DeviceConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "DeviceConfig(api_key: {}, client: {:?})",
            self.api_key.is_some(),
            self.client
        )
    }
}

/// The owner's configuration file. Only the keys the launcher reads are
/// taken; a TV (device-code) client, when named, is the client in use, as the
/// launcher arranges.
pub fn parse_device_config(text: &str) -> DeviceConfig {
    let get = |want: &str| {
        text.lines()
            .filter_map(|l| l.strip_prefix(want)?.strip_prefix('='))
            .map(|v| v.trim().to_string())
            .rfind(|v| !v.is_empty())
    };
    let api_key = get("YUTUBE_YOUTUBE_API_KEY");
    let desktop = get("YUTUBE_GOOGLE_OAUTH_CLIENT_ID").map(|id| Client {
        id,
        secret: get("YUTUBE_GOOGLE_OAUTH_CLIENT_SECRET"),
    });
    let tv = get("YUTUBE_GOOGLE_TV_CLIENT_ID").map(|id| Client {
        id,
        secret: get("YUTUBE_GOOGLE_TV_CLIENT_SECRET"),
    });
    DeviceConfig {
        api_key,
        client: tv.or(desktop),
    }
}

/// A saved session's refresh token, when it belongs to `client`.
pub fn parse_saved_session(text: &str, client: &Client) -> Option<String> {
    let v: Value = serde_json::from_str(text).ok()?;
    if v["client"].as_str()? != client.fingerprint() {
        return None;
    }
    v["refresh_token"]
        .as_str()
        .filter(|t| !t.is_empty() && t.len() < 2048)
        .map(String::from)
}

#[derive(Clone)]
pub enum Credentials {
    None,
    ApiKey(String),
    Account {
        client: Client,
        refresh: String,
        api_key: Option<String>,
    },
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => write!(f, "Credentials::None"),
            Self::ApiKey(_) => write!(f, "Credentials::ApiKey(<gizli>)"),
            Self::Account { api_key, .. } => write!(
                f,
                "Credentials::Account(<gizli>, api_key: {})",
                api_key.is_some()
            ),
        }
    }
}

impl Credentials {
    /// From the device's own files; a missing or unreadable file is just
    /// "not configured".
    pub fn from_device(config: &Path, session: &Path) -> Self {
        let cfg = std::fs::read_to_string(config)
            .map(|t| parse_device_config(&t))
            .unwrap_or_default();
        let saved = cfg
            .client
            .as_ref()
            .and_then(|c| parse_saved_session(&std::fs::read_to_string(session).ok()?, c));
        match (cfg.client, saved, cfg.api_key) {
            (Some(client), Some(refresh), api_key) => Self::Account {
                client,
                refresh,
                api_key,
            },
            (_, _, Some(key)) => Self::ApiKey(key),
            _ => Self::None,
        }
    }

    pub fn signed_in(&self) -> bool {
        matches!(self, Self::Account { .. })
    }
}

pub struct AccessToken {
    pub token: String,
    pub expires_in_s: u64,
    pub write: bool,
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "AccessToken(<gizli>, {} s, write: {})",
            self.expires_in_s, self.write
        )
    }
}

/// The refresh request body (form-encoded).
pub fn refresh_form(client: &Client, refresh: &str) -> String {
    let enc = |s: &str| -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect()
    };
    let mut form = format!(
        "client_id={}&grant_type=refresh_token&refresh_token={}",
        enc(&client.id),
        enc(refresh)
    );
    if let Some(secret) = &client.secret {
        form += &format!("&client_secret={}", enc(secret));
    }
    form
}

/// Google's token reply.
pub fn parse_token(status: u16, raw: &[u8]) -> Result<AccessToken, Error> {
    let v: Value = serde_json::from_slice(raw).unwrap_or(Value::Null);
    if status != 200 {
        return Err(match v["error"].as_str().unwrap_or("") {
            "invalid_grant" | "invalid_client" | "unauthorized_client" => Error::SignedOut,
            _ if status >= 500 => Error::Server(status),
            _ => Error::Forbidden(format!("token HTTP {status}")),
        });
    }
    let token = v["access_token"].as_str().unwrap_or("");
    if token.is_empty()
        || !v["token_type"]
            .as_str()
            .unwrap_or("")
            .eq_ignore_ascii_case("bearer")
    {
        return Err(Error::Malformed("token".into()));
    }
    let scopes = v["scope"].as_str().unwrap_or("");
    if !scopes.is_empty() && !scopes.split(' ').any(|s| s == READ_SCOPE || write_scope(s)) {
        return Err(Error::Forbidden("YouTube izni yok".into()));
    }
    Ok(AccessToken {
        token: token.to_string(),
        expires_in_s: v["expires_in"].as_u64().unwrap_or(3600).clamp(60, 86_400),
        write: scopes.split(' ').any(write_scope),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_launchers_keys_are_read_and_a_tv_client_wins() {
        let c = parse_device_config(
            "X=1\nYUTUBE_GOOGLE_OAUTH_CLIENT_ID=desk\nYUTUBE_GOOGLE_OAUTH_CLIENT_SECRET=s\n",
        );
        assert_eq!(
            c.client,
            Some(Client {
                id: "desk".into(),
                secret: Some("s".into())
            })
        );
        assert_eq!(c.api_key, None);
        let c = parse_device_config(
            "YUTUBE_GOOGLE_OAUTH_CLIENT_ID=desk\nYUTUBE_GOOGLE_TV_CLIENT_ID=tv\nYUTUBE_YOUTUBE_API_KEY=k",
        );
        assert_eq!(c.client.unwrap().id, "tv");
        assert_eq!(c.api_key.as_deref(), Some("k"));
    }

    #[test]
    fn a_session_of_another_client_is_not_used() {
        let mine = Client {
            id: "mine".into(),
            secret: None,
        };
        let other = Client {
            id: "other".into(),
            secret: None,
        };
        let saved = format!(
            r#"{{"version":1,"client":"{}","refresh_token":"r"}}"#,
            mine.fingerprint()
        );
        assert_eq!(parse_saved_session(&saved, &mine).as_deref(), Some("r"));
        assert_eq!(parse_saved_session(&saved, &other), None);
        assert_eq!(mine.fingerprint().len(), 16);
    }

    #[test]
    fn secrets_never_reach_a_debug_line() {
        let c = Credentials::Account {
            client: Client {
                id: "id-123".into(),
                secret: Some("sec-456".into()),
            },
            refresh: "ref-789".into(),
            api_key: Some("key-0".into()),
        };
        let line = format!(
            "{c:?} {:?}",
            DeviceConfig {
                api_key: Some("key-0".into()),
                client: None
            }
        );
        for secret in ["id-123", "sec-456", "ref-789", "key-0"] {
            assert!(!line.contains(secret), "{line}");
        }
    }

    #[test]
    fn a_revoked_session_reads_as_signed_out() {
        assert_eq!(
            parse_token(400, br#"{"error":"invalid_grant"}"#).unwrap_err(),
            Error::SignedOut
        );
        let t = parse_token(
            200,
            br#"{"access_token":"a","token_type":"Bearer","expires_in":3599,"scope":"https://www.googleapis.com/auth/youtube.force-ssl"}"#,
        )
        .unwrap();
        assert!(t.write);
        assert_eq!(t.expires_in_s, 3599);
    }
}
