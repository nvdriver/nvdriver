#!/usr/bin/env python3
"""Compare read-only R580 NVDEC and MSENC capability controls on one GPU.

Run after validation and the health checks in AGENTS.md on a dedicated guest
with one Quadro RTX 6000 (tu102) or RTX 4090 (ad102) at 0000:01:00.0.
Requires probe_fb_stats.py and RM 580.178.04. Use a separate foreground
timeout per capture. Stop on error or timeout. Never retry a stuck GPU open.

    timeout -k 5 30 python3 tools/probe_video_caps.py --capture tu102 > reference.json

Repeat on the same board with the other driver and identical options. Check
both exit codes, then compare with "diff -u reference.json trial.json".
By default only query the primary decoder and encoder at canonical sizes.
Optional cases reproduce fixed requests from prior captures. A complete
capture can contain different refusal statuses or V1/V2 tables. A malformed
reply, changed guard tail or failed cleanup suppresses the JSON entirely.
The V1 buffer is seeded with a5. That byte in V1 caps is ambiguous when
matches_v2 is false: RM may have returned it or left it unwritten.
"""
import argparse
import ctypes
from functools import partial
import json
import struct
import sys

import probe_fb_stats as rm


NVDEC = 0x00801C01
MSENC = 0x00801B01
V2 = {NVDEC: 0x00801C02, MSENC: 0x00801B02}
WIDTH = {NVDEC: 8, MSENC: 5}
GUARD = b"\xa5" * 16
NOT_SUPPORTED = 0x56


def inline_caps(control, cmd, instance):
    # Both V2 blocks are 12 bytes. Only NVDEC takes a selector at +8.
    request = struct.pack("<8xI", instance)
    status, reply = control(V2[cmd], len(request), request)
    if len(reply) != len(request) or status not in (0, NOT_SUPPORTED) or (status and reply != request):
        raise RuntimeError(f"invalid V2 reply for {cmd:#x} instance {instance}, status {status:#x}")
    row = {"status": status, "caps": reply[:WIDTH[cmd]].hex() if not status else None}
    if cmd == NVDEC:
        row["instance"] = struct.unpack_from("<I", reply, 8)[0]
        if row["instance"] not in (0, instance):
            raise RuntimeError("unexpected NVDEC instance")
    elif reply[WIDTH[cmd]:] != request[WIDTH[cmd]:]:
        raise RuntimeError("changed MSENC V2 trailing bytes")
    return row


def legacy_caps(control, cmd, instance, size, null, inline):
    # Retain the allocation and compare the complete header, including both
    # padding words for NVDEC. Never dereference or emit the returned pointer.
    table = ctypes.create_string_buffer(GUARD, len(GUARD))
    request = struct.pack("<IIQ", size, 0, 0 if null else ctypes.addressof(table))
    if cmd == NVDEC:
        request += struct.pack("<II", instance, 0)
    status, reply = control(cmd, len(request), request)
    canonical = size == WIDTH[cmd] and not null
    if reply != request or status not in (0, 0x1F, NOT_SUPPORTED, 0x5B) or (not status and not canonical):
        raise RuntimeError(f"invalid V1 reply for {cmd:#x} instance {instance} size {size}, status {status:#x}")
    written = 0 if status else size
    # A guard byte inside the table can be valid data, so only the tail is checked.
    if table.raw[written:] != GUARD[written:]:
        raise RuntimeError(f"V1 sentinel mismatch for {cmd:#x} instance {instance} size {size}")
    caps = table.raw[:written].hex() if written else None
    row = {"size": size, "null": null, "status": status, "caps": caps}
    if canonical:
        row["matches_v2"] = (status, caps) == (inline["status"], inline["caps"])
    return row


def read_video_caps(control, *, edge_cases=False, extended=False):
    def measure(cmd, instance, cases):
        inline = inline_caps(control, cmd, instance)
        legacy = [legacy_caps(control, cmd, instance, size, null, inline) for size, null in cases]
        return {"v2": inline, "v1": legacy}

    decoders = {0: [(8, False)]}
    encoder = [(5, False)]
    if edge_cases:
        decoders[0].extend((size, False) for size in (7, 9, 0))
        decoders[1] = [(8, False)]
        encoder.extend((size, False) for size in (4, 6, 8, 0))
        if extended:
            # These additional combinations were captured on AD102 only.
            decoders[0].extend([(8, True), (9, True)])
            decoders[1].append((9, False))
            for selector in (7, 8, 255):
                decoders[selector] = [(8, False)]
    return {
        "nvdec": [{"instance": i, **measure(NVDEC, i, cases)} for i, cases in decoders.items()],
        "msenc": measure(MSENC, 0, encoder),
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
                                     allow_abbrev=False)
    parser.add_argument("--capture", required=True, choices=rm.R580_GUEST_DEVICES)
    parser.add_argument("--edge-cases", action="store_true", help="also vary V1 sizes and query NVDEC instance 1")
    parser.add_argument("--ad102-extended", action="store_true", help="also probe NVDEC nulls and selectors 7, 8, 255")
    args = parser.parse_args(argv)
    if args.ad102_extended and (args.capture != "ad102" or not args.edge_cases):
        parser.error("--ad102-extended requires --capture ad102 --edge-cases")

    def query(ctl, client, device, out):
        control = partial(rm.control, ctl, client, device)
        out["video"] = read_video_caps(control, edge_cases=args.edge_cases, extended=args.ad102_extended)
        return 0

    try:
        out = rm.run_r580_guest_probe(args.capture, query, target_device=True)
    except (OSError, RuntimeError, struct.error) as error:
        print(f"probe_video_caps: {error}", file=sys.stderr)
        return 1
    print(json.dumps({"rm_api_version": out["rm_api_version"], "model": args.capture, **out["video"]}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
