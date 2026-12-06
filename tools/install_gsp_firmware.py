#!/usr/bin/env python3
"""Install verified GSP images from extracted nvdriver-firmware release archives."""

import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import tempfile


GSP_IMAGES = {"gsp_tu10x.bin", "gsp_ga10x.bin"}


def verified_file(source, record):
    relative = PurePosixPath(record["path"])
    if relative.is_absolute() or ".." in relative.parts:
        raise ValueError(f"invalid archive path: {relative}")
    path = source / relative
    if not path.resolve().is_relative_to(source.resolve()) or not path.is_file():
        raise ValueError(f"missing archive file: {relative}")
    expected = record["sha256"]
    if not isinstance(expected, str) or not re.fullmatch(r"[0-9a-f]{64}", expected):
        raise ValueError(f"invalid SHA-256 for {relative}")
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    if path.stat().st_size != record["size"] or digest.hexdigest() != expected:
        raise ValueError(f"firmware archive verification failed: {relative}")
    return path


def plan_archive(source):
    manifest_path = source / "manifest.json"
    manifest_bytes = manifest_path.read_bytes()
    manifest = json.loads(manifest_bytes)
    version = manifest.get("version", "")
    if not isinstance(version, str) or not re.fullmatch(r"[0-9]+(?:\.[0-9]+){2}", version):
        raise ValueError("manifest has an invalid full driver version")
    if manifest.get("schema") != 1 or manifest.get("status") != "ready":
        raise ValueError(f"{version}: archive is not a ready firmware release")
    records = manifest.get("files", [])
    if not isinstance(records, list):
        raise ValueError(f"{version}: invalid firmware inventory")
    images, licenses, seen, license_sources = [], [], set(), set()
    for record in records:
        relative = PurePosixPath(record["path"])
        if not relative.parts:
            raise ValueError("empty archive path")
        if relative.as_posix() in seen:
            raise ValueError(f"duplicate archive record: {relative}")
        seen.add(relative.as_posix())
        if record.get("type") == "standalone" and relative.name in GSP_IMAGES:
            if relative.parts[0] != "files":
                raise ValueError(f"invalid standalone firmware path: {relative}")
            images.append((verified_file(source, record),
                           Path("usr/lib/firmware/nvdriver") / version / relative.name,
                           record["size"], record["sha256"]))
        elif record.get("type") == "license":
            if relative.parts[0] != "licenses" or len(relative.parts) < 2:
                raise ValueError(f"invalid license path: {relative}")
            license_sources.add(record.get("source_path"))
            licenses.append((verified_file(source, record),
                             Path("usr/share/licenses/nvdriver-firmware") / version /
                             Path(*relative.parts[1:]), record["size"], record["sha256"]))
    if not images:
        raise ValueError(f"{version}: no GSP images in archive")
    notices = manifest.get("redistribution_notices")
    if (not licenses or not isinstance(notices, list) or not notices or
            any(not isinstance(notice, str) or notice not in license_sources for notice in notices)):
        raise ValueError(f"{version}: archive has no redistribution notices")
    return version, images + licenses + [
        (manifest_path, Path("usr/share/nvdriver/firmware") / version / "manifest.json",
         len(manifest_bytes), hashlib.sha256(manifest_bytes).hexdigest()),
    ]


def install_archives(sources, destdir):
    plans, versions, destinations = [], [], set()
    for source in sources:
        version, files = plan_archive(Path(source))
        if version in versions:
            raise ValueError(f"duplicate firmware release: {version}")
        versions.append(version)
        for source_file, relative, size, digest in files:
            if relative in destinations:
                raise ValueError(f"duplicate install path: {relative}")
            destinations.add(relative)
            plans.append((source_file, Path(destdir) / relative, size, digest))

    # Stage and verify every archive before replacing any installed file.
    staged_files = []
    try:
        for source_file, destination, expected_size, expected_digest in plans:
            destination.parent.mkdir(parents=True, exist_ok=True)
            with tempfile.NamedTemporaryFile(dir=destination.parent, delete=False) as staged:
                temporary = Path(staged.name)
                staged_files.append((temporary, destination))
                size, digest = 0, hashlib.sha256()
                with source_file.open("rb") as stream:
                    for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                        staged.write(chunk)
                        size += len(chunk)
                        digest.update(chunk)
                if size != expected_size or digest.hexdigest() != expected_digest:
                    raise ValueError(f"firmware archive verification failed: {source_file}")
                staged.flush()
                os.fchmod(staged.fileno(), 0o644)
        for temporary, destination in staged_files:
            os.replace(temporary, destination)
    finally:
        for temporary, _ in staged_files:
            temporary.unlink(missing_ok=True)
    return versions


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archives", type=Path, nargs="+", help="extracted release directories")
    parser.add_argument("--destdir", type=Path, required=True,
                        help="package root; use / explicitly to install on the host")
    args = parser.parse_args()
    try:
        versions = install_archives(args.archives, args.destdir)
    except (OSError, ValueError, KeyError, TypeError) as error:
        parser.error(str(error))
    print("Installed GSP firmware: " + ", ".join(versions))


if __name__ == "__main__":
    main()
