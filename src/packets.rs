//! Every packet of a file, one at a time, in file order.
//!
//! [`packets`] reads a file's sample index and yields one [`Packet`] per
//! sample: its stream, decode and presentation timestamps, duration, key
//! flag and where its bytes are. It is a separate entry point from
//! [`probe`](crate::probe): it is not held to the probe's read budget,
//! because walking every packet is its purpose, and it is held instead to
//! the limits in [`PacketOptions`], which bound memory, never the length of
//! the file. Payloads are not read until asked for with
//! [`Packets::read_data`].
//!
//! The timestamps are the container's own, in each stream's
//! [`timescale`](PacketStream::timescale): decode times summed from the
//! time-to-sample table from zero, presentation times with the composition
//! offset added. Edit lists are reported with the stream and are not
//! applied, so a caller that needs a particular demuxer's view of the
//! timeline applies them the way that demuxer does.
//!
//! Containers read: MP4 and QuickTime (ISO base media files with a sample
//! table). Any other content is refused with
//! [`packet_errors::PACKETS_UNSUPPORTED_FORMAT`].
//!
//! ```
//! use std::io::Cursor;
//! use mediaprobe::{PacketError, PacketOptions, packets};
//!
//! let error = packets(Cursor::new(b"not media at all"), "xyz", &PacketOptions::new())
//!     .err()
//!     .unwrap();
//! assert!(matches!(error, PacketError::Unsupported { .. }));
//! ```

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;

use crate::container::mp4;
use crate::detect::{ContainerFormat, resolve_container_format, sniff_container_format_from_bytes};
use crate::source::{ReadSeek, SizedReader};

/// Reason codes for [`PacketError`], one per condition. A code is stable
/// once released; its message is not.
pub mod packet_errors {
    /// The content is not a container the packet reader reads.
    pub const PACKETS_UNSUPPORTED_FORMAT: &str = "PACKETS_UNSUPPORTED_FORMAT";
    /// An MP4 whose samples are described by movie fragments, given to a
    /// reader that walks the movie box's index only ([`packets`](crate::packets())
    /// and [`PacketIndex`](crate::PacketIndex)); [`PacketPush`](crate::PacketPush)
    /// reads them.
    pub const PACKETS_FRAGMENTED_UNSUPPORTED: &str = "PACKETS_FRAGMENTED_UNSUPPORTED";
    /// The file has no movie box, so it has no sample index.
    pub const PACKETS_INDEX_MISSING: &str = "PACKETS_INDEX_MISSING";
    /// The movie box is larger than [`PacketOptions::max_index_bytes`](crate::PacketOptions::max_index_bytes).
    pub const PACKETS_INDEX_TOO_LARGE: &str = "PACKETS_INDEX_TOO_LARGE";
    /// More top-level boxes before the movie box than the reader walks.
    pub const PACKETS_TOO_MANY_BOXES: &str = "PACKETS_TOO_MANY_BOXES";
    /// The box structure or the sample index is broken.
    pub const PACKETS_MALFORMED: &str = "PACKETS_MALFORMED";
    /// A packet larger than [`PacketOptions::max_packet_bytes`](crate::PacketOptions::max_packet_bytes).
    pub const PACKETS_PACKET_TOO_LARGE: &str = "PACKETS_PACKET_TOO_LARGE";
    /// A packet's bytes lie past the end of the file.
    pub const PACKETS_PACKET_OUT_OF_BOUNDS: &str = "PACKETS_PACKET_OUT_OF_BOUNDS";
    /// Reading the source failed.
    pub const PACKETS_IO: &str = "PACKETS_IO";

    /// Every code, for exhaustive checks.
    pub const ALL: &[&str] = &[
        PACKETS_UNSUPPORTED_FORMAT,
        PACKETS_FRAGMENTED_UNSUPPORTED,
        PACKETS_INDEX_MISSING,
        PACKETS_INDEX_TOO_LARGE,
        PACKETS_TOO_MANY_BOXES,
        PACKETS_MALFORMED,
        PACKETS_PACKET_TOO_LARGE,
        PACKETS_PACKET_OUT_OF_BOUNDS,
        PACKETS_IO,
    ];
}

use packet_errors::*;

