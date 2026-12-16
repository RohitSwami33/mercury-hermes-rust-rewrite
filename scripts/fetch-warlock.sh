#!/usr/bin/env bash
set -euo pipefail

version=0.5.3
case "$(uname -s):$(uname -m)" in
  Linux:x86_64) target=linux-x86_64; sha=2176504fd4bf65eebfd61888c132a401af25bbaf887b9ae14694e93e76597a6a ;;
  Darwin:arm64) target=darwin-aarch64; sha=c04361c9233c29512a49da55db500e8005ecfdad14cff1de9af777b411eb216e ;;
  Darwin:x86_64) target=darwin-x86_64; sha=1d628bf3ac93fceeed38a15878080e9d5a61d36f9e40760c2f04a8c655a43e46 ;;
  MINGW*:x86_64|MSYS*:x86_64) target=windows-x86_64; sha=e9c419080b6a5f123bfc3ce296d4228c44b122a4af20e3684d826ea506d46cd2 ;;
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
