#!/usr/bin/env python3
"""Check that a directory holds a complete, untampered nightly release.

The nightly workflow runs this before it replaces the `nightly` release. A
complete set is one archive and one `.sha256` sidecar for each target, and no
other files. Each sidecar must name its archive and hold the archive's SHA-256.
Exit 0 when the set is complete; exit 1 and list every problem otherwise.
"""

import hashlib
from pathlib import Path
import re
import sys

# Keep in step with the build matrix in .github/workflows/nightly.yml and
# PLATFORM_MAP in npm-nightly/install.js.
ARCHIVES = (
    "tilth-x86_64-unknown-linux-musl.tar.gz",
    "tilth-aarch64-unknown-linux-musl.tar.gz",
    "tilth-x86_64-apple-darwin.tar.gz",
    "tilth-aarch64-apple-darwin.tar.gz",
    "tilth-x86_64-pc-windows-msvc.zip",
)

SIDECAR_LINE = re.compile(r"^([0-9a-f]{64}) [ *](\S+)$")


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def problems(directory: Path) -> list[str]:
    expected = {name for archive in ARCHIVES for name in (archive, f"{archive}.sha256")}
    present = {path.name for path in directory.iterdir()}
    found = [f"missing {name}" for name in sorted(expected - present)]
    found += [f"unexpected {name}" for name in sorted(present - expected)]
    for archive in ARCHIVES:
        archive_path = directory / archive
        sidecar_path = directory / f"{archive}.sha256"
        if not (archive_path.is_file() and sidecar_path.is_file()):
            continue
        if archive_path.stat().st_size == 0:
            found.append(f"empty {archive}")
            continue
        lines = sidecar_path.read_text(encoding="utf-8", errors="replace").splitlines()
        match = SIDECAR_LINE.match(lines[0]) if len(lines) == 1 else None
        if match is None:
            found.append(f"malformed {sidecar_path.name}")
        elif match.group(2) != archive:
            found.append(f"{sidecar_path.name} names {match.group(2)}, not {archive}")
        elif match.group(1) != sha256(archive_path):
            found.append(f"checksum mismatch for {archive}")
    return found


def main(arguments: list[str]) -> int:
    if len(arguments) != 1 or not Path(arguments[0]).is_dir():
        print("usage: verify_nightly_assets.py <directory>", file=sys.stderr)
        return 2
    found = problems(Path(arguments[0]))
    for problem in found:
        print(f"nightly assets: {problem}", file=sys.stderr)
    if found:
        return 1
    print(f"nightly assets: {len(ARCHIVES)} archives and sidecars verified")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
