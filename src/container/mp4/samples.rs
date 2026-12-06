//! Bounded reads of sample payloads for video headers, HDR10+ and audio
//! profiles.

use super::*;
use crate::Codec;
use crate::warning;

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
pub(super) struct Mp4SampleReadKey {
    pub(super) offset: u64,
    pub(super) size: usize,
}

pub(super) fn scan_mp4_sample_probes(
    file: &mut dyn crate::source::MediaSource,
    lookup: &TrackLookup,
    tracks: &mut [ParsedMp4Track],
    profile: ProbeDepth,
    report: &mut crate::ProbeReport,
) -> Vec<crate::CaptionService> {
    if profile.skips_deep_probes() {
        return Vec::new();
    }

    let audio_probe_needed = tracks.iter().any(|track| {
        track.raw.kind == TrackKind::Audio
            && matches!(
                track.raw.codec_name,
                Some(Codec::Ac3 | Codec::Eac3 | Codec::TrueHd | Codec::Dts)
            )
            && audio_profile_probe_spec(track.raw.codec_name.as_ref()).prefix_bytes > 0
    });
    let hdr10plus_probe_needed = profile == ProbeDepth::Full
        && tracks.iter().any(|track| {
            track.raw.kind == TrackKind::Video
                && matches!(
                    track.raw.codec_name,
                    Some(
                        Codec::H264
                            | Codec::Hevc
                            | Codec::Av1
                            | Codec::Vp8
                            | Codec::Vp9
                            | Codec::Mpeg1Video
                            | Codec::Mpeg2Video
                            | Codec::Mpeg4
                            | Codec::Vc1
                            | Codec::Mjpeg
                    )
                )
        });
    if !audio_probe_needed && !hdr10plus_probe_needed {
        return Vec::new();
    }

    let mut sample_cache = HashMap::new();
    let mut captions = Vec::new();

    if audio_probe_needed {
        scan_mp4_audio_profiles_with_cache(file, &mut sample_cache, lookup, tracks, report);
    }
    if hdr10plus_probe_needed {
        scan_mp4_video_metadata_with_cache(
            file,
            &mut sample_cache,
            lookup,
            tracks,
            report,
            &mut captions,
        );
    }
    captions
}

pub(super) fn scan_mp4_video_metadata_with_cache(
    file: &mut dyn crate::source::MediaSource,
    sample_cache: &mut HashMap<Mp4SampleReadKey, Vec<u8>>,
    lookup: &TrackLookup,
    tracks: &mut [ParsedMp4Track],
    report: &mut crate::ProbeReport,
    captions: &mut Vec<crate::CaptionService>,
) {
    let mut remaining = 8 * 1024 * 1024_usize;
    for parsed in tracks
        .iter_mut()
        .filter(|track| track.raw.kind == TrackKind::Video)
    {
        if !matches!(
            parsed.raw.codec_name,
            Some(
                Codec::H264
                    | Codec::Hevc
                    | Codec::Av1
                    | Codec::Vp8
                    | Codec::Vp9
                    | Codec::Mpeg1Video
                    | Codec::Mpeg2Video
                    | Codec::Mpeg4
                    | Codec::Vc1
                    | Codec::Mjpeg
            )
        ) {
            continue;
        }
        let ranges = parsed
            .track_id
            .and_then(|id| lookup.by_id(Some(id)))
            .and_then(track_sample_ranges);
        let Some((ranges, complete)) = ranges else {
            sample_probe_warning(
                report,
                &parsed.raw,
                warning::SAMPLE_REFERENCES_UNAVAILABLE,
                false,
            );
            continue;
        };
        if !complete {
            sample_probe_warning(
                report,
                &parsed.raw,
                warning::VIDEO_ENRICHMENT_SAMPLE_LIMIT,
                true,
            );
        }
        let nal_length_size = if parsed.raw.codec_name == Some(Codec::H264) {
            parsed
                .raw
                .codec_private
                .as_deref()
                .and_then(|bytes| bytes.get(4))
                .map_or(4, |byte| usize::from(byte & 3) + 1)
        } else {
            parsed
                .raw
                .codec_private
                .as_deref()
                .map(crate::codec::hevc::hevc_nal_length_size)
                .unwrap_or(4)
        };
        for (offset, size) in ranges {
            let limit = remaining.min(HDR10PLUS_SAMPLE_LIMIT_BYTES as usize);
            if size > limit {
                sample_probe_warning(
                    report,
                    &parsed.raw,
                    warning::VIDEO_ENRICHMENT_BYTE_LIMIT,
                    true,
                );
                continue;
            }
            remaining -= size;
            let Some(bytes) = read_cached_mp4_range(file, sample_cache, offset, size) else {
                sample_probe_warning(report, &parsed.raw, warning::SAMPLE_READ_INCOMPLETE, false);
                continue;
            };
            match parsed.raw.codec_name {
                Some(Codec::Av1) => {
                    parsed.raw.metadata.hdr.hdr10plus_examined = true;
                    crate::codec::av1::enrich(&mut parsed.raw, &bytes, report);
                }
                Some(Codec::H264 | Codec::Hevc) => crate::codec::sei::length_prefixed(
                    &bytes,
                    nal_length_size,
                    &mut parsed.raw,
                    report,
                    captions,
                ),
                _ => {
                    crate::codec::picture_headers::enrich(&mut parsed.raw, &bytes);
                    crate::codec::sei::annex_b(&bytes, &mut parsed.raw, report, captions);
                }
            }
        }
    }
}

