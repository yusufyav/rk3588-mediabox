//! What the subtitle system keeps on disk, and for how long
//! (`media/subtitles/store.py`).
//!
//! ```text
//! files/     subtitles as the player is given them, named by the hash of
//!            their text; a corrected timeline is one more file here
//! sync/      one answer per (video, subtitle, algorithm)
//! speech/    what was heard in each sampled stretch of a video
//! reference/ what a video's own index said
//! provider/  which kept subtitle a provider's file became
//! ```
//!
//! The directory has a ceiling and the oldest entries go first. The layout,
//! the names and the JSON are the reference's, so a cache either one wrote
//! is read by the other.
//!
//! Every call blocks on the file system; the service makes them off the
//! HTTP executor.

use super::formats::{Document, parse_text};
use super::sync::Window;
use crate::digest::{digest, valid_key};
use crate::py;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

pub const DEFAULT_CEILING_BYTES: u64 = 64 * 1024 * 1024;
pub const FOLDERS: [&str; 5] = ["files", "sync", "speech", "reference", "provider"];
pub const EXTENSIONS: [&str; 4] = ["srt", "vtt", "ass", "ssa"];
/// Parsed subtitles kept in memory.
const DOCUMENTS: usize = 32;
/// Anything touched this recently is in use and is not pruned.
const IN_USE: Duration = Duration::from_secs(60);

static WRITERS: AtomicU64 = AtomicU64::new(0);

pub struct SubtitleStore {
    root: PathBuf,
    ceiling: u64,
    /// Insertion order, oldest first, as a Python dict keeps it.
    documents: Mutex<Vec<(String, Arc<Document>)>>,
}

