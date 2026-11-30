//! MBV1: a player hands decoded frames to the interface's video plane.
//!
//! The interface (mediabox-tv) holds DRM master and listens on
//! `/run/mediabox-ui/video.sock`; a player connects, sends each frame's
//! dma-buf descriptors with SCM_RIGHTS and keeps the frame's buffer until the
//! interface says the panel is finished with it. Three programs speak it
//! today, and this crate is the wire as they speak it, not a new one:
//!
//! * `packaging/mpv/vo_mediabox.c` (Filmler, Diziler): `FRAME`, `HDR`,
//!   `SUBTITLE`, `STOP`; reads `RELEASE`.
//! * `rust/crates/mediabox-live/src/plane.rs` (live television):
//!   `FRAME_TIMED`, `HDR` (curve only), `NO_PICTURE`, `STOP`; reads
//!   `RELEASE`. Encodes through [`wire`] and sends through [`transport`].
//! * `rust/crates/mediabox-tv/src/video.rs`: the reader of all of them.
//!
//! [`wire`] is the bytes, [`transport`] is the socket (SCM_RIGHTS, partial
//! writes, `EINTR`/`EAGAIN`), [`session`] is a player's side of one
//! connection: frame ids, the buffers held until their release, the stream
//! generation, `STOP` and the end of the connection.
//!
//! What the wire does NOT carry, measured against the three: no stream
//! generation and no PTS. A frame is known by its 64-bit id, unique on its
//! connection; a session is the connection (the interface serves one player
//! at a time and reads the next only when that one has gone). Generations are
//! the player's own business: [`session::Session`] keeps one and refuses a
//! frame of a generation a `STOP` has ended.

pub mod session;
pub mod transport;
pub mod wire;

pub use session::{Generation, ScanoutProof, Session, SessionConfig, SessionStats, Submit};
pub use wire::{Colour, FrameDescriptor, HdrStatic, Kind, Message, WireError};

/// Where the interface listens unless told otherwise.
pub const SOCKET: &str = "/run/mediabox-ui/video.sock";
