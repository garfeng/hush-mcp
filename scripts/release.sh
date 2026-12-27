#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

VERSION="${1:-$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' Cargo.toml | head -n1)}"
VERSION="${VERSION:-dev}"
OUT_DIR="${2:-$REPO_ROOT/dist}"
export CFLAGS="${CFLAGS:--Oz}"

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

TARGETS=(
  "windows amd64 x86_64-pc-windows-gnu x86_64-pc-windows-gnu .exe"
  "windows arm64 aarch64-pc-windows-gnullvm aarch64-pc-windows-gnullvm .exe"
  "linux amd64 x86_64-unknown-linux-gnu x86_64-unknown-linux-gnu.2.28"
  "linux arm64 aarch64-unknown-linux-gnu aarch64-unknown-linux-gnu.2.28"
  "darwin amd64 x86_64-apple-darwin x86_64-apple-darwin"
  "darwin arm64 aarch64-apple-darwin aarch64-apple-darwin"
)
EDITIONS=(
  "full:"
  "stdio:--no-default-features"
)

SUM_FILE="$OUT_DIR/SHA256SUMS.txt"
: > "$SUM_FILE"

for t in "${TARGETS[@]}"; do
  read -r os arch rust_target zig_target ext <<< "$t"
  ext="${ext:-}"
  for ed in "${EDITIONS[@]}"; do
    label="${ed%%:*}"
    extra_flag="${ed#*:}"
    suffix=""
    if [ -n "$extra_flag" ]; then
      suffix="-stdio"
    fi

    name="hush-v${VERSION}-${os}-${arch}${suffix}"
    stage="$OUT_DIR/$name"
    zip_path="$OUT_DIR/${name}.zip"
    mkdir -p "$stage"

    if [ -n "$extra_flag" ]; then
      cargo zigbuild --release --target "$zig_target" $extra_flag
    else
      cargo zigbuild --release --target "$zig_target"
    fi

    cp "target/${rust_target}/release/hush${ext}" "$stage/hush${ext}"
    cp README.md AGENT_USAGE.md "$stage/"
    cp -r filters "$stage/filters"

    (cd "$stage" && zip -q -r "$zip_path" .)
    rm -rf "$stage"

    if command -v sha256sum >/dev/null 2>&1; then
      (cd "$OUT_DIR" && sha256sum "${name}.zip" >> "$SUM_FILE")
    else
      (cd "$OUT_DIR" && shasum -a 256 "${name}.zip" >> "$SUM_FILE")
    fi
    printf "  %-42s (%s)\n" "${name}.zip" "$label"
  done
done

echo "Done. Checksums written to $SUM_FILE"
