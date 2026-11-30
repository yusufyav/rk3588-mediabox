//! The bytes of MBV1, as vo_mediabox.c, mediabox-live and mediabox-tv put
//! and read them.
//!
//! Both ends are on the same machine, so the wire is native order; every
//! machine MediaBox runs on (aarch64, x86_64) is little-endian, and the
//! magic reads "MBV1" only there. Encoding is explicit little-endian, so a
//! big-endian build would still write what the interface reads.
//!
//! Every player message is 88 bytes except `FRAME_TIMED`, 96: the 88 of a
//! frame and its due time. Replies are 16 bytes. The socket is a stream, so
//! the reader knows a message's length by its kind (mediabox-tv reads 88 and
//! then the 8 more of a `FRAME_TIMED`).
//!
//! ```text
//! frame (FRAME 0, FRAME_TIMED 5)
//!  0 magic 'MBV1'  16 fourcc   32 pitches[4]  64 modifier      80 display width
//!  4 kind          20 width    48 offsets[4]  72 descriptors   84 display height
//!  8 id            24 height                  76 colour flags  88 due ns (TIMED only)
//!                  28 planes
//!
//! HDR 3:      8 eotf  12 primaries[8] (u16, CTA-861 0.00002 steps: R G B white, x y)
//!             28 max luminance  30 min luminance (0.0001 cd/m2)  32 MaxCLL  34 MaxFALL
//! SUBTITLE 4: 8 canvas w  12 canvas h  16 x  20 y  24 width  28 height  32 stride
//!             72 descriptors (one memfd of premultiplied BGRA, or none: cleared)
//! STOP 1, NO_PICTURE 6: magic and kind; the rest zero.
//! RELEASE 2 (interface -> player): 0 magic  4 kind  8 id
//! ```

use std::fmt;

/// "MBV1" read as a little-endian u32.
pub const MAGIC: u32 = 0x3156_424d;
/// Every player message but `FRAME_TIMED`.
pub const MESSAGE: usize = 88;
/// `FRAME_TIMED`: a frame and its due time.
pub const TIMED: usize = MESSAGE + 8;
/// The interface's reply.
pub const REPLY: usize = 16;
/// Descriptors a frame may carry: one per plane, as vo_mediabox sends them.
pub const MAX_PLANES: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Kind {
    /// A frame to show now (vo_mediabox).
    Frame = 0,
    /// The player is finished with the plane; the interface takes the
    /// picture off and gives every frame back.
    Stop = 1,
    /// Interface to player: that frame's buffer is the player's again.
    Release = 2,
    /// What the picture is: the transfer curve and the mastering data.
    Hdr = 3,
    /// A picture subtitle (vo_mediabox).
    Subtitle = 4,
    /// A frame with when it is due on the panel (mediabox-live).
    FrameTimed = 5,
    /// The programme has no picture (a radio service).
    NoPicture = 6,
}

impl Kind {
    pub fn from_u32(kind: u32) -> Option<Self> {
        Some(match kind {
            0 => Self::Frame,
            1 => Self::Stop,
            2 => Self::Release,
            3 => Self::Hdr,
            4 => Self::Subtitle,
            5 => Self::FrameTimed,
            6 => Self::NoPicture,
            _ => return None,
        })
    }

    /// How many bytes a message of this kind is on the wire.
    pub fn wire_len(self) -> usize {
        match self {
            Self::FrameTimed => TIMED,
            Self::Release => REPLY,
            _ => MESSAGE,
        }
    }
}

/// How the display controller is to read the picture: vo_mediabox's
/// `colour_flags`, mediabox-tv's `Colour`.
///
/// `encoding` and `eotf` are the vendor driver's plane property values:
/// COLOR_ENCODING 0 BT.601, 1 BT.709, 2 BT.2020; EOTF 0 SDR (traditional
/// gamma), 2 SMPTE ST 2084 (PQ), 3 BT.2100 HLG.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Colour {
    pub encoding: u8,
    pub full_range: bool,
    pub eotf: u8,
}

impl Colour {
    pub const ENCODING_BT601: u8 = 0;
    pub const ENCODING_BT709: u8 = 1;
    pub const ENCODING_BT2020: u8 = 2;
    pub const EOTF_SDR: u8 = 0;
    pub const EOTF_PQ: u8 = 2;
    pub const EOTF_HLG: u8 = 3;

    /// Encoding in bits 0-3, full range in bit 4, the EOTF in bits 8-11.
    pub fn flags(self) -> u32 {
        u32::from(self.encoding & 0xf) | (u32::from(self.full_range) << 4) | (u32::from(self.eotf & 0xf) << 8)
    }

    /// As mediabox-tv reads them.
    pub fn from_flags(flags: u32) -> Self {
        Self { encoding: (flags & 0xf) as u8, full_range: (flags >> 4) & 1 == 1, eotf: ((flags >> 8) & 0xf) as u8 }
    }
}

