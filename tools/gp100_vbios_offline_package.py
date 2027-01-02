#!/usr/bin/env python3
"""Standalone offline validation package for GP100 P100 VBIOS serializers.

This tool wraps the existing, reviewed VBIOS-derived serializers:

  tools/gp100_pmgr_payloads.py   PMGR records #5-#9 (unit 0x18)
  tools/gp100_therm_payloads.py  THERM records class 0x22/0x23 (unit 0x14)

It adds a strict input gate and a self-describing report for the three P100
VBIOS versions researched for this package:

  86.00.3A.00.03
  86.00.41.00.06
  86.00.4D.00.01

Unknown VBIOS versions, non-reference images without an explicit opt-in,
missing BIT 'P' tables, malformed tables and truncated inputs are refused.
No GPU, PMU, BAR, I2C, kernel module, network or firmware access is used.

The generated records are NOT stock-equivalent and NOT submission-ready:
runtime fields without a VBIOS source stay zero/reference values, and class
0x24 is refused. Offline serializer checks do not prove physical operation,
thermal protection or power protection.

Usage:
  python tools/gp100_vbios_offline_package.py identify --vbios p100.rom
  python tools/gp100_vbios_offline_package.py build --vbios p100.rom --out DIR
  python tools/gp100_vbios_offline_package.py verify --vbios p100.rom --out DIR
  python tools/gp100_vbios_offline_package.py compare --vbios p100.rom --members DIR
  python tools/gp100_vbios_offline_package.py selftest

`build` accepts only the exact reference images by default. Use
`--accept-unverified-image` to build a recognized version whose SHA256 is not
one of the reference dumps; the report then says so explicitly.
`compare` reads local stock members, never uploads them, and reports exact
offsets. It labels PMGR #8 runtime ranges but still counts every differing
byte; a full match is claimed only when every byte is equal.

No firmware, captured replay image or credential is embedded in this file or
written by it. The only inputs are a VBIOS path chosen by the caller.
"""
from __future__ import annotations

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
import re
import shutil
import sys
import tempfile
from pathlib import Path

# Keep this tool importable both as a script and as tools.<module>.
_TOOLS = Path(__file__).resolve().parent
if str(_TOOLS) not in sys.path:
    sys.path.insert(0, str(_TOOLS))

import gp100_pmgr_payloads as pmgr
import gp100_therm_payloads as therm

SCHEMA = "gp100-vbios-offline-validation/v2"
PACKAGE_VERSION = "2.0.1"
MAX_ROM_BYTES = 16 * 1024 * 1024

SUPPORTED_VERSIONS = ("86.00.3A.00.03", "86.00.41.00.06", "86.00.4D.00.01")

# Reference record hashes were produced by the reused serializers at the base
# commit recorded in docs/GP100_VBIOS_OFFLINE_VALIDATION_PACKAGE.md. They are
# reproduction anchors, not stock-capture comparisons.
_REFERENCE_RECORDS_P10016 = {
    "pmgr-2a.bin": "59988e309bfb6de833c516668d07a22bf6799a0f6e6de4b5bb5430b0593672a1",
    "pmgr-26.bin": "075896dd0662d3c9b564aafa83288617cb6a7bc7a4ff65e8d4e3609ecc9ad932",
    "pmgr-27.bin": "ba8feab9fbaa0288f713645d8e174bab77069f7bfb1dc6fcd3cbda92ecd3d1de",
    "pmgr-28.bin": "4e75f657d3542994b67c598c0538206f4be60d4f27207059e5063dde308efa5d",
    "pmgr-29.bin": "9eac4879d832abb9712c1d4b834ff1302313c80a5e9fc84ab5f0b24796de75a7",
    "therm-22.bin": "eea4038ecc41bae791196d50718710ea50e208033f6875f68f5730185cd2dcff",
    "therm-23.bin": "210b164c70da65b2e25b0e77bab490a652741697853368750ab2d490a2288741",
}

REFERENCE_IMAGES = {
    # 226470-byte extracted Dell P100 PCIe 16GB VBIOS. Public corpus copy.
    "8127957e0c025c740a089f15cc9deb8e7652dcf8cbc40f540564b6d6681948f0": {
        "version": "86.00.41.00.06",
        "size": 226470,
        "label": "Dell P100 PCIe 16GB extracted VBIOS",
        "device_ids": {"vendor": "0x10de", "device": "0x15f8", "subsystem": "0x00000203"},
        "records": _REFERENCE_RECORDS_P10016,
    },
    # 268800-byte owner P100 PCIe 16GB backup; two independent reads were
    # byte-identical. The binary is not bundled with this package.
    "02b5b273a601ca70964096c82d6db1da80a9920e3f4ef3fc6da8c8fee86e92e1": {
        "version": "86.00.3A.00.03",
        "size": 268800,
        "label": "Owner P100 PCIe 16GB backup (two identical reads)",
        "device_ids": {"vendor": "0x10de", "device": "0x15f8", "subsystem": "0x00000203"},
        "records": _REFERENCE_RECORDS_P10016,
    },
    # 276992-byte PNY P100 PCIe 16GB image carrying the promised
    # 86.00.4D.00.01 version. This is an available corpus image, not proof
    # that dcr000's own 4D dump is byte-identical. The binary is not bundled.
    "fe338ee4dd647c81e1be1a26f03348c92364bb5d16ce3ca6bf6fd7c67602cfdc": {
        "version": "86.00.4D.00.01",
        "size": 276992,
        "label": "PNY P100 PCIe 16GB 86.00.4D.00.01 (available reference)",
        "device_ids": {"vendor": "0x10de", "device": "0x15f8", "subsystem": "0x00000203"},
        "records": _REFERENCE_RECORDS_P10016,
    },
}

EXPECTED_LENGTHS = {
    0x2A: 0x210,
    0x26: 0x610,
    0x27: 0x7E20,
    0x28: 0x3240,
    0x29: 0x46C0,
    0x22: 0x410,
    0x23: 0x3000,
}

PACKAGE_ARTIFACT_NAMES = (
    {f"pmgr-{cid:02x}.bin" for cid in (0x2A, 0x26, 0x27, 0x28, 0x29)}
    | {f"therm-{cid:02x}.bin" for cid in (0x22, 0x23)}
    | {"report.json"}
)

PMGR_REQUIRED_SLOTS = {
    0x28: "power sensors",
    0x3C: "power devices",
    0x40: "power equations",
    0x6C: "voltage limits",
}
PMGR_POLICY_SLOTS = {
    0x2C: "power policy",
    0x4C: "policy relationships",
    0x44: "empty policy relations",
}
THERM_REQUIRED_SLOTS = {
    0x14: "thermal devices",
    0x48: "thermal channels",
}

VERSION_RE = re.compile(
    rb"Version (86\.00\.[0-9A-Fa-f]{2}\.[0-9A-Fa-f]{2}\.[0-9A-Fa-f]{2})"
    rb"(?=[ \t\r\n\0]|$)")

PROVEN_FIELDS = [
    {"record": "PMGR #5 (0x2a)",
     "fields": "DCB I2C device type (byte 0), address (byte 1), derived device index/count/mask and E32 header"},
    {"record": "PMGR #6 (0x26)",
     "fields": "BIT 'P' 0x40 entry type and type-dependent bytes; BIT 'P' 0x6c device-0 maximum voltage"},
    {"record": "PMGR #7 (0x27)",
     "fields": "BIT 'P' 0x28 sensor type and VBIOS bytes; DCB I2C device type for type 1; derived count/mask"},
    {"record": "PMGR #8 (0x28)",
     "fields": "BIT 'P' 0x3c device bytes 1/6/10/14/15; derived count/mask, type-2 input indices and weights"},
    {"record": "PMGR #9 (0x29, optional)",
     "fields": "BIT 'P' 0x2c policy rows (types 0x0a/0x04), 0x4c relationships and 0x44 empty table; derived masks"},
    {"record": "THERM 0x22",
     "fields": "BIT 'P' 0x14 device row type and device count"},
    {"record": "THERM 0x23",
     "fields": "BIT 'P' 0x48 channel presence mask, device-channel type, byte 1, provider and 4-bit sensor index"},
]

