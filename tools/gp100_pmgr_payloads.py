#!/usr/bin/env python3
"""Build and verify the four GP100 PMGR BOARDOBJGRP records #5-#8 from a VBIOS.

Records (stock indices from `gp100_replay::PLAN`):

  #5  unit 0x18, class 0x2a  I2C devices      surface 0x01b6e0, 0x210 bytes
  #6  unit 0x18, class 0x26  power equations  surface 0x01b0d0, 0x610 bytes
  #7  unit 0x18, class 0x27  power sensors    surface 0x0132b0, 0x7e20 bytes
  #8  unit 0x18, class 0x28  power devices    surface 0x0203b0, 0x3240 bytes

Every byte is either read from the card's own VBIOS `BIT 'P'` tables (and
the DCB I2C device table) or is one of the documented constants in the
validated GV100 serializer `src/nvidia/src/gpu/gv100_pmu_tables.rs`
(marked [O]/[A] there). No captured payload is embedded here.

Usage:
  python3 tools/gp100_pmgr_payloads.py inspect --vbios p100.rom
  python3 tools/gp100_pmgr_payloads.py build   --vbios p100.rom --out DIR
  python3 tools/gp100_pmgr_payloads.py verify  --vbios p100.rom --surface SURFACE.bin --base 0x3000000

`verify` compares a dump of the stock PMU super-surface with the generated
records and reports every differing byte. It never writes to hardware.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import struct
import sys
from pathlib import Path

# The four records required for PMGR board-power telemetry. The class values
# and super-surface offsets are the ones the GP100 replay plan sends (#5..#8)
# and match the validated GV100 table layout.
GROUPS = [
    {"stock": 5, "class": 0x2A, "surface": 0x01B6E0, "length": 0x210,
     "name": "i2c_devices"},
    {"stock": 6, "class": 0x26, "surface": 0x01B0D0, "length": 0x610,
     "name": "power_equations"},
    {"stock": 7, "class": 0x27, "surface": 0x0132B0, "length": 0x7E20,
     "name": "power_sensors"},
    {"stock": 8, "class": 0x28, "surface": 0x0203B0, "length": 0x3240,
     "name": "power_devices"},
]

# #9 is the policy group. It is not required for board-power telemetry, but
# stock sends it and power-limit enforcement depends on it. It is emitted only
# with --policy so the four-record telemetry profile stays the default.
POLICY_GROUP = {"stock": 9, "class": 0x29, "surface": 0x01BCF0, "length": 0x46C0,
                "name": "power_policy"}
ALL_GROUPS = GROUPS + [POLICY_GROUP]

# Documented serialized constants (see gv100_pmu_tables.rs). They are not
# VBIOS data; a capture must confirm them on a given board.
CONST = {
    "e32_type": 0x01,
    "e32_slots": 0xFF,
    "i2c_unknown": 0xC28,
    "fxp4_12_one": 0x1000,
    "sensor_type2_value": 0xA00007EF,
    "us_mask_ff": 0xFF,
    "clock_domain_0x17_khz": 108_000,
    # V100 reference values only. S61 established that Pmgr +0xdd9/+0xdda/
    # +0xddc/+0xdde/+0xe00/+0xde0/+0xde4 are runtime object fields; no host-RM
    # writer was found at 696953fc, so the P100 values are unverified.
    "device_header_reference_0c": 2,
    "device_header_reference_12": 100,
    "device_header_reference_14": 1,
    "named_device_ff": 0xFF,
    "i2c_index_offset": 5,
    "sensor_named_ff": 0xFF,
    "device_sub_value": 3,
}

PROVENANCE = {
    0x2A: [
        ("0x00..0x0c", "E32 header: type/slots/class/count/mask; count and mask derived from the DCB I2C table"),
        ("0x10 + 0x10*k + 0x0", "device type: VBIOS DCB I2C device table byte 0"),
        ("0x10 + 0x10*k + 0x5", "device index k (derived)"),
        ("0x10 + 0x10*k + 0x6", "I2C address: VBIOS DCB I2C device table byte 1"),
        ("0x10 + 0x10*k + 0x8", "constant 0xc28 [O], unexplained"),
        ("0x10 + 0x10*k + 0xc", "constant 2 [O]"),
    ],
    0x26: [
        ("0x00..0x0c", "E32 header; count/mask derived from BIT 'P' slot 0x40"),
        ("0x10 + 0x30*i + 0x0", "type - 1: VBIOS P[0x40] entry type"),
        ("0x06/0x08/0x0c..", "VBIOS P[0x40] entry bytes 1..25, type-dependent"),
        ("0x10 + 0x30*i + 0x1c", "maximum voltage: BIT 'P' slot 0x6c device 0 uV [O]"),
        ("type 3", "header-only placeholder retained from the earlier reference "
                   "output; the wire mapping for the original type-3 "
                   "host fields remains unresolved, so this row is incomplete and "
                   "not original-equivalent"),
    ],
    0x27: [
        ("0x00..0x0c", "E32 header; count = table count, mask derived from BIT 'P' slot 0x28"),
        ("0x0c", "constant 1 [O]"),
        ("0x10", "constant 108000 kHz, clock domain 0x17 [A]"),
        ("input byte 0", "sensor type selector: VBIOS P[0x28] entry byte 0 (0 disabled, 1 and 2 supported)"),
        ("0x20 + 0x3f0*i + 0x0",
         "output type field: type 1 -> byte 0 of the referenced DCB I2C device row; "
         "type 2 -> VBIOS P[0x28] entry byte 1"),
        ("type 1", "INA3221: referenced DCB I2C row byte 0, constants 0x1000, and VBIOS bytes 5..12"),
        ("type 2", "VBIOS bytes 1/2/10/12 plus constants 0x1000, 0xa00007ef, 0xff [O]"),
    ],
    0x28: [
        ("0x00..0x0c", "E32 header: class 0x28, slot count = highest active index + 1 (zero if empty) [A], mask derived"),
        ("0x0c/0x12/0x14", "runtime Pmgr +0xdd9/+0xdda/+0xdde/+0xe00/+0xde0; V100 2/100/1 unverified"),
        ("0x18/0x1c", "device count/mask derived from BIT 'P' slot 0x3c"),
        ("0x20..0x24", "five named-device indices, unset 0xff [O]"),
        ("0x30 + 0x150*i", "device record: type, VBIOS P[0x3c] bytes 1/6/10/14/15, constants 0x1000 and 3 [O]"),
        ("0x2a30..", "type-2 input sub-group: indices from VBIOS bytes 14/15, weights [O]"),
    ],
    0x29: [
        ("0x00..0x0c", "E32 header: class 0x29, count 16 [O], mask derived from BIT 'P' slot 0x2c"),
        ("0x0c", "header byte from P[0x2c]"),
        ("0x0d/0x0e", "constant 1 [O]"),
        ("0x10/0x12/0x15", "P[0x2c] header bytes +0x1e/+0x0a/+9"),
        ("0x11..0x23", "0xff named-policy array [O]"),
        ("0xa0 + 0x1e0*i", "policy record: type, VBIOS P[0x2c] bytes, min/rated/max limits"),
        ("0x28..0x34", "policy masks derived from type-0x0a/0x04 entries and byte +34"),
        ("0x3ca0..", "relationship sub-groups from P[0x4c] and P[0x44]"),
    ],
}


class PayloadError(ValueError):
    pass


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def canonical_path(path: Path) -> str:
    text = os.fspath(path)
    try:
        real = os.path.realpath(text)
    except OSError:
        real = os.path.abspath(text)
    return os.path.normcase(os.path.abspath(real))


def same_path(a: Path, b: Path) -> bool:
    if canonical_path(a) == canonical_path(b):
        return True
    try:
        if a.exists() and b.exists():
            return os.path.samefile(a, b)
    except (OSError, ValueError):
        pass
    return False


def protect_output_paths(out: Path, names: list[str], source: Path) -> None:
    """Refuse output destinations that alias the input ROM before writing."""
    for name in names:
        dest = out / name
        if same_path(dest, source):
            raise PayloadError(
                f"refusing output destination {dest}: it aliases the input ROM "
                f"({source})")


def preflight_output_paths(out: Path, names: list[str]) -> None:
    """Refuse destinations that cannot be written as regular files."""
    destinations: list[Path] = []
    for name in names:
        dest = out / name
        try:
            if dest.is_symlink():
                raise PayloadError(
                    f"refusing output destination {dest}: it is a symlink")
            if dest.exists() and not dest.is_file():
                raise PayloadError(
                    f"refusing output destination {dest}: it is not a regular file")
        except OSError as exc:
            raise PayloadError(
                f"cannot inspect output destination {dest}: {exc}") from exc
        for previous in destinations:
            if same_path(dest, previous):
                raise PayloadError(
                    f"refusing aliased output destinations: {previous} and {dest}")
        destinations.append(dest)


def replace_output(dest: Path, data: bytes) -> None:
    """Replace the directory entry at ``dest`` without reusing its inode.

    ``write_bytes`` truncates whatever inode ``dest`` currently names, so an
    unrelated local file hard-linked to the destination would change too.
    Stage a sibling and ``os.replace`` it: the destination gets a fresh inode
    and any external hard link keeps its old bytes.
    """
    tmp = dest.with_name(f".{dest.name}.{os.getpid()}.{os.urandom(4).hex()}.tmp")
    # Create the stage before entering cleanup: an O_EXCL failure means the
    # name already belongs to someone else, so it must not be unlinked here.
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o666)
    try:
        with os.fdopen(fd, "wb") as fh:
            fh.write(data)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp, dest)
    except BaseException:
        try:
            tmp.unlink()
        except OSError:
            pass
        raise


def _table_layout(rom: bytes, table: int, min_header: int, min_stride: int,
                  max_count: int, label: str) -> tuple[int, int, int]:
    """Validate a BIT 'P' table header and its declared extent."""
    if table < 0 or table + 4 > len(rom):
        raise PayloadError(f"{label} table header past end")
    header, stride, count = (rd_u8(rom, table + 1), rd_u8(rom, table + 2),
                             rd_u8(rom, table + 3))
    if header < min_header or stride < min_stride or count > max_count:
        raise PayloadError(f"unsupported {label} table")
    if table + header + count * stride > len(rom):
        raise PayloadError(f"{label} table past end")
    return header, stride, count


def rd_u8(data: bytes, at: int) -> int:
    if at < 0 or at >= len(data):
        raise PayloadError(f"read past end at {at:#x}")
    return data[at]


def rd_u16(data: bytes, at: int) -> int:
    if at < 0 or at + 2 > len(data):
        raise PayloadError(f"u16 read past end at {at:#x}")
    return struct.unpack_from("<H", data, at)[0]


def rd_u32(data: bytes, at: int) -> int:
    if at < 0 or at + 4 > len(data):
        raise PayloadError(f"u32 read past end at {at:#x}")
    return struct.unpack_from("<I", data, at)[0]


class Writer:
    def __init__(self, length: int):
        self.buf = bytearray(length)

    def u8(self, at: int, value: int) -> None:
        if not 0 <= at < len(self.buf):
            raise PayloadError(f"write past group at {at:#x}")
        self.buf[at] = value & 0xFF

    def u16(self, at: int, value: int) -> None:
        self.u8(at, value)
        self.u8(at + 1, value >> 8)

    def u32(self, at: int, value: int) -> None:
        self.u16(at, value & 0xFFFF)
        self.u16(at + 2, (value >> 16) & 0xFFFF)

    def copy(self, at: int, src: bytes, start: int, count: int) -> None:
        for i in range(count):
            self.u8(at + i, rd_u8(src, start + i))

    def e32(self, class_id: int, count: int, mask: int, byte6: int) -> None:
        # 01 ff <class> 00 | count u16 | byte6 u16 | mask u32
        self.u32(0, CONST["e32_type"] | CONST["e32_slots"] << 8 | class_id << 16)
        self.u16(4, count)
        self.u16(6, byte6)
        self.u32(8, mask)


class Vbios:
    """One PCI image's BIT 'P' (v2) data with an image-base-aware pointer model."""

    def __init__(self, rom: bytes, bit: int, image_base: int, legacy_size: int,
                 extended_start: int):
        self.rom = rom
        self.bit = bit
        self.image_base = image_base
        self.legacy_size = legacy_size
        self.extended_start = extended_start
        header = rd_u8(rom, bit + 8)
        stride = rd_u8(rom, bit + 9)
        count = rd_u8(rom, bit + 10)
        if header < 12 or not 6 <= stride <= 8:
            raise PayloadError("unsupported BIT header")
        if bit + header + stride * count > len(rom):
            raise PayloadError("BIT directory past end")
        if sum(rom[bit:bit + header]) & 0xFF:
            raise PayloadError("BIT header checksum")
        self.p = None
        self.p_len = 0
        for i in range(count):
            at = bit + header + stride * i
            tag, version, size, pointer = struct.unpack_from("<BBHH", rom, at)
            if tag == 0x50 and version == 2:
                self.p = self.remap(pointer)
                self.p_len = size
                break
        if self.p is None:
            raise PayloadError("no BIT 'P' v2 token")
        if self.p + self.p_len > len(rom):
            raise PayloadError("BIT 'P' data past end")

    def remap(self, pointer: int) -> int:
        if pointer <= self.legacy_size:
            return self.image_base + pointer
        return self.extended_start + (pointer - self.legacy_size)

    def table(self, slot: int) -> int | None:
        if slot + 4 > self.p_len:
            return None
        pointer = rd_u32(self.rom, self.p + slot)
        return self.remap(pointer) if pointer else None

    def dcb_i2c_devices(self) -> int:
        dcb = rd_u16(self.rom, self.image_base + 0x36)
        if dcb == 0:
            raise PayloadError("DCB pointer is absent")
        dcb_at = self.image_base + dcb
        i2c = rd_u16(self.rom, dcb_at + 0x12)
        if i2c == 0:
            raise PayloadError("DCB I2C table pointer is absent")
        return self.remap(i2c)


