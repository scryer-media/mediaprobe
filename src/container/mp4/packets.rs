//! Every sample of an MP4, for [`crate::packets`], [`crate::PacketIndex`]
//! and [`crate::PacketPush`].
//!
//! The movie box is read into memory, within
//! [`PacketOptions::max_index_bytes`], and parsed by `mp4parse` after the
//! same bounding the probe applies. Nothing else is read for the index: a
//! sample's position, size and times come from the tables, and its bytes
//! stay in the file until the caller reads them.
//!
//! Each track is walked with a cursor over its tables, so the walk holds
//! the tables and a few integers per track, never a list of samples. The
//! tracks are merged by file offset with a heap, so the samples come in
//! file order, and each track's in decode order.

use super::*;
use crate::packets::packet_errors::*;
use crate::packets::{Packet, PacketData, PacketEdit, PacketError, PacketOptions, PacketStream};
use crate::source::MediaSource;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

pub(crate) mod push;

/// Top-level boxes walked before the movie box. A file has a handful; one
/// that has more is refused rather than walked without end.
pub(crate) const MAX_TOP_LEVEL_BOXES: usize = 1 << 16;

/// A movie box's sample index, walked in file order.
pub(crate) struct Mp4Index {
    streams: Vec<PacketStream>,
    movie_timescale: Option<u32>,
    tracks: Vec<Walk>,
    next: BinaryHeap<Reverse<(u64, usize)>>,
    max_packet: u64,
    done: bool,
    /// The track defaults of a fragmented movie; `None` when it is not one.
    fragments: Option<Vec<Trex>>,
}

/// A track's fragment defaults (`trex`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Trex {
    pub(crate) track_id: u32,
    pub(crate) duration: u32,
    pub(crate) size: u32,
    pub(crate) flags: u32,
}

/// One track's tables and its position in them.
struct Walk {
    id: u32,
    /// The constant sample size, or 0 when `sizes` lists each.
    size: u32,
    sizes: Vec<u32>,
    chunks: Vec<u64>,
    /// (first chunk, samples per chunk), first chunks counted from 1.
    stsc: Vec<(u32, u32)>,
    stts: Vec<(u32, u32)>,
    ctts: Vec<(u32, i64)>,
    stss: Option<Vec<u32>>,
    /// Samples the walk yields: the table's samples that a chunk holds.
    total: u64,

    sample: u64,
    chunk: usize,
    chunk_left: u32,
    stsc_at: usize,
    offset: u64,
    dts: i64,
    stts_at: usize,
    stts_left: u32,
    ctts_at: usize,
    ctts_left: u32,
    stss_at: usize,
}

/// The index of a seekable source; a fragmented movie is refused.
pub(crate) fn open(
    source: &mut dyn MediaSource,
    options: &PacketOptions,
) -> Result<Mp4Index, PacketError> {
    let index = Mp4Index::from_boxes(read_index(source, options.max_index_bytes())?, options)?;
    if index.fragments.is_some() {
        return Err(fragmented());
    }
    Ok(index)
}

pub(crate) fn fragmented() -> PacketError {
    PacketError::Unsupported {
        code: PACKETS_FRAGMENTED_UNSUPPORTED,
        format: "fragmented mp4".into(),
    }
}

/// The boxes of `data`, a run of whole boxes: (type, payload). The walk
/// stops at the first box that does not fit.
pub(crate) fn child_boxes(data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut rest = data;
    std::iter::from_fn(move || {
        let header = read_box_header_from_bytes(rest)?;
        let size = usize::try_from(header.size).ok()?;
        if size > rest.len() || header.header_size > size {
            return None;
        }
        let payload = &rest[header.header_size..size];
        rest = &rest[size..];
        Some((header.name, payload))
    })
}

fn child<'a>(data: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    child_boxes(data).find(|(n, _)| n == name).map(|(_, p)| p)
}

fn be_u32(data: &[u8], at: usize) -> Option<u32> {
    read_be_u32(data.get(at..)?)
}

/// What the box walk gives per track that `mp4parse` does not keep: the
/// handler type and the first sample entry's type, by track ID.
fn track_labels(moov: &[u8]) -> Vec<(u32, String, String)> {
    let fourcc = |b: Option<&[u8]>| {
        b.filter(|b| b.len() == 4)
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default()
    };
    child_boxes(moov)
        .filter(|(n, _)| n == b"trak")
        .filter_map(|(_, trak)| {
            let tkhd = child(trak, b"tkhd")?;
            let id = match tkhd.first()? {
                1 => be_u32(tkhd, 20)?,
                _ => be_u32(tkhd, 12)?,
            };
            let mdia = child(trak, b"mdia");
            let handler = fourcc(
                mdia.and_then(|m| child(m, b"hdlr"))
                    .and_then(|h| h.get(8..12)),
            );
            let entry = mdia
                .and_then(|m| child(m, b"minf"))
                .and_then(|m| child(m, b"stbl"))
                .and_then(|s| child(s, b"stsd"))
                .and_then(|s| s.get(8..))
                .and_then(|e| read_box_header_from_bytes(e).map(|h| h.name));
            Some((id, handler, fourcc(entry.as_ref().map(|n| &n[..]))))
        })
        .collect()
}

/// The `trex` defaults of a movie box with an `mvex`; `None` without one.
fn movie_extends(moov: &[u8]) -> Option<Vec<Trex>> {
    let mvex = child(moov, b"mvex")?;
    Some(
        child_boxes(mvex)
            .filter(|(n, _)| n == b"trex")
            .filter_map(|(_, t)| {
                Some(Trex {
                    track_id: be_u32(t, 4)?,
                    duration: be_u32(t, 12)?,
                    size: be_u32(t, 16)?,
                    flags: be_u32(t, 20)?,
                })
            })
            .collect(),
    )
}

