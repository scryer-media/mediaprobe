//! The MP4 packet reader driven by the caller's bytes, for
//! [`crate::PacketPush`].
//!
//! The reader never reads. It says which bytes it wants next, by file
//! offset, and the caller feeds whatever it has; the part of a feed that
//! overlaps what is wanted is consumed and the rest is left to the caller.
//! Before the movie box it walks the top-level boxes, keeping `ftyp` and
//! `moov` in memory and skipping the rest. With the index in hand it wants
//! each sample's bytes in file order and hands them on as they arrive. A
//! fragmented movie goes on with the boxes after the movie box: each `moof`
//! is read into memory and its samples are handed on as the `mdat` that
//! holds them is fed.

use super::{Mp4Index, Trex, child_boxes};
use crate::packets::packet_errors::*;
use crate::packets::{Packet, PacketData, PacketError, PacketOptions, PacketStream};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::ops::Range;

/// Fragment samples queued at once, across the movie box's own samples of a
/// fragmented movie and the `moof` boxes read ahead of their media. A
/// fragment holds a few seconds of samples, so this is hours of 60 fps
/// video in one fragment.
pub(crate) const MAX_PENDING_SAMPLES: usize = 1 << 18;

/// `trun` sample flags: not a sync sample, and depends on other samples.
const SAMPLE_IS_NON_SYNC: u32 = 0x1_0000;
const SAMPLE_DEPENDS_YES: u32 = 0x100_0000;

