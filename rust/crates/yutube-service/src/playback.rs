//! How a YouTube video can be played here, decided apart from both the
//! service that found it and the media backend that would show it.
//!
//! YouTube permits one way to play its videos in a third-party application:
//! its own embedded player (IFrame Player API), unmodified, at least 200x200,
//! nothing drawn over it. Fetching the streams for our own pipeline (DASH,
//! SABR/UMP from googlevideo) is forbidden without YouTube's written approval
//! (Developer Policies III.D.7, III.E.1) and is gated by attestation (PO
//! tokens) that this project does not bypass. So the native route exists as
//! a route -- the hardware chain behind it is proven with local media -- and
//! answers `Unavailable::NativePlayback` until such approval exists.

use crate::error::{Error, Unavailable};
use crate::model::{VideoDetail, valid_video_id};

/// The embedded player's smallest allowed viewport, in CSS pixels
/// (Required Minimum Functionality).
pub const EMBED_MIN: (u32, u32) = (200, 200);

#[derive(Debug, Clone, PartialEq)]
pub enum Route {
    /// YouTube's own embedded player, in a web engine, at
    /// https://www.youtube.com/embed/<id>.
    Embedded { video_id: String, start_s: u64 },
}

/// What the owner holds from YouTube. Nothing but `None` exists today; a
/// written approval would be recorded here, not inferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Permission {
    #[default]
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    /// MPP → DMA-BUF → MBV1 → mediabox-tv → VOP2.
    Native,
    Embedded,
}

/// The route for a video, or why there is none.
pub fn resolve(
    detail: &VideoDetail,
    start_s: u64,
    want: Want,
    permission: Permission,
) -> Result<Route, Error> {
    if !valid_video_id(&detail.video.id) {
        return Err(Error::NotFound);
    }
    match (want, permission) {
        (Want::Native, Permission::None) => Err(Error::Unavailable(Unavailable::NativePlayback)),
        (Want::Embedded, _) if !detail.embeddable => {
            Err(Error::Forbidden("embeddingDisabled".into()))
        }
        (Want::Embedded, _) => Ok(Route::Embedded {
            video_id: detail.video.id.clone(),
            start_s,
        }),
    }
}

/// The embedded player may not be shown smaller than YouTube allows: the
/// mini player's lower bound, in logical (CSS) pixels.
pub fn embed_size_ok(width: u32, height: u32) -> bool {
    width >= EMBED_MIN.0 && height >= EMBED_MIN.1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Live, Video};

    fn detail(embeddable: bool) -> VideoDetail {
        VideoDetail {
            video: Video {
                id: "dQw4w9WgXcQ".into(),
                title: String::new(),
                channel_id: String::new(),
                channel_title: String::new(),
                published: String::new(),
                thumbnail: None,
                live: Live::None,
                duration_s: None,
                views: None,
            },
            description: String::new(),
            likes: None,
            comments: None,
            embeddable,
            aspect: None,
        }
    }

    #[test]
    fn native_playback_is_blocked_without_permission_and_says_why() {
        let e = resolve(&detail(true), 0, Want::Native, Permission::None).unwrap_err();
        assert_eq!(e, Error::Unavailable(Unavailable::NativePlayback));
        assert!(e.to_string().contains("yazılı izni"));
    }

    #[test]
    fn the_embedded_player_follows_the_videos_own_setting() {
        assert_eq!(
            resolve(&detail(true), 42, Want::Embedded, Permission::None),
            Ok(Route::Embedded {
                video_id: "dQw4w9WgXcQ".into(),
                start_s: 42
            })
        );
        assert!(resolve(&detail(false), 0, Want::Embedded, Permission::None).is_err());
        assert!(embed_size_ok(200, 200) && !embed_size_ok(199, 300));
    }
}
