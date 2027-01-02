# SPDX-License-Identifier: MIT
import itertools
import subprocess
import sys
import tempfile
import unittest
from collections import Counter
from pathlib import Path

from paired_plan import plan

class Tests(unittest.TestCase):
    def test_deterministic_balanced(self):
        cases = tuple(itertools.product(
            ("stream", "event", "timeline"), (1, 8, 64, 512), ("idle", "sparse", "dense")
        ))
        for pairs, rounds in ((8, 1), (10, 10000)):
            with self.subTest(pairs=pairs, rounds=rounds):
                first = plan(1302, pairs, rounds)
                second = plan(1303, pairs, rounds)
                self.assertEqual(first, plan(1302, pairs, rounds))
                self.assertNotEqual(
                    [(e["case"], e["pair"]) for e in first["entries"]],
                    [(e["case"], e["pair"]) for e in second["entries"]],
                )
                assignments = []
                for entries in (first["entries"], second["entries"]):
                    self.assertEqual(
                        Counter((e["mode"], e["waiters"], e["pattern"], e["pair"]) for e in entries),
                        Counter((*case, pair) for case in cases for pair in range(pairs)),
                    )
                    self.assertEqual(
                        Counter((e["case"], e["order"]) for e in entries),
                        {
                            (f"{mode}-{waiters}-{pattern}", order): pairs // 2
                            for mode, waiters, pattern in cases
                            for order in (("stock", "nvdriver"), ("nvdriver", "stock"))
                        },
                    )
                    for entry in entries:
                        self.assertEqual(entry["rounds"], rounds)
                        self.assertEqual(
                            entry["case"], f'{entry["mode"]}-{entry["waiters"]}-{entry["pattern"]}'
                        )
                    assignments.append({(e["case"], e["pair"]): e["order"] for e in entries})
                self.assertNotEqual(*assignments)

    def test_invalid(self):
        for pairs, rounds in ((6, 100), (7, 100), (9, 100), (8, 0), (8, 10001)):
            with self.subTest(pairs=pairs, rounds=rounds), self.assertRaises(ValueError):
                plan(1, pairs, rounds)

    def test_invalid_cli_plan_leaves_no_output_and_can_be_retried(self):
        script = Path(__file__).with_name("paired_plan.py")
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "plan.json"
            command = [sys.executable, str(script), "--seed", "1302", "--output", str(output)]
            invalid = subprocess.run(
                [*command, "--pairs", "9"], capture_output=True, text=True, timeout=10
            )
            self.assertEqual(invalid.returncode, 2)
            self.assertIn("even number of pairs", invalid.stderr)
            self.assertFalse(output.exists())
            subprocess.run(command, check=True, timeout=10)
            self.assertGreater(output.stat().st_size, 0)
