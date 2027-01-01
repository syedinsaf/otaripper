// Factory image extraction: handles Google Pixel factory ZIPs where partition
// images live inside a nested `image-*.zip` rather than a `payload.bin`.
//
// Design:
// - Detection scans the outer ZIP central directory for an `image-*.zip` entry.
// - STORED nested ZIPs are read in place from the outer file. DEFLATED nested
//   ZIPs are decompressed once to a temp file.
// - `FactoryInput` holds the *source* of the nested archive (a shared mmap of
//   the outer file's byte range, or a temp file path), NOT a single open
//   archive. Each rayon worker opens its own independent `ZipArchive` over
//   that source, so extraction is genuinely parallel with no shared mutable
//   state. The mmap is created once and shared via `Arc`; workers only parse
//   the nested central directory.
// - Output-dir creation, folder summary, and auto-open reuse `extractor.rs`.
// - The sanity all-zero check uses the shared SIMD zero detector.

use anyhow::{Context, Result, bail, ensure};
use indicatif::{ProgressBar, ProgressStyle};
use memmap2::{Mmap, MmapOptions};
use rayon::prelude::*;
use rayon::{ThreadPool, ThreadPoolBuilder};
use ring::digest::{Context as DigestContext, SHA256};
use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tempfile::NamedTempFile;
use zip::CompressionMethod;
use zip::ZipArchive;

use super::extractor::Extractor;
use super::simd::{CpuSimd, is_all_zero_with_simd};

/// Read/write buffer size for streaming images.
const STREAM_BUFFER: usize = 1024 * 1024;

thread_local! {
    /// 1 MiB stream buffer reused across images by `extract_one`, so neither
    /// the sequential loop nor rayon workers re-allocate (and re-zero) a fresh
    /// buffer per image.
    static STREAM_BUFFER_TL: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Total extracted bytes below which parallel extraction is not worth the
/// rayon pool startup cost. Measured: 3 small images (13 MiB) extract faster
/// sequentially than in parallel because pool spawn dominates.
const PARALLEL_MIN_TOTAL_BYTES: u64 = 32 * 1024 * 1024;

/// Sliding read-ahead window for the remote nested archive reader. Sized to
/// the 1 MiB stream buffer so a single HTTP round trip feeds a full read plus
/// a little slack, without over-fetching the nested central directory scan
/// (which reads only a few KiB but would otherwise pull a multi-MiB window).
#[cfg(feature = "remote")]
const REMOTE_MISS_CACHE_SIZE: u64 = 1024 * 1024;

/// Upper bound on how many trailing bytes of a nested remote ZIP are fetched
/// to collect its image list. A factory image ZIP central directory is a few
/// KiB; 1 MiB leaves generous room for ZIP64 extras and archive comments
/// while keeping the collection pass to a single small Range request.
#[cfg(feature = "remote")]
const REMOTE_TAIL_SCAN_SIZE: u64 = 1024 * 1024;

/// Collected SHA-256 hashes, one per extracted image.
type HashSink = Arc<Mutex<Vec<(String, String)>>>;
/// Collected per-image timing stats.
type StatsSink = Arc<Mutex<Vec<(String, u64, u128)>>>;

/// Shared per-run state passed to each extraction worker.
struct ExtractCtx<'a> {
    cmd: &'a super::Cmd,
    out_dir: &'a Path,
    simd: CpuSimd,
    hashes: &'a HashSink,
    stats: &'a StatsSink,
    cancelled: &'a AtomicBool,
}

/// Combined `Read + Seek + Send` trait so it can be used as a single trait
/// object (Rust does not allow mixing non-auto traits with auto traits in a
/// `dyn` directly).
pub(super) trait ReadSeekSend: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeekSend for T {}

/// A boxed reader that is readable, seekable, and Send, for per-worker nested
/// archive access.
pub(super) type BoxedReader = Box<dyn ReadSeekSend>;

/// A `Read + Seek` view over an entire memory mapping. `Mmap` itself does not
/// implement `Read`/`Seek`, so this thin adapter exists to feed mappings into
/// [`WindowReader`]; reads go through the mapping's slice without copying.
struct MmapView {
    mmap: Arc<Mmap>,
    pos: usize,
}

impl Read for MmapView {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let max = buf.len().min(self.mmap.len() - self.pos);
        buf[..max].copy_from_slice(&self.mmap[self.pos..self.pos + max]);
        self.pos += max;
        Ok(max)
    }
}

impl Seek for MmapView {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let len = self.mmap.len() as i128;
        let new_pos = match pos {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(p) => len + p as i128,
            SeekFrom::Current(p) => self.pos as i128 + p as i128,
        };
        if new_pos < 0 || new_pos > len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "seek out of bounds in mapping",
            ));
        }
        self.pos = new_pos as usize;
        Ok(new_pos as u64)
    }
}

/// A windowed reader: presents bytes `[base, base + len)` of an inner
/// `Read + Seek` stream as a standalone stream whose position `0` is `base`.
/// This is the single windowing adapter for nested-archive access over
/// streams that are already positionable:
///
/// - STORED nested ZIPs read in place: inner is an [`MmapView`] over the
///   shared mapping, `base` is the entry's data offset within it.
/// - Whole-file bare archives: inner is an [`MmapView`], `base` is 0.
/// - Remote nested archives: inner is a `CachingHttpReader`, `base` is the
///   nested entry's offset in the remote file.
///
/// (The remote *tail scan* is not a window over a stream — it translates
/// nested-archive-relative positions onto a small buffer — so it keeps its
/// own [`TailView`] adapter.)
struct WindowReader<R> {
    inner: R,
    /// Inner-stream position corresponding to window position 0.
    base: u64,
    /// Window length in bytes.
    len: u64,
    /// Current position relative to the window start.
    pos: u64,
}

impl<R: Read + Seek> WindowReader<R> {
    fn new(mut inner: R, base: u64, len: u64) -> std::io::Result<Self> {
        // Defensive: position the inner stream at the window start so callers
        // that forget to seek still read the correct bytes.
        inner.seek(SeekFrom::Start(base))?;
        Ok(Self {
            inner,
            base,
            len,
            pos: 0,
        })
    }

