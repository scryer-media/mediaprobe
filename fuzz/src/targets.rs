//! The bodies of the fuzz targets, shared by `fuzz_targets/` and by the
//! regression test, which replays every literal in `regressions.rs` through
//! the same function its target uses.
//!
//! Every analysis is held to the same invariants: no panic, no more bytes
//! or I/O operations taken from the source than the read budgets allow
//! (counted outside the parser), a report that agrees with those budgets,
//! and an analysis that serialises.

use crate::inputs::{self, Input};
use crate::shim;
use crate::source::{Counting, Sparse};
use mediaprobe::{AnalysisDetails, ProbeDepth, ProbeOptions};
use serde_json::Value;
use std::io::{Cursor, Read, Seek};

/// The read budget `probe_source` applies by default.
pub const BYTE_BUDGET: u64 = ProbeOptions::DEFAULT_READ_BUDGET_BYTES;
/// The I/O-operation budget `probe_source` applies by default.
pub const IO_LIMIT: u64 = ProbeOptions::DEFAULT_IO_LIMIT;
/// Operations an entry point makes before its budget wraps the source: the
/// one seek to the end that learns the length.
pub const ENTRY_OPERATIONS: u64 = 1;
/// What the structural diagnosis may read: its default budget.
pub const DIAGNOSIS_BUDGET: u64 = 8 * 1024 * 1024;

fn check_report(details: &Value, label: &str) {
    if let Some(report) = details.get("report") {
        let read = report
            .get("bytes_read")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let seeks = report.get("seeks").and_then(Value::as_u64).unwrap_or(0);
        assert!(
            read <= BYTE_BUDGET,
            "{label}: report says {read} bytes read"
        );
        assert!(seeks <= IO_LIMIT, "{label}: report says {seeks} seeks");
    }
}

/// Probe `source` at `depth` and hold the result to the invariants.
pub fn analyze_counted_at<S: Read + Seek>(
    source: S,
    extension: &str,
    depth: ProbeDepth,
) -> Option<Value> {
    let mut counting = Counting::new(source);
    let result = shim::analyze(&mut counting, extension, depth);
    assert!(
        counting.bytes <= BYTE_BUDGET,
        "probe took {} bytes from the source",
        counting.bytes
    );
    assert!(
        counting.operations <= IO_LIMIT + ENTRY_OPERATIONS,
        "probe made {} I/O calls",
        counting.operations
    );
    let details = result.ok()?;
    check_report(&details, "probe");
    Some(details)
}

/// [`analyze_counted_at`] at full depth.
pub fn analyze_counted<S: Read + Seek>(source: S, extension: &str) -> Option<Value> {
    analyze_counted_at(source, extension, ProbeDepth::Full)
}

fn diagnose_counted(bytes: &[u8], extension: &str) {
    let mut counting = Counting::new(Cursor::new(bytes));
    let _ = shim::diagnose(&mut counting, extension);
    assert!(
        counting.bytes <= DIAGNOSIS_BUDGET,
        "diagnosis took {} bytes from the source",
        counting.bytes
    );
}

/// Probe and diagnose one in-memory input.
pub fn run(input: &Input) {
    analyze_counted(Cursor::new(&input.bytes[..]), &input.extension);
    diagnose_counted(&input.bytes, &input.extension);
}

/// A container target: the input as a file with a fixed extension.
pub fn container(data: &[u8], extension: &str) {
    run(&Input {
        bytes: data.to_vec(),
        extension: extension.to_owned(),
    });
}

pub fn dispatch(data: &[u8]) {
    run(&inputs::dispatch(data));
}

pub fn codec_config(data: &[u8]) {
    run(&inputs::codec_config(data));
}

pub fn bitstream(data: &[u8]) {
    run(&inputs::bitstream(data));
}

pub fn hdr_sei(data: &[u8]) {
    run(&inputs::hdr_sei(data));
}

