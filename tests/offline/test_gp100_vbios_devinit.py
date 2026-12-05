"""Offline tests for the GP100 BIT p/I PROM parser."""

import os
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))

from gp100_vbios_devinit import (  # noqa: E402
    AUTHENTICATED_BYTES,
    PCIR_CHAIN_BYTES,
    ParseError,
    parse,
    parse_authenticated,
)

def put16(blob, at, value):
    blob[at : at + 2] = value.to_bytes(2, "little")


def put32(blob, at, value):
    blob[at : at + 4] = value.to_bytes(4, "little")


def image(blob, at, size, code_type, final, device=0x15F8):
    blob[at : at + 2] = b"\x55\xaa"
    put16(blob, at + 0x18, 0x40)
    blob[at + 0x40 : at + 0x44] = b"PCIR"
    put16(blob, at + 0x44, 0x10DE)
    put16(blob, at + 0x46, device)
    put16(blob, at + 0x4A, 0x16)
    put16(blob, at + 0x50, size // 512)
    blob[at + 0x54] = code_type
    blob[at + 0x55] = 0x80 if final else 0


def fixture():
    blob = bytearray(0x1000)
    image(blob, 0, 0x400, 0, False)
    image(blob, 0x400, 0x200, 3, True)
    bit = 0x100
    blob[bit : bit + 6] = b"\xff\xb8BIT\x00"
    blob[bit + 8 : bit + 11] = bytes([12, 6, 2])
    blob[bit + 12 : bit + 14] = b"p\x02"
    put16(blob, bit + 14, 4)
    put16(blob, bit + 16, 0x180)
    blob[bit + 18 : bit + 20] = b"I\x01"
    put16(blob, bit + 20, 0x1C)
    put16(blob, bit + 22, 0x1A0)
    put32(blob, 0x180, 0x400)
    put16(blob, 0x1A0 + 0x14, 0x700)
    put16(blob, 0x1A0 + 0x16, 8)
    put16(blob, 0x1A0 + 0x18, 0x708)
    put16(blob, 0x1A0 + 0x1A, 8)
    table = 0x600  # logical 0x400 skips the 0x200-byte EFI image
    blob[table : table + 4] = bytes([1, 4, 6, 2])
    blob[table + 4 : table + 6] = bytes([1, 1])
    put32(blob, table + 6, 0x480)
    blob[table + 10 : table + 12] = bytes([4, 1])
    put32(blob, table + 12, 0x580)
    for logical, fill in ((0x480, 0x11), (0x580, 0x22)):
        physical = logical + 0x200
        put32(blob, physical, 0x90)
        put32(blob, physical + 8, 0x10)
        put32(blob, physical + 0x0C, 0x20)
        put32(blob, physical + 0x10, 0)
        put32(blob, physical + 0x18, 0)
        put32(blob, physical + 0x1C, 0x20)
        put32(blob, physical + 0x20, 0x20)
        put32(blob, physical + 0x24, 0x40)
        put32(blob, physical + 0x28, 0x80)
        put32(blob, physical + 0x2C, 0x20)
        blob[physical + 0x30 : physical + 0xB0] = bytes([fill]) * 0x80
    blob[0x900:0x908] = b"TABLE123"
    blob[0x908:0x910] = b"SCRIPT12"
    return blob


class Gp100VbiosDevinitTests(unittest.TestCase):
    def test_maps_logical_tail_after_final_efi_and_parses_apps(self):
        result = parse(bytes(fixture()))
        self.assertEqual(result["declared_pcir_end"], 0x600)
        self.assertEqual(result["pmu_table"]["logical_offset"], 0x400)
        self.assertEqual(result["pmu_table"]["physical_offset"], 0x600)
        self.assertEqual(result["pmu_table"]["physical_end"], 0x610)
        self.assertEqual(result["pre_os"]["descriptor_physical_offset"], 0x680)
        self.assertEqual(result["devinit"]["descriptor_physical_offset"], 0x780)
        self.assertEqual(result["tables"]["physical_offset"], 0x900)
        self.assertEqual(result["scripts"]["physical_offset"], 0x908)

    def test_rejects_truncation_wrong_versions_and_efi_resolution(self):
        blob = fixture()
        with self.assertRaises(ParseError):
            parse(bytes(blob[:0x90F]))
        blob = fixture()
        blob[0x10D] = 3
        with self.assertRaisesRegex(ParseError, "versions"):
            parse(bytes(blob))
        blob = fixture()
        put32(blob, 0x180, 0x3FE)
        with self.assertRaisesRegex(ParseError, "crosses legacy/EFI"):
            parse(bytes(blob))

    def test_rejects_segment_overlap_and_missing_app(self):
        blob = fixture()
        put32(blob, 0x780 + 0x24, 0x10)
        with self.assertRaisesRegex(ParseError, "overlaps"):
            parse(bytes(blob))
        blob = fixture()
        put32(blob, 0x780, 0x50)
        with self.assertRaisesRegex(ParseError, "stored payload"):
            parse(bytes(blob))
        blob = fixture()
        blob[0x600 + 10] = 2
        with self.assertRaisesRegex(ParseError, "lacks"):
            parse(bytes(blob))

    def test_rejects_truncated_pcir_image_and_bit_header(self):
        with self.assertRaises(ParseError):
            parse(bytes(fixture()[:0x52]))
        blob = fixture()
        blob[0x100:0x106] = bytes(6)
        blob[0x3FA:0x400] = b"\xff\xb8BIT\x00"
        with self.assertRaises(ParseError):
            parse(bytes(blob))

    def test_rejects_short_declared_token_payloads(self):
        for token_size_at, size in ((0x10E, 3), (0x114, 0x1B)):
            with self.subTest(token_size_at=token_size_at):
                blob = fixture()
                put16(blob, token_size_at, size)
                with self.assertRaisesRegex(ParseError, "BIT token .* is too short"):
                    parse(bytes(blob))

    def test_imem_destinations_must_fit_u32(self):
        blob = fixture()
        put32(blob, 0x780 + 0x10, 0xFFFF_FFFF - 0x20)
        self.assertEqual(parse(bytes(blob))["devinit"]["code_destination"], 0xFFFF_FFFF)
        put32(blob, 0x780 + 0x10, 0xFFFF_FFF0)
        with self.assertRaisesRegex(ParseError, "IMEM destination exceeds u32"):
            parse(bytes(blob))

    def test_upload_word_extent_must_fit_without_changing_reported_size(self):
        for region_name, offset_at in (("tables", 0x1B4), ("scripts", 0x1B8)):
            with self.subTest(region=region_name):
                blob = fixture()
                put16(blob, offset_at + 2, 1)
                put16(blob, offset_at, 0x3FC)
                region = parse(bytes(blob))[region_name]
                self.assertEqual((region["size"], region["physical_end"]), (1, 0x3FD))
                put16(blob, offset_at, 0x3FF)
                with self.assertRaisesRegex(ParseError, "crosses legacy/EFI"):
                    parse(bytes(blob))

    def test_authenticated_entry_rejects_wrong_length(self):
        with self.assertRaisesRegex(ParseError, "authenticated source"):
            parse_authenticated(bytes(fixture()))

    def test_real_captures_have_identical_authenticated_plan(self):
        old_path = os.environ.get("GP100_OLD_PROM")
        new_path = os.environ.get("GP100_NEW_PROM")
        if not old_path or not new_path:
            self.skipTest("set GP100_OLD_PROM and GP100_NEW_PROM to compare captures")
        old, new = Path(old_path).read_bytes(), Path(new_path).read_bytes()
        self.assertNotEqual(old, new)
        self.assertEqual(old[:AUTHENTICATED_BYTES], new[:AUTHENTICATED_BYTES])
        first = parse_authenticated(old[:AUTHENTICATED_BYTES])
        second = parse_authenticated(new[:AUTHENTICATED_BYTES])
        self.assertEqual(first, second)
        self.assertEqual(first["declared_pcir_end"], PCIR_CHAIN_BYTES)
        self.assertEqual(first["authenticated_source_end"], AUTHENTICATED_BYTES)


if __name__ == "__main__":
    unittest.main()