impl SubtitleStore {
    /// The store under `root`, or under a new private temporary directory
    /// when there is none (`tempfile.mkdtemp(prefix="mediabox-subtitles-")`).
    pub fn new(root: Option<&Path>, ceiling: u64) -> std::io::Result<Self> {
        let root = match root {
            Some(root) => root.to_path_buf(),
            None => temporary_directory()?,
        };
        std::fs::create_dir_all(&root)?;
        for name in FOLDERS {
            let folder = root.join(name);
            let mut builder = std::fs::DirBuilder::new();
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o750);
            match builder.create(&folder) {
                Ok(()) => {}
                Err(error)
                    if error.kind() == std::io::ErrorKind::AlreadyExists && folder.is_dir() => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Self {
            root,
            ceiling,
            documents: Mutex::new(Vec::new()),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    // ------------------------------------------------------------ subtitles

    /// Keep a subtitle; its key is the hash of its text.
    pub fn put(&self, document: &Document) -> std::io::Result<String> {
        let text = document.text();
        let key = digest(&["subtitle", &text]);
        let path = self.file(&key, document.extension());
        if !path.exists() {
            self.write(&path, text.as_bytes())?;
        }
        self.remember(&key, document);
        Ok(key)
    }

    /// Keep a subtitle under a key the caller derived (a corrected one).
    pub fn put_as(&self, key: &str, document: &Document) -> std::io::Result<String> {
        self.write(
            &self.file(key, document.extension()),
            document.text().as_bytes(),
        )?;
        self.remember(key, document);
        Ok(key.to_string())
    }

    pub fn get(&self, key: &str) -> Option<Arc<Document>> {
        if !valid_key(key) {
            return None;
        }
        if let Some(found) = self.recall(key) {
            return Some(found);
        }
        let path = self.path(key)?;
        let raw = std::fs::read(path).ok()?;
        let text = String::from_utf8(raw).ok()?;
        let document = parse_text(&text).ok()?;
        self.remember(key, &document);
        self.recall(key)
    }

    pub fn path(&self, key: &str) -> Option<PathBuf> {
        if !valid_key(key) {
            return None;
        }
        EXTENSIONS
            .iter()
            .map(|extension| self.file(key, extension))
            .find(|candidate| candidate.exists())
    }

    /// The bytes of a kept subtitle and its format, for serving.
    pub fn read(&self, key: &str) -> Option<(Vec<u8>, String)> {
        let path = self.path(key)?;
        touch(&path).ok()?;
        let bytes = std::fs::read(&path).ok()?;
        let extension = path.extension()?.to_string_lossy().into_owned();
        Some((bytes, extension))
    }

    fn remember(&self, key: &str, document: &Document) {
        let mut documents = self.documents.lock().unwrap_or_else(|e| e.into_inner());
        match documents.iter_mut().find(|(k, _)| k == key) {
            // A dict keeps a re-assigned key where it was.
            Some(entry) => entry.1 = Arc::new(document.clone()),
            None => documents.push((key.to_string(), Arc::new(document.clone()))),
        }
        // The reference trimmed only on `put`; every insertion does here, so
        // the cache stays at its size whatever fills it.
        while documents.len() > DOCUMENTS {
            documents.remove(0);
        }
    }

    fn recall(&self, key: &str) -> Option<Arc<Document>> {
        let documents = self.documents.lock().unwrap_or_else(|e| e.into_inner());
        documents
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, d)| d.clone())
    }

    // --------------------------------------------------------- sync answers

    pub fn result(&self, video: &str, subtitle: &str, algorithm: &str) -> Option<Value> {
        self.load_json(
            &self
                .root
                .join("sync")
                .join(format!("{}.json", digest(&[video, subtitle, algorithm]))),
        )
    }

    pub fn keep_result(
        &self,
        video: &str,
        subtitle: &str,
        algorithm: &str,
        answer: &Value,
    ) -> std::io::Result<()> {
        self.save_json(
            &self
                .root
                .join("sync")
                .join(format!("{}.json", digest(&[video, subtitle, algorithm]))),
            answer,
        )
    }

    // ------------------------------------------------------------- provider

    fn provider_path(&self, provider: &str, file_id: &str) -> PathBuf {
        self.root
            .join("provider")
            .join(format!("{}.json", digest(&["provider", provider, file_id])))
    }

    /// The key a provider's file was kept under, if it still is.
    pub fn provider_file(&self, provider: &str, file_id: &str) -> Option<String> {
        let payload = self.load_json(&self.provider_path(provider, file_id))?;
        let key = payload.as_object()?.get("key")?.as_str()?.to_string();
        (valid_key(&key) && self.path(&key).is_some()).then_some(key)
    }

    pub fn keep_provider_file(
        &self,
        provider: &str,
        file_id: &str,
        key: &str,
    ) -> std::io::Result<()> {
        self.save_json(&self.provider_path(provider, file_id), &json!({"key": key}))
    }

    // ------------------------------------------------------------ reference

    fn reference_path(&self, video: &str, version: &str) -> PathBuf {
        self.root
            .join("reference")
            .join(format!("{}.json", digest(&["reference", video, version])))
    }

    /// What a video's own index said, read once per video.
    pub fn reference(&self, video: &str, version: &str) -> Option<Map<String, Value>> {
        match self.load_json(&self.reference_path(video, version))? {
            Value::Object(map) => Some(map),
            _ => None,
        }
    }

    pub fn keep_reference(
        &self,
        video: &str,
        version: &str,
        payload: &Value,
    ) -> std::io::Result<()> {
        self.save_json(&self.reference_path(video, version), payload)
    }

    // --------------------------------------------------------------- speech

    /// `evidence` names how it was heard; "" is the downmix.
    fn speech_path(&self, video: &str, evidence: &str) -> PathBuf {
        let name = if evidence.is_empty() {
            digest(&["speech", video])
        } else {
            digest(&["speech", video, evidence])
        };
        self.root.join("speech").join(format!("{name}.json"))
    }

    pub fn speech(&self, video: &str, evidence: &str) -> Vec<Window> {
        let Some(Value::Object(payload)) = self.load_json(&self.speech_path(video, evidence))
        else {
            return Vec::new();
        };
        let entries: Vec<Value> = match payload.get("windows") {
            None => Vec::new(),
            Some(Value::Array(items)) => items.clone(),
            // `for entry in <not a list>` raises outside the guarded loop.
            Some(_) => return Vec::new(),
        };
        entries.iter().filter_map(window_of).collect()
    }

    pub fn keep_speech(
        &self,
        video: &str,
        windows: &[Window],
        evidence: &str,
    ) -> std::io::Result<()> {
        let round = |v: f64| super::pyfloat::round(v, 3);
        let windows: Vec<Value> = windows
            .iter()
            .map(|w| {
                json!({
                    "start": round(w.start),
                    "end": round(w.end),
                    "speech": w.speech.iter().map(|(a, b)| json!([round(*a), round(*b)])).collect::<Vec<_>>(),
                })
            })
            .collect();
        self.save_json(
            &self.speech_path(video, evidence),
            &json!({"video": video, "windows": windows}),
        )
    }

    // ------------------------------------------------------------- plumbing

    fn file(&self, key: &str, extension: &str) -> PathBuf {
        self.root.join("files").join(format!("{key}.{extension}"))
    }

    /// Write `data` to `path` through a temporary name of this writer's own,
    /// renamed into place; a reader sees the old file or the new one.
    fn write(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let temporary = path.with_file_name(format!(
            "{name}.{}.{}.part",
            std::process::id(),
            WRITERS.fetch_add(1, Ordering::Relaxed)
        ));
        let written =
            std::fs::write(&temporary, data).and_then(|()| std::fs::rename(&temporary, path));
        match written {
            Ok(()) => {}
            // The directory went away under a sync that was being cancelled.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let _ = std::fs::remove_file(&temporary);
                return Ok(());
            }
            Err(error) => {
                let _ = std::fs::remove_file(&temporary);
                return Err(error);
            }
        }
        self.prune();
        Ok(())
    }

