#!/usr/bin/env python3
"""Rebuild Swirl's offline Twemoji artwork from the pinned upstream tarball."""

import argparse
import hashlib
from pathlib import Path
import subprocess
import tarfile


VERSION = "17.0.3"
SHA256 = "a0855654b633045ae2337537e77f1bb4361162f7fcd910e613eaab1d6d9c5fca"
OUTPUT = Path(__file__).resolve().parents[1] / "assets/twemoji"
PAGE_BYTES = 128 * 1024


def artwork(path):
    if hashlib.sha256(path.read_bytes()).hexdigest() != SHA256:
        raise ValueError(f"Expected the Twemoji {VERSION} source archive")
    root = f"twemoji-{VERSION}/"
    prefix = root + "assets/svg/"
    icons = {}
    with tarfile.open(path, "r:gz") as archive:
        license_text = archive.extractfile(root + "LICENSE-GRAPHICS").read()
        for entry in archive:
            if not entry.isfile() or not entry.name.startswith(prefix) or not entry.name.endswith(".svg"):
                continue
            codes = entry.name[len(prefix):-4].split("-")
            # Presentation selectors are optional in an emoji: reference.
            key = "".join(chr(int(code, 16)) for code in codes).replace("\ufe0f", "")
            svg = archive.extractfile(entry).read()
            if not key or key in icons or "\0" in key or b"\0" in svg or not svg:
                raise ValueError(f"Invalid or duplicate emoji in {entry.name}")
            icons[key] = svg
    if len(icons) != 4009:
        raise ValueError("Incomplete Twemoji release")
    return icons, license_text


def pages(icons):
    """Group adjacent sequences so a lookup needs only one bounded decode."""
    page = bytearray()
    last = None
    for key, svg in sorted(icons.items()):
        record = key.encode() + b"\0" + svg + b"\0"
        if len(record) > PAGE_BYTES:
            raise ValueError("Oversized Twemoji record")
        if len(page) + len(record) > PAGE_BYTES:
            yield last, page
            page = bytearray()
        page.extend(record)
        last = key
    yield last, page


def build(icons, license_text):
    # Keep each tracked asset under one MiB. The index stores the final
    # sequence in each page followed by the part, offset and packed length.
    parts = [bytearray(), bytearray()]
    index = []
    for key, page in pages(icons):
        packed = subprocess.run(
            ["brotli", "-q", "11", "-w", "17", "-c"],
            input=page, stdout=subprocess.PIPE, check=True,
        ).stdout
        part = min(range(len(parts)), key=lambda i: len(parts[i]))
        index.append(f"{key}\t{part}\t{len(parts[part])}\t{len(packed)}\n")
        parts[part].extend(packed)
    return {
        "LICENSE-GRAPHICS": license_text,
        "pages.tsv": "".join(index).encode(),
        "a.bin": parts[0],
        "b.bin": parts[1],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    for name, data in build(*artwork(args.archive)).items():
        dest = OUTPUT / name
        if args.check:
            if dest.read_bytes() != data:
                raise SystemExit(f"Twemoji data differs in {name}")
        else:
            dest.write_bytes(data)


if __name__ == "__main__":
    main()
