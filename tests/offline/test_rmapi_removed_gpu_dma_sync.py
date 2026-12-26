"""A DMA map can stay registered after its GPU is removed (abandoned pages, or a native GPU whose stop is not confirmed).
The removal copies back what the GPU wrote so far, then DMA syncs stop, and the map left behind is not copied back over the
page. Compiles the real
functions of rmapi_node.c against a small host fixture with a one-page bounce buffer."""

import sys
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

if str(Path(__file__).resolve().parents[2] / "tests/vm") not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests/vm"))
from cc_helper import cc_cmd  # noqa: E402


ROOT = Path(__file__).resolve().parents[2]
SOURCE = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text()


def function(signature):
    return re.search(rf"(?m)^{re.escape(signature)}[\s\S]*?\n\}}\n", SOURCE).group()


FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>

typedef uint64_t u64;
typedef uint32_t u32;
typedef u64 dma_addr_t;
#define U64_MAX UINT64_MAX
#define PAGE_SHIFT 12
#define PAGE_SIZE (1ull << PAGE_SHIFT)
#define PAGE_MASK (~(PAGE_SIZE - 1))
#define DMA_ATTR_SKIP_CPU_SYNC 1ul
enum dma_data_direction { DMA_BIDIRECTIONAL, DMA_TO_DEVICE, DMA_FROM_DEVICE };
struct device;
struct scatterlist { dma_addr_t addr; unsigned int len; };
struct sg_table { struct scatterlist *sgl; unsigned int nents; };
#define for_each_sgtable_dma_sg(sgt, sg, i) for ((i) = 0, (sg) = NULL; 0;)
#define sg_dma_len(sg) ((sg)->len)
#define sg_dma_address(sg) ((sg)->addr)
#define sg_next(sg) ((sg) + 1)
struct nv_rs_rmapi_dma_map {
    struct device *dev; u32 gpu_id; bool contiguous; u64 count; struct sg_table sgt; bool sg_mapped;
    u64 map_bytes; bool coherent; bool abandoned; bool gpu_removed; bool needs_sync; u64 *encoded; void *sg_pad_page;
    enum dma_data_direction dir;
};
struct nv_rs_dma_sync_ctx { u64 offset; u64 length; u32 gpu_id; bool filter_gpu; enum dma_data_direction dir; };

static struct device { bool removed; } gpu, other;
static bool nv_rs_rmapi_alloc_lock;
static char page, bounce;
static int syncs;
static struct nv_rs_rmapi_dma_map *maps[6], *unmapped;

static void mutex_lock(bool *lock)
{
    assert(!*lock); *lock = true;
    for (int i = 0; i < 6; i++)                 /* a concurrent unmap took the lock first */
        if (unmapped && maps[i] == unmapped) maps[i] = NULL;
}
static void mutex_unlock(bool *lock) { assert(*lock); *lock = false; }
static size_t nv_rs_dma_reg_slot_len(void) { return 7; }
static bool nv_rs_dma_reg_entry_at(size_t i, void **alloc, void **dev, void **map, bool *needs_sync)
{
    assert(nv_rs_rmapi_alloc_lock);
    if (i == 0 || !maps[i - 1]) return false;   /* an empty slot */
    assert(!alloc && !needs_sync);
    *dev = maps[i - 1]->dev; *map = maps[i - 1];
    return true;
}
static void dma_sync_single_for_device(struct device *d, dma_addr_t a, size_t n, enum dma_data_direction r)
{ assert(!d->removed); (void)a; (void)n; (void)r; if (d == &gpu) bounce = page; syncs++; }
static void dma_sync_single_for_cpu(struct device *d, dma_addr_t a, size_t n, enum dma_data_direction r)
{
    assert(!d->removed && r != DMA_TO_DEVICE && n == 4096);
    if (d == &gpu) { assert(nv_rs_rmapi_alloc_lock && a == 0x1000); page = bounce; }
    syncs++;
}
static void dma_unmap_page_attrs(struct device *d, dma_addr_t a, size_t n, enum dma_data_direction r, unsigned long attrs)
{ (void)a; (void)n; (void)r; if (d == &gpu && !(attrs & DMA_ATTR_SKIP_CPU_SYNC)) page = bounce; }
static void dma_unmap_sgtable(struct device *d, struct sg_table *t, enum dma_data_direction r, unsigned long attrs)
{ (void)d; (void)t; (void)r; (void)attrs; assert(false); }