pub fn dolby_vision(data: &[u8]) {
    run(&inputs::dolby_vision(data));
}

/// Disc images through a seekable reader and the path-based probe.
pub fn disc(data: &[u8]) {
    let mut counting = Counting::new(Cursor::new(data));
    let seed = data
        .first_chunk::<8>()
        .copied()
        .map(u64::from_le_bytes)
        .unwrap_or_default();
    let length = match seed & 3 {
        0 => 0,
        1 => data.len() as u64,
        _ => seed,
    };
    let (bytes, operations) = shim::read_disc(&mut counting, length, seed);
    assert!(counting.bytes <= 256 * 1024 * 1024 + bytes);
    assert!(counting.operations <= 262_144 + ENTRY_OPERATIONS + operations);

    thread_local! {
        static PATH: std::path::PathBuf = std::env::temp_dir()
            .join(format!("mediaprobe-fuzz-{}.iso", std::process::id()));
    }
    PATH.with(|path| {
        std::fs::write(path, data).expect("writing the scratch disc image");
        if let Ok(analysis) = shim::analyze_path(path) {
            // The disc reader has its own, larger budgets: 128 MiB and 4096
            // operations across navigation and the selected title.
            let read = analysis
                .pointer("/report/bytes_read")
                .and_then(Value::as_u64);
            assert!(
                read.unwrap_or(0) <= 128 * 1024 * 1024,
                "disc read {read:?} bytes"
            );
        }
    });
}

/// Paths a fuzzed disc folder is built from. The spellings vary in case, as
/// extracted discs do.
const FOLDER_PATHS: [&str; 16] = [
    "BDMV/index.bdmv",
    "BDMV/MovieObject.bdmv",
    "BDMV/PLAYLIST/00000.mpls",
    "BDMV/PLAYLIST/00001.mpls",
    "bdmv/playlist/00002.MPLS",
    "BDMV/CLIPINF/00000.clpi",
    "BDMV/CLIPINF/00001.clpi",
    "BDMV/STREAM/00000.m2ts",
    "BDMV/STREAM/00001.m2ts",
    "BDMV/STREAM/00002.M2TS",
    "VIDEO_TS/VIDEO_TS.IFO",
    "VIDEO_TS/VTS_01_0.IFO",
    "VIDEO_TS/VTS_01_1.VOB",
    "VIDEO_TS/VTS_01_2.VOB",
    "video_ts/vts_02_0.ifo",
    "video_ts/vts_02_1.vob",
];

/// The files of a fuzzed disc folder. The input is a run of records: one
/// byte that picks a path (its high bits make the listing declare a length
/// the file does not have), a little-endian `u16` length, and that many
/// bytes of content, which `content` turns into the file's bytes.
fn folder_files(data: &[u8], content: impl Fn(u8, &[u8]) -> Vec<u8>) -> Vec<shim::FolderFile> {
    folder_files_in(&FOLDER_PATHS, data, content)
}

/// As [`folder_files`], with the paths a pick byte's low four bits choose
/// from.
fn folder_files_in(
    paths: &[&str; 16],
    data: &[u8],
    content: impl Fn(u8, &[u8]) -> Vec<u8>,
) -> Vec<shim::FolderFile> {
    let mut files = Vec::<shim::FolderFile>::new();
    let mut rest = data;
    while let [pick, low, high, tail @ ..] = rest {
        let length = usize::from(u16::from_le_bytes([*low, *high])).min(tail.len());
        let (record, tail) = tail.split_at(length);
        rest = tail;
        let path = paths[usize::from(pick & 0x0f)];
        if files.iter().any(|(existing, _, _)| existing == path) {
            continue;
        }
        let bytes = content(*pick, record);
        let declared = match pick >> 6 {
            0 | 1 => bytes.len() as u64,
            2 => bytes.len() as u64 + 2048 * u64::from(pick & 0x30),
            _ => u64::MAX >> (pick & 0x30),
        };
        files.push((path.to_string(), declared, bytes));
    }
    files
}

