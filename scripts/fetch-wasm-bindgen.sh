#!/usr/bin/env bash
# Fetch the pinned wasm-bindgen CLI matching the web crate's wasm-bindgen version.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DEST="$ROOT/tools/wasm-bindgen"
VERSION="0.2.130"
URL="https://github.com/wasm-bindgen/wasm-bindgen/releases/download/${VERSION}/wasm-bindgen-${VERSION}-x86_64-unknown-linux-musl.tar.gz"
SHA256="9687f3bb551b9f66f37ed32a40d7913a00f7962db653054e56857bc306c3227f"
if [[ -x "$DEST" ]] && "$DEST" --version 2>/dev/null | grep -q "wasm-bindgen ${VERSION}"; then
  echo "wasm-bindgen already present: $DEST"
  exit 0
fi
mkdir -p "$ROOT/tools"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
curl -fsSL -o "$tmp/wasm-bindgen.tar.gz" "$URL"
echo "${SHA256}  $tmp/wasm-bindgen.tar.gz" | sha256sum -c -
tar -xzf "$tmp/wasm-bindgen.tar.gz" -C "$tmp"
install -m 0755 "$tmp/wasm-bindgen-${VERSION}-x86_64-unknown-linux-musl/wasm-bindgen" "$DEST"
"$DEST" --version
