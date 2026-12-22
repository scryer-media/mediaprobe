//! Bounded random access to files and logical files made of image extents.

use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

pub(crate) trait MediaSource: Read + Seek {
    fn len(&self) -> u64;
    /// Whether a read or seek already failed because a wrapping budget ran out.
    /// Parsers check this so that exhaustion stops enrichment instead of
    /// discarding the tracks they have already parsed.
    fn exhausted(&self) -> bool {
        false
    }
    /// Bytes the source may still read before a wrapping budget refuses the
    /// next read; unbounded when no budget wraps it. Parsers size buffers
    /// with it, through [`read_exact_vec`], so a declared length cannot make
    /// them allocate more than the budget would ever let them fill.
    fn read_allowance(&self) -> u64 {
        u64::MAX
    }
}

impl<T: MediaSource + ?Sized> MediaSource for &mut T {
    fn len(&self) -> u64 {
        (**self).len()
    }
    fn exhausted(&self) -> bool {
        (**self).exhausted()
    }
    fn read_allowance(&self) -> u64 {
        (**self).read_allowance()
    }
}

/// A buffered source may still hand out what it has buffered after the
/// budget beneath it is spent.
impl<R: MediaSource> MediaSource for io::BufReader<R> {
    fn len(&self) -> u64 {
        self.get_ref().len()
    }
    fn exhausted(&self) -> bool {
        self.get_ref().exhausted()
    }
    fn read_allowance(&self) -> u64 {
        self.get_ref()
            .read_allowance()
            .saturating_add(self.buffer().len() as u64)
    }
}

/// Reads exactly `len` bytes into a new buffer, as `read_exact` into a
/// buffer of that size would, without allocating more than the source's
/// [`read_allowance`](MediaSource::read_allowance). When the allowance is
/// smaller than `len`, the allowance is read and the read past it fails
/// exactly as the full-sized read would have: the same bytes and reads are
/// spent and the same error is returned.
pub(crate) fn read_exact_vec<S: MediaSource + ?Sized>(
    source: &mut S,
    len: usize,
) -> io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    read_exact_append(source, &mut buffer, len)?;
    Ok(buffer)
}

/// [`read_exact_vec`] appending to `buffer`. On error `buffer` keeps only
/// what it held before the call.
pub(crate) fn read_exact_append<S: MediaSource + ?Sized>(
    source: &mut S,
    buffer: &mut Vec<u8>,
    len: usize,
) -> io::Result<()> {
    let allowance = source.read_allowance();
    read_exact_append_within(source, buffer, len, allowance)
}

/// [`read_exact_append`] for a reader that passes its reads through to a
/// source whose [`read_allowance`](MediaSource::read_allowance) is
/// `allowance`.
pub(crate) fn read_exact_append_within<R: Read + ?Sized>(
    reader: &mut R,
    buffer: &mut Vec<u8>,
    len: usize,
    allowance: u64,
) -> io::Result<()> {
    let start = buffer.len();
    let allowed = usize::try_from(allowance).map_or(len, |allowance| allowance.min(len));
    buffer.resize(start + allowed, 0);
    let result = reader.read_exact(&mut buffer[start..]).and_then(|()| {
        if allowed == len {
            return Ok(());
        }
        // The budget is now spent, so this read fails the way the rest of
        // the full-sized read would have.
        match reader.read(&mut [0_u8; 1]) {
            Err(error) => Err(error),
            Ok(0) => Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(_) => Err(io::Error::other("media read budget exhausted")),
        }
    });
    if result.is_err() {
        buffer.truncate(start);
    }
    result
}

/// `wanted`, held to what the source may still read, as a buffer capacity:
/// for a reader that fills a buffer only as far as the data goes.
pub(crate) fn budgeted_capacity<S: MediaSource + ?Sized>(source: &S, wanted: u64) -> usize {
    usize::try_from(wanted.min(source.read_allowance())).unwrap_or(usize::MAX)
}

pub(crate) struct FileSource {
    file: std::fs::File,
    length: u64,
    metadata: std::fs::Metadata,
}

impl FileSource {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let file = std::fs::File::open(path)?;
        let metadata = file.metadata()?;
        let length = metadata.len();
        Ok(Self {
            file,
            length,
            metadata,
        })
    }

    pub(crate) fn unchanged(&self, path: &Path) -> io::Result<bool> {
        fn same(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if a.dev() != b.dev() || a.ino() != b.ino() {
                    return false;
                }
            }
            a.len() == b.len() && a.modified().ok() == b.modified().ok()
        }
        Ok(same(&self.metadata, &self.file.metadata()?)
            && same(&self.metadata, &std::fs::metadata(path)?))
    }
}