    fn resolve(&self, pos: SeekFrom) -> std::io::Result<u64> {
        let new_pos = match pos {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(p) => self.len as i128 + p as i128,
            SeekFrom::Current(p) => self.pos as i128 + p as i128,
        };
        if new_pos < 0 || new_pos > self.len as i128 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "seek out of bounds for nested archive window",
            ));
        }
        Ok(new_pos as u64)
    }
}

impl<R: Read + Seek> Read for WindowReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let max = buf.len().min((self.len - self.pos) as usize);
        let n = self.inner.read(&mut buf[..max])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for WindowReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let new_pos = self.resolve(pos)?;
        self.pos = new_pos;
        self.inner.seek(SeekFrom::Start(self.base + self.pos))?;
        Ok(self.pos)
    }
}

/// A position-mapping view over the tail bytes of a nested remote ZIP.
///
/// Unlike [`WindowReader`], this is not a window over a stream: the nested
/// archive's EOCD stores its central-directory offset relative to the
/// *nested* archive's first byte, but this buffer only covers the tail. The
/// stream position is therefore nested-archive-relative, and buffer index
/// `i` corresponds to nested position `shift + i`. Keeping this translation
/// separate is deliberate — an additive window cannot express it.
#[cfg(feature = "remote")]
struct TailView {
    buf: Vec<u8>,
    /// Nested-archive position of `buf[0]`.
    shift: u64,
    pos: u64,
}

#[cfg(feature = "remote")]
impl Read for TailView {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos < self.shift {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "read before nested archive tail window",
            ));
        }
        let off = (self.pos - self.shift) as usize;
        let max = buf.len().min(self.buf.len() - off);
        buf[..max].copy_from_slice(&self.buf[off..off + max]);
        self.pos += max as u64;
        Ok(max)
    }
}

#[cfg(feature = "remote")]
impl Seek for TailView {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let new_pos = match pos {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(p) => self.buf.len() as i128 + self.shift as i128 + p as i128,
            SeekFrom::Current(p) => self.pos as i128 + p as i128,
        };
        if new_pos < 0 || new_pos > (self.shift + self.buf.len() as u64) as i128 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "seek outside nested archive tail window",
            ));
        }
        self.pos = new_pos as u64;
        Ok(self.pos)
    }
}

/// A `.img` entry inside the nested factory archive.
#[derive(Debug, Clone)]
pub(super) struct ImageEntry {
    name: String,
    size: u64,
    index: usize,
}

/// Where the nested factory archive's bytes live, so each worker can open its
/// own independent reader.
pub(super) enum NestedSource {
    /// STORED nested ZIP: a memory-mapped byte range of the outer file, mapped
    /// exactly over the nested entry's bytes. Readers start at `data_start`
    /// within it. Shared by all workers via `Arc`.
    StoredRange {
        mmap: Arc<Mmap>,
        data_start: usize,
        size: usize,
    },
    /// The input file *is* the factory archive itself (a bare inner
    /// `image-*.zip` with raw `.img` entries and no `payload.bin`). Workers
    /// memory-map the whole file and open it directly.
    WholeFile { mmap: Arc<Mmap> },
    /// DEFLATED nested ZIP: decompressed once to this temp file. Workers open
    /// it directly. The `NamedTempFile` is held (not leaked) so the temp file
    /// is deleted when the source is dropped, including on error paths.
    TempFile { file: NamedTempFile },
    /// Remote factory ZIP: the nested archive's bytes are fetched over HTTP
    /// Range requests. Workers each open their own reader with a large
    /// sliding read-ahead cache, so parallel workers saturate bandwidth
    /// instead of serializing reads through one cache.
    #[cfg(feature = "remote")]
    Remote {
        url: String,
        client: reqwest::blocking::Client,
        data_start: u64,
        size: u64,
    },
    /// The remote input file *is* the factory archive itself (a bare inner
    /// `image-*.zip`). Workers each open their own full-range HTTP reader.
    #[cfg(feature = "remote")]
    RemoteWholeFile {
        url: String,
        client: reqwest::blocking::Client,
        size: u64,
    },
}

/// The nested factory archive source plus its collected image list. Each
/// worker opens its own reader over `source`; `images` avoids a second open.
pub(crate) struct FactoryInput {
    pub(crate) nested_name: String,
    pub(super) source: NestedSource,
    pub(super) images: Vec<ImageEntry>,
    /// Pre-opened archive for the sequential (small payload) path, so the
    /// nested archive is not reopened. `None` when the parallel path will be
    /// used (each worker opens its own reader).
    pub(super) preopened: Option<ZipArchive<BoxedReader>>,
}

/// Build a rayon pool honoring `-t`/`--threads`. `None` or `0` uses rayon's
/// global pool (all logical CPUs); `1..=256` builds a dedicated pool with
/// exactly that many workers, matching the payload path's `get_threadpool`.
/// Counts outside `1..=256` are rejected, mirroring the payload path's check.
fn build_thread_pool(threads: Option<usize>) -> Result<Option<ThreadPool>> {
    if let Some(t) = threads
        && t != 0
        && !(1..=256).contains(&t)
    {
        bail!(
            "Thread count {t} is out of range.\n\
             Valid range: 1–256\n\
             Hint: Use 0 or leave -t unset to auto-detect (recommended).",
        );
    }
    let Some(t) = threads.filter(|&t| t > 0) else {
        return Ok(None);
    };
    let pool = ThreadPoolBuilder::new()
        .num_threads(t)
        .build()
        .with_context(|| format!("unable to start thread pool with {t} worker(s)"))?;
    Ok(Some(pool))
}

/// Strip a single trailing `.img` suffix (case-insensitive), for `-p` name
/// matching. Unlike `trim_end_matches`, this never collapses repeated suffixes
/// such as `boot.img.img` into `boot`.
fn strip_img_suffix(name: &str) -> &str {
    if name.len() >= 4 && name[name.len() - 4..].eq_ignore_ascii_case(".img") {
        &name[..name.len() - 4]
    } else {
        name
    }
}

