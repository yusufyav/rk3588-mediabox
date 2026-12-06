//! The headless Stremio adapter: protocol parsing and resolution, offline
//! (`media/tests/test_stremio.py`): 50 of 50, test for test.
//!
//! The reference replaced `adapter.addons_client` with a table-driven fake
//! and patched module constants; here the fake is an [`AddonSource`] and the
//! waits are the adapter's own `timings`.

use mediabox_media_worker::error::MediaError;
use mediabox_media_worker::stremio::StremioConfig;
use mediabox_media_worker::stremio::adapter::{
    Account, AddonSource, CATALOG_CACHE_SECONDS, HeadlessStremio, STREAM_QUERIES_MAX,
    STREAM_QUERY_BUDGET, SUBTITLE_ADDON_SUSPEND_SECONDS, video_id_for,
};
use mediabox_media_worker::stremio::addons::{
    addons_supporting, base_url_of, encode_extra, parse_manifest, parse_stream, parse_subtitles,
};
use mediabox_media_worker::stremio::api::StoredSession;
use mediabox_media_worker::stremio::models::{
    Addon, Meta, MetaPreview, Stream, StreamKind, Subtitle, SubtitleSource,
};
use mediabox_media_worker::stremio::server::{StreamingServer, TorrentStats};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::time::{Duration, Instant};

fn object(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("an object")
}

fn cinemeta() -> Map<String, Value> {
    object(json!({
        "id": "com.linvo.cinemeta",
        "version": "3.0.12",
        "name": "Cinemeta",
        "description": "The official addon for movie and series catalogs",
        "resources": ["catalog", "meta", "addon_catalog"],
        "types": ["movie", "series"],
        "idPrefixes": ["tt"],
        "catalogs": [
            {"type": "movie", "id": "top", "name": "Popular", "extra": [{"name": "genre"}, {"name": "search"}, {"name": "skip"}]},
            {"type": "series", "id": "top", "name": "Popular", "extraSupported": ["search"]},
            {"type": "movie", "id": "year", "name": "New", "extra": [{"name": "genre", "isRequired": true}]},
        ],
    }))
}

fn scoped() -> Map<String, Value> {
    object(json!({
        "id": "org.example.scoped",
        "name": "Scoped",
        "types": ["movie"],
        "resources": [
            "catalog",
            {"name": "stream", "types": ["series"], "idPrefixes": ["kitsu:"]},
        ],
        "catalogs": [],
    }))
}

fn invalid(error: MediaError) -> bool {
    error.code == "INVALID_REQUEST"
}

// ---------------------------------------------------------- ManifestTests

#[test]
fn test_the_base_url_drops_the_manifest_suffix() {
    assert_eq!(
        base_url_of("https://v3-cinemeta.strem.io/manifest.json"),
        "https://v3-cinemeta.strem.io"
    );
    assert_eq!(base_url_of("https://host/sub/"), "https://host/sub");
}

#[test]
fn test_a_manifest_becomes_an_addon() {
    let addon = parse_manifest("https://v3-cinemeta.strem.io/manifest.json", &cinemeta());
    assert_eq!(addon.id, "com.linvo.cinemeta");
    assert_eq!(addon.resources, ["catalog", "meta", "addon_catalog"]);
    assert_eq!(addon.types, ["movie", "series"]);
    assert_eq!(addon.catalogs.len(), 3);
    assert!(addon.catalogs[0].supports_search());
    assert_eq!(addon.catalogs[2].extra_required, ["genre"]);
}

#[test]
fn test_support_is_scoped_by_type_and_id_prefix() {
    let addon = parse_manifest("https://host/manifest.json", &cinemeta());
    assert!(addon.supports("meta", "movie", Some("tt1160419")));
    assert!(!addon.supports("meta", "movie", Some("kitsu:1")));
    assert!(!addon.supports("stream", "movie", Some("tt1160419")));
    assert!(!addon.supports("meta", "channel", Some("UC123")));
}

#[test]
fn test_a_resource_may_override_the_manifest_scope() {
    let addon = parse_manifest("https://host/manifest.json", &scoped());
    assert!(addon.supports("stream", "series", Some("kitsu:42")));
    assert!(!addon.supports("stream", "movie", Some("tt1")));
    assert!(addon.supports("catalog", "movie", None));
}

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn test_extra_is_encoded_deterministically() {
    assert_eq!(
        encode_extra(&pairs(&[("skip", "20"), ("search", "dune")])),
        "search=dune&skip=20"
    );
    assert_eq!(
        encode_extra(&pairs(&[("search", "a b&c=d")])),
        "search=a%20b%26c%3Dd"
    );
    assert_eq!(encode_extra(&[]), "");
    assert_eq!(encode_extra(&pairs(&[("genre", "")])), "");
}

#[test]
fn test_addons_supporting_filters_the_collection() {
    let both = vec![
        parse_manifest("https://host/manifest.json", &cinemeta()),
        parse_manifest("https://other/manifest.json", &scoped()),
    ];
    let ids = |found: Vec<&Addon>| found.iter().map(|a| a.id.clone()).collect::<Vec<_>>();
    assert_eq!(
        ids(addons_supporting(&both, "meta", "movie", Some("tt1"))),
        ["com.linvo.cinemeta"]
    );
    assert_eq!(
        ids(addons_supporting(
            &both,
            "stream",
            "series",
            Some("kitsu:9")
        )),
        ["org.example.scoped"]
    );
}

// --------------------------------------------------- StreamDescriptorTests

fn stream(value: Value, addon: Option<&str>) -> Stream {
    parse_stream(&object(value), addon)
}

#[test]
fn test_a_direct_url_stream_is_playable() {
    let found = stream(
        json!({"url": "https://cdn.example/a.mkv", "name": "1080p"}),
        Some("addon"),
    );
    assert_eq!(found.kind, StreamKind::Url);
    assert!(found.is_playable());
    assert_eq!(found.identity(), "url:https://cdn.example/a.mkv");
}

#[test]
fn test_a_torrent_stream_carries_its_hash_and_file_index() {
    let found = stream(
        json!({"infoHash": "5D640678EAE57C72C0D096904FD7D7405ECE6653", "fileIdx": 1, "name": "1080p"}),
        Some("addon"),
    );
    assert_eq!(found.kind, StreamKind::Torrent);
    assert_eq!(
        found.info_hash.as_deref(),
        Some("5d640678eae57c72c0d096904fd7d7405ece6653")
    );
    assert_eq!(found.file_idx, Some(1));
}

#[test]
fn test_an_external_link_is_not_playable() {
    let found = stream(
        json!({"externalUrl": "https://netflix.com/title/1", "name": "Netflix"}),
        Some("a"),
    );
    assert_eq!(found.kind, StreamKind::External);
    assert!(!found.is_playable());
}

#[test]
fn test_a_url_wins_over_an_external_link_on_the_same_descriptor() {
    let found = stream(
        json!({"url": "https://cdn.example/a.mkv", "externalUrl": "https://site/watch"}),
        Some("a"),
    );
    assert_eq!(found.kind, StreamKind::Url);
}

#[test]
fn test_trackers_are_collected_from_both_places_they_appear() {
    let found = stream(
        json!({
            "infoHash": "a".repeat(40),
            "sources": ["tracker:udp://one:80", format!("dht:{}", "a".repeat(40))],
            "behaviorHints": {"announce": ["udp://two:80"]},
        }),
        Some("a"),
    );
    assert_eq!(found.announce, ["udp://two:80", "udp://one:80"]);
}