def pci_image_size(rom: bytes, base: int) -> int | None:
    """Size of the PCI image at `base`, from its PCIR data structure."""
    if base + 0x1A > len(rom) or rom[base:base + 2] != b"\x55\xaa":
        return None
    pcir = base + rd_u16(rom, base + 0x18)
    if pcir + 18 > len(rom) or rom[pcir:pcir + 4] != b"PCIR":
        return None
    size = 512 * rd_u16(rom, pcir + 16)
    return size if 0 < size <= len(rom) - base else None


def find_pci_image(rom: bytes, bit: int) -> tuple[int, int]:
    """The PCI image containing `bit`: (base, size)."""
    at = bit & ~0x1FF
    while at >= 0:
        size = pci_image_size(rom, at)
        if size is not None and at + size > bit:
            return at, size
        at -= 0x200
    return 0, len(rom)


def open_vbios(rom: bytes, image_base: int | None = None,
               legacy_size: int | None = None,
               extended_start: int | None = None) -> Vbios:
    bit = rom.find(b"BIT\x00")
    if bit < 2:
        raise PayloadError("BIT header not found")
    bit -= 2  # the magic starts at header+2
    if image_base is not None and not 0 <= image_base < len(rom):
        raise PayloadError(f"image base {image_base:#x} outside ROM")
    if legacy_size is not None and legacy_size <= 0:
        raise PayloadError("legacy size must be positive")
    if extended_start is not None and not 0 <= extended_start <= len(rom):
        raise PayloadError(f"extended start {extended_start:#x} outside ROM")
    if image_base is None:
        base, detected = find_pci_image(rom, bit)
    else:
        base, detected = image_base, (pci_image_size(rom, image_base) or len(rom) - image_base)
    legacy = detected if legacy_size is None else legacy_size
    if legacy <= 0:
        legacy = len(rom) - base
    if base < 0 or base >= len(rom) or base + legacy > len(rom):
        raise PayloadError("legacy image outside ROM")
    if extended_start is None:
        ext = base + legacy
        for candidate in range((base + legacy + 0x1FF) & ~0x1FF, len(rom), 0x200):
            size = pci_image_size(rom, candidate)
            if size is not None:
                ext = candidate
                break
    else:
        ext = extended_start
    return Vbios(rom, bit, base, legacy, ext)


