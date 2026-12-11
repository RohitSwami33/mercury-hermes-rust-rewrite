#!/usr/bin/env bash
set -euo pipefail

case "$(uname -s):$(uname -m)" in
  Linux:x86_64) target=linux-x86_64; sha=6033b0c7e7710f2993346f32efa6e264514cd8408fb4f35981297c85ba0efa26 ;;
  Darwin:arm64) target=darwin-aarch64; sha=ae35d3a56506a24f675401b9acc790c0250dd179a7a71fbcb23e25124d9c6414 ;;
  Darwin:x86_64) target=darwin-x86_64; sha=7d14ae165f133ff88dae253942a4ca95553c2f873d41c35b2204addef8c311ee ;;
  MINGW*:x86_64|MSYS*:x86_64) target=windows-x86_64; sha=73031451bae22587563161f124e439213dea1ce9a3d0d380091e5d8595a7717e ;;
  *) echo 'No pinned Warlock test bundle for this platform' >&2; exit 1 ;;
esac

dest=${1:?Pass an absolute test output directory}
mkdir -p "$dest"
archive="$dest/warlock.zip"
curl -fsSL --retry 3 -o "$archive" \
  "https://github.com/Lokee86/warlock-toolchain/releases/download/v0.4.0/lexicon-arcana-bundle-0.4.0-$target.zip"
"${PYO3_PYTHON:-python3}" - "$archive" "$sha" <<'PY'
import hashlib
from pathlib import Path
import sys
from zipfile import ZipFile

archive = Path(sys.argv[1]).resolve()
with archive.open('rb') as stream:
    if hashlib.file_digest(stream, 'sha256').hexdigest() != sys.argv[2]:
        raise SystemExit('Warlock test bundle checksum mismatch')
name = 'warlock-mcp.exe' if sys.platform == 'win32' else 'warlock-mcp'
with ZipFile(archive) as bundle:
    executable = Path(bundle.extract(f'bin/{name}', archive.parent))
executable.chmod(0o755)
print(f'WARLOCK_MCP_TEST_EXE={executable}')
PY
