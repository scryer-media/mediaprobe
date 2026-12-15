//! How each coded picture the probe reads is scanned: progressive,
//! interlaced, or left open by the bitstream. Fed the units the SEI
//! inventory ([`super::sei`]) already walks, one frame or one buffer of
//! several pictures at a time; nothing more is read for it. A buffer is cut
//! into pictures where a new access unit starts.

use crate::Codec;
use crate::codec::bits::{BitReader, read_ue};
use crate::codec::h264::PicTimingLayout;
use crate::raw::RawTrack;

/// Most bytes of a picture timing SEI or a slice header kept for reading
/// once the picture's units are all in hand.
const KEPT: usize = 64;

/// What a sequence parameter set says about how pictures are coded.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Layout {
    H264 {
        frame_mbs_only: bool,
        mbaff: bool,
        log2_max_frame_num: u8,
        separate_colour_plane: bool,
        pic_timing: Option<PicTimingLayout>,
    },
    Hevc {
        field_seq: bool,
        frame_field_info: bool,
        progressive_source: bool,
        interlaced_source: bool,
    },
}

/// A track's running count, kept beside it while it is probed.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ScanState {
    layout: Option<Layout>,
    /// Whether the codec configuration was read for a layout.
    configured: bool,
    pictures: u32,
    progressive: u32,
    interlaced: u32,
    /// H.264 frames without macroblock-adaptive coding whose `pic_struct`
    /// shows two fields and gives no `ct_type`: progressive frames in a
    /// pulldown cadence, or interlaced frames coded whole. Counted as
    /// progressive once a repeated field ([`Self::repeats`]) shows pulldown.
    ambiguous: u32,
    repeats: bool,
    top_field_first: Option<bool>,
    /// MPEG-2 `progressive_sequence` from the last sequence extension.
    progressive_sequence: Option<bool>,
}

/// The first [`KEPT`] bytes of a unit, held without allocating.
#[derive(Debug, Clone, Copy)]
struct Kept {
    bytes: [u8; KEPT],
    len: u8,
}

impl Kept {
    fn new(data: &[u8]) -> Self {
        let len = data.len().min(KEPT);
        let mut bytes = [0; KEPT];
        bytes[..len].copy_from_slice(&data[..len]);
        Self {
            bytes,
            len: len as u8,
        }
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }
}

/// The units of one picture, as they were walked.
#[derive(Debug, Default)]
pub(crate) struct Access {
    /// The picture timing SEI's payload (RBSP), cut at [`KEPT`] bytes.
    pic_timing: Option<Kept>,
    /// The first slice's NAL unit, header included and escaped, cut at
    /// [`KEPT`] bytes.
    slice: Option<Kept>,
    /// An HEVC slice segment starting a picture was seen.
    hevc_picture: bool,
    mpeg_picture: bool,
    /// MPEG-2 `picture_structure`, `progressive_frame` and
    /// `top_field_first` from the picture coding extension.
    mpeg2: Option<(u8, bool, bool)>,
}

enum Picture {
    Progressive,
    Interlaced(Option<bool>),
    Ambiguous,
    Unknown,
}

fn h264_layout(sps: &crate::codec::h264::Sps) -> Layout {
    Layout::H264 {
        frame_mbs_only: sps.frame_mbs_only_flag,
        mbaff: sps.mb_adaptive_frame_field_flag,
        log2_max_frame_num: sps.log2_max_frame_num,
        separate_colour_plane: sps.separate_colour_plane_flag,
        pic_timing: sps.pic_timing,
    }
}

fn hevc_layout(sps: &crate::codec::hevc::Sps) -> Layout {
    let vui = sps.vui.as_ref();
    Layout::Hevc {
        field_seq: vui.is_some_and(|vui| vui.field_seq),
        frame_field_info: vui.is_some_and(|vui| vui.frame_field_info_present),
        progressive_source: sps.progressive_source,
        interlaced_source: sps.interlaced_source,
    }
}

/// The layout the codec configuration carries: an AVC or HEVC decoder
/// configuration record, or a parameter set NAL unit.
fn configured_layout(codec: &Option<Codec>, data: &[u8]) -> Option<Layout> {
    match codec {
        Some(Codec::H264) => {
            let sps = if data.first() == Some(&1) {
                let config = super::h264::AvcConfig::parse(data)?;
                config
                    .sps
                    .iter()
                    .take(32)
                    .find_map(|nal| super::h264::parse_sps(nal))?
            } else {
                super::h264::parse_sps(data)?
            };
            Some(h264_layout(&sps))
        }
        Some(Codec::Hevc) => {
            let sps = if data.first() == Some(&1) {
                super::hevc::hvcc::parse(data)?
                    .sps_nal_units()
                    .take(32)
                    .find_map(super::hevc::parse_sps)?
            } else {
                super::hevc::parse_sps(data)?
            };
            Some(hevc_layout(&sps))
        }
        _ => None,
    }
}

