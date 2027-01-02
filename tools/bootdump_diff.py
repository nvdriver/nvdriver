#!/usr/bin/env python3
"""Field-by-field diff of two GSP-RM boot-input dumps (stock 620.73.04 vs ours, Turing).

Both drivers print the boot inputs to dmesg, one tag per structure:

    <PREFIX> <tag> <byte-offset> <hex bytes>        (blob, 16 bytes per line, the last may be shorter)
    <PREFIX> <tag> = 0x...                          (scalar)

The stock build (an instrumented OGKM build, docs/GSP_BOOT_DUMP.md) uses `NVRS-STOCKDUMP`, ours uses
`NVRS-OURDUMP`. This tool reassembles the bytes of each tag in each capture and prints a
field-by-field diff of WPRMETA (GspFwWprMeta, 256 B), GSPARGS (GSP_ARGUMENTS_CACHED) and
LIBOSARGS (LibosMemoryRegionInitArgument[], 32 B each, up to the all-zero terminator).
The field offsets and the structure sizes are the compiler's, from
analysis/driver-profiles/<release>/facts.json (`--release`, default 620.73.04).

The stock printer pads the last line of a blob to 16 bytes with zeros, ours prints only the
bytes that are left: both are compared as the structure's own size. SYSINFO.count and
REGISTRY.size are stock-only tags (GMCAPI folds both into GSP_INIT): with `--scalars` they are
listed as not comparable.

Fields that hold addresses (sysmem pointers, physical addresses, FB layout offsets) are
expected to differ between boots and drivers: they are shown and marked `addr`, and do not
count as mismatches. Every other field (sizes, flags, constants) should match; a difference
there is marked `DIFF` and counted in the summary.

A capture may hold several boot attempts (a log across reloads). nvidia_rs starts each with a
BOOT.start_ns record, Booter and FMC boots alike. Where such a record is missing (stock, older
captures, a lost line) the start of an attempt is inferred: both printers emit the records of an
attempt in one order (RECORD_ORDER), each record once, so a record that goes back in that order or
comes again starts a new attempt, and so does the content of a region whose read had failed. Only
the INITDONE.wait_* records repeat, once a second, and a stock patch may print MSGQ.* from the
status queue wait loop, after the Booter. A retry whose lost first
records are just those the attempt before it had cannot be told from that attempt. The report says
when the start of the compared attempt was inferred. Only the last attempt of each capture is
compared, and the report says how many there were. The records carry no device: capture one GPU (an
interleaved multi-GPU log cannot be told apart).

Usage:
    python3 tools/bootdump_diff.py STOCK_DMESG OUR_DMESG
        [--prefix-stock NVRS-STOCKDUMP] [--prefix-ours NVRS-OURDUMP] [--scalars] [--release 620.73.04]

Exit status: 0 after a successful parse (differences are informational), 2 on bad
arguments or an unreadable file.
"""
import argparse
import json
from pathlib import Path
import re
import sys

DEFAULT_PREFIX_STOCK = "NVRS-STOCKDUMP"
DEFAULT_PREFIX_OURS = "NVRS-OURDUMP"

# Field tables: (offset, name, size in bytes, is_addr). A size above 8 prints as hex bytes. The offsets of
# GspFwWprMeta and GSP_ARGUMENTS_CACHED are the compiler's, from analysis/driver-profiles/<release>/facts.json
# (tools/gmc_facts.py FACTS: `wpr.*`, `args.*`); the sizes and the address flags are those of the member types.
# Bytes that no member below covers (padding, reserved fields, the union members this tool does not name) are
# compared as raw `(gap)` fields.
DEFAULT_RELEASE = "620.73.04"
FACTS_ROOT = Path(__file__).resolve().parents[1] / "analysis" / "driver-profiles"

