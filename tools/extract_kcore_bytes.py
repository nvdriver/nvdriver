#!/usr/bin/env python3
"""Read bytes for a runtime virtual address out of a recorded /proc/kcore ELF.

The repository keeps a captured kcore from the original 580.178.04 driver
(`reports/original-live-init-pt-3/runtime-code/kcore`).  It is a read-only
record of the original driver's runtime text, so it is the available authority
for the original driver's machine code when the closed binary itself is not on
this host.

This tool only reads an existing file.  It never opens /proc/kcore, never
traces, never loads a module and never touches hardware.
"""
from __future__ import annotations

import argparse
import json
import struct
import sys
from pathlib import Path

PT_LOAD = 1


def program_headers(path: Path) -> list[tuple[int, int, int, int, int, int]]:
    """(p_type, p_offset, p_vaddr, p_paddr, p_filesz, p_memsz) for each header."""
    with path.open("rb") as handle:
        data = handle.read(4096)
    if data[:4] != b"\x7fELF":
        raise ValueError("not an ELF file")
    if data[4] != 2:
        raise ValueError("only 64-bit ELF is supported")
    little = data[5] == 1
    endian = "<" if little else ">"
    phoff = struct.unpack_from(endian + "Q", data, 32)[0]
    phentsize = struct.unpack_from(endian + "H", data, 54)[0]
    phnum = struct.unpack_from(endian + "H", data, 56)[0]
    headers = []
    for index in range(phnum):
        base = phoff + index * phentsize
        p_type, p_flags = struct.unpack_from(endian + "II", data, base)
        p_offset, p_vaddr, p_paddr, p_filesz, p_memsz = struct.unpack_from(
            endian + "QQQQQ", data, base + 8
        )
        headers.append((p_type, p_offset, p_vaddr, p_paddr, p_filesz, p_memsz))
    return headers


def read_at(path: Path, address: int, size: int) -> bytes | None:
    """Bytes at a runtime virtual address, or None when it is not mapped."""
    headers = program_headers(path)
    with path.open("rb") as handle:
        for p_type, p_offset, p_vaddr, _p_paddr, p_filesz, _p_memsz in headers:
            if p_type != PT_LOAD:
                continue
            if not (p_vaddr <= address and address + size <= p_vaddr + p_filesz):
                continue
            handle.seek(p_offset + address - p_vaddr)
            return handle.read(size)
    return None


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--kcore", type=Path, required=True)
    parser.add_argument("--address", required=True, help="runtime virtual address")
    parser.add_argument("--size", type=int, default=256)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()

    address = int(args.address, 0)
    blob = read_at(args.kcore, address, args.size)
    if blob is None:
        print(json.dumps({"address": hex(address), "mapped": False}))
        return 1
    if args.output:
        args.output.write_bytes(blob)
    print(
        json.dumps(
            {
                "address": hex(address),
                "mapped": True,
                "size": len(blob),
                "hex": blob.hex(),
                "output": str(args.output) if args.output else None,
            }
        )
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
