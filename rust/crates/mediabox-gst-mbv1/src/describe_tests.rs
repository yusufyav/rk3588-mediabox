use super::*;
use gst_allocators::prelude::*;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

fn init() {
    gst::init().unwrap();
}

fn caps(format: &str, colorimetry: &str) -> gst::Caps {
    gst::Caps::builder("video/x-raw")
        .field("format", format)
        .field("width", 1920)
        .field("height", 1080)
        .field("framerate", gst::Fraction::new(60, 1))
        .field("colorimetry", colorimetry)
        .build()
}

#[test]
fn the_four_sdr_colour_cases_are_the_plane_properties() {
    init();
    // GStreamer's colorimetry strings: matrix by name, range by "tv"/"pc".
    for (colorimetry, encoding, full) in [
        ("1:4:0:0", 0, true),   // BT.601 full
        ("2:4:0:0", 0, false),  // BT.601 limited
        ("1:3:5:1", 1, true),   // BT.709 full
        ("bt709", 1, false),    // BT.709 limited
    ] {
        let described = describe(&caps("NV12", colorimetry)).unwrap();
        assert_eq!(
            (described.colour.encoding, described.colour.full_range, described.colour.eotf),
            (encoding, full, 0),
            "{colorimetry}"
        );
    }
}

#[test]
fn hdr_curves_and_bt2020_are_read() {
    init();
    let pq = describe(&caps("NV12_10LE40", "bt2100-pq")).unwrap();
    assert_eq!((pq.fourcc, pq.colour.encoding, pq.colour.eotf), (DRM_NV15, 2, 2));
    assert_eq!(pq.hdr.eotf, 2);
    let hlg = describe(&caps("NV12_10LE40", "bt2100-hlg")).unwrap();
    assert_eq!((hlg.colour.encoding, hlg.colour.eotf), (2, 3));
}

#[test]
fn mastering_display_and_light_level_reach_the_hdr_message() {
    init();
    let mut caps = caps("NV12_10LE40", "bt2100-pq");
    {
        let caps = caps.make_mut();
        // H.265 SEI order is G, B, R; GStreamer's is R, G, B. 1000 cd/m2 peak,
        // 0.005 floor, in GStreamer's 0.0001 steps.
        caps.set("mastering-display-info", "35400:14600:8500:39850:6550:2300:15635:16450:10000000:50");
        caps.set("content-light-level", "1000:400");
    }
    let described = describe(&caps).unwrap();
    assert_eq!(described.hdr.primaries, [35400, 14600, 8500, 39850, 6550, 2300, 15635, 16450]);
    assert_eq!((described.hdr.max_luminance, described.hdr.min_luminance), (1000, 50));
    assert_eq!((described.hdr.max_cll, described.hdr.max_fall), (1000, 400));
}

#[test]
fn formats_the_plane_does_not_take_are_refused_by_name() {
    init();
    assert!(matches!(describe(&caps("I420", "bt709")), Err(Refused::Format(_))));
    assert!(matches!(describe(&caps("BGRA", "sRGB")), Err(Refused::Format(_))));
    assert_eq!(describe(&caps("NV16", "bt709")).unwrap().fourcc, DRM_NV16);
}

#[test]
fn the_pixel_aspect_stretches_the_larger_side() {
    init();
    let anamorphic = gst::Caps::builder("video/x-raw")
        .field("format", "NV12")
        .field("width", 720)
        .field("height", 576)
        .field("pixel-aspect-ratio", gst::Fraction::new(64, 45))
        .build();
    assert_eq!(describe(&anamorphic).unwrap().display, (1024, 576));
    assert_eq!(describe(&caps("NV12", "bt709")).unwrap().display, (1920, 1080));
}

