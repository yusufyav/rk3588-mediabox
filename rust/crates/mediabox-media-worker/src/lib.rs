//! MediaBox media worker, in Rust.
//!
//! A port of the Python worker under `media/`, kept to its HTTP contract
//! (`/media`, loopback only, port 8790). Each module names the Python module
//! it replaces; `py` holds the Python conversions the contract was written in.
//!
//! This build carries the foundation, the inspector, the playback policy, the
//! appliance library, the provider bridge, sessions and the subtitle system.
//! It is not yet deployed in place of the Python worker.

pub mod api;
pub mod body;
mod cancel;
pub mod config;
pub mod digest;
pub mod dns;
pub mod error;
pub mod http;
pub mod inspector;
pub mod language;
pub mod library;
pub mod log;
pub mod policy;
mod process;
pub mod proxy;
pub mod py;
pub mod security;
pub mod server;
pub mod stremio;
pub mod subtitles;
