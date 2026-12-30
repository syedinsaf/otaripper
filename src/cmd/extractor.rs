use crate::payload::Payload;
use crate::proto::chromeos_update_engine::install_operation::Type;
use crate::proto::chromeos_update_engine::{
    DeltaArchiveManifest, InstallOperation, PartitionUpdate,
};
use anyhow::{Context, Result, bail, ensure};

use crate::cmd::SubCmd;
use bzip2::bufread::BzDecoder;
use jiff::ZonedDateTime;

use console::Style;
use crossbeam_channel::unbounded;
use ctrlc;
use indicatif::{MultiProgress, ProgressBar, ProgressFinish, ProgressStyle};
use memmap2::{Mmap, MmapMut};
use prost::Message;
use rayon::{ThreadPool, ThreadPoolBuilder};
use ring::digest::{Context as DigestContext, SHA256, digest};
use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::path::Component;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use std::{env, slice};
use sysinfo::{MemoryRefreshKind, RefreshKind};
use tempfile::NamedTempFile;
use zip::ZipArchive;

use super::simd::*;

// ===== Android OTA limits =====
const MIN_BLOCK_SIZE: usize = 512;
const MAX_BLOCK_SIZE: usize = 16 * 1024 * 1024;
const HEAVY_REPLACE_THRESHOLD: usize = 2 * 1024 * 1024;
const NT_MIN_PARTITION_SIZE: usize = 64 * 1024 * 1024;
#[cfg(feature = "remote")]
const REMOTE_COALESCE_MAX: usize = 8 * 1024 * 1024;

// ===== Thread-local Buffers & Reusable Decompressors =====
thread_local! {
    /// 1MB buffer utilized by `run_op_replace` to amortize Rayon allocation costs
    /// and to ensure SIMD streaming (non-temporal writes) can trigger for decompressed payloads.
    static COPY_BUFFER: RefCell<Vec<u8>> = RefCell::new(vec![0; 1024 * 1024]);

    /// Reusable Zstandard decompression context per Rayon worker thread.
    static ZSTD_DECOMPRESSOR: RefCell<Option<zstd::bulk::Decompressor<'static>>> =
        const { RefCell::new(None) };
}

pub enum PayloadSource {
    Mapped(Mmap),
    MappedOffset(Mmap, usize),
    Owned(Vec<u8>),
    Temp(Mmap, NamedTempFile),
    #[cfg(feature = "remote")]
    Remote {
        manifest_buf: Vec<u8>,
        url: String,
        payload_base_offset: u64,
        client: reqwest::blocking::Client,
    },
}

pub(crate) enum InputSource {
    Payload(PayloadSource, Option<HashMap<String, String>>),
    Factory(super::factory::FactoryInput),
}

#[repr(transparent)]
#[derive(Clone, Copy)]
struct PartitionPtr(*mut u8);

// SAFETY:
// - Pointer comes from Arc<MmapMut>
// - validate_non_overlapping_extents guarantees no aliasing
// - rayon::scope prevents threads from outliving the mmap
unsafe impl Send for PartitionPtr {}
// SAFETY: Same invariants as Send; threads only access disjoint extents.
unsafe impl Sync for PartitionPtr {}

#[derive(Clone)]
struct Stat {
    name: String,
    bytes: u64,
    ms: u128,
    open_ms: u128,
    fetch_hash_ms: u128,
    decomp_write_ms: u128,
    final_hash_ms: u128,
}

enum ExtentLayout {
    Monotonic(Vec<usize>),
    NonMonotonic,
}

struct IncrementalHasherState {
    context: DigestContext,
    next_op: usize,
    hashed_up_to: usize,
}

struct IncrementalHasher {
    state: Mutex<IncrementalHasherState>,
    completed: Vec<AtomicBool>,
    op_end_bytes: Vec<usize>,
}

// Optional hash records for clean printing after extraction
#[derive(Clone)]
struct HashRec {
    order: usize,
    name: String,
    hex: String,
}

// State for automatic file cleanup on interrupt or panic
struct CleanupState {
    files: Vec<PathBuf>,
    dir: PathBuf,
    dir_is_new: bool,
}

// Shared per-partition worker state to reduce Arc clones per operation
struct WorkerContext {
    partition_file: Arc<MmapMut>,
    part_name: Arc<str>,
    progress_bar: ProgressBar,
    cancellation_token: Arc<AtomicBool>,
    stats_sender: Option<crossbeam_channel::Sender<Stat>>,
    hash_sender: Option<crossbeam_channel::Sender<HashRec>>,
    first_error: Arc<Mutex<Option<anyhow::Error>>>,
    remaining_ops: Arc<AtomicUsize>,
    partition_len: usize,
    allow_nt: bool,
    inc_hasher: Option<IncrementalHasher>,
    stats_enabled: bool,
    open_ms: u128,
    fetch_hash_ns: AtomicU64,
    decomp_write_ns: AtomicU64,
    final_hash_ns: AtomicU64,
}

pub(super) struct Extractor<'a> {
    pub cmd: &'a super::Cmd,
}

impl<'a> Extractor<'a> {
    fn run_clean(&self, base_dir: Option<&Path>) -> Result<()> {
        let base_dir = match base_dir {
            Some(p) => p.to_path_buf(),
            None => env::current_dir().context("failed to determine current directory")?,
        };
        ensure!(
            base_dir
                .components()
                .any(|c| matches!(c, Component::Normal(_))),
            "Refusing to clean filesystem root."
        );

        println!("Scanning for extracted folders in:");
        println!("  {}", base_dir.display());

        let mut targets = Vec::<PathBuf>::new();

        for entry in fs::read_dir(&base_dir)? {
            let entry = entry?;
            let path = entry.path();

            if !path.is_dir() {
                continue;
            }

            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };

            if name.starts_with("extracted_") {
                targets.push(path);
            }
        }

        if targets.is_empty() {
            println!("No extracted folders found.");
            return Ok(());
        }

        println!("\nThe following folders will be removed:");
        for dir in &targets {
            println!("  {}", dir.display());
        }

        println!("\nProceed? [Y/n]");
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        let input = input.trim().to_lowercase();

        if input != "y" && input != "yes" {
            println!("Aborted.");
            return Ok(());
        }

        for dir in targets {
            fs::remove_dir_all(&dir)
                .with_context(|| format!("failed to remove {}", dir.display()))?;
            println!("Removed {}", dir.display());
        }