/// Case-insensitive basename of a ZIP entry path.
fn entry_base(name: &str) -> String {
    name.rsplit('/').next().unwrap_or(name).to_string()
}

/// True if `base` is a candidate nested factory archive name. Filters out
/// macOS resource forks (`__MACOSX/`, `._*`) and `META-INF` metadata, which
/// are never factory image archives.
fn is_factory_candidate(base: &str) -> bool {
    let lower = base.to_ascii_lowercase();
    !lower.starts_with("._")
        && !lower.starts_with("meta-inf")
        && !lower.starts_with("__macosx")
        && lower.ends_with(".zip")
}

/// Collect `.img` entries from an open nested archive, tolerating unreadable
/// entries (skipped rather than aborting detection). Returns `None` only if
/// the archive itself could not be opened.
fn collect_nested_images(archive: &mut ZipArchive<BoxedReader>) -> Option<Vec<ImageEntry>> {
    collect_images_from(archive)
}

/// Shared image-collection logic: scan an open archive's central directory for
/// `.img` entries, skipping unreadable entries and macOS resource forks.
fn collect_images_from<R: Read + Seek>(archive: &mut ZipArchive<R>) -> Option<Vec<ImageEntry>> {
    let mut images = Vec::new();
    for i in 0..archive.len() {
        // by_index_data reads only the central directory, so one corrupt local
        // header or entry name cannot abort detection of the whole archive.
        let Ok(entry) = archive.by_index_data(i) else {
            continue;
        };
        let Ok(full) = entry.name() else {
            continue;
        };
        let full = full.to_ascii_lowercase();
        let base = entry_base(&full);
        // Skip macOS resource forks (`__MACOSX/`, `._*`), which are never real
        // images.
        if !full.starts_with("__macosx/") && !base.starts_with("._") && base.ends_with(".img") {
            images.push(ImageEntry {
                name: base,
                size: entry.size(),
                index: i,
            });
        }
    }
    images.sort_by(|a, b| a.name.cmp(&b.name));
    Some(images)
}

/// Open an independent reader over the nested archive source for one worker.
fn open_nested(source: &NestedSource) -> Result<ZipArchive<BoxedReader>> {
    match source {
        NestedSource::StoredRange {
            mmap,
            data_start,
            size,
        } => {
            // The mapping covers exactly the nested entry's bytes; the
            // reader starts at the entry's data_start within it.
            let view = MmapView {
                mmap: Arc::clone(mmap),
                pos: 0,
            };
            let range = WindowReader::new(view, *data_start as u64, *size as u64)
                .context("failed to open nested factory ZIP window")?;
            Ok(ZipArchive::new(Box::new(range) as BoxedReader)?)
        }
        NestedSource::WholeFile { mmap } => {
            // The input file is the factory archive; map it whole and read
            // from offset 0.
            let view = MmapView {
                mmap: Arc::clone(mmap),
                pos: 0,
            };
            let range = WindowReader::new(view, 0, mmap.len() as u64)
                .context("failed to open factory image archive window")?;
            Ok(ZipArchive::new(Box::new(range) as BoxedReader)?)
        }
        NestedSource::TempFile { file } => {
            let f = file
                .reopen()
                .context("failed to reopen nested factory ZIP temp file")?;
            Ok(ZipArchive::new(
                Box::new(BufReader::with_capacity(256 * 1024, f)) as BoxedReader,
            )?)
        }
        #[cfg(feature = "remote")]
        NestedSource::RemoteWholeFile { url, client, size } => {
            // The remote input file is the factory archive; each worker opens
            // its own full-range reader over the whole file.
            let hidden = ProgressBar::hidden();
            let mut reader = crate::remote::CachingHttpReader::new(client.clone(), url, &hidden)
                .context("failed to open remote factory archive")?;
            reader.set_miss_cache_size(REMOTE_MISS_CACHE_SIZE);
            let range = WindowReader::new(reader, 0, *size)
                .context("failed to seek remote factory archive")?;
            Ok(ZipArchive::new(Box::new(range) as BoxedReader)?)
        }
        #[cfg(feature = "remote")]
        NestedSource::Remote {
            url,
            client,
            data_start,
            size,
        } => {
            // Each worker gets its own HTTP reader with a sliding read-ahead
            // sized to the 1 MiB stream buffer, so parallel workers stream
            // concurrently without over-fetching the nested central directory.
            let hidden = ProgressBar::hidden();
            let mut reader = crate::remote::CachingHttpReader::new(client.clone(), url, &hidden)
                .context("failed to open remote nested factory archive")?;
            reader.set_miss_cache_size(REMOTE_MISS_CACHE_SIZE);
            let range = WindowReader::new(reader, *data_start, *size)
                .context("failed to seek nested remote factory archive")?;
            Ok(ZipArchive::new(Box::new(range) as BoxedReader)?)
        }
    }
}

/// Treat the input file itself as a factory archive when it is a bare inner
/// `image-*.zip` (raw `.img` entries, no `payload.bin`). This covers the case
/// where a user has already extracted the factory ZIP and points the tool
/// directly at the nested archive. Returns `None` if the archive holds no
/// `.img` entries (so a non-factory ZIP still falls through to the payload
/// path).
pub(crate) fn try_open_self(file: &File) -> Result<Option<FactoryInput>> {
    // Re-open the file via a fresh mmap reader for collection, so the
    // caller's borrowed archive does not need to be consumed here.
    let len = file.metadata()?.len() as usize;
    // SAFETY: read-only mapping of the input file opened for reading; the
    // mapping lives as long as the Arc inside NestedSource.
    let mmap = unsafe { MmapOptions::new().len(len).map(file) }
        .context("failed to mmap factory image archive")?;
    let mmap = Arc::new(mmap);

    // Collect images by opening a fresh reader over the mapping. MmapView
    // owns an Arc clone, so the borrow ends when `probe` drops and `mmap` can
    // still move into the source below.
    let images = {
        let view = MmapView {
            mmap: Arc::clone(&mmap),
            pos: 0,
        };
        let range = WindowReader::new(view, 0, len as u64)?;
        let mut probe = ZipArchive::new(Box::new(range) as BoxedReader)?;
        match collect_images_from(&mut probe) {
            Some(imgs) if !imgs.is_empty() => imgs,
            _ => return Ok(None),
        }
    };

    let total: u64 = images.iter().map(|i| i.size).sum();
    let source = NestedSource::WholeFile { mmap };
    let preopened = if total < PARALLEL_MIN_TOTAL_BYTES {
        open_nested(&source).ok()
    } else {
        None
    };
    Ok(Some(FactoryInput {
        nested_name: "<input file>".to_string(),
        source,
        images,
        preopened,
    }))
}

