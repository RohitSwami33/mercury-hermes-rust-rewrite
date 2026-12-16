#!/usr/bin/env bash
set -euo pipefail

version=0.5.2
case "$(uname -s):$(uname -m)" in
  Linux:x86_64) target=linux-x86_64; sha=c3f0a5b5e5c9beb909dca6a330223a556c7db92ea81340be90fd791fe8314f59 ;;
  Darwin:arm64) target=darwin-aarch64; sha=d58512439e8a80ffc7a109022d0572ade33c29d1152a56b7f057e12bf517968c ;;
  Darwin:x86_64) target=darwin-x86_64; sha=f92b9a8a9aea96811e109f9f693f84a5ade087a8583e211fc348b7220f96a387 ;;
  MINGW*:x86_64|MSYS*:x86_64) target=windows-x86_64; sha=c2a3076c9d129abe033bd993c088c6a1f043a2abd600fa7de2920e492afb9d00 ;;
  *) echo 'No pinned Warlock bundle for this platform' >&2; exit 1 ;;
esac

dest=${1:?Pass an absolute output directory}
mkdir -p "$dest"
archive="$dest/warlock.zip"
curl -fsSL --retry 3 -o "$archive" \
  "https://github.com/Lokee86/warlock-toolchain/releases/download/v$version/lexicon-arcana-bundle-$version-$target.zip"
"${PYO3_PYTHON:-python3}" - "$archive" "$sha" <<'PY'
import hashlib
from pathlib import Path
import sys
from zipfile import ZipFile

archive = Path(sys.argv[1]).resolve()
with archive.open('rb') as stream:
    if hashlib.file_digest(stream, 'sha256').hexdigest() != sys.argv[2]:
        raise SystemExit('Warlock bundle checksum mismatch')
suffix = '.exe' if sys.platform == 'win32' else ''
with ZipFile(archive) as bundle:
    # Lexicon validates the bundled adapter layout even for Rust-only scans.
    for entry in bundle.infolist():
        path = Path(bundle.extract(entry, archive.parent))
        if entry.external_attr >> 16 & 0o111:
            path.chmod(0o755)
print(f"WARLOCK_MCP_TEST_EXE={archive.parent / 'bin' / ('warlock-mcp' + suffix)}")
print(f"LEXICON_ADAPTERS={archive.parent / 'adapters'}")
PY
