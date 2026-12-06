//! The headless Stremio provider (`media/stremio/`): the account API, the
//! addon protocol, the local streaming server as a resolver, and the
//! account's own record of what was watched.

pub mod adapter;
pub mod addons;
pub mod api;
pub mod clock;
pub mod content;
pub mod last_used;
pub mod library_state;
pub mod local_search;
pub mod models;
pub mod server;
pub mod watched;

pub use adapter::{HeadlessStremio, StremioConfig};
pub use models::{ResolvedStream, Stream, StreamKind};
