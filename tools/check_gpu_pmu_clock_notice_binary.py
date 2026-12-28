#!/usr/bin/env python3
"""Run stock GV100 PERF clock notice builder _nv015019rm (0x867270) in Unicorn."""
from pathlib import Path
import sys

from _gpu_pmu_oracle_check import require, write_or_check_text

HERE = Path(__file__).resolve()
START = HERE.with_name("check_gpu_pmu_ls_start_binary.py")
_text, _end = START.read_text(), 'if "--traced" in sys.argv:'
require(_end in _text)
__file__ = str(START)
exec(compile(_text[:_text.index(_end)], str(START), "exec"), globals())  # noqa: S102
__file__ = str(HERE)
pmu_snapshot, pmu_restore, hook, cpu, call, b, d, q, GPU, PMU, ROOT = (
    globals()[k] for k in ("pmu_snapshot", "pmu_restore", "hook", "cpu", "call", "b", "d", "q", "GPU", "PMU", "ROOT")
)
LOADED, SCRATCH = pmu_snapshot(), 0x7800_0000
cpu.mem_map(SCRATCH, 0x4000)
PERF, CLK, CLK_DOMS = SCRATCH, SCRATCH + 0x1000, SCRATCH + 0x3000
DOMAINS = [135_000, 135_000, 877_500, 135_000, 540_000, 135_000, 540_000, 1_080_000, 3, 571_000]
state, requests = {"query_status": 0, "level": 1}, []
hook("_nv047869rm")(lambda _a, _low: 0)

@hook("_nv050315rm")
def query_clocks(a, low):
    require(a[0] == GPU and a[1] == PERF and low[3] == 1, a)
    if state["query_status"] != 0: return state["query_status"]
    d(a[2] + 0x248, state["level"])
    for i, khz in enumerate(DOMAINS):
        d(a[2] + 0x08 + 12 * i, khz); b(a[2] + 0x08 + 12 * i + 4, 0)  # noqa: E702
    return 0

@hook("_nv052461rm")
def transport(a, low):
    require(a[0] == GPU and low[3] == 0xd4 and low[4] == 0, a)
    requests.append(bytes(cpu.mem_read(a[2], 0xd4)))
    return 0

def run_case(enabled, query_status=0):
    pmu_restore(LOADED); requests.clear(); state["query_status"] = query_status  # noqa: E702
    q(GPU + 0x2068, PERF); q(GPU + 0x2058, CLK); q(CLK + 0x14b8, CLK_DOMS)  # noqa: E702
    b(CLK_DOMS + 0x170, len(DOMAINS)); b(PMU + 0x71a, int(enabled))  # noqa: E702
    call("_nv015019rm", GPU)
    return list(requests)

require(run_case(False) == [] and run_case(True, 0x56) == [])
sent = run_case(True)
require(len(sent) == 1 and len(sent[0]) == 0xd4 and sent[0][:3] == b"\x03\x13\x0a" and sent[0][0x10] == 1)
CHECK = "--check" in sys.argv
write_or_check_text(ROOT / "src/nvidia/src/gpu/pmu_clock_notice_vectors.txt", sent[0].hex() + "\n", check=CHECK)
print(f"clock notice request of {len(sent[0])} bytes")
