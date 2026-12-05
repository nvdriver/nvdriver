#!/usr/bin/env python3
"""Fail-closed GP100 cold-state inspect inside the staged VFIO guest.

No PCI bind, reset, ROM enable, driver load or MMIO write is performed.  A
single read-only BAR0 mapping supplies both register snapshots and both live
PROM reads.  A synthetic sysroot is accepted only with --test-fixture and can
never produce live evidence.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import mmap
import os
from pathlib import Path
import re
import struct
import sys

from gp100_vbios_devinit import (
    AUTHENTICATED_BYTES,
    PCIR_CHAIN_BYTES,
    ParseError,
    parse_authenticated as parse_prom,
)

GUEST_BDF = "0000:01:00.0"
IDENTITY = {
    "vendor": 0x10DE,
    "device": 0x15F8,
    "subsystem_vendor": 0x10DE,
    "subsystem_device": 0x118F,
    "class": 0x030200,
}
BOOT0 = 0x130000A1
PROM_OFFSET = 0x300000
PROM_SIZE = 0x40000
PCIR_CHAIN_SHA256 = "6dd2b4b15e0c4cd962a23ec3edb8d8bc563c839e579c35bf00074757836d690d"
AUTHENTICATED_SHA256 = "48023752e1c962f9c237598e80e8892aa41f8a1cfed4cef3912203e732f88fc6"
PROVENANCE_TOKEN = "gp100-vfio-devinit-once-auth48023752"
MAP_SIZE = PROM_OFFSET + PROM_SIZE
REGISTERS = {
    "boot0": 0x000000,
    "pmc_enable": 0x000200,
    "post_status": 0x02240C,
    "cstatus": 0x100CE0,
}


class InspectError(RuntimeError):
    pass


def number(path: Path) -> int:
    try:
        return int(path.read_text(encoding="ascii").strip(), 0)
    except (OSError, ValueError) as error:
        raise InspectError(f"cannot read integer {path}: {error}") from error


def bound_driver(device: Path) -> str | None:
    link = device / "driver"
    try:
        return link.resolve(strict=True).name
    except FileNotFoundError:
        return None
    except OSError as error:
        raise InspectError(f"cannot resolve guest driver owner: {error}") from error


def read_identity(device: Path) -> dict[str, int]:
    return {name: number(device / name) for name in IDENTITY}


def candidate_display_functions(sys_root: Path) -> list[str]:
    root = sys_root / "bus/pci/devices"
    try:
        entries = list(root.iterdir())
    except OSError as error:
        raise InspectError(f"cannot enumerate guest PCI devices: {error}") from error
    result = []
    for entry in entries:
        try:
            if number(entry / "vendor") == 0x10DE and number(entry / "class") >> 16 == 0x03:
                result.append(entry.name)
        except InspectError:
            continue
    return sorted(result)


def words(bar: mmap.mmap) -> dict[str, int]:
    return {name: struct.unpack_from("<I", bar, offset)[0] for name, offset in REGISTERS.items()}


def reject_sentinels(values: dict[str, int]) -> None:
    for name, value in values.items():
        if value == 0xFFFFFFFF or value >> 16 == 0xBADF:
            raise InspectError(f"{name} returned unavailable sentinel {value:#010x}")


def inspect(*, sys_root: Path, test_fixture: bool) -> dict:
    real_sys = sys_root == Path("/sys")
    if not real_sys and not test_fixture:
        raise InspectError("non-/sys root requires --test-fixture")
    if real_sys and test_fixture:
        raise InspectError("--test-fixture cannot be used with live /sys")

    device = sys_root / "bus/pci/devices" / GUEST_BDF
    if not device.is_dir():
        raise InspectError(f"required guest PCI function {GUEST_BDF} is absent")
    found = read_identity(device)
    if found != IDENTITY:
        raise InspectError(f"guest PCI identity {found}, expected {IDENTITY}")
    candidates = candidate_display_functions(sys_root)
    if candidates != [GUEST_BDF]:
        raise InspectError(f"expected sole NVIDIA display function {GUEST_BDF}, found {candidates}")
    if bound_driver(device) is not None:
        raise InspectError(f"{GUEST_BDF} already has a guest driver; inspect must run before driver load")
    try:
        power_state = (device / "power_state").read_text(encoding="ascii").strip()
    except OSError as error:
        raise InspectError(f"cannot read guest PCI power state: {error}") from error
    if power_state != "D0":
        raise InspectError(f"guest PCI power state is {power_state!r}, expected 'D0'")

    resource = device / "resource0"
    try:
        descriptor = os.open(resource, os.O_RDONLY | os.O_SYNC | os.O_CLOEXEC)
    except OSError as error:
        raise InspectError(f"cannot open guest BAR0 read-only: {error}") from error
    try:
        size = os.fstat(descriptor).st_size
        if size < MAP_SIZE:
            raise InspectError(f"guest BAR0 size {size:#x}, need at least {MAP_SIZE:#x}")
        try:
            bar = mmap.mmap(descriptor, MAP_SIZE, mmap.MAP_SHARED, mmap.PROT_READ)
        except (OSError, ValueError) as error:
            raise InspectError(f"cannot map guest BAR0 read-only: {error}") from error
        try:
            first_state = words(bar)
            first_prom = bytes(bar[PROM_OFFSET:PROM_OFFSET + PROM_SIZE])
            second_state = words(bar)
            second_prom = bytes(bar[PROM_OFFSET:PROM_OFFSET + PROM_SIZE])
        finally:
            bar.close()
    finally:
        os.close(descriptor)

    reject_sentinels(first_state)
    reject_sentinels(second_state)
    if first_state != second_state:
        changed = sorted(name for name in first_state if first_state[name] != second_state[name])
        raise InspectError(f"guest BAR0 status snapshots differ: {', '.join(changed)}")
    if first_prom != second_prom:
        raise InspectError("guest BAR0 PROM snapshots differ")
    raw_digest = hashlib.sha256(first_prom).hexdigest()
    chain_digest = hashlib.sha256(first_prom[:PCIR_CHAIN_BYTES]).hexdigest()
    authenticated_digest = hashlib.sha256(first_prom[:AUTHENTICATED_BYTES]).hexdigest()
    if chain_digest != PCIR_CHAIN_SHA256 or authenticated_digest != AUTHENTICATED_SHA256:
        raise InspectError(
            "guest BAR0 authenticated PROM mismatch: "
            f"chain={chain_digest} source={authenticated_digest}"
        )
    try:
        parsed = parse_prom(first_prom[:AUTHENTICATED_BYTES])
    except ParseError as error:
        raise InspectError(f"guest BAR0 PROM parser rejection: {error}") from error
    if (parsed.get("blob_size") != AUTHENTICATED_BYTES
            or parsed.get("blob_sha256") != authenticated_digest
            or parsed.get("declared_pcir_end") != PCIR_CHAIN_BYTES
            or parsed.get("authenticated_source_end") > AUTHENTICATED_BYTES):
        raise InspectError("guest BAR0 PROM parser/report mismatch")
    if first_state["boot0"] != BOOT0:
        raise InspectError(f"BOOT0 {first_state['boot0']:#010x}, expected {BOOT0:#010x}")
    post = bool(first_state["post_status"] & 0x2)
    if post or first_state["cstatus"] != 0:
        raise InspectError(
            f"not cold after VFIO reset: POST={int(post)} CSTATUS={first_state['cstatus']:#010x}"
        )
    if bound_driver(device) is not None or read_identity(device) != found:
        raise InspectError("guest owner or PCI identity changed during inspection")

    live = real_sys and not test_fixture
    return {
        "status": "verified_live_guest_inspect" if live else "verified_fixture_only",
        "evidence": "live_bar0" if live else "fixture_only",
        "live_prom_proven": live,
        "pci": GUEST_BDF,
        "guest_driver": None,
        "identity": {name: f"0x{value:06x}" if name == "class" else f"0x{value:04x}" for name, value in found.items()},
        "power_state": power_state,
        "bar0": {"path": str(resource), "open_mode": "O_RDONLY|O_SYNC", "single_descriptor": True},
        "prom": {
            "bar0_offset": f"0x{PROM_OFFSET:x}", "size": PROM_SIZE,
            "raw_sha256_observed": raw_digest,
            "snapshots": 2, "identical": True, "parser_status": parsed["status"],
            "provenance_token": PROVENANCE_TOKEN,
            "pcir_chain_bytes": PCIR_CHAIN_BYTES,
            "pcir_chain_sha256": chain_digest,
            "authenticated_bytes": AUTHENTICATED_BYTES,
            "authenticated_sha256": authenticated_digest,
            "parser_source_end": parsed["authenticated_source_end"],
        },
        "cold_state": {
            "post": 0, "cstatus": "0x00000000",
            "registers": {name: f"0x{value:08x}" for name, value in first_state.items()},
        },
        "launch_ready": False,
        "reason": "read-only guest inspect has no reset, driver-load, DEVINIT or MMIO-write capability",
    }


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--confirm-bdf", required=True, help=f"must be exactly {GUEST_BDF}")
    parser.add_argument("--out", type=Path)
    parser.add_argument("--sys-root", type=Path, default=Path("/sys"), help=argparse.SUPPRESS)
    parser.add_argument("--test-fixture", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args(argv)
    if args.confirm_bdf != GUEST_BDF:
        parser.error(f"--confirm-bdf must be exactly {GUEST_BDF}")
    try:
        report = inspect(sys_root=args.sys_root, test_fixture=args.test_fixture)
        code = 0
    except InspectError as error:
        report = {"status": "refused", "error": str(error), "live_prom_proven": False, "launch_ready": False}
        code = 2
    text = json.dumps(report, indent=2, sort_keys=True) + "\n"
    if args.out:
        args.out.write_text(text, encoding="utf-8")
    sys.stdout.write(text)
    return code


if __name__ == "__main__":
    raise SystemExit(main())
