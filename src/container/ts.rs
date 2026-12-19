//! MPEG transport streams: program tables, PES payload probes and PTS timing.

use crate::Codec;
use crate::codec::aac::find_adts_header_with_minimum;
use crate::codec::stream_probe::{
    probe_aac_track, probe_ac3_track, probe_dts_track, probe_eac3_track, probe_h264_track,
    probe_hevc_track, probe_latm_track, probe_mpeg_audio_track, probe_mpeg_video_track,
    probe_truehd_track, probe_unknown_audio_track, probe_vc1_track,
};
use crate::raw::{RawContainer, RawTrack, TrackKind};
use crate::scan;
use crate::source::ProbeBudget;
use crate::warning;
use crate::{ProbeDepth, ProbeError};
use std::io::{Read, Seek, SeekFrom};

/// Size of a transport payload packet without any outer framing.
const TS_PACKET_SIZE: usize = 188;
const TS_PID_COUNT: usize = 8192;
/// Blu-ray / DVHS transport packets carry a 4-byte prefix ahead of the TS sync byte.
const TS_DVHS_PACKET_SIZE: usize = 192;
/// Reed-Solomon protected transport packets carry 16 bytes of trailing FEC data.
const TS_FEC_PACKET_SIZE: usize = 204;
/// TS sync byte.
const SYNC_BYTE: u8 = 0x47;
/// PID of the Program Association Table.
const PAT_PID: u16 = 0x0000;
/// PTS clock rate (90 kHz).
const PTS_HZ: f64 = 90_000.0;
const FAST_DURATION_PROBE_PACKETS: usize = 10_000;
const FALLBACK_DURATION_PROBE_PACKETS: usize = 50_000;
const PROGRAM_MAP_PROBE_PACKETS: u32 = 200_000;
const STREAM_PROBE_PACKET_LIMIT: usize = 20_000;
const STREAM_PROBE_BATCH_PACKETS: usize = 256;
/// Elementary streams one probe reports. Broadcast multiplexes and Blu-ray clips
/// carry a few hundred at most; a crafted program map can declare tens of
/// thousands across its programs.
const ELEMENTARY_STREAM_LIMIT: usize = 4096;
/// Read buffer size for packet-sized TS reads.
const READ_BUFFER_BYTES: u64 = 64 * 1024;
const STREAM_PROBE_MAX_BYTES_PER_PID: u64 = 256 * 1024;
const STREAM_PROBE_ROLLING_KEEP_BYTES: usize = 64 * 1024;
const DOVI_VIDEO_STREAM_DESCRIPTOR: u8 = 0xB0;
const ISO_639_LANGUAGE_DESCRIPTOR: u8 = 0x0A;
const TELETEXT_DESCRIPTOR: u8 = 0x56;
const SUBTITLING_DESCRIPTOR: u8 = 0x59;
const DVB_EXTENSION_DESCRIPTOR: u8 = 0x7F;
const SUPPLEMENTARY_AUDIO_DESCRIPTOR: u8 = 0x06;
/// DVB extension descriptor tag of the Opus audio descriptor.
const OPUS_AUDIO_DESCRIPTOR: u8 = 0x80;
const REGISTRATION_DESCRIPTOR: u8 = 0x05;
/// SCTE 35 cue identifier descriptor: the stream carries splice commands.
const CUE_IDENTIFIER_DESCRIPTOR: u8 = 0x8A;

#[derive(Clone, Copy)]
struct TsPacketLayout {
    raw_packet_size: usize,
    sync_offset: usize,
}

#[cfg(test)]
pub(crate) fn parse_ts_source(
    source: &mut dyn crate::source::MediaSource,
    profile: ProbeDepth,
) -> Result<RawContainer, ProbeError> {
    parse_ts_source_reporting(source, profile, &mut Vec::new())
}

/// [`parse_ts_source`], also reporting into `pmt_order` the packet ids the
/// program map tables list, in their order, before any is classified or
/// dropped, and at most [`ELEMENTARY_STREAM_LIMIT`] of them.
pub(crate) fn parse_ts_source_reporting(
    source: &mut dyn crate::source::MediaSource,
    profile: ProbeDepth,
    pmt_order: &mut Vec<u16>,
) -> Result<RawContainer, ProbeError> {
    // PAT/PMT and timestamp scans consume individual 188-byte packets. Coalesce
    // their reads before reaching a file or disc extent on network storage. A
    // buffer one byte longer than the file already holds all of it, and every
    // read it makes still asks for more than remains, so the reads the source
    // sees are the same as with the full-size buffer.
    let file_size = source.seek(SeekFrom::End(0)).map_err(ProbeError::from)?;
    let mut file = std::io::BufReader::with_capacity(
        READ_BUFFER_BYTES.min(file_size.saturating_add(1)) as usize,
        source,
    );
    file.seek(SeekFrom::Start(0)).map_err(ProbeError::from)?;

    let layout = detect_ts_packet_layout(&mut file, file_size)?;
    let mut es_entries = parse_program_map(&mut file, layout)?;
    pmt_order.clear();
    pmt_order.extend(
        es_entries
            .iter()
            .take(ELEMENTARY_STREAM_LIMIT)
            .map(|entry| entry.pid),
    );
    let inventory_truncated = es_entries.len() > ELEMENTARY_STREAM_LIMIT;
    es_entries.truncate(ELEMENTARY_STREAM_LIMIT);
    let mut report = crate::ProbeReport::default();
    // Data streams leave the stream list here; streams that only a payload
    // probe can tell from data leave it after the probe, if it finds no codec.
    let mut entries = Vec::with_capacity(es_entries.len());
    let mut tracks: Vec<RawTrack> = Vec::with_capacity(es_entries.len());
    let mut needs_identification = Vec::with_capacity(es_entries.len());
    for (index, entry) in es_entries.iter().enumerate() {
        match classify_entry(entry) {
            StreamClass::Data => report.warnings.push(unreported_stream(entry, index)),
            class => {
                let mut track = build_track(entry, &class);
                track.metadata.container_index = u32::try_from(index).ok();
                needs_identification.push(matches!(class, StreamClass::IdentifiedByPayload(_)));
                entries.push(entry.clone());
                tracks.push(track);
            }
        }
    }
    if inventory_truncated {
        report.status = crate::ProbeStatus::Incomplete;
        report.warnings.push(crate::ProbeWarning {
            code: warning::TS_ELEMENTARY_STREAM_LIMIT.into(),
            message: format!(
                "The program map declares more than {ELEMENTARY_STREAM_LIMIT} elementary streams; only the first {ELEMENTARY_STREAM_LIMIT} are reported"
            ),
            ..Default::default()
        });
    }
    let mut caption_services = Vec::new();

    if profile != ProbeDepth::Identify {
        // Stream probing only fills in detail for tracks the program map already
        // described. An exhausted budget leaves that detail unknown; it must not
        // discard the tracks themselves.
        if let Err(error) = enrich_tracks_from_probe(
            &mut file,
            &entries,
            &mut tracks,
            layout,
            &mut report,
            &mut caption_services,
        ) {
            if !crate::source::MediaSource::exhausted(file.get_ref()) {
                return Err(error);
            }
            report.status = crate::ProbeStatus::Incomplete;
            report.budget_exhausted = true;
            report.warnings.push(crate::ProbeWarning {
                code: warning::TS_PROBE_READ_BUDGET.into(),
                message:
                    "Stream probing stopped when the media byte or I/O-operation budget was exhausted"
                        .into(),
                ..Default::default()
            });
        }
    }
    let keep: Vec<bool> = tracks
        .iter()
        .zip(&needs_identification)
        .map(|(track, needs)| !needs || payload_identified(track))
        .collect();
    let mut kept = keep.iter();
    entries.retain(|_| kept.next().copied().unwrap_or(true));
    let mut kept = keep.iter();
    tracks.retain(|track| {
        let keep = kept.next().copied().unwrap_or(true);
        if !keep && let Some(index) = track.metadata.container_index {
            report.warnings.push(unreported_stream(
                &es_entries[index as usize],
                index as usize,
            ));
        }
        keep
    });
    let selected_video = {
        let videos: Vec<_> = tracks
            .iter()
            .filter(|track| track.kind == TrackKind::Video)
            .collect();
        crate::build::select_primary_video_track(&videos)
    };
    let selected_program = selected_video.and_then(|track| track.metadata.program_id);
    let selected_pid = selected_video
        .and_then(|track| track.metadata.id.as_deref())
        .and_then(|id| id.parse::<u16>().ok());
    let selected_entries: Vec<_> = es_entries
        .iter()
        .filter(|entry| Some(entry.pid) == selected_pid)
        .cloned()
        .collect();
    let final_frame_seconds = selected_video
        .and_then(|track| track.frame_rate_fps)
        .filter(|fps| is_plausible_frame_rate(Some(*fps)))
        .map(|fps| 1.0 / fps);
    let duration_seconds = estimate_duration(&mut file, file_size, &selected_entries, layout, None)
        .and_then(|duration| {
            final_frame_seconds
                .map(|frame| duration + frame)
                .or_else(|| (profile == ProbeDepth::Identify).then_some(duration))
        });
    let duration_provenance = if profile == ProbeDepth::Identify && duration_seconds.is_some() {
        report.status = crate::ProbeStatus::Incomplete;
        report.warnings.push(crate::ProbeWarning {
            code: warning::CONTENT_PROBE_DURATION_ESTIMATE.into(),
            message: "Discovery uses the selected video's timestamp span; the final frame duration has not been inspected".into(),
            ..Default::default()
        });
        crate::Provenance::Estimated
    } else if duration_seconds.is_some() {
        crate::Provenance::Observed
    } else {
        crate::Provenance::Unknown
    };
    let mut programs: Vec<crate::Program> = Vec::new();
    for entry in &entries {
        let id = u32::from(entry.program_id);
        if let Some(program) = programs.iter_mut().find(|program| program.id == id) {
            program.stream_ids.push(entry.pid.to_string());
        } else {
            programs.push(crate::Program {
                id,
                stream_ids: vec![entry.pid.to_string()],
                duration_seconds: (selected_program == Some(id))
                    .then_some(duration_seconds)
                    .flatten(),
                ..Default::default()
            });
        }
    }

    let overall_bitrate_bps = duration_seconds
        .filter(|duration| *duration > 0.0)
        .map(|duration| (file_size as f64 * 8.0 / duration) as u64);

    Ok(RawContainer {
        details: crate::AnalysisDetails {
            duration_provenance,
            overall_bitrate_bps,
            programs,
            report,
            caption_services,
            ..Default::default()
        },
        format_name: "mpegts".into(),
        duration_seconds,
        num_chapters: None,
        tracks,
    })
}

