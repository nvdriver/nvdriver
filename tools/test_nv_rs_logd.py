#!/usr/bin/env python3
"""Host tests for tools/nv_rs_logd.py (incremental drain, rotation, budget) and tools/nv_rs_timeline.py."""
import glob
import gzip
import json
import os
import random
import struct
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gsp_log_decode as g  # noqa: E402
import nv_rs_logd as d  # noqa: E402
import nv_rs_timeline as tl  # noqa: E402


class Ring:
    """A LibOS log ring as the kernel's mirror serves it: put, then `cap` slots."""

    def __init__(self, name, cap, packed):
        self.name, self.cap, self.packed = name, cap, packed
        self.slots, self.put, self.ts, self.lost, self.written = [0] * cap, 0, 1_000_000, 0, []

    def record(self, site, args, task=3):
        self.ts += 1000 + len(self.written)
        meta = (task << 56 | (len(args) + 2) << 48 | site) if self.packed else site
        for v in args + [meta, self.ts]:
            self.slots[self.put % self.cap] = v
            self.put += 1
        self.written.append((self.ts, site, args))

    def zero(self, lo, hi):
        """What drain_logs does for qwords GSP-RM overwrote before the driver copied them."""
        for i in range(lo, hi):
            self.slots[i % self.cap] = 0

    def restart(self):
        self.slots, self.put = [0] * self.cap, 0

    def bytes(self):
        return struct.pack(f"<Q{self.cap}Q", self.put, *self.slots)


def write_stream(path, rings):
    with open(path, "wb") as f:
        for r in rings:
            body = r.bytes()
            f.write(r.name.encode().ljust(8, b"\0") + struct.pack("<QQ", len(body), r.lost) + body)


def parsed(lines):
    """(ring, ts, site, args) of the record lines, and the note lines."""
    recs, notes = [], []
    for line in lines:
        cols = line.split()
        if cols[2] == "-":
            notes.append(line)
            continue
        args = [int(x, 16) for x in cols[6:]]
        recs.append((cols[3], int(cols[2]), int(cols[5], 16), args))
    return recs, notes