/// A nested-archive candidate found in an outer ZIP: entry index, uncompressed
/// size, compression method, and lowercased base name.
type Candidate = (usize, u64, CompressionMethod, String);

/// Scan an outer archive's central directory for nested factory image ZIPs.
/// First pass looks for `image-*.zip`; if nothing matches, a second pass
/// accepts any nested `.zip` whose base name looks like a factory archive
/// (real factory packages sometimes nest the image ZIP under a directory,
/// for example `factory/image-<build>.zip`). Results are sorted STORED-first
/// (in-place, mmap-able), then largest, then by name. Unreadable or corrupt
/// entries are skipped rather than aborting the whole scan.
fn find_nested_candidates<R: Read + Seek>(outer_archive: &mut ZipArchive<R>) -> Vec<Candidate> {
    let mut candidates: Vec<Candidate> = Vec::new();
    for i in 0..outer_archive.len() {
        // by_index_data reads only the central directory; skip entries whose
        // metadata cannot be read instead of aborting the whole scan.
        let Ok(entry) = outer_archive.by_index_data(i) else {
            continue;
        };
        let Ok(full) = entry.name() else {
            continue;
        };
        let base = entry_base(&full);
        if base.starts_with("image-") && base.ends_with(".zip") {
            candidates.push((i, entry.size(), entry.compression(), base));
        }
    }
    if candidates.is_empty() {
        for i in 0..outer_archive.len() {
            let Ok(entry) = outer_archive.by_index_data(i) else {
                continue;
            };
            let Ok(full) = entry.name() else {
                continue;
            };
            let base = entry_base(&full);
            if is_factory_candidate(&base) {
                candidates.push((i, entry.size(), entry.compression(), base));
            }
        }
    }
    // Prefer STORED (in-place, mmap-able), then larger, then name order.
    candidates.sort_by(|a, b| {
        matches!(b.2, CompressionMethod::Stored)
            .cmp(&matches!(a.2, CompressionMethod::Stored))
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.3.cmp(&b.3))
    });
    candidates
}

/// Scan the outer archive for a nested `image-*.zip` and, if found, build a
/// `FactoryInput`. Returns `None` if no factory image archive is present.
///
/// Detection is tolerant: unreadable or corrupt entries in the outer archive
/// are skipped rather than aborting, so one bad directory entry cannot hide a
/// valid factory archive. Extraction itself remains strict (see `extract_one`).
pub(crate) fn try_open(
    outer_file: &File,
    outer_archive: &mut ZipArchive<impl Read + Seek>,
) -> Result<Option<FactoryInput>> {
    let candidates = find_nested_candidates(outer_archive);
    if candidates.is_empty() {
        return Ok(None);
    }

    let outer_len = outer_file.metadata()?.len();

    for (index, size, compression, name) in candidates {
        let source = if compression == CompressionMethod::Stored {
            let entry = outer_archive.by_index(index)?;
            let Some(data_start) = entry.data_start() else {
                continue;
            };
            let end = data_start.saturating_add(size);
            ensure!(
                end <= outer_len,
                "nested factory ZIP extends beyond the outer file"
            );
            // Map exactly the nested entry's bytes. memmap2 handles unaligned
            // offsets internally, so data_start need not be page-aligned.
            // Mapping the precise range avoids mapping (and scanning) any
            // bytes outside the nested archive.
            // SAFETY: outer_file is the read-only input archive opened by the
            // caller; mapping it read-only is sound. data_start + size <=
            // outer_len was checked above, so the range is in bounds.
            let mmap = unsafe {
                MmapOptions::new()
                    .offset(data_start)
                    .len(size as usize)
                    .map(outer_file)
            }
            .context("failed to mmap outer factory ZIP for nested read")?;
            NestedSource::StoredRange {
                mmap: Arc::new(mmap),
                data_start: 0,
                size: size as usize,
            }
        } else {
            let mut entry = outer_archive.by_index(index)?;
            let temp = NamedTempFile::new()
                .context("failed to create temporary file for nested factory image ZIP")?;
            {
                let mut writer = BufWriter::with_capacity(STREAM_BUFFER, temp.as_file());
                std::io::copy(&mut entry, &mut writer)
                    .context("failed to stream nested factory image ZIP to temp file")?;
                writer.flush()?;
            }
            // Hold the NamedTempFile so the temp file is deleted when the
            // FactoryInput is dropped (including on error paths).
            NestedSource::TempFile { file: temp }
        };

        // Validate the candidate holds at least one .img and collect the
        // image list in the same pass, so `run` never needs a second open.
        if let Ok(mut archive) = open_nested(&source) {
            let Some(images) = collect_nested_images(&mut archive) else {
                continue;
            };
            if !images.is_empty() {
                let total: u64 = images.iter().map(|i| i.size).sum();
                // Keep the archive open for the sequential path when the total
                // payload is small enough that rayon pool startup would dominate.
                let preopened = if total < PARALLEL_MIN_TOTAL_BYTES {
                    open_nested(&source).ok()
                } else {
                    None
                };
                return Ok(Some(FactoryInput {
                    nested_name: name,
                    source,
                    images,
                    preopened,
                }));
            }
        }
    }
    Ok(None)
}

