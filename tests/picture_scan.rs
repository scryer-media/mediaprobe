//! The scan of coded pictures, read from synthetic elementary streams built
//! here bit by bit: H.264 (frame, field and adaptive-frame/field coding,
//! with and without picture timing) and MPEG-2 video (progressive,
//! interlaced and soft-telecined frames).
#![cfg(feature = "probe")]

use std::io::Cursor;

use mediaprobe::{PictureScan, ProbeOptions};

#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    used: u32,
}

impl Bits {
    fn bit(&mut self, on: bool) {
        if self.used.is_multiple_of(8) {
            self.bytes.push(0);
        }
        if on {
            *self.bytes.last_mut().unwrap() |= 0x80 >> (self.used % 8);
        }
        self.used += 1;
    }

    fn u(&mut self, width: u32, value: u64) {
        for i in (0..width).rev() {
            self.bit(value >> i & 1 == 1);
        }
    }

    fn ue(&mut self, value: u64) {
        let code = value + 1;
        let width = 64 - code.leading_zeros();
        self.u(width - 1, 0);
        self.u(width, code);
    }

    /// The RBSP trailing bits.
    fn rbsp(mut self) -> Vec<u8> {
        self.bit(true);
        while !self.used.is_multiple_of(8) {
            self.bit(false);
        }
        self.bytes
    }

    fn aligned(mut self) -> Vec<u8> {
        while !self.used.is_multiple_of(8) {
            self.bit(false);
        }
        self.bytes
    }
}

/// Inserts emulation prevention bytes.
fn escape(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut zeros = 0;
    for &byte in rbsp {
        if zeros == 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    out
}

fn annex_b(units: &[Vec<u8>]) -> Vec<u8> {
    units
        .iter()
        .flat_map(|unit| [&[0, 0, 0, 1][..], &escape(unit)].concat())
        .collect()
}

#[derive(Clone, Copy)]
struct Sequence {
    frame_mbs_only: bool,
    mbaff: bool,
    pic_struct_present: bool,
}

/// A Main profile SPS, 1920x1088, frame_num of 4 bits.
fn sps(sequence: Sequence) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.u(8, 0x67);
    bits.u(8, 77);
    bits.u(8, 0);
    bits.u(8, 40);
    bits.ue(0); // seq_parameter_set_id
    bits.ue(0); // log2_max_frame_num_minus4
    bits.ue(2); // pic_order_cnt_type
    bits.ue(1); // max_num_ref_frames
    bits.bit(false); // gaps_in_frame_num_value_allowed_flag
    bits.ue(119); // pic_width_in_mbs_minus1
    bits.ue(if sequence.frame_mbs_only { 67 } else { 33 });
    bits.bit(sequence.frame_mbs_only);
    if !sequence.frame_mbs_only {
        bits.bit(sequence.mbaff);
    }
    bits.bit(true); // direct_8x8_inference_flag
    bits.bit(false); // frame_cropping_flag
    bits.bit(true); // vui_parameters_present_flag
    bits.u(4, 0); // aspect, overscan, video signal, chroma location
    bits.bit(true); // timing_info_present_flag
    bits.u(32, 1001);
    bits.u(32, 60000);
    bits.bit(true); // fixed_frame_rate_flag
    bits.bit(false); // nal_hrd_parameters_present_flag
    bits.bit(false); // vcl_hrd_parameters_present_flag
    bits.bit(sequence.pic_struct_present);
    bits.bit(false); // bitstream_restriction_flag
    bits.rbsp()
}

fn pps() -> Vec<u8> {
    let mut bits = Bits::default();
    bits.u(8, 0x68);
    bits.ue(0);
    bits.ue(0);
    bits.bit(false);
    bits.bit(false);
    bits.rbsp()
}

