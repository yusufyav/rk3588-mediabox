//! What a frame's caps and buffer say, in the terms of an MBV1 frame.
//!
//! The same reading mediabox-live does for live television (engine.rs
//! `describe`, `picture`), for any stream rather than a broadcast: no SD
//! blanking crop and no 4:3 widening.

use std::os::fd::RawFd;

use mediabox_mbv1::wire::{Colour, HdrStatic, MAX_PLANES};

const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*code)
}

pub const DRM_NV12: u32 = fourcc(b"NV12");
pub const DRM_NV15: u32 = fourcc(b"NV15");
pub const DRM_NV16: u32 = fourcc(b"NV16");

/// The formats the plane takes, as GStreamer names them.
pub const FORMATS: [gst_video::VideoFormat; 3] =
    [gst_video::VideoFormat::Nv12, gst_video::VideoFormat::Nv1210le40, gst_video::VideoFormat::Nv16];

/// A stream's caps, read once.
#[derive(Clone, Debug, PartialEq)]
pub struct Described {
    pub fourcc: u32,
    pub modifier: u64,
    pub width: u32,
    pub height: u32,
    /// The size shown before fitting: the pixel aspect applied (the larger
    /// side stretched, as mpv's mp_image_params_get_dsize).
    pub display: (u32, u32),
    pub colour: Colour,
    pub hdr: HdrStatic,
    /// The layout when a buffer carries no GstVideoMeta.
    pub offsets: [usize; MAX_PLANES],
    pub strides: [i32; MAX_PLANES],
    pub planes: usize,
    pub fps: Option<(i32, i32)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// Not raw video caps this element can read.
    Caps(String),
    /// A format the plane does not scan out.
    Format(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Caps(why) => write!(f, "caps: {why}"),
            Self::Format(format) => write!(f, "the video plane does not take {format}"),
        }
    }
}

fn drm_fourcc(format: gst_video::VideoFormat) -> Option<u32> {
    match format {
        gst_video::VideoFormat::Nv12 => Some(DRM_NV12),
        gst_video::VideoFormat::Nv1210le40 => Some(DRM_NV15),
        gst_video::VideoFormat::Nv16 => Some(DRM_NV16),
        _ => None,
    }
}

/// The plane's colour properties for `colorimetry`: COLOR_ENCODING by the
/// matrix, COLOR_RANGE by the range, the vendor EOTF by the transfer.
pub fn colour(colorimetry: &gst_video::VideoColorimetry) -> Colour {
    use gst_video::{VideoColorMatrix as M, VideoColorRange as R, VideoTransferFunction as T};
    Colour {
        encoding: match colorimetry.matrix() {
            M::Bt709 => Colour::ENCODING_BT709,
            M::Bt2020 => Colour::ENCODING_BT2020,
            // BT.601 (and SMPTE 240M, FCC, unknown): the plane's default.
            _ => Colour::ENCODING_BT601,
        },
        full_range: colorimetry.range() == R::Range0_255,
        eotf: match colorimetry.transfer() {
            T::Smpte2084 => Colour::EOTF_PQ,
            T::AribStdB67 => Colour::EOTF_HLG,
            _ => Colour::EOTF_SDR,
        },
    }
}

/// CTA-861.3 static metadata from the caps' mastering display and content
/// light level, if the stream carries them. GStreamer keeps luminance in
/// 0.0001 cd/m2; the connector takes the peak in whole cd/m2.
pub fn hdr(caps: &gst::CapsRef, eotf: u8) -> HdrStatic {
    let mut hdr = HdrStatic { eotf, ..HdrStatic::default() };
    if let Ok(mastering) = gst_video::VideoMasteringDisplayInfo::from_caps(caps) {
        let primaries = mastering.display_primaries();
        let white = mastering.white_point();
        hdr.primaries = [
            primaries[0].x,
            primaries[0].y,
            primaries[1].x,
            primaries[1].y,
            primaries[2].x,
            primaries[2].y,
            white.x,
            white.y,
        ];
        hdr.max_luminance = (mastering.max_display_mastering_luminance() / 10_000).min(u32::from(u16::MAX)) as u16;
        hdr.min_luminance = mastering.min_display_mastering_luminance().min(u32::from(u16::MAX)) as u16;
    }
    if let Ok(light) = gst_video::VideoContentLightLevel::from_caps(caps) {
        hdr.max_cll = light.max_content_light_level();
        hdr.max_fall = light.max_frame_average_light_level();
    }
    hdr
}

