#!/usr/bin/env python3
"""Parse GP100 BIT p/I DEVINIT data from a complete, trusted PROM dump.

This is a data-only implementation of Linux v6.8 Nouveau's nvbios_pmuRm()
and gm200_devinit_post() inputs.  It never prepares DMA/Falcon descriptors and
never accesses hardware. Logical NVIDIA offsets at or above the legacy image
skip declared EFI images. The production entry point receives exactly the
pinned parser-source span, so it cannot read the unauthenticated PROM tail.
"""

from __future__ import annotations

import argparse
import hashlib
import json
from dataclasses import dataclass
from pathlib import Path
from typing import Any


class ParseError(ValueError):
    pass


PCIR_CHAIN_BYTES = 0x1FC00
AUTHENTICATED_BYTES = 0x2D46C


def u16(blob: bytes, at: int) -> int:
    return int.from_bytes(span(blob, at, 2), "little")


def u32(blob: bytes, at: int) -> int:
    return int.from_bytes(span(blob, at, 4), "little")


def span(blob: bytes, at: int, size: int) -> bytes:
    if at < 0 or size < 0 or at > len(blob) or size > len(blob) - at:
        raise ParseError(f"range {at:#x}+{size:#x} exceeds blob {len(blob):#x}")
    return blob[at : at + size]


