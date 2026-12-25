//! Small authored images for filesystem and playback-sequence regression tests.
use std::io::Cursor;

use super::*;

#[path = "../../tests/support/disc_image.rs"]
pub(super) mod authored_image;
use authored_image::{both32, iso, mpls};

/// Codec, language, default flag and commentary role of each audio stream in
/// the selected program.
type AudioFacts<'a> = (Option<&'a str>, Option<&'a str>, Option<bool>, Option<bool>);

fn audio_facts(details: &AnalysisDetails) -> Vec<AudioFacts<'_>> {
    details
        .program_streams(crate::StreamKind::Audio)
        .map(|stream| {
            (
                stream.codec.as_ref().map(crate::Codec::as_str),
                stream.language.as_deref(),
                stream.metadata.disposition.default,
                stream.metadata.disposition.commentary,
            )
        })
        .collect()
}

/// The clip's audio, labelled by the clip information's language.
const AUDIO_FACTS_FRA: &[AudioFacts<'static>] = &[(Some("mp2"), Some("fra"), None, None)];
/// IFO languages and the commentary role merged onto the probed DVD audio.
const AUDIO_FACTS_DVD: &[AudioFacts<'static>] = &[
    (Some("ac3"), Some("en"), None, Some(false)),
    (Some("dts"), Some("fr"), None, Some(true)),
];

#[test]
fn udf_bluray_titles_reuse_native_stream_probing_across_metadata_extents() {
    let clip = video_clip();
    let files = [
        (
            "BDMV/PLAYLIST/00001.MPLS",
            mpls(&[("00001", 0, 45_000), ("00001", 0, 45_000)]),
        ),
        ("BDMV/PLAYLIST/00002.MPLS", mpls(&[("00001", 0, 45_000)])),
        (
            "BDMV/CLIPINF/00001.CLPI",
            clip_information((clip.len() / 192) as u32),
        ),
        ("BDMV/STREAM/00001.M2TS", clip),
    ];
    for metadata in [false, true] {
        let bytes = authored_image::udf_image::udf(&files, metadata);
        let mut source = Cursor::new(bytes);
        let inventory = image::open(&mut source).unwrap();
        assert_eq!(inventory.filesystem, "UDF");
        assert!(inventory.bytes_read < 64 * 2048);
        let analysis = inspect(&mut source, Default::default(), ProbeDepth::Full).unwrap();
        assert_eq!(
            analysis.report.status,
            ProbeStatus::Complete,
            "{:?}",
            analysis.report
        );
        assert_eq!(crate::test_facts::video_codec(&analysis), Some("h264"));
        assert_eq!(analysis.duration_seconds.map(f64::round), Some(2.0));
        let disc = analysis.disc.as_ref().unwrap();
        assert_eq!(disc.titles.len(), 2);
        assert_eq!(disc.selected_title_id.as_deref(), Some("00001"));
        assert!(disc.automatic_selection);
        assert!(disc.titles.iter().all(|title| !title.streams.is_empty()));
        let selected = inspect(
            &mut source,
            DiscSelection {
                title_id: Some("00002".into()),
                ..Default::default()
            },
            ProbeDepth::Full,
        )
        .unwrap();
        assert_eq!(selected.duration_seconds.map(f64::round), Some(1.0));
        assert!(!selected.disc.unwrap().automatic_selection);
    }
}

#[test]
fn mastered_iso_inventory_reads_files_without_extracting_payloads() {
    let playlist = mpls(&[("00001", 45_000, 135_000), ("00002", 90_000, 135_000)]);
    let bytes = iso(&[
        ("BDMV/PLAYLIST/00001.MPLS", playlist.clone()),
        ("BDMV/STREAM/00001.M2TS", vec![0x47; 4096]),
        ("BDMV/STREAM/00002.M2TS", vec![0x47; 4096]),
    ]);
    let mut source = Cursor::new(bytes);
    let image = image::open(&mut source).unwrap();
    assert_eq!(image.files.len(), 3);
    assert!(image.bytes_read <= 6 * 2048);
    let read = read_navigation(
        &mut source,
        &image.files["BDMV/PLAYLIST/00001.MPLS"],
        &mut 8192,
    )
    .unwrap();
    assert_eq!(read, playlist);
    let title = navigation::playlist(&read, "00001".into()).unwrap();
    assert_eq!(title.duration_seconds, Some(3.0));
    assert_eq!(title.segments.len(), 2);
}

#[test]
fn invalid_iso_extent_is_rejected_before_payload_read() {
    let mut bytes = iso(&[("VIDEO_TS/VIDEO_TS.IFO", vec![0; 2048])]);
    both32(&mut bytes[16 * 2048 + 156..], 2, u32::MAX);
    assert!(matches!(
        image::open(&mut Cursor::new(bytes)),
        Err(ImageError::Io(_) | ImageError::Malformed(_))
    ));
}

#[test]
fn duplicate_and_branching_playlists_preserve_distinct_authored_cuts() {
    let a = navigation::playlist(
        &mpls(&[("00001", 0, 90_000), ("00002", 0, 45_000)]),
        "00003".into(),
    )
    .unwrap();
    let mut duplicate = a.clone();
    duplicate.id = "00004".into();
    let b = navigation::playlist(
        &mpls(&[("00002", 0, 45_000), ("00001", 0, 90_000)]),
        "00002".into(),
    )
    .unwrap();
    let mut disc = DiscMetadata {
        titles: vec![a, duplicate, b],
        ..Default::default()
    };
    deduplicate_titles(&mut disc.titles);
    select_title(&mut disc);
    assert_eq!(disc.titles.len(), 2);
    assert_eq!(disc.selected_title_id.as_deref(), Some("00002"));
}

fn video_clip() -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/media/matrix_ts_002.m2ts"))
        .expect("mandatory generated TS fixture")
}

fn clip_information(source_packets: u32) -> Vec<u8> {
    authored_image::clpi(source_packets, 135_000, &[(0, 0)])
}

#[test]
fn clpi_stream_inventory_validates_authored_ranges_and_packet_bounds() {
    let clip = video_clip();
    let info = clip_information((clip.len() / 192) as u32);
    let make = |output, info: Vec<u8>| {
        iso(&[
            ("BDMV/INDEX.BDMV", b"INDX0300".to_vec()),
            ("BDMV/PLAYLIST/00001.MPLS", mpls(&[("00001", 0, output)])),
            ("BDMV/CLIPINF/00001.CLPI", info),
            ("BDMV/STREAM/00001.M2TS", clip.clone()),
        ])
    };
    let analysis = inspect(
        &mut Cursor::new(make(90_000, info.clone())),
        Default::default(),
        ProbeDepth::Full,
    )
    .unwrap();
    assert_eq!(
        analysis.report.status,
        ProbeStatus::Complete,
        "{:?}",
        analysis.report
    );
    assert_eq!(analysis.disc.as_ref().unwrap().disc_type, "uhd_bluray");
    assert_eq!(audio_facts(&analysis), AUDIO_FACTS_FRA);
    assert_eq!(
        analysis.disc.as_ref().unwrap().titles[0].segments[0].sequence_id,
        Some(0)
    );
    let bad_trim = inspect(
        &mut Cursor::new(make(180_000, info)),
        Default::default(),
        ProbeDepth::Full,
    )
    .unwrap();
    assert_eq!(
        bad_trim.disc.as_ref().unwrap().titles[0].report.status,
        ProbeStatus::Malformed
    );
    let truncated = inspect(
        &mut Cursor::new(make(
            90_000,
            clip_information((clip.len() / 192 + 1) as u32),
        )),
        Default::default(),
        ProbeDepth::Full,
    )
    .unwrap();
    assert_eq!(
        truncated.disc.as_ref().unwrap().titles[0].report.status,
        ProbeStatus::Malformed
    );
}

#[test]
fn clpi_rejects_truncation_overlaps_and_unknown_clock_sequences() {
    let info = clip_information(1000);
    for length in 0..info.len() {
        assert!(
            clip_info::parse(&info[..length]).is_err(),
            "accepted truncated CLPI of {length} bytes"
        );
    }
    let parsed = clip_info::parse(&info).unwrap();
    let segment = crate::DiscSegment {
        in_seconds: 0.0,
        out_seconds: 2.0,
        sequence_id: Some(1),
        ..Default::default()
    };
    assert!(parsed.streams_for(&segment).is_err());
    let mut overlapping = info.clone();
    overlapping[8..12].copy_from_slice(&40_u32.to_be_bytes());
    assert!(clip_info::parse(&overlapping).is_err());
    let mut overlapping = info;
    overlapping[12..16].copy_from_slice(&40_u32.to_be_bytes());
    assert!(clip_info::parse(&overlapping).is_err());
}

#[test]
fn clpi_access_points_bound_trims_and_reject_invalid_tables() {
    let info = authored_image::clpi(300, 196_608, &[(0, 0), (100, 65_536), (200, 131_072)]);
    let parsed = clip_info::parse(&info).unwrap();
    let segment = crate::DiscSegment {
        in_seconds: 90_000.0 / 45_000.0,
        out_seconds: 120_000.0 / 45_000.0,
        sequence_id: Some(0),
        ..Default::default()
    };
    assert_eq!(parsed.packet_range(&segment).unwrap(), 100..200);
    let mut edge = segment.clone();
    edge.in_seconds = 65_536.0 / 45_000.0;
    edge.out_seconds = 131_072.0 / 45_000.0;
    assert_eq!(parsed.packet_range(&edge).unwrap(), 100..200);
    let cpi = u32::from_be_bytes(info[16..20].try_into().unwrap()) as usize;
    let map = cpi + 4 + 16;
    for (offset, value) in [
        (cpi + 4 + 12, u32::MAX),
        (map, 4),
        (map + 4, 1 << 14),
        (map + 12, 0),
        (map + 4 + 24, 511),
    ] {
        let mut malformed = info.clone();
        be32(&mut malformed, offset, value);
        assert!(
            matches!(clip_info::parse(&malformed), Err(ImageError::Malformed(_))),
            "offset {offset}"
        );
    }
    let mut oversized = info.clone();
    let packed = (1_u64 << 34) | (1_u64 << 18) | 131_072;
    oversized[cpi + 10..cpi + 16].copy_from_slice(&packed.to_be_bytes()[2..]);
    assert!(matches!(
        clip_info::parse(&oversized),
        Err(ImageError::Budget)
    ));
    let mut no_map = info;
    no_map[16..20].fill(0);
    let no_map = clip_info::parse(&no_map).unwrap();
    assert!(matches!(
        no_map.packet_range(&segment),
        Err(ImageError::Unsupported(_))
    ));
    edge.in_seconds = 0.0;
    edge.out_seconds = 196_608.0 / 45_000.0;
    assert_eq!(no_map.packet_range(&edge).unwrap(), 0..300);
}

#[test]
fn clpi_clock_selection_prevents_pts_reset_from_reusing_the_first_sequence() {
    let mut info = authored_image::clpi(200, 65_536, &[(0, 0), (100, 0)]);
    let sequence = u32::from_be_bytes(info[8..12].try_into().unwrap()) as usize;
    let program = u32::from_be_bytes(info[12..16].try_into().unwrap()) as usize;
    let cpi = u32::from_be_bytes(info[16..20].try_into().unwrap()) as usize;
    let mut second = 0x1011_u16.to_be_bytes().to_vec();
    second.extend(100_u32.to_be_bytes());
    second.extend(0_u32.to_be_bytes());
    second.extend(65_536_u32.to_be_bytes());
    info.splice(program..program, second);
    be32(&mut info, sequence, 36);
    info[sequence + 10] = 2;
    be32(&mut info, 12, (program + 14) as u32);
    be32(&mut info, 16, (cpi + 14) as u32);
    let parsed = clip_info::parse(&info).unwrap();
    let mut segment = crate::DiscSegment {
        in_seconds: 0.25,
        out_seconds: 1.0,
        sequence_id: Some(1),
        ..Default::default()
    };
    assert_eq!(parsed.packet_range(&segment).unwrap(), 100..200);
    segment.sequence_id = Some(0);
    assert_eq!(parsed.packet_range(&segment).unwrap(), 0..100);
}

