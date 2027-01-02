#!/usr/bin/env python3
"""Merge GSP-RM logs, a trace-cmd report and ioctl captures into one wall-clock timeline.

Sources:
  --gsp DIR|FILE   tools/nv_rs_logd.py output: a <root>/gsp/<bdf> directory (gsp-*.log.zst/.gz, then
                   current.log) or single files. Columns: host UTC, host CLOCK_MONOTONIC ns, GSP ns, ring, text.
  --trace FILE     `trace-cmd report` text of a recording made with `-C mono` (as nv_rs_logd.py --trace does).
  --ioctl FILE@START  tools/ioctl_capture/nv_ioctl_capture.c jsonl. START anchors the earliest t_ns (UTC ISO or epoch seconds).
                   Older captures use summed durations (marked '~').

Clocks: a GSP timestamp is GSP ns, not host time. The daemon stamps each record with the end of the poll that
read it, so host - GSP is an upper bound of the true offset at every line; the offset used is its minimum,
per GSP boot (a new boot begins where the GSP timestamp goes backwards, or where host CLOCK_MONOTONIC
decreases or (wall - monotonic) grows by more than a second, as after a host reboot or a suspend). Trace timestamps are CLOCK_MONOTONIC;
they are moved to wall time by the median (wall - monotonic) of the GSP log lines, else this host's current one.
GSP logs that span several host boots (or a suspend: (wall - monotonic) values more than a second apart) do not
tell which one a trace was recorded in: then --trace-offset gives its (wall - monotonic) ns.

Usage: nv_rs_timeline.py --gsp /var/log/nvidia_rs/gsp/0000:01:00.0 [--trace report.txt]
                         [--ioctl cap.jsonl@2027-01-01T10:00:00Z] [--since T] [--until T] [--trace-offset NS]
"""
import argparse
import collections
import datetime
import glob
import gzip
import io
import itertools
import json
import os
import re
import statistics
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from nv_rs_logd import COMPRESSED, HELD_NOTE, iso_ns  # noqa: E402

CLOCK_STEP_NS = 1_000_000_000  # (wall - monotonic) grows by more over a reboot or a suspend
GSP_STEP_NS = 10_000_000  # shortcut: not measured on hardware; raise it if one boot splits often
SNAPSHOT_TRIES = 100  # a pass is two directory listings; a rotation needs a full segment of new log
TRACE_LINE = re.compile(r"^\s*(?P<task>.+?)\s+\[(?P<cpu>\d+)\]\s+(?:\S+\s+)?(?P<ts>\d+\.\d+):\s+(?P<rest>.*)$")


def parse_time_ns(s):
    """UTC ns from epoch seconds or ISO 8601 (any fraction digits; no zone means local time)."""
    try:
        return _seconds_ns(s)
    except ValueError:
        pass
    m = re.fullmatch(r"([^.]+?)(?:\.(\d+))?(Z|[+-]\d\d:?\d\d)?", s)
    if not m:
        raise ValueError(f"not a time: {s!r}")
    zone = m.group(3) or ""
    base = datetime.datetime.fromisoformat(m.group(1) + ("+00:00" if zone == "Z" else zone))
    frac = int((m.group(2) or "").ljust(9, "0")[:9])
    return int(base.timestamp()) * 1_000_000_000 + frac


def _seconds_ns(text):
    sign = -1 if text[:1] == "-" else 1
    sec, _, frac = text[1:].partition(".") if text[:1] in "+-" else text.partition(".")
    return sign * (int(sec) * 1_000_000_000 + int(frac.ljust(9, "0")[:9]))


def norm_path(path):
    """Absolute path whose directory part is resolved through its symlinks, so `link/..` is the parent of the link's
    target. A file keeps its own name, even when that is a symlink; a directory is resolved as a whole."""
    if os.path.isdir(path):
        return os.path.realpath(path)
    return os.path.join(os.path.realpath(os.path.dirname(path) or "."), os.path.basename(path))


