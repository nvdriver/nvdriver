# SPDX-License-Identifier: MIT
"""Offline tests for tools/adds-bench/adaptive_replay.py."""
import importlib.util
import itertools
import json
from pathlib import Path
import random
import sys
import unittest

TOOLS = Path(__file__).resolve().parents[2] / "tools/adds-bench"
_spec = importlib.util.spec_from_file_location("adaptive_replay", TOOLS / "adaptive_replay.py")
ar = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = ar
_spec.loader.exec_module(ar)

BIG, TINY = ar.Shape(512, 512, 512, 1), ar.Shape(1, 1, 1, 1)
COSTS = {BIG: ar.Cost(100.0, 10.0, 5.0, 450.0), TINY: ar.Cost(1.0, 4.0, 5.0, 20.0)}


def calibration(scan=1000, reps=range(9), shape=BIG):
    rows = [",".join(ar.FIELDS)]
    rows += [",".join(map(str, (*shape, rep, 10, 7777, scan, 0, 100, 50, 450))) for rep in reps]
    return "\n".join(rows) + "\n"


class CalibrationTests(unittest.TestCase):
    def test_medians_are_per_operation_except_build(self):
        self.assertEqual(ar.load_calibration(calibration()), {BIG: COSTS[BIG]})

    def test_refuses_incomplete_or_malformed_data(self):
        good = calibration()
        for bad in ("", good.splitlines()[0], good.replace("slots", "holes"),
                    calibration(reps=range(8)), calibration(reps=[*range(8), 7]),
                    calibration(scan=-1), good.replace(",450\n", "\n", 1),
                    good.replace(",10,", ",0,")):
            with self.subTest(bad=bad[:80]), self.assertRaises(ValueError):
                ar.load_calibration(bad)


class SelectionTests(unittest.TestCase):
    def test_activates_only_after_past_savings_cover_the_build(self):
        # Each epoch saves 90; the build costs 450, so epochs 0-5 still scan.
        trace = [ar.Epoch(BIG, 1, 0)] * 8
        self.assertEqual(ar.select(COSTS, trace), [False] * 6 + [True] * 2)

    def test_deactivates_after_cumulative_loss(self):
        trace = [ar.Epoch(BIG, 100, 0)] * 2 + [ar.Epoch(BIG, 0, 60)] * 3
        self.assertEqual(ar.select(COSTS, trace), [False, True, True, True, False])

    def test_choice_never_depends_on_the_current_or_a_later_epoch(self):
        rng = random.Random(1)
        trace = [ar.Epoch(rng.choice((BIG, TINY)), rng.randint(0, 9), rng.randint(0, 9))
                 for _ in range(60)]
        choices = ar.select(COSTS, trace)
        self.assertIn(True, choices)
        for i in range(len(trace)):
            changed = trace[:i] + [ar.Epoch(TINY, 10**6, 10**6)] * (len(trace) - i)
            self.assertEqual(ar.select(COSTS, changed)[:i + 1], choices[:i + 1])


class CostTests(unittest.TestCase):
    def test_construction_is_charged_on_activation_and_shape_change(self):
        steady = [ar.Epoch(BIG, 1, 1)] * 2
        self.assertEqual(ar.replay(COSTS, steady, [True, True]), 450 + 2 * 15)
        self.assertEqual(ar.replay(COSTS, steady, [False, True]), 100 + 450 + 15)
        moved = [ar.Epoch(BIG, 1, 1), ar.Epoch(TINY, 1, 1)]
        self.assertEqual(ar.replay(COSTS, moved, [True, True]), 450 + 15 + 20 + 9)
        self.assertEqual(ar.replay(COSTS, moved, [False, True]), 100 + 20 + 9)

    def test_oracle_equals_exhaustive_minimum(self):
        rng = random.Random(1446)
        for _ in range(60):
            trace = [ar.Epoch(rng.choice((BIG, TINY)), rng.randint(0, 9), rng.randint(0, 30))
                     for _ in range(7)]
            best = min(ar.replay(COSTS, trace, c)
                       for c in itertools.product((False, True), repeat=len(trace)))
            self.assertAlmostEqual(ar.oracle(COSTS, trace), best)


class ReportTests(unittest.TestCase):
    def test_unused_shape_cannot_establish_holdout_separation(self):
        extra = calibration(shape=TINY).split("\n", 1)[1]
        with self.assertRaisesRegex(ValueError, "separate calibration"):
            ar.report(calibration(), calibration() + extra, {"t": [ar.Epoch(BIG, 1, 0)]})

    def test_same_measurements_are_not_a_holdout(self):
        with self.assertRaisesRegex(ValueError, "separate calibration"):
            ar.report(calibration(), calibration() + "\n", {"t": [ar.Epoch(BIG, 1, 0)]})

    def test_an_empty_trace_set_cannot_pass_the_gate(self):
        with self.assertRaisesRegex(ValueError, "no traces"):
            ar.report(calibration(), calibration(scan=10), {})

    def test_costs_come_from_holdout_and_decisions_from_training(self):
        trace = [ar.Epoch(BIG, 100, 0)] * 10
        result = ar.report(calibration(), calibration(scan=10), {"t": trace}, 0.0)["traces"]["t"]
        # Training favours the index; on the holdout it loses and the gate says so.
        self.assertEqual((result["switches"], result["best_fixed"]), (1, "scan"))
        self.assertFalse(result["within_regression_gate"])

    def test_decision_cost_is_charged_each_epoch(self):
        costs = ar.load_calibration(calibration())
        trace = [ar.Epoch(BIG, 1, 0)] * 4
        free, paid = (ar.evaluate(costs, costs, trace, ns)["adaptive_ns"] for ns in (0.0, 3.0))
        self.assertEqual(paid - free, 12.0)

    def test_uncalibrated_shape_and_bad_traces_are_refused(self):
        costs = ar.load_calibration(calibration())
        with self.assertRaisesRegex(ValueError, "uncalibrated"):
            ar.evaluate(costs, costs, [ar.Epoch(TINY, 1, 0)])
        row = {**BIG._asdict(), "queries": 1, "churn": 0}
        self.assertEqual(ar.load_trace(json.dumps([row])), [ar.Epoch(BIG, 1, 0)])
        for bad in ([], [{**row, "queries": -1}], [{**row, "churn": True}], [{"queries": 1}]):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                ar.load_trace(json.dumps(bad))

    def test_published_calibration_replays_every_trace_within_the_bounds(self):
        training, holdout = ((TOOLS / "calibration" / f"{n}.csv").read_text()
                             for n in ("training", "holdout"))
        traces = ar.synthetic_traces(1446)
        self.assertEqual(traces, ar.synthetic_traces(1446))
        result = ar.report(training, holdout, traces)
        for name, r in result["traces"].items():
            with self.subTest(trace=name):
                self.assertLessEqual(r["oracle_ns"], min(r["scan_ns"], r["index_ns"],
                                                         r["adaptive_ns"]) * (1 + 1e-9))


if __name__ == "__main__":
    unittest.main()