# --------------------------------------------------------------------- #5
def _dcb_i2c_layout(rom: bytes, table: int) -> tuple[int, int, int]:
    """Validate a DCB I2C table and return (header, count, stride)."""
    header, count, stride = (rd_u8(rom, table + 1), rd_u8(rom, table + 2),
                             rd_u8(rom, table + 3))
    if header < 4 or stride < 4:
        raise PayloadError("unsupported DCB I2C table")
    if count > 32:
        raise PayloadError("too many DCB I2C devices")
    if table + header + count * stride > len(rom):
        raise PayloadError("unsupported DCB I2C table")
    return header, count, stride


def emit_i2c_devices(vb: Vbios) -> bytes:
    out = Writer(0x210)
    t = vb.dcb_i2c_devices()
    header, count, stride = _dcb_i2c_layout(vb.rom, t)
    mask, k = 0, 0
    for i in range(count):
        d = t + header + i * stride
        ty = rd_u8(vb.rom, d)
        if ty == 0xFF:
            continue
        if k >= 32:
            raise PayloadError("too many DCB I2C devices")
        e = 0x10 + k * 0x10
        out.u32(e, ty)
        out.u8(e + CONST["i2c_index_offset"], k)
        out.u16(e + 6, rd_u8(vb.rom, d + 1))
        out.u32(e + 8, CONST["i2c_unknown"])
        out.u32(e + 0xC, 2)
        mask |= 1 << k
        k += 1
    out.e32(0x2A, k, mask, 2)
    return bytes(out.buf)


