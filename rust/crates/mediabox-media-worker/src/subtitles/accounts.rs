//! OpenSubtitles.com as the viewer set it up from the settings: the
//! application's key, the accounts signed in to, which one is used, and
//! whether the provider takes part at all.
//!
//! Kept in `opensubtitles-accounts.json` beside the subtitle cache, root's
//! and mode 0600, never in a release (the capture takes nothing of
//! `/var/lib/mediabox-media-worker`). The key and the passwords go in and are
//! never given back: what is answered says that a key is kept, the accounts'
//! names, and what OpenSubtitles.com last said of each.
//!
//! The older way, `/etc/mediabox-opensubtitles.env` or systemd credentials,
//! still works while nothing has been set here: the first change from the
//! settings starts the file from those values.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::opensubtitles::{Credentials, DEFAULT_USER_AGENT, Verdict};

pub const FILE: &str = "opensubtitles-accounts.json";

/// One account, as kept.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Account {
    pub username: String,
    pub password: String,
    /// What OpenSubtitles.com said of it when it was added: `ok`, or
    /// `refused` once a login was turned down.
    pub state: String,
}

/// The whole of it, as kept.
#[derive(Clone, PartialEq, Eq)]
pub struct Saved {
    pub api_key: Option<String>,
    pub accounts: Vec<Account>,
    /// The account used; none: the application's own quota.
    pub active: Option<String>,
    /// Whether OpenSubtitles.com takes part at all.
    pub enabled: bool,
}

impl Default for Saved {
    fn default() -> Self {
        Self { api_key: None, accounts: Vec::new(), active: None, enabled: true }
    }
}

impl std::fmt::Debug for Saved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Saved")
            .field("key", &self.api_key.is_some())
            .field("accounts", &self.accounts.iter().map(|a| a.username.as_str()).collect::<Vec<_>>())
            .field("active", &self.active)
            .field("enabled", &self.enabled)
            .finish()
    }
}

impl Saved {
    /// From what the worker started with: the key and the one account of
    /// the environment file.
    pub fn from_credentials(credentials: &Credentials) -> Self {
        // Trimmed, and nothing when nothing is left: what the settings write
        // is what they read back.
        let key = credentials.api_key.as_deref().map(str::trim).filter(|key| !key.is_empty());
        let mut saved = Saved { api_key: key.map(str::to_string), ..Saved::default() };
        if let (Some(username), Some(password)) = (&credentials.username, &credentials.password)
            && !username.is_empty()
            && !password.is_empty()
        {
            saved.accounts.push(Account { username: username.clone(), password: password.clone(), state: "ok".into() });
            saved.active = Some(username.clone());
        }
        saved
    }

    /// What the provider is built with: the key and the account in use.
    /// Nothing at all unless all three are there and it is on -- the key
    /// alone is not a provider the settings can show as on, and nothing is
    /// searched or downloaded with it.
    pub fn credentials(&self) -> Credentials {
        match (self.enabled, self.key(), self.account()) {
            (true, Some(key), Some(account)) => Credentials {
                api_key: Some(key.to_string()),
                username: Some(account.username.clone()),
                password: Some(account.password.clone()),
                user_agent: DEFAULT_USER_AGENT.into(),
            },
            _ => Credentials::default(),
        }
    }

    pub fn key(&self) -> Option<&str> {
        self.api_key.as_deref().filter(|key| !key.is_empty())
    }

    /// The account in use, if it is one kept.
    pub fn account(&self) -> Option<&Account> {
        self.active.as_deref().and_then(|name| self.accounts.iter().find(|a| a.username == name))
    }

    /// As kept in the file -- the key and the passwords with it.
    fn as_kept(&self) -> Value {
        json!({
            "apiKey": self.api_key,
            "accounts": self.accounts.iter().map(|a| json!({"username": a.username, "password": a.password, "state": a.state})).collect::<Vec<_>>(),
            "active": self.active,
            "enabled": self.enabled,
        })
    }

