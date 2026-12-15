#!/usr/bin/env python3
"""Resolve call targets in an extracted original-module function against kallsyms.

Reads only recorded artifacts (the captured kcore and its matching kallsyms).
Never opens /proc/kcore, never traces, never loads a module.
"""
from __future__ import annotations

import argparse
import json
import re
import struct
import subprocess
import sys
from pathlib import Path

PT_LOAD = 1


def program_headers(path: Path) -> list[tuple[int, int, int, int, int, int]]:
    with path.open("rb") as handle:
        data = handle.read(4096)
    endian = "<" if data[5] == 1 else ">"
    phoff = struct.unpack_from(endian + "Q", data, 32)[0]
    phentsize = struct.unpack_from(endian + "H", data, 54)[0]
    phnum = struct.unpack_from(endian + "H", data, 56)[0]
    out = []
    for index in range(phnum):
        base = phoff + index * phentsize
        p_type = struct.unpack_from(endian + "I", data, base)[0]
        p_offset, p_vaddr, p_paddr, p_filesz, p_memsz = struct.unpack_from(
            endian + "QQQQQ", data, base + 8
        )
        out.append((p_type, p_offset, p_vaddr, p_paddr, p_filesz, p_memsz))
    return out


def read_at(path: Path, address: int, size: int) -> bytes | None:
    with path.open("rb") as handle:
        for p_type, p_offset, p_vaddr, _pa, p_filesz, _pm in program_headers(path):
            if p_type != PT_LOAD:
                continue
            if p_vaddr <= address and address + size <= p_vaddr + p_filesz:
                handle.seek(p_offset + address - p_vaddr)
                return handle.read(size)
    return None


def load_symbols(kallsyms: Path) -> list[tuple[int, str]]:
    symbols = []
    pattern = re.compile(r"^([0-9a-f]{16})\s+\S+\s+(\S+)\s")
    for line in kallsyms.read_text(errors="ignore").splitlines():
        match = pattern.match(line)
        if match:
            symbols.append((int(match.group(1), 16), match.group(2)))
    symbols.sort()
    return symbols


def resolve(symbols: list[tuple[int, str]], address: int) -> str:
    import bisect

    keys = [s[0] for s in symbols]
    index = bisect.bisect_right(keys, address) - 1
    if index < 0:
        return "<unknown>"
    base, name = symbols[index]
    return f"{name}+0x{address - base:x}" if address != base else name


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--kcore", type=Path, required=True)
    parser.add_argument("--kallsyms", type=Path, required=True)
    parser.add_argument("--address", required=True)
    parser.add_argument("--size", type=int, default=3072)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()

    base = int(args.address, 0)
    blob = read_at(args.kcore, base, args.size)
    if blob is None:
        print(json.dumps({"error": "address not mapped"}))
        return 1
    symbols = load_symbols(args.kallsyms)

    calls = []
    index = 0
    while index < len(blob) - 4:
        if blob[index] == 0xE8:
            rel = struct.unpack_from("<i", blob, index + 1)[0]
            target = base + index + 5 + rel
            calls.append(
                {
                    "site": hex(base + index),
                    "target": hex(target),
                    "symbol": resolve(symbols, target),
                }
            )
            index += 5
            continue
        index += 1

    report = {
        "function": hex(base),
        "symbol": resolve(symbols, base),
        "size": len(blob),
        "calls": calls,
    }
    if args.output:
        args.output.write_text(json.dumps(report, indent=2) + "\n")
    for call in calls:
        print(f"{call['site']} -> {call['target']} {call['symbol']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
