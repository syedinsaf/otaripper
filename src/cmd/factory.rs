use crate::cmd::extractor::Extractor;
use anyhow::{Context, Result, bail, ensure};
use console::Style;
use indicatif::{ProgressBar, ProgressStyle};
use ring::digest::{Context as DigestContext, SHA256};
use std::cmp::Reverse;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;
use zip::{CompressionMethod, ZipArchive};

const LOCAL_STREAM_BUFFER: usize = 256 * 1024;
#[cfg(feature = "remote")]
const REMOTE_MISS_CACHE_SIZE: u64 = 4 * 1024 * 1024;

trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

/// Type-erased reader used so local and remote nested image archives can share
/// the same `ZipArchive` extraction path.
pub(crate) struct BoxedReader(Box<dyn ReadSeek>);

impl Read for BoxedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Seek for BoxedReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}

/// A bounded `Read + Seek` window over another seekable stream.
///
/// Used to present a STORED nested ZIP entry (for example the Google factory
/// `image-*.zip` inside the outer factory ZIP) to `zip::ZipArchive` without
/// copying or downloading the whole nested archive first.
struct RangeReader<R> {
    inner: R,
    start: u64,
    len: u64,
    pos: u64,
}

impl<R: Read + Seek> RangeReader<R> {
    fn new(mut inner: R, start: u64, len: u64) -> io::Result<Self> {
        inner.seek(SeekFrom::Start(start))?;
        Ok(Self {
            inner,
            start,
            len,
            pos: 0,
        })
    }
}

impl<R: Read + Seek> Read for RangeReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let remaining = usize::try_from(self.len - self.pos).unwrap_or(usize::MAX);
        let max = buf.len().min(remaining);
        let n = self.inner.read(&mut buf[..max])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for RangeReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let new_pos = match pos {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(p) => self.len as i128 + p as i128,
            SeekFrom::Current(p) => self.pos as i128 + p as i128,
        };
        if new_pos < 0 || new_pos > self.len as i128 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek out of bounds for nested archive",
            ));
        }
        self.pos = new_pos as u64;
        self.inner.seek(SeekFrom::Start(self.start + self.pos))?;
        Ok(self.pos)
    }
}

pub(crate) struct FactoryInput {
    pub(crate) nested_name: String,
    pub(crate) archive: ZipArchive<BoxedReader>,
    /// Keeps a temporary copy of a compressed nested archive alive for the
    /// lifetime of `archive`. Declared after `archive` so the file handle is
    /// closed before the temporary file is removed on Windows.
    _temp: Option<NamedTempFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ImageEntry {
    index: usize,
    name: String,
    size: u64,
}

struct NestedCandidate {
    index: usize,
    name: String,
    size: u64,
    compression: CompressionMethod,
}

fn is_image_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    base.ends_with(".img") && !lower.starts_with("__macosx/") && !base.starts_with("._")
}

fn nested_candidate_priority(name: &str) -> u8 {
    let base = name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase();
    if base.starts_with("image-") && base.ends_with(".zip") {
        0
    } else {
        1
    }
}

fn scan_nested_candidates<R: Read + Seek>(outer: &mut ZipArchive<R>) -> Vec<NestedCandidate> {
    let mut candidates = Vec::new();
    for index in 0..outer.len() {
        let Ok(entry) = outer.by_index_data(index) else {
            continue;
        };
        let Ok(name) = entry.name() else {
            continue;
        };
        let name = name.into_owned();
        let lower = name.to_ascii_lowercase();
        let base = lower.rsplit('/').next().unwrap_or(&lower);
        if entry.is_dir()
            || !base.ends_with(".zip")
            || lower.starts_with("__macosx/")
            || base.starts_with("._")
            || base.starts_with("meta-inf/")
        {
            continue;
        }
        candidates.push(NestedCandidate {
            index,
            size: entry.size(),
            compression: entry.compression(),
            name,
        });
    }
    candidates.sort_by_key(|c| (nested_candidate_priority(&c.name), Reverse(c.size)));
    candidates
}