/// Whether `data` starts an access unit after the picture `access` holds:
/// H.264 (7.4.1.2.3) an SEI, parameter set or delimiter unit, or the first
/// slice of a picture, after a slice; HEVC (7.4.2.4.4) a parameter set,
/// delimiter or prefix SEI unit, or a picture's first slice segment, after a
/// slice segment; MPEG a sequence, group or picture header after a picture.
fn starts_access_unit(codec: &Option<Codec>, data: &[u8], access: &Access) -> bool {
    match codec {
        Some(Codec::H264) if access.slice.is_some() => match data.first().map(|b| b & 0x1f) {
            Some(6..=9 | 14..=18) => true,
            // first_mb_in_slice is 0: its Exp-Golomb code is a single 1 bit.
            Some(1 | 5) => data.get(1).is_some_and(|byte| byte & 0x80 != 0),
            _ => false,
        },
        Some(Codec::Hevc) if access.hevc_picture && data.len() >= 3 => match (data[0] >> 1) & 63 {
            32..=39 | 41..=44 | 48..=55 => true,
            0..=31 => data[2] & 0x80 != 0,
            _ => false,
        },
        Some(Codec::Mpeg1Video | Codec::Mpeg2Video) if access.mpeg_picture => {
            matches!(data.first(), Some(0x00 | 0xb3 | 0xb8))
        }
        _ => false,
    }
}

/// Notes one NAL unit or MPEG start code unit (`data` starts after the
/// start code) in `access`, first counting the picture `access` holds when
/// `data` starts the next one.
pub(crate) fn unit(data: &[u8], track: &mut RawTrack, access: &mut Access) {
    if starts_access_unit(&track.codec_name, data, access) {
        finish(track, access);
        *access = Access::default();
    }
    match track.codec_name {
        Some(Codec::H264) => match data.first().map(|byte| byte & 0x1f) {
            Some(7) => {
                if let Some(sps) = super::h264::parse_sps(data) {
                    track.picture_scan.layout = Some(h264_layout(&sps));
                }
            }
            Some(1 | 5) if access.slice.is_none() => access.slice = Some(Kept::new(data)),
            _ => {}
        },
        Some(Codec::Hevc) if data.len() >= 3 => match (data[0] >> 1) & 63 {
            33 => {
                if let Some(sps) = super::hevc::parse_sps(data) {
                    track.picture_scan.layout = Some(hevc_layout(&sps));
                }
            }
            // A VCL unit whose first_slice_segment_in_pic_flag is set.
            0..=31 if data[2] & 0x80 != 0 => access.hevc_picture = true,
            _ => {}
        },
        Some(Codec::Mpeg1Video | Codec::Mpeg2Video) => match data {
            [0x00, ..] => access.mpeg_picture = true,
            // Sequence extension: progressive_sequence is bit 12.
            [0xb5, id, second, ..] if id >> 4 == 1 => {
                track.picture_scan.progressive_sequence = Some(second & 0x08 != 0);
            }
            // Picture coding extension: picture_structure is bits 22-23,
            // top_field_first bit 24 and progressive_frame bit 32.
            [0xb5, id, _, rest @ ..] if id >> 4 == 8 && rest.len() >= 3 => {
                let structure = rest[0] & 3;
                let top_field_first = rest[1] & 0x80 != 0;
                let progressive_frame = rest[2] & 0x80 != 0;
                access.mpeg2 = Some((structure, progressive_frame, top_field_first));
            }
            _ => {}
        },
        _ => {}
    }
}

/// Notes a picture timing SEI message (payload type 1) of the picture.
pub(crate) fn pic_timing(message: &[u8], access: &mut Access) {
    access.pic_timing = Some(Kept::new(message));
}

/// `field_pic_flag` and `bottom_field_flag` of an H.264 slice header
/// (7.3.3), `None` when it ends first.
fn h264_field(
    slice: &[u8],
    log2_max_frame_num: u8,
    separate_colour_plane: bool,
) -> Option<Option<bool>> {
    let rbsp = crate::scan::h2645_unescape_rbsp(slice.get(1..)?);
    let mut bits = BitReader::new(rbsp.as_ref());
    read_ue(&mut bits)?; // first_mb_in_slice
    read_ue(&mut bits)?; // slice_type
    read_ue(&mut bits)?; // pic_parameter_set_id
    if separate_colour_plane {
        bits.skip_bits(2)?; // colour_plane_id
    }
    bits.skip_bits(usize::from(log2_max_frame_num))?; // frame_num
    if bits.read_bit()? == 1 {
        Some(Some(bits.read_bit()? == 1))
    } else {
        Some(None)
    }
}

