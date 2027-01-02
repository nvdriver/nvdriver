"""Exercise the driver's C recovery path with a deterministic page allocator."""

import subprocess
import tempfile
import unittest
from pathlib import Path


class PoolRecovery(unittest.TestCase):
    def test_contiguous_retry(self):
        node = Path(__file__).resolve().parents[2] / "kernel-open/nvidia/rmapi_node.c"
        source = node.read_text()

        def function(signature):
            start = source.index(signature)
            return source[start:source.index("\n}", start) + 2]

        # Compile the actual retry and trim functions. The fixture supplies the
        # kernel interfaces and leaves both high-order pools empty.
        fixture = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#define U64_MAX UINT64_MAX
typedef uint64_t u64;
struct page { int dummy; };
struct pool_cfg { int kind; };
struct nv_rs_ho_pool { struct pool_cfg *cfg; };
static struct pool_cfg wb = {3}, pat = {2};
static struct nv_rs_ho_pool nv_rs_wb_ho_pool = {&wb}, nv_rs_pat_pool = {&pat};
enum nv_rs_pool_kind { NV_RS_POOL_NONE, NV_RS_POOL_WB };
static u64 nv_rs_pool_claims[4], nv_rs_pool_credit[4], retired;
static struct page page;
static int attempts, freed, pushes;
static u64 pool;
#define min_t(type, a, b) ((a) < (b) ? (a) : (b))
#define GFP_KERNEL 0
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define LIST_HEAD(name) int name
#define mutex_lock(lock) ((void)0)
#define mutex_unlock(lock) ((void)0)
static u64 failed_chunk;
#define nv_rs_ho_pool_detach_locked(...) failed_chunk
#define nv_rs_ho_chunk_free_list(...) 0
#define nv_rs_alloc_reg_pool_popped(pages) (retired += (pages))
#define nv_rs_sysmem_pool_len() pool

static struct page *nv_rs_alloc_zeroed_order(unsigned int order, int flags)
{
    assert(order == 2 && flags == GFP_KERNEL);
    return ++attempts == 1 ? NULL : &page;
}

static struct page *nv_rs_sysmem_pool_pop_for_trim(u64 retain)
{
    if (pool <= retain)
        return NULL;
    pool--;
    return &page;
}

static void __free_page(struct page *p)
{
    assert(p == &page);
    if (++freed == 1)
        pool += pushes;
}
"""
        fixture += function("static inline void nv_rs_pool_sync_credit_locked(")
        fixture += function("static u64 nv_rs_rmapi_trim_page_pools_impl(")
        fixture += function("static bool nv_rs_rmapi_free_idle_pooled(")
        run = function("static struct page *nv_rs_rmapi_alloc_run(")
        fixture += run.replace("nv_rs_rmapi_alloc_run(", "production_run(")
        fixture += "\n#define NV_RS_PCI_TEST_EDU 1\n" + run
        fixture += r"""
int main(void)
{
    pool = 10;
    assert(production_run(2, 4) == NULL);
    assert(attempts == 0 && freed == 0 && pool == 10);
    pushes = 3;
    assert(nv_rs_rmapi_alloc_run(2, 4) == &page);
    assert(attempts == 2 && freed == 4 && pool == 9);

    attempts = freed = pushes = 0;
    pool = 2;
    assert(nv_rs_rmapi_alloc_run(2, 4) == &page);
    assert(attempts == 2 && freed == 2 && pool == 0);

    attempts = freed = 0;
    assert(nv_rs_rmapi_alloc_run(2, 4) == NULL);
    assert(attempts == 1 && freed == 0);

    attempts = freed = 0;
    pool = 3;
    failed_chunk = 4;
    assert(!nv_rs_rmapi_free_idle_pooled(4, true) && pool == 3);
    assert(nv_rs_rmapi_free_idle_pooled(4, false) && pool == 0);
    failed_chunk = freed = 0;
    pool = 64;
    nv_rs_pool_claims[NV_RS_POOL_WB] = 4;
    nv_rs_pool_credit[NV_RS_POOL_WB] = 4;
    assert(nv_rs_rmapi_trim_page_pools_impl(62, true, UINT64_MAX) == 2);
    assert(pool == 62 && freed == 2);
    assert(nv_rs_rmapi_trim_page_pools_impl(0, true, UINT64_MAX) == 58);
    assert(pool == 4 && retired == 0);
    assert(nv_rs_pool_credit[NV_RS_POOL_WB] == 4);
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory) / "recovery"
            subprocess.run(
                ["cc", "-std=c11", "-x", "c", "-", "-o", binary],
                input=fixture,
                text=True,
                check=True,
            )
            subprocess.run([binary], check=True)


if __name__ == "__main__":
    unittest.main()
