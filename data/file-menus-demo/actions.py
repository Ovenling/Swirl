#!/usr/bin/env python3
"""Sample file-menu actions. Publish separate files beside the inputs."""

import itertools
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import zipfile


MEDIA_ACTIONS = {
    "resize": (
        "-resized.png",
        ["-map", "0:v:0", "-frames:v", "1", "-vf",
         "scale=w='min(1600,iw)':h='min(1600,ih)':force_original_aspect_ratio=decrease",
         "-update", "1"],
    ),
    "webp": (
        ".webp",
        ["-map", "0:v:0", "-frames:v", "1", "-c:v", "libwebp", "-quality", "85"],
    ),
    "extract-audio": (
        "-extracted.wav",
        ["-map", "0:a:0", "-vn", "-c:a", "pcm_s16le"],
    ),
    "mp4": (
        ".mp4",
        ["-map", "0:v:0", "-map", "0:a:0?", "-c:v", "libx264", "-pix_fmt",
         "yuv420p", "-vf", "pad=ceil(iw/2)*2:ceil(ih/2)*2", "-c:a", "aac"],
    ),
}


def unique_names(name):
    yield name
    for number in itertools.count(2):
        yield name.with_name(f"{name.stem} ({number}){name.suffix}")


def publish(destination, write):
    # Same filesystem as the destination. Linking publishes a complete file
    # atomically and fails if another invocation already claimed that name.
    with tempfile.TemporaryDirectory(prefix=".swirl-demo-", dir=destination.parent) as directory:
        temporary = Path(directory) / ("output" + destination.suffix)
        write(temporary)
        for candidate in unique_names(destination):
            try:
                os.link(temporary, candidate)
            except FileExistsError:
                continue
            return candidate


def convert(source, destination, options):
    subprocess.run(
        ["ffmpeg", "-hide_banner", "-loglevel", "error", "-nostdin", "-n",
         "-i", source, *options, destination],
        check=True,
    )


def archive(sources, destination):
    members = set()
    with zipfile.ZipFile(destination, "x", compression=zipfile.ZIP_DEFLATED) as output:
        for source in sources:
            name = next(name for name in unique_names(Path(source.name)) if name not in members)
            members.add(name)
            output.write(source, name)


def main():
    if len(sys.argv) < 3 or sys.argv[1] not in {*MEDIA_ACTIONS, "archive"}:
        raise ValueError("Usage: actions.py {resize|webp|extract-audio|mp4|archive} FILE...")
    action, *arguments = sys.argv[1:]
    paths = [Path(argument) for argument in arguments]
    if any(not path.is_absolute() or not path.is_file() for path in paths):
        raise ValueError("The sample actions require absolute paths to regular files.")
    if action == "archive":
        print(publish(paths[0].with_name("selection.zip"), lambda output: archive(paths, output)))
        return
    suffix, options = MEDIA_ACTIONS[action]
    for path in paths:
        destination = path.with_name(path.stem + suffix)
        print(publish(destination, lambda output: convert(path, output, options)))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(f"Swirl file-menu demo: {error}")
