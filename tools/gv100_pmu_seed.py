#!/usr/bin/env python3
"""Capture a per-card PMU seed from a GV100 running the original NVIDIA driver.

The original driver builds the PMU's BOARDOBJGRPs for a card from its VBIOS and
fuses and leaves them in the PMU surface, which the driver keeps mapped at
BAR2 + 0x8000. This tool copies the groups nvidia_rs replays
(`gpu/gv100_pmu_stock.rs`, `GROUPS`) into a small container the driver loads
with request_firmware. It reads only: BAR0 and BAR2 are mapped read-only
through sysfs, nothing is written to the card and /dev/nvidia* is not opened.

  gv100_pmu_seed.py capture 0000:b3:00.0 out.bin     card bound to the original driver
  gv100_pmu_seed.py check out.bin                    structure and checksum
  gv100_pmu_seed.py diff a.bin b.bin                 where two seeds differ

Install as <firmware path>/nvidia-rs/pmu-seed/<domain>-<bus>-<dev>.<fn>.bin,
for example nvidia-rs/pmu-seed/0000-b3-00.0.bin. A seed is valid only for the
card it was captured on; the driver compares the fuse fingerprint first.
"""
import hashlib
import json
import mmap
import os
import struct
import sys

SS_BASE = 0x8000
MAGIC = b"NVRSPSD1"
VERSION = 1
# (unit, class, surface offset, window) in the original's order; keep in step
# with GROUPS in src/nvidia/src/gpu/gv100_pmu_stock.rs.
GROUPS = (
    (0x13, 0x1C, 0x1D1130, 0x8410), (0x13, 0x1B, 0x1C0200, 0x10F30), (0x13, 0x19, 0x1A23B0, 0x1DE50),
    (0x13, 0x1A, 0x15A2A0, 0x48110), (0x18, 0x2A, 0x01B6E0, 0x210), (0x18, 0x26, 0x01B0D0, 0x610),
    (0x18, 0x27, 0x0132B0, 0x7E20), (0x18, 0x28, 0x0203B0, 0x3240), (0x18, 0x29, 0x01BCF0, 0x46C0),
    (0x0E, 0x13, 0x1E4B50, 0x810), (0x0E, 0x12, 0x1E5770, 0xA20), (0x0E, 0x14, 0x1E5360, 0x410),
    (0x14, 0x25, 0x03C8C0, 0x220), (0x14, 0x22, 0x03C4B0, 0x410), (0x14, 0x23, 0x0394B0, 0x3000),
    (0x14, 0x24, 0x03CAE0, 0x1250), (0x0D, 0x01, 0x079D30, 0x3270), (0x0D, 0x02, 0x07F3F0, 0xAF80),
    (0x0D, 0x03, 0x079500, 0x830), (0x0D, 0x04, 0x07EBC0, 0x830), (0x0D, 0x05, 0x08A370, 0x1190),
    (0x0D, 0x06, 0x07CFA0, 0x1C20),
)
VF_STATUS = (0x0D, 0x05, 0x0B8C50, 0x20)
FINGERPRINT = (0x021650, 0x021654, 0x021658, 0x02165C, 0x021660, 0x021664, 0x021668, 0x02162C, 0x02164C)
GAP = 512


def fnv1a(data):
    value = 0x811C9DC5
    for byte in data:
        value = ((value ^ byte) * 0x01000193) & 0xFFFFFFFF
    return value


def map_ro(bdf, resource):
    fd = os.open("/sys/bus/pci/devices/%s/%s" % (bdf, resource), os.O_RDONLY)
    try:
        return mmap.mmap(fd, os.fstat(fd).st_size, mmap.MAP_SHARED, mmap.PROT_READ)
    finally:
        os.close(fd)


def read_words(mapping, offset, length):
    """32-bit reads only; the surface is device memory."""
    return b"".join(mapping[at:at + 4] for at in range(offset, offset + length, 4))


def runs(window_bytes, base):
    """Non-zero runs of a window as (surface offset, bytes), 4-byte aligned starts."""
    out = []
    start = None
    last = None
    for index, byte in enumerate(window_bytes):
        if not byte:
            continue
        if start is None:
            start = last = index
        elif index - last <= GAP:
            last = index
        else:
            out.append((start, last))
            start = last = index
    if start is not None:
        out.append((start, last))
    merged = []
    for first, final in out:
        first &= ~3
        if merged and first <= merged[-1][1]:
            merged[-1] = (merged[-1][0], final + 1)
        else:
            merged.append((first, final + 1))
    return [(base + first, bytes(window_bytes[first:end])) for first, end in merged]


