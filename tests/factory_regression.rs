//! End-to-end regression tests for the input-opening flow
//! (`open_input` in `extractor.rs`), which dispatches between the payload
//! path and the nested factory image path.
//!
//! These live in `tests/` (integration tests) rather than in `src/` so that
//! `CARGO_BIN_EXE_otaripper` is set by cargo. That env var points directly at
//! the freshly built binary for this crate, which removes the need to search
//! the filesystem for it. The filesystem search was fragile: locally it could
//! resolve to a stale, unrelated binary (silently testing the wrong build),
//! and on CI it could find nothing and panic.
//!
//! Each test runs the extraction in a fresh subprocess because the extractor
//! installs a process-global Ctrl+C handler that `ctrlc` only allows once per
//! process; running two extractions in one process would fail the second.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use otaripper::proto::chromeos_update_engine::{
    DeltaArchiveManifest, Extent, InstallOperation, PartitionInfo, PartitionUpdate,
    install_operation::Type,
};
use prost::Message;

/// Build a minimal valid full-OTA payload.bin with one Replace operation
/// per partition. Returns (payload bytes, per-partition padded data).
fn build_payload(parts: &[(&str, &[u8])]) -> (Vec<u8>, Vec<(String, Vec<u8>)>) {
    let mut payload = Vec::new();
    payload.extend_from_slice(b"CrAU");
    payload.extend_from_slice(&2u64.to_be_bytes());

    let mut partitions = Vec::new();
    let mut data_regions: Vec<(String, Vec<u8>)> = Vec::new();
    let mut offset = 0u64;
    let block_size = 4096u64;

    for (name, data) in parts {
        let data = data.to_vec();
        let hash = ring::digest::digest(&ring::digest::SHA256, &data)
            .as_ref()
            .to_vec();
        let num_blocks = (data.len() as u64).div_ceil(block_size);
        // Pad the data region to a whole number of blocks so the extent
        // (start_block 0, num_blocks) stays within the partition size.
        let padded_len = num_blocks * block_size;
        let mut padded = data.clone();
        padded.resize(padded_len as usize, 0);
        partitions.push(PartitionUpdate {
            partition_name: name.to_string(),
            new_partition_info: Some(PartitionInfo {
                size: Some(data.len() as u64),
                hash: Some(hash.clone()),
            }),
            operations: vec![InstallOperation {
                r#type: Type::Replace as i32,
                data_offset: Some(offset),
                data_length: Some(padded_len),
                dst_extents: vec![Extent {
                    start_block: Some(0),
                    num_blocks: Some(num_blocks),
                }],
                data_sha256_hash: Some(hash),
                ..Default::default()
            }],
            ..Default::default()
        });
        data_regions.push((name.to_string(), padded));
        offset += padded_len;
    }

    let manifest = DeltaArchiveManifest {
        block_size: Some(block_size as u32),
        partitions,
        ..Default::default()
    };
    let manifest_bytes = manifest.encode_to_vec();
    payload.extend_from_slice(&(manifest_bytes.len() as u64).to_be_bytes());
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.extend_from_slice(&manifest_bytes);
    for (_, data) in &data_regions {
        payload.extend_from_slice(data);
    }
    (payload, data_regions)
}

fn stored() -> SimpleFileOptions {
    SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
}

fn write_zip(path: &Path, entries: Vec<(&str, Vec<u8>, SimpleFileOptions)>) {
    let file = fs::File::create(path).unwrap();
    let mut zw = ZipWriter::new(file);
    for (name, data, opts) in entries {
        zw.start_file(name, opts).unwrap();
        zw.write_all(&data).unwrap();
    }
    zw.finish().unwrap();
}

/// The freshly built binary, provided by cargo for integration tests.
fn otaripper_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_otaripper"))
}

