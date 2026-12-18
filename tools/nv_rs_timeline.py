#!/usr/bin/env python3
"""Merge GSP-RM logs, a trace-cmd report and ioctl captures into one wall-clock timeline.

Sources:
  --gsp DIR|FILE   tools/nv_rs_logd.py output: a <root>/gsp/<bdf> directory (gsp-*.log.zst/.gz, then
                   current.log) or single files. Columns: host UTC, host CLOCK_MONOTONIC ns, GSP ns, ring, text.
  --trace FILE     `trace-cmd report` text of a recording made with `-C mono` (as nv_rs_logd.py --trace does).
  --ioctl FILE@START  tools/ioctl_capture/nv_ioctl_capture.c jsonl. Its records carry seq, tid and dur_ns but no
                   absolute time, so START (UTC ISO or epoch seconds) is when the capture began, and each
                   record is placed at START + the summed dur_ns of the records before it: an estimate that
                   keeps the capture's own order (marked '~').

Clocks: a GSP timestamp is GSP ns, not host time. The daemon stamps each record with the end of the poll that
read it, so host - GSP is an upper bound of the true offset at every line; the offset used is its minimum,
per GSP boot (a new boot begins where the GSP timestamp goes backwards). Trace timestamps are CLOCK_MONOTONIC;
they are moved to wall time by the median (wall - monotonic) of the GSP log lines, else this host's current one.
GSP logs that span several host boots (or a suspend: (wall - monotonic) values more than a second apart) do not
tell which one a trace was recorded in: then --trace-offset gives its (wall - monotonic) ns.

Usage: nv_rs_timeline.py --gsp /var/log/nvidia_rs/gsp/0000:01:00.0 [--trace report.txt]
                         [--ioctl cap.jsonl@2027-01-01T10:00:00Z] [--since T] [--until T] [--trace-offset NS]
"""
import argparse
import datetime
import glob
import gzip
import json
import os
import re
import statistics
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from nv_rs_logd import iso_ns  # noqa: E402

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


def open_text(path):
    if path.endswith(".zst"):
        out = subprocess.run(["zstd", "-dc", path], check=True, capture_output=True).stdout
        return out.decode(errors="replace").splitlines()
    if path.endswith(".gz"):
        with gzip.open(path, "rt", errors="replace") as f:
            return f.read().splitlines()
    with open(path, errors="replace") as f:
        return f.read().splitlines()


def gsp_files(path):
    if os.path.isdir(path):
        return sorted(glob.glob(os.path.join(path, "gsp-*.log.*"))) + glob.glob(os.path.join(path, "current.log"))
    return [path]


def gsp_events(path):
    """(host ns, text) per line of one nv_rs_logd.py directory or file, and its (wall - mono) samples."""
    label = os.path.basename(os.path.normpath(path)) if os.path.isdir(path) else os.path.basename(path)
    rows, clock = [], []
    for f in gsp_files(path):
        try:
            text = open_text(f)
        except (FileNotFoundError, subprocess.CalledProcessError):
            if os.path.exists(f):
                raise
            print(f"nv_rs_timeline: {f}: deleted while reading (budget), skipped", file=sys.stderr)
            continue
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
            clock.append(wall - mono)
            rows.append((wall, gsp, f"gsp    {label} {cols[3]} " + (f"gsp={gsp} " if gsp is not None else "")
                         + (cols[4] if len(cols) > 4 else "")))
    # per GSP boot, the smallest (host - GSP) is the tightest offset. The rings of one poll are read at slightly
    # different times, so the GSP time may step back a little between polls; a step back of over 10 ms is taken
    # as a new boot (shortcut: not measured on hardware; raise it if one boot splits often). A false split only
    # gives the lines after it a looser minimum (later by up to one poll's lag); a missed reset would move the
    # new boot's records by the old boot's offset.
    offsets, boot, last = [], 0, None
    for wall, gsp, _ in rows:
        if gsp is None:
            offsets.append(None)
            continue
        if last is not None and gsp < last - 10_000_000:
            boot += 1
            last = gsp
        else:
            last = gsp if last is None else max(last, gsp)
        offsets.append(boot)
    best = {}
    for (wall, gsp, _), b in zip(rows, offsets):
        if b is not None:
            best[b] = min(best.get(b, wall - gsp), wall - gsp)
    events = [(wall if b is None else gsp + best[b], text) for (wall, gsp, text), b in zip(rows, offsets)]
    return events, clock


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
    with open(path) as f:
        for n, line in enumerate(f, 1):
            if not line.strip():
                continue
            try:
                r = json.loads(line)
            except ValueError as e:
                print(f"nv_rs_timeline: {path}:{n}: skipped ({e})", file=sys.stderr)
                continue
            out.append((t, f"ioctl~ seq={r.get('seq')} tid={r.get('tid')} {r.get('dev')} nr={r.get('nr')} "
                           f"rc={r.get('rc')} errno={r.get('errno')} dur={r.get('dur_ns')}ns"))
            t += int(r.get("dur_ns") or 0)
    return out


def trace_offset(samples):
    """The median (wall - monotonic) of `samples` when they come from one host boot (no gap over a second
    between sorted values: NTP slews by less), None for none; SystemExit when they span several."""
    boots = []
    for x in sorted(samples):
        if boots and x - boots[-1][-1] <= 1_000_000_000:
            boots[-1].append(x)
        else:
            boots.append([x])
    if len(boots) > 1:
        raise SystemExit("nv_rs_timeline: the GSP logs span host boots or suspends with (wall - monotonic) "
                         + ", ".join(f"{int(statistics.median(b))} ns" for b in boots)
                         + "; give the trace's with --trace-offset")
    return int(statistics.median(boots[0])) if boots else None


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
    for p in a.gsp:
        events, samples = gsp_events(p)
        sources.append(events)
        clock += samples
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
