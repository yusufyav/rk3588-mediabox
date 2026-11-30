use super::*;

const NV12: u32 = u32::from_le_bytes(*b"NV12");
const NV15: u32 = u32::from_le_bytes(*b"NV15");

/// mediabox-live's frame message as plane.rs built it before this crate
/// (commit cc01752, `Plane::send`), kept here word for word: the golden the
/// shared encoder must match byte for byte.
#[allow(clippy::too_many_arguments)]
fn legacy_live_timed(
    id: u64,
    fourcc: u32,
    width: u32,
    height: u32,
    planes: usize,
    pitches: [u32; 4],
    offsets: [u32; 4],
    modifier: u64,
    colour: u32,
    display: (u32, u32),
    due_ns: u64,
) -> [u8; 96] {
    fn put32(message: &mut [u8], at: usize, value: u32) {
        message[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    const MESSAGE: usize = 88;
    const TIMED: usize = MESSAGE + 8;
    let mut message = [0u8; TIMED];
    put32(&mut message, 0, 0x3156_424d);
    put32(&mut message, 4, 5);
    message[8..16].copy_from_slice(&id.to_le_bytes());
    put32(&mut message, 16, fourcc);
    put32(&mut message, 20, width);
    put32(&mut message, 24, height);
    put32(&mut message, 28, planes as u32);
    for i in 0..4 {
        put32(&mut message, 32 + i * 4, pitches[i]);
        put32(&mut message, 48 + i * 4, offsets[i]);
    }
    message[64..72].copy_from_slice(&modifier.to_le_bytes());
    put32(&mut message, 72, planes as u32);
    put32(&mut message, 76, colour);
    put32(&mut message, 80, display.0);
    put32(&mut message, 84, display.1);
    message[MESSAGE..TIMED].copy_from_slice(&due_ns.to_le_bytes());
    message
}

fn hd_frame() -> FrameDescriptor {
    FrameDescriptor {
        id: 0x0102_0304_0506_0708,
        fourcc: NV12,
        width: 1920,
        height: 1080,
        planes: 2,
        pitches: [1920, 1920, 0, 0],
        offsets: [0, 1920 * 1088, 0, 0],
        modifier: 0,
        colour: Colour { encoding: 1, full_range: false, eotf: 0 },
        display: (1920, 1080),
        due_ns: Some(0x1122_3344_5566_7788),
    }
}

/// The bytes of `hd_frame`, written out by hand from vo_mediabox.c's layout
/// (put32/put64 at the offsets of its draw_frame): what the C player and
/// the interface agree on, independent of either Rust encoder.
const HD_FRAME_TIMED_GOLDEN: [u8; 96] = [
    0x4d, 0x42, 0x56, 0x31, // 0 magic "MBV1"
    0x05, 0x00, 0x00, 0x00, // 4 kind FRAME_TIMED
    0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // 8 id
    0x4e, 0x56, 0x31, 0x32, // 16 fourcc "NV12"
    0x80, 0x07, 0x00, 0x00, // 20 width 1920
    0x38, 0x04, 0x00, 0x00, // 24 height 1080
    0x02, 0x00, 0x00, 0x00, // 28 planes
    0x80, 0x07, 0x00, 0x00, 0x80, 0x07, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, // 32 pitches
    0x00, 0x00, 0x00, 0x00, 0x00, 0xe0, 0x1f, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, // 48 offsets (1920*1088)
    0, 0, 0, 0, 0, 0, 0, 0, // 64 modifier LINEAR
    0x02, 0x00, 0x00, 0x00, // 72 descriptors
    0x01, 0x00, 0x00, 0x00, // 76 colour: BT.709, limited, SDR
    0x80, 0x07, 0x00, 0x00, // 80 display width
    0x38, 0x04, 0x00, 0x00, // 84 display height
    0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, // 88 due ns
];

#[test]
fn a_timed_frame_is_the_golden_bytes() {
    assert_eq!(hd_frame().encode().as_bytes(), &HD_FRAME_TIMED_GOLDEN[..]);
}

#[test]
fn the_shared_encoder_matches_mediabox_lives_frame_timed_byte_for_byte() {
    let cases = [
        hd_frame(),
        FrameDescriptor {
            id: 1,
            fourcc: NV15,
            width: 3840,
            height: 2160,
            planes: 2,
            pitches: [4800, 4800, 0, 0],
            offsets: [0, 4800 * 2160, 0, 0],
            modifier: 0,
            colour: Colour { encoding: 2, full_range: false, eotf: 2 },
            display: (3840, 2160),
            due_ns: Some(u64::MAX),
        },
        FrameDescriptor {
            id: u64::MAX,
            fourcc: NV12,
            width: 704,
            height: 576,
            planes: 1,
            pitches: [720, 0, 0, 0],
            offsets: [8, 0, 0, 0],
            modifier: 0x0800_0000_0000_0001,
            colour: Colour { encoding: 0, full_range: true, eotf: 3 },
            display: (1024, 576),
            due_ns: Some(0),
        },
    ];
    for frame in cases {
        let legacy = legacy_live_timed(
            frame.id,
            frame.fourcc,
            frame.width,
            frame.height,
            frame.planes as usize,
            frame.pitches,
            frame.offsets,
            frame.modifier,
            frame.colour.flags(),
            frame.display,
            frame.due_ns.unwrap(),
        );
        assert_eq!(frame.encode().as_bytes(), &legacy[..], "{frame:?}");
    }
}

#[test]
fn an_untimed_frame_is_vo_mediabox_s_88_bytes() {
    let frame = FrameDescriptor { due_ns: None, ..hd_frame() };
    let bytes = frame.encode();
    assert_eq!(bytes.as_bytes().len(), 88);
    let mut golden = HD_FRAME_TIMED_GOLDEN;
    golden[4] = 0; // kind FRAME
    assert_eq!(bytes.as_bytes(), &golden[..88]);
}

#[test]
fn frames_read_back_as_they_were_written() {
    for frame in [hd_frame(), FrameDescriptor { due_ns: None, ..hd_frame() }] {
        assert_eq!(decode(frame.encode().as_bytes(), 2), Ok(Message::Frame(frame)));
    }
}

#[test]
fn colour_flags_are_vo_mediabox_s() {
    // vo_mediabox.c colour_flags: encoding | full << 4 | eotf << 8.
    assert_eq!(Colour { encoding: 1, full_range: false, eotf: 0 }.flags(), 0x001);
    assert_eq!(Colour { encoding: 0, full_range: true, eotf: 0 }.flags(), 0x010);
    assert_eq!(Colour { encoding: 2, full_range: false, eotf: 2 }.flags(), 0x202);
    assert_eq!(Colour { encoding: 2, full_range: true, eotf: 3 }.flags(), 0x312);
    for flags in [0x000, 0x001, 0x010, 0x011, 0x202, 0x312] {
        assert_eq!(Colour::from_flags(flags).flags(), flags);
    }
}

#[test]
fn hdr_is_vo_mediabox_s_layout() {
    let hdr = HdrStatic {
        eotf: 2,
        primaries: [34000, 16000, 13250, 34500, 7500, 3000, 15635, 16450],
        max_luminance: 1000,
        min_luminance: 50,
        max_cll: 1000,
        max_fall: 400,
    };
    let bytes = hdr.encode();
    let b = bytes.as_bytes();
    assert_eq!(b.len(), 88);
    assert_eq!(&b[0..12], &[0x4d, 0x42, 0x56, 0x31, 3, 0, 0, 0, 2, 0, 0, 0]);
    assert_eq!(u16::from_le_bytes([b[12], b[13]]), 34000);
    assert_eq!(u16::from_le_bytes([b[26], b[27]]), 16450);
    assert_eq!(u16::from_le_bytes([b[28], b[29]]), 1000);
    assert_eq!(u16::from_le_bytes([b[34], b[35]]), 400);
    assert!(b[36..].iter().all(|byte| *byte == 0));
    assert_eq!(decode(b, 0), Ok(Message::Hdr(hdr)));
}

#[test]
fn mediabox_live_s_curve_only_hdr_is_the_zero_filled_message() {
    // plane.rs send_hdr: magic, kind, eotf; everything else zero.
    let mut legacy = [0u8; 88];
    legacy[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    legacy[4..8].copy_from_slice(&3u32.to_le_bytes());
    legacy[8..12].copy_from_slice(&3u32.to_le_bytes());
    assert_eq!(HdrStatic { eotf: 3, ..HdrStatic::default() }.encode().as_bytes(), &legacy[..]);
}

#[test]
fn stop_and_no_picture_are_a_kind_and_zeros() {
    for (kind, raw) in [(Kind::Stop, 1u8), (Kind::NoPicture, 6)] {
        let bytes = control(kind);
        let b = bytes.as_bytes();
        assert_eq!(b.len(), 88);
        assert_eq!(&b[0..8], &[0x4d, 0x42, 0x56, 0x31, raw, 0, 0, 0]);
        assert!(b[8..].iter().all(|byte| *byte == 0));
    }
    assert_eq!(decode(control(Kind::Stop).as_bytes(), 0), Ok(Message::Stop));
    assert_eq!(decode(control(Kind::NoPicture).as_bytes(), 0), Ok(Message::NoPicture));
}

#[test]
fn a_release_is_sixteen_bytes_and_reads_back() {
    let bytes = release(0xdead_beef_0000_0042);
    assert_eq!(&bytes[0..8], &[0x4d, 0x42, 0x56, 0x31, 2, 0, 0, 0]);
    assert_eq!(decode_release(&bytes), Ok(0xdead_beef_0000_0042));
    assert!(matches!(decode_release(&bytes[..15]), Err(WireError::Length { .. })));
    let mut wrong = bytes;
    wrong[4] = 1;
    assert_eq!(decode_release(&wrong), Err(WireError::Kind(1)));
    wrong = bytes;
    wrong[0] = 0;
    assert!(matches!(decode_release(&wrong), Err(WireError::Magic(_))));
}

#[test]
fn messages_of_the_wrong_size_are_refused() {
    let timed = hd_frame().encode();
    let untimed = FrameDescriptor { due_ns: None, ..hd_frame() }.encode();
    // A FRAME_TIMED cut to the 88 of a FRAME: the due time did not come.
    assert_eq!(
        decode(&timed.as_bytes()[..88], 2),
        Err(WireError::Length { kind: 5, got: 88, want: 96 })
    );
    // A FRAME with 8 bytes too many.
    let mut long = [0u8; 96];
    long[..88].copy_from_slice(untimed.as_bytes());
    assert_eq!(decode(&long, 2), Err(WireError::Length { kind: 0, got: 96, want: 88 }));
    assert!(matches!(decode(&untimed.as_bytes()[..87], 2), Err(WireError::Length { .. })));
    assert!(matches!(decode(&[0u8; 4], 0), Err(WireError::Length { .. })));
    // A RELEASE is the interface's, never a player's message.
    let mut as_release = [0u8; 16];
    as_release.copy_from_slice(&release(1));
    assert_eq!(decode(&as_release, 0), Err(WireError::Kind(2)));
}

#[test]
fn bad_magic_and_unknown_kinds_are_refused() {
    let mut bytes = [0u8; 88];
    bytes.copy_from_slice(control(Kind::Stop).as_bytes());
    bytes[3] = b'2';
    assert!(matches!(decode(&bytes, 0), Err(WireError::Magic(_))));
    bytes.copy_from_slice(control(Kind::Stop).as_bytes());
    bytes[4] = 7;
    assert_eq!(decode(&bytes, 0), Err(WireError::Kind(7)));
}

#[test]
fn a_frame_must_carry_one_descriptor_per_plane() {
    let bytes = hd_frame().encode();
    for received in [0, 1, 3, 4] {
        assert_eq!(
            decode(bytes.as_bytes(), received),
            Err(WireError::Descriptors { said: 2, planes: 2, received })
        );
    }
    // The descriptor count field disagreeing with the planes.
    let mut wrong = [0u8; 96];
    wrong.copy_from_slice(bytes.as_bytes());
    wrong[72] = 3;
    assert_eq!(decode(&wrong, 2), Err(WireError::Descriptors { said: 3, planes: 2, received: 2 }));
}

#[test]
fn plane_counts_outside_one_to_four_are_refused() {
    for planes in [0, 5, u32::MAX] {
        let frame = FrameDescriptor { planes, ..hd_frame() };
        assert_eq!(frame.validate(), Err(WireError::Planes(planes)));
        let bytes = frame.encode();
        assert_eq!(decode(bytes.as_bytes(), 2), Err(WireError::Planes(planes)));
    }
    let empty = FrameDescriptor { width: 0, ..hd_frame() };
    assert_eq!(empty.validate(), Err(WireError::Size(0, 1080)));
}

#[test]
fn a_subtitle_header_reads_as_mediabox_tv_reads_it() {
    let mut bytes = [0u8; 88];
    bytes[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    bytes[4..8].copy_from_slice(&4u32.to_le_bytes());
    for (at, value) in [(8, 1920u32), (12, 1080), (16, 100), (20, 900), (24, 640), (28, 80), (32, 2560), (72, 1)] {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    assert_eq!(
        decode(&bytes, 1),
        Ok(Message::Subtitle(SubtitleHeader { canvas: (1920, 1080), x: 100, y: 900, width: 640, height: 80, stride: 2560 }))
    );
}
