#!/usr/bin/env bash
# Fetch the pinned Deno runtime used by yt-dlp's EJS challenge solver.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DEST="$ROOT/runtime/deno"
VERSION="v2.9.9"
URL="https://github.com/denoland/deno/releases/download/${VERSION}/deno-x86_64-unknown-linux-gnu.zip"
SHA256="96d071a7efe3104f3aab665ea4cfd7be8268a9b0e1ecdb4648b0108da91dd909"
if [[ -x "$DEST" ]] && "$DEST" --version 2>/dev/null | grep -q "deno 2.9.9"; then
  echo "Deno already present: $DEST"
  exit 0
fi
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
curl -fsSL -o "$tmp/deno.zip" "$URL"
echo "${SHA256}  $tmp/deno.zip" | sha256sum -c -
python3 -m zipfile -e "$tmp/deno.zip" "$tmp/out"
install -m 0755 "$tmp/out/deno" "$DEST"
"$DEST" --version | head -1