#[test]
fn missing_clip_information_retains_inventory_without_claiming_a_valid_title() {
    let bytes = iso(&[
        ("BDMV/PLAYLIST/00001.MPLS", mpls(&[("00001", 0, 45_000)])),
        ("BDMV/STREAM/00001.M2TS", video_clip()),
    ]);
    let analysis = inspect(
        &mut Cursor::new(bytes),
        Default::default(),
        ProbeDepth::Full,
    )
    .unwrap();
    assert_eq!(analysis.report.status, ProbeStatus::Incomplete);
    assert!(
        analysis
            .report
            .warnings
            .iter()
            .any(|warning| warning.code == "missing_clip_information")
    );
    let disc = analysis.disc.unwrap();
    assert!(disc.selected_title_id.is_none());
    assert!(!disc.titles[0].streams.is_empty());
    assert_eq!(disc.titles[0].duration_seconds, Some(1.0));
}

#[test]
fn intact_bluray_uses_authored_trims_and_persists_manual_choice() {
    let clip = video_clip();
    let bytes = iso(&[
        (
            "BDMV/PLAYLIST/00001.MPLS",
            mpls(&[("00001", 45_000, 135_000)]),
        ),
        ("BDMV/PLAYLIST/00002.MPLS", mpls(&[("00002", 0, 45_000)])),
        (
            "BDMV/PLAYLIST/00003.MPLS",
            mpls(&[("00001", 45_000, 135_000)]),
        ),
        (
            "BDMV/CLIPINF/00002.CLPI",
            clip_information((clip.len() / 192) as u32),
        ),
        ("BDMV/STREAM/00002.M2TS", clip.clone()),
        (
            "BDMV/CLIPINF/00001.CLPI",
            clip_information((clip.len() / 192) as u32),
        ),
        ("BDMV/STREAM/00001.M2TS", clip),
    ]);
    let mut source = BoundedSource::new(Cursor::new(bytes.clone()), 8 * 1024 * 1024);
    let automatic = inspect(&mut source, DiscSelection::default(), ProbeDepth::Full).unwrap();
    assert_eq!(
        automatic.report.status,
        ProbeStatus::Complete,
        "{:?}",
        automatic.report
    );
    assert_eq!(automatic.duration_seconds.map(f64::round), Some(2.0));
    let disc = automatic.disc.unwrap();
    assert_eq!(disc.selected_title_id.as_deref(), Some("00001"));
    assert_eq!(disc.titles.len(), 2);
    assert_eq!(disc.titles[0].aliases, ["00003"]);
    assert!(disc.automatic_selection);
    assert_eq!(disc.titles[1].report.status, ProbeStatus::Incomplete);
    assert!(
        disc.titles[1]
            .report
            .warnings
            .iter()
            .any(|warning| warning.code == "disc_title_not_sampled")
    );
    assert!(source.bytes_read < 8 * 1024 * 1024);
    let mut mapped_source = BoundedSource::new(Cursor::new(bytes.clone()), 8 * 1024 * 1024);
    let mapped = inspect(
        &mut mapped_source,
        DiscSelection {
            episode_mappings: vec![crate::DiscEpisodeMapping {
                disc_title_id: "00002".into(),
                episode_ids: vec!["episode-2".into()],
            }],
            ..Default::default()
        },
        ProbeDepth::Full,
    )
    .unwrap();
    assert_eq!(
        mapped.disc.unwrap().titles[1].report.status,
        ProbeStatus::Complete
    );
    assert!(
        mapped_source.bytes_read > source.bytes_read,
        "unmapped titles must avoid payload I/O"
    );
    let selected = inspect(
        &mut Cursor::new(bytes.clone()),
        DiscSelection {
            title_id: Some("00002".into()),
            ..Default::default()
        },
        ProbeDepth::Full,
    )
    .unwrap();
    assert_eq!(selected.duration_seconds.map(f64::round), Some(1.0));
    assert!(!selected.disc.unwrap().automatic_selection);
    let missing = inspect(
        &mut Cursor::new(bytes),
        DiscSelection {
            title_id: Some("99999".into()),
            ..Default::default()
        },
        ProbeDepth::Full,
    )
    .unwrap();
    assert!(crate::test_facts::video_codec(&missing).is_none());
    assert!(missing.disc.unwrap().selected_title_id.is_none());
    assert_eq!(missing.report.status, ProbeStatus::Incomplete);
}

#[test]
fn encrypted_longest_title_falls_back_only_for_automatic_selection() {
    let clip = video_clip();
    let mut scrambled = clip.clone();
    for packet in scrambled.as_chunks_mut::<192>().0 {
        if packet[4] == 0x47 {
            packet[7] |= 0x80;
        }
    }
    let bytes = iso(&[
        ("BDMV/PLAYLIST/00001.MPLS", mpls(&[("00001", 0, 180_000)])),
        ("BDMV/PLAYLIST/00002.MPLS", mpls(&[("00002", 0, 90_000)])),
        (
            "BDMV/CLIPINF/00001.CLPI",
            authored_image::clpi((clip.len() / 192) as u32, 180_000, &[(0, 0)]),
        ),
        (
            "BDMV/CLIPINF/00002.CLPI",
            clip_information((clip.len() / 192) as u32),
        ),
        ("BDMV/STREAM/00001.M2TS", scrambled),
        ("BDMV/STREAM/00002.M2TS", clip),
    ]);
    let automatic = inspect(
        &mut Cursor::new(bytes.clone()),
        DiscSelection::default(),
        ProbeDepth::Full,
    )
    .unwrap();
    assert_eq!(
        automatic
            .disc
            .as_ref()
            .unwrap()
            .selected_title_id
            .as_deref(),
        Some("00002")
    );
    assert_eq!(
        automatic.disc.as_ref().unwrap().titles[0].report.status,
        ProbeStatus::Encrypted
    );
    let selected = inspect(
        &mut Cursor::new(bytes),
        DiscSelection {
            title_id: Some("00001".into()),
            ..Default::default()
        },
        ProbeDepth::Full,
    )
    .unwrap();
    assert!(crate::test_facts::video_codec(&selected).is_none());
    assert_eq!(selected.report.status, ProbeStatus::Encrypted);
    assert_eq!(
        selected.disc.unwrap().selected_title_id.as_deref(),
        Some("00001")
    );
}

#[test]
fn bluray_cuts_in_one_clip_probe_only_their_own_packet_ranges() {
    let clear = video_clip();
    let packets = (clear.len() / 192) as u32;
    let mut joined = clear.clone();
    for packet in joined.as_chunks_mut::<192>().0 {
        if packet[4] == 0x47 {
            packet[7] |= 0x80;
        }
    }
    joined.extend(clear);
    let files = [
        ("BDMV/PLAYLIST/00001.MPLS", mpls(&[("00001", 0, 65_536)])),
        (
            "BDMV/PLAYLIST/00002.MPLS",
            mpls(&[("00001", 65_536, 131_072)]),
        ),
        (
            "BDMV/CLIPINF/00001.CLPI",
            authored_image::clpi(packets * 2, 131_072, &[(0, 0), (packets, 65_536)]),
        ),
        ("BDMV/STREAM/00001.M2TS", joined),
    ];
    for image in [iso(&files), authored_image::udf_image::udf(&files, true)] {
        let mut source = BoundedSource::new(Cursor::new(image), 8 * 1024 * 1024);
        let analysis = inspect(&mut source, Default::default(), ProbeDepth::Full).unwrap();
        assert_eq!(crate::test_facts::video_codec(&analysis), Some("h264"));
        assert_eq!(analysis.duration_seconds, Some(65_536.0 / 45_000.0));
        assert_eq!(
            analysis.report.status,
            ProbeStatus::Complete,
            "{:?}",
            analysis.report
        );
        let disc = analysis.disc.unwrap();
        assert_eq!(disc.selected_title_id.as_deref(), Some("00002"));
        assert_eq!(disc.titles[0].report.status, ProbeStatus::Encrypted);
        assert_eq!(disc.titles[1].report.status, ProbeStatus::Complete);
        assert!(source.bytes_read < 8 * 1024 * 1024);
    }
}

fn be16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_be_bytes());
}
fn be32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
}
fn dvd_navigation() -> (Vec<u8>, Vec<u8>) {
    let mut vmg = vec![0; 4096];
    vmg[..12].copy_from_slice(b"DVDVIDEO-VMG");
    be32(&mut vmg, 0xc4, 1);
    be16(&mut vmg, 2048, 1);
    be32(&mut vmg, 2052, 19);
    vmg[2057] = 1;
    be16(&mut vmg, 2058, 2);
    vmg[2062] = 1;
    vmg[2063] = 1;
    let mut vts = vec![0; 6144];
    vts[..12].copy_from_slice(b"DVDVIDEO-VTS");
    be32(&mut vts, 0xc8, 1);
    be32(&mut vts, 0xcc, 2);
    vts[0x200] = 0x40;
    vts[0x203] = 2;
    vts[0x204..0x20c].copy_from_slice(&[4, 1, b'e', b'n', 0, 1, 0, 0]);
    vts[0x20c..0x214].copy_from_slice(&[0xc4, 5, b'f', b'r', 0, 3, 0, 0]);
    vts[0x255] = 1;
    vts[0x256..0x25c].copy_from_slice(&[1, 0, b'e', b'n', 0, 5]);
    be16(&mut vts, 2048, 1);
    be32(&mut vts, 2052, 19);
    be32(&mut vts, 2056, 12);
    be16(&mut vts, 2060, 1);
    be16(&mut vts, 2062, 2);
    be16(&mut vts, 2064, 1);
    be16(&mut vts, 2066, 3);
    be16(&mut vts, 4096, 1);
    be32(&mut vts, 4100, 327);
    be32(&mut vts, 4108, 16);
    let pgc = &mut vts[4112..];
    pgc[2] = 3;
    pgc[3] = 3;
    be16(pgc, 12, 0x8000);
    be16(pgc, 14, 0x8100);
    be32(pgc, 28, 0x8000_0000);
    be16(pgc, 230, 236);
    be16(pgc, 232, 240);
    pgc[236..239].copy_from_slice(&[1, 2, 3]);
    for index in 0..3 {
        let cell = &mut pgc[240 + index * 24..264 + index * 24];
        cell[6] = (index + 1) as u8;
        cell[7] = 0x40;
        be32(cell, 8, index as u32);
        be32(cell, 16, index as u32);
        be32(cell, 20, index as u32);
    }
    (vmg, vts)
}
fn dvd_cell_payload() -> Vec<u8> {
    let mut bytes = vec![0, 0, 1, 0xba, 0x44, 0, 4, 0, 4, 1, 1, 1, 1, 0];
    for timestamp in [0_u64, 90_000] {
        let pts = [
            0x21 | (((timestamp >> 30) as u8 & 7) << 1),
            (timestamp >> 22) as u8,
            (((timestamp >> 15) as u8 & 127) << 1) | 1,
            (timestamp >> 7) as u8,
            ((timestamp as u8 & 127) << 1) | 1,
        ];
        let mut payload = vec![0x80, 0x80, 5];
        payload.extend(pts);
        // 720x480 MPEG-2 sequence with the required marker and sequence extension.
        payload.extend([
            0, 0, 1, 0xb3, 0x2d, 0x01, 0xe0, 0x34, 0xff, 0xff, 0xe0, 0x18, 0, 0, 1, 0xb5, 0x14,
            0x8a, 0, 1, 0, 0,
        ]);
        bytes.extend([0, 0, 1, 0xe0]);
        bytes.extend((payload.len() as u16).to_be_bytes());
        bytes.extend(payload);
    }
    bytes.resize(2048, 0xff);
    bytes
}

/// A cell whose pack carries a system header and a navigation packet whose
/// data looks like scrambled media packets, before its video.
fn dvd_cell_with_navigation_packet() -> Vec<u8> {
    let cell = dvd_cell_payload();
    let mut bytes = cell[..14].to_vec();
    // System header: its rate bound and stream entries.
    bytes.extend([0, 0, 1, 0xbb, 0, 6, 0x80, 0, 1, 4, 0xe1, 0xff]);
    let data = [
        0, 0, 1, 0xe0, 0, 8, 0xb0, 0, 0, 1, 2, 3, 4, 5, // a scrambled-looking video packet
        0, 0, 1, 0xbd, 0, 4, 0xb4, 0x80, 0, 0, // and private stream 1
    ];
    bytes.extend([0, 0, 1, 0xbf]);
    bytes.extend((data.len() as u16).to_be_bytes());
    bytes.extend(data);
    bytes.extend(&cell[14..]);
    bytes.truncate(2048);
    bytes
}