# (member of GspFwWprMeta, size, is_addr)
WPRMETA_MEMBERS = [
    ("magic", 8, False), ("revision", 8, False),
    ("sysmemAddrOfRadix3Elf", 8, True), ("sizeOfRadix3Elf", 8, False),
    ("sysmemAddrOfBootloader", 8, True), ("sizeOfBootloader", 8, False),
    ("bootloaderCodeOffset", 8, False), ("bootloaderDataOffset", 8, False),
    ("bootloaderManifestOffset", 8, False),
    ("sysmemAddrOfSignature", 8, True), ("sizeOfSignature", 8, False),
    ("gspFwRsvdStart", 8, True), ("nonWprHeapOffset", 8, True),
    ("nonWprHeapSize", 8, False), ("gspFwWprStart", 8, True),
    ("gspFwHeapOffset", 8, True), ("gspFwHeapSize", 8, False),
    ("gspFwOffset", 8, True), ("bootBinOffset", 8, True),
    ("frtsOffset", 8, True), ("frtsSize", 8, False),
    ("gspFwWprEnd", 8, True), ("fbSize", 8, False),
    ("vgaWorkspaceOffset", 8, True), ("vgaWorkspaceSize", 8, False),
    ("bootCount", 8, False),
    ("sysmemAddrOfCrashReportQueue", 8, True), ("sizeOfCrashReportQueue", 4, False),
    ("gspFwHeapVfPartitionCount", 1, False), ("flags", 1, False), ("pagingConfig", 2, False),
    ("pmuReservedSize", 4, False), ("verified", 8, False),
]

# (fact, displayed name, size, is_addr) of GSP_ARGUMENTS_CACHED. The message queue arguments are shown as `msgq.*`.
GSPARGS_SCALARS = [
    ("args.magic", "magic", 4, False), ("args.size", "size", 2, False), ("args.flags", "flags", 8, False),
    ("args.mq.flags", "msgq.flags", 8, False), ("args.mq.sharedMemPhysAddr", "msgq.sharedMemPhysAddr", 8, True),
    ("args.mq.cmdQueueOffset", "msgq.cmdQueueOffset", 8, False),
    ("args.mq.statQueueOffset", "msgq.statQueueOffset", 8, False),
    ("args.mq.queueElementHdrSize", "msgq.queueElementHdrSize", 4, False),
    ("args.mq.queueElementSizeMin", "msgq.queueElementSizeMin", 4, False),
    ("args.mq.queueElementSizeMax", "msgq.queueElementSizeMax", 4, False),
    ("args.mq.queueHeaderAlign", "msgq.queueHeaderAlign", 4, False),
    ("args.mq.queueElementAlign", "msgq.queueElementAlign", 4, False),
    ("args.mq.pageTableEntryCount", "msgq.pageTableEntryCount", 4, False),
    ("args.srInitArguments", "srInitArguments", 16, False), ("args.gpuInstance", "gpuInstance", 4, False),
]
# (fact, name, name of the address member): each is {pa or radix3, size}. A member the release lacks has no fact
# (`gmc_facts.OPTIONAL_FACTS`), so its bytes stay a raw gap rather than being named after a guess.
GSPARGS_PAIRS = [
    ("args.profilerArgs", "profilerArgs", "pa"), ("args.sysmemHeapArgs", "sysmemHeapArgs", "pa"),
    ("args.rmStateMonitorBufferArgs", "rmStateMonitorBufferArgs", "pa"),
    ("args.bindataArgs", "bindataArgs", "radix3"), ("args.vbiosOverrideArgs", "vbiosOverrideArgs", "pa"),
    ("args.ctxswDumpArgs", "ctxswDumpArgs", "radix3"),
]

# Stock tags that GMCAPI has no counterpart for: SYSINFO and REGISTRY are not built before Booter Load but fold
# into the GSP_INIT payload, so our dump has no such lines.
NOT_COMPARABLE_ON_GMCAPI = ("SYSINFO.count", "REGISTRY.size")


class NoFacts(Exception):
    """The release has no readable layout facts."""


def load_facts(release):
    """The `facts` dict of analysis/driver-profiles/<release>/facts.json; NoFacts when it has none."""
    path = FACTS_ROOT / release / "facts.json"
    try:
        return json.loads(path.read_text(encoding="utf-8"))["facts"]
    except (OSError, ValueError, KeyError) as e:
        raise NoFacts("bootdump_diff: no layout facts of release %s (%s): %s" % (release, path, e)) from e


def with_gaps(fields, size):
    """`fields` in offset order, with a raw `(gap)` field for every byte range no field covers up to `size`."""
    out, pos = [], 0
    for off, name, width, is_addr in sorted(fields):
        if off > pos:
            out.append((pos, "(gap)", off - pos, False))
        out.append((off, name, width, is_addr))
        pos = max(pos, off + width)
    if size > pos:
        out.append((pos, "(gap)", size - pos, False))
    return out