RUNTIME_UNKNOWN = [
    {"record": "PMGR #8 (0x28)",
     "fields": "+0x0c, +0x12, +0x14 (with +0x18/+0x1c derived)",
     "reason": "Seven Pmgr runtime fields (+0xdd9/+0xdda/+0xdde/+0xe00/+0xde0/+0xde4); no P100 writer or capture was found. The builder emits unverified V100 reference values 2/100/1 at +0x0c/+0x12/+0x14, not proven P100 defaults."},
    {"record": "PMGR #7 (0x27)",
     "fields": "+0x10, 0x1000, 0xa00007ef, type-2 ambiguous bytes",
     "reason": "0x10 is the V100 clock-domain-0x17 reference, not a proven P100 constant; 0x1000/0xa00007ef remain unresolved format/ABI values."},
    {"record": "PMGR #5 (0x2a)",
     "fields": "+0x8 = 0xc28",
     "reason": "The constant occurs in unrelated RM code; its PMGR consumer and source are unresolved."},
    {"record": "PMGR #6 (0x26)",
     "fields": "type-1 device mapping",
     "reason": "A P100 P[0x40] type-1 mapping is not established; the two reference images contain types 5/5/3."},
    {"record": "PMGR #9 (0x29, optional)",
     "fields": "policy values and relations",
     "reason": "VBIOS-derived structure is applied, but P100 runtime policy values were not captured."},
    {"record": "THERM 0x22/0x23",
     "fields": "scale, clamp, apply, min/max and extended device-row bytes",
     "reason": "These come from the runtime Therm HAL, not from the 3-byte/5-byte VBIOS rows; they stay zero-filled."},
    {"record": "THERM 0x24",
     "fields": "entire class (0x1250 bytes)",
     "reason": "No VBIOS-derived table, header or GP100 field mapping exists; serialization is refused."},
]

MISSING_REFERENCE_DATA = [
    "No captured GP100 stock PMU super-surface for PMGR #5-#9 or THERM 0x22/0x23, so no record is byte-for-byte compared with a real stock payload by the package itself.",
    "No capture of the P100 runtime Pmgr object fields consumed by #8 (+0xdd9..+0xe04); no initializer was found in 580.178.04.",
    "No reference for THERM class 0x24, THERM function-3 arming or the function 6/0x0a/0x04 control effects.",
    "No evidence that these SET records establish autonomous thermal or power protection; PMU/PMGR coupling and PMU/fuse I2C ownership remain.",
    "Only one owner image family exists for 86.00.3A.00.03 (two identical reads); the only available 86.00.4D.00.01 is a PNY image, not dcr000's own dump.",
    "A local stock-member comparison can show equality or offsets for the supplied members, but it adds no runtime, thermal or power qualification.",
]

LIMITATIONS = [
    "Offline software only: no GPU, BAR, PMU, I2C, kernel module, firmware or network access.",
    "Record hashes prove reproducible tool output, not stock equivalence.",
    "Documented [O]/[A] constants and runtime-derived fields remain unverified.",
    "The version allowlist is exact; other versions are refused even if a quick structural parse succeeds.",
    "A supported version whose image SHA256 is not a reference dump is processed only with --accept-unverified-image and stays version+structure-only.",
    "Outputs are not stock-equivalent and not submission-ready.",
    "Offline serializer checks and local member comparisons do not prove physical operation, thermal protection or power protection.",
]

NONCLAIMS = [
    "Not a physical qualification and not evidence of a working GPU runtime.",
    "Not a cold-POST or devinit implementation for upstream issue #488; it only reconstructs VBIOS-derived records.",
    "Not a PMU payload ready to send.",
    "Not proof of autonomous slowdown, shutdown or power-limit enforcement.",
    "A stock-member comparison is local structural evidence only; it does not qualify the board, firmware or protection behaviour.",
]

MEMBER_MAP_SCHEMA = "gp100-stock-member-map/v1"
COMPARISON_SCHEMA = "gp100-stock-member-comparison/v1"

# Only the PMGR #8 bytes that are known to be runtime-derived are labelled.
# They are reported separately but are never subtracted from the exact-match
# decision: exact_match stays false whenever any byte differs.
UNKNOWN_RUNTIME_RANGES = {
    "pmgr-28.bin": [
        {"start": 0x0C, "end": 0x0F,
         "label": "Pmgr runtime header (+0xdd9/+0xdda/+0xddc/+0xdde)"},
        {"start": 0x12, "end": 0x13,
         "label": "Pmgr runtime header (+0xe00)"},
        {"start": 0x14, "end": 0x17,
         "label": "Pmgr runtime header (+0xde0/+0xde4)"},
    ],
}

# Runtime/format fields that have no proven VBIOS source. They are listed for
# interpretation but are not excluded from the differing-byte count.
UNRESOLVED_RECORD_NOTES = {
    "pmgr-2a.bin": "0xc28 in each row is an unexplained constant; any difference is reported as unexplained.",
    "pmgr-27.bin": "0x10 (clock-domain 0x17 reference) and 0x1000/0xa00007ef are unresolved; not masked.",
    "pmgr-29.bin": "Runtime policy values/relations are unverified; not masked.",
    "therm-22.bin": "Runtime Therm HAL fields are zero-filled; differences are reported as unexplained.",
    "therm-23.bin": "Runtime Therm HAL scale/clamp/apply/min-max are zero-filled; differences are reported as unexplained.",
}


class PackageError(ValueError):
    pass


def _sha(data: bytes) -> str:
    return pmgr.sha256(data)


def _file_sha(path: Path) -> str:
    return _sha(path.read_bytes())


def _read_rom(path: Path) -> bytes:
    if not path.is_file():
        raise PackageError(f"VBIOS path is not a regular file: {path}")
    with path.open("rb") as fh:
        data = fh.read(MAX_ROM_BYTES + 1)
    if not data:
        raise PackageError("VBIOS is empty")
    if len(data) > MAX_ROM_BYTES:
        raise PackageError(
            f"VBIOS is larger than the {MAX_ROM_BYTES}-byte safety limit")
    return data


def read_version(rom: bytes) -> str:
    """Return the single VBIOS version string, or refuse the input."""
    found = [m.group(1).decode("ascii").upper() for m in VERSION_RE.finditer(rom)]
    if not found:
        raise PackageError(
            "no 'Version 86.00.XX.XX.XX' string found; refusing unknown input")
    if len(found) != 1:
        raise PackageError(
            f"expected exactly one VBIOS version marker, found {len(found)}")
    return found[0]


def identify(rom: bytes, filename: str = "<memory>") -> dict:
    version = read_version(rom)
    digest = _sha(rom)
    ref = REFERENCE_IMAGES.get(digest)
    if ref is not None and ref["version"] != version:
        raise PackageError(
            f"image SHA256 matches the {ref['version']} reference but the "
            f"VBIOS reports {version}; refusing inconsistent input")
    return {
        "file": Path(filename).name,
        "sha256": digest,
        "size": len(rom),
        "vbios_version": version,
        "supported_version": version in SUPPORTED_VERSIONS,
        "supported_versions": list(SUPPORTED_VERSIONS),
        "reference_image": ref is not None,
        "reference_label": ref["label"] if ref else None,
        "reference_profile": f"{ref['version']}/{digest}" if ref else None,
    }


def _require_supported(info: dict, accept_unverified: bool) -> None:
    version = info["vbios_version"]
    if version not in SUPPORTED_VERSIONS:
        raise PackageError(
            f"unsupported VBIOS version {version}; supported versions are "
            f"{', '.join(SUPPORTED_VERSIONS)}; refusing unknown input")
    if not info["reference_image"] and not accept_unverified:
        raise PackageError(
            f"VBIOS {version} SHA256 {info['sha256']} is not one of the "
            "validated reference images; pass --accept-unverified-image to "
            "build it as version+structure-only, or use an exact reference dump")


def _check_table(rom: bytes, at: int, slot: int, label: str) -> None:
    if at < 0 or at + 4 > len(rom):
        raise PackageError(
            f"required BIT 'P' slot 0x{slot:02x} ({label}) points past the end")
    header, stride, count = rom[at + 1], rom[at + 2], rom[at + 3]
    if header < 4:
        raise PackageError(
            f"required BIT 'P' slot 0x{slot:02x} ({label}) has invalid header size {header}")
    if count and stride == 0:
        raise PackageError(
            f"required BIT 'P' slot 0x{slot:02x} ({label}) has zero stride")
    if at + header + count * stride > len(rom):
        raise PackageError(
            f"required BIT 'P' slot 0x{slot:02x} ({label}) extends past the end")


