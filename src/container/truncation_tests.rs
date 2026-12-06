//! The truncation check: a structure that declares content past the end of
//! the file raises [`warning::CONTAINER_TRUNCATED`], the slack real muxers
//! leave does not, and the check costs no I/O.

use std::io::{Cursor, Read, Seek, SeekFrom};

use crate::{AnalysisDetails, DeclaredExtent, ExtentStructure, ProbeOptions, ProbeStatus, warning};

const MKV: &[u8] = include_bytes!("../../tests/media/h264_aac.mkv");
/// `ftyp`, `moov`, `free`, then `mdat` as the last box.
const MP4: &[u8] = include_bytes!("../../tests/media/chapters_nero.mp4");
const AVI: &[u8] = include_bytes!("../../tests/media/matrix_avi_002.avi");
const TS: &[u8] = include_bytes!("../../tests/media/matrix_ts_001.ts");

fn probe(bytes: &[u8], extension: &str) -> AnalysisDetails {
    crate::probe_source(Cursor::new(bytes), extension, &ProbeOptions::new())
        .unwrap_or_else(|error| panic!("{extension}: {error}"))
}

/// Each truncation warning's claim, with the offset it names.
fn claims(details: &AnalysisDetails) -> Vec<(DeclaredExtent, Option<u64>)> {
    details
        .report
        .warnings
        .iter()
        .filter(|item| item.code == warning::CONTAINER_TRUNCATED)
        .map(|item| {
            (
                item.declared_extent.expect("a declared extent"),
                item.offset,
            )
        })
        .collect()
}

fn claim(
    details: &AnalysisDetails,
    structure: ExtentStructure,
) -> Option<(DeclaredExtent, Option<u64>)> {
    claims(details)
        .into_iter()
        .find(|(extent, _)| extent.structure == structure)
}

fn extent(structure: ExtentStructure, declared_end: u64, file_length: u64) -> DeclaredExtent {
    DeclaredExtent {
        structure,
        declared_end,
        file_length,
    }
}

fn len(bytes: &[u8]) -> u64 {
    bytes.len() as u64
}

fn cut(bytes: &[u8], length: usize) -> Vec<u8> {
    bytes[..length].to_vec()
}

fn with_trailing_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut longer = bytes.to_vec();
    longer.extend_from_slice(&[0; 333]);
    longer
}

// Matroska: the Segment's 8-byte size field starts at 44 and its payload at
// 52; it ends at the end of the file. Cues, reached through the SeekHead,
// is the last element and starts at 18660.
const MKV_SEGMENT_SIZE_AT: usize = 44;
const MKV_SEGMENT_DATA: u64 = 52;
const MKV_CUES: usize = 18_660;

#[test]
fn intact_files_raise_nothing() {
    for (bytes, extension) in [(MKV, "mkv"), (MP4, "mp4"), (AVI, "avi"), (TS, "ts")] {
        assert_eq!(claims(&probe(bytes, extension)), [], "{extension}");
    }
}

#[test]
fn files_longer_than_they_declare_raise_nothing() {
    for (bytes, extension) in [(MKV, "mkv"), (MP4, "mp4"), (AVI, "avi"), (TS, "ts")] {
        let longer = with_trailing_bytes(bytes);
        assert_eq!(claims(&probe(&longer, extension)), [], "{extension}");
    }
}

#[test]
fn a_cut_matroska_segment_says_how_far_it_should_reach() {
    assert_eq!(MKV.len(), 18_688);
    assert_eq!(&MKV[MKV_CUES..MKV_CUES + 4], [0x1c, 0x53, 0xbb, 0x6b]);
    // Cut inside Cues: only the Segment reaches past the end.
    let short = cut(MKV, MKV.len() - 8);
    let details = probe(&short, "mkv");
    assert_eq!(
        claims(&details),
        [(
            extent(ExtentStructure::MatroskaSegment, len(MKV), len(&short)),
            Some(MKV_SEGMENT_DATA)
        )]
    );
    assert_eq!(claims(&details)[0].0.missing_bytes(), 8);
    assert!(!details.streams.is_empty());

    // Cut where Cues should start: the SeekHead entry for it points past the
    // end as well.
    let short = cut(MKV, MKV_CUES);
    let details = probe(&short, "mkv");
    assert_eq!(
        claim(&details, ExtentStructure::MatroskaSeekEntry),
        Some((
            extent(
                ExtentStructure::MatroskaSeekEntry,
                MKV_CUES as u64 + 4,
                len(&short)
            ),
            Some(MKV_CUES as u64)
        ))
    );
    assert_eq!(
        claim(&details, ExtentStructure::MatroskaSegment).map(|(extent, _)| extent),
        Some(extent(
            ExtentStructure::MatroskaSegment,
            len(MKV),
            len(&short)
        ))
    );
}