#[test]
fn dvd_navigation_packet_data_is_not_read_as_media_packets() {
    let (vmg, vts) = dvd_navigation();
    let cell = dvd_cell_with_navigation_packet();
    let bytes = iso(&[
        ("VIDEO_TS/VIDEO_TS.IFO", vmg.clone()),
        ("VIDEO_TS/VTS_01_0.IFO", vts.clone()),
        ("VIDEO_TS/VTS_01_1.VOB", cell.repeat(3)),
    ]);
    let analysis = inspect(
        &mut Cursor::new(bytes),
        Default::default(),
        ProbeDepth::Full,
    )
    .unwrap();
    assert_eq!(
        analysis.report.status,
        ProbeStatus::Complete,
        "{:?}",
        analysis.report
    );
    assert_eq!(
        crate::test_facts::video_codec(&analysis),
        Some("mpeg2video")
    );
    assert_eq!(
        crate::test_facts::video_size(&analysis),
        (Some(720), Some(480))
    );

    // A media packet that is scrambled still marks the title encrypted.
    let mut scrambled = cell.clone();
    let video = scrambled
        .windows(4)
        .rposition(|bytes| bytes == [0, 0, 1, 0xe0])
        .unwrap();
    scrambled[video + 6] |= 0x10;
    let bytes = iso(&[
        ("VIDEO_TS/VIDEO_TS.IFO", vmg),
        ("VIDEO_TS/VTS_01_0.IFO", vts),
        ("VIDEO_TS/VTS_01_1.VOB", scrambled.repeat(3)),
    ]);
    let analysis = inspect(
        &mut Cursor::new(bytes),
        Default::default(),
        ProbeDepth::Full,
    )
    .unwrap();
    assert_eq!(
        analysis.disc.unwrap().titles[0].report.status,
        ProbeStatus::Encrypted
    );
}

#[test]
fn a_dvd_title_is_sampled_from_its_first_cell() {
    let (vmg, vts) = dvd_navigation();
    // The title plays sectors 1 and 2; only the first holds media packets.
    let vob = [dvd_cell_payload(), dvd_cell_payload(), vec![0xff; 2048]].concat();
    let bytes = iso(&[
        ("VIDEO_TS/VIDEO_TS.IFO", vmg),
        ("VIDEO_TS/VTS_01_0.IFO", vts),
        ("VIDEO_TS/VTS_01_1.VOB", vob),
    ]);
    let analysis = inspect(
        &mut Cursor::new(bytes),
        Default::default(),
        ProbeDepth::Full,
    )
    .unwrap();
    assert_eq!(
        analysis.report.status,
        ProbeStatus::Complete,
        "{:?}",
        analysis.report
    );
    assert_eq!(analysis.duration_seconds.map(f64::round), Some(5.0));
    assert_eq!(analysis.disc.unwrap().titles[0].segments.len(), 2);
}

#[test]
fn an_ntsc_dvd_title_is_timed_at_30000_over_1001_frames_a_second() {
    // The cells' BCD times count NTSC frames at a nominal 30 a second:
    // two and three seconds of that clock are 2.002 s and 3.003 s.
    let (vmg, mut vts) = dvd_navigation();
    for index in 0..3 {
        vts[4112 + 240 + index * 24 + 7] = 0xc0;
    }
    let bytes = iso(&[
        ("VIDEO_TS/VIDEO_TS.IFO", vmg),
        ("VIDEO_TS/VTS_01_0.IFO", vts),
        ("VIDEO_TS/VTS_01_1.VOB", dvd_cell_payload().repeat(3)),
    ]);
    let analysis = inspect(
        &mut Cursor::new(bytes),
        Default::default(),
        ProbeDepth::Full,
    )
    .unwrap();
    let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
    assert!(close(analysis.duration_seconds.unwrap(), 5.005));
    let title = &analysis.disc.unwrap().titles[0];
    assert!(close(title.duration_seconds.unwrap(), 5.005));
    let starts: Vec<f64> = title
        .chapters
        .iter()
        .map(|chapter| chapter.start_seconds)
        .collect();
    assert_eq!(starts.len(), 2);
    assert!(
        close(starts[0], 0.0) && close(starts[1], 2.002),
        "{starts:?}"
    );
    assert!(close(title.chapters[1].end_seconds.unwrap(), 5.005));
}

#[test]
fn intact_dvd_uses_title_program_range_chapters_and_ifo_roles() {
    let (vmg, mut vts) = dvd_navigation();
    for (index, colour) in [0x0010_8080_u32, 0x00eb_8080].into_iter().enumerate() {
        be32(&mut vts, 4112 + 0xa4 + index * 4, colour);
    }
    let bytes = iso(&[
        ("VIDEO_TS/VIDEO_TS.IFO", vmg),
        ("VIDEO_TS/VTS_01_0.IFO", vts),
        ("VIDEO_TS/VTS_01_1.VOB", dvd_cell_payload().repeat(3)),
    ]);
    let analysis = inspect(
        &mut Cursor::new(bytes),
        Default::default(),
        ProbeDepth::Full,
    )
    .unwrap();
    assert_eq!(analysis.report.status, ProbeStatus::Complete);
    assert_eq!(analysis.duration_seconds.map(f64::round), Some(5.0));
    assert_eq!(audio_facts(&analysis), AUDIO_FACTS_DVD);
    assert_eq!(
        analysis
            .program_streams(crate::StreamKind::Subtitle)
            .next()
            .and_then(|stream| stream.language.as_deref()),
        Some("en")
    );
    let disc = analysis.disc.unwrap();
    let title = &disc.titles[0];
    assert_eq!(disc.disc_type, "dvd");
    assert_eq!(title.segments.len(), 2);
    let cells: Vec<_> = title
        .segments
        .iter()
        .map(|segment| segment.dvd_cell.unwrap())
        .collect();
    assert_eq!(
        cells
            .iter()
            .map(|cell| (cell.first_sector, cell.last_sector, cell.last_unit_sector))
            .collect::<Vec<_>>(),
        [(1, 1, 1), (2, 2, 2)]
    );
    assert_eq!(title.subpicture_palette.len(), 16);
    assert_eq!(title.subpicture_palette[..3], [0x0010_8080, 0x00eb_8080, 0]);
    assert_eq!(
        title
            .chapters
            .iter()
            .map(|chapter| chapter.start_seconds)
            .collect::<Vec<_>>(),
        [0.0, 2.0]
    );
    assert_eq!(title.chapters[1].end_seconds, Some(5.0));
    assert!(
        title
            .streams
            .iter()
            .any(|stream| stream.metadata.disposition.commentary == Some(true))
    );
    assert!(
        title
            .streams
            .iter()
            .any(|stream| stream.metadata.disposition.hearing_impaired == Some(true))
    );
}

#[test]
fn dvd_post_title_exits_preserve_the_authored_timeline() {
    for command in [
        [0; 8],
        [0x30, 1, 0, 0, 0, 0, 0, 0],
        [0x30, 6, 0, 0, 0, 0x42, 0, 0],
        [0x30, 6, 0, 1, 1, 0x83, 0, 0],
    ] {
        let (vmg, mut vts) = dvd_navigation();
        dvd_commands(&mut vts, 0, 1, 0, command);
        let bytes = iso(&[
            ("VIDEO_TS/VIDEO_TS.IFO", vmg),
            ("VIDEO_TS/VTS_01_0.IFO", vts),
            ("VIDEO_TS/VTS_01_1.VOB", dvd_cell_payload().repeat(3)),
        ]);
        let analysis = inspect(
            &mut Cursor::new(bytes),
            Default::default(),
            ProbeDepth::Full,
        )
        .unwrap();
        assert_eq!(analysis.report.status, ProbeStatus::Complete, "{command:?}");
        assert_eq!(analysis.duration_seconds, Some(5.0));
    }
}

fn dvd_commands(vts: &mut [u8], pre: u16, post: u16, cell: u16, command: [u8; 8]) {
    be32(vts, 4100, 343);
    be16(vts, 4112 + 228, 312);
    let at = 4112 + 312;
    be16(vts, at, pre);
    be16(vts, at + 2, post);
    be16(vts, at + 4, cell);
    vts[at + 8..at + 16].copy_from_slice(&command);
}

/// The chain's command table with these pre, post and cell commands.
/// A navigation pack for `sector` whose unit presents from `start` to
/// `end` (90 kHz), padded to a sector.
fn dvd_nav_pack(sector: u32, start: u32, end: u32) -> Vec<u8> {
    let mut pack = dvd_cell_payload()[..14].to_vec();
    pack.extend([0, 0, 1, 0xbb, 0, 6, 0x80, 0, 1, 4, 0xe1, 0xff]);
    let mut pci = vec![0; 0x3d4];
    pci[1..5].copy_from_slice(&sector.to_be_bytes());
    pci[13..17].copy_from_slice(&start.to_be_bytes());
    pci[17..21].copy_from_slice(&end.to_be_bytes());
    pack.extend([0, 0, 1, 0xbf]);
    pack.extend((pci.len() as u16).to_be_bytes());
    pack.extend(pci);
    pack.resize(2048, 0xff);
    pack
}

#[test]
fn a_dvd_cell_reports_its_place_its_joins_and_its_navigation_pack_times() {
    let (vmg, mut vts) = dvd_navigation();
    be32(&mut vts, 4100, 343);
    let pgc = &mut vts[4112..];
    be16(pgc, 234, 312);
    for index in 0..3 {
        be16(pgc, 312 + index * 4, 7);
        pgc[315 + index * 4] = index as u8 + 1;
    }
    // The title's second cell plays on seamlessly; its third restarts the
    // clock.
    pgc[240 + 48] |= 0x08;
    pgc[240 + 48] |= 0x02;
    // The last pack names a sector it is not in.
    let vob = [
        dvd_nav_pack(0, 0, 3003),
        dvd_nav_pack(1, 3003, 6006),
        dvd_nav_pack(9, 6006, 9009),
    ]
    .concat();
    let bytes = iso(&[
        ("VIDEO_TS/VIDEO_TS.IFO", vmg),
        ("VIDEO_TS/VTS_01_0.IFO", vts),
        ("VIDEO_TS/VTS_01_1.VOB", vob),
    ]);
    let analysis = inspect(
        &mut Cursor::new(bytes.clone()),
        Default::default(),
        ProbeDepth::Full,
    )
    .unwrap();
    let disc = analysis.disc.unwrap();
    let cells: Vec<_> = disc.titles[0]
        .segments
        .iter()
        .map(|segment| segment.dvd_cell.unwrap())
        .collect();
    // A title the probe does not sample has its cells timed all the same.
    let unsampled = inspect(
        &mut Cursor::new(bytes),
        DiscSelection {
            title_id: Some("99".into()),
            ..Default::default()
        },
        ProbeDepth::Full,
    )
    .unwrap()
    .disc
    .unwrap();
    assert!(
        unsampled.titles[0]
            .report
            .warnings
            .iter()
            .any(|found| found.code == warning::DISC_TITLE_NOT_SAMPLED)
    );
    let unsampled_cells: Vec<_> = unsampled.titles[0]
        .segments
        .iter()
        .map(|segment| segment.dvd_cell.unwrap())
        .collect();
    assert_eq!(unsampled_cells, cells);
    assert_eq!(
        cells,
        [
            crate::DvdCell {
                first_sector: 1,
                last_sector: 1,
                last_unit_sector: 1,
                vob_id: 7,
                cell_id: 2,
                start_90k: Some(3003),
                end_90k: Some(6006),
                ..Default::default()
            },
            crate::DvdCell {
                first_sector: 2,
                last_sector: 2,
                last_unit_sector: 2,
                vob_id: 7,
                cell_id: 3,
                seamless: true,
                stc_discontinuity: true,
                ..Default::default()
            },
        ]
    );
}

fn dvd_command_table(vts: &mut [u8], pre: &[[u8; 8]], post: &[[u8; 8]], cell: &[[u8; 8]]) {
    let count = pre.len() + post.len() + cell.len();
    be32(vts, 4100, 335 + 8 * count as u32);
    be16(vts, 4112 + 228, 312);
    let at = 4112 + 312;
    be16(vts, at, pre.len() as u16);
    be16(vts, at + 2, post.len() as u16);
    be16(vts, at + 4, cell.len() as u16);
    for (index, command) in pre.iter().chain(post).chain(cell).enumerate() {
        vts[at + 8 + index * 8..at + 16 + index * 8].copy_from_slice(command);
    }
}