/// One decoded picture as the display controller is to be told about it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameDescriptor {
    /// Unique on its connection; the interface gives it back in `RELEASE`.
    pub id: u64,
    /// DRM fourcc (NV12, NV15, NV16, ...).
    pub fourcc: u32,
    pub width: u32,
    pub height: u32,
    /// Planes, and descriptors sent with the message: one per plane, the
    /// same dma-buf repeated when the planes share one.
    pub planes: u32,
    pub pitches: [u32; 4],
    pub offsets: [u32; 4],
    /// DRM format modifier; 0 is LINEAR.
    pub modifier: u64,
    pub colour: Colour,
    /// The size the picture is shown at before it is fitted to the panel
    /// (the pixel aspect applied); 0 x 0 is the decoded size.
    pub display: (u32, u32),
    /// When it is due on the panel, CLOCK_MONOTONIC ns: a `FRAME_TIMED`.
    /// None: a `FRAME`, shown at the next vertical blank.
    pub due_ns: Option<u64>,
}

/// A message as it goes on the wire: `len` bytes of `bytes`.
#[derive(Clone, Copy)]
pub struct Encoded {
    bytes: [u8; TIMED],
    len: usize,
}

impl Encoded {
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl fmt::Debug for Encoded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Encoded({} bytes)", self.len)
    }
}

fn put16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn get16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn get32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

fn get64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

fn header(kind: Kind) -> [u8; TIMED] {
    let mut bytes = [0u8; TIMED];
    put32(&mut bytes, 0, MAGIC);
    put32(&mut bytes, 4, kind as u32);
    bytes
}

impl FrameDescriptor {
    /// The message, `FRAME_TIMED` when it has a due time.
    pub fn encode(&self) -> Encoded {
        let kind = if self.due_ns.is_some() { Kind::FrameTimed } else { Kind::Frame };
        let mut bytes = header(kind);
        put64(&mut bytes, 8, self.id);
        put32(&mut bytes, 16, self.fourcc);
        put32(&mut bytes, 20, self.width);
        put32(&mut bytes, 24, self.height);
        put32(&mut bytes, 28, self.planes);
        for i in 0..4 {
            put32(&mut bytes, 32 + i * 4, self.pitches[i]);
            put32(&mut bytes, 48 + i * 4, self.offsets[i]);
        }
        put64(&mut bytes, 64, self.modifier);
        put32(&mut bytes, 72, self.planes);
        put32(&mut bytes, 76, self.colour.flags());
        put32(&mut bytes, 80, self.display.0);
        put32(&mut bytes, 84, self.display.1);
        if let Some(due) = self.due_ns {
            put64(&mut bytes, MESSAGE, due);
        }
        Encoded { bytes, len: kind.wire_len() }
    }

    /// What a player may send: a picture, 1 to 4 planes.
    pub fn validate(&self) -> Result<(), WireError> {
        if self.planes == 0 || self.planes as usize > MAX_PLANES {
            return Err(WireError::Planes(self.planes));
        }
        if self.width == 0 || self.height == 0 {
            return Err(WireError::Size(self.width, self.height));
        }
        Ok(())
    }
}

/// What a display needs to know of an HDR picture (CTA-861.3 static
/// metadata). mediabox-live sends the curve only, the rest zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HdrStatic {
    pub eotf: u8,
    /// Red, green, blue and white point, x then y, 0.00002 a step.
    pub primaries: [u16; 8],
    /// cd/m2.
    pub max_luminance: u16,
    /// 0.0001 cd/m2.
    pub min_luminance: u16,
    pub max_cll: u16,
    pub max_fall: u16,
}

impl HdrStatic {
    pub fn encode(&self) -> Encoded {
        let mut bytes = header(Kind::Hdr);
        put32(&mut bytes, 8, u32::from(self.eotf));
        for (i, value) in self.primaries.iter().enumerate() {
            put16(&mut bytes, 12 + i * 2, *value);
        }
        put16(&mut bytes, 28, self.max_luminance);
        put16(&mut bytes, 30, self.min_luminance);
        put16(&mut bytes, 32, self.max_cll);
        put16(&mut bytes, 34, self.max_fall);
        Encoded { bytes, len: MESSAGE }
    }
}

/// `STOP` or `NO_PICTURE`: a kind and nothing else.
pub fn control(kind: Kind) -> Encoded {
    debug_assert!(matches!(kind, Kind::Stop | Kind::NoPicture));
    Encoded { bytes: header(kind), len: MESSAGE }
}

/// The interface's `RELEASE` of frame `id`.
pub fn release(id: u64) -> [u8; REPLY] {
    let mut bytes = [0u8; REPLY];
    put32(&mut bytes, 0, MAGIC);
    put32(&mut bytes, 4, Kind::Release as u32);
    put64(&mut bytes, 8, id);
    bytes
}

