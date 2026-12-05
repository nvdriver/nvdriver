#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Paired allocation ledger lifecycle benchmark. No GPU access required.
Run: python3 tools/bench_alloc_ledger.py BASE_REF
Each measured operation is one insert/free pair, not an OS/GPU allocation.
"""
import argparse
import csv
import hashlib
import io
import json
import os
from pathlib import Path
import platform
import statistics
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SOURCE = "src/nvidia/src/rmapi/alloc_registry.rs"
RUSTC_FLAGS = ["--edition", "2024", "-C", "opt-level=2",
               "-C", "overflow-checks=yes", "-C", "codegen-units=1"]

HARNESS = r'''
#![allow(dead_code)]
#[path = "baseline.rs"]
mod baseline;
#[path = "candidate.rs"]
mod candidate;
use std::{hint::black_box, time::Instant};
macro_rules! run {
    ($module:ident, $f:ident) => {
        #[inline(never)]
        fn $f(kind: usize, size: usize, rounds: usize) -> (f64, u64) {
            let mut slots = vec![None; size];
            let mut ledger = $module::AllocLedger::new();
            let mut sum = 0u64;
            let mut tokens = vec![0u64; size];
            // Prepopulate for churn cases; fill/drain starts empty.
            if kind != 0 {
                for i in 0..size {
                    tokens[i] = ledger.insert(&mut slots, i + 1, 1, i % 2 == 0).unwrap();
                }
            }
            let start = Instant::now();
            for rep in 0..rounds {
                if kind == 0 {
                    for i in 0..size {
                        tokens[i] = black_box(&mut ledger)
                            .insert(black_box(&mut slots), i + 1, 1, i % 2 == 0)
                            .unwrap();
                        sum = sum.wrapping_add(tokens[i]);
                    }
                    for i in 0..size {
                        let result = black_box(&mut ledger)
                            .mark_freed_and_put(black_box(&mut slots), tokens[i]);
                        assert!(result.destroy);
                        sum = sum.wrapping_add(result.ptr as u64);
                    }
                } else {
                    let i = match kind {
                        1 => 0,
                        2 => size - 1,
                        _ => (rep.wrapping_mul(17)) % size,
                    };
                    let result =
                        black_box(&mut ledger).mark_freed_and_put(black_box(&mut slots), tokens[i]);
                    assert!(result.destroy);
                    tokens[i] = black_box(&mut ledger)
                        .insert(black_box(&mut slots), i + 1, 1, i % 2 == 0)
                        .unwrap();
                    sum = sum.wrapping_add(tokens[i]).wrapping_add(result.ptr as u64);
                }
            }
            let elapsed = start.elapsed().as_secs_f64() * 1e9
                / (if kind == 0 { rounds * size } else { rounds }) as f64;
            assert_eq!(
                ledger.total_pages(),
                if kind == 0 { 0 } else { size as u64 }
            );
            for (i, entry) in slots.iter().enumerate() {
                if kind == 0 {
                    assert!(entry.is_none());
                } else {
                    assert_eq!(entry.unwrap().token, tokens[i]);
                }
            }
            (elapsed, black_box(sum))
        }
    };
}
run!(baseline, old);
run!(candidate, new);
fn main() {
    let cases = [
        ("fill_drain_1", 0, 1, 500_000),
        ("fill_drain_16", 0, 16, 20_000),
        ("fill_drain_256", 0, 256, 1000),
        ("fill_drain_4096", 0, 4096, 32),
        ("churn_first_16", 1, 16, 500_000),
        ("churn_last_16", 2, 16, 500_000),
        ("churn_first_4096", 1, 4096, 20_000),
        ("churn_last_4096", 2, 4096, 20_000),
        ("churn_mixed_4096", 3, 4096, 20_000),
    ];
    for (name, kind, size, rounds) in cases {
        let _ = old(kind, size, rounds);
        let _ = new(kind, size, rounds);
        for rep in 0..9 {
            let (a, b) = if rep % 2 == 0 {
                let a = old(kind, size, rounds);
                let b = new(kind, size, rounds);
                (a, b)
            } else {
                let b = new(kind, size, rounds);
                let a = old(kind, size, rounds);
                (a, b)
            };
            assert_eq!(a.1, b.1);
            println!("{name},{rep},{:.4},{:.4},{}", a.0, b.0, a.1);
        }
    }
}
'''

def cpu_model():
    """Best-effort CPU identity without hostnames or hardware serial numbers."""
    try:
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            key, sep, value = line.partition(":")
            if sep and key.strip().lower() in {"model name", "hardware", "cpu model"}:
                if value.strip():
                    return value.strip()
    except OSError:
        pass
    return platform.processor() or "unavailable"



def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base_ref")
    parser.add_argument("--baseline-vs-baseline", action="store_true", help="Calibrate measurement noise with identical sources")
    allowed = os.sched_getaffinity(0) if hasattr(os, "sched_getaffinity") else None
    parser.add_argument("--cpu", type=int, default=min(allowed) if allowed else None)
    parser.add_argument("--no-affinity", action="store_true")
    args = parser.parse_args()
    if args.no_affinity:
        args.cpu = None
    if args.cpu is not None and (allowed is None or args.cpu not in allowed):
        parser.error("--cpu must be within the process affinity mask")
    base = subprocess.check_output(["git", "rev-parse", args.base_ref], cwd=ROOT, text=True).strip()
    old = subprocess.check_output(["git", "show", f"{base}:{SOURCE}"], cwd=ROOT)
    new = old if args.baseline_vs_baseline else (ROOT / SOURCE).read_bytes()
    with tempfile.TemporaryDirectory(prefix="nvdriver-alloc-bench-") as tmp:
        work = Path(tmp)
        (work / "baseline.rs").write_bytes(old)
        (work / "candidate.rs").write_bytes(new)
        (work / "bench.rs").write_text(HARNESS)
        subprocess.run(["rustc", *RUSTC_FLAGS, str(work / "bench.rs"),
                        "-o", str(work / "bench")], cwd=ROOT, check=True)
        def pin():
            os.sched_setaffinity(0, {args.cpu})
        raw = subprocess.check_output([str(work / "bench")], text=True,
                                      preexec_fn=pin if args.cpu is not None else None)
    groups = {}
    for name, rep, a, b, digest in csv.reader(io.StringIO(raw)):
        groups.setdefault(name, []).append({"pair": int(rep), "baseline_ns": float(a),
                                            "candidate_ns": float(b), "checksum": int(digest)})
    results = {}
    for name, pairs in groups.items():
        a = statistics.median(p["baseline_ns"] for p in pairs)
        b = statistics.median(p["candidate_ns"] for p in pairs)
        results[name] = {"baseline_median_ns": a, "candidate_median_ns": b,
                         "candidate_latency_change_pct": (b / a - 1) * 100, "pairs": pairs}
    print(json.dumps({
        "baseline": base, "baseline_sha256": hashlib.sha256(old).hexdigest(),
        "candidate_sha256": hashlib.sha256(new).hexdigest(),
        "harness_sha256": hashlib.sha256(HARNESS.encode("utf-8")).hexdigest(),
        "benchmark_script_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
        "invocation": ["python3", "tools/bench_alloc_ledger.py", *sys.argv[1:]],
        "rustc_flags": RUSTC_FLAGS, "cpu_model": cpu_model(),
        "architecture": platform.machine(), "kernel_release": platform.release(),
        "cpu_affinity": args.cpu,
        "rustc": subprocess.check_output(["rustc", "--version"], cwd=ROOT, text=True).strip(),
        "results": results,
    }, indent=2))


if __name__ == "__main__":
    main()
