//! Media sessions and the processes they own (`media/proxy/`): the ffmpeg
//! command, the relay that hands a remote source to a local player, and the
//! session manager. The source policy is `crate::security`.

pub mod ffmpeg;
pub mod gateway;
pub mod relay;
pub mod session;

pub use ffmpeg::{FFmpegConfig, assert_video_copy, build_argv};
pub use relay::Relay;
pub use session::{MediaSession, SessionManager, SessionManagerConfig, SessionMode, SessionState};