def digest(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


@dataclass(frozen=True)
class Image:
    physical: int
    size: int
    code_type: int
    final: bool
    vendor: int
    device: int


class RomMap:
    def __init__(self, blob: bytes):
        self.blob = blob
        self.images = self._images()
        if not self.images or self.images[0].physical != 0 or self.images[0].code_type != 0:
            raise ParseError("first PCIR image is not the legacy image")
        self.legacy_size = self.images[0].size
        self.declared_end = sum(image.size for image in self.images)
        self.efi_bytes = sum(image.size for image in self.images[1:] if image.code_type == 3)
        if any(image.code_type != 3 for image in self.images[1:]):
            raise ParseError("unsupported declared non-EFI extension image")
        if self.declared_end > len(blob):
            raise ParseError("declared PCIR chain exceeds blob")

    def _images(self) -> list[Image]:
        images: list[Image] = []
        at = 0
        while True:
            if span(self.blob, at, 2) != b"\x55\xaa":
                raise ParseError(f"missing PCI ROM signature at {at:#x}")
            pcir = at + u16(self.blob, at + 0x18)
            if span(self.blob, pcir, 4) != b"PCIR":
                raise ParseError(f"missing PCIR at {pcir:#x}")
            header_size = u16(self.blob, pcir + 0x0A)
            size = u16(self.blob, pcir + 0x10) * 512
            if header_size < 0x16 or size == 0 or pcir + header_size > at + size:
                raise ParseError(f"invalid PCIR geometry at {pcir:#x}")
            span(self.blob, at, size)
            image = Image(
                physical=at,
                size=size,
                code_type=self.blob[pcir + 0x14],
                final=bool(self.blob[pcir + 0x15] & 0x80),
                vendor=u16(self.blob, pcir + 4),
                device=u16(self.blob, pcir + 6),
            )
            if image.vendor != 0x10DE:
                raise ParseError(f"non-NVIDIA PCIR vendor {image.vendor:#x}")
            images.append(image)
            at += size
            if image.final:
                return images

    def physical(self, logical: int, size: int) -> int:
        if logical < self.legacy_size:
            if size > self.legacy_size - logical:
                raise ParseError("logical span crosses legacy/EFI boundary")
            return logical
        physical = logical + self.efi_bytes
        if physical < self.declared_end:
            raise ParseError("logical span resolves inside EFI image")
        span(self.blob, physical, size)
        return physical

    def logical_span(self, logical: int, size: int) -> tuple[int, bytes]:
        physical = self.physical(logical, size)
        return physical, span(self.blob, physical, size)


def region(mapping: RomMap, logical: int, size: int) -> dict[str, Any]:
    physical, data = mapping.logical_span(logical, size)
    return {
        "logical_offset": logical,
        "logical_end": logical + size,
        "physical_offset": physical,
        "physical_end": physical + size,
        "size": size,
        "sha256": digest(data),
    }


def parse_app(mapping: RomMap, app_type: int, target: int, logical: int) -> dict[str, Any]:
    physical, header = mapping.logical_span(logical, 0x30)
    stored_size = int.from_bytes(header[0:4], "little")
    if stored_size == 0:
        raise ParseError(f"PMU app {app_type:#x} has zero stored size")
    mapping.logical_span(logical, 0x30 + stored_size)
    boot_offset = int.from_bytes(header[0x18:0x1C], "little")
    boot_end = int.from_bytes(header[0x1C:0x20], "little")
    code_size = int.from_bytes(header[0x20:0x24], "little")
    data_offset = int.from_bytes(header[0x24:0x28], "little")
    data_size = int.from_bytes(header[0x2C:0x30], "little")
    if boot_end < boot_offset:
        raise ParseError(f"PMU app {app_type:#x} boot range underflows")
    boot_size = boot_end - boot_offset
    if not boot_size or not code_size or not data_size:
        raise ParseError(f"PMU app {app_type:#x} has an empty segment")
    if boot_size + code_size > data_offset:
        raise ParseError(f"PMU app {app_type:#x} code overlaps data")
    if boot_size + code_size > stored_size or data_offset + data_size > stored_size:
        raise ParseError(f"PMU app {app_type:#x} segment exceeds stored payload")
    imem_base = int.from_bytes(header[16:20], "little")
    boot_destination = imem_base + boot_offset
    code_destination = imem_base + boot_end
    if boot_destination > 0xFFFF_FFFF or code_destination > 0xFFFF_FFFF:
        raise ParseError(f"PMU app {app_type:#x} IMEM destination exceeds u32")
    payload = logical + 0x30
    return {
        "type": app_type,
        "target": target,
        "descriptor_logical_offset": logical,
        "descriptor_physical_offset": physical,
        "descriptor": region(mapping, logical, 0x30 + stored_size),
        "stored_size": stored_size,
        "entry": int.from_bytes(header[8:12], "little"),
        "args": int.from_bytes(header[12:16], "little"),
        "boot_destination": boot_destination,
        "code_destination": code_destination,
        "data_destination": int.from_bytes(header[40:44], "little"),
        "boot": region(mapping, payload, boot_size),
        "code": region(mapping, payload + boot_size, code_size),
        "data": region(mapping, payload + data_offset, data_size),
    }


def parse(blob: bytes) -> dict[str, Any]:
    mapping = RomMap(blob)
    legacy = blob[: mapping.legacy_size]
    matches = [at for at in range(len(legacy) - 5) if legacy[at : at + 6] == b"\xff\xb8BIT\x00"]
    if len(matches) != 1:
        raise ParseError(f"expected one BIT header in legacy image, found {len(matches)}")
    bit = matches[0]
    header_size, token_size, token_count = span(legacy, bit + 8, 3)
    if header_size < 12 or token_size < 6 or token_count == 0:
        raise ParseError("invalid BIT header geometry")
    span(legacy, bit, header_size + token_size * token_count)
    token_min_sizes = {ord("p"): 4, ord("I"): 0x1C}
    tokens: dict[int, tuple[int, int]] = {}
    for index in range(token_count):
        at = bit + header_size + index * token_size
        token, version = legacy[at], legacy[at + 1]
        size, pointer = u16(legacy, at + 2), u16(legacy, at + 4)
        if token in token_min_sizes:
            if token in tokens:
                raise ParseError(f"duplicate BIT token {chr(token)}")
            if size < token_min_sizes[token]:
                raise ParseError(f"BIT token {chr(token)} is too short")
            tokens[token] = (version, pointer)
            mapping.logical_span(pointer, size)
    try:
        p_version, p_pointer = tokens[ord("p")]
        i_version, i_pointer = tokens[ord("I")]
    except KeyError as error:
        raise ParseError(f"missing BIT token {chr(error.args[0])}") from error
    if p_version != 2 or i_version != 1:
        raise ParseError(f"unsupported BIT p/I versions {p_version}/{i_version}")

    _, p = mapping.logical_span(p_pointer, 4)
    table_logical = int.from_bytes(p, "little")
    table_physical, table_header = mapping.logical_span(table_logical, 4)
    version, header_size, entry_size, entry_count = table_header
    if version != 1 or header_size < 4 or entry_size < 6 or entry_count == 0:
        raise ParseError("invalid PMU application table")
    _, table = mapping.logical_span(table_logical, header_size + entry_size * entry_count)
    selected: dict[int, dict[str, Any]] = {}
    applications: list[dict[str, int]] = []
    for index in range(entry_count):
        at = header_size + index * entry_size
        app_type, target = table[at], table[at + 1]
        app_logical = int.from_bytes(table[at + 2 : at + 6], "little")
        applications.append({"type": app_type, "target": target, "logical_offset": app_logical})
        if app_type in (1, 4):
            if app_type in selected or app_logical == 0:
                raise ParseError(f"missing or duplicate PMU app {app_type:#x}")
            selected[app_type] = parse_app(mapping, app_type, target, app_logical)
    if set(selected) != {1, 4}:
        raise ParseError("PMU application table lacks type 0x01 or 0x04")

    _, init = mapping.logical_span(i_pointer, 0x1C)
    tables_logical = int.from_bytes(init[0x14:0x16], "little")
    tables_size = int.from_bytes(init[0x16:0x18], "little")
    scripts_logical = int.from_bytes(init[0x18:0x1A], "little")
    scripts_size = int.from_bytes(init[0x1A:0x1C], "little")
    if not tables_size or not scripts_size:
        raise ParseError("BIT I has empty tables or scripts")
    # Validate complete upload words, while reporting the declared data bytes.
    mapping.logical_span(tables_logical, (tables_size + 3) & ~3)
    mapping.logical_span(scripts_logical, (scripts_size + 3) & ~3)
    result = {
        "status": "verified_data_only",
        "blob_size": len(blob),
        "blob_sha256": digest(blob),
        "upper_128k_nonzero_bytes": sum(value != 0 for value in blob[0x20000:]),
        "upper_128k_non_padding_bytes": sum(value not in (0, 0xFF) for value in blob[0x20000:]),
        "pcir_images": [
            {**image.__dict__, "physical_end": image.physical + image.size}
            for image in mapping.images
        ],
        "declared_pcir_end": mapping.declared_end,
        "logical_tail_start": mapping.legacy_size,
        "physical_tail_start": mapping.declared_end,
        "bit_physical_offset": bit,
        "bit_p": {"version": p_version, **region(mapping, p_pointer, 4)},
        "bit_i": {"version": i_version, **region(mapping, i_pointer, 0x1C)},
        "pmu_table": {
            "logical_offset": table_logical,
            "physical_offset": table_physical,
            "logical_end": table_logical + len(table),
            "physical_end": table_physical + len(table),
            "size": len(table),
            "sha256": digest(table),
            "header_size": header_size,
            "entry_size": entry_size,
            "entry_count": entry_count,
            "applications": applications,
        },
        "pre_os": selected[1],
        "devinit": selected[4],
        "tables": region(mapping, tables_logical, tables_size),
        "scripts": region(mapping, scripts_logical, scripts_size),
    }
    return result


def parse_authenticated(blob: bytes) -> dict[str, Any]:
    if len(blob) != AUTHENTICATED_BYTES:
        raise ParseError(
            f"authenticated source is {len(blob):#x}, expected {AUTHENTICATED_BYTES:#x}"
        )
    result = parse(blob)
    if result["declared_pcir_end"] != PCIR_CHAIN_BYTES:
        raise ParseError(
            f"PCIR chain ends at {result['declared_pcir_end']:#x}, expected {PCIR_CHAIN_BYTES:#x}"
        )

    def physical_ends(value: Any):
        if isinstance(value, dict):
            if "physical_end" in value:
                yield int(value["physical_end"])
            for child in value.values():
                yield from physical_ends(child)
        elif isinstance(value, list):
            for child in value:
                yield from physical_ends(child)

    source_end = max(physical_ends(result), default=0)
    if source_end > AUTHENTICATED_BYTES:
        raise ParseError(
            f"parser source ends at {source_end:#x}, beyond authenticated {AUTHENTICATED_BYTES:#x}"
        )
    result["authenticated_source_end"] = source_end
    result["authenticated_bytes"] = AUTHENTICATED_BYTES
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rom", type=Path)
    parser.add_argument("--expect-sha256")
    args = parser.parse_args()
    try:
        blob = args.rom.read_bytes()
        actual = digest(blob)
        if args.expect_sha256 and actual.lower() != args.expect_sha256.lower():
            raise ParseError(f"SHA-256 mismatch: {actual}")
        result = parse(blob)
    except (OSError, ParseError) as error:
        print(json.dumps({"status": "invalid", "error": str(error)}))
        return 2
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
