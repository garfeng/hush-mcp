#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

VERSION="${1:-$(sed -n 's/.*cliVersion[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' client.go | head -n1)}"
VERSION="${VERSION:-dev}"
OUT_DIR="${2:-$REPO_ROOT/dist}"

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

TARGETS=(
  "windows amd64 .exe"
  "windows arm64 .exe"
  "linux amd64"
  "linux arm64"
  "darwin amd64"
  "darwin arm64"
)
EDITIONS=(
  "full:"
  "nomcp:nomcp"
)

SUM_FILE="$OUT_DIR/SHA256SUMS.txt"
: > "$SUM_FILE"

export CGO_ENABLED=0
for t in "${TARGETS[@]}"; do
  read -r os arch ext <<< "$t"
  ext="${ext:-}"
  for ed in "${EDITIONS[@]}"; do
    label="${ed%%:*}"
    tags="${ed#*:}"
    suffix=""
    if [ -n "$tags" ]; then
      suffix="-$tags"
    fi

    name="lsh-v${VERSION}-${os}-${arch}${suffix}"
    stage="$OUT_DIR/$name"
    zip_path="$OUT_DIR/${name}.zip"
    mkdir -p "$stage"

    if [ -n "$tags" ]; then
      GOOS="$os" GOARCH="$arch" go build -trimpath -ldflags "-s -w" -tags "$tags" -o "$stage/lsh${ext}" .
    else
      GOOS="$os" GOARCH="$arch" go build -trimpath -ldflags "-s -w" -o "$stage/lsh${ext}" .
    fi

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
