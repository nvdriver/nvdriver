#!/usr/bin/env python3
"""Check the REA-derived control batches for duplicate command IDs.

Each `ctrl_ext*.rs` batch declares `CMD_*` constants and dispatches them in a
single match. The batches run in a fixed `.or_else()` order, so a duplicated
value silently makes the later handler dead code. This gate makes the
uniqueness invariant explicit; it is cheap enough to run with the other
`tools/check_*` gates.
"""

from __future__ import annotations

import re
import sys
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
RMAPI = ROOT / "src/nvidia/src/rmapi"
CONST = re.compile(r"pub const (CMD_[A-Z0-9_]+): u32 = (0x[0-9a-fA-F_]+);")


def main() -> int:
    files = sorted(RMAPI.glob("ctrl_ext*.rs"))
    if not files:
        print(f"no ctrl_ext*.rs under {RMAPI}", file=sys.stderr)
        return 1

    by_value: dict[int, list[tuple[str, str]]] = defaultdict(list)
    by_name: dict[str, list[tuple[str, int]]] = defaultdict(list)
    total = 0
    for path in files:
        text = path.read_text(encoding="utf-8")
        found = 0
        for name, raw in CONST.findall(text):
            value = int(raw.replace("_", ""), 16)
            if value > 0xFFFF_FFFF:
                print(f"{path.name}: {name} does not fit u32: {raw}", file=sys.stderr)
                return 1
            by_value[value].append((path.name, name))
            by_name[name].append((path.name, value))
            found += 1
        if found == 0:
            print(f"{path.name}: no CMD_* constants found", file=sys.stderr)
            return 1
        total += found

    failed = False
    for value, owners in sorted(by_value.items()):
        if len(owners) > 1:
            print(f"duplicate command value 0x{value:08x}:", file=sys.stderr)
            for file, name in owners:
                print(f"  {file}: {name}", file=sys.stderr)
            failed = True
    for name, owners in sorted(by_name.items()):
        if len(owners) > 1:
            print(f"duplicate command name {name}:", file=sys.stderr)
            for file, value in owners:
                print(f"  {file}: 0x{value:08x}", file=sys.stderr)
            failed = True

    if failed:
        return 1
    print(f"{total} command IDs across {len(files)} batches, all unique")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
