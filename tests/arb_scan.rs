//! End-to-end regression tests for the hardened Qualcomm ARB scanner:
//! hash-table v8 metadata, embedded ELF64 images, and maximum-ARB selection
//! across all present signed bootloader partitions.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use prost::Message;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use otaripper::proto::chromeos_update_engine::{
    DeltaArchiveManifest, Extent, InstallOperation, PartitionInfo, PartitionUpdate,
    install_operation::Type,
};

const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];

fn put_le16(buf: &mut [u8], off: usize, value: u16) {
    buf[off..off + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_le32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_le64(buf: &mut [u8], off: usize, value: u64) {
    buf[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

/// Minimal ELF64 image with a PT_NULL hash segment carrying an ARB record.
/// `version >= 8` uses the 56-byte hash-table header layout.
fn sample_elf(arb: u32, major: u32, minor: u32, version: u32) -> Vec<u8> {
    let mut buf = vec![0u8; 0x400];
    buf[0..4].copy_from_slice(&ELF_MAGIC);
    buf[4] = 2; // ELFCLASS64
    buf[5] = 1; // ELFDATA2LSB
    buf[6] = 1;
    put_le64(&mut buf, 0x20, 64);
    put_le16(&mut buf, 0x36, 56);
    put_le16(&mut buf, 0x38, 1);
    put_le32(&mut buf, 64, 0);
    put_le64(&mut buf, 72, 0x100);
    put_le64(&mut buf, 96, 0x300);

    let hash_start = 0x100;
    let header_off = 4;
    put_le32(&mut buf, hash_start + header_off, version);
    put_le32(&mut buf, hash_start + header_off + 16, 16);
    let record = hash_start + header_off - 4 + if version >= 8 { 56 } else { 40 };
    put_le32(&mut buf, record, major);
    put_le32(&mut buf, record + 4, minor);
    put_le32(&mut buf, record + 8, arb);
    put_le32(&mut buf, record + 12, 0);
    buf
}

fn build_payload(parts: &[(&str, &[u8])]) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(b"CrAU");
    payload.extend_from_slice(&2u64.to_be_bytes());

    let mut partitions = Vec::new();
    let mut data_regions: Vec<Vec<u8>> = Vec::new();
    let mut offset = 0u64;
    let block_size = 4096u64;

    for (name, data) in parts {
        let hash = ring::digest::digest(&ring::digest::SHA256, data)
            .as_ref()
            .to_vec();
        let num_blocks = (data.len() as u64).div_ceil(block_size);
        let padded_len = num_blocks * block_size;
        let mut padded = data.to_vec();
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
        data_regions.push(padded);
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
    for data in &data_regions {
        payload.extend_from_slice(data);
    }
    payload
}

fn write_zip(path: &Path, entries: Vec<(&str, Vec<u8>, CompressionMethod)>) {
    let file = fs::File::create(path).unwrap();
    let mut zw = ZipWriter::new(file);
    for (name, data, compression) in entries {
        let opts = SimpleFileOptions::default().compression_method(compression);
        zw.start_file(name, opts).unwrap();
        zw.write_all(&data).unwrap();
    }
    zw.finish().unwrap();
}

fn otaripper_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_otaripper"))
}

fn run_arbscan(input: &Path) -> String {
    let out = Command::new(otaripper_bin())
        .args(["arbscan", "-n", input.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "arbscan failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn arbscan_ota_reports_max_across_bootloader_partitions() {
    let dir = tempfile::tempdir().unwrap();
    let mut xbl = sample_elf(0, 4, 0, 7);
    let mut tz = sample_elf(1, 5, 0, 8);
    let mut boot = sample_elf(9, 1, 0, 8); // not an ARB candidate partition
    xbl.resize(4096, 0);
    tz.resize(4096, 0);
    boot.resize(4096, 0);
    let payload = build_payload(&[("xbl_config", &xbl), ("tz", &tz), ("boot", &boot)]);
    let ota = dir.path().join("ota.zip");
    write_zip(
        &ota,
        vec![
            ("payload.bin", payload, CompressionMethod::Stored),
            (
                "META-INF/com/android/metadata",
                b"version_name=TEST.1".to_vec(),
                CompressionMethod::Stored,
            ),
        ],
    );

    let stdout = run_arbscan(&ota);
    assert!(stdout.contains("xbl_config     : ARB 0"), "{stdout}");
    assert!(stdout.contains("tz             : ARB 1"), "{stdout}");
    assert!(stdout.contains("ARB Index     : 1"), "{stdout}");
    assert!(stdout.contains("Partition     : tz"), "{stdout}");
    assert!(!stdout.contains("boot           : ARB"), "{stdout}");
}

#[test]
fn arbscan_edl_zip_and_embedded_elf64() {
    let dir = tempfile::tempdir().unwrap();
    let xbl = sample_elf(0, 4, 0, 7);
    let tz = sample_elf(1, 5, 0, 8);
    let edl = dir.path().join("edl.zip");
    write_zip(
        &edl,
        vec![
            (
                "RADIO/xbl_config.img",
                xbl.clone(),
                CompressionMethod::Deflated,
            ),
            ("RADIO/tz.img", tz, CompressionMethod::Deflated),
        ],
    );
    let stdout = run_arbscan(&edl);
    assert!(stdout.contains("ARB Index     : 1"), "{stdout}");
    assert!(stdout.contains("Partition     : tz"), "{stdout}");

    // ELF32 wrapper followed by two embedded ELF64 images; highest ARB wins.
    let mut embedded = vec![0u8; 0x100];
    embedded[0..4].copy_from_slice(&ELF_MAGIC);
    embedded[4] = 1;
    embedded.extend_from_slice(&sample_elf(0, 3, 0, 7));
    embedded.extend_from_slice(&sample_elf(2, 5, 1, 8));
    let image = dir.path().join("xbl.img");
    fs::write(&image, &embedded).unwrap();
    let stdout = run_arbscan(&image);
    assert!(stdout.contains("ARB Index     : 2"), "{stdout}");
    assert!(stdout.contains("Major Version : 5"), "{stdout}");
    assert!(stdout.contains("Minor Version : 1"), "{stdout}");
}

#[test]
fn arbscan_nested_factory_zip_extracts_all_candidates() {
    let dir = tempfile::tempdir().unwrap();
    let inner = dir.path().join("image-test.zip");
    write_zip(
        &inner,
        vec![
            (
                "xbl_config.img",
                sample_elf(0, 4, 0, 8),
                CompressionMethod::Stored,
            ),
            ("tz.img", sample_elf(3, 5, 0, 8), CompressionMethod::Stored),
        ],
    );
    let outer = dir.path().join("factory.zip");
    write_zip(
        &outer,
        vec![(
            "image-test.zip",
            fs::read(&inner).unwrap(),
            CompressionMethod::Deflated,
        )],
    );
    let stdout = run_arbscan(&outer);
    assert!(stdout.contains("xbl_config     : ARB 0"), "{stdout}");
    assert!(stdout.contains("tz             : ARB 3"), "{stdout}");
    assert!(stdout.contains("Partition     : tz"), "{stdout}");
}