fn collect_images(archive: &mut ZipArchive<BoxedReader>) -> Result<Vec<ImageEntry>> {
    let mut images = Vec::new();
    for index in 0..archive.len() {
        let entry = archive
            .by_index_data(index)
            .with_context(|| format!("failed to inspect nested archive entry {index}"))?;
        let name = entry
            .name()
            .with_context(|| format!("nested archive entry {index} has an invalid name"))?
            .into_owned();
        if entry.is_dir() || !is_image_name(&name) {
            continue;
        }
        images.push(ImageEntry {
            index,
            name,
            size: entry.size(),
        });
    }
    images.sort_by_key(|i| i.name.to_ascii_lowercase());
    Ok(images)
}

fn build_factory_input(
    nested_name: String,
    reader: BoxedReader,
    temp: Option<NamedTempFile>,
) -> Option<FactoryInput> {
    let mut archive = ZipArchive::new(reader).ok()?;
    let has_images = collect_images(&mut archive)
        .map(|images| !images.is_empty())
        .unwrap_or(false);
    if !has_images {
        return None;
    }
    Some(FactoryInput {
        nested_name,
        archive,
        _temp: temp,
    })
}

/// Checks an already-open local outer ZIP for a nested factory image ZIP
/// (such as Google's `image-<build>.zip`) containing raw `.img` files.
pub(crate) fn try_open_local<R: Read + Seek>(
    path: &Path,
    outer: &mut ZipArchive<R>,
) -> Result<Option<FactoryInput>> {
    for candidate in scan_nested_candidates(outer) {
        if candidate.size == 0 {
            continue;
        }
        let (reader, temp): (BoxedReader, Option<NamedTempFile>) =
            if candidate.compression == CompressionMethod::Stored {
                let start = {
                    let entry = outer
                        .by_index(candidate.index)
                        .context("failed to locate nested factory image ZIP data")?;
                    let Some(start) = entry.data_start() else {
                        continue;
                    };
                    start
                };
                let file = File::open(path)
                    .with_context(|| format!("unable to reopen archive: {}", path.display()))?;
                let range = RangeReader::new(
                    BufReader::with_capacity(LOCAL_STREAM_BUFFER, file),
                    start,
                    candidate.size,
                )
                .context("failed to seek nested factory image ZIP")?;
                (BoxedReader(Box::new(range)), None)
            } else {
                let mut entry = outer
                    .by_index(candidate.index)
                    .context("failed to open compressed nested ZIP")?;
                let temp = NamedTempFile::new()
                    .context("failed to create temporary file for nested factory image ZIP")?;
                {
                    let mut writer = BufWriter::with_capacity(1024 * 1024, temp.as_file());
                    io::copy(&mut entry, &mut writer)
                        .context("failed to extract compressed nested factory image ZIP")?;
                    writer.flush()?;
                }
                let file = temp
                    .reopen()
                    .context("failed to reopen temporary nested factory image ZIP")?;
                (
                    BoxedReader(Box::new(BufReader::with_capacity(
                        LOCAL_STREAM_BUFFER,
                        file,
                    ))),
                    Some(temp),
                )
            };

        if let Some(input) = build_factory_input(candidate.name, reader, temp) {
            return Ok(Some(input));
        }
    }
    Ok(None)
}