#[test]
fn test_an_empty_descriptor_is_unknown_rather_than_assumed() {
    assert_eq!(stream(json!({}), Some("a")).kind, StreamKind::Unknown);
}

#[test]
fn test_a_youtube_stream_is_recognised() {
    assert_eq!(
        stream(json!({"ytId": "dQw4w9WgXcQ"}), Some("a")).kind,
        StreamKind::Youtube
    );
}

// --------------------------------------------------- StreamingServerTests

fn server() -> StreamingServer {
    StreamingServer::new("http://127.0.0.1:11470")
}

#[test]
fn test_a_direct_url_needs_no_streaming_server() {
    let resolved = server()
        .resolve(
            &stream(json!({"url": "https://cdn.example/a.mkv"}), Some("a")),
            true,
        )
        .unwrap();
    assert_eq!(resolved.url, "https://cdn.example/a.mkv");
    assert!(!resolved.needs_streaming_server);
    assert_eq!(resolved.via, "addon");
}

#[test]
fn test_a_torrent_resolves_to_an_http_url_on_the_local_server() {
    let found = stream(json!({"infoHash": "b".repeat(40), "fileIdx": 2}), Some("a"));
    let url = server()
        .torrent_url(found.info_hash.as_deref().unwrap(), found.file_idx, &[])
        .unwrap();
    assert_eq!(url, format!("http://127.0.0.1:11470/{}/2", "b".repeat(40)));
}

#[test]
fn test_a_torrent_without_a_file_index_uses_the_first_file() {
    assert!(
        server()
            .torrent_url(&"c".repeat(40), None, &[])
            .unwrap()
            .ends_with("/0")
    );
}

#[test]
fn test_trackers_are_passed_to_the_engine_in_the_query() {
    let url = server()
        .torrent_url(
            &"d".repeat(40),
            Some(0),
            &["udp://one:80".into(), "udp://two:80".into()],
        )
        .unwrap();
    assert!(url.contains("tr=udp%3A%2F%2Fone%3A80"), "{url}");
}

#[test]
fn test_a_malformed_info_hash_is_refused() {
    for value in [String::new(), "zz".into(), "g".repeat(40), "a".repeat(41)] {
        assert!(
            invalid(server().torrent_url(&value, Some(0), &[]).unwrap_err()),
            "{value}"
        );
    }
}

#[test]
fn test_an_out_of_range_file_index_is_refused() {
    assert!(invalid(
        server()
            .torrent_url(&"e".repeat(40), Some(-1), &[])
            .unwrap_err()
    ));
}

#[test]
fn test_an_external_only_stream_cannot_be_resolved() {
    let found = stream(json!({"externalUrl": "https://site/watch"}), Some("a"));
    assert!(invalid(server().resolve(&found, true).unwrap_err()));
}

#[test]
fn test_a_youtube_id_with_a_path_separator_is_refused() {
    assert!(invalid(
        server().youtube_url("../../etc/passwd").unwrap_err()
    ));
}

#[test]
fn test_peer_contact_is_distinguished_from_a_populated_swarm() {
    let stats = |tries| TorrentStats {
        info_hash: "a".repeat(40),
        name: None,
        swarm_size: Some(55),
        peers: Some(0),
        connection_tries: Some(tries),
        downloaded: Some(0),
        download_speed: Some(0.0),
        sources: Vec::new(),
    };
    assert!(!stats(0).has_peer_contact());
    assert!(stats(3).has_peer_contact());
}

// ------------------------------------------------------- the fake addons

type Key = (String, String, String);

fn key(addon: &str, kind: &str, id: &str) -> Key {
    (addon.into(), kind.into(), id.into())
}

type CatalogHook =
    Box<dyn Fn(&Addon, &str, &str) -> Result<Vec<MetaPreview>, MediaError> + Send + Sync>;

/// Answers the addon protocol from tables instead of from the network, and
/// records every call it was asked.
#[derive(Default)]
struct FakeAddons {
    catalogs: HashMap<Key, Vec<MetaPreview>>,
    metas: HashMap<Key, Meta>,
    streams: HashMap<Key, Vec<Stream>>,
    subtitles: HashMap<Key, Vec<Subtitle>>,
    failing: HashSet<String>,
    calls: Mutex<Vec<(String, String, String, String)>>,
    /// Replaces the catalogue table when set.
    catalog_hook: Option<CatalogHook>,
    /// Run before a stream answer: a gate an addon waits behind.
    stream_gate: Option<(String, Arc<Gate>)>,
    /// A subtitle addon that always fails, and how.
    subtitle_failure: Option<(String, MediaError)>,
}

impl FakeAddons {
    fn called(&self, what: &str, addon: &str, kind: &str, id: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| {
                *call
                    == &(
                        what.to_string(),
                        addon.to_string(),
                        kind.to_string(),
                        id.to_string(),
                    )
            })
            .count()
    }

    fn note(&self, what: &str, addon: &Addon, kind: &str, id: &str) {
        self.calls
            .lock()
            .unwrap()
            .push((what.into(), addon.id.clone(), kind.into(), id.into()));
    }

    fn down(&self, addon: &Addon) -> Result<(), MediaError> {
        if self.failing.contains(&addon.id) {
            return Err(MediaError::upstream(format!("{} is down", addon.id)));
        }
        Ok(())
    }
}

impl AddonSource for FakeAddons {
    fn catalog(
        &self,
        addon: &Addon,
        kind: &str,
        id: &str,
        _extra: &[(String, String)],
    ) -> Result<Vec<MetaPreview>, MediaError> {
        self.note("catalog", addon, kind, id);
        if let Some(hook) = &self.catalog_hook {
            return hook(addon, kind, id);
        }
        self.down(addon)?;
        Ok(self
            .catalogs
            .get(&key(&addon.id, kind, id))
            .cloned()
            .unwrap_or_default())
    }
    fn meta(&self, addon: &Addon, kind: &str, id: &str) -> Result<Option<Meta>, MediaError> {
        self.note("meta", addon, kind, id);
        self.down(addon)?;
        Ok(self.metas.get(&key(&addon.id, kind, id)).cloned())
    }
    fn streams(&self, addon: &Addon, kind: &str, id: &str) -> Result<Vec<Stream>, MediaError> {
        self.note("stream", addon, kind, id);
        if let Some((gated, gate)) = &self.stream_gate
            && *gated == addon.id
        {
            gate.wait(Duration::from_secs(5));
        }
        self.down(addon)?;
        Ok(self
            .streams
            .get(&key(&addon.id, kind, id))
            .cloned()
            .unwrap_or_default())
    }
    fn subtitles(
        &self,
        addon: &Addon,
        kind: &str,
        id: &str,
        _extra: &[(String, String)],
    ) -> Result<Vec<Subtitle>, MediaError> {
        self.note("subtitles", addon, kind, id);
        if let Some((failing, error)) = &self.subtitle_failure
            && *failing == addon.id
        {
            return Err(error.clone());
        }
        self.down(addon)?;
        Ok(self
            .subtitles
            .get(&key(&addon.id, kind, id))
            .cloned()
            .unwrap_or_default())
    }
}

