//! The facts a media probe reports about a file: its streams, programs,
//! chapters, attachments, disc titles, tags and a report of how far the probe
//! got, plus a registry of recognized media suffixes and their container
//! families.
//!
//! This crate holds data only. It never opens media and depends on no
//! parser, so code that stores or displays results does not need one.
//!
//! [`AnalysisDetails`] is the root. Every type here serializes with serde,
//! and every struct reads missing fields as their defaults, so a record
//! written by an older version still loads. An `Option` field that is `None`
//! means the fact was not found or not examined, never that it is false or
//! zero; each field says what it means when absent.
//!
//! ```
//! use mediaprobe::{AnalysisDetails, Codec, StreamDetail, StreamKind};
//!
//! let details = AnalysisDetails {
//!     duration_seconds: Some(1325.4),
//!     streams: vec![StreamDetail {
//!         kind: StreamKind::Audio,
//!         codec: Some(Codec::Eac3),
//!         channels: Some(6),
//!         ..Default::default()
//!     }],
//!     ..Default::default()
//! };
//! let audio = details.primary_audio().expect("one audio stream");
//! assert_eq!(audio.codec.as_ref().map(Codec::as_str), Some("eac3"));
//! assert_eq!(details.duration().map(|d| d.as_secs()), Some(1325));
//! ```

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub mod caption;
mod codec;
mod dvd;
pub mod formats;
mod menu;
mod picture;
pub mod warning;

pub use codec::Codec;
pub use dvd::{
    DvdBranchKind, DvdBranchTarget, DvdCompareOperator, DvdComparison, DvdEntryGuard, DvdOperand,
    DvdRegister,
};
pub use menu::{
    DiscMenu, DiscMenuStatus, MenuBackground, MenuButton, MenuColours, MenuHighlight, MenuImage,
    MenuPage, MenuProgramChain, MenuRect, MenuSubpicture, MenuTarget, MenuTargetKind,
};
pub use picture::{ChromaLocation, ChromaSubsampling, HdrFormat, ParseLabelError};

/// The version of the analysis rules that produced a record. Bumped whenever
/// the same file would be described differently, so stored records written
/// by an older version can be recognized and refreshed.
pub const ANALYSIS_REVISION: u32 = DVD_ENTRY_GUARD_REVISION;

/// The first revision whose primary audio summary follows the authored default
/// track rather than the highest channel count or codec rank.
#[cfg(test)]
const AUTHORED_PRIMARY_AUDIO_REVISION: u32 = 2;

/// The first revision that reads Dolby Vision configuration from Matroska track
/// mappings, MP4 `dvwC` boxes and 4-byte records, per track.
#[cfg(test)]
const DOLBY_VISION_RECORD_REVISION: u32 = 3;

/// The first revision that leaves data and other non-media tracks out of the
/// stream list (reporting each as a warning), classifies transport stream
/// types by their registration descriptors, records each stream's container
/// position and id source, and skips non-video codecs when choosing the
/// primary video.
#[cfg(test)]
const STREAM_INVENTORY_REVISION: u32 = 4;

/// The first revision that lists a DVD title whose pre-commands leave it only
/// when a comparison holds, and names those commands.
const DVD_ENTRY_GUARD_REVISION: u32 = 5;

/// Where a fact came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    /// Not recorded.
    #[default]
    Unknown,
    /// Declared by the container.
    Container,
    /// Read from the coded bitstream.
    Bitstream,
    /// Measured from the samples the probe read.
    Observed,
    /// Estimated from other facts, such as size over duration.
    Estimated,
    /// Carried over from a record written before provenance was kept.
    Legacy,
}

/// How a probe ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStatus {
    /// Not recorded.
    #[default]
    Unknown,
    /// Every part the probe meant to read was read.
    Complete,
    /// The probe stopped early or skipped parts; see the warnings.
    Incomplete,
    /// The format is recognized but its contents cannot be described.
    Unsupported,
    /// The media is encrypted.
    Encrypted,
    /// The media is structurally invalid.
    Malformed,
}

/// How far a probe got and what it cost.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProbeReport {
    /// How the probe ended.
    pub status: ProbeStatus,
    /// Bytes read from the source.
    pub bytes_read: u64,
    /// Seeks issued to the source.
    pub seeks: u64,
    /// Wall-clock time the probe took, in milliseconds.
    pub elapsed_ms: u64,
    /// Whether the probe stopped at its read budget or I/O operation limit.
    pub budget_exhausted: bool,
    /// Conditions worth knowing about, in the order they were met.
    pub warnings: Vec<ProbeWarning>,
}

/// The latest persisted attempt, separate from the last successful analysis.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnalysisAttempt {
    /// [`ANALYSIS_REVISION`] at the time of the attempt.
    pub revision: u32,
    /// When the attempt ran, as written by the caller that stored it.
    pub attempted_at: String,
    /// Whether the attempt produced an analysis.
    pub succeeded: bool,
    /// The attempt's probe report.
    pub report: ProbeReport,
    /// Inventory observed by this attempt; it does not replace the saved selection.
    pub disc: Option<DiscMetadata>,
}

/// Physical source ranges read by diagnostics; overlapping reads are merged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiagnosticCoverage {
    /// Offset of the first byte read.
    pub offset: u64,
    /// Number of bytes read from `offset`.
    pub length: u64,
}

/// Header sampling is not a complete-file integrity check and never decodes media.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StructuralDiagnostics {
    /// The diagnostic pass's own report and findings.
    pub report: ProbeReport,
    /// The source's length in bytes.
    pub source_length: u64,
    /// The byte ranges that were read.
    pub coverage: Vec<DiagnosticCoverage>,
    /// Whether `coverage` was cut short at its size limit.
    pub coverage_truncated: bool,
    /// Whether findings past the warning limit were left out.
    pub warnings_truncated: bool,
    /// Container packets inspected.
    pub packets_sampled: u64,
    /// Elementary frame headers inspected.
    pub frame_headers_sampled: u64,
    /// The names of the checks that ran.
    pub checks: Vec<String>,
}

/// One condition a probe met, such as a budget running out or two sources
/// disagreeing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProbeWarning {
    /// The stable code to match on; see [`warning`] for every value.
    pub code: String,
    /// A description for people. Wording may change between versions.
    pub message: String,
    /// The stream it concerns, matching [`StreamMetadata::id`]; `None` when it
    /// concerns the file as a whole. For a track left out of the stream list
    /// it is the container's id for that track, which no stream carries.
    pub stream_id: Option<String>,
    /// The byte offset it concerns; `None` when no single offset applies.
    pub offset: Option<u64>,
    /// For a warning about a track left out of the stream list, the track's
    /// position among every track the container declares, counted the same
    /// way as [`StreamMetadata::container_index`]; `None` otherwise.
    pub container_index: Option<u32>,
    /// For a warning about a track left out of the stream list, the track's
    /// type as the container states it; `None` otherwise, or when the
    /// container states none.
    pub container_track_type: Option<ContainerTrackType>,
    /// For a [`warning::CONTAINER_TRUNCATED`] warning, the structure whose
    /// declared extent runs past the end of the file; `None` otherwise.
    pub declared_extent: Option<DeclaredExtent>,
}

