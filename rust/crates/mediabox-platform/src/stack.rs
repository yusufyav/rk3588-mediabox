//! What the display driver of this machine decides for the rest of the
//! product, in one table.
//!
//! The product runs on two display stacks: Rockchip's vendor driver (VOP2,
//! Mali, MPP) and Intel's i915 (Mesa, VA-API). What differs between them --
//! which GL driver is the hardware's, which plane the interface is on, how a
//! film is decoded -- is decided once, here, from the DRM driver bound to the
//! device that owns the connectors, and asked for by name everywhere else. No
//! board or model name is read, and nothing is chosen when the product is
//! built.
//!
//! A driver this table does not know is [`ROCKCHIP`]: every check it makes
//! then stands as it always did, and the interface refuses to start on
//! hardware it was not written for instead of guessing.

use crate::roots::Roots;
use crate::source::{I915, RK3588_VENDOR_61, SourceProfile};

/// The GL stack that is this hardware's own. Anything else behind the render
/// node -- a software rasteriser above all -- is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlDriver {
    /// The hardware's name, for messages.
    pub name: &'static str,
    /// `gbm_device_get_backend_name`.
    pub gbm_backend: &'static str,
    /// `EGL_VENDOR`, whole.
    pub egl_vendor: &'static str,
    /// Part of `GL_RENDERER`.
    pub renderer: &'static str,
    /// The renderer as the diagnostics screen names it.
    pub label: &'static str,
}

/// How the interface and the film share the CRTC's planes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Planes {
    /// `zpos` can be written: the interface keeps the CRTC's primary and is
    /// raised over whichever other plane takes the film.
    InterfaceRaised,
    /// `zpos` is fixed and the primary is the lowest: the film goes on the
    /// primary, the interface on the first overlay above it (i915,
    /// `skl_universal_plane_create`: `drm_plane_create_zpos_immutable_property`).
    FilmOnPrimary,
}

/// The layout of the interface's own buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Linear,
    /// The DRM format modifiers offered to GBM, which takes the best one the
    /// GPU has.
    Tiled(&'static [u64]),
}

/// How the players decode, where that is not what `packaging/mediabox-player`
/// says by itself (Rockchip MPP).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decoders {
    /// mpv's `--hwdec`.
    pub hwdec: &'static str,
    /// mpv's `--hwdec-codecs`.
    pub hwdec_codecs: &'static str,
    /// mediabox-live's `MEDIABOX_LIVE_VIDEO_DECODER`.
    pub live: &'static str,
    /// The GStreamer plugin that decoder is in.
    pub live_plugin: &'static str,
}

/// Where what is on the wire is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire {
    /// The vendor driver's debugfs `summary`: the mode and the bus format.
    Summary,
    /// The connector's CRTC, read as `drm_query` reads (`GETCRTC`): the mode.
    /// The driver publishes no output format that can be relied on.
    Crtc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stack {
    /// The DRM driver, as sysfs names it.
    pub kms_driver: &'static str,
    pub source: &'static SourceProfile,
    /// The device tree describes the board: which transmitter is behind a
    /// connector, and which sound card belongs to it.
    pub device_tree: bool,
    pub gl: GlDriver,
    pub planes: Planes,
    pub surface: Surface,
    /// The connector is probed by the interface, as DRM master, before its
    /// modes are read. The kernel console probes with its framebuffer's size
    /// as the limit, and the list it leaves has nothing larger in it.
    pub probe_connector: bool,
    /// The output is lit at boot as the product wants it, so the interface
    /// goes on over it (mediabox-boot-logo). Otherwise what is lit is the
    /// kernel console's own choice and is no reason to keep a mode.
    pub lit_by_product: bool,
    /// The pixel clock can be set to the kHz, to take the board crystal's
    /// error out of it.
    pub trims_pixel_clock: bool,
    /// The memory controller changes rate when a 4K video plane goes on, so
    /// the film's plane is put up veiled before the film.
    pub veil: bool,
    /// The kernel holds a nonblocking commit until its buffers are drawn, for
    /// as many refreshes as that takes, and the plane already reads as the new
    /// one: whether a late page flip is a lost one is then asked of the
    /// commit's own fence.
    pub flip_waits_for_drawing: bool,
    pub wire: Wire,
    /// Whether this process became DRM master by opening the node is asked of
    /// the kernel (`drm_query`), and debugfs `clients` may be unreadable or of
    /// a form that is not known, as it was with Linux 7.3.
    pub master_by_ioctl: bool,
    /// The planes have no transfer curve (`EOTF`): what is blended goes on the
    /// wire as it is. While an HDR film is shown the interface is therefore
    /// drawn in the film's own curve, and the film's frame, the interface's and
    /// the connector's colour change in one commit.
    pub interface_in_film_curve: bool,
    /// Destroying an EGL window surface destroys the buffers of the GBM
    /// surface under it, one locked and on the panel included, and its
    /// framebuffer goes with it: the kernel then turns the plane off (Mesa,
    /// `dri2_drm_destroy_surface`). Elsewhere a locked buffer outlives it.
    pub egl_owns_buffers: bool,
    /// `None`: Rockchip MPP, as `packaging/mediabox-player` starts it.
    pub decoders: Option<Decoders>,
    /// The media worker's capability profile, by name; `None` is its default.
    pub capability_profile: Option<&'static str>,
}