#[derive(Clone)]
struct EsEntry {
    program_id: u16,
    stream_type: u8,
    pid: u16,
    descriptors: Vec<u8>,
    dovi_config: Option<Vec<u8>>,
    /// The format identifier of the program's registration descriptor.
    program_registration: Option<[u8; 4]>,
}

// ---------------------------------------------------------------------------
// Program map parsing
// ---------------------------------------------------------------------------

fn parse_program_map<T: Read + Seek>(
    stream: &mut T,
    layout: TsPacketLayout,
) -> Result<Vec<EsEntry>, ProbeError> {
    stream.seek(SeekFrom::Start(0)).map_err(ProbeError::from)?;

    let mut raw_packet = vec![0u8; layout.raw_packet_size];
    let mut packet = [0u8; TS_PACKET_SIZE];
    let mut packets_scanned = 0u32;
    let mut pat = PsiSectionAssembler::new(0x00);
    let mut programs = Vec::new();
    let mut assemblers = std::collections::HashMap::new();
    let mut entries = std::collections::HashMap::new();
    let mut pat_sections = std::collections::BTreeSet::new();
    let mut last_pat_section = None;

    loop {
        if packets_scanned >= PROGRAM_MAP_PROBE_PACKETS {
            return Err(ProbeError::Malformed(format!(
                "program map not found within first {PROGRAM_MAP_PROBE_PACKETS} packets"
            )));
        }

        if !read_ts_packet(stream, layout, &mut raw_packet, &mut packet)? {
            return Err(ProbeError::Malformed(
                "program map not found before end of file".into(),
            ));
        }
        packets_scanned += 1;

        let pid = ts_pid(&packet);
        if pid == PAT_PID {
            if let Some(section) = pat.push_packet(&packet)? {
                if section.len() < 12 || section[5] & 1 == 0 {
                    continue;
                }
                pat_sections.insert(section[6]);
                last_pat_section = Some(section[7]);
                let length =
                    3 + usize::from(((u16::from(section[1]) & 15) << 8) | u16::from(section[2]));
                let data = section
                    .get(8..length.saturating_sub(4))
                    .ok_or_else(|| ProbeError::Malformed("truncated PAT".into()))?;
                for entry in data.as_chunks::<4>().0 {
                    let program = u16::from_be_bytes([entry[0], entry[1]]);
                    let pid = u16::from_be_bytes([entry[2] & 31, entry[3]]);
                    if program == 0 {
                        continue;
                    }
                    if !programs.contains(&(program, pid)) {
                        programs.push((program, pid));
                    }
                    if programs.len() > 64 {
                        return Err(ProbeError::Unsupported(
                            "TS program inventory exceeds budget".into(),
                        ));
                    }
                    assemblers
                        .entry(pid)
                        .or_insert_with(|| PsiSectionAssembler::new(0x02));
                }
            }
        } else if let Some(assembler) = assemblers.get_mut(&pid)
            && let Some(section) = assembler.push_packet(&packet)?
        {
            let parsed = parse_pmt_section(&section)?;
            entries.insert(pid, parsed);
        }
        if !programs.is_empty()
            && programs.iter().all(|(_, pid)| entries.contains_key(pid))
            && last_pat_section
                .is_some_and(|last| (0..=last).all(|section| pat_sections.contains(&section)))
        {
            let mut ordered = Vec::new();
            for (program, pid) in programs {
                if let Some(mut tracks) = entries.remove(&pid) {
                    for track in &mut tracks {
                        track.program_id = program;
                    }
                    ordered.extend(tracks);
                }
            }
            return Ok(ordered);
        }
    }
}

fn parse_pmt_section(section: &[u8]) -> Result<Vec<EsEntry>, ProbeError> {
    if section.len() < 16 {
        return Err(ProbeError::Malformed("PMT section too short".into()));
    }

    let section_length = ((section[1] as u16 & 0x0F) << 8 | section[2] as u16) as usize;
    if section_length < 13 {
        return Err(ProbeError::Malformed("PMT section length too short".into()));
    }

    let program_info_length = ((section[10] as u16 & 0x0F) << 8 | section[11] as u16) as usize;
    let es_start = 12 + program_info_length;
    let es_end = 3 + section_length.saturating_sub(4);
    if es_start > section.len() || es_end > section.len() || es_start > es_end {
        return Err(ProbeError::Malformed(
            "PMT elementary stream table truncated".into(),
        ));
    }

    let program_registration = registration(&section[12..es_start]);
    let es_data = &section[es_start..es_end];
    let mut entries = Vec::new();
    let mut pos = 0;

    while pos + 5 <= es_data.len() {
        let stream_type = es_data[pos];
        let es_pid = ((es_data[pos + 1] as u16 & 0x1F) << 8) | es_data[pos + 2] as u16;
        let es_info_length =
            ((es_data[pos + 3] as u16 & 0x0F) << 8 | es_data[pos + 4] as u16) as usize;
        let desc_end = pos + 5 + es_info_length;
        if desc_end > es_data.len() {
            break;
        }
        let descriptors = es_data[pos + 5..desc_end].to_vec();

        entries.push(EsEntry {
            program_id: u16::from_be_bytes([section[3], section[4]]),
            stream_type,
            pid: es_pid,
            dovi_config: extract_dovi_config(&descriptors),
            descriptors,
            program_registration,
        });

        pos = desc_end;
    }

    Ok(entries)
}

struct PsiSectionAssembler {
    table_id: u8,
    section: Vec<u8>,
    expected_len: Option<usize>,
    assembling: bool,
}

impl PsiSectionAssembler {
    fn new(table_id: u8) -> Self {
        Self {
            table_id,
            section: Vec::new(),
            expected_len: None,
            assembling: false,
        }
    }

    fn reset(&mut self) {
        self.section.clear();
        self.expected_len = None;
        self.assembling = false;
    }