/// `pic_struct` and the `ct_type` values seen (bit `n` for `ct_type` n) of
/// an H.264 picture timing SEI (D.1.3).
fn h264_pic_struct(message: &[u8], layout: PicTimingLayout) -> Option<(u8, u8)> {
    let mut bits = BitReader::new(message);
    if let Some((cpb, dpb)) = layout.delays {
        bits.skip_bits(usize::from(cpb))?; // cpb_removal_delay
        bits.skip_bits(usize::from(dpb))?; // dpb_output_delay
    }
    let pic_struct = u8::try_from(bits.read_bits(4)?).ok()?;
    let clocks = match pic_struct {
        0..=2 => 1,
        3 | 4 | 7 => 2,
        5 | 6 | 8 => 3,
        _ => return Some((pic_struct, 0)),
    };
    let mut ct_types = 0u8;
    for _ in 0..clocks {
        if bits.read_bit()? == 0 {
            continue; // clock_timestamp_flag
        }
        let ct_type = bits.read_bits(2)?;
        ct_types |= 1 << ct_type;
        bits.skip_bits(1 + 5)?; // nuit_field_based_flag, counting_type
        let full = bits.read_bit()? == 1;
        bits.skip_bits(1 + 1 + 8)?; // discontinuity_flag, cnt_dropped_flag, n_frames
        if full {
            bits.skip_bits(6 + 6 + 5)?;
        } else if bits.read_bit()? == 1 {
            bits.skip_bits(6)?; // seconds_value
            if bits.read_bit()? == 1 {
                bits.skip_bits(6)?; // minutes_value
                if bits.read_bit()? == 1 {
                    bits.skip_bits(5)?; // hours_value
                }
            }
        }
        bits.skip_bits(usize::from(layout.time_offset_length))?;
    }
    Some((pic_struct, ct_types))
}

/// Classifies an H.264 picture as FFmpeg's decoder flags a frame
/// interlaced (`h264_select_output_frame`), with two differences. A field
/// picture is always interlaced. A two-field frame (`pic_struct` 3 or 4)
/// with no `ct_type` and no adaptive frame/field macroblocks is undecided,
/// where FFmpeg takes the previous frame's flag (interlaced at the start);
/// it counts as progressive once the track shows a repeated field. As in
/// FFmpeg: without picture timing, a frame with adaptive macroblocks is
/// interlaced and any other frame progressive; with it, a field structure
/// is interlaced, a frame structure and repeated or multiplied frames are
/// progressive, a two-field frame with adaptive macroblocks is interlaced,
/// and for `pic_struct` 0 to 4 a progressive or interlaced `ct_type`
/// decides instead.
fn h264(access: &Access, layout: Option<Layout>, repeats: &mut bool) -> Option<Picture> {
    let slice = access.slice.as_ref()?.as_slice();
    let Some(Layout::H264 {
        frame_mbs_only,
        mbaff,
        log2_max_frame_num,
        separate_colour_plane,
        pic_timing,
    }) = layout
    else {
        return Some(Picture::Unknown);
    };
    if frame_mbs_only {
        return Some(Picture::Progressive);
    }
    let Some(field) = h264_field(slice, log2_max_frame_num, separate_colour_plane) else {
        return Some(Picture::Unknown);
    };
    if let Some(bottom) = field {
        return Some(Picture::Interlaced(Some(!bottom)));
    }
    let timing = pic_timing
        .filter(|layout| layout.pic_struct_present_flag)
        .zip(access.pic_timing.as_ref().map(Kept::as_slice));
    let Some((layout, message)) = timing else {
        return Some(if mbaff {
            Picture::Interlaced(None)
        } else {
            Picture::Progressive
        });
    };
    let Some((pic_struct, ct_types)) = h264_pic_struct(message, layout) else {
        return Some(Picture::Unknown);
    };
    let order = match pic_struct {
        1 | 3 => Some(true),
        2 | 4 => Some(false),
        _ => None,
    };
    if pic_struct <= 4 && ct_types & 3 != 0 {
        return Some(if ct_types & 2 != 0 {
            Picture::Interlaced(order)
        } else {
            Picture::Progressive
        });
    }
    Some(match pic_struct {
        1 | 2 => Picture::Interlaced(order),
        3 | 4 if mbaff => Picture::Interlaced(order),
        3 | 4 => Picture::Ambiguous,
        5 | 6 => {
            *repeats = true;
            Picture::Progressive
        }
        0 | 7 | 8 => Picture::Progressive,
        _ => Picture::Unknown,
    })
}

