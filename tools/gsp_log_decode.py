#!/usr/bin/env python3
"""Decode the debugfs GSP-RM log stream (/sys/kernel/debug/nvidia_rs/<bdf>/gsp_logs).

The stream is what `Ga10xGsp::log_read` emits: per LibOS log ring a 24-byte header (name NUL-padded
to 8 bytes, ring byte size LE, qwords lost LE) and the ring: `put: u64` (qwords ever written), then a
circular `data[(size >> 3) - 1]`. The kernel serves its host mirror of each ring (128 GSP rings long,
copied at every RPC wait and event drain), so a read holds minutes of records, not one burst; `lost`
counts qwords GSP-RM overwrote before the driver copied them (their slots hold LOG_LOST_POISON, which
ends a walk). A record is `args..., metadata VA, timestamp` (liblogdecode.c, libos_log.h).

Two record formats exist. LibOS3 GSP-RM packs [63:56] task id and [55:48] record qwords into the metadata
word (`LIBOS_LOG_METADATA_TOTAL_ARGS`, the walk of `gsp_boot::LibosLogCursor::drain`). LibOS2 (580 GSP-RM on
TU10x) writes the bare metadata VA and keeps the argument count in the stripped metadata
(`gsp_log_*.bin`, not shipped). For that format the walk finds the previous record's
(metadata VA, timestamp) pair: timestamps are monotonic ns and metadata VAs lie in the image's logging
range. Two arguments can look like such a pair; of several pairs in reach the newest one counts, since an
argument is hardly ever a time between the two records. A call site always has the same argument count, so
each site takes its most frequent count.

Without `gsp_log_*.bin` a record prints as its call site and raw arguments; `--sites` groups them.

Arguments that point into the GSP-RM image's read-only data are resolved against the firmware file
(`--fw`), so string arguments (function names, tags) print as text.

Call sites are annotated from tools/gsp_log_sites.tsv: our best guess of what each site prints, keyed by
the firmware's `.fwversion` (site addresses change with every build). Grow it as sites are identified.

Decode the debugfs file itself where you can: only then are slots found that were refilled while it was read.
A copy made with `cat` can hold a record with newer arguments.

Usage: gsp_log_decode.py gsp_logs [--fw gsp_tu10x.bin] [--ring LOGRM] [--last N] [--sites]
"""
import argparse
import collections
import functools
import os
import struct
import sys


# Mirror slots of qwords GSP-RM overwrote before the copy (`LOG_LOST_POISON` in ga10x_gsp.rs). Zero is a
# legal LibOS2 argument, so lost slots cannot be zero if a split is to keep zero-valued arguments.
LOG_LOST_POISON = 0x4C4F_5354_0000_0001

HDR = 24


class TruncatedRing(ValueError):
    """The capture ends before a ring's declared payload."""


def ring_header(hdr):
    """(name, ring byte size, qwords lost) of one 24-byte stream header."""
    size, lost = struct.unpack_from("<QQ", hdr, 8)
    return hdr[:8].rstrip(b"\0").decode("ascii", "replace"), size, lost


def rings(data):
    off = 0
    while off + HDR <= len(data):
        name, size, lost = ring_header(data[off:off + HDR])
        body = off + HDR
        if body + size > len(data):
            raise TruncatedRing(f"{name}: declared {size} bytes, {len(data) - body} present")
        yield name, data[body:body + size], lost
        off = body + size
    if off != len(data):
        raise TruncatedRing(f"trailing {len(data) - off} bytes are not a complete ring")


def _read_all(f):
    return b"".join(iter(lambda: f.read(1 << 20), b""))