/// Fetch a byte range from a remote URL into a buffer, reusing the shared
/// retry logic. Used for the cheap nested-archive tail scan.
#[cfg(feature = "remote")]
fn fetch_tail(
    client: &reqwest::blocking::Client,
    url: &str,
    start: u64,
    len: u64,
) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len as usize];
    let pb = ProgressBar::hidden();
    crate::remote::fetch_range_with_retries_public(
        client,
        url,
        start,
        start + len - 1,
        &mut buf,
        &pb,
        1.0,
    )
    .context("failed to fetch nested factory ZIP tail")?;
    Ok(buf)
}

/// Collect `.img` entries from a nested ZIP central directory held in a byte
/// slice via [`TailView`]. Returns `None` if the slice does not contain a
/// parseable central directory (caller falls back to a full reader).
#[cfg(feature = "remote")]
fn collect_images_from_slice(tail: Vec<u8>, nested_size: u64) -> Option<Vec<ImageEntry>> {
    // The slice covers the last `tail.len()` bytes of the nested archive.
    let shift = nested_size.saturating_sub(tail.len() as u64);
    let archive = ZipArchive::new(TailView {
        buf: tail,
        shift,
        pos: shift,
    })
    .ok()?;
    let mut images = Vec::new();
    for i in 0..archive.len() {
        // by_index_data reads only the central directory, never the local
        // header, so no seeks outside the tail window occur here. Skip
        // unreadable entries rather than failing the whole tail scan.
        let Ok(entry) = archive.by_index_data(i) else {
            continue;
        };
        let Ok(full) = entry.name() else {
            continue;
        };
        let full = full.to_ascii_lowercase();
        let base = entry_base(&full);
        // Skip macOS resource forks (`__MACOSX/`, `._*`), same as the
        // local/temp-file collection path.
        if !full.starts_with("__macosx/") && !base.starts_with("._") && base.ends_with(".img") {
            images.push(ImageEntry {
                name: base,
                size: entry.size(),
                index: i,
            });
        }
    }
    images.sort_by(|a, b| a.name.cmp(&b.name));
    Some(images)
}

/// Treat a remote input file itself as a factory archive when it is a bare
/// inner `image-*.zip` (raw `.img` entries, no `payload.bin`). Collects the
/// image list from a small tail Range request and streams each image over
/// HTTP Range requests during extraction.
#[cfg(feature = "remote")]
pub(crate) fn try_open_remote_self(
    url: &str,
    client: &reqwest::blocking::Client,
    size: u64,
) -> Result<Option<FactoryInput>> {
    // Collect the image list from a tail slice (the central directory lives
    // at the end of the archive), avoiding a full download.
    let tail_len = size.min(REMOTE_TAIL_SCAN_SIZE);
    let tail_start = size.saturating_sub(tail_len);
    let tail_buf = fetch_tail(client, url, tail_start, tail_len)?;
    let images = match collect_images_from_slice(tail_buf, size) {
        Some(imgs) if !imgs.is_empty() => imgs,
        _ => return Ok(None),
    };

    let total: u64 = images.iter().map(|i| i.size).sum();
    let source = NestedSource::RemoteWholeFile {
        url: url.to_string(),
        client: client.clone(),
        size,
    };
    let preopened = if total < PARALLEL_MIN_TOTAL_BYTES {
        open_nested(&source).ok()
    } else {
        None
    };
    Ok(Some(FactoryInput {
        nested_name: "<input file>".to_string(),
        source,
        images,
        preopened,
    }))
}

/// Scan a remote outer archive for a nested factory image ZIP and build a
/// `FactoryInput`. STORED nested archives are read in place over HTTP Range
/// requests; DEFLATED nested archives stream to a temp file once.
#[cfg(feature = "remote")]
pub(crate) fn try_open_remote(
    url: &str,
    client: &reqwest::blocking::Client,
    outer_archive: &mut ZipArchive<impl Read + Seek>,
) -> Result<Option<FactoryInput>> {
    let candidates = find_nested_candidates(outer_archive);
    if candidates.is_empty() {
        return Ok(None);
    }

    for (index, size, compression, name) in candidates {
        let source = if compression == CompressionMethod::Stored {
            let entry = outer_archive.by_index(index)?;
            let Some(data_start) = entry.data_start() else {
                continue;
            };
            // Collect the image list from a small tail slice instead of a
            // full remote reader: the nested ZIP's central directory lives at
            // its end, so one targeted Range request for the last bytes is
            // enough, and workers later open their own full readers.
            let tail_len = size.min(REMOTE_TAIL_SCAN_SIZE);
            let tail_start = data_start + size - tail_len;
            let tail_buf = fetch_tail(client, url, tail_start, tail_len)?;
            if let Some(images) = collect_images_from_slice(tail_buf, size) {
                return Ok(Some(FactoryInput {
                    nested_name: name,
                    source: NestedSource::Remote {
                        url: url.to_string(),
                        client: client.clone(),
                        data_start,
                        size,
                    },
                    images,
                    // Workers open their own readers; no preopened archive.
                    preopened: None,
                }));
            }
            continue;
        } else {
            let mut entry = outer_archive.by_index(index)?;
            let temp = NamedTempFile::new()
                .context("failed to create temporary file for nested factory image ZIP")?;
            {
                let mut writer = BufWriter::with_capacity(STREAM_BUFFER, temp.as_file());
                std::io::copy(&mut entry, &mut writer)
                    .context("failed to stream nested factory image ZIP to temp file")?;
                writer.flush()?;
            }
            // Hold the NamedTempFile so the temp file is deleted when the
            // FactoryInput is dropped (including on error paths).
            NestedSource::TempFile { file: temp }
        };

        if let Ok(mut archive) = open_nested(&source) {
            let Some(images) = collect_nested_images(&mut archive) else {
                continue;
            };
            if !images.is_empty() {
                let total: u64 = images.iter().map(|i| i.size).sum();
                let preopened = if total < PARALLEL_MIN_TOTAL_BYTES {
                    open_nested(&source).ok()
                } else {
                    None
                };
                return Ok(Some(FactoryInput {
                    nested_name: name,
                    source,
                    images,
                    preopened,
                }));
            }
        }
    }
    Ok(None)
}