    fn push_packet(&mut self, packet: &[u8]) -> Result<Option<Vec<u8>>, ProbeError> {
        let payload = ts_payload(packet);
        if payload.is_empty() {
            return Ok(None);
        }

        let payload_unit_start = packet[1] & 0x40 != 0;
        let mut data = payload;

        if payload_unit_start {
            let pointer = data[0] as usize;
            let section_start = 1 + pointer;
            if section_start > data.len() {
                self.reset();
                return Ok(None);
            }
            data = &data[section_start..];
            self.section.clear();
            self.expected_len = None;
            self.assembling = true;
        } else if !self.assembling {
            return Ok(None);
        }

        if data.is_empty() {
            return Ok(None);
        }

        if self.section.is_empty() && data[0] != self.table_id {
            self.reset();
            return Ok(None);
        }

        self.section.extend_from_slice(data);

        if self.expected_len.is_none() && self.section.len() >= 3 {
            let section_length =
                ((self.section[1] as usize & 0x0F) << 8) | self.section[2] as usize;
            let total_len = section_length + 3;
            if !(3..=4096).contains(&total_len) {
                self.reset();
                return Ok(None);
            }
            self.expected_len = Some(total_len);
        }

        if let Some(total_len) = self.expected_len
            && self.section.len() >= total_len
        {
            let mut section = std::mem::take(&mut self.section);
            section.truncate(total_len);
            self.expected_len = None;
            self.assembling = false;
            return Ok(Some(section));
        }

        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Track building
// ---------------------------------------------------------------------------

/// The warning for a program map entry left out of the stream list.
fn unreported_stream(es: &EsEntry, index: usize) -> crate::ProbeWarning {
    crate::raw::unreported_track(
        warning::STREAM_NOT_REPORTED,
        Some(es.pid.to_string()),
        index,
        Some(crate::ContainerTrackType::TsStreamType(es.stream_type)),
    )
}

/// Whether the payload probe identified the codec of a stream that only the
/// probe can tell from data.
fn payload_identified(track: &RawTrack) -> bool {
    match track.codec_name {
        // A stream type labeled DTS, E-AC-3 or TrueHD is kept only when a
        // frame of that codec was found.
        Some(Codec::Dts | Codec::Eac3 | Codec::TrueHd) => track.channels.is_some(),
        Some(Codec::Unknown) | None => false,
        Some(_) => true,
    }
}

fn build_track(es: &EsEntry, class: &StreamClass) -> RawTrack {
    let (kind, codec_name) = match class {
        StreamClass::Media(kind, codec) => (*kind, codec.clone()),
        StreamClass::IdentifiedByPayload(codec) => (TrackKind::Audio, codec.clone()),
        StreamClass::Data => (TrackKind::Audio, Codec::Unknown),
    };
    let hdmv = es.program_registration == Some(*b"HDMV")
        || registration(&es.descriptors) == Some(*b"HDMV");
    let opus_channels = (codec_name == Codec::Opus)
        .then(|| opus_descriptor_channels(&es.descriptors))
        .flatten();

    RawTrack {
        picture_scan: Default::default(),
        metadata: crate::StreamMetadata {
            id: Some(es.pid.to_string()),
            program_id: Some(u32::from(es.program_id)),
            language_provenance: crate::Provenance::Container,
            // Opus always decodes at 48 kHz.
            sample_rate: opus_channels.map(|_| 48_000),
            ..Default::default()
        },
        kind,
        codec_id: format!("0x{:02X}", es.stream_type),
        codec_name: Some(codec_name),
        audio_profile: stream_type_audio_profile(es.stream_type, hdmv).map(str::to_owned),
        codec_private: None,
        width: None,
        height: None,
        channels: opus_channels,
        bit_rate_bps: None,
        language: extract_language(kind, &es.descriptors),
        frame_rate_fps: None,
        color_transfer: None,
        dovi_config: es.dovi_config.clone(),
        has_hdr10plus: false,
        name: None,
    }
}

/// The channel count an Opus stream's `opus_audio_descriptor` (DVB extension
/// descriptor tag 0x80) states. A channel_config_code of 1 to 8 is that many
/// channels in the default layout and 0 is dual mono; the extended (0x80)
/// and discrete (0x81-0x88) codes are left unread, as ffmpeg leaves them.
fn opus_descriptor_channels(descriptors: &[u8]) -> Option<i32> {
    descriptor_payloads(descriptors)
        .find_map(|(tag, payload)| match (tag, payload) {
            (DVB_EXTENSION_DESCRIPTOR, [OPUS_AUDIO_DESCRIPTOR, code, ..]) => Some(*code),
            _ => None,
        })
        .and_then(|code| match code {
            0 => Some(2),
            1..=8 => Some(i32::from(code)),
            _ => None,
        })
}

/// The audio profile a stream type implies. Both are Blu-ray (`HDMV`)
/// assignments; elsewhere 0x85 and 0x86 mean other things.
fn stream_type_audio_profile(stream_type: u8, hdmv: bool) -> Option<&'static str> {
    match stream_type {
        0x85 if hdmv => Some("DTS-HD HRA"),
        0x86 if hdmv => Some("DTS-HD MA"),
        _ => None,
    }
}

/// What a program map entry carries.
#[derive(Debug, Clone, PartialEq)]
enum StreamClass {
    /// Media of this kind and codec.
    Media(TrackKind, Codec),
    /// Audio only when the payload probe finds a frame (of this codec, or of
    /// any codec for [`Codec::Unknown`]); data otherwise.
    IdentifiedByPayload(Codec),
    /// Not audio, video or subtitles: metadata, splice commands, menus, or a
    /// stream type nothing identifies.
    Data,
}

/// The format identifier of the first registration descriptor in a
/// descriptor loop.
fn registration(descriptors: &[u8]) -> Option<[u8; 4]> {
    descriptor_payloads(descriptors)
        .find(|(tag, payload)| *tag == REGISTRATION_DESCRIPTOR && payload.len() >= 4)
        .map(|(_, payload)| [payload[0], payload[1], payload[2], payload[3]])
}

/// Each descriptor's tag and payload, stopping at a truncated descriptor.
fn descriptor_payloads(descriptors: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let mut rest = descriptors;
    std::iter::from_fn(move || {
        let (&tag, after) = rest.split_first()?;
        let (&length, after) = after.split_first()?;
        let payload = after.get(..usize::from(length))?;
        rest = &after[usize::from(length)..];
        Some((tag, payload))
    })
}

/// The codec a registered format identifier names, for stream types that do
/// not name one themselves.
fn registered_codec(format: [u8; 4]) -> Option<(TrackKind, Codec)> {
    Some(match &format {
        b"HEVC" => (TrackKind::Video, Codec::Hevc),
        b"VC-1" => (TrackKind::Video, Codec::Vc1),
        b"AC-3" => (TrackKind::Audio, Codec::Ac3),
        b"EAC3" => (TrackKind::Audio, Codec::Eac3),
        b"DTS1" | b"DTS2" | b"DTS3" => (TrackKind::Audio, Codec::Dts),
        b"Opus" => (TrackKind::Audio, Codec::Opus),
        b"BSSD" => (TrackKind::Audio, Codec::S302m),
        _ => return None,
    })
}

fn classify_entry(es: &EsEntry) -> StreamClass {
    let stream_registration = registration(&es.descriptors);
    let program_or_stream = |format: &[u8; 4]| {
        stream_registration.as_ref() == Some(format)
            || es.program_registration.as_ref() == Some(format)
    };
    match es.stream_type {
        0x86 => {
            if program_or_stream(b"CUEI")
                || descriptor_payloads(&es.descriptors)
                    .any(|(tag, _)| tag == CUE_IDENTIFIER_DESCRIPTOR)
            {
                StreamClass::Data
            } else if program_or_stream(b"HDMV") {
                StreamClass::Media(TrackKind::Audio, Codec::Dts)
            } else {
                StreamClass::IdentifiedByPayload(Codec::Dts)
            }
        }
        0x80 if program_or_stream(b"HDMV") => {
            StreamClass::Media(TrackKind::Audio, Codec::PcmBluray)
        }
        // Blu-ray assignments in the user-private range. Elsewhere these
        // types mean other things (0x82 is SCTE 27 subtitles on cable), so
        // the codec is believed only on a Blu-ray program or from a frame.
        0x82 | 0x83 | 0x84 | 0x85 | 0xA1 | 0xA2 => {
            let codec = match es.stream_type {
                0x83 => Codec::TrueHd,
                0x84 | 0xA1 => Codec::Eac3,
                _ => Codec::Dts,
            };
            if program_or_stream(b"HDMV") {
                StreamClass::Media(TrackKind::Audio, codec)
            } else {
                StreamClass::IdentifiedByPayload(codec)
            }
        }
        0x06 => match classify_private_pes(&es.descriptors) {
            Some((kind, codec)) => StreamClass::Media(kind, codec),
            None => match stream_registration.and_then(registered_codec) {
                Some((kind, codec)) => StreamClass::Media(kind, codec),
                None => StreamClass::IdentifiedByPayload(Codec::Unknown),
            },
        },
        stream_type => match classify_stream_type(stream_type) {
            Some((kind, codec)) => StreamClass::Media(kind, codec),
            None => match stream_registration.and_then(registered_codec) {
                Some((kind, codec)) => StreamClass::Media(kind, codec),
                None => StreamClass::Data,
            },
        },
    }
}

/// The media a stream type names by itself; `None` for private and
/// unassigned types, which need descriptors to identify.
fn classify_stream_type(stream_type: u8) -> Option<(TrackKind, Codec)> {
    Some(match stream_type {
        0x01 => (TrackKind::Video, Codec::Mpeg1Video),
        0x02 => (TrackKind::Video, Codec::Mpeg2Video),
        0x10 => (TrackKind::Video, Codec::Mpeg4),
        0x1B => (TrackKind::Video, Codec::H264),
        0x24 => (TrackKind::Video, Codec::Hevc),
        0x42 => (TrackKind::Video, Codec::Cavs),
        0xD2 => (TrackKind::Video, Codec::Avs2),
        0xD4 => (TrackKind::Video, Codec::Avs3),
        0xDB => (TrackKind::Video, Codec::H264),
        0xEA => (TrackKind::Video, Codec::Vc1),
        0x03 | 0x04 => (TrackKind::Audio, Codec::Mp2),
        0x0F => (TrackKind::Audio, Codec::Aac),
        0x11 => (TrackKind::Audio, Codec::AacLatm),
        0x81 => (TrackKind::Audio, Codec::Ac3),
        0x87 | 0xC2 => (TrackKind::Audio, Codec::Eac3),
        0x90 => (TrackKind::Subtitle, Codec::HdmvPgsSubtitle),
        0x92 => (TrackKind::Subtitle, Codec::HdmvTextSubtitle),
        0xC1 => (TrackKind::Audio, Codec::Ac3),
        0xCF => (TrackKind::Audio, Codec::Aac),
        _ => return None,
    })
}

/// The media a private PES stream's DVB descriptors name; `None` when none
/// does.
fn classify_private_pes(descriptors: &[u8]) -> Option<(TrackKind, Codec)> {
    let mut pos = 0;
    while pos + 2 <= descriptors.len() {
        let tag = descriptors[pos];
        let len = descriptors[pos + 1] as usize;
        let desc_end = (pos + 2 + len).min(descriptors.len());

        match tag {
            0x6A => return Some((TrackKind::Audio, Codec::Ac3)),
            0x7A => return Some((TrackKind::Audio, Codec::Eac3)),
            0x7B => return Some((TrackKind::Audio, Codec::Dts)),
            0x7C => return Some((TrackKind::Audio, Codec::Aac)),
            0x59 => return Some((TrackKind::Subtitle, Codec::DvbSubtitle)),
            0x56 => return Some((TrackKind::Subtitle, Codec::DvbTeletext)),
            _ => {}
        }

        pos = desc_end;
    }
    None
}

fn extract_language(kind: TrackKind, descriptors: &[u8]) -> Option<String> {
    let mut best: Option<(u8, String)> = None;
    let mut pos = 0;
    while pos + 2 <= descriptors.len() {
        let tag = descriptors[pos];
        let len = descriptors[pos + 1] as usize;
        let data_start = pos + 2;
        let desc_end = (pos + 2 + len).min(descriptors.len());

        let candidate = match (kind, tag) {
            (TrackKind::Subtitle, SUBTITLING_DESCRIPTOR) if len >= 8 => descriptors
                .get(data_start..data_start + 3)
                .and_then(parse_descriptor_language)
                .map(|lang| (2, lang)),
            (TrackKind::Subtitle, TELETEXT_DESCRIPTOR) if len >= 5 => descriptors
                .get(data_start..data_start + 3)
                .and_then(parse_descriptor_language)
                .map(|lang| (1, lang)),
            (TrackKind::Audio, DVB_EXTENSION_DESCRIPTOR)
                if len >= 5
                    && descriptors.get(data_start).copied()
                        == Some(SUPPLEMENTARY_AUDIO_DESCRIPTOR) =>
            {
                let flags = descriptors.get(data_start + 1).copied().unwrap_or(0);
                if (flags & 0x01) != 0 {
                    descriptors
                        .get(data_start + 2..data_start + 5)
                        .and_then(parse_descriptor_language)
                        .map(|lang| (3, lang))
                } else {
                    None
                }
            }
            (_, ISO_639_LANGUAGE_DESCRIPTOR) if len >= 4 => descriptors
                .get(data_start..data_start + 3)
                .and_then(parse_descriptor_language)
                .map(|lang| (0, lang)),
            _ => None,
        };

        if let Some((priority, language)) = candidate
            && best
                .as_ref()
                .is_none_or(|(best_priority, _)| priority > *best_priority)
        {
            best = Some((priority, language));
        }

        pos = desc_end;
    }

    best.map(|(_, language)| language)
}

fn parse_descriptor_language(data: &[u8]) -> Option<String> {
    std::str::from_utf8(data)
        .ok()
        .map(|value| value.trim_end_matches('\0').to_owned())
        .filter(|value| !value.is_empty())
}

/// Like FFmpeg, a later Dolby Vision descriptor replaces an earlier one.
fn extract_dovi_config(descriptors: &[u8]) -> Option<Vec<u8>> {
    let mut record = None;
    let mut pos = 0;
    while pos + 2 <= descriptors.len() {
        let tag = descriptors[pos];
        let len = descriptors[pos + 1] as usize;
        let data_start = pos + 2;
        let desc_end = (data_start + len).min(descriptors.len());

        if tag == DOVI_VIDEO_STREAM_DESCRIPTOR && desc_end.saturating_sub(data_start) >= 4 {
            let data = &descriptors[data_start..desc_end];
            let flags = u16::from_be_bytes([data[2], data[3]]);
            let bl_present_flag = (flags & 0x01) != 0;

            let mut cursor = 4;
            if !bl_present_flag && data.len() >= cursor + 2 {
                cursor += 2;
            }

            let compat_and_compression = data.get(cursor).copied().unwrap_or(0);
            record = Some(vec![
                data[0],
                data[1],
                data[2],
                data[3],
                compat_and_compression,
            ]);
        }

        pos = desc_end;
    }
    record
}

// ---------------------------------------------------------------------------
// Stream probing
// ---------------------------------------------------------------------------

fn enrich_tracks_from_probe<T: Read + Seek>(
    stream: &mut T,
    es_entries: &[EsEntry],
    tracks: &mut [RawTrack],
    layout: TsPacketLayout,
    report: &mut crate::ProbeReport,
    captions: &mut Vec<crate::CaptionService>,
) -> Result<Option<u64>, ProbeError> {
    let mut states = Vec::new();
    let mut state_by_pid = [None; TS_PID_COUNT];
    for (track_index, entry) in es_entries.iter().enumerate() {
        let kind = tracks[track_index].kind;
        if matches!(kind, TrackKind::Video | TrackKind::Audio) {
            let state_index = states.len();
            states.push(TsStreamProbeState::new(
                track_index,
                kind,
                tracks[track_index].codec_name.clone(),
            ));
            state_by_pid[usize::from(entry.pid)] = Some(state_index);
        }
    }
    if states.is_empty() {
        return Ok(None);
    }

    stream.seek(SeekFrom::Start(0)).map_err(ProbeError::from)?;

    let mut batch = vec![0_u8; layout.raw_packet_size * STREAM_PROBE_BATCH_PACKETS];
    let mut raw_packet = vec![0_u8; layout.raw_packet_size];
    let mut pkt = [0_u8; TS_PACKET_SIZE];
    let mut packets_scanned = 0usize;
    let mut batch_mode = true;
    let mut active_states = states.iter().filter(|state| !state.done()).count();
    let mut first_pts = None;

    while packets_scanned < STREAM_PROBE_PACKET_LIMIT && active_states > 0 {
        if batch_mode {
            let batch_start = stream.stream_position().map_err(ProbeError::from)?;
            let remaining_packets = STREAM_PROBE_PACKET_LIMIT - packets_scanned;
            let packet_count = remaining_packets.min(STREAM_PROBE_BATCH_PACKETS);
            let read_len = packet_count * layout.raw_packet_size;
            let n = read_full(stream, &mut batch[..read_len]);
            if n < layout.raw_packet_size {
                break;
            }

            let usable_len = n - (n % layout.raw_packet_size);
            let mut offset = 0usize;
            while offset + layout.raw_packet_size <= usable_len
                && packets_scanned < STREAM_PROBE_PACKET_LIMIT
                && active_states > 0
            {
                let sync = offset + layout.sync_offset;
                if batch[sync] != SYNC_BYTE {
                    stream
                        .seek(SeekFrom::Start(batch_start + offset as u64))
                        .map_err(ProbeError::from)?;
                    batch_mode = false;
                    break;
                }

                let packet_start = sync;
                let packet_end = packet_start + TS_PACKET_SIZE;
                if process_stream_probe_packet(
                    &batch[packet_start..packet_end],
                    &state_by_pid,
                    &mut states,
                    tracks,
                    &mut first_pts,
                ) {
                    active_states = active_states.saturating_sub(1);
                }
                packets_scanned += 1;
                offset += layout.raw_packet_size;
            }

            if n < read_len || !batch_mode {
                continue;
            }
        } else {
            if !read_ts_packet(stream, layout, &mut raw_packet, &mut pkt)? {
                break;
            }
            packets_scanned += 1;
            if process_stream_probe_packet(&pkt, &state_by_pid, &mut states, tracks, &mut first_pts)
            {
                active_states = active_states.saturating_sub(1);
            }
        }
    }

    for state in &mut states {
        let track_index = state.track_index;
        state.finish(
            &mut tracks[track_index],
            packets_scanned >= STREAM_PROBE_PACKET_LIMIT,
        );
        report.budget_exhausted |= state.metadata_report.budget_exhausted;
        if state.metadata_report.status == crate::ProbeStatus::Incomplete {
            report.status = state.metadata_report.status;
        }
        report.warnings.append(&mut state.metadata_report.warnings);
        for caption in state.caption_services.drain(..) {
            if captions.len() < 256 && !captions.contains(&caption) {
                captions.push(caption);
            }
        }
    }

    Ok(first_pts)
}

fn process_stream_probe_packet(
    pkt: &[u8],
    state_by_pid: &[Option<usize>; TS_PID_COUNT],
    states: &mut [TsStreamProbeState],
    tracks: &mut [RawTrack],
    first_pts: &mut Option<u64>,
) -> bool {
    let pid = ts_pid(pkt);
    let Some(state_index) = state_by_pid[usize::from(pid)] else {
        return false;
    };
    let Some(state) = states.get_mut(state_index) else {
        return false;
    };
    if state.done() {
        return false;
    }

    let payload = ts_payload(pkt);
    if payload.is_empty() {
        return false;
    }

    let payload = if (pkt[1] & 0x40) != 0 {
        let pts = extract_pts_from_pes(payload);
        if first_pts.is_none() {
            *first_pts = pts;
        }
        state.record_pts(pts);
        let payload = strip_pes_header(payload).unwrap_or(payload);
        match state.codec_name {
            Some(Codec::PcmBluray) => {
                read_bluray_lpcm_header(payload, &mut tracks[state.track_index]);
            }
            Some(Codec::S302m) => read_s302m_header(payload, &mut tracks[state.track_index]),
            _ => {}
        }
        payload
    } else {
        payload
    };
    if payload.is_empty() {
        return false;
    }

    let was_done = state.done();
    let track_index = state.track_index;
    state.push_payload(payload, &mut tracks[track_index]);
    !was_done && state.done()
}

/// Reads the channel count, sample rate and sample size from the four-byte
/// header that starts every Blu-ray LPCM PES payload: a 16-bit frame size, a
/// channel assignment and sampling frequency nibble each, then two bits of
/// sample size. Reserved codes leave the fields unset.
fn read_bluray_lpcm_header(payload: &[u8], track: &mut RawTrack) {
    if track.channels.is_some() {
        return;
    }
    let [_, _, assignment, size, ..] = *payload else {
        return;
    };
    // Channels per assignment code: mono, stereo, 3/0, 2/1, 3/1, 2/2, 3/2,
    // 3/2+LFE, 3/4, 3/4+LFE.
    const CHANNELS: [u8; 16] = [0, 1, 0, 2, 3, 3, 4, 4, 5, 6, 7, 8, 0, 0, 0, 0];
    let channels = CHANNELS[usize::from(assignment >> 4)];
    if channels == 0 {
        return;
    }
    track.channels = Some(i32::from(channels));
    track.metadata.sample_rate = match assignment & 0x0f {
        1 => Some(48_000),
        4 => Some(96_000),
        5 => Some(192_000),
        _ => None,
    };
    track.metadata.sample_bit_depth = match size >> 6 {
        1 => Some(16),
        2 => Some(20),
        3 => Some(24),
        _ => None,
    };
}

/// Reads the channel count and sample size from the four-byte SMPTE 302M
/// header that starts every PES payload: a 16-bit payload size, two bits of
/// channel count, eight of channel identification, two of sample size and
/// four of alignment. The sample rate is always 48 kHz.
fn read_s302m_header(payload: &[u8], track: &mut RawTrack) {
    if track.channels.is_some() {
        return;
    }
    let [_, _, flags, size, ..] = *payload else {
        return;
    };
    let sample_bit_depth = match (size >> 4) & 0x03 {
        0 => 16,
        1 => 20,
        2 => 24,
        _ => return,
    };
    track.channels = Some(2 * (i32::from(flags >> 6) + 1));
    track.metadata.sample_rate = Some(48_000);
    track.metadata.sample_bit_depth = Some(sample_bit_depth);
}

struct TsStreamProbeState {
    track_index: usize,
    kind: TrackKind,
    codec_name: Option<Codec>,
    budget: ProbeBudget,
    buffer: Vec<u8>,
    pts_values: Vec<u64>,
    complete: bool,
    metadata_report: crate::ProbeReport,
    caption_services: Vec<crate::CaptionService>,
}

impl TsStreamProbeState {
    fn new(track_index: usize, kind: TrackKind, codec_name: Option<Codec>) -> Self {
        Self {
            track_index,
            kind,
            codec_name,
            budget: ProbeBudget::new(STREAM_PROBE_MAX_BYTES_PER_PID),
            buffer: Vec::new(),
            pts_values: Vec::new(),
            complete: false,
            metadata_report: Default::default(),
            caption_services: Vec::new(),
        }
    }