def read_text(path):
    if path.endswith(".zst"):
        out = subprocess.run(["zstd", "-dc", norm_path(path)], check=True, capture_output=True).stdout
        return out.decode(errors="replace")
    with (gzip.open(path, "rt", errors="replace") if path.endswith(".gz") else open(path, errors="replace")) as f:
        return f.read()


def open_text(path):
    return read_text(path).splitlines()


def _whole_lines(text):
    """The lines of a GSP log without an unfinished last one: the daemon may be in the middle of writing it."""
    return text[:text.rfind("\n") + 1].splitlines()


def _logical_gsp_seg(path):
    """The uncompressed segment name: `gsp-….log.gz` and `gsp-….log.zst` share `gsp-….log`."""
    for ext in COMPRESSED:
        if path.endswith(ext):
            return path.removesuffix(ext)
    return path


def _list_gsp_dir(path):
    """Logical names of the rotated segments, compressed or not (during a compression both files exist)."""
    base = glob.escape(path)
    names = glob.glob(os.path.join(base, "gsp-*.log")) + glob.glob(os.path.join(base, "gsp-*.log.*"))
    return sorted({_logical_gsp_seg(p) for p in names})


def _read_gsp_file(path):
    """Lines of a segment or `current.log`. The daemon publishes a segment's archive before it removes the raw
    file, so when `path` is gone its other forms are tried; without one the budget deleted the segment."""
    seg = _logical_gsp_seg(path)
    for p in dict.fromkeys((path, seg, *(seg + ext for ext in COMPRESSED))):
        try:
            text = read_text(p)
            # the daemon writes only to current.log; a finished segment keeps an unterminated last line
            return _whole_lines(text) if os.path.basename(p) == "current.log" else text.splitlines()
        except (FileNotFoundError, subprocess.CalledProcessError):
            if os.path.exists(p):
                raise
    print(f"nv_rs_timeline: {path}: deleted while reading (budget), skipped", file=sys.stderr)
    return []


def gsp_texts(path):
    """{logical file: lines} of one nv_rs_logd.py directory or file. The set of files is fixed before any is read:
    `current.log` is opened between two listings that show no new segment, and an open file keeps its records when
    a rotation renames it, so each record is in exactly one of them and later rotations do not matter. Without a
    `current.log` it is looked for again after the read: a rotation that failed gives it its name back."""
    if not os.path.isdir(path):
        return {_logical_gsp_seg(path): _read_gsp_file(path)}
    cur = os.path.join(path, "current.log")
    for _ in range(SNAPSHOT_TRIES):
        segs = _list_gsp_dir(path)
        missing = False
        try:
            newest = open(cur, errors="replace")
        except FileNotFoundError:  # not there yet, or between the two steps of a rotation
            newest, missing = io.StringIO(), True
        with newest:
            if set(_list_gsp_dir(path)) <= set(segs):
                texts = {seg: _read_gsp_file(seg) for seg in segs}
                if not (missing and os.path.exists(cur)):
                    return {**texts, cur: _whole_lines(newest.read())}
    raise SystemExit(f"nv_rs_timeline: {path}: rotated during each of {SNAPSHOT_TRIES} listings")


def gsp_gpu_key(path):
    """Directory that holds one GPU's segments: the path itself if it is a directory, else its parent."""
    path = norm_path(path)
    return path if os.path.isdir(path) else os.path.dirname(path)


def gsp_rows(f, text, label):
    """Raw (wall, gsp, mono, text, ring) rows of one file's lines, and its (wall - mono) samples."""
    rows, clock = [], []
    for n, line in enumerate(text, 1):
        cols = line.split(" ", 4)
        if len(cols) < 4:
            continue
        try:
            wall, mono = parse_time_ns(cols[0]), int(cols[1])
            gsp = None if cols[2] == "-" else int(cols[2])
        except ValueError as e:
            print(f"nv_rs_timeline: {f}:{n}: skipped ({e})", file=sys.stderr)
            continue
        clock.append((wall - mono, mono))
        rows.append((wall, gsp, mono, f"gsp    {label} {cols[3]} " + (f"gsp={gsp} " if gsp is not None else "")
                     + (cols[4] if len(cols) > 4 else ""), cols[3]))
    return rows, clock