    fn load_json(&self, path: &Path) -> Option<Value> {
        let raw = std::fs::read(path).ok()?;
        let text = String::from_utf8(raw).ok()?;
        let payload: Value = serde_json::from_str(&text).ok()?;
        touch(path).ok()?;
        Some(payload)
    }

    fn save_json(&self, path: &Path, payload: &Value) -> std::io::Result<()> {
        self.write(path, &py::json_dumps(payload))
    }

    /// Oldest first, until the directory is under its ceiling.
    fn prune(&self) {
        let mut entries: Vec<(f64, u64, PathBuf)> = Vec::new();
        let mut total: u64 = 0;
        for folder in FOLDERS {
            let Ok(listing) = std::fs::read_dir(self.root.join(folder)) else {
                continue;
            };
            for entry in listing.flatten() {
                let path = entry.path();
                let Ok(stat) = std::fs::metadata(&path) else {
                    continue;
                };
                entries.push((seconds(stat.modified().ok()), stat.len(), path));
                total += stat.len();
            }
        }
        if total <= self.ceiling {
            return;
        }
        entries.sort_by(|a, b| {
            super::pyfloat::order(&a.0, &b.0)
                .then(a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let now = seconds(Some(SystemTime::now()));
        let floor = self.ceiling as f64 * 0.8;
        for (mtime, size, path) in entries {
            if total as f64 <= floor {
                break;
            }
            if now - mtime < IN_USE.as_secs_f64() {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                total -= size;
            }
        }
    }
}

/// `entry` of a kept speech file, or `None` where the reference's
/// `KeyError`/`TypeError`/`ValueError` skipped it.
fn window_of(entry: &Value) -> Option<Window> {
    let start = py::float_of(entry.get("start")?)?;
    let end = py::float_of(entry.get("end")?)?;
    let speech = entry
        .get("speech")?
        .as_array()?
        .iter()
        .map(|pair| match pair.as_array()?.as_slice() {
            [a, b] => Some((py::float_of(a)?, py::float_of(b)?)),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Window::new(start, end, speech))
}

/// `os.utime(path)`: accessed and modified now.
fn touch(path: &Path) -> std::io::Result<()> {
    let now = SystemTime::now();
    std::fs::File::open(path)?.set_times(
        std::fs::FileTimes::new()
            .set_accessed(now)
            .set_modified(now),
    )
}

/// `st_mtime` as a float of seconds since the epoch.
fn seconds(time: Option<SystemTime>) -> f64 {
    match time.map(|t| t.duration_since(SystemTime::UNIX_EPOCH)) {
        Some(Ok(since)) => since.as_secs() as f64 + f64::from(since.subsec_nanos()) * 1e-9,
        Some(Err(before)) => {
            let before = before.duration();
            -(before.as_secs() as f64 + f64::from(before.subsec_nanos()) * 1e-9)
        }
        None => 0.0,
    }
}

/// A new directory only this user can enter, as `mkdtemp` makes it.
fn temporary_directory() -> std::io::Result<PathBuf> {
    let base = std::env::temp_dir();
    for attempt in 0..100u32 {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let name = format!(
            "mediabox-subtitles-{:x}{:x}{attempt:x}",
            std::process::id(),
            nanos
        );
        let path = base.join(name);
        let mut builder = std::fs::DirBuilder::new();
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no free temporary directory name",
    ))
}