    fn done(&self) -> bool {
        self.complete || self.budget.exhausted()
    }

    fn record_pts(&mut self, pts: Option<u64>) {
        if self.kind != TrackKind::Video || self.pts_values.len() >= 8 {
            return;
        }
        if let Some(pts) = pts
            && self.pts_values.last().copied() != Some(pts)
        {
            self.pts_values.push(pts);
        }
    }

    fn push_payload(&mut self, payload: &[u8], track: &mut RawTrack) {
        let take = self.budget.consume(payload.len());
        if take > 0 {
            let before_len = self.buffer.len();
            self.buffer.extend_from_slice(&payload[..take]);
            let after_len = self.buffer.len();
            if self.should_probe_after_push(before_len, after_len, track) {
                self.probe(track);
            }
        }
    }

    fn finish(&mut self, track: &mut RawTrack, packet_budget_exhausted: bool) {
        let stopped_on_budget =
            !self.complete && (self.budget.exhausted() || packet_budget_exhausted);
        if !self.complete
            && self.codec_name == Some(Codec::Aac)
            && let Some(header) = find_adts_header_with_minimum(&self.buffer, 2)
            && let Some(bitrate) = header.bit_rate_bps
        {
            // Keep the normal 128-frame sampling target while reads remain;
            // expose a shorter final sample as an estimate, never a declaration.
            track.metadata.estimated_bitrate_bps = Some(u64::from(bitrate));
        }
        self.probe(track);
        if !self.complete || stopped_on_budget {
            let exhausted = self.budget.exhausted() || packet_budget_exhausted;
            self.metadata_report.budget_exhausted |= exhausted;
            self.metadata_report.status = crate::ProbeStatus::Incomplete;
            self.metadata_report.warnings.push(crate::ProbeWarning {
                code: if exhausted { warning::TS_STREAM_PROBE_BUDGET } else { warning::TS_STREAM_PROBE_INCOMPLETE }.into(),
                message: if exhausted {
                    "Transport stream enrichment reached its read budget before all requested metadata was established"
                } else {
                    "Transport stream enrichment ended before all requested metadata was established"
                }.into(),
                stream_id: track.metadata.id.clone(),
                ..Default::default()
            });
        }
        if self.kind == TrackKind::Video
            && let Some(observed_fps) = estimate_frame_rate_from_pts(&self.pts_values)
            && should_use_pts_frame_rate(
                track.codec_name.as_ref(),
                track.frame_rate_fps,
                observed_fps,
            )
        {
            track.frame_rate_fps = Some(observed_fps);
        }
    }