def wprmeta_table(facts):
    """(fields, size) of GspFwWprMeta."""
    fields = [(facts["wpr." + m], m, width, is_addr) for m, width, is_addr in WPRMETA_MEMBERS]
    return with_gaps(fields, facts["wpr.sizeof"]), facts["wpr.sizeof"]


def gspargs_table(facts):
    """(fields, size) of GSP_ARGUMENTS_CACHED of the release."""
    size = facts["args.sizeof"]
    fields = [(facts[fact], name, width, is_addr) for fact, name, width, is_addr in GSPARGS_SCALARS]
    for fact, name, first in GSPARGS_PAIRS:
        if fact in facts:
            fields += [(facts[fact], "%s.%s" % (name, first), 8, True),
                       (facts[fact] + 8, name + ".size", 8, False)]
    return with_gaps(fields, size), size


# LibosMemoryRegionInitArgument, repeated every LIBOS_ENTRY_SIZE bytes.
LIBOS_ENTRY_SIZE = 32
LIBOS_FIELDS = [
    (0, "id8", 8, False), (8, "pa", 8, True), (16, "size", 8, False),
    (24, "kind", 1, False), (25, "loc", 1, False),
]
# with the bytes no member covers (26..31) as a raw gap
LIBOS_TABLE = with_gaps(LIBOS_FIELDS, LIBOS_ENTRY_SIZE)

# <prefix> <tag> <offset> <hex byte tokens>; the prefix may follow a dmesg timestamp.
_SCALAR_TAIL = re.compile(r"^=\s*(0[xX][0-9a-fA-F]+|[0-9]+)\s*$")
_BLOB_TAIL = re.compile(r"^(0[xX][0-9a-fA-F]+|[0-9]+)\s+((?:[0-9a-fA-F]{2}(?:\s+|$))+)\s*$")


class Dump:
    """The blobs and scalars of the last boot attempt of one capture, keyed by tag."""

    def __init__(self, attempts=1, inferred=False):
        self.blobs = {}    # tag -> {byte index: value}
        self.scalars = {}  # tag -> int
        self.attempts = attempts  # boot attempts in the capture (this is the last)
        self.inferred = inferred  # this attempt has no BOOT.start_ns record: its start was inferred

    def has(self, tag):
        return tag in self.blobs or tag in self.scalars

    def blob(self, tag):
        """Return (bytes list with None for missing bytes) of `tag`, or None if absent."""
        data = self.blobs.get(tag)
        if data is None:
            return None
        return [data.get(i) for i in range(max(data) + 1)] if data else []


# the record nvidia_rs starts each boot attempt with
ATTEMPT_START = "BOOT.start_ns"
# nvidia_rs prints a region it could not read as these two scalars, in place of its count and bytes.
READ_ERRORS = (".read_error_offset", ".read_error")


def _region(tag):
    return tuple(tag + suffix for suffix in READ_ERRORS) + (tag,)


# What ends the pre-Booter records of an attempt.
BOOTER_START = "BOOTERLOAD.t0_ns"
# Every record of one attempt in the order both printers emit them (`boot_dump_pre_booter` in
# kernel/gsp_boot_dump.rs; SYSINFO, REGISTRY and bootType are stock's alone).
RECORD_ORDER = (
    *_region("WPRMETA"), *_region("GSPARGS"),
    "LIBOSARGS.read_error_offset", "LIBOSARGS.read_error", "LIBOSARGS.count", "LIBOSARGS",
    *_region("MSGQ.cmd"), *_region("MSGQ.stat"),
    "SYSINFO.count", "SYSINFO", "REGISTRY.size", "REGISTRY",
    "BOOTERLOAD.sysmemAddrOfData", "BOOTERLOAD.mailbox0", "BOOTERLOAD.mailbox1", "BOOTERLOAD.frtsOffset",
    "BOOTERLOAD.frtsSize", "BOOTERLOAD.bootType",
    "WPR2.ADDR_LO", "WPR2.ADDR_HI", "WPR2.lo_val", "WPR2.hi_val", "WPR2.frtsOffset", "WPR2.frtsSize",
    "WPR2.gspFwWprStart", "WPR2.gspFwWprEnd", BOOTER_START,
    "BOOTERLOAD_RESULT.mailbox0", "BOOTERLOAD_RESULT.mailbox1", "BOOTERLOAD_RESULT.status",
    "INITDONE.wait_", "INITDONE.dt_ns", "INITDONE.mailbox0", "INITDONE.DEBUGINFO",
)
RANK = {tag: rank for rank, tag in enumerate(RECORD_ORDER)}
# printed once a second while an attempt waits, so they share one rank and may repeat
REPEATED_TAGS = "INITDONE.wait_"
# No structure compared here is that large: a higher offset is a garbled line, and its bytes count as missing.
MAX_BLOB_OFFSET = 1 << 20


