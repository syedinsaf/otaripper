#!/usr/bin/env bash
set -euo pipefail

REPO="syedinsaf/otaripper"
REF="main"
REF_SET=0
LITE=0
LOCAL=0

usage() {
  cat <<EOF
Usage: $(basename "$0") [OPTIONS]

Options:
  --ref <REF>   Git branch, tag, or commit to download and build (default: main)
  --lite        Build Lite binary (--no-default-features, no HTTP streaming)
  --local       Build from the local repository checkout instead of downloading
  -h, --help    Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --ref)
      if [ "$#" -lt 2 ]; then
        echo "❌ --ref requires a value." >&2
        exit 1
      fi
      REF="$2"
      REF_SET=1
      shift 2
      ;;
    --lite)
      LITE=1
      shift
      ;;
    --local)
      LOCAL=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "❌ Unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

ZIP_URL="https://github.com/${REPO}/archive/${REF}.zip"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd)"
BASE_DIR="${SCRIPT_DIR:-$(pwd)}"
WORKDIR="$BASE_DIR/otaripper-native-build"
OUTDIR="$BASE_DIR/otaripper-native"
CREATED_WORKDIR=0

cleanup() {
  if [ "$CREATED_WORKDIR" -eq 1 ] && [ -d "$WORKDIR" ]; then
    echo "🧹 Cleaning up..."
    rm -rf "$WORKDIR"
  fi
}
trap cleanup EXIT

# Preflight: C compiler (required for native crates such as ring, zstd-sys, liblzma-sys)
if ! command -v cc >/dev/null 2>&1 && ! command -v gcc >/dev/null 2>&1 && ! command -v clang >/dev/null 2>&1; then
  echo "❌ No C compiler found (cc, gcc, or clang required for native C dependencies)." >&2
  exit 1
fi

# Determine whether to build from local checkout or download archive
USE_LOCAL="$LOCAL"
if [ "$USE_LOCAL" -eq 0 ] && [ "$REF_SET" -eq 0 ] && [ -f "$BASE_DIR/Cargo.toml" ]; then
  if grep -Eq '^[[:space:]]*name[[:space:]]*=[[:space:]]*"otaripper"' "$BASE_DIR/Cargo.toml"; then
    if [ -t 0 ]; then
      read -rp "➡️  Local otaripper repository detected. Build from local checkout instead of downloading '$REF'? [Y/n]: " ans
      case "${ans:-Y}" in
        [Yy]*) USE_LOCAL=1 ;;
      esac
    else
      USE_LOCAL=1
    fi
  fi
fi

# Preflight: download/unpack tools (only needed when fetching remote archive)
if [ "$USE_LOCAL" -eq 0 ]; then
  for tool in curl unzip; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      echo "❌ Required tool '$tool' not found." >&2
      exit 1
    fi
  done
fi

# Preflight: Rust / Cargo
if ! command -v cargo >/dev/null 2>&1; then
  echo "❌ Rust/Cargo not found."
  echo
  if [ -t 0 ]; then
    read -rp "➡️  Do you want to install Rust using rustup? [y/N]: " yn
    case "$yn" in
      [Yy]*)
        if ! command -v curl >/dev/null 2>&1; then
          echo "❌ 'curl' is required to install rustup." >&2
          exit 1
        fi
        echo "📦 Installing Rust (rustup)..."
        curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs | sh -s -- -y
        # shellcheck disable=SC1090
        source "$HOME/.cargo/env"
        ;;
      *)
        echo "❌ Rust not installed. Aborting."
        exit 1
        ;;
    esac
  else
    echo "❌ Non-interactive shell detected and Rust is not installed. Aborting."
    exit 1
  fi
fi

if [ "$USE_LOCAL" -eq 1 ]; then
  echo "📂 Using local otaripper checkout at $BASE_DIR..."
  BUILDDIR="$BASE_DIR"
else
  echo "⬇️  Downloading otaripper source ($REF)..."
  rm -rf "$WORKDIR"
  mkdir -p "$WORKDIR"
  CREATED_WORKDIR=1
  cd "$WORKDIR"

  curl -fsSL "$ZIP_URL" -o otaripper.zip
  echo "📦 Extracting..."
  unzip -q otaripper.zip

  BUILDDIR="$(find "$WORKDIR" -mindepth 1 -maxdepth 1 -type d -name 'otaripper-*' | head -n1)"
  if [ -z "$BUILDDIR" ] || [ ! -d "$BUILDDIR" ]; then
    echo "❌ Failed to locate extracted otaripper-* directory." >&2
    exit 1
  fi
fi

cd "$BUILDDIR"

# MSRV check
if [ -f "Cargo.toml" ]; then
  REQUIRED_RUST=$(grep -E '^[[:space:]]*rust-version[[:space:]]*=' Cargo.toml | head -n1 | cut -d'=' -f2 | tr -d " \"'" | cut -d'-' -f1)
  if [ -n "$REQUIRED_RUST" ] && command -v rustc >/dev/null 2>&1; then
    CURRENT_RUST=$(rustc --version | awk '{print $2}')
    CURRENT_RUST_CLEAN=$(echo "$CURRENT_RUST" | cut -d'-' -f1)
    LOWEST_VERSION=$(printf '%s\n%s\n' "$REQUIRED_RUST" "$CURRENT_RUST_CLEAN" | sort -V | head -n1)
    if [ "$LOWEST_VERSION" != "$REQUIRED_RUST" ] && [ "$CURRENT_RUST_CLEAN" != "$REQUIRED_RUST" ]; then
      echo "❌ Rust version mismatch"
      echo "  Installed Rust : $CURRENT_RUST"
      echo "  Required Rust  : $REQUIRED_RUST"
      echo
      echo "Please run:"
      echo "  rustup update stable"
      exit 1
    fi
  fi
fi

echo "📦 Fetching dependencies (locked)..."
cargo fetch --locked

CARGO_ARGS=(build --release --locked)
if [ "$LITE" -eq 1 ]; then
  VARIANT_LABEL="Lite"
  OUT_BIN="otaripper-lite"
  CARGO_ARGS+=(--no-default-features)
else
  VARIANT_LABEL="Full"
  OUT_BIN="otaripper"
fi

echo "⚙️  Building $VARIANT_LABEL version (release, CPU=native)..."
RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C target-cpu=native" cargo "${CARGO_ARGS[@]}"

if [ ! -f "target/release/otaripper" ]; then
  echo "❌ Expected output binary not found at target/release/otaripper." >&2
  exit 1
fi

mkdir -p "$OUTDIR"
cp "target/release/otaripper" "$OUTDIR/$OUT_BIN"
chmod +x "$OUTDIR/$OUT_BIN"

echo
echo "✅ Build complete"
echo "📦 Binary location:"
echo "  $OUTDIR/$OUT_BIN"
echo
echo "⚠️  NOTE:"
echo "This binary is optimized for *this* CPU only."
echo "Do NOT redistribute it."