impl Read for FileSource {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.file.read(bytes)
    }
}
impl Seek for FileSource {
    fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
        self.file.seek(offset)
    }
}
impl MediaSource for FileSource {
    fn len(&self) -> u64 {
        self.length
    }
}
impl<T: AsRef<[u8]>> MediaSource for io::Cursor<T> {
    fn len(&self) -> u64 {
        self.get_ref().as_ref().len() as u64
    }
}

/// Any reader the public entry point accepts, behind one non-generic type so
/// that the parsers are compiled once rather than per caller's reader.
pub(crate) trait ReadSeek: Read + Seek {}
impl<T: Read + Seek + ?Sized> ReadSeek for T {}

/// A caller's reader with the length learned before probing began.
pub(crate) struct SizedReader<'a> {
    inner: &'a mut dyn ReadSeek,
    length: u64,
}

impl<'a> SizedReader<'a> {
    pub(crate) fn new(inner: &'a mut dyn ReadSeek, length: u64) -> Self {
        Self { inner, length }
    }
}

impl Read for SizedReader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.inner.read(bytes)
    }
}
impl Seek for SizedReader<'_> {
    fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
        self.inner.seek(offset)
    }
}
impl MediaSource for SizedReader<'_> {
    fn len(&self) -> u64 {
        self.length
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Extent {
    pub offset: u64,
    pub length: u64,
}

/// Validated logical-to-physical offsets that can share one device reader.
pub(crate) struct ExtentMap {
    extents: Vec<Extent>,
    starts: Vec<u64>,
    length: u64,
}

impl ExtentMap {
    pub(crate) fn new(source_len: u64, extents: Vec<Extent>) -> io::Result<Self> {
        if extents.len() > 65_536 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "extent count exceeds budget",
            ));
        }
        let mut length = 0_u64;
        let mut starts = Vec::with_capacity(extents.len());
        for extent in &extents {
            if extent.length == 0
                || extent
                    .offset
                    .checked_add(extent.length)
                    .is_none_or(|end| end > source_len)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "extent outside source",
                ));
            }
            starts.push(length);
            length = length.checked_add(extent.length).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "logical file length overflow")
            })?;
        }
        Ok(Self {
            extents,
            starts,
            length,
        })
    }

    pub(crate) fn len(&self) -> u64 {
        self.length
    }

    pub(crate) fn read_at<R: Read + Seek + ?Sized>(
        &self,
        source: &mut R,
        position: u64,
        bytes: &mut [u8],
    ) -> io::Result<usize> {
        if position >= self.length || bytes.is_empty() {
            return Ok(0);
        }
        let index = self.starts.partition_point(|start| *start <= position) - 1;
        let extent = self.extents[index];
        let within = position - self.starts[index];
        let count = (extent.length - within).min(bytes.len() as u64) as usize;
        source.seek(SeekFrom::Start(extent.offset + within))?;
        source.read(&mut bytes[..count])
    }
}

pub(crate) struct ExtentSource<'a> {
    source: &'a mut dyn MediaSource,
    map: ExtentMap,
    position: u64,
}

impl<'a> ExtentSource<'a> {
    pub(crate) fn new(source: &'a mut dyn MediaSource, extents: Vec<Extent>) -> io::Result<Self> {
        Ok(Self {
            map: ExtentMap::new(source.len(), extents)?,
            source,
            position: 0,
        })
    }
}

impl Read for ExtentSource<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let read = self.map.read_at(self.source, self.position, bytes)?;
        self.position += read as u64;
        Ok(read)
    }
}
impl Seek for ExtentSource<'_> {
    fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
        let next = match offset {
            SeekFrom::Start(n) => i128::from(n),
            SeekFrom::Current(n) => i128::from(self.position) + i128::from(n),
            SeekFrom::End(n) => i128::from(self.map.len()) + i128::from(n),
        };
        self.position = u64::try_from(next).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek outside addressable source",
            )
        })?;
        Ok(self.position)
    }
}
impl MediaSource for ExtentSource<'_> {
    fn len(&self) -> u64 {
        self.map.len()
    }
    fn read_allowance(&self) -> u64 {
        self.source.read_allowance()
    }
}