/// Resolve the user's `-p` selection against the available images.
/// Accepts `boot` or `boot.img`. Empty selection means "all".
fn select_images(
    images: &[ImageEntry],
    requested: &[String],
    ignore_missing: bool,
) -> Result<Vec<ImageEntry>> {
    if requested.is_empty() {
        return Ok(images.to_vec());
    }
    let mut selected = Vec::new();
    for req in requested {
        let normalized = req.trim();
        ensure!(
            !normalized.is_empty(),
            "empty partition name in -p selection"
        );
        let Some(found) = images.iter().find(|img| {
            strip_img_suffix(&img.name).eq_ignore_ascii_case(strip_img_suffix(normalized))
        }) else {
            if ignore_missing {
                continue;
            }
            bail!("image \"{req}\" not found in factory archive");
        };
        if !selected.iter().any(|s: &ImageEntry| s.index == found.index) {
            selected.push(found.clone());
        }
    }
    ensure!(
        !selected.is_empty(),
        "none of the requested images were found in factory archive: {}",
        requested.join(", ")
    );
    Ok(selected)
}

/// Validate a nested-archive entry name before using it to build an output path.
fn safe_output_name(name: &str) -> Result<String> {
    ensure!(
        !name.is_empty() && name != "." && name != "..",
        "invalid image name in factory archive: {name:?}"
    );
    ensure!(
        !name.contains('/') && !name.contains('\\'),
        "image name in factory archive must be a single file name, got {name:?}"
    );
    ensure!(
        !name.chars().any(|c| c.is_control()),
        "image name in factory archive contains control characters: {name:?}"
    );
    Ok(name.to_string())
}

/// Extract the selected factory images in parallel.
pub(super) fn run(extractor: &Extractor<'_>, input: FactoryInput) -> Result<()> {
    let cmd = extractor.cmd;
    let FactoryInput {
        nested_name,
        source,
        images,
        preopened,
    } = input;

    if cmd.list {
        print_image_list(&nested_name, &images);
        return Ok(());
    }

    let selected = select_images(&images, &cmd.partitions, cmd.ignore_missing_partitions)?;
    let (out_dir, created_new_dir) = extractor.create_partition_dir(None)?;

    // Validate output names once up front; workers reuse them.
    let mut targets: Vec<(ImageEntry, String)> = Vec::with_capacity(selected.len());
    for image in &selected {
        targets.push((image.clone(), safe_output_name(&image.name)?));
    }

    let tracked: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
    let cancelled = Arc::new(AtomicBool::new(false));
    // Register unconditionally (matching the payload path): cleanup on Ctrl-C
    // is a safety behavior, not a UX one, so it must run even in quiet mode.
    // `quiet` only suppresses progress output, not partial-file cleanup.
    {
        let tracked_ctrlc = Arc::clone(&tracked);
        let cancelled_ctrlc = Arc::clone(&cancelled);
        let dir = out_dir.clone();
        // Copy `quiet` out so the handler closure is 'static (it cannot borrow
        // `cmd`, which only lives for the function body).
        let quiet = cmd.quiet;
        ctrlc::set_handler(move || {
            cancelled_ctrlc.store(true, Ordering::Release);
            if !quiet {
                eprintln!("\n\nReceived interrupt signal (Ctrl+C). Cleaning up...");
            }
            if let Ok(files) = tracked_ctrlc.try_lock() {
                for file in files.iter() {
                    let _ = fs::remove_file(file);
                }
            }
            if created_new_dir {
                let _ = fs::remove_dir_all(&dir);
            }
            if !quiet {
                eprintln!("Cleanup complete. Goodbye!");
            }
            std::process::exit(130);
        })
        .context("Failed to set up Ctrl+C handler")?;
    }

    let simd = CpuSimd::get();
    let total_start = if cmd.stats {
        Some(Instant::now())
    } else {
        None
    };

    {
        let mut files = tracked
            .lock()
            .map_err(|_| anyhow::anyhow!("cleanup lock poisoned"))?;
        for (_image, output_name) in &targets {
            files.push(out_dir.join(format!("{output_name}.part")));
            files.push(out_dir.join(output_name));
        }
    }

    let hashes: HashSink = Arc::new(Mutex::new(Vec::new()));
    let stats: StatsSink = Arc::new(Mutex::new(Vec::new()));
    let ctx = ExtractCtx {
        cmd,
        out_dir: &out_dir,
        simd,
        hashes: &hashes,
        stats: &stats,
        cancelled: &cancelled,
    };

    let selected_total: u64 = targets.iter().map(|(image, _)| image.size).sum();
    // Build a dedicated pool when -t is set; None means rayon's global pool
    // (all logical CPUs). Mirrors the payload path's get_threadpool behavior.
    let pool = build_thread_pool(cmd.threads)?;
    let result: Result<()> = if let Some(mut archive) = preopened {
        // Sequential path with the archive already open from `try_open`.
        let mut result = Ok(());
        for (image, output_name) in &targets {
            if ctx.cancelled.load(Ordering::Acquire) {
                break;
            }
            if let Err(err) = extract_one(&ctx, &mut archive, image, output_name) {
                result = Err(err);
                break;
            }
        }
        result
    } else if targets.len() == 1
        || selected_total < PARALLEL_MIN_TOTAL_BYTES
        || cmd.threads == Some(1)
    {
        // Single image, small selected payload, or an explicit single-thread
        // request: rayon pool startup and per-worker overhead outweigh any
        // parallelism, so extract sequentially with one archive reader and
        // one shared stream buffer.
        let mut archive = open_nested(&source)?;
        let mut result = Ok(());
        for (image, output_name) in &targets {
            if ctx.cancelled.load(Ordering::Acquire) {
                break;
            }
            if let Err(err) = extract_one(&ctx, &mut archive, image, output_name) {
                result = Err(err);
                break;
            }
        }
        result
    } else {
        let run_par = || -> Result<()> {
            let result: Result<()> = targets.par_iter().try_for_each(|(image, output_name)| {
                if ctx.cancelled.load(Ordering::Acquire) {
                    return Ok(());
                }
                // Each worker opens its own independent reader over the shared source.
                let mut archive = open_nested(&source)?;
                extract_one(&ctx, &mut archive, image, output_name)
            });
            result
        };
        match pool {
            Some(ref pool) => pool.install(run_par),
            None => run_par(),
        }
    };

    if let Err(err) = result {
        if let Ok(files) = tracked.lock() {
            for file in files.iter() {
                let _ = fs::remove_file(file);
            }
        }
        if created_new_dir {
            let _ = fs::remove_dir_all(&out_dir);
        }
        return Err(err);
    }

    let hashes = hashes
        .lock()
        .map_err(|_| anyhow::anyhow!("hash lock poisoned"))?;
    if !hashes.is_empty() {
        println!("Partition hashes (SHA-256):");
        for (name, hash) in hashes.iter() {
            println!("{name}: sha256={hash}");
        }
    }
    drop(hashes);

    if let Some(total_start) = total_start {
        let stats = stats
            .lock()
            .map_err(|_| anyhow::anyhow!("stats lock poisoned"))?;
        let total_bytes: u64 = stats.iter().map(|(_, bytes, _)| *bytes).sum();
        let wall_ms = total_start.elapsed().as_millis();
        eprintln!("\nExtraction statistics:");
        for (name, bytes, ms) in stats.iter() {
            let gbps = if *ms > 0 {
                *bytes as f64 / *ms as f64 / 1_000_000.0
            } else {
                0.0
            };
            eprintln!(
                "  - {}: {} in {} ms ({:.2} GB/s)",
                name,
                indicatif::HumanBytes(*bytes),
                ms,
                gbps
            );
        }
        let total_gbps = if wall_ms > 0 {
            total_bytes as f64 / wall_ms as f64 / 1_000_000.0
        } else {
            0.0
        };
        eprintln!(
            "  Total: {} in {} ms ({:.2} GB/s)",
            indicatif::HumanBytes(total_bytes),
            wall_ms,
            total_gbps
        );
    }

    if !cmd.quiet {
        extractor.display_extracted_folder_size(&out_dir)?;
    }
    if !cmd.no_open && !cmd.quiet {
        extractor.open_extracted_folder(&out_dir)?;
    }

    Ok(())
}

