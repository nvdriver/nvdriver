#!/usr/bin/env python3
"""Verify the cold stock P104 PMU loader against the pinned 580.178.04 object."""

import argparse
import gzip
import hashlib
import io
import json
from pathlib import Path
import struct
import zlib

from analyze_acr_bootstrap import decode_bl_dmem_desc
from extract_gv100_firmware import DIGEST, _parse_elf_regions

TRACE_SHA256 = "e9282fb5c70cd77609d235b6cc4bccdb246873f0c52a081360636ad3c21ee379"
ROM_SHA256 = "d7129f46b21c6c1b387a6bdeac3515d3a7bf979741ad7752fad31e8672e5ac1f"


def digest(data):
    return hashlib.sha256(data).hexdigest()


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def verify(capture, rom_path, stock_path):
    report = json.loads((capture / "capture.json").read_text())
    require(report["passed"] and report["bdf"] == "0000:03:00.0"
            and report["version"] == "580.178.04", "unexpected capture identity")
    trace = (capture / "mmiotrace.txt.gz").read_bytes()
    require(digest(trace) == report["trace_artifact"]["sha256"] == TRACE_SHA256,
            "unexpected trace SHA256")
    require(report["trace"]["lost_events"] == 0 and not any(report["tracefs_loss"].values())
            and report["before_cuda"] == {"0": 0x134000A1, "140300": 0, "1051872": 0},
            "trace loss or unexpected pre-CUDA state")

    rom = rom_path.read_bytes()
    stock = stock_path.read_bytes()
    require(digest(rom) == ROM_SHA256, "unexpected board PROM SHA256")
    require(digest(stock) == DIGEST, "unexpected stock object SHA256")

    bar0 = int(report["pci_resources"][0].split()[0], 16)
    events = {}
    with gzip.GzipFile(fileobj=io.BytesIO(trace)) as compressed, io.TextIOWrapper(compressed) as stream:
        for index, line in enumerate(stream, 1):
            if index > 110577:
                break
            fields = line.split()
            if 107710 <= index and fields and fields[0] in ("R", "W"):
                events[index] = (fields[0], int(fields[1]), int(fields[4], 16) - bar0, int(fields[5], 16))
    for index, expected in {
        107710: ("R", 4, 0x2240C, 0), 107786: ("W", 4, 0x10A1C0, 0x01000000),
        107808: ("R", 4, 0x10A108, 0x400E0100), 107809: ("W", 4, 0x10A180, 0x0100FE00),
        107810: ("W", 4, 0x10A188, 0x100), 107875: ("W", 4, 0x10A188, 0x101),
        107940: ("W", 4, 0x10A104, 0x10000), 107942: ("W", 4, 0x10A100, 0x12),
        110467: ("R", 4, 0x10A100, 0x10), 110469: ("R", 4, 0x2240C, 2),
        110577: ("R", 4, 0x100CE0, 0x208),
    }.items():
        require(events.get(index) == expected, f"unexpected trace event at line {index}")

    def port_bytes(first, last, offset, count):
        values = [value for kind, width, address, value in
                  (events[index] for index in range(first, last + 1))
                  if (kind, width, address) == ("W", 4, offset)]
        require(len(values) == count, f"unexpected write count for port {offset:#x}")
        return struct.pack(f"<{count}I", *values)

    imem = port_bytes(107811, 107939, 0x10A184, 128)
    dmem = port_bytes(107787, 107807, 0x10A1C4, 21)
    regions, pointers = _parse_elf_regions(stock)

    def read(address, size):
        for base, data in regions.values():
            if base <= address and address + size <= base + len(data):
                return data[address - base:address - base + size]
        raise ValueError(f"{address:#x} outside ELF data")

    def word(address):
        return struct.unpack("<I", read(address, 4))[0]

    def record(bundle, tag):
        entries = [bundle + 8 + n * 16 for n in range(word(bundle))]
        selected = [pointers[entry + 8] for entry in entries if word(entry) == tag]
        require(len(selected) == 1, "missing or ambiguous stock bundle tag")
        address = selected[0]
        packed = read(pointers[address + 8], word(address + 4))
        return address, zlib.decompress(packed, -15) if word(address + 0x10) & 1 else packed

    header, metadata = record(0x11432E0, 0x12)
    descriptor, code = record(0x11432E0, 0x23)
    other, other_code = record(0x1143308, 0x23)
    require((header, descriptor, other) == (0x114FB00, 0x114FB18, 0x114FAE8),
            "unexpected stock descriptor selection")
    header_words = struct.unpack("<6I", metadata)
    require(header_words[0] == 0x100 and header_words[3] == len(imem),
            "stock loader entry or load length mismatch")
    require(code.startswith(imem), "stock loader byte mismatch")
    require(not other_code.startswith(imem) and imem[:32] not in rom, "alternative loader matched")
    return {
        "loader_bundle": "0x11432e0", "loader_header": hex(header),
        "loader_descriptor": hex(descriptor), "loader_bytes": len(imem),
        "loader_loaded_sha256": digest(imem), "loader_decoded_sha256": digest(code),
        "dmem_sha256": digest(dmem), "dmem_descriptor": decode_bl_dmem_desc(dmem),
        "main_dma_payload_verified": False,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--capture", type=Path, required=True)
    parser.add_argument("--rom", type=Path, required=True)
    parser.add_argument("--stock-object", type=Path, required=True)
    args = parser.parse_args()
    try:
        print(json.dumps(verify(args.capture, args.rom, args.stock_object), indent=2))
    except (OSError, ValueError, KeyError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
