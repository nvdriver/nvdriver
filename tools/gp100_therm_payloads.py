"""VBIOS-derived THERM (PMU unit 0x14) serializers for the GP100 P100 image.

The three SET records in the GP100 replay are stock 25/26/27: classes 0x22
(thermal devices), 0x23 (thermal channels) and 0x24 (thermal limits).  This
tool reconstructs the bytes of classes 0x22 and 0x23 from the card's own
BIT 'P' thermal tables, using the field semantics established by the GP107
serializer and the GP100 device/channel table comparison.

Only fields with VBIOS provenance are written.  Fields whose source is the
runtime Therm HAL or the firmware object ABI are left zero and listed as
unresolved in the manifest; such a group is NOT stock-equivalent and must not
be submitted to a real PMU.  Class 0x24 is refused: no VBIOS-derived limit
table or field mapping is established for GP100.  Only device-channel type 1
is serialized; type-2 channel field mapping is unresolved and refused.

No hardware, firmware, register or PMU access is performed.
"""
from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

from gp100_pmgr_payloads import (
    PayloadError, Vbios, open_vbios, preflight_output_paths,
    protect_output_paths, rd_u16, rd_u32, replace_output, sha256)

DEVICE_SLOT_STRIDE = 0x20
DEVICE_HEADER_BYTES = 0x10
DEVICE_SLOTS = 32
DEVICE_GROUP_BYTES = DEVICE_HEADER_BYTES + DEVICE_SLOTS * DEVICE_SLOT_STRIDE  # 0x410

CHANNEL_HEADER_BYTES = 0x30
CHANNEL_SLOT_STRIDE = 0x30
CHANNEL_SLOTS = 255
CHANNEL_GROUP_BYTES = CHANNEL_HEADER_BYTES + CHANNEL_SLOTS * CHANNEL_SLOT_STRIDE  # 0x3000

# BIT 'P' v2 slots used by the thermal device and channel tables.
DEVICE_TABLE_SLOT = 0x14
CHANNEL_TABLE_SLOT = 0x48

# GP100 replay group lengths (src/nvidia/src/gpu/gp100_replay.rs).
REPLAY_GROUP_LENGTHS = {0x22: 0x410, 0x23: 0x3000, 0x24: 0x1250}

VBIOS_DEVICE_BYTES = 3
VBIOS_CHANNEL_BYTES = 5


def _table(rom: bytes, vb: Vbios, slot: int, header: bytes) -> tuple[int, int]:
    at = vb.table(slot)
    if at is None:
        raise PayloadError(f"BIT 'P' slot {slot:#x} missing")
    if at < 0 or at + len(header) + 1 > len(rom):
        raise PayloadError(
            f"BIT 'P' slot {slot:#x} has a truncated thermal table header")
    head = rom[at:at + len(header)]
    if head != header:
        raise PayloadError(
            f"BIT 'P' slot {slot:#x} is not the thermal table "
            f"{header.hex()} (found {head.hex()})")
    count = rom[at + len(header)]
    return at, count


def read_devices(rom: bytes, vb: Vbios) -> list[bytes]:
    at, count = _table(rom, vb, DEVICE_TABLE_SLOT, bytes((0x10, 4, 3)))
    if not 1 <= count <= DEVICE_SLOTS:
        raise PayloadError(f"device count {count} outside 1..{DEVICE_SLOTS}")
    start = at + 4
    end = start + count * VBIOS_DEVICE_BYTES
    if end > len(rom):
        raise PayloadError("device table past end")
    return [bytes(rom[start + i * VBIOS_DEVICE_BYTES:start + (i + 1) * VBIOS_DEVICE_BYTES])
            for i in range(count)]


def read_channels(rom: bytes, vb: Vbios) -> list[bytes]:
    at, count = _table(rom, vb, CHANNEL_TABLE_SLOT, bytes((0x10, 9, 5)))
    if not 1 <= count <= CHANNEL_SLOTS:
        raise PayloadError(f"channel count {count} outside 1..{CHANNEL_SLOTS}")
    start = at + 9
    end = start + count * VBIOS_CHANNEL_BYTES
    if end > len(rom):
        raise PayloadError("channel table past end")
    return [bytes(rom[start + i * VBIOS_CHANNEL_BYTES:start + (i + 1) * VBIOS_CHANNEL_BYTES])
            for i in range(count)]