    fn probe(&mut self, track: &mut RawTrack) {
        if self.complete || self.buffer.is_empty() {
            return;
        }
        if self.kind == TrackKind::Video {
            crate::codec::sei::annex_b(
                &self.buffer,
                track,
                &mut self.metadata_report,
                &mut self.caption_services,
            );
        }
        if !self.track_probe_needed(track) {
            self.complete = self.probe_complete(track);
            return;
        }

        match self.codec_name {
            Some(Codec::H264) => probe_h264_track(&self.buffer, track),
            Some(Codec::Hevc) => probe_hevc_track(&self.buffer, track),
            Some(Codec::Vc1) => probe_vc1_track(&self.buffer, track),
            Some(Codec::Mpeg1Video) | Some(Codec::Mpeg2Video) => {
                probe_mpeg_video_track(&self.buffer, track)
            }
            Some(Codec::Aac) => probe_aac_track(&self.buffer, track),
            Some(Codec::AacLatm) => probe_latm_track(&self.buffer, track),
            Some(Codec::Mp2) => probe_mpeg_audio_track(&self.buffer, track),
            Some(Codec::Ac3) => probe_ac3_track(&self.buffer, track),
            Some(Codec::Eac3) => probe_eac3_track(&self.buffer, track),
            Some(Codec::TrueHd) => probe_truehd_track(&self.buffer, track),
            Some(Codec::Dts) => probe_dts_track(&self.buffer, track),
            Some(Codec::Unknown) if self.kind == TrackKind::Audio => {
                probe_unknown_audio_track(&self.buffer, track);
                // Identification establishes the codec, not completion of its
                // metadata. Continue with that codec's bounded sampling rules.
                if track
                    .codec_name
                    .as_ref()
                    .is_some_and(|name| *name != Codec::Unknown)
                {
                    self.codec_name.clone_from(&track.codec_name);
                }
            }
            _ => {}
        }

        self.complete = self.probe_complete(track);
        if self.complete {
            self.buffer.clear();
        } else if self.buffer.len() > STREAM_PROBE_ROLLING_KEEP_BYTES * 2 {
            let keep_from = self.buffer.len() - STREAM_PROBE_ROLLING_KEEP_BYTES;
            self.buffer.drain(..keep_from);
        }
    }