/// A container structure that declares the file reaches further than it
/// does, carried by a [`warning::CONTAINER_TRUNCATED`] warning.
///
/// ```
/// use mediaprobe::{DeclaredExtent, ExtentStructure};
///
/// let extent = DeclaredExtent {
///     structure: ExtentStructure::Mp4TopLevelBox,
///     declared_end: 1_500,
///     file_length: 1_000,
/// };
/// assert_eq!(extent.missing_bytes(), 500);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct DeclaredExtent {
    /// Which structure makes the claim.
    pub structure: ExtentStructure,
    /// The byte offset the structure says the file reaches at least.
    pub declared_end: u64,
    /// The file's length in bytes when it was probed.
    pub file_length: u64,
}

impl DeclaredExtent {
    /// How many bytes the file lacks to reach
    /// [`declared_end`](Self::declared_end).
    #[must_use]
    pub const fn missing_bytes(&self) -> u64 {
        self.declared_end.saturating_sub(self.file_length)
    }
}

/// The container structure behind a [`DeclaredExtent`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ExtentStructure {
    /// A Matroska or WebM `Segment` with a known size.
    MatroskaSegment,
    /// A Matroska `SeekHead` entry for `Cues`, `Tags`, `Attachments` or
    /// `Chapters`. The declared end is the end of the target element's
    /// four-byte ID.
    MatroskaSeekEntry,
    /// An MP4 or QuickTime top-level box, most often `mdat`.
    Mp4TopLevelBox,
    /// An MP4 or QuickTime track's sample table: the chunk offsets (`stco`
    /// or `co64`), samples per chunk (`stsc`) and sample sizes (`stsz`). The
    /// declared end is where the chunk that ends last ends.
    Mp4SampleTable,
    /// The size in an AVI file's `RIFF` header.
    RiffSize,
    /// An AVI `movi` list.
    AviMovi,
    /// An AVI `idx1` index.
    AviIndex,
    /// Not recorded, or a structure this version does not know.
    #[default]
    #[serde(other)]
    Unknown,
}

/// An exact fraction in lowest terms, such as a frame rate of 24000/1001.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rational {
    /// The numerator.
    pub numerator: i64,
    /// The denominator; nonzero in every value this crate builds.
    pub denominator: u64,
}

impl Rational {
    /// Preserve a declared binary floating-point value exactly, when it fits.
    /// `None` for NaN, infinities and values outside the `i64`/`u64` range.
    #[must_use]
    pub fn from_f64(value: f64) -> Option<Self> {
        if !value.is_finite() {
            return None;
        }
        if value == 0.0 {
            return Self::new(0, 1);
        }
        let bits = value.to_bits();
        let encoded_exponent = ((bits >> 52) & 0x7ff) as i32;
        let mut significand = bits & ((1_u64 << 52) - 1);
        let mut exponent = if encoded_exponent == 0 {
            -1074
        } else {
            significand |= 1_u64 << 52;
            encoded_exponent - 1023 - 52
        };
        let zeros = significand.trailing_zeros();
        significand >>= zeros;
        exponent += zeros as i32;
        let (magnitude, denominator) = if exponent >= 0 {
            (
                significand.checked_mul(1_u64.checked_shl(exponent as u32)?)?,
                1,
            )
        } else {
            (significand, 1_u64.checked_shl((-exponent) as u32)?)
        };
        let numerator = i128::from(magnitude) * if value.is_sign_negative() { -1 } else { 1 };
        Self::new(i64::try_from(numerator).ok()?, denominator)
    }

    /// The fraction in lowest terms; `None` when `denominator` is zero.
    #[must_use]
    pub fn new(numerator: i64, denominator: u64) -> Option<Self> {
        if denominator == 0 {
            return None;
        }
        let (mut a, mut b) = (numerator.unsigned_abs(), denominator);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        Some(Self {
            numerator: (i128::from(numerator) / i128::from(a)) as i64,
            denominator: denominator / a,
        })
    }

    /// The value as a float; `None` when `denominator` is zero.
    #[must_use]
    pub fn as_f64(self) -> Option<f64> {
        (self.denominator != 0).then(|| self.numerator as f64 / self.denominator as f64)
    }
}

/// Stream roles the container declares. Each is `None` when the container
/// does not say, which is not the same as `Some(false)`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamDisposition {
    /// Marked as the default stream of its kind.
    pub default: Option<bool>,
    /// Marked as forced (for example foreign-dialogue subtitles).
    pub forced: Option<bool>,
    /// Marked as being in the original language.
    pub original: Option<bool>,
    /// Marked as commentary.
    pub commentary: Option<bool>,
    /// Marked for the hearing impaired.
    pub hearing_impaired: Option<bool>,
    /// Marked for the visually impaired.
    pub visual_impaired: Option<bool>,
    /// An attached picture, such as cover art, rather than a video.
    pub attached_picture: Option<bool>,
    /// A still image rather than a moving picture.
    pub still_image: Option<bool>,
}

/// Color description of a video stream, using the ITU-T H.273 code points.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorMetadata {
    /// ColourPrimaries code point (for example 1 for BT.709, 9 for BT.2020);
    /// `None` when unspecified.
    pub primaries: Option<u32>,
    /// TransferCharacteristics code point (for example 16 for PQ, 18 for
    /// HLG); `None` when unspecified.
    pub transfer: Option<u32>,
    /// MatrixCoefficients code point; `None` when unspecified.
    pub matrix: Option<u32>,
    /// Whether samples use the full range; `None` when unspecified.
    pub full_range: Option<bool>,
    /// Where the color description came from.
    pub provenance: Provenance,
    /// Mastering display color volume; `None` when not signaled.
    pub mastering_display: Option<MasteringDisplay>,
    /// Content light levels; `None` when not signaled.
    pub content_light: Option<ContentLight>,
}

/// Mastering display color volume (SMPTE ST 2086). Chromaticities are CIE
/// 1931 xy coordinates; luminance is in candelas per square metre. A field is
/// `None` when the source left it out or gave an invalid value.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MasteringDisplay {
    /// Red primary, x.
    pub red_x: Option<f64>,
    /// Red primary, y.
    pub red_y: Option<f64>,
    /// Green primary, x.
    pub green_x: Option<f64>,
    /// Green primary, y.
    pub green_y: Option<f64>,
    /// Blue primary, x.
    pub blue_x: Option<f64>,
    /// Blue primary, y.
    pub blue_y: Option<f64>,
    /// White point, x.
    pub white_x: Option<f64>,
    /// White point, y.
    pub white_y: Option<f64>,
    /// Minimum display luminance.
    pub min_luminance: Option<f64>,
    /// Maximum display luminance.
    pub max_luminance: Option<f64>,
}

/// Content light levels (CTA-861.3), in candelas per square metre.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContentLight {
    /// Maximum content light level; `None` when not signaled.
    pub max_cll: Option<u32>,
    /// Maximum frame-average light level; `None` when not signaled.
    pub max_fall: Option<u32>,
}