/// What the caller is told as bytes are consumed.
pub(crate) enum Event<'a> {
    Streams(&'a [PacketStream]),
    Packet(&'a Packet),
    Payload(&'a [u8]),
    PacketEnd,
}

enum Phase {
    /// Reading the header of the top-level box at `at`.
    Header,
    /// Reading the box `[at, end)` into `buf`.
    Collect {
        name: [u8; 4],
        end: u64,
    },
    /// Handing on the movie box's samples.
    Index,
    /// Handing on queued fragment samples that start before `end`, the end
    /// of an `mdat`; then the walk goes on at `end`.
    Media {
        end: u64,
    },
    Done,
}

struct Current {
    packet: Packet,
    pos: u64,
    end: u64,
    started: bool,
}

/// One fragmented track's running position.
struct FragTrack {
    trex: Trex,
    audio: bool,
    index: u64,
    dts: i64,
}

pub(crate) struct Push {
    length: u64,
    options: PacketOptions,
    phase: Phase,
    /// The next top-level box; while collecting, the collected box's start.
    at: u64,
    header: Vec<u8>,
    buf: Vec<u8>,
    /// The `ftyp` and `moov` boxes, until the index is built.
    index_bytes: Vec<u8>,
    /// Where in the file those boxes are.
    index_ranges: Vec<Range<u64>>,
    /// The first box skipped before the index was built: samples may lie
    /// anywhere from there on.
    first_skipped: Option<u64>,
    boxes: usize,
    index: Option<Mp4Index>,
    announce: bool,
    frag: Option<HashMap<u32, FragTrack>>,
    pending: VecDeque<Packet>,
    current: Option<Current>,
    /// The end of the last packet handed on; packets never go back.
    cursor: u64,
    failed: Option<PacketError>,
}

impl Push {
    pub(crate) fn new(length: u64, options: &PacketOptions) -> Self {
        Self {
            length,
            options: *options,
            phase: Phase::Header,
            at: 0,
            header: Vec::with_capacity(16),
            buf: Vec::new(),
            index_bytes: Vec::new(),
            index_ranges: Vec::new(),
            first_skipped: None,
            boxes: 0,
            index: None,
            announce: false,
            frag: None,
            pending: VecDeque::new(),
            current: None,
            cursor: 0,
            failed: None,
        }
    }

    /// Starts from an index already built; the boxes are not walked.
    pub(crate) fn with_index(length: u64, index: Mp4Index) -> Result<Self, PacketError> {
        let mut push = Self::new(length, &PacketOptions::new());
        push.index = Some(index);
        push.announce = true;
        push.phase = Phase::Index;
        push.settle()?;
        Ok(push)
    }

    pub(crate) fn streams(&self) -> Option<&[PacketStream]> {
        self.index.as_ref().map(Mp4Index::streams)
    }

    pub(crate) fn movie_timescale(&self) -> Option<u32> {
        self.index.as_ref().and_then(Mp4Index::movie_timescale)
    }

    pub(crate) fn index_ranges(&self) -> &[Range<u64>] {
        &self.index_ranges
    }

    pub(crate) fn is_done(&self) -> bool {
        self.failed.is_none() && matches!(self.phase, Phase::Done) && self.current.is_none()
    }

    /// The bytes wanted next. Empty for a packet of no bytes, which any
    /// feed that reaches its offset (or [`Push::finish`]) completes.
    pub(crate) fn wanted(&self) -> Option<Range<u64>> {
        if self.failed.is_some() {
            return None;
        }
        if let Some(c) = &self.current {
            return Some(c.pos..c.end);
        }
        match self.phase {
            Phase::Header => {
                let need = self.header_need();
                let start = self.at + self.header.len() as u64;
                Some(start..(self.at + need).min(self.length).max(start))
            }
            Phase::Collect { end, .. } => Some(self.at + self.buf.len() as u64..end),
            Phase::Index | Phase::Media { .. } | Phase::Done => None,
        }
    }

    /// The lowest offset the reader may still want; bytes below it are
    /// never wanted again.
    pub(crate) fn floor(&self) -> u64 {
        if self.failed.is_some() {
            return self.length;
        }
        if let Some(c) = &self.current {
            return c.pos;
        }
        match self.phase {
            Phase::Header | Phase::Collect { .. } => {
                let here = self
                    .pending
                    .front()
                    .map_or(self.at, |p| offset(p).min(self.at));
                match (self.index.is_none(), self.first_skipped) {
                    (true, Some(s)) => s.min(here),
                    _ => here,
                }
            }
            Phase::Index | Phase::Media { .. } | Phase::Done => self.length,
        }
    }

    pub(crate) fn feed(
        &mut self,
        offset: u64,
        data: &[u8],
        sink: &mut dyn FnMut(Event<'_>),
    ) -> Result<(), PacketError> {
        self.check()?;
        self.tell(sink);
        let end = offset.saturating_add(data.len() as u64);
        loop {
            let Some(want) = self.wanted() else {
                return Ok(());
            };
            if want.start < offset || want.start > end || (want.start == end && !want.is_empty()) {
                return Ok(());
            }
            // Within `data`, so it fits in usize.
            let avail = &data[(want.start - offset) as usize..];
            let step = self
                .consume(want.start, avail, sink)
                .and_then(|()| self.settle());
            if let Err(e) = step {
                self.failed = Some(e.clone());
                return Err(e);
            }
            self.tell(sink);
        }
    }

    pub(crate) fn finish(&mut self, sink: &mut dyn FnMut(Event<'_>)) -> Result<(), PacketError> {
        self.check()?;
        self.tell(sink);
        while let Some(want) = self.wanted() {
            if !want.is_empty() {
                return Err(PacketError::Io {
                    kind: io::ErrorKind::UnexpectedEof,
                    message: format!(
                        "bytes {}..{} were wanted and never fed",
                        want.start, want.end
                    ),
                });
            }
            let step = self
                .consume(want.start, &[], sink)
                .and_then(|()| self.settle());
            if let Err(e) = step {
                self.failed = Some(e.clone());
                return Err(e);
            }
            self.tell(sink);
        }
        Ok(())
    }

    /// Bytes in the header at `at`: 16 for a 64-bit size, else 8.
    fn header_need(&self) -> u64 {
        if self.header.len() >= 4 && self.header[..4] == [0, 0, 0, 1] {
            16
        } else {
            8
        }
    }

    fn check(&self) -> Result<(), PacketError> {
        match &self.failed {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }

    fn tell(&mut self, sink: &mut dyn FnMut(Event<'_>)) {
        if self.announce
            && let Some(index) = &self.index
        {
            self.announce = false;
            sink(Event::Streams(index.streams()));
        }
    }

    /// Takes what it can of `avail`, the bytes from `pos`, the start of
    /// what is wanted.
    fn consume(
        &mut self,
        pos: u64,
        avail: &[u8],
        sink: &mut dyn FnMut(Event<'_>),
    ) -> Result<(), PacketError> {
        if let Some(c) = &mut self.current {
            if !c.started {
                c.started = true;
                sink(Event::Packet(&c.packet));
            }
            let n =
                usize::try_from(c.end - c.pos).map_or(avail.len(), |left| left.min(avail.len()));
            if n > 0 {
                sink(Event::Payload(&avail[..n]));
                c.pos += n as u64;
            }
            if c.pos == c.end {
                self.cursor = c.end;
                self.current = None;
                sink(Event::PacketEnd);
            }
            return Ok(());
        }
        match self.phase {
            Phase::Header => {
                let need = self.header_need();
                let n = (need as usize - self.header.len()).min(avail.len());
                self.header.extend_from_slice(&avail[..n]);
                // A 64-bit size shows in the first 8 bytes and asks for 8 more.
                if self.header.len() as u64 == self.header_need() {
                    self.on_header()?;
                }
                Ok(())
            }
            Phase::Collect { name, end } => {
                let left = end - pos;
                let n = usize::try_from(left).map_or(avail.len(), |l| l.min(avail.len()));
                self.buf.extend_from_slice(&avail[..n]);
                if self.at + self.buf.len() as u64 == end {
                    let start = self.at;
                    self.at = end;
                    self.phase = Phase::Header;
                    let buf = std::mem::take(&mut self.buf);
                    self.on_box(name, start, buf)?;
                }
                Ok(())
            }
            Phase::Index | Phase::Media { .. } | Phase::Done => Ok(()),
        }
    }

    /// A whole header at `at` has been read.
    fn on_header(&mut self) -> Result<(), PacketError> {
        let header = std::mem::take(&mut self.header);
        let name: [u8; 4] = header
            .get(4..8)
            .and_then(|b| b.try_into().ok())
            .unwrap_or_default();
        let size32 = be(&header, 0).unwrap_or_default();
        let (size, header_size) = match size32 {
            0 => (self.length.saturating_sub(self.at), 8),
            1 => (be64(&header, 8).unwrap_or_default(), 16),
            s => (u64::from(s), 8),
        };
        if size < header_size {
            return Err(PacketError::malformed(format!(
                "box of {size} bytes at {} is smaller than its header",
                self.at
            )));
        }
        let end = self
            .at
            .checked_add(size)
            .ok_or_else(|| PacketError::malformed("box size overflows"))?;
        let before_index = self.index.is_none();
        if before_index {
            if self.boxes == super::MAX_TOP_LEVEL_BOXES {
                return Err(PacketError::LimitExceeded {
                    code: PACKETS_TOO_MANY_BOXES,
                    limit: super::MAX_TOP_LEVEL_BOXES as u64,
                    detail: "top-level boxes before the movie box".into(),
                });
            }
            self.boxes += 1;
        }
        let collect = if before_index {
            matches!(&name, b"ftyp" | b"moov")
        } else {
            &name == b"moof"
        };
        if collect {
            if end > self.length {
                return Err(PacketError::malformed(format!(
                    "{} box runs past the end of the file",
                    String::from_utf8_lossy(&name)
                )));
            }
            let held = if before_index {
                self.index_bytes.len() as u64
            } else {
                0
            };
            if held.saturating_add(size) > self.options.max_index_bytes() {
                return Err(PacketError::LimitExceeded {
                    code: PACKETS_INDEX_TOO_LARGE,
                    limit: self.options.max_index_bytes(),
                    detail: format!("{} box of {size} bytes", String::from_utf8_lossy(&name)),
                });
            }
            let mut buf = header;
            if size32 == 0 {
                // "To the end of the file": the copy carries the real size,
                // so the walk over it finds the box.
                if let Ok(real) = u32::try_from(size) {
                    buf[..4].copy_from_slice(&real.to_be_bytes());
                }
            }
            self.buf = buf;
            self.phase = Phase::Collect { name, end };
            if self.at + self.buf.len() as u64 == end {
                let start = self.at;
                self.at = end;
                self.phase = Phase::Header;
                let buf = std::mem::take(&mut self.buf);
                self.on_box(name, start, buf)?;
            }
            return Ok(());
        }
        if before_index {
            self.first_skipped.get_or_insert(self.at);
            self.at = end;
            return Ok(());
        }
        // Samples are handed on from whatever box holds them, `mdat` or
        // not; one that starts before the box would need bytes already
        // passed.
        let payload = self.at + header_size;
        if let Some(p) = self.pending.front()
            && offset(p) < payload
        {
            return Err(behind(p));
        }
        self.at = end;
        self.phase = Phase::Media {
            end: end.min(self.length),
        };
        Ok(())
    }

    /// A whole box read into memory.
    fn on_box(&mut self, name: [u8; 4], start: u64, data: Vec<u8>) -> Result<(), PacketError> {
        if matches!(&name, b"ftyp" | b"moov") {
            self.index_ranges.push(start..start + data.len() as u64);
        }
        match &name {
            b"ftyp" => {
                self.index_bytes.extend_from_slice(&data);
                Ok(())
            }
            b"moov" => {
                let mut boxes = std::mem::take(&mut self.index_bytes);
                boxes.extend_from_slice(&data);
                drop(data);
                let mut index = Mp4Index::from_boxes(boxes, &self.options)?;
                self.announce = true;
                if let Some(trex) = index.fragments().map(<[Trex]>::to_vec) {
                    // The movie box's own samples, usually none, join the
                    // queue; the walk goes on after the movie box.
                    while let Some(p) = index.next() {
                        if self.pending.len() == MAX_PENDING_SAMPLES {
                            return Err(too_many_pending());
                        }
                        self.pending.push_back(p?);
                    }
                    self.pending.make_contiguous().sort_by_key(offset);
                    let positions = index.positions();
                    let mut tracks = HashMap::new();
                    for s in index.streams() {
                        let (sample, dts) = positions
                            .iter()
                            .find(|p| p.0 == s.id)
                            .map_or((0, 0), |p| (p.1, p.2));
                        let trex =
                            trex.iter()
                                .find(|t| t.track_id == s.id)
                                .copied()
                                .unwrap_or(Trex {
                                    track_id: s.id,
                                    ..Trex::default()
                                });
                        tracks.insert(
                            s.id,
                            FragTrack {
                                trex,
                                audio: s.handler == "soun",
                                index: sample,
                                dts,
                            },
                        );
                    }
                    self.frag = Some(tracks);
                    self.phase = Phase::Header;
                } else {
                    self.phase = Phase::Index;
                }
                self.index = Some(index);
                Ok(())
            }
            b"moof" => self.on_moof(start, &data),
            _ => Ok(()),
        }
    }

    /// Queues the samples of the `moof` at `start`.
    fn on_moof(&mut self, start: u64, moof: &[u8]) -> Result<(), PacketError> {
        let header = moof_header_size(moof);
        let payload = &moof[header.min(moof.len())..];
        let max_packet = self.options.max_packet_bytes();
        let Some(tracks) = self.frag.as_mut() else {
            return Ok(());
        };
        let mut added = Vec::new();
        let mut implicit = start;
        for (_, traf) in child_boxes(payload).filter(|(n, _)| n == b"traf") {
            let Some(tfhd) = child_boxes(traf).find(|(n, _)| n == b"tfhd").map(|b| b.1) else {
                return Err(PacketError::malformed("track fragment without a header"));
            };
            let bad = || PacketError::malformed("track fragment header is short");
            let flags = be(tfhd, 0).ok_or_else(bad)? & 0x00FF_FFFF;
            let id = be(tfhd, 4).ok_or_else(bad)?;
            let mut at = 8;
            let mut base_offset = None;
            if flags & 0x1 != 0 {
                base_offset = Some(be64(tfhd, at).ok_or_else(bad)?);
                at += 8;
            }
            if flags & 0x2 != 0 {
                at += 4;
            }
            let Some(track) = tracks.get_mut(&id) else {
                continue;
            };
            let mut default_duration = track.trex.duration;
            let mut default_size = track.trex.size;
            let mut default_flags = track.trex.flags;
            if flags & 0x8 != 0 {
                default_duration = be(tfhd, at).ok_or_else(bad)?;
                at += 4;
            }
            if flags & 0x10 != 0 {
                default_size = be(tfhd, at).ok_or_else(bad)?;
                at += 4;
            }
            if flags & 0x20 != 0 {
                default_flags = be(tfhd, at).ok_or_else(bad)?;
            }
            let base = match base_offset {
                Some(b) => b,
                None if flags & 0x2_0000 != 0 => start,
                None => implicit,
            };
            if let Some((_, tfdt)) = child_boxes(traf).find(|(n, _)| n == b"tfdt") {
                let dts = if tfdt.first() == Some(&1) {
                    be64(tfdt, 4).map(|d| d as i64)
                } else {
                    be(tfdt, 4).map(i64::from)
                };
                track.dts =
                    dts.ok_or_else(|| PacketError::malformed("decode time box is short"))?;
            }
            let mut data_pos = base;
            for (_, trun) in child_boxes(traf).filter(|(n, _)| n == b"trun") {
                let bad = || PacketError::malformed("track run is short");
                let flags = be(trun, 0).ok_or_else(bad)? & 0x00FF_FFFF;
                let count = be(trun, 4).ok_or_else(bad)?;
                let mut at = 8;
                if flags & 0x1 != 0 {
                    let rel = be(trun, at).ok_or_else(bad)? as i32;
                    data_pos = base
                        .checked_add_signed(i64::from(rel))
                        .ok_or_else(|| PacketError::malformed("track run data offset"))?;
                    at += 4;
                }
                let mut first_flags = None;
                if flags & 0x4 != 0 {
                    first_flags = Some(be(trun, at).ok_or_else(bad)?);
                    at += 4;
                }
                let fields = [0x100, 0x200, 0x400, 0x800]
                    .iter()
                    .filter(|f| flags & **f != 0)
                    .count();
                let need = (count as usize)
                    .checked_mul(fields * 4)
                    .and_then(|n| n.checked_add(at))
                    .ok_or_else(bad)?;
                if need > trun.len() {
                    return Err(bad());
                }
                if self.pending.len() + added.len() + count as usize > MAX_PENDING_SAMPLES {
                    return Err(too_many_pending());
                }
                for i in 0..count {
                    let mut field = |on: u32| {
                        if flags & on == 0 {
                            return None;
                        }
                        let v = be(trun, at);
                        at += 4;
                        v
                    };
                    let duration = field(0x100).unwrap_or(default_duration);
                    let size = field(0x200).unwrap_or(default_size);
                    let sample_flags = field(0x400)
                        .or(if i == 0 { first_flags } else { None })
                        .unwrap_or(default_flags);
                    // Read as signed whatever the version, as FFmpeg does.
                    let cto = field(0x800).map_or(0, |c| i64::from(c as i32));
                    if u64::from(size) > max_packet {
                        return Err(PacketError::LimitExceeded {
                            code: PACKETS_PACKET_TOO_LARGE,
                            limit: max_packet,
                            detail: format!(
                                "sample {} of track {id} has {size} bytes",
                                track.index
                            ),
                        });
                    }
                    let key = track.audio
                        || sample_flags & (SAMPLE_IS_NON_SYNC | SAMPLE_DEPENDS_YES) == 0;
                    added.push(Packet {
                        stream_id: id,
                        index: track.index,
                        dts: track.dts,
                        pts: track.dts.saturating_add(cto),
                        duration: u64::from(duration),
                        key,
                        data: PacketData::Range {
                            offset: data_pos,
                            size: u64::from(size),
                        },
                    });
                    data_pos = data_pos.checked_add(u64::from(size)).ok_or_else(|| {
                        PacketError::malformed("track run sample offsets overflow")
                    })?;
                    track.index += 1;
                    track.dts = track.dts.saturating_add(i64::from(duration));
                }
            }
            implicit = data_pos;
        }
        if !added.is_empty() {
            self.pending.extend(added);
            self.pending.make_contiguous().sort_by_key(offset);
        }
        Ok(())
    }

    /// Moves on until the reader wants bytes or is done.
    fn settle(&mut self) -> Result<(), PacketError> {
        loop {
            if self.current.is_some() {
                return Ok(());
            }
            match self.phase {
                Phase::Collect { .. } => return Ok(()),
                Phase::Header => {
                    if self.at.saturating_add(self.header_need()) <= self.length {
                        return Ok(());
                    }
                    // The walk is past the last whole box.
                    if self.index.is_none() {
                        return Err(PacketError::Malformed {
                            code: PACKETS_INDEX_MISSING,
                            detail: "no movie box".into(),
                        });
                    }
                    if let Some(p) = self.pending.front() {
                        return Err(out_of_bounds(p, self.length));
                    }
                    self.phase = Phase::Done;
                }
                Phase::Index => {
                    let next = self.index.as_mut().and_then(Mp4Index::next);
                    match next {
                        Some(p) => self.start(p?)?,
                        None => self.phase = Phase::Done,
                    }
                }
                Phase::Media { end } => match self.pending.front() {
                    Some(p) if offset(p) < end => {
                        if let Some(p) = self.pending.pop_front() {
                            self.start(p)?;
                        }
                    }
                    _ => self.phase = Phase::Header,
                },
                Phase::Done => return Ok(()),
            }
        }
    }

    fn start(&mut self, packet: Packet) -> Result<(), PacketError> {
        let PacketData::Range { offset, size } = packet.data;
        let end = offset
            .checked_add(size)
            .filter(|end| *end <= self.length)
            .ok_or_else(|| out_of_bounds(&packet, self.length))?;
        if offset < self.cursor {
            return Err(behind(&packet));
        }
        self.current = Some(Current {
            packet,
            pos: offset,
            end,
            started: false,
        });
        Ok(())
    }
}

fn offset(p: &Packet) -> u64 {
    let PacketData::Range { offset, .. } = p.data;
    offset
}

fn moof_header_size(moof: &[u8]) -> usize {
    if moof.get(..4) == Some(&[0, 0, 0, 1]) {
        16
    } else {
        8
    }
}

fn be(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn be64(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

fn out_of_bounds(p: &Packet, length: u64) -> PacketError {
    let PacketData::Range { offset, size } = p.data;
    PacketError::Malformed {
        code: PACKETS_PACKET_OUT_OF_BOUNDS,
        detail: format!(
            "packet {} of stream {} at {offset}+{size} is past the end at {length}",
            p.index, p.stream_id
        ),
    }
}

fn behind(p: &Packet) -> PacketError {
    PacketError::malformed(format!(
        "packet {} of stream {} at {} overlaps or precedes bytes already handed on",
        p.index,
        p.stream_id,
        offset(p)
    ))
}

fn too_many_pending() -> PacketError {
    PacketError::LimitExceeded {
        code: PACKETS_INDEX_TOO_LARGE,
        limit: MAX_PENDING_SAMPLES as u64,
        detail: "fragment samples queued ahead of their media".into(),
    }
}