def _initialize(out: bytearray, kind: int, class_id: int, slots: int) -> None:
    out[0] = kind
    out[1] = 1
    out[2] = class_id
    out[4] = slots


def emit_devices(devices: list[bytes]) -> bytes:
    """Class 0x22: one GPU device row plus disabled rows.

    VBIOS-derived: device count header and the row type byte of each present
    device.  The extended row bytes are left zero: the stride-3 VBIOS entry
    has no values for them and the runtime Therm HAL owns them.
    """
    if not devices or devices[0][0] != 1:
        raise PayloadError("device 0 is not the BIOS GPU class 1")
    out = bytearray(DEVICE_GROUP_BYTES)
    _initialize(out, 1, 0x22, 1)
    out[8] = 1
    for index, row in enumerate(devices):
        if index and row[0]:
            raise PayloadError(f"device {index} has unexpected non-zero type {row[0]:#x}")
        out[DEVICE_HEADER_BYTES + index * DEVICE_SLOT_STRIDE] = row[0]
    return bytes(out)


def emit_channels(channels: list[bytes]) -> bytes:
    """Class 0x23: thermal channel rows.

    VBIOS-derived: slot count, presence mask, device-channel type, channel
    byte 1, provider and sensor index.  Scale, clamp, apply/range words are
    runtime Therm HAL values on GP100 and stay zero here.
    """
    present = [i for i, row in enumerate(channels) if row[0]]
    if not present:
        raise PayloadError("no enabled thermal channels")
    for index, row in enumerate(channels):
        if not row[0]:
            continue
        if row[0] != 1:
            raise PayloadError(
                f"channel {index} type {row[0]:#x}: GP100 type-2 channel field "
                "mapping is not established; refusing to serialize")
    slots = present[-1] + 1
    out = bytearray(CHANNEL_GROUP_BYTES)
    _initialize(out, 2, 0x23, slots)
    for index, row in enumerate(channels):
        if not row[0]:
            continue
        provider, sensor = row[2], row[3]
        if sensor > 0x0f:
            raise PayloadError(f"channel {index} sensor {sensor} outside 4 bits")
        out[8 + index // 8] |= 1 << (index % 8)
        start = CHANNEL_HEADER_BYTES + index * CHANNEL_SLOT_STRIDE
        out[start] = row[0]  # validated device-channel type 1
        out[start + 0x1c] = sensor
        out[start + 0x24] = row[1]
        out[start + 0x25] = provider
    return bytes(out)


def emit_limits() -> bytes:
    raise PayloadError(
        "class 0x24 thermal limits: no VBIOS-derived table or GP100 field mapping "
        "is established; refusing to serialize")


def build(vb: Vbios) -> dict[int, bytes]:
    devices = read_devices(vb.rom, vb)
    channels = read_channels(vb.rom, vb)
    return {0x22: emit_devices(devices), 0x23: emit_channels(channels)}


PROVENANCE = {
    0x22: [
        {"offset": "0x00..0x0c", "source": "firmware object header: type 1, slots 1, class 0x22"},
        {"offset": "0x04", "source": "slot count 1"},
        {"offset": "0x08", "source": "device presence mask: bit 0 set (the GPU row)"},
        {"offset": "0x10 + 0x20*i + 0", "source": "VBIOS P[0x14] device row byte 0 (BIOS class 1)"},
        {"offset": "0x10 + 0x20*i + 0x01..0x1f", "source": "unresolved: runtime Therm HAL object fields; not in the 3-byte VBIOS row"},
    ],
    0x23: [
        {"offset": "0x00..0x0c", "source": "firmware object header: type 2, class 0x23, slot count, presence mask"},
        {"offset": "0x30 + 0x30*i + 0x00", "source": "VBIOS P[0x48] channel row byte 0 (device-channel type 1; other types are refused because their mapping is unresolved)"},
        {"offset": "0x30 + 0x30*i + 0x1c", "source": "VBIOS P[0x48] channel row byte 3 (sensor index)"},
        {"offset": "0x30 + 0x30*i + 0x24", "source": "VBIOS P[0x48] channel row byte 1"},
        {"offset": "0x30 + 0x30*i + 0x25", "source": "VBIOS P[0x48] channel row byte 2 (provider)"},
        {"offset": "0x30 + 0x30*i + 0x04/0x06..0x18", "source": "unresolved: scale, clamp, apply and min/max ranges come from the runtime Therm HAL"},
    ],
}


def manifest(rom_path: Path, rom: bytes, vb: Vbios, blobs: dict[int, bytes]) -> dict:
    devices = read_devices(rom, vb)
    channels = read_channels(rom, vb)
    enabled = [{"index": i, "type": r[0], "byte1": r[1], "provider": r[2], "sensor": r[3], "flags": r[4]}
               for i, r in enumerate(channels) if r[0]]
    return {
        "tool": "gp100_therm_payloads",
        "rom": {"path": str(rom_path), "sha256": sha256(rom), "size": len(rom)},
        "vbios_layout": {
            "image_base": hex(vb.image_base),
            "bit": hex(vb.bit),
            "p": hex(vb.p),
            "device_table": hex(rd_u32(rom, vb.p + DEVICE_TABLE_SLOT)),
            "channel_table": hex(rd_u32(rom, vb.p + CHANNEL_TABLE_SLOT)),
        },
        "thermal_tables": {
            "devices": [r.hex() for r in devices],
            "enabled_channels": enabled,
        },
        "groups": [
            {
                "class": f"0x{cid:02x}",
                "unit": "0x14",
                "replay_length": hex(REPLAY_GROUP_LENGTHS[cid]),
                "length": len(blob),
                "sha256": sha256(blob),
                "provenance": PROVENANCE[cid],
                "stock_equivalent": False,
                "submission_ready": False,
                "unresolved": "runtime-field zero fill; compare only VBIOS-derived offsets",
            }
            for cid, blob in sorted(blobs.items())
        ],
        "refused": {
            "0x24": {
                "replay_length": hex(REPLAY_GROUP_LENGTHS[0x24]),
                "reason": "no VBIOS-derived limit table or GP100 field mapping established",
            }
        },
        "limits": [
            "Class 0x22/0x23 field positions follow the GP107 serializer and the GP100 device/channel table comparison; no captured GP100 group was compared.",
            "Runtime Therm HAL fields are zero-filled and the output is not stock-equivalent or safe to submit.",
            "Class 0x24, THERM function 3 arming and PMU/PMGR coupling remain unresolved.",
            "Only device-channel type 1 is serialized; type-2 channel field mapping is unresolved and refused.",
        ],
    }


def cmd_inspect(args) -> int:
    rom = Path(args.rom).read_bytes()
    vb = open_vbios(rom, args.image_base, args.legacy_size, args.extended_start)
    devices = read_devices(rom, vb)
    channels = read_channels(rom, vb)
    print(f"device table rows: {len(devices)}")
    for i, row in enumerate(devices):
        print(f"  {i}: {row.hex()}")
    print(f"channel table rows: {len(channels)}")
    for i, row in enumerate(channels):
        if row[0]:
            print(f"  {i}: {row.hex()} type={row[0]} provider={row[2]} sensor={row[3]}")
    return 0


def cmd_build(args) -> int:
    rom = Path(args.rom).read_bytes()
    vb = open_vbios(rom, args.image_base, args.legacy_size, args.extended_start)
    blobs = build(vb)
    out = Path(args.out)
    names = [f"therm-{cid:02x}.bin" for cid in sorted(blobs)] + ["manifest.json"]
    protect_output_paths(out, names, Path(args.rom))
    preflight_output_paths(out, names)
    out.mkdir(parents=True, exist_ok=True)
    for cid, blob in sorted(blobs.items()):
        replace_output(out / f"therm-{cid:02x}.bin", blob)
        print(f"class 0x{cid:02x}: {len(blob)} bytes sha256 {sha256(blob)}")
    data = manifest(Path(args.rom), rom, vb, blobs)
    replace_output(out / "manifest.json",
                   (json.dumps(data, indent=2) + "\n").encode())
    print("class 0x24: refused (no VBIOS-derived limit table)")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--rom", required=True)
    parser.add_argument("--image-base", type=lambda s: int(s, 0))
    parser.add_argument("--legacy-size", type=lambda s: int(s, 0))
    parser.add_argument("--extended-start", type=lambda s: int(s, 0))
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("inspect")
    build_parser = sub.add_parser("build")
    build_parser.add_argument("--out", required=True)
    args = parser.parse_args(argv)
    try:
        return cmd_inspect(args) if args.command == "inspect" else cmd_build(args)
    except (PayloadError, OSError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
