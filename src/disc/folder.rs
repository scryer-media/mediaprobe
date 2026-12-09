//! A disc laid out as a folder (`BDMV`, `VIDEO_TS`) instead of an image.
//!
//! The folder is read through a caller-supplied [`DiscFolder`]. Its files are
//! laid out in a virtual address space, one fixed slot per file, so the
//! navigation and clip readers see the same inventory and extents an image
//! gives them.

use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom};

use super::image::{Image, ImageError, ImageFile};
use crate::source::{Extent, MediaSource};

/// Address space one file may occupy. No disc file comes near it.
const SLOT: u64 = 1 << 40;
/// Files one folder may list across the directories that are read.
const ENTRY_LIMIT: usize = 16_384;
/// Bytes of names one directory listing may return.
const NAME_BUDGET: usize = 1024 * 1024;
/// The directories a disc reader needs, by upper-case path.
const DIRECTORIES: [&str; 4] = ["BDMV/PLAYLIST", "BDMV/CLIPINF", "BDMV/STREAM", "VIDEO_TS"];

/// One entry of a [`DiscFolder`] directory listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscFolderEntry {
    /// The entry's own name, with no directory part.
    pub name: String,
    /// The file's length in bytes; `None` for a directory.
    pub len: Option<u64>,
}

/// Access to a disc stored as a folder of files.
///
/// Paths use `/` and are relative to the disc's root, the directory that
/// holds `BDMV` or `VIDEO_TS`; the root itself is the empty string. Every
/// path handed back is built from names an earlier [`list`](Self::list)
/// returned, in the spelling it returned them.
pub trait DiscFolder {
    /// The entries directly inside `dir`.
    ///
    /// # Errors
    ///
    /// Any error reading the directory.
    fn list(&mut self, dir: &str) -> io::Result<Vec<DiscFolderEntry>>;

    /// Reads from `file` at `offset` into `buf`, returning the bytes read;
    /// zero at or past the end of the file.
    ///
    /// # Errors
    ///
    /// Any error reading the file.
    fn read_at(&mut self, file: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
}

/// The folder's files as one seekable source: file `n` occupies
/// `[n * SLOT, n * SLOT + len)`.
pub(super) struct FolderSource<'a> {
    folder: &'a mut dyn DiscFolder,
    /// The path to hand the folder for each slot, and the file's length.
    files: Vec<(String, u64)>,
    position: u64,
}

impl Read for FolderSource<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let Some((path, length)) = usize::try_from(self.position / SLOT)
            .ok()
            .and_then(|slot| self.files.get(slot))
        else {
            return Ok(0);
        };
        let offset = self.position % SLOT;
        let wanted = (bytes.len() as u64).min(length.saturating_sub(offset)) as usize;
        if wanted == 0 {
            return Ok(0);
        }
        // A folder that reports more than it was asked for is not trusted
        // with the position.
        let read = self
            .folder
            .read_at(path, offset, &mut bytes[..wanted])?
            .min(wanted);
        self.position += read as u64;
        Ok(read)
    }
}

impl Seek for FolderSource<'_> {
    fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
        let next = match offset {
            SeekFrom::Start(n) => i128::from(n),
            SeekFrom::Current(n) => i128::from(self.position) + i128::from(n),
            SeekFrom::End(n) => i128::from(self.len()) + i128::from(n),
        };
        self.position = u64::try_from(next)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "seek outside source"))?;
        Ok(self.position)
    }
}

impl MediaSource for FolderSource<'_> {
    fn len(&self) -> u64 {
        self.files.len() as u64 * SLOT
    }
}

fn list(folder: &mut dyn DiscFolder, dir: &str) -> Result<Vec<DiscFolderEntry>, ImageError> {
    let entries = folder.list(dir)?;
    let mut names = 0_usize;
    for entry in &entries {
        names = names.saturating_add(entry.name.len());
        if entries.len() > ENTRY_LIMIT || names > NAME_BUDGET {
            return Err(ImageError::Budget);
        }
        if entry.name.is_empty()
            || entry.name == "."
            || entry.name == ".."
            || entry.name.contains(['/', '\\', '\0'])
        {
            return Err(ImageError::Malformed("invalid disc folder entry name"));
        }
    }
    Ok(entries)
}

/// The directory in `entries` whose name is `name` in any letter case; the
/// first in name order when several differ only by case.
fn directory<'e>(entries: &'e [DiscFolderEntry], name: &str) -> Option<&'e str> {
    entries
        .iter()
        .filter(|entry| entry.len.is_none() && entry.name.eq_ignore_ascii_case(name))
        .map(|entry| entry.name.as_str())
        .min()
}

/// Inventories the folder's disc directories. Only those directories are
/// listed, and no file is read.
pub(super) fn open(folder: &mut dyn DiscFolder) -> Result<(Image, FolderSource<'_>), ImageError> {
    let root = list(folder, "")?;
    let mut inventory = BTreeMap::<String, (String, u64)>::new();
    let mut add = |entries: Vec<DiscFolderEntry>, key: &str, path: &str| {
        for entry in entries {
            let Some(len) = entry.len else { continue };
            if len > SLOT {
                return Err(ImageError::Unsupported(
                    "disc folder file exceeds reader range",
                ));
            }
            let key = format!("{key}/{}", entry.name.to_ascii_uppercase());
            let path = format!("{path}/{}", entry.name);
            // Names that differ only by case: the first in name order stands.
            match inventory.get(&key) {
                Some((kept, _)) if *kept <= path => {}
                _ => {
                    inventory.insert(key, (path, len));
                }
            }
            if inventory.len() > ENTRY_LIMIT {
                return Err(ImageError::Budget);
            }
        }
        Ok(())
    };
    let mut bdmv = None;
    for wanted in DIRECTORIES {
        let (path, parent_key) = match wanted.split_once('/') {
            Some((parent, child)) => {
                let Some(parent_name) = directory(&root, parent) else {
                    continue;
                };
                let listing = match &bdmv {
                    Some(listing) => listing,
                    None => bdmv.insert(list(folder, parent_name)?),
                };
                let Some(child_name) = directory(listing, child) else {
                    continue;
                };
                (format!("{parent_name}/{child_name}"), wanted)
            }
            None => {
                let Some(name) = directory(&root, wanted) else {
                    continue;
                };
                (name.to_string(), wanted)
            }
        };
        let entries = list(folder, &path)?;
        add(entries, parent_key, &path)?;
    }
    // `BDMV/INDEX.BDMV` and `BDMV/MOVIEOBJECT.BDMV` sit beside the directories.
    if let (Some(listing), Some(name)) = (bdmv, directory(&root, "BDMV")) {
        add(listing, "BDMV", name)?;
    }
    let mut files = BTreeMap::new();
    let mut slots = Vec::with_capacity(inventory.len());
    for (key, (path, length)) in inventory {
        let extents = if length == 0 {
            Vec::new()
        } else {
            vec![Extent {
                offset: slots.len() as u64 * SLOT,
                length,
            }]
        };
        files.insert(key, ImageFile { length, extents });
        slots.push((path, length));
    }
    Ok((
        Image {
            filesystem: "folder".into(),
            volume_label: None,
            files,
            bytes_read: 0,
        },
        FolderSource {
            folder,
            files: slots,
            position: 0,
        },
    ))
}