def _voltage_max(rom: bytes, table: int) -> int:
    """Return the device-0 maximum voltage from a validated voltage table."""
    header, stride, count = _table_layout(rom, table, 4, 16, 255, "voltage")
    if count < 1:
        raise PayloadError("unsupported voltage table")
    row = table + header
    if row + 16 > len(rom):
        raise PayloadError("voltage table past end")
    return rd_u32(rom, row + 12)


# --------------------------------------------------------------------- #6
def emit_power_equations(vb: Vbios) -> bytes:
    out = Writer(0x610)
    t = vb.table(0x40)
    volt = vb.table(0x6C)
    if t is None or volt is None:
        raise PayloadError("missing power-equation or voltage table")
    header, stride, count = _table_layout(
        vb.rom, t, 4, 25, 32, "power-equation")
    vmax = _voltage_max(vb.rom, volt)
    mask = 0
    for i in range(count):
        v = t + header + i * stride
        ty = rd_u8(vb.rom, v)
        if ty == 0:
            continue
        # Types 3/5/6/7 are the only rows the reference output retains.  Type 3
        # is a header-only placeholder: the original has host fields whose
        # serializer is unresolved, so none of them are emitted here.  That
        # output is incomplete and carries no original-equivalence claim.
        if ty not in (0x03, 0x05, 0x06, 0x07):
            raise PayloadError(
                f"unsupported power-equation type {ty:#04x} at row {i}")
        mask |= 1 << i
        e = 0x10 + i * 0x30
        out.u32(e, ty - 1)
        if ty == 0x05:
            out.copy(e + 6, vb.rom, v + 1, 4)
            out.copy(e + 0x0C, vb.rom, v + 5, 20)
        elif ty == 0x06:
            out.copy(e + 8, vb.rom, v + 5, 4)
        elif ty == 0x07:
            out.copy(e + 8, vb.rom, v + 5, 8)
            out.u32(e + 0x10, rd_u16(vb.rom, v + 13))
            out.u32(e + 0x14, rd_u16(vb.rom, v + 15))
            out.copy(e + 0x18, vb.rom, v + 17, 4)
            out.u32(e + 0x1C, vmax)
    out.e32(0x26, bin(mask).count("1"), mask, 0)
    return bytes(out.buf)


