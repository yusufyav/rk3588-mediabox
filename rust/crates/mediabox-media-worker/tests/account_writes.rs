//! WP-03-FIX 07: a change to one title's record is a read-modify-write of
//! the whole record; two of them in this worker never read the same old
//! record, and none is written into an account other than the one it read.
//!
//! The account is a fake that keeps records per (auth key, title) and holds
//! every read open long enough for a second change to start: without the
//! per-title lock, both read the same record and the later write discards
//! the earlier one. No real account is used.
//!
//! Limit, by design: the lock is per worker. Two workers (or another
//! Stremio client) changing one record at once can still lose an update;
//! the account API offers no compare-and-set to prevent it.

use mediabox_media_worker::error::MediaError;
use mediabox_media_worker::stremio::StremioConfig;
use mediabox_media_worker::stremio::adapter::{Account, HeadlessStremio};
use mediabox_media_worker::stremio::api::StoredSession;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

const MINUTE: i64 = 60_000;

type Hook = Box<dyn Fn(&Remote) + Send>;
type Change = Box<dyn FnOnce(&HeadlessStremio) -> Result<Value, MediaError> + Send>;

#[derive(Default)]
struct Remote {
    signed_in: Mutex<Option<String>>,
    records: Mutex<HashMap<(String, String), Map<String, Value>>>,
    /// Runs in the middle of every read, after it has been taken.
    during_read: Mutex<Option<Hook>>,
    writes: Mutex<Vec<(String, Value)>>,
}

impl Account for Remote {
    fn session(&self) -> StoredSession {
        StoredSession {
            auth_key: self.signed_in.lock().unwrap().clone(),
            ..StoredSession::default()
        }
    }
    fn library_item_as(
        &self,
        auth_key: Option<&str>,
        item_id: &str,
    ) -> Result<Option<Map<String, Value>>, MediaError> {
        let key = auth_key.unwrap_or_default().to_string();
        let found = self
            .records
            .lock()
            .unwrap()
            .get(&(key, item_id.to_string()))
            .cloned();
        std::thread::sleep(Duration::from_millis(150));
        if let Some(hook) = self.during_read.lock().unwrap().as_ref() {
            hook(self);
        }
        Ok(found)
    }
    fn datastore_put_as(
        &self,
        auth_key: Option<&str>,
        changes: Vec<Value>,
    ) -> Result<(), MediaError> {
        let key = auth_key.unwrap_or_default().to_string();
        for change in changes {
            let id = change["_id"].as_str().unwrap().to_string();
            self.writes
                .lock()
                .unwrap()
                .push((key.clone(), change.clone()));
            self.records
                .lock()
                .unwrap()
                .insert((key.clone(), id), change.as_object().cloned().unwrap());
        }
        Ok(())
    }
}

fn adapter(remote: &Arc<Remote>) -> Arc<HeadlessStremio> {
    let mut adapter = HeadlessStremio::new(&StremioConfig::default());
    adapter.api = remote.clone();
    Arc::new(adapter)
}

fn remote_with(key: &str, item: Value) -> Arc<Remote> {
    let remote = Arc::new(Remote::default());
    *remote.signed_in.lock().unwrap() = Some(key.into());
    let id = item["_id"].as_str().unwrap().to_string();
    remote
        .records
        .lock()
        .unwrap()
        .insert((key.into(), id), item.as_object().cloned().unwrap());
    remote
}

fn film(removed: bool, offset: i64) -> Value {
    json!({
        "_id": "tt1", "type": "movie", "name": "Film", "removed": removed, "temp": false,
        "state": {"timeOffset": offset, "duration": 40 * MINUTE},
    })
}

/// Two changes to one title, started together.
fn together(
    adapter: &Arc<HeadlessStremio>,
    first: impl FnOnce(&HeadlessStremio) -> Result<Value, MediaError> + Send + 'static,
    second: impl FnOnce(&HeadlessStremio) -> Result<Value, MediaError> + Send + 'static,
) {
    let start = Arc::new(Barrier::new(2));
    let run = |change: Change| {
        let (adapter, start) = (Arc::clone(adapter), Arc::clone(&start));
        std::thread::spawn(move || {
            start.wait();
            change(&adapter).unwrap();
        })
    };
    let a = run(Box::new(first));
    let b = run(Box::new(second));
    a.join().unwrap();
    b.join().unwrap();
}

fn stored(remote: &Remote, key: &str) -> Map<String, Value> {
    remote.records.lock().unwrap()[&(key.to_string(), "tt1".to_string())].clone()
}

#[test]
fn a_position_and_a_library_change_made_together_both_survive() {
    let remote = remote_with("account-a", film(false, 0));
    let adapter = adapter(&remote);
    together(
        &adapter,
        |s| {
            s.record_progress(
                "movie",
                "tt1",
                None,
                7 * MINUTE,
                40 * MINUTE,
                false,
                false,
                "Film",
                None,
            )
        },
        |s| s.set_in_library("movie", "tt1", false, "Film", None),
    );
    let record = stored(&remote, "account-a");
    assert_eq!(record["state"]["timeOffset"], 7 * MINUTE, "{record:?}");
    assert_eq!(record["removed"], true, "{record:?}");
    assert_eq!(remote.writes.lock().unwrap().len(), 2);
}

#[test]
fn a_rewind_and_a_library_change_made_together_both_survive() {
    let remote = remote_with("account-a", film(true, 9 * MINUTE));
    let adapter = adapter(&remote);
    together(
        &adapter,
        |s| s.rewind("movie", "tt1"),
        |s| s.set_in_library("movie", "tt1", true, "Film", None),
    );
    let record = stored(&remote, "account-a");
    assert_eq!(record["state"]["timeOffset"], 0, "{record:?}");
    assert_eq!(record["removed"], false, "{record:?}");
}

#[test]
fn a_change_is_never_written_into_another_account() {
    let remote = remote_with("account-a", film(false, 0));
    remote.records.lock().unwrap().insert(
        ("account-b".into(), "tt1".into()),
        film(false, 3 * MINUTE).as_object().cloned().unwrap(),
    );
    // While the change reads account A's record, somebody signs into B.
    *remote.during_read.lock().unwrap() = Some(Box::new(|remote: &Remote| {
        *remote.signed_in.lock().unwrap() = Some("account-b".into());
    }));
    let adapter = adapter(&remote);
    let error = adapter
        .record_progress(
            "movie",
            "tt1",
            None,
            7 * MINUTE,
            40 * MINUTE,
            false,
            false,
            "Film",
            None,
        )
        .unwrap_err();
    assert_eq!(
        (error.code.as_str(), error.status),
        ("ACCOUNT_CHANGED", 409)
    );
    assert!(remote.writes.lock().unwrap().is_empty());
    assert_eq!(
        stored(&remote, "account-b")["state"]["timeOffset"],
        3 * MINUTE
    );

    // Signed out mid-change: nothing is written anywhere either.
    *remote.signed_in.lock().unwrap() = Some("account-a".into());
    *remote.during_read.lock().unwrap() = Some(Box::new(|remote: &Remote| {
        *remote.signed_in.lock().unwrap() = None;
    }));
    assert!(
        adapter
            .set_in_library("movie", "tt1", false, "Film", None)
            .is_err()
    );
    assert!(remote.writes.lock().unwrap().is_empty());
}