/// RK3588 under Rockchip's vendor kernel.
pub const ROCKCHIP: Stack = Stack {
    kms_driver: "rockchip-drm",
    source: &RK3588_VENDOR_61,
    device_tree: true,
    gl: GlDriver {
        name: "Mali",
        gbm_backend: "armsoc",
        egl_vendor: "ARM",
        renderer: "Mali",
        label: "Mali-G610 · GBM armsoc · GLES",
    },
    planes: Planes::InterfaceRaised,
    surface: Surface::Linear,
    probe_connector: false,
    lit_by_product: true,
    trims_pixel_clock: true,
    veil: true,
    flip_waits_for_drawing: false,
    wire: Wire::Summary,
    master_by_ioctl: false,
    interface_in_film_curve: false,
    egl_owns_buffers: false,
    decoders: None,
    capability_profile: None,
};

/// `I915_FORMAT_MOD_Y_TILED` and `I915_FORMAT_MOD_X_TILED`
/// (include/uapi/drm/drm_fourcc.h).
const Y_TILED: u64 = 0x0100_0000_0000_0002;
const X_TILED: u64 = 0x0100_0000_0000_0001;

/// Intel graphics under i915. The interface's buffers are Y-tiled: with the
/// same drawing over a 4K59.94 P010 film -- three full-screen layers and a PQ
/// pass -- an N150 missed 1 flip of 4194 with them and 2094 with linear ones
/// (2026-12-26). It is not a promise for any drawing: a frame the GPU needs
/// more than a refresh for is late in either, and blending straight into this
/// surface, which is not compressed, is what costs (docs/display-pipeline.md,
/// 18).
///
/// The codecs are the ones that machine decoded onto the plane; one that was
/// not measured is not named and is decoded in software.
pub const INTEL: Stack = Stack {
    kms_driver: "i915",
    source: &I915,
    device_tree: false,
    gl: GlDriver {
        name: "Intel",
        gbm_backend: "drm",
        egl_vendor: "Mesa Project",
        renderer: "Intel",
        label: "Intel · GBM drm (Mesa) · GLES",
    },
    planes: Planes::FilmOnPrimary,
    surface: Surface::Tiled(&[Y_TILED, X_TILED]),
    probe_connector: true,
    lit_by_product: false,
    trims_pixel_clock: false,
    veil: false,
    flip_waits_for_drawing: true,
    wire: Wire::Crtc,
    master_by_ioctl: true,
    interface_in_film_curve: true,
    egl_owns_buffers: true,
    decoders: Some(Decoders {
        hwdec: "vaapi",
        hwdec_codecs: "h264,hevc,vp9,av1,mpeg2video",
        live: "va",
        live_plugin: "libgstva.so",
    }),
    capability_profile: Some("intel_n150"),
};

impl Stack {
    /// The stack of a DRM driver, by its name in sysfs.
    pub fn of(kms_driver: Option<&str>) -> &'static Stack {
        match kms_driver {
            Some(driver) if driver == INTEL.kms_driver => &INTEL,
            _ => &ROCKCHIP,
        }
    }

    /// The stack of the device discovery would set modes on, for a caller
    /// that wants nothing else of the platform.
    pub fn discover(roots: &Roots) -> &'static Stack {
        let kms = crate::drm::find_kms(roots, crate::Overrides::from_env().kms.as_deref());
        Self::of(kms.as_ref().and_then(|(node, _)| node.driver.as_deref()))
    }
}