    fn probe_complete(&self, track: &RawTrack) -> bool {
        match self.codec_name {
            Some(Codec::H264)
            | Some(Codec::Hevc)
            | Some(Codec::Vc1)
            | Some(Codec::Mpeg1Video)
            | Some(Codec::Mpeg2Video) => {
                track.width.is_some() && track.height.is_some() && self.pts_values.len() >= 8
            }
            Some(Codec::Aac) => {
                track.channels.is_some()
                    && track.audio_profile.is_some()
                    && (track.bit_rate_bps.is_some()
                        || track.metadata.estimated_bitrate_bps.is_some())
            }
            Some(Codec::AacLatm) | Some(Codec::Eac3) => {
                track.channels.is_some() && track.audio_profile.is_some()
            }
            Some(Codec::Mp2)
            | Some(Codec::Ac3)
            | Some(Codec::PcmBluray)
            | Some(Codec::S302m)
            | Some(Codec::Opus) => track.channels.is_some(),
            Some(Codec::TrueHd) => track.audio_profile.is_some(),
            Some(Codec::Dts) => {
                track.channels.is_some()
                    && track.audio_profile.as_deref().is_some_and(|profile| {
                        profile != "DTS"
                            && (!profile.starts_with("DTS-HD") || track.channels.unwrap_or(0) > 6)
                    })
            }
            Some(Codec::Unknown) if self.kind == TrackKind::Audio => {
                track.codec_name != Some(Codec::Unknown) && track.channels.is_some()
            }
            _ => false,
        }
    }

    fn track_probe_needed(&self, track: &RawTrack) -> bool {
        match self.codec_name {
            Some(Codec::H264)
            | Some(Codec::Hevc)
            | Some(Codec::Vc1)
            | Some(Codec::Mpeg1Video)
            | Some(Codec::Mpeg2Video) => track.width.is_none() || track.height.is_none(),
            Some(Codec::Aac) => {
                track.channels.is_none()
                    || track.audio_profile.is_none()
                    || (track.bit_rate_bps.is_none()
                        && track.metadata.estimated_bitrate_bps.is_none())
            }
            Some(Codec::AacLatm) | Some(Codec::Eac3) => {
                track.channels.is_none() || track.audio_profile.is_none()
            }
            Some(Codec::Mp2)
            | Some(Codec::Ac3)
            | Some(Codec::PcmBluray)
            | Some(Codec::S302m)
            | Some(Codec::Opus) => track.channels.is_none(),
            Some(Codec::TrueHd) => track.audio_profile.is_none(),
            Some(Codec::Dts) => !self.probe_complete(track),
            Some(Codec::Unknown) if self.kind == TrackKind::Audio => {
                track.codec_name == Some(Codec::Unknown) || track.channels.is_none()
            }
            _ => true,
        }
    }