/// Whether the title is held for its commands.
fn dvd_title_held(pre: &[[u8; 8]], post: &[[u8; 8]], cell: &[[u8; 8]]) -> bool {
    let (vmg, mut vts) = dvd_navigation();
    dvd_command_table(&mut vts, pre, post, cell);
    let reference = navigation::dvd_titles(&vmg).unwrap().remove(0);
    let (title, _) = navigation::dvd_title(&vts, &reference).unwrap();
    let held = title
        .report
        .warnings
        .iter()
        .any(|warning| warning.code == "dvd_pgc_commands");
    assert_eq!(held, title.report.status == ProbeStatus::Unsupported);
    if !held {
        assert_eq!(title.segments.len(), 2);
    }
    held
}

const MENU: [u8; 8] = [0x30, 6, 0, 0, 0, 0x42, 0, 0];

#[test]
fn dvd_commands_that_leave_the_cells_as_authored_keep_the_title() {
    let set_register = [0x71, 0, 0, 3, 0, 0, 0, 0];
    let compare_set = [0x61, 0, 0, 3, 0, 0x92, 0, 0];
    let audio_stream = [0x51, 0, 0, 0, 0x80, 0, 0, 0];
    let subpicture_stream = [0x51, 0, 0, 0, 0, 0x40, 0, 0];
    let angle = [0x51, 0, 0, 0, 0, 0, 0x81, 0];
    let button = [0x56, 0, 0, 0, 0x04, 0, 0, 0];
    let set_and_compare = [0x80, 0x21, 0, 3, 0, 1, 0, 0];
    let break_block = [0, 2, 0, 0, 0, 0, 0, 0];
    for pre in [
        set_register,
        compare_set,
        audio_stream,
        subpicture_stream,
        angle,
        button,
        set_and_compare,
        break_block,
    ] {
        assert!(!dvd_title_held(&[pre], &[], &[]), "{pre:?}");
        assert!(!dvd_title_held(&[], &[pre], &[]), "{pre:?}");
    }
    // A conditional goto forward over a stream selection, to a register set.
    let pre = [[0, 0xa1, 0, 6, 0, 1, 0, 3], audio_stream, set_register];
    assert!(!dvd_title_held(&pre, &[], &[]));
    for post in [
        [0x30, 1, 0, 0, 0, 0, 0, 0],       // exit
        [0x30, 2, 0, 0, 0, 1, 0, 0],       // another title
        [0x30, 3, 0, 0, 0, 2, 0, 0],       // a title of this set
        [0x30, 5, 0, 1, 0, 2, 0, 0],       // a part of a title of this set
        [0x30, 0x26, 0, 0, 0, 0x42, 0, 0], // conditional menu
        [0x30, 8, 0, 0, 1, 0x83, 0, 0],    // menu call with resume
    ] {
        assert!(!dvd_title_held(&[], &[set_register, post], &[]), "{post:?}");
    }
}

#[test]
fn dvd_commands_that_can_change_which_cells_play_hold_the_title() {
    let link_next_cell = [0x20, 1, 0, 0, 0, 0, 0, 2];
    let link_chain = [0x20, 4, 0, 0, 0, 0, 0, 2];
    let link_program = [0x20, 6, 0, 0, 0, 0, 0, 2];
    let link_cell = [0x20, 7, 0, 0, 0, 0, 0, 2];
    let set_then_link = [0x71, 1, 0, 3, 0, 0, 0, 2];
    let stream_then_link = [0x51, 0, 0, 0, 0x80, 0, 0, 5];
    let compare_then_link = [0xa0, 0x21, 0, 3, 0, 1, 0, 9];
    let timer = [0x52, 0, 0, 0x10, 0, 2, 0, 0];
    let parental = [0, 3, 0, 0, 0, 0, 0, 1];
    let undecoded = [0xe0, 0, 0, 0, 0, 0, 0, 0];
    for command in [
        link_next_cell,
        link_chain,
        link_program,
        link_cell,
        set_then_link,
        stream_then_link,
        compare_then_link,
        timer,
        parental,
        undecoded,
    ] {
        for (pre, post) in [(&[command][..], &[][..]), (&[], &[command])] {
            assert!(dvd_title_held(pre, post, &[]), "{command:?}");
        }
    }
    // A jump before the cells may skip them.
    assert!(dvd_title_held(&[MENU], &[], &[]));
    // Any cell command.
    assert!(dvd_title_held(&[], &[], &[MENU]));
    // A goto that loops, that goes back, or that leaves the block.
    let set_register = [0x71, 0, 0, 3, 0, 0, 0, 0];
    for pre in [
        vec![[0, 1, 0, 0, 0, 0, 0, 1]],
        vec![set_register, [0, 1, 0, 0, 0, 0, 0, 1]],
        vec![[0, 1, 0, 0, 0, 0, 0, 3], set_register],
        vec![[0, 1, 0, 0, 0, 0, 0, 0], set_register],
    ] {
        assert!(dvd_title_held(&pre, &[], &[]), "{pre:?}");
    }
}

/// "When general register 1 >= general register 2, call video manager menu
/// chain 2, resuming at cell 1."
const GUARD: [u8; 8] = [0x30, 0x48, 0, 2, 1, 0xc0, 1, 2];

fn guard_comparison() -> crate::DvdComparison {
    crate::DvdComparison::new(
        crate::DvdRegister::General(1),
        crate::DvdCompareOperator::GreaterOrEqual,
        crate::DvdOperand::Register(crate::DvdRegister::General(2)),
    )
}

/// The one title of [`dvd_navigation`], with chain 2 of its set belonging to
/// title `owner`, and these pre-commands.
fn dvd_guarded_title(owner: u8, pre: &[[u8; 8]]) -> DiscTitle {
    let (vmg, mut vts) = dvd_navigation();
    // Two chains: the title's moves up to make room for the second entry.
    let mut chain = vts[4112..4112 + 312].to_vec();
    be16(&mut chain, 228, 312);
    chain.extend((pre.len() as u16).to_be_bytes());
    chain.extend([0; 6]);
    chain.extend(pre.concat());
    let second = 24 + chain.len();
    vts.resize(4096 + second + 236, 0);
    be16(&mut vts, 4096, 2);
    be32(&mut vts, 4100, (second + 236 - 1) as u32);
    vts[4104] = 0x81;
    be32(&mut vts, 4108, 24);
    vts[4112..4120].fill(0);
    vts[4112] = owner;
    be32(&mut vts, 4116, second as u32);
    vts[4120..4096 + second].copy_from_slice(&chain);
    vts[4096 + second..].fill(0);
    dvd_chained_title(&vmg, &vts).0
}

#[test]
fn a_dvd_title_behind_a_conditional_call_keeps_its_cells_and_names_the_guard() {
    let (vmg, mut vts) = dvd_navigation();
    let set_register = [0x71, 0, 0, 3, 0, 0, 0, 0];
    dvd_command_table(&mut vts, &[GUARD, set_register], &[MENU], &[]);
    let bytes = iso(&[
        ("VIDEO_TS/VIDEO_TS.IFO", vmg),
        ("VIDEO_TS/VTS_01_0.IFO", vts),
        ("VIDEO_TS/VTS_01_1.VOB", dvd_cell_payload().repeat(3)),
    ]);
    let analysis = inspect(
        &mut Cursor::new(bytes),
        Default::default(),
        ProbeDepth::Full,
    )
    .unwrap();
    assert_eq!(
        analysis.report.status,
        ProbeStatus::Complete,
        "{:?}",
        analysis.report
    );
    let title = &analysis.disc.as_ref().unwrap().titles[0];
    assert_eq!(dvd_chained_sectors(title), [(1, 1), (2, 2)]);
    assert_eq!(title.duration_seconds, Some(5.0));
    assert_eq!(title.chapters.len(), 2);
    assert_eq!(
        title.dvd_entry_guards,
        [crate::DvdEntryGuard::new(
            crate::DvdBranchKind::Call,
            crate::DvdBranchTarget::ManagerChain { chain: 2 },
            guard_comparison(),
            Some(1),
        )]
    );
    let stored = serde_json::to_string(title).unwrap();
    assert_eq!(&serde_json::from_str::<DiscTitle>(&stored).unwrap(), title);
}

#[test]
fn a_conditional_branch_before_the_cells_is_a_guard_only_when_it_leaves_the_title() {
    use crate::{DvdBranchKind as Kind, DvdBranchTarget as Target};
    for (command, kind, target) in [
        ([0x30, 0x41, 0, 0, 0, 0, 1, 2], Kind::Jump, Target::Exit),
        (
            [0x30, 0x42, 0, 0, 0, 2, 1, 2],
            Kind::Jump,
            Target::Title { title: 2 },
        ),
        (
            [0x30, 0x43, 0, 0, 0, 2, 1, 2],
            Kind::Jump,
            Target::TitleSetTitle { title: 2 },
        ),
        (
            [0x30, 0x45, 0, 3, 0, 2, 1, 2],
            Kind::Jump,
            Target::TitleSetChapter {
                title: 2,
                chapter: 3,
            },
        ),
        (
            [0x30, 0x46, 0, 0, 0, 0x42, 1, 2],
            Kind::Jump,
            Target::ManagerMenu { menu: 2 },
        ),
        (
            [0x30, 0x46, 0, 1, 1, 0x83, 1, 2],
            Kind::Jump,
            Target::TitleSetMenu {
                title_set: Some(1),
                menu: 3,
            },
        ),
        // A link compares the registers in its third and fifth bytes.
        (
            [0x20, 0x44, 0, 1, 0, 2, 0, 2],
            Kind::Link,
            Target::TitleSetChain { chain: 2 },
        ),
    ] {
        let title = dvd_guarded_title(0x82, &[command]);
        assert_eq!(
            title.report.status,
            ProbeStatus::Incomplete,
            "{command:?} {:?}",
            title.report
        );
        assert_eq!(dvd_chained_sectors(&title), [(1, 1), (2, 2)]);
        assert_eq!(
            title.dvd_entry_guards,
            [crate::DvdEntryGuard::new(
                kind,
                target,
                guard_comparison(),
                None
            )],
            "{command:?}"
        );
    }

    let link_chain = [0x20, 0x44, 0, 1, 0, 2, 0, 2];
    for (owner, command) in [
        // Unconditional, or a comparison that always holds.
        (0x82, [0x30, 8, 0, 2, 1, 0xc0, 0, 0]),
        (0x82, [0x30, 0x48, 0, 2, 1, 0xc0, 1, 1]),
        (0x82, [0x20, 4, 0, 0, 0, 0, 0, 2]),
        (0x82, [0x20, 0xc4, 0, 1, 0, 0, 0, 2]),
        // Back into the title: by disc number, by set number, by chapter.
        (0x82, [0x30, 0x42, 0, 0, 0, 1, 1, 2]),
        (0x82, [0x30, 0x43, 0, 0, 0, 1, 1, 2]),
        (0x82, [0x30, 0x45, 0, 2, 0, 1, 1, 2]),
        // Within the chain: next cell, chapter, program, cell.
        (0x82, [0x20, 0x41, 0, 1, 0, 2, 0, 2]),
        (0x82, [0x20, 0x45, 0, 1, 0, 2, 0, 2]),
        (0x82, [0x20, 0x46, 0, 1, 0, 2, 0, 2]),
        (0x82, [0x20, 0x47, 0, 1, 0, 2, 0, 2]),
        // To the title's own chain, one the set does not list, one of the
        // same title, and one that states no title.
        (0x82, [0x20, 0x44, 0, 1, 0, 2, 0, 1]),
        (0x82, [0x20, 0x44, 0, 1, 0, 2, 0, 3]),
        (0x81, link_chain),
        (0, link_chain),
    ] {
        let title = dvd_guarded_title(owner, &[GUARD, command]);
        assert_eq!(
            title.report.status,
            ProbeStatus::Unsupported,
            "{owner:#x} {command:?}"
        );
        assert_eq!(title.report.warnings[0].code, warning::DVD_PGC_COMMANDS);
        assert!(title.dvd_entry_guards.is_empty());
    }
}

#[test]
fn a_conditional_branch_between_a_dvd_titles_chains_holds_the_title() {
    for (chain, held) in [(0, false), (1, true)] {
        let (vmg, mut vts) = dvd_chains(&[&[1], &[2]], &[(1, 1), (2, 1)]);
        let at = dvd_chain_at(2, chain);
        be16(&mut vts, at + 228, 300);
        be16(&mut vts, at + 300, 1);
        vts[at + 308..at + 316].copy_from_slice(&GUARD);
        let (title, _) = dvd_chained_title(&vmg, &vts);
        assert_eq!(title.report.status == ProbeStatus::Unsupported, held);
        assert_eq!(title.dvd_entry_guards.len(), usize::from(!held));
    }
}

