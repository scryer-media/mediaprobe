//! Inventory and random access over one open disc.

use super::image::{self, ImageError};
use crate::source::{BoundedSource, ExtentMap, SizedReader};
use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom};

/// Read-only access to the files on an ISO9660 or UDF image or device.
///
/// The inventory is built once. File data stays on the source until requested.
/// Keep the same medium inserted for the lifetime of the reader.
pub struct DiscReader<R> {
    reader: R,
    files: BTreeMap<String, ExtentMap>,
    volume_label: Option<String>,
}

impl<R: Read + Seek> DiscReader<R> {
    /// Read the filesystem using the medium's capacity in bytes. Supply the
    /// drive's capacity even if file metadata reports a length of zero. Passing
    /// zero instead asks the reader for the length with `SeekFrom::End(0)`.
    ///
    /// # Errors
    ///
    /// Propagates I/O failures. Unsupported filesystems and malformed metadata
    /// return [`io::ErrorKind::Unsupported`] and [`io::ErrorKind::InvalidData`].
    /// [`io::ErrorKind::FileTooLarge`] indicates an inventory limit, including
    /// 256 MiB of metadata or 262,144 read and seek operations.
    pub fn open(mut reader: R, length: u64) -> io::Result<Self> {
        let length = if length == 0 {
            reader.seek(SeekFrom::End(0))?
        } else {
            length
        };
        let source = SizedReader::new(&mut reader, length);
        let mut source = BoundedSource::new(source, image::INVENTORY_BUDGET).with_io_limit(262_144);
        let image = image::open_inventory(&mut source);
        if source.exhausted {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let image = image.map_err(|error| match error {
            ImageError::Io(error) => error,
            ImageError::Unsupported(message) => io::Error::new(io::ErrorKind::Unsupported, message),
            ImageError::Malformed(message) => io::Error::new(io::ErrorKind::InvalidData, message),
            ImageError::Budget => io::ErrorKind::FileTooLarge.into(),
        })?;
        let mut files = BTreeMap::new();
        for (path, file) in image.files {
            let map = ExtentMap::new(length, file.extents)?;
            if map.len() != file.length {
                return Err(io::ErrorKind::InvalidData.into());
            }
            files.insert(path, map);
        }
        Ok(Self {
            reader,
            files,
            volume_label: image.volume_label,
        })
    }

    /// The volume's label, when present.
    pub fn volume_label(&self) -> Option<&str> {
        self.volume_label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty() && !label.contains(char::is_control))
    }

    /// Regular files in path order, with lengths in bytes. Paths are relative
    /// to the disc root, use `/`, and have ASCII letters folded to upper case.
    /// Names come from the medium and are not validated for host filesystem use.
    pub fn files(&self) -> impl ExactSizeIterator<Item = (&str, u64)> {
        self.files
            .iter()
            .map(|(path, map)| (path.as_str(), map.len()))
    }

    /// Read from a path returned by [`Self::files`]. Returns zero at or beyond
    /// EOF. A read may stop at a fragment boundary or on a short device read.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::NotFound`] for unlisted paths and propagates
    /// seek and read failures, including premature end of the underlying medium.
    pub fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let file = self.files.get(path).ok_or(io::ErrorKind::NotFound)?;
        let read = file.read_at(&mut self.reader, offset, buf)?;
        if read == 0 && !buf.is_empty() && offset < file.len() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(read)
    }
}