class Drain(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = self.tmp.name
        self.path = os.path.join(self.dir, "gsp_logs")
        open(self.path, "wb").close()
        self.show, self.guess = g.annotators("")

    def tearDown(self):
        self.tmp.cleanup()

    def gpu(self, rotate=1 << 30, on_rotate=lambda: None):
        out = os.path.join(self.dir, "out")
        return d.Gpu("0000:01:00.0", self.path, out, d.Segments(out, "gsp", rotate, on_rotate),
                     self.show, self.guess)

    def run_polls(self, rings, polls, rng, gpu=None):
        gpu = gpu or self.gpu()
        lines = []
        for _ in range(polls):
            for r in rings:
                for _ in range(rng.randint(0, 5)):
                    site = rng.choice(r.sites)
                    r.record(site, [rng.randrange(1 << 40) for _ in range(r.nargs[site])])
            write_stream(self.path, rings)
            new = gpu.poll()
            gpu.segs.write(new)  # as the daemon's loop does
            gpu.save_state()
            lines += new
        return gpu, lines

    def rings(self):
        packed = Ring("LOGINIT", 61, True)
        packed.sites = [0x1000, 0x2000, 0x3000]
        unpacked = Ring("LOGRM", 67, False)
        unpacked.sites = [0x600_0000, 0x601_0000, 0x602_0000]
        for r in (packed, unpacked):
            r.nargs = {s: i for i, s in enumerate(r.sites)}
        return packed, unpacked

    def expect(self, ring, recs):
        got = [(ts, site, args) for name, ts, site, args in recs if name == ring.name]
        self.assertEqual(got, ring.written)

    def test_incremental_equals_written_across_wraps(self):
        rng = random.Random(1)
        packed, unpacked = self.rings()
        gpu, lines = self.run_polls([packed, unpacked], 200, rng)
        self.assertGreater(packed.put, 10 * packed.cap)  # wrapped many times
        recs, notes = parsed(lines)
        self.assertEqual(notes, [])
        self.expect(packed, recs)
        self.expect(unpacked, recs)
        # the last poll's tail matches a one-shot decode of the final stream
        with open(self.path, "rb") as f:
            data = f.read()
        for name, ring, _ in g.rings(data):
            one = [(ts, site, args) for ts, _, site, args in g.records(ring)]
            mine = packed.written if name == "LOGINIT" else unpacked.written
            self.assertEqual(one, mine[-len(one):])
        # lines carry host time, monotonic time and the GSP time, ordered by GSP time within a poll
        self.assertRegex(lines[0], r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{9}Z \d+ \d+ LOG")
        gpu.close()

    def test_restart_resume_and_reboot(self):
        rng = random.Random(2)
        packed, unpacked = self.rings()
        gpu, lines = self.run_polls([packed, unpacked], 20, rng)
        gpu.close()
        # a daemon restart resumes from state.json: nothing logged twice
        gpu, more = self.run_polls([packed, unpacked], 20, rng)
        recs, notes = parsed(lines + more)
        self.assertEqual(notes, [])
        self.expect(packed, recs)
        self.expect(unpacked, recs)
        # GSP-RM boots again: put starts over, every new record is logged
        before = len(packed.written)
        packed.restart()
        _, after = self.run_polls([packed], 5, rng, gpu)
        got = [(ts, site, args) for _, ts, site, args in parsed(after)[0]]
        self.assertEqual(got, packed.written[before:])
        gpu.close()

    def test_reboot_between_polls_to_the_same_put(self):
        packed, _ = self.rings()
        gpu = self.gpu()
        for _ in range(3):
            packed.record(0x1000, [1])
        write_stream(self.path, [packed])
        self.assertEqual(len(parsed(gpu.poll())[0]), 3)
        put, before = packed.put, len(packed.written)
        packed.restart()
        for _ in range(3):
            packed.record(0x2000, [2])
        self.assertEqual(packed.put, put)
        write_stream(self.path, [packed])
        got = [(ts, s, a) for _, ts, s, a in parsed(gpu.poll())[0]]
        self.assertEqual(got, packed.written[before:])
        gpu.close()

    def test_slots_lapped_while_reading_are_skipped(self):
        packed, _ = self.rings()
        gpu = self.gpu()
        packed.record(0x1000, [])
        write_stream(self.path, [packed])
        gpu.poll()
        for i in range(10):
            packed.record(0x2000, [i])
        write_stream(self.path, [packed])
        read = gpu.qwords

        def qwords_then_drain(*args):
            data = read(*args)
            for i in range(20):  # the driver copies 60 more qwords into the 61-slot mirror meanwhile
                packed.record(0x3000, [i, i])
            write_stream(self.path, [packed])
            return data
        gpu.qwords = qwords_then_drain
        recs, notes = parsed(gpu.poll())
        self.assertTrue(any("overwritten" in n for n in notes), notes)
        # only records whose slots the drain did not reach are logged
        self.assertEqual([(ts, s, a) for _, ts, s, a in recs], packed.written[11 - len(recs):11])
        self.assertLess(len(recs), 10)
        gpu.close()

    def test_overrun_and_lost_are_reported(self):
        packed, _ = self.rings()
        gpu = self.gpu()
        packed.record(0x1000, [])
        write_stream(self.path, [packed])
        gpu.poll()
        for _ in range(40):  # 120 qwords > cap
            packed.record(0x2000, [7])
        packed.lost = 5
        write_stream(self.path, [packed])
        recs, notes = parsed(gpu.poll())
        self.assertTrue(any("overwritten" in n for n in notes), notes)
        self.assertTrue(any("5 qwords lost" in n for n in notes), notes)
        self.assertEqual([(ts, s, a) for _, ts, s, a in recs], packed.written[-len(recs):])
        gpu.close()


    def test_records_below_a_zeroed_gap_are_kept(self):
        for packed, n_below in ((True, 20), (False, 20), (True, 0), (False, 0)):
            with self.subTest(packed=packed, n_below=n_below):
                ring = self.rings()[0 if packed else 1]
                ring.cap = 4000
                ring.slots = [0] * ring.cap
                gpu = self.gpu()
                for i in range(30):
                    ring.record(ring.sites[i % 3], [i + 1] * ring.nargs[ring.sites[i % 3]])
                write_stream(self.path, [ring])
                first, _ = parsed(gpu.poll())
                below = []
                for i in range(n_below):  # 0: the zeros reach down to the previous put
                    ring.record(ring.sites[1], [100 + i])
                    below.append(ring.written[-1])
                lo = ring.put
                for i in range(50):
                    ring.record(ring.sites[2], [200 + i, 7])
                ring.zero(lo, ring.put)
                gone = ring.put
                above = []
                for i in range(20):
                    ring.record(ring.sites[1], [300 + i])
                    above.append(ring.written[-1])
                write_stream(self.path, [ring])
                recs, notes = parsed(gpu.poll())
                got = [(ts, s, a) for _, ts, s, a in recs]
                # LibOS2 cannot end the oldest record above the gap (its predecessor is zeroed)
                self.assertEqual(got, below + (above if packed else above[1:]))
                self.assertEqual(len(notes), 1, notes)
                self.assertIn(f"qwords {lo}..{gone if packed else gone + 3}", notes[0])
                self.assertEqual(len(first) + len(got), len(ring.written) - 50 - (0 if packed else 1))
                gpu.close()

    def test_stream_through_rotation_and_budget(self):
        root = os.path.join(self.dir, "out")
        budget = 12_000
        rotations = []
        gpu = self.gpu(2000, lambda: (rotations.append(1), d.enforce_budget(root, budget)))
        packed, unpacked = self.rings()
        gpu, _ = self.run_polls([packed, unpacked], 300, random.Random(3), gpu)
        gpu.close()
        segs = sorted(glob.glob(os.path.join(root, "gsp-*.log.*")))
        self.assertTrue(segs, (len(rotations), os.listdir(root)))
        self.assertLess(len(segs), len(rotations))  # the oldest were deleted
        total = sum(os.path.getsize(os.path.join(root, f)) for f in os.listdir(root))
        self.assertLessEqual(total - os.path.getsize(os.path.join(root, "current.log")), budget)
        text = []
        for p in segs + [os.path.join(root, "current.log")]:
            text += tl.open_text(p)
        recs, notes = parsed(text)
        self.assertEqual(notes, [])
        for ring in (packed, unpacked):
            got = [(ts, site, args) for name, ts, site, args in recs if name == ring.name]
            self.assertTrue(got)
            self.assertEqual(got, ring.written[-len(got):])


class RotationBudget(unittest.TestCase):
    def check_rotation(self, zstd):
        saved = d.ZSTD
        d.ZSTD = zstd
        try:
            with tempfile.TemporaryDirectory() as root:
                rotations = []
                segs = d.Segments(os.path.join(root, "gsp", "bdf"), "gsp", 300, lambda: rotations.append(1))
                lines = [f"line {i} " + "x" * 40 for i in range(30)]
                for i in range(0, 30, 3):
                    segs.write(lines[i:i + 3])
                segs.close()
                ext = ".zst" if zstd else ".gz"
                done = sorted(glob.glob(os.path.join(root, "gsp", "bdf", "gsp-*.log" + ext)))
                self.assertGreaterEqual(len(done), 3)
                self.assertEqual(len(done), len(rotations))
                self.assertEqual(glob.glob(os.path.join(root, "gsp", "bdf", "gsp-*.log")), [])
                text = []
                for p in done + [os.path.join(root, "gsp", "bdf", "current.log")]:
                    text += tl.open_text(p)
                self.assertEqual(text, lines)
        finally:
            d.ZSTD = saved

    @unittest.skipUnless(d.ZSTD, "zstd CLI not installed")
    def test_rotation_zstd(self):
        self.check_rotation(d.ZSTD)

    def test_rotation_gzip(self):
        self.check_rotation(None)

    def test_budget_deletes_oldest_compressed_only(self):
        with tempfile.TemporaryDirectory() as root:
            paths = []
            for i, rel in enumerate(["gsp/a/gsp-1.log.zst", "trace/trace-2.dat.zst", "gsp/b/gsp-3.log.gz",
                                     "gsp/a/gsp-4.log.zst"]):
                p = os.path.join(root, rel)
                os.makedirs(os.path.dirname(p), exist_ok=True)
                with open(p, "wb") as f:
                    f.write(b"z" * 100)
                os.utime(p, ns=(i * 10**9, i * 10**9))
                paths.append(p)
            cur = os.path.join(root, "gsp", "a", "current.log")
            with open(cur, "wb") as f:
                f.write(b"c" * 250)
            d.enforce_budget(root, 460)  # 650 bytes: two oldest segments must go
            self.assertEqual([os.path.exists(p) for p in paths], [False, False, True, True])
            d.enforce_budget(root, 10)  # never the current file
            self.assertTrue(os.path.exists(cur))
            self.assertFalse(any(os.path.exists(p) for p in paths))


class Timeline(unittest.TestCase):
    def test_merge_order_and_offsets(self):
        with tempfile.TemporaryDirectory() as root:
            gdir = os.path.join(root, "0000:01:00.0")
            os.makedirs(gdir)
            wall_minus_mono = 10**11
            # GSP clock = wall - 1e12; each line's host stamp lags its record by 2..9 ms, one by exactly 1 ms
            lines = []
            for i, lag in enumerate([5, 2, 1, 9]):
                gsp = 1_000_000 + i * 10_000_000
                host = gsp + 10**12 + lag * 10**6
                lines.append(f"{d.iso_ns(host)} {host - wall_minus_mono} {gsp} LOGRM site 0x10 0x{i}")
            with gzip.open(os.path.join(gdir, "gsp-20260101T000000.000000000Z.log.gz"), "wt") as f:
                f.write("\n".join(lines[:2]) + "\n")
            with open(os.path.join(gdir, "current.log"), "w") as f:
                f.write("\n".join(lines[2:]) + "\n")
            gsp, clock = tl.gsp_events(gdir)
            self.assertEqual([t for t, _ in gsp], [1_000_000 + i * 10_000_000 + 10**12 + 10**6 for i in range(4)])
            self.assertEqual(set(clock), {wall_minus_mono})
            # a trace event between GSP records 1 and 2, in CLOCK_MONOTONIC seconds
            t_trace = 1_000_000 + 15_000_000 + 10**12 + 10**6
            m = t_trace - wall_minus_mono
            report = os.path.join(root, "report.txt")
            with open(report, "w") as f:
                f.write(f"cpus=8\n  kworker/0:1-12  [003] {m // 10**9}.{m % 10**9:09d}: dma_fence_signaled: driver=nvidia_rs\n")
            trace = tl.trace_events(report, wall_minus_mono)
            self.assertEqual(len(trace), 1)
            cap = os.path.join(root, "cap.jsonl")
            with open(cap, "w") as f:
                for seq in range(3):
                    f.write(json.dumps({"seq": seq, "tid": 1, "dur_ns": 10_000_000, "dev": "/dev/nvidiactl",
                                        "nr": "0x2a", "rc": 0, "errno": 0}) + "\n")
            ioctl = tl.ioctl_events(f"{cap}@{(10**12 + 6_000_000) / 1e9}")
            out = tl.merge([gsp, trace, ioctl])
            kinds = [line.split(" ")[1] for line in out]
            self.assertEqual(kinds, ["gsp", "ioctl~", "gsp", "ioctl~", "trace", "gsp", "ioctl~", "gsp"])
            self.assertEqual(out, sorted(out))
            window = tl.merge([gsp, trace, ioctl], since=t_trace, until=t_trace)
            self.assertEqual(len(window), 1)
            self.assertIn("dma_fence_signaled", window[0])

    def test_gsp_reboot_starts_new_offset(self):
        with tempfile.TemporaryDirectory() as root:
            p = os.path.join(root, "current.log")
            # GSP ts goes back by more than 10 ms: new boot; back by less (rings read apart): same boot
            rows = [(10**12 + 5 * 10**9, 5 * 10**9), (10**12 + 8 * 10**9 + 2, 8 * 10**9),
                    (10**12 + 8 * 10**9 + 1, 8 * 10**9 - 1000), (2 * 10**12 + 4, 3)]
            with open(p, "w") as f:
                for host, gsp in rows:
                    f.write(f"{d.iso_ns(host)} 1 {gsp} LOGRM site 0x1\n")
            events, _ = tl.gsp_events(p)
            self.assertEqual([t for t, _ in events], [10**12 + 5 * 10**9, 10**12 + 8 * 10**9,
                                                      10**12 + 8 * 10**9 - 1000, 2 * 10**12 + 4])
            # a reset that steps GSP time back by only half a second is a new boot too
            with open(p, "w") as f:
                for host, gsp in ((3 * 10**12, 10 * 10**9), (3 * 10**12 + 10**9, 95 * 10**8)):
                    f.write(f"{d.iso_ns(host)} 1 {gsp} LOGRM site 0x1\n")
            events, _ = tl.gsp_events(p)
            self.assertEqual([t for t, _ in events], [3 * 10**12, 3 * 10**12 + 10**9])

    def test_trace_clock_per_host_boot(self):
        with tempfile.TemporaryDirectory() as root:
            p = os.path.join(root, "current.log")
            # appended across a host reboot whose CLOCK_MONOTONIC ran past the old boot's: wall - mono changes
            with open(p, "w") as f:
                for wall, mono in ((10**15, 10**12), (10**15 + 10**9, 10**12 + 10**9), (2 * 10**15, 5 * 10**12)):
                    f.write(f"{d.iso_ns(wall)} {mono} - - # note\n")
            _, clock = tl.gsp_events(p)
            with self.assertRaises(SystemExit):
                tl.trace_offset(clock)
            # one boot, slewed by NTP: its median
            self.assertEqual(tl.trace_offset(clock[:2] + [clock[0] + 10**6]), clock[0])
            self.assertIsNone(tl.trace_offset([]))

    def test_segment_deleted_while_reading(self):
        with tempfile.TemporaryDirectory() as root:
            with open(os.path.join(root, "current.log"), "w") as f:
                f.write(f"{d.iso_ns(10**15)} 1 5 LOGRM site 0x1\n")
            real = tl.gsp_files
            tl.gsp_files = lambda path: [os.path.join(root, "gsp-1.log.gz")] + real(path)
            try:
                events, _ = tl.gsp_events(root)
            finally:
                tl.gsp_files = real
            self.assertEqual(len(events), 1)

    def test_parse_time(self):
        self.assertEqual(tl.parse_time_ns("1.5"), 1_500_000_000)
        self.assertEqual(tl.parse_time_ns("-1.5"), -1_500_000_000)
        self.assertEqual(tl.parse_time_ns("-0.5"), -500_000_000)
        self.assertEqual(tl.parse_time_ns("+2"), 2_000_000_000)
        self.assertEqual(tl.parse_time_ns("1970-01-01T00:00:01.000000007Z"), 1_000_000_007)
        self.assertEqual(tl.parse_time_ns(d.iso_ns(1_765_000_000_123_456_789)), 1_765_000_000_123_456_789)


class Cli(unittest.TestCase):
    def test_help(self):
        here = os.path.dirname(os.path.abspath(__file__))
        for tool in ("nv_rs_logd.py", "nv_rs_timeline.py"):
            subprocess.run([sys.executable, os.path.join(here, tool), "--help"], check=True, capture_output=True)


if __name__ == "__main__":
    unittest.main()
