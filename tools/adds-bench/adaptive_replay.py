#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Offline replay of scan/index selection over host_lookup calibration data.

The selector estimates costs from the training calibration only and decides
each epoch from earlier epochs only. Every arm is charged from the holdout
calibration. Results are modeled host costs, not driver or GPU measurements.
"""
import argparse
import csv
import hashlib
import io
import json
import math
from pathlib import Path
import random
import statistics
from typing import NamedTuple

FIELDS = ("waiters,slots,surfaces,density,rep,operations,scan_ns,key_scan_ns,"
          "surface_index_ns,target_index_ns,churn_ns,build_ns").split(",")
REPS = 9
MAX_REGRESSION = 1.02
# Rust decision loop reported in #1446: 2.13 and 2.33 ns median, rounded up.
DECISION_NS = 3.0


class Shape(NamedTuple):
    waiters: int
    slots: int
    surfaces: int
    density: int


class Cost(NamedTuple):
    scan: float  # key-first scan, the cheaper fixed scan
    lookup: float
    churn: float
    build: float


class Epoch(NamedTuple):
    shape: Shape
    queries: int
    churn: int


def require(ok, message):
    if not ok:
        raise ValueError(message)


def load_calibration(text):
    """Median cost per operation for each shape; incomplete data is refused."""
    reader = csv.DictReader(io.StringIO(text))
    require(reader.fieldnames == FIELDS, "unexpected calibration columns")
    samples = {}
    for row in reader:
        require(None not in row and None not in row.values(), "malformed calibration row")
        v = {k: int(x) for k, x in row.items()}
        require(v["operations"] > 0 and min(v.values()) >= 0, "invalid calibration value")
        reps = samples.setdefault(Shape(*(v[k] for k in Shape._fields)), {})
        require(v["rep"] not in reps, "duplicate calibration repetition")
        n = v["operations"]
        reps[v["rep"]] = Cost(v["key_scan_ns"] / n, v["target_index_ns"] / n,
                              v["churn_ns"] / n, float(v["build_ns"]))
    require(samples, "empty calibration")
    for shape, reps in samples.items():
        require(sorted(reps) == list(range(REPS)), f"incomplete repetitions for {shape}")
    return {shape: Cost(*(statistics.median(c) for c in zip(*reps.values(), strict=True)))
            for shape, reps in samples.items()}


def epoch_costs(costs, trace, i):
    """(scan, index, build, activation) for epoch i.

    An index held across a shape change pays for construction again.
    """
    epoch = trace[i]
    c = costs[epoch.shape]
    index = epoch.queries * c.lookup + epoch.churn * c.churn
    activation = index + c.build
    if i and trace[i - 1].shape != epoch.shape:
        index = activation
    return epoch.queries * c.scan, index, c.build, activation


def select(costs, trace):
    """Cumulative break-even: switch once the past regret covers one build."""
    indexed = False
    regret = 0.0
    choices = []
    for i in range(len(trace)):
        choices.append(indexed)
        scan, index, build, _ = epoch_costs(costs, trace, i)
        regret = max(0.0, regret + (index - scan if indexed else scan - index))
        if regret > build:
            indexed = not indexed
            regret = 0.0
    return choices


def replay(costs, trace, choices):
    total = 0.0
    held = False
    for i, indexed in enumerate(choices):
        scan, index, _, activation = epoch_costs(costs, trace, i)
        if not indexed:
            total += scan
        elif held:
            total += index
        else:
            total += activation
        held = indexed
    return total


def oracle(costs, trace):
    """Cheapest choice sequence with full knowledge of the trace: a bound."""
    scanning, holding = 0.0, math.inf
    for i in range(len(trace)):
        scan, index, _, activation = epoch_costs(costs, trace, i)
        activate = scanning + activation
        scanning, holding = min(scanning, holding) + scan, min(holding + index, activate)
    return min(scanning, holding)


def synthetic_traces(seed):
    """Seeded workload shapes; synthetic, not captured RM arrivals."""
    rng = random.Random(seed)

    def phase(epochs, shape, queries, churn):
        return [Epoch(shape, rng.randint(*queries), rng.randint(*churn)) for _ in range(epochs)]

    sparse, holes = Shape(512, 512, 512, 1), Shape(64, 256, 8, 1)
    shared, dense = Shape(512, 512, 8, 1), Shape(64, 64, 1, 64)
    tiny = Shape(1, 1, 1, 1)
    return {
        "steady_sparse": phase(200, sparse, (8, 32), (0, 2)),
        "steady_dense": phase(200, dense, (8, 32), (0, 2)),
        "steady_tiny": phase(200, tiny, (8, 32), (0, 2)),
        "shared_surfaces": phase(200, shared, (8, 32), (0, 2)),
        "slab_holes": phase(200, holes, (8, 32), (0, 2)),
        "registration_churn": phase(200, holes, (0, 2), (32, 128)),
        "idle_wake": [e for _ in range(20) for e in
                      phase(9, sparse, (0, 0), (0, 0)) + phase(1, sparse, (16, 64), (0, 2))],
        "churn_bursts": [e for _ in range(10) for e in
                         phase(10, holes, (8, 32), (0, 2)) + phase(10, holes, (0, 1), (64, 256))],
        "changing_phases": [e for _ in range(5) for e in
                            phase(20, sparse, (8, 32), (0, 2)) + phase(20, tiny, (8, 32), (32, 64))],
    }


def load_trace(text):
    """A JSON list of objects: the four shape fields plus queries and churn."""
    rows = json.loads(text)
    require(isinstance(rows, list) and rows, "trace must be a non-empty list")
    keys = {*Shape._fields, "queries", "churn"}
    trace = []
    for row in rows:
        require(isinstance(row, dict) and set(row) == keys, "unexpected trace fields")
        require(all(type(v) is int and v >= 0 for v in row.values()), "invalid trace value")
        trace.append(Epoch(Shape(*(row[k] for k in Shape._fields)), row["queries"], row["churn"]))
    return trace


def evaluate(training, holdout, trace, decision_ns=DECISION_NS):
    for epoch in trace:
        require(epoch.shape in training and epoch.shape in holdout,
                f"uncalibrated shape {epoch.shape}")
    choices = select(training, trace)
    scan = replay(holdout, trace, [False] * len(trace))
    index = replay(holdout, trace, [True] * len(trace))
    adaptive = replay(holdout, trace, choices) + decision_ns * len(trace)
    best = min(scan, index)
    require(best > 0, "trace has no modeled cost")
    ratio = adaptive / best
    return {
        "epochs": len(trace),
        "switches": sum(a != b for a, b in zip([False, *choices], choices, strict=False)),
        "scan_ns": scan, "index_ns": index, "adaptive_ns": adaptive,
        "oracle_ns": oracle(holdout, trace),
        "best_fixed": "scan" if scan <= index else "index",
        "adaptive_over_best_fixed": ratio,
        "within_regression_gate": ratio <= MAX_REGRESSION,
    }


def report(training_text, holdout_text, traces, decision_ns=DECISION_NS):
    require(math.isfinite(decision_ns) and decision_ns >= 0, "invalid decision cost")
    require(traces, "no traces to evaluate")
    training, holdout = load_calibration(training_text), load_calibration(holdout_text)
    results = {name: evaluate(training, holdout, t, decision_ns) for name, t in traces.items()}
    require(any(training[e.shape] != holdout[e.shape] for trace in traces.values() for e in trace),
            "holdout must be a separate calibration session")
    return {
        "training_sha256": hashlib.sha256(training_text.encode()).hexdigest(),
        "holdout_sha256": hashlib.sha256(holdout_text.encode()).hexdigest(),
        "decision_ns": decision_ns,
        "max_regression": MAX_REGRESSION,
        "traces": results,
        "gate_passed": all(r["within_regression_gate"] for r in results.values()),
        "limitation": "Modeled host lookup costs; no driver, allocator, memory or GPU measurement.",
    }


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--training", type=Path, required=True)
    p.add_argument("--holdout", type=Path, required=True)
    source = p.add_mutually_exclusive_group(required=True)
    source.add_argument("--seed", type=int, help="replay the synthetic traces")
    source.add_argument("--trace", type=Path, help="replay one JSON trace")
    p.add_argument("--decision-ns", type=float, default=DECISION_NS)
    a = p.parse_args()
    if a.trace:
        traces = {"trace": load_trace(a.trace.read_text())}
    else:
        traces = synthetic_traces(a.seed)
    print(json.dumps(report(a.training.read_text(), a.holdout.read_text(), traces,
                            a.decision_ns), indent=2))


if __name__ == "__main__":
    main()