/// A Dolby Vision configuration record. A field is `None` when the record
/// does not carry it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DolbyVision {
    /// Dolby Vision profile number.
    pub profile: Option<u8>,
    /// Dolby Vision level number.
    pub level: Option<u8>,
    /// Base-layer signal compatibility id.
    pub base_layer_compatibility_id: Option<u8>,
    /// Whether a reference processing unit is present.
    pub rpu_present: Option<bool>,
    /// Whether an enhancement layer is present.
    pub enhancement_layer_present: Option<bool>,
    /// Whether a base layer is present.
    pub base_layer_present: Option<bool>,
}

/// The high-dynamic-range signals a video stream carries. Each flag is
/// `None` when the probe could not tell; use [`StreamDetail::hdr_format`] for
/// the single strongest format.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HdrCapabilities {
    /// A Dolby Vision configuration is present.
    pub dolby_vision: Option<bool>,
    /// HDR10+ dynamic metadata is present. `Some(true)` when found; never
    /// `Some(false)`, because only a sample of frames is read. Read it with
    /// [`hdr10plus_examined`](Self::hdr10plus_examined).
    pub hdr10plus: Option<bool>,
    /// Whether the probe read any of this stream's coded frames looking for
    /// HDR10+ metadata. With `hdr10plus` unset, `true` means the frames read
    /// carried none (frames past the sample were not read) and `false` means
    /// the stream was not examined at all, for example at the `Identify`
    /// probe depth. Always `true` when `hdr10plus` is `Some(true)`.
    pub hdr10plus_examined: bool,
    /// The stream meets HDR10: PQ transfer, 10-bit or deeper, and BT.2020
    /// primaries or mastering display metadata.
    pub hdr10: Option<bool>,
    /// The transfer is hybrid log-gamma.
    pub hlg: Option<bool>,
    /// The transfer is PQ (SMPTE ST 2084).
    pub pq: Option<bool>,
    /// The Dolby Vision configuration record, when present.
    pub dovi: Option<DolbyVision>,
}

/// Everything known about one stream beyond its codec and basic shape.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamMetadata {
    /// The stream's identifier, unique within its file: the container's track
    /// number or packet identifier when it has one, else its position.
    /// [`id_source`](Self::id_source) says which.
    pub id: Option<String>,
    /// Where [`id`](Self::id) came from; `None` in records written before
    /// this field existed.
    pub id_source: Option<StreamIdSource>,
    /// The stream's position, counting from zero, among every track the
    /// container declares in file order, including tracks this crate leaves
    /// out of the stream list (each reported as a
    /// [`warning::STREAM_NOT_REPORTED`] or
    /// [`warning::CHAPTER_TEXT_STREAM_NOT_REPORTED`] warning). Set for
    /// Matroska (`TrackEntry` order), MP4 and QuickTime (`trak` order) and
    /// MPEG transport streams (program map order); `None` for other formats.
    pub container_index: Option<u32>,
    /// The program the stream belongs to, for containers with programs
    /// (MPEG transport streams); `None` elsewhere.
    pub program_id: Option<u32>,
    /// The language tag as the container wrote it; `None` when absent.
    pub original_language: Option<String>,
    /// Where the language came from.
    pub language_provenance: Provenance,
    /// Roles the container declares.
    pub disposition: StreamDisposition,
    /// The stream's own duration; `None` when the container states none.
    pub duration_seconds: Option<f64>,
    /// Bitrate in bits per second; `None` when neither declared nor measured.
    pub bitrate_bps: Option<u64>,
    /// Where `bitrate_bps` came from.
    pub bitrate_provenance: Provenance,
    /// Bitrate estimated from size over duration; `None` when not estimated.
    pub estimated_bitrate_bps: Option<u64>,
    /// Audio sample rate in hertz; `None` when unknown.
    pub sample_rate: Option<u32>,
    /// Encoded PCM representation (for example s24le), not a decoder's output format.
    /// Compressed streams without a declared sample representation remain unknown.
    pub sample_format: Option<String>,
    /// Bits per audio sample; `None` when unknown.
    pub sample_bit_depth: Option<u32>,
    /// Audio channel layout in ffprobe's naming (for example `5.1(side)`);
    /// `None` when unknown.
    pub channel_layout: Option<String>,
    /// Picture pixel format in ffprobe's naming (for example `yuv420p10le`);
    /// `None` when unknown.
    pub pixel_format: Option<String>,
    /// Codec profile name (for example `High` or `Main 10`); `None` when unknown.
    pub profile: Option<String>,
    /// The object-based audio the audio payload read carries: Dolby Atmos
    /// in E-AC-3 (joint object coding) or TrueHD, or DTS:X (IMAX included)
    /// in DTS-HD. `None` when none was found, which includes a track whose
    /// payload was not read (an [`Identify`](crate::ProbeDepth::Identify)
    /// probe, an encrypted track, or one whose frames the probe did not
    /// reach) and every non-audio track.
    pub object_audio: Option<ObjectAudio>,
    /// Codec level as the bitstream codes it; `None` when unknown.
    pub level: Option<u32>,
    /// Bits per picture sample; `None` when unknown.
    pub bit_depth: Option<i32>,
    /// `progressive`, `interlaced`, `top_first` or `bottom_first`; `None`
    /// when unknown.
    ///
    /// For H.264, HEVC and MPEG-1/2 video, the pictures read
    /// ([`picture_scan`](Self::picture_scan)) overrule what the sequence
    /// header or container declares when they settle it: `progressive` when
    /// every picture read is a progressive frame, the interlaced order when
    /// some are interlaced and none progressive. Otherwise, and when no
    /// picture was read, this is the declared order. So an H.264 sequence
    /// that allows field coding but codes progressive frames, and
    /// soft-telecined MPEG-2, read `progressive`.
    pub field_order: Option<String>,
    /// How the coded pictures the probe read are scanned, for H.264, HEVC
    /// and MPEG-1/2 video; `None` when no picture was read. The probe reads
    /// the pictures at the start of the track it already reads for other
    /// facts (in Matroska, the first 16 video blocks), so this is a sample.
    pub picture_scan: Option<PictureScan>,
    /// An explicit stereoscopic container declaration. False means not detected.
    pub is_3d: bool,
    /// Sample (pixel) aspect ratio; `None` when unknown or unspecified.
    pub sample_aspect_ratio: Option<Rational>,
    /// Display aspect ratio; `None` when unknown.
    pub display_aspect_ratio: Option<Rational>,
    /// Display rotation in degrees, counter-clockwise and in [-180, 180), as
    /// a display matrix states it: a picture to be turned a quarter clockwise
    /// for display reads -90. `None` when none is declared.
    pub rotation_degrees: Option<f64>,
    /// Frame rate the container or bitstream declares; `None` when none.
    pub declared_frame_rate: Option<Rational>,
    /// Frame rate measured from timestamps; `None` when not measured.
    pub observed_frame_rate: Option<Rational>,
    /// Whether frame timing varies; `None` when not measured.
    pub variable_frame_rate: Option<bool>,
    /// Color description.
    pub color: ColorMetadata,
    /// High-dynamic-range signals.
    pub hdr: HdrCapabilities,
    /// Picture width declared by the codec configuration (for example an H.264
    /// or HEVC parameter set), independent of the container's track header.
    pub configured_width: Option<i32>,
    /// Picture height declared by the codec configuration.
    pub configured_height: Option<i32>,
    /// The parser's single frame-rate figure for a video stream: the
    /// container's rate, or the codec configuration's timing when the
    /// container states none. Unlike the rationals above it is never derived
    /// from disc navigation.
    pub nominal_frame_rate_fps: Option<f64>,
    /// Chroma subsampling, from the bitstream or the container; `None` when
    /// neither states it or the picture is RGB.
    #[serde(deserialize_with = "picture::lenient_label")]
    pub chroma_subsampling: Option<ChromaSubsampling>,
    /// Chroma sample location, only where the bitstream or container states
    /// it; `None` otherwise, including where a codec implies one by default.
    #[serde(deserialize_with = "picture::lenient_label")]
    pub chroma_location: Option<ChromaLocation>,
    /// Text tags the container attaches to this stream, such as a title,
    /// handler name or encoder. Keys keep the container's own spelling and
    /// case, so the same idea may be `title` in one format and `TITLE` or
    /// `©nam` in another. Values that are binary or not UTF-8 are left out.
    /// Empty when the container has none or the parser does not read them.
    pub tags: BTreeMap<String, String>,
}