# --------------------------------------------------------------------- #7
def emit_power_sensors(vb: Vbios) -> bytes:
    out = Writer(0x7E20)
    t = vb.table(0x28)
    i2c = vb.dcb_i2c_devices()
    if t is None:
        raise PayloadError("missing power-sensor table")
    ihs, inum, ies = _dcb_i2c_layout(vb.rom, i2c)
    header, stride, count = _table_layout(
        vb.rom, t, 4, 13, 32, "power-sensor")
    mask = 0
    for i in range(count):
        v = t + header + i * stride
        ty = rd_u8(vb.rom, v)
        if ty == 0:
            continue
        if ty not in (0x01, 0x02):
            raise PayloadError(
                f"sensor {i} has unsupported type {ty:#x}; no serializer is established")
        mask |= 1 << i
        e = 0x20 + i * 0x3F0
        if ty == 0x01:
            dev = rd_u8(vb.rom, v + 1)
            if dev >= inum:
                raise PayloadError("sensor references a missing I2C device")
            i2c_row = i2c + ihs + dev * ies
            if rd_u8(vb.rom, i2c_row) == 0xFF:
                raise PayloadError("sensor references an unused DCB I2C row")
            out.u32(e, rd_u8(vb.rom, i2c_row))
            out.u32(e + 4, CONST["fxp4_12_one"])
            for c in range(3):
                out.u16(e + 0x0E + 4 * c, 1)
                out.copy(e + 0x10 + 4 * c, vb.rom, v + 5 + 2 * c, 2)
            out.copy(e + 0x1A, vb.rom, v + 11, 2)
            out.u16(e + 0x24, CONST["fxp4_12_one"])
        elif ty == 0x02:
            out.u32(e, rd_u8(vb.rom, v + 1))
            out.u32(e + 4, CONST["fxp4_12_one"])
            out.u8(e + 0x0C, rd_u8(vb.rom, v + 2))
            out.u8(e + 0x0E, rd_u8(vb.rom, v + 12))
            out.u8(e + 0x10, rd_u8(vb.rom, v + 10))
            out.u32(e + 0x14, CONST["sensor_type2_value"])
            out.u32(e + 0x20, CONST["fxp4_12_one"])
            out.u8(e + 0x30, CONST["sensor_named_ff"])
    out.e32(0x27, count, mask, 0)
    out.u32(0x0C, 1)
    out.u32(0x10, CONST["clock_domain_0x17_khz"])
    return bytes(out.buf)


# --------------------------------------------------------------------- #8
def _pwr_devices(vb: Vbios):
    t = vb.table(0x3C)
    if t is None:
        raise PayloadError("missing power-device table")
    header, stride, count = _table_layout(
        vb.rom, t, 4, 16, 32, "power-device")
    mask = smask = 0
    top = 0
    for i in range(count):
        v = t + header + i * stride
        ty = rd_u8(vb.rom, v)
        if ty == 0x01:
            mask |= 1 << i
        elif ty == 0x02:
            mask |= 1 << i
            a, b = rd_u8(vb.rom, v + 14), rd_u8(vb.rom, v + 15)
            if a >= 32 or b >= 32:
                raise PayloadError("power-device input index out of range")
            smask |= 1 << a | 1 << b
            top = max(top, a + 1, b + 1)
    return t, header, stride, count, mask, smask, top


def emit_power_devices(vb: Vbios, runtime_header: dict | None = None) -> bytes:
    out = Writer(0x3240)
    t, header, stride, count, mask, smask, top = _pwr_devices(vb)
    for i in range(count):
        v = t + header + i * stride
        ty = rd_u8(vb.rom, v)
        if not mask & (1 << i):
            continue
        e = 0x30 + i * 0x150
        out.u32(e, 3 if ty == 0x01 else 1)
        out.u32(e + 4, rd_u8(vb.rom, v + 1))
        out.u32(e + 0x0C, rd_u16(vb.rom, v + 6))
        out.u32(e + 0x18, CONST["fxp4_12_one"])
        out.u32(e + 0x1C, rd_u8(vb.rom, v + 10))
        out.u8(e + 0x30, rd_u8(vb.rom, v + 14))
        out.u8(e + 0x31, rd_u8(vb.rom, v + 15))
        if ty == 0x02:
            out.u32(e + 0x20, CONST["device_sub_value"])
    # 580.178.04 _nv017941rm serializes the maximum inserted index + 1;
    # _nv018065rm maintains that maximum while setting the object's mask bit.
    out.e32(0x28, mask.bit_length(), mask, 0)
    hdr = runtime_header or {
        "0x0c": CONST["device_header_reference_0c"],
        "0x12": CONST["device_header_reference_12"],
        "0x14": CONST["device_header_reference_14"],
    }
    out.u32(0x0C, hdr["0x0c"])
    out.u16(0x12, hdr["0x12"])
    out.u32(0x14, hdr["0x14"])
    out.u32(0x18, bin(mask).count("1"))
    out.u32(0x1C, mask)
    for k in range(5):
        out.u8(0x20 + k, CONST["named_device_ff"])
    sub = 0x30 + 32 * 0x150
    for i in range(count):
        v = t + header + i * stride
        if rd_u8(vb.rom, v) == 0x02:
            a, b = rd_u8(vb.rom, v + 14), rd_u8(vb.rom, v + 15)
            out.u32(sub + 0x10 + a * 0x40 + 4, 1)
            out.u32(sub + 0x10 + a * 0x40 + 8, 0xFFFF_F000)
            out.u32(sub + 0x10 + b * 0x40 + 8, CONST["fxp4_12_one"])
    out.u32(sub, 0x01 | 0xFF << 8 | 0xFF << 16)
    out.u16(sub + 4, top)
    out.u32(sub + 8, smask)
    return bytes(out.buf)