pub fn describe(caps: &gst::CapsRef) -> Result<Described, Refused> {
    let dma_drm = caps.features(0).is_some_and(|features| features.contains(gst_allocators::CAPS_FEATURE_MEMORY_DMABUF));
    let (info, fourcc, modifier) = if dma_drm && gst_video::is_dma_drm_caps(caps) {
        let drm = gst_video::VideoInfoDmaDrm::from_caps(caps).map_err(|e| Refused::Caps(e.to_string()))?;
        let fourcc = drm.fourcc();
        if ![DRM_NV12, DRM_NV15, DRM_NV16].contains(&fourcc) {
            return Err(Refused::Format(format!("DRM fourcc {fourcc:#010x}")));
        }
        let info = drm.to_video_info().map_err(|e| Refused::Caps(e.to_string()))?;
        (info, fourcc, drm.modifier())
    } else {
        let info = gst_video::VideoInfo::from_caps(caps).map_err(|e| Refused::Caps(e.to_string()))?;
        let fourcc = drm_fourcc(info.format()).ok_or_else(|| Refused::Format(format!("{:?}", info.format())))?;
        // What MPP hands back on this board: LINEAR.
        (info, fourcc, 0)
    };
    let (width, height) = (info.width(), info.height());
    let par = info.par();
    let (pn, pd) = (par.numer().max(1) as u64, par.denom().max(1) as u64);
    let display = if pn > pd {
        ((u64::from(width) * pn / pd) as u32, height)
    } else {
        (width, (u64::from(height) * pd / pn) as u32)
    };
    let colour = colour(&info.colorimetry());
    let planes = (info.n_planes() as usize).min(MAX_PLANES);
    let mut offsets = [0; MAX_PLANES];
    let mut strides = [0; MAX_PLANES];
    offsets[..planes].copy_from_slice(&info.offset()[..planes]);
    strides[..planes].copy_from_slice(&info.stride()[..planes]);
    let fps = info.fps();
    Ok(Described {
        fourcc,
        modifier,
        width,
        height,
        display,
        colour,
        hdr: hdr(caps, colour.eotf),
        offsets,
        strides,
        planes,
        fps: (fps.numer() > 0 && fps.denom() > 0).then(|| (fps.numer(), fps.denom())),
    })
}

/// One frame's planes, each as a dma-buf, an offset into it and a pitch.
#[derive(Debug, PartialEq, Eq)]
pub struct Planes {
    pub count: usize,
    pub fds: [RawFd; MAX_PLANES],
    pub offsets: [u32; MAX_PLANES],
    pub pitches: [u32; MAX_PLANES],
}

#[derive(Debug, PartialEq, Eq)]
pub enum NotScanout {
    /// A plane is not in dma-buf memory (a software decoder's frame).
    NotDmabuf,
    /// The buffer's layout does not cover a plane.
    Layout(String),
}

/// A LINEAR plane's shape: how many rows it has and the fewest bytes a row
/// of it holds, for the formats the plane takes.
///
/// NV12 and NV15 are 4:2:0 (the chroma plane half as tall), NV16 4:2:2 (as
/// tall); the chroma plane interleaves Cb and Cr, so its row is as many
/// bytes as the luma's. NV15 packs four 10-bit samples in five bytes.
pub fn plane_shapes(fourcc: u32, width: u32, height: u32) -> Option<[(u64, u64); 2]> {
    let (w, h) = (u64::from(width), u64::from(height));
    let half = h.div_ceil(2);
    let even = w.div_ceil(2) * 2;
    Some(match fourcc {
        DRM_NV12 => [(h, w), (half, even)],
        DRM_NV16 => [(h, w), (h, even)],
        DRM_NV15 => {
            let row = (w * 10).div_ceil(8);
            let chroma = (even * 10).div_ceil(8);
            [(h, row), (half, chroma)]
        }
        _ => return None,
    })
}

