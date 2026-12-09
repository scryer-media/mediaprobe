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

/// Probe a file through the path API (the only way into the disc reader).
pub fn analyze_path(path: &Path) -> Result<Value, String> {
    probe_path(path, &options(ProbeDepth::Full))
        .map(to_json)
        .map_err(|e| e.to_string())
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