def capture(path):
    """The stream in `path`. debugfs serves it in chunks and the driver goes on copying between them, so it is read
    twice: a slot that differs the second time is marked lost, which also finds a GSP-RM boot between two chunks of the
    first read, and so are the slots refilled since each ring's `put` was read. The marked slots are added to the
    header's lost count. A saved capture does not change and comes back as it is, and so does a pipe, which cannot be
    read twice.

    When GSP-RM is torn down between the two reads, a ring can be gone, have another size (the kept mirror instead of
    the live ring) or not be readable any more. Such a ring is kept as first read, with a warning."""
    with open(path, "rb", buffering=0) as f:
        data = bytearray(_read_all(f))
        if not f.seekable():
            return bytes(data)
        try:
            f.seek(0)
            after = _read_all(f)
        except OSError:
            after = b""
    if after == data:
        return after
    later = {}
    try:
        later.update(((name, len(ring)), ring) for name, ring, _ in rings(after))
    except TruncatedRing:
        pass  # the rings before the cut are still compared
    off, unchecked = 0, []
    while off + HDR + 8 <= len(data):
        name, size, lost = ring_header(data[off:off + HDR])
        put = struct.unpack_from("<Q", data, off + HDR)[0]
        ring, cap = off + HDR, (size >> 3) - 1
        off = ring + size
        if cap <= 0 or not put or off > len(data):
            continue
        again = later.get((name, size))
        if again is None:
            unchecked.append(name)
            continue
        if data[ring:off] == again:
            continue
        now = struct.unpack_from("<Q", again)[0]
        # below this the slots were refilled
        refilled = put if now < put else log_intact_from(size, put, now)
        floor = max(0, put - cap)
        _, _, q = _ring_reader(data[ring:off])
        _, _, q_again = _ring_reader(again)
        bad = {i for i in range(floor, put) if i < refilled or q(i) != q_again(i)}
        for i in _whole_packed_records(q, q_again, put, floor, bad):
            if q(i) != LOG_LOST_POISON:
                struct.pack_into("<Q", data, ring + slot(i, cap), LOG_LOST_POISON)
                lost += 1
        struct.pack_into("<Q", data, ring - 8, lost)
    if unchecked:
        print(f"gsp_log_decode: {', '.join(unchecked)}: gone or replaced before the second read (GSP-RM torn down?); "
              "a record may hold newer arguments", file=sys.stderr)
    return bytes(data)


# The stripped logging metadata sits above every section the GSP-RM image keeps (.fwimage ELF ends near
# 0x5d93000); string and code pointers passed as arguments fall below it.
META_LO, META_HI = 0x5c0_0000, 0x680_0000
MAX_ARGS = 20  # LIBOS_LOG_MAX_ARGS
RECORD_MAX_QWORDS = MAX_ARGS + 2
# Ring sizes GSP-RM writes itself, served when there is no host mirror (SD-13). A mirror is 128 rings long.
LIVE_RING_BYTES = (0x1_0000, 0x1000)