/// Object-based audio a track carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ObjectAudio {
    /// Dolby Atmos: E-AC-3 with joint object coding, or TrueHD with Atmos
    /// substreams.
    DolbyAtmos,
    /// DTS:X, IMAX Enhanced DTS:X included, in a DTS-HD stream.
    DtsX,
}

/// The scan of the coded pictures a probe read from one video track.
///
/// Each picture is progressive, interlaced, or undecided
/// ([`undecided`](Self::undecided)): the bitstream left it open, or the
/// picture could not be read. H.264 is read from each picture's slice
/// header and picture timing SEI as FFmpeg's decoder flags a frame
/// interlaced, except that a two-field frame (`pic_struct` 3 or 4) with no
/// `ct_type` and no adaptive frame/field macroblocks is undecided, and
/// counts as progressive once the track shows a repeated field (3:2
/// pulldown). HEVC is read from picture timing SEI (`source_scan_type`,
/// `pic_struct`), else the sequence's `field_seq_flag` and source flags.
/// MPEG-2 is read from each picture coding extension: a frame with
/// `progressive_frame` set is progressive whatever its repeated fields, so
/// soft telecine is progressive; MPEG-1 and a progressive sequence are
/// progressive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct PictureScan {
    /// Pictures read.
    pub pictures: u32,
    /// Pictures that are progressive frames.
    pub progressive: u32,
    /// Pictures that are fields, or frames of two interlaced fields.
    pub interlaced: u32,
    /// Whether the first interlaced picture that says shows its top field
    /// first; `None` when none says.
    pub top_field_first: Option<bool>,
}

impl PictureScan {
    /// Pictures read that are neither progressive nor interlaced.
    pub fn undecided(&self) -> u32 {
        self.pictures
            .saturating_sub(self.progressive)
            .saturating_sub(self.interlaced)
    }
}

/// Where a stream's [`id`](StreamMetadata::id) came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StreamIdSource {
    /// The container's own identifier: a Matroska track number, an MP4
    /// track id, a transport stream packet identifier (decimal), an MPEG
    /// program stream id (hex) or the format's stream number.
    Container,
    /// The stream's position in the stream list, because the container gave
    /// it no identifier.
    Position,
}

/// A track type as the container itself states it, for a track the crate
/// does not report as a stream.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "container", content = "value", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ContainerTrackType {
    /// A Matroska `TrackType` number, for example 18 for buttons or 33 for
    /// metadata.
    MatroskaTrackType(u64),
    /// An MP4 or QuickTime handler type (`hdlr`), as four characters, for
    /// example `tmcd` or `meta`. Bytes outside printable ASCII are written
    /// as `?`.
    Mp4Handler(String),
    /// An MPEG transport stream `stream_type` from the program map.
    TsStreamType(u8),
}

/// The kind of media a stream carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    /// Pictures, including attached cover art.
    #[default]
    Video,
    /// Sound.
    Audio,
    /// Subtitles, captions and other timed text or graphics.
    Subtitle,
}

/// One stream of a file or disc title.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamDetail {
    /// The kind of media.
    pub kind: StreamKind,
    /// The codec; `None` when the container identifies none.
    pub codec: Option<Codec>,
    /// Picture width in pixels from the container; `None` when it states
    /// none. See [`picture_size`](Self::picture_size) for a fallback.
    pub width: Option<i32>,
    /// Picture height in pixels from the container; `None` when it states none.
    pub height: Option<i32>,
    /// Audio channel count; `None` when unknown.
    pub channels: Option<i32>,
    /// Language tag, as ISO 639 or BCP 47; `None` when absent.
    pub language: Option<String>,
    /// The stream's title; `None` when absent.
    pub name: Option<String>,
    /// Everything else known about the stream.
    pub metadata: StreamMetadata,
}

impl StreamDetail {
    /// Picture size: the container's dimensions, each falling back to the
    /// codec configuration's. Either half is `None` when neither states it.
    #[must_use]
    pub fn picture_size(&self) -> (Option<i32>, Option<i32>) {
        (
            self.width.or(self.metadata.configured_width),
            self.height.or(self.metadata.configured_height),
        )
    }

    /// The strongest HDR format the stream signals, in the precedence
    /// Dolby Vision, HDR10+, HDR10, HLG; `None` for standard dynamic range
    /// or when the probe could not tell.
    #[must_use]
    pub fn hdr_format(&self) -> Option<HdrFormat> {
        let hdr = &self.metadata.hdr;
        if hdr.dolby_vision == Some(true) {
            Some(HdrFormat::DolbyVision)
        } else if hdr.hdr10plus == Some(true) {
            Some(HdrFormat::Hdr10Plus)
        } else if hdr.hdr10 == Some(true) {
            Some(HdrFormat::Hdr10)
        } else if hdr.hlg == Some(true) {
            Some(HdrFormat::Hlg)
        } else {
            None
        }
    }

    /// Whether the container marks the stream as the default of its kind.
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.metadata.disposition.default == Some(true)
    }

    /// Whether the stream is commentary: marked so by the container, or
    /// titled with the word "commentary" in any case.
    #[must_use]
    pub fn is_commentary(&self) -> bool {
        AudioCandidate::new(
            false,
            self.metadata.disposition.commentary == Some(true),
            self.name.as_deref(),
        )
        .is_commentary()
    }

    /// The facts [`primary_audio_position`] reads from this stream, for
    /// choosing among audio streams the caller has filtered itself.
    #[must_use]
    pub fn audio_candidate(&self) -> AudioCandidate<'_> {
        AudioCandidate::new(
            self.is_default(),
            self.metadata.disposition.commentary == Some(true),
            self.name.as_deref(),
        )
    }
}

/// The facts [`primary_audio_position`] reads from one audio stream, for
/// callers that hold their audio streams in their own types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioCandidate<'a> {
    /// Marked as the default audio.
    pub default: bool,
    /// Marked as commentary.
    pub commentary: bool,
    /// The stream's title, if any.
    pub title: Option<&'a str>,
}

impl<'a> AudioCandidate<'a> {
    /// Collects one stream's facts.
    #[must_use]
    pub const fn new(default: bool, commentary: bool, title: Option<&'a str>) -> Self {
        Self {
            default,
            commentary,
            title,
        }
    }

