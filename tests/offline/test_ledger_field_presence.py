from pathlib import Path
import runpy
import unittest


class LedgerFieldPresenceTests(unittest.TestCase):
    def test_numeric_counts_are_not_equal_to_booleans(self):
        source = Path(__file__).resolve().parents[2] / "tools/build_parity_ledger.py"
        compare = runpy.run_path(str(source))["semantic_diff"]
        row = {"domain": "fixture", "id": "sample"}
        for count, boolean in ((0, False), (1, True)):
            with self.subTest(count=count):
                old = {"summary": {"fixture": {"PORTED": count}}, "totals": {"PORTED": count},
                       "entries": [{**row, "details": [count]}]}
                new = {"summary": {"fixture": {"PORTED": boolean}}, "totals": {"PORTED": boolean},
                       "entries": [{**row, "details": [boolean]}]}
                result = compare(old, new)
                self.assertEqual(result["verdict"], "semantic")
                self.assertEqual(result["verification_changed"][0]["fields"], ["details"])
                self.assertEqual(set(result["summary_changed"]), {"summary", "totals"})

    def test_deeply_nested_equal_details_do_not_exhaust_recursion(self):
        source = Path(__file__).resolve().parents[2] / "tools/build_parity_ledger.py"
        compare = runpy.run_path(str(source))["semantic_diff"]
        row = {"domain": "fixture", "id": "sample"}

        def nest(leaf, depth=5000):
            value = leaf
            for _ in range(depth):
                value = [value]
            return value

        old = {"summary": {}, "totals": {}, "entries": [{**row, "details": nest(1)}]}
        new = {"summary": {}, "totals": {}, "entries": [{**row, "details": nest(1)}]}
        self.assertEqual(compare(old, new)["verification_changed"], [])
        changed = {"summary": {}, "totals": {}, "entries": [{**row, "details": nest(True)}]}
        result = compare(old, changed)
        self.assertEqual(result["verdict"], "semantic")

    def test_explicit_null_verification_is_distinct_from_absent_field(self):
        source = Path(__file__).resolve().parents[2] / "tools/build_parity_ledger.py"
        compare = runpy.run_path(str(source))["semantic_diff"]
        row = {"domain": "fixture", "id": "sample"}
        absent = {"summary": {}, "totals": {}, "entries": [row]}
        present = {**absent, "entries": [{**row, "verification": None}]}
        for before, after in ((absent, present), (present, absent)):
            result = compare(before, after)
            self.assertEqual(result["verdict"], "semantic")
            self.assertEqual(result["verification_changed"][0]["fields"], ["verification"])
