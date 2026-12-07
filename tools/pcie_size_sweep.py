#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Capture verified transfer timings across sizes on one explicitly chosen CUDA GPU.

Run only on authorized test hardware. The existing perf_bench checks final
outputs of each phase; neither these timings nor fitted slopes are hardware
copy-engine timings. No link, clock, or driver settings are changed.
"""
import argparse
import ctypes
import json
import math
import statistics
import os
import sys
import tempfile
from pathlib import Path


def validate_sizes(sizes, repeats):
    maximum = min(sys.maxsize, ctypes.c_size_t(-1).value)
    if (len(sizes) < 3 or any(type(n) is not int or not 0 < n <= maximum or n % 4 for n in sizes)
            or len(set(sizes)) != len(sizes)):
        raise ValueError("need at least three distinct positive representable word-aligned sizes")
    if type(repeats) is not int or repeats < 2 or repeats % 2:
        raise ValueError("need an even number of repeats >= 2")


def output_journal(path):
    # Final outputs and internal journal/staging names are disjoint, even
    # across concurrent runs. Existing artifacts are never overwritten.
    if path.name.endswith(".partial.jsonl") or path.name.startswith(".pcie-summary-"):
        raise ValueError("output name is reserved for internal evidence")
    journal = path.with_name(path.name + ".partial.jsonl")
    if os.path.lexists(path) or os.path.lexists(journal):
        raise FileExistsError("output or journal already exists")
    return journal


def publish_summary(path, result):
    # Same-directory hard link publishes a fully serialized file atomically
    # without overwriting an existing result (including a competing writer).
    temp = None
    committed = False
    try:
        with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, prefix=".pcie-summary-", delete=False) as f:
            temp = Path(f.name)
            json.dump(result, f, indent=2, allow_nan=False)
            f.write("\n")
            f.flush()
            os.fsync(f.fileno())
        os.link(temp, path)
        committed = True
    finally:
        if temp is not None:
            try:
                temp.unlink(missing_ok=True)
            except OSError as exc:
                # Preserve the committed outcome and the original exception
                # on failure; cleanup cannot change whether publication won.
                print(f"WARN: summary {'published' if committed else 'not published'}; temporary cleanup failed: {exc}", file=sys.stderr)
    return committed


def sweep(sizes, repeats, capture, on_record=None):
    validate_sizes(sizes, repeats)
    sizes = sorted(sizes)
    results = []
    identity = None
    for run in range(repeats):
        for size in sizes if run % 2 == 0 else reversed(sizes):
            record = capture(size)
            e = record["transfer_evidence"]
            current = (e.get("pci_bdf"), e.get("boot_id_sha256"))
            if not all(isinstance(v, str) and v for v in current) or identity is not None and current != identity:
                raise ValueError("GPU or boot identity missing or changed")
            identity = current
            if e.get("round_trip_verified") is not True or e.get("d2d_verified") is not True:
                raise ValueError("transfer verification failed")
            phases = {p["name"]: p for p in e["phases"]}
            if set(phases) != {"h2d", "d2h", "d2d"} or len(e["phases"]) != 3:
                raise ValueError("invalid phases")
            for name, p in phases.items():
                if p["bytes_per_copy"] != size or not p["samples"]:
                    raise ValueError("invalid sample size")
                for sample in p["samples"]:
                    elapsed = sample["elapsed_s"]
                    if not math.isfinite(elapsed) or elapsed <= 0:
                        raise ValueError("invalid transfer interval")
            row = {"repeat": run, "size_bytes": size, "capture": record}
            results.append(row)
            if on_record is not None:
                on_record(row)
    summary = []
    for size in sizes:
        group = [r for r in results if r["size_bytes"] == size]
        for name in ("h2d", "d2h", "d2d"):
            vals = []
            for r in group:
                p = next(p for p in r["capture"]["transfer_evidence"]["phases"] if p["name"] == name)
                vals.append(statistics.median(x["elapsed_s"] for x in p["samples"]))
            median = statistics.median(vals)
            summary.append({"size_bytes": size, "direction": name, "median_wall_us": median*1e6,
                            "min_run_median_us": min(vals)*1e6, "max_run_median_us": max(vals)*1e6,
                            "payload_GBps": size/median/1e9})
    return {"schema": 1, "pci_bdf": identity[0], "boot_id_sha256": identity[1], "repeats": repeats,
            "summary": summary, "raw": results,
            "scope": "Per-copy synchronized host wall time; includes submission/sync. D2D reports payload bytes (not doubled traffic). Size scaling can suggest fixed overhead but cannot establish link or engine causation. Final phase outputs checked, not every intermediate copy."}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--device", type=int, required=True)
    parser.add_argument("--sizes", nargs="+", type=int, default=[4096, 65536, 1048576, 16777216, 268435456])
    parser.add_argument("--repeats", type=int, default=4)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    try:
        validate_sizes(args.sizes, args.repeats)
        journal = output_journal(args.output)
    except (ValueError, FileExistsError) as exc:
        parser.error(str(exc))
    from perf_bench import torch, bench_pcie_and_d2d
    if torch is None or not 0 <= args.device < torch.cuda.device_count():
        parser.error("explicit CUDA device unavailable")
    with journal.open("x") as raw, torch.cuda.device(args.device):
        init = torch.empty(1, device=f"cuda:{args.device}")
        torch.cuda.synchronize(args.device)
        del init
        def retain(row):
            raw.write(json.dumps(row, allow_nan=False) + "\n")
            raw.flush()
        result = sweep(args.sizes, args.repeats, lambda size: bench_pcie_and_d2d(d2d_bytes=size, pcie_bytes=size), retain)
        result["torch_version"] = str(torch.__version__)
        result["device_name"] = torch.cuda.get_device_name(args.device)
    publish_summary(args.output, result)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
