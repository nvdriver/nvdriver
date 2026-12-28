"""Synthetic R580 ioctl replies. No driver, device or GPU required."""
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
import probe_engine_caps as probe
import probe_fb_stats as rm


class EngineProbeTests(unittest.TestCase):
    def setUp(self):
        self.engines = [1, 9, 10, 11, 12, 13, 19, 27, 34]
        self.caps = bytes.fromhex("e303 e303 e403 ea03 f203")
        self.mask = 0x1F
        self.requests = []
        self.legacy_response = False

    def control(self, cmd, size, data=b""):
        self.requests.append((cmd, size, data))
        if cmd == 0x20800170:
            return 0, struct.pack("<I", len(self.engines)) + b"".join(
                struct.pack("<I", engine) for engine in self.engines
            ).ljust(size - 4, b"\0")
        if cmd == 0x20800124:
            engine, capacity, pointer = struct.unpack("<IIQ", data)
            classes = [0xC365, 0x902D, 0xA140, 0xC369, 0xC597, 0xC5C0] if engine == 1 else [0xC5B5]
            if pointer:
                self.assertEqual(capacity, len(classes) + 2)
                words = (ctypes.c_uint32 * capacity).from_address(pointer)
                self.assertEqual(list(words), [0xA5A5A5A5] * capacity)
                words[:len(classes)] = classes
            else:
                self.assertEqual(capacity, 0)
            return 0, struct.pack("<IIQ", engine, len(classes), pointer)
        if cmd == 0x20802A0A:
            return 0, self.caps.ljust(128, b"\0") + struct.pack("<Q", self.mask)
        self.assertEqual((cmd, size, data[4:]), (0x20802A03, 8, b"\0\0\xa5\x5a"))
        engine = struct.unpack_from("<I", data)[0]
        alias = engine >= 0x40
        index = engine - (0x40 if alias else 9)
        if alias and self.legacy_response:
            return 0x56, data
        pad = b"\0\0" if self.legacy_response else data[6:]
        return 0, data[:4] + self.caps[2 * index:2 * index + 2] + pad

    def test_tu102_inventory_class_order_and_aliases(self):
        result = probe.read_engine_caps(self.control)
        self.assertEqual(result["engines"], self.engines)
        self.assertEqual([q["engine"] for q in result["classes"]], self.engines)
        self.assertEqual(result["classes"][0]["classes"], ["0xc365", "0x902d", "0xa140", "0xc369", "0xc597", "0xc5c0"])
        self.assertEqual([q["engine"] for q in result["ce"]], [9, 64, 10, 65, 11, 66, 12, 67, 13, 68])
        self.assertEqual(result["ce"][-1], {"index": 4, "engine": 68, "alias": True, "aggregate": "f203",
                                            "status": 0, "response": "f203a55a"})

    def test_ad102_alias_refusal_and_padding_change_remain_visible(self):
        self.engines = [1, 9, 10, 11, 12, 19, 28, 29, 34, 51]
        self.mask = 0xF
        self.caps = bytes.fromhex("e303 e303 e603 ea03")
        self.legacy_response = True
        result = probe.read_engine_caps(self.control)
        self.assertEqual(len(result["ce"]), 8)
        self.assertEqual(result["ce"][-2]["response"], "ea030000")
        self.assertEqual(result["ce"][-1]["status"], 0x56)
        self.assertEqual(result["ce"][-1]["response"], "0000a55a")

    def test_copy_queries_require_both_inventories(self):
        self.engines = [1, 9, 10, 12, 19]
        self.mask = 0b1101
        result = probe.read_engine_caps(self.control)
        self.assertEqual([q["engine"] for q in result["ce"]], [9, 64, 12, 67])

    def test_bad_engine_lists_stop_before_class_query(self):
        for self.engines in ([], [9], [1, 9, 9], [1, 0], [1, 0xFFFFFFFF], list(range(1, 18))):
            with self.subTest(engines=self.engines), self.assertRaises(RuntimeError):
                probe.read_engine_caps(self.control)
        self.assertTrue(all(cmd == 0x20800170 for cmd, _, _ in self.requests))

    def test_class_refusal_and_bad_counts_never_issue_fill(self):
        for status, count in [(0x56, 0), (0, 0), (0, 65), (0, 0xFFFFFFFF), (2, 1)]:
            control = mock.Mock(return_value=(status, struct.pack("<IIQ", 9, count, 0)))
            if status == 0x56:
                self.assertEqual(probe.engine_classes(control, 9)["status"], status)
            else:
                with self.assertRaises(RuntimeError):
                    probe.engine_classes(control, 9)
            control.assert_called_once()

    def test_max_class_count_allows_two_tail_words(self):
        def control(cmd, size, data):
            engine, capacity, pointer = struct.unpack("<IIQ", data)
            if pointer:
                self.assertEqual(capacity, 66)
                words = (ctypes.c_uint32 * capacity).from_address(pointer)
                words[:64] = range(64)
            return 0, struct.pack("<IIQ", engine, 64, pointer)

        self.assertEqual(probe.engine_classes(control, 9)["classes"][-1], "0x3f")

    def test_ce_malformed_replies_stop_immediately(self):
        for bad_reply in ((0, bytes(8)), (0, b"short"), (0x1F, bytes(8))):
            def control(cmd, size, data=b""):
                if cmd == 0x20802A03:
                    return bad_reply
                return self.control(cmd, size, data)

            with self.subTest(reply=bad_reply), self.assertRaisesRegex(RuntimeError, "CE 9"):
                probe.read_engine_caps(control)

    def test_class_fill_rejects_header_changes_or_incomplete_writes(self):
        for fault in ("engine", "count", "pointer", "tail", "missing"):
            def control(cmd, size, data):
                status, raw = self.control(cmd, size, data)
                engine, count, pointer = struct.unpack("<IIQ", raw)
                if pointer:
                    if fault in ("tail", "missing"):
                        words = (ctypes.c_uint32 * (count + 2)).from_address(pointer)
                        if fault == "missing":
                            words[0] = 0xA5A5A5A5
                        else:
                            words[count] = 0
                    raw = struct.pack("<IIQ", engine + (fault == "engine"), count + (fault == "count"),
                                      pointer + (fault == "pointer"))
                return status, raw

            with self.subTest(fault=fault), self.assertRaises(RuntimeError):
                probe.engine_classes(control, 9)

    def run_cli(self, *, version=b"580.178.04", reply=1, ids=(77,), minor=7, free_status=0,
                fail_cmd=None, fb_index=None):
        stdout, stderr = io.StringIO(), io.StringIO()
        events = []

        def ioctl(fd, op, data):
            if op == rm.ESC_CHECK_VERSION:
                cmd, _, text = struct.unpack("<II64s", data)
                if cmd == 0:
                    self.assertEqual(text.rstrip(b"\0"), version)
                return struct.pack("<II64s", cmd, 1 if cmd else reply, version)
            if op == rm.ESC_REGISTER_FD:
                self.assertEqual((fd, data), (11, struct.pack("<i", 10)))
                return data
            self.assertEqual(op, rm.ESC_FREE)
            self.assertEqual(data, struct.pack("<IIII", 101, 101, 101, 0))
            events.append("free")
            return data[:12] + struct.pack("<I", free_status)

        def control(ctl, client, obj, cmd, size, init=b""):
            if cmd == fail_cmd:
                return 0x1F, bytes(size)
            if cmd == 0x214:
                return 0, b"".join(struct.pack("<I", gpu) for gpu in ids).ljust(size, b"\xff")
            if cmd == 0x21B:
                self.assertEqual(init, struct.pack("<I", ids[-1]))
                return 0, init + struct.pack("<IHH", 2, 0xA3, 5)
            if cmd in (0x215, 0x205, 0x20801320, 0x20801303):
                return 0, bytes(size)
            self.assertEqual((ctl, client, obj), (10, 101, 103))
            return self.control(cmd, size, init)

        with (mock.patch.object(rm, "os") as os,
              mock.patch.object(rm, "ioctl", ioctl),
              mock.patch.object(rm, "alloc", side_effect=[(101, 0), (102, 0), (103, 0)]),
              mock.patch.object(rm, "device_minor", return_value=minor) as resolve,
              mock.patch.object(rm, "control", control),
              mock.patch.object(rm, "open", side_effect=OSError, create=True),
              contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr)):
            os.open.side_effect = [10, 11]
            os.close.side_effect = events.append
            if fb_index is None:
                rc = probe.main(["--capture"])
            else:
                with mock.patch.object(sys, "argv", ["probe_fb_stats.py", str(fb_index)]):
                    rc = rm.main()
            if os.open.call_count == 2:
                resolve.assert_called_once_with("0002:a3:05.0")
                os.open.assert_called_with("/dev/nvidia7", os.O_RDWR)
        return rc, stdout.getvalue(), events

    def test_lifecycle_and_fail_closed_output(self):
        rc, output, events = self.run_cli()
        self.assertEqual((rc, events), (0, ["free", 11, 10]))
        self.assertEqual(set(json.loads(output)), {"rm_api_version", "engines", "classes", "present", "ce"})
        for options, cleanup in [
            ({"version": b"620.85.02"}, [10]), ({"reply": 0}, [10]),
            ({"ids": ()}, ["free", 10]), ({"ids": (11, 77)}, ["free", 10]),
            ({"minor": None}, ["free", 10]), ({"fail_cmd": 0x215}, ["free", 11, 10]),
            ({"fail_cmd": 0x20802A03}, ["free", 11, 10]), ({"free_status": 1}, ["free", 11, 10]),
        ]:
            with self.subTest(options=options):
                self.assertEqual(self.run_cli(**options), (1, "", cleanup))

    def test_fb_cli_keeps_index_and_partial_result_semantics(self):
        rc, output, events = self.run_cli(fb_index=1, ids=(11, 77), fail_cmd=0x20801320)
        self.assertEqual((rc, events), (2, ["free", 11, 10]))
        fb = json.loads(output)
        self.assertEqual(fb["device_minor"], 7)
        self.assertEqual(fb["fb_regions_status"], 0x1F)
        self.assertEqual(fb["fb_info_status"], 0)
        self.assertIn("unavailable", fb["fb_stats"])


if __name__ == "__main__":
    unittest.main()
