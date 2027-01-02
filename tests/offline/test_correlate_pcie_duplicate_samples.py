# SPDX-License-Identifier: MIT
"""A link sample recorded twice must not count as two observations."""
import copy
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
TOOL = HERE.parents[1] / "tools/correlate_pcie_evidence.py"
sys.path.insert(0, str(HERE))
from test_correlate_pcie_evidence import fixture  # noqa: E402


class DuplicateLinkSampleTest(unittest.TestCase):
    def run_tool(self, transfers, profile):
        with tempfile.TemporaryDirectory() as directory:
            paths = [Path(directory, name) for name in ("transfer.json", "profile.json")]
            for path, capture in zip(paths, (transfers, profile), strict=True):
                path.write_text(json.dumps(capture), encoding="utf-8")
            return subprocess.run([sys.executable, str(TOOL), *map(str, paths)],
                                  capture_output=True, text=True, timeout=30)

    def test_repeated_link_sample_is_rejected(self):
        for index in range(len(fixture()[1]["samples"])):
            with self.subTest(index=index):
                transfers, profile = fixture()
                samples = profile["samples"]
                samples.insert(index, copy.deepcopy(samples[index]))
                result = self.run_tool(transfers, profile)
                self.assertEqual(result.returncode, 2, result.stdout)
                self.assertEqual(result.stdout, "")
                self.assertIn("duplicate link sample", result.stderr)

    def test_distinct_samples_are_still_counted(self):
        result = self.run_tool(*fixture())
        self.assertEqual(result.returncode, 0, result.stderr)
        host_to_device = json.loads(result.stdout)["phases"][0]
        self.assertEqual(host_to_device["overlapping_link_samples"], 3)
        self.assertEqual(host_to_device["contained_link_samples"], 2)
        self.assertEqual(host_to_device["complete_contained_samples"], 1)


if __name__ == "__main__":
    unittest.main()