/// Classifies an HEVC picture by its picture timing SEI's
/// `source_scan_type`, then its `pic_struct`, then the sequence's flags.
fn hevc(access: &Access, layout: Option<Layout>) -> Option<Picture> {
    if !access.hevc_picture {
        return None;
    }
    let Some(Layout::Hevc {
        field_seq,
        frame_field_info,
        progressive_source,
        interlaced_source,
    }) = layout
    else {
        return Some(Picture::Unknown);
    };
    if frame_field_info && let Some(&[byte, ..]) = access.pic_timing.as_ref().map(Kept::as_slice) {
        let pic_struct = byte >> 4;
        let source_scan_type = (byte >> 2) & 3;
        let order = match pic_struct {
            11 => Some(true),
            12 => Some(false),
            _ => None,
        };
        match source_scan_type {
            0 => return Some(Picture::Interlaced(order)),
            1 => return Some(Picture::Progressive),
            _ if matches!(pic_struct, 1 | 2 | 9..=12) => return Some(Picture::Interlaced(order)),
            _ => {}
        }
    }
    Some(if field_seq || (interlaced_source && !progressive_source) {
        Picture::Interlaced(None)
    } else if progressive_source && !interlaced_source {
        Picture::Progressive
    } else {
        Picture::Unknown
    })
}

/// Classifies an MPEG-1 or MPEG-2 picture. A progressive sequence, and an
/// MPEG-1 picture, is progressive; an MPEG-2 field picture, or a frame
/// without `progressive_frame`, is interlaced. `repeat_first_field` is not
/// read: a progressive frame shown with a repeated field is progressive.
fn mpeg(
    access: &Access,
    codec: &Option<Codec>,
    progressive_sequence: Option<bool>,
) -> Option<Picture> {
    if !access.mpeg_picture {
        return None;
    }
    if matches!(codec, Some(Codec::Mpeg1Video)) || progressive_sequence == Some(true) {
        return Some(Picture::Progressive);
    }
    Some(match access.mpeg2 {
        Some((3, true, _)) => Picture::Progressive,
        Some((3, false, top)) => Picture::Interlaced(Some(top)),
        Some((structure, _, _)) => Picture::Interlaced(Some(structure == 1)),
        None => Picture::Unknown,
    })
}

/// Counts the picture whose units `access` holds, if they hold one.
pub(crate) fn finish(track: &mut RawTrack, access: &Access) {
    let codec = &track.codec_name;
    if !matches!(
        codec,
        Some(Codec::H264 | Codec::Hevc | Codec::Mpeg1Video | Codec::Mpeg2Video)
    ) {
        return;
    }
    let state = &mut track.picture_scan;
    if !state.configured {
        state.configured = true;
        if state.layout.is_none()
            && let Some(data) = track.codec_private.as_deref()
            && data.len() <= 1024 * 1024
        {
            state.layout = configured_layout(codec, data);
        }
    }
    let picture = match codec {
        Some(Codec::H264) => h264(access, state.layout, &mut state.repeats),
        Some(Codec::Hevc) => hevc(access, state.layout),
        _ => mpeg(access, codec, state.progressive_sequence),
    };
    let Some(picture) = picture else {
        return;
    };
    state.pictures = state.pictures.saturating_add(1);
    match picture {
        Picture::Progressive => state.progressive = state.progressive.saturating_add(1),
        Picture::Interlaced(order) => {
            state.interlaced = state.interlaced.saturating_add(1);
            if state.top_field_first.is_none() {
                state.top_field_first = order;
            }
        }
        Picture::Ambiguous => state.ambiguous = state.ambiguous.saturating_add(1),
        Picture::Unknown => {}
    }
}

impl ScanState {
    /// The counts the pictures read give, `None` when none was read.
    pub(crate) fn counts(&self) -> Option<crate::PictureScan> {
        if self.pictures == 0 {
            return None;
        }
        let progressive = if self.repeats {
            self.progressive.saturating_add(self.ambiguous)
        } else {
            self.progressive
        };
        Some(crate::PictureScan {
            pictures: self.pictures,
            progressive,
            interlaced: self.interlaced,
            top_field_first: self.top_field_first,
        })
    }
}

/// The field order the pictures show, when they settle it: `progressive`
/// when every picture read is a progressive frame, the interlaced order
/// (`top_first`, `bottom_first`, or `interlaced` when the bitstream does
/// not say which) when some are interlaced and none progressive. `None`
/// leaves the declared order as it is.
pub(crate) fn field_order(scan: &crate::PictureScan) -> Option<&'static str> {
    if scan.pictures > 0 && scan.progressive == scan.pictures {
        Some("progressive")
    } else if scan.interlaced > 0 && scan.progressive == 0 {
        Some(match scan.top_field_first {
            Some(true) => "top_first",
            Some(false) => "bottom_first",
            None => "interlaced",
        })
    } else {
        None
    }
}
