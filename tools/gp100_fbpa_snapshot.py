#!/usr/bin/env python3
"""Validate two offline GP100 FBPA-capacity snapshots.

This tool performs no MMIO and has no driver/runtime integration.  Its input
protocol is independently implemented from the register-read sequence used by
Linux v6.8 Nouveau:

  drivers/gpu/drm/nouveau/nvkm/subdev/fb/ramgf100.c:gf100_ram_ctor
  drivers/gpu/drm/nouveau/nvkm/subdev/fb/ramgm107.c:gm107_ram_probe_fbp
  drivers/gpu/drm/nouveau/nvkm/subdev/fb/ramgm200.c:gm200_ram_probe_fbp_amount
  drivers/gpu/drm/nouveau/nvkm/subdev/fb/ramgp100.c:gp100_ram_probe_fbpa

Each JSON input is an object with a ``registers`` object.  Register keys and
values may be JSON integers or integer strings (for example ``"0x022438"``).
The two normalized maps must match exactly before any capacity is reported.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
from pathlib import Path
from typing import Any


FBP_COUNT = 0x022438
FBPA_DISABLE_MASK = 0x021C14
LTC_COUNT = 0x022450
FBPA_PER_FBP = 0x022458
FBP_DISABLE_MASK = 0x021D38
LTC_DISABLE_BASE = 0x021D70
FBPA_AMOUNT_BASE = 0x90020C
FBPA_STRIDE = 0x4000
U32_MAX = 0xFFFF_FFFF
SERIAL_STATUS_FIRST = 0x4C47_0080
SERIAL_STATUS_SECOND = 0x4C47_0081
SERIAL_STATUS_MATCH = 0x4C47_0082
SERIAL_FIRST_PREFIX = 0x4D00_0000
SERIAL_SECOND_PREFIX = 0x4E00_0000
SERIAL_PREFIX_MASK = 0xFF00_0000
SERIAL_REGISTER_MASK = 0x00FF_FFFF
SERIAL_NOTE = re.compile(
    r"(?P<bdf>[0-9a-fA-F]{4}:[0-9a-fA-F]{2}:[0-9a-fA-F]{2}\.[0-7]):"
    r".*?bringup note\s+(?P<code>[0-9a-fA-F]{8})\s+(?P<value>[0-9a-fA-F]{8})(?:\s|$)"
)


class SnapshotError(ValueError):
    pass


def integer(value: Any, label: str) -> int:
    if isinstance(value, bool):
        raise SnapshotError(f"{label} must be an integer, not boolean")
    if not isinstance(value, (int, str)):
        raise SnapshotError(f"{label} is not an integer")
    try:
        parsed = int(value, 0) if isinstance(value, str) else int(value)
    except (TypeError, ValueError) as error:
        raise SnapshotError(f"{label} is not an integer") from error
    if not 0 <= parsed <= U32_MAX:
        raise SnapshotError(f"{label} is outside u32")
    return parsed


def unique_object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise SnapshotError(f"duplicate JSON key {key!r}")
        result[key] = value
    return result


def load_snapshot(path: Path) -> dict[int, int]:
    try:
        document = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique_object)
    except (OSError, UnicodeError, json.JSONDecodeError) as error:
        raise SnapshotError(f"cannot read {path}: {error}") from error
    if not isinstance(document, dict) or not isinstance(document.get("registers"), dict):
        raise SnapshotError(f"{path}: expected an object containing a registers object")
    result: dict[int, int] = {}
    for raw_register, raw_value in document["registers"].items():
        register = integer(raw_register, "register")
        if register & 3:
            raise SnapshotError(f"unaligned register {register:#x}")
        if register in result:
            raise SnapshotError(f"duplicate normalized register {register:#x}")
        result[register] = integer(raw_value, f"register {register:#x}")
    return result


def load_serial(path: Path) -> tuple[str, dict[int, int], dict[int, int]]:
    """Decode one complete exporter block, accepting only exact repeated copies."""
    try:
        lines = path.read_text(encoding="utf-8", errors="strict").splitlines()
    except (OSError, UnicodeError) as error:
        raise SnapshotError(f"cannot read {path}: {error}") from error

    notes: list[tuple[str, int, int]] = []
    for line in lines:
        match = SERIAL_NOTE.search(line)
        if match:
            notes.append(
                (
                    match.group("bdf").lower(),
                    int(match.group("code"), 16),
                    int(match.group("value"), 16),
                )
            )

    blocks: list[tuple[str, tuple[tuple[int, int], ...]]] = []
    index = 0
    while index < len(notes):
        bdf, code, _ = notes[index]
        if code != SERIAL_STATUS_FIRST:
            if code in (SERIAL_STATUS_SECOND, SERIAL_STATUS_MATCH):
                raise SnapshotError("orphaned serial snapshot status")
            if code & SERIAL_PREFIX_MASK in (SERIAL_FIRST_PREFIX, SERIAL_SECOND_PREFIX):
                raise SnapshotError("orphaned serial snapshot record")
            index += 1
            continue
        start = index
        if index + 2 >= len(notes):
            raise SnapshotError("truncated serial snapshot status")
        status_notes = notes[index : index + 3]
        if [item[1] for item in status_notes] != [
            SERIAL_STATUS_FIRST,
            SERIAL_STATUS_SECOND,
            SERIAL_STATUS_MATCH,
        ]:
            raise SnapshotError("incomplete or out-of-order serial snapshot status")
        if any(item[0] != bdf for item in status_notes):
            raise SnapshotError("serial snapshot spans multiple BDFs")
        first_status, second_status, matched = (item[2] for item in status_notes)
        first_count, second_count = first_status & 0xFFFF, second_status & 0xFFFF
        if first_status >> 16 or second_status >> 16:
            raise SnapshotError(
                f"exporter reported failure status {first_status:#010x}/{second_status:#010x}"
            )
        if matched != 1:
            raise SnapshotError(f"exporter reported snapshot mismatch {matched:#010x}")
        if first_count > 32 or second_count > 32:
            raise SnapshotError("serial snapshot count exceeds exporter limit")

        end = index + 3 + first_count + second_count
        if end > len(notes):
            raise SnapshotError("truncated serial snapshot records")
        records = notes[index + 3 : end]
        if any(item[0] != bdf for item in records):
            raise SnapshotError("serial snapshot records span multiple BDFs")
        first_records = records[:first_count]
        second_records = records[first_count:]
        if any(code & SERIAL_PREFIX_MASK != SERIAL_FIRST_PREFIX for _, code, _ in first_records):
            raise SnapshotError("first serial snapshot has wrong record tag or count")
        if any(code & SERIAL_PREFIX_MASK != SERIAL_SECOND_PREFIX for _, code, _ in second_records):
            raise SnapshotError("second serial snapshot has wrong record tag or count")
        event_copy = tuple((item[1], item[2]) for item in notes[start:end])
        blocks.append((bdf, event_copy))
        index = end

    if not blocks:
        raise SnapshotError("no complete GP100 FBPA serial snapshot found")
    bdf, reference = blocks[0]
    for duplicate_bdf, duplicate in blocks[1:]:
        if duplicate_bdf != bdf:
            raise SnapshotError("duplicate serial blocks use different BDFs")
        if duplicate != reference:
            raise SnapshotError("duplicate serial snapshot block differs")

    first_count = reference[0][1] & 0xFFFF
    second_count = reference[1][1] & 0xFFFF
    raw_records = reference[3:]
    first: dict[int, int] = {}
    second: dict[int, int] = {}
    for destination, entries in (
        (first, raw_records[:first_count]),
        (second, raw_records[first_count : first_count + second_count]),
    ):
        for code, value in entries:
            register = code & SERIAL_REGISTER_MASK
            if register in destination:
                raise SnapshotError(f"duplicate register {register:#010x} in serial snapshot")
            destination[register] = value
    return bdf, first, second


def required(registers: dict[int, int], register: int) -> int:
    try:
        value = registers[register]
    except KeyError as error:
        raise SnapshotError(f"missing register {register:#010x}") from error
    if value == U32_MAX or value >> 20 == 0xBAD:
        raise SnapshotError(f"invalid MMIO value {value:#010x} at {register:#010x}")
    return value


def validate(registers: dict[int, int]) -> dict[str, Any]:
    fbps = required(registers, FBP_COUNT)
    fbpas = required(registers, FBPA_PER_FBP)
    ltcs = required(registers, LTC_COUNT)
    fbp_disabled = required(registers, FBP_DISABLE_MASK)
    fbpa_disabled = required(registers, FBPA_DISABLE_MASK)

    # These are representation limits, not assumptions about a particular board:
    # Nouveau consumes both disable maps as 32-bit bitsets.
    if not 1 <= fbps <= 32:
        raise SnapshotError(f"FBP count {fbps} cannot be represented by its u32 disable map")
    if not 1 <= fbpas or fbps * fbpas > 32:
        raise SnapshotError(
            f"FBPA geometry {fbps}x{fbpas} cannot be represented by its u32 disable map"
        )
    if not 1 <= ltcs <= 32:
        raise SnapshotError(f"LTC count {ltcs} cannot be represented by its u32 mask")

    total_mib = 0
    active_fbps = 0
    active_fbpas = 0
    active_ltcs = 0
    amounts: list[dict[str, int]] = []
    ltc_mask = (1 << ltcs) - 1
    for fbp in range(fbps):
        if fbp_disabled & (1 << fbp):
            continue
        ltc_disabled = required(registers, LTC_DISABLE_BASE + fbp * 4)
        live_ltcs = (~ltc_disabled) & ltc_mask
        if live_ltcs == 0:
            raise SnapshotError(f"enabled FBP {fbp} has no enabled LTC")
        active_fbps += 1
        active_ltcs += live_ltcs.bit_count()
        for local_fbpa in range(fbpas):
            fbpa = fbp * fbpas + local_fbpa
            if fbpa_disabled & (1 << fbpa):
                continue
            register = FBPA_AMOUNT_BASE + fbpa * FBPA_STRIDE
            amount_mib = required(registers, register)
            if amount_mib == 0:
                raise SnapshotError(f"enabled FBPA {fbpa} reports zero MiB")
            total_mib += amount_mib
            if total_mib > U32_MAX:
                raise SnapshotError("summed FBPA capacity exceeds u32 MiB")
            active_fbpas += 1
            amounts.append({"fbp": fbp, "fbpa": fbpa, "mib": amount_mib})

    if active_fbps == 0 or active_fbpas == 0:
        raise SnapshotError("snapshot has no enabled framebuffer partitions")
    canonical = json.dumps(
        [[register, registers[register]] for register in sorted(registers)], separators=(",", ":")
    ).encode()
    return {
        "status": "verified_matching_snapshots",
        "snapshot_sha256": hashlib.sha256(canonical).hexdigest(),
        "total_mib": total_mib,
        "total_bytes": total_mib << 20,
        "active_fbps": active_fbps,
        "active_fbpas": active_fbpas,
        "active_ltcs": active_ltcs,
        "amounts": amounts,
    }


def compare_and_validate(first: dict[int, int], second: dict[int, int]) -> dict[str, Any]:
    if first != second:
        changed = sorted(set(first) | set(second))
        changed = [register for register in changed if first.get(register) != second.get(register)]
        preview = ", ".join(f"{register:#010x}" for register in changed[:8])
        suffix = "" if len(changed) <= 8 else f" (+{len(changed) - 8} more)"
        raise SnapshotError(f"snapshots differ at {preview}{suffix}")
    return validate(first)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("first", nargs="?", type=Path, help="first read-only register snapshot")
    parser.add_argument("second", nargs="?", type=Path, help="second read-only register snapshot")
    parser.add_argument("--serial", type=Path, help="guest serial log containing exporter notes")
    args = parser.parse_args()
    if args.serial is not None and (args.first is not None or args.second is not None):
        parser.error("--serial cannot be combined with JSON snapshot paths")
    if args.serial is None and (args.first is None or args.second is None):
        parser.error("provide two JSON snapshots or --serial LOG")
    try:
        if args.serial is not None:
            bdf, first, second = load_serial(args.serial)
            result = compare_and_validate(first, second)
            result["bdf"] = bdf
        else:
            result = compare_and_validate(load_snapshot(args.first), load_snapshot(args.second))
    except SnapshotError as error:
        print(json.dumps({"status": "invalid", "error": str(error)}))
        return 2
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