#[test]
fn a_dma_drm_caps_carries_its_modifier() {
    init();
    let caps = gst::Caps::builder("video/x-raw")
        .features([gst_allocators::CAPS_FEATURE_MEMORY_DMABUF])
        .field("format", "DMA_DRM")
        .field("drm-format", "NV12:0x0800000000000001")
        .field("width", 1920)
        .field("height", 1080)
        .build();
    let described = describe(&caps).unwrap();
    assert_eq!((described.fourcc, described.modifier), (DRM_NV12, 0x0800_0000_0000_0001));
}

pub(crate) fn memfd(size: usize) -> OwnedFd {
    // SAFETY: a NUL-terminated name; checked and owned.
    let fd = unsafe { libc::memfd_create(c"frame".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0);
    // SAFETY: just created.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: a valid descriptor.
    assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), size as i64) }, 0);
    fd
}

#[test]
fn planes_are_found_by_the_video_meta_in_their_dma_bufs() {
    init();
    let described = describe(&caps("NV12", "bt709")).unwrap();
    let allocator = gst_allocators::DmaBufAllocator::new();
    // MPP's layout: luma rows 1920 apart, chroma after 1088 rows.
    let (stride, rows) = (1920usize, 1088usize);
    let size = stride * rows * 3 / 2;
    let fd = memfd(size);
    let raw = fd.as_raw_fd();
    // SAFETY: the allocator takes ownership of the descriptor.
    let memory = unsafe { allocator.alloc_dmabuf(fd, size) }.unwrap();
    let mut buffer = gst::Buffer::new();
    {
        let buffer = buffer.get_mut().unwrap();
        buffer.append_memory(memory);
        gst_video::VideoMeta::add_full(
            buffer,
            gst_video::VideoFrameFlags::empty(),
            gst_video::VideoFormat::Nv12,
            1920,
            1080,
            &[0, stride * rows],
            &[stride as i32, stride as i32],
        )
        .unwrap();
    }
    let planes = planes(&described, &buffer).unwrap();
    assert_eq!(planes.count, 2);
    assert_eq!(&planes.fds[..2], &[raw, raw]);
    assert_eq!(&planes.offsets[..2], &[0, (stride * rows) as u32]);
    assert_eq!(&planes.pitches[..2], &[1920, 1920]);
}

#[test]
fn a_frame_in_system_memory_is_not_scanout() {
    init();
    let described = describe(&caps("NV12", "bt709")).unwrap();
    let buffer = gst::Buffer::with_size(1920 * 1080 * 3 / 2).unwrap();
    assert_eq!(planes(&described, &buffer), Err(NotScanout::NotDmabuf));
}

#[test]
fn a_meta_pointing_past_the_buffer_is_refused() {
    init();
    let described = describe(&caps("NV12", "bt709")).unwrap();
    let allocator = gst_allocators::DmaBufAllocator::new();
    let fd = memfd(4096);
    // SAFETY: the allocator takes ownership of the descriptor.
    let memory = unsafe { allocator.alloc_dmabuf(fd, 4096) }.unwrap();
    let mut buffer = gst::Buffer::new();
    {
        let buffer = buffer.get_mut().unwrap();
        buffer.append_memory(memory);
        gst_video::VideoMeta::add_full(
            buffer,
            gst_video::VideoFrameFlags::empty(),
            gst_video::VideoFormat::Nv12,
            1920,
            1080,
            &[0, 1920 * 1088],
            &[1920, 1920],
        )
        .unwrap();
    }
    assert!(matches!(planes(&described, &buffer), Err(NotScanout::Layout(_))));
}

#[test]
fn mppvideodec_s_dma_buf_caps_read_as_linear_nv12() {
    init();
    let caps = gst::Caps::builder("video/x-raw")
        .features([gst_allocators::CAPS_FEATURE_MEMORY_DMABUF])
        .field("format", "NV12")
        .field("width", 1920)
        .field("height", 1080)
        .field("colorimetry", "bt709")
        .build();
    let described = describe(&caps).unwrap();
    assert_eq!((described.fourcc, described.modifier, described.colour.encoding), (DRM_NV12, 0, 1));
}
