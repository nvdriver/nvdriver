#!/usr/bin/env python3
"""Classify a channel in a complete GP100/GP104 runlist captured on the bench."""

import argparse
import json
from pathlib import Path
import struct
import sys


ENTRY_BYTES = 8
MAX_ENTRIES = 0x20000 // ENTRY_BYTES
TSG_TYPE = 1 << 13
CHANNEL_BITS = 0x0fff | 1 << 14


def classify(data, entries, chid, instance):
    if not 0 < entries <= MAX_ENTRIES or len(data) != entries * ENTRY_BYTES:
        raise ValueError("the byte length must cover the entire submitted runlist")
    if not 0 <= chid <= 0x0fff or not 0 < instance < 1 << 44 or instance & 0x0fff:
        raise ValueError("invalid CHID or byte address of the instance page")
    tsg = None
    members = 0
    target = None
    for index, (word0, word1) in enumerate(struct.iter_unpack("<II", data)):
        if word0 & TSG_TYPE:
            if members or word1 or word0 & (1 << 12):
                raise ValueError(f"invalid TSG header at entry {index}")
            members = word0 >> 26
            if members == 0:
                raise ValueError(f"empty TSG header at entry {index}")
            tsg = word0 & 0x0fff
            continue
        if word0 & ~CHANNEL_BITS or word1 == 0:
            raise ValueError(f"invalid channel record at entry {index}")
        member_tsg = tsg if members else None
        if word0 & 0x0fff == chid:
            if target is not None or word1 << 12 != instance:
                raise ValueError("CHID is ambiguous or has a different instance page")
            target = {
                "chid": chid,
                "instance": f"{instance:#x}",
                "entry": index,
                "runqueue": word0 >> 14,
                "kind": "tsg-member" if members else "direct",
                "tsg": member_tsg,
            }
        if members:
            members -= 1
    if members:
        raise ValueError("the capture ends partway through a TSG's members")
    if target is None:
        raise ValueError("the requested CHID and instance did not appear")
    return target


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("capture", type=Path, help="raw little-endian entries starting at the runlist base")
    for option in ("entries", "chid", "instance"):
        parser.add_argument("--" + option, required=True, type=lambda value: int(value, 0))
    args = parser.parse_args()
    try:
        # Read at most one byte beyond the maximum valid capture.
        with args.capture.open("rb") as stream:
            data = stream.read(MAX_ENTRIES * ENTRY_BYTES + 1)
        result = classify(data, args.entries, args.chid, args.instance)
    except (OSError, ValueError) as error:
        print(f"runlist capture refused: {error}", file=sys.stderr)
        return 1
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