/// Graphics segments, each a type, a big-endian `u16` length and that many
/// bytes, carried one to a PES packet on the first interactive graphics
/// packet id, in 192-byte transport packets.
pub fn graphics_clip(segments: &[u8]) -> Vec<u8> {
    let mut clip = Vec::new();
    let mut continuity = 0u8;
    let mut packet = |start: bool, payload: &[u8]| {
        let mut bytes = [0xffu8; 192];
        bytes[..4].fill(0);
        bytes[4..7].copy_from_slice(&[0x47, u8::from(start) << 6 | 0x14, 0x00]);
        let stuffing = 184 - payload.len();
        bytes[7] = if stuffing == 0 { 0x10 } else { 0x30 } | continuity;
        if stuffing > 0 {
            bytes[8] = (stuffing - 1) as u8;
            if stuffing > 1 {
                bytes[9] = 0;
            }
        }
        bytes[8 + stuffing..].copy_from_slice(payload);
        clip.extend_from_slice(&bytes);
        continuity = (continuity + 1) & 0x0f;
    };
    // The layout is detected from the first packets: start with null ones.
    for _ in 0..8 {
        packet(false, &[]);
    }
    let mut rest = segments;
    while let [_, high, low, ..] = rest {
        let length = (3 + usize::from(u16::from_be_bytes([*high, *low]))).min(rest.len());
        let (segment, tail) = rest.split_at(length);
        rest = tail;
        let mut pes = vec![0, 0, 1, 0xbd];
        pes.extend_from_slice(&((8 + segment.len()) as u16).to_be_bytes());
        pes.extend_from_slice(&[0x80, 0x80, 5, 0x21, 0x00, 0x01, 0x00, 0x01]);
        pes.extend_from_slice(segment);
        for (index, chunk) in pes.chunks(184).enumerate() {
            packet(index == 0, chunk);
        }
    }
    clip
}

/// Blu-ray menus, through the folder API. The input is a disc folder as
/// [`disc_folder`] takes it; a clip whose pick byte has its top bits `01`
/// holds graphics segments, carried in a transport stream for it.
pub fn disc_menu(data: &[u8]) {
    let files = folder_files(data, |pick, content| {
        if pick >> 6 == 1 && (7..=9).contains(&(pick & 0x0f)) {
            graphics_clip(content)
        } else {
            content.to_vec()
        }
    });
    let (menu, taken) = shim::read_menu(&files);
    // The menu bounds: 512 MiB read, 256 pages, 512 buttons a page, 4096 by
    // 4096 pixels an image and 64 MiB of images.
    assert!(taken <= 512 * 1024 * 1024, "menu read {taken} bytes");
    assert!(menu.pages.len() <= 256, "{} pages", menu.pages.len());
    let mut held = 0usize;
    for page in &menu.pages {
        assert!(page.buttons.len() <= 512, "{} buttons", page.buttons.len());
        for button in &page.buttons {
            for image in button.image.iter().chain(&button.selected_image) {
                assert!(image.width <= 4096 && image.height <= 4096);
                assert_eq!(
                    image.pixels.len(),
                    usize::from(image.width) * usize::from(image.height)
                );
                assert_eq!(image.palette.len(), 1024);
                held += image.pixels.len() + image.palette.len();
            }
        }
    }
    assert!(held <= 64 * 1024 * 1024, "menu held {held} bytes of images");
}

