#!/usr/bin/env python3
"""Decode the PMU/host status words used by the V100 first-open logs.

Two status spaces are involved and must not be mixed:

  nv    the 32-bit host status (`nvstatuscodes.h`, `NV_ERR_*`).  The
        `0x8000_0000` bit is *our* driver's failure marker (`Err(status)
        => 0x8000_0000 | status`), so strip it before decoding.
  flcn  the u8 `flcn_status` byte in an RPC reply header
        (`flcnretval.h`, `FLCN_ERR_*`).  That header is not shipped in
        the open kernel modules; pass `--flcn-table` with a name=value
        file if one is available.

The trace values `0x56` and `0x40` are NV_ERR, not FLCN:
  NV_ERR_NOT_SUPPORTED   = 0x56
  NV_ERR_INVALID_STATE   = 0x40
  NV_ERR_INVALID_FUNCTION= 0x2A

`0x1d` in `535600e5 0000021d` is not a status: it is `0x200 + 29`, the
START step index of PERF 2 (the code notes `0x200 + index` in that
branch).  The 4E44 notes carrying `0x2a` are memory descriptors, not PMU
statuses.

Usage:
  pmu-status-decode.py 80000056 80000040 0x2a
  pmu-status-decode.py --space nv --header /path/nvstatuscodes.h 0x56
  pmu-status-decode.py --e32 01ff1200010000000100000000000000
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

FAIL_MARKER = 0x8000_0000

DEFAULT_HEADER = Path(
    "/home/master/.cache/nvidia-580.178.04/extracted/kernel/common/inc/nvstatuscodes.h"
)

# Values that matter to the V/F path.  The full table is parsed from the
# header when available; this fallback keeps the tool usable without it.
NV_FALLBACK = {
    0x00: "NV_OK",
    0x1D: "NV_ERR_INVALID_ACCESS_TYPE",
    0x1F: "NV_ERR_INVALID_ARGUMENT",
    0x2A: "NV_ERR_INVALID_FUNCTION",
    0x31: "NV_ERR_INVALID_OBJECT",
    0x40: "NV_ERR_INVALID_STATE",
    0x56: "NV_ERR_NOT_SUPPORTED",
    0xFFFF: "NV_ERR_GENERIC",
}

UNITS = {
    0x06: "PMU/ACR client (unit 0x06)",
    0x0A: "ACR",
    0x0C: "VFE/InfoROM client (unit 0x0c, _nv059935rm)",
    0x0D: "CLK",
    0x0E: "VOLT",
    0x11: "runtime client (unit 0x11 fn 2)",
    0x13: "PERF",
    0x14: "THERM",
    0x18: "PMGR",
}

CLASSES = {
    ("PERF", 0x19): "Perf load / VFE class 0x19",
    ("PERF", 0x1A): "Perf VFE class 0x1a",
    ("PERF", 0x1B): "Perf VFE class 0x1b",
    ("PERF", 0x1C): "Perf VFE class 0x1c (START[0], surface 0x1d1130)",
    ("VOLT", 0x12): "VOLT class 0x12 (surface 0x1e5770)",
    ("VOLT", 0x13): "VOLT class 0x13 (surface 0x1e4b50)",
    ("VOLT", 0x14): "VOLT class 0x14 (surface 0x1e5360)",
    ("PMGR", 0x26): "PMGR class 0x26",
    ("PMGR", 0x27): "PMGR class 0x27",
    ("PMGR", 0x28): "PMGR class 0x28",
    ("PMGR", 0x29): "PMGR class 0x29",
    ("PMGR", 0x2A): "PMGR class 0x2a (_nv060134rm, surface 0x1b6e0)",
    ("THERM", 0x23): "THERM class 0x23",
    ("CLK", 0x05): "CLK class 5 status (V/F curve)",
}


def parse_nv_table(path: Path) -> dict[int, str]:
    table: dict[int, str] = {}
    if not path.is_file():
        return table
    text = path.read_text(errors="replace")
    for name, value, desc in re.findall(
        r'NV_STATUS_CODE\(\s*(\w+)\s*,\s*(0x[0-9A-Fa-f]+)\s*,\s*"([^"]*)"', text
    ):
        table[int(value, 16)] = f"{name} ({desc})"
    return table


def decode_nv(value: int, table: dict[int, str]) -> str:
    marker = ""
    if value & FAIL_MARKER:
        marker = "driver-fail|"
        value &= ~FAIL_MARKER
    name = table.get(value) or NV_FALLBACK.get(value) or "unknown"
    return f"{marker}0x{value:08x} {name}"


def decode_e32(blob: bytes) -> str:
    if len(blob) < 0x10:
        return "E32: short"
    # W8 capture: cmd, pad, class, pad, count(u16), pad(2), mask(u32), pad(4).
    cmd = blob[0]
    class_id = blob[2]
    count = int.from_bytes(blob[4:6], "little")
    mask = int.from_bytes(blob[8:12], "little")
    return (
        f"E32: cmd=0x{cmd:02x} class=0x{class_id:02x} "
        f"count={count} mask=0x{mask:08x}"
    )


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("values", nargs="*", help="32-bit status words (hex or decimal)")
    ap.add_argument("--space", choices=("nv", "flcn"), default="nv")
    ap.add_argument("--header", type=Path, default=DEFAULT_HEADER)
    ap.add_argument("--flcn-table", type=Path, help="name=value lines, optional")
    ap.add_argument(
        "--base",
        choices=("hex", "dec"),
        default="hex",
        help="base for bare values (the logs write hex without 0x); default hex",
    )
    ap.add_argument("--e32", help="16 E32 header bytes as hex")
    ap.add_argument("--units", action="store_true", help="print the unit map")
    args = ap.parse_args()

    if args.units:
        for unit, name in sorted(UNITS.items()):
            print(f"unit 0x{unit:02x}: {name}")
        return 0

    if args.e32:
        blob = bytes.fromhex(args.e32)
        print(decode_e32(blob))
        return 0

    if args.space == "nv":
        table = parse_nv_table(args.header)
    else:
        table = {}
        if args.flcn_table and args.flcn_table.is_file():
            for line in args.flcn_table.read_text().splitlines():
                line = line.strip()
                if not line or line.startswith("#"):
                    continue
                name, _, value = line.partition("=")
                try:
                    table[int(value, 0)] = name.strip()
                except ValueError:
                    continue

    if not args.values:
        ap.print_help()
        return 1
    for raw in args.values:
        token = raw.strip()
        if token.lower().startswith("0x"):
            value = int(token, 16)
        else:
            value = int(token, 16 if args.base == "hex" else 10)
        value &= 0xFFFF_FFFF
        if args.space == "nv":
            print(f"{raw}: {decode_nv(value, table)}")
        else:
            name = table.get(value, "unknown")
            print(f"{raw}: flcn 0x{value:02x} {name}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