# --------------------------------------------------------------------- #9
def emit_power_policy(vb: Vbios) -> bytes:
    """Policy group 0x29 (stock #9), ported from the validated V100 mapping.

    The policy table is BIT 'P' slot 0x2c; relationships are slots 0x4c and
    0x44. The field mapping matches gv100_pmu_tables::pwr_policy and was
    byte-identical to the V100 reference surface. P100 [O] constants below are
    format words, not VBIOS data.
    """
    out = Writer(0x46C0)
    t = vb.table(0x2C)
    if t is None:
        raise PayloadError("missing power-policy table")
    hdr, stride, count = _table_layout(
        vb.rom, t, 4, 42, 32, "power-policy")
    mask = 0
    for i in range(count):
        v = t + hdr + i * stride
        ty = rd_u8(vb.rom, v)
        if ty == 0x0A:
            pmu_type, b5 = 0x0B, 3
        elif ty == 0x04:
            pmu_type, b5 = 0x03, 1
        else:
            continue
        mask |= 1 << i
        e = 0xA0 + i * 0x1E0
        out.u32(e, pmu_type)
        out.u8(e + 4, rd_u8(vb.rom, v + 1))
        out.u8(e + 5, b5)
        out.u8(e + 7, rd_u8(vb.rom, v + 41))
        out.copy(e + 8, vb.rom, v + 2, 12)  # min/rated/max (mW)
        out.u32(e + 0x14, 0xFFFF_FFFF)
        out.u32(e + 0x18, 0xFFFF_FFFF)
        out.u32(e + 0x1C, 0x100)
        out.u32(e + 0x20, rd_u32(vb.rom, v + 6))
        out.u32(e + 0x24, rd_u32(vb.rom, v + 10))
        out.u32(e + 0x28, 0xFE)
        out.u32(e + 0x2C, rd_u32(vb.rom, v + 10))
        out.u32(e + 0x68, 0x100)
        out.u32(e + 0x6C, 0xFFFF_FFFF)
        out.u32(e + 0x74, 0xFE)
        out.u32(e + 0x78, 0xFFFF_FFFF)
        if ty == 0x0A:
            out.u8(e + 0xD2, rd_u8(vb.rom, v + 21))
            out.u8(e + 0xD5, rd_u8(vb.rom, v + 18))
            out.u8(e + 0xD7, rd_u8(vb.rom, v + 15))
            out.copy(e + 0xD8, vb.rom, v + 16, 2)
            out.u32(e + 0xE4, 0x94)
            out.u16(e + 0xE8, 1)
            out.u16(e + 0xEA, 0xFFFF)
        else:
            out.u8(e + 0xC9, 1)
            out.u8(e + 0xCA, rd_u8(vb.rom, v + 16))
    out.e32(0x29, 16, mask, 0)
    if hdr < 0x1F:
        raise PayloadError("policy header too short")
    out.u8(0x0C, rd_u8(vb.rom, t))
    out.u8(0x0D, 1)
    out.u8(0x0E, 1)
    out.u8(0x10, rd_u8(vb.rom, t + 0x1E))
    for k in range(0x11, 0x24):
        out.u8(k, 0xFF)
    out.u8(0x12, rd_u8(vb.rom, t + 0x0A))
    out.u8(0x15, rd_u8(vb.rom, t + 9))
    out.copy(0x24, vb.rom, t + 4, 4)
    m0a, m0a0, m0a1, m04 = 0, 0, 0, 0
    for i in range(count):
        v = t + hdr + i * stride
        ty = rd_u8(vb.rom, v)
        if ty == 0x0A:
            m0a |= 1 << i
            if rd_u8(vb.rom, v + 34) != 0:
                m0a1 |= 1 << i
            else:
                m0a0 |= 1 << i
        elif ty == 0x04:
            m04 |= 1 << i
    out.u32(0x28, m0a)
    out.u32(0x2C, m0a0)
    out.u32(0x30, m0a1)
    out.u32(0x34, m04)
    out.u8(0x4C, 0xFF)
    out.u8(0x58, 1)
    out.u8(0x88, 0xFF)
    sub = 0xA0 + 32 * 0x1E0
    rel = vb.table(0x4C)
    if rel is None:
        raise PayloadError("missing policy relationship table")
    rhs, res, rn = _table_layout(
        vb.rom, rel, 4, 3, 32, "policy relationship")
    for i in range(rn):
        r = rel + rhs + i * res
        out.u32(sub + 0x10 + i * 0x30 + 4, rd_u8(vb.rom, r))
        out.u32(sub + 0x10 + i * 0x30 + 8, rd_u16(vb.rom, r + 1) << 4)
    out.u32(sub, 0x01 | 0xFF << 8 | 0xFF << 16)
    out.u16(sub + 4, rn)
    out.u32(sub + 8, 0xFFFF_FFFF if rn == 32 else (1 << rn) - 1)
    sub2 = sub + 0x10 + 32 * 0x30
    empty = vb.table(0x44)
    if empty is None:
        raise PayloadError("missing empty policy relation table")
    _, _, empty_count = _table_layout(
        vb.rom, empty, 4, 0, 32, "empty policy relation")
    if empty_count != 0:
        raise PayloadError("unsupported non-empty policy relation table")
    out.u32(sub2, 0x01 | 0xFF << 8 | 0xFF << 16)
    out.u16(sub2 + 4, empty_count)
    return bytes(out.buf)