@WALK@
@SYNC@
@STOP@
@UNMAP@

int main(void)
{
    u64 encoded[1] = { 0x1001 }, poison[1] = { 0x2001 };    /* a sync at 0x2000 fails in dma_sync_single_for_cpu() */
    struct nv_rs_rmapi_dma_map removed = { .dev = &gpu, .gpu_id = 7, .count = 1, .encoded = encoded, .needs_sync = true };
    struct nv_rs_rmapi_dma_map bound = { .dev = &other, .gpu_id = 8, .count = 1, .encoded = encoded, .needs_sync = true };
    struct nv_rs_rmapi_dma_map abandoned = removed, direct = removed, to_device = removed, popped = removed;
    struct nv_rs_dma_sync_ctx ctx = { .offset = 0, .length = 4096 };

    struct scatterlist segs[2] = { { 0x9000, 4096 }, { 0x1000, 4096 } };    /* a guard page, then the data */
    struct nv_rs_rmapi_dma_map padded = { .dev = &gpu, .gpu_id = 7, .count = 1, .sg_mapped = true, .needs_sync = true,
        .sgt = { segs, 2 }, .sg_pad_page = &page };

    maps[0] = &padded;
    bounce = 'p';
    nv_rs_rmapi_stop_dev_dma_syncs(&gpu);
    assert(page == 'p' && syncs == 1 && padded.gpu_removed);    /* the data page, not the guard page */
    syncs = 0;

    abandoned.abandoned = true; direct.needs_sync = false; to_device.dir = DMA_TO_DEVICE;
    abandoned.encoded = direct.encoded = to_device.encoded = popped.encoded = poison;
    maps[0] = &removed; maps[1] = &bound; maps[2] = &abandoned; maps[3] = &direct; maps[4] = &to_device; maps[5] = &popped;
    page = 'a';
    nv_rs_dma_sync_range(&removed, &ctx, true);
    assert(bounce == 'a' && syncs == 1);        /* bound: synced */

    bounce = 'g';                               /* a GPU write nobody read */
    unmapped = &popped;
    nv_rs_rmapi_stop_dev_dma_syncs(&gpu);
    gpu.removed = true;
    assert(page == 'g' && syncs == 2);          /* readable after the removal; no sync for the other maps */
    assert(abandoned.gpu_removed && direct.gpu_removed && to_device.gpu_removed && !popped.gpu_removed);

    page = 'c';                                 /* the CPU reuses the page */
    bounce = 'l';                               /* a GPU write after the last sync */
    nv_rs_rmapi_stop_dev_dma_syncs(&gpu);       /* a second call finds only stopped maps */
    nv_rs_dma_sync_range(&removed, &ctx, true);
    nv_rs_dma_sync_range(&removed, &ctx, false);
    nv_rs_dma_sync_range(&abandoned, &ctx, true);
    assert(page == 'c' && syncs == 2);          /* every map of the GPU, both directions */
    nv_rs_dma_sync_range(&bound, &ctx, true);
    assert(syncs == 3);                         /* the bound GPU's map still syncs */
    nv_rs_rmapi_dma_map_unmap_hw(&removed, 0);
    assert(page == 'c');                        /* the bounce buffer is not copied back */

    assert(!bound.gpu_removed && !nv_rs_rmapi_alloc_lock);
    return 0;
}
"""


def run():
    walk = [
        re.search(r"(?m)^struct nv_rs_dma_sg_walk \{[\s\S]*?\n\};\n", SOURCE).group(),
        function("static inline u64 nv_rs_rmapi_dma_sg_lead_bytes("),
        function("static inline bool nv_rs_dma_sg_walk_start("),
        function("static inline bool nv_rs_dma_sg_walk_next("),
    ]
    source = FIXTURE.replace("@WALK@", "\n".join(walk))
    for mark, signature in (
        ("@SYNC@", "static void nv_rs_dma_sync_range(struct nv_rs_rmapi_dma_map *dm,"),
        ("@STOP@", "void nv_rs_rmapi_stop_dev_dma_syncs(struct device *dev)"),
        ("@UNMAP@", "static void nv_rs_rmapi_dma_map_unmap_hw(struct nv_rs_rmapi_dma_map *dm,"),
    ):
        source = source.replace(mark, function(signature))
    build_and_run(source)


def build_and_run(source):
    with tempfile.TemporaryDirectory() as tmp:
        c, exe = Path(tmp) / "fixture.c", Path(tmp) / "fixture"
        c.write_text(source)
        subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-Wno-unused-but-set-variable", "-o", exe, c], check=True)
        subprocess.run([exe], check=True)


class RemovedGpuDmaSyncTest(unittest.TestCase):
    def test_removal_syncs_once_and_never_again(self):
        run()

    def test_both_removal_paths_stop_the_syncs_after_the_unmap(self):
        pci = (ROOT / "kernel-open/nvidia/pci_driver.c").read_text()
        self.assertRegex(pci, r"nv_rs_rmapi_unmap_pci_dma\(lease\);\n[^;]*;\n\s*\}\n\s*nv_rs_rmapi_stop_dev_dma_syncs\(&pdev->dev\);")
        self.assertRegex(SOURCE, r"nv_rs_rmapi_allocs_unmap_dev\(dev\);\n\s*nv_rs_rmapi_stop_dev_dma_syncs\(dev\);")


ALIAS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#define PAGE_SHIFT 12
#define PAGE_SIZE 4096UL
#define PAGE_MASK (~(PAGE_SIZE - 1))
#define cond_resched() ((void)0)
#define page_to_pfn(p) ((p)->pfn)
typedef uint64_t u64;
typedef uint32_t u32;
enum dma_data_direction { DMA_BIDIRECTIONAL };
struct page { unsigned long pfn; };
struct nv_rs_rmapi_alloc {
    bool external_dma; u64 count; struct page **pages; unsigned long min_pfn, max_pfn, *sorted_pfns; u64 sorted_pfn_count;
};
struct nv_rs_rmapi_dma_map {
    u32 gpu_id; bool coherent, abandoned, gpu_removed, sg_mapped, contiguous; u64 count, map_bytes, *encoded;
    u64 mapped_pages_count, mapped_pfn_gen, sorted_mapped_gen, sorted_mapped_count;
    unsigned long mapped_min_pfn, mapped_max_pfn, *sorted_mapped_pfns;
};
struct nv_rs_dma_sync_ctx { u64 offset; u64 length; u32 gpu_id; bool filter_gpu; enum dma_data_direction dir; };
static struct { struct nv_rs_rmapi_alloc *alloc; struct nv_rs_rmapi_dma_map *dm; } reg[2];
static struct nv_rs_rmapi_dma_map *synced;
static int syncs;
static bool nv_rs_dma_reg_has_any_needs_sync(void) { return true; }
static size_t nv_rs_dma_reg_slot_len(void) { return 2; }
static bool nv_rs_dma_reg_entry_at(size_t i, void **alloc, void **dev, void **dm, bool *needs_sync)
{ *alloc = reg[i].alloc; *dev = NULL; *dm = reg[i].dm; *needs_sync = true; return *dm != NULL; }
static bool nv_rs_pfn_in_sorted(const unsigned long *p, u64 n, unsigned long pfn)
{ (void)p; (void)n; (void)pfn; return true; }
static void nv_rs_rmapi_alloc_ensure_pfn_bounds(struct nv_rs_rmapi_alloc *a) { (void)a; }
static void nv_rs_dma_sync_range(struct nv_rs_rmapi_dma_map *dm, const struct nv_rs_dma_sync_ctx *c, bool for_device)
{ assert(c->offset == 8 && c->length == 8); (void)for_device; synced = dm; syncs++; }
@FUNCTION@
int main(void)
{
    struct page page = { 5 };
    struct page *pages[1] = { &page };
    u64 encoded[1] = { 0x1001 };
    struct nv_rs_rmapi_alloc old = { .count = 1, .pages = pages, .min_pfn = 5, .max_pfn = 5 }, user = old, peer = old;
    struct nv_rs_rmapi_dma_map left = { .gpu_id = 7, .count = 1, .encoded = encoded, .mapped_pages_count = 1,
                                        .mapped_min_pfn = 5, .mapped_max_pfn = 5 };
    struct nv_rs_rmapi_dma_map live = left;
    struct nv_rs_dma_sync_ctx direct = { .offset = 8, .length = 8 };

    for (int i = 0; i < 4; i++) {
        bool for_device = i & 1;

        left.abandoned = i < 2; left.gpu_removed = i >= 2;
        reg[0].alloc = &old; reg[0].dm = &left; reg[1].dm = NULL;
        syncs = 0;
        nv_rs_rmapi_sync_bounced_page_locked(&user, &direct, 8, 8, for_device);
        assert(syncs == 0);                     /* the map left behind is not synced */
        reg[1].alloc = &peer; reg[1].dm = &live;
        nv_rs_rmapi_sync_bounced_page_locked(&user, &direct, 8, 8, for_device);
        assert(syncs == 1 && synced == &live);  /* and does not hide the live one behind it */
    }
    return 0;
}
"""