    fn is_commentary(&self) -> bool {
        self.commentary
            || self.title.is_some_and(|title| {
                title
                    .split(|ch: char| !ch.is_alphanumeric())
                    .any(|word| word.eq_ignore_ascii_case("commentary"))
            })
    }
}

/// The position of the primary audio among `candidates`, given in file
/// order: the first default stream that is not commentary, else the first
/// stream that is not commentary. Channel count and codec never override the
/// authored default. `None` when every candidate is commentary or there are
/// none.
///
/// [`AnalysisDetails::primary_audio`] applies this to a file's audio; use this
/// form when the streams live in another type.
///
/// ```
/// use mediaprobe::{primary_audio_position, AudioCandidate};
///
/// let streams = [
///     AudioCandidate::new(true, false, Some("Director's Commentary")),
///     AudioCandidate::new(false, false, Some("Main")),
/// ];
/// assert_eq!(primary_audio_position(streams), Some(1));
/// ```
#[must_use]
pub fn primary_audio_position<'a>(
    candidates: impl IntoIterator<Item = AudioCandidate<'a>>,
) -> Option<usize> {
    candidates
        .into_iter()
        .enumerate()
        .filter(|(_, candidate)| !candidate.is_commentary())
        .min_by_key(|(index, candidate)| (!candidate.default, *index))
        .map(|(index, _)| index)
}

/// A chapter marker.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Chapter {
    /// The chapter's identifier within its file or title.
    pub id: String,
    /// The chapter's title; `None` when it has none.
    pub title: Option<String>,
    /// Start time in seconds.
    pub start_seconds: f64,
    /// End time in seconds; `None` when the container states none.
    pub end_seconds: Option<f64>,
}

/// A file attached to the container: a Matroska attachment such as a font or
/// cover, or an MP4/QuickTime cover picture (`covr`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Attachment {
    /// The attachment's identifier within its file: the Matroska FileUID, or
    /// the cover's position among the file's MP4 cover pictures.
    pub id: String,
    /// The attached file's name; `None` when absent.
    pub name: Option<String>,
    /// The attached file's media type; `None` when absent. For an MP4 cover
    /// it comes from the item's data type, else from the picture's first
    /// bytes.
    pub media_type: Option<String>,
    /// The attached file's size in bytes.
    pub size_bytes: u64,
    /// Where the attached file's bytes start in the file; `None` when the
    /// probe did not establish it.
    pub data_offset: Option<u64>,
}

/// A closed-caption service carried inside a video stream.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptionService {
    /// The id of the video stream that carries it.
    pub stream_id: String,
    /// The caption standard; see [`caption`] for every value.
    pub standard: String,
    /// The channel or service number; `None` when not stated.
    pub service_number: Option<u8>,
    /// The service's language; `None` when not stated.
    pub language: Option<String>,
}

/// A program of a multi-program container (MPEG transport streams).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Program {
    /// The program number.
    pub id: u32,
    /// The program's name; `None` when absent.
    pub name: Option<String>,
    /// Ids of the streams in the program.
    pub stream_ids: Vec<String>,
    /// The program's duration; `None` when not measured.
    pub duration_seconds: Option<f64>,
}

/// One clip a disc title plays.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscSegment {
    /// The clip's path inside the disc image.
    pub path: String,
    /// Where playback of the clip starts, in seconds.
    pub in_seconds: f64,
    /// Where playback of the clip ends, in seconds.
    pub out_seconds: f64,
    /// The camera angle this segment belongs to.
    pub angle: u32,
    /// The clip's sequence id, for formats that number them; `None` elsewhere.
    /// On Blu-ray it is the play item's system time clock id, which names a
    /// clock sequence in the clip information.
    pub sequence_id: Option<u8>,
    /// Where a DVD cell lies in its title set and how it joins the cell
    /// before it; `None` for other disc formats.
    pub dvd_cell: Option<DvdCell>,
}

/// A DVD cell's place in its title set's title video files (`VTS_nn_1.VOB`
/// onward, taken as one and counted in 2048-byte sectors), and its
/// presentation times.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct DvdCell {
    /// The cell's first sector.
    pub first_sector: u32,
    /// The cell's last sector.
    pub last_sector: u32,
    /// The first sector of the cell's last video object unit: its
    /// navigation pack.
    pub last_unit_sector: u32,
    /// The video object the program chain's cell position table names; 0
    /// when it has none.
    pub vob_id: u16,
    /// The cell number in that video object; 0 when the table has none.
    pub cell_id: u8,
    /// The cell plays on from the cell before it without a pause.
    pub seamless: bool,
    /// The cell's timestamps do not continue those of the cell before it.
    pub stc_discontinuity: bool,
    /// The presentation start of the cell's first video object unit and
    /// the end of its last, on the 90 kHz clock, as their navigation packs
    /// state them. `None` when the packs were not read (a title not
    /// inspected) or do not name the sectors they are in.
    pub start_90k: Option<u32>,
    /// See [`Self::start_90k`].
    pub end_90k: Option<u32>,
}

/// One stream a Blu-ray playlist offers for a play item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscTableStream {
    /// The packet id that carries the stream; `None` when the entry does not
    /// state one.
    pub pid: Option<u16>,
    /// The playlist's coding type byte, kept so a caller can tell coding
    /// types this crate does not name.
    pub coding_type: u8,
    /// The codec the coding type names; `None` for a coding type this crate
    /// does not recognize.
    pub codec: Option<String>,
    /// The language the playlist states, as a lower-case ISO 639-2 code;
    /// `None` when absent, undetermined or not a language code.
    pub language: Option<String>,
    /// The subpath that carries the stream; `None` for a stream of the play
    /// item's own clip.
    pub subpath: Option<u8>,
}

/// The streams a Blu-ray playlist offers for a play item, in the order a
/// player numbers them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscStreamTable {
    /// Primary video streams.
    pub video: Vec<DiscTableStream>,
    /// Primary audio streams.
    pub audio: Vec<DiscTableStream>,
    /// Presentation graphics (subtitle) streams.
    pub subtitles: Vec<DiscTableStream>,
    /// Interactive graphics (menu) streams.
    pub menus: Vec<DiscTableStream>,
    /// How many secondary audio streams the table declares.
    pub secondary_audio_count: u8,
    /// How many secondary video streams the table declares.
    pub secondary_video_count: u8,
    /// How many picture-in-picture subtitle streams the table declares.
    pub pip_subtitle_count: u8,
}

/// How a Blu-ray playlist plays one of its clips. Entry `n` describes
/// [`DiscTitle::segments`]`[n]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscPlayItem {
    /// How the item joins the one before it: `1` is a plain cut, `5` and `6`
    /// are seamless joins.
    pub connection_condition: u8,
    /// The index in [`DiscTitle::stream_tables`] of the item's stream table;
    /// `None` when the item has none.
    pub stream_table: Option<u32>,
    /// The item's IN time, the playlist's raw value in 45 kHz ticks.
    pub in_time_45k: u32,
    /// The item's OUT time, the playlist's raw value in 45 kHz ticks.
    pub out_time_45k: u32,
    /// Where the item's bytes start in its clip file: whole 192-byte source
    /// packets, from the last video access point at or before IN (or the
    /// clock sequence's first packet); `None` when no range is established.
    pub byte_offset: Option<u64>,
    /// How many bytes the item plays, up to but not including the first video
    /// access point at or after OUT (or the clock sequence's end); a multiple
    /// of 192; `None` when no range is established.
    pub byte_length: Option<u64>,
    /// The index in the clip's [`DiscClip::programs`] of the program the byte
    /// range starts in; `None` when no range is established.
    pub program: Option<u32>,
    /// Whether the byte range runs into a later program of the clip; `None`
    /// when no range is established.
    pub crosses_programs: Option<bool>,
}

