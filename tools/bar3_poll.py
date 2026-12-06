#!/usr/bin/env python3
"""Read-only poller for the stock PMU command queues in BAR3.

Maps the super-surface (BAR3 + 0x8000) read-only and scans the 16 HPQ and 16
LPQ elements for VOLT func 2/5 and CLK func 0x0b requests. It never writes the
device and does not touch the driver.

Usage:
    sudo python3 tools/bar3_poll.py --bdf 0000:03:00.0 --seconds 20 --out /tmp/late.json
"""

import argparse
import json
import mmap
import os
import struct
import time

SURFACE_OFF = 0x8000
SURFACE_LEN = 0x207A00
QUEUES = (("HPQ", 0x200), ("LPQ", 0x8200))
ELEM = 0x800
ELEMENTS = 16
REQ_OFF = 0x14
REQ_LEN = 0xD8


def u16(buf, off):
    return struct.unpack_from("<H", buf, off)[0]


def u32(buf, off):
    return struct.unpack_from("<I", buf, off)[0]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bdf", default="0000:03:00.0")
    parser.add_argument("--seconds", type=float, default=20.0)
    parser.add_argument("--interval", type=float, default=0.01)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()

    path = f"/sys/bus/pci/devices/{args.bdf}/resource3"
    fd = os.open(path, os.O_RDONLY | os.O_SYNC)
    window = mmap.mmap(fd, SURFACE_LEN, prot=mmap.PROT_READ, offset=SURFACE_OFF)
    started = time.time()
    seen = set()
    hits = []
    summary = {}

    try:
        while time.time() - started < args.seconds:
            for qname, qoff in QUEUES:
                for elem in range(ELEMENTS):
                    base = qoff + elem * ELEM
                    hdr = window[base:base + REQ_OFF]
                    index = u32(hdr, 0)
                    heap = u16(hdr, 4)
                    heap_off = u16(hdr, 6)
                    unit = hdr[8]
                    seq = hdr[0xB]
                    req_addr = u32(hdr, 0x10)
                    req = window[base + REQ_OFF:base + REQ_OFF + REQ_LEN]
                    req_unit = req[1] if len(req) > 1 else 0
                    req_func = req[2] if len(req) > 2 else 0
                    if req_unit == 0 and unit:
                        req_unit = unit

                    key = (qname, elem, seq, unit, req_unit, req_func)
                    if key not in summary:
                        summary[key] = {
                            "queue": qname,
                            "elem": elem,
                            "index": index,
                            "seq": seq,
                            "unit": unit,
                            "req_unit": req_unit,
                            "req_func": req_func,
                            "heap": heap,
                            "heap_off": heap_off,
                            "req_addr": req_addr,
                            "t": round(time.time() - started, 3),
                        }

                    relevant = (
                        (req_unit == 0x0E and req_func in (0x02, 0x05))
                        or (req_unit == 0x0D and req_func == 0x0B)
                    )
                    if not relevant:
                        continue

                    sig = (qname, elem, seq, unit, req_unit, req_func, bytes(req[:4]))
                    if sig in seen:
                        continue
                    seen.add(sig)
                    hits.append(
                        {
                            "t": round(time.time() - started, 3),
                            "queue": qname,
                            "elem": elem,
                            "index": index,
                            "seq": seq,
                            "unit": unit,
                            "req_unit": req_unit,
                            "req_func": req_func,
                            "heap": heap,
                            "heap_off": heap_off,
                            "req_addr": req_addr,
                            "req_hex": req.hex(),
                        }
                    )
                    print(
                        f"{hits[-1]['t']:.3f} {qname} elem={elem} seq={seq} "
                        f"unit={req_unit:#04x} func={req_func:#04x} "
                        f"heap={heap:#x} {req[:0x24].hex()}",
                        flush=True,
                    )
            time.sleep(args.interval)
    finally:
        window.close()
        os.close(fd)

    with open(args.out, "w", encoding="utf-8") as handle:
        json.dump(
            {
                "bdf": args.bdf,
                "surface_off": SURFACE_OFF,
                "seconds": args.seconds,
                "hits": hits,
                "summary": list(summary.values()),
            },
            handle,
            indent=2,
        )
    print(f"hits={len(hits)} distinct={len(summary)} out={args.out}")


if __name__ == "__main__":
    main()