/// Checks an already-open remote outer ZIP for a nested factory image ZIP.
/// STORED nested archives are read in place via HTTP Range requests; compressed
/// nested archives fall back to streaming into a temporary file.
#[cfg(feature = "remote")]
pub(crate) fn try_open_remote<R: Read + Seek>(
    url: &str,
    client: &reqwest::blocking::Client,
    outer: &mut ZipArchive<R>,
) -> Result<Option<FactoryInput>> {
    for candidate in scan_nested_candidates(outer) {
        if candidate.size == 0 {
            continue;
        }
        let (reader, temp): (BoxedReader, Option<NamedTempFile>) = if candidate.compression
            == CompressionMethod::Stored
        {
            let start = {
                let entry = outer
                    .by_index(candidate.index)
                    .context("failed to locate nested remote factory image ZIP data")?;
                let Some(start) = entry.data_start() else {
                    continue;
                };
                start
            };
            let hidden = ProgressBar::hidden();
            let mut remote = crate::remote::CachingHttpReader::new(client.clone(), url, &hidden)
                .context("failed to reopen remote archive for nested ZIP")?;
            remote.set_miss_cache_size(REMOTE_MISS_CACHE_SIZE);
            let range = RangeReader::new(remote, start, candidate.size)
                .context("failed to seek nested remote factory image ZIP")?;
            (BoxedReader(Box::new(range)), None)
        } else {
            let mut entry = outer
                .by_index(candidate.index)
                .context("failed to open compressed nested remote ZIP")?;
            let temp = NamedTempFile::new()
                .context("failed to create temporary file for nested factory image ZIP")?;
            {
                let mut writer = BufWriter::with_capacity(1024 * 1024, temp.as_file());
                io::copy(&mut entry, &mut writer)
                    .context("failed to stream compressed nested factory image ZIP")?;
                writer.flush()?;
            }
            let file = temp
                .reopen()
                .context("failed to reopen temporary nested factory image ZIP")?;
            (
                BoxedReader(Box::new(BufReader::with_capacity(
                    LOCAL_STREAM_BUFFER,
                    file,
                ))),
                Some(temp),
            )
        };

        if let Some(input) = build_factory_input(candidate.name, reader, temp) {
            return Ok(Some(input));
        }
    }
    Ok(None)
}

fn select_images(images: &[ImageEntry], requested: &[String]) -> Result<Vec<ImageEntry>> {
    if requested.is_empty() {
        return Ok(images.to_vec());
    }

    let mut selected = Vec::new();
    let mut seen = HashSet::new();
    for raw in requested {
        let req = raw.trim();
        if req.is_empty() {
            continue;
        }
        let lower = req.to_ascii_lowercase();
        let target = if lower.ends_with(".img") {
            lower.clone()
        } else {
            format!("{lower}.img")
        };
        let found = images
            .iter()
            .find(|img| img.name.eq_ignore_ascii_case(req))
            .or_else(|| {
                images
                    .iter()
                    .find(|img| img.name.eq_ignore_ascii_case(&target))
            });
        let Some(image) = found else {
            bail!(
                "image \"{}\" not found in factory image archive (use -l to list available images)",
                req
            );
        };
        if seen.insert(image.index) {
            selected.push(image.clone());
        }
    }

    if selected.is_empty() {
        bail!("no valid image names were selected");
    }
    Ok(selected)
}

fn print_image_list(nested_name: &str, images: &[ImageEntry]) {
    println!("Factory Image Archive: {nested_name}");
    println!("{:<20} {:<16} {:<10}", "Image", "Size", "Type");
    println!("{:-<46}", "");

    let name_style = Style::new().bold().green();
    let type_style = Style::new().bold().green();
    for image in images {
        println!(
            "{:<20} {:<16} {:<10}",
            name_style.apply_to(&image.name),
            indicatif::HumanBytes(image.size),
            type_style.apply_to("Full"),
        );
    }

    println!("{:-<46}", "");
    println!(
        "Total Images: {}",
        Style::new().bold().cyan().apply_to(images.len())
    );
}

fn safe_output_name(entry_name: &str) -> Result<String> {
    let base = entry_name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(entry_name)
        .trim();
    ensure!(
        !base.is_empty() && base != "." && base != ".." && !base.contains('\0'),
        "invalid image entry name: {entry_name}"
    );
    Ok(base.to_string())
}

