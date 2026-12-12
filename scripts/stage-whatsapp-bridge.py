"""Ship the pinned linked-device bridge alongside the native owner."""

import os
import shutil
import subprocess
import sys
from pathlib import Path


def main() -> None:
    repository = Path(__file__).resolve().parents[1]
    source = repository / "crates/plugins/whatsapp/bridge"
    destination = Path(sys.argv[1]).resolve()
    destination.mkdir(parents=True, exist_ok=True)
    for asset in ("bridge.mjs", "package.json", "package-lock.json"):
        shutil.copyfile(source / asset, destination / asset)
    bun = os.environ.get("MERCURY_BUN", os.environ.get("HERMES_BUN") or shutil.which("bun"))
    if not bun:
        raise SystemExit("Bun 1.4 or newer is required to package the WhatsApp bridge")
    subprocess.run(
        [bun, "install", "--frozen-lockfile", "--production", "--ignore-scripts", "--no-progress"],
        cwd=destination,
        check=True,
    )
    subprocess.run(
        [bun, "-e", "await import('@whiskeysockets/baileys')"],
        cwd=destination,
        check=True,
    )


if __name__ == "__main__":
    main()
