//! Qualcomm Anti-Rollback (ARB) metadata scanner.
//!
//! The original otaripper ARB implementation was written by Syed Insaf.
//! This version extends that implementation with:
//! - hash-table v8 OEM metadata offsets (plus legacy and aligned-scan fallbacks),
//! - embedded ELF64 scanning for multi-image bootloader partitions, and
//! - maximum-ARB selection across all present signed bootloader partitions.
//!
//! Those improvements were informed by the detection approach in
//! Bartixxx32/OnePlus-antirollchecker and the original xbl_config ARB concept
//! from Jonas Salo (koaaN)/arbextract. No code was copied from either project.

use std::collections::{BTreeMap, HashMap};
use std::fs::{File, write};
use std::io::{self, BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};

use crate::cmd::Cmd;
use crate::cmd::extractor::Extractor;
use serde::Serialize;
use zip::ZipArchive;

fn find_files_in_dir(dir: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        // Use symlink_metadata so a symlink pointing at an ancestor (or at
        // itself) is NOT followed. Path::is_dir follows links, which let a
        // crafted directory recurse unboundedly: the kernel eventually returns
        // ENAMETOOLONG so the walk usually ends in a clean error, but with a
        // larger stack frame it overflows instead, and with several loops the
        // paths grow exponentially and the scan effectively hangs.
        let is_dir = entry
            .file_type()
            .map(|t| t.is_dir())
            .unwrap_or_else(|_| path.symlink_metadata().map(|m| m.is_dir()).unwrap_or(false));
        if is_dir {
            find_files_in_dir(&path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}

const EI_CLASS: usize = 4;
const EI_DATA: usize = 5;
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];

/// Signed bootloader partitions that may carry a Qualcomm ARB fuse index.
/// ARB is per-partition: e.g. `tz` can be ahead of `xbl_config`, so the scanner
/// reports the highest parseable value across every present candidate.
const ARB_PARTITION_CANDIDATES: [&str; 8] = [
    "xbl_config",
    "tz",
    "xbl",
    "abl",
    "uefi",
    "hyp",
    "keymaster",
    "xbl_ramdump",
];

const MAX_PARTITION_SIZE: u64 = 16 * 1024 * 1024;
const MAX_EMBEDDED_ELF_SCAN: usize = 64;

const HASH_HDR_SIZE: usize = 36;
const HASH_SCAN_MAX: usize = 0x1000;
const HASH_READ_LIMIT: usize = 0x8000; // 32 KiB covers max scan + header + common + qti + oem
const MAX_SEGMENT_SIZE: u64 = 20 * 1024 * 1024; // 20 MB safety cap
const MAX_MAJOR: u32 = 10;
const MAX_MINOR: u32 = 10;
const MAX_ARB: u32 = 128;

#[derive(Serialize)]
struct PartitionSummary {
    major: u32,
    minor: u32,
    arb: u32,
}

#[derive(Serialize)]
struct ArbMetadata {
    device_model: String,
    update_label: String,

    image: String,
    major: u32,
    minor: u32,
    arb: u32,
    hash_offset: u64,
    hash_size: u64,
    partition: String,
    partitions: BTreeMap<String, PartitionSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedArb {
    major: u32,
    minor: u32,
    arb: u32,
    hash_offset: u64,
    hash_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PartitionArb {
    partition: String,
    parsed: ParsedArb,
}

#[derive(Debug, Clone, Copy)]
struct HashHeader {
    offset: usize,
    version: u32,
    common: usize,
    qti: usize,
}

// helpers
fn read_le16(buf: &[u8], off: usize) -> Option<u16> {
    buf.get(off..)?
        .first_chunk()
        .map(|b| u16::from_le_bytes(*b))
}

fn read_le32(buf: &[u8], off: usize) -> Option<u32> {
    buf.get(off..)?
        .first_chunk()
        .map(|b| u32::from_le_bytes(*b))
}

fn read_le64(buf: &[u8], off: usize) -> Option<u64> {
    buf.get(off..)?
        .first_chunk()
        .map(|b| u64::from_le_bytes(*b))
}

fn plausible_record(major: u32, minor: u32, arb: u32, reserved: u32) -> bool {
    major <= MAX_MAJOR && minor <= MAX_MINOR && arb < MAX_ARB && reserved == 0
}

fn read_record(buf: &[u8], off: usize) -> Option<(u32, u32, u32, u32)> {
    Some((
        read_le32(buf, off)?,
        read_le32(buf, off.checked_add(4)?)?,
        read_le32(buf, off.checked_add(8)?)?,
        read_le32(buf, off.checked_add(12)?)?,
    ))
}

fn find_hash_header(seg: &[u8]) -> Option<HashHeader> {
    for off in (0..HASH_SCAN_MAX.min(seg.len())).step_by(4) {
        if off + HASH_HDR_SIZE > seg.len() {
            break;
        }

        let version = read_le32(seg, off)?;
        let common_sz = read_le32(seg, off + 4)? as usize;
        let qti_sz = read_le32(seg, off + 8)? as usize;
        let oem_sz = read_le32(seg, off + 12)? as usize;
        let hash_tbl_sz = read_le32(seg, off + 16)? as usize;

        if !(1..=10).contains(&version) {
            continue;
        }
        if common_sz > 0x1000 || qti_sz > 0x1000 || oem_sz > 0x4000 {
            continue;
        }
        // SHA-256 tables are multiples of 32 and SHA-384 tables multiples of 48;
        // both are multiples of 16.
        if hash_tbl_sz == 0 || !hash_tbl_sz.is_multiple_of(16) {
            continue;
        }
        if off + HASH_HDR_SIZE + common_sz + qti_sz + oem_sz > seg.len() {
            continue;
        }

        return Some(HashHeader {
            offset: off,
            version,
            common: common_sz,
            qti: qti_sz,
        });
    }
    None
}

fn parsed_from_segment(
    seg: &[u8],
    header: HashHeader,
    hash_offset: u64,
    hash_size: u64,
) -> Option<ParsedArb> {
    let common_qti = header.common.checked_add(header.qti)?;

    // The hash header has a 4-byte prefix before the version field. Legacy
    // (v7 and older) headers are 40 bytes; v8 adds an extra 16-byte field.
    // Measured from the version field, the OEM metadata therefore starts at
    // +36 for legacy and +52 for v8.
    let proper_off = header
        .offset
        .checked_add(if header.version >= 8 { 52 } else { 36 })?
        .checked_add(common_qti)?;
    if let Some((major, minor, arb, reserved)) = read_record(seg, proper_off)
        && plausible_record(major, minor, arb, reserved)
        && (header.version < 8 || major >= 1)
    {
        return Some(ParsedArb {
            major,
            minor,
            arb,
            hash_offset,
            hash_size,
        });
    }

    let classic_off = header
        .offset
        .checked_add(HASH_HDR_SIZE)?
        .checked_add(common_qti)?;
    if let Some((major, minor, arb, reserved)) = read_record(seg, classic_off)
        && plausible_record(major, minor, arb, reserved)
    {
        return Some(ParsedArb {
            major,
            minor,
            arb,
            hash_offset,
            hash_size,
        });
    }

    // Some newer layouts shift the OEM record by an extra 16-byte hash-table
    // entry. Records are 16-byte aligned, so scan at that granularity and
    // require a real major version while in this fallback path.
    let limit = seg
        .len()
        .saturating_sub(16)
        .min(classic_off.saturating_add(0x400));
    let mut pos = classic_off.checked_add(16)?;
    while pos <= limit {
        if let Some((major, minor, arb, reserved)) = read_record(seg, pos)
            && (1..=MAX_MAJOR).contains(&major)
            && plausible_record(major, minor, arb, reserved)
        {
            return Some(ParsedArb {
                major,
                minor,
                arb,
                hash_offset,
                hash_size,
            });
        }
        pos = pos.checked_add(16)?;
    }
    None
}

fn parse_single_elf64(data: &[u8], base: usize) -> Option<ParsedArb> {
    let image_len = data.len().checked_sub(base)?;
    if image_len < 64 {
        return None;
    }

    let phoff = usize::try_from(read_le64(data, base + 0x20)?).ok()?;
    let phentsize = read_le16(data, base + 0x36)? as usize;
    let phnum = read_le16(data, base + 0x38)? as usize;
    if phentsize < 56 || phnum == 0 || phnum > 256 {
        return None;
    }
    let table_len = phnum.checked_mul(phentsize)?;
    let table_end = phoff.checked_add(table_len)?;
    if table_end > image_len {
        return None;
    }

    let mut candidates: Vec<(u64, u64)> = Vec::new();
    for i in 0..phnum {
        let pos = base + phoff + i * phentsize;
        let Some(p_type) = read_le32(data, pos) else {
            continue;
        };
        let Some(p_flags) = read_le32(data, pos + 4) else {
            continue;
        };
        let Some(p_offset) = read_le64(data, pos + 8) else {
            continue;
        };
        let Some(p_filesz) = read_le64(data, pos + 32) else {
            continue;
        };
        if p_filesz == 0
            || p_offset
                .checked_add(p_filesz)
                .is_none_or(|end| end > image_len as u64)
            || p_filesz > MAX_SEGMENT_SIZE
        {
            continue;
        }

        // The hash segment is typically PT_NULL; some images carry it in a
        // non-executable segment instead, so accept non-exec segments as well.
        let size_ok = if p_type == 0 {
            p_filesz > 0x100
        } else {
            p_filesz >= HASH_HDR_SIZE as u64
        };
        if size_ok && (p_type == 0 || (p_flags & 0x1) == 0) {
            candidates.push((p_offset, p_filesz));
        }
    }

    let mut best: Option<ParsedArb> = None;
    for (p_offset, p_filesz) in candidates {
        let off = usize::try_from(p_offset).ok()?;
        let seg_start = base.checked_add(off)?;
        let read_len = (p_filesz as usize).min(HASH_READ_LIMIT);
        let seg_end = seg_start.checked_add(read_len)?;
        let Some(seg) = data.get(seg_start..seg_end) else {
            continue;
        };
        let Some(header) = find_hash_header(seg) else {
            continue;
        };
        if let Some(parsed) = parsed_from_segment(seg, header, p_offset, p_filesz)
            && best.is_none_or(|b| parsed.arb > b.arb)
        {
            best = Some(parsed);
        }
    }
    best
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let first = *needle.first()?;
    let last_start = haystack.len().checked_sub(needle.len())?;
    let mut i = 0;
    while i <= last_start {
        if haystack[i] == first && &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Extract the highest ARB metadata record from one partition image.
///
/// Some partitions (for example OnePlus 13 `xbl`) are multi-image containers
/// with ELF32 wrappers around embedded ELF64 images. Scan all embedded ELF64
/// headers (up to a bounded count) and return the highest plausible ARB.
fn parse_arb_image(data: &[u8]) -> Option<ParsedArb> {
    if data.len() < 4 {
        return None;
    }
    let mut best: Option<ParsedArb> = None;
    let mut search_from = 0usize;
    let mut scanned = 0usize;
    while scanned < MAX_EMBEDDED_ELF_SCAN && search_from < data.len() {
        let Some(rel) = find_subslice(&data[search_from..], &ELF_MAGIC) else {
            break;
        };
        let off = search_from + rel;
        scanned += 1;
        if off + 64 <= data.len()
            && data[off + EI_CLASS] == ELFCLASS64
            && data[off + EI_DATA] == ELFDATA2LSB
            && let Some(parsed) = parse_single_elf64(data, off)
            && best.is_none_or(|b| parsed.arb > b.arb)
        {
            best = Some(parsed);
        }
        search_from = off + ELF_MAGIC.len();
    }
    best
}

fn select_best_arb(results: &[PartitionArb]) -> Option<&PartitionArb> {
    let mut best: Option<&PartitionArb> = None;
    for result in results {
        if best.is_none_or(|b| result.parsed.arb > b.parsed.arb) {
            best = Some(result);
        }
    }
    best
}

fn candidate_name_for_entry(name: &str) -> Option<String> {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase();
    let stem = base
        .strip_suffix(".img")
        .or_else(|| base.strip_suffix(".elf"))
        .unwrap_or(&base);
    ARB_PARTITION_CANDIDATES
        .iter()
        .find(|candidate| **candidate == stem)
        .map(|candidate| (*candidate).to_string())
}

fn partition_name_from_path(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("bootloader");
    if let Some(candidate) = candidate_name_for_entry(name) {
        return candidate;
    }
    let base = name.to_ascii_lowercase();
    base.strip_suffix(".img")
        .or_else(|| base.strip_suffix(".elf"))
        .unwrap_or(&base)
        .to_string()
}

#[cfg(feature = "remote")]
fn partition_name_from_url(url: &str) -> String {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let name = without_query.rsplit('/').next().unwrap_or("remote.img");
    partition_name_from_path(Path::new(name))
}

fn candidate_order(partition: &str) -> usize {
    ARB_PARTITION_CANDIDATES
        .iter()
        .position(|candidate| *candidate == partition)
        .unwrap_or(ARB_PARTITION_CANDIDATES.len())
}

fn add_partition_result(results: &mut Vec<PartitionArb>, partition: String, parsed: ParsedArb) {
    if let Some(existing) = results.iter_mut().find(|r| r.partition == partition) {
        if parsed.arb > existing.parsed.arb {
            existing.parsed = parsed;
        }
    } else {
        results.push(PartitionArb { partition, parsed });
    }
}

fn read_image_limited(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Ok(None);
    }
    if meta.len() > MAX_PARTITION_SIZE {
        println!(
            "[arbscan] Skipping oversized image ({} bytes): {}",
            meta.len(),
            path.file_name().and_then(|n| n.to_str()).unwrap_or("image")
        );
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    File::open(path)?
        .take(MAX_PARTITION_SIZE + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PARTITION_SIZE {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn read_zip_entry_limited<R: Read>(
    entry: &mut R,
    declared_size: u64,
) -> io::Result<Option<Vec<u8>>> {
    if declared_size > MAX_PARTITION_SIZE {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(declared_size as usize);
    entry.take(MAX_PARTITION_SIZE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PARTITION_SIZE {
        return Ok(None);
    }
    Ok(Some(bytes))
}

/// Extract whatever signed bootloader candidate partitions exist from a
/// payload/factory/EDL archive using otaripper's extraction engine, then parse
/// every extracted candidate image.
fn extract_candidate_images<F>(path: &Path, run_extractor: F) -> anyhow::Result<Vec<PartitionArb>>
where
    F: FnOnce(&Cmd) -> anyhow::Result<()>,
{
    let temp_dir = tempfile::tempdir()?;
    let cmd = Cmd {
        subcmd: None,
        list: false,
        threads: None,
        output_dir: Some(temp_dir.path().to_path_buf()),
        partitions: ARB_PARTITION_CANDIDATES
            .iter()
            .map(|name| (*name).to_string())
            .collect(),
        no_verify: true,
        strict: false,
        print_hash: false,
        sanity: false,
        stats: false,
        no_open: true,
        positional_payload: Some(path.to_path_buf()),
        quiet: true,
        ignore_missing_partitions: true,
    };
    run_extractor(&cmd)?;

    let mut files = Vec::new();
    find_files_in_dir(temp_dir.path(), &mut files)?;
    let mut results = Vec::new();
    for file in files {
        let Some(partition) = file
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(candidate_name_for_entry)
        else {
            continue;
        };
        let Some(bytes) = read_image_limited(&file)? else {
            continue;
        };
        if let Some(parsed) = parse_arb_image(&bytes) {
            add_partition_result(&mut results, partition, parsed);
        }
    }
    Ok(results)
}

fn scan_directory_candidates(dir: &Path) -> anyhow::Result<(bool, Vec<PartitionArb>)> {
    let mut files = Vec::new();
    find_files_in_dir(dir, &mut files)?;
    let mut found = false;
    let mut results = Vec::new();
    for file in files {
        let Some(partition) = file
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(candidate_name_for_entry)
        else {
            continue;
        };
        found = true;
        let Some(bytes) = read_image_limited(&file)? else {
            continue;
        };
        if let Some(parsed) = parse_arb_image(&bytes) {
            add_partition_result(&mut results, partition, parsed);
        }
    }
    Ok((found, results))
}

fn scan_direct_zip_candidates<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
) -> anyhow::Result<(bool, Vec<PartitionArb>)> {
    let mut entries = Vec::new();
    for name in archive.file_names() {
        let Ok(name) = name else {
            continue;
        };
        if let Some(partition) = candidate_name_for_entry(&name) {
            entries.push((name.into_owned(), partition));
        }
    }
    if entries.is_empty() {
        return Ok((false, Vec::new()));
    }

    let mut results = Vec::new();
    for (name, partition) in entries {
        let Ok(mut entry) = archive.by_name(&name) else {
            continue;
        };
        let declared_size = entry.size();
        let Some(bytes) = read_zip_entry_limited(&mut entry, declared_size)? else {
            continue;
        };
        if let Some(parsed) = parse_arb_image(&bytes) {
            add_partition_result(&mut results, partition, parsed);
        }
    }
    Ok((true, results))
}

fn ask_yes_no(prompt: &str) -> bool {
    print!("{}", prompt);
    let _ = io::stdout().flush();
    let mut input = String::new();
    let _ = io::stdin().read_line(&mut input);
    matches!(input.trim().to_lowercase().as_str(), "y" | "yes")
}

fn ask_string(prompt: &str) -> String {
    print!("{}", prompt);
    let _ = io::stdout().flush();
    let mut input = String::new();
    let _ = io::stdin().read_line(&mut input);
    input.trim().to_string()
}

fn json_filename(device_model: &str, update_label: &str, arb: u32, input: &Path) -> String {
    let mut stem = String::new();

    // Trim leading/trailing whitespace, slashes, and backslashes
    let dev = device_model.trim_matches(|c| c == '/' || c == '\\' || c == ' ' || c == '\t');
    let upd = update_label.trim_matches(|c| c == '/' || c == '\\' || c == ' ' || c == '\t');

    if !dev.is_empty() || !upd.is_empty() {
        let dev_lower = dev.to_lowercase();
        let upd_lower = upd.to_lowercase();
        let upd_includes_dev = !dev.is_empty()
            && !upd.is_empty()
            && (upd_lower == dev_lower
                || upd_lower
                    .strip_prefix(&dev_lower)
                    .is_some_and(|rest| rest.starts_with(['_', '-', '.', ' '])));

        if !dev.is_empty() && !upd_includes_dev {
            stem.push_str(dev);
        }
        if !upd.is_empty() {
            if !stem.is_empty() {
                stem.push('_');
            }
            stem.push_str(upd);
        }
    } else {
        // Fall back to the original file/URL stem parsing
        let full_str = input.to_string_lossy();
        let is_url = full_str.starts_with("http://") || full_str.starts_with("https://");

        let base_name = if is_url {
            // Strip query parameters first
            let without_query = match full_str.find('?') {
                Some(pos) => &full_str[..pos],
                None => &full_str,
            };
            // Extract the last component after '/'
            match without_query.rfind('/') {
                Some(pos) => &without_query[pos + 1..],
                None => without_query,
            }
        } else {
            // Otherwise, treat as a local path and use Rust's standard file_stem
            input
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("output")
        };

        // Strip extension (like .zip) if present, but only if it's a URL (local file_stem already stripped it)
        let mut extracted_stem = base_name;
        if is_url
            && let Some(s) = Path::new(extracted_stem)
                .file_stem()
                .and_then(|s| s.to_str())
        {
            extracted_stem = s;
        }
        stem.push_str(extracted_stem);
    }

    // Sanitize any remaining characters that are illegal in Windows/Linux filesystems
    let sanitized: String = stem
        .chars()
        .map(|c| match c {
            '/' | '\\' | '?' | '%' | '*' | ':' | '|' | '"' | '<' | '>' | ' ' => '_',
            _ => c,
        })
        .collect();

    let final_stem = if sanitized.is_empty() {
        "output".to_string()
    } else {
        sanitized
    };
    format!("{}_ARB({}).json", final_stem, arb)
}

pub fn run(no_json: bool, path: &Path) -> anyhow::Result<()> {
    let path_str = path.to_str().unwrap_or("");
    let is_url = path_str.starts_with("http://") || path_str.starts_with("https://");
    let mut metadata: Option<HashMap<String, String>> = None;
    let mut results;

    if is_url {
        #[cfg(feature = "remote")]
        {
            println!("[arbscan] Connecting to remote server...");
            let client = crate::remote::build_http_client()?;
            let spinner = indicatif::ProgressBar::new_spinner();
            spinner.set_style(
                indicatif::ProgressStyle::with_template("{spinner:.cyan.bold} {msg}").unwrap(),
            );
            spinner.enable_steady_tick(std::time::Duration::from_millis(69));

            let mut reader =
                crate::remote::CachingHttpReader::new(client.clone(), path_str, &spinner)?;
            spinner.finish_and_clear();

            let mut magic = [0u8; 4];
            reader.read_exact(&mut magic)?;
            reader.seek(std::io::SeekFrom::Start(0))?;

            if magic == ELF_MAGIC {
                println!("[arbscan] Remote ELF image detected. Downloading to scan...");
                let len = reader.length();
                anyhow::ensure!(len >= 64, "Remote ELF image is too small to scan");
                anyhow::ensure!(
                    len <= MAX_PARTITION_SIZE,
                    "Remote ELF image is too large to scan ({} bytes)",
                    len
                );
                let pb = indicatif::ProgressBar::hidden();
                let data = crate::remote::fetch_http_chunk(
                    &client,
                    path_str,
                    0,
                    len as usize,
                    &pb,
                    len as usize,
                )?;
                let mut found = Vec::new();
                if let Some(parsed) = parse_arb_image(&data) {
                    found.push(PartitionArb {
                        partition: partition_name_from_url(path_str),
                        parsed,
                    });
                }
                results = found;
            } else if &magic == b"CrAU" {
                println!(
                    "[arbscan] Raw payload.bin detected. Extracting bootloader candidate partitions temporarily..."
                );
                results = extract_candidate_images(path, |cmd| {
                    let extractor = Extractor { cmd };
                    extractor.run_remote_preopened(path_str, client.clone(), 0)
                })?;
            } else if &magic == b"PK\x03\x04" {
                // Inspect the remote ZIP once to extract metadata and decide between
                // payload extraction, direct EDL image scanning, or nested factory extraction.
                let (payload_offset, direct_found, direct_results) = {
                    let mut archive = ZipArchive::new(&mut reader)?;
                    metadata = super::metadata::extract_metadata_from_zip(&mut archive);
                    let payload_offset = match archive.by_name("payload.bin") {
                        Ok(zipfile) => {
                            anyhow::ensure!(
                                zipfile.compression() == zip::CompressionMethod::Stored,
                                "Remote ZIP streaming requires payload.bin to be STORED (uncompressed), found {:?}",
                                zipfile.compression()
                            );
                            let Some(data_start) = zipfile.data_start() else {
                                anyhow::bail!(
                                    "Failed to determine the starting byte offset of payload.bin inside the remote ZIP"
                                );
                            };
                            Some(data_start)
                        }
                        Err(_) => None,
                    };
                    if payload_offset.is_some() {
                        (payload_offset, true, Vec::new())
                    } else {
                        let (found, direct_results) = scan_direct_zip_candidates(&mut archive)?;
                        (None, found, direct_results)
                    }
                };

                if let Some(base_offset) = payload_offset {
                    println!(
                        "[arbscan] OTA package detected. Extracting bootloader candidate partitions temporarily..."
                    );
                    results = extract_candidate_images(path, |cmd| {
                        let extractor = Extractor { cmd };
                        extractor.run_remote_preopened(path_str, client.clone(), base_offset)
                    })?;
                } else if direct_found {
                    results = direct_results;
                } else {
                    println!(
                        "[arbscan] Factory firmware zip detected. Extracting bootloader candidate partitions temporarily..."
                    );
                    results = extract_candidate_images(path, |cmd| {
                        let extractor = Extractor { cmd };
                        extractor.run()
                    })?;
                }
            } else {
                anyhow::bail!(
                    "Unsupported file format or invalid magic bytes. Only ELF images, OTA zip files, raw payload.bin, or EDL/factory zip packages are supported."
                );
            }
        }
        #[cfg(not(feature = "remote"))]
        {
            anyhow::bail!("HTTP remote URL streaming is not supported in this build!");
        }
    } else if path.is_dir() {
        metadata = super::metadata::fetch_metadata(path_str);
        println!("[arbscan] Directory detected. Scanning bootloader candidate images...");
        let (found, found_results) = scan_directory_candidates(path)?;
        anyhow::ensure!(
            found,
            "No valid bootloader candidate (xbl_config.img/elf, tz.img/elf, xbl.img/elf, or other signed bootloader partitions) found in the directory!"
        );
        results = found_results;
    } else {
        // Local file
        let mut magic = [0u8; 4];
        if let Ok(mut f) = File::open(path) {
            let _ = f.read_exact(&mut magic);
        }
        if magic == ELF_MAGIC {
            let partition = partition_name_from_path(path);
            let mut found = Vec::new();
            if let Some(bytes) = read_image_limited(path)?
                && let Some(parsed) = parse_arb_image(&bytes)
            {
                found.push(PartitionArb { partition, parsed });
            }
            results = found;
        } else if &magic == b"CrAU" {
            println!(
                "[arbscan] Raw payload.bin detected. Extracting bootloader candidate partitions temporarily..."
            );
            results = extract_candidate_images(path, |cmd| {
                let extractor = Extractor { cmd };
                extractor.run_without_metadata()
            })?;
        } else if &magic == b"PK\x03\x04" {
            let file = File::open(path)?;
            let mut archive = ZipArchive::new(BufReader::with_capacity(256 * 1024, file))?;
            metadata = super::metadata::extract_metadata_from_zip(&mut archive);
            let has_payload = archive.by_name("payload.bin").is_ok();
            if has_payload {
                drop(archive);
                println!(
                    "[arbscan] OTA package detected. Extracting bootloader candidate partitions temporarily..."
                );
                results = extract_candidate_images(path, |cmd| {
                    let extractor = Extractor { cmd };
                    extractor.run_without_metadata()
                })?;
            } else {
                let (found_direct, direct_results) = scan_direct_zip_candidates(&mut archive)?;
                drop(archive);
                if found_direct {
                    results = direct_results;
                } else {
                    println!(
                        "[arbscan] Factory firmware zip detected. Extracting bootloader candidate partitions temporarily..."
                    );
                    results = extract_candidate_images(path, |cmd| {
                        let extractor = Extractor { cmd };
                        extractor.run_without_metadata()
                    })?;
                }
            }
        } else {
            anyhow::bail!(
                "Unsupported file format or invalid magic bytes. Only ELF images, OTA zip files, raw payload.bin, or EDL/factory zip packages/directories are supported."
            );
        }
    }

    results.sort_by_key(|result| candidate_order(&result.partition));
    let Some(best) = select_best_arb(&results) else {
        anyhow::bail!("Valid OEM ARB metadata not found in any bootloader partition candidate");
    };
    let best_parsed = best.parsed;

    let input_name = if is_url {
        path_str
            .split(['?', '#'])
            .next()
            .unwrap_or(path_str)
            .rsplit('/')
            .next()
            .unwrap_or("remote")
            .to_string()
    } else {
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("input")
            .to_string()
    };
    println!("[arbscan] Analyzing: {}\n", input_name);

    if results.len() > 1 {
        println!("Bootloader ARB Summary");
        println!("──────────────────────");
        for result in &results {
            println!(
                "  {:<14} : ARB {} (Major {}, Minor {})",
                result.partition, result.parsed.arb, result.parsed.major, result.parsed.minor
            );
        }
        println!();
    }

    println!("OEM Metadata");
    println!("────────────");
    println!("  Major Version : {}", best_parsed.major);
    println!("  Minor Version : {}", best_parsed.minor);
    println!("  ARB Index     : {}", best_parsed.arb);
    println!("  Partition     : {}", best.partition);

    if !no_json && ask_yes_no("\nWrite JSON output? [y/N]: ") {
        let mut device_model = String::new();
        let mut update_label = String::new();
        let mut fully_auto = false;

        if let Some(meta) = &metadata {
            if let Some(ver) = meta.get("version_name").or(meta.get("ota_target_version")) {
                update_label = ver.clone();
                fully_auto = true;
            }
            if let Some(dev) = meta
                .get("post-device")
                .or(meta.get("pre-device"))
                .or(meta.get("product_name"))
                .or(meta.get("product_model"))
            {
                device_model = dev.clone();
            }
        }

        if fully_auto {
            // We have a solid OS version, skip the device model prompt entirely
            if !device_model.is_empty() {
                println!("Device model      : {}", device_model);
            }
            println!("Update / build    : {}", update_label);
        } else {
            // We couldn't confidently extract the version, ask the user
            if !device_model.is_empty() {
                let input = ask_string(&format!("Device model (default: {}): ", device_model));
                if !input.trim().is_empty() {
                    device_model = input.trim().to_string();
                }
            } else {
                device_model = ask_string("Device model      : ");
            }

            update_label = ask_string("Update / build    : ");
        }

        let partitions = results
            .iter()
            .map(|result| {
                (
                    result.partition.clone(),
                    PartitionSummary {
                        major: result.parsed.major,
                        minor: result.parsed.minor,
                        arb: result.parsed.arb,
                    },
                )
            })
            .collect();

        let meta = ArbMetadata {
            device_model,
            update_label,
            image: path.display().to_string(),
            major: best_parsed.major,
            minor: best_parsed.minor,
            arb: best_parsed.arb,
            hash_offset: best_parsed.hash_offset,
            hash_size: best_parsed.hash_size,
            partition: best.partition.clone(),
            partitions,
        };

        let out = json_filename(&meta.device_model, &meta.update_label, meta.arb, path);
        write(&out, serde_json::to_string_pretty(&meta)?)?;
        println!("\n✔ JSON written: {}", out);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_le16(buf: &mut [u8], off: usize, value: u16) {
        buf[off..off + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn put_le32(buf: &mut [u8], off: usize, value: u32) {
        buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put_le64(buf: &mut [u8], off: usize, value: u64) {
        buf[off..off + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn sample_elf(arb: u32, major: u32, minor: u32, version: u32) -> Vec<u8> {
        let mut buf = vec![0u8; 0x400];
        buf[0..4].copy_from_slice(&ELF_MAGIC);
        buf[4] = ELFCLASS64;
        buf[5] = ELFDATA2LSB;
        buf[6] = 1;
        put_le64(&mut buf, 0x20, 64);
        put_le16(&mut buf, 0x36, 56);
        put_le16(&mut buf, 0x38, 1);

        // Single PT_NULL hash segment at file offset 0x100, size 0x300.
        put_le32(&mut buf, 64, 0);
        put_le64(&mut buf, 72, 0x100);
        put_le64(&mut buf, 96, 0x300);

        let hash_start = 0x100;
        let header_off = 4;
        put_le32(&mut buf, hash_start + header_off, version);
        put_le32(&mut buf, hash_start + header_off + 16, 16); // hash_tbl_sz % 16 == 0
        let record = hash_start + header_off - 4 + if version >= 8 { 56 } else { 40 };
        put_le32(&mut buf, record, major);
        put_le32(&mut buf, record + 4, minor);
        put_le32(&mut buf, record + 8, arb);
        put_le32(&mut buf, record + 12, 0);
        buf
    }

    #[test]
    fn parses_hash_table_v8_record() {
        let image = sample_elf(1, 4, 0, 8);
        assert_eq!(
            parse_arb_image(&image),
            Some(ParsedArb {
                major: 4,
                minor: 0,
                arb: 1,
                hash_offset: 0x100,
                hash_size: 0x300,
            })
        );
    }

    #[test]
    fn parses_legacy_hash_table_record() {
        let image = sample_elf(0, 3, 0, 7);
        assert_eq!(
            parse_arb_image(&image),
            Some(ParsedArb {
                major: 3,
                minor: 0,
                arb: 0,
                hash_offset: 0x100,
                hash_size: 0x300,
            })
        );
    }

    #[test]
    fn scans_embedded_elf64_and_selects_highest_arb() {
        let mut buf = vec![0u8; 0x100 + 0x400 + 0x400];
        buf[0..4].copy_from_slice(&ELF_MAGIC);
        buf[4] = 1; // top-level ELF32 wrapper is skipped
        let first = sample_elf(0, 3, 0, 7);
        let second = sample_elf(2, 4, 1, 8);
        buf[0x100..0x500].copy_from_slice(&first);
        buf[0x500..0x900].copy_from_slice(&second);
        assert_eq!(
            parse_arb_image(&buf),
            Some(ParsedArb {
                major: 4,
                minor: 1,
                arb: 2,
                hash_offset: 0x100,
                hash_size: 0x300,
            })
        );
    }

    #[test]
    fn select_best_arb_uses_maximum_across_partitions() {
        let results = vec![
            PartitionArb {
                partition: "xbl_config".to_string(),
                parsed: ParsedArb {
                    major: 4,
                    minor: 0,
                    arb: 0,
                    hash_offset: 0,
                    hash_size: 0,
                },
            },
            PartitionArb {
                partition: "tz".to_string(),
                parsed: ParsedArb {
                    major: 4,
                    minor: 0,
                    arb: 1,
                    hash_offset: 0,
                    hash_size: 0,
                },
            },
        ];
        assert_eq!(select_best_arb(&results).unwrap().partition, "tz");
    }

    #[test]
    fn candidate_names_match_images_and_elfs() {
        assert_eq!(
            candidate_name_for_entry("RADIO/xbl_config.img").as_deref(),
            Some("xbl_config")
        );
        assert_eq!(candidate_name_for_entry("tz.elf").as_deref(), Some("tz"));
        assert_eq!(candidate_name_for_entry("boot.img"), None);
        assert_eq!(
            ARB_PARTITION_CANDIDATES.len(),
            8,
            "candidate list should cover all signed bootloader partitions"
        );
    }

    // ---- [A3] regression: symlink loops must not cause unbounded recursion ----

    #[test]
    fn find_files_in_dir_does_not_follow_directory_symlinks() {
        let root = std::env::temp_dir().join("otaripper_arbscan_symlink_test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("xbl_config.img"), b"x").unwrap();
        std::fs::write(root.join("sub").join("inner.img"), b"y").unwrap();

        // A self-referential symlink. Before the fix, is_dir() followed this
        // and recursion descended forever.
        #[cfg(unix)]
        std::os::unix::fs::symlink(&root, root.join("selfloop")).unwrap();
        #[cfg(not(unix))]
        std::fs::write(root.join("selfloop"), b"z").unwrap();

        let mut files = Vec::new();
        // Must terminate rather than overflow the stack or hang.
        find_files_in_dir(&root, &mut files).unwrap();

        // Real files are still collected.
        let names: Vec<String> = files
            .iter()
            .filter_map(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()))
            .collect();
        assert!(names.contains(&"xbl_config.img".to_string()));
        assert!(names.contains(&"inner.img".to_string()));

        // The symlink is never traversed, so no path contains it more than once.
        let escaped: Vec<_> = files
            .iter()
            .filter(|p| {
                let s = p.to_string_lossy();
                s.matches("selfloop").count() > 1
            })
            .collect();
        assert!(escaped.is_empty(), "symlink was followed: {escaped:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_files_in_dir_terminates_on_mutual_symlink_loop() {
        let root = std::env::temp_dir().join("otaripper_arbscan_mutual_loop_test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        #[cfg(unix)]
        {
            // a -> b, b -> a : a classic two-node loop.
            std::os::unix::fs::symlink(root.join("b"), root.join("a")).unwrap();
            std::os::unix::fs::symlink(root.join("a"), root.join("b")).unwrap();

            let mut files = Vec::new();
            find_files_in_dir(&root, &mut files).unwrap();
            // Both are symlinks-to-directories, so neither is recursed into.
            assert_eq!(files.len(), 2);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn json_filename_deduplicates_model_prefix() {
        let p = Path::new("firmware.zip");
        assert_eq!(
            json_filename("PJZ110", "PJZ110_16.0.5.701(CN01)_260303", 1, p),
            "PJZ110_16.0.5.701(CN01)_260303_ARB(1).json"
        );
        assert_eq!(
            json_filename("pjz110", "PJZ110_16.0.5.701", 0, p),
            "PJZ110_16.0.5.701_ARB(0).json"
        );
        // Should not strip when device_model is only a partial prefix of another token
        assert_eq!(
            json_filename("OP12", "OP120_1.0", 0, p),
            "OP12_OP120_1.0_ARB(0).json"
        );
        // Normal concatenation when update_label does not include device_model
        assert_eq!(
            json_filename("op12", "10.1.100", 0, p),
            "op12_10.1.100_ARB(0).json"
        );
    }
}
