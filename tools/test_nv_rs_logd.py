#!/usr/bin/env python3
"""Host tests for tools/nv_rs_logd.py (incremental drain, rotation, budget) and tools/nv_rs_timeline.py."""
import errno
import glob
import gzip
import json
import os
import random
import re
import struct
import subprocess
import sys
import tempfile
import time
import unittest
import unittest.mock

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gsp_log_decode as g  # noqa: E402
import nv_rs_logd as d  # noqa: E402
import nv_rs_timeline as tl  # noqa: E402
import shlex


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

    def poison(self, lo, hi):
        """What drain_logs does for qwords GSP-RM overwrote before the driver copied them."""
        for i in range(lo, hi):
            self.slots[i % self.cap] = g.LOG_LOST_POISON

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
        args = [int(x, 16) for x in cols[6:] if x != "?"]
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
        out = os.path.join(self.dir, "log dir")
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
            self.assertTrue(gpu.append(new))  # as collect() does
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

    def test_reboot_during_a_poll_past_the_old_put_loses_nothing(self):
        # GSP-RM boots again and logs past the old `put` just before the poll's n-th read of the slots
        for saved in (True, False):
            for nth in (1, 2):
                with self.subTest(saved=saved, nth=nth):
                    packed, _ = self.rings()
                    gpu = self.gpu()
                    gpu.saved = {}
                    if saved:
                        packed.record(0x1000, [1])
                        write_stream(self.path, [packed])
                        gpu.poll()
                    packed.record(0x1000, [2])
                    packed.record(0x1000, [3])
                    write_stream(self.path, [packed])
                    before, old = len(packed.written), packed.put
                    qwords = gpu.qwords

                    def reboot():
                        packed.restart()
                        while packed.put <= old:
                            packed.record(0x2000, [7])
                        write_stream(self.path, [packed])

                    def rebooting_qwords(off, cap, lo, hi):
                        if nth == 1:
                            reboot()
                            return qwords(off, cap, lo, hi)
                        mid = (lo + hi) // 2
                        head = qwords(off, cap, lo, mid)
                        reboot()
                        return head + qwords(off, cap, mid, hi)
                    gpu.qwords = rebooting_qwords
                    self.assertEqual(gpu.poll(), [])
                    gpu.qwords = qwords
                    got = [(ts, s, a) for _, ts, s, a in parsed(gpu.poll())[0]]
                    self.assertEqual(got, packed.written[before:])
                    gpu.close()

    def test_reboot_right_after_the_header_past_the_old_put_loses_nothing(self):
        # the old `put` is in the middle of a record of the new log
        packed, _ = self.rings()
        gpu = self.gpu()
        packed.record(0x1000, [])
        packed.record(0x1000, [])
        write_stream(self.path, [packed])
        before, read, booted = len(packed.written), gpu.pread, []

        def pread(n, off, exact=True):
            if n == 8 and not booted:  # the first read after the header
                booted.append(off)
                packed.restart()
                packed.record(0x2000, [])
                packed.record(0x2000, [3 << 56 | 2 << 48 | 0x1000, 123])
                write_stream(self.path, [packed])
            return read(n, off, exact)
        gpu.pread = pread
        self.assertEqual(gpu.poll(), [])
        gpu.save_state()
        self.assertEqual(d.load_state(gpu.state_path), {d.LATE: ["LOGINIT"]})  # held, and no position
        recs, notes = parsed(gpu.poll())
        self.assertEqual([(ts, s, a) for _, ts, s, a in recs], packed.written[before:])
        self.assertEqual([n.endswith(d.HELD_NOTE) for n in notes], [True], notes)
        self.assertEqual(gpu.poll(), [])
        gpu.close()

    def test_a_lost_tail_is_read_once_more_and_nothing_is_logged_twice(self):
        for more in (False, True):  # GSP-RM logs again before the second poll, or not
            for packed in (True, False):
                with self.subTest(more=more, packed=packed):
                    ring = self.rings()[0 if packed else 1]
                    site = ring.sites[0]
                    gpu = self.gpu()
                    gpu.saved = {}
                    ring.record(site, [])
                    write_stream(self.path, [ring])
                    self.assertEqual(len(gpu.poll()), 1)
                    ring.record(site, [])
                    lo = ring.put
                    ring.record(site, [])
                    ring.poison(lo, ring.put)
                    write_stream(self.path, [ring])
                    self.assertEqual(gpu.poll(), [])
                    want = [ring.written[1]]
                    if more:
                        ring.record(site, [])
                        ring.record(site, [])
                        want += ring.written[3 if packed else 4:]  # LibOS2: its predecessor is lost
                        write_stream(self.path, [ring])
                    recs, notes = parsed(gpu.poll())
                    self.assertEqual([(ts, s, a) for _, ts, s, a in recs], want)
                    self.assertEqual(["not decoded" in n or n.endswith(d.HELD_NOTE) and "held" for n in notes], ["held", True], notes)
                    self.assertEqual(gpu.poll(), [])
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
        gpu.save_state()
        # the driver counts from 0 again after a boot, whichever count is higher; also for a daemon started later
        for count, restarted in ((8, gpu), (3, self.gpu())):
            packed.restart()
            packed.record(0x3000, [count])
            packed.lost = count
            write_stream(self.path, [packed])
            _, notes = parsed(restarted.poll())
            self.assertTrue(any(f"{count} qwords lost" in n for n in notes), notes)
            restarted.save_state()
            restarted.close()

    def test_a_boot_during_a_held_poll_starts_the_loss_count_again(self):
        packed, _ = self.rings()
        gpu = self.gpu()
        packed.record(0x1000, [])
        packed.lost = 2  # from before this daemon's first poll
        write_stream(self.path, [packed])
        self.assertIn("2 qwords lost", parsed(gpu.poll())[1][0])
        for booted, lost, want in ((False, 5, None), (True, 8, "8 qwords lost")):
            lo = packed.put
            packed.record(0x2000, [1])
            packed.poison(lo, packed.put)
            packed.lost = 5 if not booted else packed.lost + 1
            write_stream(self.path, [packed])
            notes = parsed(gpu.poll())[1]  # the newest record is lost: read once more
            self.assertEqual(len(notes), 1, notes)
            if booted:
                packed.restart()
                for _ in range(4):
                    packed.record(0x3000, [2])
                packed.lost = lost
                write_stream(self.path, [packed])
            notes = [n for n in parsed(gpu.poll())[1] if "qwords lost" in n]
            self.assertEqual([want in n for n in notes] if want else notes, [True] if want else [])
            self.assertEqual(gpu.poll(), [])
        gpu.save_state()
        gpu.close()
        gpu = self.gpu()  # a later daemon does not report them again
        packed.record(0x3000, [3])
        packed.lost += 1
        write_stream(self.path, [packed])
        self.assertIn("1 qwords lost", parsed(gpu.poll())[1][0])
        gpu.close()

    def test_a_daemon_restarted_during_a_held_poll_does_not_report_the_loss_again(self):
        packed, _ = self.rings()
        gpu = self.gpu()
        packed.record(0x1000, [])
        packed.lost = 2
        write_stream(self.path, [packed])
        gpu.poll()
        gpu.save_state()
        lo = packed.put
        packed.record(0x2000, [1])
        packed.poison(lo, packed.put)
        packed.lost = 5
        write_stream(self.path, [packed])
        self.assertIn("3 qwords lost", parsed(gpu.poll())[1][0])
        gpu.save_state()
        gpu.close()
        gpu = self.gpu()
        self.assertEqual(gpu.poll(), [])  # still held, and nothing to report again
        self.assertEqual([n for n in parsed(gpu.poll())[1] if "qwords lost" in n], [])
        packed.record(0x3000, [3])
        write_stream(self.path, [packed])
        self.assertEqual(parsed(gpu.poll())[0], [("LOGINIT", packed.ts, 0x3000, [3])])
        gpu.close()

    def test_idle_gpu_stays_registered(self):
        self.addCleanup(os.chdir, os.getcwd())
        bdf = "0000:01:00.0"
        debug = os.path.join(self.dir, "debug")
        os.makedirs(os.path.join(debug, bdf))
        open(os.path.join(debug, bdf, "gsp_logs"), "w").close()
        args = ["logd", "--root", self.dir, "--debugfs", debug, "--trace", "--fw", ""]
        with unittest.mock.patch.object(sys, "argv", args), unittest.mock.patch.object(d, "TraceRecorder") as trace, \
                unittest.mock.patch.object(d.os, "pread", side_effect=OSError(errno.ENODEV, "idle")), \
                unittest.mock.patch.object(d.time, "sleep", side_effect=[None, KeyboardInterrupt]):
            with self.assertRaises(KeyboardInterrupt):
                d.main()
            self.assertEqual([c.args for c in trace.return_value.maintain.call_args_list], [(True,), (False,)])

    def test_a_replaced_root_gets_no_log(self):
        self.addCleanup(os.chdir, os.getcwd())
        root, debug, target, moved = (os.path.join(self.dir, n) for n in ("root", "debug", "target", "moved"))
        os.makedirs(target)
        os.makedirs(debug)

        def swap(_seconds):  # as the group of a group-writable parent can
            if os.path.exists(moved):
                raise KeyboardInterrupt
            os.rename(root, moved)
            os.symlink(target, root)
            os.makedirs(os.path.join(debug, "0000:01:00.0"))
            write_stream(os.path.join(debug, "0000:01:00.0", "gsp_logs"), [])
        args = ["logd", "--root", root, "--debugfs", debug, "--fw", ""]
        with unittest.mock.patch.object(sys, "argv", args), unittest.mock.patch.object(d.time, "sleep", swap):
            self.assertRaises(KeyboardInterrupt, d.main)
        self.assertEqual(os.listdir(target), [])
        self.assertTrue(os.path.getsize(os.path.join(moved, "gsp", "0000:01:00.0", "current.log")))

    def test_a_ring_that_cannot_be_read_does_not_lose_the_one_before(self):
        rings = self.rings()
        for ring, site in zip(rings, (0x1000, 0x600_0000)):
            ring.record(site, [])
        write_stream(self.path, rings)
        gpu, pread = self.gpu(), os.pread
        second = g.HDR + len(rings[0].bytes())

        def gone(fd, n, off):
            if off >= second:
                raise OSError(errno.ENODEV, "gone")
            return pread(fd, n, off)
        with unittest.mock.patch.object(d.os, "pread", gone):
            self.assertRaises(OSError, gpu.collect)
        gpu.collect()
        gpu.close()
        with open(gpu.segs.path) as f:
            self.assertEqual(sorted(r[0] for r in parsed(f)[0]), ["LOGINIT", "LOGRM"])

    def test_a_restart_after_a_held_poll_keeps_the_note(self):
        ring, _ = self.rings()
        for first in (True, False):  # nothing of the ring was logged before, or something was
            with self.subTest(first=first):
                if not first:
                    self.gpu().collect()
                lo = ring.put
                ring.record(0x1000, [])
                ring.record(0x1000, [])
                ring.poison(lo + 2, ring.put)
                write_stream(self.path, [ring])
                gpu = self.gpu()
                gpu.collect()
                self.assertEqual(d.load_state(gpu.state_path)[d.LATE], ["LOGINIT"])
                gpu.close()
                ring.record(0x1000, [])  # the tail is readable again before the new daemon's first poll
                write_stream(self.path, [ring])
                gpu = self.gpu()
                with unittest.mock.patch.object(gpu.segs, "write", side_effect=OSError(errno.ENOSPC, "full")):
                    gpu.collect()  # a poll that cannot be written keeps it too
                recs, notes = parsed(gpu.poll())
                self.assertEqual([ts for _, ts, _, _ in recs][-1], ring.ts)
                self.assertEqual(sum(n.endswith(d.HELD_NOTE) for n in notes), 1, notes)
                gpu.save_state()
                self.assertNotIn(d.LATE, d.load_state(gpu.state_path))
                gpu.close()

    def test_a_reboot_clears_the_note_of_the_old_boot(self):
        ring, _ = self.rings()
        ring.record(0x1000, [])
        write_stream(self.path, [ring])
        gpu = self.gpu()
        self.assertEqual(len(parsed(gpu.poll())[0]), 1)  # a position in the old boot
        lo = ring.put
        ring.record(0x1000, [])
        ring.poison(lo, ring.put)
        write_stream(self.path, [ring])
        gpu.poll()
        self.assertEqual(gpu.late, {"LOGINIT"})
        before = len(ring.written)
        ring.restart()
        for _ in range(lo):  # past the old position
            ring.record(0x2000, [])
        write_stream(self.path, [ring])
        recs, notes = parsed(gpu.poll())
        self.assertEqual([ts for _, ts, _, _ in recs], [ts for ts, _, _ in ring.written[before:]])
        self.assertEqual([n for n in notes if n.endswith(d.HELD_NOTE)], [])
        gpu.close()

    def test_a_reboot_forgets_the_argument_counts(self):
        ring = Ring("LOGRM", 67, False)
        gpu = self.gpu()
        for _ in range(3):  # a batch counts once the next one follows it
            for _ in range(4):
                ring.record(0x600_0000, [1])
            write_stream(self.path, [ring])
            gpu.poll()
        ring.restart()  # a firmware whose record at the same address has two arguments
        for _ in range(3):
            ring.record(0x600_0000, [1, 2])
        write_stream(self.path, [ring])
        lines = gpu.poll()
        self.assertEqual([r[3] for r in parsed(lines)[0]], [[1, 2]] * 3)
        self.assertEqual([line for line in lines if "?" in line], [])
        gpu.close()

    def test_a_ring_held_in_the_last_boot_is_held_once_in_this_one(self):
        ring, _ = self.rings()
        gpu = self.gpu()
        for boot in range(2):  # each boot's newest record is unreadable at its first poll
            for _ in range(boot + 1):
                ring.record(0x1000, [1])
            lo = ring.put - 3
            keep = list(ring.slots)
            ring.poison(lo, ring.put)
            write_stream(self.path, [ring])
            self.assertEqual(parsed(gpu.poll())[0], [], boot)
            if boot == 0:
                ring.restart()
        ring.slots = keep
        write_stream(self.path, [ring])
        self.assertEqual([r[3] for r in parsed(gpu.poll())[0]], [[1], [1]])
        gpu.close()

    def test_a_ring_that_stays_unreadable_after_a_reboot_is_held_once(self):
        ring, _ = self.rings()
        ring.record(0x1000, [1])
        write_stream(self.path, [ring])
        gpu = self.gpu()
        gpu.collect()  # a saved position in the old boot
        ring.restart()
        for _ in range(2):
            ring.record(0x1000, [1])
        ring.poison(0, ring.put)
        write_stream(self.path, [ring])
        self.assertEqual(gpu.poll(), [])
        self.assertEqual(list(gpu.held), ["LOGINIT"])
        self.assertIn("not decoded", "".join(gpu.poll()))
        self.assertEqual((gpu.held, gpu.last("LOGINIT")[0]), ({}, ring.put))
        self.assertEqual(gpu.poll(), [])
        gpu.close()

    def test_first_held_loss_survives_restart(self):
        ring, _ = self.rings()
        ring.record(0x1000, [])
        ring.poison(0, ring.put)
        ring.lost = 2
        write_stream(self.path, [ring])
        gpu = self.gpu()
        gpu.collect()
        gpu.close()
        gpu = self.gpu()
        self.assertEqual(gpu.poll(), [])
        gpu.close()

    def test_failed_rollback_is_quarantined(self):
        gpu, write, calls = self.gpu(), os.write, []
        self.assertTrue(gpu.append(["committed"]))

        def disk_full(fd, data):
            calls.append(fd)
            if len(calls) > 1:
                raise OSError(errno.ENOSPC, "full")
            return write(fd, data[:1])
        with unittest.mock.patch.object(d.os, "write", disk_full), \
                unittest.mock.patch.object(d.os, "ftruncate", side_effect=OSError(errno.EIO, "failed")), \
                unittest.mock.patch.object(d, "__file__", "/a b/nv_rs_logd.py"), \
                unittest.mock.patch.object(d, "log") as log:
            self.assertFalse(gpu.append(["line"]))
        self.assertTrue(gpu.append(["retry"]))
        gpu.close()
        # the committed records are kept with the torn bytes, and the log names the file and how to recover it
        (kept,) = glob.glob(os.path.join(gpu.segs.dir, "partial-*.kept"))
        with open(kept, "rb") as f:
            self.assertEqual(f.read()[:len(b"committed\n")], b"committed\n")
        # the commands work from any directory, also with spaces in the paths
        (told,) = [c[0][0] for c in log.call_args_list if "to recover them: " in c[0][0]]
        head, timeline = told.split("to recover them: ")[1].split(", then ")
        with tempfile.TemporaryDirectory() as cwd:
            subprocess.run(head, shell=True, check=True, cwd=cwd)
            with open(os.path.join(cwd, "recovered.log")) as f:
                self.assertEqual(f.read(), "committed\n")
        self.assertEqual(shlex.split(timeline), ["python3", "/a b/nv_rs_timeline.py", "--gsp", "recovered.log"])
        with open(gpu.segs.path) as f:
            self.assertEqual(f.read(), "retry\n")

    def test_a_poll_that_cannot_be_written_is_read_again(self):
        packed, _ = self.rings()
        gpu = self.gpu()
        packed.record(0x1000, [])
        write_stream(self.path, [packed])
        gpu.collect()
        before = os.path.getsize(gpu.segs.path)
        packed.record(0x2000, [7])
        write_stream(self.path, [packed])
        write, calls = os.write, []

        def disk_full(fd, data):  # the first call writes a part, as a real one does
            calls.append(fd)
            if len(calls) % 2:
                return write(fd, data[:10])
            raise OSError(errno.ENOSPC, "No space left on device")
        with unittest.mock.patch.object(d.os, "write", disk_full), unittest.mock.patch.object(d, "log") as log:
            gpu.collect()
            gpu.collect()
        self.assertEqual((len(calls), log.call_count, os.path.getsize(gpu.segs.path)), (4, 1, before))
        gpu.collect()
        gpu.collect()
        with open(gpu.segs.path) as f:
            self.assertEqual([(ts, s, a) for _, ts, s, a in parsed(f)[0]], packed.written)
        gpu.close()

    def test_records_read_again_vote_once(self):
        site, other = 0x600_0000, 0x601_0000
        for held in (False, True):
            with self.subTest(held=held):
                ring = Ring(f"LOGRM{held:d}", 67, False)
                gpu = self.gpu()
                ring.record(site, [])
                ring.record(other, [])  # two short records in a row: one could be the other's arguments
                if held:  # the newest record is lost: the poll is not logged and reads the same qwords again
                    lo = ring.put
                    ring.record(other, [1])
                    ring.poison(lo, ring.put)
                write_stream(self.path, [ring])
                if held:
                    self.assertEqual(parsed(gpu.poll())[0], [])
                else:
                    with unittest.mock.patch.object(gpu.segs, "write", side_effect=OSError(errno.ENOSPC, "full")), \
                            unittest.mock.patch.object(d, "log"):
                        for _ in range(3):
                            gpu.collect()
                lines = [line for line in gpu.poll() if " site " in line]
                self.assertEqual([" ? " in f"{line} " for line in lines], [True, True], lines)
                ring.record(site, [])  # new evidence settles it
                write_stream(self.path, [ring])
                line, = [line for line in gpu.poll() if " site " in line]
                self.assertNotIn("?", line)
                gpu.close()

    def test_a_ring_that_lost_everything_is_reported(self):
        packed, _ = self.rings()
        packed.put = packed.lost = 61
        packed.poison(0, 61)
        write_stream(self.path, [packed])
        gpu = self.gpu()
        notes = [n for _ in range(2) for n in parsed(gpu.poll())[1]]  # the newest record gets a second read
        self.assertTrue(any("qwords 0..61 not decoded" in n for n in notes), notes)
        gpu.close()

    def test_records_below_a_poison_gap_are_kept(self):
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
                for i in range(n_below):  # 0: the poison reaches down to the previous put
                    ring.record(ring.sites[1], [100 + i])
                    below.append(ring.written[-1])
                lo = ring.put
                for i in range(50):
                    ring.record(ring.sites[2], [200 + i, 7])
                ring.poison(lo, ring.put)
                gone = ring.put
                above = []
                for i in range(20):
                    ring.record(ring.sites[1], [300 + i])
                    above.append(ring.written[-1])
                write_stream(self.path, [ring])
                recs, notes = parsed(gpu.poll())
                got = [(ts, s, a) for _, ts, s, a in recs]
                # LibOS2 cannot end the oldest record above the gap (its predecessor is poisoned)
                self.assertEqual(got, below + (above if packed else above[1:]))
                self.assertEqual(len(notes), 1, notes)
                self.assertIn(f"qwords {lo}..{gone if packed else gone + 3}", notes[0])
                self.assertEqual(len(first) + len(got), len(ring.written) - 50 - (0 if packed else 1))
                gpu.close()

    def test_saved_timestamp_slot_must_still_be_in_the_mirror(self):
        packed, _ = self.rings()
        packed.cap = 60  # even: 2-qword records can land on put - cap == saved put
        packed.slots = [0] * packed.cap
        gpu = self.gpu()
        for _ in range(3):
            packed.record(0x1000, [])
        write_stream(self.path, [packed])
        gpu.poll()
        gpu.save_state()
        saved_put = packed.put
        # wrap until the first unread qword is still present but the timestamp before it is not
        while packed.put - packed.cap < saved_put:
            packed.record(0x2000, [])
        self.assertEqual(packed.put - packed.cap, saved_put)
        packed.slots[(saved_put - 1) % packed.cap] = 0xDEAD
        write_stream(self.path, [packed])
        recs, notes = parsed(gpu.poll())
        self.assertFalse(any("previously consumed" in n or "qwords overwritten" in n and str(saved_put) in n
                             for n in notes), notes)
        # already-logged records are not emitted again
        self.assertFalse(any(ts == packed.written[0][0] for _, ts, _, _ in recs), recs)
        gpu.close()

    def test_live_ring_drops_an_in_flight_record(self):
        cap = 0x10000 // 8 - 1
        packed = Ring("LOGRM", cap, True)
        gpu = self.gpu()
        for i in range(cap):  # fill and wrap so the oldest slots can be overwritten in flight
            packed.record(0x1000, [i + 1])
        # firmware has written two arguments of its next record, `put` not yet published: the second one lands on
        # the argument of the oldest whole record, whose metadata and timestamp are still intact
        oldest = packed.put - cap
        self.assertEqual((oldest + 1) % 3, 0)
        for i in (oldest, oldest + 1):
            packed.slots[i % cap] = 0xABC
        write_stream(self.path, [packed])
        recs, _ = parsed(gpu.poll())
        # records of three qwords; those reaching into the longest possible record in flight are dropped
        first = -(-(oldest + g.RECORD_MAX_QWORDS) // 3)
        self.assertEqual([(ts, s, a) for _, ts, s, a in recs], packed.written[first:])
        gpu.close()

    def test_saved_timestamp_overwritten_by_an_unpublished_or_new_record_is_no_restart(self):
        def in_flight(ring, saved_put):  # firmware wrote the slot, `put` is not published yet
            ring.slots[(saved_put - 1) % ring.cap] = 0xABC

        def published(ring, saved_put):  # `put` passed the slot after the poll had read the header
            while ring.put - ring.cap < saved_put + 3:
                ring.record(0x3000, [1])
        for size, late in ((0x10000, in_flight), (0x10000, published), (0x2000, published)):
            with self.subTest(size=size, late=late.__name__), \
                    tempfile.TemporaryDirectory(dir=self.dir) as sub:
                self.path = os.path.join(sub, "gsp_logs")
                ring = Ring("LOGRM", size // 8 - 1, True)
                gpu = self.gpu()
                for i in range(5):
                    ring.record(0x1000, [i])
                write_stream(self.path, [ring])
                self.assertEqual(len(parsed(gpu.poll())[0]), 5)
                saved_put = ring.put
                while ring.put + 3 - ring.cap < saved_put - 1:  # the slot is still below the published `put`
                    ring.record(0x2000, [2])
                write_stream(self.path, [ring])
                read, hooked = gpu.pread, []

                def pread(n, off, exact=True):
                    if n == 8 and not hooked:  # the first read after the header
                        hooked.append(off)
                        late(ring, saved_put)
                        write_stream(self.path, [ring])
                    return read(n, off, exact)
                gpu.pread = pread
                _, notes = parsed(gpu.poll())
                self.assertTrue(hooked)
                # counted from the saved position, not from 0 as after a restart
                lap = ring.put - ring.cap + (g.RECORD_MAX_QWORDS if size in g.LIVE_RING_BYTES else 0)
                skipped = [int(n.split("# ")[1].split()[0]) for n in notes if "overwritten" in n]
                self.assertEqual(skipped, [lap - saved_put])
                gpu.close()

    def test_lap_beyond_put_is_not_charged_twice(self):
        packed, _ = self.rings()
        gpu = self.gpu()
        packed.record(0x1000, [])
        write_stream(self.path, [packed])
        gpu.poll()
        packed.record(0x2000, [1])
        write_stream(self.path, [packed])
        read = gpu.qwords

        def lap_past_put(*args):
            data = read(*args)
            for i in range(packed.cap + 4):
                packed.record(0x3000, [i, i])
            write_stream(self.path, [packed])
            return data
        gpu.qwords = lap_past_put
        _, notes1 = parsed(gpu.poll())
        gpu.qwords = read
        _, notes2 = parsed(gpu.poll())
        def skipped_qwords(notes):
            n = 0
            for line in notes:
                if "qwords overwritten" in line:
                    n += int(line.split("# ", 1)[1].split()[0])
            return n
        # the first poll commits only its own `put` (2..5, lapped); the later lap is charged on the next poll, once
        self.assertEqual(skipped_qwords(notes1), 3, notes1)
        self.assertEqual(skipped_qwords(notes2), packed.put - packed.cap - 5, notes2)
        _, notes3 = parsed(gpu.poll())
        self.assertEqual(skipped_qwords(notes3), 0, notes3)
        gpu.close()

    def test_stream_through_rotation_and_budget(self):
        root = os.path.join(self.dir, "log dir")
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
            for i, rel in enumerate(["gsp/a/gsp-20200101T000001.000000000Z.log.zst", "trace/trace-20200101T000002.000000000Z.dat.zst",
                                     "gsp/b/gsp-20200101T000003.000000000Z.log.gz", "gsp/a/gsp-20200101T000004.000000000Z.log.zst"]):
                p = os.path.join(root, rel)
                os.makedirs(os.path.dirname(p), exist_ok=True)
                with open(p, "wb") as f:
                    f.write(b"z" * 100)
                os.utime(p, ns=((4-i) * 10**9, (4-i) * 10**9))
                paths.append(p)
            cur = os.path.join(root, "gsp", "a", "current.log")
            with open(cur, "wb") as f:
                f.write(b"c" * 250)
            d.enforce_budget(root, 460)  # 650 bytes: two oldest segments must go
            self.assertEqual([os.path.exists(p) for p in paths], [False, False, True, True])
            d.enforce_budget(root, 10)  # never the current file
            self.assertTrue(os.path.exists(cur))
            self.assertFalse(any(os.path.exists(p) for p in paths))

    def test_leftover_segment_is_compressed_beside_its_stale_temporary(self):
        with tempfile.TemporaryDirectory() as root:
            src = os.path.join(root, "gsp-20200101T000001.000000000Z.log")
            tmp = d.compress_tmp(src, ".zst" if d.ZSTD else ".gz")
            for p in (src, tmp):
                with open(p, "w") as f:
                    f.write("hello\n")
            os.utime(src, (1000, 1000))
            # the listing order that names the segment first
            listing = [(root, [], [os.path.basename(src), os.path.basename(tmp)])]
            with unittest.mock.patch.object(d.os, "walk", return_value=listing):
                d.finish_leftovers(root)
            (done,) = os.listdir(root)
            self.assertEqual(list(tl.open_text(os.path.join(root, done))), ["hello"])
            self.assertEqual(os.stat(os.path.join(root, done)).st_mtime, 1000)  # the budget goes by age

    def test_compress_hides_the_archive_until_it_is_complete(self):
        saved = d.ZSTD
        d.ZSTD = None
        try:
            with tempfile.TemporaryDirectory() as root:
                src = os.path.join(root, "gsp-1.log")
                with open(src, "w") as f:
                    f.write("hello\n")
                seen = []
                real = gzip.open

                def watching(path, mode="rb"):
                    seen.append((path, os.path.exists(src + ".gz"),
                                 glob.glob(os.path.join(root, "gsp-*.log.*"))))
                    return real(path, mode)
                d.gzip.open = watching
                try:
                    out = d.compress(src)
                finally:
                    d.gzip.open = real
                self.assertEqual(out, src + ".gz")
                self.assertTrue(seen)
                self.assertTrue(all(not final and not listed for _, final, listed in seen), seen)
                self.assertTrue(os.path.exists(src + ".gz"))
                self.assertFalse(os.path.exists(src))
        finally:
            d.ZSTD = saved

    def test_the_archive_is_closed_before_it_gets_its_name(self):
        real, open_then = d.os.replace, []

        def watching(src, dst):
            open_then.extend(fd for fd in os.listdir("/proc/self/fd")
                             if os.path.lexists(f"/proc/self/fd/{fd}") and os.path.samefile(f"/proc/self/fd/{fd}", src))
            real(src, dst)
        with tempfile.TemporaryDirectory() as root:
            src = os.path.join(root, "gsp-1.log")
            with open(src, "w") as f:
                f.write("hello\n")
            d.os.replace = watching
            try:
                out = d.compress(src)
            finally:
                d.os.replace = real
            self.assertTrue(os.path.exists(out))
        self.assertEqual(open_then, [])

    def test_output_is_private_even_with_a_permissive_umask(self):
        old = os.umask(0o022)
        try:
            with tempfile.TemporaryDirectory() as root:
                out = os.path.join(root, "gsp", "bdf")
                os.makedirs(out)
                cur = os.path.join(out, "current.log")
                with open(cur, "w") as f:
                    f.write("old\n")
                os.chmod(out, 0o755)
                os.chmod(cur, 0o644)
                segs = d.Segments(out, "gsp", 300, lambda: None)
                segs.write(["line"])
                segs.close()
                self.assertEqual(os.stat(out).st_mode & 0o777, 0o700)
                self.assertEqual(os.stat(cur).st_mode & 0o777, 0o600)
        finally:
            os.umask(old)

    def test_output_does_not_follow_a_symlink(self):
        with tempfile.TemporaryDirectory() as root:
            target = os.path.join(root, "target")
            with open(target, "w") as f:
                f.write("keep\n")
            os.chmod(target, 0o644)
            out = os.path.join(root, "out")
            os.makedirs(out)
            os.symlink(target, os.path.join(out, "current.log"))
            with self.assertRaises(OSError) as e:
                d.Segments(out, "gsp", 300, lambda: None)
            self.assertEqual(e.exception.errno, errno.ELOOP)
            self.assertEqual(os.stat(target).st_mode & 0o777, 0o644)

    def test_a_log_another_user_may_still_read_is_refused(self):
        with tempfile.TemporaryDirectory() as root:
            log = os.path.join(root, "current.log")
            with open(log, "w") as f:
                f.write("keep\n")
            os.link(log, os.path.join(root, "second-name"))
            with self.assertRaises(PermissionError):
                d.Segments(root, "gsp", 300, lambda: None)
            os.unlink(os.path.join(root, "second-name"))
            with unittest.mock.patch.object(d.os, "geteuid", return_value=os.geteuid() + 1), self.assertRaises(PermissionError):
                d.open_private(log)
            with open(log) as f:
                self.assertEqual(f.read(), "keep\n")

    def test_a_failed_compression_or_rotation_loses_no_line_and_stops_nothing(self):
        with tempfile.TemporaryDirectory() as root:
            budgets = []
            segs = d.Segments(root, "gsp", 1, lambda: budgets.append(1))
            with unittest.mock.patch.object(d, "open_private", side_effect=OSError(errno.EMFILE, "too many files")):
                segs.write(["a"])
            self.assertEqual((os.listdir(root), budgets), (["current.log"], []))
            full = OSError(errno.ENOSPC, "No space left on device")
            with unittest.mock.patch.object(d, "compress", side_effect=full):
                segs.write(["b"])
                segs.write(["c"])
                kept = sorted(glob.glob(os.path.join(root, "gsp-*.log")))
                d.finish_leftovers(root)
            segs.close()
            self.assertEqual(([list(tl.open_text(p)) for p in kept], budgets), ([["a", "b"], ["c"]], [1, 1]))
            d.enforce_budget(root, 3)  # a segment that was never compressed counts as well, oldest first
            self.assertEqual([os.path.exists(p) for p in kept], [False, True])

    def test_budget_spares_a_running_recording(self):
        files = ["trace-20200101T000001.000000000Z.dat", "trace-20200101T000002.000000000Z.dat", "trace-20200101T000002.000000000Z.dat.cpu0", "gsp-20200101T000001.000000000Z.log", "current.log", "state.json", "gsp-20200101T000000.000000000Z.log.gz"]
        self.assertEqual([f for f in files if d.finished_segment(f, files)], ["trace-20200101T000001.000000000Z.dat", "gsp-20200101T000001.000000000Z.log", "gsp-20200101T000000.000000000Z.log.gz"])

    def test_a_directory_that_looks_like_an_option_is_compressed(self):
        with tempfile.TemporaryDirectory() as tmp:
            os.mkdir(os.path.join(tmp, "-root"))
            with open(os.path.join(tmp, "-root", "gsp-20200101T000001.000000000Z.log"), "w") as f:
                f.write("hello\n")
            cwd = os.getcwd()
            os.chdir(tmp)
            try:
                self.assertEqual(list(tl.open_text(d.compress(os.path.join("-root", "gsp-20200101T000001.000000000Z.log")))), ["hello"])
            finally:
                os.chdir(cwd)

    def test_a_segment_is_not_compressed_through_a_link(self):
        for zstd in {d.ZSTD, None}:
            with self.subTest(zstd=zstd), tempfile.TemporaryDirectory() as tmp, \
                    unittest.mock.patch.object(d, "ZSTD", zstd):
                root, outside = os.path.join(tmp, "root"), os.path.join(tmp, "outside")
                os.mkdir(root)
                src = os.path.join(root, "gsp-20200101T000001.000000000Z.log")
                for path, text in ((src, "hello\n"), (outside, "keep\n")):
                    with open(path, "w") as f:
                        f.write(text)
                ext = ".zst" if zstd else ".gz"
                os.symlink(outside, d.compress_tmp(src, ext))
                d.finish_leftovers(root)
                with open(outside) as f:
                    self.assertEqual(f.read(), "keep\n")
                self.assertFalse(os.path.islink(src + ext))
                self.assertEqual(list(tl.open_text(src + ext)), ["hello"])

    def test_symlinks_in_the_archive_are_neither_counted_nor_compressed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, outside = os.path.join(tmp, "root"), os.path.join(tmp, "outside")
            os.mkdir(root)
            with open(outside, "w") as f:
                f.write("x" * 5000)
            kept = os.path.join(root, "gsp-20200101T000001.000000000Z.log.gz")
            with open(kept, "w") as f:
                f.write("x" * 100)
            for name in ("big", "gsp-20200101T000002.000000000Z.log", "trace-20200101T000002.000000000Z.dat"):
                os.symlink(outside, os.path.join(root, name))
            d.finish_leftovers(root)
            d.enforce_budget(root, 500)
            self.assertEqual(sorted(os.listdir(root)), ["big", "gsp-20200101T000001.000000000Z.log.gz", "gsp-20200101T000002.000000000Z.log", "trace-20200101T000002.000000000Z.dat"])

    def test_a_state_file_that_is_not_one_is_refused(self):
        with tempfile.TemporaryDirectory() as root:
            path, link = os.path.join(root, "state.json"), os.path.join(root, "link")
            os.symlink(path, link)
            for text, good in (('{"LOGRM": [7, 9, 0]}', True), ("[1, 2]", False), ('{"LOGRM": 7}', False),
                               ('{"LOGRM": [7, 9]}', False), ('{"LOGRM": [7, -1, 0]}', False), ('{"LOGRM": ["7", 9, 0]}', False),
                               ('{"held": [7]}', False), ('{"held": "LOGRM"}', False)):
                with open(path, "w") as f:
                    f.write(text)
                if good:
                    self.assertEqual(d.load_state(path), {"LOGRM": [7, 9, 0]})
                    self.assertRaises(OSError, d.load_state, link)
                    os.link(path, path + ".2")  # somebody else may have written it
                    self.assertRaises(PermissionError, d.load_state, path)
                    os.unlink(path + ".2")
                else:
                    self.assertRaises(ValueError, d.load_state, path)

    def test_a_named_pipe_is_refused_without_waiting(self):
        with tempfile.TemporaryDirectory() as root:
            pipe = os.path.join(root, "current.log")
            os.mkfifo(pipe)
            self.assertRaises(OSError, d.open_private, pipe)
            self.assertRaises(OSError, d.load_state, pipe)
            reader = os.open(pipe, os.O_RDONLY | os.O_NONBLOCK)
            try:  # with a reader the open itself works
                self.assertRaises(OSError, d.open_private, pipe)
            finally:
                os.close(reader)

    def test_a_failed_open_leaves_no_descriptor(self):
        with tempfile.TemporaryDirectory() as root:
            path = os.path.join(root, "state.json")
            for name in ("fstat", "fchmod", "ftruncate"):
                before = os.listdir("/proc/self/fd")
                with self.subTest(name), unittest.mock.patch.object(d.os, name, side_effect=OSError(errno.EIO, name)):
                    self.assertRaises(OSError, d.open_private, path, "w")
                self.assertEqual(os.listdir("/proc/self/fd"), before)

    def test_a_leftover_temporary_does_not_keep_the_state_from_being_saved(self):
        with tempfile.TemporaryDirectory() as root:
            path = os.path.join(root, "state.json")
            os.symlink(os.path.join(root, "elsewhere"), path + ".tmp")
            gpu = d.Gpu("0000:01:00.0", "", root, None, None, None)
            gpu.state = {"LOGRM": [7, 9, 0]}
            gpu.save_state()
            self.assertEqual(d.load_state(path), {"LOGRM": [7, 9, 0]})
            self.assertFalse(os.path.lexists(os.path.join(root, "elsewhere")))

    def test_a_state_that_cannot_be_saved_is_kept_and_tried_again(self):
        with tempfile.TemporaryDirectory() as root:
            gpu = d.Gpu("0000:01:00.0", "", root, None, None, None)
            gpu.state = {"LOGRM": [7, 9, 0]}
            with unittest.mock.patch.object(d, "open_private", side_effect=OSError("disk full")), \
                    unittest.mock.patch.object(d, "log") as log:
                gpu.save_state()
                gpu.save_state()
            self.assertEqual(log.call_count, 1)
            self.assertEqual(gpu.last("LOGRM"), [7, 9, 0])
            gpu.save_state()
            self.assertEqual(d.load_state(gpu.state_path), {"LOGRM": [7, 9, 0]})

    def test_an_archive_is_locked_until_the_last_recorder_ends(self):
        with tempfile.TemporaryDirectory() as root:
            lock = d.lock_root(root)
            left = subprocess.Popen(["sleep", "60"], pass_fds=(lock,))
            os.close(lock)  # the daemon was killed, its recorder lives on
            try:
                self.assertRaises(SystemExit, d.lock_root, root)
            finally:
                left.kill()
                left.wait()
            os.close(d.lock_root(root))

    def test_a_gpu_whose_log_cannot_be_opened_does_not_stop_the_others(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, logs = os.path.join(tmp, "root"), []
            for bdf in ("0000:01:00.0", "0000:02:00.0"):
                os.makedirs(os.path.join(tmp, "debugfs", bdf))
                write_stream(os.path.join(tmp, "debugfs", bdf, "gsp_logs"), [])
                os.makedirs(os.path.join(root, "gsp", bdf))
                logs.append(os.path.join(root, "gsp", bdf, "current.log"))
            os.mkdir(logs[0])

            def followed(path):
                end = time.monotonic() + 20
                while time.monotonic() < end and daemon.poll() is None:
                    if os.path.exists(path) and os.path.getsize(path):
                        return True
                    time.sleep(0.01)
                return False

            daemon = subprocess.Popen([sys.executable, d.__file__, "--debugfs", os.path.join(tmp, "debugfs"), "--root", root,
                                       "--fw", "", "--interval", "0.01"], stderr=subprocess.PIPE, text=True)
            try:
                self.assertTrue(followed(logs[1]))
                os.rmdir(logs[0])  # cleared by the operator
                self.assertTrue(followed(logs[0]))
            finally:
                daemon.terminate()
                err = daemon.communicate(timeout=20)[1]
            self.assertEqual((daemon.returncode, err.count("0000:01:00.0: not followed")), (0, 1), err)

    def test_a_linked_gsp_directory_is_not_followed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, outside = os.path.join(tmp, "root"), os.path.join(tmp, "outside")
            os.makedirs(os.path.join(tmp, "debugfs", "0000:01:00.0"))
            write_stream(os.path.join(tmp, "debugfs", "0000:01:00.0", "gsp_logs"), [])
            os.mkdir(root)
            os.mkdir(outside)
            os.symlink(outside, os.path.join(root, "gsp"))
            daemon = subprocess.Popen([sys.executable, d.__file__, "--debugfs", os.path.join(tmp, "debugfs"), "--root", root,
                                       "--fw", "", "--interval", "0.01"], stderr=subprocess.PIPE, text=True)
            try:
                seen = next((line for line in daemon.stderr if "follow" in line), "")
            finally:
                daemon.terminate()
                daemon.communicate(timeout=20)
            self.assertIn("not followed", seen)
            self.assertEqual(os.listdir(outside), [])

    def test_a_file_replaced_between_scans_is_a_new_gpu(self):
        with tempfile.TemporaryDirectory() as tmp:
            gdir, root = os.path.join(tmp, "debugfs", "0000:01:00.0"), os.path.join(tmp, "root")
            os.makedirs(gdir)
            path, log = os.path.join(gdir, "gsp_logs"), os.path.join(root, "gsp", "0000:01:00.0", "current.log")

            def followed(n):
                end = time.monotonic() + 20
                while time.monotonic() < end:
                    if os.path.exists(log):
                        with open(log) as f:
                            if f.read().count("# following") == n:
                                return True
                    time.sleep(0.01)
                return False

            write_stream(path, [])
            write_stream(os.path.join(tmp, "debugfs", "stray"), [])  # not a GPU's directory: skipped
            daemon = subprocess.Popen([sys.executable, d.__file__, "--debugfs", os.path.dirname(gdir), "--root", root,
                                       "--fw", "", "--interval", "0.01"], stderr=subprocess.DEVNULL)
            try:
                self.assertTrue(followed(1))
                write_stream(path + ".new", [])
                os.replace(path + ".new", path)
                self.assertTrue(followed(2))
            finally:
                daemon.terminate()
                self.assertEqual(daemon.wait(timeout=20), 0)

    def test_budget_goes_on_after_a_file_it_cannot_stat(self):
        with tempfile.TemporaryDirectory() as root:
            bad, old = (os.path.join(root, n) for n in ("gsp-bad.log.zst", "gsp-20200101T000000.000000000Z.log.zst"))
            for path in (bad, old):
                with open(path, "wb") as f:
                    f.write(b"z" * 400)
            real = os.lstat

            def lstat(path, **kw):
                if path == bad:
                    raise OSError(errno.EIO, "Input/output error", path)
                return real(path, **kw)
            with unittest.mock.patch.object(d.os, "lstat", lstat):
                d.enforce_budget(root, 100)
            self.assertEqual(os.listdir(root), ["gsp-bad.log.zst"])

    def test_a_lasting_budget_problem_is_logged_once(self):
        with tempfile.TemporaryDirectory() as root, unittest.mock.patch.object(d, "log") as log:
            cur = os.path.join(root, "current.log")
            for size, budget, logged in ((400, 100, 1), (500, 100, 1), (500, 1000, 1), (500, 100, 2)):
                with open(cur, "wb") as f:
                    f.write(b"z" * size)
                d.enforce_budget(root, budget)
                self.assertEqual(log.call_count, logged, (size, budget))

    def test_a_segment_that_cannot_be_deleted_is_no_failed_write(self):
        with tempfile.TemporaryDirectory() as root:
            old = os.path.join(root, "gsp-20200101T000000.000000000Z.log.zst")
            with open(old, "wb") as f:
                f.write(b"z" * 400)
            segs = d.Segments(root, "gsp", 1, lambda: d.enforce_budget(root, 100))
            real = os.unlink

            def unlink(path):
                if path == old:
                    raise PermissionError(errno.EPERM, "Operation not permitted", path)
                real(path)
            with unittest.mock.patch.object(d.os, "unlink", unlink):
                segs.write(["x"])
            self.assertIsNone(segs.unrotated)
            segs.write(["y"])
            segs.close()
            self.assertFalse(os.path.exists(old))

    def test_privatize_does_not_follow_file_symlinks(self):
        with tempfile.TemporaryDirectory() as root:
            tree = os.path.join(root, "tree")
            os.makedirs(tree)
            outside = os.path.join(root, "outside")
            with open(outside, "w") as f:
                f.write("keep\n")
            os.chmod(outside, 0o644)
            os.symlink(outside, os.path.join(tree, "link"))
            kept = os.path.join(tree, "state.json")
            log = os.path.join(tree, "current.log")
            for path in (kept, log):
                with open(path, "w") as f:
                    f.write("log\n")
                os.chmod(path, 0o644)
            d.privatize_tree(tree)
            self.assertFalse(os.path.exists(log))  # somebody may have it open: nothing more is written there
            [ended] = glob.glob(os.path.join(tree, "gsp-*.log"))
            self.assertEqual(os.stat(ended).st_mode & 0o777, 0o600)
            os.rename(ended, log)
            d.privatize_tree(tree)
            self.assertTrue(os.path.exists(log))  # one that was private goes on
            self.assertEqual(os.stat(outside).st_mode & 0o777, 0o644)
            self.assertEqual(os.stat(kept).st_mode & 0o777, 0o600)
            self.assertTrue(os.path.islink(os.path.join(tree, "link")))

    def test_privatize_leaves_a_file_with_a_second_name(self):
        with tempfile.TemporaryDirectory() as root:
            tree, outside = os.path.join(root, "tree"), os.path.join(root, "outside")
            os.makedirs(tree)
            with open(outside, "w") as f:
                f.write("keep\n")
            os.chmod(outside, 0o644)
            for name in ("current.log", "state.json"):
                os.link(outside, os.path.join(tree, name))
            os.symlink(outside, os.path.join(tree, "gsp-20200101T000001.000000000Z.log"))
            os.symlink(root, os.path.join(tree, "gsp-20200101T000002.000000000Z.log"))  # to a directory
            d.privatize_tree(tree)
            self.assertEqual(os.stat(outside).st_mode & 0o777, 0o644)
            # our own log stays one when a snapshot linked it; the symlinks are set aside
            self.assertEqual([re.sub("-.*", "", n) for n in sorted(os.listdir(tree))], ["current.log", "foreign", "foreign", "state.json"])

    def test_a_log_of_another_user_is_kept_but_not_taken_for_one_of_the_gpu(self):
        with tempfile.TemporaryDirectory() as tree:
            for name in ("current.log", "gsp-20200101T000001.000000000Z.log", "gsp-20200101T000002.000000000Z.log.gz", "state.json"):
                with open(os.path.join(tree, name), "w") as f:
                    f.write("keep\n")
                os.chmod(f.name, 0o644)
            # every file here belongs to somebody else for a daemon with another uid; its directories are not the topic
            with unittest.mock.patch.object(d, "make_private_dir"), \
                    unittest.mock.patch.object(d.os, "geteuid", return_value=os.geteuid() + 1):
                d.privatize_tree(tree)
            d.finish_leftovers(tree)
            d.enforce_budget(tree, 0)  # nothing of these is ours to delete
            self.assertEqual(tl.gsp_texts(tree), {os.path.join(tree, "current.log"): []})
            self.assertEqual([re.sub("-.*", "", n) for n in sorted(os.listdir(tree))], ["foreign"] * 3 + ["state.json"])
            for name in os.listdir(tree):
                self.assertEqual(os.stat(os.path.join(tree, name)).st_mode & 0o777, 0o644)
                with open(os.path.join(tree, name)) as f:
                    self.assertEqual(f.read(), "keep\n")

    def test_directory_symlink_and_open_ancestor_are_refused(self):
        with tempfile.TemporaryDirectory() as root:
            target, tree = os.path.join(root, "target"), os.path.join(root, "tree")
            os.makedirs(target)
            os.makedirs(tree)
            os.chmod(target, 0o755)
            link = os.path.join(tree, "0000:01:00.0")
            os.symlink(target, link)
            with self.assertRaises(OSError):
                d.Segments(link, "gsp", 300, lambda: None)
            self.assertEqual(os.stat(target).st_mode & 0o777, 0o755)
            self.assertEqual(os.listdir(target), [])
            d.check_ancestors(os.path.join(tree, "not", "there", "yet"))
            os.chmod(tree, 0o777)
            with self.assertRaises(SystemExit):
                d.check_ancestors(os.path.join(tree, "logs"))

    def test_group_writable_directory_of_root_is_accepted(self):
        real = os.fstat  # Ubuntu's /var/log is root:syslog 0775

        def owned_by(uid, mode):
            return lambda fd: os.stat_result((d.stat.S_IFDIR | mode, 0, 0, 2, uid, 4, *real(fd)[6:]))
        with unittest.mock.patch.object(d.os, "fstat", owned_by(0, 0o775)):
            d.check_ancestors("/var/log/nvidia_rs")
        for uid, mode in ((0, 0o777), (os.geteuid() or 1, 0o775)):
            with unittest.mock.patch.object(d.os, "fstat", owned_by(uid, mode)), self.assertRaises(SystemExit):
                d.check_ancestors("/var/log/nvidia_rs")

    def test_helper_from_a_relative_path_entry_is_named_absolutely(self):
        with tempfile.TemporaryDirectory() as tmp:
            # link/../bin is a/bin, not the bin beside link
            for sub in ("bin", "a/bin", "a/child"):
                os.makedirs(os.path.join(tmp, sub))
            os.symlink("a/child", os.path.join(tmp, "link"))
            for sub in ("bin", "a/bin"):
                exe = os.path.join(tmp, sub, "zstd")
                with open(exe, "w") as f:
                    f.write("#!/bin/sh\n")
                os.chmod(exe, 0o755)
            code = f"import sys; sys.path.insert(0, {os.path.dirname(d.__file__)!r}); import nv_rs_logd; print(nv_rs_logd.ZSTD)"
            for entry, found in (("bin", "bin"), ("link/../bin", "a/bin"), (os.path.join(tmp, "link/../bin"), "a/bin")):
                out = d.subprocess.run([sys.executable, "-c", code], cwd=tmp,
                                       env={**os.environ, "PATH": f"{entry}:/usr/bin:/bin"},
                                       capture_output=True, text=True, check=True, timeout=30).stdout.strip()
                self.assertTrue(os.path.isabs(out), out)
                self.assertEqual(os.path.realpath(out), os.path.realpath(os.path.join(tmp, found, "zstd")))

    def test_a_recorder_that_cannot_start_is_tried_again_later(self):
        with tempfile.TemporaryDirectory() as root, unittest.mock.patch.object(d.shutil, "which", lambda name: "/bin/true"):
            rec = d.TraceRecorder(os.path.join(root, "trace"), 1 << 20, lambda: None)
            with unittest.mock.patch.object(d.subprocess, "Popen", side_effect=BlockingIOError(11, "no more processes")) as popen:
                rec.tick()
                rec.tick()
                self.assertEqual(popen.call_count, 1)
                rec.retry_at = 0.0
                rec.tick()
                self.assertEqual(popen.call_count, 2)
            self.assertIsNone(rec.proc)
            rec.stop()

    def test_a_failed_trace_check_is_tried_again_later(self):
        with tempfile.TemporaryDirectory() as root, unittest.mock.patch.object(d.shutil, "which", lambda name: "/bin/true"):
            rec = d.TraceRecorder(os.path.join(root, "trace"), 1 << 20, lambda: None)
        rec.proc = unittest.mock.Mock(**{"poll.return_value": None})
        with unittest.mock.patch.object(rec, "size", side_effect=OSError(errno.EIO, "stat")) as size:
            rec.maintain(False)
            rec.maintain(False)
            self.assertEqual(size.call_count, 1)
        with unittest.mock.patch.object(rec, "restart", side_effect=[OSError(errno.EIO, "chmod"), None]) as restart, \
                unittest.mock.patch.object(rec, "size", return_value=0):
            for call, asked in ((0, True), (1, False), (2, False), (2, False)):  # the first one still waits
                rec.maintain(asked)
                self.assertEqual(restart.call_count, call)
                rec.retry_at = 0.0

    def test_a_failed_cleanup_is_done_before_the_next_recording(self):
        with tempfile.TemporaryDirectory() as root, unittest.mock.patch.object(d.shutil, "which", lambda name: "/bin/true"):
            rec = d.TraceRecorder(root, 1 << 20, unittest.mock.Mock())
            rec.out, rec.proc = os.path.join(root, "trace-old.dat"), unittest.mock.Mock(returncode=0)
            for f in (rec.out, rec.out + ".cpu0"):
                with open(f, "w") as out:
                    out.write("x")
            with unittest.mock.patch.object(d.os, "killpg"), unittest.mock.patch.object(d.subprocess, "Popen") as popen, \
                    unittest.mock.patch.object(d, "try_compress") as compress:
                with unittest.mock.patch.object(d.os, "unlink", side_effect=OSError(errno.EIO, "unlink")):
                    rec.maintain(True)
                    rec.retry_at = 0.0
                    rec.maintain(False)  # fails again: no new recording yet
                self.assertEqual((rec.proc, popen.call_count), (None, 0))
                rec.retry_at = 0.0
                rec.maintain(False)
                compress.assert_called_once_with(os.path.join(root, "trace-old.dat"))
                rec.on_split.assert_called_once_with()
                self.assertEqual((popen.call_count, os.listdir(root)), (1, ["trace-old.dat"]))

    def test_dead_recorder_leaves_no_per_cpu_files(self):
        with tempfile.TemporaryDirectory() as root:
            exe, out = os.path.join(root, "trace-cmd"), os.path.join(root, "trace")
            with open(exe, "w") as f:  # dies with a recorder still running, as after a crash
                f.write('#!/bin/sh\nfor o; do :; done\necho x > "$o.cpu0"\n(while :; do echo x >> "$o.cpu1"; sleep 0.01; done) &\n'
                        'sleep 0.1\nexit 1\n')
            os.chmod(exe, 0o755)
            with unittest.mock.patch.object(d.shutil, "which", lambda name: exe):
                lock = d.lock_root(root)
                rec = d.TraceRecorder(out, 1 << 20, lambda: None, (lock,))
            rec.start()
            os.close(lock)  # as when the daemon is killed: what is left of the recording holds the archive
            try:
                rec.proc.wait(timeout=10)
                self.assertRaises(SystemExit, d.lock_root, root)
                self.assertEqual(len(os.listdir(out)), 2)
                rec.tick()
                time.sleep(0.1)
                self.assertEqual(os.listdir(out), [])
            finally:
                rec.stop()  # also kills the writer left behind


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
            gsp, clock = tl.gsp_events_for_members([gdir])
            self.assertEqual([t for t, _ in gsp], [1_000_000 + i * 10_000_000 + 10**12 + 10**6 for i in range(4)])
            self.assertEqual({offset for offset, _ in clock}, {wall_minus_mono})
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
                    f.write(json.dumps({"seq": seq, "tid": 1, "t_ns": [100, 8_000_100, 21_000_100][seq], "dur_ns": 10_000_000, "dev": "/dev/nvidiactl",
                                        "nr": "0x2a", "rc": 0, "errno": 0}) + "\n")
            ioctl = tl.ioctl_events(f"{cap}@{(10**12 + 6_000_000) / 1e9}")
            out = tl.merge([gsp, trace, ioctl])
            kinds = [line.split(" ")[1] for line in out]
            self.assertEqual(kinds, ["gsp", "ioctl", "gsp", "ioctl", "trace", "gsp", "ioctl", "gsp"])
            self.assertEqual(out, sorted(out))
            window = tl.merge([gsp, trace, ioctl], since=t_trace, until=t_trace)
            self.assertEqual(len(window), 1)
            self.assertIn("dma_fence_signaled", window[0])

    def test_gsp_reboot_starts_new_offset(self):
        with tempfile.TemporaryDirectory() as root:
            p = os.path.join(root, "current.log")
            # GSP ts goes back by more than 10 ms: new boot; back by less (rings read apart): same boot
            rows = [(10**12 + 5 * 10**9, 5 * 10**9), (10**12 + 8 * 10**9 + 2, 8 * 10**9),
                    (10**12 + 8 * 10**9 + 3, 8 * 10**9 - 1000), (2 * 10**12 + 4, 3)]
            with open(p, "w") as f:
                for host, gsp in rows:
                    f.write(f"{d.iso_ns(host)} {host} {gsp} LOGRM site 0x1\n")
            events, _ = tl.gsp_events_for_members([p])
            self.assertEqual([t for t, _ in events], [10**12 + 5 * 10**9, 10**12 + 8 * 10**9,
                                                      10**12 + 8 * 10**9 - 1000, 2 * 10**12 + 4])
            # a reset that steps GSP time back by only half a second is a new boot too
            with open(p, "w") as f:
                for host, gsp in ((3 * 10**12, 10 * 10**9), (3 * 10**12 + 10**9, 95 * 10**8)):
                    f.write(f"{d.iso_ns(host)} {host} {gsp} LOGRM site 0x1\n")
            events, _ = tl.gsp_events_for_members([p])
            self.assertEqual([t for t, _ in events], [3 * 10**12, 3 * 10**12 + 10**9])

    def test_a_ring_held_for_a_poll_is_no_reboot(self):
        def events(*rows):
            with tempfile.TemporaryDirectory() as root:
                p = os.path.join(root, "current.log")
                with open(p, "w") as f:
                    for host, gsp, ring in rows:
                        f.write(f"{d.iso_ns(host)} {host} {gsp} {ring} " + (d.HELD_NOTE if gsp == "-" else "site 0x1") + "\n")
                return [t for t, text in tl.gsp_events_for_members([p])[0] if "gsp=" in text]
        s, ms = 10**9, 10**6
        # LOGINIT's tail was poisoned at 111 s, so its older record is logged a poll later: the same boot
        def late(wall, gsp):
            return (wall, "-", "LOGINIT"), (wall, gsp, "LOGINIT")
        first = (111 * s, 11 * s, "LOGRM")
        self.assertEqual(events(first, *late(112 * s, 10_100 * ms)), [111 * s, 110_100 * ms])
        self.assertEqual(events(first, *late(114 * s, 8_100 * ms)), [111 * s, 108_100 * ms])
        # only the ring that was held, and only in that poll
        self.assertEqual(events(first, (112 * s, 10_100 * ms, "LOGINTR")), [111 * s, 112 * s])
        self.assertEqual(events(first, *late(112 * s, 10_100 * ms), (113 * s, 10_200 * ms, "LOGINIT")),
                         [111 * s, 110_100 * ms, 113 * s])
        # a held ring that a reboot started over
        self.assertEqual(events((110 * s, 10 * s, "LOGINIT"), *late(112 * s, 9 * s)), [110 * s, 112 * s])
        # a reboot half a second back: LOGRM's own step tells it, for LOGINIT's line of the same poll too
        self.assertEqual(events((110 * s, 9 * s, "LOGINIT"), (111 * s, 10 * s, "LOGRM"),
                                (112 * s, 9_400 * ms, "LOGINIT"), (112 * s, 9_500 * ms, "LOGRM")),
                         [110 * s, 111 * s, 111_900 * ms, 112 * s])
        # a reboot far back whose first poll has only the other ring
        self.assertEqual(events((111 * s, 11 * s, "LOGRM"), (112 * s, 1 * s, "LOGINIT")), [111 * s, 112 * s])

    def test_trace_clock_per_host_boot(self):
        with tempfile.TemporaryDirectory() as root:
            p = os.path.join(root, "current.log")
            # appended across a host reboot whose CLOCK_MONOTONIC ran past the old boot's: wall - mono changes
            with open(p, "w") as f:
                for wall, mono in ((10**15, 10**12), (10**15 + 10**9, 10**12 + 10**9), (2 * 10**15, 5 * 10**12)):
                    f.write(f"{d.iso_ns(wall)} {mono} - - # note\n")
            _, clock = tl.gsp_events_for_members([p])
            with self.assertRaises(SystemExit):
                tl.trace_offset([clock])
            # one boot, slewed by NTP: its median
            self.assertEqual(tl.trace_offset([clock[:2] + [(clock[0][0] + 10**6, 2 * 10**12)]]), clock[0][0])
            self.assertIsNone(tl.trace_offset([]))
            exact = 1_765_000_000_123_456_789  # more than a float holds
            self.assertEqual(tl.trace_offset([[(exact, 1), (exact, 2)]]), exact)
            with self.assertRaises(SystemExit):
                tl.trace_offset([[(100, 50), (101, 2)]])
            self.assertEqual(tl.trace_offset([[(100, 50)], [(101, 2)]]), 100)

    def test_segment_deleted_while_reading(self):
        with tempfile.TemporaryDirectory() as root:
            with open(os.path.join(root, "current.log"), "w") as f:
                f.write(f"{d.iso_ns(10**15)} 1 5 LOGRM site 0x1\n")
            with unittest.mock.patch.object(tl, "_list_gsp_dir", lambda path: [os.path.join(root, "gsp-20200101T000001.000000000Z.log")]):
                events, _ = tl.gsp_events_for_members([root])
            self.assertEqual(len(events), 1)

    def test_a_symlinked_directory_keeps_its_own_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = os.path.realpath(tmp)
            for sub in ("else/gpu", "else/child", "gpu"):
                os.makedirs(os.path.join(root, sub))
            os.symlink(os.path.join(root, "else", "child"), os.path.join(root, "link"))
            for sub, n in (("else/gpu", 1), ("gpu", 2)):
                with open(os.path.join(root, sub, "current.log"), "w") as f:
                    f.write(f"{d.iso_ns(10**15 + n)} {10**9 + n} {n} LOGRM site 0x{n}\n")
            # link/.. is else/, so this is else/gpu/current.log, not the gpu/current.log beside link
            moved = os.path.join(root, "link", "..", "gpu", "current.log")
            self.assertEqual(tl.norm_path(moved), os.path.join(root, "else", "gpu", "current.log"))
            events, _ = tl.gsp_events_for_members([os.path.join(root, "gpu", "current.log"), moved])
            self.assertEqual(len(events), 2)

    def test_parse_time(self):
        self.assertEqual(tl.parse_time_ns("1.5"), 1_500_000_000)
        self.assertEqual(tl.parse_time_ns("-1.5"), -1_500_000_000)
        self.assertEqual(tl.parse_time_ns("-0.5"), -500_000_000)
        self.assertEqual(tl.parse_time_ns("+2"), 2_000_000_000)
        self.assertEqual(tl.parse_time_ns("1970-01-01T00:00:01.000000007Z"), 1_000_000_007)
        self.assertEqual(tl.parse_time_ns(d.iso_ns(1_765_000_000_123_456_789)), 1_765_000_000_123_456_789)

    def test_rotation_and_compression_while_reading_lose_nothing(self):
        def line(i):
            return f"{d.iso_ns(10**15 + i)} {i} {i} LOGRM site 0x{i}\n"

        def rotate(root, compress):
            cur, rotated = os.path.join(root, "current.log"), os.path.join(root, "gsp-20260102T000000.000000000Z.log")
            os.rename(cur, rotated)
            with open(cur, "w") as f:
                f.write(line(3))
            if compress:
                d.compress(rotated)

        # at each point where the daemon can act between two steps of the reader: before a listing or an open
        for compress in (False, True):
            for step in range(5):
                with self.subTest(compress=compress, step=step), tempfile.TemporaryDirectory() as root:
                    old = os.path.join(root, "gsp-20260101T000000.000000000Z.log")
                    for path, i in ((old, 1), (os.path.join(root, "current.log"), 2)):
                        with open(path, "w") as f:
                            f.write(line(i))
                    calls = [0]

                    def racing(real):
                        def call(path, **kw):
                            if calls[0] == step:
                                calls[0] += 1  # before the daemon's own work
                                if compress:
                                    d.compress(old)
                                rotate(root, compress)
                            else:
                                calls[0] += 1
                            return real(path, **kw)
                        return call
                    with unittest.mock.patch.object(tl, "_list_gsp_dir", racing(tl._list_gsp_dir)), \
                            unittest.mock.patch.object(tl, "open", racing(open), create=True), \
                            unittest.mock.patch.object(tl, "read_text", racing(tl.read_text)):
                        events, _ = tl.gsp_events_for_members([root])
                    self.assertGreater(calls[0], step)
                    sites = [t.split("site ")[1] for _, t in events]
                    # the third call (second listing) fixes the set of files: a later rotation is not part of it
                    self.assertEqual(sites, ["0x1", "0x2", "0x3"] if step < 3 else ["0x1", "0x2"])

    def test_a_line_still_being_written_is_left_out(self):
        with tempfile.TemporaryDirectory() as root:
            cur = os.path.join(root, "current.log")
            with open(cur, "w") as f:
                f.write("one\ntwo\nthr")
            self.assertEqual(list(tl.gsp_texts(root).values()), [["one", "two"]])
            self.assertEqual(list(tl.gsp_texts(cur).values()), [["one", "two"]])
            seg = os.path.join(root, "gsp-20200101T000001.000000000Z.log")
            os.rename(cur, seg)  # nothing more is written to a finished one
            for path in (root, seg):
                self.assertEqual(tl.gsp_texts(path)[seg], ["one", "two", "thr"])

    def test_a_rotation_that_failed_does_not_hide_the_current_log(self):
        with tempfile.TemporaryDirectory() as root:
            cur, tries = os.path.join(root, "current.log"), []
            with open(cur, "w") as f:
                f.write("line\n")

            def between_the_renames(path, **kw):
                tries.append(path)
                if len(tries) == 1:
                    raise FileNotFoundError(path)
                return open(path, **kw)
            with unittest.mock.patch.object(tl, "open", between_the_renames, create=True):
                self.assertEqual(tl.gsp_texts(root), {cur: ["line"]})

    def test_a_rollback_after_the_second_listing_loses_nothing(self):
        with tempfile.TemporaryDirectory() as root:
            cur, seg = os.path.join(root, "current.log"), os.path.join(root, "gsp-20260101T000000.000000000Z.log")
            with open(seg, "w") as f:
                f.write("line\n")
            read = tl._read_gsp_file

            def rolled_back(path):
                if os.path.exists(seg):
                    os.rename(seg, cur)
                return read(path)
            with unittest.mock.patch.object(tl, "_read_gsp_file", rolled_back):
                self.assertEqual(tl.gsp_texts(root), {cur: ["line"]})

    def test_endless_rotation_does_not_hang_the_reader(self):
        with tempfile.TemporaryDirectory() as root:
            names = iter(range(10**6))
            with unittest.mock.patch.object(tl, "_list_gsp_dir", lambda path: [os.path.join(root, f"gsp-{next(names)}.log")]):
                with self.assertRaises(SystemExit):
                    tl.gsp_texts(root)

    def test_same_gpu_files_share_one_offset(self):
        with tempfile.TemporaryDirectory() as root:
            gdir = os.path.join(root, "0000:01:00.0")
            os.makedirs(gdir)
            a = os.path.join(gdir, "gsp-20260101T000000.000000000Z.log")
            b = os.path.join(gdir, "current.log")
            # (wall=101s, GSP=1s) and (wall=110s, GSP=2s): shared min offset 100s -> 101s and 102s
            with open(a, "w") as f:
                f.write(f"{d.iso_ns(101 * 10**9)} {101 * 10**9} {1 * 10**9} LOGRM site 0x1\n")
            with open(b, "w") as f:
                f.write(f"{d.iso_ns(110 * 10**9)} {110 * 10**9} {2 * 10**9} LOGRM site 0x2\n")
            directory, _ = tl.gsp_events_for_members([gdir])
            grouped, _ = tl.gsp_events_for_members([a, b])
            self.assertEqual([t for t, _ in grouped], [t for t, _ in directory])
            self.assertEqual([t for t, _ in grouped], [101 * 10**9, 102 * 10**9])
            alone_b, _ = tl.gsp_events_for_members([b])
            self.assertEqual([t for t, _ in alone_b], [110 * 10**9])

    def test_directory_name_with_glob_characters_is_taken_literally(self):
        with tempfile.TemporaryDirectory() as root:
            name = "gsp-20260101T000000.000000000Z.log"
            for sub in ("gpu1", "gpu[1]"):
                os.makedirs(os.path.join(root, sub))
                with open(os.path.join(root, sub, name), "w") as f:
                    f.write("")
            literal = os.path.join(root, "gpu[1]")
            self.assertEqual(tl._list_gsp_dir(literal), [os.path.join(literal, name)])
            self.assertEqual(tl._list_gsp_dir(os.path.join(root, "gpu1")), [os.path.join(root, "gpu1", name)])

    def test_compressing_segment_is_listed_once(self):
        with tempfile.TemporaryDirectory() as root:
            line = f"{d.iso_ns(10**15)} 1 5 LOGRM site 0x1\n"
            raw = os.path.join(root, "gsp-20260101T000000.000000000Z.log")
            with open(raw, "w") as f:
                f.write(line)
            with gzip.open(raw + ".gz", "wt") as f:
                f.write(line)
            with open(os.path.join(root, "current.log"), "w") as f:
                f.write("")
            self.assertEqual(tl._list_gsp_dir(root), [raw])
            events, _ = tl.gsp_events_for_members([root])
            self.assertEqual(len(events), 1)

    def test_host_monotonic_reset_starts_new_offset(self):
        with tempfile.TemporaryDirectory() as root:
            p = os.path.join(root, "current.log")
            # Host reboot: CLOCK_MONOTONIC resets, and the new GSP timestamp is above the previous boot's max.
            # Without the monotonic test both lines would share the first boot's offset.
            rows = [(10**12 + 8 * 10**9, 5 * 10**9, 8 * 10**9),
                    (2 * 10**12 + 9 * 10**9, 10**6, 9 * 10**9)]
            with open(p, "w") as f:
                for wall, mono, gsp in rows:
                    f.write(f"{d.iso_ns(wall)} {mono} {gsp} LOGRM site 0x1\n")
            events, _ = tl.gsp_events_for_members([p])
            self.assertEqual([t for t, _ in events], [10**12 + 8 * 10**9, 2 * 10**12 + 9 * 10**9])

    def test_a_host_boot_past_both_old_clocks_starts_new_offset(self):
        with tempfile.TemporaryDirectory() as root:
            p = os.path.join(root, "current.log")
            # only (wall - monotonic) tells the second boot: both its clocks are past the first boot's
            rows = [(10**12, 5 * 10**9, 4 * 10**9), (10**12 + 10**9, 6 * 10**9, 5 * 10**9),
                    (10**12 + 60 * 10**9, 9 * 10**9, 8 * 10**9)]
            with open(p, "w") as f:
                for wall, mono, gsp in rows:
                    f.write(f"{d.iso_ns(wall)} {mono} {gsp} LOGRM site 0x1\n")
            events, _ = tl.gsp_events_for_members([p])
            self.assertEqual([t for t, _ in events], [wall for wall, _, _ in rows])
            # one boot whose clock was an hour ahead until NTP set it back: the later offset holds for both lines
            rows = [(10**12 + 3610 * 10**9, 10 * 10**9, 5 * 10**9), (10**12 + 12 * 10**9, 12 * 10**9, 7 * 10**9)]
            with open(p, "w") as f:
                for wall, mono, gsp in rows:
                    f.write(f"{d.iso_ns(wall)} {mono} {gsp} LOGRM site 0x1\n")
            events, _ = tl.gsp_events_for_members([p])
            self.assertEqual([t for t, _ in events], [10**12 + 10 * 10**9, 10**12 + 12 * 10**9])
            # the same two lines, each in a segment of its own that was rotated when the clock showed the line's time
            for wall, mono, gsp in rows:
                with unittest.mock.patch.object(d.time, "time_ns", return_value=wall):
                    seg = d.segment_name(root, "gsp", ".log")
                with open(seg, "w") as f:
                    f.write(f"{d.iso_ns(wall)} {mono} {gsp} LOGRM site 0x1\n")
            open(p, "w").close()
            events, _ = tl.gsp_events_for_members([root])
            self.assertEqual([t for t, _ in events], [10**12 + 10 * 10**9, 10**12 + 12 * 10**9])


class Cli(unittest.TestCase):
    def test_help(self):
        here = os.path.dirname(os.path.abspath(__file__))
        for tool in ("nv_rs_logd.py", "nv_rs_timeline.py"):
            subprocess.run([sys.executable, os.path.join(here, tool), "--help"], check=True, capture_output=True)


if __name__ == "__main__":
    unittest.main()