/// A path a Blu-ray playlist plays beside its main clips.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscSubpath {
    /// The subpath type byte: `5` is streams kept outside the main clips,
    /// `7` is picture-in-picture inside them.
    pub kind: u8,
    /// The clips the subpath plays, in order.
    pub clips: Vec<String>,
}

/// One entry a Blu-ray playlist's extension data lists, by its two
/// identifiers. Only that the entry is present is reported, not what it
/// holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscExtensionEntry {
    /// The entry's first identifier.
    pub id1: u16,
    /// The entry's second identifier.
    pub id2: u16,
}

/// One elementary stream a Blu-ray clip's information file declares.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscClipStream {
    /// The packet id that carries the stream.
    pub pid: u16,
    /// The clip information's coding type byte, the same numbering as
    /// [`DiscTableStream::coding_type`].
    pub coding_type: u8,
    /// The codec the coding type names; `None` for a coding type this crate
    /// does not recognize.
    pub codec: Option<String>,
    /// The raw high nibble of the first attribute byte: the audio format
    /// (channel layout) code, or the video format code; `None` for other
    /// streams and for video coding types without an agreed layout.
    pub format_code: Option<u8>,
    /// The raw low nibble of that byte: the audio sampling rate code, or the
    /// video frame rate code; `None` where `format_code` is `None`.
    pub rate_code: Option<u8>,
    /// Audio channels the format code names: `1` for mono, `2` for stereo;
    /// `None` for multi-channel, combined and reserved codes.
    pub channels: Option<u8>,
    /// Audio sampling rate in hertz the rate code names; `None` for combined
    /// and reserved codes.
    pub sample_rate: Option<u32>,
}

/// The streams a Blu-ray clip declares from one source packet on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscClipProgram {
    /// The source packet, counted from the start of the clip, where the
    /// program begins; it lasts until the next program's start.
    pub start_packet: u32,
    /// The declared streams, in the clip information's order.
    pub streams: Vec<DiscClipStream>,
}

/// The streams a Blu-ray clip declares in its clip information file.
///
/// A clip is listed once per disc, however many play items and titles play
/// it, so its streams are not repeated per play item. A play item's clip is
/// the entry whose `path` equals that item's [`DiscSegment::path`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscClip {
    /// The clip's path inside the disc, as [`DiscSegment::path`] spells it.
    pub path: String,
    /// The clip's programs, in packet order.
    pub programs: Vec<DiscClipProgram>,
    /// Packet ids, at most 4096, in the order the first program map table
    /// read from the earliest inspected play item's bytes lists them; empty
    /// when no title playing the clip was inspected.
    pub pmt_order: Vec<u16>,
}

/// What a Blu-ray index entry starts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscIndexEntry {
    /// The movie object the entry runs; `None` when it runs none.
    pub movie_object: Option<u16>,
    /// The Java object the entry runs, by its five-digit name; `None` when
    /// it runs none.
    pub java_object: Option<String>,
    /// Whether the entry is marked interactive rather than a plain movie.
    pub interactive: bool,
}

/// What one Blu-ray movie object can start, read from the commands that
/// name their target outright. The commands are not run: a target listed
/// here is one the object holds, whatever condition guards it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscMovieObject {
    /// The playlists its play commands name, by playlist number, in command
    /// order with repeats left out.
    pub playlists: Vec<u32>,
    /// The index titles its jump and call commands name, in command order
    /// with repeats left out: `0` is the top menu, `0xffff` first play.
    pub titles: Vec<u32>,
    /// The movie objects its jump and call commands name, in command order
    /// with repeats left out.
    pub objects: Vec<u32>,
    /// Whether a play, jump or call command takes its target from a
    /// register, so the lists above are not everything it can start.
    pub computed_targets: bool,
}

/// The index of a Blu-ray disc: what the disc starts with and its titles.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscIndex {
    /// What plays when the disc is inserted; `None` when the index names
    /// nothing.
    pub first_play: Option<DiscIndexEntry>,
    /// The top menu; `None` when the index names none.
    pub top_menu: Option<DiscIndexEntry>,
    /// The disc's numbered titles, title 1 first.
    pub titles: Vec<DiscIndexEntry>,
}

/// A playable title on a disc.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscTitle {
    /// The title's identifier, such as a playlist number.
    pub id: String,
    /// Other identifiers that name the same title: titles that play the same
    /// clips, times, joins, stream tables, subpaths, angles, chapters and
    /// extension data as this one. Titles that differ in any of these are
    /// listed separately.
    pub aliases: Vec<String>,
    /// The title's duration; `None` when unknown.
    pub duration_seconds: Option<f64>,
    /// The number of camera angles.
    pub angle_count: u32,
    /// The clips the title plays, in order.
    pub segments: Vec<DiscSegment>,
    /// How a Blu-ray playlist plays each segment, one entry per segment;
    /// empty for other disc formats.
    pub play_items: Vec<DiscPlayItem>,
    /// The distinct stream tables the play items use.
    pub stream_tables: Vec<DiscStreamTable>,
    /// The paths a Blu-ray playlist plays beside its main clips.
    pub subpaths: Vec<DiscSubpath>,
    /// The entries a Blu-ray playlist's extension data lists, in the order
    /// it lists them; empty when it has none and for other disc formats.
    pub extension_data: Vec<DiscExtensionEntry>,
    /// Whether the playlist names extension data that does not fit its bounds, so none is listed.
    pub extension_data_unreadable: bool,
    /// The title's chapters.
    pub chapters: Vec<Chapter>,
    /// The title's streams.
    pub streams: Vec<StreamDetail>,
    /// A DVD title's subpicture palette: the 16 colours its program chains
    /// declare, each `0x00YYCrCb`; empty for other disc formats.
    pub subpicture_palette: Vec<u32>,
    /// The report for inspecting this title.
    pub report: ProbeReport,
    /// A title made from one play item of a Blu-ray playlist rather than
    /// read from a playlist of its own; `None` for every title the disc
    /// lists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part_of: Option<DiscTitlePart>,
    /// The conditional commands that can keep a DVD title from starting, in
    /// the order it runs them before its first cell. They change neither the
    /// cells the title plays nor their order. Empty when it has none, when
    /// its report says it is unsupported, and for other disc formats.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dvd_entry_guards: Vec<DvdEntryGuard>,
}

/// Where a title made from one play item of a Blu-ray playlist comes from.
///
/// Such a title is listed when a playlist plays two or more items and the
/// item is a single clip range the playlist plays once, at one angle, that
/// no playlist of its own plays alone. Its id is the playlist's id, a dot
/// and the item's number from 1, as in `00001.2`: no playlist's id holds a
/// dot. It plays the item's clip range with the item's stream table and
/// join, the chapters whose marks lie in the item, starting from zero, and
/// those of the playlist's subpaths it can be said to play: one that plays
/// the same single clip throughout, or the item's own clip of one that
/// plays a clip per item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscTitlePart {
    /// The playlist's title id.
    pub title_id: String,
    /// The play item, from 0.
    pub item: u32,
}