/// Run the extraction in a fresh subprocess and assert it succeeds.
fn run_child(args: &[&str]) {
    let exe = otaripper_bin();
    let out = Command::new(&exe)
        .args(args)
        .env("OTARIPPER_REGRESSION_CHILD", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "child extraction failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn extracted_files(out: &Path) -> Vec<PathBuf> {
    // The extractor creates a timestamped subdirectory under the output
    // dir; collect the actual image files from inside it.
    let mut files: Vec<_> = fs::read_dir(out)
        .unwrap()
        .filter_map(|e| e.ok())
        .flat_map(|e| {
            let p = e.path();
            if p.is_dir() {
                fs::read_dir(&p)
                    .unwrap()
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .collect::<Vec<_>>()
            } else {
                vec![p]
            }
        })
        .collect();
    files.sort();
    files
}

/// Regression: a local OTA ZIP with payload.bin must still extract
/// through the payload path after the factory-detection refactor.
#[test]
fn ota_zip_with_payload_bin_extracts() {
    let dir = tempfile::tempdir().unwrap();
    let boot_data = vec![0x5Au8; 8192];
    let vendor_data = vec![0xA5u8; 12288];
    let (payload, _) = build_payload(&[("boot", &boot_data), ("vendor", &vendor_data)]);

    let ota = dir.path().join("ota.zip");
    write_zip(
        &ota,
        vec![
            ("payload.bin", payload, stored()),
            ("android-info.txt", b"x".to_vec(), stored()),
        ],
    );

    let out = dir.path().join("out");
    fs::create_dir_all(&out).unwrap();
    run_child(&[ota.to_str().unwrap(), "-o", out.to_str().unwrap(), "-n"]);

    let files = extracted_files(&out);
    assert_eq!(files.len(), 2, "expected boot.img and vendor.img");
    let names: Vec<String> = files
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(names.contains(&"boot.img".into()));
    assert!(names.contains(&"vendor.img".into()));
    let boot = files.iter().find(|p| p.ends_with("boot.img")).unwrap();
    assert_eq!(fs::read(boot).unwrap(), boot_data);
}

/// Regression: a raw payload.bin file (no ZIP wrapper) must still extract.
#[test]
fn raw_payload_bin_extracts() {
    let dir = tempfile::tempdir().unwrap();
    let data = vec![0x11u8; 16384];
    let (payload, _) = build_payload(&[("boot", &data)]);

    let raw = dir.path().join("payload.bin");
    fs::write(&raw, &payload).unwrap();

    let out = dir.path().join("out");
    fs::create_dir_all(&out).unwrap();
    run_child(&[raw.to_str().unwrap(), "-o", out.to_str().unwrap(), "-n"]);

    let files = extracted_files(&out);
    assert_eq!(files.len(), 1);
    assert_eq!(fs::read(&files[0]).unwrap(), data);
}

/// Regression: a DEFLATED payload.bin inside a ZIP must extract via the
/// temp-file streaming path.
#[test]
fn ota_zip_deflated_payload_extracts() {
    let dir = tempfile::tempdir().unwrap();
    // Block-aligned size (4096 * 5) so the extent stays in bounds.
    let data = vec![0x7Eu8; 4096 * 5];
    let (payload, _) = build_payload(&[("boot", &data)]);

    let ota = dir.path().join("ota.zip");
    write_zip(
        &ota,
        vec![(
            "payload.bin",
            payload,
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )],
    );

    let out = dir.path().join("out");
    fs::create_dir_all(&out).unwrap();
    run_child(&[ota.to_str().unwrap(), "-o", out.to_str().unwrap(), "-n"]);

    let files = extracted_files(&out);
    assert_eq!(files.len(), 1);
    assert_eq!(fs::read(&files[0]).unwrap(), data);
}

/// Factory path: nested image-*.zip with STORED inner archive extracts.
#[test]
fn factory_zip_stored_nested_extracts() {
    let dir = tempfile::tempdir().unwrap();

    let inner_path = dir.path().join("image-test.zip");
    {
        let file = fs::File::create(&inner_path).unwrap();
        let mut zw = ZipWriter::new(file);
        zw.start_file("boot.img", stored()).unwrap();
        zw.write_all(b"BOOT-DATA").unwrap();
        zw.start_file("init_boot.img", stored()).unwrap();
        zw.write_all(b"INIT-BOOT-DATA").unwrap();
        zw.finish().unwrap();
    }
    let inner_bytes = fs::read(&inner_path).unwrap();
    fs::remove_file(&inner_path).unwrap();

    let factory = dir.path().join("factory.zip");
    write_zip(
        &factory,
        vec![
            ("test-build/image-test.zip", inner_bytes, stored()),
            ("android-info.txt", b"require board=x".to_vec(), stored()),
        ],
    );

    let out = dir.path().join("out");
    fs::create_dir_all(&out).unwrap();
    run_child(&[
        factory.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "-n",
        "-p",
        "boot",
    ]);

    let files = extracted_files(&out);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].file_name().unwrap(), "boot.img");
    assert_eq!(fs::read(&files[0]).unwrap(), b"BOOT-DATA");
}

/// Factory path: a bare inner image-*.zip (raw .img entries, no outer
/// wrapper, no payload.bin) passed directly must be detected as a factory
/// archive and extract.
#[test]
fn bare_inner_factory_zip_extracts() {
    let dir = tempfile::tempdir().unwrap();

    // A bare inner archive: .img entries at the top level, no payload.bin.
    let inner = dir.path().join("image-cubs-test.zip");
    {
        let file = fs::File::create(&inner).unwrap();
        let mut zw = ZipWriter::new(file);
        zw.start_file("boot.img", stored()).unwrap();
        zw.write_all(b"BOOT-DATA").unwrap();
        zw.start_file("init_boot.img", stored()).unwrap();
        zw.write_all(b"INIT-BOOT-DATA").unwrap();
        zw.start_file("android-info.txt", stored()).unwrap();
        zw.write_all(b"require board=x").unwrap();
        zw.finish().unwrap();
    }

    let out = dir.path().join("out");
    fs::create_dir_all(&out).unwrap();
    run_child(&[
        inner.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "-n",
        "-p",
        "boot",
    ]);

    let files = extracted_files(&out);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].file_name().unwrap(), "boot.img");
    assert_eq!(fs::read(&files[0]).unwrap(), b"BOOT-DATA");
}

