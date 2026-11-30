//! mediaboxmbv1sink: a decoder's dma-buf frames on the MediaBox interface's
//! video plane, over MBV1 (rust/crates/mediabox-mbv1).
//!
//! What it does that the C sink it stands beside (gstyutubeplane.c) does not:
//! it talks to the interface that holds the display (mediabox-tv), as Filmler
//! and live television do, so the plane's colour properties are the
//! picture's own and each frame is put up at the vblank of its due time.
//!
//! Experimental and opt-in: no product pipeline names it.

use gst::glib;

pub mod clock;
pub mod describe;
mod sink;

pub use sink::MbvSink;

/// Register the element (the plugin's init, and a test's or an
/// application's own registration without a plugin file).
pub fn register(plugin: Option<&gst::Plugin>) -> Result<(), glib::BoolError> {
    gst::Element::register(plugin, "mediaboxmbv1sink", gst::Rank::NONE, MbvSink::static_type())
}

fn plugin_init(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    register(Some(plugin))
}

gst::plugin_define!(
    mediaboxmbv1,
    "MediaBox video plane over MBV1",
    plugin_init,
    env!("CARGO_PKG_VERSION"),
    "MIT/X11",
    "mediabox-gst-mbv1",
    "mediabox-gst-mbv1",
    "https://github.com/yusufyav/rk3588-mediabox"
);

use gst::prelude::StaticType;