#[test]
fn a_dvd_title_that_plays_two_guarded_titles_cells_keeps_its_own_list() {
    // Three titles of one chain each; the third plays the cells of the first
    // two and has no guard.
    let (mut vmg, mut vts) = dvd_chains(&[&[1, 2], &[3], &[1, 2, 3]], &[(1, 1)]);
    be16(&mut vmg, 2048, 3);
    be32(&mut vmg, 2052, 7 + 3 * 12);
    be16(&mut vts, 2048, 3);
    be32(&mut vts, 2052, 7 + 3 * 8);
    for index in 0..3 {
        let title = index as u8 + 1;
        let entry = &mut vmg[2056 + index * 12..2068 + index * 12];
        entry.fill(0);
        entry[1] = 1;
        entry[3] = 1;
        entry[6] = 1;
        entry[7] = title;
        be32(&mut vts, 2056 + index * 4, 20 + index as u32 * 4);
        be16(&mut vts, 2068 + index * 4, u16::from(title));
        be16(&mut vts, 2070 + index * 4, 1);
        vts[4104 + index * 8] = 0x80 | title;
        let at = dvd_chain_at(3, index);
        be16(&mut vts, at + 0x9c, 0);
        if index < 2 {
            be16(&mut vts, at + 228, 312);
            be16(&mut vts, at + 312, 1);
            vts[at + 320..at + 328].copy_from_slice(&GUARD);
        }
    }
    let all = dvd_chain_at(3, 2);
    for cell in 0..3 {
        for field in [8, 16, 20] {
            be32(&mut vts, all + 240 + cell * 24 + field, cell as u32);
        }
    }
    let titles: Vec<DiscTitle> = navigation::dvd_titles(&vmg)
        .unwrap()
        .iter()
        .map(|reference| navigation::dvd_title(&vts, reference).unwrap().0)
        .collect();
    assert!(
        titles
            .iter()
            .all(|title| title.report.status == ProbeStatus::Incomplete)
    );
    assert_eq!(dvd_chained_sectors(&titles[0]), [(0, 0), (1, 1)]);
    assert_eq!(dvd_chained_sectors(&titles[1]), [(2, 2)]);
    assert_eq!(
        dvd_chained_sectors(&titles[2]),
        [&titles[0], &titles[1]].map(dvd_chained_sectors).concat()
    );
    assert_eq!(
        titles
            .iter()
            .map(|title| title.dvd_entry_guards.len())
            .collect::<Vec<_>>(),
        [1, 1, 0]
    );
}

#[test]
fn dvd_navigation_rejects_cross_section_references_and_command_overflow() {
    let (vmg, original) = dvd_navigation();
    let reference = navigation::dvd_titles(&vmg).unwrap().remove(0);
    for (offset, value) in [(228, 12), (230, 12), (232, 236), (234, 240)] {
        let mut vts = original.clone();
        be16(&mut vts, 4112 + offset, value);
        assert!(
            navigation::dvd_title(&vts, &reference).is_err(),
            "PGC offset {offset}"
        );
    }
    let mut vts = original.clone();
    dvd_commands(&mut vts, 256, 0, 0, [0; 8]);
    assert!(navigation::dvd_title(&vts, &reference).is_err());
    dvd_commands(&mut vts, 0, 2, 0, [0; 8]); // declared commands exceed table
    assert!(navigation::dvd_title(&vts, &reference).is_err());
    for value in [0, 8, u32::MAX] {
        let mut vts = original.clone();
        be32(&mut vts, 2056, value);
        assert!(navigation::dvd_title(&vts, &reference).is_err());
        let mut vts = original.clone();
        be32(&mut vts, 0xcc, value);
        assert!(navigation::dvd_title(&vts, &reference).is_err());
    }
    let mut vts = original.clone();
    vts.copy_within(4112..4424, 4120);
    be16(&mut vts, 4096, 2);
    be32(&mut vts, 4100, 647);
    be32(&mut vts, 4108, 24);
    be32(&mut vts, 4116, 324);
    assert!(
        navigation::dvd_title(&vts, &reference).is_err(),
        "cell table must not read into another PGC"
    );
}

#[test]
fn dvd_navigation_cut_short_or_lying_about_its_counts_is_refused_without_a_panic() {
    let (vmg, vts) = dvd_navigation();
    let reference = navigation::dvd_titles(&vmg).unwrap().remove(0);
    assert!(navigation::dvd_title(&vts, &reference).is_ok());
    for cut in 0..vmg.len() {
        // The title table ends at 2068; what follows it is padding.
        let read = navigation::dvd_titles(&vmg[..cut]);
        assert!(cut >= 2068 || read.is_err(), "VMG cut at {cut}");
    }
    for cut in 0..vts.len() {
        // The PGC table ends at 4424; what follows it is padding.
        let read = navigation::dvd_title(&vts[..cut], &reference);
        assert!(cut >= 4424 || read.is_err(), "VTS cut at {cut}");
    }
    // Each count at its largest, over tables that hold one entry.
    for at in [2048, 2048 + 4] {
        let mut lying = vmg.clone();
        be16(&mut lying, at, u16::MAX);
        let _ = navigation::dvd_titles(&lying);
        let mut lying = vmg.clone();
        be32(&mut lying, at, u32::MAX);
        assert!(navigation::dvd_titles(&lying).is_err(), "VMG {at}");
    }
    for (at, wide) in [(2048, true), (2052, false), (4096, true), (4100, false)] {
        let mut lying = vts.clone();
        if wide {
            be16(&mut lying, at, u16::MAX);
        } else {
            be32(&mut lying, at, u32::MAX);
        }
        assert!(
            navigation::dvd_title(&lying, &reference).is_err(),
            "VTS {at}"
        );
    }
    // A program and cell count of 255 over a chain that lists three.
    for at in [2, 3] {
        let mut lying = vts.clone();
        lying[4112 + at] = 0xff;
        assert!(
            navigation::dvd_title(&lying, &reference).is_err(),
            "PGC {at}"
        );
    }
    // Table sectors past the end of the file.
    for pointer in [0xc8, 0xcc] {
        let mut far = vts.clone();
        be32(&mut far, pointer, u32::MAX);
        assert!(navigation::dvd_title(&far, &reference).is_err());
    }
}

#[test]
fn dvd_first_angle_and_unsupported_interleaving_are_distinct() {
    let (vmg, mut vts) = dvd_navigation();
    let reference = navigation::dvd_titles(&vmg).unwrap().remove(0);
    be16(&mut vts, 2062, 1);
    vts[4112 + 240] = 0x50;
    vts[4112 + 264] = 0xd0;
    let (title, cells) = navigation::dvd_title(&vts, &reference).unwrap();
    assert_eq!(title.duration_seconds, Some(4.0));
    assert_eq!(cells.len(), 2);
    vts[4112 + 240] |= 4;
    let (title, _) = navigation::dvd_title(&vts, &reference).unwrap();
    assert_eq!(title.report.status, ProbeStatus::Unsupported);
    assert!(
        title
            .report
            .warnings
            .iter()
            .any(|warning| warning.code == "dvd_interleaved_angle")
    );
    be16(&mut vts, 2062, 0);
    assert!(navigation::dvd_title(&vts, &reference).is_err());
}

/// A disc folder held in memory. Names are stored in lower case, as an
/// extracted disc often is, and every call is recorded.
pub(super) struct MemoryFolder {
    files: Vec<(String, Vec<u8>)>,
    listed: Vec<String>,
    read: std::collections::BTreeSet<String>,
}

impl MemoryFolder {
    pub(super) fn new(files: &[(&str, Vec<u8>)]) -> Self {
        Self {
            files: files
                .iter()
                .map(|(path, bytes)| (path.to_ascii_lowercase(), bytes.clone()))
                .collect(),
            listed: Vec::new(),
            read: Default::default(),
        }
    }

    /// The clips read from, by path.
    pub(super) fn clips_read(&self) -> Vec<String> {
        self.read
            .iter()
            .filter(|path| path.starts_with("bdmv/stream/"))
            .cloned()
            .collect()
    }
}

impl super::DiscFolder for MemoryFolder {
    fn list(&mut self, dir: &str) -> std::io::Result<Vec<super::DiscFolderEntry>> {
        self.listed.push(dir.to_string());
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let mut entries = Vec::<super::DiscFolderEntry>::new();
        for (path, bytes) in &self.files {
            let Some(rest) = path.strip_prefix(&prefix) else {
                continue;
            };
            let entry = match rest.split_once('/') {
                Some((directory, _)) => super::DiscFolderEntry {
                    name: directory.to_string(),
                    len: None,
                },
                None => super::DiscFolderEntry {
                    name: rest.to_string(),
                    len: Some(bytes.len() as u64),
                },
            };
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        }
        Ok(entries)
    }

    fn read_at(&mut self, file: &str, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        self.read.insert(file.to_string());
        let bytes = &self
            .files
            .iter()
            .find(|(path, _)| path == file)
            .ok_or(std::io::ErrorKind::NotFound)?
            .1;
        let from = (offset as usize).min(bytes.len());
        let count = buf.len().min(bytes.len() - from);
        buf[..count].copy_from_slice(&bytes[from..from + count]);
        Ok(count)
    }
}

fn two_cut_disc() -> Vec<(&'static str, Vec<u8>)> {
    let clip = video_clip();
    let packets = (clip.len() / 192) as u32;
    let mut joined = clip.clone();
    joined.extend(clip.clone());
    vec![
        ("BDMV/index.bdmv", b"INDX0300".to_vec()),
        ("BDMV/PLAYLIST/00001.MPLS", mpls(&[("00001", 0, 65_536)])),
        (
            "BDMV/PLAYLIST/00002.MPLS",
            mpls(&[("00001", 0, 65_536), ("00001", 65_536, 131_072)]),
        ),
        (
            "BDMV/CLIPINF/00001.CLPI",
            authored_image::clpi(packets * 2, 131_072, &[(0, 0), (packets, 65_536)]),
        ),
        ("BDMV/CLIPINF/00009.CLPI", clip_information(packets)),
        ("BDMV/STREAM/00001.M2TS", joined),
        ("BDMV/STREAM/00009.M2TS", clip),
        ("BDMV/BACKUP/PLAYLIST/00001.MPLS", vec![0; 64]),
        ("CERTIFICATE/id.bdmv", vec![0; 64]),
    ]
}

#[test]
fn a_disc_folder_reads_as_its_image_does() {
    let files = two_cut_disc();
    let image = inspect(
        &mut Cursor::new(iso(&files)),
        Default::default(),
        ProbeDepth::Full,
    )
    .unwrap();
    let mut folder = MemoryFolder::new(&files);
    let analysis = super::analyze_folder(&mut folder, Default::default(), &ProbeOptions::new());

    assert_eq!(
        analysis.report.status,
        ProbeStatus::Complete,
        "{:?}",
        analysis.report
    );
    assert_eq!(analysis.container_format.as_deref(), Some("disc_folder"));
    assert_eq!(analysis.streams, image.streams);
    assert_eq!(analysis.duration_seconds, image.duration_seconds);
    let (disc, image_disc) = (analysis.disc.unwrap(), image.disc.unwrap());
    assert_eq!(disc.filesystem, "folder");
    assert_eq!(disc.disc_type, "uhd_bluray");
    assert_eq!(disc.selected_title_id.as_deref(), Some("00002"));
    assert_eq!(disc.selected_title_id, image_disc.selected_title_id);
    assert_eq!(disc.titles.len(), image_disc.titles.len());
    for (title, image_title) in disc.titles.iter().zip(&image_disc.titles) {
        assert_eq!(title.id, image_title.id);
        assert_eq!(title.segments, image_title.segments);
        assert_eq!(title.play_items, image_title.play_items);
        assert_eq!(title.streams, image_title.streams);
        assert_eq!(title.duration_seconds, image_title.duration_seconds);
        assert_eq!(title.report.status, image_title.report.status);
    }

    // Each disc directory is listed once, and nothing else is listed.
    assert_eq!(
        folder.listed,
        ["", "bdmv", "bdmv/playlist", "bdmv/clipinf", "bdmv/stream"]
    );
    // A clip no title plays is never read, nor is its clip information.
    assert_eq!(
        folder.read.iter().map(String::as_str).collect::<Vec<_>>(),
        [
            "bdmv/clipinf/00001.clpi",
            "bdmv/index.bdmv",
            "bdmv/playlist/00001.mpls",
            "bdmv/playlist/00002.mpls",
            "bdmv/stream/00001.m2ts",
        ]
    );
}