/// A saved mapping from a disc title to the episodes it holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscEpisodeMapping {
    /// The disc title's id.
    pub disc_title_id: String,
    /// The caller's identifiers for the episodes the title holds.
    pub episode_ids: Vec<String>,
}

/// Which disc title to describe, and any saved episode mappings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscSelection {
    /// The title to describe; `None` lets the probe choose the main title.
    pub title_id: Option<String>,
    /// Saved title-to-episode mappings to check against the disc.
    pub episode_mappings: Vec<DiscEpisodeMapping>,
}

/// What a disc image holds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscMetadata {
    /// The disc type, for example `dvd`, `bluray` or `uhd_bluray`.
    pub disc_type: String,
    /// The image's filesystem, for example `udf`.
    pub filesystem: String,
    /// The volume label; `None` when absent.
    pub volume_label: Option<String>,
    /// A Blu-ray disc's index; `None` for other formats and when the index
    /// is missing or cannot be read.
    pub index: Option<DiscIndex>,
    /// A Blu-ray disc's movie objects, in the order [`DiscIndexEntry`]
    /// numbers them; empty for other formats and when `MovieObject.bdmv` is
    /// missing or cannot be read.
    pub movie_objects: Vec<DiscMovieObject>,
    /// The streams each Blu-ray clip a title plays declares, one entry per
    /// clip, ordered by path. Kept on the disc rather than on each title or
    /// play item because clips repeat across both. A clip that is missing,
    /// or whose clip information is missing or cannot be read, is not
    /// listed; empty for other formats.
    pub clips: Vec<DiscClip>,
    /// Every playable title found.
    pub titles: Vec<DiscTitle>,
    /// The title the analysis describes; `None` when none is selected.
    pub selected_title_id: Option<String>,
    /// Whether the probe chose the title rather than the caller.
    pub automatic_selection: bool,
    /// The selection the caller asked for.
    pub selection: DiscSelection,
}

/// Everything a probe found in one file or disc image.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnalysisDetails {
    /// [`ANALYSIS_REVISION`] of the rules that produced this record.
    pub revision: u32,
    /// Container family the parser recognized, for example `matroska`, `mp4`
    /// or `iso` for a disc image.
    pub container_format: Option<String>,
    /// The file's duration in seconds; `None` when it could not be found.
    pub duration_seconds: Option<f64>,
    /// Where the duration came from.
    pub duration_provenance: Provenance,
    /// The file's overall bitrate; `None` when unknown.
    pub overall_bitrate_bps: Option<u64>,
    /// The id of the main video stream; `None` when there is none.
    pub selected_video_id: Option<String>,
    /// The program of the main video stream; `None` outside multi-program
    /// containers.
    pub selected_program_id: Option<u32>,
    /// Every stream, in file order.
    pub streams: Vec<StreamDetail>,
    /// Programs, for multi-program containers.
    pub programs: Vec<Program>,
    /// Chapter markers.
    pub chapters: Vec<Chapter>,
    /// Chapter count in the convention ffprobe reports. Containers whose
    /// chapter markers are counted without being listed in `chapters` still
    /// report a count; `None` means the container was not examined for them.
    pub chapter_count: Option<u32>,
    /// Attached files.
    pub attachments: Vec<Attachment>,
    /// Closed-caption services found inside video streams.
    pub caption_services: Vec<CaptionService>,
    /// Disc inventory, for disc images; `None` for other files.
    pub disc: Option<DiscMetadata>,
    /// How far the probe got.
    pub report: ProbeReport,
    /// Text tags the container attaches to the file as a whole, such as a
    /// title, encoder or creation time. Keys keep the container's own
    /// spelling and case. Values that are binary or not UTF-8 are left out.
    /// Empty when the container has none or the parser does not read them.
    pub tags: BTreeMap<String, String>,
}

impl AnalysisDetails {
    /// The stream the parser selected as the primary picture; `None` when
    /// the file has no video, or only cover art.
    #[must_use]
    pub fn selected_video(&self) -> Option<&StreamDetail> {
        let id = self.selected_video_id.as_ref()?;
        let mut matches = self.streams.iter().filter(|stream| {
            stream.kind == StreamKind::Video && stream.metadata.id.as_ref() == Some(id)
        });
        let first = matches.next()?;
        if matches.next().is_none() {
            return Some(first);
        }
        // A damaged file can give two video streams one id. The selection
        // was the first stream that is a real picture, so the same test
        // finds it again among the streams sharing the id.
        let videos = self.video_streams().count();
        self.streams
            .iter()
            .filter(|stream| {
                stream.kind == StreamKind::Video && stream.metadata.id.as_ref() == Some(id)
            })
            .find(|stream| {
                let disposition = &stream.metadata.disposition;
                if disposition.attached_picture == Some(true)
                    || disposition.still_image == Some(true)
                {
                    return false;
                }
                videos == 1
                    || disposition.attached_picture == Some(false)
                    || disposition.still_image == Some(false)
                    || !matches!(stream.codec, Some(Codec::Mjpeg | Codec::Png | Codec::Gif))
            })
            .or(Some(first))
    }

    /// Streams of one kind that belong to the selected program, in file order.
    /// Every stream qualifies when no program is selected.
    pub fn program_streams(&self, kind: StreamKind) -> impl Iterator<Item = &StreamDetail> {
        let program = self.selected_program_id;
        self.streams.iter().filter(move |stream| {
            stream.kind == kind && (program.is_none() || stream.metadata.program_id == program)
        })
    }

    /// Every video stream, in file order, across all programs.
    pub fn video_streams(&self) -> impl Iterator<Item = &StreamDetail> {
        self.streams_of(StreamKind::Video)
    }

    /// Every audio stream, in file order, across all programs.
    pub fn audio_streams(&self) -> impl Iterator<Item = &StreamDetail> {
        self.streams_of(StreamKind::Audio)
    }

    /// Every subtitle stream, in file order, across all programs.
    pub fn subtitle_streams(&self) -> impl Iterator<Item = &StreamDetail> {
        self.streams_of(StreamKind::Subtitle)
    }

    fn streams_of(&self, kind: StreamKind) -> impl Iterator<Item = &StreamDetail> {
        self.streams
            .iter()
            .filter(move |stream| stream.kind == kind)
    }

    /// The primary audio stream of the selected program: the first default
    /// stream that is not commentary, else the first that is not commentary.
    /// See [`primary_audio_position`]. `None` when there is no such stream.
    #[must_use]
    pub fn primary_audio(&self) -> Option<&StreamDetail> {
        let index = primary_audio_position(
            self.program_streams(StreamKind::Audio)
                .map(StreamDetail::audio_candidate),
        )?;
        self.program_streams(StreamKind::Audio).nth(index)
    }

    /// The duration; `None` when unknown, negative or not finite.
    #[must_use]
    pub fn duration(&self) -> Option<Duration> {
        self.duration_seconds
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
    }