    fn should_probe_after_push(
        &self,
        before_len: usize,
        after_len: usize,
        track: &RawTrack,
    ) -> bool {
        if after_len == 0 || !self.track_probe_needed(track) {
            return false;
        }
        if before_len == 0 || self.budget.exhausted() {
            return true;
        }

        match self.codec_name {
            Some(Codec::Aac) => crossed_probe_boundary(before_len, after_len, 64 * 1024, 16 * 1024),
            Some(Codec::H264)
            | Some(Codec::Hevc)
            | Some(Codec::Vc1)
            | Some(Codec::Mpeg1Video)
            | Some(Codec::Mpeg2Video) => {
                crossed_probe_boundary(before_len, after_len, 4 * 1024, 4 * 1024)
            }
            _ => crossed_probe_boundary(before_len, after_len, 2 * 1024, 2 * 1024),
        }
    }
}

fn crossed_probe_boundary(before_len: usize, after_len: usize, floor: usize, step: usize) -> bool {
    after_len >= floor && (before_len < floor || before_len / step != after_len / step)
}

fn is_plausible_frame_rate(frame_rate_fps: Option<f64>) -> bool {
    frame_rate_fps.is_some_and(|fps| (1.0..=240.0).contains(&fps))
}

fn should_use_pts_frame_rate(
    codec_name: Option<&Codec>,
    existing: Option<f64>,
    observed: f64,
) -> bool {
    if !is_plausible_frame_rate(Some(observed)) {
        return false;
    }
    if !is_plausible_frame_rate(existing) {
        return true;
    }
    if matches!(codec_name, Some(Codec::H264 | Codec::Hevc))
        && existing.is_some_and(|existing| observed < existing * 0.75)
    {
        return false;
    }
    true
}

fn estimate_frame_rate_from_pts(pts_values: &[u64]) -> Option<f64> {
    let mut sorted_pts = pts_values.to_vec();
    sorted_pts.sort_unstable();
    sorted_pts.dedup();

    let deltas: Vec<u64> = sorted_pts
        .windows(2)
        .filter_map(|window| window[1].checked_sub(window[0]))
        .filter(|delta| *delta > 0)
        .filter(|delta| is_plausible_frame_rate(Some(PTS_HZ / *delta as f64)))
        .collect();
    if deltas.is_empty() {
        return None;
    }

    let cadence_delta = choose_frame_cadence_delta(&deltas)?;
    let fps = PTS_HZ / cadence_delta as f64;
    if is_plausible_frame_rate(Some(fps)) {
        Some(fps)
    } else {
        None
    }
}

fn choose_frame_cadence_delta(deltas: &[u64]) -> Option<u64> {
    let mut sorted = deltas.to_vec();
    sorted.sort_unstable();

    let mut best_delta = None;
    let mut best_count = 0usize;
    let mut current_delta = sorted[0];
    let mut current_count = 0usize;
    for delta in sorted.iter().copied().chain(std::iter::once(u64::MAX)) {
        if delta == current_delta {
            current_count += 1;
            continue;
        }
        if current_count > best_count
            || (current_count == best_count && best_delta.is_none_or(|best| current_delta < best))
        {
            best_delta = Some(current_delta);
            best_count = current_count;
        }
        current_delta = delta;
        current_count = 1;
    }

    let reliable_count = if deltas.len() >= 4 { 2 } else { 1 };
    for candidate in sorted.iter().copied() {
        let count = sorted.iter().filter(|delta| **delta == candidate).count();
        if count >= reliable_count {
            return Some(candidate);
        }
    }
    best_delta
}

fn strip_pes_header(payload: &[u8]) -> Option<&[u8]> {
    if payload.len() < 9 {
        return None;
    }
    if payload[0] != 0x00 || payload[1] != 0x00 || payload[2] != 0x01 {
        return None;
    }
    let header_len = 9 + payload[8] as usize;
    payload.get(header_len..)
}

// ---------------------------------------------------------------------------
// Duration estimation via PTS
// ---------------------------------------------------------------------------

fn estimate_duration<T: Read + Seek>(
    stream: &mut T,
    file_size: u64,
    es_entries: &[EsEntry],
    layout: TsPacketLayout,
    first_pts_hint: Option<u64>,
) -> Option<f64> {
    if es_entries.is_empty() || file_size < layout.raw_packet_size as u64 {
        return None;
    }

    let mut pes_pid_lookup = [false; TS_PID_COUNT];
    let mut has_pes_pid = false;
    for entry in es_entries
        .iter()
        .filter(|entry| is_pes_stream_type(entry.stream_type))
    {
        pes_pid_lookup[usize::from(entry.pid)] = true;
        has_pes_pid = true;
    }
    if !has_pes_pid {
        return None;
    }

    let first_pts = first_pts_hint
        .or_else(|| {
            find_pts_near(
                stream,
                file_size,
                0,
                true,
                &pes_pid_lookup,
                FAST_DURATION_PROBE_PACKETS,
                layout,
            )
        })
        .or_else(|| {
            find_pts_near(
                stream,
                file_size,
                0,
                true,
                &pes_pid_lookup,
                FALLBACK_DURATION_PROBE_PACKETS,
                layout,
            )
        })?;

    estimate_duration_from_first_pts(
        stream,
        file_size,
        &pes_pid_lookup,
        layout,
        first_pts,
        FAST_DURATION_PROBE_PACKETS,
    )
    .or_else(|| {
        estimate_duration_from_first_pts(
            stream,
            file_size,
            &pes_pid_lookup,
            layout,
            first_pts,
            FALLBACK_DURATION_PROBE_PACKETS,
        )
    })
}

fn estimate_duration_from_first_pts<T: Read + Seek>(
    stream: &mut T,
    file_size: u64,
    pes_pid_lookup: &[bool; TS_PID_COUNT],
    layout: TsPacketLayout,
    first_pts: u64,
    packet_limit: usize,
) -> Option<f64> {
    let tail_start = file_size.saturating_sub(layout.raw_packet_size as u64 * packet_limit as u64);
    let last_pts = find_pts_near(
        stream,
        file_size,
        tail_start,
        false,
        pes_pid_lookup,
        packet_limit,
        layout,
    );

    let ticks = (last_pts? + (1_u64 << 33) - first_pts) % (1_u64 << 33);
    // Equal timestamps and backward resets do not establish a 26-hour movie.
    (ticks > 0 && ticks < (1_u64 << 32)).then_some(ticks as f64 / PTS_HZ)
}

fn is_pes_stream_type(stream_type: u8) -> bool {
    matches!(
        stream_type,
        0x01 | 0x02
            | 0x03
            | 0x04
            | 0x06
            | 0x0F
            | 0x10
            | 0x11
            | 0x1B
            | 0x24
            | 0x42
            | 0x81
            | 0x82
            | 0x83
            | 0x84
            | 0x85
            | 0x86
            | 0x87
            | 0x90
            | 0x92
            | 0xA1
            | 0xA2
            | 0xC1
            | 0xC2
            | 0xCF
            | 0xD2
            | 0xD4
            | 0xDB
            | 0xEA
    )
}

fn find_pts_near<T: Read + Seek>(
    stream: &mut T,
    file_size: u64,
    start_pos: u64,
    first_match: bool,
    pes_pid_lookup: &[bool; TS_PID_COUNT],
    max_packets: usize,
    layout: TsPacketLayout,
) -> Option<u64> {
    let aligned_start = start_pos - (start_pos % layout.raw_packet_size as u64);
    stream.seek(SeekFrom::Start(aligned_start)).ok()?;
    // One byte past the end still makes the final read that finds the end, so
    // a short file reads exactly as it would into a full-size buffer.
    let read_size = (max_packets * layout.raw_packet_size).min(
        usize::try_from(file_size.saturating_sub(aligned_start).saturating_add(1))
            .unwrap_or(usize::MAX),
    );
    let mut data = vec![0u8; read_size];
    let n = read_full(stream, &mut data);
    data.truncate(n);

    let mut result = None;
    let mut offset = first_packet_offset(&data, layout);

    while offset + layout.raw_packet_size <= data.len() {
        if data[offset + layout.sync_offset] != SYNC_BYTE {
            offset += 1;
            continue;
        }

        let packet_start = offset + layout.sync_offset;
        let pkt = &data[packet_start..packet_start + TS_PACKET_SIZE];
        let pid = ts_pid(pkt);
        if pes_pid_lookup[usize::from(pid)] && (pkt[1] & 0x40) != 0 {
            let payload = ts_payload(pkt);
            if let Some(pts) = extract_pts_from_pes(payload)
                && result.is_none_or(|previous| {
                    if first_match {
                        pts_after(previous, pts)
                    } else {
                        pts_after(pts, previous)
                    }
                })
            {
                result = Some(pts);
            }
        }

        offset += layout.raw_packet_size;
    }

    result
}

fn pts_after(candidate: u64, previous: u64) -> bool {
    let delta = (candidate + (1_u64 << 33) - previous) % (1_u64 << 33);
    delta > 0 && delta < (1_u64 << 32)
}

fn extract_pts_from_pes(payload: &[u8]) -> Option<u64> {
    if payload.len() < 14 {
        return None;
    }
    if payload[0] != 0x00 || payload[1] != 0x00 || payload[2] != 0x01 {
        return None;
    }
    let pts_dts_flags = (payload[7] >> 6) & 0x03;
    if pts_dts_flags < 2 {
        return None;
    }
    parse_pts_bytes(&payload[9..14])
}

fn parse_pts_bytes(data: &[u8]) -> Option<u64> {
    if data[0] & 0x01 == 0 || data[2] & 0x01 == 0 || data[4] & 0x01 == 0 {
        return None;
    }

    Some(
        ((data[0] as u64 >> 1) & 0x07) << 30
            | (data[1] as u64) << 22
            | ((data[2] as u64 >> 1) & 0x7F) << 15
            | (data[3] as u64) << 7
            | (data[4] as u64 >> 1) & 0x7F,
    )
}

// ---------------------------------------------------------------------------
// PES reassembly
// ---------------------------------------------------------------------------

/// Hands each packet of the transport stream `source` whose pid is in
/// `pids` to `each`, in file order, until `each` returns `false`, the stream
/// ends or `limit` bytes of it have been read. The packet layout (188, 192
/// or 204 bytes) is detected as the probe detects it.
///
/// A stream that loses packet sync before its end and cannot regain it is
/// malformed: it is no transport stream, or it is scrambled.
pub(crate) fn each_packet(
    source: &mut dyn crate::source::MediaSource,
    pids: std::ops::RangeInclusive<u16>,
    limit: u64,
    mut each: impl FnMut(u16, &[u8; TS_PACKET_SIZE]) -> bool,
) -> Result<(), ProbeError> {
    let file_size = source.seek(SeekFrom::End(0)).map_err(ProbeError::from)?;
    let mut file = std::io::BufReader::with_capacity(
        READ_BUFFER_BYTES.min(file_size.saturating_add(1)) as usize,
        source,
    );
    file.seek(SeekFrom::Start(0)).map_err(ProbeError::from)?;
    let layout = detect_ts_packet_layout(&mut file, file_size)?;
    let mut raw = vec![0; layout.raw_packet_size];
    let mut packet = [0; TS_PACKET_SIZE];
    let mut read = 0_u64;
    while read < limit {
        if !read_ts_packet(&mut file, layout, &mut raw, &mut packet)? {
            let at = file.stream_position().map_err(ProbeError::from)?;
            if file_size.saturating_sub(at) >= layout.raw_packet_size as u64 {
                return Err(ProbeError::Malformed(
                    "transport stream lost packet sync".into(),
                ));
            }
            break;
        }
        read += layout.raw_packet_size as u64;
        let pid = ts_pid(&packet);
        if pids.contains(&pid) && !each(pid, &packet) {
            break;
        }
    }
    Ok(())
}

/// One PES packet's payload and presentation time.
pub(crate) struct Pes {
    /// The presentation time in 90 kHz ticks; `None` when the header has none.
    pub pts: Option<u64>,
    /// The bytes after the PES header.
    pub payload: Vec<u8>,
}

/// Reassembles one pid's PES packets from its transport packets.
///
/// A packet is complete when it holds the length its header declares. A
/// packet that runs past that length, is cut off by the next packet's start,
/// declares no length, or whose header does not fit its first transport
/// packet is dropped, as are transport packets flagged with an error. So
/// memory is bounded by the largest declarable PES packet, 64 KiB.
#[derive(Default)]
pub(crate) struct PesAssembler {
    current: Option<Pes>,
    /// Payload bytes the current packet's header declares.
    expected: usize,
}

impl PesAssembler {
    /// Takes the pid's next transport packet; returns the PES packet it
    /// completes.
    pub(crate) fn push(&mut self, packet: &[u8; TS_PACKET_SIZE]) -> Option<Pes> {
        if packet[1] & 0x80 != 0 {
            return None;
        }
        let payload = ts_payload(packet);
        if payload.is_empty() {
            return None;
        }
        if packet[1] & 0x40 != 0 {
            self.current = None;
            let (pes, expected) = Self::start(payload)?;
            self.current = Some(pes);
            self.expected = expected;
        } else {
            let current = self.current.as_mut()?;
            current.payload.extend_from_slice(payload);
        }
        let length = self.current.as_ref()?.payload.len();
        if length > self.expected {
            self.current = None;
        } else if length == self.expected {
            return self.current.take();
        }
        None
    }