#[test]
fn a_saved_selection_names_the_folder_title() {
    let mut folder = MemoryFolder::new(&two_cut_disc());
    let analysis = super::analyze_folder(
        &mut folder,
        DiscSelection {
            title_id: Some("00001".into()),
            ..Default::default()
        },
        &ProbeOptions::new(),
    );
    let disc = analysis.disc.unwrap();
    assert_eq!(disc.selected_title_id.as_deref(), Some("00001"));
    assert!(!disc.automatic_selection);
    assert_eq!(analysis.duration_seconds, Some(65_536.0 / 45_000.0));
}

#[test]
fn a_disc_reports_its_index_and_how_each_title_plays_its_clips() {
    let mut files = two_cut_disc();
    // First play runs movie object 0; one title, which runs movie object 1.
    let mut index = b"INDX0300".to_vec();
    index.extend_from_slice(&40_u32.to_be_bytes());
    index.resize(40, 0);
    index.extend_from_slice(&38_u32.to_be_bytes());
    for object in [0_u8, 0xff, 1] {
        if object == 1 {
            index.extend_from_slice(&1_u16.to_be_bytes());
        }
        index.extend_from_slice(&[0x40, 0, 0, 0, 0, 0, 0, object, 0, 0, 0, 0]);
    }
    files[0].1 = index;
    let read = |index: Vec<u8>| {
        let mut files = files.clone();
        files[0].1 = index;
        let mut folder = MemoryFolder::new(&files);
        super::analyze_folder(&mut folder, Default::default(), &ProbeOptions::new())
            .disc
            .unwrap()
    };
    let disc = read(files[0].1.clone());
    assert_eq!(disc.disc_type, "uhd_bluray");
    let entry = |movie_object| crate::DiscIndexEntry {
        movie_object: Some(movie_object),
        ..Default::default()
    };
    assert_eq!(
        disc.index,
        Some(crate::DiscIndex {
            first_play: Some(entry(0)),
            top_menu: Some(entry(0xff)),
            titles: vec![entry(1)],
        })
    );
    for title in &disc.titles {
        assert_eq!(title.play_items.len(), title.segments.len());
        for item in &title.play_items {
            assert_eq!(item.connection_condition, 1);
            assert_eq!(item.stream_table, None);
        }
    }
    assert!(disc.movie_objects.is_empty());
    // Movie object 0 jumps to title 1; movie object 1 plays playlist 2.
    let mut objects = b"MOBJ0200".to_vec();
    objects.resize(40, 0);
    objects.extend_from_slice(&38_u32.to_be_bytes());
    objects.extend_from_slice(&[0, 0, 0, 0, 0, 2]);
    for (sub_group, option, target) in [(1_u8, 1_u8, 1_u8), (2, 0, 2)] {
        objects.extend_from_slice(&[0, 0, 0, 1]);
        objects.extend_from_slice(&[0x20 | sub_group, 0x80 | option, 0, 0]);
        objects.extend_from_slice(&[0, 0, 0, target, 0, 0, 0, 0]);
    }
    let with_objects = |objects: Vec<u8>| {
        let mut files = files.clone();
        files.push(("BDMV/MovieObject.bdmv", objects));
        let mut folder = MemoryFolder::new(&files);
        super::analyze_folder(&mut folder, Default::default(), &ProbeOptions::new())
            .disc
            .unwrap()
    };
    assert_eq!(
        with_objects(objects.clone()).movie_objects,
        [
            crate::DiscMovieObject {
                titles: vec![1],
                ..Default::default()
            },
            crate::DiscMovieObject {
                playlists: vec![2],
                ..Default::default()
            },
        ]
    );
    // Movie objects that cannot be read leave the disc readable, without them.
    objects.truncate(60);
    let disc = with_objects(objects);
    assert!(disc.movie_objects.is_empty());
    assert_eq!(disc.selected_title_id.as_deref(), Some("00002"));
    // An index that cannot be read leaves the disc readable, without one.
    let mut cut = files[0].1.clone();
    cut.truncate(60);
    let disc = read(cut);
    assert_eq!(disc.index, None);
    assert_eq!(disc.selected_title_id.as_deref(), Some("00002"));
}

#[test]
fn a_folder_with_no_disc_layout_is_an_unknown_disc() {
    let mut folder = MemoryFolder::new(&[("movie.mkv", vec![0; 16])]);
    let analysis = super::analyze_folder(&mut folder, Default::default(), &ProbeOptions::new());
    assert_eq!(folder.listed, [""]);
    assert!(folder.read.is_empty());
    assert_ne!(analysis.report.status, ProbeStatus::Complete);
    assert!(analysis.disc.is_none_or(|disc| disc.titles.is_empty()));
    assert!(analysis.streams.is_empty());
}

/// A folder whose answers cannot be trusted: listings that fail, lie about
/// lengths, or carry path separators; reads that fail or over-report.
struct HostileFolder {
    inner: MemoryFolder,
    fault: Fault,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Fault {
    ListFails,
    ReadFails,
    ReadOverReports,
    LengthsTooLong,
    LengthsHuge,
    SeparatorInName,
    TooManyEntries,
}

impl super::DiscFolder for HostileFolder {
    fn list(&mut self, dir: &str) -> std::io::Result<Vec<super::DiscFolderEntry>> {
        let mut entries = self.inner.list(dir)?;
        match self.fault {
            Fault::ListFails if !dir.is_empty() => return Err(std::io::ErrorKind::Other.into()),
            Fault::LengthsTooLong => {
                for entry in &mut entries {
                    entry.len = entry.len.map(|len| len + 4096);
                }
            }
            Fault::LengthsHuge => {
                for entry in &mut entries {
                    entry.len = entry.len.map(|_| u64::MAX);
                }
            }
            Fault::SeparatorInName => entries.push(super::DiscFolderEntry {
                name: "../outside".into(),
                len: Some(1),
            }),
            Fault::TooManyEntries if dir.ends_with("stream") => {
                entries.extend((0..20_000).map(|n| super::DiscFolderEntry {
                    name: format!("{n:05}.m2ts"),
                    len: Some(192),
                }));
            }
            _ => {}
        }
        Ok(entries)
    }