const DVD_MENU_PATHS: [&str; 16] = [
    "VIDEO_TS/VIDEO_TS.IFO",
    "VIDEO_TS/VIDEO_TS.VOB",
    "VIDEO_TS/VTS_01_0.IFO",
    "VIDEO_TS/VTS_01_0.VOB",
    "VIDEO_TS/VTS_02_0.IFO",
    "video_ts/vts_02_0.vob",
    "VIDEO_TS/VTS_03_0.IFO",
    "VIDEO_TS/VTS_03_0.VOB",
    "VIDEO_TS/VTS_01_1.VOB",
    "VIDEO_TS/VTS_02_1.VOB",
    "VIDEO_TS/VTS_04_0.IFO",
    "VIDEO_TS/VTS_04_0.VOB",
    "BDMV/index.bdmv",
    "VIDEO_TS/VTS_05_0.IFO",
    "VIDEO_TS/VTS_05_0.VOB",
    "VIDEO_TS/VIDEO_TS.BUP",
];

/// Packs of one sector each: every record of `content` is a stream id and
/// up to one sector's packet, after an MPEG-2 pack header.
pub fn dvd_packs(content: &[u8]) -> Vec<u8> {
    let mut vob = Vec::new();
    for record in content.chunks(2028) {
        let [id, packet @ ..] = record else { continue };
        let mut sector = vec![0, 0, 1, 0xba, 0x44, 0, 4, 0, 4, 1, 1, 0x89, 0xc3, 0xf8];
        sector.extend([0, 0, 1, *id]);
        sector.extend((packet.len() as u16).to_be_bytes());
        sector.extend(packet);
        sector.resize(2048, 0xff);
        vob.extend(sector);
    }
    vob
}

/// DVD menus, through the folder API. A menu VOB whose pick byte has its
/// top bits `01` is carried in packs built by [`dvd_packs`].
pub fn dvd_menu(data: &[u8]) {
    let files = folder_files_in(&DVD_MENU_PATHS, data, |pick, content| {
        if pick >> 6 == 1 && DVD_MENU_PATHS[usize::from(pick & 0x0f)].ends_with("_0.VOB") {
            dvd_packs(content)
        } else {
            content.to_vec()
        }
    });
    let (menu, taken) = shim::read_menu(&files);
    // The menu bounds: 512 MiB read, 256 pages, 36 buttons a page, and
    // 64 MiB of subpictures held.
    assert!(taken <= 512 * 1024 * 1024, "menu read {taken} bytes");
    assert!(menu.pages.len() <= 256, "{} pages", menu.pages.len());
    let mut held = 0usize;
    for page in menu
        .pages
        .iter()
        .filter(|page| page.program_chain.is_some())
    {
        assert!(page.buttons.len() <= 36, "{} buttons", page.buttons.len());
        assert!(page.buttons.iter().all(|button| button.targets.len() <= 1));
        if let Some(subpicture) = &page.subpicture {
            assert_eq!(subpicture.palette.len(), 48);
            let size = usize::from(u16::from_be_bytes([subpicture.data[0], subpicture.data[1]]));
            assert_eq!(subpicture.data.len(), size);
            held += size;
        }
    }
    assert!(
        held <= 64 * 1024 * 1024,
        "menu held {held} bytes of subpictures"
    );
}

/// Disc folders, as [`folder_files`] builds them.
pub fn disc_folder(data: &[u8]) {
    let files = folder_files(data, |_, content| content.to_vec());
    let (analysis, taken) = shim::analyze_folder(&files);
    // The disc budgets: 128 MiB across navigation and the selected title.
    assert!(taken <= 128 * 1024 * 1024, "disc folder read {taken} bytes");
    let read = analysis
        .pointer("/report/bytes_read")
        .and_then(Value::as_u64);
    assert!(
        read.unwrap_or(0) <= 128 * 1024 * 1024,
        "disc folder reported {read:?} bytes"
    );
}

/// SIMD and scalar paths agree: every dispatched scanner on the raw input
/// against its scalar fallback. (Acceleration is chosen once per process
/// from the environment, so a whole-probe comparison is a separate run with
/// `SCRYER_MEDIAINFO_ACCEL=off`, not something one input can toggle.)
pub fn simd_differential(data: &[u8]) {
    if let Err(divergence) = shim::scanner_differential(data) {
        panic!("SIMD and scalar scanners disagree: {divergence}");
    }
}