def _number(text):
    """A decimal or 0x number; a leading zero, as a garbled line can have, is no error."""
    return int(text, 16 if text[:2].lower() == "0x" else 10)


def _rank(tag, last):
    """The place of `tag` in RECORD_ORDER, after a record of place `last`; -1 for one that cannot follow it."""
    booted = last >= RANK[BOOTER_START]
    if tag.startswith(REPEATED_TAGS):
        return RANK[REPEATED_TAGS]
    # older nvidia_rs captures have INITDONE.t0_ns last, newer ones before the wait
    if tag == "INITDONE.t0_ns":
        return max(last, RANK[BOOTER_START])
    if booted and tag.startswith("MSGQ."):
        return last
    # a record this tool does not know may stand anywhere before the Booter
    return RANK.get(tag, -1 if booted else last)


def parse_dump(lines, prefix):
    """Reassemble the blobs and scalars printed with `prefix` in `lines`, of the last boot attempt."""
    pattern = re.compile(re.escape(prefix) + r"\s+(\S+)(.*)$")
    records = [(m.group(1), m.group(2).strip()) for m in map(pattern.search, lines) if m]
    dump = Dump(attempts=0)
    last_tag, last_at, last_rank = None, -1, -1
    for tag, tail in records:
        s = _SCALAR_TAIL.match(tail)
        b = None if s else _BLOB_TAIL.match(tail)
        # a start record that was cut off still ends the attempt before it
        if not s and not b and tag != ATTEMPT_START:
            continue
        if tag.startswith("RESUME_BOOTERLOAD_RESULT."):
            continue
        started = tag == ATTEMPT_START
        at = _number(b.group(1)) if b else 0
        garbled = at > MAX_BLOB_OFFSET
        # the lines of a blob come together, in ascending order
        goes_on = b and tag == last_tag and at > last_at
        again = dump.has(tag) and not goes_on and not tag.startswith(REPEATED_TAGS)
        failed = (not tag.endswith(READ_ERRORS)
                  and any(dump.has(tag.removesuffix(".count") + suffix) for suffix in READ_ERRORS))
        if started or again or failed or _rank(tag, last_rank) < last_rank or dump.attempts == 0:
            dump = Dump(attempts=dump.attempts + 1, inferred=not started)
            last_rank = -1
        last_rank = _rank(tag, last_rank)
        last_at = at if not garbled else last_at if tag == last_tag else -1
        last_tag = tag
        if s:
            dump.scalars[tag] = _number(s.group(1))
        if not b:
            continue
        if garbled:
            continue
        values = [int(tok, 16) for tok in b.group(2).split()]
        buf = dump.blobs.setdefault(tag, {})
        for i, v in enumerate(values):
            buf[at + i] = v
    return dump


def field_bytes(blob, base, off, size):
    """Bytes [base+off, base+off+size) of `blob`, or None if any is missing."""
    lo = base + off
    if blob is None or lo + size > len(blob):
        return None
    chunk = blob[lo:lo + size]
    return None if any(v is None for v in chunk) else chunk


def render(chunk):
    """Hex text of a field: little-endian integer for up to 8 bytes, byte string above."""
    if chunk is None:
        return "n/a"
    if len(chunk) <= 8:
        return "0x%0*x" % (2 * len(chunk), int.from_bytes(bytes(chunk), "little"))
    return " ".join("%02x" % v for v in chunk)


def ascii_hint(chunk):
    """The text of an 8-byte id field when it is printable, else ''."""
    if chunk is None:
        return ""
    # the id is ASCII packed big-endian into an integer that is stored little-endian (LOGINIT -> "TINIGOL\0")
    raw = int.from_bytes(bytes(chunk), "little").to_bytes(len(chunk), "big").lstrip(b"\0")
    if raw and all(0x20 <= c < 0x7f for c in raw):
        return ' "%s"' % raw.decode("ascii")
    return ""


