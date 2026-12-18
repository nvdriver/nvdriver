#!/usr/bin/env python3
"""Offline tests for tools/rpc_abi.py: the recorded-facts check and the per-encoder layout gate."""

from __future__ import annotations

import copy
import io
import json
import sys
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))

import rpc_abi  # noqa: E402


class RpcAbiTests(unittest.TestCase):
    def test_check_without_trees_uses_the_recorded_facts(self) -> None:
        out = io.StringIO()
        with mock.patch.object(rpc_abi, "OGKM", Path("/nonexistent")), redirect_stdout(out):
            self.assertEqual(rpc_abi.sync(True), 0)
        self.assertIn("using the recorded analysis/rpc-abi/facts.json", out.getvalue())

    def test_one_encoder_with_two_layouts_needs_a_review(self) -> None:
        facts = json.loads(rpc_abi.FACTS_PATH.read_text())
        reviewed = {k: v for k, v in rpc_abi.load_reviewed().items() if k != "rpcMapMemoryDma"}
        self.assertEqual(rpc_abi.gate(facts, reviewed), [])
        moved = copy.deepcopy(facts)
        rel = moved["releases"][list(moved["releases"])[-1]]
        layout = rel["layouts"][rpc_abi.fn_to_struct(rel["slots"]["rpcMapMemoryDma"])]
        field = next(iter(layout["fields"]))
        layout["fields"][field] += 4
        errors = rpc_abi.gate(moved, reviewed)
        self.assertTrue(any("more than one layout" in e for e in errors), errors)


if __name__ == "__main__":
    unittest.main()
