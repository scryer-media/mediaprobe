//! The public reader works without an extracted folder or media corpus.
#![cfg(feature = "disc-reader")]

use mediaprobe::DiscReader;
use std::collections::BTreeMap;
use std::io::{Cursor, Seek, SeekFrom};

#[path = "support/disc_image.rs"]
mod authored_image;
use authored_image::{clpi, iso, mpls, udf_image};

const BLOCK: usize = 2048;

#[test]
fn disc_reader_navigation_matches_the_authored_files() {
    let files = [
        ("BDMV/index.bdmv", b"INDX0300".to_vec()),
        ("BDMV/MovieObject.bdmv", b"MOBJ0200".to_vec()),
        ("BDMV/META/DL/disc.xml", b"<disc/>".to_vec()),
        ("BDMV/PLAYLIST/00001.MPLS", mpls(&[("00001", 0, 65_536)])),
        ("BDMV/CLIPINF/00001.CLPI", clpi(100, 65_536, &[(0, 0)])),
        ("BDMV/STREAM/00001.M2TS", vec![0x47; 19200]),
        ("VIDEO_TS/VIDEO_TS.IFO", b"DVDVIDEO-VMG".to_vec()),
        ("VIDEO_TS/VTS_01_0.IFO", b"DVDVIDEO-VTS".to_vec()),
    ];

    let expected: BTreeMap<_, _> = files
        .iter()
        .map(|(path, bytes)| (path.to_ascii_uppercase(), bytes))
        .collect();
    for bytes in [
        iso(&files),
        udf_image::udf(&files, false),
        udf_image::udf(&files, true),
    ] {
        let mut disc = DiscReader::open(Cursor::new(bytes), 0).unwrap();
        assert_eq!(disc.volume_label(), None);
        assert!(
            disc.files().eq(expected
                .iter()
                .map(|(path, bytes)| (path.as_str(), bytes.len() as u64)))
        );
        for (path, bytes) in &expected {
            if path.starts_with("BDMV/STREAM/") {
                continue;
            }
            let mut data = vec![0; bytes.len() + 1];
            let mut offset = 0;
            while offset < bytes.len() {
                let n = disc
                    .read_at(path, offset as u64, &mut data[offset..])
                    .unwrap();
                assert!(n > 0);
                offset += n;
            }
            assert_eq!(&data[..offset], bytes.as_slice(), "{path}");
            assert_eq!(disc.read_at(path, offset as u64, &mut data).unwrap(), 0);
            assert_eq!(disc.read_at(path, u64::MAX, &mut data).unwrap(), 0);
        }
    }
}

#[test]
fn disc_reader_uses_device_capacity_and_propagates_short_media() {
    use std::io::{self, ErrorKind, Read};
    struct Device(Cursor<Vec<u8>>);
    impl Seek for Device {
        fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
            assert!(!matches!(from, SeekFrom::End(_)));
            self.0.seek(from)
        }
    }
    impl Read for Device {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            // Sectors 20 and 21 hold the root and VIDEO_TS. The first
            // payload sector is unavailable even though the listing is intact.
            if self.0.position() == 22 * 2048 {
                return Ok(0);
            }
            self.0.read(buf)
        }
    }
    let path = "VIDEO_TS/VIDEO_TS.IFO";
    let mut bytes = iso(&[(path, vec![1; 2048]), ("EMPTY", vec![])]);
    let label = &mut bytes[16 * 2048 + 40..16 * 2048 + 72];
    label.fill(b' ');
    label[..4].copy_from_slice(b"DISC");
    let capacity = bytes.len() as u64;
    let mut disc = DiscReader::open(Device(Cursor::new(bytes)), capacity).unwrap();
    assert_eq!(disc.volume_label(), Some("DISC"));
    assert_eq!(disc.read_at(path, 0, &mut []).unwrap(), 0);
    assert_eq!(disc.read_at("EMPTY", 0, &mut [0]).unwrap(), 0);
    assert_eq!(
        disc.read_at(path, 0, &mut [0]).unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
    assert_eq!(
        disc.read_at("../EMPTY", 0, &mut [0]).unwrap_err().kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn disc_reader_rejects_extent_past_device_capacity() {
    let bytes = iso(&[("VIDEO_TS/VIDEO_TS.IFO", vec![1; 2048])]);
    let result = DiscReader::open(Cursor::new(bytes), 22 * 2048);
    assert!(matches!(result, Err(e) if e.kind() == std::io::ErrorKind::InvalidData));
}

#[test]
fn disc_reader_refuses_oversized_directory_before_reading_it() {
    let mut bytes = iso(&[]);
    let root = &mut bytes[16 * BLOCK + 156..];
    authored_image::both32(root, 10, 16 * 1024 * 1024 + 1);
    let result = DiscReader::open(Cursor::new(bytes), 0);
    assert!(matches!(result, Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge));
}

#[test]
fn disc_reader_lists_udf_real_time_files_but_rejects_special_entries() {
    let path = "BDMV/STREAM/00001.M2TS";
    let mut bytes = udf_image::udf(&[(path, vec![0; BLOCK])], true);
    let set_kind = |image: &mut [u8], kind| {
        let entry = &mut image[344 * BLOCK..345 * BLOCK];
        entry[27] = kind;
        udf_image::tag(entry, 261, 20, 192, 3);
    };
    set_kind(&mut bytes, 249);
    let disc = DiscReader::open(Cursor::new(&bytes), 0).unwrap();
    assert!(disc.files().eq([(path, BLOCK as u64)]));
    set_kind(&mut bytes, 12); // symbolic link
    assert!(matches!(
        DiscReader::open(Cursor::new(&bytes), 0),
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported
    ));
}

#[test]
fn disc_reader_udf_label_and_random_access_across_fragment_boundaries() {
    let path = "BDMV/STREAM/00001.M2TS";
    let mut bytes = udf_image::udf(&[(path, vec![0x47; 2 * BLOCK])], true);
    let logical = &mut bytes[21 * BLOCK..22 * BLOCK];
    logical[84..89].copy_from_slice(&[16, 0, b'A', 0x03, 0x94]);
    logical[211] = 5;
    udf_image::tag(logical, 6, 21, 510, 3);
    // Split the first file entry (after three directories) into two
    // block-sized allocations and reverse their physical order.
    let entry = &mut bytes[344 * BLOCK..345 * BLOCK];
    entry[172..176].copy_from_slice(&32_u32.to_le_bytes());
    entry[176..180].copy_from_slice(&(BLOCK as u32).to_le_bytes());
    entry.copy_within(176..192, 192);
    entry[180..184].copy_from_slice(&201_u32.to_le_bytes());
    udf_image::tag(entry, 261, 20, 208, 3);
    bytes[500 * BLOCK..501 * BLOCK].fill(0x31);
    let mut disc = DiscReader::open(Cursor::new(bytes), 0).unwrap();
    assert_eq!(disc.volume_label(), Some("AΔ"));
    let mut data = [0; 4];
    let n = disc.read_at(path, BLOCK as u64 - 2, &mut data).unwrap();
    assert_eq!(n, 2);
    assert_eq!(disc.read_at(path, BLOCK as u64, &mut data[n..]).unwrap(), 2);
    assert_eq!(data, [0x47, 0x47, 0x31, 0x31]);
    assert_eq!(disc.read_at(path, 0, &mut data).unwrap(), 4);
    assert_eq!(data, [0x47; 4]);
}