/// A picture timing SEI: `pic_struct`, and `ct_type` on its first clock.
fn pic_timing(pic_struct: u64, ct_type: Option<u64>) -> Vec<u8> {
    let mut payload = Bits::default();
    payload.u(4, pic_struct);
    let clocks = match pic_struct {
        0..=2 => 1,
        3 | 4 | 7 => 2,
        _ => 3,
    };
    for clock in 0..clocks {
        match ct_type.filter(|_| clock == 0) {
            Some(ct_type) => {
                payload.bit(true);
                payload.u(2, ct_type);
                payload.u(6, 0); // nuit_field_based_flag, counting_type
                payload.bit(true); // full_timestamp_flag
                payload.u(10, 0); // discontinuity, cnt_dropped, n_frames
                payload.u(17, 0); // seconds, minutes, hours
            }
            None => payload.bit(false),
        }
    }
    let payload = payload.aligned();
    let mut sei = vec![0x06, 1, payload.len() as u8];
    sei.extend(payload);
    sei.push(0x80);
    sei
}

/// The first slice of a picture: a frame, or a field (`Some(bottom)`).
fn slice(idr: bool, frame_mbs_only: bool, field: Option<bool>) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.u(8, if idr { 0x65 } else { 0x41 });
    bits.ue(0); // first_mb_in_slice
    bits.ue(if idr { 7 } else { 5 }); // slice_type
    bits.ue(0); // pic_parameter_set_id
    bits.u(4, 0); // frame_num
    if !frame_mbs_only {
        bits.bit(field.is_some());
        if let Some(bottom) = field {
            bits.bit(bottom);
        }
    }
    bits.u(16, 0xa5a5);
    bits.rbsp()
}

/// A picture: its picture timing (`pic_struct`, `ct_type`), and whether it
/// is a field (`Some(bottom)`).
type H264Picture = (Option<(u64, Option<u64>)>, Option<bool>);

/// An elementary stream of pictures.
fn h264(sequence: Sequence, pictures: &[H264Picture]) -> Vec<u8> {
    let mut units = vec![sps(sequence), pps()];
    for (index, (timing, field)) in pictures.iter().enumerate() {
        if let Some((pic_struct, ct_type)) = timing {
            units.push(pic_timing(*pic_struct, *ct_type));
        }
        units.push(slice(index == 0, sequence.frame_mbs_only, *field));
    }
    annex_b(&units)
}

/// The field order and the scan a probe gives the stream.
fn probe(bytes: Vec<u8>, hint: &str) -> (Option<String>, PictureScan) {
    let details =
        mediaprobe::probe_source(Cursor::new(bytes), hint, &ProbeOptions::new()).expect("probes");
    let metadata = &details.streams[0].metadata;
    let scan = metadata.picture_scan.expect("pictures read");
    assert_eq!(
        scan.pictures,
        scan.progressive + scan.interlaced + scan.undecided()
    );
    (metadata.field_order.clone(), scan)
}

/// The field order, and pictures read, progressive, interlaced and
/// undecided.
fn read(bytes: Vec<u8>, hint: &str) -> (Option<String>, [u32; 4]) {
    let (order, scan) = probe(bytes, hint);
    let counts = [
        scan.pictures,
        scan.progressive,
        scan.interlaced,
        scan.undecided(),
    ];
    (order, counts)
}

fn is(bytes: Vec<u8>, hint: &str, order: Option<&str>, counts: [u32; 4]) {
    let (found, found_counts) = read(bytes, hint);
    assert_eq!((found.as_deref(), found_counts), (order, counts));
}

const PROGRESSIVE: Sequence = Sequence {
    frame_mbs_only: true,
    mbaff: false,
    pic_struct_present: false,
};
const FIELD_CODED: Sequence = Sequence {
    frame_mbs_only: false,
    mbaff: false,
    pic_struct_present: false,
};
const MBAFF: Sequence = Sequence {
    frame_mbs_only: false,
    mbaff: true,
    pic_struct_present: false,
};

#[test]
fn h264_frames_of_a_progressive_sequence_are_progressive() {
    let frames = h264(PROGRESSIVE, &[(None, None); 4]);
    is(frames, "h264", Some("progressive"), [4, 4, 0, 0]);
}