/// Extract a single image to disk, with progress, optional hash, sanity check,
/// and stats. Runs inside a rayon worker with its own archive reader.
fn extract_one(
    ctx: &ExtractCtx<'_>,
    archive: &mut ZipArchive<BoxedReader>,
    image: &ImageEntry,
    output_name: &str,
) -> Result<()> {
    let cmd = ctx.cmd;
    let final_path = ctx.out_dir.join(output_name);
    let part_path = ctx.out_dir.join(format!("{output_name}.part"));

    let start = Instant::now();
    let mut entry = archive
        .by_index(image.index)
        .with_context(|| format!("failed to open image \"{}\" in nested archive", image.name))?;

    let pb = if cmd.quiet {
        ProgressBar::hidden()
    } else {
        let pb = ProgressBar::new(image.size);
        pb.set_style(
            ProgressStyle::with_template(
                "{spinner:.cyan.bold} {msg} [{bar:30.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, ETA: {eta})",
            )
            .context("unable to build factory extraction progress template")?
            .progress_chars("=> "),
        );
        pb.set_message(format!("Extracting {}", output_name));
        pb.enable_steady_tick(std::time::Duration::from_millis(120));
        pb
    };

    let mut writer = BufWriter::with_capacity(
        STREAM_BUFFER,
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part_path)
            .with_context(|| format!("unable to create output file: {part_path:?}"))?,
    );
    let mut digest = if cmd.print_hash {
        Some(DigestContext::new(&SHA256))
    } else {
        None
    };

    let mut written = 0u64;
    let mut all_zero = true;
    // Reuse the per-thread 1 MiB stream buffer across images instead of
    // allocating and zero-filling a fresh one per image. The borrow ends
    // when `extract_one` returns.
    STREAM_BUFFER_TL.with(|cell| -> Result<()> {
        let mut buf = cell.borrow_mut();
        if buf.len() < STREAM_BUFFER {
            buf.resize(STREAM_BUFFER, 0);
        }
        loop {
            if ctx.cancelled.load(Ordering::Acquire) {
                pb.finish_and_clear();
                bail!("extraction cancelled");
            }
            let n = entry
                .read(&mut buf)
                .with_context(|| format!("failed to read image {}", image.name))?;
            if n == 0 {
                break;
            }
            let data = &buf[..n];

            if cmd.sanity && all_zero && !is_all_zero_with_simd(ctx.simd, data) {
                all_zero = false;
            }
            if let Some(dctx) = digest.as_mut() {
                dctx.update(data);
            }
            writer.write_all(data)?;

            written += n as u64;
            pb.inc(n as u64);
        }
        Ok(())
    })?;
    writer.flush()?;
    drop(writer);
    pb.finish_and_clear();

    ensure!(
        written == image.size,
        "size mismatch for \"{}\": expected {} bytes, got {} bytes",
        image.name,
        image.size,
        written
    );
    if cmd.sanity && all_zero && image.size > 0 {
        bail!(
            "Sanity check failed for \"{}\": image is all zeros",
            image.name
        );
    }

    fs::rename(&part_path, &final_path)
        .with_context(|| format!("failed to finalize {}", final_path.display()))?;

    if let Some(dctx) = digest {
        let hash = hex::encode(dctx.finish());
        ctx.hashes
            .lock()
            .map_err(|_| anyhow::anyhow!("hash lock poisoned"))?
            .push((image.name.clone(), hash));
    }
    if cmd.stats {
        let elapsed = start.elapsed().as_millis();
        ctx.stats
            .lock()
            .map_err(|_| anyhow::anyhow!("stats lock poisoned"))?
            .push((image.name.clone(), written, elapsed));
    }

    Ok(())
}

