#!/usr/bin/env sh
# Download the WASI build of CPython used by the run_python sandbox and
# verify its checksum. The file is ~25 MB and is not committed to Git.
set -eu
URL="https://github.com/vmware-labs/webassembly-language-runtimes/releases/download/python%2F3.12.0%2B20231211-040d5a6/python-3.12.0.wasm"
SHA256="e5dc5a398b07b54ea8fdb503bf68fb583d533f10ec3f930963e02b9505f7a763"
DEST="${1:-vendor/python-3.12.0.wasm}"
mkdir -p "$(dirname "$DEST")"
curl -fsSL --retry 3 -o "$DEST.part" "$URL"
if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL=$(sha256sum "$DEST.part" | cut -d' ' -f1)
else
  ACTUAL=$(shasum -a 256 "$DEST.part" | cut -d' ' -f1)
fi
if [ "$ACTUAL" != "$SHA256" ]; then
  rm -f "$DEST.part"
  echo "checksum mismatch: expected $SHA256, got $ACTUAL" >&2
  exit 1
fi
mv "$DEST.part" "$DEST"
echo "saved $DEST (sha256 verified)"