def gsp_events_from_rows(rows):
    """Place GSP records on the host clock with one minimum offset per boot."""
    # per GSP boot, the smallest (host - GSP) is the tightest offset. The rings of one poll are read at slightly
    # different times, so the GSP time may step back a little between polls; a step back of over GSP_STEP_NS is
    # taken as a new boot. A ring that the daemon held back (HELD_NOTE) while it logged the others is compared only
    # with itself in the poll that logs it. The lines of one poll have the same stamps and belong to one boot. A host
    # reboot resets CLOCK_MONOTONIC, which can land the new GSP timestamp at or above the previous boot's largest
    # value, so a decrease of the host monotonic stamp also starts a new boot, and so does a growth of (wall -
    # monotonic), which a reboot adds the old boot's uptime to even if both clocks are past their old values by
    # the first line. It shrinks when a clock that was ahead is set back: the minimum offset corrects the lines
    # before that. A GSP-only restart that does not reboot the host still depends on the GSP
    # rollback test. A false split only gives the lines after it
    # a looser minimum (later by up to one poll's lag); a missed reset would move the new boot's records by
    # the old boot's offset.
    offsets, boot, last, prev = [], 0, {}, None  # last: the newest GSP time of each ring in this boot
    for (wall, mono), poll in itertools.groupby(rows, key=lambda r: (r[0], r[2])):
        poll = list(poll)
        records = [(gsp, ring) for _, gsp, _, _, ring in poll if gsp is not None]
        held = {ring for *_, text, ring in poll if text.endswith(HELD_NOTE)}
        newest = max(last.values(), default=0)
        if (prev is not None and (mono < prev[1] or wall - mono - (prev[0] - prev[1]) > CLOCK_STEP_NS)
                or any(gsp < (last.get(ring, gsp) if ring in held else newest) - GSP_STEP_NS for gsp, ring in records)):
            boot += 1
            last = {}
        prev = wall, mono
        for gsp, ring in records:
            last[ring] = max(last.get(ring, gsp), gsp)
        offsets += [None if r[1] is None else boot for r in poll]
    best = {}
    for (wall, gsp, *_), b in zip(rows, offsets):
        if b is not None:
            best[b] = min(best.get(b, wall - gsp), wall - gsp)
    return [(wall if b is None else gsp + best[b], text) for (wall, gsp, _, text, _), b in zip(rows, offsets)]


def gsp_gpu_groups(paths):
    """`--gsp` arguments keyed by GPU directory, in first-seen order."""
    groups = collections.OrderedDict()
    for p in paths:
        groups.setdefault(gsp_gpu_key(p), []).append(p)
    return groups


def gsp_events_for_members(members):
    """Events of one GPU from one or more directory/file arguments, with a shared per-boot offset."""
    key = gsp_gpu_key(members[0])
    label = os.path.basename(key.rstrip(os.sep)) or key
    texts = {}
    # the directory last: its snapshot replaces a file given beside it, which a rotation may have moved since
    for p in sorted(members, key=os.path.isdir):
        texts.update((norm_path(f), text) for f, text in gsp_texts(p).items())
    rows, clock = [], []
    for f in sorted(texts, key=lambda f: (os.path.basename(f) == "current.log", f)):
        part, samples = gsp_rows(f, texts[f], label)
        rows += part
        clock += samples
    return gsp_events_from_rows(rows), clock