/// Why the packet reader could not start or continue.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PacketError {
    /// The content is not a container the packet reader reads.
    #[error("{format} is not read by the packet reader")]
    Unsupported {
        /// The reason code.
        code: &'static str,
        /// The container, or `"unknown"`.
        format: String,
    },
    /// The structure or the sample index is broken.
    #[error("malformed: {detail}")]
    Malformed {
        /// The reason code.
        code: &'static str,
        /// What was wrong.
        detail: String,
    },
    /// Something is larger than the reader's limit for it.
    #[error("over the packet reader's limit of {limit}: {detail}")]
    LimitExceeded {
        /// The reason code.
        code: &'static str,
        /// The limit that was passed.
        limit: u64,
        /// What passed it.
        detail: String,
    },
    /// Reading the source failed.
    #[error("I/O error: {message}")]
    Io {
        /// The kind of the underlying I/O error.
        kind: io::ErrorKind,
        /// The underlying error's message.
        message: String,
    },
}

impl PacketError {
    /// The reason code, one of [`packet_errors::ALL`].
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unsupported { code, .. }
            | Self::Malformed { code, .. }
            | Self::LimitExceeded { code, .. } => code,
            Self::Io { .. } => PACKETS_IO,
        }
    }

    pub(crate) fn malformed(detail: impl Into<String>) -> Self {
        Self::Malformed {
            code: PACKETS_MALFORMED,
            detail: detail.into(),
        }
    }
}

impl From<io::Error> for PacketError {
    fn from(error: io::Error) -> Self {
        Self::Io {
            kind: error.kind(),
            message: error.to_string(),
        }
    }
}

/// Limits for [`packets`]. Each is far above what a real file needs; they
/// bound what a damaged or hostile file can make the reader hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct PacketOptions {
    max_index_bytes: u64,
    max_packet_bytes: u64,
}

impl Default for PacketOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl PacketOptions {
    /// The largest sample index read into memory: 256 MiB. An MP4's movie
    /// box for ten hours of 60 fps video with audio is about 30 MiB.
    pub const DEFAULT_MAX_INDEX_BYTES: u64 = 256 * 1024 * 1024;
    /// The largest packet: 1 GiB less one byte, the size FFmpeg's demuxers
    /// refuse above.
    pub const DEFAULT_MAX_PACKET_BYTES: u64 = 0x3FFF_FFFF;

    /// The default limits.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            max_index_bytes: Self::DEFAULT_MAX_INDEX_BYTES,
            max_packet_bytes: Self::DEFAULT_MAX_PACKET_BYTES,
        }
    }

    /// Sets the largest sample index read into memory.
    #[must_use]
    pub const fn with_max_index_bytes(mut self, bytes: u64) -> Self {
        self.max_index_bytes = bytes;
        self
    }

    /// Sets the largest packet.
    #[must_use]
    pub const fn with_max_packet_bytes(mut self, bytes: u64) -> Self {
        self.max_packet_bytes = bytes;
        self
    }

    /// The largest sample index read into memory.
    #[must_use]
    pub const fn max_index_bytes(&self) -> u64 {
        self.max_index_bytes
    }

    /// The largest packet.
    #[must_use]
    pub const fn max_packet_bytes(&self) -> u64 {
        self.max_packet_bytes
    }
}

/// One edit of a stream's edit list, as the container states it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct PacketEdit {
    /// The edit's length, in the movie's timescale
    /// ([`Packets::movie_timescale`]).
    pub duration: u64,
    /// Where the edit starts in the stream's media, in the stream's
    /// timescale; -1 for an empty edit.
    pub media_time: i64,
    /// The playback rate as a 16.16 fixed-point number; `0x10000` is normal
    /// speed.
    pub rate: i32,
}

/// A stream the reader yields packets for.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PacketStream {
    /// The stream's id: an MP4 track ID. The same id the probe reports in
    /// [`StreamMetadata::id`](crate::StreamMetadata::id), as a number.
    pub id: u32,
    /// The handler type of an MP4 track (`vide`, `soun`, `sbtl`, `text`,
    /// ...), as stored; empty when the track has none.
    pub handler: String,
    /// The type of the stream's first sample entry (`avc1`, `mp4a`, ...), as
    /// stored; empty when the track has none.
    pub codec: String,
    /// Units per second of the stream's timestamps and durations.
    pub timescale: u32,
    /// Packets the movie box's index lists for the stream. `None` for a
    /// fragmented movie, whose packets are listed fragment by fragment.
    pub packets: Option<u64>,
    /// Whether the container lists the stream's sync samples. Without that
    /// list every packet is marked a key frame, as ISO/IEC 14496-12 says.
    pub sync_table: bool,
    /// The stream's edit list; empty when it has none.
    pub edits: Vec<PacketEdit>,
}

