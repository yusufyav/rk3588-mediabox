//! The search box's suggestions: stremio-core's LocalSearch, answered
//! locally (`media/tests/test_local_search.py`): 9 of 9, test for test.

use mediabox_media_worker::error::MediaError;
use mediabox_media_worker::stremio::local_search::{
    Index, LocalSearch, MAX_RESULTS, parse_feed, tokenize,
};
use serde_json::{Value, json};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

fn feed(entries: &[(&str, &str, Value, Value)]) -> Value {
    Value::Array(
        entries
            .iter()
            .enumerate()
            .map(|(index, (name, kind, rating, popularity))| {
                json!({"id": format!("tt{index}"), "type": kind, "name": name,
                       "imdbRating": rating, "popularity": popularity})
            })
            .collect(),
    )
}

fn names(index: &Index, query: &str) -> Vec<String> {
    index
        .search(query, MAX_RESULTS)
        .into_iter()
        .map(|found| found.name)
        .collect()
}

fn index() -> Index {
    Index::new(
        parse_feed(&feed(&[
            ("Dune", "movie", json!("6.3"), json!(100)),
            ("Dune: Part Two", "movie", json!("8.5"), json!(900)),
            ("Dunkirk", "movie", json!("7.8"), json!(500)),
            ("Breaking Bad", "series", json!("9.5"), json!(1000)),
            ("The Office", "series", json!("9.0"), json!(800)),
        ]))
        .unwrap(),
    )
}

#[test]
fn test_it_is_the_crates_default_tokenizer() {
    assert_eq!(
        tokenize("Spider-Man: Far from Home"),
        ["spiderman", "far", "from", "home"]
    );
}

#[test]
fn test_a_prefix_suggests_every_title_it_begins() {
    let mut found = names(&index(), "dun");
    found.sort();
    assert_eq!(found, ["Dune", "Dune: Part Two", "Dunkirk"]);
}

#[test]
fn test_one_typo_still_finds_the_title() {
    assert_eq!(names(&index(), "braking")[0], "Breaking Bad");
}

#[test]
fn test_an_exact_word_outranks_a_longer_one_it_begins() {
    let index = index();
    assert_eq!(names(&index, "dune")[..2], ["Dune: Part Two", "Dune"]);
    assert!(!names(&index, "dune").contains(&"Dunkirk".to_string()));
}

#[test]
fn test_at_most_five_come_back() {
    let entries: Vec<(String, Value)> = (0..20).map(|n| (format!("Star {n}"), json!(n))).collect();
    let rows: Vec<(&str, &str, Value, Value)> = entries
        .iter()
        .map(|(name, popularity)| (name.as_str(), "movie", json!("7"), popularity.clone()))
        .collect();
    let index = Index::new(parse_feed(&feed(&rows)).unwrap());
    assert_eq!(index.search("star", MAX_RESULTS).len(), 5);
}

#[test]
fn test_nothing_matches_nothing() {
    assert_eq!(names(&index(), "zzzz"), Vec::<String>::new());
}

#[test]
fn test_entries_without_a_name_are_not_indexed() {
    let records = parse_feed(
        &json!([{"id": "tt1", "type": "movie", "name": ""}, {"id": "tt2", "type": "movie"}]),
    )
    .unwrap();
    assert!(records.is_empty());
}

fn wall() -> f64 {
    mediabox_media_worker::body::wall()
}

#[test]
fn test_no_suggestion_waits_for_the_network() {
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let fetched = Arc::new((Mutex::new(false), Condvar::new()));
    let (released, done) = (Arc::clone(&gate), Arc::clone(&fetched));
    let search = LocalSearch::with(
        None,
        Arc::new(move || {
            let (lock, wake) = &*released;
            let _ = wake
                .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(2), |open| !*open);
            *done.0.lock().unwrap() = true;
            done.1.notify_all();
            Ok(feed(&[("Dune", "movie", json!("6"), json!(1))]))
        }),
        Arc::new(wall),
    );
    // The feed has not arrived: no suggestions, and no wait for it.
    assert!(search.suggest("dune", MAX_RESULTS).is_empty());
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    let _ =
        fetched
            .1
            .wait_timeout_while(fetched.0.lock().unwrap(), Duration::from_secs(2), |done| {
                !*done
            });
    for _ in 0..100 {
        if !search.suggest("dune", MAX_RESULTS).is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let found: Vec<String> = search
        .suggest("dune", MAX_RESULTS)
        .into_iter()
        .map(|f| f.name)
        .collect();
    assert_eq!(found, ["Dune"]);
}

#[test]
fn test_the_feed_is_kept_and_read_back_on_the_next_start() {
    let directory = std::env::temp_dir().join(format!("mbmw-{}-feed", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("feed.json").to_string_lossy().into_owned();
    let first = LocalSearch::with(
        Some(path.clone()),
        Arc::new(|| Ok(feed(&[("Dune", "movie", json!("6"), json!(1))]))),
        Arc::new(wall),
    );
    first.suggest("", MAX_RESULTS);
    for _ in 0..200 {
        if std::path::Path::new(&path).exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let second = LocalSearch::with(
        Some(path.clone()),
        Arc::new(|| Err(MediaError::upstream("offline"))),
        Arc::new(wall),
    );
    let found: Vec<String> = second
        .suggest("dun", MAX_RESULTS)
        .into_iter()
        .map(|f| f.name)
        .collect();
    assert_eq!(found, ["Dune"]);
    // The cache is the feed as compact ASCII JSON, the reference's `json.dump`.
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        r#"[{"id":"tt0","type":"movie","name":"Dune","imdbRating":"6","popularity":1}]"#
    );
    std::fs::remove_dir_all(&directory).unwrap();
}