    /// The PES packet a unit start begins, and the payload length its header
    /// declares.
    fn start(payload: &[u8]) -> Option<(Pes, usize)> {
        if payload.len() < 9 || payload[..3] != [0, 0, 1] {
            return None;
        }
        let length = usize::from(u16::from_be_bytes([payload[4], payload[5]]));
        let header = 9 + usize::from(payload[8]);
        let expected = (length + 6).checked_sub(header).filter(|_| length != 0)?;
        let body = payload.get(header..)?;
        let pts = if payload[7] & 0x80 != 0 && header >= 14 {
            parse_pts_bytes(&payload[9..14])
        } else {
            None
        };
        let mut bytes = Vec::with_capacity(expected);
        bytes.extend_from_slice(body);
        Some((
            Pes {
                pts,
                payload: bytes,
            },
            expected,
        ))
    }
}

// ---------------------------------------------------------------------------
// TS packet helpers
// ---------------------------------------------------------------------------

fn ts_pid(pkt: &[u8]) -> u16 {
    ((pkt[1] as u16 & 0x1F) << 8) | pkt[2] as u16
}

fn ts_payload(pkt: &[u8]) -> &[u8] {
    let adaptation_field_control = (pkt[3] >> 4) & 0x03;
    let offset = match adaptation_field_control {
        0b01 => 4,
        0b11 => {
            let af_length = pkt[4] as usize;
            5 + af_length
        }
        _ => return &[],
    };

    if offset >= TS_PACKET_SIZE {
        &[]
    } else {
        &pkt[offset..]
    }
}

fn read_ts_packet<T: Read + Seek>(
    stream: &mut T,
    layout: TsPacketLayout,
    raw_packet: &mut [u8],
    packet: &mut [u8; TS_PACKET_SIZE],
) -> Result<bool, ProbeError> {
    let n = read_full(stream, raw_packet);
    if n < layout.raw_packet_size {
        return Ok(false);
    }
    if raw_packet[layout.sync_offset] != SYNC_BYTE && !resync(stream, layout, raw_packet)? {
        return Ok(false);
    }
    packet.copy_from_slice(&raw_packet[layout.sync_offset..layout.sync_offset + TS_PACKET_SIZE]);
    Ok(true)
}

fn resync<T: Read + Seek>(
    stream: &mut T,
    layout: TsPacketLayout,
    raw_packet: &mut [u8],
) -> Result<bool, ProbeError> {
    let current = stream.stream_position().map_err(ProbeError::from)?;
    let rewind = current.saturating_sub((layout.raw_packet_size - 1) as u64);

    for offset in 0..layout.raw_packet_size {
        let candidate_start = rewind + offset as u64;
        stream
            .seek(SeekFrom::Start(candidate_start))
            .map_err(ProbeError::from)?;
        if read_full(stream, raw_packet) < layout.raw_packet_size {
            return Ok(false);
        }
        if raw_packet[layout.sync_offset] == SYNC_BYTE {
            return Ok(true);
        }
    }

    Ok(false)
}

fn detect_ts_packet_layout<T: Read + Seek>(
    stream: &mut T,
    file_size: u64,
) -> Result<TsPacketLayout, ProbeError> {
    let current = stream.stream_position().map_err(ProbeError::from)?;
    stream.seek(SeekFrom::Start(0)).map_err(ProbeError::from)?;

    // As with timestamp scans, one byte past the end reads what the full probe would.
    let probe_len = (TS_FEC_PACKET_SIZE * 100)
        .min(usize::try_from(file_size.saturating_add(1)).unwrap_or(usize::MAX));
    let mut probe = vec![0u8; probe_len];
    let n = read_full(stream, &mut probe);
    probe.truncate(n);

    stream
        .seek(SeekFrom::Start(current))
        .map_err(ProbeError::from)?;

    let candidates = [
        TsPacketLayout {
            raw_packet_size: TS_PACKET_SIZE,
            sync_offset: 0,
        },
        TsPacketLayout {
            raw_packet_size: TS_DVHS_PACKET_SIZE,
            sync_offset: 4,
        },
        TsPacketLayout {
            raw_packet_size: TS_FEC_PACKET_SIZE,
            sync_offset: 0,
        },
    ];

    candidates
        .into_iter()
        .max_by_key(|layout| packet_layout_score(&probe, *layout))
        .ok_or_else(|| ProbeError::Malformed("unable to determine TS packet layout".into()))
}

fn packet_layout_score(data: &[u8], layout: TsPacketLayout) -> usize {
    if data.len() < layout.raw_packet_size
        || layout.sync_offset + TS_PACKET_SIZE > layout.raw_packet_size
    {
        return 0;
    }

    scan::score_ts_packet_layout(data, layout.raw_packet_size, layout.sync_offset, SYNC_BYTE)
}

fn first_packet_offset(data: &[u8], layout: TsPacketLayout) -> usize {
    let max_offset = layout.raw_packet_size.min(data.len());
    for offset in 0..max_offset {
        if offset + layout.sync_offset >= data.len() {
            break;
        }
        if data[offset + layout.sync_offset] != SYNC_BYTE {
            continue;
        }
        let next = offset + layout.raw_packet_size + layout.sync_offset;
        if next >= data.len() || data[next] == SYNC_BYTE {
            return offset;
        }
    }
    0
}

fn read_full<T: Read>(reader: &mut T, buf: &mut [u8]) -> usize {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(_) => break,
        }
    }
    total
}

#[cfg(test)]
mod tests;