EMITTERS = {
    0x2A: emit_i2c_devices,
    0x26: emit_power_equations,
    0x27: emit_power_sensors,
    0x28: emit_power_devices,
    0x29: emit_power_policy,
}


def build(vb: Vbios, include_policy: bool = False,
          device_runtime_header: dict | None = None) -> dict[int, bytes]:
    groups = ALL_GROUPS if include_policy else GROUPS
    out = {}
    for g in groups:
        if g["class"] == 0x28:
            out[g["class"]] = emit_power_devices(vb, device_runtime_header)
        else:
            out[g["class"]] = EMITTERS[g["class"]](vb)
    return out


def header_info(blob: bytes) -> dict:
    return {
        "type": blob[0],
        "slots": blob[1],
        "class": blob[2],
        "count": rd_u16(blob, 4),
        "byte6": rd_u16(blob, 6),
        "mask": f"0x{rd_u32(blob, 8):08x}",
    }


def manifest(rom_path: Path, rom: bytes, vb: Vbios, blobs: dict[int, bytes], include_policy: bool = False) -> dict:
    groups = []
    for g in (ALL_GROUPS if include_policy else GROUPS):
        blob = blobs[g["class"]]
        groups.append({
            "stock": g["stock"],
            "name": g["name"],
            "class": f"0x{g['class']:02x}",
            "surface_offset": f"0x{g['surface']:08x}",
            "length": g["length"],
            "sha256": sha256(blob),
            "header": header_info(blob),
            "field_provenance": [
                {"offset": off, "source": src} for off, src in PROVENANCE[g["class"]]
            ],
            **({"runtime_unverified": ["0x0c", "0x12", "0x14"]}
               if g["class"] == 0x28 else {}),
        })
    return {
        "vbios": {
            "path": str(rom_path),
            "sha256": sha256(rom),
            "size": len(rom),
            "bit_offset": f"0x{vb.bit:08x}",
            "p_offset": f"0x{vb.p:08x}",
            "p_length": vb.p_len,
            "image_base": f"0x{vb.image_base:08x}",
            "legacy_size": f"0x{vb.legacy_size:08x}",
            "extended_start": f"0x{vb.extended_start:08x}",
            "dcb_i2c_table": f"0x{vb.dcb_i2c_devices():08x}",
        },
        "groups": groups,
        "notes": [
            "All non-constant bytes come from this VBIOS; no captured payload is embedded.",
            "Constants marked [O]/[A] must be confirmed against a stock super-surface capture.",
            "The four regions are a subset of the PMU super-surface; the status GET region is separate.",
        ],
    }


def verify(vb: Vbios, surface: bytes, base: int, blobs: dict[int, bytes], include_policy: bool = False) -> list[dict]:
    differ = []
    for g in (ALL_GROUPS if include_policy else GROUPS):
        start = base + g["surface"]
        end = start + g["length"]
        if start < 0:
            raise PayloadError(
                f"surface range for class 0x{g['class']:02x} starts before byte zero: {start:#x}"
            )
        if end > len(surface):
            raise PayloadError(
                f"surface too short for class 0x{g['class']:02x}: need {end:#x}, have {len(surface):#x}"
            )
        want = blobs[g["class"]]
        got = surface[start:end]
        diffs = [i for i, (a, b) in enumerate(zip(want, got)) if a != b]
        ranges = []
        for i in diffs:
            if not ranges or i != ranges[-1][1] + 1:
                ranges.append([i, i])
            else:
                ranges[-1][1] = i
        if diffs:
            differ.append({
                "stock": g["stock"],
                "class": f"0x{g['class']:02x}",
                "surface_offset": f"0x{g['surface']:08x}",
                "different_bytes": len(diffs),
                "ranges": [{"start": f"0x{s:04x}", "end": f"0x{e:04x}"} for s, e in ranges],
                "first": [
                    {"offset": f"0x{i:04x}", "built": f"0x{want[i]:02x}", "stock": f"0x{got[i]:02x}"}
                    for i in diffs[:24]
                ],
            })
        else:
            differ.append({
                "stock": g["stock"],
                "class": f"0x{g['class']:02x}",
                "surface_offset": f"0x{g['surface']:08x}",
                "different_bytes": 0,
            })
    return differ


def cmd_inspect(args) -> int:
    rom = Path(args.vbios).read_bytes()
    vb = open_vbios(rom, args.image_base, args.legacy_size, args.extended_start)
    blobs = build(vb, args.policy)
    data = manifest(Path(args.vbios), rom, vb, blobs, args.policy)
    print(json.dumps(data, indent=2))
    return 0


