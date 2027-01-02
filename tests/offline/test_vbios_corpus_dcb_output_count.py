"""Synthetic DCB comparison rows; no parser or firmware inputs."""

import unittest

from tools.vbios_corpus_check import cmp_dcb


class DcbOutputCountTests(unittest.TestCase):
    def test_missing_compared_fields_are_distinct_from_zero(self):
        output = {"type": 8, "i2c": 0, "heads": 0, "conn": 0, "ctype": 0,
                  "bus": 0, "loc": 0, "chp": 0}
        # WFD has no comparable links or OR, and hotplug needs a reference.
        reference = {"version": "4.0", "entries": [output], "hpd": {0: 0}}
        dcb = {"ok": True, "count": 1, "outputs": [output.copy()]}
        parsed = {"dcb": dcb, "enum": {"same": True}}
        self.assertEqual(cmp_dcb(parsed, reference), ("agree", []))
        for field in ("i2c", "chp"):
            with self.subTest(field=field):
                dcb["outputs"] = [{key: value for key, value in output.items() if key != field}]
                self.assertEqual(cmp_dcb(parsed, reference),
                                 ("semantic-discrepancy", [f"out0 missing parser fields: {field}"]))
        reference["hpd"] = {}
        self.assertEqual(cmp_dcb(parsed, reference), ("agree", []))

    def test_missing_output_cannot_agree_with_matching_declared_count(self):
        output = {"type": 0, "i2c": 0, "heads": 1, "conn": 0, "ctype": 0,
                  "bus": 0, "loc": 0, "links": 0, "or": 0}
        reference = {"version": "4.0", "entries": [output], "hpd": {}}
        parsed = {"dcb": {"ok": True, "count": 1, "outputs": []}, "enum": {"same": True}}
        self.assertEqual(cmp_dcb(parsed, reference),
                         ("semantic-discrepancy", ["entry count parser declared 1, reported 0"]))
        parsed["dcb"]["outputs"] = [output.copy()]
        self.assertEqual(cmp_dcb(parsed, reference), ("agree", []))