#[test]
fn an_unknown_size_matroska_segment_is_not_checked() {
    let mut unknown = MKV.to_vec();
    // An 8-byte size of all ones is the unknown size.
    unknown[MKV_SEGMENT_SIZE_AT..MKV_SEGMENT_SIZE_AT + 8]
        .copy_from_slice(&[0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
    assert_eq!(claims(&probe(&unknown, "mkv")), []);
    // Cut where Cues should start: neither the Segment nor its seek entries
    // claim anything.
    assert_eq!(claims(&probe(&cut(&unknown, MKV_CUES), "mkv")), []);
}

#[test]
fn a_matroska_segment_short_of_the_file_raises_nothing() {
    // A Segment size that leaves out trailing elements ends before the file.
    let mut short_segment = MKV.to_vec();
    let size = MKV.len() as u64 - MKV_SEGMENT_DATA - 28;
    short_segment[MKV_SEGMENT_SIZE_AT..MKV_SEGMENT_SIZE_AT + 8]
        .copy_from_slice(&(size | 1 << 56).to_be_bytes());
    assert_eq!(claims(&probe(&short_segment, "mkv")), []);
}

/// Where the top-level boxes of an MP4 start, with their names.
fn mp4_boxes(bytes: &[u8]) -> Vec<(usize, [u8; 4])> {
    let mut boxes = Vec::new();
    let mut at = 0;
    while at + 8 <= bytes.len() {
        let size = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        boxes.push((at, bytes[at + 4..at + 8].try_into().unwrap()));
        if size < 8 {
            break;
        }
        at += size;
    }
    boxes
}

fn mp4_mdat() -> usize {
    let boxes = mp4_boxes(MP4);
    let (at, name) = *boxes.last().unwrap();
    assert_eq!(&name, b"mdat");
    assert!(boxes.iter().position(|(_, name)| name == b"moov") < Some(boxes.len() - 1));
    at
}

#[test]
fn a_cut_mp4_names_its_last_box_and_its_last_chunk() {
    let mdat = mp4_mdat();
    let short = cut(MP4, MP4.len() - 100);
    let details = probe(&short, "mp4");
    assert_eq!(
        claim(&details, ExtentStructure::Mp4TopLevelBox),
        Some((
            extent(ExtentStructure::Mp4TopLevelBox, len(MP4), len(&short)),
            Some(mdat as u64)
        ))
    );
    let (table, chunk) = claim(&details, ExtentStructure::Mp4SampleTable).unwrap();
    assert!(table.declared_end > len(&short) && table.declared_end <= len(MP4));
    assert!(chunk.is_some_and(|chunk| chunk > mdat as u64));
    // The tracks are still read, and the warning leaves the status alone.
    assert!(!details.streams.is_empty());
    assert_eq!(details.report.status, probe(MP4, "mp4").report.status);
}

#[test]
fn an_mp4_box_running_to_the_end_of_the_file_is_checked_by_its_samples_only() {
    let mdat = mp4_mdat();
    let mut to_end = MP4.to_vec();
    to_end[mdat..mdat + 4].copy_from_slice(&0_u32.to_be_bytes());
    assert_eq!(claims(&probe(&to_end, "mp4")), []);
    let short = cut(&to_end, to_end.len() - 100);
    let details = probe(&short, "mp4");
    assert_eq!(claim(&details, ExtentStructure::Mp4TopLevelBox), None);
    assert!(claim(&details, ExtentStructure::Mp4SampleTable).is_some());
}

#[test]
fn an_mp4_box_with_a_64_bit_size_is_read_as_one() {
    let mdat = mp4_mdat();
    let mdat_size = MP4.len() - mdat;
    let mut large = MP4[..mdat].to_vec();
    large.extend_from_slice(&1_u32.to_be_bytes());
    large.extend_from_slice(b"mdat");
    large.extend_from_slice(&(mdat_size as u64 + 8).to_be_bytes());
    large.extend_from_slice(&MP4[mdat + 8..]);
    assert_eq!(claims(&probe(&large, "mp4")), []);
    let short = cut(&large, large.len() - 100);
    assert_eq!(
        claim(&probe(&short, "mp4"), ExtentStructure::Mp4TopLevelBox),
        Some((
            extent(ExtentStructure::Mp4TopLevelBox, len(&large), len(&short)),
            Some(mdat as u64)
        ))
    );
}

#[test]
fn a_wrapped_mp4_box_size_raises_nothing() {
    // A 32-bit size that wrapped is smaller than the box, so the walk lands
    // inside media data. Whatever it reads there is not a claim.
    let mdat = mp4_mdat();
    let mut wrapped = MP4.to_vec();
    let size = (MP4.len() - mdat) as u32 / 2;
    wrapped[mdat..mdat + 4].copy_from_slice(&size.to_be_bytes());
    if let Ok(details) = crate::probe_source(Cursor::new(&wrapped), "mp4", &ProbeOptions::new()) {
        assert_eq!(claims(&details), []);
    }
}

#[test]
fn mp4_samples_in_another_file_are_not_checked() {
    let mdat = mp4_mdat();
    let mut external = MP4.to_vec();
    external[mdat..mdat + 4].copy_from_slice(&0_u32.to_be_bytes());
    // Clear the self-contained flag of every `url ` data reference.
    let mut from = 0;
    while let Some(at) = external[from..]
        .windows(4)
        .position(|window| window == b"url ")
    {
        let flags = from + at + 7;
        external[flags] &= !1;
        from = flags;
    }
    assert!(from > 0, "the fixture has a data reference");
    let short = cut(&external, external.len() - 100);
    assert_eq!(claims(&probe(&short, "mp4")), []);
}

fn qt_box(name: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = (8 + payload.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(name);
    out.extend_from_slice(payload);
    out
}

/// A version 0 full box holding `fields`.
fn qt_full_box(name: &[u8; 4], fields: &[u32]) -> Vec<u8> {
    let mut payload = vec![0; 4];
    for field in fields {
        payload.extend_from_slice(&field.to_be_bytes());
    }
    qt_box(name, &payload)
}

/// A QuickTime file with one IMA4 mono sound track in one chunk, its
/// `stsz` the constant 1 that QuickTime writes for sound. `stsc` counts
/// 6400 samples, which IMA4 packs into 3400 bytes (34 per 64 samples), so
/// `samples * sample_size` would claim 3000 bytes past the end of the file.
fn ima4_mov() -> Vec<u8> {
    const SAMPLES: u32 = 6_400;
    const BYTES: usize = 3_400;
    let mut mvhd = vec![0; 100];
    mvhd[12..16].copy_from_slice(&8_000_u32.to_be_bytes());
    mvhd[16..20].copy_from_slice(&SAMPLES.to_be_bytes());
    mvhd[20..24].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
    mvhd[96..100].copy_from_slice(&2_u32.to_be_bytes());
    let mut tkhd = vec![0; 84];
    tkhd[3] = 7;
    tkhd[12..16].copy_from_slice(&1_u32.to_be_bytes());
    tkhd[20..24].copy_from_slice(&SAMPLES.to_be_bytes());
    tkhd[36..38].copy_from_slice(&0x0100_u16.to_be_bytes());
    let mut mdhd = vec![0; 24];
    mdhd[12..16].copy_from_slice(&8_000_u32.to_be_bytes());
    mdhd[16..20].copy_from_slice(&SAMPLES.to_be_bytes());
    let mut hdlr = vec![0; 4];
    hdlr.extend_from_slice(b"mhlrsoun");
    hdlr.extend_from_slice(&[0; 13]);
    // A version 0 QuickTime sound description: mono, 16-bit, 8 kHz.
    let mut ima4 = vec![0, 0, 0, 0, 0, 0, 0, 1];
    ima4.extend_from_slice(&[0; 8]);
    ima4.extend_from_slice(&1_u16.to_be_bytes());
    ima4.extend_from_slice(&16_u16.to_be_bytes());
    ima4.extend_from_slice(&[0; 4]);
    ima4.extend_from_slice(&(8_000_u32 << 16).to_be_bytes());
    let mut stsd = vec![0, 0, 0, 0, 0, 0, 0, 1];
    stsd.extend_from_slice(&qt_box(b"ima4", &ima4));
    let mut dref = vec![0, 0, 0, 0, 0, 0, 0, 1];
    dref.extend_from_slice(&qt_full_box(b"url ", &[]));
    let dref_len = dref.len();
    dref[dref_len - 1] = 1;
    let trak = |chunk_offset: u32| {
        let stbl = [
            qt_box(b"stsd", &stsd),
            qt_full_box(b"stts", &[1, SAMPLES, 1]),
            qt_full_box(b"stsc", &[1, 1, SAMPLES, 1]),
            qt_full_box(b"stsz", &[1, SAMPLES]),
            qt_full_box(b"stco", &[1, chunk_offset]),
        ]
        .concat();
        let minf = [
            qt_full_box(b"smhd", &[0]),
            qt_box(b"dinf", &qt_box(b"dref", &dref)),
            qt_box(b"stbl", &stbl),
        ]
        .concat();
        let mdia = [
            qt_box(b"mdhd", &mdhd),
            qt_box(b"hdlr", &hdlr),
            qt_box(b"minf", &minf),
        ]
        .concat();
        let trak = [qt_box(b"tkhd", &tkhd), qt_box(b"mdia", &mdia)].concat();
        let moov = [qt_box(b"mvhd", &mvhd), qt_box(b"trak", &trak)].concat();
        [qt_box(b"ftyp", b"qt  \0\0\0\0qt  "), qt_box(b"moov", &moov)].concat()
    };
    let header_len = trak(0).len();
    let mut file = trak((header_len + 8) as u32);
    file.extend_from_slice(&qt_box(b"mdat", &[0x77; BYTES]));
    file
}

#[test]
fn constant_size_sound_samples_are_not_counted_as_bytes() {
    let mov = ima4_mov();
    let details = probe(&mov, "mov");
    assert_eq!(
        details
            .streams
            .iter()
            .filter(|stream| stream.kind == crate::StreamKind::Audio)
            .count(),
        1
    );
    assert_eq!(claims(&details), []);
    // Cut short, the media data box still says so; the sample table does
    // not speak for sound with a constant size.
    let short = cut(&mov, mov.len() - 100);
    let mdat = mov.len() - 3_408;
    assert_eq!(
        claims(&probe(&short, "mov")),
        [(
            extent(ExtentStructure::Mp4TopLevelBox, len(&mov), len(&short)),
            Some(mdat as u64)
        )]
    );
}

// AVI: `movi` starts at 9994 and ends at 829238, where `idx1` starts; the
// RIFF size covers the whole file.
const AVI_MOVI: usize = 9_994;
const AVI_IDX1: usize = 829_238;

#[test]
fn a_cut_avi_names_its_riff_size_list_and_index() {
    assert_eq!(&AVI[AVI_MOVI + 8..AVI_MOVI + 12], b"movi");
    assert_eq!(&AVI[AVI_IDX1..AVI_IDX1 + 4], b"idx1");
    // Cut inside the index.
    let short = cut(AVI, AVI.len() - 16);
    let details = probe(&short, "avi");
    assert_eq!(
        claims(&details),
        [
            (
                extent(ExtentStructure::RiffSize, len(AVI), len(&short)),
                Some(0)
            ),
            (
                extent(ExtentStructure::AviIndex, len(AVI), len(&short)),
                Some(AVI_IDX1 as u64)
            ),
        ]
    );
    assert!(!details.streams.is_empty());

    // Cut inside the media list: the index is gone altogether.
    let short = cut(AVI, AVI_MOVI + 4096);
    let details = probe(&short, "avi");
    assert_eq!(
        claims(&details),
        [
            (
                extent(ExtentStructure::RiffSize, len(AVI), len(&short)),
                Some(0)
            ),
            (
                extent(ExtentStructure::AviMovi, AVI_IDX1 as u64, len(&short)),
                Some(AVI_MOVI as u64)
            ),
        ]
    );
    assert!(!details.streams.is_empty());
    assert_ne!(details.report.status, ProbeStatus::Malformed);
}

#[test]
fn an_avi_riff_size_counting_an_unwritten_pad_byte_raises_nothing() {
    let mut padded = AVI.to_vec();
    padded[4..8].copy_from_slice(&(AVI.len() as u32 - 8 + 1).to_le_bytes());
    assert_eq!(claims(&probe(&padded, "avi")), []);
}

#[test]
fn an_avi_riff_size_counting_its_own_header_raises_nothing() {
    let riff_size = |size: u32| {
        let mut file = AVI.to_vec();
        file[4..8].copy_from_slice(&size.to_le_bytes());
        file
    };
    // Up to 8 bytes over: the size counts the RIFF header.
    assert_eq!(claims(&probe(&riff_size(AVI.len() as u32), "avi")), []);
    let nine_over = riff_size(AVI.len() as u32 + 1);
    assert_eq!(
        claims(&probe(&nine_over, "avi")),
        [(
            extent(ExtentStructure::RiffSize, len(AVI) + 9, len(AVI)),
            Some(0)
        )]
    );
    // The index keeps only the pad byte's slack: cut 4 bytes, it is short
    // while the RIFF size is still within its slack.
    let short = cut(AVI, AVI.len() - 4);
    assert_eq!(
        claims(&probe(&short, "avi")),
        [(
            extent(ExtentStructure::AviIndex, len(AVI), len(&short)),
            Some(AVI_IDX1 as u64)
        )]
    );
}

#[test]
fn an_avi_followed_by_an_extension_riff_raises_nothing() {
    // OpenDML continues past the first RIFF in `RIFF AVIX` chunks, so the
    // first RIFF's size ends before the file.
    let mut extended = AVI.to_vec();
    extended.extend_from_slice(b"RIFF");
    extended.extend_from_slice(&12_u32.to_le_bytes());
    extended.extend_from_slice(b"AVIXJUNK");
    extended.extend_from_slice(&0_u32.to_le_bytes());
    assert_eq!(claims(&probe(&extended, "avi")), []);
}

#[test]
fn a_transport_stream_cut_mid_packet_raises_nothing() {
    let short = cut(TS, TS.len() - 100);
    assert_eq!(claims(&probe(&short, "ts")), []);
}

/// A reader that counts every read and seek the probe makes, including the
/// length seek before the budget applies.
struct Counting<R> {
    inner: R,
    reads: u64,
    seeks: u64,
    bytes: u64,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.reads += 1;
        self.bytes += read as u64;
        Ok(read)
    }
}

impl<R: Seek> Seek for Counting<R> {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.seeks += 1;
        self.inner.seek(position)
    }
}

/// The reads, seeks and bytes a default probe of each intact file made
/// before the truncation check existed. The check reads nothing of its own,
/// so these must not change.
const IO_BEFORE_THE_CHECK: [(&str, u64, u64, u64); 4] = [
    ("mkv", 100, 163, 832_319),
    ("mp4", 23, 23, 7_721),
    ("avi", 159, 95, 205_996),
    ("ts", 10, 14, 141_564),
];

#[test]
fn the_check_makes_no_reads_or_seeks_of_its_own() {
    for ((extension, reads, seeks, bytes), file) in
        IO_BEFORE_THE_CHECK.into_iter().zip([MKV, MP4, AVI, TS])
    {
        let mut source = Counting {
            inner: Cursor::new(file),
            reads: 0,
            seeks: 0,
            bytes: 0,
        };
        crate::probe_source(&mut source, extension, &ProbeOptions::new()).unwrap();
        assert_eq!(
            (source.reads, source.seeks, source.bytes),
            (reads, seeks, bytes),
            "{extension}"
        );
    }
}