    /// Whether the file is playable video: a selected video stream with a
    /// codec, and a duration that rounds to at least one second. Executables,
    /// audio-only files and corrupt containers do not qualify.
    #[must_use]
    pub fn is_playable_video(&self) -> bool {
        self.selected_video()
            .is_some_and(|video| video.codec.is_some())
            && self
                .duration_seconds
                .is_some_and(|seconds| seconds.round() > 0.0)
    }

    /// Whether the selected video signals any HDR format.
    #[must_use]
    pub fn is_hdr(&self) -> bool {
        self.selected_video()
            .and_then(StreamDetail::hdr_format)
            .is_some()
    }

    /// The selected video's frame rate as text: its nominal rate with three
    /// decimals and trailing zeros removed, for example `"23.976"` or `"24"`.
    /// A disc title whose clip states no nominal rate falls back to its
    /// declared rate, written with all three decimals. `None` when there is
    /// no selected video or no usable rate.
    #[must_use]
    pub fn frame_rate_text(&self) -> Option<String> {
        let video = self.selected_video()?;
        let nominal = video.metadata.nominal_frame_rate_fps.and_then(|fps| {
            if fps <= 0.0 {
                return None;
            }
            let mut text = format!("{fps:.3}");
            let kept = text.trim_end_matches('0').trim_end_matches('.').len();
            text.truncate(kept);
            Some(text)
        });
        nominal.or_else(|| {
            self.disc.as_ref()?;
            video
                .metadata
                .declared_frame_rate
                .and_then(Rational::as_f64)
                .map(|rate| format!("{rate:.3}"))
        })
    }

    /// Whether a video stream declares stereoscopy; absence is not verified 2D.
    #[must_use]
    pub fn is_3d(&self) -> bool {
        self.streams.iter().any(|stream| {
            stream.kind == StreamKind::Video
                && (stream.metadata.is_3d
                    || (stream.codec == Some(Codec::H264)
                        && matches!(
                            stream.metadata.profile.as_deref(),
                            Some("Multiview High" | "Stereo High")
                        )))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyses_from_before_authored_primary_audio_are_refreshed() {
        // Rows stored at revision 1 picked primary audio by channels and codec.
        let stored_before_policy = 1;
        assert!(stored_before_policy < ANALYSIS_REVISION);
        const { assert!(ANALYSIS_REVISION >= AUTHORED_PRIMARY_AUDIO_REVISION) };
        assert_eq!(
            primary_audio_position([
                AudioCandidate::new(false, false, None),
                AudioCandidate::new(true, false, None),
            ]),
            Some(1)
        );
    }

    #[test]
    fn analyses_from_before_dolby_vision_records_are_refreshed() {
        // Rows stored at revision 2 could report HDR10 for Dolby Vision tracks.
        let stored_before_records = 2;
        assert!(stored_before_records < ANALYSIS_REVISION);
        const { assert!(ANALYSIS_REVISION >= DOLBY_VISION_RECORD_REVISION) };
    }

    #[test]
    fn analyses_from_before_the_stream_inventory_are_refreshed() {
        // Rows stored at revision 3 could list transport stream data as video
        // or audio and carry no container positions.
        let stored_before_inventory = 3;
        assert!(stored_before_inventory < ANALYSIS_REVISION);
        const { assert!(ANALYSIS_REVISION >= STREAM_INVENTORY_REVISION) };
    }

    #[test]
    fn stereo_boolean_uses_video_metadata_and_ignores_audio() {
        let mut details = AnalysisDetails::default();
        assert!(!details.is_3d());
        details.streams.push(StreamDetail {
            kind: StreamKind::Video,
            codec: Some(Codec::H264),
            metadata: StreamMetadata {
                is_3d: true,
                ..Default::default()
            },
            ..Default::default()
        });
        assert!(details.is_3d());
        details.streams[0].metadata.is_3d = false;
        for (profile, expected) in [
            ("High", false),
            ("Multiview High", true),
            ("Stereo High", true),
        ] {
            details.streams[0].metadata.profile = Some(profile.into());
            assert_eq!(details.is_3d(), expected);
        }
        details.streams[0].kind = StreamKind::Audio;
        details.streams[0].metadata.is_3d = true;
        assert!(!details.is_3d());
    }

    #[test]
    fn rational_preserves_binary_declarations_without_rounding_or_overflow() {
        for value in [
            0.0,
            -0.0,
            25.0,
            23.976,
            30_000.0 / 1001.0,
            -90.5,
            i64::MIN as f64,
        ] {
            assert_eq!(Rational::from_f64(value).unwrap().as_f64(), Some(value));
        }
        assert_eq!(Rational::from_f64(25.0), Rational::new(25, 1));
        assert_eq!(Rational::from_f64(-90.5), Rational::new(-181, 2));
        for value in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
            f64::MIN_POSITIVE,
            i64::MAX as f64,
        ] {
            assert!(Rational::from_f64(value).is_none());
        }
    }

    #[test]
    fn rational_normalizes_without_overflow() {
        assert_eq!(Rational::new(48_000, 2_002), Rational::new(24_000, 1_001));
        assert_eq!(Rational::new(0, 100).unwrap().denominator, 1);
        assert_eq!(Rational::new(i64::MIN, 1).unwrap().numerator, i64::MIN);
        assert!(Rational::new(1, 0).is_none());
    }

    #[test]
    fn commentary_is_a_flag_or_a_title_word() {
        let named = |title| AudioCandidate::new(false, false, Some(title)).is_commentary();
        assert!(named("Director's Commentary"));
        assert!(named("COMMENTARY-track"));
        assert!(!named("Commentaries"));
        assert!(!named("Main"));
        assert!(AudioCandidate::new(false, true, None).is_commentary());
        assert_eq!(
            primary_audio_position([AudioCandidate::new(true, true, None)]),
            None
        );
    }

    #[test]
    fn duration_rejects_values_a_duration_cannot_hold() {
        let with = |seconds| AnalysisDetails {
            duration_seconds: seconds,
            ..Default::default()
        };
        assert_eq!(
            with(Some(1.5)).duration(),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(with(Some(-1.0)).duration(), None);
        assert_eq!(with(Some(f64::NAN)).duration(), None);
        assert_eq!(with(None).duration(), None);
    }
    #[test]
    fn streams_sharing_an_id_resolve_to_the_selected_picture() {
        let video = |codec: Codec| StreamDetail {
            kind: StreamKind::Video,
            codec: Some(codec),
            metadata: StreamMetadata {
                id: Some("1".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut details = AnalysisDetails {
            selected_video_id: Some("1".to_owned()),
            streams: vec![video(Codec::Mjpeg), video(Codec::H264)],
            ..Default::default()
        };
        assert_eq!(
            details.selected_video().and_then(|v| v.codec.clone()),
            Some(Codec::H264)
        );
        details.streams = vec![video(Codec::Hevc), video(Codec::H264)];
        assert_eq!(
            details.selected_video().and_then(|v| v.codec.clone()),
            Some(Codec::Hevc)
        );
        details.streams = vec![video(Codec::Mjpeg), video(Codec::Png)];
        assert_eq!(
            details.selected_video().and_then(|v| v.codec.clone()),
            Some(Codec::Mjpeg)
        );
    }
}