class LeftBehindAliasTest(unittest.TestCase):
    def test_alias_scan_skips_maps_left_behind_and_finds_the_live_one(self):
        build_and_run(ALIAS.replace("@FUNCTION@", function("static void nv_rs_rmapi_sync_bounced_page_locked(struct nv_rs_rmapi_alloc *alloc,")))


UNCACHED = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
typedef uint64_t u64;
struct nv_rs_rmapi_alloc { bool kernel_uc; } uc = { true }, cached;
static bool nv_rs_rmapi_alloc_lock, bounced;
static void mutex_lock(bool *lock) { assert(!*lock); *lock = true; }
static void mutex_unlock(bool *lock) { assert(*lock); *lock = false; }
static struct nv_rs_rmapi_alloc *nv_rs_rmapi_alloc_find(u64 token)
{ assert(nv_rs_rmapi_alloc_lock); return token == 1 ? &uc : token == 2 ? &cached : NULL; }
static bool nv_rs_dma_reg_has_any_needs_sync(void) { assert(nv_rs_rmapi_alloc_lock); return bounced; }
@FUNCTION@
int main(void)
{
    assert(nv_rs_rmapi_os_pages_cpu_uncached(1));
    assert(!nv_rs_rmapi_os_pages_cpu_uncached(2) && !nv_rs_rmapi_os_pages_cpu_uncached(3));
    bounced = true;
    assert(!nv_rs_rmapi_os_pages_cpu_uncached(1) && !nv_rs_rmapi_alloc_lock);
    return 0;
}
"""


class CpuUncachedPagesTest(unittest.TestCase):
    def test_bounced_pages_are_not_cpu_uncached(self):
        build_and_run(UNCACHED.replace("@FUNCTION@", function("bool nv_rs_rmapi_os_pages_cpu_uncached(u64 token)")))


# Only an abandoned bounced map aliases the page: the sync count is 0, the alias count is not.
ABANDONED_ALIAS = r"""
/* Each test uses only some stubs; clang warns on unused static inline under -Wall -Werror. */
#pragma GCC diagnostic ignored "-Wunused-function"
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
typedef uint64_t u64;
typedef uint32_t u32;
#define U64_MAX UINT64_MAX
#define PAGE_SHIFT 12
#define NV_RS_DMA_SCAN_BUDGET 64
#define NV_RS_STATUS_NOT_SUPPORTED 0x56u
#define NV_RS_STATUS_NO_MEMORY 0x51u
struct nv_rs_rmapi_alloc { bool external_dma; u64 count; } live = { .count = 1 }, gone = { .count = 1 };
struct nv_rs_rmapi_dma_map { bool needs_sync, abandoned, sg_mapped, contiguous; u64 map_bytes, mapped_pages_count; }
    left = { .needs_sync = true, .abandoned = true };
