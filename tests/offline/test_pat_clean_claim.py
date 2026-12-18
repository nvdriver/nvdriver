"""Exercise the production helper with a small host fixture."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


class RegressionTest(unittest.TestCase):
    def test_pat_clean_claim(self):
        source = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text()
        start = source.index("static bool nv_rs_pat_pool_can_reuse(u64 count, u64 claimed)\n{")
        end = source.index("\n}", start) + 2
        fixture = r"""
#include <assert.h>
#include <stdbool.h>
typedef unsigned long long u64;
#define NV_RS_PAT_MIN_ORDER 2
#define NV_RS_PAT_NUM_ORDERS 2
#define min_t(t, a, b) ((a) < (b) ? (a) : (b))
#define spin_lock(p) ((void)0)
#define spin_unlock(p) ((void)0)
static bool nv_rs_pat_pool_enabled(void) { return true; }
static struct {
    u64 clean_pages, clean_by_order[2];
} nv_rs_pat_pool;
HELPER
int main(void)
{
    assert(!nv_rs_pat_pool_can_reuse(4, 0));
    nv_rs_pat_pool.clean_pages = 8;
    nv_rs_pat_pool.clean_by_order[1] = 8;
    assert(!nv_rs_pat_pool_can_reuse(4, 0)); /* cannot split an order-3 chunk */
    assert(nv_rs_pat_pool_can_reuse(8, 0));
    assert(!nv_rs_pat_pool_can_reuse(8, 4));
    nv_rs_pat_pool.clean_pages += 4;
    nv_rs_pat_pool.clean_by_order[0] = 4;
    assert(nv_rs_pat_pool_can_reuse(12, 0));
    assert(nv_rs_pat_pool_can_reuse(8, 4));
    assert(!nv_rs_pat_pool_can_reuse(4, 4)); /* only large chunks remain */
    assert(!nv_rs_pat_pool_can_reuse(6, 0));
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "probe"
            subprocess.run(
                [os.environ.get("CC", "cc"), "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input=fixture.replace("HELPER", source[start:end]), text=True, check=True,
            )
            subprocess.run([exe], check=True)


if __name__ == "__main__":
    unittest.main()