def build(surface_reader, fingerprint):
    regions = []
    for unit, cls, surface, window in sorted(GROUPS + (VF_STATUS,), key=lambda g: g[2]):
        data = surface_reader(surface, window)
        if data[2] != cls or data[3] != 0 or data[0] == 0:
            raise SystemExit("no class %#04x group header at surface %#x: %s" % (cls, surface, data[:8].hex()))
        found = runs(data, surface)
        if not found or found[0][0] != surface:
            raise SystemExit("class %#04x: group does not start at its header" % cls)
        regions.extend(found)
    body = struct.pack("<II", len(fingerprint), len(regions))
    body += b"".join(struct.pack("<II", reg, value) for reg, value in fingerprint)
    body += b"".join(struct.pack("<II", offset, len(data)) for offset, data in regions)
    for _, data in regions:
        body += data + b"\0" * (-len(data) % 4)
    size = 20 + len(body)
    return MAGIC + struct.pack("<III", VERSION, size, fnv1a(body)) + body


def parse(blob):
    if blob[:8] != MAGIC:
        raise SystemExit("not a PMU seed")
    version, size, checksum = struct.unpack_from("<III", blob, 8)
    if version != VERSION or size != len(blob) or checksum != fnv1a(blob[20:]):
        raise SystemExit("seed version, size or checksum mismatch")
    nfp, nregions = struct.unpack_from("<II", blob, 20)
    at = 28
    fingerprint = [struct.unpack_from("<II", blob, at + 8 * i) for i in range(nfp)]
    at += 8 * nfp
    table = [struct.unpack_from("<II", blob, at + 8 * i) for i in range(nregions)]
    at += 8 * nregions
    regions = []
    for offset, length in table:
        regions.append((offset, blob[at:at + length]))
        at += (length + 3) & ~3
    if at != len(blob):
        raise SystemExit("seed has trailing or missing bytes")
    return fingerprint, regions


def capture(bdf, out):
    device = "/sys/bus/pci/devices/" + bdf
    driver = os.path.basename(os.path.realpath(device + "/driver")) if os.path.exists(device + "/driver") else None
    if driver != "nvidia":
        raise SystemExit("%s is bound to %r, not to the original driver" % (bdf, driver))
    bar0 = map_ro(bdf, "resource0")
    if (struct.unpack_from("<I", bar0, 0)[0] >> 20) & 0x1FF != 0x140:
        raise SystemExit("%s is not a GV100" % bdf)
    block = struct.unpack_from("<I", bar0, 0x1714)[0]
    if not block & 0x80000000:
        raise SystemExit("BAR2 is not bound (GPU not initialised; enable persistence mode first)")
    fingerprint = [(reg, struct.unpack_from("<I", bar0, reg)[0]) for reg in FINGERPRINT]
    bar2 = map_ro(bdf, "resource3")
    blob = build(lambda offset, length: read_words(bar2, SS_BASE + offset, (length + 3) & ~3)[:length], fingerprint)
    again = build(lambda offset, length: read_words(bar2, SS_BASE + offset, (length + 3) & ~3)[:length], fingerprint)
    if blob != again:
        raise SystemExit("the groups changed between two reads; retry on an idle GPU")
    with open(out, "wb") as handle:
        handle.write(blob)
    _, regions = parse(blob)
    print(json.dumps({"bdf": bdf, "out": out, "bytes": len(blob), "regions": len(regions),
                      "sha256": hashlib.sha256(blob).hexdigest(),
                      "fingerprint": ["%#x=%#x" % pair for pair in fingerprint]}))


def main():
    if len(sys.argv) == 4 and sys.argv[1] == "capture":
        capture(sys.argv[2], sys.argv[3])
    elif len(sys.argv) == 3 and sys.argv[1] == "check":
        fingerprint, regions = parse(open(sys.argv[2], "rb").read())
        print(json.dumps({"fingerprint": ["%#x=%#x" % pair for pair in fingerprint],
                          "regions": [[hex(offset), len(data)] for offset, data in regions]}))
    elif len(sys.argv) == 4 and sys.argv[1] == "diff":
        a = dict(parse(open(sys.argv[2], "rb").read())[1])
        b = dict(parse(open(sys.argv[3], "rb").read())[1])
        for offset in sorted(set(a) | set(b)):
            x, y = a.get(offset, b""), b.get(offset, b"")
            if x != y:
                n = sum(1 for i in range(min(len(x), len(y))) if x[i] != y[i]) + abs(len(x) - len(y))
                print("%#08x: %d differing bytes (lengths %d, %d)" % (offset, n, len(x), len(y)))
    else:
        raise SystemExit(__doc__)


if __name__ == "__main__":
    main()