pub(super) fn sample_probe_warning(
    report: &mut crate::ProbeReport,
    track: &RawTrack,
    code: &str,
    budget: bool,
) {
    report.status = crate::ProbeStatus::Incomplete;
    report.budget_exhausted |= budget;
    if !report
        .warnings
        .iter()
        .any(|warning| warning.code == code && warning.stream_id == track.metadata.id)
    {
        report.warnings.push(crate::ProbeWarning {
            code: code.into(),
            message: "MP4 sample enrichment is incomplete; undetected metadata remains unknown"
                .into(),
            stream_id: track.metadata.id.clone(),
            ..Default::default()
        });
    }
}

/// The start and end of the chunk that ends last in a track's sample table,
/// in one pass over its chunks and sample sizes with no allocation. `None`
/// when the table is absent, empty or inconsistent, so nothing is claimed
/// from it.
pub(super) fn last_chunk_extent(track: &mp4parse::Track) -> Option<(u64, u64)> {
    let sizes = track.stsz.as_ref()?;
    // QuickTime sound counts audio samples in `stsc`, and a constant
    // `stsz` size is often 1 whatever the real bytes are, so compressed
    // sound would be overstated. Only a per-sample table is trusted there.
    if sizes.sample_size != 0 && track.track_type == mp4parse::TrackType::Audio {
        return None;
    }
    let chunks = &track.stco.as_ref()?.offsets;
    let mapping = &track.stsc.as_ref()?.samples;
    if mapping.first()?.first_chunk != 1 {
        return None;
    }
    let total = if sizes.sample_size == 0 {
        sizes.sample_sizes.len() as u64
    } else {
        let mut sum = 0_u64;
        for entry in &track.stts.as_ref()?.samples {
            sum = sum.checked_add(u64::from(entry.sample_count))?;
        }
        sum
    };
    let mut map_index = 0;
    let mut sample_index = 0_u64;
    let mut furthest: Option<(u64, u64)> = None;
    for (chunk_index, &offset) in chunks.iter().enumerate() {
        if sample_index == total {
            break;
        }
        while let Some(next) = mapping.get(map_index + 1) {
            if next.first_chunk <= mapping[map_index].first_chunk {
                return None;
            }
            if u64::from(next.first_chunk) > chunk_index as u64 + 1 {
                break;
            }
            map_index += 1;
        }
        // A mapping that promises more samples than the table holds is held
        // to the samples there are.
        let count = u64::from(mapping[map_index].samples_per_chunk).min(total - sample_index);
        if count == 0 {
            continue;
        }
        let bytes = if sizes.sample_size == 0 {
            // `count` is at most the sizes left, so the range is in bounds.
            let first = usize::try_from(sample_index).ok()?;
            let last = first.checked_add(usize::try_from(count).ok()?)?;
            sizes
                .sample_sizes
                .get(first..last)?
                .iter()
                .map(|&size| u64::from(size))
                .sum()
        } else {
            u64::from(sizes.sample_size).checked_mul(count)?
        };
        sample_index += count;
        let end = offset.checked_add(bytes)?;
        if furthest.is_none_or(|(_, last_end)| end > last_end) {
            furthest = Some((offset, end));
        }
    }
    furthest
}

