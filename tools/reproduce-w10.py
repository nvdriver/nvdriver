#!/usr/bin/env python3
"""Reproduce the W10 halt offline from the stock VFIO trace, the seed and the log.

No hardware is touched. The script prints:
  1. the stock posts 9-15 and their request/scratch split;
  2. whether the seed contains the unit-0x0c group surface 0x43a60;
  3. the W10 note sequence and the stage mapping;
  4. the W11 keep/skip decision.

Usage: tools/reproduce-w10.py
"""
from __future__ import annotations

import importlib.util
import json
import re
import struct
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TRACE = ROOT / "reports/vfio-region-0000_03_00_0-stock.trace"
SEED = Path("/lib/firmware/nvidia-rs/pmu-seed/0000-03-00.0.bin")
W10_LOG = Path("/home/master/.cache/driver-qa/w10-20261205-190738.log")
REQ = ROOT / "analysis/closed-driver-580/stock-interleaved-requests.json"


def load_decoder():
    spec = importlib.util.spec_from_file_location(
        "vfio_region_decode", ROOT / "tools/vfio-region-decode.py"
    )
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


def seed_regions() -> list[tuple[int, int]]:
    blob = SEED.read_bytes()
    assert blob[:8] == b"NVRSPSD1"
    _version, _size, _checksum = struct.unpack_from("<III", blob, 8)
    nfp, nregions = struct.unpack_from("<II", blob, 20)
    at = 28 + nfp * 8
    regions = []
    for _ in range(nregions):
        off, length = struct.unpack_from("<II", blob, at)
        at += 8
        regions.append((off, length))
    return regions


def main() -> int:
    decoder = load_decoder()
    data = decoder.decode(TRACE)
    posts = data["posts"]

    req_len = {9: 0x14, 10: 0x1c, 12: 0x1c, 13: 0x40, 14: 0x10, 15: 0xd4}
    print("== stock posts 9-15 (request + scratch split) ==")
    for index in (9, 10, 11, 12, 13, 14, 15):
        post = posts[index]
        raw = bytes.fromhex(post["request"])
        if index == 11:
            print(
                "%2d %s unit=%02x fn=%02x heap=%#06x  (skipped: origin returns 0x56)"
                % (
                    index,
                    post["queue"],
                    raw[1],
                    raw[2],
                    post["heap"],
                )
            )
            continue
        split = req_len[index]
        print(
            "%2d %s unit=%02x fn=%02x heap=%#06x request=%#04x scratch=%#04x"
            % (
                index,
                post["queue"],
                raw[1],
                raw[2],
                post["heap"],
                split,
                post["heap"] - 0x14 - split,
            )
        )

    print("\n== seed coverage of the unit-0x0c group surface ==")
    regions = seed_regions()
    target = 0x43A60
    covering = [(off, ln) for off, ln in regions if off <= target < off + ln]
    print("seed regions: %d" % len(regions))
    print("region containing %#x: %s" % (target, covering or "ABSENT"))
    print(
        "nearest regions:",
        ", ".join("%#x+%#x" % (off, ln) for off, ln in regions if off < target)[-160:],
    )

    print("\n== W10 note sequence ==")
    text = W10_LOG.read_text(errors="replace")
    notes = re.findall(r"bringup note ([0-9a-f]{8}) ([0-9a-f]{8})", text)
    for code, value in notes:
        if code.startswith("564f") or code.startswith("5356") or code == "414300ff":
            print("  %s %s" % (code, value))

    print("\n== W11 keep/skip ==")
    client_units = {0x0C, 0x04, 0x06, 0x18}
    for index in (9, 10, 12, 13, 14, 15):
        raw = bytes.fromhex(posts[index]["request"])
        unit = raw[1]
        decision = "SKIP" if unit in client_units else "KEEP"
        print("  post %2d unit %02x: %s" % (index, unit, decision))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