/// `threading.Event`.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    wake: Condvar,
}

impl Gate {
    fn set(&self) {
        *self.open.lock().unwrap() = true;
        self.wake.notify_all();
    }
    fn wait(&self, at_most: Duration) {
        let _ = self
            .wake
            .wait_timeout_while(self.open.lock().unwrap(), at_most, |open| !*open);
    }
}

fn manifest(
    id: &str,
    name: &str,
    resources: Value,
    types: Value,
    catalogs: Value,
) -> Map<String, Value> {
    object(
        json!({"id": id, "name": name, "resources": resources, "types": types, "catalogs": catalogs}),
    )
}

fn simple(id: &str, resource: &str, kind: &str) -> Map<String, Value> {
    manifest(
        id,
        &id.to_uppercase(),
        json!([resource]),
        json!([kind]),
        json!([]),
    )
}

fn adapter_with(
    manifests: &[Map<String, Value>],
    fake: FakeAddons,
) -> (HeadlessStremio, Arc<FakeAddons>) {
    let mut adapter = HeadlessStremio::new(&StremioConfig::default());
    adapter.api = Arc::new(Offline);
    let fake = Arc::new(fake);
    adapter.addons_client = fake.clone();
    adapter.set_addons(
        manifests
            .iter()
            .enumerate()
            .map(|(index, manifest)| {
                parse_manifest(&format!("https://addon{index}/manifest.json"), manifest)
            })
            .collect(),
    );
    (adapter, fake)
}

fn preview(id: &str, name: &str) -> MetaPreview {
    MetaPreview {
        id: id.into(),
        kind: "movie".into(),
        name: name.into(),
        ..MetaPreview::default()
    }
}

// ------------------------------------------------ SubtitleAddonSuspension

type Shared = Arc<Mutex<f64>>;

fn suspension(failure: MediaError) -> (HeadlessStremio, Arc<FakeAddons>, Shared) {
    let now: Shared = Arc::new(Mutex::new(1000.0));
    let clock = Arc::clone(&now);
    let mut adapter = HeadlessStremio::with_clock(
        &StremioConfig::default(),
        Arc::new(move || *clock.lock().unwrap()),
    );
    adapter.api = Arc::new(Offline);
    let found = parse_subtitles(
        Some(&json!([{"id": "1", "url": "https://v3/tr.srt", "lang": "tur"}])),
        Some("v3"),
        SubtitleSource::Addon,
        Some("OpenSubtitles v3"),
    );
    let fake = Arc::new(FakeAddons {
        subtitles: [(key("v3", "movie", "tt0780504"), found)].into(),
        subtitle_failure: Some(("legacy".into(), failure)),
        ..FakeAddons::default()
    });
    adapter.addons_client = fake.clone();
    adapter.set_addons(subtitle_addons());
    (adapter, fake, now)
}

fn asked(fake: &FakeAddons, addon: &str) -> usize {
    fake.calls
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.0 == "subtitles" && c.1 == addon)
        .count()
}

fn urls(found: Vec<Subtitle>) -> Vec<String> {
    found.into_iter().map(|s| s.url).collect()
}

#[test]
fn test_legacy_403_is_left_out_and_v3_still_answers() {
    let installed = subtitle_addons();
    let (adapter, fake, now) = suspension(
        MediaError::upstream("https://legacy returned HTTP 403")
            .with_details(json!({"status": 403})),
    );
    let first = adapter.subtitles("movie", "tt0780504", None, &[]).unwrap();
    assert_eq!(urls(first), ["https://v3/tr.srt"]);
    let states: HashMap<String, (Value, Value)> = adapter
        .subtitle_sources()
        .into_iter()
        .map(|s| {
            (
                s["id"].as_str().unwrap().to_string(),
                (
                    s["state"].clone(),
                    s.get("reason").cloned().unwrap_or(Value::Null),
                ),
            )
        })
        .collect();
    assert_eq!(
        states,
        HashMap::from([
            (
                "legacy".to_string(),
                (json!("suspended"), json!("http-403"))
            ),
            ("v3".to_string(), (json!("ok"), Value::Null)),
        ])
    );
    // The next film: the dead one is not asked again; v3 is.
    *now.lock().unwrap() += 60.0;
    let second = adapter.subtitles("movie", "tt0780504", None, &[]).unwrap();
    assert_eq!(urls(second), ["https://v3/tr.srt"]);
    assert_eq!((asked(&fake, "legacy"), asked(&fake, "v3")), (1, 2));
    // Once the window is over it is asked again.
    *now.lock().unwrap() += SUBTITLE_ADDON_SUSPEND_SECONDS;
    adapter.set_addons(installed.clone());
    adapter.subtitles("movie", "tt0780504", None, &[]).unwrap();
    assert_eq!(asked(&fake, "legacy"), 2);
}

#[test]
fn test_an_html_page_instead_of_json_is_the_same() {
    let (adapter, fake, now) = suspension(
        MediaError::upstream("https://legacy did not return JSON")
            .with_details(json!({"status": 200})),
    );
    adapter.subtitles("movie", "tt0780504", None, &[]).unwrap();
    *now.lock().unwrap() += 60.0;
    adapter.subtitles("movie", "tt0780504", None, &[]).unwrap();
    assert_eq!(asked(&fake, "legacy"), 1);
    assert_eq!(adapter.subtitle_sources()[0]["reason"], "not-json");
}

#[test]
fn test_a_network_failure_is_asked_again_next_film() {
    for failure in [
        MediaError::upstream("timed out"),
        MediaError::upstream("bad gateway").with_details(json!({"status": 503})),
        MediaError::upstream("slow down").with_details(json!({"status": 429})),
    ] {
        let message = failure.message.clone();
        let (adapter, fake, now) = suspension(failure);
        adapter.subtitles("movie", "tt0780504", None, &[]).unwrap();
        *now.lock().unwrap() += 60.0;
        assert_eq!(
            urls(adapter.subtitles("movie", "tt0780504", None, &[]).unwrap()),
            ["https://v3/tr.srt"]
        );
        assert_eq!(asked(&fake, "legacy"), 2, "{message}");
        assert_eq!(adapter.subtitle_sources()[0]["state"], "failed");
    }
}

// ------------------------------------------------------------ AdapterTests

#[test]
fn test_streams_are_listed_addon_by_addon_as_each_sent_them() {
    let shared = stream(json!({"url": "https://cdn/x.mkv"}), None);
    let only_b = stream(json!({"infoHash": "f".repeat(40)}), None);
    let (adapter, _) = adapter_with(
        &[
            simple("a", "stream", "movie"),
            simple("b", "stream", "movie"),
        ],
        FakeAddons {
            streams: [
                (key("a", "movie", "tt1"), vec![shared.clone()]),
                (key("b", "movie", "tt1"), vec![shared, only_b]),
            ]
            .into(),
            ..FakeAddons::default()
        },
    );
    // As stremio-web shows them: the stream both sent, under each.
    let found = adapter.streams("movie", "tt1", None).unwrap();
    assert_eq!(found.len(), 3);
    assert_eq!(
        found
            .iter()
            .map(|s| s.addon_name.clone().unwrap_or_default())
            .collect::<Vec<_>>(),
        ["A", "B", "B"]
    );
}