/// Follow chunk mappings, including interleaved tracks, without walking payloads.
pub(super) fn track_sample_ranges(track: &mp4parse::Track) -> Option<(Vec<(u64, usize)>, bool)> {
    track_sample_ranges_bounded(track, 16)
}

pub(super) fn track_sample_ranges_bounded(
    track: &mp4parse::Track,
    limit: u32,
) -> Option<(Vec<(u64, usize)>, bool)> {
    let sizes = track.stsz.as_ref()?;
    let chunks = &track.stco.as_ref()?.offsets;
    let mapping = &track.stsc.as_ref()?.samples;
    if mapping.first()?.first_chunk != 1 {
        return None;
    }
    // The count is only compared with how many samples were taken, never
    // more than `limit`, so it is summed only until it passes that. A track
    // whose table is shared or long then costs no more than its first
    // entries. (A sum that overflowed would need billions of entries, far
    // more than the metadata budget can hold.)
    let enough = u64::from(limit) + 1;
    let count = if sizes.sample_size == 0 {
        sizes.sample_sizes.len() as u64
    } else {
        let mut sum = 0_u64;
        for sample in &track.stts.as_ref()?.samples {
            sum = sum.checked_add(u64::from(sample.sample_count))?;
            if sum >= enough {
                break;
            }
        }
        sum
    }
    .min(enough);
    let mut ranges = Vec::new();
    let mut map_index = 0;
    let mut sample_index = 0;
    for (chunk_index, chunk_offset) in chunks.iter().enumerate().take(limit as usize) {
        while let Some(next) = mapping.get(map_index + 1) {
            if next.first_chunk <= mapping[map_index].first_chunk {
                return None;
            }
            if u64::from(next.first_chunk) > chunk_index as u64 + 1 {
                break;
            }
            map_index += 1;
        }
        let entry = &mapping[map_index];
        if entry.samples_per_chunk == 0 || entry.sample_description_index != 1 {
            return None;
        }
        let mut offset = *chunk_offset;
        for _ in 0..entry.samples_per_chunk.min(limit) {
            if ranges.len() == limit as usize || sample_index as u64 == count {
                return Some((ranges, sample_index as u64 == count));
            }
            let size = if sizes.sample_size == 0 {
                *sizes.sample_sizes.get(sample_index)?
            } else {
                sizes.sample_size
            } as usize;
            if size == 0 {
                return None;
            }
            ranges.push((offset, size));
            offset = offset.checked_add(size as u64)?;
            sample_index += 1;
        }
        if entry.samples_per_chunk >= limit {
            break;
        }
    }
    if ranges.is_empty() {
        None
    } else {
        Some((ranges, sample_index as u64 == count))
    }
}