        println!("\nCleanup complete.");
        Ok(())
    }
    // High-level extraction flow:
    // 1. Parse and validate payload
    // 2. Reject incremental OTAs
    // 3. Prepare output + threadpool
    // 4. Extract partitions in size-descending order
    // 5. Verify, sanity-check, and finalize output
    pub fn run(&self) -> Result<()> {
        // Handle subcommands early (before extraction logic)
        if let Some(subcmd) = &self.cmd.subcmd {
            match subcmd {
                SubCmd::Clean { output_dir } => {
                    return self.run_clean(output_dir.as_deref());
                }
                SubCmd::Arbscan { no_json, image } => {
                    return crate::cmd::arbscan::run(*no_json, image);
                }
            }
        }

        self.run_internal(true, None)
    }

    pub(crate) fn run_without_metadata(&self) -> Result<()> {
        self.run_internal(false, None)
    }

    #[cfg(feature = "remote")]
    pub(crate) fn run_remote_preopened(
        &self,
        url: &str,
        client: reqwest::blocking::Client,
        base_offset: u64,
    ) -> Result<()> {
        self.run_internal(false, Some((url.to_string(), client, base_offset)))
    }

    fn run_internal(
        &self,
        need_metadata: bool,
        #[cfg(feature = "remote")] preopened_remote: Option<(
            String,
            reqwest::blocking::Client,
            u64,
        )>,
        #[cfg(not(feature = "remote"))] preopened_remote: Option<()>,
    ) -> Result<()> {
        // Initialize SIMD detection early - this ensures SIMD capabilities are
        // detected and available for all operations throughout the extraction
        let simd = CpuSimd::get();
        if let Some(t) = self.cmd.threads {
            match t {
                0 => { /* Use default - valid */ }
                1..=256 => { /* Valid range */ }
                _ => {
                    bail!(
                        "Thread count {} is out of range.\n\
                         Valid range: 1–256\n\
                         Hint: Use 0 or leave -t unset to auto-detect (recommended).",
                        t
                    );
                }
            }
        }

        let payload_path = self.cmd.positional_payload.as_ref()
            .ok_or_else(|| anyhow::anyhow!(
                "No payload file or URL specified.\n\
        \n\
        Usage:\n\
          otaripper <payload.zip | payload.bin | HTTP URL>\n\
          otaripper arbscan <xbl_config.img>\n\
        \n\
        Examples:\n\
          • Stream an entire OTA directly from a URL:\n\
              otaripper https://example.com/rom.zip\n\
        \n\
          • Stream only specific partitions from a URL (massive bandwidth W):\n\
              otaripper https://example.com/rom.zip -p boot,init_boot\n\
        \n\
          • Extract a local file:\n\
              otaripper update.zip\n\
        \n\
          • Extract only specific partitions:\n\
              otaripper update.zip -p boot,init_boot,vendor_boot\n\
        \n\
          • Extract images from a factory ZIP (nested image-*.zip):\n\
              otaripper factory.zip -p boot,init_boot\n\
        \n\
          • Scan bootloader for ARB metadata:\n\
              otaripper arbscan xbl_config.img\n\
        \n\
        Tip:\n\
          Use comma-separated partition names without .img extension. Names must match the OTA manifest.\n\
        \n\
        For more options and features, run:\n\
          otaripper -h\n"
            ))?
            .clone();

        let payload_path_str = payload_path.to_str().context("Path is not valid UTF-8")?;

        let setup_start = if self.cmd.stats {
            Some(Instant::now())
        } else {
            None
        };

        let input_source = {
            #[cfg(feature = "remote")]
            if let Some((_url, client, base_offset)) = preopened_remote {
                let src =
                    self.fetch_remote_manifest_with_client(payload_path_str, client, base_offset)?;
                InputSource::Payload(src, None)
            } else {
                self.open_payload_file(payload_path_str, need_metadata)?
            }
            #[cfg(not(feature = "remote"))]
            {
                let _ = preopened_remote;
                self.open_payload_file(payload_path_str, need_metadata)?
            }
        };

        let (payload_source, metadata) = match input_source {
            InputSource::Payload(source, metadata) => (source, metadata),
            InputSource::Factory(factory) => {
                return super::factory::run(self, factory);
            }
        };

        if let Some(ref meta) = metadata
            && !self.cmd.quiet
        {
            println!("Firmware Information");
            println!("────────────────────");

            // 1. Device Model
            if let Some(model) = meta.get("product_name").or(meta.get("pre-device")) {
                println!("{:<26} : {}", "Product Model", model);
            }

            // 2. Android Version
            if let Some(android_ver) = meta.get("android_version") {
                println!("{:<26} : {}", "Android Version", android_ver);
            }

            // 3. Build/OS Version
            if let Some(build_ver) = meta.get("version_name").or(meta.get("post-build")) {
                println!("{:<26} : {}", "Build Version", build_ver);
            }

            // 4. ColorOS/OxygenOS Version
            if let Some(rom_ver) = meta.get("oplus_rom_version").or(meta.get("os_version")) {
                // Avoid duplicating version_name if os_version happens to equal version_name
                if let Some(version_name) = meta.get("version_name") {
                    if rom_ver != version_name {
                        println!("{:<26} : {}", "OxygenOS/ColorOS Version", rom_ver);
                    }
                } else {
                    println!("{:<26} : {}", "OxygenOS/ColorOS Version", rom_ver);
                }
            }

            // 5. Security Patch
            if let Some(patch) = meta.get("security_patch") {
                println!("{:<26} : {}", "Security Patch", patch);
            }

            println!();
        }

        let payload_parsed = match &payload_source {
            #[cfg(feature = "remote")]
            PayloadSource::Remote {
                manifest_buf,
                url,
                payload_base_offset,
                client,
            } => Payload::parse_remote(
                manifest_buf,
                url.clone(),
                *payload_base_offset,
                client.clone(),
            )?,
            local_source => {
                let bytes: &[u8] = match local_source {
                    PayloadSource::Mapped(m) => m,
                    PayloadSource::MappedOffset(m, offset) => m
                        .get(*offset..)
                        .context("payload offset exceeds mapped zip length")?,
                    PayloadSource::Owned(v) => v,
                    PayloadSource::Temp(m, _) => m,
                    #[cfg(feature = "remote")]
                    PayloadSource::Remote { .. } => unreachable!(),
                };
                Payload::parse(bytes)?
            }
        };
        let payload = &payload_parsed;

        let mut manifest =
            DeltaArchiveManifest::decode(payload.manifest).context("unable to parse manifest")?;

        let block_size = manifest.block_size.context(
            "The update file is missing critical metadata (block_size). It is likely corrupted.",
        )? as usize;
        ensure!(
            (MIN_BLOCK_SIZE..=MAX_BLOCK_SIZE).contains(&block_size),
            "The update file has an invalid internal structure (block size {} is unsupported). It may be corrupted.",
            block_size,
        );
        ensure!(
            block_size.is_power_of_two(),
            "The update file is malformed: block size {} is not a power of two.",
            block_size,
        );

        // 2. LIST MODE: Shows partition details and identifies Incremental vs Full updates.
        if self.cmd.list {
            manifest
                .partitions
                .sort_unstable_by(|p1, p2| p1.partition_name.cmp(&p2.partition_name));

            println!("{:<20} {:<16} {:<10}", "Partition", "Size", "Type");
            println!("{:-<46}", "");

            let partition_count = manifest.partitions.len();

            for partition in &manifest.partitions {
                // Distinguish between explicit 0 size and missing metadata
                let size_str = if let Some(size) = partition
                    .new_partition_info
                    .as_ref()
                    .and_then(|info| info.size)
                {
                    indicatif::HumanBytes(size).to_string()
                } else {
                    "???".to_string()
                };

                // Check for operations that rely on source data (meaning it's a patch/delta)
                let is_patch = Self::is_incremental_partition(partition);

                let type_label = if is_patch {
                    Style::new().bold().red().apply_to("Incremental")
                } else {
                    Style::new().bold().green().apply_to("Full")
                };

                let name_style = Style::new().bold().green();
                println!(
                    "{:<20} {:<16} {:<10}",
                    name_style.apply_to(&partition.partition_name),
                    size_str,
                    type_label
                );
            }

            // Simplified footer focusing only on the partition count
            println!("{:-<46}", "");
            println!(
                "Total Partitions: {}",
                Style::new().bold().cyan().apply_to(partition_count)
            );

            return Ok(());
        }

        // 3. EXTRACTION GUARD: Identify and bail if incremental
        let has_incremental_ops = manifest
            .partitions
            .iter()
            .any(Self::is_incremental_partition);
        if has_incremental_ops {
            let bold_cyan = Style::new().bold().cyan();
            let bold_yellow = Style::new().bold().yellow();

            bail!(
                "\n{header}\n\n\
                This file is an {incremental} update (patch). It only contains the {changes} \
                made between two versions, not the full system images.\n\n\
                {stop} {tool_name} only supports {full_ota} images.\n\n\
                {tip} Look for a larger zip (usually 2GB+) often labeled {factory} or {sideload} on OEM websites.\n",
                header = Style::new()
                    .bold()
                    .red()
                    .apply_to("❌ Extraction Not Possible"),
                incremental = bold_cyan.apply_to("incremental"),
                changes = bold_yellow.apply_to("binary changes"),
                stop = Style::new().dim().apply_to("Note:"),
                tool_name = env!("CARGO_PKG_NAME"),
                full_ota = bold_cyan.apply_to("Full OTA"),
                tip = Style::new().bold().green().apply_to("📌 Tip:"),
                factory = bold_yellow.apply_to("\"Full OTA\""),
                sideload = bold_yellow.apply_to("\"Recovery Flashable\"")
            );
        }

        // 4. Continue with extraction setup...
        for partition in &self.cmd.partitions {
            if !manifest
                .partitions
                .iter()
                .any(|p| &p.partition_name == partition)
                && !self.cmd.ignore_missing_partitions
            {
                bail!("partition \"{}\" not found in manifest", partition);
            }
        }
        if !self.cmd.partitions.is_empty()
            && !manifest
                .partitions
                .iter()
                .any(|p| self.cmd.partitions.contains(&p.partition_name))
        {
            bail!(
                "none of the requested partitions were found in manifest: {}",
                self.cmd.partitions.join(", ")
            );
        }
        // Sort partitions by size (descending).
        // Processing larger partitions first improves threadpool utilization and
        // ensures the most time-consuming progress bars start immediately.
        manifest.partitions.sort_unstable_by_key(|partition| {
            Reverse(
                partition
                    .new_partition_info
                    .as_ref()
                    .and_then(|info| info.size)
                    .unwrap_or(0),
            )
        });

        // Optional stats state
        let total_start = if self.cmd.stats {
            Some(Instant::now())
        } else {
            None
        };

        // Use channels to minimize contention: workers send Stat structs to a receiver
        let (stats_sender, stats_receiver) = if self.cmd.stats {
            let (s, r) = unbounded::<Stat>();
            (Some(s), Some(r))
        } else {
            (None, None)
        };

        // Channel for hash records
        let (hash_sender, hash_receiver) = if self.cmd.print_hash {
            let (s, r) = unbounded::<HashRec>();
            (Some(s), Some(r))
        } else {
            (None, None)
        };

        // Count selected partitions for progress redraw heuristic
        let selected_count: usize = manifest
            .partitions
            .iter()
            .filter(|u| {
                self.cmd.partitions.is_empty() || self.cmd.partitions.contains(&u.partition_name)
            })
            .count();

        let setup_ms = setup_start.map(|t| t.elapsed().as_millis());

        // On Linux selective extraction (-p), advise WillNeed only on selected partition data ranges
        #[cfg(target_os = "linux")]
        if !self.cmd.partitions.is_empty() {
            let mmap_opt = match &payload_source {
                PayloadSource::Mapped(m)
                | PayloadSource::MappedOffset(m, _)
                | PayloadSource::Temp(m, _) => Some(m),
                _ => None,
            };
            if let Some(mmap) = mmap_opt {
                let data_base = (payload.manifest.as_ptr() as usize - mmap.as_ptr() as usize)
                    + payload.manifest.len()
                    + payload.metadata_signature.map_or(0, |s| s.len());
                for u in &manifest.partitions {
                    if self.cmd.partitions.contains(&u.partition_name) {
                        let mut min_off = u64::MAX;
                        let mut max_end = 0u64;
                        for op in &u.operations {
                            if let (Some(off), Some(len)) = (op.data_offset, op.data_length)
                                && len > 0
                            {
                                min_off = min_off.min(off);
                                max_end = max_end.max(off.saturating_add(len));
                            }
                        }
                        if max_end > min_off {
                            let start = data_base.saturating_add(min_off as usize);
                            let len = ((max_end - min_off) as usize).min(128 * 1024 * 1024);
                            if start < mmap.len() {
                                let clamped = len.min(mmap.len() - start);
                                let _ =
                                    mmap.advise_range(memmap2::Advice::WillNeed, start, clamped);
                            }
                        }
                    }
                }
            }
        }

        // Strict mode sanity: ensure hashes exist when required
        if self.cmd.strict {
            for update in &manifest.partitions {
                if self.cmd.partitions.is_empty()
                    || self.cmd.partitions.contains(&update.partition_name)
                {
                    // Partition-level hash must exist
                    ensure!(
                        update
                            .new_partition_info
                            .as_ref()
                            .and_then(|i| i.hash.as_ref())
                            .is_some(),
                        "strict mode: missing partition hash for '{}'",
                        update.partition_name
                    );
                    // Operation-level hashes must exist when data is present
                    for op in &update.operations {
                        if op.data_length.unwrap_or(0) > 0 {
                            ensure!(
                                op.data_sha256_hash.is_some(),
                                "strict mode: missing data_sha256_hash for an operation in '{}'",
                                update.partition_name
                            );
                        }
                    }
                }
            }
        }

        // Create/ensure output directory and detect if it was newly created
        let (partition_dir, created_new_dir) = self.create_partition_dir(metadata.as_ref())?;

        let cleanup_state = Arc::new(Mutex::new(CleanupState {
            files: Vec::new(),
            dir: partition_dir.to_path_buf(),
            dir_is_new: created_new_dir,
        }));

        let cancellation_token = Arc::new(AtomicBool::new(false));

        // Channel to store the first error message
        let first_error: Arc<Mutex<Option<anyhow::Error>>> = Arc::new(Mutex::new(None));

        let cleanup_state_ctrlc = Arc::clone(&cleanup_state);
        let cancellation_token_ctrlc = Arc::clone(&cancellation_token);

        ctrlc::set_handler(move || {
            eprintln!("\n\nReceived interrupt signal (Ctrl+C). Cleaning up and exiting...");

            // Signal all workers to abort
            cancellation_token_ctrlc.store(true, Ordering::Release);

            // Best-effort cleanup — avoid blocking in signal handler
            if let Ok(state) = cleanup_state_ctrlc.try_lock() {
                let files = &state.files;
                let dir = &state.dir;
                let dir_is_new = state.dir_is_new;

                if !files.is_empty() {
                    eprintln!("Removing {} partially extracted file(s)...", files.len());
                    let mut removed = 0;
                    for file in files.iter() {
                        if file.exists() {
                            if fs::remove_file(file).is_ok() {
                                removed += 1;
                            } else {
                                eprintln!("  ⚠️ Failed to remove: {}", file.display());
                            }
                        }
                    }
                    if removed > 0 {
                        eprintln!("Cleaned up {} partial file(s).", removed);
                    }
                }

                if dir_is_new && dir.exists() {
                    if fs::remove_dir_all(dir).is_ok() {
                        eprintln!("Removed temporary extraction directory: {}", dir.display());
                    } else {
                        eprintln!(
                            "⚠️ Failed to remove extraction directory: {}",
                            dir.display()
                        );
                    }
                }
            } else {
                eprintln!(
                    "⚠️ Warning: Could not acquire cleanup lock (likely due to a thread panic)."
                );
                eprintln!("   Please manually check your output directory for partial files.");
            }

            eprintln!("✨ Goodbye!");
            std::process::exit(130);
        })
        .context("Failed to set up Ctrl+C handler")?;

        // Cleanup state: tracks files to delete and directory info for error cleanup
        let threadpool = self.get_threadpool()?;

        // Set up panic hook to trigger cleanup on any thread panic
        let cleanup_state_clone = Arc::clone(&cleanup_state);
        std::panic::set_hook(Box::new(move |panic_info| {
            // extract the actual panic message to tell the user what went wrong
            let msg = if let Some(s) = panic_info.payload().downcast_ref::<&str>() {
                *s
            } else if let Some(s) = panic_info.payload().downcast_ref::<String>() {
                s.as_str()
            } else {
                "Unknown panic"
            };
            let location = panic_info
                .location()
                .map(|l| format!("{}:{}", l.file(), l.line()))
                .unwrap_or_else(|| "unknown location".to_string());
            eprintln!("\n FATAL THREAD PANIC at {}: {}", location, msg);
            if let Ok(state) = cleanup_state_clone.lock() {
                // Try to remove created files
                for f in &state.files {
                    let _ = fs::remove_file(f);
                }
                // If we created the directory, try to remove it as well
                if state.dir_is_new {
                    let _ = fs::remove_dir_all(&state.dir);
                }
                eprintln!(
                    "Extraction aborted cleanly after a fatal error. Any partially extracted partition images have been deleted to prevent misuse."
                );
            }
        }));

        if !self.cmd.quiet {
            // Inform the user about effective concurrency when -t/--threads is provided
            if let Some(t) = self.cmd.threads
                && t > 0
            {
                eprintln!(
                    "Using {} worker thread(s)",
                    threadpool.current_num_threads()
                );
            }

            let bold_bright_red = Style::new().bold().red();
            let bold_yellow = Style::new().bold().yellow();
            let bold_bright_green = Style::new().bold().green();
            eprintln!(
                "\n{}: do {} close this window! Use {} to cancel safely.",
                bold_yellow.apply_to("Extraction in progress"),
                bold_bright_red.apply_to("NOT"),
                bold_bright_green.apply_to("Ctrl+C")
            );
            eprintln!(
                "Processing {} partitions using {} threads...",
                selected_count,
                threadpool.current_num_threads()
            );
            eprintln!();
        }
        threadpool.scope(|scope| -> Result<()> {
            let multiprogress = MultiProgress::new();

            // create all bars upfront so the network bar stays at the bottom
            let mut pending_partitions = Vec::new();
            for (hash_index_counter, update) in manifest
                .partitions
                .iter()
                .filter(|u| {
                    self.cmd.partitions.is_empty()
                        || self.cmd.partitions.contains(&u.partition_name)
                })
                .enumerate()
            {
                let pb = multiprogress.add(self.create_progress_bar(update)?);
                pending_partitions.push((hash_index_counter, update, pb));
            }

            // append the global network monitor bar below the partition bars
            #[cfg(feature = "remote")]
            {
                if payload_path_str.starts_with("http://")
                    || payload_path_str.starts_with("https://")
                {
                    let mut total_down_size = 0u64;
                    for (_, update, _) in &pending_partitions {
                        for op in &update.operations {
                            total_down_size += op.data_length.unwrap_or(0);
                        }
                    }

                    let bar_style = ProgressStyle::with_template(
                        "\n{prefix:.cyan.bold} {bytes}/{total_bytes} ({bytes_per_sec}, ETA: {eta})",
                    )
                    .unwrap();

                    let bar_pb =
                        multiprogress.add(ProgressBar::new(total_down_size).with_style(bar_style));
                    bar_pb.set_prefix("Network:");
                    bar_pb.enable_steady_tick(std::time::Duration::from_millis(200));
                    let ok = crate::remote::GLOBAL_NETWORK_STATUS.set(bar_pb).is_ok();
                    debug_assert!(ok, "GLOBAL_NETWORK_STATUS set more than once");
                }
            }

            for (hash_index_counter, update, pb) in pending_partitions {
                if self.process_partition(
                    scope,
                    pb,
                    hash_index_counter,
                    update,
                    payload,
                    block_size,
                    &partition_dir,
                    &cleanup_state,
                    &cancellation_token,
                    &first_error,
                    &stats_sender,
                    &hash_sender,
                    simd,
                )? {
                    break;
                }
            }
            Ok(())
        })?;

        // clear the network bar once all workers finish
        #[cfg(feature = "remote")]
        {
            if let Some(pb) = crate::remote::GLOBAL_NETWORK_STATUS.get() {
                pb.finish_and_clear();
            }
        }

        // 5. Finalize: Error check, Reporting, and UI
        if cancellation_token.load(Ordering::Acquire) {
            self.handle_critical_error(&cleanup_state, &first_error)?;
        }

        self.print_final_reports(
            hash_receiver,
            stats_receiver,
            total_start,
            setup_ms,
            &partition_dir,
        )?;

        if let Ok(mut state) = cleanup_state.lock() {
            state.files.clear();
            // Extraction succeeded: the output directory and its images are now
            // the user's data, not partial artifacts. Clearing `files` alone is
            // not enough, because the panic hook below still consults
            // `dir_is_new` and would `remove_dir_all` the finished output on any
            // later panic. Mark the directory as owned by the user so neither
            // the hook nor handle_critical_error can delete it.
            state.dir_is_new = false;
        }

        Ok(())
    }

    /// Handles a single partition's extraction lifecycle.
    /// Returns Ok(true) if extraction was cancelled.
    #[allow(clippy::too_many_arguments)]
    fn process_partition<'s>(
        &'s self,
        scope: &rayon::Scope<'s>,
        progress_bar: ProgressBar,
        part_index: usize,
        update: &'s PartitionUpdate,
        payload: &'s Payload,
        block_size: usize,
        partition_dir: &Path,
        cleanup_state: &Arc<Mutex<CleanupState>>,
        cancellation_token: &Arc<AtomicBool>,
        first_error: &Arc<Mutex<Option<anyhow::Error>>>,
        stats_sender: &Option<crossbeam_channel::Sender<Stat>>,
        hash_sender: &Option<crossbeam_channel::Sender<HashRec>>,
        simd: CpuSimd,
    ) -> Result<bool> {
        let part_start = if self.cmd.stats {
            Some(Instant::now())
        } else {
            None
        };
        let open_start = if self.cmd.stats {
            Some(Instant::now())
        } else {
            None
        };

        let partition_len = update
            .new_partition_info
            .as_ref()
            .and_then(|info| info.size)
            .context("unable to determine output file size")? as usize;

        let layout = self
            .validate_non_overlapping_extents(&update.operations, block_size, partition_len)
            .with_context(|| format!("Invalid extents in partition '{}'", update.partition_name))?;

        if cancellation_token.load(Ordering::Acquire) {
            eprintln!(
                "Extraction cancelled before processing '{}'",
                update.partition_name
            );
            return Ok(true);
        }

        let (partition_file, partition_len, out_path) =
            self.open_partition_file(update, partition_dir)?;

        match cleanup_state.lock() {
            Ok(mut guard) => guard.files.push(out_path),
            Err(poisoned) => {
                eprintln!("warning: cleanup lock poisoned by previous panic");
                poisoned.into_inner().files.push(out_path);
            }
        }

        let open_ms = open_start.map(|t| t.elapsed().as_millis()).unwrap_or(0);

        let needs_partition_hash = (!self.cmd.no_verify
            && update
                .new_partition_info
                .as_ref()
                .and_then(|info| info.hash.as_ref())
                .is_some())
            || self.cmd.print_hash;

        let inc_hasher = if needs_partition_hash {
            match layout {
                ExtentLayout::Monotonic(op_end_bytes) => Some(IncrementalHasher {
                    state: Mutex::new(IncrementalHasherState {
                        context: DigestContext::new(&SHA256),
                        next_op: 0,
                        hashed_up_to: 0,
                    }),
                    completed: (0..update.operations.len())
                        .map(|_| AtomicBool::new(false))
                        .collect(),
                    op_end_bytes,
                }),
                ExtentLayout::NonMonotonic => None,
            }
        } else {
            None
        };

        // Non-temporal streaming stores bypass the cache, which is right for
        // large copies but wrong when verification is on: post_process_partition
        // re-reads this mmap to compute SHA-256, and NT stores would have
        // evicted exactly the data the hasher needs. So small verified
        // partitions stay cache-resident; unverified or large partitions may
        // use NT stores (see commit 7234a6b).
        let allow_nt = self.cmd.no_verify || partition_len >= NT_MIN_PARTITION_SIZE;

        let ctx = Arc::new(WorkerContext {
            partition_file: partition_file.clone(),
            part_name: Arc::from(update.partition_name.as_str()),
            progress_bar,
            cancellation_token: cancellation_token.clone(),
            stats_sender: stats_sender.clone(),
            hash_sender: hash_sender.clone(),
            first_error: first_error.clone(),
            remaining_ops: Arc::new(AtomicUsize::new(update.operations.len())),
            partition_len,
            allow_nt,
            inc_hasher,
            stats_enabled: self.cmd.stats,
            open_ms,
            fetch_hash_ns: AtomicU64::new(0),
            decomp_write_ns: AtomicU64::new(0),
            final_hash_ns: AtomicU64::new(0),
        });

        let ops = &update.operations;
        let base_ptr = PartitionPtr(partition_file.as_ptr() as *mut u8);

        self.dispatch_parallel(
            scope, ctx, ops, payload, base_ptr, block_size, simd, update, part_index, part_start,
        );

        Ok(false)
    }

    #[inline]
    fn record_worker_error(ctx: &WorkerContext, err: anyhow::Error) {
        if let Ok(mut slot) = ctx.first_error.lock() {
            ctx.cancellation_token.store(true, Ordering::Release);
            if slot.is_none() {
                *slot = Some(err.context(format!("Error in partition '{}'", ctx.part_name)));
            }
        } else {
            eprintln!(
                "\nCritical error: An extraction error occurred, and the system additionally failed to acquire a lock to record the details. Aborting..."
            );
            ctx.cancellation_token.store(true, Ordering::Release);
        }
    }

    fn advance_incremental_hash(&self, ctx: &WorkerContext, op_idx: usize) {
        let Some(inc) = ctx.inc_hasher.as_ref() else {
            return;
        };
        inc.completed[op_idx].store(true, Ordering::Release);
        let Ok(mut guard) = inc.state.try_lock() else {
            return;
        };
        let hash_start = if ctx.stats_enabled {
            Some(Instant::now())
        } else {
            None
        };
        while guard.next_op < inc.completed.len()
            && inc.completed[guard.next_op].load(Ordering::Acquire)
        {
            guard.next_op += 1;
        }
        if guard.next_op > 0 {
            let target = inc.op_end_bytes[guard.next_op - 1];
            let start = guard.hashed_up_to;
            if target > start {
                guard.context.update(&ctx.partition_file[start..target]);
                guard.hashed_up_to = target;
            }
        }
        if let Some(t) = hash_start {
            ctx.final_hash_ns
                .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_parallel<'s>(
        &'s self,
        scope: &rayon::Scope<'s>,
        ctx: Arc<WorkerContext>,
        ops: &'s [InstallOperation],
        payload: &'s Payload,
        base_ptr: PartitionPtr,
        block_size: usize,
        simd: CpuSimd,
        update: &'s PartitionUpdate,
        part_index: usize,
        part_start: Option<Instant>,
    ) {
        if ops.is_empty() {
            let ctx = ctx.clone();
            scope.spawn(move |_| {
                if !ctx.cancellation_token.load(Ordering::Acquire) {
                    self.post_process_partition(&ctx, update, simd, part_index, part_start);
                }
            });
            return;
        }

        #[cfg(feature = "remote")]
        if let crate::payload::PayloadData::Remote {
            url,
            data_offset,
            client,
        } = &payload.data
        {
            // Coalesce contiguous operations into 8 MiB Range-fetch batches
            struct RemoteBatch<'a> {
                start_idx: usize,
                ops: &'a [InstallOperation],
                data_start: u64,
                data_end: u64,
                total_dst_size: usize,
            }

            let mut batches: Vec<RemoteBatch<'s>> = Vec::new();
            let mut batch_start_idx = 0usize;
            let mut batch_data_start = 0u64;
            let mut batch_data_end = 0u64;
            let mut batch_dst_size = 0usize;
            let mut has_data = false;

            for (idx, op) in ops.iter().enumerate() {
                let op_len = op.data_length.unwrap_or(0);
                let op_off = op.data_offset.unwrap_or(0);
                let op_dst: usize = op
                    .dst_extents
                    .iter()
                    .filter_map(|e| e.num_blocks)
                    .map(|b| (b as usize).saturating_mul(block_size))
                    .sum();

                let can_merge = if op_len == 0 {
                    batch_dst_size < HEAVY_REPLACE_THRESHOLD || idx == batch_start_idx
                } else if !has_data {
                    true
                } else {
                    op_off == batch_data_end
                        && (batch_data_end - batch_data_start) + op_len
                            <= REMOTE_COALESCE_MAX as u64
                };

                if !can_merge && idx > batch_start_idx {
                    batches.push(RemoteBatch {
                        start_idx: batch_start_idx,
                        ops: &ops[batch_start_idx..idx],
                        data_start: batch_data_start,
                        data_end: batch_data_end,
                        total_dst_size: batch_dst_size,
                    });
                    batch_start_idx = idx;
                    batch_data_start = 0;
                    batch_data_end = 0;
                    batch_dst_size = 0;
                    has_data = false;
                }

                if op_len > 0 {
                    if !has_data {
                        batch_data_start = op_off;
                        batch_data_end = op_off.saturating_add(op_len);
                        has_data = true;
                    } else {
                        batch_data_end = batch_data_end.saturating_add(op_len);
                    }
                }
                batch_dst_size = batch_dst_size.saturating_add(op_dst);
            }

            if batch_start_idx < ops.len() {
                batches.push(RemoteBatch {
                    start_idx: batch_start_idx,
                    ops: &ops[batch_start_idx..],
                    data_start: batch_data_start,
                    data_end: batch_data_end,
                    total_dst_size: batch_dst_size,
                });
            }

            for batch in batches {
                let ctx = ctx.clone();
                scope.spawn(move |_| {
                    if ctx.cancellation_token.load(Ordering::Acquire) {
                        return;
                    }

                    let batch_buf = if batch.data_end > batch.data_start {
                        let fetch_start = if ctx.stats_enabled {
                            Some(Instant::now())
                        } else {
                            None
                        };
                        let range_len = (batch.data_end - batch.data_start) as usize;
                        let start = *data_offset + batch.data_start;
                        let res = crate::remote::fetch_http_chunk(
                            client,
                            url,
                            start,
                            range_len,
                            &ctx.progress_bar,
                            batch.total_dst_size,
                        );
                        if let Some(t) = fetch_start {
                            ctx.fetch_hash_ns
                                .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        }
                        match res {
                            Ok(b) => Some(b),
                            Err(e) => {
                                Self::record_worker_error(&ctx, e);
                                return;
                            }
                        }
                    } else {
                        None
                    };

                    for (local_i, op) in batch.ops.iter().enumerate() {
                        if ctx.cancellation_token.load(Ordering::Acquire) {
                            return;
                        }
                        let op_idx = batch.start_idx + local_i;
                        let op_slice: Option<&[u8]> = if let Some(ref buf) = batch_buf {
                            let len = op.data_length.unwrap_or(0) as usize;
                            if len > 0 {
                                // Batch coalescing (can_merge above) guarantees
                                // ops in a batch are contiguous from data_start,
                                // so these checks cannot fail today. They are
                                // kept because data_offset/data_length come from
                                // an untrusted manifest; a future change to the
                                // batching logic must not turn an arithmetic
                                // slip into an out-of-bounds slice.
                                let off = op.data_offset.unwrap_or(0);
                                let Some(rel) = off.checked_sub(batch.data_start) else {
                                    Self::record_worker_error(
                                        &ctx,
                                        anyhow::anyhow!("op data range outside batch buffer"),
                                    );
                                    return;
                                };
                                let rel = rel as usize;
                                let Some(end) = rel.checked_add(len) else {
                                    Self::record_worker_error(
                                        &ctx,
                                        anyhow::anyhow!("op data range overflows batch buffer"),
                                    );
                                    return;
                                };
                                let Some(slice) = buf.get(rel..end) else {
                                    Self::record_worker_error(
                                        &ctx,
                                        anyhow::anyhow!("op data slice past end of batch buffer"),
                                    );
                                    return;
                                };
                                Some(slice)
                            } else {
                                None
                            }
                        } else {
                            None
                        };

                        match self.run_op_with_data(
                            op, op_slice, payload, base_ptr, block_size, simd, &ctx,
                        ) {
                            Ok(written_dst) => {
                                if batch_buf.is_none() && written_dst > 0 {
                                    ctx.progress_bar.inc(written_dst as u64);
                                }
                                self.advance_incremental_hash(&ctx, op_idx);
                            }
                            Err(e) => {
                                Self::record_worker_error(&ctx, e);
                                return;
                            }
                        }
                    }

                    if ctx
                        .remaining_ops
                        .fetch_sub(batch.ops.len(), Ordering::AcqRel)
                        == batch.ops.len()
                        && !ctx.cancellation_token.load(Ordering::Acquire)
                    {
                        self.post_process_partition(&ctx, update, simd, part_index, part_start);
                    }
                });
            }
            return;
        }

        // Local mode: weight-based task scheduling
        // Heavy ops (compressed or >= 2 MiB Replace) get grain size 1;
        // cheap ops (Zero/Discard or small Replace) batch up to 16 ops or 2 MiB.
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        let mut batch_start = 0usize;
        let mut batch_bytes = 0usize;

        for (idx, op) in ops.iter().enumerate() {
            let op_dst_bytes: usize = op
                .dst_extents
                .iter()
                .filter_map(|e| e.num_blocks)
                .map(|b| (b as usize).saturating_mul(block_size))
                .sum();
            let op_type = Type::try_from(op.r#type).ok();
            let is_heavy = matches!(
                op_type,
                Some(Type::ReplaceXz | Type::ReplaceZstd | Type::ReplaceBz)
            ) || (matches!(op_type, Some(Type::Replace))
                && op_dst_bytes >= HEAVY_REPLACE_THRESHOLD);

            if is_heavy {
                if idx > batch_start {
                    ranges.push((batch_start, idx));
                }
                ranges.push((idx, idx + 1));
                batch_start = idx + 1;
                batch_bytes = 0;
            } else {
                batch_bytes = batch_bytes.saturating_add(op_dst_bytes);
                if (idx + 1 - batch_start) >= 16 || batch_bytes >= HEAVY_REPLACE_THRESHOLD {
                    ranges.push((batch_start, idx + 1));
                    batch_start = idx + 1;
                    batch_bytes = 0;
                }
            }
        }
        if batch_start < ops.len() {
            ranges.push((batch_start, ops.len()));
        }

        for (start_idx, end_idx) in ranges {
            let ctx = ctx.clone();
            let chunk = &ops[start_idx..end_idx];

            scope.spawn(move |_| {
                let mut pending_pb_bytes = 0u64;
                for (local_i, op) in chunk.iter().enumerate() {
                    if ctx.cancellation_token.load(Ordering::Acquire) {
                        return;
                    }
                    let op_idx = start_idx + local_i;
                    match self.run_op_with_data(op, None, payload, base_ptr, block_size, simd, &ctx)
                    {
                        Ok(written_dst) => {
                            pending_pb_bytes += written_dst as u64;
                            if pending_pb_bytes >= 4 * 1024 * 1024 {
                                ctx.progress_bar.inc(pending_pb_bytes);
                                pending_pb_bytes = 0;
                            }
                            self.advance_incremental_hash(&ctx, op_idx);
                        }
                        Err(e) => {
                            if pending_pb_bytes > 0 {
                                ctx.progress_bar.inc(pending_pb_bytes);
                            }
                            Self::record_worker_error(&ctx, e);
                            return;
                        }
                    }
                }

                if pending_pb_bytes > 0 {
                    ctx.progress_bar.inc(pending_pb_bytes);
                }

                if ctx.remaining_ops.fetch_sub(chunk.len(), Ordering::AcqRel) == chunk.len()
                    && !ctx.cancellation_token.load(Ordering::Acquire)
                {
                    self.post_process_partition(&ctx, update, simd, part_index, part_start);
                }
            });
        }
    }

    fn handle_critical_error(
        &self,
        cleanup_state: &Arc<Mutex<CleanupState>>,
        first_error: &Arc<Mutex<Option<anyhow::Error>>>,
    ) -> Result<()> {
        if let Ok(state) = cleanup_state.lock() {
            for f in &state.files {
                let _ = fs::remove_file(f);
            }
            if state.dir_is_new {
                let _ = fs::remove_dir_all(&state.dir);
            }
        }
        let error = match first_error.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => {
                eprintln!("warning: error lock poisoned by previous panic");
                poisoned.into_inner().take()
            }
        };
        if let Some(err) = error {
            eprintln!("\n{:?}", err);
        }
        bail!(
            "❌ Extraction failed due to errors (see above). All partial files have been cleaned up."
        );
    }

    fn print_final_reports(
        &self,
        hash_receiver: Option<crossbeam_channel::Receiver<HashRec>>,
        stats_receiver: Option<crossbeam_channel::Receiver<Stat>>,
        total_start: Option<Instant>,
        setup_ms: Option<u128>,
        partition_dir: &Path,
    ) -> Result<()> {
        if let Some(receiver) = hash_receiver {
            let mut v: Vec<HashRec> = Vec::new();
            while let Ok(r) = receiver.try_recv() {
                v.push(r);
            }
            if !v.is_empty() {
                v.sort_by_key(|r| r.order);
                println!("Partition hashes (SHA-256):");
                for r in v {
                    println!("{}: sha256={}", r.name, r.hex);
                }
            }
        }

        if let Some(receiver) = stats_receiver {
            let mut v: Vec<Stat> = Vec::new();
            while let Ok(s) = receiver.try_recv() {
                v.push(s);
            }
            if !v.is_empty() {
                let total_bytes: u64 = v.iter().map(|s| s.bytes).sum();
                let wall_ms = total_start.map(|t| t.elapsed().as_millis()).unwrap_or(0);
                eprintln!("\nExtraction statistics:");
                if let Some(s_ms) = setup_ms {
                    eprintln!("  Setup (open + manifest): {} ms", s_ms);
                }
                for s in v.iter() {
                    let gbps = if s.ms > 0 {
                        (s.bytes as f64) / (s.ms as f64) / 1_000_000.0
                    } else {
                        0.0
                    };
                    eprintln!(
                        "  - {}: {} in {} ms ({:.2} GB/s) [open={}ms, fetch+hash={}ms, decomp+write={}ms, final-hash={}ms]",
                        s.name,
                        indicatif::HumanBytes(s.bytes),
                        s.ms,
                        gbps,
                        s.open_ms,
                        s.fetch_hash_ms,
                        s.decomp_write_ms,
                        s.final_hash_ms
                    );
                }
                if wall_ms > 0 {
                    let total_gbps = (total_bytes as f64) / (wall_ms as f64) / 1_000_000.0;
                    eprintln!(
                        "  Total: {} in {} ms ({:.2} GB/s)",
                        indicatif::HumanBytes(total_bytes),
                        wall_ms,
                        total_gbps
                    );
                } else {
                    eprintln!("  Total: {}", indicatif::HumanBytes(total_bytes));
                }
            }
        }

        if !self.cmd.quiet {
            self.display_extracted_folder_size(partition_dir)?;
        }

        if !self.cmd.no_open && !self.cmd.quiet {
            self.open_extracted_folder(partition_dir)?;
        }

        Ok(())
    }

    fn create_progress_bar(&self, update: &PartitionUpdate) -> Result<ProgressBar> {
        if self.cmd.quiet {
            return Ok(ProgressBar::hidden());
        }

        let total_bytes = update
            .new_partition_info
            .as_ref()
            .and_then(|i| i.size)
            .unwrap_or(0);

        let style = ProgressStyle::with_template(
            "{prefix:>24!.green.bold} [{wide_bar:.white.dim}] {percent:>3}%",
        )
        .context("unable to build progress bar template")?
        .progress_chars("=> ");

        Ok(ProgressBar::new(total_bytes)
            .with_finish(ProgressFinish::Abandon) // FREEZE the bar exactly where it crashed
            .with_prefix(update.partition_name.to_string())
            .with_style(style))
    }

    fn post_process_partition(
        &self,
        ctx: &WorkerContext,
        update: &PartitionUpdate,
        simd: CpuSimd,
        part_index: usize,
        part_start: Option<Instant>,
    ) {
        let is_cancelled = || ctx.cancellation_token.load(Ordering::Acquire);
        if is_cancelled() {
            return;
        }

        let final_slice: &[u8] = &ctx.partition_file;
        let expected_hash = update
            .new_partition_info
            .as_ref()
            .and_then(|info| info.hash.as_ref());

        let mut computed_digest_opt: Option<[u8; 32]> = None;

        let compute_partition_digest = |final_slice: &[u8]| -> [u8; 32] {
            let hash_start = if ctx.stats_enabled {
                Some(Instant::now())
            } else {
                None
            };
            let arr = if let Some(inc) = ctx.inc_hasher.as_ref() {
                let mut guard = match inc.state.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                let start = guard.hashed_up_to;
                if start < ctx.partition_len {
                    guard.context.update(&final_slice[start..ctx.partition_len]);
                    guard.hashed_up_to = ctx.partition_len;
                }
                let finished =
                    std::mem::replace(&mut guard.context, DigestContext::new(&SHA256)).finish();
                let mut arr = [0u8; 32];
                arr.copy_from_slice(finished.as_ref());
                arr
            } else {
                let d = digest(&SHA256, final_slice);
                let mut arr = [0u8; 32];
                arr.copy_from_slice(d.as_ref());
                arr
            };
            if let Some(t) = hash_start {
                ctx.final_hash_ns
                    .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            arr
        };

        if !self.cmd.no_verify {
            if let Some(hash) = expected_hash {
                let got = compute_partition_digest(final_slice);
                if got.as_slice() != hash.as_slice() {
                    ctx.cancellation_token.store(true, Ordering::Release);
                    eprintln!(
                        "\nCritical error: Output verification failed for '{}': hash mismatch: expected {}, got {}",
                        ctx.part_name,
                        hex::encode(hash),
                        hex::encode(got)
                    );
                    return;
                }
                computed_digest_opt = Some(got);
            } else if self.cmd.strict {
                ctx.cancellation_token.store(true, Ordering::Release);
                eprintln!(
                    "\nCritical error: Strict mode: missing partition hash for '{}'",
                    ctx.part_name
                );
                return;
            }
        }

        if is_cancelled() {
            return;
        }

        if self.cmd.sanity && is_all_zero_with_simd(simd, final_slice) {
            ctx.cancellation_token.store(true, Ordering::Release);
            eprintln!(
                "\nCritical error: Sanity check failed for '{}'",
                ctx.part_name
            );
            return;
        }

        if is_cancelled() {
            return;
        }

        if let Some(sender) = ctx.hash_sender.as_ref() {
            let digest =
                computed_digest_opt.unwrap_or_else(|| compute_partition_digest(final_slice));

            let hexstr = hex::encode(digest);
            let _ = sender.send(HashRec {
                order: part_index,
                name: ctx.part_name.to_string(),
                hex: hexstr,
            });
        }

        if let (Some(start), Some(sender)) = (part_start, ctx.stats_sender.as_ref()) {
            let elapsed = start.elapsed();
            let _ = sender.send(Stat {
                name: ctx.part_name.to_string(),
                bytes: ctx.partition_len as u64,
                ms: elapsed.as_millis(),
                open_ms: ctx.open_ms,
                fetch_hash_ms: (ctx.fetch_hash_ns.load(Ordering::Relaxed) / 1_000_000) as u128,
                decomp_write_ms: (ctx.decomp_write_ns.load(Ordering::Relaxed) / 1_000_000) as u128,
                final_hash_ms: (ctx.final_hash_ns.load(Ordering::Relaxed) / 1_000_000) as u128,
            });
        }
    }

    /// # Soundness
    /// This function is the core of otaripper's high-performance extraction.
    /// It is sound because:
    /// 1. `base_ptr` is guaranteed to be valid for `partition_len` as long as the
    ///    `partition_file` Mmap is alive.
    /// 2. Scoped threads (`rayon::scope`) ensure that worker threads cannot outlive
    ///    the `Mmap` lifetime.
    /// 3. `validate_non_overlapping_extents` proves that no two threads can receive
    ///    the same memory range, preventing data races and mutable aliasing UB.
    #[allow(clippy::too_many_arguments)]
    fn run_op_with_data(
        &self,
        op: &InstallOperation,
        pre_fetched_data: Option<&[u8]>,
        payload: &Payload,
        base_ptr: PartitionPtr,
        block_size: usize,
        simd: CpuSimd,
        ctx: &WorkerContext,
    ) -> Result<usize> {
        let op_type = Type::try_from(op.r#type)?;

        // Zero-allocation stack fast-path for single-extent ops (>95% of ops)
        let mut single_extent: [&mut [u8]; 1] = [&mut []];
        let mut multi_extents: Vec<&mut [u8]>;
        let dst_extents: &mut [&mut [u8]] = if op.dst_extents.len() == 1 {
            let (ptr, len) = self.checked_extent_ptr(
                &op.dst_extents[0],
                base_ptr.0,
                ctx.partition_len,
                block_size,
            )?;
            // SAFETY: checked_extent_ptr bounds-checked ptr..ptr+len inside the mmap,
            // and validate_non_overlapping_extents proved all worker extents are disjoint.
            single_extent[0] = unsafe { slice::from_raw_parts_mut(ptr, len) };
            &mut single_extent[..]
        } else {
            multi_extents = Vec::with_capacity(op.dst_extents.len());
            for extent in &op.dst_extents {
                let (ptr, len) =
                    self.checked_extent_ptr(extent, base_ptr.0, ctx.partition_len, block_size)?;
                // SAFETY: checked_extent_ptr bounds-checked ptr..ptr+len inside the mmap,
                // and validate_non_overlapping_extents proved all worker extents are disjoint.
                multi_extents.push(unsafe { slice::from_raw_parts_mut(ptr, len) });
            }
            &mut multi_extents[..]
        };

        let total_dst_size: usize = dst_extents.iter().map(|e| e.len()).sum();

        let get_verified_data = || -> Result<std::borrow::Cow<'_, [u8]>> {
            let fh_start = if ctx.stats_enabled {
                Some(Instant::now())
            } else {
                None
            };
            let res = if let Some(slice) = pre_fetched_data {
                if !self.cmd.no_verify
                    && let Some(hash) = &op.data_sha256_hash
                {
                    self.verify_sha256(slice, hash).context("hash mismatch")?;
                }
                Ok(std::borrow::Cow::Borrowed(slice))
            } else {
                self.extract_data(op, payload, &ctx.progress_bar, total_dst_size)
            };
            if let Some(t) = fh_start {
                ctx.fetch_hash_ns
                    .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            res
        };

        match op_type {
            Type::Replace => {
                let data = get_verified_data()?;
                let dw_start = if ctx.stats_enabled {
                    Some(Instant::now())
                } else {
                    None
                };
                self.run_op_replace_slice(
                    &data,
                    dst_extents,
                    block_size,
                    total_dst_size,
                    simd,
                    ctx.allow_nt,
                )?;
                if let Some(t) = dw_start {
                    ctx.decomp_write_ns
                        .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                Ok(total_dst_size)
            }
            Type::ReplaceBz => {
                let data = get_verified_data()?;
                let dw_start = if ctx.stats_enabled {
                    Some(Instant::now())
                } else {
                    None
                };
                let mut decoder = BzDecoder::new(&*data);
                self.run_op_replace(&mut decoder, dst_extents, block_size, simd, ctx.allow_nt)?;
                if let Some(t) = dw_start {
                    ctx.decomp_write_ns
                        .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                Ok(total_dst_size)
            }
            Type::ReplaceXz => {
                let data = get_verified_data()?;
                let dw_start = if ctx.stats_enabled {
                    Some(Instant::now())
                } else {
                    None
                };
                let mut decoder = liblzma::bufread::XzDecoder::new(&*data);
                self.run_op_replace(&mut decoder, dst_extents, block_size, simd, ctx.allow_nt)?;
                if let Some(t) = dw_start {
                    ctx.decomp_write_ns
                        .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                Ok(total_dst_size)
            }
            Type::ReplaceZstd => {
                let data = get_verified_data()?;
                let dw_start = if ctx.stats_enabled {
                    Some(Instant::now())
                } else {
                    None
                };
                if dst_extents.len() == 1 {
                    let dst = &mut dst_extents[0];
                    let total_read = ZSTD_DECOMPRESSOR.with(|cell| -> Result<usize> {
                        let mut opt = cell.borrow_mut();
                        let dec = match opt.as_mut() {
                            Some(d) => d,
                            None => opt.insert(
                                zstd::bulk::Decompressor::new()
                                    .context("failed to initialize zstd decompressor")?,
                            ),
                        };
                        dec.decompress_to_buffer(&data, *dst)
                            .context("zstd decompression failed")
                    })?;
                    if total_read < dst.len() {
                        dst[total_read..].fill(0);
                    }
                    let bytes_read_aligned = total_read.div_ceil(block_size) * block_size;
                    ensure!(
                        bytes_read_aligned == total_dst_size,
                        "more dst blocks than data, even with padding"
                    );
                } else {
                    let mut decoder = zstd::stream::read::Decoder::with_buffer(&*data)
                        .context("failed to initialize zstd decoder")?;
                    self.run_op_replace(&mut decoder, dst_extents, block_size, simd, ctx.allow_nt)?;
                }
                if let Some(t) = dw_start {
                    ctx.decomp_write_ns
                        .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                Ok(total_dst_size)
            }
            Type::Zero | Type::Discard => {
                // the OS kernel guarantees new file sectors are strictly zeroed.
                // we safely bypass user-space filling completely to save disk I/O
                Ok(total_dst_size)
            }

            // Catch-all for incremental types (Bsdiff, Brotli, etc.) or unknown future types
            _ => {
                let type_name = format!("{:?}", op_type);

                bail!(
                    "Operation type {} is not supported for full extraction in partition '{}'.",
                    type_name,
                    ctx.part_name
                )
            }
        }
    }

    fn run_op_replace(
        &self,
        reader: &mut impl Read,
        dst_extents: &mut [&mut [u8]],
        block_size: usize,
        simd: CpuSimd,
        allow_nt: bool,
    ) -> Result<()> {
        let dst_len = dst_extents.iter().map(|e| e.len()).sum::<usize>();

        // FAST PATH: Single extent zero-copy decompressive read directly into memory-mapped file
        if dst_extents.len() == 1 {
            let dst = &mut dst_extents[0];
            let mut total_read = 0;
            loop {
                match reader.read(&mut dst[total_read..]) {
                    Ok(0) => break,
                    Ok(n) => total_read += n,
                    Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        return Err(e)
                            .context("failed to read decompressed data directly to extent");
                    }
                }
            }
            let bytes_read_aligned = total_read.div_ceil(block_size) * block_size;
            ensure!(
                bytes_read_aligned == dst_len,
                "more dst blocks than data, even with padding"
            );

            // Force the decoder to hit EOF to trigger trailing CRC/checksum logic, properly bubbling up any I/O errors
            let mut eof_check = [0u8; 1];
            let extra_bytes = reader.read(&mut eof_check).context("failed to check EOF")?;
            ensure!(
                extra_bytes == 0,
                "stream contained more data than extent capacity"
            );
            return Ok(());
        }

        // BUFFERED PATH: Multi-extent using thread-local 1MB buffer; fill buffer completely
        // before flushing so SIMD non-temporal streaming can trigger when `allow_nt` is true.
        let mut total_read = 0usize;
        let mut writer = ExtentsWriter::new(dst_extents, simd, allow_nt);

        COPY_BUFFER.with(|buf_cell| {
            let mut buf = buf_cell.borrow_mut();
            loop {
                let mut filled = 0usize;
                while filled < buf.len() {
                    match reader.read(&mut buf[filled..]) {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e).context("failed to read from decompressor"),
                    }
                }
                if filled == 0 {
                    break;
                }
                writer
                    .write_all(&buf[..filled])
                    .context("failed to write to ExtentsWriter")?;
                total_read += filled;
            }
            Ok::<(), anyhow::Error>(())
        })?;

        let bytes_read_aligned = total_read.div_ceil(block_size) * block_size;
        ensure!(
            bytes_read_aligned == dst_len,
            "more dst blocks than data, even with padding"
        );
        Ok(())
    }

    fn run_op_replace_slice(
        &self,
        data: &[u8],
        dst_extents: &mut [&mut [u8]],
        block_size: usize,
        total_dst_size: usize,
        simd: CpuSimd,
        allow_nt: bool,
    ) -> Result<()> {
        let bytes_read = data.len();

        let bytes_read_aligned = bytes_read.div_ceil(block_size) * block_size;

        ensure!(
            bytes_read_aligned == total_dst_size,
            "more dst blocks than data, even with padding"
        );

        // FAST PATH: single contiguous extent
        if dst_extents.len() == 1 {
            let dst = &mut dst_extents[0];
            let target = &mut dst[..bytes_read];

            if allow_nt && bytes_read >= NT_THRESHOLD {
                simd_copy_large(simd, data, target, true);
            } else {
                target.copy_from_slice(data);
            }

            return Ok(());
        }

        // GENERIC PATH: multiple extents
        let written = ExtentsWriter::new(dst_extents, simd, allow_nt)
            .write(data)
            .context("failed to write to buffer")?;

        ensure!(
            written == bytes_read,
            "failed to write all data to destination extents"
        );

        Ok(())
    }

    #[cfg(feature = "remote")]
    fn fetch_remote_manifest_with_client(
        &self,
        url: &str,
        client: reqwest::blocking::Client,
        base_offset: u64,
    ) -> Result<PayloadSource> {
        let spinner = indicatif::ProgressBar::new_spinner();
        spinner.set_style(
            indicatif::ProgressStyle::with_template("{spinner:.cyan.bold} {msg}").unwrap(),
        );
        spinner.enable_steady_tick(std::time::Duration::from_millis(69));
        spinner.set_message("Reading payload headers...");

        let header = crate::remote::fetch_http_chunk(&client, url, base_offset, 24, &spinner, 24)?;
        let manifest_buf =
            Self::download_remote_manifest(&client, url, base_offset, &header, &spinner)?;
        spinner.finish_and_clear();

        Ok(PayloadSource::Remote {
            manifest_buf,
            url: url.to_string(),
            payload_base_offset: base_offset,
            client,
        })
    }

    #[cfg(feature = "remote")]
    fn download_remote_manifest(
        client: &reqwest::blocking::Client,
        url: &str,
        base_offset: u64,
        header: &[u8],
        spinner: &indicatif::ProgressBar,
    ) -> Result<Vec<u8>> {
        ensure!(header.len() >= 24, "Remote header too short");
        let file_format_version = u64::from_be_bytes(*header[4..12].first_chunk().unwrap());
        let manifest_size = u64::from_be_bytes(*header[12..20].first_chunk().unwrap());

        // Max manifest size is 256 MiB; anything larger is corrupted or malicious
        anyhow::ensure!(
            manifest_size <= 256 * 1024 * 1024,
            "Server sent impossible manifest size ({} bytes), The connection is corrupt or malicious!",
            manifest_size
        );

        let (header_size, sig_size) = if file_format_version >= 2 {
            (
                24,
                u32::from_be_bytes(*header[20..24].first_chunk().unwrap()) as usize,
            )
        } else {
            (20, 0)
        };

        let total_metadata_size = header_size + manifest_size as usize + sig_size;

        spinner.set_length(total_metadata_size as u64);
        spinner.set_style(
            indicatif::ProgressStyle::with_template("{spinner:.cyan.bold} {msg} [{bar:30.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec})")
                .unwrap()
                .progress_chars("=> "),
        );
        spinner.set_message("Downloading Android manifest...");

        crate::remote::fetch_http_chunk(
            client,
            url,
            base_offset,
            total_metadata_size,
            spinner,
            total_metadata_size,
        )
    }

    fn open_payload_file(&self, path_str: &str, need_metadata: bool) -> Result<InputSource> {
        use sysinfo::System;
        use tempfile::NamedTempFile;

        // HTTP remote reader logic here (single Client + single CachingHttpReader + single ZipArchive)
        if path_str.starts_with("http://") || path_str.starts_with("https://") {
            #[cfg(feature = "remote")]
            {
                let client = crate::remote::build_http_client()?;

                let spinner = indicatif::ProgressBar::new_spinner();
                spinner.set_style(
                    indicatif::ProgressStyle::with_template("{spinner:.cyan.bold} {msg}").unwrap(),
                );
                spinner.enable_steady_tick(std::time::Duration::from_millis(69));

                let mut reader =
                    crate::remote::CachingHttpReader::new(client.clone(), path_str, &spinner)?;

                spinner.set_style(
                    indicatif::ProgressStyle::with_template("{spinner:.cyan.bold} {msg}").unwrap(),
                );
                spinner.set_message("Parsing remote payload metadata...");

                let mut magic = [0u8; 4];
                reader
                    .read_exact(&mut magic)
                    .context("Failed to read remote header")?;
                reader.seek(std::io::SeekFrom::Start(0))?;

                let mut base_offset = 0;
                let mut metadata = None;
                if &magic == b"PK\x03\x04" {
                    spinner.set_message("Locating payload.bin inside remote ZIP...");
                    // Capture the length before `archive` borrows `reader`, so
                    // the bare-inner factory path can use it without a conflict.
                    let remote_size = reader.length();
                    let mut archive = ZipArchive::new(&mut reader)?;
                    if need_metadata {
                        metadata = crate::cmd::metadata::extract_metadata_from_zip(&mut archive);
                    }
                    if archive.by_name("payload.bin").is_err() {
                        spinner.set_message("Checking for nested factory image ZIP...");
                        if let Some(factory) =
                            super::factory::try_open_remote(path_str, &client, &mut archive)?
                        {
                            spinner.finish_and_clear();
                            return Ok(InputSource::Factory(factory));
                        }
                        // No nested archive, but the remote file might itself be
                        // a bare inner `image-*.zip` with raw .img entries.
                        if let Some(factory) =
                            super::factory::try_open_remote_self(path_str, &client, remote_size)?
                        {
                            spinner.finish_and_clear();
                            return Ok(InputSource::Factory(factory));
                        }
                    }
                    let zipfile = archive
                        .by_name("payload.bin")
                        .context("Your ZIP URL does not contain payload.bin")?;
                    base_offset = zipfile
                        .data_start()
                        .context("Failed to find data_start inside ZIP URL")?;
                }

                spinner.set_message("Reading payload headers...");
                reader.seek(std::io::SeekFrom::Start(base_offset))?;
                let mut header = [0u8; 24];
                reader.read_exact(&mut header)?;

                let manifest_buf = Self::download_remote_manifest(
                    &client,
                    path_str,
                    base_offset,
                    &header,
                    &spinner,
                )?;
                spinner.finish_and_clear();

                return Ok(InputSource::Payload(
                    PayloadSource::Remote {
                        manifest_buf,
                        url: path_str.to_string(),
                        payload_base_offset: base_offset,
                        client,
                    },
                    metadata,
                ));
            }

            #[cfg(not(feature = "remote"))]
            {
                let _ = need_metadata;
                anyhow::bail!(
                    "HTTP streaming is disabled! as this is a Lite build to save binary space\n\
                    To extract directly from URL, please use the full version of otaripper."
                );
            }
        }

        let path = Path::new(path_str);
        // 1. Open the file and peek magic bytes to identify format
        let mut file = File::open(path)
            .with_context(|| format!("unable to open file for reading: {path:?}"))?;

        // Linux-only sequential read hint only for full-archive extraction
        #[cfg(target_os = "linux")]
        if self.cmd.partitions.is_empty() {
            use std::os::unix::io::AsRawFd;

            if let Ok(meta) = file.metadata() {
                let fd = file.as_raw_fd();
                let size = meta.len() as libc::off_t;

                // SAFETY: fd is a valid open file descriptor owned by `file` for this scope.
                unsafe {
                    let _ = libc::posix_fadvise(fd, 0, size, libc::POSIX_FADV_SEQUENTIAL);
                }
            }
        }

        let mut magic = [0u8; 4];
        file.read_exact(&mut magic)
            .context("Failed to read file header")?;
        file.seek(std::io::SeekFrom::Start(0))?;

        // 2. CASE: ZIP archive (PK\x03\x04)
        if &magic == b"PK\x03\x04" {
            let buffered_file = BufReader::with_capacity(256 * 1024, &file);
            let mut archive = ZipArchive::new(buffered_file)
                .context("File has ZIP magic but is not a valid ZIP archive")?;

            let metadata = if need_metadata {
                crate::cmd::metadata::extract_metadata_from_zip(&mut archive)
            } else {
                None
            };

            if let Ok(mut zipfile) = archive.by_name("payload.bin") {
                if zipfile.compression() == zip::CompressionMethod::Stored {
                    let base_offset = zipfile.data_start().ok_or_else(|| anyhow::anyhow!("Failed to determine the starting byte offset of payload.bin inside the ZIP"))?;
                    // SAFETY: Read-only mapping of an input archive opened exclusively for reading.
                    let mmap = unsafe { Mmap::map(&file) }.context("failed to mmap zip file")?;
                    return Ok(InputSource::Payload(
                        PayloadSource::MappedOffset(mmap, base_offset as usize),
                        metadata,
                    ));
                }

                let payload_size = zipfile.size();

                // LIGHTWEIGHT RAM CHECK: the constructor already refreshes RAM only.
                // sysinfo 0.40 returns a Result; if memory stats are unavailable
                // (minimal container, no /proc), assume 0 so we take the safe
                // temp-file path instead of failing the extraction.
                let available_ram = System::new_with_specifics(
                    RefreshKind::nothing().with_memory(MemoryRefreshKind::nothing().with_ram()),
                )
                .map(|sys| sys.available_memory())
                .unwrap_or(0);

                // HEURISTIC: Use temp file if payload > 50% available RAM to avoid OOM or Swap lag
                if payload_size > available_ram / 2 {
                    eprintln!(
                        "⚠️ Large payload detected ({}). Available RAM: {}. Using localized temp file for safety.",
                        indicatif::HumanBytes(payload_size),
                        indicatif::HumanBytes(available_ram)
                    );

                    // LOCALIZED TEMP: Create in output dir to prevent cross-partition copy performance hits
                    let temp_file = if let Some(ref out_dir) = self.cmd.output_dir {
                        fs::create_dir_all(out_dir)?;
                        NamedTempFile::new_in(out_dir)
                    } else {
                        NamedTempFile::new()
                    }
                    .context("Failed to create temporary file for payload extraction")?;

                    // Stream via 1 MiB BufWriter to avoid 8 KiB write() syscalls and omit fsync
                    {
                        let mut writer = BufWriter::with_capacity(1024 * 1024, temp_file.as_file());
                        io::copy(&mut zipfile, &mut writer)
                            .context("Failed to stream payload.bin from ZIP to disk")?;
                        writer.flush()?;
                    }

                    // SAFETY: Read-only mapping of our private temp file after flush; unified page cache makes writes immediately visible.
                    let mmap = unsafe { Mmap::map(temp_file.as_file()) }
                        .context("Failed to mmap streamed payload")?;

                    return Ok(InputSource::Payload(
                        PayloadSource::Temp(mmap, temp_file),
                        metadata,
                    ));
                }

                // RAM PATH: Small enough to fit comfortably in memory
                let mut buffer = Vec::with_capacity(payload_size as usize);
                zipfile
                    .read_to_end(&mut buffer)
                    .context("Failed to read payload.bin from ZIP into RAM")?;
                return Ok(InputSource::Payload(PayloadSource::Owned(buffer), metadata));
            }

            // No payload.bin? Try a nested factory image ZIP first, then the
            // case where this file is itself a bare inner `image-*.zip`.
            if let Some(factory) = super::factory::try_open(&file, &mut archive)? {
                return Ok(InputSource::Factory(factory));
            }
            if let Some(factory) = super::factory::try_open_self(&file)? {
                return Ok(InputSource::Factory(factory));
            }
        }

        // 3. CASE: Raw payload.bin (Zero-copy mapping)
        // SAFETY: Read-only mapping of an input payload file opened for reading.
        let mmap = unsafe { Mmap::map(&file) }
            .with_context(|| format!("failed to mmap raw payload file: {path:?}"))?;

        Ok(InputSource::Payload(PayloadSource::Mapped(mmap), None))
    }

    fn open_partition_file(
        &self,
        update: &PartitionUpdate,
        partition_dir: impl AsRef<Path>,
    ) -> Result<(Arc<MmapMut>, usize, PathBuf)> {
        let partition_len = update
            .new_partition_info
            .as_ref()
            .and_then(|info| info.size)
            .context("unable to determine output file size")?;

        let filename = Path::new(&Self::sanitize_partition_name(&update.partition_name)?)
            .with_extension("img");
        let path: PathBuf = partition_dir.as_ref().join(filename);

        let mmap = {
            let mut opts = OpenOptions::new();
            opts.read(true).write(true).create_new(true);

            // windows-only optimization: aggressive kernel readahead
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::fs::OpenOptionsExt;
                opts.custom_flags(0x08000000); // FILE_FLAG_SEQUENTIAL_SCAN
            }

            let file = opts
                .open(&path)
                .with_context(|| format!("unable to open file for writing: {path:?}"))?;

            // Linux-only optimization: fast extent pre-allocation via fallocate(2) directly
            // (avoids glibc posix_fallocate's silent single-threaded zero-fill stall on exFAT/FUSE).
            #[cfg(target_os = "linux")]
            if partition_len > 0 {
                use std::os::unix::io::AsRawFd;
                let fd = file.as_raw_fd();
                // SAFETY: fd is a valid open file descriptor owned by `file` for this scope.
                let ret = unsafe { libc::fallocate(fd, 0, 0, partition_len as libc::off_t) };
                if ret != 0 {
                    let err = io::Error::last_os_error();
                    if !matches!(
                        err.raw_os_error(),
                        Some(libc::EOPNOTSUPP) | Some(libc::ENOSYS)
                    ) {
                        eprintln!(
                            "Warning: fallocate failed ({}), extraction continues but may be fragmented",
                            err
                        );
                    }
                }
            }

            file.set_len(partition_len)?;

            // SAFETY: File is newly created with create_new(true) and pre-sized to partition_len.
            unsafe { MmapMut::map_mut(&file) }.with_context(|| {
                // The output file has already been created and sized, but the
                // caller only records it in CleanupState *after* this function
                // returns Ok. Without removing it here, a failed mmap (e.g. an
                // attacker-controlled enormous declared partition size) leaks a
                // stray image into the user's output directory that no cleanup
                // path will ever reclaim.
                let _ = fs::remove_file(&path);
                format!("failed to mmap file: {path:?}")
            })?
        };

        let partition = Arc::new(mmap);
        Ok((partition, partition_len as usize, path))
    }

    #[allow(unused_variables)]
    fn extract_data<'b>(
        &self,
        op: &InstallOperation,
        payload: &'b Payload,
        pb: &ProgressBar,
        total_dst_size: usize,
    ) -> Result<std::borrow::Cow<'b, [u8]>> {
        let data_len = op.data_length.context("data_length not defined")? as usize;
        let offset = op.data_offset.context("data_offset not defined")? as usize;

        let data = match &payload.data {
            crate::payload::PayloadData::Local(local_slice) => {
                let end_offset = offset
                    .checked_add(data_len)
                    .context("data_offset + data_length overflows")?;
                ensure!(
                    end_offset <= local_slice.len(),
                    "data range {}..{} exceeds payload size {}",
                    offset,
                    end_offset,
                    local_slice.len()
                );
                std::borrow::Cow::Borrowed(&local_slice[offset..end_offset])
            }
            #[cfg(feature = "remote")]
            crate::payload::PayloadData::Remote {
                url,
                data_offset,
                client,
            } => {
                let start = data_offset + offset as u64;
                let buf = crate::remote::fetch_http_chunk(
                    client,
                    url,
                    start,
                    data_len,
                    pb,
                    total_dst_size,
                )?;
                std::borrow::Cow::Owned(buf)
            }
        };

        if !self.cmd.no_verify
            && let Some(hash) = &op.data_sha256_hash
        {
            self.verify_sha256(&data, hash).context("hash mismatch")?;
        }
        Ok(data)
    }

    /// Bounds-checks a single destination extent and returns its `(ptr, len)` pair.
    #[inline]
    fn checked_extent_ptr(
        &self,
        extent: &crate::proto::chromeos_update_engine::Extent,
        base_ptr: *mut u8,
        partition_len: usize,
        block_size: usize,
    ) -> Result<(*mut u8, usize)> {
        let start_block = extent.start_block.context("missing start_block")? as usize;
        let num_blocks = extent.num_blocks.context("missing num_blocks")? as usize;

        let start = start_block
            .checked_mul(block_size)
            .context("start_block * block_size overflows")?;
        let len = num_blocks
            .checked_mul(block_size)
            .context("num_blocks * block_size overflows")?;

        ensure!(len != 0, "extent length cannot be zero");
        ensure!(
            start
                .checked_add(len)
                .is_some_and(|end| end <= partition_len),
            "extent {}..{} exceeds partition size {}",
            start,
            start.saturating_add(len),
            partition_len
        );

        // SAFETY: start + len <= partition_len is verified above, so base_ptr.add(start) stays within the mmap allocation.
        let ptr = unsafe { base_ptr.add(start) };
        Ok((ptr, len))
    }

    /// Verifies that `data` hashes to `exp_hash`.
    fn verify_sha256(&self, data: &[u8], exp_hash: &[u8]) -> Result<()> {
        let got = digest(&SHA256, data);
        ensure!(
            got.as_ref() == exp_hash,
            "hash mismatch: expected {}, got {}",
            hex::encode(exp_hash),
            hex::encode(got.as_ref())
        );
        Ok(())
    }

    /// Validates that all dst_extents across all InstallOperations are non-overlapping.
    /// Fast-path checks monotonic ordering in O(N) without sorting; falls back to
    /// O(N log N) sorted interval sweep only when out-of-order extents are encountered.
    fn validate_non_overlapping_extents(
        &self,
        operations: &[InstallOperation],
        block_size: usize,
        partition_len: usize,
    ) -> Result<ExtentLayout> {
        let mut op_end_bytes = Vec::with_capacity(operations.len());
        let mut prev_end = 0u64;
        let mut monotonic = true;

        for op in operations {
            for e in &op.dst_extents {
                let start = e.start_block.context("missing start_block")?;
                let num = e.num_blocks.context("missing num_blocks")?;
                let end = start.checked_add(num).context("extent end overflows u64")?;

                if num == 0 {
                    continue;
                }

                if monotonic {
                    if start >= prev_end {
                        prev_end = end;
                    } else {
                        monotonic = false;
                    }
                }
            }

            if monotonic {
                let end_bytes = (prev_end as u128)
                    .checked_mul(block_size as u128)
                    .context("extent end overflows bytes")?;
                let end_usize = usize::try_from(end_bytes.min(partition_len as u128))
                    .context("extent end overflows usize")?;
                op_end_bytes.push(end_usize);
            }
        }

        if monotonic {
            return Ok(ExtentLayout::Monotonic(op_end_bytes));
        }

        // Slow path: out-of-order extents detected, run full O(N log N) interval sweep
        let mut extents: Vec<(u64, u64)> =
            Vec::with_capacity(operations.len() + (operations.len() / 5));

        for op in operations {
            for e in &op.dst_extents {
                let start = e.start_block.context("missing start_block")?;
                let num = e.num_blocks.context("missing num_blocks")?;
                let end = start.checked_add(num).context("extent end overflows u64")?;
                if num > 0 {
                    extents.push((start, end));
                }
            }
        }

        if extents.len() <= 1 {
            return Ok(ExtentLayout::NonMonotonic);
        }

        extents.sort_unstable_by_key(|(s, _)| *s);

        for w in extents.windows(2) {
            let prev = w[0];
            let curr = w[1];

            ensure!(
                curr.0 >= prev.1,
                "Overlapping destination extents detected: {} < {}",
                curr.0,
                prev.1
            );
        }

        Ok(ExtentLayout::NonMonotonic)
    }

    pub(super) fn create_partition_dir(
        &self,
        metadata: Option<&std::collections::HashMap<String, String>>,
    ) -> Result<(PathBuf, bool)> {
        let now = ZonedDateTime::now();
        let os_version = metadata.and_then(|m| m.get("version_name").map(|v| v.as_str()));
        let os_version_safe = os_version.map(|v| v.replace(['/', '\\', ' ', ':'], "_"));
        let ts = now.strftime("%Y-%m-%d_%H-%M-%S");
        let timestamp_folder = if let Some(v) = os_version_safe {
            format!("extracted_{v}_{ts}")
        } else {
            format!("extracted_{ts}")
        };

        let dir = match &self.cmd.output_dir {
            Some(output_base) => output_base.join(&timestamp_folder),
            None => {
                let current_dir = env::current_dir().with_context(|| {
                    "Failed to determine current directory. Please specify --output-dir explicitly."
                })?;
                current_dir.join(&timestamp_folder)
            }
        };
        let existed = dir.exists();
        fs::create_dir_all(&dir)
            .with_context(|| format!("could not create output directory: {dir:?}"))?;
        Ok((dir, !existed))
    }

    fn get_threadpool(&self) -> Result<ThreadPool> {
        let mut builder = ThreadPoolBuilder::new();
        if let Some(t) = self.cmd.threads
            && t > 0
        {
            builder = builder.num_threads(t);
        }
        builder.build().context("unable to start threadpool")
    }

    /// Calculate and display the total size of the extracted folder
    pub(super) fn display_extracted_folder_size(
        &self,
        partition_dir: impl AsRef<Path>,
    ) -> Result<()> {
        let dir_path = partition_dir.as_ref();

        // Calculate total size recursively
        let total_size = self.calculate_directory_size(dir_path)?;

        // Display the result
        println!("\nExtraction completed successfully!");
        println!("Output directory: {}", dir_path.display());
        println!(
            "Total extracted size: {}",
            indicatif::HumanBytes(total_size)
        );

        // print Network Bytes if anywere downloaded
        #[cfg(feature = "remote")]
        {
            let net_bytes =
                crate::remote::NETWORK_BYTES_READ.load(std::sync::atomic::Ordering::Relaxed);
            if net_bytes > 0 {
                let bold_cyan = Style::new().bold().cyan();
                println!(
                    "Total downloaded size: {}",
                    bold_cyan.apply_to(indicatif::HumanBytes(net_bytes as u64))
                );
            }
        }

        let bold_bright_blue = Style::new().bold().blue();
        println!(
            "Tool Source: {}",
            bold_bright_blue.apply_to("https://github.com/syedinsaf/otaripper")
        );
        Ok(())
    }

    /// Recursively calculate the size of a directory and its contents
    fn calculate_directory_size(&self, path: &Path) -> Result<u64> {
        let metadata = match fs::metadata(path) {
            Ok(m) => m,
            Err(ref e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("failed to read metadata for: {}", path.display()));
            }
        };

        if metadata.is_file() {
            return Ok(metadata.len());
        }

        if metadata.is_dir() {
            let mut total_size = 0u64;
            let entries = fs::read_dir(path)
                .with_context(|| format!("failed to read directory: {}", path.display()))?;

            for entry in entries {
                let entry = entry.with_context(|| {
                    format!("failed to read directory entry in: {}", path.display())
                })?;
                let entry_path = entry.path();
                total_size += self.calculate_directory_size(&entry_path)?;
            }
            return Ok(total_size);
        }
        Ok(0)
    }

    /// Automatically open the extracted folder in the default file manager
    pub(super) fn open_extracted_folder(&self, partition_dir: impl AsRef<Path>) -> Result<()> {
        let dir_path = partition_dir.as_ref();

        // Only attempt to open if the directory exists
        if !dir_path.exists() {
            eprintln!("Warning: Output directory does not exist, cannot open folder");
            return Ok(());
        }

        // Cross-platform folder opening
        cfg_select! {
            target_os = "windows" => {
                use std::process::{Command, Stdio};
                let _ = Command::new("explorer")
                    .arg(dir_path)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| eprintln!("Warning: Failed to open folder: {}", e));
            }
            target_os = "macos" => {
                use std::process::{Command, Stdio};
                let _ = Command::new("open")
                    .arg(dir_path)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| eprintln!("Warning: Failed to open folder: {}", e));
            }
            target_os = "linux" => {
                use std::process::{Command, Stdio};

                // On KDE, using xdg-open triggers a harmless but noisy Qt portal warning (related to kioclient registration).
                // Spawning Dolphin directly avoids this, while still opening the folder correctly.
                if Command::new("dolphin").arg(dir_path).stdout(Stdio::null()).stderr(Stdio::null()).spawn().is_ok() {
                    return Ok(());
                }

                // Fallback to standard xdg-open for non-KDE desktops
                if Command::new("xdg-open").arg(dir_path).stdout(Stdio::null()).stderr(Stdio::null()).spawn().is_ok() {
                    return Ok(());
                }

                eprintln!("Warning: Unable to open folder (dolphin and xdg-open failed)");
            }
            _ => {}
        }

        Ok(())
    }
    fn is_incremental_partition(p: &PartitionUpdate) -> bool {
        p.operations.iter().any(|op| {
            matches!(
                Type::try_from(op.r#type),
                Ok(Type::SourceCopy
                    | Type::SourceBsdiff
                    | Type::BrotliBsdiff
                    | Type::Lz4diffBsdiff
                    | Type::Puffdiff
                    | Type::Zucchini
                    | Type::Bsdiff
                    | Type::Lz4diffPuffdiff)
            )
        })
    }

    /// Validates a manifest-supplied `partition_name` before it is used to build
    /// an output path.
    ///
    /// `partition_name` comes from an untrusted protobuf manifest. Joining it
    /// onto the output directory is unsafe as-is:
    ///
    /// * `"../evil"` escapes the output directory via parent traversal.
    /// * `"/tmp/evil"` is absolute, so `Path::join` discards the base
    ///   directory entirely and writes outside it.
    ///
    /// The file is created and written before any hash is verified, so a
    /// malicious OTA would otherwise be able to create arbitrary files
    /// anywhere the user can write.
    ///
    /// Only a single bare filename component is accepted (no separators, no
    /// `.`, `..`, or empty). `Type::Move` is deliberately NOT treated as an
    /// incremental marker: unlike the BSDIFF/puffdiff family it can legally
    /// appear in a full (non-delta) manifest as an internal copy, so flagging
    /// it would wrongly reject full OTAs.
    fn sanitize_partition_name(name: &str) -> Result<String> {
        ensure!(
            !name.is_empty() && name != "." && name != "..",
            "invalid partition name in manifest: {name:?}"
        );
        ensure!(
            !name.contains('/') && !name.contains('\\'),
            "partition name in manifest must be a single file name, got {name:?}"
        );
        // Reject NUL and other control characters that could truncate or
        // mangle the path on any platform.
        ensure!(
            !name.chars().any(|c| c.is_control()),
            "partition name in manifest contains control characters: {name:?}"
        );
        Ok(name.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_zstd_decompression_valid() {
        let original_data = b"Hello, Android OTA zstd payload test!";
        let compressed = zstd::encode_all(&original_data[..], 3).unwrap();

        let mut decoder = zstd::stream::read::Decoder::new(&compressed[..])
            .context("failed to initialize zstd decoder")
            .unwrap();

        let mut decompressed = Vec::new();
        std::io::Read::read_to_end(&mut decoder, &mut decompressed).unwrap();

        assert_eq!(decompressed, original_data);
    }

    #[test]
    fn test_zstd_decompression_corrupt() {
        let corrupt_data = [0xFF, 0xFE, 0xFD, 0xFC, 0xFB];
        let mut decoder = zstd::stream::read::Decoder::new(&corrupt_data[..])
            .context("failed to initialize zstd decoder")
            .unwrap();

        let mut decompressed = Vec::new();
        assert!(std::io::Read::read_to_end(&mut decoder, &mut decompressed).is_err());
    }

    #[test]
    fn test_zstd_bulk_decompressor_reused() {
        let payloads = [
            b"First payload chunk with enough bytes to verify reuse".as_slice(),
            b"Second chunk!".as_slice(),
        ];
        ZSTD_DECOMPRESSOR.with(|cell| {
            let mut opt = cell.borrow_mut();
            let dec = opt.insert(zstd::bulk::Decompressor::new().unwrap());
            let mut dst = vec![0xAAu8; 4096];
            for orig in payloads {
                let comp = zstd::encode_all(orig, 3).unwrap();
                let n = dec.decompress_to_buffer(&comp, &mut dst).unwrap();
                dst[n..].fill(0);
                assert_eq!(&dst[..orig.len()], orig);
                assert!(dst[orig.len()..].iter().all(|&b| b == 0));
            }
        });
    }

    #[test]
    fn test_validate_extents_monotonic_and_overlap() {
        use crate::proto::chromeos_update_engine::Extent;
        let cmd = crate::cmd::Cmd {
            subcmd: None,
            list: false,
            threads: None,
            output_dir: None,
            partitions: vec![],
            no_verify: false,
            strict: false,
            print_hash: false,
            sanity: false,
            stats: false,
            no_open: true,
            positional_payload: None,
            quiet: true,
            ignore_missing_partitions: false,
        };
        let ext = Extractor { cmd: &cmd };
        let make_op = |start, num| InstallOperation {
            r#type: Type::Replace as i32,
            dst_extents: vec![Extent {
                start_block: Some(start),
                num_blocks: Some(num),
            }],
            ..Default::default()
        };

        // Monotonic with a gap (0..2, then 4..6)
        let ops = vec![make_op(0, 2), make_op(4, 2)];
        match ext
            .validate_non_overlapping_extents(&ops, 4096, 6 * 4096)
            .unwrap()
        {
            ExtentLayout::Monotonic(ends) => assert_eq!(ends, vec![2 * 4096, 6 * 4096]),
            ExtentLayout::NonMonotonic => panic!("expected Monotonic"),
        }

        // Out-of-order but non-overlapping
        let out_of_order = vec![make_op(4, 2), make_op(0, 2)];
        assert!(matches!(
            ext.validate_non_overlapping_extents(&out_of_order, 4096, 6 * 4096)
                .unwrap(),
            ExtentLayout::NonMonotonic
        ));

        // Overlapping must error
        let overlapping = vec![make_op(4, 3), make_op(0, 5)];
        assert!(
            ext.validate_non_overlapping_extents(&overlapping, 4096, 8 * 4096)
                .is_err()
        );
    }

    #[test]
    fn test_incremental_hash_matches_full_sha256() {
        let mut data = vec![0u8; 16384];
        for (i, b) in data.iter_mut().enumerate() {
            *b = ((i * 31 + 7) % 251) as u8;
        }
        // Simulate gap of zeros between op 0 (0..4096) and op 1 (8192..16384)
        data[4096..8192].fill(0);

        let op_end_bytes = vec![4096usize, 16384usize];
        let inc = IncrementalHasher {
            state: Mutex::new(IncrementalHasherState {
                context: DigestContext::new(&SHA256),
                next_op: 0,
                hashed_up_to: 0,
            }),
            completed: vec![AtomicBool::new(false), AtomicBool::new(false)],
            op_end_bytes,
        };

        // Complete op 1 BEFORE op 0 (out-of-order worker completion)
        inc.completed[1].store(true, Ordering::Release);
        {
            let mut g = inc.state.lock().unwrap();
            while g.next_op < inc.completed.len()
                && inc.completed[g.next_op].load(Ordering::Acquire)
            {
                g.next_op += 1;
            }
            assert_eq!(g.next_op, 0);
            assert_eq!(g.hashed_up_to, 0);
        }

        // Now op 0 finishes -> advances all the way through op 1
        inc.completed[0].store(true, Ordering::Release);
        let inc_digest = {
            let mut g = inc.state.lock().unwrap();
            while g.next_op < inc.completed.len()
                && inc.completed[g.next_op].load(Ordering::Acquire)
            {
                g.next_op += 1;
            }
            let target = inc.op_end_bytes[g.next_op - 1];
            let start = g.hashed_up_to;
            g.context.update(&data[start..target]);
            g.hashed_up_to = target;
            assert_eq!(g.hashed_up_to, data.len());
            std::mem::replace(&mut g.context, DigestContext::new(&SHA256)).finish()
        };

        let full_digest = digest(&SHA256, &data);
        assert_eq!(inc_digest.as_ref(), full_digest.as_ref());
    }

    // ---- [A1] regression: manifest partition_name must not escape the output dir ----

    #[test]
    fn test_sanitize_partition_name_rejects_traversal() {
        // Absolute paths: Path::join would discard the base directory entirely.
        for bad in ["/tmp/evil", "/etc/passwd", "/"] {
            assert!(
                Extractor::sanitize_partition_name(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }

        // Relative traversal.
        for bad in ["../evil", "../../evil", "a/../../evil", ".."] {
            assert!(
                Extractor::sanitize_partition_name(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }

        // Any separator, on either platform.
        for bad in ["a/b", "a\\b", "sub/dir/boot"] {
            assert!(
                Extractor::sanitize_partition_name(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }

        // Degenerate and control-character names.
        for bad in ["", ".", "a\0b", "a\nb", "boot\u{1}"] {
            assert!(
                Extractor::sanitize_partition_name(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn test_sanitize_partition_name_accepts_real_partitions() {
        // Real-world partition names must still work, including the odd ones
        // that legitimately contain dots, dashes and parentheses.
        for good in [
            "boot",
            "init_boot",
            "vendor_boot",
            "system_ext",
            "odm",
            "product",
            "socmodem",
            "bluetooth.spu",
            "vendor-kernel",
            "CPCPILog",
            "a",
        ] {
            let out = Extractor::sanitize_partition_name(good)
                .unwrap_or_else(|e| panic!("{good:?} should be accepted: {e}"));
            assert_eq!(out, good);
        }
    }

    #[test]
    fn test_sanitized_partition_name_stays_inside_output_dir() {
        // The actual invariant that matters: whatever the manifest claims, the
        // joined path must remain inside partition_dir.
        let out_dir = std::path::Path::new("/tmp/otaripper-unit-test/output");
        for hostile in ["/tmp/PWNED", "../../evil", "a/b", "..", ".", ""] {
            let name = match Extractor::sanitize_partition_name(hostile) {
                Ok(n) => n,
                Err(_) => continue, // rejected outright: also safe
            };
            let joined = out_dir.join(std::path::Path::new(&name).with_extension("img"));
            assert!(
                joined.starts_with(out_dir),
                "{hostile:?} produced an escaping path: {}",
                joined.display()
            );
        }
    }

    // ---- [A2] regression: delta-only op types must be detected as incremental ----

    #[test]
    fn test_is_incremental_partition_detects_all_delta_ops() {
        use crate::proto::chromeos_update_engine::InstallOperation;

        let delta_types = [
            Type::SourceCopy,
            Type::SourceBsdiff,
            Type::BrotliBsdiff,
            Type::Lz4diffBsdiff,
            Type::Puffdiff,
            Type::Zucchini,
            Type::Bsdiff,
            Type::Lz4diffPuffdiff,
        ];
        for t in delta_types {
            let p = PartitionUpdate {
                partition_name: "system".to_string(),
                operations: vec![InstallOperation {
                    r#type: t as i32,
                    ..InstallOperation::default()
                }],
                ..PartitionUpdate::default()
            };
            assert!(
                Extractor::is_incremental_partition(&p),
                "{t:?} should be recognised as incremental"
            );
        }
    }

    #[test]
    fn test_is_incremental_partition_accepts_full_ops() {
        use crate::proto::chromeos_update_engine::InstallOperation;

        // Full-image op types must NOT be flagged as incremental.
        let full_types = [
            Type::Replace,
            Type::ReplaceBz,
            Type::ReplaceXz,
            Type::ReplaceZstd,
            Type::Zero,
            Type::Discard,
        ];
        for t in full_types {
            let p = PartitionUpdate {
                partition_name: "system".to_string(),
                operations: vec![InstallOperation {
                    r#type: t as i32,
                    ..InstallOperation::default()
                }],
                ..PartitionUpdate::default()
            };
            assert!(
                !Extractor::is_incremental_partition(&p),
                "{t:?} should NOT be flagged as incremental"
            );
        }
    }
}
