#!/usr/bin/env python3
"""Read-only capture of the stock driver's PMU command stream.

The original driver builds every PMU request in a command element of one of two
rings in the PMU super-surface (BAR2 + 0x8000): HPQ at surface 0x200, LPQ at
0x8200, 16 elements of 0x800 bytes each. It writes the request at element
+0x14 and the PMU writes the status byte into the element afterwards.

This tool maps BAR2 read-only through sysfs and polls the first 0x20 bytes of
every element. A change records the element's command header and the status
byte; the full element (up to 0x460 bytes) is copied with it. Nothing is
written to the card and /dev/nvidia* is not opened. BAR0 is not needed: the
element state itself shows each new command and its completion.

  gv100_pmu_trace.py <bdf> <seconds> <out.jsonl> [--interval-us=N]

Run as root. Start it before an unbind/bind of the original driver so the
bring-up sequence is caught from its first command.
"""
import json
import mmap
import os
import struct
import sys
import time

SS_BASE = 0x8000
HPQ_OFFSET = 0x200
LPQ_OFFSET = 0x8200
ELEMENTS = 16
ELEMENT = 0x800
REQUEST = 0x14
HEADER = 0x20
SNAPSHOT = 0x460


def map_ro(bdf, resource):
    fd = os.open("/sys/bus/pci/devices/%s/%s" % (bdf, resource), os.O_RDONLY)
    try:
        return mmap.mmap(fd, os.fstat(fd).st_size, mmap.MAP_SHARED, mmap.PROT_READ)
    finally:
        os.close(fd)


def main():
    if len(sys.argv) < 4:
        raise SystemExit(__doc__)
    bdf, seconds, out = sys.argv[1], float(sys.argv[2]), sys.argv[3]
    interval = 0.0
    for arg in sys.argv[4:]:
        if arg.startswith("--interval-us="):
            interval = int(arg.split("=", 1)[1]) / 1e6
    bar2 = map_ro(bdf, "resource3")
    queues = (("hpq", HPQ_OFFSET), ("lpq", LPQ_OFFSET))
    seen = {(name, index): None for name, _ in queues for index in range(ELEMENTS)}
    events = 0
    started = time.monotonic()
    deadline = started + seconds
    with open(out, "w") as log:
        while time.monotonic() < deadline:
            for name, base in queues:
                for index in range(ELEMENTS):
                    at = SS_BASE + base + index * ELEMENT
                    try:
                        header = bar2[at + REQUEST:at + REQUEST + HEADER]
                    except (OSError, ValueError):
                        continue
                    if not any(header) or header == b"\xff" * HEADER:
                        seen[(name, index)] = None
                        continue
                    if header == seen[(name, index)]:
                        continue
                    seen[(name, index)] = header
                    try:
                        data = bar2[at:at + SNAPSHOT]
                    except (OSError, ValueError):
                        continue
                    events += 1
                    log.write(json.dumps({
                        "t": round((time.monotonic() - started) * 1e6),
                        "q": name,
                        "index": index,
                        "unit": header[1],
                        "func": header[2],
                        "status": header[5],
                        "flags": header[0],
                        "req": header.hex(),
                        "bytes": data.hex(),
                    }) + "\n")
            if interval:
                time.sleep(interval)
    print("events %d -> %s" % (events, out))


if __name__ == "__main__":
    main()