impl Mp4Index {
    /// The index in `boxes`: whole top-level boxes, among them the movie
    /// box (`ftyp` and others are ignored).
    pub(crate) fn from_boxes(
        mut boxes: Vec<u8>,
        options: &PacketOptions,
    ) -> Result<Self, PacketError> {
        if boxes.len() as u64 > options.max_index_bytes() {
            return Err(PacketError::LimitExceeded {
                code: PACKETS_INDEX_TOO_LARGE,
                limit: options.max_index_bytes(),
                detail: format!("index of {} bytes", boxes.len()),
            });
        }
        let Some(moov) = child(&boxes, b"moov") else {
            return Err(PacketError::Malformed {
                code: PACKETS_INDEX_MISSING,
                detail: "no movie box".into(),
            });
        };
        let labels = track_labels(moov);
        let fragments = movie_extends(moov);
        sanitize_prepared_mp4_metadata(&mut boxes);
        bound_mp4parse_input(&mut boxes).map_err(|e| PacketError::malformed(e.to_string()))?;
        let ctx = mp4parse::read_mp4(&mut Cursor::new(boxes.as_slice()))
            .map_err(|e| PacketError::malformed(format!("mp4 parse: {e:?}")))?;
        let movie_timescale = ctx
            .timescale
            .and_then(|t| u32::try_from(t.0).ok())
            .filter(|t| *t > 0);
        let mut streams = Vec::new();
        let mut tracks = Vec::new();
        for track in ctx.tracks.iter() {
            let Some(id) = track.track_id else {
                continue;
            };
            let edits = match timing::track_edits(&boxes, id) {
                Some((_, edits)) => edits
                    .into_iter()
                    .map(|e| PacketEdit {
                        duration: e.duration,
                        media_time: e.media_time,
                        rate: e.rate,
                    })
                    .collect(),
                None => return Err(PacketError::malformed(format!("track {id} edit list"))),
            };
            // FFmpeg's rule for a missing media timescale: the movie's, else 1.
            let timescale = track
                .timescale
                .and_then(|t| u32::try_from(t.0).ok())
                .filter(|t| *t > 0)
                .or(movie_timescale)
                .unwrap_or(1);
            let walk = Walk::new(id, track)?;
            let (handler, codec) = labels
                .iter()
                .find(|l| l.0 == id)
                .map(|l| (l.1.clone(), l.2.clone()))
                .unwrap_or_default();
            streams.push(PacketStream {
                id,
                handler,
                codec,
                timescale,
                packets: fragments
                    .is_none()
                    .then(|| walk.as_ref().map_or(0, |w| w.total)),
                sync_table: track.stss.is_some(),
                edits,
            });
            if let Some(walk) = walk {
                tracks.push(walk);
            }
        }
        drop(boxes);
        let mut next = BinaryHeap::with_capacity(tracks.len());
        for (i, walk) in tracks.iter_mut().enumerate() {
            if walk.settle() {
                next.push(Reverse((walk.offset, i)));
            }
        }
        Ok(Self {
            streams,
            movie_timescale,
            tracks,
            next,
            max_packet: options.max_packet_bytes(),
            done: false,
            fragments,
        })
    }

    pub(crate) fn fragments(&self) -> Option<&[Trex]> {
        self.fragments.as_deref()
    }

    /// Packets taken so far and the next dts, per stream id, for a
    /// fragmented movie to continue from.
    pub(crate) fn positions(&self) -> Vec<(u32, u64, i64)> {
        self.tracks
            .iter()
            .map(|w| (w.id, w.sample, w.dts))
            .collect()
    }
}

/// The top-level boxes `mp4parse` needs, `ftyp` and `moov`, read from a
/// seekable source.
fn read_index(source: &mut dyn MediaSource, limit: u64) -> Result<Vec<u8>, PacketError> {
    let length = source.len();
    source.seek(SeekFrom::Start(0))?;
    let mut out = Vec::new();
    let mut at = 0_u64;
    let mut boxes = 0;
    while at < length {
        if boxes == MAX_TOP_LEVEL_BOXES {
            return Err(PacketError::LimitExceeded {
                code: PACKETS_TOO_MANY_BOXES,
                limit: MAX_TOP_LEVEL_BOXES as u64,
                detail: "top-level boxes before the movie box".into(),
            });
        }
        boxes += 1;
        let mut reader: &mut dyn MediaSource = &mut *source;
        let Some((header, raw)) = read_top_level_box_header(&mut reader).map_err(probe_error)?
        else {
            break;
        };
        let size = if header.size == 0 {
            length - at
        } else {
            header.size
        };
        let end = at
            .checked_add(size)
            .ok_or_else(|| PacketError::malformed("box size overflows"))?;
        let keep = matches!(&header.name, b"ftyp" | b"moov");
        if keep {
            if end > length {
                return Err(PacketError::malformed(format!(
                    "{} box runs past the end of the file",
                    fourcc_to_string(header.name)
                )));
            }
            let total = (out.len() as u64).saturating_add(size);
            if total > limit {
                return Err(PacketError::LimitExceeded {
                    code: PACKETS_INDEX_TOO_LARGE,
                    limit,
                    detail: format!("{} box of {size} bytes", fourcc_to_string(header.name)),
                });
            }
            let payload = usize::try_from(size - header.header_size as u64)
                .map_err(|_| PacketError::malformed("box does not fit in memory"))?;
            out.extend_from_slice(&raw);
            crate::source::read_exact_append(source, &mut out, payload)?;
            if &header.name == b"moov" {
                // A zero size means "to the end of the file"; the copy holds
                // the real one, so the box walk over it finds the box.
                if header.size == 0 {
                    let start = out.len() - payload - raw.len();
                    let real = u32::try_from(size)
                        .map_err(|_| PacketError::malformed("movie box size"))?;
                    if raw.len() == 8 {
                        out[start..start + 4].copy_from_slice(&real.to_be_bytes());
                    }
                }
                return Ok(out);
            }
        } else if end >= length {
            break;
        } else {
            source.seek(SeekFrom::Start(end))?;
        }
        at = end;
    }
    Err(PacketError::Malformed {
        code: PACKETS_INDEX_MISSING,
        detail: "no movie box".into(),
    })
}

fn probe_error(e: ProbeError) -> PacketError {
    match e {
        ProbeError::Io { kind, message } => PacketError::Io { kind, message },
        other => PacketError::malformed(other.message()),
    }
}

