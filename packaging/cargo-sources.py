#!/usr/bin/env python3
"""Generate cargo-sources.json for offline Flatpak builds from Cargo.lock.

Flathub builds without network access, so every crate has to be declared up
front. Cargo.lock already records the SHA-256 of each crates.io archive, so
this script uses only Python's standard library and performs zero downloads.

    python3 packaging/cargo-sources.py > packaging/cargo-sources.json
"""

import json
import sys
import tomllib
from pathlib import Path

CRATES_IO = "https://static.crates.io/crates/{name}/{name}-{version}.crate"
CRATES_IO_SOURCE = "registry+https://github.com/rust-lang/crates.io-index"
VENDOR = "cargo/vendor"


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    lock = tomllib.loads((root / "Cargo.lock").read_text(encoding="utf-8"))

    sources = []
    vendored = {}
    unsupported = []
    for package in lock["package"]:
        name, version = package["name"], package["version"]
        source = package.get("source")
        if source is None:
            continue
        if source != CRATES_IO_SOURCE:
            unsupported.append(f"  {name} {version}, from {source}")
            continue
        checksum = package.get("checksum")
        if checksum is None:
            unsupported.append(f"  {name} {version}, from crates.io with no checksum")
            continue
        sources.append(
            {
                "type": "archive",
                "archive-type": "tar-gzip",
                "url": CRATES_IO.format(name=name, version=version),
                "sha256": checksum,
                "dest": f"{VENDOR}/{name}-{version}",
            }
        )
        vendored[f"{name}-{version}"] = {"package": checksum, "files": {}}

    if unsupported:
        print(
            "cargo-sources.py: Cargo.lock contains non-crates.io packages:",
            *unsupported,
            file=sys.stderr,
        )
        return 1

    for entry, meta in vendored.items():
        sources.append(
            {
                "type": "inline",
                "contents": json.dumps(meta),
                "dest": f"{VENDOR}/{entry}",
                "dest-filename": ".cargo-checksum.json",
            }
        )

    config = (
        "[source.crates-io]\n"
        'replace-with = "vendored-sources"\n\n'
        "[source.vendored-sources]\n"
        f'directory = "{VENDOR}"\n'
    )
    sources.append(
        {
            "type": "inline",
            "contents": config,
            "dest": "cargo",
            "dest-filename": "config.toml",
        }
    )

    json.dump(sources, sys.stdout, indent=2)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
