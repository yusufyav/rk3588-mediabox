//! OpenSubtitles.com as the worker asks it (`media/tests/test_opensubtitles.py`):
//! which requests, in which order, and what is never sent, spent or said. A
//! stand-in API answers; nothing here touches the network, and the key and
//! password are not real ones.

use base64::Engine;
use mediabox_media_worker::http::HttpResponse;
use mediabox_media_worker::py;
use mediabox_media_worker::subtitles::eligibility;
use mediabox_media_worker::subtitles::opensubtitles::{
    Call, Credentials, OpenSubtitlesCom, parse_result, target_for,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const KEY: &str = "app-key-not-a-real-one";
const PASSWORD: &str = "hunter2-not-a-real-one";

fn token(expires: f64) -> String {
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(format!("{{\"exp\": {}}}", py::float_repr(expires)));
    format!("eyJhbGciOiJIUzI1NiJ9.{claims}.signature")
}

fn result_with(
    file_id: i64,
    language: &str,
    result_id: &str,
    hash_match: Option<bool>,
    extra: Value,
) -> Value {
    let mut attributes = json!({
        "subtitle_id": result_id,
        "language": language,
        "release": "Film.2012.1080p.BluRay.x264-GRP",
        "fps": 23.976,
        "nb_cd": 1,
        "files": [{"file_id": file_id, "cd_number": 1, "file_name": "film.srt"}],
    });
    for (key, value) in extra.as_object().unwrap() {
        attributes[key] = value.clone();
    }
    if let Some(flag) = hash_match {
        attributes["moviehash_match"] = json!(flag);
    }
    json!({"id": result_id, "type": "subtitle", "attributes": attributes})
}

fn result(file_id: i64, language: &str) -> Value {
    result_with(file_id, language, "9000001", None, json!({}))
}

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    host: String,
    path: String,
    query: String,
    params: BTreeMap<String, String>,
    body: Option<Value>,
    headers: HashMap<String, String>,
}

struct ApiState {
    calls: Vec<Seen>,
    search: Vec<Vec<Value>>,
    download: Value,
    download_status: u16,
    login_status: u16,
    clock: f64,
}

/// The stand-in API: answers by path, keeps every request.
#[derive(Clone)]
struct Api(Arc<Mutex<ApiState>>);

