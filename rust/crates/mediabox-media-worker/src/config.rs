//! The command line and what it configures (`media/server.py`, `main`;
//! `media/api.py`, `MediaCoreConfig`).
//!
//! The options are the Python worker's, by name and default, so the
//! production unit's `ExecStart` arguments mean the same to this binary.

use crate::inspector::FFprobeConfig;
use crate::proxy::FFmpegConfig;
use crate::security::{IpLiteral, classify, parse_ip};
use crate::subtitles::opensubtitles::Credentials;
use clap::Parser;
use std::net::IpAddr;
use std::path::PathBuf;

#[derive(Debug, Clone, Parser)]
#[command(
    name = "mediabox-media-worker",
    about = "MediaBox media core (standalone)"
)]
pub struct Arguments {
    #[arg(long, default_value = "127.0.0.1")]
    pub bind: String,
    #[arg(long, default_value_t = 8790)]
    pub port: u16,
    #[arg(long, default_value = "http://127.0.0.1:11470")]
    pub streaming_server: String,
    /// capability profile name
    #[arg(long)]
    pub profile: Option<String>,
    /// path for the Stremio session file
    #[arg(long)]
    pub state: Option<String>,
    /// public base URL for session links
    #[arg(long, default_value = "")]
    pub base_url: String,
    /// loopback base URL for Kodi
    #[arg(long, default_value = "")]
    pub loopback_base_url: String,
    /// absolute directory a file:// source may live under (repeatable)
    #[arg(long)]
    pub allow_file_prefix: Vec<String>,
    /// path to the appliance library manifest (JSON)
    #[arg(long)]
    pub library: Option<String>,
    /// directory for fetched and corrected subtitles (default: beside --state)
    #[arg(long)]
    pub subtitle_cache: Option<String>,
    /// the most one subtitle sync may download of an HTTP source
    #[arg(long)]
    pub subtitle_sync_max_bytes: Option<i64>,
    #[arg(long, default_value = "INFO")]
    pub log_level: String,
    #[arg(long, default_value_t = 45.0)]
    pub idle_timeout: f64,
    /// default: $MEDIABOX_TORRENT_NETWORK_STATUS, else UNKNOWN
    #[arg(long)]
    pub torrent_network_status: Option<String>,
}

/// The most one subtitle sync may download (`media/subtitles/service.py`,
/// `DEFAULT_MAX_BYTES`).
pub const DEFAULT_SUBTITLE_SYNC_MAX_BYTES: i64 = crate::subtitles::service::DEFAULT_MAX_BYTES;

#[derive(Debug, Clone, PartialEq)]
pub struct MediaCoreConfig {
    pub streaming_server_url: String,
    pub capability_profile: Option<String>,
    pub session_state_path: Option<String>,
    pub base_url: String,
    /// The loopback origin Kodi uses; the session URL handed to the
    /// television is rewritten to it.
    pub loopback_base_url: String,
    pub ffprobe: FFprobeConfig,
    pub ffmpeg: FFmpegConfig,
    /// The Stremio account API. Not an option of the command line: the
    /// reference always used the provider's own; tests point it at a mock.
    pub stremio_api_url: String,
    pub idle_timeout_seconds: f64,
    pub allowed_file_prefixes: Vec<String>,
    pub torrent_network_status: String,
    /// The operator-declared library manifest. Absent is a normal appliance
    /// with no library of its own.
    pub library_path: Option<String>,
    /// Where fetched subtitles, corrected timelines and sync answers are kept.
    pub subtitle_cache_dir: Option<String>,
    pub subtitle_sync_max_bytes: i64,
    /// OpenSubtitles.com's application key and, optionally, an account;
    /// read by `main` from its environment, never from the command line.
    pub opensubtitles: Option<Credentials>,
    /// The program run as the subtitle engine; `None` is this executable.
    pub subtitle_engine: Option<PathBuf>,
}