#[test]
fn test_one_failing_addon_does_not_lose_the_others() {
    let (adapter, _) = adapter_with(
        &[
            simple("a", "stream", "movie"),
            simple("b", "stream", "movie"),
        ],
        FakeAddons {
            streams: [(
                key("b", "movie", "tt1"),
                vec![stream(json!({"url": "https://cdn/x.mkv"}), None)],
            )]
            .into(),
            failing: ["a".to_string()].into(),
            ..FakeAddons::default()
        },
    );
    assert_eq!(adapter.streams("movie", "tt1", None).unwrap().len(), 1);
}

/// Addon "a" answers only once `gate` is set.
fn slow_stream_adapter(gate: Arc<Gate>) -> (HeadlessStremio, Arc<FakeAddons>) {
    adapter_with(
        &[
            simple("a", "stream", "movie"),
            simple("b", "stream", "movie"),
        ],
        FakeAddons {
            streams: [
                (
                    key("a", "movie", "tt1"),
                    vec![stream(json!({"url": "https://cdn/a.mkv"}), None)],
                ),
                (
                    key("b", "movie", "tt1"),
                    vec![stream(json!({"url": "https://cdn/b.mkv"}), None)],
                ),
            ]
            .into(),
            stream_gate: Some(("a".into(), gate)),
            ..FakeAddons::default()
        },
    )
}

fn with_stream_deadline(adapter: &mut HeadlessStremio, seconds: f64) {
    adapter.timings.stream_first_reply = seconds;
    adapter.timings.stream_deadline = seconds;
}

fn stream_urls(found: &[Stream]) -> Vec<String> {
    found
        .iter()
        .map(|s| s.url.clone().unwrap_or_default())
        .collect()
}

#[test]
fn test_a_slow_addon_is_loading_and_its_answer_comes_with_the_next_request() {
    let gate = Arc::new(Gate::default());
    let (mut adapter, fake) = slow_stream_adapter(gate.clone());
    with_stream_deadline(&mut adapter, 0.05);
    let (found, loading) = adapter.stream_listing("movie", "tt1", None).unwrap();
    assert_eq!(stream_urls(&found), ["https://cdn/b.mkv"]);
    assert_eq!(loading, ["a"]);

    gate.set();
    std::thread::sleep(Duration::from_millis(50));
    let (found, loading) = adapter.stream_listing("movie", "tt1", None).unwrap();
    assert_eq!(
        stream_urls(&found),
        ["https://cdn/a.mkv", "https://cdn/b.mkv"]
    );
    assert!(loading.is_empty());
    // The late answer was the one the addon was already asked for.
    assert_eq!(fake.called("stream", "a", "movie", "tt1"), 1);
}

#[test]
fn test_a_request_while_the_slow_addon_still_loads_waits_on_the_same_request() {
    let gate = Arc::new(Gate::default());
    let (mut adapter, fake) = slow_stream_adapter(gate.clone());
    with_stream_deadline(&mut adapter, 0.05);
    adapter.stream_listing("movie", "tt1", None).unwrap();
    assert_eq!(
        adapter.stream_listing("movie", "tt1", None).unwrap().1,
        ["a"]
    );
    gate.set();
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        adapter
            .stream_listing("movie", "tt1", None)
            .unwrap()
            .1
            .is_empty()
    );
    assert_eq!(fake.called("stream", "a", "movie", "tt1"), 1);
}

#[test]
fn test_a_dead_addon_holds_the_first_reply_only_to_the_first_reply_time() {
    let gate = Arc::new(Gate::default());
    let (mut adapter, _) = slow_stream_adapter(gate.clone());
    with_stream_deadline(&mut adapter, 5.0);
    adapter.timings.stream_first_reply = 0.1;
    let began = Instant::now();
    let (found, loading) = adapter.stream_listing("movie", "tt1", None).unwrap();
    assert!(began.elapsed() < Duration::from_secs(1));
    assert_eq!(stream_urls(&found), ["https://cdn/b.mkv"]);
    assert_eq!(loading, ["a"]);
    gate.set();
}

#[test]
fn test_asking_again_answers_as_soon_as_the_slow_addon_does() {
    let gate = Arc::new(Gate::default());
    let (mut adapter, _) = slow_stream_adapter(gate.clone());
    with_stream_deadline(&mut adapter, 5.0);
    adapter.timings.stream_first_reply = 0.05;
    adapter.stream_listing("movie", "tt1", None).unwrap();
    let opener = gate.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        opener.set();
    });
    let began = Instant::now();
    let (found, loading) = adapter.stream_listing("movie", "tt1", None).unwrap();
    assert!(began.elapsed() < Duration::from_secs(2));
    assert_eq!(
        stream_urls(&found),
        ["https://cdn/a.mkv", "https://cdn/b.mkv"]
    );
    assert!(loading.is_empty());
    gate.set();
}

#[test]
fn test_an_addon_that_was_slow_is_asked_again_next_time() {
    let gate = Arc::new(Gate::default());
    let (mut adapter, fake) = slow_stream_adapter(gate.clone());
    with_stream_deadline(&mut adapter, 0.05);
    adapter.stream_listing("movie", "tt1", None).unwrap();
    gate.set();
    std::thread::sleep(Duration::from_millis(50));
    adapter.stream_listing("movie", "tt1", None).unwrap();
    adapter.stream_listing("movie", "tt1", None).unwrap();
    assert_eq!(fake.called("stream", "a", "movie", "tt1"), 2);
}

#[test]
fn test_an_addon_that_failed_is_asked_again_next_time() {
    let (adapter, fake) = adapter_with(
        &[simple("a", "stream", "movie")],
        FakeAddons {
            failing: ["a".to_string()].into(),
            ..FakeAddons::default()
        },
    );
    for _ in 0..2 {
        let (found, loading) = adapter.stream_listing("movie", "tt1", None).unwrap();
        assert!(found.is_empty() && loading.is_empty());
    }
    assert_eq!(fake.called("stream", "a", "movie", "tt1"), 2);
}

// ------------------------------------------------ StreamQuery (WP-02)

/// "a" waits behind `gate`; "b" and "c" answer at once (Mulholland Falls:
/// the addons that answer, and one that is late).
fn three_stream_adapter(gate: Arc<Gate>) -> (HeadlessStremio, Arc<FakeAddons>) {
    let (mut adapter, fake) = adapter_with(
        &[
            simple("a", "stream", "movie"),
            simple("b", "stream", "movie"),
            simple("c", "stream", "movie"),
        ],
        FakeAddons {
            streams: ["a", "b", "c"]
                .iter()
                .map(|id| {
                    (
                        key(id, "movie", "tt1"),
                        vec![stream(
                            json!({"url": format!("https://cdn/{id}.mkv")}),
                            None,
                        )],
                    )
                })
                .collect(),
            stream_gate: Some(("a".into(), gate)),
            ..FakeAddons::default()
        },
    );
    with_stream_deadline(&mut adapter, 0.02);
    (adapter, fake)
}