/// The frame id a reply gives back.
pub fn decode_release(bytes: &[u8]) -> Result<u64, WireError> {
    if bytes.len() != REPLY {
        return Err(WireError::Length { kind: Kind::Release as u32, got: bytes.len(), want: REPLY });
    }
    if get32(bytes, 0) != MAGIC {
        return Err(WireError::Magic(get32(bytes, 0)));
    }
    if get32(bytes, 4) != Kind::Release as u32 {
        return Err(WireError::Kind(get32(bytes, 4)));
    }
    Ok(get64(bytes, 8))
}

/// A picture subtitle's header: where it falls on the film's own canvas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubtitleHeader {
    pub canvas: (u32, u32),
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
}

/// One player message, read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Message {
    Frame(FrameDescriptor),
    Stop,
    Hdr(HdrStatic),
    Subtitle(SubtitleHeader),
    NoPicture,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireError {
    /// Fewer or more bytes than the kind is.
    Length { kind: u32, got: usize, want: usize },
    Magic(u32),
    Kind(u32),
    /// A frame of no planes or more than four.
    Planes(u32),
    /// The descriptors the message says it carries, and those that came.
    Descriptors { said: u32, planes: u32, received: usize },
    Size(u32, u32),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Length { kind, got, want } => write!(f, "kind {kind}: {got} bytes, {want} expected"),
            Self::Magic(magic) => write!(f, "magic {magic:#x} is not MBV1"),
            Self::Kind(kind) => write!(f, "unknown kind {kind}"),
            Self::Planes(planes) => write!(f, "{planes} planes"),
            Self::Descriptors { said, planes, received } => {
                write!(f, "{said} descriptors said, {planes} planes, {received} received")
            }
            Self::Size(w, h) => write!(f, "picture {w}x{h}"),
        }
    }
}

impl std::error::Error for WireError {}

/// Read one player message, `fds` descriptors having come with it.
///
/// Stricter than mediabox-tv's reader, which takes a frame whatever its
/// descriptor count: a frame here must carry exactly one descriptor per
/// plane, 1 to 4, as every player sends it.
pub fn decode(bytes: &[u8], fds: usize) -> Result<Message, WireError> {
    if bytes.len() < 8 {
        return Err(WireError::Length { kind: u32::MAX, got: bytes.len(), want: MESSAGE });
    }
    if get32(bytes, 0) != MAGIC {
        return Err(WireError::Magic(get32(bytes, 0)));
    }
    let raw = get32(bytes, 4);
    let kind = Kind::from_u32(raw).filter(|kind| *kind != Kind::Release).ok_or(WireError::Kind(raw))?;
    if bytes.len() != kind.wire_len() {
        return Err(WireError::Length { kind: raw, got: bytes.len(), want: kind.wire_len() });
    }
    Ok(match kind {
        Kind::Frame | Kind::FrameTimed => {
            let frame = FrameDescriptor {
                id: get64(bytes, 8),
                fourcc: get32(bytes, 16),
                width: get32(bytes, 20),
                height: get32(bytes, 24),
                planes: get32(bytes, 28),
                pitches: [get32(bytes, 32), get32(bytes, 36), get32(bytes, 40), get32(bytes, 44)],
                offsets: [get32(bytes, 48), get32(bytes, 52), get32(bytes, 56), get32(bytes, 60)],
                modifier: get64(bytes, 64),
                colour: Colour::from_flags(get32(bytes, 76)),
                display: (get32(bytes, 80), get32(bytes, 84)),
                due_ns: (kind == Kind::FrameTimed).then(|| get64(bytes, MESSAGE)),
            };
            frame.validate()?;
            let said = get32(bytes, 72);
            if said != frame.planes || fds != frame.planes as usize {
                return Err(WireError::Descriptors { said, planes: frame.planes, received: fds });
            }
            Message::Frame(frame)
        }
        Kind::Hdr => {
            let mut primaries = [0u16; 8];
            for (i, slot) in primaries.iter_mut().enumerate() {
                *slot = get16(bytes, 12 + i * 2);
            }
            Message::Hdr(HdrStatic {
                eotf: get32(bytes, 8) as u8,
                primaries,
                max_luminance: get16(bytes, 28),
                min_luminance: get16(bytes, 30),
                max_cll: get16(bytes, 32),
                max_fall: get16(bytes, 34),
            })
        }
        Kind::Subtitle => Message::Subtitle(SubtitleHeader {
            canvas: (get32(bytes, 8), get32(bytes, 12)),
            x: get32(bytes, 16),
            y: get32(bytes, 20),
            width: get32(bytes, 24),
            height: get32(bytes, 28),
            stride: get32(bytes, 32),
        }),
        Kind::Stop => Message::Stop,
        Kind::NoPicture => Message::NoPicture,
        Kind::Release => unreachable!("filtered above"),
    })
}

#[cfg(test)]
#[path = "wire_tests.rs"]
mod tests;