/// The read budgets hold on a 1 TiB virtual file whose head and tail are the
/// input: nothing scans the zeros between, and no length field sizes an
/// allocation or a loop past the budget.
pub fn budget(data: &[u8]) {
    let input = inputs::dispatch(data);
    let tail = input.bytes[input.bytes.len().saturating_sub(4096)..].to_vec();
    let sparse = Sparse::new(input.bytes.clone(), tail, 1 << 40);
    analyze_counted(sparse, &input.extension);
}

/// `probe_source` end to end at the depth the first byte picks, on the
/// dispatcher's input from the rest.
pub fn probe_depths(data: &[u8]) {
    let (depth, rest) = match data.split_first() {
        Some((first, rest)) => (shim::DEPTHS[usize::from(*first) % shim::DEPTHS.len()], rest),
        None => (ProbeDepth::Full, data),
    };
    let input = inputs::dispatch(rest);
    analyze_counted_at(Cursor::new(&input.bytes[..]), &input.extension, depth);
}

/// Most key and value bytes of tags one probe keeps, across the file and
/// every stream.
pub const TAG_BYTES_LIMIT: usize = 256 * 1024;

/// Key and value bytes of every tag in a serialized analysis, and how many
/// `tags_truncated` warnings its report carries.
pub fn tag_totals(details: &Value) -> (usize, usize) {
    let scope_bytes = |tags: Option<&Value>| {
        tags.and_then(Value::as_object).map_or(0, |map| {
            map.iter()
                .map(|(k, v)| k.len() + v.as_str().map_or(0, str::len))
                .sum::<usize>()
        })
    };
    let mut bytes = scope_bytes(details.get("tags"));
    for stream in details
        .get("streams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        bytes += scope_bytes(stream.pointer("/metadata/tags"));
    }
    let warnings = details
        .pointer("/report/warnings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|w| w.get("code").and_then(Value::as_str) == Some("tags_truncated"))
        .count();
    (bytes, warnings)
}

/// Matroska tag collection on a `Tags` element shaped by the input. Beyond
/// the common invariants, the tags kept stay within [`TAG_BYTES_LIMIT`] and
/// the report warns about truncation at most once.
pub fn mkv_tags(data: &[u8]) {
    let input = inputs::mkv_tags(data);
    if let Some(details) = analyze_counted(Cursor::new(&input.bytes[..]), &input.extension) {
        let (bytes, warnings) = tag_totals(&details);
        assert!(bytes <= TAG_BYTES_LIMIT, "kept {bytes} bytes of tags");
        assert!(warnings <= 1, "{warnings} tags_truncated warnings");
    }
    diagnose_counted(&input.bytes, &input.extension);
}

/// A stored record read back: any JSON that loads as [`AnalysisDetails`]
/// serializes and loads again to the same value.
pub fn model_serde(data: &[u8]) {
    let Ok(details) = serde_json::from_slice::<AnalysisDetails>(data) else {
        return;
    };
    let json = serde_json::to_vec(&details).expect("loaded details serialize");
    let again: AnalysisDetails =
        serde_json::from_slice(&json).expect("serialized details load again");
    assert_eq!(details, again, "details changed in a JSON round trip");
}

/// The MP4 packet readers on raw bytes: the pull reader over a seekable
/// source and the push reader fed in pieces whose size the input picks.
/// Neither panics; a push reader that finishes hands on every packet the
/// pull reader reads, with the same bytes, for a movie both read.
pub fn packets_mp4(data: &[u8]) {
    let unit = 1 + data.len() % 97 * 61;
    let pulled = shim::pull_packets(data);
    let pushed = shim::push_packets(data, unit);
    if let (Ok(Some(pulled)), Ok(Some(pushed))) = (&pulled, &pushed) {
        assert_eq!(pulled, pushed, "push and pull readers disagree");
    }
}