impl Default for MediaCoreConfig {
    fn default() -> Self {
        Self {
            streaming_server_url: "http://127.0.0.1:11470".into(),
            capability_profile: None,
            session_state_path: None,
            base_url: String::new(),
            loopback_base_url: String::new(),
            ffprobe: FFprobeConfig::default(),
            ffmpeg: FFmpegConfig::default(),
            stremio_api_url: crate::stremio::api::DEFAULT_API_URL.into(),
            idle_timeout_seconds: 45.0,
            allowed_file_prefixes: Vec::new(),
            torrent_network_status: "UNKNOWN".into(),
            library_path: None,
            subtitle_cache_dir: None,
            subtitle_sync_max_bytes: DEFAULT_SUBTITLE_SYNC_MAX_BYTES,
            opensubtitles: None,
            subtitle_engine: None,
        }
    }
}

/// Where the server listens, once the options are known to be acceptable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listen {
    pub address: IpAddr,
    /// An IPv6 zone, by interface name or number.
    pub scope: Option<String>,
    pub port: u16,
}

/// `os.path.dirname`.
fn dirname(path: &str) -> &str {
    let head = &path[..path.rfind('/').map_or(0, |at| at + 1)];
    if !head.is_empty() && !head.bytes().all(|b| b == b'/') {
        head.trim_end_matches('/')
    } else {
        head
    }
}

/// `os.path.join(directory, name)` for a relative `name`.
fn join(directory: &str, name: &str) -> String {
    if directory.is_empty() || directory.ends_with('/') {
        format!("{directory}{name}")
    } else {
        format!("{directory}/{name}")
    }
}