#[test]
fn h264_frames_of_a_sequence_that_allows_fields_are_progressive() {
    // The sequence allows field coding; the pictures are frames.
    let frames = h264(FIELD_CODED, &[(None, None); 4]);
    is(frames, "h264", Some("progressive"), [4, 4, 0, 0]);
}

#[test]
fn h264_field_pictures_are_interlaced_with_their_order() {
    let fields = h264(FIELD_CODED, &[(None, Some(true)), (None, Some(false))]);
    is(fields, "h264", Some("bottom_first"), [2, 0, 2, 0]);
    let fields = h264(FIELD_CODED, &[(None, Some(false)), (None, Some(true))]);
    is(fields, "h264", Some("top_first"), [2, 0, 2, 0]);
}

#[test]
fn h264_pictures_that_disagree_keep_the_declared_order_and_are_counted() {
    // A field pair among frames: the sequence's declared order stays.
    let pictures = [
        (None, None),
        (None, None),
        (None, Some(false)),
        (None, None),
    ];
    let (order, scan) = probe(h264(FIELD_CODED, &pictures), "h264");
    assert_eq!(order.as_deref(), Some("interlaced"));
    assert_eq!((scan.progressive, scan.interlaced), (3, 1));
    assert_eq!(scan.top_field_first, Some(true));
}

#[test]
fn h264_adaptive_frames_without_picture_timing_are_interlaced() {
    let frames = h264(MBAFF, &[(None, None); 3]);
    is(frames, "h264", Some("interlaced"), [3, 0, 3, 0]);
}

#[test]
fn h264_picture_timing_decides_frames_as_ffmpeg_does() {
    let timed = |mbaff| Sequence {
        frame_mbs_only: false,
        mbaff,
        pic_struct_present: true,
    };
    let one =
        |mbaff, pic_struct, ct_type| h264(timed(mbaff), &[(Some((pic_struct, ct_type)), None)]);
    // A frame structure is progressive even with adaptive macroblocks,
    // unless its ct_type says interlaced.
    is(
        one(true, 0, None),
        "h264",
        Some("progressive"),
        [1, 1, 0, 0],
    );
    is(
        one(false, 0, Some(1)),
        "h264",
        Some("interlaced"),
        [1, 0, 1, 0],
    );
    // Two fields with an interlaced ct_type are interlaced, a progressive
    // one progressive.
    is(
        one(false, 3, Some(1)),
        "h264",
        Some("top_first"),
        [1, 0, 1, 0],
    );
    is(
        one(true, 4, Some(0)),
        "h264",
        Some("progressive"),
        [1, 1, 0, 0],
    );
    // An unknown ct_type decides nothing.
    is(
        one(true, 4, Some(2)),
        "h264",
        Some("bottom_first"),
        [1, 0, 1, 0],
    );
    // Two fields of an adaptive frame with no ct_type are interlaced.
    is(
        one(true, 4, None),
        "h264",
        Some("bottom_first"),
        [1, 0, 1, 0],
    );
    // A field structure is interlaced, unless ct_type says progressive.
    is(one(false, 1, None), "h264", Some("top_first"), [1, 0, 1, 0]);
    is(
        one(false, 2, Some(0)),
        "h264",
        Some("progressive"),
        [1, 1, 0, 0],
    );
    // Repeated fields and multiplied frames are progressive.
    for pic_struct in [5, 6, 7, 8] {
        is(
            one(false, pic_struct, Some(1)),
            "h264",
            Some("progressive"),
            [1, 1, 0, 0],
        );
    }
}

