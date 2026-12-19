//! The only place the fuzz harness names the parser's API: the public probe
//! entry points, and the internals the parser exposes to this harness behind
//! its `fuzzing` feature (`mediaprobe::__fuzzing`; see
//! docs/unsafe-validation.md for that contract).

use mediaprobe::diagnostics::DiagnosticsOptions;
use mediaprobe::{ProbeDepth, ProbeOptions, probe_path, probe_source};
use serde_json::Value;
use std::io::{Read, Seek};
use std::path::Path;

/// Every depth, shallowest first, for the targets that pick one.
pub const DEPTHS: &[ProbeDepth] = ProbeDepth::ALL;

/// The options the targets probe with: the default budgets at `depth`.
pub fn options(depth: ProbeDepth) -> ProbeOptions {
    ProbeOptions::new().with_depth(depth)
}

fn to_json<T: serde::Serialize>(value: T) -> Value {
    serde_json::to_value(value).expect("analysis serializes")
}

/// Probe a reader with an extension hint at `depth`: the serialized
/// details, or the error's text.
pub fn analyze<R: Read + Seek>(
    source: R,
    extension: &str,
    depth: ProbeDepth,
) -> Result<Value, String> {
    probe_source(source, extension, &options(depth))
        .map(to_json)
        .map_err(|e| e.to_string())
}

/// Probe a file through the path API.
pub fn analyze_path(path: &Path) -> Result<Value, String> {
    probe_path(path, &options(ProbeDepth::Full))
        .map(to_json)
        .map_err(|e| e.to_string())
}

/// Exercise the seekable reader and return the amount of payload requested
/// in addition to the work of opening the inventory.
pub fn read_disc<R: Read + Seek>(reader: R, length: u64, offset: u64) -> (u64, u64) {
    let Ok(mut disc) = mediaprobe::DiscReader::open(reader, length) else {
        return (0, 0);
    };
    let files: Vec<_> = disc
        .files()
        .take(8)
        .map(|(path, len)| (path.to_owned(), len))
        .collect();
    let mut bytes = [0; 64];
    let mut calls = 0;
    for (path, len) in files {
        for at in [0, len.saturating_sub(1), len, u64::MAX, offset] {
            calls += 1;
            if let Ok(n) = disc.read_at(&path, at, &mut bytes) {
                assert!(n <= bytes.len());
                assert!(n as u64 <= len.saturating_sub(at));
                assert_eq!(n == 0, at >= len);
            }
        }
    }
    (calls * bytes.len() as u64, calls * 2)
}

/// One file of a fuzzed disc folder: its path, the length its listing
/// declares, and its bytes.
pub type FolderFile = (String, u64, Vec<u8>);

struct Folder<'a> {
    files: &'a [FolderFile],
    bytes_read: u64,
}

impl mediaprobe::DiscFolder for Folder<'_> {
    fn list(&mut self, dir: &str) -> std::io::Result<Vec<mediaprobe::DiscFolderEntry>> {
        let mut entries = Vec::<mediaprobe::DiscFolderEntry>::new();
        for (path, declared, _) in self.files {
            let rest = if dir.is_empty() {
                path.as_str()
            } else {
                match path
                    .strip_prefix(dir)
                    .and_then(|rest| rest.strip_prefix('/'))
                {
                    Some(rest) => rest,
                    None => continue,
                }
            };
            let entry = match rest.split_once('/') {
                Some((directory, _)) => mediaprobe::DiscFolderEntry {
                    name: directory.to_string(),
                    len: None,
                },
                None => mediaprobe::DiscFolderEntry {
                    name: rest.to_string(),
                    len: Some(*declared),
                },
            };
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        }
        Ok(entries)
    }

    fn read_at(&mut self, file: &str, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let bytes = self
            .files
            .iter()
            .find(|(path, _, _)| path == file)
            .map(|(_, _, bytes)| bytes.as_slice())
            .ok_or(std::io::ErrorKind::NotFound)?;
        let from = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        let count = buf.len().min(bytes.len() - from);
        buf[..count].copy_from_slice(&bytes[from..from + count]);
        self.bytes_read += count as u64;
        Ok(count)
    }
}

/// Probe a disc folder made of `files`: the serialized details and the bytes
/// the probe took from the folder, counted outside the parser.
pub fn analyze_folder(files: &[FolderFile]) -> (Value, u64) {
    let mut folder = Folder {
        files,
        bytes_read: 0,
    };
    let details =
        mediaprobe::probe_disc_folder(&mut folder, Default::default(), &options(ProbeDepth::Full));
    (to_json(details), folder.bytes_read)
}

