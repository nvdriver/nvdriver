"""Synthetic llama-bench results; never launch a model."""

import json
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
from driver_bench_llm import parse_llama_bench  # noqa: E402


class LlmBenchResultsTests(unittest.TestCase):
    def test_incomplete_or_impossible_result_cannot_supply_rates(self):
        prompt = {"n_prompt": 512, "n_gen": 0, "samples_ts": [512], "samples_ns": [10**9]}
        generation = {"n_prompt": 0, "n_gen": 128, "samples_ts": [128], "samples_ns": [10**9]}
        self.assertEqual(len(parse_llama_bench(json.dumps([prompt, generation]), 1)), 2)
        for rows, message in (
            ([prompt], "missing pp512 or tg128"),
            ([prompt, {k: v for k, v in generation.items() if k != "n_gen"}], "invalid llama-bench row"),
            ([prompt, dict(generation, samples_ts=[])], "1 samples"),
            ([prompt, dict(generation, samples_ns=[0])], "runtime"),
            ([prompt, dict(generation, samples_ns=[])], "runtime"),
        ):
            with self.subTest(rows=rows), self.assertRaisesRegex(ValueError, message):
                parse_llama_bench(json.dumps(rows), 1)
