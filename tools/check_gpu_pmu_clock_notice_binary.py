#!/usr/bin/env python3
"""Run stock GV100 PERF clock notice builder _nv015019rm (0x867270) in Unicorn."""
from pathlib import Path
import sys

from _gpu_pmu_oracle_check import require, write_or_check_text

START = Path(__file__).resolve().with_name("check_gpu_pmu_ls_start_binary.py")
prefix, marker, _ = START.read_text().partition('if "--traced" in sys.argv:')
require(bool(marker))
env = {"__file__": str(START)}
exec(compile(prefix, str(START), "exec"), env)  # noqa: S102
pmu_snapshot, pmu_restore, hook, cpu, call, b, d, q, GPU, PMU, ROOT = map(
    env.__getitem__, "pmu_snapshot pmu_restore hook cpu call b d q GPU PMU ROOT".split()
)
LOADED, SCRATCH = pmu_snapshot(), 0x7800_0000
cpu.mem_map(SCRATCH, 0x4000)
PERF, CLK, CLK_DOMS = SCRATCH, SCRATCH + 0x1000, SCRATCH + 0x3000
DOMAINS = [135_000, 135_000, 877_500, 135_000, 540_000, 135_000, 540_000, 1_080_000, 3, 571_000]
requests = []
hook("_nv047869rm")(lambda _a, _low: 0)

@hook("_nv050315rm")
def query_clocks(a, low):
    require(a[0] == GPU and a[1] == PERF and low[3] == 1, a)
    if query_status: return query_status
    d(a[2] + 0x248, 1)
    for i, khz in enumerate(DOMAINS):
        d(a[2] + 0x08 + 12 * i, khz); b(a[2] + 0x08 + 12 * i + 4, 0)  # noqa: E702
    return 0

@hook("_nv052461rm")
def transport(a, low):
    require(a[0] == GPU and low[3] == 0xd4 and low[4] == 0, a)
    requests.append(bytes(cpu.mem_read(a[2], 0xd4)))
    return 0

for enabled, query_status in [(False, 0), (True, 0x56), (True, 0)]:
    pmu_restore(LOADED)
    q(GPU + 0x2068, PERF); q(GPU + 0x2058, CLK); q(CLK + 0x14b8, CLK_DOMS)  # noqa: E702
    b(CLK_DOMS + 0x170, len(DOMAINS)); b(PMU + 0x71a, int(enabled))  # noqa: E702
    call("_nv015019rm", GPU)
    require(len(requests) == int(enabled and query_status == 0))
sent = requests[0]
require(len(sent) == 0xd4 and sent[:3] == b"\x03\x13\x0a" and sent[0x10] == 1)
write_or_check_text(ROOT / "src/nvidia/src/gpu/pmu_clock_notice_vectors.txt", sent.hex() + "\n", check="--check" in sys.argv)
print(f"clock notice request of {len(sent)} bytes")