    fn read_at(&mut self, file: &str, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.fault {
            Fault::ReadFails => Err(std::io::ErrorKind::Other.into()),
            // Claims the whole buffer and fills none of it.
            Fault::ReadOverReports => Ok(usize::MAX),
            _ => self.inner.read_at(file, offset, buf),
        }
    }
}

#[test]
fn an_untrustworthy_folder_is_reported_and_never_trusted() {
    for fault in [
        Fault::ListFails,
        Fault::ReadFails,
        Fault::ReadOverReports,
        Fault::LengthsTooLong,
        Fault::LengthsHuge,
        Fault::SeparatorInName,
        Fault::TooManyEntries,
    ] {
        let mut folder = HostileFolder {
            inner: MemoryFolder::new(&two_cut_disc()),
            fault,
        };
        let analysis = super::analyze_folder(&mut folder, Default::default(), &ProbeOptions::new());
        assert_ne!(analysis.report.status, ProbeStatus::Complete, "{fault:?}");
        assert!(
            crate::test_facts::video_codec(&analysis).is_none(),
            "{fault:?}"
        );
    }
}

/// `playlist` with an ExtensionData block appended that lists `ids`, each
/// entry without data.
fn with_extension_ids(mut playlist: Vec<u8>, ids: &[(u16, u16)]) -> Vec<u8> {
    let at = playlist.len() as u32;
    playlist[16..20].copy_from_slice(&at.to_be_bytes());
    let mut block = vec![0; 7];
    block.push(ids.len() as u8);
    for (id1, id2) in ids {
        block.extend_from_slice(&id1.to_be_bytes());
        block.extend_from_slice(&id2.to_be_bytes());
        block.extend_from_slice(&[0; 8]);
    }
    playlist.extend_from_slice(&(block.len() as u32).to_be_bytes());
    playlist.extend(block);
    playlist
}

/// The packet ids the fixture clip's program map table lists, in order.
const CLIP_PMT_ORDER: &[u16] = &[0x1011, 0x1100];

#[test]
fn a_disc_reports_each_played_clips_streams_and_each_playlists_extensions() {
    let mut files = two_cut_disc();
    files[2].1 = with_extension_ids(files[2].1.clone(), &[(1, 1), (2, 1), (0x7777, 9)]);
    let image = inspect(
        &mut Cursor::new(iso(&files)),
        Default::default(),
        ProbeDepth::Full,
    )
    .unwrap()
    .disc
    .unwrap();
    let mut folder = MemoryFolder::new(&files);
    let folder_disc = super::analyze_folder(&mut folder, Default::default(), &ProbeOptions::new())
        .disc
        .unwrap();
    for disc in [&image, &folder_disc] {
        // Clip 00009 is on the disc but no title plays it.
        assert_eq!(
            disc.clips,
            [crate::DiscClip {
                path: "BDMV/STREAM/00001.M2TS".into(),
                programs: vec![crate::DiscClipProgram {
                    start_packet: 0,
                    streams: vec![
                        crate::DiscClipStream {
                            pid: 0x1011,
                            coding_type: 0x1b,
                            codec: Some("h264".into()),
                            format_code: Some(6),
                            rate_code: Some(2),
                            ..Default::default()
                        },
                        crate::DiscClipStream {
                            pid: 0x1100,
                            coding_type: 3,
                            codec: Some("mp2".into()),
                            format_code: Some(3),
                            rate_code: Some(1),
                            channels: Some(2),
                            sample_rate: Some(48_000),
                        },
                    ],
                }],
                pmt_order: CLIP_PMT_ORDER.to_vec(),
            }]
        );
        // Every segment of every title finds its clip.
        for title in &disc.titles {
            for segment in &title.segments {
                assert!(disc.clips.iter().any(|clip| clip.path == segment.path));
            }
        }
        let extensions = |id: &str| {
            disc.titles
                .iter()
                .find(|title| title.id == id)
                .unwrap()
                .extension_data
                .iter()
                .map(|entry| (entry.id1, entry.id2))
                .collect::<Vec<_>>()
        };
        assert_eq!(extensions("00001"), []);
        assert_eq!(extensions("00002"), [(1, 1), (2, 1), (0x7777, 9)]);
        assert!(
            disc.titles
                .iter()
                .all(|title| !title.extension_data_unreadable)
        );
        assert_eq!(disc.selected_title_id.as_deref(), Some("00002"));
    }
    assert_eq!(image.clips, folder_disc.clips);

    // Extension data whose block runs past the file is unreadable; the
    // playlist reads as it does with none.
    let plain = two_cut_disc();
    let mut unreadable = plain.clone();
    let mut playlist = with_extension_ids(plain[2].1.clone(), &[(1, 1)]);
    let at = plain[2].1.len();
    playlist[at..at + 4].copy_from_slice(&u32::MAX.to_be_bytes());
    unreadable[2].1 = playlist;
    let read_both = |files: &[(&str, Vec<u8>)]| {
        let image = inspect(
            &mut Cursor::new(iso(files)),
            Default::default(),
            ProbeDepth::Full,
        )
        .unwrap();
        let mut folder = MemoryFolder::new(files);
        let folder = super::analyze_folder(&mut folder, Default::default(), &ProbeOptions::new());
        [image, folder]
    };
    for (analysis, expected) in read_both(&unreadable).into_iter().zip(read_both(&plain)) {
        assert_eq!(analysis.report.status, expected.report.status);
        assert_eq!(analysis.streams, expected.streams);
        let (disc, expected) = (analysis.disc.unwrap(), expected.disc.unwrap());
        assert_eq!(disc.selected_title_id.as_deref(), Some("00002"));
        assert_eq!(disc.clips, expected.clips);
        for (title, expected) in disc.titles.iter().zip(&expected.titles) {
            let mut expected = expected.clone();
            expected.extension_data_unreadable = title.id == "00002";
            assert!(title.extension_data.is_empty());
            assert_eq!(title, &expected);
        }
    }

    // Clip information that cannot be read leaves its clip unlisted.
    files[3].1.truncate(60);
    let mut folder = MemoryFolder::new(&files);
    let disc = super::analyze_folder(&mut folder, Default::default(), &ProbeOptions::new())
        .disc
        .unwrap();
    assert!(disc.clips.is_empty());
    assert_eq!(disc.titles.len(), 2);
}

#[test]
fn extension_entries_past_the_disc_budget_stop_the_read() {
    let ids: Vec<(u16, u16)> = (0..255).map(|id| (id, id)).collect();
    let playlist = with_extension_ids(mpls(&[("00001", 0, 45_000)]), &ids);
    let names: Vec<String> = (0..258)
        .map(|index| format!("BDMV/PLAYLIST/{index:05}.MPLS"))
        .collect();
    let read = |count: usize| {
        let files: Vec<(&str, Vec<u8>)> = names[..count]
            .iter()
            .map(|name| (name.as_str(), playlist.clone()))
            .collect();
        let mut folder = MemoryFolder::new(&files);
        super::analyze_folder(&mut folder, Default::default(), &ProbeOptions::new())
    };
    // 257 playlists of 255 entries stay within 65,536; 258 do not.
    let within = read(257);
    assert!(!within.report.budget_exhausted, "{:?}", within.report);
    let disc = within.disc.unwrap();
    assert_eq!(disc.titles[0].extension_data.len(), 255);
    assert!(!disc.titles[0].extension_data_unreadable);
    let over = read(258);
    assert!(over.report.budget_exhausted);
    assert_eq!(over.report.status, ProbeStatus::Incomplete);
}

/// `clip_information` with a second program, declaring the first program's
/// streams, that starts at source packet `start`.
fn with_second_program(mut info: Vec<u8>, start: u32) -> Vec<u8> {
    let field = |bytes: &[u8], at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    let program_at = field(&info, 12) as usize;
    let length = field(&info, program_at) as usize;
    let end = program_at + 4 + length;
    // The first program follows the reserved byte and the count, and its
    // streams follow its start, map packet id and two counts.
    let mut program = start.to_be_bytes().to_vec();
    program.extend_from_slice(&info[program_at + 10..program_at + 14]);
    program.extend_from_slice(&info[program_at + 14..end]);
    info.splice(end..end, program.iter().copied());
    info[program_at + 5] += 1;
    let length = (length + program.len()) as u32;
    info[program_at..program_at + 4].copy_from_slice(&length.to_be_bytes());
    let cpi_at = field(&info, 16) + program.len() as u32;
    info[16..20].copy_from_slice(&cpi_at.to_be_bytes());
    info
}

#[test]
fn each_play_item_reports_the_bytes_it_plays_and_their_programs() {
    let packets = (video_clip().len() / 192) as u32;
    let read_both = |files: &[(&str, Vec<u8>)]| {
        let image = inspect(
            &mut Cursor::new(iso(files)),
            Default::default(),
            ProbeDepth::Full,
        )
        .unwrap()
        .disc
        .unwrap();
        let mut folder = MemoryFolder::new(files);
        let folder = super::analyze_folder(&mut folder, Default::default(), &ProbeOptions::new())
            .disc
            .unwrap();
        [image, folder]
    };
    type Facts = (
        u32,
        u32,
        Option<u64>,
        Option<u64>,
        Option<u32>,
        Option<bool>,
    );
    let items = |disc: &crate::DiscMetadata, id: &str| -> Vec<Facts> {
        disc.titles
            .iter()
            .find(|title| title.id == id)
            .unwrap()
            .play_items
            .iter()
            .map(|item| {
                (
                    item.in_time_45k,
                    item.out_time_45k,
                    item.byte_offset,
                    item.byte_length,
                    item.program,
                    item.crosses_programs,
                )
            })
            .collect()
    };
    let half = u64::from(packets) * 192;

    // One program: each cut runs from its access point to the next.
    for disc in read_both(&two_cut_disc()) {
        assert_eq!(
            items(&disc, "00002"),
            [
                (0, 65_536, Some(0), Some(half), Some(0), Some(false)),
                (
                    65_536,
                    131_072,
                    Some(half),
                    Some(half),
                    Some(0),
                    Some(false)
                ),
            ]
        );
        assert_eq!(
            items(&disc, "00001"),
            [(0, 65_536, Some(0), Some(half), Some(0), Some(false))]
        );
        assert_eq!(disc.clips[0].pmt_order, CLIP_PMT_ORDER);
    }

    // A second program halfway through the first cut: that cut crosses into
    // it and the second cut starts in it.
    let mut files = two_cut_disc();
    files[3].1 = with_second_program(files[3].1.clone(), packets / 2);
    for disc in read_both(&files) {
        assert_eq!(disc.clips[0].programs.len(), 2);
        assert_eq!(disc.clips[0].programs[1].start_packet, packets / 2);
        assert_eq!(
            items(&disc, "00002"),
            [
                (0, 65_536, Some(0), Some(half), Some(0), Some(true)),
                (
                    65_536,
                    131_072,
                    Some(half),
                    Some(half),
                    Some(1),
                    Some(false)
                ),
            ]
        );
    }

    // No clip information, or one that claims more packets than the file
    // holds: no range is established, so none is reported.
    let mut missing = two_cut_disc();
    missing.remove(3);
    let mut oversized = two_cut_disc();
    oversized[3].1 = authored_image::clpi(packets * 2 + 1, 131_072, &[(0, 0), (packets, 65_536)]);
    for files in [missing, oversized] {
        for disc in read_both(&files) {
            assert_eq!(
                items(&disc, "00002"),
                [
                    (0, 65_536, None, None, None, None),
                    (65_536, 131_072, None, None, None, None),
                ]
            );
        }
    }

    // Without an access point map, only an item that plays its whole clock
    // sequence has a range; a trimmed one has none.
    let mut unmapped = two_cut_disc();
    let mut info = clip_information(packets * 2);
    info[16..20].copy_from_slice(&[0; 4]);
    unmapped[3].1 = info;
    unmapped[1].1 = mpls(&[("00001", 0, 135_000)]);
    unmapped[2].1 = mpls(&[("00001", 45_000, 90_000)]);
    for disc in read_both(&unmapped) {
        assert_eq!(
            items(&disc, "00001"),
            [(0, 135_000, Some(0), Some(2 * half), Some(0), Some(false))]
        );
        assert_eq!(
            items(&disc, "00002"),
            [(45_000, 90_000, None, None, None, None)]
        );
    }
}

#[test]
fn a_play_all_lists_its_items_as_titles_unless_a_playlist_plays_one_alone() {
    let clip = video_clip();
    let packets = (clip.len() / 192) as u32;
    let files = vec![
        ("BDMV/index.bdmv", b"INDX0200".to_vec()),
        // Episode 1 then episode 2; playlist 00002 plays episode 2 alone.
        (
            "BDMV/PLAYLIST/00001.MPLS",
            mpls(&[("00001", 0, 65_536), ("00009", 0, 65_536)]),
        ),
        ("BDMV/PLAYLIST/00002.MPLS", mpls(&[("00009", 0, 65_536)])),
        ("BDMV/CLIPINF/00001.CLPI", clip_information(packets)),
        ("BDMV/CLIPINF/00009.CLPI", clip_information(packets)),
        ("BDMV/STREAM/00001.M2TS", clip.clone()),
        ("BDMV/STREAM/00009.M2TS", clip),
    ];
    let disc = inspect(
        &mut Cursor::new(iso(&files)),
        Default::default(),
        ProbeDepth::Full,
    )
    .unwrap()
    .disc
    .unwrap();
    let ids: Vec<&str> = disc.titles.iter().map(|title| title.id.as_str()).collect();
    assert_eq!(ids, ["00001", "00002", "00001.1"]);
    let part = &disc.titles[2];
    assert_eq!(
        part.part_of,
        Some(crate::DiscTitlePart {
            title_id: "00001".into(),
            item: 0
        })
    );
    assert_eq!(part.segments[0].path, "BDMV/STREAM/00001.M2TS");
    assert_eq!(part.duration_seconds, Some(65_536.0 / 45_000.0));

    // Chosen by its id, the part is read like any title.
    let chosen = inspect(
        &mut Cursor::new(iso(&files)),
        DiscSelection {
            title_id: Some("00001.1".into()),
            ..Default::default()
        },
        ProbeDepth::Full,
    )
    .unwrap();
    assert_eq!(
        chosen.report.status,
        ProbeStatus::Complete,
        "{:?}",
        chosen.report
    );
    assert_eq!(crate::test_facts::video_codec(&chosen), Some("h264"));
    assert_eq!(chosen.duration_seconds, Some(65_536.0 / 45_000.0));
    let disc = chosen.disc.unwrap();
    assert_eq!(disc.selected_title_id.as_deref(), Some("00001.1"));
    assert!(!disc.titles[2].streams.is_empty());
}

#[test]
fn a_part_reads_only_what_its_playlist_read_and_an_unplayable_playlist_lists_none() {
    let clip = video_clip();
    let packets = (clip.len() / 192) as u32;
    // Item 0 of playlist 00004 is a still, so that playlist cannot play.
    let mut held = mpls(&[("00007", 0, 32_768), ("00008", 0, 32_768)]);
    held[40 + 4 + 6 + 2 + 29] = 1;
    let mut files = vec![
        ("BDMV/index.bdmv", b"INDX0200".to_vec()),
        ("BDMV/PLAYLIST/00001.MPLS", mpls(&[("00002", 0, 65_536)])),
        // As long as 00001 and later on the disc: not its film.
        (
            "BDMV/PLAYLIST/00003.MPLS",
            mpls(&[("00005", 0, 32_768), ("00006", 0, 32_768)]),
        ),
        ("BDMV/PLAYLIST/00004.MPLS", held),
    ];
    for clip_id in ["00002", "00005", "00006", "00007", "00008"] {
        files.push((
            Box::leak(format!("BDMV/CLIPINF/{clip_id}.CLPI").into_boxed_str()),
            clip_information(packets),
        ));
        files.push((
            Box::leak(format!("BDMV/STREAM/{clip_id}.M2TS").into_boxed_str()),
            clip.clone(),
        ));
    }
    let not_sampled = |title: &DiscTitle| {
        title
            .report
            .warnings
            .iter()
            .any(|found| found.code == warning::DISC_TITLE_NOT_SAMPLED)
    };

    let mut source = BoundedSource::new(Cursor::new(iso(&files)), 64 * 1024 * 1024);
    let analysis = inspect(&mut source, Default::default(), ProbeDepth::Full).unwrap();
    let disc = analysis.disc.unwrap();
    assert_eq!(disc.selected_title_id.as_deref(), Some("00001"));
    let ids: Vec<&str> = disc.titles.iter().map(|title| title.id.as_str()).collect();
    assert_eq!(ids, ["00001", "00003", "00004", "00003.1", "00003.2"]);
    assert_eq!(disc.titles[2].report.status, ProbeStatus::Unsupported);
    // 00003 was not read, so neither are its parts.
    for title in &disc.titles[1..] {
        if title.id != "00004" {
            assert!(not_sampled(title), "{}: {:?}", title.id, title.report);
        }
    }

    // Asked for, 00003 is read, and its parts with it, at no further cost.
    let chosen = |title_id: &str| {
        let mut source = BoundedSource::new(Cursor::new(iso(&files)), 64 * 1024 * 1024);
        let analysis = inspect(
            &mut source,
            DiscSelection {
                title_id: Some(title_id.into()),
                ..Default::default()
            },
            ProbeDepth::Full,
        )
        .unwrap();
        (analysis.disc.unwrap(), source.bytes_read)
    };
    let (disc, parent_read) = chosen("00003");
    for part in &disc.titles[3..] {
        assert!(!not_sampled(part), "{}: {:?}", part.id, part.report);
        assert_eq!(part.part_of.as_ref().unwrap().title_id, "00003");
    }
    // A part asked for is read on its own, reading less than its playlist.
    let (disc, part_read) = chosen("00003.2");
    assert!(!not_sampled(&disc.titles[4]));
    assert!(part_read < parent_read, "{part_read} {parent_read}");
}

/// Where chain `index` of `count` sits in [`dvd_chains`]' title set.
fn dvd_chain_at(count: usize, index: usize) -> usize {
    4096 + 8 + 8 * count + 400 * index
}

/// A disc whose one title runs through `chains`, each the seconds of its
/// cells, one program per cell, and whose parts are `parts` (chain,
/// program). The cells' sectors count up from 0 across the chains, and
/// each chain links on to the next.
fn dvd_chains(chains: &[&[u8]], parts: &[(u16, u16)]) -> (Vec<u8>, Vec<u8>) {
    let (vmg, mut vts) = dvd_navigation();
    vts[2048..].fill(0);
    be16(&mut vts, 2048, 1);
    be32(&mut vts, 2052, 11 + 4 * parts.len() as u32);
    be32(&mut vts, 2056, 12);
    for (index, (chain, program)) in parts.iter().enumerate() {
        be16(&mut vts, 2060 + index * 4, *chain);
        be16(&mut vts, 2062 + index * 4, *program);
    }
    let count = chains.len();
    be16(&mut vts, 4096, count as u16);
    be32(&mut vts, 4100, (dvd_chain_at(count, count) - 4097) as u32);
    let mut sector = 0;
    for (index, cells) in chains.iter().enumerate() {
        let at = dvd_chain_at(count, index);
        be32(&mut vts, 4108 + index * 8, (at - 4096) as u32);
        let pgc = &mut vts[at..at + 400];
        pgc[2] = cells.len() as u8;
        pgc[3] = cells.len() as u8;
        be16(pgc, 12, 0x8000);
        be16(pgc, 14, 0x8100);
        be32(pgc, 28, 0x8000_0000);
        be32(pgc, 0xa4, 0x0010_8080);
        if index + 1 < count {
            be16(pgc, 0x9c, index as u16 + 2);
        }
        be16(pgc, 230, 236);
        be16(pgc, 232, 240);
        for (cell_index, seconds) in cells.iter().enumerate() {
            pgc[236 + cell_index] = cell_index as u8 + 1;
            let cell = &mut pgc[240 + cell_index * 24..264 + cell_index * 24];
            cell[6] = *seconds;
            cell[7] = 0x40;
            be32(cell, 8, sector);
            be32(cell, 16, sector);
            be32(cell, 20, sector);
            sector += 1;
        }
    }
    (vmg, vts)
}

/// The title [`dvd_chains`]' disc holds, read from its navigation.
fn dvd_chained_title(vmg: &[u8], vts: &[u8]) -> (DiscTitle, Vec<navigation::DvdCell>) {
    let reference = navigation::dvd_titles(vmg).unwrap().remove(0);
    navigation::dvd_title(vts, &reference).unwrap()
}

/// The code a held title carries, after checking it lists no cells.
fn dvd_chained_hold(vmg: &[u8], vts: &[u8]) -> String {
    let (title, cells) = dvd_chained_title(vmg, vts);
    assert_eq!(title.report.status, ProbeStatus::Unsupported);
    assert!(cells.is_empty() && title.segments.is_empty());
    assert_eq!(title.report.warnings.len(), 1);
    title.report.warnings[0].code.clone()
}

fn dvd_chained_sectors(title: &DiscTitle) -> Vec<(u32, u32)> {
    title
        .segments
        .iter()
        .map(|segment| {
            let cell = segment.dvd_cell.unwrap();
            (cell.first_sector, cell.last_sector)
        })
        .collect()
}

#[test]
fn a_dvd_title_through_two_linked_chains_is_one_title_with_their_cells_in_order() {
    let (vmg, vts) = dvd_chains(&[&[1, 2], &[3]], &[(1, 1), (1, 2), (2, 1)]);
    let (title, cells) = dvd_chained_title(&vmg, &vts);
    assert_eq!(title.report.status, ProbeStatus::Incomplete);
    assert!(title.report.warnings.is_empty());
    assert_eq!(dvd_chained_sectors(&title), [(0, 0), (1, 1), (2, 2)]);
    assert_eq!(
        cells
            .iter()
            .map(|cell| (cell.first_sector, cell.last_sector))
            .collect::<Vec<_>>(),
        [(0, 0), (1, 1), (2, 2)]
    );
    assert_eq!(title.duration_seconds, Some(6.0));
    assert_eq!(
        title
            .chapters
            .iter()
            .map(|chapter| (
                chapter.id.as_str(),
                chapter.start_seconds,
                chapter.end_seconds
            ))
            .collect::<Vec<_>>(),
        [
            ("1", 0.0, Some(1.0)),
            ("2", 1.0, Some(3.0)),
            ("3", 3.0, Some(6.0))
        ]
    );
    assert_eq!(title.subpicture_palette[0], 0x0010_8080);
    assert!(!title.streams.is_empty());

    // Read from the image, each cell keeps its own byte range of the title
    // set's video and the title's media is read through all of them.
    let bytes = iso(&[
        ("VIDEO_TS/VIDEO_TS.IFO", vmg),
        ("VIDEO_TS/VTS_01_0.IFO", vts),
        ("VIDEO_TS/VTS_01_1.VOB", dvd_cell_payload().repeat(3)),
    ]);
    let analysis = inspect(
        &mut Cursor::new(bytes),
        Default::default(),
        ProbeDepth::Full,
    )
    .unwrap();
    assert_eq!(analysis.report.status, ProbeStatus::Complete);
    let disc = analysis.disc.unwrap();
    assert_eq!(disc.titles[0].report.status, ProbeStatus::Complete);
    assert_eq!(
        disc.titles[0]
            .segments
            .iter()
            .map(|segment| segment.path.as_str())
            .collect::<Vec<_>>(),
        [
            "VIDEO_TS/VTS_01_TITLE.VOB#0-0",
            "VIDEO_TS/VTS_01_TITLE.VOB#1-1",
            "VIDEO_TS/VTS_01_TITLE.VOB#2-2"
        ]
    );
}

#[test]
fn a_dvd_chapter_may_run_across_a_chain_boundary_and_times_add_up_across_chains() {
    // The title starts at the first chain's second program; the chains it
    // links on to play from their first. Its second part starts in the
    // middle of the second chain, so its first runs from the first chain
    // into the second.
    let (vmg, vts) = dvd_chains(&[&[1, 2], &[3, 4], &[5]], &[(1, 2), (2, 2), (3, 1)]);
    let (title, cells) = dvd_chained_title(&vmg, &vts);
    assert_eq!(title.report.status, ProbeStatus::Incomplete);
    assert_eq!(
        dvd_chained_sectors(&title),
        [(1, 1), (2, 2), (3, 3), (4, 4)]
    );
    assert_eq!(cells.len(), 4);
    assert_eq!(title.duration_seconds, Some(14.0));
    assert_eq!(
        title
            .segments
            .iter()
            .map(|segment| segment.out_seconds)
            .sum::<f64>(),
        14.0
    );
    assert_eq!(
        title
            .chapters
            .iter()
            .map(|chapter| (chapter.start_seconds, chapter.end_seconds))
            .collect::<Vec<_>>(),
        [(0.0, Some(5.0)), (5.0, Some(9.0)), (9.0, Some(14.0))]
    );
}

#[test]
fn a_dvd_title_whose_chains_loop_or_are_revisited_is_held() {
    // The last chain links back to the first, or to itself.
    for back in [1, 2] {
        let (vmg, mut vts) = dvd_chains(&[&[1], &[2]], &[(1, 1), (2, 1)]);
        be16(&mut vts, dvd_chain_at(2, 1) + 0x9c, back);
        assert_eq!(dvd_chained_hold(&vmg, &vts), warning::DVD_PGC_LOOP);
    }
    // A last chain linking on out of the title is not a loop.
    let (vmg, mut vts) = dvd_chains(&[&[1], &[2], &[3]], &[(1, 1), (2, 1)]);
    be16(&mut vts, dvd_chain_at(3, 1) + 0x9c, 3);
    assert_eq!(
        dvd_chained_title(&vmg, &vts).0.report.status,
        ProbeStatus::Incomplete
    );
    // The parts return to a chain they left.
    let (vmg, vts) = dvd_chains(&[&[1, 2], &[3]], &[(1, 1), (2, 1), (1, 2)]);
    assert_eq!(dvd_chained_hold(&vmg, &vts), warning::DVD_PGC_REVISITED);
    // The parts name the same chain twice in a row only in one run.
    let (vmg, vts) = dvd_chains(&[&[1], &[2]], &[(1, 1), (2, 1), (2, 1)]);
    assert!(matches!(
        navigation::dvd_title(&vts, &navigation::dvd_titles(&vmg).unwrap()[0]),
        Err(ImageError::Malformed(
            "DVD chapter programs are not sequential"
        ))
    ));
}

#[test]
fn a_dvd_title_whose_chains_are_not_linked_in_part_order_is_held() {
    // The first chain links to none, or past the second.
    for next in [0, 3] {
        let (vmg, mut vts) = dvd_chains(&[&[1], &[2], &[3]], &[(1, 1), (2, 1)]);
        be16(&mut vts, dvd_chain_at(3, 0) + 0x9c, next);
        assert_eq!(dvd_chained_hold(&vmg, &vts), warning::DVD_MULTIPLE_PGCS);
    }
    // The parts list the chains against their links.
    let (vmg, vts) = dvd_chains(&[&[1], &[2]], &[(2, 1), (1, 1)]);
    assert_eq!(dvd_chained_hold(&vmg, &vts), warning::DVD_MULTIPLE_PGCS);
    // A part names a chain the table lacks.
    let (vmg, vts) = dvd_chains(&[&[1]], &[(1, 1), (2, 1)]);
    assert!(matches!(
        navigation::dvd_title(&vts, &navigation::dvd_titles(&vmg).unwrap()[0]),
        Err(ImageError::Malformed("DVD missing PGC"))
    ));
}

#[test]
fn a_dvd_title_of_several_chains_with_angles_is_held() {
    // An angle block in a later chain.
    let (vmg, mut vts) = dvd_chains(&[&[1], &[2, 3]], &[(1, 1), (2, 1)]);
    let cells = dvd_chain_at(2, 1) + 240;
    vts[cells] = 0x50;
    vts[cells + 24] = 0xd0;
    assert_eq!(dvd_chained_hold(&vmg, &vts), warning::DVD_PGC_CHAIN_ANGLES);
    // The title is listed with angles.
    let (mut vmg, vts) = dvd_chains(&[&[1], &[2]], &[(1, 1), (2, 1)]);
    vmg[2057] = 2;
    assert_eq!(dvd_chained_hold(&vmg, &vts), warning::DVD_PGC_CHAIN_ANGLES);
}

#[test]
fn a_dvd_title_whose_chains_differ_or_can_leave_the_order_is_held() {
    // Streams, then palette.
    for byte in [14 + 1, 0xa4 + 3] {
        let (vmg, mut vts) = dvd_chains(&[&[1], &[2]], &[(1, 1), (2, 1)]);
        vts[dvd_chain_at(2, 1) + byte] ^= 1;
        assert_eq!(
            dvd_chained_hold(&vmg, &vts),
            warning::DVD_PGC_STREAMS_DIFFER
        );
    }
    // A later chain that is a still.
    let (vmg, mut vts) = dvd_chains(&[&[1], &[2]], &[(1, 1), (2, 1)]);
    vts[dvd_chain_at(2, 1) + 162] = 1;
    assert_eq!(dvd_chained_hold(&vmg, &vts), warning::DVD_INTERACTIVE_PGC);

    // A post-command block: the title's last chain may end the title with
    // an exit, but a chain before it may not leave its link.
    let exit = [0x30, 1, 0, 0, 0, 0, 0, 0];
    for (chain, held) in [(0, true), (1, false)] {
        let (vmg, mut vts) = dvd_chains(&[&[1], &[2]], &[(1, 1), (2, 1)]);
        let at = dvd_chain_at(2, chain);
        be16(&mut vts, at + 228, 300);
        be16(&mut vts, at + 300 + 2, 1);
        vts[at + 308..at + 316].copy_from_slice(&exit);
        let (title, cells) = dvd_chained_title(&vmg, &vts);
        assert_eq!(title.report.status == ProbeStatus::Unsupported, held);
        assert_eq!(
            title
                .report
                .warnings
                .iter()
                .map(|warning| warning.code.as_str())
                .collect::<Vec<_>>(),
            if held {
                vec![warning::DVD_PGC_COMMANDS]
            } else {
                vec![]
            }
        );
        assert_eq!(cells.len(), 2);
    }
}

#[test]
fn a_dvd_title_through_more_chains_than_the_bound_is_refused_before_reading_them() {
    let (vmg, mut vts) = dvd_chains(&[&[1], &[2], &[3]], &[(1, 1), (2, 1), (3, 1)]);
    assert_eq!(
        dvd_chained_title(&vmg, &vts).0.report.status,
        ProbeStatus::Incomplete
    );
    // A thousand parts, each in a chain of its own, most of them missing.
    be32(&mut vts, 2052, 11 + 4 * 1000);
    for part in 0..1000 {
        be16(&mut vts, 2060 + part * 4, part as u16 + 1);
        be16(&mut vts, 2062 + part * 4, 1);
    }
    be32(&mut vts, 0xcc, 0);
    let reference = navigation::dvd_titles(&vmg).unwrap().remove(0);
    assert!(matches!(
        navigation::dvd_title(&vts, &reference),
        Err(ImageError::Malformed("DVD title chain count"))
    ));
}