/// Where a packet's bytes are.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PacketData {
    /// Contiguous bytes of the source.
    Range {
        /// Byte offset from the start of the source.
        offset: u64,
        /// Length in bytes.
        size: u64,
    },
}

impl PacketData {
    /// The packet's length in bytes.
    #[must_use]
    pub const fn len(&self) -> u64 {
        match self {
            Self::Range { size, .. } => *size,
        }
    }

    /// Whether the packet has no bytes.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One packet.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Packet {
    /// The stream's [`id`](PacketStream::id).
    pub stream_id: u32,
    /// Index of the packet within its stream, from 0, in decode order.
    pub index: u64,
    /// Decode timestamp, in the stream's timescale.
    pub dts: i64,
    /// Presentation timestamp, in the stream's timescale.
    pub pts: i64,
    /// Duration, in the stream's timescale.
    pub duration: u64,
    /// Whether the container marks the packet a sync sample.
    pub key: bool,
    /// Where the bytes are.
    pub data: PacketData,
}

/// The packets of one file; see [`packets`].
pub struct Packets<R> {
    source: R,
    length: u64,
    container: &'static str,
    inner: Inner,
}

enum Inner {
    Mp4(mp4::packets::Mp4Index),
}

impl<R> fmt::Debug for Packets<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Packets")
            .field("container", &self.container)
            .field("length", &self.length)
            .field("streams", &self.streams())
            .finish_non_exhaustive()
    }
}

/// Opens `source` and reads its packet index.
///
/// `extension_hint` is used only when the content does not identify its
/// container, as for [`probe_source`](crate::probe_source).
///
/// # Errors
///
/// [`PacketError`] with the reason code of what stopped it: a container the
/// reader does not read, a missing, oversized or malformed index, or a read
/// that failed.
pub fn packets<R: Read + Seek>(
    mut source: R,
    extension_hint: &str,
    options: &PacketOptions,
) -> Result<Packets<R>, PacketError> {
    let length = source.seek(SeekFrom::End(0))?;
    source.seek(SeekFrom::Start(0))?;
    let mut header = [0_u8; 564];
    let mut size = 0;
    while size < header.len() {
        let n = source.read(&mut header[size..])?;
        if n == 0 {
            break;
        }
        size += n;
    }
    source.seek(SeekFrom::Start(0))?;
    let format = resolve_container_format(
        &extension_hint.to_ascii_lowercase(),
        sniff_container_format_from_bytes(&header[..size]),
    );
    let (container, inner) = match format {
        Some(ContainerFormat::Mp4) => {
            let reader: &mut dyn ReadSeek = &mut source;
            let mut sized = SizedReader::new(reader, length);
            ("mp4", Inner::Mp4(mp4::packets::open(&mut sized, options)?))
        }
        other => {
            return Err(PacketError::Unsupported {
                code: PACKETS_UNSUPPORTED_FORMAT,
                format: other
                    .map_or_else(|| "unknown".to_owned(), |f| format!("{f:?}").to_lowercase()),
            });
        }
    };
    Ok(Packets {
        source,
        length,
        container,
        inner,
    })
}

impl<R> Packets<R> {
    /// The container: `"mp4"` for MP4 and QuickTime.
    #[must_use]
    pub fn container(&self) -> &'static str {
        self.container
    }

    /// The streams, in the container's order.
    #[must_use]
    pub fn streams(&self) -> &[PacketStream] {
        match &self.inner {
            Inner::Mp4(p) => p.streams(),
        }
    }

    /// The movie's timescale, the unit of [`PacketEdit::duration`];
    /// `None` when the container states none.
    #[must_use]
    pub fn movie_timescale(&self) -> Option<u32> {
        match &self.inner {
            Inner::Mp4(p) => p.movie_timescale(),
        }
    }

    /// The source, for reading payloads elsewhere.
    pub fn into_inner(self) -> R {
        self.source
    }
}

