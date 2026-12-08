#!/usr/bin/env python3
"""Normalise, summarise and diff NVIDIA ioctl captures made by nv_ioctl_capture.so.

  replay_diff.py golden RAW.jsonl [RAW2.jsonl ...] -o captures/golden/stock-620.73.04.json
      Reduce raw captures of the stock driver to a handle-free, committed golden transcript.
  replay_diff.py diff GOLDEN.json WORKLOAD CANDIDATE.jsonl [--baseline FILE] [--update-baseline]
      Compare a candidate capture (nvidia_rs) with the golden transcript, per workload step.
      Exit 1 on a divergence that is not in the baseline (regression gate).

A step is (kind, key, status): RM_CONTROL keyed by command and params size, RM_ALLOC by class
and params size, RM_FREE, and every other ioctl keyed by node kind and request number.
Opaque handles, addresses and pids are never compared.
"""
import argparse
import difflib
import json
import sys
import re
import struct
from collections import Counter
from itertools import islice
from pathlib import Path
from tempfile import NamedTemporaryFile

NODE = {
    "nvidiactl": "ctl", "nvidia-rs-rmapi-ctl": "ctl",
    "nvidia-uvm": "uvm", "nvidia-rs-uvm": "uvm",
    "nvidia-uvm-tools": "uvmtools",
}
GPU_NODE_RE = re.compile(r"^(?:nvidia|nvidia-rs-rmapi-gpu)\d+$")


def node_kind(dev):
    base = dev.rsplit("/", 1)[-1]
    if base in NODE:
        return NODE[base]
    if GPU_NODE_RE.match(base):
        return "gpu"
    return base


def u32(b, off):
    return struct.unpack_from("<I", b, off)[0]


def require_output(top, minimum, ioctl_name):
    if len(top) < minimum:
        raise ValueError(f"truncated {ioctl_name} output: expected at least {minimum} bytes, got {len(top)}")


def step_of(rec):
    top = bytes.fromhex(rec["out"])
    nr = int(rec["nr"], 16)
    kind = node_kind(rec["dev"])
    if rec["rc"] < 0:
        return {"kind": "ioctl", "node": kind, "nr": nr, "status": f"errno{rec['errno']}"}
    if kind in ("ctl", "gpu"):
        request = int(rec["request"], 16)
        if (request & 0xFF) != nr:
            raise ValueError("ioctl request and record number disagree")
        if (request >> 8) & 0xFF == 0x46:
            if nr == 0x2A:
                require_output(top, 32, "RM_CONTROL")
                return {"kind": "control", "cmd": u32(top, 8), "size": u32(top, 24), "status": u32(top, 28)}
            if nr == 0x2B:
                encoded_size = (request >> 16) & 0x3FFF
                sz_off, st_off = (32, 40) if encoded_size >= 48 else (24, 28)
                require_output(top, st_off + 4, "RM_ALLOC")
                return {"kind": "alloc", "class": u32(top, 12), "size": u32(top, sz_off), "status": u32(top, st_off)}
            if nr == 0x29:
                require_output(top, 16, "RM_FREE")
                return {"kind": "free", "status": u32(top, 12)}
    return {"kind": "ioctl", "node": kind, "nr": nr, "status": "ok"}


def key(step):
    k = [step["kind"]]
    for f in ("node", "nr", "cmd", "class"):
        if f in step:
            k.append(f"{f}={step[f]:#x}" if isinstance(step[f], int) and f in ("cmd", "class") else f"{f}={step[f]}")
    return " ".join(k)


def load_raw(path):
    steps = []
    with open(path, encoding="utf-8") as stream:
        for line_number, line in enumerate(stream, 1):
            if not line.strip():
                continue
            try:
                steps.append(step_of(json.loads(line)))
            except (KeyError, TypeError, ValueError) as err:
                raise ValueError(f"{path}:{line_number}: invalid trace record: {err}") from err
    if not steps:
        raise ValueError(f"{path}: trace contains no records")
    return steps