impl Arguments {
    /// The checks `main` made before anything started, with its messages.
    /// `environment` is `MEDIABOX_TORRENT_NETWORK_STATUS` as the process
    /// found it.
    pub fn into_config(
        self,
        environment: Option<String>,
    ) -> Result<(Listen, MediaCoreConfig), String> {
        let (address, scope) = match parse_ip(&self.bind) {
            Some(IpLiteral::V4(v4)) => (IpAddr::V4(v4), None),
            Some(IpLiteral::V6 { address, scope }) => (IpAddr::V6(address), scope),
            None => return Err("--bind must be a literal loopback address".into()),
        };
        if !classify(&address).loopback {
            return Err("media worker is local-only; --bind must be loopback".into());
        }
        if self.idle_timeout <= 0.0 {
            return Err("--idle-timeout must be positive".into());
        }
        let base_url = if self.base_url.is_empty() {
            format!("http://{}:{}", self.bind, self.port)
        } else {
            self.base_url
        };
        let subtitle_cache_dir = self
            .subtitle_cache
            .filter(|dir| !dir.is_empty())
            .or_else(|| {
                self.state
                    .as_deref()
                    .map(|state| join(dirname(state), "subtitles"))
            });
        let config = MediaCoreConfig {
            streaming_server_url: self.streaming_server,
            capability_profile: self.profile,
            session_state_path: self.state,
            base_url,
            loopback_base_url: self.loopback_base_url,
            ffprobe: FFprobeConfig::default(),
            ffmpeg: FFmpegConfig::default(),
            stremio_api_url: crate::stremio::api::DEFAULT_API_URL.into(),
            idle_timeout_seconds: self.idle_timeout,
            allowed_file_prefixes: self.allow_file_prefix,
            torrent_network_status: self
                .torrent_network_status
                .or(environment)
                .unwrap_or_else(|| "UNKNOWN".into()),
            library_path: self.library,
            subtitle_cache_dir,
            subtitle_sync_max_bytes: self
                .subtitle_sync_max_bytes
                .filter(|bytes| *bytes != 0)
                .unwrap_or(DEFAULT_SUBTITLE_SYNC_MAX_BYTES),
            opensubtitles: None,
            subtitle_engine: None,
        };
        Ok((
            Listen {
                address,
                scope,
                port: self.port,
            },
            config,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Arguments {
        Arguments::try_parse_from(
            std::iter::once("mediabox-media-worker").chain(args.iter().copied()),
        )
        .unwrap()
    }

    /// The production unit's `ExecStart`, word for word.
    const UNIT: &[&str] = &[
        "--bind",
        "127.0.0.1",
        "--port",
        "8790",
        "--streaming-server",
        "http://127.0.0.1:11470",
        "--state",
        "/var/lib/mediabox-media-worker/stremio-session.json",
        "--base-url",
        "http://127.0.0.1:8790",
        "--loopback-base-url",
        "http://127.0.0.1:8790",
        "--library",
        "/etc/mediabox-library.json",
        "--allow-file-prefix",
        "/opt/rk3588-mediabox/assets/",
    ];

    #[test]
    fn the_production_command_line_is_understood() {
        let (listen, config) = parse(UNIT)
            .into_config(Some("TORRENT_NETWORK_BLOCKED".into()))
            .unwrap();
        assert_eq!(listen.address.to_string(), "127.0.0.1");
        assert_eq!(listen.port, 8790);
        assert_eq!(config.base_url, "http://127.0.0.1:8790");
        assert_eq!(
            config.library_path.as_deref(),
            Some("/etc/mediabox-library.json")
        );
        assert_eq!(
            config.allowed_file_prefixes,
            vec!["/opt/rk3588-mediabox/assets/".to_string()]
        );
        assert_eq!(
            config.subtitle_cache_dir.as_deref(),
            Some("/var/lib/mediabox-media-worker/subtitles")
        );
        assert_eq!(config.torrent_network_status, "TORRENT_NETWORK_BLOCKED");
        assert_eq!(config.idle_timeout_seconds, 45.0);
    }

    #[test]
    fn defaults_are_the_python_ones() {
        let (listen, config) = parse(&[]).into_config(None).unwrap();
        assert_eq!(
            (listen.address.to_string(), listen.port),
            ("127.0.0.1".into(), 8790)
        );
        assert_eq!(config.base_url, "http://127.0.0.1:8790");
        assert_eq!(config.streaming_server_url, "http://127.0.0.1:11470");
        assert_eq!(config.subtitle_cache_dir, None);
        assert_eq!(config.torrent_network_status, "UNKNOWN");
        assert_eq!(
            config.subtitle_sync_max_bytes,
            DEFAULT_SUBTITLE_SYNC_MAX_BYTES
        );
        let explicit = parse(&["--torrent-network-status", "OK"])
            .into_config(Some("BLOCKED".into()))
            .unwrap()
            .1;
        assert_eq!(explicit.torrent_network_status, "OK");
        let state = parse(&["--state", "session.json"])
            .into_config(None)
            .unwrap()
            .1;
        assert_eq!(state.subtitle_cache_dir.as_deref(), Some("subtitles"));
    }

    #[test]
    fn the_worker_only_listens_on_loopback() {
        assert_eq!(
            parse(&["--bind", "0.0.0.0"]).into_config(None).unwrap_err(),
            "media worker is local-only; --bind must be loopback"
        );
        assert_eq!(
            parse(&["--bind", "192.168.2.51"])
                .into_config(None)
                .unwrap_err(),
            "media worker is local-only; --bind must be loopback"
        );
        assert_eq!(
            parse(&["--bind", "localhost"])
                .into_config(None)
                .unwrap_err(),
            "--bind must be a literal loopback address"
        );
        let (listen, config) = parse(&["--bind", "::1"]).into_config(None).unwrap();
        assert!(listen.address.is_ipv6());
        assert_eq!(config.base_url, "http://::1:8790");
        assert!(parse(&["--bind", "127.0.0.2"]).into_config(None).is_ok());
        assert!(
            parse(&["--bind", "::ffff:127.0.0.1"])
                .into_config(None)
                .is_ok()
        );
    }

    #[test]
    fn the_idle_timeout_must_be_positive() {
        assert_eq!(
            parse(&["--idle-timeout", "0"])
                .into_config(None)
                .unwrap_err(),
            "--idle-timeout must be positive"
        );
    }

    #[test]
    fn dirname_follows_os_path() {
        assert_eq!(dirname("/var/lib/x/state.json"), "/var/lib/x");
        assert_eq!(dirname("/state.json"), "/");
        assert_eq!(dirname("state.json"), "");
    }
}