/// Read the HDMV menu of a disc folder made of `files`: the menu and the
/// bytes the reader took from the folder, counted outside the parser.
pub fn read_menu(files: &[FolderFile]) -> (mediaprobe::DiscMenu, u64) {
    let mut folder = Folder {
        files,
        bytes_read: 0,
    };
    let menu = mediaprobe::read_disc_menu(&mut folder);
    (menu, folder.bytes_read)
}

/// The structural diagnosis, which samples payloads the probe skips.
pub fn diagnose<R: Read + Seek>(source: R, extension: &str) -> Option<Value> {
    mediaprobe::__fuzzing::diagnose_source(source, extension, DiagnosticsOptions::default())
        .ok()
        .map(to_json)
}

/// Run every dispatched scanner and its scalar fallback over `data` and
/// report the first disagreement.
pub fn scanner_differential(data: &[u8]) -> Result<(), String> {
    mediaprobe::__fuzzing::scanner_differential(data)
}

/// Packets past this many are not walked: an index may list billions of
/// packets of no bytes, which takes time, not memory.
pub const PACKET_CAP: usize = 1 << 16;

/// One packet as the packet readers report it, with its bytes.
pub type PacketRow = (mediaprobe::Packet, Vec<u8>);

/// The pull reader's packets of an MP4 and their bytes, up to
/// [`PACKET_CAP`]; `Err` with the reason code where it stopped, and `None`
/// for the rows when the index lists more than the cap.
pub fn pull_packets(data: &[u8]) -> Result<Option<Vec<PacketRow>>, &'static str> {
    use mediaprobe::{PacketOptions, packets};
    let mut reader =
        packets(std::io::Cursor::new(data), "mp4", &PacketOptions::new()).map_err(|e| e.code())?;
    let listed: u64 = reader
        .streams()
        .iter()
        .map(|s| s.packets.unwrap_or(0))
        .sum();
    if listed > PACKET_CAP as u64 {
        return Ok(None);
    }
    let mut rows = Vec::new();
    while let Some(packet) = reader.next() {
        let packet = packet.map_err(|e| e.code())?;
        let mut buf = Vec::new();
        reader.read_data(&packet, &mut buf).map_err(|e| e.code())?;
        rows.push((packet, buf));
    }
    Ok(Some(rows))
}

/// The push reader's packets of an MP4 served in `unit`-byte pieces front
/// to back, the way a tap holding out-of-order bytes would feed it: a piece
/// the reader does not take is held while it lies at or above the floor and
/// fed again when wanted. `Err` with the reason code where it stopped;
/// `None` when the index lists more than [`PACKET_CAP`] packets.
pub fn push_packets(data: &[u8], unit: usize) -> Result<Option<Vec<PacketRow>>, &'static str> {
    use mediaprobe::{PacketOptions, PacketPush, PushEvent};
    let length = data.len() as u64;
    let mut push = PacketPush::mp4(length, &PacketOptions::new());
    let mut rows: Vec<PacketRow> = Vec::new();
    let mut too_many = false;
    let mut held: std::collections::BTreeMap<u64, usize> = std::collections::BTreeMap::new();
    let mut sink = |e: PushEvent<'_>| match e {
        PushEvent::Streams(s) => {
            too_many = s.iter().map(|s| s.packets.unwrap_or(0)).sum::<u64>() > PACKET_CAP as u64;
        }
        PushEvent::Packet(p) => {
            if !too_many {
                rows.push((p.clone(), Vec::new()));
            }
        }
        PushEvent::Payload(b) => {
            if let Some(last) = rows.last_mut().filter(|_| !too_many) {
                last.1.extend_from_slice(b);
            }
        }
        PushEvent::PacketEnd => {}
        _ => {}
    };
    let mut at = 0;
    while at < data.len() {
        let end = (at + unit.max(1)).min(data.len());
        if push.streams().is_some_and(|s| {
            s.iter().map(|s| s.packets.unwrap_or(0)).sum::<u64>() > PACKET_CAP as u64
        }) {
            return Ok(None);
        }
        push.feed(at as u64, &data[at..end], &mut sink)
            .map_err(|e| e.code())?;
        held.insert(at as u64, end - at);
        loop {
            let floor = push.floor();
            while held
                .first_key_value()
                .is_some_and(|(&a, &l)| a + l as u64 <= floor)
            {
                held.pop_first();
            }
            let Some(want) = push.wanted() else { break };
            let Some((&a, &l)) = held.range(..=want.start).next_back() else {
                break;
            };
            if want.start >= a + l as u64 && !(want.is_empty() && want.start == a + l as u64) {
                break;
            }
            push.feed(a, &data[a as usize..a as usize + l], &mut sink)
                .map_err(|e| e.code())?;
            if push.wanted() == Some(want) {
                break;
            }
        }
        at = end;
    }
    push.finish(&mut sink).map_err(|e| e.code())?;
    if too_many {
        return Ok(None);
    }
    Ok(Some(rows))
}