#[test]
fn test_a_query_never_asks_an_addon_that_answered_again_and_never_shrinks() {
    let gate = Arc::new(Gate::default());
    let (adapter, fake) = three_stream_adapter(gate.clone());
    // The first reply goes out with the first addon that has sources; by
    // the next one both that answered at once are in it.
    let first = adapter
        .stream_query("movie", "tt1", None, Some("q1"))
        .unwrap();
    assert!(!first.streams.is_empty());
    std::thread::sleep(Duration::from_millis(20));
    for _ in 0..10 {
        let listing = adapter
            .stream_query("movie", "tt1", None, Some("q1"))
            .unwrap();
        assert_eq!(
            stream_urls(&listing.streams),
            ["https://cdn/b.mkv", "https://cdn/c.mkv"]
        );
        assert_eq!(listing.loading, ["a"]);
        assert!(!listing.complete);
    }
    assert_eq!(fake.called("stream", "b", "movie", "tt1"), 1);
    assert_eq!(fake.called("stream", "c", "movie", "tt1"), 1);
    assert_eq!(fake.called("stream", "a", "movie", "tt1"), 1);
    gate.set();
}

#[test]
fn test_a_named_query_answers_first_with_the_first_addon_that_has_sources() {
    let gate = Arc::new(Gate::default());
    let (mut adapter, _) = slow_stream_adapter(gate.clone());
    with_stream_deadline(&mut adapter, 5.0);
    let began = Instant::now();
    let listing = adapter
        .stream_query("movie", "tt1", None, Some("q1"))
        .unwrap();
    // Not held for the slow addon until the first reply's limit.
    assert!(began.elapsed() < Duration::from_secs(1));
    assert_eq!(stream_urls(&listing.streams), ["https://cdn/b.mkv"]);
    assert_eq!(listing.loading, ["a"]);
    gate.set();
}

#[test]
fn test_late_sources_arrive_after_five_quick_partial_answers() {
    let gate = Arc::new(Gate::default());
    let (adapter, fake) = three_stream_adapter(gate.clone());
    for _ in 0..6 {
        adapter
            .stream_query("movie", "tt1", None, Some("q1"))
            .unwrap();
    }
    gate.set();
    std::thread::sleep(Duration::from_millis(50));
    let listing = adapter
        .stream_query("movie", "tt1", None, Some("q1"))
        .unwrap();
    assert_eq!(
        stream_urls(&listing.streams),
        [
            "https://cdn/a.mkv",
            "https://cdn/b.mkv",
            "https://cdn/c.mkv"
        ]
    );
    assert!(listing.complete && listing.loading.is_empty());
    let states: Vec<&str> = listing
        .addons
        .iter()
        .map(|a| a["state"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["ok", "ok", "ok"]);
    // Complete: asked again, nobody is asked.
    adapter
        .stream_query("movie", "tt1", None, Some("q1"))
        .unwrap();
    for id in ["a", "b", "c"] {
        assert_eq!(fake.called("stream", id, "movie", "tt1"), 1, "{id}");
    }
}

#[test]
fn test_a_later_ask_answers_as_soon_as_the_late_addon_does() {
    let gate = Arc::new(Gate::default());
    let (mut adapter, _) = three_stream_adapter(gate.clone());
    adapter.timings.stream_deadline = 5.0;
    adapter
        .stream_query("movie", "tt1", None, Some("q1"))
        .unwrap();
    // The first reply goes out with the first addon that has sources; the
    // other quick one is in by the next.
    std::thread::sleep(Duration::from_millis(20));
    adapter
        .stream_query("movie", "tt1", None, Some("q1"))
        .unwrap();
    let opener = gate.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        opener.set();
    });
    let began = Instant::now();
    let listing = adapter
        .stream_query("movie", "tt1", None, Some("q1"))
        .unwrap();
    assert!(began.elapsed() < Duration::from_secs(2));
    assert!(listing.complete);
}