pub(crate) struct BoundedSource<R> {
    inner: R,
    remaining: u64,
    remaining_operations: Option<u64>,
    pub(crate) bytes_read: u64,
    pub(crate) seeks: u64,
    pub(crate) exhausted: bool,
}
impl<R> BoundedSource<R> {
    pub(crate) fn get_ref(&self) -> &R {
        &self.inner
    }
    pub(crate) fn new(inner: R, budget: u64) -> Self {
        Self {
            inner,
            remaining: budget,
            remaining_operations: None,
            bytes_read: 0,
            seeks: 0,
            exhausted: false,
        }
    }

    /// Limit underlying read/seek calls as well as bytes, for latency-sensitive probes.
    pub(crate) fn with_io_limit(mut self, operations: u64) -> Self {
        self.remaining_operations = Some(operations);
        self
    }

    fn spend_operation(&mut self) -> io::Result<()> {
        if let Some(remaining) = &mut self.remaining_operations {
            if *remaining == 0 {
                self.exhausted = true;
                return Err(io::Error::other("media I/O operation budget exhausted"));
            }
            *remaining -= 1;
        }
        Ok(())
    }
}
impl<R: Read> Read for BoundedSource<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            self.exhausted = true;
            return Err(io::Error::other("media read budget exhausted"));
        }
        self.spend_operation()?;
        let count = self.remaining.min(bytes.len() as u64) as usize;
        let read = self.inner.read(&mut bytes[..count])?;
        self.remaining -= read as u64;
        self.bytes_read += read as u64;
        Ok(read)
    }
}
impl<R: Seek> Seek for BoundedSource<R> {
    fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
        self.spend_operation()?;
        self.seeks += 1;
        self.inner.seek(offset)
    }
}
impl<R: MediaSource> MediaSource for BoundedSource<R> {
    fn len(&self) -> u64 {
        self.inner.len()
    }
    fn exhausted(&self) -> bool {
        self.exhausted
    }
    fn read_allowance(&self) -> u64 {
        self.remaining.min(self.inner.read_allowance())
    }
}

/// Byte budget for bounded payload probing.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProbeBudget {
    remaining: u64,
}

impl ProbeBudget {
    pub(crate) fn new(limit: u64) -> Self {
        Self { remaining: limit }
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.remaining == 0
    }