impl Walk {
    /// The walk over `track`'s tables, or `None` for a track without them.
    fn new(id: u32, track: &mp4parse::Track) -> Result<Option<Self>, PacketError> {
        let (Some(stsz), Some(stco), Some(stsc), Some(stts)) =
            (&track.stsz, &track.stco, &track.stsc, &track.stts)
        else {
            return Ok(None);
        };
        let stts: Vec<(u32, u32)> = stts
            .samples
            .iter()
            .map(|s| (s.sample_count, s.sample_delta))
            .collect();
        // `mp4parse` keeps no count for a constant sample size; the
        // time-to-sample table then gives it.
        let listed = if stsz.sample_size == 0 {
            stsz.sample_sizes.len() as u64
        } else {
            stts.iter().map(|s| u64::from(s.0)).sum()
        };
        let mut previous = 0;
        let mut stsc_runs = Vec::with_capacity(stsc.samples.len());
        for s in stsc.samples.iter() {
            if s.first_chunk == 0 || s.first_chunk <= previous {
                return Err(PacketError::malformed(format!(
                    "track {id} sample-to-chunk table is not in chunk order"
                )));
            }
            previous = s.first_chunk;
            stsc_runs.push((s.first_chunk, s.samples_per_chunk));
        }
        let chunks: Vec<u64> = stco.offsets.iter().copied().collect();
        // The samples the chunks hold, run by run.
        let mut held = 0_u64;
        for (i, &(first, per)) in stsc_runs.iter().enumerate() {
            let start = u64::from(first).min(chunks.len() as u64 + 1);
            let end = stsc_runs.get(i + 1).map_or(chunks.len() as u64 + 1, |n| {
                u64::from(n.0).min(chunks.len() as u64 + 1)
            });
            // A first run that starts after chunk 1 still covers the chunks
            // before it, as FFmpeg reads it.
            let start = if i == 0 { 1 } else { start };
            held = held.saturating_add(end.saturating_sub(start).saturating_mul(u64::from(per)));
        }
        let ctts = track
            .ctts
            .as_ref()
            .map(|c| {
                c.samples
                    .iter()
                    .map(|t| {
                        let offset = match t.time_offset {
                            mp4parse::TimeOffsetVersion::Version0(v) => i64::from(v),
                            mp4parse::TimeOffsetVersion::Version1(v) => i64::from(v),
                        };
                        (t.sample_count, offset)
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(Some(Self {
            id,
            size: stsz.sample_size,
            sizes: stsz.sample_sizes.iter().copied().collect(),
            chunks,
            stsc: stsc_runs,
            stts,
            ctts,
            stss: track
                .stss
                .as_ref()
                .map(|s| s.samples.iter().copied().collect()),
            total: listed.min(held),
            sample: 0,
            chunk: 0,
            chunk_left: 0,
            stsc_at: 0,
            offset: 0,
            dts: 0,
            stts_at: 0,
            stts_left: 0,
            ctts_at: 0,
            ctts_left: 0,
            stss_at: 0,
        }))
    }

    /// Moves to the chunk that holds the next sample; false when the track
    /// has no more.
    fn settle(&mut self) -> bool {
        if self.sample >= self.total {
            return false;
        }
        if self.sample == 0 && self.chunk == 0 && self.chunk_left == 0 {
            // Runs of no samples hold no sample's time.
            while self.stts.get(self.stts_at).is_some_and(|s| s.0 == 0)
                && self.stts_at + 1 < self.stts.len()
            {
                self.stts_at += 1;
            }
            self.stts_left = self.stts.get(self.stts_at).map_or(0, |s| s.0);
            while self.ctts.get(self.ctts_at).is_some_and(|c| c.0 == 0) {
                self.ctts_at += 1;
            }
            self.ctts_left = self.ctts.get(self.ctts_at).map_or(0, |c| c.0);
            if !self.enter(0) {
                return false;
            }
        }
        while self.chunk_left == 0 {
            if !self.enter(self.chunk + 1) {
                return false;
            }
        }
        true
    }

    fn enter(&mut self, chunk: usize) -> bool {
        let Some(&offset) = self.chunks.get(chunk) else {
            return false;
        };
        while self
            .stsc
            .get(self.stsc_at + 1)
            .is_some_and(|n| n.0 as usize <= chunk + 1)
        {
            self.stsc_at += 1;
        }
        self.chunk = chunk;
        self.offset = offset;
        self.chunk_left = self.stsc.get(self.stsc_at).map_or(0, |s| s.1);
        true
    }

    /// The sample at the cursor, then the cursor moved past it.
    fn take(&mut self, max_packet: u64) -> Result<Packet, PacketError> {
        let index = self.sample;
        let size = if self.size == 0 {
            // `total` never exceeds the listed sizes.
            u64::from(self.sizes[index as usize])
        } else {
            u64::from(self.size)
        };
        if size > max_packet {
            return Err(PacketError::LimitExceeded {
                code: PACKETS_PACKET_TOO_LARGE,
                limit: max_packet,
                detail: format!("sample {index} of track {} has {size} bytes", self.id),
            });
        }
        let duration = self
            .stts
            .get(self.stts_at)
            .or(self.stts.last())
            .map_or(0, |s| s.1);
        let composition = self.ctts.get(self.ctts_at).map_or(0, |c| c.1);
        let key = match &self.stss {
            None => true,
            Some(sync) => {
                let number = index + 1;
                while sync
                    .get(self.stss_at)
                    .is_some_and(|&s| u64::from(s) < number)
                {
                    self.stss_at += 1;
                }
                sync.get(self.stss_at)
                    .is_some_and(|&s| u64::from(s) == number)
            }
        };
        let packet = Packet {
            stream_id: self.id,
            index,
            dts: self.dts,
            pts: self.dts.saturating_add(composition),
            duration: u64::from(duration),
            key,
            data: PacketData::Range {
                offset: self.offset,
                size,
            },
        };
        self.offset = self.offset.checked_add(size).ok_or_else(|| {
            PacketError::malformed(format!("track {} sample offsets overflow", self.id))
        })?;
        self.dts = self.dts.saturating_add(i64::from(duration));
        self.sample += 1;
        self.chunk_left -= 1;
        if self.stts_at < self.stts.len() {
            self.stts_left = self.stts_left.saturating_sub(1);
            while self.stts_left == 0 && self.stts_at + 1 < self.stts.len() {
                self.stts_at += 1;
                self.stts_left = self.stts[self.stts_at].0;
            }
        }
        if self.ctts_at < self.ctts.len() {
            self.ctts_left = self.ctts_left.saturating_sub(1);
            while self.ctts_left == 0 && self.ctts_at < self.ctts.len() {
                self.ctts_at += 1;
                self.ctts_left = self.ctts.get(self.ctts_at).map_or(0, |c| c.0);
            }
        }
        Ok(packet)
    }
}

impl Mp4Index {
    pub(crate) fn streams(&self) -> &[PacketStream] {
        &self.streams
    }

    pub(crate) fn movie_timescale(&self) -> Option<u32> {
        self.movie_timescale
    }

    pub(crate) fn next(&mut self) -> Option<Result<Packet, PacketError>> {
        if self.done {
            return None;
        }
        let Reverse((_, i)) = self.next.pop()?;
        let walk = &mut self.tracks[i];
        match walk.take(self.max_packet) {
            Ok(packet) => {
                if walk.settle() {
                    self.next.push(Reverse((walk.offset, i)));
                }
                Some(Ok(packet))
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::packets::packet_errors::*;
    use crate::packets::{PacketData, PacketError, PacketOptions, packets};
    use std::io::Cursor;

    fn make_box(name: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = ((8 + payload.len()) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(name);
        out.extend_from_slice(payload);
        out
    }

    /// A full box: version 0, no flags, then `fields`.
    fn table(name: &[u8; 4], fields: &[u32]) -> Vec<u8> {
        let mut payload = vec![0_u8; 4];
        for field in fields {
            payload.extend_from_slice(&field.to_be_bytes());
        }
        make_box(name, &payload)
    }

    fn counted(name: &[u8; 4], prefix: &[u32], entries: &[&[u32]]) -> Vec<u8> {
        let mut fields = prefix.to_vec();
        fields.push(entries.len() as u32);
        for entry in entries {
            fields.extend_from_slice(entry);
        }
        table(name, &fields)
    }

    #[derive(Default, Clone)]
    struct Track {
        id: u32,
        timescale: u32,
        /// (count, delta)
        stts: Vec<(u32, u32)>,
        ctts: Option<Vec<(u32, u32)>>,
        stss: Option<Vec<u32>>,
        /// (first chunk, samples per chunk)
        stsc: Vec<(u32, u32)>,
        /// A constant size, else `sizes`.
        size: u32,
        sizes: Vec<u32>,
        /// Chunk offsets from the start of the media data.
        chunks: Vec<u64>,
        /// (duration, media time)
        edits: Vec<(u32, i32)>,
    }

    fn trak(track: &Track, base: u64) -> Vec<u8> {
        // One entry of a type the parser skips whole.
        let mut stbl = {
            let mut payload = vec![0_u8; 4];
            payload.extend_from_slice(&1_u32.to_be_bytes());
            payload.extend_from_slice(&make_box(b"tx3g", &[0; 8]));
            make_box(b"stsd", &payload)
        };
        let stts: Vec<[u32; 2]> = track.stts.iter().map(|&(c, d)| [c, d]).collect();
        stbl.extend(counted(
            b"stts",
            &[],
            &stts.iter().map(|e| &e[..]).collect::<Vec<_>>(),
        ));
        if let Some(ctts) = &track.ctts {
            let rows: Vec<[u32; 2]> = ctts.iter().map(|&(c, o)| [c, o]).collect();
            stbl.extend(counted(
                b"ctts",
                &[],
                &rows.iter().map(|e| &e[..]).collect::<Vec<_>>(),
            ));
        }
        if let Some(stss) = &track.stss {
            let rows: Vec<[u32; 1]> = stss.iter().map(|&s| [s]).collect();
            stbl.extend(counted(
                b"stss",
                &[],
                &rows.iter().map(|e| &e[..]).collect::<Vec<_>>(),
            ));
        }
        let stsc: Vec<[u32; 3]> = track.stsc.iter().map(|&(f, n)| [f, n, 1]).collect();
        stbl.extend(counted(
            b"stsc",
            &[],
            &stsc.iter().map(|e| &e[..]).collect::<Vec<_>>(),
        ));
        if track.size == 0 {
            let rows: Vec<[u32; 1]> = track.sizes.iter().map(|&s| [s]).collect();
            stbl.extend(counted(
                b"stsz",
                &[0],
                &rows.iter().map(|e| &e[..]).collect::<Vec<_>>(),
            ));
        } else {
            let count: u32 = track.stts.iter().map(|s| s.0).sum();
            stbl.extend(table(b"stsz", &[track.size, count]));
        }
        let co: Vec<[u32; 1]> = track.chunks.iter().map(|&c| [(base + c) as u32]).collect();
        stbl.extend(counted(
            b"stco",
            &[],
            &co.iter().map(|e| &e[..]).collect::<Vec<_>>(),
        ));

        let minf = make_box(b"minf", &make_box(b"stbl", &stbl));
        let mut hdlr = vec![0_u8; 8];
        hdlr.extend_from_slice(b"text");
        hdlr.extend_from_slice(&[0; 12]);
        hdlr.extend_from_slice(b"track\0");
        let mut mdia = table(b"mdhd", &[0, 0, track.timescale, 0, 0]);
        mdia.extend(make_box(b"hdlr", &hdlr));
        mdia.extend(minf);
        let mut tkhd = vec![0_u8, 0, 0, 3];
        tkhd.extend_from_slice(&[0; 8]);
        tkhd.extend_from_slice(&track.id.to_be_bytes());
        tkhd.extend_from_slice(&[0; 68]);
        let mut trak = make_box(b"tkhd", &tkhd);
        if !track.edits.is_empty() {
            let rows: Vec<[u32; 3]> = track
                .edits
                .iter()
                .map(|&(d, t)| [d, t as u32, 0x0001_0000])
                .collect();
            let elst = counted(
                b"elst",
                &[],
                &rows.iter().map(|e| &e[..]).collect::<Vec<_>>(),
            );
            trak.extend(make_box(b"edts", &elst));
        }
        trak.extend(make_box(b"mdia", &mdia));
        make_box(b"trak", &trak)
    }

    /// `ftyp`, an `mdat` of `media` bytes, then `moov` holding `tracks`
    /// and `extra` boxes.
    fn movie(media: usize, tracks: &[Track], extra: &[u8]) -> Vec<u8> {
        layout(media, tracks, extra, false, false)
    }

    fn moov_box(tracks: &[Track], extra: &[u8], base: u64) -> Vec<u8> {
        let mut mvhd = vec![0_u8; 4];
        for field in [0_u32, 0, 1000, 0, 0x0001_0000] {
            mvhd.extend_from_slice(&field.to_be_bytes());
        }
        mvhd.extend_from_slice(&[0x01, 0x00]);
        mvhd.extend_from_slice(&[0; 10 + 36 + 24]);
        mvhd.extend_from_slice(&3_u32.to_be_bytes());
        let mut moov = make_box(b"mvhd", &mvhd);
        for track in tracks {
            moov.extend(trak(track, base));
        }
        moov.extend_from_slice(extra);
        make_box(b"moov", &moov)
    }

    /// The same movie with the movie box first or last, and the `mdat`
    /// header in its 8-byte or 16-byte form.
    fn layout(
        media: usize,
        tracks: &[Track],
        extra: &[u8],
        moov_first: bool,
        large_mdat: bool,
    ) -> Vec<u8> {
        let mut file = make_box(b"ftyp", b"isom\0\0\0\0isom");
        let payload: Vec<u8> = (0..media).map(|i| i as u8).collect();
        let mdat = if large_mdat {
            let mut b = 1_u32.to_be_bytes().to_vec();
            b.extend_from_slice(b"mdat");
            b.extend_from_slice(&(16 + media as u64).to_be_bytes());
            b.extend_from_slice(&payload);
            b
        } else {
            make_box(b"mdat", &payload)
        };
        let header = if large_mdat { 16 } else { 8 };
        if moov_first {
            let size = moov_box(tracks, extra, 0).len() as u64;
            let base = file.len() as u64 + size + header;
            file.extend(moov_box(tracks, extra, base));
            file.extend(mdat);
        } else {
            let base = file.len() as u64 + header;
            file.extend(mdat);
            file.extend(moov_box(tracks, extra, base));
        }
        file
    }

    fn two_tracks() -> Vec<Track> {
        vec![
            Track {
                id: 1,
                timescale: 1000,
                stts: vec![(4, 40)],
                ctts: Some(vec![(1, 80), (1, 0), (2, 40)]),
                stss: Some(vec![1, 3]),
                stsc: vec![(1, 2)],
                sizes: vec![10, 20, 5, 15],
                chunks: vec![0, 50],
                edits: vec![(160, 80)],
                ..Track::default()
            },
            Track {
                id: 2,
                timescale: 48000,
                stts: vec![(3, 1024)],
                stsc: vec![(1, 1), (2, 2)],
                size: 8,
                chunks: vec![30, 80],
                ..Track::default()
            },
        ]
    }

    #[test]
    fn samples_come_in_file_order_with_their_tables_times_and_bytes() {
        let file = movie(100, &two_tracks(), &[]);
        let base = (file.len() - 100) as u64;
        let _ = base;
        let mut reader = packets(Cursor::new(file.clone()), "mp4", &PacketOptions::new()).unwrap();
        assert_eq!(reader.container(), "mp4");
        assert_eq!(reader.movie_timescale(), Some(1000));
        let streams = reader.streams().to_vec();
        assert_eq!(streams.len(), 2);
        assert_eq!(
            (streams[0].id, streams[0].timescale, streams[0].packets),
            (1, 1000, Some(4))
        );
        assert!(streams[0].sync_table);
        assert_eq!(streams[0].edits.len(), 1);
        assert_eq!(
            (streams[0].edits[0].duration, streams[0].edits[0].media_time),
            (160, 80)
        );
        assert_eq!(
            (streams[1].id, streams[1].timescale, streams[1].packets),
            (2, 48000, Some(3))
        );
        assert!(!streams[1].sync_table);

        let mdat = file.windows(4).position(|w| w == b"mdat").unwrap() as u64 + 4;
        let mut got = Vec::new();
        let mut buf = Vec::new();
        while let Some(packet) = reader.next() {
            let packet = packet.unwrap();
            reader.read_data(&packet, &mut buf).unwrap();
            let PacketData::Range { offset, size } = packet.data.clone();
            assert_eq!(buf.len() as u64, size);
            assert_eq!(buf.first().copied(), Some((offset - mdat) as u8));
            got.push((
                packet.stream_id,
                packet.index,
                offset - mdat,
                size,
                packet.dts,
                packet.pts,
                packet.duration,
                packet.key,
            ));
        }
        assert_eq!(
            got,
            [
                (1, 0, 0, 10, 0, 80, 40, true),
                (1, 1, 10, 20, 40, 40, 40, false),
                (2, 0, 30, 8, 0, 0, 1024, true),
                (1, 2, 50, 5, 80, 120, 40, true),
                (1, 3, 55, 15, 120, 160, 40, false),
                (2, 1, 80, 8, 1024, 1024, 1024, true),
                (2, 2, 88, 8, 2048, 2048, 1024, true),
            ]
        );
    }

    #[test]
    fn a_sample_table_short_of_chunks_stops_where_the_chunks_do() {
        let mut tracks = two_tracks();
        tracks[0].chunks.truncate(1);
        let reader = packets(
            Cursor::new(movie(100, &tracks, &[])),
            "mp4",
            &PacketOptions::new(),
        )
        .unwrap();
        assert_eq!(reader.streams()[0].packets, Some(2));
        let ids: Vec<_> = reader.map(|p| p.unwrap().stream_id).collect();
        assert_eq!(ids, [1, 1, 2, 2, 2]);
    }

    #[test]
    fn a_sample_over_the_packet_limit_is_refused() {
        let options = PacketOptions::new().with_max_packet_bytes(19);
        let mut reader =
            packets(Cursor::new(movie(100, &two_tracks(), &[])), "mp4", &options).unwrap();
        assert!(reader.next().unwrap().is_ok());
        match reader.next() {
            Some(Err(e @ PacketError::LimitExceeded { limit: 19, .. })) => {
                assert_eq!(e.code(), PACKETS_PACKET_TOO_LARGE)
            }
            other => panic!("expected the packet limit, got {other:?}"),
        }
        assert!(reader.next().is_none());
    }

    #[test]
    fn a_movie_box_over_the_index_limit_is_refused_before_it_is_read() {
        let options = PacketOptions::new().with_max_index_bytes(64);
        let err =
            packets(Cursor::new(movie(100, &two_tracks(), &[])), "mp4", &options).unwrap_err();
        assert_eq!(err.code(), PACKETS_INDEX_TOO_LARGE);
    }

    #[test]
    fn a_file_without_a_movie_box_is_refused() {
        let mut file = make_box(b"ftyp", b"isom\0\0\0\0isom");
        file.extend(make_box(b"mdat", &[0; 32]));
        let err = packets(Cursor::new(file), "mp4", &PacketOptions::new()).unwrap_err();
        assert_eq!(err.code(), PACKETS_INDEX_MISSING);
    }

    #[test]
    fn a_fragmented_movie_is_refused() {
        let mvex = make_box(b"mvex", &table(b"trex", &[1, 1, 0, 0, 0]));
        let err = packets(
            Cursor::new(movie(100, &two_tracks(), &mvex)),
            "mp4",
            &PacketOptions::new(),
        )
        .unwrap_err();
        assert_eq!(err.code(), PACKETS_FRAGMENTED_UNSUPPORTED);
    }

    #[test]
    fn chunks_out_of_order_in_the_sample_to_chunk_table_are_refused() {
        let mut tracks = two_tracks();
        tracks[1].stsc = vec![(2, 1), (1, 2)];
        let err = packets(
            Cursor::new(movie(100, &tracks, &[])),
            "mp4",
            &PacketOptions::new(),
        )
        .unwrap_err();
        assert_eq!(err.code(), PACKETS_MALFORMED);
    }

    #[test]
    fn bytes_past_the_end_of_the_file_are_refused_when_read() {
        let mut tracks = two_tracks();
        tracks[1].chunks = vec![30, 1 << 20];
        let mut reader = packets(
            Cursor::new(movie(100, &tracks, &[])),
            "mp4",
            &PacketOptions::new(),
        )
        .unwrap();
        let packets: Vec<_> = reader.by_ref().map(Result::unwrap).collect();
        let last = packets.last().unwrap();
        let mut buf = vec![1, 2, 3];
        let err = reader.read_data(last, &mut buf).unwrap_err();
        assert_eq!(err.code(), PACKETS_PACKET_OUT_OF_BOUNDS);
        assert!(buf.is_empty());
    }

    #[test]
    fn a_track_without_a_sync_table_has_every_sample_key() {
        let mut tracks = two_tracks();
        tracks[0].stss = None;
        let reader = packets(
            Cursor::new(movie(100, &tracks, &[])),
            "mp4",
            &PacketOptions::new(),
        )
        .unwrap();
        assert!(!reader.streams()[0].sync_table);
        assert!(reader.map(|p| p.unwrap()).all(|p| p.key));
    }

    #[test]
    fn other_containers_are_refused_as_unsupported() {
        let err = packets(
            Cursor::new(vec![0x47; 188 * 4]),
            "ts",
            &PacketOptions::new(),
        )
        .unwrap_err();
        assert_eq!(err.code(), PACKETS_UNSUPPORTED_FORMAT);
    }

    use crate::packets::{Packet, PacketIndex, PacketPush, PushEvent};
    use std::collections::BTreeMap;

    /// What a push reader handed on.
    #[derive(Default)]
    struct Got {
        streams: Vec<crate::packets::PacketStream>,
        packets: Vec<(Packet, Vec<u8>)>,
        ended: usize,
    }

    fn collect(got: &mut Got) -> impl FnMut(PushEvent<'_>) + '_ {
        move |e| match e {
            PushEvent::Streams(s) => got.streams = s.to_vec(),
            PushEvent::Packet(p) => got.packets.push((p.clone(), Vec::new())),
            PushEvent::Payload(b) => got.packets.last_mut().unwrap().1.extend_from_slice(b),
            PushEvent::PacketEnd => got.ended += 1,
        }
    }

    /// Serves `file` in `order` (offset, size) units to a push reader, the
    /// way a caller with a bounded hold would: a unit the reader does not
    /// take whole is held while it lies at or above the floor, and held
    /// units are fed again once the reader wants them. Returns what was
    /// handed on and the bytes fed a second time.
    fn serve(
        mut push: PacketPush,
        file: &[u8],
        order: &[(u64, u64)],
    ) -> Result<(Got, u64), PacketError> {
        let mut got = Got::default();
        let mut held: BTreeMap<u64, u64> = BTreeMap::new();
        let mut refed = 0;
        {
            let mut sink = collect(&mut got);
            for &(at, len) in order {
                let bytes = &file[at as usize..(at + len) as usize];
                push.feed(at, bytes, &mut sink)?;
                if push.wanted().is_some_and(|w| w.start < at + len) || push.floor() < at + len {
                    held.insert(at, len);
                }
                loop {
                    let floor = push.floor();
                    held.retain(|&a, &mut l| a + l > floor);
                    let Some(w) = push.wanted() else { break };
                    let Some((&a, &l)) = held
                        .range(..=w.start)
                        .next_back()
                        .filter(|&(&a, &l)| w.start >= a && (w.start < a + l || w.is_empty()))
                    else {
                        break;
                    };
                    if a != at {
                        refed += a + l - w.start;
                    }
                    push.feed(a, &file[a as usize..(a + l) as usize], &mut sink)?;
                    if push.wanted() == Some(w.clone()) {
                        break;
                    }
                }
            }
            push.finish(&mut sink)?;
        }
        Ok((got, refed))
    }

    fn units(len: u64, unit: u64) -> Vec<(u64, u64)> {
        (0..len.div_ceil(unit))
            .map(|i| (i * unit, unit.min(len - i * unit)))
            .collect()
    }

    /// The pull reader's packets and bytes over the same file.
    fn pulled(file: &[u8]) -> Vec<(Packet, Vec<u8>)> {
        let mut reader = packets(Cursor::new(file.to_vec()), "mp4", &PacketOptions::new()).unwrap();
        let mut out = Vec::new();
        while let Some(p) = reader.next() {
            let p = p.unwrap();
            let mut buf = Vec::new();
            reader.read_data(&p, &mut buf).unwrap();
            out.push((p, buf));
        }
        out
    }

    #[test]
    fn push_hands_on_what_the_pull_reader_reads_for_every_layout_and_unit() {
        for moov_first in [true, false] {
            for large in [true, false] {
                let file = layout(100, &two_tracks(), &[], moov_first, large);
                let expected = pulled(&file);
                assert_eq!(expected.len(), 7);
                for unit in [1, 7, 64, 65536] {
                    let push = PacketPush::mp4(file.len() as u64, &PacketOptions::new());
                    let (got, refed) = serve(push, &file, &units(file.len() as u64, unit)).unwrap();
                    assert_eq!(
                        got.packets, expected,
                        "moov first {moov_first}, large {large}, unit {unit}"
                    );
                    assert_eq!(got.ended, 7);
                    assert_eq!(got.streams.len(), 2);
                    if moov_first {
                        assert_eq!(refed, 0, "a movie box first needs no byte twice");
                    }
                }
            }
        }
    }

    #[test]
    fn push_takes_units_out_of_order_and_twice() {
        let file = layout(100, &two_tracks(), &[], true, false);
        let expected = pulled(&file);
        let mut order = units(file.len() as u64, 16);
        order.swap(3, 5);
        order.swap(10, 11);
        // A resumed transfer sends some bytes again.
        let again = order[8];
        order.insert(9, again);
        order.insert(10, (again.0 + 4, 24));
        let push = PacketPush::mp4(file.len() as u64, &PacketOptions::new());
        let (got, _) = serve(push, &file, &order).unwrap();
        assert_eq!(got.packets, expected);
    }

    #[test]
    fn a_movie_box_at_the_end_wants_the_media_again_and_holds_the_floor_there() {
        let file = layout(100, &two_tracks(), &[], false, false);
        let mdat = 20_u64;
        let moov = mdat + 108;
        let mut push = PacketPush::mp4(file.len() as u64, &PacketOptions::new());
        let mut got = Got::default();
        push.feed(0, &file[..moov as usize], &mut collect(&mut got))
            .unwrap();
        assert_eq!(push.wanted().map(|w| w.start), Some(moov));
        assert_eq!(push.floor(), mdat);
        push.feed(moov, &file[moov as usize..], &mut collect(&mut got))
            .unwrap();
        assert_eq!(got.streams.len(), 2);
        assert_eq!(push.wanted(), Some(mdat + 8..mdat + 18));
        assert_eq!(push.floor(), mdat + 8);
        assert!(got.packets.is_empty());
    }

    #[test]
    fn an_index_in_hand_drives_the_push_reader_from_the_first_packet() {
        let file = layout(100, &two_tracks(), &[], false, false);
        let moov = 128;
        let mut boxes = file[..20].to_vec();
        boxes.extend_from_slice(&file[moov..]);
        let mut walked = PacketPush::mp4(file.len() as u64, &PacketOptions::new());
        walked.feed(0, &file, &mut |_| {}).unwrap();
        let ranges = walked.index_ranges().to_vec();
        assert_eq!(ranges, [0..20, moov as u64..file.len() as u64]);
        let joined: Vec<u8> = ranges
            .iter()
            .flat_map(|r| file[r.start as usize..r.end as usize].to_vec())
            .collect();
        assert_eq!(joined, boxes);
        let index = PacketIndex::from_mp4_boxes(boxes.clone(), &PacketOptions::new()).unwrap();
        let expected = pulled(&file);
        assert_eq!(index.streams().len(), 2);
        assert_eq!(index.movie_timescale(), Some(1000));
        let listed: Vec<Packet> = index.map(Result::unwrap).collect();
        assert_eq!(
            listed,
            expected.iter().map(|p| p.0.clone()).collect::<Vec<_>>()
        );

        let index = PacketIndex::from_mp4_boxes(boxes.clone(), &PacketOptions::new()).unwrap();
        let push = PacketPush::from_index(file.len() as u64, index).unwrap();
        assert_eq!(push.wanted(), Some(28..38));
        let (got, refed) = serve(push, &file, &units(file.len() as u64, 64)).unwrap();
        assert_eq!(got.packets, expected);
        assert_eq!(refed, 0);

        // Resuming: an index advanced past packets already handled starts
        // the reader at the next one, and nothing before it is wanted.
        for skip in [1, 3, expected.len() - 1] {
            let mut index =
                PacketIndex::from_mp4_boxes(boxes.clone(), &PacketOptions::new()).unwrap();
            index.nth(skip - 1).unwrap().unwrap();
            let push = PacketPush::from_index(file.len() as u64, index).unwrap();
            let PacketData::Range { offset, .. } = expected[skip].0.data;
            assert_eq!(push.wanted().unwrap().start, offset);
            let (got, _) = serve(push, &file, &units(file.len() as u64, 64)).unwrap();
            assert_eq!(got.packets, expected[skip..]);
        }
    }

    #[test]
    fn an_index_in_hand_without_a_movie_box_or_fragmented_is_refused() {
        let ftyp = make_box(b"ftyp", b"isom\0\0\0\0isom");
        let err = PacketIndex::from_mp4_boxes(ftyp, &PacketOptions::new()).unwrap_err();
        assert_eq!(err.code(), PACKETS_INDEX_MISSING);
        let mvex = make_box(b"mvex", &table(b"trex", &[1, 1, 0, 0, 0]));
        let file = layout(100, &two_tracks(), &mvex, false, false);
        let err =
            PacketIndex::from_mp4_boxes(file[128..].to_vec(), &PacketOptions::new()).unwrap_err();
        assert_eq!(err.code(), PACKETS_FRAGMENTED_UNSUPPORTED);
        let err = PacketIndex::from_mp4_boxes(
            vec![0; 64],
            &PacketOptions::new().with_max_index_bytes(63),
        )
        .unwrap_err();
        assert_eq!(err.code(), PACKETS_INDEX_TOO_LARGE);
    }

    #[test]
    fn push_without_a_movie_box_fails_and_stays_failed() {
        let mut file = make_box(b"ftyp", b"isom\0\0\0\0isom");
        file.extend(make_box(b"mdat", &[0; 32]));
        let mut push = PacketPush::mp4(file.len() as u64, &PacketOptions::new());
        let err = push.feed(0, &file, &mut |_| {}).unwrap_err();
        assert_eq!(err.code(), PACKETS_INDEX_MISSING);
        assert_eq!(push.wanted(), None);
        assert_eq!(push.feed(0, &file, &mut |_| {}).unwrap_err(), err);
        assert_eq!(push.finish(&mut |_| {}).unwrap_err(), err);
    }

    #[test]
    fn push_finished_short_of_what_it_wants_says_so() {
        let file = layout(100, &two_tracks(), &[], true, false);
        let mut push = PacketPush::mp4(file.len() as u64, &PacketOptions::new());
        push.feed(0, &file[..file.len() - 30], &mut |_| {}).unwrap();
        let err = push.finish(&mut |_| {}).unwrap_err();
        assert_eq!(err.code(), PACKETS_IO);
        assert!(matches!(
            err,
            PacketError::Io {
                kind: std::io::ErrorKind::UnexpectedEof,
                ..
            }
        ));
    }

    #[test]
    fn push_refuses_a_packet_past_the_end_and_a_movie_box_over_the_limit() {
        let mut tracks = two_tracks();
        tracks[1].chunks = vec![30, 1 << 20];
        let file = layout(100, &tracks, &[], true, false);
        let mut push = PacketPush::mp4(file.len() as u64, &PacketOptions::new());
        let err = push.feed(0, &file, &mut |_| {}).unwrap_err();
        assert_eq!(err.code(), PACKETS_PACKET_OUT_OF_BOUNDS);

        let file = layout(100, &two_tracks(), &[], true, false);
        let mut push = PacketPush::mp4(
            file.len() as u64,
            &PacketOptions::new().with_max_index_bytes(64),
        );
        let err = push.feed(0, &file, &mut |_| {}).unwrap_err();
        assert_eq!(err.code(), PACKETS_INDEX_TOO_LARGE);
    }

    fn full_box(name: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut payload = (u32::from(version) << 24 | flags).to_be_bytes().to_vec();
        payload.extend_from_slice(body);
        make_box(name, &payload)
    }

    fn words(fields: &[u32]) -> Vec<u8> {
        fields.iter().flat_map(|f| f.to_be_bytes()).collect()
    }

    /// One expected packet of [`fragmented_movie`].
    type ExpectedPacket = (u32, u64, i64, i64, u64, bool, u64, u64);

    /// A fragmented movie: two empty tracks with fragment defaults, then
    /// two fragments. Returns the file and the packets it holds.
    fn fragmented_movie() -> (Vec<u8>, Vec<ExpectedPacket>) {
        let empty = |id| Track {
            id,
            timescale: 1000,
            ..Track::default()
        };
        let mut mvex = table(b"trex", &[1, 1, 0, 0, 0]);
        mvex.extend(table(b"trex", &[2, 1, 0, 0, 0]));
        let mvex = make_box(b"mvex", &mvex);
        let mut file = make_box(b"ftyp", b"isom\0\0\0\0isom");
        file.extend(moov_box(&[empty(1), empty(2)], &mvex, 0));

        // Fragment 1: track 1 based at the moof with an explicit data
        // offset; track 2 follows on from track 1's data.
        let moof1 = |data_offset: u32| {
            let mut t1 = full_box(
                b"tfhd",
                0,
                0x2_0000 | 0x8 | 0x20,
                &words(&[1, 40, 0x1_0000]),
            );
            t1.extend(full_box(b"tfdt", 1, 0, &1000_u64.to_be_bytes()));
            t1.extend(full_box(
                b"trun",
                0,
                0x1 | 0x4 | 0x200,
                &words(&[2, data_offset, 0, 10, 20]),
            ));
            let mut t2 = full_box(b"tfhd", 0, 0x8 | 0x10, &words(&[2, 1024, 8]));
            t2.extend(full_box(b"trun", 0, 0, &words(&[2])));
            let mut moof = table(b"mfhd", &[1]);
            moof.extend(make_box(b"traf", &t1));
            moof.extend(make_box(b"traf", &t2));
            make_box(b"moof", &moof)
        };
        let a = file.len() as u64;
        let s1 = moof1(0).len() as u64;
        file.extend(moof1((s1 + 8) as u32));
        let p = a + s1 + 8;
        let media: Vec<u8> = (0..46).map(|i| i as u8).collect();
        file.extend(make_box(b"mdat", &media));

        // Fragment 2: track 1 at an absolute base, per-sample fields.
        let moof2 = |base: u64| {
            let mut body = words(&[1]);
            body.extend_from_slice(&base.to_be_bytes());
            body.extend(words(&[5]));
            let mut t1 = full_box(b"tfhd", 0, 0x1 | 0x10, &body);
            t1.extend(full_box(
                b"trun",
                0,
                0x100 | 0x400 | 0x800,
                &words(&[2, 40, 0, 80, 40, 0x1_0000, (-40_i32) as u32]),
            ));
            let mut moof = table(b"mfhd", &[2]);
            moof.extend(make_box(b"traf", &t1));
            make_box(b"moof", &moof)
        };
        let b = file.len() as u64;
        let q = b + moof2(0).len() as u64 + 8;
        file.extend(moof2(q));
        file.extend(make_box(b"mdat", &(100..110).collect::<Vec<u8>>()));

        let expected = vec![
            (1, 0, 1000, 1000, 40, true, p, 10),
            (1, 1, 1040, 1040, 40, false, p + 10, 20),
            (2, 0, 0, 0, 1024, true, p + 30, 8),
            (2, 1, 1024, 1024, 1024, true, p + 38, 8),
            (1, 2, 1080, 1160, 40, true, q, 5),
            (1, 3, 1120, 1080, 40, false, q + 5, 5),
        ];
        (file, expected)
    }

    #[test]
    fn push_reads_a_fragmented_movie_fragment_by_fragment() {
        let (file, expected) = fragmented_movie();
        for unit in [1, 13, 64, 65536] {
            let push = PacketPush::mp4(file.len() as u64, &PacketOptions::new());
            let (got, refed) = serve(push, &file, &units(file.len() as u64, unit)).unwrap();
            assert_eq!(refed, 0);
            assert_eq!(
                got.streams.iter().map(|s| s.packets).collect::<Vec<_>>(),
                [None, None]
            );
            let rows: Vec<_> = got
                .packets
                .iter()
                .map(|(p, bytes)| {
                    let PacketData::Range { offset, size } = p.data;
                    assert_eq!(
                        bytes.as_slice(),
                        &file[offset as usize..(offset + size) as usize]
                    );
                    (
                        p.stream_id,
                        p.index,
                        p.dts,
                        p.pts,
                        p.duration,
                        p.key,
                        offset,
                        size,
                    )
                })
                .collect();
            assert_eq!(rows, expected, "unit {unit}");
        }
        // The pull reader still refuses it.
        let err = packets(Cursor::new(file), "mp4", &PacketOptions::new()).unwrap_err();
        assert_eq!(err.code(), PACKETS_FRAGMENTED_UNSUPPORTED);
    }

    #[test]
    fn a_fragment_sample_before_its_media_box_is_refused() {
        let (mut file, expected) = fragmented_movie();
        // Point fragment 2 at fragment 1's media, already passed.
        let q = expected[4].6;
        let at = file.windows(8).rposition(|w| w == q.to_be_bytes()).unwrap();
        file[at..at + 8].copy_from_slice(&expected[0].6.to_be_bytes());
        let mut push = PacketPush::mp4(file.len() as u64, &PacketOptions::new());
        let err = push.feed(0, &file, &mut |_| {}).unwrap_err();
        assert_eq!(err.code(), PACKETS_MALFORMED);
    }
}