#[test]
fn test_a_new_query_asks_afresh_but_shares_a_request_in_flight() {
    let gate = Arc::new(Gate::default());
    let (adapter, fake) = three_stream_adapter(gate.clone());
    // The first query, until only "a" is still being asked: its first reply
    // goes out with the first quick addon, the other one is in by a later
    // read.
    let began = Instant::now();
    while adapter
        .stream_query("movie", "tt1", None, Some("q1"))
        .unwrap()
        .loading
        != ["a"]
        && began.elapsed() < Duration::from_secs(2)
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    // The title opened again while "a" is still being asked: "b" and "c"
    // are asked afresh and answer at once, "a" is shared.
    adapter
        .stream_query("movie", "tt1", None, Some("q2"))
        .unwrap();
    // The first reply goes out with the first quick addon that answers;
    // the other one is in by a later read -- waited for, not assumed to be
    // within a fixed few milliseconds.
    let began = Instant::now();
    let listing = loop {
        let listing = adapter
            .stream_query("movie", "tt1", None, Some("q2"))
            .unwrap();
        if listing.loading == ["a"] || began.elapsed() > Duration::from_secs(2) {
            break listing;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(listing.loading, ["a"]);
    assert_eq!(fake.called("stream", "a", "movie", "tt1"), 1);
    assert_eq!(fake.called("stream", "b", "movie", "tt1"), 2);
    gate.set();
    std::thread::sleep(Duration::from_millis(50));
    for query in ["q1", "q2"] {
        assert!(
            adapter
                .stream_query("movie", "tt1", None, Some(query))
                .unwrap()
                .complete
        );
    }
    // Opened a third time, after it all came in: asked again.
    adapter
        .stream_query("movie", "tt1", None, Some("q3"))
        .unwrap();
    assert_eq!(fake.called("stream", "a", "movie", "tt1"), 2);
}

#[test]
fn test_a_query_for_one_title_does_not_answer_for_another() {
    let gate = Arc::new(Gate::default());
    let (adapter, _) = three_stream_adapter(gate.clone());
    adapter
        .stream_query("movie", "tt1", None, Some("q1"))
        .unwrap();
    let other = adapter
        .stream_query("movie", "tt2", None, Some("q1"))
        .unwrap();
    assert!(other.streams.is_empty());
    let episode = adapter
        .stream_query("movie", "tt1", Some("tt1:1:2"), Some("q1"))
        .unwrap();
    assert!(episode.streams.is_empty());
    gate.set();
}

#[test]
fn test_an_addon_still_loading_past_the_budget_times_out() {
    let gate = Arc::new(Gate::default());
    let now: Shared = Arc::new(Mutex::new(1000.0));
    let clock = Arc::clone(&now);
    let (fake_adapter, fake) = three_stream_adapter(gate.clone());
    let mut adapter = HeadlessStremio::with_clock(
        &StremioConfig::default(),
        Arc::new(move || *clock.lock().unwrap()),
    );
    adapter.api = Arc::new(Offline);
    adapter.addons_client = fake.clone();
    adapter.set_addons(fake_adapter.addons(false).unwrap().to_vec());
    with_stream_deadline(&mut adapter, 0.02);
    assert!(
        !adapter
            .stream_query("movie", "tt1", None, Some("q1"))
            .unwrap()
            .complete
    );
    // "b" and "c" answer at once; the first reply may have gone out with
    // only the first of them.
    std::thread::sleep(Duration::from_millis(20));
    *now.lock().unwrap() += STREAM_QUERY_BUDGET;
    let began = Instant::now();
    let listing = adapter
        .stream_query("movie", "tt1", None, Some("q1"))
        .unwrap();
    assert!(began.elapsed() < Duration::from_millis(500));
    assert!(listing.complete && listing.loading.is_empty());
    assert_eq!(listing.addons[0]["state"], "timeout");
    assert_eq!(listing.streams.len(), 2);
    gate.set();
}

#[test]
fn test_a_changed_addon_configuration_is_asked_within_the_same_query() {
    let (adapter, fake) = adapter_with(
        &[simple("a", "stream", "movie")],
        FakeAddons {
            streams: [(
                key("a", "movie", "tt1"),
                vec![stream(json!({"url": "https://cdn/a.mkv"}), None)],
            )]
            .into(),
            ..FakeAddons::default()
        },
    );
    adapter
        .stream_query("movie", "tt1", None, Some("q1"))
        .unwrap();
    // The same addon, installed for another account: its own transport URL.
    adapter.set_addons(vec![parse_manifest(
        "https://addon0/other-account/manifest.json",
        &simple("a", "stream", "movie"),
    )]);
    adapter
        .stream_query("movie", "tt1", None, Some("q1"))
        .unwrap();
    assert_eq!(fake.called("stream", "a", "movie", "tt1"), 2);
}

#[test]
fn test_discoveries_are_bounded_and_the_oldest_goes_first() {
    let (adapter, fake) = adapter_with(&[simple("a", "stream", "movie")], FakeAddons::default());
    for query in 0..=STREAM_QUERIES_MAX {
        adapter
            .stream_query("movie", "tt1", None, Some(&format!("q{query}")))
            .unwrap();
    }
    assert_eq!(
        fake.called("stream", "a", "movie", "tt1"),
        STREAM_QUERIES_MAX + 1
    );
    // q0 was the least recently asked and is gone: asking it is a new
    // discovery. The newest is still held.
    adapter
        .stream_query("movie", "tt1", None, Some("q0"))
        .unwrap();
    adapter
        .stream_query(
            "movie",
            "tt1",
            None,
            Some(&format!("q{STREAM_QUERIES_MAX}")),
        )
        .unwrap();
    assert_eq!(
        fake.called("stream", "a", "movie", "tt1"),
        STREAM_QUERIES_MAX + 2
    );
}

#[test]
fn test_an_episode_is_asked_for_by_its_video_id() {
    let (adapter, fake) = adapter_with(&[simple("a", "stream", "series")], FakeAddons::default());
    adapter
        .streams("series", "tt1", Some(&video_id_for("tt1", 2, 5)))
        .unwrap();
    assert_eq!(fake.called("stream", "a", "series", "tt1:2:5"), 1);
}

#[test]
fn test_video_ids_have_the_documented_shape() {
    assert_eq!(video_id_for("tt1160419", 1, 2), "tt1160419:1:2");
}

#[test]
fn test_meta_falls_through_to_the_next_addon_when_one_fails() {
    let sentinel = Meta {
        id: "sentinel".into(),
        kind: "movie".into(),
        name: "sentinel".into(),
        ..Meta::default()
    };
    let (adapter, _) = adapter_with(
        &[simple("a", "meta", "movie"), simple("b", "meta", "movie")],
        FakeAddons {
            metas: [(key("b", "movie", "tt1"), sentinel.clone())].into(),
            failing: ["a".to_string()].into(),
            ..FakeAddons::default()
        },
    );
    assert_eq!(adapter.meta("movie", "tt1").unwrap(), sentinel);
}

#[test]
fn test_meta_that_nobody_has_is_not_found() {
    let (adapter, _) = adapter_with(&[simple("a", "meta", "movie")], FakeAddons::default());
    assert_eq!(
        adapter.meta("movie", "tt404").unwrap_err().code,
        "NOT_FOUND"
    );
}

#[test]
fn test_a_catalogue_no_addon_offers_is_not_found() {
    let (adapter, _) = adapter_with(&[simple("a", "catalog", "movie")], FakeAddons::default());
    assert_eq!(
        adapter
            .catalog("movie", "nonexistent", None, &[], None)
            .unwrap_err()
            .code,
        "NOT_FOUND"
    );
}

#[test]
fn test_search_only_asks_catalogues_that_support_it() {
    let searchable = manifest(
        "a",
        "A",
        json!(["catalog"]),
        json!(["movie"]),
        json!([
            {"type": "movie", "id": "searchable", "extra": [{"name": "search"}]},
            {"type": "movie", "id": "plain"},
        ]),
    );
    let (adapter, fake) = adapter_with(&[searchable], FakeAddons::default());
    adapter.search(Some("dune"), None).unwrap();
    let asked: Vec<String> = fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.3.clone())
        .collect();
    assert_eq!(asked, ["searchable"]);
}

#[test]
fn test_search_keeps_the_installed_order_and_the_row_that_failed() {
    let movie = preview("tt1", "Dune");
    let first = manifest(
        "a",
        "A",
        json!(["catalog"]),
        json!(["movie"]),
        json!([
            {"type": "movie", "id": "top", "extra": [{"name": "search"}]},
            {"type": "series", "id": "top", "extra": [{"name": "search"}]},
        ]),
    );
    let second = manifest(
        "b",
        "B",
        json!(["catalog"]),
        json!(["movie"]),
        json!([{"type": "movie", "id": "found", "extra": [{"name": "search"}]}]),
    );
    let (adapter, _) = adapter_with(
        &[first, second],
        FakeAddons {
            catalogs: [(key("a", "movie", "top"), vec![movie.clone()])].into(),
            failing: ["b".to_string()].into(),
            ..FakeAddons::default()
        },
    );
    let rows = adapter.search(Some("dune"), None).unwrap();
    // The series catalogue answered with nothing and has no row; the one
    // that failed keeps its row and says why, after the one that answered.
    let shape: Vec<(String, String, Option<String>)> = rows
        .iter()
        .map(|r| (r.addon_id.clone(), r.kind.clone(), r.error.clone()))
        .collect();
    assert_eq!(
        shape,
        [
            ("a".into(), "movie".into(), None),
            ("b".into(), "movie".into(), Some("yanıt vermedi".into())),
        ]
    );
    assert_eq!(rows[0].items, [movie]);
}

#[test]
fn test_search_asks_every_catalogue_at_once() {
    let manifests: Vec<_> = (0..4)
        .map(|index| {
            manifest(
                &format!("a{index}"),
                &format!("A{index}"),
                json!(["catalog"]),
                json!(["movie"]),
                json!([{"type": "movie", "id": "top", "extra": [{"name": "search"}]}]),
            )
        })
        .collect();
    let started = Arc::new(Barrier::new(4));
    let (adapter, _) = adapter_with(
        &manifests,
        FakeAddons {
            catalog_hook: Some(Box::new(move |addon, _, _| {
                // Every one of them has to be in flight for any of them to pass.
                started.wait();
                Ok(vec![preview(&addon.id, &addon.name)])
            })),
            ..FakeAddons::default()
        },
    );
    let rows = adapter.search(Some("x"), None).unwrap();
    let ids: Vec<String> = rows.iter().map(|r| r.addon_id.clone()).collect();
    assert_eq!(ids, ["a0", "a1", "a2", "a3"]);
}

#[test]
fn test_discover_offers_what_can_be_browsed_with_its_filters() {
    let catalogue = manifest(
        "a",
        "A",
        json!(["catalog"]),
        json!(["movie", "series"]),
        json!([
            {"type": "movie", "id": "top", "name": "Popular", "extra": [
                {"name": "genre", "options": ["Action", "Drama"]},
                {"name": "skip"},
                {"name": "search"},
            ]},
            {"type": "movie", "id": "find", "extra": [{"name": "search", "isRequired": true}]},
            {"type": "series", "id": "year", "name": "By year", "extra": [
                {"name": "genre", "isRequired": true, "options": ["2026", "2025"]},
            ]},
        ]),
    );
    let (adapter, _) = adapter_with(&[catalogue], FakeAddons::default());
    let found = adapter.discover_catalogs().unwrap();
    let shape: Vec<(Value, Value)> = found
        .iter()
        .map(|c| (c["type"].clone(), c["id"].clone()))
        .collect();
    assert_eq!(
        shape,
        [
            (json!("movie"), json!("top")),
            (json!("series"), json!("year"))
        ]
    );
    assert_eq!(found[0]["pages"], true);
    assert_eq!(
        found[0]["extra"],
        json!([{"name": "genre", "required": false, "options": ["Action", "Drama"]}])
    );
    assert_eq!(found[0]["defaults"], json!({}));
    assert_eq!(found[1]["pages"], false);
    assert_eq!(found[1]["defaults"], json!({"genre": "2026"}));
}

#[test]
fn test_search_needs_a_query() {
    let (adapter, _) = adapter_with(&[], FakeAddons::default());
    for value in [Some(""), Some("   "), None] {
        assert!(
            invalid(adapter.search(value, None).unwrap_err()),
            "{value:?}"
        );
    }
}

fn movie_types() -> Vec<String> {
    vec!["movie".into(), "series".into()]
}

#[test]
fn test_home_skips_catalogues_that_require_an_extra() {
    let catalogue = manifest(
        "a",
        "A",
        json!(["catalog"]),
        json!(["movie"]),
        json!([
            {"type": "movie", "id": "top", "name": "Popular"},
            {"type": "movie", "id": "byGenre", "extra": [{"name": "genre", "isRequired": true}]},
        ]),
    );
    let (adapter, _) = adapter_with(
        &[catalogue],
        FakeAddons {
            catalogs: [(key("a", "movie", "top"), vec![preview("x", "x")])].into(),
            ..FakeAddons::default()
        },
    );
    let rows = adapter.home(&movie_types()).unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| r.catalog_id.clone())
            .collect::<Vec<_>>(),
        ["top"]
    );
}

