"""A DMA map can stay registered after its GPU is removed (abandoned pages, or a native GPU whose stop is not confirmed).
The removal copies back what the GPU wrote so far, then DMA syncs stop, and the map left behind is not copied back over the
page. Compiles the real
functions of rmapi_node.c against a small host fixture with a one-page bounce buffer."""

from pathlib import Path
import re
import subprocess
import tempfile
import unittest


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
struct scatterlist { int unused; };
struct sg_table { int unused; };
#define for_each_sgtable_dma_sg(sgt, sg, i) for ((i) = 0, (sg) = NULL; 0;)
#define sg_dma_len(sg) 0
#define sg_dma_address(sg) 0
struct nv_rs_rmapi_dma_map {
    struct device *dev; u32 gpu_id; bool contiguous; u64 count; struct sg_table sgt; bool sg_mapped;
    u64 map_bytes; bool coherent; bool abandoned; bool gpu_removed; bool needs_sync; u64 *encoded;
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
    source = FIXTURE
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
        subprocess.run(["cc", "-std=gnu11", "-Wall", "-Werror", "-Wno-unused-but-set-variable", "-o", exe, c], check=True)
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


if __name__ == "__main__":
    unittest.main()
