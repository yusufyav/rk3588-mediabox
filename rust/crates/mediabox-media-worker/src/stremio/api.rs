//! The Stremio account API (`media/stremio/api.py`).
//!
//! Session, the installed addon collection and the user's library come from
//! here. `authKey: null` is a supported call: it returns the default addon
//! collection, which is why the media core works without anybody signing in.
//!
//! Credentials are never stored. The auth key a login returns is, `0600`,
//! because that is what the appliance needs and the password is not.

use crate::error::MediaError;
use crate::http;
use crate::log;
use crate::py;
use serde_json::{Map, Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

const LOGGER: &str = "media.stremio.api";

pub const DEFAULT_API_URL: &str = "https://api.strem.io/api";

/// The API answers `{"result": …}` or `{"error": {…}}` with HTTP 200, so the
/// status alone never says whether a call worked.
pub fn result(payload: Value, call: &str) -> Result<Value, MediaError> {
    let Value::Object(mut payload) = payload else {
        return Err(MediaError::upstream(format!(
            "{call} did not return an object"
        )));
    };
    if let Some(error) = payload.get("error").filter(|error| py::truthy(error)) {
        let message = match error {
            Value::Object(error) => match error.get("message") {
                None | Some(Value::Null) => "None".to_string(),
                Some(Value::String(text)) => text.clone(),
                Some(other) => python_str(other),
            },
            Value::String(text) => text.clone(),
            other => python_str(other),
        };
        return Err(MediaError::upstream(format!("{call} failed: {message}"))
            .with_details(json!({"call": call})));
    }
    payload.remove("result").ok_or_else(|| {
        MediaError::upstream(format!("{call} returned neither a result nor an error"))
    })
}

fn python_str(value: &Value) -> String {
    py::py_str(value)
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StoredSession {
    pub auth_key: Option<String>,
    pub user_id: Option<String>,
    pub email: Option<String>,
}

impl StoredSession {
    pub fn as_json(&self) -> Value {
        json!({"authKey": self.auth_key, "userId": self.user_id, "email": self.email})
    }
}

/// Persists the auth key, and only the auth key.
#[derive(Debug)]
pub struct SessionStore {
    path: Option<PathBuf>,
    session: Mutex<StoredSession>,
    /// The file says what `session` does: a sign-in that could not be
    /// written lasts until this process ends, and whoever signed in is told.
    saved: AtomicBool,
}

/// `Path.with_suffix(".tmp")`.
fn with_tmp_suffix(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = match name.rfind('.') {
        Some(at) if at > 0 => &name[..at],
        _ => name.as_str(),
    };
    path.with_file_name(format!("{stem}.tmp"))
}

impl SessionStore {
    pub fn new(path: Option<&str>) -> Self {
        let path = path.filter(|p| !p.is_empty()).map(PathBuf::from);
        let session = path.as_deref().map(Self::load).unwrap_or_default();
        Self {
            path,
            session: Mutex::new(session),
            saved: AtomicBool::new(true),
        }
    }

    fn load(path: &Path) -> StoredSession {
        let Ok(raw) = fs::read(path) else {
            return StoredSession::default();
        };
        let Ok(Value::Object(raw)) = serde_json::from_slice::<Value>(&raw) else {
            return StoredSession::default();
        };
        let text = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_string);
        StoredSession {
            auth_key: text("authKey"),
            user_id: text("userId"),
            email: text("email"),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn get(&self) -> StoredSession {
        self.session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Kept in memory, and written atomically: a `0600` sibling first, then
    /// renamed over the file.
    pub fn set(&self, session: StoredSession) {
        let mut current = self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *current = session;
        let Some(path) = &self.path else {
            return;
        };
        let written = Self::write(path, &current);
        self.saved.store(written.is_ok(), Ordering::SeqCst);
        if let Err(error) = written {
            log::warning(
                LOGGER,
                &format!("Stremio session could not be persisted: {error}"),
            );
        }
    }

    fn write(path: &Path, session: &StoredSession) -> std::io::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let temporary = with_tmp_suffix(path);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        // A sibling left by an older writer keeps its mode on open.
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
        file.write_all(&py::json_dumps_ascii(&session.as_json()))?;
        drop(file);
        fs::rename(&temporary, path)
    }

    pub fn clear(&self) {
        self.set(StoredSession::default());
        if let Some(path) = &self.path {
            let _ = fs::remove_file(path);
            // No file is nobody signed in, whether or not one was written.
            if !path.exists() {
                self.saved.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Whether the session will still be this one after a restart.
    pub fn saved(&self) -> bool {
        self.saved.load(Ordering::SeqCst)
    }
}

#[derive(Debug)]
pub struct StremioApi {
    pub api_url: String,
    pub store: SessionStore,
    pub timeout_seconds: f64,
}

impl StremioApi {
    pub fn new(api_url: &str, store: SessionStore) -> Self {
        Self {
            api_url: api_url.trim_end_matches('/').to_string(),
            store,
            timeout_seconds: 15.0,
        }
    }

    fn call(&self, method: &str, payload: Value) -> Result<Value, MediaError> {
        let url = format!("{}/{method}", self.api_url);
        result(
            http::post_json(
                &url,
                &payload,
                self.timeout_seconds,
                &http::Access::Account {
                    origin: self.api_url.clone(),
                },
            )?,
            method,
        )
    }

    pub fn login(
        &self,
        email: Option<&Value>,
        password: Option<&Value>,
    ) -> Result<StoredSession, MediaError> {
        let (Some(Value::String(email)), Some(Value::String(password))) = (email, password) else {
            return Err(MediaError::invalid_request(
                "email and password are required",
            ));
        };
        if email.is_empty() || password.is_empty() {
            return Err(MediaError::invalid_request(
                "email and password are required",
            ));
        }
        let result = self.call(
            "login",
            json!({"type": "Login", "email": email, "password": password, "facebook": false}),
        )?;
        let auth_key = result
            .get("authKey")
            .and_then(Value::as_str)
            .filter(|key| !key.is_empty())
            .ok_or_else(|| MediaError::upstream("login returned no auth key"))?;
        let (user_id, account_email) = match result.get("user") {
            Some(Value::Object(user)) => (
                user.get("_id").and_then(Value::as_str).map(str::to_string),
                user.get("email")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            ),
            _ => (None, Some(email.clone())),
        };
        let session = StoredSession {
            auth_key: Some(auth_key.to_string()),
            user_id,
            email: account_email,
        };
        self.store.set(session.clone());
        Ok(session)
    }

    pub fn logout(&self) {
        let session = self.store.get();
        if let Some(auth_key) = session.auth_key.filter(|key| !key.is_empty())
            && let Err(error) = self.call("logout", json!({"type": "Logout", "authKey": auth_key}))
            && error.code == "UPSTREAM_FAILED"
        {
            log::info(
                LOGGER,
                &format!("Stremio logout was refused upstream: {}", error.message),
            );
        }
        self.store.clear();
    }

    pub fn get_user(&self) -> Result<Option<Map<String, Value>>, MediaError> {
        let Some(auth_key) = self.store.get().auth_key.filter(|k| !k.is_empty()) else {
            return Ok(None);
        };
        let result = self.call("getUser", json!({"type": "GetUser", "authKey": auth_key}))?;
        Ok(match result {
            Value::Object(user) => Some(user),
            _ => None,
        })
    }

    /// `premiumPrefs/saveCatalogWeights` and `premiumPrefs/saveStreamPresets`
    /// (stremio-core's `SaveCatalogWeights`, `SaveStreamPresets`): the
    /// account's content settings, or its stream presets, replaced whole.
    /// Made as the account `auth_key` names, which the caller took with the
    /// state it sends: never as whoever is signed in by the time it is sent.
    pub fn save_premium_prefs(
        &self,
        auth_key: &str,
        field: &str,
        value: Value,
    ) -> Result<(), MediaError> {
        if auth_key.is_empty() {
            return Err(MediaError::upstream("nobody is signed in"));
        }
        let auth_key = auth_key.to_string();
        let (method, kind) = match field {
            "catalogWeights" => ("premiumPrefs/saveCatalogWeights", "SaveCatalogWeights"),
            "streamPresets" => ("premiumPrefs/saveStreamPresets", "SaveStreamPresets"),
            _ => return Err(MediaError::internal()),
        };
        let mut payload = serde_json::Map::new();
        payload.insert("type".into(), Value::String(kind.into()));
        payload.insert("authKey".into(), Value::String(auth_key));
        payload.insert(field.into(), value);
        self.call(method, Value::Object(payload))?;
        Ok(())
    }

    /// The installed addons, or Stremio's defaults when nobody is signed in.
    pub fn addon_collection(&self) -> Result<Vec<Map<String, Value>>, MediaError> {
        let session = self.store.get();
        let result = self.call(
            "addonCollectionGet",
            json!({"type": "AddonCollectionGet", "authKey": session.auth_key, "update": true}),
        )?;
        let Some(Value::Array(addons)) = result.get("addons") else {
            return Err(MediaError::upstream(
                "addonCollectionGet returned no addons",
            ));
        };
        Ok(addons
            .iter()
            .filter_map(|e| e.as_object().cloned())
            .collect())
    }

    /// Every record in the account's library, the removed ones included.
    pub fn library(&self) -> Result<Vec<Map<String, Value>>, MediaError> {
        let Some(auth_key) = self.store.get().auth_key.filter(|k| !k.is_empty()) else {
            return Ok(Vec::new());
        };
        let result = self.call(
            "datastoreGet",
            json!({
                "type": "DatastoreGet",
                "authKey": auth_key,
                "collection": "libraryItem",
                "all": true,
                "ids": [],
            }),
        )?;
        Ok(match result {
            Value::Array(entries) => entries
                .into_iter()
                .filter_map(|e| match e {
                    Value::Object(map) => Some(map),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        })
    }

    /// Writes records back to the account. Nothing is written for somebody
    /// who is not signed in.
    pub fn datastore_put(&self, changes: Vec<Value>) -> Result<(), MediaError> {
        self.datastore_put_as(self.store.get().auth_key.as_deref(), changes)
    }

    /// [`Self::datastore_put`] for the account `auth_key` names: the one a
    /// read-modify-write read from, whoever is signed in by the time it writes.
    pub fn datastore_put_as(
        &self,
        auth_key: Option<&str>,
        changes: Vec<Value>,
    ) -> Result<(), MediaError> {
        let Some(auth_key) = auth_key.filter(|k| !k.is_empty()) else {
            return Err(MediaError::invalid_request(
                "nobody is signed in to a Stremio account",
            ));
        };
        self.call(
            "datastorePut",
            json!({
                "type": "DatastorePut",
                "authKey": auth_key,
                "collection": "libraryItem",
                "changes": changes,
            }),
        )?;
        Ok(())
    }

    /// One title's record, removed or not; `None` if it has none.
    pub fn library_item(&self, item_id: &str) -> Result<Option<Map<String, Value>>, MediaError> {
        self.library_item_as(self.store.get().auth_key.as_deref(), item_id)
    }

    /// [`Self::library_item`] as the account `auth_key` names.
    pub fn library_item_as(
        &self,
        auth_key: Option<&str>,
        item_id: &str,
    ) -> Result<Option<Map<String, Value>>, MediaError> {
        let Some(auth_key) = auth_key.filter(|k| !k.is_empty()) else {
            return Ok(None);
        };
        let result = self.call(
            "datastoreGet",
            json!({
                "type": "DatastoreGet",
                "authKey": auth_key,
                "collection": "libraryItem",
                "all": false,
                "ids": [item_id],
            }),
        )?;
        let Value::Array(entries) = result else {
            return Ok(None);
        };
        Ok(entries.into_iter().find_map(|entry| match entry {
            Value::Object(map) if record_id(&map) == Some(item_id) => Some(map),
            _ => None,
        }))
    }
}

/// `entry.get("_id") or entry.get("id")`, when it is a string.
pub fn record_id(record: &Map<String, Value>) -> Option<&str> {
    match record.get("_id") {
        Some(value) if py::truthy(value) => value.as_str(),
        _ => record.get("id").and_then(Value::as_str),
    }
}
