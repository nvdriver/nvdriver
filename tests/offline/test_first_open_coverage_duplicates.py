"""Synthetic callback walk records; no capture or driver execution."""

import runpy
from pathlib import Path
import unittest


COVERAGE = runpy.run_path(str(Path(__file__).resolve().parents[2] / "tools/first_open_coverage.py"))


class CoverageDuplicateTests(unittest.TestCase):
    def test_duplicate_slot_cannot_overwrite_first_body(self):
        with self.assertRaisesRegex(COVERAGE["MissingCoverageInput"], "duplicate slot InitLocked"):
            COVERAGE["walk"](b"class 100 1 InitLocked=0:12 InitLocked=0:34\n")

    def test_duplicate_class_cannot_hide_slots(self):
        with self.assertRaisesRegex(COVERAGE["MissingCoverageInput"], "duplicate class 0x100"):
            COVERAGE["walk"](b"class 100 1 InitLocked=0:12\nclass 0100 1 -\n")

    def test_repeated_callback_instances_are_preserved(self):
        row = b"callback 100 InitLocked 0 12\n"
        callbacks, classes = COVERAGE["walk"](b"class 100 1 InitLocked=0:12\n" + row * 2)
        self.assertEqual(callbacks, [(0x100, "InitLocked", 12)] * 2)
        self.assertEqual(classes, {0x100: {"InitLocked": 12}})