pub(super) fn scan_mp4_audio_profiles_with_cache(
    file: &mut dyn crate::source::MediaSource,
    sample_cache: &mut HashMap<Mp4SampleReadKey, Vec<u8>>,
    lookup: &TrackLookup,
    tracks: &mut [ParsedMp4Track],
    report: &mut crate::ProbeReport,
) {
    let mut remaining = 4 * 1024 * 1024_usize;
    for parsed_track in tracks
        .iter_mut()
        .filter(|track| track.raw.kind == TrackKind::Audio)
    {
        if !matches!(
            parsed_track.raw.codec_name,
            Some(Codec::Ac3 | Codec::Eac3 | Codec::TrueHd | Codec::Dts)
        ) {
            continue;
        }
        let probe_spec = audio_profile_probe_spec(parsed_track.raw.codec_name.as_ref());
        if probe_spec.prefix_bytes == 0 {
            continue;
        }

        let Some(mp4_track) = parsed_track
            .track_id
            .and_then(|track_id| lookup.by_id(Some(track_id)))
            .or_else(|| lookup.first_audio())
        else {
            continue;
        };

        let Some((ranges, complete)) = track_sample_ranges(mp4_track) else {
            sample_probe_warning(
                report,
                &parsed_track.raw,
                warning::SAMPLE_REFERENCES_UNAVAILABLE,
                false,
            );
            continue;
        };
        if !complete {
            sample_probe_warning(
                report,
                &parsed_track.raw,
                warning::AUDIO_ENRICHMENT_SAMPLE_LIMIT,
                true,
            );
        }
        for (offset, size) in ranges {
            let cost = size
                .min(probe_spec.prefix_bytes)
                .saturating_add(size.min(probe_spec.suffix_bytes));
            let Some(left) = remaining.checked_sub(cost) else {
                sample_probe_warning(
                    report,
                    &parsed_track.raw,
                    warning::AUDIO_ENRICHMENT_BYTE_LIMIT,
                    true,
                );
                break;
            };
            remaining = left;
            let Some((prefix, suffix)) = read_audio_profile_probe_bytes_cached(
                file,
                sample_cache,
                offset,
                size as u64,
                probe_spec,
            ) else {
                sample_probe_warning(
                    report,
                    &parsed_track.raw,
                    warning::SAMPLE_READ_INCOMPLETE,
                    false,
                );
                continue;
            };

            let dolby_header = match parsed_track.raw.codec_name {
                Some(Codec::Ac3) => crate::codec::ac3::find_ac3_header(&prefix),
                Some(Codec::Eac3) => crate::codec::ac3::find_eac3_header(&prefix),
                _ => None,
            };
            if let Some(header) = dolby_header {
                header.apply(&mut parsed_track.raw);
            }
            merge_audio_profile(
                &mut parsed_track.raw.audio_profile,
                detect_audio_profile_from_probe_bytes(
                    parsed_track.raw.codec_name.as_ref(),
                    &prefix,
                    suffix.as_deref(),
                ),
            );
        }
    }
}

pub(super) fn read_audio_profile_probe_bytes_cached(
    file: &mut dyn crate::source::MediaSource,
    sample_cache: &mut HashMap<Mp4SampleReadKey, Vec<u8>>,
    sample_offset: u64,
    sample_size: u64,
    spec: crate::codec::audio_profile::AudioProfileProbeSpec,
) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    let prefix_size = sample_size.min(spec.prefix_bytes as u64) as usize;
    if prefix_size == 0 {
        return None;
    }

    let prefix = read_cached_mp4_range(file, sample_cache, sample_offset, prefix_size)?;

    let suffix = if spec.suffix_bytes > 0 {
        let suffix_size = sample_size.min(spec.suffix_bytes as u64) as usize;
        let suffix_offset = sample_offset + sample_size.saturating_sub(suffix_size as u64);
        if suffix_offset >= sample_offset + prefix_size as u64 {
            read_cached_mp4_range(file, sample_cache, suffix_offset, suffix_size)
        } else {
            None
        }
    } else {
        None
    };

    Some((prefix, suffix))
}

pub(super) fn read_cached_mp4_range(
    file: &mut dyn crate::source::MediaSource,
    sample_cache: &mut HashMap<Mp4SampleReadKey, Vec<u8>>,
    offset: u64,
    size: usize,
) -> Option<Vec<u8>> {
    let key = Mp4SampleReadKey { offset, size };
    match sample_cache.entry(key) {
        Entry::Occupied(entry) => Some(entry.get().clone()),
        Entry::Vacant(entry) => {
            file.seek(SeekFrom::Start(offset)).ok()?;
            let bytes = crate::source::read_exact_vec(file, size).ok()?;
            Some(entry.insert(bytes).clone())
        }
    }
}