/// Factory path: DEFLATED inner archive falls back to the temp-file path.
#[test]
fn factory_zip_deflated_nested_extracts() {
    let dir = tempfile::tempdir().unwrap();

    let mut inner_bytes = Vec::new();
    {
        let mut cursor = std::io::Cursor::new(&mut inner_bytes);
        let mut zw = ZipWriter::new(&mut cursor);
        zw.start_file("init_boot.img", stored()).unwrap();
        zw.write_all(b"INIT-BOOT-DATA").unwrap();
        zw.finish().unwrap();
    }

    let factory = dir.path().join("factory.zip");
    write_zip(
        &factory,
        vec![(
            "image-nested.zip",
            inner_bytes,
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )],
    );

    let out = dir.path().join("out");
    fs::create_dir_all(&out).unwrap();
    run_child(&[
        factory.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "-n",
        "-p",
        "init_boot.img",
    ]);

    let files = extracted_files(&out);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].file_name().unwrap(), "init_boot.img");
    assert_eq!(fs::read(&files[0]).unwrap(), b"INIT-BOOT-DATA");
}

/// Factory path with --print-hash must succeed and produce the image.
#[test]
fn factory_zip_print_hash_works() {
    let dir = tempfile::tempdir().unwrap();

    let mut inner_bytes = Vec::new();
    {
        let mut cursor = std::io::Cursor::new(&mut inner_bytes);
        let mut zw = ZipWriter::new(&mut cursor);
        zw.start_file("boot.img", stored()).unwrap();
        zw.write_all(b"HASH-ME").unwrap();
        zw.finish().unwrap();
    }

    let factory = dir.path().join("factory.zip");
    write_zip(&factory, vec![("image-x.zip", inner_bytes, stored())]);

    let out = dir.path().join("out");
    fs::create_dir_all(&out).unwrap();
    run_child(&[
        factory.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "-n",
        "-p",
        "boot",
        "--print-hash",
    ]);

    let files = extracted_files(&out);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].file_name().unwrap(), "boot.img");
    assert_eq!(fs::read(&files[0]).unwrap(), b"HASH-ME");
}

/// A ZIP with neither payload.bin nor a nested image archive must fail
/// with a clear error and leave no partial output.
#[test]
fn zip_without_payload_or_factory_fails_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let zip_path = dir.path().join("nope.zip");
    write_zip(&zip_path, vec![("readme.txt", b"hi".to_vec(), stored())]);

    let out = dir.path().join("out");
    fs::create_dir_all(&out).unwrap();
    let exe = otaripper_bin();
    let child = Command::new(exe)
        .args([
            zip_path.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "-n",
        ])
        .env("OTARIPPER_REGRESSION_CHILD", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!child.status.success(), "expected extraction to fail");
    let msg = String::from_utf8_lossy(&child.stderr).to_string();
    assert!(
        msg.contains("payload.bin"),
        "error should mention payload.bin, got: {msg}"
    );
    for entry in fs::read_dir(&out).unwrap() {
        let p = entry.unwrap().path();
        if p.is_dir() {
            assert!(
                fs::read_dir(&p).unwrap().next().is_none(),
                "leftover files in {:?}",
                p
            );
        }
    }
}

/// Malicious factory ZIP with traversal + resource-fork entries must not
/// escape the output directory.
#[test]
fn factory_zip_malicious_names_contained() {
    let dir = tempfile::tempdir().unwrap();

    let mut inner_bytes = Vec::new();
    {
        let mut cursor = std::io::Cursor::new(&mut inner_bytes);
        let mut zw = ZipWriter::new(&mut cursor);
        zw.start_file("../../evil.img", stored()).unwrap();
        zw.write_all(b"EVIL").unwrap();
        zw.start_file("._boot.img", stored()).unwrap();
        zw.write_all(b"RESOURCEFORK").unwrap();
        zw.start_file("boot.img", stored()).unwrap();
        zw.write_all(b"REAL-BOOT").unwrap();
        zw.finish().unwrap();
    }

    let factory = dir.path().join("factory.zip");
    write_zip(&factory, vec![("image-evil.zip", inner_bytes, stored())]);

    let out = dir.path().join("out");
    fs::create_dir_all(&out).unwrap();
    run_child(&[
        factory.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "-n",
        "-p",
        "boot",
    ]);

    let files = extracted_files(&out);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].file_name().unwrap(), "boot.img");
    assert_eq!(fs::read(&files[0]).unwrap(), b"REAL-BOOT");
    assert!(!dir.path().join("evil.img").exists());
    assert!(!out.join("evil.img").exists());
}
