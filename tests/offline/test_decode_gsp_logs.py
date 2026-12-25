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
    def test_bad_elf_table_strides_are_refused(self) -> None:
        for kind, offset_fmt, offset_pos, size_pos in [(1, "<II", 0x1C, 0x2A), (2, "<QQ", 0x20, 0x36)]:
            for counts in [(1, 1, 0, 0), (0, 0, 1, 1)]:
                elf = bytearray(80)
                elf[:6] = b"\x7fELF" + bytes([kind, 1])
                struct.pack_into(offset_fmt, elf, offset_pos, 79, 79)
                struct.pack_into("<HHHH", elf, size_pos, *counts)
                self.assertEqual(dec.parse_elf(elf, "bad")[0], [])

    def test_limits_format_width_and_precision(self) -> None:
        for fmt, args in [("%4097d", [3]), ("%.*u", [4097, 4]), ("%*s", [4097, 0])]:
            self.assertTrue(dec.render(fmt, args, FakeResolver({})).startswith(fmt + "  args="))

    def test_pointers_and_strings_keep_all_64_bits(self) -> None:
        high = 0x0000_0001_2345_6780
        res = FakeResolver({high: "gr"})
        self.assertEqual(dec.render("%s at %p", [high, high], res), "gr at 0x123456780")

    def test_empty_c_string_renders_empty_not_missing(self) -> None:
        base = 0x2000
        res = dec.Resolver([dec.Region("fw", ".logging", base, b"\0abc\0")])
        self.assertEqual(res.cstr(base), "")
        self.assertEqual(dec.render("[%s]", [base], res), "[]")
        # Metadata still requires a non-empty format string.
        meta = bytearray(0x40)
        struct.pack_into("<QQIBB", meta, 0x10, base + 1, base, 10, 0, 1)
        res2 = dec.Resolver([dec.Region("fw", ".logging", base, b"\0f\0" + bytes(meta[3:]))])
        self.assertIsNone(res2.metadata(base + 0x10))

    def test_integer_width_modifiers(self) -> None:
        res = FakeResolver({})
        self.assertEqual(
            dec.render("%d %u %x", [0xFFFF_FFFF_FFFF_FFFF, 0x1_0000_0002, 0x1_0000_00AB], res),
            "-1 2 ab",
        )
        self.assertEqual(
            dec.render("%llx %lld", [0x1_0000_00AB, 0xFFFF_FFFF_FFFF_FFFE], res),
            "1000000ab -2",
        )
        self.assertEqual(
            dec.render("%hhx %hhd %hx %hd", [0x1234, 0xFF, 0x12345, 0xFFFF], res),
            "34 -1 2345 -1",
        )

    def test_parse_dmesg_rings_preserves_missing_slots_as_none(self) -> None:
        sample = """
[  12.345678] nvidia_rs 0000:01:00.0: ga10x: libos log (index, put) 0 9 0 0
[  12.345679] nvidia_rs 0000:01:00.0: ga10x: libos q (log<<32|pos, q0, q1, q2) 0 1000 11 22
[  12.345681] nvidia_rs 0000:01:00.0: ga10x: libos q (log<<32|pos, q0, q1, q2) 6 2000 33 44
"""
        rings = dec.parse_dmesg_rings(sample)
        self.assertEqual(
            rings[0],
            (9, [0x1000, 0x11, 0x22, None, None, None, 0x2000, 0x33, 0x44]),
        )

    def test_headerless_capture_is_bounded_by_the_producer(self) -> None:
        line = "libos q (log<<32|pos, q0, q1, q2) "
        rings = dec.parse_dmesg_rings(line + "2fd 0 1 2\n" + line + "300 3 4 5")
        self.assertEqual(rings[0], (768, [None] * 765 + [0, 1, 2]))
        self.assertEqual(dec.parse_dmesg_rings(line + "301 0 1 2"), {})

    def test_resolve_ring_names_libos2_vs_libos3(self) -> None:
        self.assertEqual(
            dec.resolve_ring_names([0, 1], Path("gsp_tu10x.bin")),
            {0: "init", 1: "rm"},
        )
        self.assertEqual(
            dec.resolve_ring_names([0, 1], Path("gsp_ga10x.bin")),
            {0: "init", 1: "intr"},
        )
        self.assertEqual(
            dec.resolve_ring_names([0, 1], Path("gsp_ga10x.bin"), "libos2"),
            {0: "init", 1: "rm"},
        )
        self.assertEqual(
            dec.resolve_ring_names([0, 1, 2], Path("gsp_ga10x.bin")),
            {0: "init", 1: "intr", 2: "rm"},
        )

    def test_ring_words_unwraps_circular_buffer(self) -> None:
        blob = struct.pack("<5Q", 6, 0xA0, 0xA1, 0xA2, 0xA3)
        put, words = dec.ring_words(blob)
        self.assertEqual(put, 6)
        self.assertEqual(words, [0xA2, 0xA3, 0xA0, 0xA1])

    def test_packed_trailer_decoding_matches_libos_log_cursor(self) -> None:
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
        # 580 LibosLogCursor layout: [arg0, arg1, (task<<56)|(entry_qwords<<48)|meta_ptr, ts]
        meta_word = (5 << 56) | (4 << 48) | (base + meta_off)
        words: list[int | None] = [base + 0x30, 0x56, meta_word, 9999]
        recs, rem = dec.decode_packed_records(words, res)
        self.assertEqual(rem, 0)
        self.assertEqual(recs, [(0, 5, 9999, "init.c", 42, 3, "stage=boot rc=0x56")])
        self.assertEqual(dec.decode_packed_records(words + [None] * 3, res), (recs, 0))
        self.assertEqual(dec.decode_packed_records(words[:-1] + [None], res), ([], 3))
        self.assertEqual(dec.decode_packed_records([None, *words[1:]], res), ([], 4))


if __name__ == "__main__":
    unittest.main()