    /// The file as it was written, or nothing: every field there and of
    /// its type, each account whole, the account in use one of them.
    /// Anything else is not these settings, and is refused rather than
    /// filled in with defaults (an "enabled" gone must not read as on).
    fn from_kept(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let optional_text = |name: &str| -> Option<Option<String>> {
            match object.get(name)? {
                Value::Null => Some(None),
                Value::String(text) if !text.is_empty() => Some(Some(text.clone())),
                _ => None,
            }
        };
        let api_key = optional_text("apiKey")?;
        let active = optional_text("active")?;
        let enabled = object.get("enabled")?.as_bool()?;
        let mut accounts = Vec::new();
        for entry in object.get("accounts")?.as_array()? {
            let text = |name: &str| entry.get(name).and_then(Value::as_str).map(str::to_string);
            let (username, password, state) = (text("username")?, text("password")?, text("state")?);
            if username.is_empty() || password.is_empty() || state.is_empty() {
                return None;
            }
            accounts.push(Account { username, password, state });
        }
        // One account is what the settings keep.
        if accounts.len() > 1 {
            return None;
        }
        if let Some(name) = &active
            && !accounts.iter().any(|account| &account.username == name)
        {
            return None;
        }
        Some(Saved { api_key, accounts, active, enabled })
    }

    /// What the settings show: no key, no password.
    pub fn as_json(&self) -> Value {
        json!({
            "keySet": self.api_key.as_deref().is_some_and(|key| !key.is_empty()),
            "enabled": self.enabled,
            "active": self.active,
            "accounts": self.accounts.iter().map(|a| json!({"username": a.username, "state": a.state})).collect::<Vec<_>>(),
        })
    }
}

/// The file, and what was read from it.
pub struct Store {
    path: Option<PathBuf>,
}

impl Store {
    pub fn new(directory: Option<&Path>) -> Self {
        Self { path: directory.map(|d| d.join(FILE)) }
    }

    /// What is kept: `Ok(None)` only when the settings never kept anything
    /// (no file). A file that cannot be read or is not what was written is
    /// an error, never the environment's values again.
    pub fn load(&self) -> std::io::Result<Option<Saved>> {
        let Some(path) = &self.path else {
            return Ok(None);
        };
        let raw = match std::fs::read(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        serde_json::from_slice(&raw)
            .ok()
            .and_then(|value| Saved::from_kept(&value))
            .map(Some)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "not the settings"))
    }

    /// Kept, root's and 0600, written whole or not at all.
    pub fn save(&self, saved: &Saved) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no place to keep the settings"));
        };
        let temporary = path.with_extension("json.part");
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&serde_json::to_vec(&saved.as_kept()).unwrap_or_default())?;
            file.sync_all()?;
        }
        std::fs::rename(&temporary, path)
    }
}

/// What a change from the settings came to, for the page to say.
pub fn verdict_error(verdict: Verdict) -> Option<crate::error::MediaError> {
    use crate::error::MediaError;
    match verdict {
        Verdict::Good => None,
        Verdict::KeyRefused => Some(MediaError::new(
            "OPENSUBTITLES_KEY_REFUSED",
            "OpenSubtitles.com did not accept the API key",
            400,
        )),
        Verdict::AccountRefused => Some(MediaError::new(
            "OPENSUBTITLES_ACCOUNT_REFUSED",
            "OpenSubtitles.com did not accept the username or password",
            400,
        )),
        Verdict::RateLimited => Some(MediaError::new(
            "OPENSUBTITLES_RATE_LIMITED",
            "OpenSubtitles.com asks to wait before trying again",
            429,
        )),
        Verdict::Unreachable => Some(MediaError::new(
            "OPENSUBTITLES_UNREACHABLE",
            "OpenSubtitles.com could not be reached",
            502,
        )),
    }
}
