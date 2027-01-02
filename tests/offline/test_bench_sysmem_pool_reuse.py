"""Run the real pool benchmark on a pool with a known number of slow requests."""
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SLOW_NS = 20_000_000
# Request size: (repetitions, slow requests, whether the 99th percentile is slow).
# Nearest rank of 16 is 16, of 256 is 254 and of 2048 is 2028. The last case leaves
# room for ten more requests delayed by a busy host.
CASES = {16384: (16, 1, True), 1024: (256, 3, True), 128: (2048, 10, False)}

# The benchmark makes a new pool for each row, and pops `slots.len()` pages per request.
LEDGER = """
#[path = "alloc_registry.rs"]
mod registry;

pub struct SysmemPagePool {
    inner: registry::SysmemPagePool,
    pops: usize,
}

impl SysmemPagePool {
    pub const fn new() -> Self {
        Self { inner: registry::SysmemPagePool::new(), pops: 0 }
    }
    pub const fn len(&self) -> usize {
        self.inner.len()
    }
    pub fn push(&mut self, slots: &mut [usize], page: usize) -> Result<(), bool> {
        self.inner.push(slots, page)
    }
    pub fn pop_hot(&mut self, slots: &mut [usize]) -> Option<usize> {
        let slow = match slots.len() { SLOW_REQUESTS _ => 0 };
        if self.pops % slots.len() == 0 && self.pops / slots.len() < slow {
            std::thread::sleep(std::time::Duration::from_nanos(SLOW_NS));
        }
        self.pops += 1;
        self.inner.pop_hot(slots)
    }
}
"""


class PoolReuseBenchmarkTests(unittest.TestCase):
    def test_p99_is_the_nearest_rank(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            shutil.copy(ROOT / "tools/bench_sysmem_pool_reuse.rs", work / "bench.rs")
            shutil.copy(ROOT / "src/nvidia/src/rmapi/alloc_registry.rs", work)
            arms = " ".join(f"{size} => {slow}," for size, (_, slow, _) in CASES.items())
            (work / "ledger.rs").write_text(
                LEDGER.replace("SLOW_REQUESTS", arms).replace("SLOW_NS", str(SLOW_NS)))
            # The recipe in the benchmark's header, run from ROOT for the pinned toolchain.
            subprocess.run(["rustc", "--edition=2024", "-C", "opt-level=3", "-C", "overflow-checks=yes",
                            str(work / "bench.rs"), "-o", str(work / "bench")],
                           cwd=ROOT, check=True, timeout=120)
            output = subprocess.check_output([str(work / "bench")], text=True, timeout=60)

        rows = [[int(field) for field in line.split(",")] for line in output.splitlines()]
        for size, (repetitions, slow, expected) in CASES.items():
            matching = [row for row in rows if row[0] == size]
            self.assertEqual([row[1] for row in matching], [0, 50, 100])
            for _, fill, rounds, _, _, p99 in matching:
                with self.subTest(size=size, fill=fill, slow=slow):
                    self.assertEqual(rounds, repetitions)
                    self.assertEqual(p99 >= SLOW_NS, expected, f"p99 {p99} ns")


if __name__ == "__main__":
    unittest.main()