def _preflight(vb: pmgr.Vbios, rom: bytes, include_policy: bool) -> None:
    slots = dict(PMGR_REQUIRED_SLOTS)
    if include_policy:
        slots.update(PMGR_POLICY_SLOTS)
    for slot, label in slots.items():
        at = vb.table(slot)
        if at is None:
            raise PackageError(
                f"required BIT 'P' slot 0x{slot:02x} ({label}) is missing; "
                "refusing an incomplete or unknown VBIOS layout")
        _check_table(rom, at, slot, label)
    for slot, label in THERM_REQUIRED_SLOTS.items():
        at = vb.table(slot)
        if at is None:
            raise PackageError(
                f"required BIT 'P' slot 0x{slot:02x} ({label}) is missing; "
                "refusing an incomplete or unknown VBIOS layout")
    # The THERM reader validates the exact 0x14/0x48 table headers and ranges.
    therm.read_devices(rom, vb)
    therm.read_channels(rom, vb)


def _record_entry(family: str, cid: int, blob: bytes, ref: dict | None) -> dict:
    if family == "pmgr":
        group = next(g for g in pmgr.ALL_GROUPS if g["class"] == cid)
        filename = f"pmgr-{cid:02x}.bin"
        unit = "0x18"
        stock = group["stock"]
        surface = f"0x{group['surface']:08x}"
        header = pmgr.header_info(blob)
        provenance = pmgr.PROVENANCE[cid]
    else:
        filename = f"therm-{cid:02x}.bin"
        unit = "0x14"
        stock = 25 if cid == 0x22 else 26
        surface = "0x3c4b0" if cid == 0x22 else "0x394b0"
        header = {
            "type": blob[0],
            "byte1": blob[1],
            "class": blob[2],
            "slots": blob[4],
            "mask_hex": (
                blob[8:8 + (therm.CHANNEL_SLOTS + 7) // 8].hex()
                if cid == 0x23 else blob[8:12].hex()
            ),
        }
        provenance = therm.PROVENANCE[cid]
    expected = ref["records"].get(filename) if ref else None
    normalized = []
    for p in provenance:
        if isinstance(p, dict):
            normalized.append({"offset": p["offset"], "source": p["source"]})
        else:
            normalized.append({"offset": p[0], "source": p[1]})
    return {
        "artifact": filename,
        "family": family,
        "unit": unit,
        "stock": stock,
        "class": f"0x{cid:02x}",
        "surface_offset": surface,
        "length": len(blob),
        "sha256": _sha(blob),
        "header": header,
        "field_provenance": normalized,
        "reference_sha256": expected,
        "reference_match": (expected == _sha(blob)) if expected else None,
        "stock_equivalent": False,
        "submission_ready": False,
        "runtime_unverified": (["0x0c", "0x12", "0x14"] if cid == 0x28 else []),
    }


def build_records(rom: bytes, *, filename: str = "<memory>",
                  include_policy: bool = False,
                  accept_unverified: bool = False) -> tuple[dict, dict[str, bytes]]:
    """Validate and build every supported record. Returns (report, artifacts)."""
    info = identify(rom, filename)
    _require_supported(info, accept_unverified)
    ref = REFERENCE_IMAGES.get(info["sha256"])

    try:
        vb = pmgr.open_vbios(rom)
    except pmgr.PayloadError as exc:
        raise PackageError(f"VBIOS layout refused: {exc}") from exc
    _preflight(vb, rom, include_policy)

    try:
        pmgr_blobs = pmgr.build(vb, include_policy)
        therm_blobs = therm.build(vb)
    except pmgr.PayloadError as exc:
        raise PackageError(f"serializer refused the input: {exc}") from exc

    artifacts: dict[str, bytes] = {}
    for cid, blob in pmgr_blobs.items():
        if len(blob) != EXPECTED_LENGTHS[cid]:
            raise PackageError(
                f"PMGR class 0x{cid:02x} built {len(blob)} bytes, expected "
                f"{EXPECTED_LENGTHS[cid]}")
        artifacts[f"pmgr-{cid:02x}.bin"] = blob
    for cid, blob in therm_blobs.items():
        if len(blob) != EXPECTED_LENGTHS[cid]:
            raise PackageError(
                f"THERM class 0x{cid:02x} built {len(blob)} bytes, expected "
                f"{EXPECTED_LENGTHS[cid]}")
        artifacts[f"therm-{cid:02x}.bin"] = blob

    if ref is not None:
        for name, expected in ref["records"].items():
            if not include_policy and name == "pmgr-29.bin":
                continue
            got = artifacts.get(name)
            if got is None:
                raise PackageError(f"reference build is missing {name}")
            actual = _sha(got)
            if actual != expected:
                raise PackageError(
                    f"reference record mismatch for {name}: built {actual}, "
                    f"recorded {expected}; refusing to report a reproducible "
                    "reference build")

    records = []
    for g in (pmgr.ALL_GROUPS if include_policy else pmgr.GROUPS):
        records.append(_record_entry("pmgr", g["class"], artifacts[f"pmgr-{g['class']:02x}.bin"], ref))
    for cid in sorted(therm_blobs):
        records.append(_record_entry("therm", cid, artifacts[f"therm-{cid:02x}.bin"], ref))

    status = "reference-image" if ref else "version-only-unverified-image"
    report = {
        "schema": SCHEMA,
        "package_version": PACKAGE_VERSION,
        "tool": {
            "name": "gp100_vbios_offline_package",
            "reused_tools": [
                {"path": "tools/gp100_pmgr_payloads.py",
                 "sha256": _file_sha(_TOOLS / "gp100_pmgr_payloads.py")},
                {"path": "tools/gp100_therm_payloads.py",
                 "sha256": _file_sha(_TOOLS / "gp100_therm_payloads.py")},
            ],
        },
        "input": info,
        "support": {
            "status": status,
            "basis": ("exact reference image SHA256 + supported version + required tables"
                      if ref else
                      "supported version + required tables only; image SHA256 is not a reference"),
            "supported_versions": list(SUPPORTED_VERSIONS),
            "unknown_versions_refused": True,
            "reference_image": ref is not None,
        },
        "options": {
            "include_policy": include_policy,
            "accept_unverified_image": accept_unverified,
        },
        "layout": {
            "image_base": f"0x{vb.image_base:08x}",
            "legacy_size": f"0x{vb.legacy_size:08x}",
            "extended_start": f"0x{vb.extended_start:08x}",
            "bit_offset": f"0x{vb.bit:08x}",
            "p_offset": f"0x{vb.p:08x}",
            "p_length": vb.p_len,
            "dcb_i2c_table": f"0x{vb.dcb_i2c_devices():08x}",
        },
        "records": records,
        "summary": {
            "records": len(records),
            "classes": [r["class"] for r in records],
            "all_reference_matches": (
                all(r["reference_match"] is not False for r in records)
                if ref is not None else None),
            "stock_equivalent": False,
            "submission_ready": False,
            "refused_classes": ["0x24"],
        },
        "proven_fields": PROVEN_FIELDS,
        "runtime_unknown": RUNTIME_UNKNOWN,
        "missing_reference_data": MISSING_REFERENCE_DATA,
        "refused": {
            "therm-24.bin": {
                "unit": "0x14",
                "stock": 27,
                "class": "0x24",
                "surface_offset": "0x3cae0",
                "length": 0x1250,
                "reason": "no VBIOS-derived limit table or GP100 field mapping; refusing to serialize",
            }
        },
        "limitations": LIMITATIONS,
        "nonclaims": NONCLAIMS,
    }
    return report, artifacts


def _validate_out(out: Path, force: bool) -> list[Path]:
    if not out.exists():
        return []
    if not out.is_dir():
        raise PackageError(f"output path is not a directory: {out}")
    entries = list(out.iterdir())
    if not entries:
        return entries
    unknown = sorted(p.name for p in entries if p.name not in PACKAGE_ARTIFACT_NAMES)
    if unknown:
        raise PackageError(
            "output directory contains unrelated entries; refusing to "
            "touch them: " + ", ".join(unknown))
    if not force:
        raise PackageError(
            "output directory is not empty; pass --force to replace "
            "package artifacts")
    unsafe = sorted(p.name for p in entries if not p.is_file())
    if unsafe:
        raise PackageError(
            "output directory contains entries that cannot be replaced "
            "safely: " + ", ".join(unsafe))
    _validate_previous_package(out, entries)
    return entries


def _read_build_report(path: Path) -> dict:
    try:
        report = json.loads(path.read_text(encoding="utf-8"),
                            object_pairs_hook=_reject_duplicate_keys)
    except PackageError:
        raise
    except (OSError, UnicodeDecodeError, ValueError, RecursionError) as exc:
        raise PackageError(f"cannot read report.json: {exc}") from exc
    if not isinstance(report, dict):
        raise PackageError("report.json root must be an object")
    if report.get("schema") != SCHEMA:
        raise PackageError(f"unsupported report schema: {report.get('schema')!r}")
    _validate_report_claims(report)
    return report


def _validate_previous_package(out: Path, entries: list[Path]) -> None:
    """Require a prior package report and matching bytes before --force.

    Canonical stock-member filenames alone never authorize replacement. This
    is an ownership/integrity marker for local outputs, not authentication.
    """
    if "report.json" not in {p.name for p in entries}:
        raise PackageError(
            "--force requires a prior package report; refusing to replace "
            "unidentified members")
    report = _read_build_report(out / "report.json")
    options = report.get("options")
    if not isinstance(options, dict) or type(options.get("include_policy")) is not bool:
        raise PackageError("prior report has no valid policy selection")
    expected = PACKAGE_ARTIFACT_NAMES - {"report.json"}
    if not options["include_policy"]:
        expected = expected - {"pmgr-29.bin"}
    records = report["records"]
    names = [r.get("artifact") for r in records]
    if any(not isinstance(n, str) for n in names) or len(set(names)) != len(names):
        raise PackageError("prior report has invalid or duplicate artifact names")
    if set(names) != expected or {p.name for p in entries} != expected | {"report.json"}:
        raise PackageError("prior report does not account for the existing package")
    for record in records:
        name = record["artifact"]
        cid = int(name.removesuffix(".bin").rsplit("-", 1)[1], 16)
        length = EXPECTED_LENGTHS[cid]
        if type(record.get("length")) is not int or record["length"] != length:
            raise PackageError(f"prior report has an invalid length for {name}")
        try:
            with (out / name).open("rb") as fh:
                data = fh.read(length + 1)
        except OSError as exc:
            raise PackageError(f"cannot check prior artifact {name}: {exc}") from exc
        if len(data) != length or _sha(data) != record["sha256"]:
            raise PackageError(f"prior package artifact does not match its report: {name}")


def _output_lock_path(out: Path) -> Path:
    canonical = Path(pmgr.canonical_path(out))
    key = hashlib.sha256(os.fsencode(canonical)).hexdigest()
    return canonical.parent / f".gp100-build-{key}.lock"


@contextmanager
def _output_directory_lock(out: Path):
    """Refuse overlapping cooperating writers; never steal a stale lock."""
    lock = _output_lock_path(out)
    lock.parent.mkdir(parents=True, exist_ok=True)
    try:
        lock.mkdir()
    except FileExistsError as exc:
        raise PackageError(
            "another build holds this output-directory lock; after confirming "
            f"no build is running, remove a stale lock manually: {lock}") from exc
    try:
        yield
    finally:
        lock.rmdir()


def _rollback_install(out: Path, backup: Path | None,
                      original_names: set[str],
                      install_names: list[str]) -> list[str]:
    """Restore the previous package from whatever actually reached backup.

    The backup directory is the source of truth, so an interruption after an
    ``os.replace`` but before any in-memory bookkeeping is still recovered.
    """
    failures: list[str] = []
    backup_names: set[str] = set()
    if backup is not None:
        try:
            backup_names = {p.name for p in backup.iterdir()}
        except OSError as exc:
            return [f"cannot inspect backup {backup}: {exc}"]
        for name in sorted(backup_names):
            try:
                os.replace(backup / name, out / name)
            except OSError as exc:
                failures.append(f"{name}: {exc}")
        if failures:
            return failures
    for name in sorted(install_names):
        if name in backup_names or name in original_names:
            continue
        dest = out / name
        try:
            if dest.exists() or dest.is_symlink():
                dest.unlink()
        except OSError as exc:
            failures.append(f"{name}: {exc}")
    return failures


def _install_package(out: Path, artifacts: dict[str, bytes], report: dict,
                     force: bool) -> None:
    resolved = Path(pmgr.canonical_path(out))
    with _output_directory_lock(resolved):
        _install_package_locked(resolved, artifacts, report, force)


def _install_package_locked(out: Path, artifacts: dict[str, bytes], report: dict,
                            force: bool) -> None:
    """Stage a complete package, then install it with rollback on failure or
    cancellation. The move order is recorded on disk by the backup directory,
    not only in memory, so a KeyboardInterrupt after a rename is recoverable.
    """
    entries = _validate_out(out, force)
    original_names = {p.name for p in entries}
    install_names = sorted(artifacts) + ["report.json"]
    out.parent.mkdir(parents=True, exist_ok=True)
    stage = Path(tempfile.mkdtemp(prefix=".gp100-stage-", dir=out.parent))
    backup: Path | None = None
    phase = "stage"
    try:
        try:
            for name, data in sorted(artifacts.items()):
                (stage / name).write_bytes(data)
            _write_report(stage, report)
        except OSError as exc:
            raise PackageError(f"cannot stage package output: {exc}") from exc

        try:
            phase = "back up"
            if entries:
                backup = Path(tempfile.mkdtemp(prefix=".gp100-backup-", dir=out.parent))
                for path in entries:
                    os.replace(path, backup / path.name)
            phase = "install"
            out.mkdir(parents=True, exist_ok=True)
            for name in install_names:
                os.replace(stage / name, out / name)
        except BaseException as exc:
            failures = _rollback_install(out, backup, original_names, install_names)
            if failures:
                retained = f"; backup retained at {backup}" if backup else ""
                raise PackageError(
                    f"package replacement was interrupted while trying to "
                    f"{phase}: {exc}; could not restore the previous package: "
                    f"{'; '.join(failures)}{retained}") from exc
            if backup is not None:
                shutil.rmtree(backup, ignore_errors=True)
            if isinstance(exc, OSError):
                raise PackageError(
                    f"cannot {phase} package output: {exc}") from exc
            raise

        if backup is not None:
            shutil.rmtree(backup, ignore_errors=True)
    finally:
        shutil.rmtree(stage, ignore_errors=True)


def _write_report(out: Path, report: dict) -> None:
    text = json.dumps(report, indent=2, sort_keys=False) + "\n"
    with (out / "report.json").open("w", encoding="utf-8", newline="\n") as fh:
        fh.write(text)


def _write_json(path: Path, data: dict) -> None:
    """Publish JSON by replacing a temp file, never truncating the destination.

    ``os.replace`` swaps the directory entry itself, so a destination that a
    concurrent process redirects to an input is replaced rather than followed.
    """
    path.parent.mkdir(parents=True, exist_ok=True)
    text = json.dumps(data, indent=2, sort_keys=False) + "\n"
    fd, tmp_name = tempfile.mkstemp(
        prefix=f".{path.name}.", suffix=".tmp", dir=path.parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as fh:
            fh.write(text)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp_name, path)
    except BaseException:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def _protect_report_path(report_path: Path,
                         protected: list[tuple[str, Path | None]]) -> None:
    """Refuse a report path that aliases any read input, before writing."""
    try:
        if report_path.exists():
            if report_path.is_dir():
                raise PackageError(
                    f"refusing --report path {report_path}: it is a directory")
            if not report_path.is_file():
                raise PackageError(
                    f"refusing --report path {report_path}: it is not a regular file")
    except OSError as exc:
        raise PackageError(f"cannot inspect --report path {report_path}: {exc}") from exc
    for label, path in protected:
        if path is None:
            continue
        if pmgr.same_path(report_path, path):
            raise PackageError(
                f"refusing --report path {report_path}: it aliases the {label} "
                f"({path})")


def _protect_build_paths(out: Path, rom_path: Path) -> None:
    """Refuse build destinations that alias the input VBIOS."""
    for name in sorted(PACKAGE_ARTIFACT_NAMES):
        dest = out / name
        if pmgr.same_path(dest, rom_path):
            raise PackageError(
                f"refusing build destination {dest}: it aliases the input VBIOS "
                f"({rom_path})")


def _reject_duplicate_keys(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise PackageError(f"duplicate JSON key {key!r}")
        result[key] = value
    return result


def _parse_int(value, field: str) -> int:
    if isinstance(value, bool) or not isinstance(value, (int, str)):
        raise PackageError(f"{field} must be an integer or a 0x-prefixed string")
    try:
        parsed = int(value, 0) if isinstance(value, str) else int(value)
    except ValueError as exc:
        raise PackageError(f"{field} is not a valid integer: {value!r}") from exc
    if parsed < 0:
        raise PackageError(f"{field} must be non-negative")
    return parsed


def _member_map(members_dir: Path, manifest_path: Path | None,
                expected_names: set[str],
                allowed_extra: set[str] | None = None) -> dict[str, dict]:
    """Resolve canonical artifact names to local member files.

    Default mapping: <members_dir>/<canonical artifact>.bin.
    Optional manifest: {"schema": MEMBER_MAP_SCHEMA, "members": {name: {...}}}.
    A manifest entry may add "offset" and "length" to extract a group from a
    larger local container. No container format is assumed or parsed.
    """
    if not members_dir.is_dir():
        raise PackageError(f"members directory does not exist: {members_dir}")
    all_names = set(expected_names) | (allowed_extra or set())
    if manifest_path is None:
        return {
            name: {
                "path": members_dir / name,
                "offset": None,
                "length": None,
                "source_file": name,
            }
            for name in sorted(all_names)
        }

    if manifest_path.exists() and not manifest_path.is_file():
        raise PackageError(
            f"members manifest is not a regular file: {manifest_path}")
    try:
        doc = json.loads(manifest_path.read_text(encoding="utf-8"),
                         object_pairs_hook=_reject_duplicate_keys)
    except PackageError:
        raise
    except (OSError, UnicodeDecodeError, ValueError, RecursionError) as exc:
        raise PackageError(f"cannot read members manifest: {exc}") from exc
    if not isinstance(doc, dict) or doc.get("schema") != MEMBER_MAP_SCHEMA:
        raise PackageError(f"members manifest schema must be {MEMBER_MAP_SCHEMA!r}")
    members = doc.get("members")
    if not isinstance(members, dict):
        raise PackageError("members manifest has no 'members' object")
    unknown = sorted(set(members) - expected_names - (allowed_extra or set()))
    if unknown:
        raise PackageError(
            "members manifest contains unknown canonical names: " + ", ".join(unknown))

    resolved: dict[str, dict] = {}
    for name, spec in members.items():
        if name not in all_names:
            continue
        if not isinstance(spec, dict):
            raise PackageError(f"manifest entry {name!r} must be an object")
        filename = spec.get("file")
        if not isinstance(filename, str) or not filename:
            raise PackageError(f"manifest entry {name!r} needs a non-empty 'file'")
        if "\x00" in filename:
            raise PackageError(
                f"manifest entry {name!r} has a NUL in its 'file' path")
        path = Path(filename)
        if not path.is_absolute():
            path = members_dir / path
        has_offset = "offset" in spec
        has_length = "length" in spec
        if has_offset != has_length:
            raise PackageError(
                f"manifest entry {name!r} must give both 'offset' and 'length' or neither")
        if has_offset:
            offset = _parse_int(spec["offset"], f"{name}.offset")
            length = _parse_int(spec["length"], f"{name}.length")
        else:
            offset = length = None
        resolved[name] = {
            "path": path,
            "offset": offset,
            "length": length,
            "source_file": path.name,
        }
    # A manifest may enumerate only the members that exist. Unlisted expected
    # records are reported as missing rather than silently falling back.
    for name in expected_names - set(resolved):
        resolved[name] = {
            "path": None,
            "offset": None,
            "length": None,
            "source_file": None,
        }
    return resolved


def _read_member(spec: dict, expected_length: int) -> tuple[bytes | None, int | None, str | None]:
    path = spec.get("path")
    if path is None:
        return None, None, None
    if not path.exists():
        return None, None, None
    if not path.is_file():
        raise PackageError(f"member path is not a regular file: {path}")
    offset = spec.get("offset")
    digest = hashlib.sha256()
    data: bytearray | None = bytearray()
    try:
        with path.open("rb") as fh:
            if offset is None:
                # Whole-file mappings include bytes appended before/during the
                # read. Do not turn a stale stat-sized prefix into an exact match.
                length = 0
                while True:
                    chunk = fh.read(1024 * 1024)
                    if not chunk:
                        break
                    length += len(chunk)
                    digest.update(chunk)
                    if data is not None:
                        if length > expected_length:
                            data = None
                        else:
                            data.extend(chunk)
            else:
                length = spec["length"]
                size = os.fstat(fh.fileno()).st_size
                if offset > size or length > size - offset:
                    raise PackageError(
                        f"member extraction past end of {path.name}: "
                        f"need {length:#x} bytes at {offset:#x}, have {size:#x}")
                if length != expected_length:
                    data = None
                fh.seek(offset)
                remaining = length
                while remaining:
                    chunk = fh.read(min(remaining, 1024 * 1024))
                    if not chunk:
                        raise PackageError(
                            f"member extraction past end of {path.name}: "
                            f"short read with {remaining:#x} bytes remaining")
                    digest.update(chunk)
                    if data is not None:
                        data.extend(chunk)
                    remaining -= len(chunk)
    except OSError as exc:
        raise PackageError(f"cannot read member {path.name}: {exc}") from exc
    return (bytes(data) if data is not None and length == expected_length else None), length, digest.hexdigest()


def _ranges(offsets: list[int]) -> list[dict]:
    ranges: list[list[int]] = []
    for i in offsets:
        if not ranges or i != ranges[-1][1] + 1:
            ranges.append([i, i])
        else:
            ranges[-1][1] = i
    return [
        {"start": f"0x{start:04x}", "end": f"0x{end:04x}", "length": end - start + 1}
        for start, end in ranges
    ]


def _first_differences(want: bytes, got: bytes, offsets: list[int],
                       include_bytes: bool) -> list[dict]:
    if not include_bytes:
        return []
    return [
        {"offset": f"0x{i:04x}", "built": f"0x{want[i]:02x}", "stock": f"0x{got[i]:02x}"}
        for i in offsets[:24]
    ]


def _classify_offsets(offsets: list[int], ranges: list[dict]) -> tuple[list[int], list[int]]:
    known, unknown = [], []
    for i in offsets:
        if any(r["start"] <= i <= r["end"] for r in ranges):
            known.append(i)
        else:
            unknown.append(i)
    return known, unknown


def _compare_one(record: dict, built: bytes, stock: bytes | None,
                 mapping: dict, include_bytes: bool,
                 pmgr_result: dict | None = None,
                 stock_length: int | None = None,
                 stock_sha: str | None = None) -> dict:
    artifact = record["artifact"]
    expected_length = len(built)
    runtime_ranges = UNKNOWN_RUNTIME_RANGES.get(artifact, [])
    runtime_labels = [
        {"start": f"0x{r['start']:04x}", "end": f"0x{r['end']:04x}",
         "label": r["label"]}
        for r in runtime_ranges
    ]

    if stock_length is None:
        return {
            "artifact": artifact,
            "family": record["family"],
            "unit": record["unit"],
            "stock": record["stock"],
            "class": record["class"],
            "expected_length": expected_length,
            "input": None,
            "status": "missing",
            "different_bytes": None,
            "ranges": [],
            "first_differences": [],
            "runtime_unknown_ranges": runtime_labels,
            "runtime_unknown_differences": None,
            "unexplained_differences": None,
            "runtime_unknown_only": False,
            "exact_match": False,
            "note": "member file is missing; no comparison was attempted",
        }

    input_info = {
        "file": mapping["source_file"],
        "sha256": stock_sha,
        "length": stock_length,
    }
    if mapping.get("offset") is not None:
        input_info["source_offset"] = f"0x{mapping['offset']:x}"
        input_info["mapped_length"] = mapping["length"]

    if stock is None or stock_length != expected_length:
        note = f"expected {expected_length} bytes, got {stock_length}; no byte comparison"
        return {
            "artifact": artifact,
            "family": record["family"],
            "unit": record["unit"],
            "stock": record["stock"],
            "class": record["class"],
            "expected_length": expected_length,
            "input": input_info,
            "status": "length_mismatch",
            "different_bytes": None,
            "ranges": [],
            "first_differences": [],
            "runtime_unknown_ranges": runtime_labels,
            "runtime_unknown_differences": None,
            "unexplained_differences": None,
            "runtime_unknown_only": False,
            "exact_match": False,
            "note": note,
        }

    offsets = [i for i, (a, b) in enumerate(zip(built, stock)) if a != b]
    if pmgr_result is not None and not pmgr_result.get("missing") \
            and pmgr_result.get("different_bytes") is not None:
        ranges = []
        for r in pmgr_result["ranges"]:
            start = int(r["start"], 16)
            end = int(r["end"], 16)
            ranges.append({"start": r["start"], "end": r["end"],
                           "length": end - start + 1})
    else:
        ranges = _ranges(offsets)

    known, unknown = _classify_offsets(offsets, runtime_ranges)
    exact = len(offsets) == 0
    status = "identical" if exact else "different"
    return {
        "artifact": artifact,
        "family": record["family"],
        "unit": record["unit"],
        "stock": record["stock"],
        "class": record["class"],
        "expected_length": expected_length,
        "input": input_info,
        "status": status,
        "different_bytes": len(offsets),
        "ranges": ranges,
        "first_differences": _first_differences(built, stock, offsets, include_bytes),
        "runtime_unknown_ranges": runtime_labels,
        "runtime_unknown_differences": len(known),
        "unexplained_differences": len(unknown),
        "runtime_unknown_only": bool(offsets) and len(unknown) == 0,
        "exact_match": exact,
        "note": UNRESOLVED_RECORD_NOTES.get(artifact, ""),
    }


def _comparison_report(rom_info: dict, package_report: dict, member_info: dict,
                       records: list[dict], include_policy: bool,
                       include_bytes: bool, manifest_used: bool) -> dict:
    identical = sum(1 for r in records if r["status"] == "identical")
    different = sum(1 for r in records if r["status"] == "different")
    missing = sum(1 for r in records if r["status"] == "missing")
    wrong_length = sum(1 for r in records if r["status"] == "length_mismatch")
    all_exact = identical == len(records)
    with_unknown = [r["artifact"] for r in records
                    if (r["runtime_unknown_differences"] or 0) > 0]
    with_unexplained = [r["artifact"] for r in records
                        if (r["unexplained_differences"] or 0) > 0]
    return {
        "schema": COMPARISON_SCHEMA,
        "package_version": PACKAGE_VERSION,
        "input": rom_info,
        "support": package_report["support"],
        "options": {
            "include_policy": include_policy,
            "include_bytes": include_bytes,
            "members_manifest": manifest_used,
        },
        "members": member_info,
        "records": records,
        "summary": {
            "records": len(records),
            "identical": identical,
            "different": different,
            "missing": missing,
            "length_mismatch": wrong_length,
            "all_exact_match": all_exact,
            "records_with_runtime_unknown_differences": with_unknown,
            "records_with_unexplained_differences": with_unexplained,
            "claim": ("exact byte match for all supplied members"
                      if all_exact else "NOT an exact match for all supplied members"),
        },
        "unknown_field_policy": (
            "PMGR #8 runtime ranges are labelled separately but are never "
            "subtracted from the differing-byte count. exact_match is true only "
            "when every compared byte is equal."
        ),
        "limitations": [
            "The comparison is limited to the local member files supplied by the caller.",
            "A matching member is local structural evidence only; it is not stock equivalence for unsupplied records, physical operation, thermal protection or power protection.",
            "No member bytes are included in this report unless --include-bytes was explicitly used; ranges and offsets are always included.",
            "The 86.00.4D.00.01 reference image in the package is a PNY dump; dcr000's own image may differ and is reported as reference or version-only accordingly.",
        ],
        "nonclaims": package_report["nonclaims"] + [
            "A local member comparison does not qualify the board or firmware.",
        ],
    }


def cmd_compare(args) -> int:
    rom = _read_rom(Path(args.vbios))
    package_report, artifacts = build_records(
        rom, filename=args.vbios, include_policy=args.policy,
        accept_unverified=args.accept_unverified_image)
    record_by_name = {r["artifact"]: r for r in package_report["records"]}
    expected_names = set(artifacts)
    mapping = _member_map(Path(args.members), Path(args.members_manifest)
                          if args.members_manifest else None, expected_names,
                          allowed_extra={"pmgr-29.bin"} if not args.policy else set())
    report_path = Path(args.report) if args.report else None
    if report_path is not None:
        protected: list[tuple[str, Path | None]] = [
            ("VBIOS input", Path(args.vbios)),
        ]
        if args.members_manifest:
            protected.append(("member manifest", Path(args.members_manifest)))
        for name, spec in mapping.items():
            if spec.get("path") is not None:
                protected.append((f"member/container input for {name}", spec["path"]))
        _protect_report_path(report_path, protected)

    records = []
    member_info = {}
    stock_by_name = {}
    for name in sorted(expected_names):
        spec = mapping[name]
        stock, stock_length, stock_sha = _read_member(spec, len(artifacts[name]))
        stock_by_name[name] = stock
        member_info[name] = {
            "file": spec["source_file"],
            "sha256": stock_sha,
            "length": stock_length,
            "source_offset": (f"0x{spec['offset']:x}"
                              if spec.get("offset") is not None else None),
        }

    # Reuse the reviewed PMGR comparison for the complete PMGR group set.
    built_by_class = {}
    stock_by_class = {}
    for name, record in record_by_name.items():
        if record["family"] != "pmgr":
            continue
        cid = int(record["class"], 16)
        built_by_class[cid] = artifacts[name]
        stock = stock_by_name[name]
        if stock is not None and len(stock) == len(artifacts[name]):
            stock_by_class[cid] = stock
    pmgr_results = {}
    if built_by_class:
        for row in pmgr.compare_blobs(None, built_by_class, stock_by_class,
                                      include_policy=args.policy):
            pmgr_results[int(row["class"], 16)] = row

    for name in sorted(expected_names):
        record = record_by_name[name]
        cid = int(record["class"], 16)
        records.append(_compare_one(record, artifacts[name],
                                    stock_by_name[name], mapping[name],
                                    args.include_bytes, pmgr_results.get(cid),
                                    member_info[name]["length"],
                                    member_info[name]["sha256"]))
    result = _comparison_report(package_report["input"], package_report, member_info,
                                records, args.policy, args.include_bytes,
                                bool(args.members_manifest))

    if report_path is not None:
        _write_json(report_path, result)
    if args.json:
        print(json.dumps(result, indent=2))
    else:
        print(f"compare: {package_report['input']['vbios_version']} "
              f"({package_report['support']['status']})")
        for row in records:
            label = f"#{row['stock']} {row['class']} {row['artifact']}"
            if row["status"] == "identical":
                print(f"  {label}: identical ({row['expected_length']} bytes)")
            elif row["status"] == "missing":
                print(f"  {label}: missing")
            elif row["status"] == "length_mismatch":
                print(f"  {label}: length mismatch; expected {row['expected_length']}, "
                      f"got {row['input']['length']}")
            else:
                noun = "byte" if row["different_bytes"] == 1 else "bytes"
                print(f"  {label}: {row['different_bytes']} {noun} differ "
                      f"(runtime-unknown: {row['runtime_unknown_differences']}, "
                      f"unexplained: {row['unexplained_differences']})")
                for r in row["ranges"]:
                    rnoun = "byte" if r["length"] == 1 else "bytes"
                    print(f"    {r['start']}..{r['end']} ({r['length']} {rnoun})")
        summary = result["summary"]
        print(f"  summary: {summary['identical']} identical, "
              f"{summary['different']} different, {summary['missing']} missing, "
              f"{summary['length_mismatch']} length mismatch; {summary['claim']}")
        if report_path is not None:
            print(f"  report: {report_path.name}")
    return 0 if result["summary"]["all_exact_match"] else 1


def cmd_identify(args) -> int:
    rom = _read_rom(Path(args.vbios))
    info = identify(rom, args.vbios)
    print(json.dumps(info, indent=2))
    return 0 if info["supported_version"] else 2


def cmd_build(args) -> int:
    rom = _read_rom(Path(args.vbios))
    report, artifacts = build_records(
        rom, filename=args.vbios, include_policy=args.policy,
        accept_unverified=args.accept_unverified_image)
    out = Path(args.out)
    _protect_build_paths(out, Path(args.vbios))
    _install_package(out, artifacts, report, args.force)
    print(f"input: {report['input']['vbios_version']} "
          f"sha256 {report['input']['sha256']} ({report['support']['status']})")
    for record in report["records"]:
        print(f"  {record['artifact']}: {record['length']} bytes "
              f"sha256 {record['sha256']}")
    print("  therm-24.bin: refused (no VBIOS-derived class 0x24 mapping)")
    print(f"wrote {len(artifacts)} records and report.json to {out}")
    print("NOT stock-equivalent, NOT submission-ready, NOT a physical qualification.")
    return 0


def _report_diffs(expected, actual, path: str = "") -> list[str]:
    """Return human-readable JSON-path differences between rebuilt and stored."""
    where = path or "<root>"
    if type(expected) is not type(actual):
        return [f"{where}: expected {type(expected).__name__}, got {type(actual).__name__}"]
    if isinstance(expected, dict):
        diffs = []
        for key in sorted(set(expected) | set(actual)):
            child = f"{path}.{key}" if path else key
            if key not in expected:
                diffs.append(f"{child}: unexpected key")
            elif key not in actual:
                diffs.append(f"{child}: missing key")
            else:
                diffs.extend(_report_diffs(expected[key], actual[key], child))
        return diffs
    if isinstance(expected, list):
        if len(expected) != len(actual):
            return [f"{where}: expected {len(expected)} items, got {len(actual)}"]
        diffs = []
        for i, (a, b) in enumerate(zip(expected, actual)):
            diffs.extend(_report_diffs(a, b, f"{path}[{i}]"))
        return diffs
    if expected != actual:
        return [f"{where}: expected {expected!r}, got {actual!r}"]
    return []


_HEX64_RE = re.compile(r"^[0-9a-f]{64}$")


def _generation_snapshot(out: Path) -> dict[str, tuple[int, int, int, int]]:
    """Read-only identity of every package entry for one-generation checks."""
    entries: dict[str, tuple[int, int, int, int]] = {}
    for path in sorted(out.iterdir()):
        try:
            st = path.stat()
        except OSError as exc:
            raise PackageError(f"cannot inspect package entry {path}: {exc}") from exc
        entries[path.name] = (st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns)
    return entries


def _generation_changes(before: dict, after: dict) -> list[str]:
    return sorted(
        (set(before) ^ set(after))
        | {name for name in set(before) & set(after) if before[name] != after[name]})


def _validate_report_claims(report: dict) -> None:
    if not isinstance(report, dict):
        raise PackageError("report.json root must be an object")
    summary = report.get("summary")
    if not isinstance(summary, dict):
        raise PackageError("report.json summary must be an object")
    if summary.get("stock_equivalent") is not False:
        raise PackageError("report.json summary.stock_equivalent must be false")
    if summary.get("submission_ready") is not False:
        raise PackageError("report.json summary.submission_ready must be false")
    records = report.get("records")
    if not isinstance(records, list) or not records:
        raise PackageError("report.json records must be a non-empty list")
    for i, record in enumerate(records):
        if not isinstance(record, dict):
            raise PackageError(f"report.json records[{i}] must be an object")
        if record.get("stock_equivalent") is not False:
            raise PackageError(f"records[{i}].stock_equivalent must be false")
        if record.get("submission_ready") is not False:
            raise PackageError(f"records[{i}].submission_ready must be false")
        if not isinstance(record.get("sha256"), str) or not _HEX64_RE.match(record["sha256"]):
            raise PackageError(f"records[{i}].sha256 must be a 64-hex digest")
        if not isinstance(record.get("field_provenance"), list):
            raise PackageError(f"records[{i}].field_provenance must be a list")
    input_block = report.get("input")
    if not isinstance(input_block, dict):
        raise PackageError("report.json input must be an object")
    value = input_block.get("sha256")
    if not isinstance(value, str) or not _HEX64_RE.match(value):
        raise PackageError("input.sha256 must be a 64-hex digest")
    for key in ("proven_fields", "runtime_unknown", "missing_reference_data",
                "limitations", "nonclaims"):
        if not isinstance(report.get(key), list):
            raise PackageError(f"report.json {key} must be a list")


def cmd_verify(args) -> int:
    out = Path(args.out)
    report_path = out / "report.json"
    if not report_path.is_file():
        raise PackageError(f"missing {report_path}")
    # Read-only generation guard: a cooperating build must not overlap verify,
    # and PASS below must describe exactly the package generation seen here.
    lock = _output_lock_path(out)
    if lock.exists():
        raise PackageError(
            f"another build holds this output-directory lock; verify refused: {lock}")
    before = _generation_snapshot(out)
    old = _read_build_report(report_path)
    options = old.get("options")
    if not isinstance(options, dict):
        raise PackageError("report.json has no valid options block")
    include_policy = options.get("include_policy")
    accept = options.get("accept_unverified_image")
    if not isinstance(include_policy, bool):
        raise PackageError("report.json options.include_policy must be boolean")
    if not isinstance(accept, bool):
        raise PackageError("report.json options.accept_unverified_image must be boolean")
    support = old.get("support")
    if not isinstance(support, dict):
        raise PackageError("report.json has no valid support block")
    status = support.get("status")
    if not isinstance(status, str) or status not in {
            "reference-image", "version-only-unverified-image"}:
        raise PackageError(f"unknown support status in report.json: {status!r}")
    input_block = old.get("input")
    if not isinstance(input_block, dict) or not isinstance(input_block.get("sha256"), str):
        raise PackageError("report.json has no valid input block")
    file_label = input_block.get("file")
    if not isinstance(file_label, str) or not file_label:
        raise PackageError("report.json input.file must be a non-empty string")

    rom = _read_rom(Path(args.vbios))
    if _sha(rom) != input_block["sha256"]:
        raise PackageError("input VBIOS SHA256 does not match report.json")
    report, artifacts = build_records(
        rom, filename=file_label,
        include_policy=include_policy,
        accept_unverified=accept)
    _validate_report_claims(report)
    diffs = _report_diffs(report, old)
    if diffs:
        raise PackageError(
            "report.json does not match the rebuilt report: " + "; ".join(diffs[:12]))

    expected = set(artifacts) | {"report.json"}
    entries = {p.name for p in out.iterdir()}
    extra = sorted(entries - expected)
    missing = sorted(expected - entries)
    if extra:
        raise PackageError("unexpected files in output directory: " + ", ".join(extra))
    if missing:
        raise PackageError("missing package artifacts: " + ", ".join(missing))
    for name, data in sorted(artifacts.items()):
        path = out / name
        if not path.is_file():
            raise PackageError(f"{name} is not a regular file")
        if path.stat().st_size != len(data):
            raise PackageError(
                f"{name} size mismatch: file {path.stat().st_size}, expected {len(data)}")
        actual = _file_sha(path)
        if actual != _sha(data):
            raise PackageError(
                f"{name} hash mismatch: file {actual}, rebuilt {_sha(data)}")
    if lock.exists():
        raise PackageError(
            f"a cooperating build acquired the output-directory lock during "
            f"verify: {lock}")
    changed = _generation_changes(before, _generation_snapshot(out))
    if changed:
        raise PackageError(
            "package generation changed during verify: " + ", ".join(changed))
    print(f"verify: PASS ({report['input']['vbios_version']}, "
          f"{report['support']['status']}, {len(artifacts)} records)")
    return 0


def _synthetic_vbios(version: str) -> bytes:
    """A tiny code-generated VBIOS that exercises every supported record.

    It is not a real firmware image and contains no vendor data beyond a
    fabricated version string and generic table values.
    """
    if not re.fullmatch(r"86\.00\.[0-9A-F]{2}\.[0-9A-F]{2}\.[0-9A-F]{2}", version):
        raise PackageError("synthetic version must look like 86.00.XX.XX.XX")
    rom = bytearray(0x2000)
    base = 0x200
    rom[base:base + 2] = b"\x55\xaa"
    rom[base + 0x18:base + 0x1A] = (0x40).to_bytes(2, "little")
    rom[base + 0x40:base + 0x44] = b"PCIR"
    rom[base + 0x40 + 16:base + 0x40 + 18] = (0x1000 // 512).to_bytes(2, "little")

    # One BIT 'P' v2 token at 0x300; its data is at image-relative 0x140.
    rom[0x300:0x30C] = bytes([0xFF, 0xB8, ord("B"), ord("I"), ord("T"), 0,
                              0, 0, 12, 6, 1, 0x57])
    rom[0x30C:0x312] = bytes([0x50, 2, 0x00, 0x01, 0x40, 0x01])  # size 0x100, ptr 0x140
    p = base + 0x140

    # DCB -> I2C table with one real device and one 0xff terminator.
    rom[base + 0x36:base + 0x38] = (0x60).to_bytes(2, "little")
    rom[base + 0x60 + 0x12:base + 0x60 + 0x14] = (0x2C0).to_bytes(2, "little")
    rom[0x4C0:0x4C4] = bytes([0x20, 4, 2, 6])
    rom[0x4C4:0x4CA] = bytes([0x4E, 0x40, 0, 0, 0, 0])
    rom[0x4CA:0x4D0] = bytes([0xFF, 0, 0, 0, 0, 0])

    # PMGR tables (image-relative pointers).
    rom[p + 0x28:p + 0x2C] = (0x240).to_bytes(4, "little")  # sensors at 0x440
    rom[p + 0x3C:p + 0x40] = (0x260).to_bytes(4, "little")  # devices at 0x460
    rom[p + 0x40:p + 0x44] = (0x280).to_bytes(4, "little")  # equations at 0x480
    rom[p + 0x6C:p + 0x70] = (0x2A0).to_bytes(4, "little")  # voltage at 0x4a0
    rom[p + 0x2C:p + 0x30] = (0x360).to_bytes(4, "little")  # policy at 0x560
    rom[p + 0x4C:p + 0x50] = (0x400).to_bytes(4, "little")  # policy relations at 0x600
    rom[p + 0x44:p + 0x48] = (0x420).to_bytes(4, "little")  # empty relations at 0x620
    rom[p + 0x14:p + 0x18] = (0x300).to_bytes(4, "little")  # therm devices at 0x500
    rom[p + 0x48:p + 0x4C] = (0x320).to_bytes(4, "little")  # therm channels at 0x520

    # Sensor table: one type-1 INA3221 row, 13-byte stride.
    rom[0x440:0x444] = bytes([0x20, 4, 13, 1])
    e = 0x444
    rom[e] = 1
    rom[e + 1] = 0
    rom[e + 5:e + 11] = bytes([0x00, 0x02, 0x00, 0x02, 0x00, 0x02])
    rom[e + 11:e + 13] = bytes([0x00, 0x01])

    # Device table: one type-1 row, 16-byte stride.
    rom[0x460:0x464] = bytes([0x20, 4, 16, 1])
    e = 0x464
    rom[e] = 1
    rom[e + 1] = 0x4E
    rom[e + 6:e + 8] = (0x40).to_bytes(2, "little")
    rom[e + 10] = 0x02
    rom[e + 14] = 0x00
    rom[e + 15] = 0x01

    # Equation table: one type-5 row, 25-byte stride.
    rom[0x480:0x484] = bytes([0x10, 4, 25, 1])
    e = 0x484
    rom[e] = 5
    rom[e + 1:e + 5] = bytes([1, 2, 3, 4])
    rom[e + 5:e + 25] = bytes(range(20))

    # Voltage table: device 0 maximum uV at header+12.
    rom[0x4A0:0x4A4] = bytes([0x10, 4, 24, 1])
    rom[0x4A0 + 4 + 12:0x4A0 + 4 + 16] = (1_048_576).to_bytes(4, "little")

    # THERM device table: header 10 04 03, one row.
    rom[0x500:0x504] = bytes([0x10, 4, 3, 1])
    rom[0x504:0x507] = bytes([1, 0, 0])
    # THERM channel table: header 10 09 05, two rows.
    rom[0x520:0x524] = bytes([0x10, 9, 5, 2])
    rom[0x529:0x52E] = bytes([1, 0, 0, 0, 0xC1])
    rom[0x52E:0x533] = bytes([1, 0, 1, 1, 1])

    # Optional PMGR #9 policy table: one type-0x0a row, 42-byte stride.
    rom[0x560:0x564] = bytes([0x20, 38, 42, 1])
    v = 0x560 + 38
    rom[v] = 0x0A
    rom[v + 1] = 1
    rom[v + 2:v + 14] = bytes(range(1, 13))
    rom[v + 15:v + 18] = bytes([2, 3, 4])
    rom[v + 18] = 5
    rom[v + 21] = 6
    rom[v + 34] = 0
    rom[v + 41] = 1
    # Policy relationships and an empty relation table.
    rom[0x600:0x604] = bytes([0x20, 4, 5, 1])
    rom[0x604] = 0
    rom[0x605:0x607] = (2).to_bytes(2, "little")
    rom[0x620:0x624] = bytes([0x20, 4, 0, 0])

    marker = b"Version " + version.encode("ascii") + b" \r\n\x00"
    rom[0xAE0:0xAE0 + len(marker)] = marker
    return bytes(rom)


def cmd_selftest(args) -> int:
    good = _synthetic_vbios("86.00.41.00.06")
    try:
        build_records(good)
    except PackageError as exc:
        if "not one of the validated reference images" not in str(exc):
            raise
    else:
        raise PackageError("selftest: synthetic image should require the explicit opt-in")
    report, artifacts = build_records(good, accept_unverified=True)
    if len(artifacts) != 6 or len(report["records"]) != 6:
        raise PackageError("selftest: expected six records")
    if report["support"]["status"] != "version-only-unverified-image":
        raise PackageError("selftest: wrong support status")
    for supported in ("86.00.41.00.06", "86.00.4D.00.01"):
        r, a = build_records(_synthetic_vbios(supported), accept_unverified=True)
        if len(a) != 6 or r["input"]["vbios_version"] != supported:
            raise PackageError(f"selftest: {supported} did not build six records")

    for bad_version in ("86.00.41.00.07", "86.00.4D.00.02"):
        bad = _synthetic_vbios(bad_version)
        try:
            build_records(bad, accept_unverified=True)
        except PackageError as exc:
            if "unsupported VBIOS version" not in str(exc):
                raise
        else:
            raise PackageError(f"selftest: {bad_version} should be refused")

    corrupt = bytearray(good)
    corrupt[0x340 + 0x40:0x340 + 0x44] = (0x600).to_bytes(4, "little")
    try:
        build_records(bytes(corrupt), accept_unverified=True)
    except PackageError:
        pass
    else:
        raise PackageError("selftest: corrupt table pointer should be refused")

    print("selftest: PASS")
    print("  synthetic supported version builds six records; unknown version and corrupt table are refused")
    print("  no GPU, PMU, network or firmware access")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)

    identify_p = sub.add_parser("identify", help="classify a VBIOS without writing")
    identify_p.add_argument("--vbios", required=True)

    build_p = sub.add_parser("build", help="validate and write records plus report.json")
    build_p.add_argument("--vbios", required=True)
    build_p.add_argument("--out", required=True)
    build_p.add_argument("--policy", action="store_true",
                         help="also emit the optional PMGR #9 policy record")
    build_p.add_argument("--accept-unverified-image", action="store_true",
                         help="allow a supported version whose SHA256 is not a reference dump")
    build_p.add_argument("--force", action="store_true",
                         help="replace existing package artifacts in a non-empty output directory")

    verify_p = sub.add_parser("verify", help="recompute and compare an existing package")
    verify_p.add_argument("--vbios", required=True)
    verify_p.add_argument("--out", required=True)

    compare_p = sub.add_parser(
        "compare", help="compare built records with locally supplied stock members")
    compare_p.add_argument("--vbios", required=True)
    compare_p.add_argument("--members", required=True,
                           help="directory containing canonical member files")
    compare_p.add_argument("--members-manifest",
                           help="optional JSON mapping canonical names to local files/offsets")
    compare_p.add_argument("--policy", action="store_true",
                           help="also compare the optional PMGR #9 policy record")
    compare_p.add_argument("--accept-unverified-image", action="store_true",
                           help="allow a supported version whose SHA256 is not a reference dump")
    compare_p.add_argument("--include-bytes", action="store_true",
                           help="include the first differing built/stock byte values (default: offsets only)")
    compare_p.add_argument("--json", action="store_true",
                           help="print the full comparison JSON")
    compare_p.add_argument("--report",
                           help="write the comparison JSON to this local path")

    sub.add_parser("selftest", help="run the synthetic no-hardware package check")

    args = parser.parse_args(argv)
    try:
        if args.command == "identify":
            return cmd_identify(args)
        if args.command == "build":
            return cmd_build(args)
        if args.command == "verify":
            return cmd_verify(args)
        if args.command == "compare":
            return cmd_compare(args)
        return cmd_selftest(args)
    except (PackageError, pmgr.PayloadError, OSError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
