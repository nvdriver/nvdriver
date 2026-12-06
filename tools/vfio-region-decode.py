#!/usr/bin/env python3
"""Decode a QEMU VFIO region trace from a stock first-open capture.

The trace is produced by ``tools/vm/run_vfio_guest.py --trace-regions``
(``vfio_region_read`` / ``vfio_region_write``).  On a GV100 the regions map
to the PCI BARs: region 0 = BAR0 (registers), region 1 = BAR1 (32 GiB
aperture), region 3 = BAR3 (32 MiB PMU surface).  The stock driver keeps the
PMU surface at BAR3 base 0x8000: HPQ at 0x8200, LPQ at 0x10200, MSGQ at
0x18200, request at element + 0x14.

The decoder reconstructs each command post from the queue-head write and
reports the request bytes and the first status readback (request[5], byte 1
of the dword at element + 0x18).  It reads the trace only; no hardware.

Usage:
  tools/vfio-region-decode.py reports/vfio-region-0000_03_00_0-stock.trace
  tools/vfio-region-decode.py --json out.json --posts 0:45 TRACE
  tools/vfio-region-decode.py --dump 14 TRACE
"""
from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

WRITE = re.compile(
    r"^vfio_region_write\s+\([^)]*region(\d+)\+0x([0-9a-f]+), 0x([0-9a-f]+), (\d+)\)"
)
READ = re.compile(
    r"^vfio_region_read\s+\([^)]*region(\d+)\+0x([0-9a-f]+), (\d+)\) = 0x([0-9a-f]+)"
)

HPQ = 0x8200
LPQ = 0x10200
ELEMENT = 0x800
REQUEST = 0x14
HEAD = {"HPQ": 0x10A800, "LPQ": 0x10A804}
TAIL = 0x10A4CC
MSGQ = 0x18200


def parse_range(text: str | None, total: int) -> range:
    if not text:
        return range(total)
    if ":" in text:
        a, b = text.split(":", 1)
        return range(int(a or 0), int(b) if b else total)
    return range(int(text), int(text) + 1)


def bytes_at(image: dict[int, int], base: int, count: int) -> bytes:
    out = bytearray()
    for i in range(count):
        dword = image.get(base + (i & ~3), 0)
        out.append((dword >> (8 * (i & 3))) & 0xFF)
    return bytes(out)


def decode(path: Path) -> dict:
    image: dict[int, int] = {}
    reads: dict[int, int] = {}
    last = {"HPQ": 0, "LPQ": 0}
    last_tail = 0
    posts: list[dict] = []
    by_element: dict[int, dict] = {}
    replies: list[dict] = []

    with path.open() as trace:
        for line in trace:
            m = WRITE.match(line)
            if m:
                region, off, value, size = m.groups()
                off, value, size = int(off, 16), int(value, 16), int(size)
                if region == "3":
                    if size == 8:
                        image[off] = value & 0xFFFFFFFF
                        image[off + 4] = (value >> 32) & 0xFFFFFFFF
                    elif size == 4:
                        image[off] = value
                elif region == "0" and off == TAIL:
                    element = MSGQ + last_tail * 0x40
                    hdr = bytes_at(reads, element, 0x40)
                    if len(hdr) >= 0x18:
                        replies.append(
                            {
                                "position": last_tail,
                                "unit": hdr[0],
                                "bytes": hdr[1],
                                "class": int.from_bytes(hdr[4:8], "little"),
                                "length": int.from_bytes(hdr[0xA:0xC], "little"),
                                "number": int.from_bytes(hdr[0xC:0xE], "little"),
                                "sequence": hdr[0x14],
                                "flags": hdr[0x15],
                            }
                        )
                elif region == "0" and off in HEAD.values():
                    queue = "HPQ" if off == HEAD["HPQ"] else "LPQ"
                    index = last[queue]
                    base = (HPQ if queue == "HPQ" else LPQ) + index * ELEMENT
                    heap = image.get(base + 4, 0) & 0xFFFF
                    heap_offset = (image.get(base + 4, 0) >> 16) & 0xFFFF
                    sequence = (image.get(base + 8, 0) >> 24) & 0xFF
                    posts.append(
                        {
                            "n": len(posts),
                            "queue": queue,
                            "index": index,
                            "sequence": sequence,
                            "heap": heap,
                            "heap_offset": heap_offset,
                            "element": base,
                            "request": bytes_at(image, base + REQUEST, min(heap, ELEMENT - REQUEST)).hex(),
                            "status": None,
                            "status_at": None,
                        }
                    )
                    posts[-1]["_addr"] = base
                    by_element[base] = posts[-1]
                    last[queue] = value & 0xF
                continue
            m = READ.match(line)
            if not m:
                continue
            region, off, size, value = m.groups()
            off, value = int(off, 16), int(value, 16)
            if region == "3":
                if size == "8":
                    reads[off] = value & 0xFFFFFFFF
                    reads[off + 4] = (value >> 32) & 0xFFFFFFFF
                else:
                    reads[off] = value
                base = None
                for queue_base in (HPQ, LPQ):
                    if queue_base <= off < queue_base + 16 * ELEMENT:
                        base = queue_base + ((off - queue_base) // ELEMENT) * ELEMENT
                        break
                post = by_element.get(base) if base is not None else None
                if post is not None and post["status"] is None:
                    if off == base + 0x18:
                        post["status"] = (value >> 8) & 0xFF
                        post["status_at"] = off
                    elif size == "8" and off + 4 == base + 0x18:
                        post["status"] = (value >> 40) & 0xFF
                        post["status_at"] = off + 4
            elif region == "0" and off == TAIL:
                last_tail = value & 0xF
            elif region == "0" and off in HEAD.values():
                queue = "HPQ" if off == HEAD["HPQ"] else "LPQ"
                last[queue] = value & 0xF

    for post in posts:
        post.pop("_addr", None)
    return {"trace": str(path), "posts": posts, "replies": replies}


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("trace", type=Path)
    ap.add_argument("--json", type=Path, help="write the decoded posts and replies")
    ap.add_argument("--posts", help="print only this post range, e.g. 0:45")
    ap.add_argument("--dump", type=int, help="hex-dump one post's request bytes")
    args = ap.parse_args()

    data = decode(args.trace)
    if args.json:
        args.json.write_text(json.dumps(data, indent=1) + "\n")
        print(f"wrote {args.json} ({len(data['posts'])} posts, {len(data['replies'])} replies)")
    if args.dump is not None:
        post = data["posts"][args.dump]
        raw = bytes.fromhex(post["request"])
        print(
            "post %d %s idx=%d seq=%#x heap=%#x off=%#x status=%s"
            % (
                post["n"],
                post["queue"],
                post["index"],
                post["sequence"],
                post["heap"],
                post["heap_offset"],
                post["status"],
            )
        )
        for i in range(0, len(raw), 16):
            print("  +%03x %s" % (i, " ".join("%02x" % b for b in raw[i : i + 16])))
        return 0
    span = parse_range(args.posts, len(data["posts"]))
    selected = data["posts"][span.start : span.stop]
    for post in selected:
        header = bytes.fromhex(post["request"])[:3]
        print(
            "%3d %s idx=%2d seq=%#04x heap=%#06x off=%#04x unit=%02x fn=%02x status=%s"
            % (
                post["n"],
                post["queue"],
                post["index"],
                post["sequence"],
                post["heap"],
                post["heap_offset"],
                header[1] if len(header) > 1 else 0,
                header[2] if len(header) > 2 else 0,
                "?" if post["status"] is None else "%02x" % post["status"],
            )
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
