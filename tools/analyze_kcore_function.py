#!/usr/bin/env python3
"""Analyse an original-driver function recovered from the recorded kcore.

The repository keeps a captured kcore from the original 580.178.04 driver
(`reports/original-live-init-pt-3/runtime-code/kcore`) together with the
matching kallsyms and module list.  Those recorded artifacts are the available
authority for the original driver's machine code on hosts where the closed
binary itself is unavailable.

This tool only reads recorded files.  It never opens /proc/kcore, never
traces, never loads a module and never touches hardware.
"""
from __future__ import annotations

import argparse
import bisect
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
            endian + "QQQQQ", data, 8 + base
        )
        out.append((p_type, p_offset, p_vaddr, p_paddr, p_filesz, p_memsz))
    return out


def read_at(path: Path, address: int, size: int) -> bytes | None:
    for p_type, p_offset, p_vaddr, _pa, p_filesz, _pm in program_headers(path):
        if p_type != PT_LOAD:
            continue
        if p_vaddr <= address and address + size <= p_vaddr + p_filesz:
            with path.open("rb") as handle:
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


def module_ranges(modules: Path) -> dict[str, tuple[int, int]]:
    ranges = {}
    for line in modules.read_text().splitlines():
        parts = line.split()
        if len(parts) < 4:
            continue
        name, size = parts[0], int(parts[1])
        match = re.search(r"(Live|POE)\s+(0x[0-9a-f]+)", line)
        if not match:
            continue
        base = int(match.group(2), 16)
        ranges[name] = (base, base + size)
    return ranges


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--runtime-code", type=Path, default=Path("reports/original-live-init-pt-3/runtime-code"))
    parser.add_argument("--symbol", required=True)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()

    kcore = args.runtime_code / "kcore"
    kallsyms_path = args.runtime_code / "kallsyms"
    modules_path = args.runtime_code / "modules"

    symbols = load_symbols(kallsyms_path)
    keys = [s[0] for s in symbols]
    ranges = module_ranges(modules_path)

    def name_at(address: int) -> str:
        index = bisect.bisect_right(keys, address) - 1
        if index < 0:
            return "<unknown>"
        base, name = symbols[index]
        if address == base:
            return name
        return f"{name}+0x{address - base:x}"

    def owner(address: int) -> str:
        for name, (lo, hi) in ranges.items():
            if lo <= address < hi:
                return name
        return "kernel"

    matches = [(addr, name) for addr, name in symbols if name == args.symbol]
    if not matches:
        print(json.dumps({"error": f"symbol {args.symbol} not found"}))
        return 1
    start = matches[0][0]
    index = bisect.bisect_right(keys, start)
    end = keys[index] if index < len(keys) else start + 0x1000
    if end - start > 0x8000:
        end = start + 0x8000

    blob = read_at(kcore, start, end - start)
    if blob is None:
        print(json.dumps({"error": "function not mapped"}))
        return 1

    calls = []
    index = 0
    while index < len(blob) - 4:
        if blob[index] == 0xE8:
            rel = struct.unpack_from("<i", blob, index + 1)[0]
            target = start + index + 5 + rel
            calls.append(
                {
                    "site": hex(start + index),
                    "offset": hex(index),
                    "target": hex(target),
                    "module": owner(target),
                    "symbol": name_at(target) if owner(target) != "kernel" else "kernel",
                }
            )
            index += 5
            continue
        index += 1

    report = {
        "symbol": args.symbol,
        "start": hex(start),
        "end": hex(end),
        "size": end - start,
        "module": owner(start),
        "calls": calls,
    }
    if args.output:
        args.output.write_text(json.dumps(report, indent=2) + "\n")

    print(f"{args.symbol} @ {hex(start)} size {end-start} ({owner(start)})")
    for call in calls:
        tag = "mod" if call["module"] != "kernel" else "KRN"
        print(f"  +{call['offset']:<8} {call['target']:<18} {tag} {call['symbol']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
