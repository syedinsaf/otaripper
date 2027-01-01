<!-- markdownlint-configure-file {
  "MD033": false,
  "MD041": false
} -->

<div align="center">

# otaripper

Extract partitions from Android OTA files with cryptographic verification, strong reliability guarantees, and high-performance execution.

[![Crates.io](https://img.shields.io/crates/v/otaripper?style=for-the-badge&logo=rust&logoColor=white&label=crates.io&color=rust)](https://crates.io/crates/otaripper)
[![GitHub release](https://img.shields.io/github/v/release/syedinsaf/otaripper?style=for-the-badge&logo=github&logoColor=white&color=rust)](https://github.com/syedinsaf/otaripper/releases)
[![Downloads](https://img.shields.io/github/downloads/syedinsaf/otaripper/total?style=for-the-badge&logo=github&logoColor=white&color=rust)](https://github.com/syedinsaf/otaripper/releases)
[![License](https://img.shields.io/github/license/syedinsaf/otaripper?style=for-the-badge&logo=github&logoColor=white&color=rust)](LICENSE)
[![Listed on Rustyard](https://img.shields.io/badge/listed%20on-Rustyard-%23fd5501?style=for-the-badge)](https://rustyard.store/apps/otaripper/)


[Download](https://github.com/syedinsaf/otaripper/releases) •
[Quick Start](#quick-start) •
[Build Guide](#building-from-source) •
[Technical Details](TECHNICAL.md)

</div>

---

## Table of Contents

* [Overview](#overview)
* [Feature Comparison](#feature-comparison)
* [Performance](#performance)
* [Quick Start](#quick-start)
* [Basic Usage](#basic-usage)
* [Cleanup](#cleanup)
* [Command Options](#command-options)
* [Building from Source](#building-from-source)
* [Contributing](#contributing)
* [Acknowledgments](#acknowledgments)
* [Show Your Support](#show-your-support)
* [License](#license)
* [Disclaimer](#disclaimer)

For in-depth architecture and performance details, see [TECHNICAL.md](TECHNICAL.md)

---

## Overview

**otaripper** extracts partitions from Android OTA packages (`payload.bin` or full OTA `.zip` files) and also supports Google factory image ZIPs with a nested `image-*.zip` containing raw `.img` files.

The tool is written in Rust and prioritizes:

* Cryptographic correctness and data integrity
* Predictable, fail-safe behavior
* High-performance, multi-threaded execution
* SIMD-accelerated memory operations
* Guaranteed cleanup on failure or interruption

Unlike many extraction tools, otaripper **verifies output images by default** and refuses to leave behind partially valid or corrupted files.

⚠️ Incremental OTA packages are intentionally **not supported**.

---

## Feature Comparison

| Feature                       | otaripper v3.8                    | payload-dumper-go  | payload_dumper (Python) |
| :---------------------------- | :-------------------------------- | :----------------- | :---------------------- |
| **Output Verification**       | ✅ Pipelined SHA-256              | ❌                 | ❌                      |
| **Factory Image ZIPs**        | ✅ Nested + Bare Inner Archives   | ❌                 | ❌                      |
| **Remote HTTP Streaming**     | ✅ Parallel (1-RTT Init)          | ❌                 | ❌                      |
| **Network Error Recovery**    | ✅ Auto-Resume & Backoff          | ❌                 | ❌                      |
| **Zstd Compressed Payloads**  | ✅ Minor v10 (Vivo / iQOO)        | ❌                 | ❌                      |
| **SIMD Acceleration**         | ✅ AVX-512 / AVX2 / SSE4.1 / SSE2 | ❌                 | ❌                      |
| **Qualcomm ARB Analysis**     | ✅ OTA / Raw Payload / EDL        | ❌                 | ❌                      |
| **Firmware Metadata Parsing** | ✅ Banner + Folder Naming         | ❌                 | ❌                      |
| **Corrupt Image Detection**   | ✅ Sanity Checks                  | ❌                 | ❌                      |
| **Cache-Aware Large Writes**  | ✅ Non-Temporal Streaming         | ❌                 | ❌                      |
| **Zero-Copy Decompression**   | ✅ Direct-to-Mmap + Zstd Pool     | ❌                 | ❌                      |
| **Direct ZIP Memory Mapping** | ✅ Zero-Copy (`STORED`)           | ❌ (Extracts temp) | ❌                      |
| **Graceful Interruption**     | ✅ Clean `Ctrl+C` Handling        | ❌                 | ❌                      |
| **Auto-Cleanup on Failure**   | ✅ Transactional Rollback         | ❌                 | ❌                      |
| **Performance Statistics**    | ✅ Per-Phase Breakdown            | ❌                 | ❌                      |
| **Selective Extraction**      | ✅                                | ✅                 | ✅                      |
| **Multi-Threaded**            | ✅                                | ✅                 | ❌ (Single-threaded)    |
| **Cross-Platform**            | ✅ (9 Native Targets)             | ✅                 | ⚠️ Python               |
| **Standalone Binary**         | ✅ (Full & Lite)                  | ✅                 | ❌                      |

> *Comparison reflects upstream [`ssut/payload-dumper-go`](https://github.com/ssut/payload-dumper-go) and [`vm03/payload_dumper`](https://github.com/vm03/payload_dumper) feature sets as of 2026; maintained forks may differ.*
>
> otaripper is designed to fail early and cleanly rather than produce questionable output.

---

## Performance

otaripper automatically detects CPU capabilities and selects the optimal execution path.

Version **3.8.1** delivers high-throughput extraction with pipelined SHA-256 verification, reusable bulk Zstandard (`zstd`) decompression, SIMD non-temporal memory streaming (`AVX-512` / `AVX2` / `SSE4.1` / `SSE2`, plus LLVM-auto-vectorized NEON on `aarch64`), Google factory image ZIP support (nested and bare inner archives), local/remote `payload.bin` and EDL ARB inspection, smart metadata parsing, 1-RTT parallel chunked Remote HTTP Streaming, and massive I/O savings:

* **Factory Image ZIP Extraction**: Extracts `.img` partitions from Google factory image ZIPs, both nested `image-*.zip` archives and bare inner archives, with parallel `-t` workers, in-place `STORED` Range-request reads for remote URLs, and full `-l`/`-p`/`--print-hash`/`--sanity`/`--stats` support.
* **Pipelined Verification & Bulk Zstd Reuse**: Computes partition SHA-256 digests incrementally across monotonic operations while writes finish, and reuses thread-local `zstd::bulk::Decompressor` buffers for zero-allocation single-extent decompression.
* **Hardware-Protected SIMD Streaming**: Alignment-safe non-temporal stores (`vmovntdq` on AVX-512 / AVX2) gated on copy size (1 MiB) and partition size (64 MiB) bypass CPU cache pollution for gigabyte-scale partition writes with zero risk of CPU alignment faults.
* **First-Class ARM64 & Windows 11 on ARM Support**: Native `aarch64` builds across Windows 11 ARM64 (Snapdragon X / Copilot+ PCs with `+crt-static`), macOS Apple Silicon, Linux ARM64, and Android Termux — leveraging hardware ARMv8 SHA-256 crypto acceleration and LLVM-vectorized NEON SIMD paths with zero emulation overhead.
* **Resilient RAM & Container Adaptation**: Dynamically checks physical RAM to choose between zero-copy memory decompression and localized disk streaming, with graceful fallbacks in minimal containers lacking `/proc`.
* **Zstandard (`zstd`) Decompression**: Full support for Android update engine minor version 10 operations (`REPLACE_ZSTD`), enabling fast, streamable extraction of modern zstd-compressed OTAs (e.g. Vivo, iQOO) directly into single-extent zero-copy memory maps or SIMD worker pools.
* **Parallel HTTP Streaming (1-RTT Init & Keep-Alive Cache)**: Extracts specific partitions directly from a remote URL using parallel 8 MiB chunked `Range` requests, initial 1-RTT ZIP head+tail pre-fetching (`CachingHttpReader`), and sliding miss caching.
* **Network Resilience**: Built-in automatic retries with exponential backoff and real-time offline detection. Never fail an extraction due to a temporary connection drop again.
* **Smart Firmware Metadata**: Automatically parses OS Version and Security Patches from the ZIP, printing a beautiful info banner and using the OS version to dynamically name the output extraction folder.
* **Direct ZIP Memory Mapping**: Bypasses the traditional temp-file extraction step for `STORED` OTA zips, mapping the internal `payload.bin` straight from the disk using a zero-copy offset.
* **Modern Decompression Engine**: Upgraded `liblzma` backend safely handles modern Android payloads utilizing the ARM64 BCJ filter (e.g., Xiaomi HyperOS).
* **Modular Engine Architecture**: Breaking the monolithic extraction logic into specialized `extractor` and `simd` modules.
* **Thread-Local Buffer Pooling**: Drastically amortizing memory allocations across deep Rayon threadpools.
* **Zero-Copy Decompression**: Triggering purely alloc-free extraction paths when output blocks map cleanly to continuous extents.
* **Strict SIMD Encapsulation**: Cleanly isolating CPU vector operations (`AVX-512`, `AVX2`, `SSE2`) through non-temporal cache-bypassing mechanisms.

```

Throughput Example (3GB system partition)
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
otaripper (AVX-512)  ████████████ 2.8 GB/s
otaripper (AVX2)     ████████     1.9 GB/s
payload-dumper-go    ████         1.0 GB/s
payload_dumper       ██           0.4 GB/s
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

```

> *Illustrative throughput example for a local NVMe `STORED` payload extraction; actual speeds depend on storage bandwidth, compression algorithm (`raw`/`zstd`/`xz`/`bzip2`), and CPU SIMD support.*

Performance scales with:

* storage speed (NVMe > SATA > HDD)
* compression format
* CPU SIMD capability

For architectural details, see [TECHNICAL.md](TECHNICAL.md)

---

## Quick Start

### Installation

Prebuilt packaged archives are available on the [Releases](https://github.com/syedinsaf/otaripper/releases) page. Download the archive matching your platform:

* **Windows (MSVC x64):** `otaripper-X.Y.Z-windows-msvc-x86_64.zip`
* **Windows (MSVC ARM64):** `otaripper-X.Y.Z-windows-msvc-arm64.zip` *(Snapdragon X / Copilot+ PCs)*
* **Windows (GNU x64):** `otaripper-X.Y.Z-windows-gnu-x86_64.zip`
* **Linux (glibc):** `otaripper-X.Y.Z-linux-x86_64.tar.gz`
* **Linux (static/musl):** `otaripper-X.Y.Z-linux-static-x86_64.tar.gz`
* **Linux (ARM64):** `otaripper-X.Y.Z-linux-arm64.tar.gz`
* **macOS (Intel):** `otaripper-X.Y.Z-macos-x86_64.tar.gz`
* **macOS (Apple Silicon):** `otaripper-X.Y.Z-macos-arm64.tar.gz`
* **Android / Termux (ARM64):** `otaripper-X.Y.Z-android-arm64.zip`

Once extracted, you will find the main executable cleanly named **`otaripper`** (or `otaripper.exe` on Windows).

> **Note:** Each release also includes an ultra-minimalist `otaripper-lite` executable alongside the main binary. The lite version is compiled without remote HTTP streaming capabilities (`--no-default-features`), resulting in an exceptionally compact footprint for users only performing local extractions.

### Verifying Downloads

otaripper releases follow a "Gold Standard" two-layer checksum architecture:
1. **Download Verification:** The release page hosts a master `checksums.txt` file containing hashes for all `.tar.gz` and `.zip` archives.
2. **Binary Verification:** Upon extracting the archive, you will find an `otaripper-X.Y.Z-<platform>.sha256` file enclosed alongside the executables. Run `sha256sum -c *.sha256` in your terminal to instantly verify the integrity of the extracted binaries.

### Windows (winget)

otaripper is available via the Windows Package Manager (automatically installs native `x64` or `ARM64` builds):

```powershell
winget install syedinsaf.otaripper
```

To update to the latest version:

```powershell
winget update syedinsaf.otaripper
# or
winget upgrade syedinsaf.otaripper
```

### macOS & Linux — Debian, Ubuntu, Fedora, etc. (Homebrew)

On macOS and non-Arch Linux distributions (**Debian, Ubuntu, Fedora, RHEL, openSUSE, etc.**), [Homebrew](https://brew.sh) is the recommended way to install and keep `otaripper` up to date via the official [Homebrew tap](https://github.com/syedinsaf/homebrew-tap) (Apple Silicon, Intel macOS, ARM64 Linux, and static `x86_64` Linux):

```bash
brew install syedinsaf/tap/otaripper
```

Or add the tap once and install:

```bash
brew tap syedinsaf/tap
brew install otaripper
```

The tap formula updates automatically with every new release. To update `otaripper` to the latest version:

```bash
brew update
brew upgrade otaripper
```

> **Note:** Don't have Homebrew on Linux yet? Install it from [brew.sh](https://brew.sh) for automatic `brew upgrade` updates, or grab a standalone binary archive directly from [GitHub Releases](https://github.com/syedinsaf/otaripper/releases). Homebrew installs the full `otaripper` CLI with HTTP streaming support; `otaripper-lite` is available on [GitHub Releases](https://github.com/syedinsaf/otaripper/releases).

### Arch Linux (AUR)

otaripper is available on the AUR as two packages:

```bash
# Prebuilt static musl binary (x86_64, zero runtime dependencies, no compile — recommended)
paru -S otaripper-bin
# or
yay -S otaripper-bin

# Build natively from source (x86_64 & aarch64, links system xz/glibc, requires cargo/rust)
paru -S otaripper
# or
yay -S otaripper
```

Both packages provide `otaripper` and conflict cleanly so you can switch between them anytime. Other targets (such as Lite builds) are available on [GitHub Releases](https://github.com/syedinsaf/otaripper/releases).

---

## Basic Usage

Extract everything:

```bash
otaripper ota.zip
```

List partitions:

```bash
otaripper -l ota.zip
```

Extract selected partitions:

```bash
otaripper ota.zip -p boot,vendor_boot,init_boot
```

Extract specific images from a **factory image ZIP** (including Google factory packages whose `image-*.zip` is nested inside the outer ZIP). Partition names may be given with or without `.img`:

```bash
otaripper factory.zip -l
otaripper factory.zip -p boot,init_boot
```

🌐 **Remote HTTP Streaming (Zero-Download Extraction):**

Extract specific partitions directly from a web URL without downloading the full OTA package!

```bash
otaripper https://android.googleapis.com/packages/ota-api/package.zip -p boot,init_boot
```

Factory image ZIPs can also be streamed directly from a URL; only the selected `.img` entries are downloaded/decompressed from the nested image archive:

```bash
otaripper https://dl.google.com/developers/android/CANARY/images/factory/cubs_beta-zp11.261016.008-factory-901257f0.zip -p boot
```

Print hashes:

```bash
otaripper ota.zip --print-hash
```

Strict verification:

```bash
otaripper ota.zip --strict
```

Disable automatic folder opening:

```bash
otaripper ota.zip -n
```

Analyze Qualcomm bootloader Anti-Rollback (ARB) metadata (accepts `.img`/`.elf` images, raw `payload.bin`, `.zip` OTA/EDL/factory archives, HTTP URLs, or directories). ARB is checked across all present signed bootloader partitions (`xbl_config`, `tz`, `xbl`, `abl`, `uefi`, `hyp`, `keymaster`, `xbl_ramdump`) and the highest parseable index is reported. The parser handles hash-table v8 headers, classic layouts, and embedded ELF64 images inside multi-image containers.

> **ARB implementation credits:** otaripper's original ARB scanner was implemented by **Syed Insaf**. The multi-partition and newer-layout detection enhancements are informed by **Bartixxx32**'s [OnePlus-antirollchecker](https://github.com/Bartixxx32/OnePlus-antirollchecker) and the original `xbl_config` ARB extraction concept from **Jonas Salo (koaaN)**'s [arbextract](https://github.com/koaaN/arbextract).

```bash
otaripper arb update.zip
# or raw payload.bin
otaripper arb payload.bin
# or directories
otaripper arb CPH2583_EDL_Folder/
```

🌐 **Remote ARB Inspection (Zero-Download) & Interactive Export:**

Instantly check the ARB index of an OTA or EDL firmware update without downloading the massive 3GB+ zip file! `otaripper` will intelligently stream and extract only the tiny bootloader candidate image (e.g. `xbl_config.img` or `xbl_config.elf`) directly from the URL over the internet. You can optionally export the metadata into a beautifully formatted, platform-sanitized JSON file named dynamically after your device model, software build, and ARB index:

```text
$ otaripper arb https://example.com/firmware.zip
[arbscan] Connecting to remote server...
[arbscan] EDL firmware zip detected. Scanning for bootloader image...
[arbscan] Found candidate: RADIO/xbl_config.img. Extracting temporarily...
[arbscan] Analyzing: extracted_bootloader.img

OEM Metadata
────────────
  Major Version : 3
  Minor Version : 0
  ARB Index     : 1
  Partition     : xbl_config

Write JSON output? [y/N]: y
Device model      : PJZ110
Update / build    : PJZ110_16.0.5.701(CN01)_260303

✔ JSON written: PJZ110_16.0.5.701(CN01)_260303_ARB(1).json
```

---

## Cleanup

Remove previously extracted folders:

```bash
otaripper clean
```

Clean a specific directory:

```bash
otaripper clean -o /path/to/output
```

The cleanup command only removes directories matching `extracted_*`
and refuses to operate on filesystem roots for safety.

---

## Command Options

| Option             | Description                         |
| ------------------ | ----------------------------------- |
| `-l, --list`       | List partitions only                |
| `-p, --partitions` | Extract specific partitions         |
| `-o, --output-dir` | Custom output directory             |
| `--strict`         | Enforce manifest hashes             |
| `--no-verify`      | Disable verification (unsafe)       |
| `--print-hash`     | Print SHA-256 hashes                |
| `--sanity`         | Detect obviously invalid output     |
| `--stats`          | Show performance statistics         |
| `-t, --threads`    | Thread control (1–256, 0 = auto)    |
| `-n, --no-open`    | Disable folder auto-open            |
| `clean`            | Remove `extracted_*` folders safely |
| `arbscan`, `arb`   | Extract ARB metadata from bootloader images or payloads |

---

## Building from Source

### Requirements

* **Rust 1.100 or newer** (MSRV)
* Git
* C compiler (gcc / clang / MSVC) - required by some native dependencies

### Build

We provide two built-in Cargo aliases for easy compilation:

```bash
git clone https://github.com/syedinsaf/otaripper.git
cd otaripper

# Build the standard CLI (with Remote HTTP Streaming support)
cargo full

# Build the 'lite' CLI (Network-free, local extraction only)
cargo lite
```

**Binary output:**

* Full Build: `target/release/otaripper`
* Lite Build: `target/lite/release/otaripper`

> **Note:** The `cargo lite` alias automatically isolates its output into a separate `target/lite/` directory. This ensures you can compile and test both versions side-by-side locally without them overwriting each other!

---


## Native Optimized Build (Advanced)

otaripper can be built locally with **CPU-specific optimizations** for maximum performance.
This enables all instruction sets supported by your CPU (AVX2 / AVX-512 / ARMv8, etc.).

⚠️ **Important:**
Binaries built this way are **NOT portable** and **must NOT be redistributed**.

---

### Linux / macOS (build.sh)

A helper script is provided to:
- download the source
- optionally install Rust (with confirmation)
- build a **CPU-native release binary**
- clean up all intermediate files

#### Requirements
- A C toolchain (`gcc` / `clang`)
- Rust (installed automatically via `rustup` if missing; `curl` needed if installing Rust or downloading source)
- `curl` & `unzip` (only when downloading from GitHub; `--local` / local checkout detection needs neither)

#### Usage

```bash
chmod +x build.sh
./build.sh
```

Optional flags: `./build.sh --lite` (builds `otaripper-lite` without remote HTTP streaming), `./build.sh --local` (builds from the current local checkout), or `./build.sh --ref v3.8.1` (builds a specific tag/branch).

Output binary:
After running `build.sh`, a new folder named `otaripper-native`
will be created **in the same directory where `build.sh` is located**.


```text
otaripper-native/otaripper
# or otaripper-native/otaripper-lite (with --lite)
```

---

### Windows (PowerShell – MSVC)

On Windows (both x64 and ARM64), a native PowerShell script is provided.
It uses the official **Windows rustup installer** and defaults to the **MSVC toolchain**.

#### Requirements

* Windows 10 / 11
* PowerShell 5.1 or newer
* Visual Studio Build Tools with C++ workload (checked automatically before building)

#### Usage

Before running the script, allow execution **for the current session only**:

```powershell
Set-ExecutionPolicy -Scope Process -ExecutionPolicy Bypass
```

Then run:

```powershell
.\build.ps1
```

Optional flags: `.\build.ps1 -Lite` (builds `otaripper-lite.exe` without remote HTTP streaming), `.\build.ps1 -Local` (builds from the current local checkout), or `.\build.ps1 -Ref v3.8.1` (builds a specific tag/branch).

Output binary:
After running `build.ps1`, a new folder named `otaripper-native`
will be created **in the same directory where `build.ps1` is located**.

```text
otaripper-native\otaripper.exe
```

---

### Notes

* Native builds use `-C target-cpu=native`
* Performance may be significantly higher than portable binaries
* These builds are intended for **local use only**
* GitHub Releases remain the recommended option for most users

---

## Contributing

Testing, bug reports, and performance feedback are welcome.

Please include:

* OS, CPU, RAM
* otaripper version (e.g. 3.8.1)
* OTA size and format
* logs or error messages if available

Pull requests should:

1. Build cleanly
2. Preserve safety guarantees
3. Avoid introducing undefined behavior
4. Keep performance regressions justified

---

## Acknowledgments

otaripper benefits greatly from real-world testing and feedback.

Special thanks to [@jeanrivera](https://github.com/jeanrivera) for the nested factory image ZIP extraction
feature (#72), along with extensive validation, edge-case testing, and
correctness feedback.

Thanks also to:

* Android Open Source Project documentation
* Rust ecosystem maintainers
* Users who reported bugs and performance issues

---

## Show Your Support

If otaripper helped you:

* **Star the repository** — https://github.com/syedinsaf/otaripper
* **Report issues** — https://github.com/syedinsaf/otaripper/issues
* **Submit pull requests** — https://github.com/syedinsaf/otaripper/pulls
* **Share with others** — https://github.com/syedinsaf/otaripper

---

## License

otaripper is licensed under the **Apache License 2.0**.
See [LICENSE](LICENSE) for details.

---

## Disclaimer

Use at your own risk.

* Always verify extracted images before flashing
* Keep backups whenever possible
* Understand your device and bootloader requirements

The author and contributors are not responsible for data loss,
bricked devices, or damage resulting from misuse.

---