impl<R: Read + Seek> Packets<R> {
    /// Reads `packet`'s bytes into `buf`, replacing what it held.
    ///
    /// # Errors
    ///
    /// [`PACKETS_PACKET_OUT_OF_BOUNDS`] when the bytes lie past the end of
    /// the source, or [`PACKETS_IO`] when the read fails.
    pub fn read_data(&mut self, packet: &Packet, buf: &mut Vec<u8>) -> Result<(), PacketError> {
        buf.clear();
        match &packet.data {
            &PacketData::Range { offset, size } => {
                if offset.checked_add(size).is_none_or(|end| end > self.length) {
                    return Err(PacketError::Malformed {
                        code: PACKETS_PACKET_OUT_OF_BOUNDS,
                        detail: format!(
                            "packet {} of stream {} at {offset}+{size} is past the end at {}",
                            packet.index, packet.stream_id, self.length
                        ),
                    });
                }
                // The size is at most the packet limit, which the reader
                // checked before yielding the packet.
                let size = usize::try_from(size)
                    .map_err(|_| PacketError::malformed("packet size does not fit in memory"))?;
                let read = self.source.seek(SeekFrom::Start(offset)).and_then(|_| {
                    buf.resize(size, 0);
                    self.source.read_exact(buf)
                });
                if let Err(e) = read {
                    buf.clear();
                    return Err(e.into());
                }
            }
        }
        Ok(())
    }
}

impl<R> Iterator for Packets<R> {
    type Item = Result<Packet, PacketError>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.inner {
            Inner::Mp4(p) => p.next(),
        }
    }
}

/// The packet index of an MP4's movie box, built from its bytes already in
/// hand.
///
/// For a caller that holds the `ftyp` and `moov` boxes (read once at open,
/// as a demuxer does) and wants the packets without a source to read: the
/// packets come in file order with the same fields as from [`packets`].
/// Pass it to [`PacketPush::from_index`] to have the packets' bytes handed
/// on as the file is fed.
pub struct PacketIndex {
    inner: mp4::packets::Mp4Index,
}

impl fmt::Debug for PacketIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PacketIndex")
            .field("streams", &self.streams())
            .finish_non_exhaustive()
    }
}

impl PacketIndex {
    /// The index in `boxes`: whole top-level MP4 boxes, the movie box among
    /// them. Other boxes are ignored.
    ///
    /// # Errors
    ///
    /// [`PACKETS_INDEX_MISSING`] without a movie box,
    /// [`PACKETS_INDEX_TOO_LARGE`] when `boxes` is over
    /// [`PacketOptions::max_index_bytes`], [`PACKETS_FRAGMENTED_UNSUPPORTED`]
    /// for a fragmented movie, or [`PACKETS_MALFORMED`].
    pub fn from_mp4_boxes(boxes: Vec<u8>, options: &PacketOptions) -> Result<Self, PacketError> {
        let inner = mp4::packets::Mp4Index::from_boxes(boxes, options)?;
        if inner.fragments().is_some() {
            return Err(mp4::packets::fragmented());
        }
        Ok(Self { inner })
    }

    /// The streams, in the container's order.
    #[must_use]
    pub fn streams(&self) -> &[PacketStream] {
        self.inner.streams()
    }

    /// The movie's timescale, the unit of [`PacketEdit::duration`];
    /// `None` when the container states none.
    #[must_use]
    pub fn movie_timescale(&self) -> Option<u32> {
        self.inner.movie_timescale()
    }
}

impl Iterator for PacketIndex {
    type Item = Result<Packet, PacketError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }
}