/// How many bytes the dma-buf behind `fd` has (DMA_BUF's llseek reports
/// its size at SEEK_END; the position is not used by anyone).
fn dmabuf_size(fd: std::os::fd::RawFd) -> Option<u64> {
    // SAFETY: lseek on a descriptor the buffer holds open for this call; a
    // failure is a -1 and nothing else.
    let end = unsafe { libc::lseek(fd, 0, libc::SEEK_END) };
    u64::try_from(end).ok()
}

/// Where each plane of `buffer` lies: by its GstVideoMeta, or the caps'
/// layout when it has none. Nothing is copied, nothing mapped.
///
/// Every plane is checked whole, not only where it starts: as many planes
/// as the format has, a pitch no shorter than a row, and the plane's last
/// byte -- offset + pitch * (rows - 1) + row -- inside one memory of the
/// buffer and inside the dma-buf itself. A frame that fails is not sent: the
/// display controller would read past its buffer (another frame, or memory
/// that is not a frame at all). A tiled (non-LINEAR) layout's size is the
/// modifier's own business and only its start is checked.
pub fn planes(described: &Described, buffer: &gst::BufferRef) -> Result<Planes, NotScanout> {
    let (count, offsets, strides): (usize, Vec<usize>, Vec<i32>) = match buffer.meta::<gst_video::VideoMeta>() {
        Some(meta) => (meta.n_planes() as usize, meta.offset().to_vec(), meta.stride().to_vec()),
        None => (described.planes, described.offsets[..described.planes].to_vec(), described.strides[..described.planes].to_vec()),
    };
    let shapes = plane_shapes(described.fourcc, described.width, described.height);
    if count == 0 || count > MAX_PLANES || shapes.is_some_and(|shapes| count != shapes.len()) {
        return Err(NotScanout::Layout(format!("{count} planes")));
    }
    let linear = described.modifier == 0;
    let mut planes = Planes { count, fds: [-1; MAX_PLANES], offsets: [0; MAX_PLANES], pitches: [0; MAX_PLANES] };
    for plane in 0..count {
        let offset = offsets[plane];
        let pitch = strides[plane];
        if pitch <= 0 {
            return Err(NotScanout::Layout(format!("plane {plane} stride {pitch}")));
        }
        let pitch = pitch as u64;
        let extent = match shapes {
            Some(shapes) if linear => {
                let (rows, row) = shapes[plane];
                if pitch < row {
                    return Err(NotScanout::Layout(format!("plane {plane} pitch {pitch} shorter than its row of {row}")));
                }
                pitch * (rows - 1) + row
            }
            _ => 1,
        };
        let end = offset as u64 + extent;
        let Some((range, skip)) = buffer.find_memory(offset..end as usize) else {
            return Err(NotScanout::Layout(format!("plane {plane} at {offset}+{extent} is past the buffer")));
        };
        if range.len() != 1 {
            return Err(NotScanout::Layout(format!("plane {plane} spans {} memories", range.len())));
        }
        let memory = buffer.peek_memory(range.start);
        let Some(dmabuf) = memory.downcast_memory_ref::<gst_allocators::DmaBufMemory>() else {
            return Err(NotScanout::NotDmabuf);
        };
        if skip as u64 + extent > memory.size() as u64 {
            return Err(NotScanout::Layout(format!("plane {plane} ends past its memory")));
        }
        // The plane's offset inside its memory, plus where that memory
        // starts inside its dma-buf.
        let in_dmabuf = (skip + memory.offset()) as u64;
        if let Some(size) = dmabuf_size(dmabuf.fd())
            && in_dmabuf + extent > size
        {
            return Err(NotScanout::Layout(format!("plane {plane} ends at {} of a {size}-byte dma-buf", in_dmabuf + extent)));
        }
        let Ok(offset_u32) = u32::try_from(in_dmabuf) else {
            return Err(NotScanout::Layout(format!("plane {plane} offset {in_dmabuf}")));
        };
        planes.fds[plane] = dmabuf.fd();
        planes.offsets[plane] = offset_u32;
        planes.pitches[plane] = pitch as u32;
    }
    Ok(planes)
}

#[cfg(test)]
#[path = "describe_tests.rs"]
mod tests;