struct nv_rs_dma_peer { struct nv_rs_rmapi_alloc *alloc; struct nv_rs_rmapi_dma_map *dm; };
struct nv_rs_dma_peer_set { struct nv_rs_dma_peer *peers; size_t count; bool walk_ledger; };
static int scans;
static inline bool nv_rs_dma_reg_has_any_needs_sync(void) { return false; }
static inline bool nv_rs_dma_reg_has_alias_needs_sync(void) { return true; }
static inline bool nv_rs_dma_reg_can_admit(void *a, void *x, bool s) { (void)a; (void)x; (void)s; return true; }
static inline size_t nv_rs_dma_reg_slot_len(void) { return 1; }
static inline bool nv_rs_dma_reg_entry_at(size_t i, void **alloc, void **dev, void **dm, bool *needs_sync)
{ assert(i == 0); *alloc = &gone; *dev = NULL; *dm = &left; *needs_sync = true; return true; }
static inline int nv_rs_rmapi_range_overlaps_dma_map_checked(struct nv_rs_rmapi_alloc *a, u64 s, u64 n,
    void *oa, void *odm, size_t *b)
{ (void)a; (void)s; (void)n; (void)b; assert(oa == &gone && odm == &left); scans++; return 1; }
static inline int nv_rs_rmapi_unmapped_alias_overlaps_locked(struct nv_rs_rmapi_alloc *a, u64 s, u64 e, void *dm,
    size_t *b)
{ (void)a; (void)s; (void)e; (void)dm; (void)b; assert(false); return 0; }
static inline int nv_rs_rmapi_dma_map_overlaps_dma_map(void *a, void *x, void *oa, void *odm)
{ (void)a; (void)x; (void)oa; (void)odm; assert(false); return 0; }
static inline int nv_rs_rmapi_has_atomic_pin_locked(void *a, u64 s, u64 n) { (void)a; (void)s; (void)n; return 0; }
static inline int nv_rs_rmapi_dma_map_has_atomic_pin_locked(void *a, void *dm) { (void)a; (void)dm; return 0; }
static inline int nv_rs_rmapi_candidate_has_dup_pfns_locked(void *a, void *dm, bool c, u64 s, u64 n, size_t *b)
{ (void)a; (void)dm; (void)c; (void)s; (void)n; (void)b; return 0; }
static inline bool nv_rs_dma_peer_set_collect_locked(void *set, void *dm, bool s)
{ (void)set; (void)dm; (void)s; assert(false); return false; }
static inline bool nv_rs_dma_scan_step(size_t *b) { (void)b; return true; }
@FUNCTION@
int main(void)
{
    size_t budget = 64;
    @CALL@
    assert(scans == 1);
    return 0;
}
"""


class AbandonedAliasGateTest(unittest.TestCase):
    """The alias checks still see an abandoned bounced map once nothing can sync it."""

    def test_bounced_alias_check_finds_an_abandoned_map(self):
        fn = function("static int nv_rs_rmapi_has_bounced_alias_locked(struct nv_rs_rmapi_alloc *alloc,")
        call = "(void)budget; assert(nv_rs_rmapi_has_bounced_alias_locked(&live, 0, 8) == 1);"
        build_and_run(ABANDONED_ALIAS.replace("@FUNCTION@", fn).replace("@CALL@", call))

    def test_coherent_admission_is_refused_over_an_abandoned_map(self):
        fn = function("static u32 nv_rs_rmapi_dma_can_admit_range_peers_locked(struct nv_rs_rmapi_alloc *alloc,")
        call = ("assert(nv_rs_rmapi_dma_can_admit_range_peers_locked(&live, NULL, 0, 1, false, NULL, &budget)"
                " == NV_RS_STATUS_NOT_SUPPORTED);")
        build_and_run(ABANDONED_ALIAS.replace("@FUNCTION@", fn).replace("@CALL@", call))


if __name__ == "__main__":
    unittest.main()