/// Print the image list in the same table format as the payload `-l` path.
fn print_image_list(nested_name: &str, images: &[ImageEntry]) {
    println!("Factory image archive: {nested_name}");
    println!("{:<20} {:<16} {:<10}", "Image", "Size", "Type");
    println!("{:-<46}", "");
    for image in images {
        println!(
            "{:<20} {:<16} {:<10}",
            image.name,
            indicatif::HumanBytes(image.size),
            "Full"
        );
    }
    println!("{:-<46}", "");
    println!("Total images: {}", images.len());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_safe_output_name_rejects_traversal() {
        assert!(safe_output_name("../evil.img").is_err());
        assert!(safe_output_name("/tmp/evil.img").is_err());
        assert!(safe_output_name("a/b.img").is_err());
        assert!(safe_output_name("a\\b.img").is_err());
        assert!(safe_output_name("..").is_err());
        assert!(safe_output_name(".").is_err());
        assert!(safe_output_name("").is_err());
    }

    #[test]
    fn test_safe_output_name_accepts_real_images() {
        assert!(safe_output_name("boot.img").is_ok());
        assert!(safe_output_name("init_boot.img").is_ok());
        assert!(safe_output_name("vendor_boot.img").is_ok());
    }

    #[test]
    fn test_select_images_normalizes_suffix() {
        let images = vec![
            ImageEntry {
                name: "boot.img".into(),
                size: 0,
                index: 0,
            },
            ImageEntry {
                name: "init_boot.img".into(),
                size: 0,
                index: 1,
            },
        ];
        let sel = select_images(&images, &["boot".to_string()], false).unwrap();
        assert_eq!(sel.len(), 1);
        assert_eq!(sel[0].name, "boot.img");

        let sel = select_images(&images, &["boot.img".to_string()], false).unwrap();
        assert_eq!(sel.len(), 1);
        assert_eq!(sel[0].name, "boot.img");

        let sel = select_images(&images, &[], false).unwrap();
        assert_eq!(sel.len(), 2);
    }

    #[test]
    fn test_select_images_missing_errors() {
        let images = vec![ImageEntry {
            name: "boot.img".into(),
            size: 0,
            index: 0,
        }];
        assert!(select_images(&images, &["nonexistent".to_string()], false).is_err());
    }

    #[test]
    fn test_strip_img_suffix_single_only() {
        assert_eq!(strip_img_suffix("boot.img"), "boot");
        assert_eq!(strip_img_suffix("boot.img.img"), "boot.img");
        assert_eq!(strip_img_suffix("BOOT.IMG"), "BOOT");
        assert_eq!(strip_img_suffix("boot"), "boot");
        assert_eq!(strip_img_suffix("img"), "img");
    }

    #[test]
    fn test_select_images_repeated_suffix_not_collapsed() {
        let images = vec![
            ImageEntry {
                name: "boot.img".into(),
                size: 0,
                index: 0,
            },
            ImageEntry {
                name: "boot.img.img".into(),
                size: 0,
                index: 1,
            },
        ];
        // "boot" must match boot.img, not the double-suffixed entry.
        let sel = select_images(&images, &["boot".to_string()], false).unwrap();
        assert_eq!(sel.len(), 1);
        assert_eq!(sel[0].name, "boot.img");
        // "boot.img.img" must match the double-suffixed entry exactly.
        let sel = select_images(&images, &["boot.img.img".to_string()], false).unwrap();
        assert_eq!(sel.len(), 1);
        assert_eq!(sel[0].name, "boot.img.img");
    }

    #[test]
    fn test_is_factory_candidate_filters_junk() {
        assert!(is_factory_candidate("image-sparrow-factory-1.2.3.zip"));
        assert!(is_factory_candidate("factory/image-abc.zip"));
        assert!(!is_factory_candidate("__MACOSX/image-abc.zip"));
        assert!(!is_factory_candidate("._image-abc.zip"));
        assert!(!is_factory_candidate("META-INF/container.zip"));
        assert!(!is_factory_candidate("payload.bin"));
        assert!(!is_factory_candidate("image-abc.tar"));
    }

    #[test]
    fn test_build_thread_pool_honors_threads() {
        // None/0 -> global pool (no dedicated pool built).
        assert!(build_thread_pool(None).unwrap().is_none());
        assert!(build_thread_pool(Some(0)).unwrap().is_none());
        // Explicit count -> dedicated pool with exactly that many workers.
        let pool = build_thread_pool(Some(2)).unwrap().unwrap();
        assert_eq!(pool.current_num_threads(), 2);
        let pool = build_thread_pool(Some(1)).unwrap().unwrap();
        assert_eq!(pool.current_num_threads(), 1);
        // Out-of-range counts are rejected, mirroring the payload path.
        assert!(build_thread_pool(Some(257)).is_err());
        assert!(build_thread_pool(Some(1000)).is_err());
        assert!(build_thread_pool(Some(256)).is_ok());
    }

    /// Preserves the intent of the upstream `range_reader_limits_reads_and_seeks`
    /// test: a windowed reader must clamp reads to the window length and reject
    /// seeks outside it. Adapted to [`WindowReader`].
    #[test]
    fn window_reader_limits_reads_and_seeks() {
        let data: Vec<u8> = (0..64u8).collect();
        // Window covers bytes [8, 24) of the source: length 16. The inner
        // reader must be Read + Seek, so wrap the buffer in a Cursor.
        let mut cursor = std::io::Cursor::new(data.clone());
        let mut window = WindowReader::new(&mut cursor, 8, 16).unwrap();

        let mut buf = [0u8; 64];
        // First read returns only the 16 window bytes, not the whole source.
        let n = window.read(&mut buf).unwrap();
        assert_eq!(n, 16);
        assert_eq!(&buf[..16], &data[8..24]);
        // A second read is exhausted (window fully consumed).
        assert_eq!(window.read(&mut buf).unwrap(), 0);

        // Seeks are clamped to the window: positions within [0, len] are valid
        // (len is the end boundary, reads there return 0); beyond it is rejected.
        assert_eq!(window.seek(SeekFrom::Start(0)).unwrap(), 0);
        assert_eq!(window.seek(SeekFrom::Start(15)).unwrap(), 15);
        assert_eq!(window.seek(SeekFrom::Start(16)).unwrap(), 16); // end boundary
        assert!(window.seek(SeekFrom::Start(17)).is_err());
        assert!(window.seek(SeekFrom::Start(100)).is_err());
    }
}
