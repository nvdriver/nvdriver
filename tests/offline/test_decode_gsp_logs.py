#!/usr/bin/env python3
"""Offline tests for tools/decode_gsp_logs.py."""

from __future__ import annotations

from pathlib import Path
import struct
import sys
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))

import decode_gsp_logs as dec  # noqa: E402


class FakeResolver:
    def __init__(self, strings: dict[int, str]) -> None:
        self.strings = strings

    def cstr(self, ptr: int):
        return self.strings.get(ptr)


class DecodeGspLogsTests(unittest.TestCase):
    def test_pointers_and_strings_keep_all_64_bits(self) -> None:
        high = 0x0000_0001_2345_6780
        res = FakeResolver({high: "gr"})
        self.assertEqual(dec.render("%s at %p", [high, high], res), "gr at 0x123456780")

    def test_unmodified_integers_use_int_width(self) -> None:
        res = FakeResolver({})
        self.assertEqual(
            dec.render("%d %u %x", [0xFFFF_FFFF_FFFF_FFFF, 0x1_0000_0002, 0x1_0000_00AB], res),
            "-1 2 ab",
        )
        self.assertEqual(
            dec.render("%llx %lld", [0x1_0000_00AB, 0xFFFF_FFFF_FFFF_FFFE], res),
            "1000000ab -2",
        )

    def test_parse_dmesg_rings_reconstructs_and_truncates_to_put(self) -> None:
        sample = """
[  12.345678] nvidia_rs 0000:01:00.0: ga10x: libos log (index, put) 0 4 0 0
[  12.345679] nvidia_rs 0000:01:00.0: ga10x: libos q (log<<32|pos, q0, q1, q2) 0 1000 11 22
[  12.345680] nvidia_rs 0000:01:00.0: ga10x: libos q (log<<32|pos, q0, q1, q2) 3 2000 0 0
[  12.345681] nvidia_rs 0000:01:00.0: ga10x: libos log (index, put) 2 2 0 0
[  12.345682] nvidia_rs 0000:01:00.0: ga10x: libos q (log<<32|pos, q0, q1, q2) 200000000 3000 44 0
"""
        rings = dec.parse_dmesg_rings(sample)
        self.assertEqual(rings[0], (4, [0x1000, 0x11, 0x22, 0x2000]))
        self.assertEqual(rings[2], (2, [0x3000, 0x44]))

    def test_ring_words_unwraps_circular_buffer(self) -> None:
        # 4-word ring with put=6 -> oldest is slot 2,3, then 0,1.
        blob = struct.pack("<5Q", 6, 0xA0, 0xA1, 0xA2, 0xA3)
        put, words = dec.ring_words(blob)
        self.assertEqual(put, 6)
        self.assertEqual(words, [0xA2, 0xA3, 0xA0, 0xA1])

    def test_resolver_decodes_metadata_and_cstr(self) -> None:
        base = 0x1_0000_0000
        fname = b"gsp/init.c\0"
        fmt = b"stage=%s rc=0x%x\0"
        arg_str = b"boot\0"
        meta_off = 0x40
        buf = bytearray(0x80)
        buf[0 : len(fname)] = fname
        buf[0x10 : 0x10 + len(fmt)] = fmt
        buf[0x30 : 0x30 + len(arg_str)] = arg_str
        struct.pack_into("<QQIBB", buf, meta_off, base, base + 0x10, 42, 2, 3)

        res = dec.Resolver([dec.Region("fw", ".logging", base, bytes(buf))])
        md = res.metadata(base + meta_off)
        self.assertEqual(md, ("gsp/init.c", "stage=%s rc=0x%x", 42, 2, 3))
        self.assertEqual(dec.render(md[1], [base + 0x30, 0x56], res), "stage=boot rc=0x56")


if __name__ == "__main__":
    unittest.main()
