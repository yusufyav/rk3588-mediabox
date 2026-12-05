//! Integration cases share one test binary; individual cases stay in modules.

mod common;

#[path = "playback_policy/policy.rs"]
mod policy;
#[path = "playback_policy/ranking.rs"]
mod ranking;
