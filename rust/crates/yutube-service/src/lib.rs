//! YuTube's service layer (Directive 05, work package A).
//!
//! * [`client::Service`] -- the documented YouTube Data API v3 and the public
//!   channel feeds, asynchronously, with quota, cache, retry and cancel.
//! * [`auth`] -- the owner's API key or the account signed in on the device,
//!   read from where the product keeps them; never printed.
//! * [`model`] -- typed videos, channels, comments, pages; the readers.
//! * [`playback`] -- the route a video can be played by, and why the native
//!   one is closed.
//! * [`error`] -- what went wrong, sorted by what to do about it, including
//!   [`error::Unavailable`]: what YouTube's documented services do not give.
//!
//! No mock or fixture data exists outside `#[cfg(test)]` and `tests/`.

pub mod auth;
pub mod client;
pub mod error;
pub mod model;
pub mod playback;
pub mod quota;

pub use client::{Cancel, Config, Endpoints, SearchFilter, Service};
pub use error::{Error, Unavailable};