def trace_events(path, wall_minus_mono):
    out = []
    for line in open_text(path):
        m = TRACE_LINE.match(line)
        if m:
            out.append((_seconds_ns(m["ts"]) + wall_minus_mono, f"trace  [{m['cpu']}] {m['task']} {m['rest']}"))
    return out


def ioctl_events(spec):
    path, sep, start = spec.rpartition("@")
    if not sep:
        raise SystemExit(f"nv_rs_timeline: --ioctl {spec}: the capture has no absolute time, give FILE@START")
    t, out = parse_time_ns(start), []
    calls = []
    with open(path) as f:
        for n, line in enumerate(f, 1):
            if not line.strip():
                continue
            try:
                r = json.loads(line)
            except ValueError as e:
                print(f"nv_rs_timeline: {path}:{n}: skipped ({e})", file=sys.stderr)
                continue
            calls.append(r)
    first = min((r["t_ns"] for r in calls if "t_ns" in r), default=0)
    start = t
    for r in calls:
        timed = "t_ns" in r
        if timed:
            t = start + r["t_ns"] - first
        out.append((t, f"ioctl{'' if timed else '~'} seq={r.get('seq')} tid={r.get('tid')} {r.get('dev')} nr={r.get('nr')} "
                       f"rc={r.get('rc')} errno={r.get('errno')} dur={r.get('dur_ns')}ns"))
        t += int(r.get("dur_ns") or 0)
    return out


def trace_offset(samples):
    """The median (wall - monotonic) of `samples` when they come from one host boot (no gap over a second
    between sorted values: NTP slews by less), None for none; SystemExit when they span several."""
    boots = []
    offsets = []
    for group in samples:
        prev = None
        for offset, mono in group:
            if prev is not None and mono < prev:
                raise SystemExit("nv_rs_timeline: host monotonic clock reset, give --trace-offset")
            prev = mono
            offsets.append(offset)
    for x in sorted(offsets):
        if boots and x - boots[-1][-1] <= CLOCK_STEP_NS:
            boots[-1].append(x)
        else:
            boots.append([x])
    if len(boots) > 1:
        raise SystemExit("nv_rs_timeline: the GSP logs span host boots or suspends with (wall - monotonic) "
                         + ", ".join(f"{statistics.median_low(b)} ns" for b in boots)
                         + "; give the trace's with --trace-offset")
    return statistics.median_low(boots[0]) if boots else None


def merge(sources, since=None, until=None):
    """Lines '<UTC> <text>' of all (t_ns, text) sources by time; equal times keep source order."""
    tagged = [(t, i, j, text) for i, src in enumerate(sources) for j, (t, text) in enumerate(src)
              if (since is None or t >= since) and (until is None or t <= until)]
    return [f"{iso_ns(t)} {text}" for t, _, _, text in sorted(tagged)]


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--gsp", action="append", default=[])
    ap.add_argument("--trace", action="append", default=[])
    ap.add_argument("--ioctl", action="append", default=[])
    ap.add_argument("--since", type=parse_time_ns)
    ap.add_argument("--until", type=parse_time_ns)
    ap.add_argument("--trace-offset", type=int, help="wall - CLOCK_MONOTONIC ns of the host boot the traces "
                    "were recorded in (needed when the GSP logs span several)")
    a = ap.parse_args()
    sources, clock = [], []
    for members in gsp_gpu_groups(a.gsp).values():
        events, samples = gsp_events_for_members(members)
        sources.append(events)
        clock.append(samples)
    if a.trace:
        offset = a.trace_offset if a.trace_offset is not None else trace_offset(clock)
        if offset is None:
            offset = time.time_ns() - time.monotonic_ns()
            print("nv_rs_timeline: no GSP log lines; trace times use this host's current wall - monotonic",
                  file=sys.stderr)
        sources += [trace_events(p, offset) for p in a.trace]
    sources += [ioctl_events(s) for s in a.ioctl]
    for line in merge(sources, a.since, a.until):
        print(line)
    return 0


if __name__ == "__main__":
    sys.exit(main())
