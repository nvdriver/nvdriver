#!/usr/bin/env python3
"""Decode the debugfs GSP-RM log stream (/sys/kernel/debug/nvidia_rs/<bdf>/gsp_logs).

The stream is what `Ga10xGsp::log_read` emits: per LibOS log ring a 24-byte header (name NUL-padded
to 8 bytes, ring byte size LE, qwords lost LE) and the ring: `put: u64` (qwords ever written), then a
circular `data[(size >> 3) - 1]`. The kernel serves its host mirror of each ring (128 GSP rings long,
copied at every RPC wait and event drain), so a read holds minutes of records, not one burst; `lost`
counts qwords GSP-RM overwrote before the driver copied them (their slots are zeroed, which ends a walk). A record is `args..., metadata VA, timestamp` (liblogdecode.c, libos_log.h).

Two record formats exist. LibOS3 GSP-RM packs [63:56] task id and [55:48] record qwords into the metadata
word (`LIBOS_LOG_METADATA_TOTAL_ARGS`, the walk of `gsp_boot::LibosLogCursor::drain`). LibOS2 (580 GSP-RM on
TU10x) writes the bare metadata VA and keeps the argument count in the stripped metadata
(`gsp_log_*.bin`, not shipped). For that format the walk finds the previous record's
(metadata VA, timestamp) pair: timestamps are monotonic ns and metadata VAs lie in the image's logging
range. A call site always has the same argument count, so each site takes its most frequent count.

Without `gsp_log_*.bin` a record prints as its call site and raw arguments; `--sites` groups them.

Arguments that point into the GSP-RM image's read-only data are resolved against the firmware file
(`--fw`), so string arguments (function names, tags) print as text.

Call sites are annotated from tools/gsp_log_sites.tsv: our best guess of what each site prints, keyed by
the firmware's `.fwversion` (site addresses change with every build). Grow it as sites are identified.

Usage: gsp_log_decode.py gsp_logs.bin [--fw gsp_tu10x.bin] [--ring LOGRM] [--last N] [--sites]
"""
import argparse
import collections
import struct
import sys


def rings(data):
    off = 0
    while off + 24 <= len(data):
        name = data[off:off + 8].rstrip(b"\0").decode("ascii", "replace")
        size, lost = struct.unpack_from("<QQ", data, off + 8)
        yield name, data[off + 24:off + 24 + size], lost
        off += 24 + size


# The stripped logging metadata sits above every section the GSP-RM image keeps (.fwimage ELF ends near
# 0x5d93000); string and code pointers passed as arguments fall below it.
META_LO, META_HI = 0x5c0_0000, 0x680_0000
MAX_ARGS = 20  # LIBOS_LOG_MAX_ARGS


def _ring_reader(ring):
    cap = (len(ring) >> 3) - 1
    put = struct.unpack_from("<Q", ring, 0)[0]
    return cap, put, lambda i: struct.unpack_from("<Q", ring, 8 * (1 + i % cap))[0]


def records(ring, lost=0):
    """Records still in the ring, oldest first, as (timestamp, task, site, args). `lost` is the stream header's
    count: a ring that never wrapped and lost nothing starts with a record at qword 0."""
    if len(ring) < 24:
        return []
    cap, put, q = _ring_reader(ring)
    floor = max(0, put - cap)
    start = 0 if floor == 0 and lost == 0 else None
    packed = 2 <= (q(put - 2) >> 48) & 0xFF <= 22
    out = []
    cur = put
    while cur >= floor + 2:
        ts, meta = q(cur - 1), q(cur - 2)
        if packed:
            n = (meta >> 48) & 0xFF
            # a timestamp newer than the record after it: slots refilled since `put` was read
            if not 2 <= n <= 22 or cur < floor + n or out and ts > out[-1][0]:
                break
            task, site = meta >> 56, meta & 0xFFFF_FFFF_FFFF
        else:
            if not META_LO <= meta < META_HI:
                break
            n = _unpacked_len(q, cur, floor, ts, start)
            if n is None:
                break
            task, site = 0, meta
        base = cur - n
        out.append((ts, task, site, [q(base + i) for i in range(n - 2)]))
        cur = base
    out.reverse()
    return out if packed else _vote(out)


def _unpacked_len(q, cur, floor, ts, start=None):
    """Record qwords ending at `cur`: the nearest earlier (metadata VA, older timestamp) pair ends the
    previous record, as does `start`, a qword known to begin one. None when neither is in reach (the ring's
    oldest, overwritten edge)."""
    for nargs in range(MAX_ARGS + 1):
        end = cur - 2 - nargs
        if end == start:
            return nargs + 2
        if end - 2 < floor:
            if start is not None and end > start:
                continue  # no room for a pair, but the known start is further down
            return None
        pts, pmeta = q(end - 1), q(end - 2)
        if META_LO <= pmeta < META_HI and 0 < pts <= ts:
            return nargs + 2
    return None