def cmd_build(args) -> int:
    rom = Path(args.vbios).read_bytes()
    vb = open_vbios(rom, args.image_base, args.legacy_size, args.extended_start)
    blobs = build(vb, args.policy)
    out = Path(args.out)
    selected = ALL_GROUPS if args.policy else GROUPS
    names = [f"pmgr-{g['class']:02x}.bin" for g in selected] + ["manifest.json"]
    protect_output_paths(out, names, Path(args.vbios))
    preflight_output_paths(out, names)
    out.mkdir(parents=True, exist_ok=True)
    for g in selected:
        replace_output(out / f"pmgr-{g['class']:02x}.bin", blobs[g["class"]])
    replace_output(
        out / "manifest.json",
        (json.dumps(manifest(Path(args.vbios), rom, vb, blobs, args.policy), indent=2)
         + "\n").encode())
    print(f"wrote {len(selected)} records and manifest.json to {out}")
    for g in selected:
        print(f"  #{g['stock']} class 0x{g['class']:02x} {g['length']} bytes "
              f"sha256 {sha256(blobs[g['class']])}")
    return 0


def cmd_verify(args) -> int:
    rom = Path(args.vbios).read_bytes()
    vb = open_vbios(rom, args.image_base, args.legacy_size, args.extended_start)
    blobs = build(vb, args.policy)
    surface = Path(args.surface).read_bytes()
    base = args.base
    result = verify(vb, surface, base, blobs, args.policy)
    if args.json:
        print(json.dumps({"base": f"0x{base:08x}", "groups": result}, indent=2))
    else:
        for row in result:
            if row["different_bytes"] == 0:
                print(f"#{row['stock']} class {row['class']}: identical")
            else:
                print(f"#{row['stock']} class {row['class']}: {row['different_bytes']} bytes differ")
                for r in row["ranges"]:
                    print(f"  {r['start']}..{r['end']}")
    return 0 if all(r["different_bytes"] == 0 for r in result) else 1


def compare_blobs(vb: Vbios, blobs: dict[int, bytes],
                  captured: dict[int, bytes], include_policy: bool = False) -> list[dict]:
    differ = []
    for g in (ALL_GROUPS if include_policy else GROUPS):
        want = blobs[g["class"]]
        got = captured.get(g["class"])
        if got is None:
            differ.append({"stock": g["stock"], "class": f"0x{g['class']:02x}",
                           "missing": True, "different_bytes": None})
            continue
        if len(got) != len(want):
            raise PayloadError(
                f"captured class 0x{g['class']:02x} has {len(got)} bytes, want {len(want)}"
            )
        diffs = [i for i, (a, b) in enumerate(zip(want, got)) if a != b]
        ranges = []
        for i in diffs:
            if not ranges or i != ranges[-1][1] + 1:
                ranges.append([i, i])
            else:
                ranges[-1][1] = i
        differ.append({
            "stock": g["stock"],
            "class": f"0x{g['class']:02x}",
            "different_bytes": len(diffs),
            "ranges": [{"start": f"0x{s:04x}", "end": f"0x{e:04x}"} for s, e in ranges],
            "first": [
                {"offset": f"0x{i:04x}", "built": f"0x{want[i]:02x}", "stock": f"0x{got[i]:02x}"}
                for i in diffs[:24]
            ],
        })
    return differ


def cmd_compare(args) -> int:
    rom = Path(args.vbios).read_bytes()
    vb = open_vbios(rom, args.image_base, args.legacy_size, args.extended_start)
    blobs = build(vb, args.policy)
    capture = Path(args.capture)
    captured = {}
    for g in (ALL_GROUPS if args.policy else GROUPS):
        p = capture / f"pmgr-{g['class']:02x}.bin"
        if p.exists():
            captured[g["class"]] = p.read_bytes()
    result = compare_blobs(vb, blobs, captured, args.policy)
    if args.json:
        print(json.dumps({"capture": str(capture), "groups": result}, indent=2))
    else:
        for row in result:
            if row.get("missing"):
                print(f"#{row['stock']} class {row['class']}: missing")
            elif row["different_bytes"] == 0:
                print(f"#{row['stock']} class {row['class']}: identical")
            else:
                print(f"#{row['stock']} class {row['class']}: {row['different_bytes']} bytes differ")
                for r in row["ranges"]:
                    print(f"  {r['start']}..{r['end']}")
    return 0 if all(not r.get("missing") and r["different_bytes"] == 0 for r in result) else 1


def main(argv: list[str]) -> int:
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    for name in ("inspect", "build", "verify", "compare"):
        s = sub.add_parser(name)
        s.add_argument("--vbios", required=True)
        s.add_argument("--image-base", type=lambda x: int(x, 0))
        s.add_argument("--legacy-size", type=lambda x: int(x, 0))
        s.add_argument("--extended-start", type=lambda x: int(x, 0))
        s.add_argument("--policy", action="store_true",
                       help="also emit/verify the optional #9 policy record")
        if name == "build":
            s.add_argument("--out", required=True)
        if name == "verify":
            s.add_argument("--surface", required=True)
            s.add_argument("--base", required=True, type=lambda x: int(x, 0))
            s.add_argument("--json", action="store_true")
        if name == "compare":
            s.add_argument("--capture", required=True)
            s.add_argument("--json", action="store_true")
    args = p.parse_args(argv)
    try:
        return {"inspect": cmd_inspect, "build": cmd_build, "verify": cmd_verify,
                "compare": cmd_compare}[args.cmd](args)
    except (PayloadError, OSError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
