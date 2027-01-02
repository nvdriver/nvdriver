"""Synthetic R580 video controls. No driver, device or GPU required."""
import contextlib
import ctypes
import io
import json
from pathlib import Path
import struct
import sys
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import probe_fb_stats as rm
import probe_video_caps as probe


class VideoCapsTests(unittest.TestCase):
    def setUp(self):
        self.calls = []
        self.fault = None

    def control(self, cmd, size, data):
        self.assertEqual(size, len(data))
        self.assertIn(cmd, (0x801B01, 0x801B02, 0x801C01, 0x801C02))
        decoder = cmd in (0x801C01, 0x801C02)
        caps = bytes.fromhex("0100000016000000") if decoder else bytes(5)
        if self.fault == "payload":
            caps = b"\xa5" + caps[1:]
        if cmd in (0x801C02, 0x801B02):
            instance = struct.unpack("<8xI", data)[0]
            self.assertEqual(data, struct.pack("<8xI", instance if decoder else 0))
            self.calls.append((cmd, instance))
            if instance in (1, 7):
                return 0x56, data
            return 0, caps.ljust(12, b"\0")

        n, padding, ptr = struct.unpack_from("<IIQ", data)
        self.assertEqual(padding, 0)
        self.assertEqual(size, 24 if decoder else 16)
        instance = struct.unpack_from("<I", data, 16)[0] if decoder else 0
        if decoder:
            self.assertEqual(data[20:], bytes(4))
        self.calls.append((cmd, instance, n, not ptr))
        if n > len(caps):
            status = 0x5B
        elif not ptr or n < len(caps):
            status = 0x1F
        else:
            status = 0x56 if instance in (1, 7) else 0
        if ptr:
            table = (ctypes.c_ubyte * 16).from_address(ptr)
            self.assertEqual(bytes(table), b"\xa5" * 16)
            if not status:
                table[:n] = caps
                if self.fault == "mismatch":
                    table[0] ^= 1
                if self.fault == "short":
                    table[n - 1] = 0xA5
                if self.fault == "tail":
                    table[n] = 1
            elif self.fault == "refusal":
                table[0] = 0
        if self.fault == "header":
            data = data[:8] + bytes(8) + data[16:]
        return status, data

    def test_default_is_four_canonical_requests(self):
        result = probe.read_video_caps(self.control)
        self.assertEqual(self.calls, [(0x801C02, 0), (0x801C01, 0, 8, False),
                                      (0x801B02, 0), (0x801B01, 0, 5, False)])
        for item, caps in [(result["nvdec"][0], "0100000016000000"), (result["msenc"], "0000000000")]:
            self.assertEqual(item["v2"]["caps"], caps)
            self.assertEqual(item["v1"], [{"size": len(caps) // 2, "null": False, "status": 0,
                                           "caps": caps, "matches_v2": True}])

    def test_common_sizes_and_absent_decoder(self):
        result = probe.read_video_caps(self.control, edge_cases=True)
        primary, absent = result["nvdec"]
        for item, sizes, statuses in [
            (primary, [8, 7, 9, 0], [0, 31, 91, 31]),
            (result["msenc"], [5, 4, 6, 8, 0], [0, 31, 91, 91, 31]),
        ]:
            self.assertEqual([r["size"] for r in item["v1"]], sizes)
            self.assertEqual([r["status"] for r in item["v1"]], statuses)
            self.assertTrue(all(r["caps"] is None and not r["null"] for r in item["v1"][1:]))
        self.assertEqual(absent["v2"], {"instance": 1, "status": 86, "caps": None})
        self.assertTrue(absent["v1"][0]["matches_v2"])

    def test_ad102_selector_normalization_and_refusal_order(self):
        rows = probe.read_video_caps(self.control, edge_cases=True, extended=True)["nvdec"]
        self.assertEqual([r["instance"] for r in rows], [0, 1, 7, 8, 255])
        self.assertEqual([r["v2"]["instance"] for r in rows], [0, 1, 7, 0, 0])
        self.assertEqual([r["v2"]["status"] for r in rows], [0, 86, 86, 0, 0])
        self.assertEqual([(r["size"], r["status"]) for r in rows[0]["v1"] if r["null"]],
                         [(8, 31), (9, 91)])
        self.assertEqual([r["status"] for r in rows[1]["v1"]], [86, 91])
        self.assertEqual(len(self.calls), 22)

    def test_table_difference_is_visible(self):
        self.fault = "mismatch"
        result = probe.read_video_caps(self.control)
        self.assertFalse(result["msenc"]["v1"][0]["matches_v2"])

    def test_guard_byte_in_table_is_reported_as_data(self):
        for self.fault, matches in (("payload", True), ("short", False)):
            with self.subTest(fault=self.fault):
                result = probe.read_video_caps(self.control)
                for item in (result["nvdec"][0], result["msenc"]):
                    self.assertIn("a5", item["v1"][0]["caps"])
                    self.assertIs(item["v1"][0]["matches_v2"], matches)

    def test_bad_header_overrun_and_write_on_refusal_stop(self):
        for self.fault in ("header", "tail", "refusal"):
            self.calls.clear()
            with self.subTest(fault=self.fault), self.assertRaises(RuntimeError):
                probe.read_video_caps(self.control, edge_cases=True)
            self.assertEqual(len(self.calls), 3 if self.fault == "refusal" else 2)

    def test_unexpected_v2_reply_stops_before_nested_copy(self):
        for reply in ((0, bytes(11)), (0, bytes(8) + b"\x03\0\0\0"),
                      (0x56, b"x" * 12), (0x40, bytes(12))):
            control = mock.Mock(return_value=reply)
            with self.subTest(reply=reply), self.assertRaises(RuntimeError):
                probe.read_video_caps(control)
            control.assert_called_once()
        with self.assertRaises(RuntimeError):
            probe.inline_caps(mock.Mock(return_value=(0, bytes(5) + b"x" * 7)), probe.MSENC, 0)

    def cli(self, *, version=b"580.178.04", free=0, ids=(7,), bus=1):
        def ioctl(fd, cmd, data):
            if cmd == rm.ESC_CHECK_VERSION:
                return struct.pack("<II64s", 0, 1, version)
            if cmd == rm.ESC_REGISTER_FD:
                return data
            self.assertEqual(cmd, rm.ESC_FREE)
            return data[:12] + struct.pack("<I", free)

        def control(ctl, client, obj, cmd, size, data=b""):
            if cmd == 0x214:
                return 0, struct.pack(f"<{len(ids)}I", *ids).ljust(size, b"\xff")
            if cmd == 0x21B:
                return 0, struct.pack("<IIHH", ids[0], 0, bus, 0)
            if cmd in (0x215, 0x205):
                return 0, bytes(size)
            self.assertEqual((ctl, client, obj), (10, 101, 202))
            return self.control(cmd, size, data)

        stdout = io.StringIO()
        with (mock.patch.object(Path, "read_text", side_effect=["0x10de", "0x1e30"]),
              mock.patch.object(rm, "os") as os, mock.patch.object(rm, "ioctl", ioctl),
              mock.patch.object(rm, "alloc", side_effect=[(101, 0), (202, 0), (303, 0)]),
              mock.patch.object(rm, "device_minor", return_value=7), mock.patch.object(rm, "control", control),
              contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(io.StringIO())):
            os.open.side_effect = [10, 11]
            rc = probe.main(["--capture", "tu102"])
            expected = [mock.call(fd) for fd in (10, 11)[:os.open.call_count]]
            self.assertCountEqual(os.close.call_args_list, expected)
        return rc, stdout.getvalue()

    def test_allocated_device_and_sanitized_output(self):
        rc, output = self.cli()
        self.assertEqual(rc, 0)
        row = json.loads(output)
        self.assertEqual(set(row), {"rm_api_version", "model", "nvdec", "msenc"})
        self.assertEqual(row["model"], "tu102")
        self.assertEqual(row["rm_api_version"], "580.178.04")
        self.assertEqual(set(row["nvdec"][0]["v1"][0]), {"size", "null", "status", "caps", "matches_v2"})

    def test_single_card_version_and_cleanup_fail_closed(self):
        for args in ({"ids": (7, 8)}, {"version": b"620.85.02"}, {"bus": 2}, {"free": 31}):
            self.calls.clear()
            with self.subTest(args=args):
                self.assertEqual(self.cli(**args), (1, ""))
                self.assertEqual(len(self.calls), 4 if "free" in args else 0)

    def test_opt_in_precedes_access(self):
        with mock.patch.object(rm, "run_r580_guest_probe") as run, contextlib.redirect_stderr(io.StringIO()):
            for args in ([], ["--capture", "tu102", "--edge-cases", "--ad102-extended"],
                         ["--capture", "ad102", "--ad102-extended"]):
                with self.assertRaises(SystemExit):
                    probe.main(args)
            run.assert_not_called()


if __name__ == "__main__":
    unittest.main()
