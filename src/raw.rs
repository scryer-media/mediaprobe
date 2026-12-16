use crate::Codec;

/// Track type discriminator for intermediate parsing results.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum TrackKind {
    #[default]
    Video,
    Audio,
    Subtitle,
}

/// Intermediate representation of a single track extracted from any container
/// format. Container-specific parsers populate this struct; codec analysis and
/// HDR detection then operate on it uniformly.
#[derive(Debug, Clone, Default)]
pub(crate) struct RawTrack {
    pub kind: TrackKind,
    /// Raw container codec identifier, e.g. `"V_MPEG4/ISO/AVC"` (MKV) or
    /// `"avc1"` (MP4 FourCC).
    pub codec_id: String,
    /// Normalized codec, e.g. [`Codec::H264`].
    pub codec_name: Option<Codec>,
    /// Audio codec profile / extension label when known (e.g. "LC",
    /// "DTS-HD MA + DTS:X", "Dolby TrueHD + Dolby Atmos").
    pub audio_profile: Option<String>,
    /// Codec-private / decoder configuration data stored in the container
    /// header (e.g. AVCDecoderConfigurationRecord bytes).
    pub codec_private: Option<Vec<u8>>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub channels: Option<i32>,
    pub bit_rate_bps: Option<i64>,
    pub language: Option<String>,
    /// Human-readable track name from the container (e.g. "Commentary", "Forced").
    pub name: Option<String>,
    pub frame_rate_fps: Option<f64>,
    /// ITU-T H.273 TransferCharacteristics value (16 = SMPTE 2084/PQ,
    /// 18 = ARIB STD-B67/HLG).
    pub color_transfer: Option<u32>,
    /// Raw Dolby Vision configuration record bytes, if present.
    pub dovi_config: Option<Vec<u8>>,
    /// Set to `true` when SMPTE ST 2094-40 (HDR10+) dynamic metadata is found
    /// in the video bitstream.
    pub has_hdr10plus: bool,
    pub metadata: crate::StreamMetadata,
    /// The running count behind `metadata.picture_scan`.
    pub picture_scan: crate::codec::picture_scan::ScanState,
}

impl RawTrack {
    /// A track known so far only by its kind and codec.
    pub(crate) fn new(kind: TrackKind, codec_id: String, codec_name: Option<Codec>) -> Self {
        Self {
            kind,
            codec_id,
            codec_name,
            ..Default::default()
        }
    }

    /// A track whose container names the codec directly, so the identifier is
    /// also the normalized name.
    pub(crate) fn for_codec(kind: TrackKind, codec: Codec, channels: Option<i32>) -> Self {
        Self {
            channels,
            ..Self::new(kind, codec.as_str().to_owned(), Some(codec))
        }
    }
}

/// The warning for a track the container declares but the stream list leaves
/// out: `code` is [`warning::STREAM_NOT_REPORTED`](crate::warning::STREAM_NOT_REPORTED)
/// or [`warning::CHAPTER_TEXT_STREAM_NOT_REPORTED`](crate::warning::CHAPTER_TEXT_STREAM_NOT_REPORTED).
/// It leaves the probe status alone: the track is described, not lost.
pub(crate) fn unreported_track(
    code: &str,
    id: Option<String>,
    container_index: usize,
    track_type: Option<crate::ContainerTrackType>,
) -> crate::ProbeWarning {
    let message = match code {
        crate::warning::CHAPTER_TEXT_STREAM_NOT_REPORTED => {
            "A text track holds chapter titles and is reported as chapters, not as a stream"
        }
        _ => "A track that carries no audio, video or subtitles is not reported as a stream",
    };
    crate::ProbeWarning {
        code: code.into(),
        message: message.into(),
        stream_id: id,
        container_index: u32::try_from(container_index).ok(),
        container_track_type: track_type,
        ..Default::default()
    }
}

/// An MP4 handler type as four characters, with `?` for bytes outside
/// printable ASCII.
pub(crate) fn fourcc_text(code: [u8; 4]) -> String {
    code.iter()
        .map(|&byte| {
            if byte.is_ascii_graphic() || byte == b' ' {
                char::from(byte)
            } else {
                '?'
            }
        })
        .collect()
}

/// Parsed container-level metadata.
#[derive(Debug, Clone)]
pub(crate) struct RawContainer {
    /// Container format name, e.g. `"matroska"`, `"mp4"`.
    pub format_name: String,
    /// Total duration in fractional seconds.
    pub duration_seconds: Option<f64>,
    /// Number of chapters detected in the container, when supported.
    pub num_chapters: Option<i32>,
    /// All tracks found in the container.
    pub tracks: Vec<RawTrack>,
    pub details: crate::AnalysisDetails,
}