class Tally:
    """Counts of matches, expected address differences and real mismatches."""

    def __init__(self):
        self.match = self.addr = self.diff = self.missing = 0

    def add(self, other):
        self.match += other.match
        self.addr += other.addr
        self.diff += other.diff
        self.missing += other.missing


def diff_fields(out, fields, stock, ours, tally, base=0, indent="  ", hints=()):
    """Print one line per field of `fields` read from the `stock` and `ours` byte lists."""
    for off, name, size, is_addr in fields:
        a = field_bytes(stock, base, off, size)
        b = field_bytes(ours, base, off, size)
        if a is None or b is None:
            status = "MISSING"
            tally.missing += 1
        elif a == b:
            status = "addr (same)" if is_addr else "match"
            tally.match += 1
        elif is_addr:
            status = "addr (differs, expected)"
            tally.addr += 1
        else:
            status = "DIFF"
            tally.diff += 1
        hint = ""
        if name in hints:
            hint = " [%s | %s ]" % (ascii_hint(a).strip() or "-", ascii_hint(b).strip() or "-")
        out.append("%s+%-4d %-31s stock=%-20s ours=%-20s %s%s"
                   % (indent, base + off, name, render(a), render(b), status, hint))


def without_line_padding(blob, size):
    """`blob` without the zero bytes that pad its last 16-byte line past `size`, which only the stock printer
    adds (ours prints what is left)."""
    if blob is not None and size < len(blob) <= -(-size // 16) * 16 and all(v == 0 for v in blob[size:]):
        return blob[:size]
    return blob


def absent(dump, tag):
    """Why `dump` has no bytes of `tag`: nvidia_rs prints <tag>.read_error (an errno) and <tag>.read_error_offset when
    it could not read the region; otherwise the lines are not in the capture."""
    err, off = dump.scalars.get(tag + ".read_error"), dump.scalars.get(tag + ".read_error_offset")
    if err is None and off is None:
        return "tag %s not found" % tag
    return "%s could not be read (errno %s at offset %s)" % (
        tag, "unknown" if err is None else err, "unknown" if off is None else "0x%x" % off)


def section_fixed(out, title, tag, fields, size, stock, ours):
    """Diff a fixed-size structure; returns its Tally."""
    tally = Tally()
    a, b = without_line_padding(stock.blob(tag), size), ours.blob(tag)
    out.append("== %s (%s, %d bytes) ==" % (title, tag, size))
    for who, blob, d in (("stock", a, stock), ("ours", b, ours)):
        if blob is None:
            out.append("  %s: %s" % (who, absent(d, tag)))
        elif len(blob) != size or None in blob:
            out.append("  %s: %d bytes reassembled%s (expected %d)"
                       % (who, len(blob), ", with gaps" if None in blob else "", size))
            if len(blob) > size:  # diff_fields() does not look past the structure
                tally.diff += 1
    if a is None and b is None:
        tally.missing += 1
        return tally
    diff_fields(out, fields, a, b, tally)
    return tally


def libos_entries(blob):
    """Split `blob` into 32-byte entries up to (excluding) the all-zero terminator: (entries, bytes of a trailing
    entry the capture holds only part of, 0 when there is none)."""
    entries = []
    pos = 0
    while blob is not None and pos + LIBOS_ENTRY_SIZE <= len(blob):
        chunk = blob[pos:pos + LIBOS_ENTRY_SIZE]
        if all(v == 0 for v in chunk):
            return entries, 0
        entries.append(chunk)
        pos += LIBOS_ENTRY_SIZE
    return entries, 0 if blob is None else len(blob) - pos


def section_libos(out, stock, ours):
    """Diff LIBOSARGS entry by entry; returns its Tally."""
    tally = Tally()
    out.append("== LibosMemoryRegionInitArgument[] (LIBOSARGS, %d bytes each) ==" % LIBOS_ENTRY_SIZE)
    a, b = stock.blob("LIBOSARGS"), ours.blob("LIBOSARGS")
    for who, blob, d in (("stock", a, stock), ("ours", b, ours)):
        if blob is None:
            out.append("  %s: %s" % (who, absent(d, "LIBOSARGS")))
    if a is None or b is None:
        tally.missing += 1
    if a is None and b is None:
        return tally
    (ea, pa), (eb, pb) = libos_entries(a), libos_entries(b)
    for who, entries, partial, d in (("stock", ea, pa, stock), ("ours", eb, pb, ours)):
        if partial:
            out.append("  %s: last entry incomplete (%d of %d bytes) MISSING" % (who, partial, LIBOS_ENTRY_SIZE))
            tally.missing += 1
        count = d.scalars.get("LIBOSARGS.count")
        if count is not None and count != len(entries):
            out.append("  %s: LIBOSARGS.count = %d but %d entries reassembled MISSING"
                       % (who, count, len(entries)))
            tally.missing += 1
    if tally.missing:
        out.append("  entry count: stock=%d ours=%d MISSING" % (len(ea), len(eb)))
    elif len(ea) == len(eb):
        out.append("  entry count: %d (match)" % len(ea))
    else:
        out.append("  entry count: stock=%d ours=%d DIFF" % (len(ea), len(eb)))
        tally.diff += 1
    for i in range(max(len(ea), len(eb))):
        out.append("  entry %d:" % i)
        diff_fields(out, LIBOS_TABLE, ea[i] if i < len(ea) else None,
                    eb[i] if i < len(eb) else None, tally, indent="    ", hints=("id8",))
    return tally


def section_scalars(out, stock, ours):
    """Print every scalar tag of either capture (informational, never counted)."""
    out.append("== scalars (informational) ==")
    for tag in sorted(set(stock.scalars) | set(ours.scalars)):
        a, b = stock.scalars.get(tag), ours.scalars.get(tag)
        status = "n/a" if a is None or b is None else ("same" if a == b else "differs")
        if tag in NOT_COMPARABLE_ON_GMCAPI:
            status = "not comparable on GMCAPI (folded into GSP_INIT)"
        out.append("  %-34s stock=%-20s ours=%-20s %s" % (
            tag, "n/a" if a is None else "0x%x" % a, "n/a" if b is None else "0x%x" % b, status))


def build_report(stock, ours, show_scalars=False, release=DEFAULT_RELEASE):
    """Return (report lines, total Tally) for two parsed dumps of `release`."""
    out, total = [], Tally()
    facts = load_facts(release)
    for who, d in (("stock", stock), ("ours", ours)):
        if d.attempts > 1 or d.inferred:
            out.append("%s: %d boot attempt%s in the capture, the last one compared%s" % (
                who, d.attempts, "s" if d.attempts > 1 else "",
                " (inferred: it has no BOOT.start_ns record)" if d.inferred else ""))
    fields, size = wprmeta_table(facts)
    total.add(section_fixed(out, "GspFwWprMeta", "WPRMETA", fields, size, stock, ours))
    out.append("")
    fields, size = gspargs_table(facts)
    total.add(section_fixed(out, "GSP_ARGUMENTS_CACHED", "GSPARGS", fields, size, stock, ours))
    out.append("")
    total.add(section_libos(out, stock, ours))
    if show_scalars:
        out.append("")
        section_scalars(out, stock, ours)
    out.append("")
    out.append("summary: %d match, %d addr differences (expected), %d DIFF, %d missing"
               % (total.match, total.addr, total.diff, total.missing))
    return out, total


def read_lines(path):
    """The lines of `path`; raises OSError if it cannot be read."""
    with open(path, "r", encoding="utf-8", errors="replace") as f:
        return f.read().splitlines()


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("stock", help="dmesg capture with the stock dump lines")
    ap.add_argument("ours", help="dmesg capture with our dump lines")
    ap.add_argument("--prefix-stock", default=DEFAULT_PREFIX_STOCK)
    ap.add_argument("--prefix-ours", default=DEFAULT_PREFIX_OURS)
    ap.add_argument("--scalars", action="store_true", help="also list the scalar tags")
    ap.add_argument("--release", default=DEFAULT_RELEASE,
                    help="release of both captures, whose layout facts give the field offsets (default %(default)s)")
    try:
        args = ap.parse_args(argv)
    except SystemExit as e:
        return 2 if e.code else 0
    try:
        stock = parse_dump(read_lines(args.stock), args.prefix_stock)
        ours = parse_dump(read_lines(args.ours), args.prefix_ours)
    except OSError as e:
        print("bootdump_diff: %s" % e, file=sys.stderr)
        return 2
    try:
        report, _ = build_report(stock, ours, args.scalars, args.release)
    except NoFacts as e:
        print(e, file=sys.stderr)
        return 2
    print("\n".join(report))
    return 0


if __name__ == "__main__":
    sys.exit(main())