#[test]
fn test_home_keeps_the_order_the_shelves_are_declared_in() {
    let letters = ["a", "b", "c", "d"];
    let manifests: Vec<_> = letters
        .iter()
        .enumerate()
        .map(|(i, id)| {
            manifest(
                id,
                &id.to_uppercase(),
                json!(["catalog"]),
                json!(["movie"]),
                json!([{"type": "movie", "id": format!("c{i}"), "name": format!("Row {i}")}]),
            )
        })
        .collect();
    // The last addon answers first and the first answers last.
    let delays: HashMap<String, u64> = [("a", 80), ("b", 60), ("c", 40), ("d", 20)]
        .iter()
        .map(|(k, v)| (k.to_string(), *v))
        .collect();
    let (adapter, _) = adapter_with(
        &manifests,
        FakeAddons {
            catalog_hook: Some(Box::new(move |addon, _, _| {
                std::thread::sleep(Duration::from_millis(delays[&addon.id]));
                Ok(vec![preview("x", "x")])
            })),
            ..FakeAddons::default()
        },
    );
    let began = Instant::now();
    let rows = adapter.home(&movie_types()).unwrap();
    let took = began.elapsed();
    assert_eq!(
        rows.iter()
            .map(|r| r.catalog_id.clone())
            .collect::<Vec<_>>(),
        ["c0", "c1", "c2", "c3"]
    );
    // Asked at the same time: one after another this is 0.20 s.
    assert!(took < Duration::from_millis(180), "{took:?}");
}

#[test]
fn test_home_loses_only_the_shelf_of_an_addon_that_is_down() {
    let a = manifest(
        "a",
        "A",
        json!(["catalog"]),
        json!(["movie"]),
        json!([{"type": "movie", "id": "top", "name": "Popular"}]),
    );
    let b = manifest(
        "b",
        "B",
        json!(["catalog"]),
        json!(["movie"]),
        json!([{"type": "movie", "id": "new", "name": "New"}]),
    );
    let (adapter, _) = adapter_with(
        &[a, b],
        FakeAddons {
            catalogs: [(key("b", "movie", "new"), vec![preview("x", "x")])].into(),
            failing: ["a".to_string()].into(),
            ..FakeAddons::default()
        },
    );
    let rows = adapter.home(&movie_types()).unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| r.catalog_id.clone())
            .collect::<Vec<_>>(),
        ["new"]
    );
}

fn catalog_and_stream() -> Map<String, Value> {
    manifest(
        "a",
        "A",
        json!(["catalog", "stream"]),
        json!(["movie"]),
        json!([{"type": "movie", "id": "top", "name": "Popular"}]),
    )
}

#[test]
fn test_a_catalogue_that_refuses_quickly_is_asked_again() {
    let (adapter, _) = adapter_with(
        &[catalog_and_stream()],
        FakeAddons {
            failing: ["a".to_string()].into(),
            ..FakeAddons::default()
        },
    );
    adapter.home(&movie_types()).unwrap();
    assert!(!adapter.home_penalised("a", "top"));
}

#[test]
fn test_a_hanging_catalogue_is_penalised_only_on_the_home_surface() {
    let (mut adapter, fake) = adapter_with(
        &[catalog_and_stream()],
        FakeAddons {
            catalog_hook: Some(Box::new(|_, _, _| {
                std::thread::sleep(Duration::from_millis(300));
                Ok(Vec::new())
            })),
            ..FakeAddons::default()
        },
    );
    adapter.timings.home_deadline = 0.05;
    let rows = adapter.home(&movie_types()).unwrap();
    assert!(rows.is_empty());
    assert!(adapter.home_penalised("a", "top"));
    assert!(adapter.streams("movie", "tt1", None).unwrap().is_empty());
    assert_eq!(fake.called("stream", "a", "movie", "tt1"), 1);
}

fn two_catalogues() -> Map<String, Value> {
    manifest(
        "a",
        "A",
        json!(["catalog"]),
        json!(["movie"]),
        json!([
            {"type": "movie", "id": "slow", "name": "Slow"},
            {"type": "movie", "id": "fast", "name": "Fast"},
            {"type": "movie", "id": "genre", "name": "By genre",
             "extra": [{"name": "genre", "isRequired": true, "options": ["Drama"]}]},
        ]),
    )
}

#[test]
fn test_one_hanging_catalogue_does_not_leave_out_the_addons_others() {
    let (mut adapter, fake) = adapter_with(
        &[two_catalogues()],
        FakeAddons {
            catalog_hook: Some(Box::new(|_, _, id| {
                if id == "slow" {
                    std::thread::sleep(Duration::from_millis(300));
                }
                Ok(vec![preview(id, id)])
            })),
            ..FakeAddons::default()
        },
    );
    adapter.timings.home_deadline = 0.1;
    let ids = |rows: Vec<mediabox_media_worker::stremio::adapter::CatalogRow>| {
        rows.into_iter().map(|r| r.catalog_id).collect::<Vec<_>>()
    };
    assert_eq!(ids(adapter.home(&movie_types()).unwrap()), ["fast"]);
    assert!(adapter.home_penalised("a", "slow"));
    assert!(!adapter.home_penalised("a", "fast"));
    assert_eq!(ids(adapter.home(&movie_types()).unwrap()), ["fast"]);
    assert_eq!(fake.called("catalog", "a", "movie", "slow"), 1);
    assert_eq!(fake.called("catalog", "a", "movie", "fast"), 2);
}

