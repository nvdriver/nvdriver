# SPDX-License-Identifier: MIT
"""Synthetic RM replies only."""
import contextlib
import ctypes
import io
from pathlib import Path
import struct
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import probe_class_tail as probe


class DeviceClassTail(unittest.TestCase):
    def setUp(self):
        self.calls = []
        self.words = (0x41, 0xC597, 0xC5C0)
        self.fault = None

    def control(self, ctl, client, device, cmd, size, data):
        self.assertEqual((ctl, client, device, size), (1, 2, 3, len(data)))
        self.calls.append(cmd)
        if cmd == 0x00800292:
            count, seed = {1: (0, 0xa5), 4: (1, 0x5a), 5: (0, 0x3c)}[len(self.calls)]
            self.assertEqual(data, struct.pack("<I", count) + bytes([seed]) * 800)
            if self.fault == "status":
                return 0x56, data
            if self.fault == "short":
                return 0, data[:-1]
            if self.fault == "count":
                return 0, struct.pack("<I", 201) + data[4:]
            words = self.words[::-1] if self.fault == "order" and count else self.words
            prefix = struct.pack("<4I", 3, *words)
            if self.fault == "unwritten":
                prefix = prefix[:-4]
            tail = data[len(prefix):]
            return 0, prefix + (bytes(len(tail)) if self.fault == "zero" else tail)

        self.assertEqual((cmd, size), (0x00800201, 16))
        cap, pad, ptr = struct.unpack("<IIQ", data)
        if len(self.calls) == 2:
            self.assertEqual((cap, pad, ptr), (0, 0, 0))
            return 0, struct.pack("<IIQ", 3, int(self.fault == "padding"), 0)
        self.assertEqual((cap, pad), (5, 0))
        self.assertNotEqual(ptr, 0)
        buf = (ctypes.c_uint32 * 5).from_address(ptr)
        self.assertEqual(buf[:], [0xcccccccc] * 5)
        buf[:3] = self.words
        if self.fault == "guard":
            buf[-1] = 0
        if self.fault == "incomplete":
            buf[1] = 0xcccccccc
        return 0, struct.pack("<IIQ", 3, 0, ptr + int(self.fault == "pointer"))

    def capture(self):
        self.calls.clear()
        out = {}
        with patch.object(probe.rm, "control", self.control):
            self.assertEqual(probe.collect(1, 2, 3, out), 0)
        return out["capture"]

    def test_three_distinct_tails_and_v1_agree(self):
        d = self.capture()
        self.assertEqual(d["v1"], list(self.words))
        self.assertTrue(all(v["matches_v1"] for v in d["v2"]))
        self.assertEqual([v["tail_hex"] for v in d["v2"]], [seed * 788 for seed in ("a5", "5a", "3c")])
        self.assertTrue(d["lists_equal"])
        self.assertEqual([v["tail_preserved"] for v in d["v2"]], [788] * 3)
        self.assertTrue(all(v["tail_unchanged"] and v["tail_zero"] == 0 for v in d["v2"]))

    def test_zeroed_tail_is_measured_separately_from_order(self):
        self.fault = "zero"
        d = self.capture()
        self.assertTrue(d["lists_equal"])
        self.assertTrue(all(not v["tail_unchanged"] and v["tail_zero"] == 788 for v in d["v2"]))
        self.fault = "order"
        d = self.capture()
        self.assertFalse(d["lists_equal"])
        self.assertEqual([v["matches_v1"] for v in d["v2"]], [True, False, True])
        self.assertTrue(all(v["tail_unchanged"] for v in d["v2"]))

    def test_bad_reply_stops_before_another_control(self):
        for fault, calls in (("status", 1), ("short", 1), ("count", 1), ("unwritten", 1),
                             ("padding", 2), ("pointer", 3), ("guard", 3), ("incomplete", 3)):
            with self.subTest(fault=fault):
                self.fault = fault
                with self.assertRaises(RuntimeError):
                    self.capture()
                self.assertEqual(len(self.calls), calls)

    def test_cleanup_failure_suppresses_output(self):
        out = io.StringIO()
        def fail_cleanup(model, query, *, target_device):
            data = {"rm_api_version": "580.178.04"}
            with patch.object(probe.rm, "control", self.control):
                self.assertEqual(query(1, 2, 3, data), 0)
            self.assertIn("capture", data)
            raise RuntimeError("cleanup")

        with patch.object(probe.rm, "run_r580_guest_probe", side_effect=fail_cleanup) as run:
            with patch.object(sys, "argv", ["probe", "--capture", "ad102"]):
                with contextlib.redirect_stderr(io.StringIO()), contextlib.redirect_stdout(out):
                    self.assertEqual(probe.main(), 1)
        run.assert_called_once_with("ad102", probe.collect, target_device=True)
        self.assertEqual(out.getvalue(), "")


if __name__ == "__main__":
    unittest.main()
