#!/usr/bin/env python3
"""Capture the device class list and its unused output slots under R580.

After validation and the AGENTS.md health checks, use a dedicated single-GPU
guest with a Quadro RTX 6000 (tu102) or RTX 4090 (ad102) at 0000:01:00.0.
Requires RM 580.178.04. Use an external timeout and stop on any failure.

    timeout -k 5 30 python3 tools/probe_class_tail.py --capture tu102 > reference.json

Repeat on the other driver with the same board and options. Compare both
JSON files only after both commands succeed. Three inline V2 calls use
different byte patterns. A V1 count and fill between them test a shared
answer path. No cache state is assumed. Inspect matches_v1 and tail_hex
for each sample. A mismatch is a measurement, while malformed
headers, incomplete tables and changed V1 guards abort the capture.

This targets the observed R580 range of 2 to 199 device classes with
16-bit identifiers. A full table has no unused bytes to check.
"""
import argparse
import ctypes
import json
import struct
import sys

import probe_fb_stats as rm


def collect(ctl, client, device, out):
    def query(cmd, request):
        status, reply = rm.control(ctl, client, device, cmd, len(request), request)
        if status or len(reply) != len(request):
            raise RuntimeError(f"invalid {cmd:#x} reply length {len(reply)}, status {status:#x}")
        return reply

    def check_count(count):
        if not 1 < count < 200:
            raise RuntimeError(f"bad class count ({count})")

    def class_ids(words, count):
        ids = words[:count]
        if any(word > 0xffff for word in ids):
            raise RuntimeError("bad class ID or incomplete table")
        return ids

    def v2(count_in, seed):
        # The count and list are outputs. NV0080 always receives 200 inline words.
        raw = query(0x00800292, struct.pack("<I", count_in) + bytes([seed]) * 800)
        count, *words = struct.unpack("<201I", raw)
        check_count(count)
        tail = raw[4 + 4 * count:]
        return {"input_count": count_in, "seed": hex(seed), "count": count, "classes": class_ids(words, count),
                "tail_hex": tail.hex(), "tail_bytes": len(tail), "tail_preserved": tail.count(seed),
                "tail_zero": tail.count(0), "tail_unchanged": tail.count(seed) == len(tail)}

    first = v2(0, 0xa5)
    n, pad, pointer = struct.unpack("<IIQ", query(0x00800201, bytes(16)))
    check_count(n)
    if pad or pointer:
        raise RuntimeError("bad V1 count header")
    dst = (ctypes.c_uint32 * (n + 2))(*([0xcccccccc] * (n + 2)))
    request = struct.pack("<IIQ", n + 2, 0, ctypes.addressof(dst))
    answer = query(0x00800201, request)
    if answer != struct.pack("<IIQ", n, 0, ctypes.addressof(dst)) or dst[n:] != [0xcccccccc] * 2:
        raise RuntimeError("changed V1 header or tail")
    v1 = class_ids(dst, n)
    samples = [first, v2(1, 0x5a), v2(0, 0x3c)]
    for sample in samples:
        sample["matches_v1"] = sample["classes"] == v1
    out["capture"] = {"v1_count": n, "v1": v1, "v2": samples,
                      "lists_equal": all(v["matches_v1"] for v in samples)}
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--capture", required=True, choices=rm.R580_GUEST_DEVICES)
    model = parser.parse_args().capture
    try:
        data = rm.run_r580_guest_probe(model, collect, target_device=True)
    except (OSError, RuntimeError, struct.error) as error:
        print(error, file=sys.stderr)
        return 1
    print(json.dumps({"model": model, "version": data["rm_api_version"], **data["capture"]}))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
