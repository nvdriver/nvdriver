#!/usr/bin/env python3
"""Read-only capture of the stock PMU super-surface (BAR2 + 0x8000).

The stock driver writes the board-object groups into BAR2 at the super-surface
base. This tool mmaps the PCI resource read-only and copies the region; it
never writes the device and does not touch the driver.

Usage:
    sudo python3 tools/super_surface_capture.py --bdf 0000:02:00.0 \
        --out /tmp/super.bin

The default window is the 0x207a00-byte super-surface. The output hash is
printed so two captures (idle, loaded, or after a module reload) can be
compared without keeping the binary in the repository.
"""

import argparse
import hashlib
import mmap
import os
import sys


def capture(bdf: str, out: str, offset: int, length: int) -> str:
    path = f"/sys/bus/pci/devices/{bdf}/resource3"
    fd = os.open(path, os.O_RDONLY | os.O_SYNC)
    try:
        window = mmap.mmap(fd, length, prot=mmap.PROT_READ, offset=offset)
        try:
            data = window[:]
        finally:
            window.close()
    finally:
        os.close(fd)
    with open(out, "wb") as handle:
        handle.write(data)
    return hashlib.sha256(data).hexdigest()


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bdf", required=True, help="PCI BDF, e.g. 0000:02:00.0")
    parser.add_argument("--out", required=True, help="output file")
    parser.add_argument("--offset", type=lambda v: int(v, 0), default=0x8000)
    parser.add_argument("--length", type=lambda v: int(v, 0), default=0x207A00)
    args = parser.parse_args(argv)
    try:
        digest = capture(args.bdf, args.out, args.offset, args.length)
    except (OSError, ValueError, mmap.error) as exc:
        print(f"capture failed: {exc}", file=sys.stderr)
        return 1
    print(f"{args.bdf} offset={args.offset:#x} length={args.length:#x} sha256={digest}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
