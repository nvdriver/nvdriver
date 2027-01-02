"""Synthetic RELA records; no vendor object or generated output."""

import runpy
import struct
from pathlib import Path
import unittest


TOOL = Path(__file__).resolve().parents[2] / "tools/gpu_generate_clock_object_metadata.py"
load_relocations = runpy.run_path(str(TOOL))["load_relocations"]


class ClockMetadataRelocationTests(unittest.TestCase):
    def test_conflicting_offsets_are_not_overwritten(self):
        first = struct.pack("<QQq", 8, 1 << 32, 0)
        second = struct.pack("<QQq", 16, 2 << 32, -4)
        self.assertEqual(load_relocations(first + second, 0, 48, 24), {8: (1, 0), 16: (2, -4)})
        conflicting = struct.pack("<QQq", 8, 2 << 32, -4)
        with self.assertRaisesRegex(SystemExit, "duplicate .* relocation at 0x8"):
            load_relocations(first + conflicting, 0, 48, 24)

    def test_partial_section_is_not_silently_discarded(self):
        for size in (25, 48):
            with self.subTest(size=size), self.assertRaisesRegex(SystemExit, "invalid .rela.rodata"):
                load_relocations(bytes(25), 0, size, 24)