def log_intact_from(size, put, put_after):
    """Oldest qword below `put` that was still in a ring of `size` bytes when `put_after` was read. In a live ring
    GSP-RM may also have overwritten one record's worth before it publishes `put`; a mirror's `put` moves with its slots."""
    in_flight = RECORD_MAX_QWORDS if size in LIVE_RING_BYTES else 0
    return min(put, max(0, put_after + in_flight - (size // 8 - 1)))


def slot(i, cap):
    """Byte offset in a ring (after `put`) of absolute qword index `i`."""
    return 8 * (1 + i % cap)


def _ring_reader(ring):
    cap = (len(ring) >> 3) - 1
    put = struct.unpack_from("<Q", ring, 0)[0]
    return cap, put, lambda i: struct.unpack_from("<Q", ring, slot(i, cap))[0]


def records(ring, lost=0):
    """Records still in the ring, oldest first, as (timestamp, task, site, args). `lost` is the stream header's
    count: a ring that never wrapped and lost nothing starts with a record at qword 0."""
    if len(ring) < 24:
        return []
    cap, put, q = _ring_reader(ring)
    recs, _, _ = RingCursor().advance(q, put, max(0, put - cap), lost)
    return recs


def walk(q, put, floor, stop=None, start=None, newest=None):
    """Records ending after absolute qword `stop` (default `floor`), oldest first, raw (no `_vote`), and where
    the walk ended and whether the ring is the packed format. `q(i)` reads absolute qword `i`; `floor` is the
    oldest one readable, which a LibOS2 walk may peek below `stop` to find the previous record's end; `start`,
    if known, is a qword where a record begins (an earlier `put`, or 0 of a ring that lost nothing); `newest`, if
    known, is the timestamp of the record after `put`, which no record here may exceed."""
    stop = floor if stop is None else max(stop, floor)
    # Format comes from the intact metadata at `put`, including a resume below a poisoned tail.
    packed = put >= stop + 2 and 2 <= (q(put - 2) >> 48) & 0xFF <= 22
    out = []
    cur = put
    while cur >= stop + 2:
        ts, meta = q(cur - 1), q(cur - 2)
        # a timestamp newer than the record after it: slots refilled since `put` was read
        if newest is not None and ts > newest:
            break
        if packed:
            n = (meta >> 48) & 0xFF
            if not 2 <= n <= 22 or cur < stop + n:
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
        if base < stop:
            break
        args = [q(base + i) for i in range(n - 2)]
        # A loss gap is marked per qword, so it can end inside a record.
        if LOG_LOST_POISON in (ts, meta, *args):
            break
        out.append((ts, task, site, args))
        newest, cur = ts, base
    out.reverse()
    return out, cur, packed


class RingCursor:
    """Incremental decode of one ring whose `put` only grows: each `advance` returns the records written
    since the previous one. LibOS2 argument-count votes accumulate across calls."""

    def __init__(self, seen=0):
        self.seen = seen
        self.tail_lost = False  # the last `advance` could not decode the newest record
        self.by_site = collections.defaultdict(collections.Counter)

    def advance(self, q, put, floor, lost=None):
        """(records, skipped qwords, undecoded spans). `skipped` counts qwords overwritten before this cursor saw
        them; `lost` is the stream header's count (0: a ring that never wrapped starts with a record at qword 0).
        A walk that stops early, at slots the driver filled with LOG_LOST_POISON for records GSP-RM overwrote
        before it copied them, resumes below the poison (their lower edge was an earlier `put`, so a record
        boundary) and below a packed record that lost arguments; the (lo, hi) qword spans it could not decode are
        returned, except an unmarked rest at the ring's oldest edge when no record is known to begin there."""
        if put < self.seen:  # the ring started over (GSP-RM booted again)
            self.seen = 0
        stop = max(self.seen, floor)
        skipped = stop - self.seen
        start = stop if stop == self.seen > 0 else 0 if stop == 0 and lost == 0 else None
        self.seen, self.tail_lost = put, False
        if put <= stop:
            return [], skipped, []
        recs, end, packed = walk(q, put, floor, stop, start)
        self.tail_lost = end == put
        spans, hi = [], end
        while end > stop:
            lo = _poison_floor(q, end, stop)
            if lo is None:
                break
            more, end, packed_below = walk(q, lo, floor, stop, start, recs[0][0] if recs else None)
            packed = packed or packed_below
            spans.append((lo, hi))
            recs = more + recs
            hi = end
        if hi > stop:
            spans.append((stop, hi))
        if spans and spans[-1][0] == stop and start is None and LOG_LOST_POISON not in map(q, range(*spans[-1])):
            spans.pop()
        if not packed:
            for _, _, site, args in recs:
                self.by_site[site][len(args)] += 1
            recs = _vote(recs, self.by_site)
        return recs, skipped, spans[::-1]


def _poison_floor(q, end, stop):
    """Absolute index of the oldest qword in the nearest poison run below `end` (not below `stop`), or None.
    The walk resumes with `put` at that index, so records below the gap are still decoded. A packed record that ends
    at `end` says where it starts: the walk never resumes among its arguments."""
    n = (q(end - 2) >> 48) & 0xFF if end >= stop + 2 else 0
    i = end - 1
    while i >= stop:
        if q(i) == LOG_LOST_POISON:
            while i > stop and q(i - 1) == LOG_LOST_POISON:
                i -= 1
            if 2 <= n <= RECORD_MAX_QWORDS:
                i = min(i, end - n)
            return i if i >= stop else None
        i -= 1
    return None


def _whole_packed_records(q, q_again, end, floor, bad):
    """`bad` and every other qword of the packed records it hits: what is left of a record that lost its metadata could
    decode as another record. Metadata that is invalid in the first read is taken from the second, `q_again`."""
    out = set(bad)
    while end is not None and end >= floor + 2:
        n = (q(end - 2) >> 48) & 0xFF
        if not 2 <= n <= RECORD_MAX_QWORDS:
            n = (q_again(end - 2) >> 48) & 0xFF
        if 2 <= n <= RECORD_MAX_QWORDS and end - n >= floor:
            record = range(end - n, end)
            if not bad.isdisjoint(record):
                out.update(record)
            end -= n
        else:
            end = _poison_floor(q, end, floor)
    return out


def _unpacked_len(q, cur, floor, ts, start=None):
    """Record qwords ending at `cur`: the newest earlier (metadata VA, timestamp) pair in reach ends the previous
    record (the nearest one can be two arguments), or `start`, a qword known to begin a record. None when neither is
    in reach (the ring's oldest, overwritten edge)."""
    found, newest = None, 0
    for n in range(2, RECORD_MAX_QWORDS + 1):
        end = cur - n
        pts, pmeta = (q(end - 1), q(end - 2)) if end - 2 >= floor else (0, 0)
        is_site = META_LO <= pmeta < META_HI
        if is_site and newest < pts <= ts:
            found, newest = n, pts
        if end == start:
            return found or n
        if end - 2 < floor:
            if start is not None and end > start:
                continue  # no room for a pair, but the known start is further down
            break
        # a newer predecessor: oldest slots were refilled during the capture
        if LOG_LOST_POISON in (pmeta, pts) or is_site and pts > ts:
            break
    return found


def _vote(recs, by_site):
    """Re-split nothing; only flag records whose argument count disagrees with their site's usual one."""
    usual = {}
    for site, counts in by_site.items():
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


SITES_DB = os.path.join(os.path.dirname(__file__), "gsp_log_sites.tsv")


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
    @functools.lru_cache(maxsize=1 << 16)
    def lookup(va):
        for base, data in spans:
            if base <= va < base + len(data):
                end = data.find(b"\0", va - base)
                text = data[va - base:end if end >= 0 else len(data)]
                if len(text) >= 2 and all(32 <= c < 127 for c in text):
                    return text.decode()
        return None
    return lookup


def annotators(fw):
    """(show(arg) -> str, site -> guess) for firmware file `fw` ('' or None: raw hex, no guesses)."""
    text = firmware_strings(fw) if fw else (lambda va: None)
    guess = site_guesses(SITES_DB, firmware_version(fw)) if fw else {}
    return (lambda x: f'"{text(x)}"' if text(x) else f"0x{x:x}"), guess


def describe(task, site, args, show, guess):
    """One record without its timestamp: site, '?' when its argument count is unusual, args, site guess."""
    flag = " ?" if task == 0xFF else ""
    note = f"  # {guess[site]}" if site in guess else ""
    return f"site 0x{site:09x}{flag} " + " ".join(show(x) for x in args) + note


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("stream")
    ap.add_argument("--ring", help="only this ring (LOGINIT, LOGRM, ...)")
    ap.add_argument("--last", type=int, default=0, help="only the newest N records per ring")
    ap.add_argument("--sites", action="store_true", help="count records per call site instead of listing")
    ap.add_argument("--fw", default="/lib/firmware/nvidia/580.178.04/gsp_tu10x.bin",
                    help="GSP firmware the log came from, to print string arguments ('' to skip)")
    a = ap.parse_args()
    show, guess = annotators(a.fw)
    data = capture(a.stream)
    try:
        ring_list = list(rings(data))
    except TruncatedRing as e:
        print(f"gsp_log_decode: incomplete capture: {e}", file=sys.stderr)
        return 1
    for name, ring, lost in ring_list:
        if a.ring and name != a.ring:
            continue
        recs = records(ring, lost)
        if a.last:
            recs = recs[-a.last:]
        print(f"== {name}: {len(recs)} records" + (f", {lost} qwords lost" if lost else ""))
        if a.sites:
            for site, counts in sorted(_counts(recs).items(), key=lambda kv: -sum(kv[1].values())):
                shape = ", ".join(f"{n} args x{c}" for n, c in counts.most_common())
                print(f"  site 0x{site:09x}  {shape}  {guess.get(site, '(unidentified)')}")
            continue
        for ts, task, site, args in recs:
            print(f"  {ts / 1e9:14.6f}s " + describe(task, site, args, show, guess))
    return 0


if __name__ == "__main__":
    sys.exit(main())