    pub(crate) fn consume(&mut self, amount: usize) -> usize {
        let taken = amount.min(self.remaining as usize);
        self.remaining -= taken as u64;
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_and_seeks_across_noncontiguous_extents() {
        let mut input = io::Cursor::new(b"abcdefghi".to_vec());
        let mut source = ExtentSource::new(
            &mut input,
            vec![
                Extent {
                    offset: 6,
                    length: 3,
                },
                Extent {
                    offset: 0,
                    length: 2,
                },
            ],
        )
        .unwrap();
        let mut output = Vec::new();
        source.read_to_end(&mut output).unwrap();
        assert_eq!(output, b"ghiab");
        source.seek(SeekFrom::End(-3)).unwrap();
        let mut tail = [0; 3];
        source.read_exact(&mut tail).unwrap();
        assert_eq!(&tail, b"iab");
        assert!(source.seek(SeekFrom::Current(-100)).is_err());
    }
    #[test]
    fn operation_budget_stops_tiny_reads_and_seeks_before_touching_source() {
        let mut source =
            BoundedSource::new(io::Cursor::new(vec![0; 100]), 1_000_000).with_io_limit(3);
        source.read_exact(&mut [0]).unwrap();
        source.seek(SeekFrom::Start(10)).unwrap();
        source.read_exact(&mut [0]).unwrap();
        assert!(!source.exhausted);
        assert!(source.seek(SeekFrom::Start(50)).is_err());
        assert!(source.read(&mut [0]).is_err());
        assert_eq!(source.get_ref().position(), 11);
        assert_eq!(source.bytes_read, 2);
        assert_eq!(source.seeks, 1);
        assert!(source.exhausted);
    }

    #[test]
    fn validates_extents_and_limits_physical_reads() {
        let mut input = io::Cursor::new(vec![0; 8]);
        assert!(
            ExtentSource::new(
                &mut input,
                vec![Extent {
                    offset: u64::MAX,
                    length: 2
                }]
            )
            .is_err()
        );
        let mut bounded = BoundedSource::new(input, 3);
        assert!(bounded.read_exact(&mut [0; 4]).is_err());
        assert_eq!(bounded.bytes_read, 3);
        assert!(bounded.exhausted);
    }

    #[test]
    fn source_snapshot_rejects_replacement_even_with_equal_size() {
        struct Directory(std::path::PathBuf);
        impl Drop for Directory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let directory = Directory(std::env::temp_dir().join(format!(
            "mediaprobe-source-snapshot-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        )));
        std::fs::create_dir(&directory.0).unwrap();
        let path = directory.0.join("source");
        std::fs::write(&path, b"original").unwrap();
        let source = FileSource::open(&path).unwrap();
        assert!(source.unchanged(&path).unwrap());
        let replacement = directory.0.join("replacement");
        std::fs::write(&replacement, b"replaced").unwrap();
        // Without a file identity to compare, only the modification time
        // tells an equal-sized replacement apart, and two writes this close
        // together can share one clock tick.
        #[cfg(not(unix))]
        std::fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
            .unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert!(!source.unchanged(&path).unwrap());
    }

    #[test]
    fn budgeted_reads_match_a_full_sized_read() {
        let data = (0..64_u8).collect::<Vec<_>>();
        for file_len in [0, 1, 7, 16, 64] {
            for budget in [0, 1, 5, 16, 40, 100] {
                for io_limit in [0, 1, 2, 8] {
                    for len in [0, 1, 6, 16, 50, 64, usize::MAX] {
                        let case = (file_len, budget, io_limit, len);
                        let source = || {
                            io::BufReader::with_capacity(
                                4,
                                BoundedSource::new(
                                    io::Cursor::new(data[..file_len].to_vec()),
                                    budget,
                                )
                                .with_io_limit(io_limit),
                            )
                        };
                        let mut bounded = source();
                        let bounded_result = read_exact_vec(&mut bounded, len);
                        if len == usize::MAX {
                            // Far beyond any budget here: it fails without
                            // allocating the declared length.
                            assert!(bounded_result.is_err(), "{case:?}");
                            continue;
                        }
                        let mut full = source();
                        let mut buffer = vec![0; len];
                        let full_result = full.read_exact(&mut buffer).map(|()| buffer);
                        match (&full_result, &bounded_result) {
                            (Ok(a), Ok(b)) => assert_eq!(a, b, "{case:?}"),
                            (Err(a), Err(b)) => {
                                assert_eq!(a.kind(), b.kind(), "{case:?}");
                                assert_eq!(a.to_string(), b.to_string(), "{case:?}");
                            }
                            _ => panic!("{case:?}: {full_result:?} vs {bounded_result:?}"),
                        }
                        let (full, bounded) = (full.get_ref(), bounded.get_ref());
                        assert_eq!(full.bytes_read, bounded.bytes_read, "{case:?}");
                        assert_eq!(full.seeks, bounded.seeks, "{case:?}");
                        assert_eq!(full.exhausted, bounded.exhausted, "{case:?}");
                        assert_eq!(
                            full.get_ref().position(),
                            bounded.get_ref().position(),
                            "{case:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn budgeted_reads_allocate_within_the_allowance() {
        let mut source = BoundedSource::new(io::Cursor::new(vec![7; 32]), 4);
        assert_eq!(source.read_allowance(), 4);
        assert_eq!(budgeted_capacity(&source, 100), 4);
        let mut buffer = vec![1, 2];
        assert!(read_exact_append(&mut source, &mut buffer, 1 << 30).is_err());
        assert_eq!(buffer, [1, 2]);
        assert!(source.exhausted);
        assert_eq!(source.bytes_read, 4);
        let mut source = BoundedSource::new(io::Cursor::new(vec![7; 32]), 4);
        read_exact_append(&mut source, &mut buffer, 3).unwrap();
        assert_eq!(buffer, [1, 2, 7, 7, 7]);
        assert_eq!(budgeted_capacity(&source, 100), 1);
        assert_eq!(io::Cursor::new(vec![0; 4]).read_allowance(), u64::MAX);
    }

    #[test]
    fn probe_budget_clamps_consumption() {
        let mut budget = ProbeBudget::new(5);
        assert_eq!(budget.consume(3), 3);
        assert_eq!(budget.consume(8), 2);
        assert!(budget.exhausted());
    }
}