/// What [`PacketPush`] hands on as it consumes the bytes it is fed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PushEvent<'a> {
    /// The index is read: these are the streams. Comes once, before the
    /// first packet.
    Streams(&'a [PacketStream]),
    /// A packet starts; its bytes follow as [`PushEvent::Payload`].
    Packet(&'a Packet),
    /// The next bytes of the packet that started last, in order.
    Payload(&'a [u8]),
    /// The packet that started last is complete.
    PacketEnd,
}

/// An MP4 packet reader that never reads: it is fed the file's bytes by
/// offset and hands on each packet and its bytes.
///
/// [`wanted`](Self::wanted) names the bytes the reader needs next.
/// [`feed`](Self::feed) takes any bytes of the file by offset and consumes
/// the part that starts at what is wanted, moving on as far as the bytes
/// go; bytes before what is wanted are ignored, and bytes after it are left
/// to the caller, who may feed them again once the reader gets there.
/// [`floor`](Self::floor) is the lowest offset the reader can still want,
/// so a caller holding bytes out of order may drop those below it.
///
/// Before the movie box the top-level boxes are walked: `ftyp` and `moov`
/// are kept in memory, within [`PacketOptions::max_index_bytes`], and every
/// other box is skipped. A movie box at the end of the file is therefore
/// reached without its media; the reader then wants the media again from
/// the first packet, and [`floor`](Self::floor) stays at the first skipped
/// box until then. A fragmented movie is read on after its movie box, each
/// `moof` in memory within the same limit and its samples handed on in file
/// order. Packets go forward only: a packet that overlaps or precedes one
/// already handed on is refused as malformed.
///
/// ```
/// use mediaprobe::{PacketOptions, PacketPush, PushEvent};
///
/// let file = b"\0\0\0\x08free";
/// let mut push = PacketPush::mp4(file.len() as u64, &PacketOptions::new());
/// assert_eq!(push.wanted(), Some(0..8));
/// let error = push.feed(0, file, &mut |_: PushEvent<'_>| {}).unwrap_err();
/// assert_eq!(error.code(), mediaprobe::packet_errors::PACKETS_INDEX_MISSING);
/// ```
pub struct PacketPush {
    inner: mp4::packets::push::Push,
}

impl fmt::Debug for PacketPush {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PacketPush")
            .field("wanted", &self.wanted())
            .field("floor", &self.floor())
            .finish_non_exhaustive()
    }
}

impl PacketPush {
    /// A reader of an MP4 or QuickTime file of `length` bytes, starting at
    /// its first box.
    #[must_use]
    pub fn mp4(length: u64, options: &PacketOptions) -> Self {
        Self {
            inner: mp4::packets::push::Push::new(length, options),
        }
    }

    /// A reader of a file of `length` bytes whose index is `index`: the
    /// boxes are not walked, and the first bytes wanted are the first
    /// packet's.
    ///
    /// The reader starts at the index's next packet: a caller resuming
    /// part way through a file advances the index past the packets it has
    /// already handled (with [`Iterator::nth`]) before passing it here.
    ///
    /// # Errors
    ///
    /// [`PACKETS_PACKET_OUT_OF_BOUNDS`] when the first packet lies past
    /// `length`, or the index's own error for its first packet.
    pub fn from_index(length: u64, index: PacketIndex) -> Result<Self, PacketError> {
        Ok(Self {
            inner: mp4::packets::push::Push::with_index(length, index.inner)?,
        })
    }

    /// The bytes the reader needs next; `None` once it is done or has
    /// failed. The range is empty for a packet of no bytes, which a feed
    /// that reaches its offset, or [`finish`](Self::finish), completes.
    #[must_use]
    pub fn wanted(&self) -> Option<Range<u64>> {
        self.inner.wanted()
    }

    /// The lowest offset the reader may still want. Bytes below it are
    /// never wanted again.
    #[must_use]
    pub fn floor(&self) -> u64 {
        self.inner.floor()
    }

    /// The streams, once the index is read.
    #[must_use]
    pub fn streams(&self) -> Option<&[PacketStream]> {
        self.inner.streams()
    }

    /// The movie's timescale, once the index is read and if it states one.
    #[must_use]
    pub fn movie_timescale(&self) -> Option<u32> {
        self.inner.movie_timescale()
    }

    /// Where in the file the boxes the index was built from lie (`ftyp`
    /// and `moov`, in file order), so a caller can hand those bytes to
    /// [`PacketIndex::from_mp4_boxes`] later. Empty for a reader made with
    /// [`from_index`](Self::from_index) and until the movie box is read.
    #[must_use]
    pub fn index_ranges(&self) -> &[Range<u64>] {
        self.inner.index_ranges()
    }

    /// Whether every packet has been handed on.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.inner.is_done()
    }

    /// Feeds `data`, the file's bytes from `offset`, and hands what it
    /// completes to `sink`.
    ///
    /// # Errors
    ///
    /// The [`PacketError`] that stopped the reader. It is returned again by
    /// every later call.
    pub fn feed(
        &mut self,
        offset: u64,
        data: &[u8],
        sink: &mut dyn FnMut(PushEvent<'_>),
    ) -> Result<(), PacketError> {
        self.inner.feed(offset, data, &mut |e| sink(event(e)))
    }

    /// Says the caller has fed all it will: completes any packets of no
    /// bytes still owed and checks that nothing more is wanted.
    ///
    /// # Errors
    ///
    /// [`PACKETS_IO`] (an unexpected end of input) when bytes are still
    /// wanted, or the error that stopped the reader earlier.
    pub fn finish(&mut self, sink: &mut dyn FnMut(PushEvent<'_>)) -> Result<(), PacketError> {
        self.inner.finish(&mut |e| sink(event(e)))
    }
}

fn event(e: mp4::packets::push::Event<'_>) -> PushEvent<'_> {
    use mp4::packets::push::Event;
    match e {
        Event::Streams(s) => PushEvent::Streams(s),
        Event::Packet(p) => PushEvent::Packet(p),
        Event::Payload(b) => PushEvent::Payload(b),
        Event::PacketEnd => PushEvent::PacketEnd,
    }
}