def replace_json(path, data):
    path = Path(path)
    with NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent,
                            prefix=f".{path.name}.", delete=False) as tmp:
        stage = Path(tmp.name)
        try:
            json.dump(data, tmp, indent=0)
            tmp.close()
            stage.replace(path)
        finally:
            stage.unlink(missing_ok=True)


def cmd_golden(a):
    workloads = {}
    for p in a.raw:
        name = Path(p).name.removesuffix(".jsonl")
        if name in workloads:
            raise ValueError(f"duplicate workload name: {name}")
        workloads[name] = load_raw(p)
    replace_json(a.output, {"driver": a.driver, "workloads": workloads})
    print(a.output, {k: len(v) for k, v in workloads.items()})


def sig(step):
    size = f" size={step['size']}" if "size" in step else ""
    return key(step) + f" status={step['status']}" + size


def diff_workload(name, gold, cand):
    gk = [key(s) for s in gold]
    ck = [key(s) for s in cand]
    opcodes = ([("equal", 0, len(gk), 0, len(ck))] if gk == ck else
               difflib.SequenceMatcher(None, gk, ck, autojunk=False).get_opcodes())
    issues = []
    for op, g0, g1, c0, c1 in opcodes:
        if op == "equal":
            for gs, cs in zip(gold[g0:g1], cand[c0:c1]):
                if gs["status"] != cs["status"] or gs.get("size") != cs.get("size"):
                    issues.append(f"{name}: {key(gs)}: stock status={gs['status']} size={gs.get('size')} "
                                  f"ours status={cs['status']} size={cs.get('size')}")
        else:
            for gs in gold[g0:g1]:
                issues.append(f"{name}: missing in ours: {sig(gs)}")
            for cs in cand[c0:c1]:
                issues.append(f"{name}: extra in ours: {sig(cs)}")
    return issues


def read_baseline(path):
    if not path:
        return Counter()
    try:
        with open(path, encoding="utf-8") as stream:
            entries = json.load(stream)
    except FileNotFoundError:
        return Counter()
    if not isinstance(entries, list) or not all(isinstance(entry, str) for entry in entries):
        raise ValueError(f"{path}: baseline must be a list of divergence strings")
    return Counter(entries)


def cmd_diff(a):
    with open(a.golden, encoding="utf-8") as stream:
        golden = json.load(stream)["workloads"]
    name = a.workload
    if name not in golden:
        print(f"error: workload {name!r} not found in golden (available: {sorted(golden)})", file=sys.stderr)
        return 1
    cand = load_raw(a.candidate)
    issues = diff_workload(name, golden[name], cand)
    baseline = Counter() if a.update_baseline else read_baseline(a.baseline)
    observed = Counter(issues)
    new = observed - baseline
    fixed = baseline - observed
    print(f"{name}: stock {len(golden[name])} steps, ours {len(cand)}, divergences {len(issues)} "
          f"(new {new.total()}, fixed {fixed.total()})")
    for i in islice(new.elements(), max(0, a.limit)):
        print("  NEW", i)
    if a.update_baseline:
        replace_json(a.baseline, sorted(issues))
        print("baseline written", a.baseline)
        return 0
    return 1 if new else 0


def main(argv=None):
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    g = sub.add_parser("golden")
    g.add_argument("raw", nargs="+")
    g.add_argument("-o", "--output", required=True)
    g.add_argument("--driver", default="stock 620.73.04 (open modules, kernel 7.3.6, RTX 4060 Laptop)")
    g.set_defaults(fn=cmd_golden)
    d = sub.add_parser("diff")
    d.add_argument("golden")
    d.add_argument("workload")
    d.add_argument("candidate")
    d.add_argument("--baseline")
    d.add_argument("--update-baseline", action="store_true")
    d.add_argument("--limit", type=int, default=40)
    d.set_defaults(fn=cmd_diff)
    a = ap.parse_args(argv)
    if a.cmd == "diff" and a.update_baseline and not a.baseline:
        print("error: --update-baseline requires --baseline", file=sys.stderr)
        return 2
    try:
        return a.fn(a) or 0
    except (OSError, ValueError, KeyError, TypeError) as err:
        ap.error(str(err))


if __name__ == "__main__":
    raise SystemExit(main())