impl Api {
    fn new() -> Self {
        Api(Arc::new(Mutex::new(ApiState {
            calls: Vec::new(),
            search: Vec::new(),
            download: json!({"link": "http://127.0.0.1:1/link/secret-link", "remaining": 17, "requests": 3,
                             "reset_time_utc": "2099-01-01T00:00:00.000Z", "file_name": "f.srt",
                             "message": "", "reset_time": ""}),
            download_status: 200,
            login_status: 200,
            clock: 1_000_000.0,
        })))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ApiState> {
        self.0.lock().unwrap()
    }

    fn answer(status: u16, payload: &Value) -> HttpResponse {
        HttpResponse {
            status,
            headers: [("content-type".to_string(), "application/json".to_string())]
                .into_iter()
                .collect(),
            body: serde_json::to_vec(payload).unwrap(),
            url: String::new(),
        }
    }

    fn handle(&self, call: &Call) -> HttpResponse {
        let parsed = url::Url::parse(&call.url).unwrap();
        let path = parsed.path().to_string();
        let query = parsed.query().unwrap_or("").to_string();
        let seen = Seen {
            method: call.method.to_string(),
            host: parsed.host_str().unwrap_or("").to_string(),
            params: parsed
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect(),
            path: path.clone(),
            query,
            body: call
                .body
                .as_ref()
                .map(|b| serde_json::from_slice(b).unwrap()),
            headers: call.headers.iter().cloned().collect(),
        };
        let mut state = self.state();
        state.calls.push(seen);
        if path.ends_with("/login") {
            if state.login_status != 200 {
                return Self::answer(state.login_status, &json!({"message": "no"}));
            }
            return Self::answer(
                200,
                &json!({"token": token(state.clock + 86400.0), "base_url": "api.opensubtitles.com",
                "status": 200, "user": {"allowed_downloads": 20, "vip": false, "level": "Sub leecher", "user_id": 1}}),
            );
        }
        if path.ends_with("/infos/user") {
            return Self::answer(
                200,
                &json!({"data": {"allowed_downloads": 20, "remaining_downloads": 18, "vip": false,
                "level": "Sub leecher", "user_id": 1, "downloads_count": 2}}),
            );
        }
        if path.ends_with("/subtitles") {
            let data = if state.search.is_empty() {
                Vec::new()
            } else {
                state.search.remove(0)
            };
            return Self::answer(200, &json!({"total_count": data.len(), "data": data}));
        }
        if path.ends_with("/download") {
            return Self::answer(state.download_status, &state.download.clone());
        }
        Self::answer(404, &json!({}))
    }

    fn calls(&self) -> Vec<Seen> {
        self.state().calls.clone()
    }

    fn paths(&self) -> Vec<String> {
        self.calls()
            .iter()
            .map(|c| c.path.rsplit('/').next().unwrap().to_string())
            .collect()
    }
}

fn provider_with(api: &Api, account: bool, state: Option<&Path>) -> OpenSubtitlesCom {
    let credentials = Credentials::new(
        Some(KEY),
        account.then_some("someone"),
        account.then_some(PASSWORD),
    );
    let (transport_api, clock_api) = (api.clone(), api.clone());
    OpenSubtitlesCom::new(
        credentials,
        state,
        Arc::new(move |call: &Call| Ok(transport_api.handle(call))),
        Arc::new(move || clock_api.state().clock),
        Arc::new(|_| {}),
    )
}

fn provider(api: &Api) -> OpenSubtitlesCom {
    provider_with(api, false, None)
}

fn langs(codes: &[&str]) -> Vec<String> {
    codes.iter().map(|c| c.to_string()).collect()
}

fn movie(id: &str) -> mediabox_media_worker::subtitles::opensubtitles::Target {
    target_for(Some("movie"), Some(id), None, None, None, None)
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn ids(target: &mediabox_media_worker::subtitles::opensubtitles::Target) -> Value {
    Value::Object(target.ids().into_iter().collect())
}

/// A directory of its own per test, in the cargo test directory.
fn directory(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("wp04-opensubtitles")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// --------------------------------------------------------------- Targets

#[test]
fn a_film_is_its_imdb_number() {
    assert_eq!(ids(&movie("tt0133093")), json!({"imdb_id": 133093}));
    assert_eq!(ids(&movie("tmdb:603")), json!({"tmdb_id": 603}));
}

#[test]
fn an_episode_is_its_series_season_and_number() {
    let target = target_for(
        Some("series"),
        Some("tt10986410"),
        Some("tt10986410:1:1"),
        None,
        None,
        None,
    );
    assert_eq!(
        ids(&target),
        json!({"parent_imdb_id": 10986410, "season_number": 1, "episode_number": 1})
    );
}

#[test]
fn no_identity_leaves_the_name() {
    let target = target_for(
        Some("movie"),
        Some("local:abc"),
        None,
        None,
        Some("Film.2012.mkv"),
        None,
    );
    assert_eq!(ids(&target), json!({}));
    assert_eq!(
        Value::Object(target.text().into_iter().collect()),
        json!({"query": "film.2012.mkv"})
    );
}

#[test]
fn a_malformed_hash_is_not_sent() {
    assert_eq!(
        target_for(Some("movie"), Some("tt1"), None, Some("xyz"), None, None).moviehash,
        None
    );
}

// ---------------------------------------------------------------- Search

#[test]
fn the_hash_is_asked_first_and_alone() {
    let api = Api::new();
    api.state().search = vec![vec![
        result_with(11, "tr", "9000001", Some(true), json!({})),
        result_with(12, "en", "9000001", Some(true), json!({})),
    ]];
    let target = target_for(
        Some("movie"),
        Some("tt1859650"),
        None,
        Some("00ff00ff00ff00ff"),
        None,
        Some("Some Film"),
    );
    let found = provider(&api).search(&target, &langs(&["tr", "en"]));
    assert_eq!(api.paths(), ["subtitles"]);
    let calls = api.calls();
    assert_eq!(
        calls[0].query,
        "languages=en%2Ctr&moviehash=00ff00ff00ff00ff"
    );
    assert_eq!(calls[0].headers["Api-Key"], KEY);
    assert_eq!(calls[0].headers["User-Agent"], "MediaBox v2.0");
    assert_eq!(calls[0].host, "api.opensubtitles.com");
    assert!(found.iter().all(|s| s.hash_match));
    assert_eq!(
        found
            .iter()
            .map(|s| s.provider.as_deref().unwrap())
            .collect::<Vec<_>>(),
        ["opensubtitles_com"; 2]
    );
}

#[test]
fn without_a_hash_answer_the_imdb_identity_is_asked() {
    let api = Api::new();
    api.state().search = vec![vec![], vec![result(21, "tr")]];
    let target = target_for(
        Some("movie"),
        Some("tt1859650"),
        None,
        Some("00ff00ff00ff00ff"),
        None,
        None,
    );
    let found = provider(&api).search(&target, &langs(&["tr"]));
    let asked: Vec<_> = api.calls().into_iter().map(|c| c.params).collect();
    assert_eq!(
        asked,
        [
            params(&[("languages", "tr"), ("moviehash", "00ff00ff00ff00ff")]),
            params(&[("imdb_id", "1859650"), ("languages", "tr")]),
        ]
    );
    assert_eq!(found.len(), 1);
    assert!(!found[0].hash_match);
}

#[test]
fn the_identity_is_asked_only_for_languages_the_hash_left_empty() {
    let api = Api::new();
    api.state().search = vec![
        vec![result_with(31, "tr", "9000001", Some(true), json!({}))],
        vec![result(32, "en")],
    ];
    let target = target_for(
        Some("movie"),
        Some("tt1859650"),
        None,
        Some("00ff00ff00ff00ff"),
        None,
        None,
    );
    provider(&api).search(&target, &langs(&["tr", "en"]));
    assert_eq!(
        api.calls()[1].params,
        params(&[("imdb_id", "1859650"), ("languages", "en")])
    );
}

#[test]
fn an_episode_is_asked_by_its_series_and_numbers() {
    let api = Api::new();
    api.state().search = vec![vec![result(41, "tr")]];
    let target = target_for(
        Some("series"),
        Some("tt10986410"),
        Some("tt10986410:1:1"),
        None,
        None,
        Some("A Series"),
    );
    provider(&api).search(&target, &langs(&["tr"]));
    let calls = api.calls();
    assert_eq!(
        calls[0].query,
        "episode_number=1&languages=tr&parent_imdb_id=10986410&season_number=1"
    );
    assert!(!calls[0].params.contains_key("query"));
}

#[test]
fn a_name_is_the_last_resort_only() {
    let api = Api::new();
    let target = target_for(
        Some("movie"),
        Some("local:x"),
        None,
        None,
        Some("Film.2012.1080p.mkv"),
        None,
    );
    provider(&api).search(&target, &langs(&["tr"]));
    assert_eq!(
        api.calls()[0].params,
        params(&[("languages", "tr"), ("query", "film.2012.1080p.mkv")])
    );
    let api = Api::new();
    let target = target_for(
        Some("movie"),
        Some("tt5"),
        None,
        None,
        Some("Film.2012.1080p.mkv"),
        None,
    );
    provider(&api).search(&target, &langs(&["tr"]));
    assert!(api.calls().iter().all(|c| !c.params.contains_key("query")));
}

#[test]
fn searching_downloads_nothing() {
    let api = Api::new();
    api.state().search = vec![(1..9).map(|n| result(n, "tr")).collect()];
    provider(&api).search(&movie("tt1"), &langs(&["tr"]));
    assert!(!api.paths().contains(&"download".to_string()));
}

#[test]
fn without_a_key_nothing_is_asked() {
    let api = Api::new();
    let inner = api.clone();
    let quiet = OpenSubtitlesCom::new(
        Credentials::default(),
        None,
        Arc::new(move |call: &Call| Ok(inner.handle(call))),
        mediabox_media_worker::subtitles::opensubtitles::system_clock(),
        Arc::new(|_| {}),
    );
    assert!(quiet.search(&movie("tt1"), &langs(&["tr"])).is_empty());
    assert!(api.calls().is_empty());
    assert_eq!(quiet.status()["state"], "not-configured");
}

// --------------------------------------------------------------- Results

#[test]
fn everything_the_result_says_is_kept() {
    let subtitle = parse_result(&result_with(
        777,
        "pt-BR",
        "555",
        Some(true),
        json!({"fps": 25.0, "hearing_impaired": true, "from_trusted": true, "ratings": 8.5,
               "download_count": 1234, "ai_translated": false}),
    ))
    .unwrap();
    let details = subtitle.details.as_ref().unwrap();
    assert_eq!(
        (details.subtitle_id.as_deref(), details.file_id),
        (Some("555"), Some(777))
    );
    assert_eq!(
        (details.fps, details.nb_cd, details.files),
        (Some(25.0), Some(1), 1)
    );
    assert!(details.hearing_impaired && details.from_trusted);
    assert_eq!(
        (details.ratings, details.download_count),
        (Some(8.5), Some(1234))
    );
    assert!(subtitle.hash_match);
    assert_eq!(
        subtitle.label.as_deref(),
        Some("Film.2012.1080p.BluRay.x264-GRP")
    );
}

#[test]
fn a_result_without_a_file_is_nothing() {
    assert!(parse_result(&result_with(1, "tr", "9000001", None, json!({"files": []}))).is_none());
}

// -------------------------------------------------------------- Download

#[test]
fn the_file_id_is_downloaded_not_the_subtitle_id() {
    let api = Api::new();
    api.state().search = vec![vec![result_with(4242, "tr", "9999", None, json!({}))]];
    let service = provider(&api);
    let found = service.search(&movie("tt1"), &langs(&["tr"]));
    assert_eq!(found.len(), 1);
    let link = service
        .download(found[0].details.as_ref().unwrap().file_id.unwrap())
        .unwrap();
    assert_eq!(link, api.state().download["link"]);
    let download = api.calls().last().unwrap().clone();
    assert_eq!(download.method, "POST");
    assert_eq!(download.body, Some(json!({"file_id": 4242})));
    assert!(!download.body.unwrap().to_string().contains("9999"));
    assert_eq!(service.status()["remainingDownloads"], 17);
}

#[test]
fn a_used_up_quota_is_said_and_not_asked_again() {
    let api = Api::new();
    {
        let mut state = api.state();
        state.download_status = 406;
        state.download = json!({"requests": 21, "remaining": -1, "message": "quota",
                                "reset_time_utc": "2099-01-01T00:00:00.000Z"});
    }
    let service = provider(&api);
    let caught = service.download(1).unwrap_err();
    assert_eq!(caught.code, "SUBTITLE_QUOTA_EXHAUSTED");
    assert_eq!(
        service.download(2).unwrap_err().code,
        "SUBTITLE_QUOTA_EXHAUSTED"
    );
    assert_eq!(api.paths().iter().filter(|p| *p == "download").count(), 1);
    let status = service.status();
    assert_eq!(
        (
            status["state"].clone(),
            status["remainingDownloads"].clone()
        ),
        (json!("quota-exhausted"), json!(0))
    );
    assert_eq!(status["resetTimeUtc"], "2099-01-01T00:00:00.000Z");
    service.search(&movie("tt1"), &langs(&["tr"]));
    assert_eq!(api.paths().last().unwrap(), "subtitles");
}

#[test]
fn the_last_download_of_the_day_stops_the_next() {
    let api = Api::new();
    api.state().download["remaining"] = json!(0);
    let service = provider(&api);
    service.download(1).unwrap();
    assert_eq!(
        service.download(2).unwrap_err().code,
        "SUBTITLE_QUOTA_EXHAUSTED"
    );
    assert_eq!(api.paths().iter().filter(|p| *p == "download").count(), 1);
}

// --------------------------------------------------------------- Account

#[test]
fn one_login_serves_every_request_and_the_quota_is_the_servers() {
    let api = Api::new();
    let service = provider_with(&api, true, None);
    service.search(&movie("tt1"), &langs(&["tr"]));
    service.search(&movie("tt2"), &langs(&["tr"]));
    service.download(5).unwrap();
    assert_eq!(api.paths().iter().filter(|p| *p == "login").count(), 1);
    assert!(
        api.calls()
            .iter()
            .filter(|c| c.path.ends_with("/subtitles") || c.path.ends_with("/download"))
            .all(|c| c
                .headers
                .get("Authorization")
                .is_some_and(|a| a.starts_with("Bearer ")))
    );
    let status = service.status();
    assert_eq!(
        (status["allowedDownloads"].clone(), status["vip"].clone()),
        (json!(20), json!(false))
    );
    assert_eq!(status["remainingDownloads"], 17);
    assert_eq!(status["authenticated"], true);
}

#[test]
fn the_token_outlives_a_restart() {
    use std::os::unix::fs::PermissionsExt;
    let api = Api::new();
    let state = directory("restart");
    provider_with(&api, true, Some(&state)).search(&movie("tt1"), &langs(&["tr"]));
    let kept = state.join("opensubtitles-session.json");
    assert_eq!(
        std::fs::metadata(&kept).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!std::fs::read_to_string(&kept).unwrap().contains(PASSWORD));
    let again = provider_with(&api, true, Some(&state));
    again.search(&movie("tt2"), &langs(&["tr"]));
    assert_eq!(api.paths().iter().filter(|p| *p == "login").count(), 1);
}

#[test]
fn refused_credentials_are_not_sent_again() {
    let api = Api::new();
    api.state().login_status = 401;
    let service = provider_with(&api, true, None);
    service.search(&movie("tt1"), &langs(&["tr"]));
    service.search(&movie("tt2"), &langs(&["tr"]));
    service.download(3).unwrap();
    assert_eq!(api.paths().iter().filter(|p| *p == "login").count(), 1);
    assert_eq!(service.status()["state"], "login-refused");
    assert!(
        !api.calls()
            .last()
            .unwrap()
            .headers
            .contains_key("Authorization")
    );
}

#[test]
fn no_secret_is_said() {
    let api = Api::new();
    let service = provider_with(&api, true, None);
    service.download(3).unwrap();
    let said = format!("{}{:?}", service.status(), service.credentials);
    let link = api.state().download["link"].as_str().unwrap().to_string();
    for secret in [KEY, PASSWORD, "someone", "Bearer", link.as_str()] {
        assert!(!said.contains(secret), "{secret}");
    }
}

/// What this checks is the reading and emptying of a map. That the
/// worker's own process environment is consumed at start, as the reference
/// consumed `os.environ`, is `tests/startup_environment.rs`.
#[test]
fn the_environment_is_read_and_emptied() {
    let mut environment: BTreeMap<String, String> = [
        ("OPENSUBTITLES_API_KEY", KEY),
        ("OPENSUBTITLES_USERNAME", "u"),
        ("OPENSUBTITLES_PASSWORD", PASSWORD),
        ("PATH", "/bin"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let credentials = Credentials::from_environment(&mut environment, true);
    assert!(credentials.configured() && credentials.account());
    assert_eq!(
        environment,
        [("PATH".to_string(), "/bin".to_string())]
            .into_iter()
            .collect()
    );
}

#[test]
fn systemd_credentials_are_read_too() {
    let directory = directory("systemd");
    std::fs::write(directory.join("opensubtitles_api_key"), format!("{KEY}\n")).unwrap();
    let mut environment: BTreeMap<String, String> = [(
        "CREDENTIALS_DIRECTORY".to_string(),
        directory.display().to_string(),
    )]
    .into_iter()
    .collect();
    let credentials = Credentials::from_environment(&mut environment, false);
    assert_eq!(credentials.api_key.as_deref(), Some(KEY));
    assert!(!credentials.account());
}

// -------------------------------------------------------------- Metadata

#[test]
fn what_the_metadata_alone_refuses() {
    let verdict = |extra: Value, hash: Option<bool>| {
        let subtitle = parse_result(&result_with(1, "tr", "9000001", hash, extra)).unwrap();
        eligibility::from_metadata(
            subtitle.details.as_ref(),
            Some(24000.0 / 1001.0),
            subtitle.hash_match,
        )
        .map(|found| found.result.value())
    };
    assert_eq!(verdict(json!({"nb_cd": 2}), None), Some("REJECT_PARTIAL"));
    assert_eq!(
        verdict(
            json!({"files": [{"file_id": 1, "cd_number": 1}, {"file_id": 2, "cd_number": 2}]}),
            None
        ),
        Some("REJECT_PARTIAL")
    );
    assert_eq!(
        verdict(json!({"foreign_parts_only": true}), None),
        Some("REJECT_PARTIAL")
    );
    assert_eq!(
        verdict(json!({"fps": 25.0}), None),
        Some("REJECT_TIMEBASE_MISMATCH")
    );
    assert_eq!(verdict(json!({"fps": 24.0}), None), None);
    assert_eq!(verdict(json!({"fps": 30.0 + 0.4}), None), None);
    assert_eq!(verdict(json!({"fps": 0}), None), None);
    assert_eq!(
        verdict(json!({"release": "Film.Part.1.2012", "fps": 23.976}), None),
        None
    );
    assert_eq!(verdict(json!({"fps": 25.0}), Some(true)), None);
}