pub(super) fn run(extractor: &Extractor<'_>, mut input: FactoryInput) -> Result<()> {
    let cmd = extractor.cmd;
    let images = collect_images(&mut input.archive)?;
    ensure!(
        !images.is_empty(),
        "factory image archive contains no .img files"
    );

    if cmd.list {
        print_image_list(&input.nested_name, &images);
        return Ok(());
    }

    let selected = select_images(&images, &cmd.partitions)?;
    let (out_dir, created_new_dir) = extractor.create_partition_dir(None)?;

    let tracked: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
    if !cmd.quiet {
        let tracked_ctrlc = Arc::clone(&tracked);
        let dir = out_dir.clone();
        let _ = ctrlc::set_handler(move || {
            eprintln!("\n\nReceived interrupt signal (Ctrl+C). Cleaning up...");
            if let Ok(files) = tracked_ctrlc.try_lock() {
                for file in files.iter() {
                    let _ = fs::remove_file(file);
                }
            }
            if created_new_dir {
                let _ = fs::remove_dir_all(&dir);
            }
            eprintln!("Cleanup complete. Goodbye!");
            std::process::exit(130);
        });
    }

    let total_start = if cmd.stats {
        Some(Instant::now())
    } else {
        None
    };
    let mut hashes = Vec::new();
    let mut stats = Vec::new();
    let mut copy_buf = vec![0u8; 1024 * 1024];

    let extraction_result: Result<()> = (|| {
        for image in &selected {
            let output_name = safe_output_name(&image.name)?;
            let final_path = out_dir.join(&output_name);
            let part_path = out_dir.join(format!("{output_name}.part"));
            {
                let mut files = tracked
                    .lock()
                    .map_err(|_| anyhow::anyhow!("cleanup lock poisoned"))?;
                files.push(part_path.clone());
                files.push(final_path.clone());
            }

            let start = Instant::now();
            let mut entry = input.archive.by_index(image.index).with_context(|| {
                format!("failed to open image \"{}\" in nested archive", image.name)
            })?;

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
                pb.enable_steady_tick(Duration::from_millis(120));
                pb
            };

            let mut writer = BufWriter::with_capacity(
                1024 * 1024,
                OpenOptions::new()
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
            loop {
                let n = entry
                    .read(&mut copy_buf)
                    .with_context(|| format!("failed to read image \"{}\"", image.name))?;
                if n == 0 {
                    break;
                }
                writer
                    .write_all(&copy_buf[..n])
                    .with_context(|| format!("failed to write image \"{}\"", image.name))?;
                written += n as u64;
                pb.inc(n as u64);
                if let Some(ctx) = digest.as_mut() {
                    ctx.update(&copy_buf[..n]);
                }
                if cmd.sanity && all_zero && copy_buf[..n].iter().any(|&b| b != 0) {
                    all_zero = false;
                }
            }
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

            if let Some(ctx) = digest {
                hashes.push((image.name.clone(), hex::encode(ctx.finish())));
            }
            if cmd.stats {
                let elapsed = start.elapsed().as_millis();
                stats.push((image.name.clone(), written, elapsed));
            }
        }
        Ok(())
    })();

    if let Err(err) = extraction_result {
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

    if !hashes.is_empty() {
        println!("Partition hashes (SHA-256):");
        for (name, hash) in &hashes {
            println!("{name}: sha256={hash}");
        }
    }

    if let Some(total_start) = total_start {
        let total_bytes: u64 = stats.iter().map(|(_, bytes, _)| *bytes).sum();
        let wall_ms = total_start.elapsed().as_millis();
        eprintln!("\nExtraction statistics:");
        for (name, bytes, ms) in &stats {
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

    // Keep the temporary file alive until all archive reads are complete.
    drop(input);

    Ok(())
}

/// Format a sample list row the same way as the CLI table (used by tests).
#[cfg(test)]
fn format_list_row(image: &ImageEntry) -> String {
    format!(
        "{:<20} {:<16} {:<10}",
        image.name,
        indicatif::HumanBytes(image.size),
        "Full"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn image(index: usize, name: &str, size: u64) -> ImageEntry {
        ImageEntry {
            index,
            name: name.to_string(),
            size,
        }
    }

    #[test]
    fn range_reader_limits_reads_and_seeks() {
        let data: Vec<u8> = (0..=255u8).collect();
        let mut reader = RangeReader::new(Cursor::new(data), 100, 50).unwrap();
        let mut out = [0u8; 10];
        reader.read_exact(&mut out).unwrap();
        assert_eq!(out, (100..110u8).collect::<Vec<_>>().as_slice());
        assert_eq!(reader.seek(SeekFrom::Start(45)).unwrap(), 45);
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, vec![145, 146, 147, 148, 149]);
        assert!(reader.seek(SeekFrom::Start(51)).is_err());
    }

    #[test]
    fn selects_images_with_or_without_img_suffix() {
        let images = vec![
            image(0, "boot.img", 1024),
            image(1, "init_boot.img", 2048),
            image(2, "vendor_boot.img", 4096),
        ];
        let selected = select_images(&images, &["boot".to_string()]).unwrap();
        assert_eq!(selected, vec![images[0].clone()]);

        let selected = select_images(
            &images,
            &["init_boot.img".to_string(), " VENDOR_BOOT ".to_string()],
        )
        .unwrap();
        assert_eq!(selected, vec![images[1].clone(), images[2].clone()]);

        let selected = select_images(&images, &[]).unwrap();
        assert_eq!(selected, images);
        assert!(select_images(&images, &["missing".to_string()]).is_err());
    }

    #[test]
    fn detects_factory_image_names() {
        assert!(is_image_name("boot.img"));
        assert!(is_image_name("cubs/image/boot.IMG"));
        assert!(!is_image_name("android-info.txt"));
        assert!(!is_image_name("__MACOSX/boot.img"));
        assert!(!is_image_name("._boot.img"));
    }

    #[test]
    fn formats_list_row_for_android_app_parser() {
        let row = format_list_row(&image(0, "boot.img", 64 * 1024 * 1024));
        assert!(row.starts_with("boot.img"));
        assert!(row.trim_end().ends_with("Full"));
    }

    #[test]
    fn extracts_nested_factory_zip_locally() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let nested_path = dir.path().join("image-test.zip");
        let nested_bytes = {
            let file = File::create(&nested_path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let stored = zip::write::SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored);
            let deflated = zip::write::SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated);
            zw.start_file("boot.img", stored).unwrap();
            zw.write_all(b"BOOT-IMAGE-DATA").unwrap();
            zw.start_file("init_boot.img", deflated).unwrap();
            zw.write_all(b"INIT-BOOT-IMAGE-DATA").unwrap();
            zw.start_file("android-info.txt", deflated).unwrap();
            zw.write_all(b"unused").unwrap();
            zw.finish().unwrap();
            fs::read(&nested_path).unwrap()
        };
        let _ = fs::remove_file(&nested_path);

        let outer_path = dir.path().join("factory.zip");
        {
            let file = File::create(&outer_path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let stored = zip::write::SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored);
            let deflated = zip::write::SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated);
            zw.start_file("test-build/image-test.zip", stored).unwrap();
            zw.write_all(&nested_bytes).unwrap();
            zw.start_file("test-build/flash-all.sh", deflated).unwrap();
            zw.write_all(b"echo flash").unwrap();
            zw.finish().unwrap();
        }

        let out_base = dir.path().join("out");
        fs::create_dir_all(&out_base).unwrap();
        let cmd = crate::cmd::Cmd {
            subcmd: None,
            list: false,
            threads: None,
            output_dir: Some(out_base.clone()),
            partitions: vec!["boot".to_string()],
            no_verify: false,
            strict: false,
            print_hash: true,
            sanity: true,
            stats: false,
            no_open: true,
            positional_payload: Some(outer_path),
            quiet: true,
        };
        crate::cmd::extractor::Extractor { cmd: &cmd }
            .run()
            .unwrap();

        let extracted = fs::read_dir(&out_base)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .collect::<Vec<_>>();
        assert_eq!(extracted.len(), 1);
        let boot = extracted[0].join("boot.img");
        assert_eq!(fs::read(boot).unwrap(), b"BOOT-IMAGE-DATA");
        assert!(!extracted[0].join("init_boot.img").exists());
    }

    #[test]
    fn ota_payload_zip_still_extracts_through_payload_path() {
        use crate::proto::chromeos_update_engine::{
            DeltaArchiveManifest, Extent, InstallOperation, PartitionInfo, PartitionUpdate,
            install_operation::Type,
        };
        use prost::Message;

        let data = vec![0x5Au8; 4096];
        let hash = ring::digest::digest(&ring::digest::SHA256, &data)
            .as_ref()
            .to_vec();
        let manifest = DeltaArchiveManifest {
            block_size: Some(4096),
            partitions: vec![PartitionUpdate {
                partition_name: "boot".to_string(),
                new_partition_info: Some(PartitionInfo {
                    size: Some(data.len() as u64),
                    hash: Some(hash.clone()),
                }),
                operations: vec![InstallOperation {
                    r#type: Type::Replace as i32,
                    data_offset: Some(0),
                    data_length: Some(data.len() as u64),
                    dst_extents: vec![Extent {
                        start_block: Some(0),
                        num_blocks: Some(1),
                    }],
                    data_sha256_hash: Some(hash),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let manifest_bytes = manifest.encode_to_vec();
        let mut payload = Vec::new();
        payload.extend_from_slice(b"CrAU");
        payload.extend_from_slice(&2u64.to_be_bytes());
        payload.extend_from_slice(&(manifest_bytes.len() as u64).to_be_bytes());
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&manifest_bytes);
        payload.extend_from_slice(&data);

        let dir = tempfile::tempdir().unwrap();
        let ota_path = dir.path().join("ota.zip");
        {
            let file = File::create(&ota_path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let stored = zip::write::SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored);
            zw.start_file("payload.bin", stored).unwrap();
            zw.write_all(&payload).unwrap();
            zw.finish().unwrap();
        }

        let out_base = dir.path().join("out");
        fs::create_dir_all(&out_base).unwrap();
        let cmd = crate::cmd::Cmd {
            subcmd: None,
            list: false,
            threads: None,
            output_dir: Some(out_base.clone()),
            partitions: vec!["boot".to_string()],
            no_verify: false,
            strict: false,
            print_hash: false,
            sanity: false,
            stats: false,
            no_open: true,
            positional_payload: Some(ota_path),
            quiet: true,
        };
        crate::cmd::extractor::Extractor { cmd: &cmd }
            .run()
            .unwrap();

        let extracted = fs::read_dir(&out_base)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .collect::<Vec<_>>();
        assert_eq!(extracted.len(), 1);
        assert_eq!(fs::read(extracted[0].join("boot.img")).unwrap(), data);
    }

    #[test]
    fn extracts_deflated_nested_factory_zip_locally() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let nested_bytes = {
            let mut bytes = Vec::new();
            {
                let mut cursor = Cursor::new(&mut bytes);
                {
                    let mut zw = zip::ZipWriter::new(&mut cursor);
                    let deflated = zip::write::SimpleFileOptions::default()
                        .compression_method(CompressionMethod::Deflated);
                    zw.start_file("init_boot.img", deflated).unwrap();
                    zw.write_all(b"INIT-BOOT-DATA").unwrap();
                    zw.finish().unwrap();
                }
            }
            bytes
        };
        let outer_path = dir.path().join("factory.zip");
        {
            let file = File::create(&outer_path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let deflated = zip::write::SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated);
            zw.start_file("image-nested-in-deflated.zip", deflated)
                .unwrap();
            zw.write_all(&nested_bytes).unwrap();
            zw.finish().unwrap();
        }

        let out_base = dir.path().join("out");
        fs::create_dir_all(&out_base).unwrap();
        let cmd = crate::cmd::Cmd {
            subcmd: None,
            list: false,
            threads: None,
            output_dir: Some(out_base.clone()),
            partitions: vec!["init_boot.img".to_string()],
            no_verify: false,
            strict: false,
            print_hash: false,
            sanity: false,
            stats: false,
            no_open: true,
            positional_payload: Some(outer_path),
            quiet: true,
        };
        crate::cmd::extractor::Extractor { cmd: &cmd }
            .run()
            .unwrap();

        let extracted = fs::read_dir(&out_base)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .collect::<Vec<_>>();
        assert_eq!(extracted.len(), 1);
        assert_eq!(
            fs::read(extracted[0].join("init_boot.img")).unwrap(),
            b"INIT-BOOT-DATA"
        );
    }
}