#[test]
fn test_the_board_plan_keeps_order_and_leaves_no_catalogue_out() {
    let (mut adapter, _) = adapter_with(
        &[two_catalogues(), simple("b", "stream", "movie")],
        FakeAddons {
            catalog_hook: Some(Box::new(|_, _, id| {
                if id == "slow" {
                    std::thread::sleep(Duration::from_millis(300));
                }
                Ok(Vec::new())
            })),
            ..FakeAddons::default()
        },
    );
    adapter.timings.home_deadline = 0.05;
    adapter.home(&movie_types()).unwrap();
    assert!(adapter.home_penalised("a", "slow"));
    let plan = adapter.home_catalogs(&movie_types()).unwrap();
    let ids: Vec<&str> = plan
        .iter()
        .map(|c| c["catalogId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["slow", "fast"]);
    // `addonId` names the installation: `id#mark`.
    assert!(plan[0]["addonId"].as_str().unwrap().starts_with("a#"));
    assert_eq!(plan[0]["name"], "Slow");
}

#[test]
fn test_resolving_a_descriptor_refuses_an_unplayable_one() {
    let (adapter, _) = adapter_with(&[], FakeAddons::default());
    assert!(invalid(
        adapter
            .resolve_descriptor(&json!({"externalUrl": "https://site/watch"}))
            .unwrap_err()
    ));
    assert!(invalid(adapter.resolve_descriptor(&json!({})).unwrap_err()));
    assert!(invalid(
        adapter
            .resolve_descriptor(&json!("not an object"))
            .unwrap_err()
    ));
}

// ------------------------------------------------------ AccountAvatarTests

struct AvatarAccount {
    users: Mutex<Value>,
    calls: Mutex<usize>,
}

impl Account for AvatarAccount {
    fn session(&self) -> StoredSession {
        StoredSession {
            auth_key: Some("k".into()),
            user_id: Some("u".into()),
            email: Some("e@x".into()),
        }
    }
    fn get_user(&self) -> Result<Option<Map<String, Value>>, MediaError> {
        *self.calls.lock().unwrap() += 1;
        Ok(self.users.lock().unwrap().as_object().cloned())
    }
}

#[test]
fn test_the_picture_is_read_once_an_hour_and_empty_is_none() {
    let now: Shared = Arc::new(Mutex::new(0.0));
    let clock = Arc::clone(&now);
    let mut adapter = HeadlessStremio::with_clock(
        &StremioConfig::default(),
        Arc::new(move || *clock.lock().unwrap()),
    );
    let account = Arc::new(AvatarAccount {
        users: Mutex::new(json!({"avatar": "https://img.example/a.png"})),
        calls: Mutex::new(0),
    });
    adapter.api = account.clone();
    assert_eq!(
        adapter.account_avatar(Some("k")).unwrap().as_deref(),
        Some("https://img.example/a.png")
    );
    *account.users.lock().unwrap() = json!({"avatar": ""});
    *now.lock().unwrap() = 60.0;
    assert_eq!(
        adapter.account_avatar(Some("k")).unwrap().as_deref(),
        Some("https://img.example/a.png")
    );
    assert_eq!(*account.calls.lock().unwrap(), 1);
    *now.lock().unwrap() = 4000.0;
    assert_eq!(adapter.account_avatar(Some("k")).unwrap(), None);
    assert_eq!(adapter.account_avatar(None).unwrap(), None);
}

/// An account that is never reached: no test of this file leaves the
/// machine, even when the addon collection it installed goes stale.
struct Offline;

impl Account for Offline {
    fn addon_collection(&self) -> Result<Vec<Map<String, Value>>, MediaError> {
        Err(MediaError::upstream(
            "the account API is not reachable from tests",
        ))
    }
}

fn subtitle_addons() -> Vec<Addon> {
    let legacy = manifest(
        "legacy",
        "OpenSubtitles",
        json!(["subtitles"]),
        json!(["movie"]),
        json!([]),
    );
    let v3 = manifest(
        "v3",
        "OpenSubtitles v3",
        json!(["subtitles"]),
        json!(["movie"]),
        json!([]),
    );
    [legacy, v3]
        .iter()
        .enumerate()
        .map(|(i, m)| parse_manifest(&format!("https://addon{i}/manifest.json"), m))
        .collect()
}

// ------------------------------------------------------- catalogue page cache

/// Discover opened after the board asks the page the board already has. On
/// the appliance it was asked from the network again and waited 8-9 s on a
/// stalled connection, with an empty screen.
#[test]
fn test_a_catalogue_page_the_board_fetched_is_discover_s_first_page() {
    let now: Shared = Arc::new(Mutex::new(1000.0));
    let clock = Arc::clone(&now);
    let mut adapter = HeadlessStremio::with_clock(
        &StremioConfig::default(),
        Arc::new(move || *clock.lock().unwrap()),
    );
    adapter.api = Arc::new(Offline);
    let page: Vec<MetaPreview> = (0..50)
        .map(|i| preview(&format!("tt{i}"), &format!("Film {i}")))
        .collect();
    let fake = Arc::new(FakeAddons {
        catalogs: [(key("a", "movie", "top"), page)].into(),
        ..FakeAddons::default()
    });
    adapter.addons_client = fake.clone();
    let install = |adapter: &mut HeadlessStremio, transport: &str| {
        adapter.set_addons(vec![parse_manifest(transport, &catalog_and_stream())]);
    };
    install(&mut adapter, "https://addon/config-1/manifest.json");

    // The board: twenty titles of the first page.
    let row = adapter
        .catalog("movie", "top", Some("a"), &[], Some(20))
        .unwrap();
    assert_eq!(row.len(), 20);
    // Discover: the whole page, without asking the addon again.
    let first = adapter
        .catalog("movie", "top", Some("a"), &[], None)
        .unwrap();
    assert_eq!(first.len(), 50);
    assert_eq!(fake.called("catalog", "a", "movie", "top"), 1);

    // A genre is another page.
    let genre = [("genre".to_string(), "Comedy".to_string())];
    adapter
        .catalog("movie", "top", Some("a"), &genre, None)
        .unwrap();
    assert_eq!(fake.called("catalog", "a", "movie", "top"), 2);

    // Past its freshness the page is asked again.
    *now.lock().unwrap() += CATALOG_CACHE_SECONDS + 1.0;
    // (The addon list itself is re-read on the same clock.)
    install(&mut adapter, "https://addon/config-1/manifest.json");
    adapter
        .catalog("movie", "top", Some("a"), &[], None)
        .unwrap();
    assert_eq!(fake.called("catalog", "a", "movie", "top"), 3);

    // Another configuration of the addon is another account's page.
    install(&mut adapter, "https://addon/config-2/manifest.json");
    adapter
        .catalog("movie", "top", Some("a"), &[], None)
        .unwrap();
    assert_eq!(fake.called("catalog", "a", "movie", "top"), 4);
}
