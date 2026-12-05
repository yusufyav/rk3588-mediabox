//! Integration cases share one test binary; individual cases stay in modules.

#[path = "provider_state/continue_watching.rs"]
mod continue_watching;
#[path = "provider_state/library_state.rs"]
mod library_state;
#[path = "provider_state/watched.rs"]
mod watched;