#[test]
fn h264_two_field_frames_alone_are_undecided_and_in_a_pulldown_cadence_progressive() {
    let timed = Sequence {
        frame_mbs_only: false,
        mbaff: false,
        pic_struct_present: true,
    };
    // Undecided pictures keep the sequence's declared order.
    let frames = h264(timed, &[(Some((3, None)), None); 2]);
    is(frames, "h264", Some("interlaced"), [2, 0, 0, 2]);
    // 3:2 pulldown: top-bottom-top, bottom-top, bottom-top-bottom, top-bottom.
    let cadence = [5, 4, 6, 3].map(|pic_struct| (Some((pic_struct, None)), None));
    is(
        h264(timed, &cadence),
        "h264",
        Some("progressive"),
        [4, 4, 0, 0],
    );
}

/// MPEG-2 video: a sequence header and extension, then pictures, each a
/// picture header, a picture coding extension and a slice.
fn mpeg2(progressive_sequence: bool, pictures: &[(u64, bool, bool, bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut header = Bits::default();
    header.u(12, 720);
    header.u(12, 480);
    header.u(4, 2); // aspect_ratio_information
    header.u(4, 4); // frame_rate_code: 29.97
    header.u(18, 2000);
    header.bit(true);
    header.u(10, 112);
    header.bit(false); // constrained_parameters_flag
    header.bit(false);
    header.bit(false);
    out.extend([0, 0, 1, 0xb3]);
    out.extend(header.aligned());
    let mut extension = Bits::default();
    extension.u(4, 1);
    extension.u(8, 0x48); // Main profile, Main level
    extension.bit(progressive_sequence);
    extension.u(2, 1); // 4:2:0
    extension.u(4, 0);
    extension.u(12, 0);
    extension.bit(true);
    extension.u(8, 0);
    extension.bit(false);
    extension.u(7, 0);
    out.extend([0, 0, 1, 0xb5]);
    out.extend(extension.aligned());
    for (index, &(structure, top_field_first, repeat_first_field, progressive_frame)) in
        pictures.iter().enumerate()
    {
        let mut picture = Bits::default();
        picture.u(10, index as u64);
        picture.u(3, 1); // I picture
        picture.u(16, 0xffff);
        picture.bit(false);
        out.extend([0, 0, 1, 0x00]);
        out.extend(picture.aligned());
        let mut coding = Bits::default();
        coding.u(4, 8);
        coding.u(16, 0xffff); // f_codes
        coding.u(2, 0); // intra_dc_precision
        coding.u(2, structure);
        coding.bit(top_field_first);
        coding.bit(structure == 3); // frame_pred_frame_dct
        coding.u(3, 0);
        coding.bit(false); // alternate_scan
        coding.bit(repeat_first_field);
        coding.bit(true); // chroma_420_type
        coding.bit(progressive_frame);
        coding.bit(false); // composite_display_flag
        out.extend([0, 0, 1, 0xb5]);
        out.extend(coding.aligned());
        out.extend([0, 0, 1, 0x01, 0x0a, 0x5a, 0x5a, 0x5a]);
    }
    out
}

#[test]
fn mpeg2_frames_are_read_by_picture_structure_and_progressive_frame() {
    let frames = mpeg2(true, &[(3, false, false, true); 3]);
    is(frames, "m2v", Some("progressive"), [3, 3, 0, 0]);
    let frames = mpeg2(false, &[(3, true, false, false); 3]);
    is(frames, "m2v", Some("top_first"), [3, 0, 3, 0]);
    let fields = mpeg2(false, &[(1, false, false, false), (2, false, false, false)]);
    is(fields, "m2v", Some("top_first"), [2, 0, 2, 0]);
    let fields = mpeg2(false, &[(2, false, false, false), (1, false, false, false)]);
    is(fields, "m2v", Some("bottom_first"), [2, 0, 2, 0]);
}

#[test]
fn soft_telecined_mpeg2_is_progressive() {
    // 3:2 pulldown flags over progressive frames of an interlaced sequence.
    let pictures = [
        (3, true, true, true),
        (3, false, false, true),
        (3, false, true, true),
        (3, true, false, true),
    ];
    is(
        mpeg2(false, &pictures),
        "m2v",
        Some("progressive"),
        [4, 4, 0, 0],
    );
}