def _vote(recs):
    """Re-split nothing; only flag records whose argument count disagrees with their site's usual one."""
    usual = {}
    for site, counts in _counts(recs).items():
        usual[site] = counts.most_common(1)[0][0]
    return [(ts, task if len(args) == usual[site] else 0xFF, site, args) for ts, task, site, args in recs]


def _counts(recs):
    by_site = collections.defaultdict(collections.Counter)
    for _, _, site, args in recs:
        by_site[site][len(args)] += 1
    return by_site


def _elf_sections(elf):
    shoff = struct.unpack_from("<Q", elf, 0x28)[0]
    entsize, num, strndx = struct.unpack_from("<HHH", elf, 0x3A)
    hdrs = [struct.unpack_from("<IIQQQQIIQQ", elf, shoff + i * entsize) for i in range(num)]
    names = hdrs[strndx][4]
    for h in hdrs:
        yield elf[names + h[0]:elf.index(b"\0", names + h[0])].decode(), h[3], h[4], h[5], h[1]


SITES_DB = __import__("os").path.join(__import__("os").path.dirname(__file__), "gsp_log_sites.tsv")


def site_guesses(path, version):
    """site VA -> "guess [confidence]" for one firmware version, from the TSV
    (fw_version, site, nargs, guess, confidence, evidence; '#' starts a comment)."""
    guesses = {}
    try:
        lines = open(path).read().splitlines()
    except FileNotFoundError:
        return guesses
    for line in lines:
        if not line.strip() or line.startswith("#"):
            continue
        cols = line.split("\t")
        if len(cols) >= 5 and cols[0] == version:
            guesses[int(cols[1], 16)] = f"{cols[3]} [{cols[4]}]"
    return guesses


def firmware_version(path):
    outer = open(path, "rb").read()
    return next((outer[off:off + size].rstrip(b"\0").decode() for name, _, off, size, _ in _elf_sections(outer)
                 if name == ".fwversion"), "")


def firmware_strings(path):
    """VA -> bytes view of the GSP-RM image's rodata sections (the `.fwimage` ELF inside the firmware file)."""
    outer = open(path, "rb").read()
    image = next(outer[off:off + size] for name, _, off, size, _ in _elf_sections(outer) if name == ".fwimage")
    spans = [(va, image[off:off + size]) for name, va, off, size, kind in _elf_sections(image)
             if "rodata" in name and kind != 8]  # SHT_NOBITS has no bytes
    def lookup(va):
        for base, data in spans:
            if base <= va < base + len(data):
                end = data.find(b"\0", va - base)
                text = data[va - base:end if end >= 0 else len(data)]
                if len(text) >= 2 and all(32 <= c < 127 for c in text):
                    return text.decode()
        return None
    return lookup


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("stream")
    ap.add_argument("--ring", help="only this ring (LOGINIT, LOGRM, ...)")
    ap.add_argument("--last", type=int, default=0, help="only the newest N records per ring")
    ap.add_argument("--sites", action="store_true", help="count records per call site instead of listing")
    ap.add_argument("--fw", default="/lib/firmware/nvidia/580.178.04/gsp_tu10x.bin",
                    help="GSP firmware the log came from, to print string arguments ('' to skip)")
    a = ap.parse_args()
    text = firmware_strings(a.fw) if a.fw else (lambda va: None)
    guess = site_guesses(SITES_DB, firmware_version(a.fw)) if a.fw else {}
    show = lambda x: f'"{text(x)}"' if text(x) else f"0x{x:x}"
    data = open(a.stream, "rb").read()
    for name, ring, lost in rings(data):
        if a.ring and name != a.ring:
            continue
        recs = records(ring, lost)
        if a.last:
            recs = recs[-a.last:]
        print(f"== {name}: {len(recs)} records" + (f", {lost} qwords lost before the driver copied them" if lost else ""))
        if a.sites:
            for site, counts in sorted(_counts(recs).items(), key=lambda kv: -sum(kv[1].values())):
                shape = ", ".join(f"{n} args x{c}" for n, c in counts.most_common())
                print(f"  site 0x{site:09x}  {shape}  {guess.get(site, '(unidentified)')}")
            continue
        for ts, task, site, args in recs:
            flag = " ?" if task == 0xFF else ""
            note = f"  # {guess[site]}" if site in guess else ""
            print(f"  {ts / 1e9:14.6f}s site 0x{site:09x}{flag} " + " ".join(show(x) for x in args) + note)
    return 0


if __name__ == "__main__":
    sys.exit(main())
