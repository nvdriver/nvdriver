"""Synthetic checks of the PF metadata store attribution."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import gpu_generate_pf_constructor_metadata as metadata


class MetadataStagesTest(unittest.TestCase):
    def test_requires_both_stages_and_a_stable_split(self):
        first = (0, 4, 1)
        second = (4, 4, 2)
        third = (8, 4, 3)
        complete = ([first], [second, third])
        self.assertIsNone(metadata.validate_store_traces([complete, complete]))
        for traces, error in (
            ([([], [first]), ([], [first])], "no binding stores"),
            ([([first], []), ([first], [])], "no field initializer stores"),
            ([complete, ([first, second], [third])], "depends on prior image bytes"),
        ):
            with self.subTest(error=error), self.assertRaisesRegex(RuntimeError, error):
                metadata.validate_store_traces(traces)


if __name__ == "__main__":
    unittest.main()
