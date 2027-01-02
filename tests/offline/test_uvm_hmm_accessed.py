"""The accessed-by mappings of pageable memory and the unmap of a new preferred GPU's remote pages.

The uvm_node.c functions run on the host against a fixture with two GPUs, each with its own blocks over the same memory:

- after a UVM_MIGRATE to the CPU every accessed-by GPU is mapped to the pages no GPU mapped before it: the first one's
  new mappings do not keep the second from getting its own (stock fills caller_page_mask once, uvm_migrate.c:105-127);
- the walk stops at the end of a VMA, also inside a block, and maps nothing in one HMM does not take;
- a page that a range owns by then is left out, and a GPU whose tree went gets nothing more;
- a page whose DMA mapping fails is not written to the page table: address 0 would be taken for an address;
- nv_rs_uvm_hmm_unmap_remote reports a retirement that was not confirmed, and still tries the other blocks.
"""

import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "kernel-open/nvidia/uvm_node.c"


def definition(source, pattern, name):
    match = re.search(pattern, source)
    if match is None:
        raise AssertionError(f"{name} not found in {SOURCE}")
    return match.group()


def function(source, name):
    return definition(source, rf"(?m)^static (?:bool|int|u64|void) {name}\([^{{;]*\)\n\{{[\s\S]*?\n\}}", name)


def structure(source, name):
    return definition(source, rf"(?m)^struct {name} \{{[\s\S]*?\n\}};", name)


def define(source, name):
    return definition(source, rf"(?m)^#define {name} .*$", name)


FIXTURE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint32_t u32;
typedef uint64_t u64;
#define PAGE_SHIFT 12
#define PAGE_SIZE (1ull << PAGE_SHIFT)
#define PAGE_MASK (~(PAGE_SIZE - 1))
#define GFP_KERNEL_ACCOUNT 0
#define READ_ONCE(x) (x)
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
#define max_t(type, a, b) ((type)(a) > (type)(b) ? (type)(a) : (type)(b))
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define list_for_each_entry(pos, head, member)                                                                       \
    for (pos = container_of((head)->next, __typeof__(*pos), member); &pos->member != (head);                         \
         pos = container_of(pos->member.next, __typeof__(*pos), member))
struct list_head { struct list_head *next, *prev; };

#define DECLARE_BITMAP(name, bits) unsigned long name[(bits) / 64]
static bool test_bit(u64 i, const unsigned long *map) { return map[i / 64] >> (i % 64) & 1; }
static void set_bit(u64 i, unsigned long *map) { map[i / 64] |= 1ul << (i % 64); }
static void clear_bit(u64 i, unsigned long *map) { map[i / 64] &= ~(1ul << (i % 64)); }
static void bitmap_zero(unsigned long *map, unsigned bits) { memset(map, 0, bits / 8); }
static void bitmap_fill(unsigned long *map, unsigned bits) { memset(map, 0xff, bits / 8); }
static bool bitmap_empty(const unsigned long *map, unsigned bits)
{
    for (unsigned i = 0; i < bits / 64; i++) {
        if (map[i])
            return false;
    }
    return true;
}
static void bitmap_andnot(unsigned long *to, const unsigned long *a, const unsigned long *b, unsigned bits)
{
    for (unsigned i = 0; i < bits / 64; i++)
        to[i] = a[i] & ~b[i];
}

struct mm_struct { int unused; };
struct nv_rs_hmm_notifier;
struct nv_rs_hmm_devmem;
struct nv_rs_hmm_migration;
typedef struct { int unused; } spinlock_t;
struct nv_rs_uvm_handle {
    void *state;
    bool mm_alive;
    struct list_head hmm_blocks;
    spinlock_t policy_lock;
    void *policy;
};

/* the locks: the RM API node lock, then nv_rs_uvm_lock, then nv_rs_hmm_lock */
static bool node_locked, uvm_locked, hmm_locked;
struct mutex { int unused; };
static struct mutex nv_rs_uvm_lock, nv_rs_uvm_hmm_block_mutex;
static void mutex_lock(struct mutex *m)
{
    assert(!uvm_locked && !hmm_locked);
    if (m == &nv_rs_uvm_lock)
        uvm_locked = true;
}
static void mutex_unlock(struct mutex *m)
{
    assert(!hmm_locked);
    if (m == &nv_rs_uvm_lock) {
        assert(uvm_locked);
        uvm_locked = false;
    }
}
static int nv_rs_uvm_lock_with_node(bool interruptible)
{
    assert(!interruptible && !node_locked);
    node_locked = true;
    mutex_lock(&nv_rs_uvm_lock);
    return 0;
}
static void nv_rs_rmapi_node_unlock(void) { assert(node_locked && !uvm_locked); node_locked = false; }
static void nv_rs_hmm_lock(void) { assert(uvm_locked && !hmm_locked); hmm_locked = true; }
static void nv_rs_hmm_unlock(void) { assert(hmm_locked); hmm_locked = false; }
static void spin_lock(spinlock_t *l) { (void)l; }
static void spin_unlock(spinlock_t *l) { (void)l; }
static void mmap_read_lock(struct mm_struct *mm) { (void)mm; assert(!node_locked && !uvm_locked); }
static void mmap_read_unlock(struct mm_struct *mm) { (void)mm; }
static void cond_resched(void) { }
static void *kvmalloc(size_t size, int flags) { (void)flags; return malloc(size); }
static void kvfree(void *p) { free(p); }
static void *current;
static bool fatal_signal_pending(void *task) { (void)task; return false; }
static bool nv_rs_gate_closing(void) { return false; }
"""

MOCKS = r"""
/* the memory: one VMA, or two around the page `hole`, which HMM does not take; page n has the hmm pfn PFN + n and the
 * dma address DMA + n pages */
#define VMA_START 0x40000000ull
#define VMA_END 0x40800000ull
#define PFN 0x1000ull
#define DMA 0x900000000ull
static u64 page_of(u64 addr) { return (addr - VMA_START) >> PAGE_SHIFT; }
static u64 hole = ~0ull;

static u64 policy_entry[3];
static size_t nv_rs_uvm_hmm_policy_accessed(const void *table, u64 base, u64 length, u64 (*out)[3], size_t cap)
{
    (void)base; (void)length;
    assert(table && cap);
    memcpy(out[0], policy_entry, sizeof(policy_entry));
    return 1;
}
/* GPU minor n has the GPU ID 100 + n */
static u32 nv_rs_uvm_hmm_policy_gpu(u32 processor) { assert(node_locked); return 100 + processor - 2; }
static bool nv_rs_uvm_hmm_policy_target(void *file, u32 gpu_id, u64 *va_space, u64 *tree_gen)
{
    (void)file;
    *va_space = gpu_id;
    *tree_gen = 1;
    return true;
}
static int nv_rs_hmm_vma_check(struct mm_struct *mm, u64 addr, u64 *vm_start, u64 *vm_end, bool *writable,
                               bool *io_pfnmap)
{
    (void)mm;
    *vm_start = hole != ~0ull && page_of(addr) > hole ? VMA_START + (hole + 1) * PAGE_SIZE : VMA_START;
    *vm_end = hole != ~0ull && page_of(addr) < hole ? VMA_START + hole * PAGE_SIZE : VMA_END;
    *writable = true;
    *io_pfnmap = false;
    return addr >= VMA_START && addr < VMA_END && page_of(addr) != hole ? 0 : -EFAULT;
}

static struct nv_rs_uvm_handle handle;
static struct mm_struct mm;
/* by GPU minor and 2 MiB */
static struct nv_rs_hmm_block blocks[2][4];
static struct nv_rs_hmm_block *nv_rs_uvm_hmm_block(struct nv_rs_uvm_handle *va, struct mm_struct *m, u32 gpu_id,
                                                   u64 va_space, u64 addr, u64 vm_start, u64 vm_end)
{
    (void)va; (void)va_space; (void)vm_start; (void)vm_end;
    assert(m == &mm);
    return &blocks[gpu_id - 100][(addr - VMA_START) / NV_RS_HMM_BLOCK_SIZE];
}
static int nv_rs_hmm_range_snapshot(struct nv_rs_hmm_notifier *notifier, u64 start, u64 npages, u64 *pfns,
                                    unsigned long *seq)
{
    (void)notifier;
    assert(hole < page_of(start) || hole >= page_of(start) + npages);
    for (u64 i = 0; i < npages; i++)
        pfns[i] = PFN + page_of(start) + i;
    *seq = 1;
    return 0;
}
static bool nv_rs_hmm_pfn_present(u64 pfn) { return pfn != 0; }
static bool nv_rs_hmm_pfn_writable(u64 pfn) { (void)pfn; return true; }
static bool nv_rs_hmm_read_retry(struct nv_rs_hmm_notifier *notifier, unsigned long seq)
{
    (void)notifier; (void)seq;
    assert(hmm_locked);
    return false;
}
static bool nv_rs_uvm_hmm_cpu_known(struct nv_rs_uvm_handle *va, u64 addr) { (void)va; (void)addr; abort(); }
/* a range owns the page `owned`; the trees are gone from the page `gone` on */
static u64 owned = ~0ull, gone = ~0ull;
static u32 nv_rs_uvm_hmm_migrated_check(void *file, u32 gpu_id, u64 va_space, u64 tree_gen, u64 address)
{
    (void)file; (void)gpu_id; (void)va_space; (void)tree_gen;
    assert(uvm_locked && !hmm_locked);
    if (page_of(address) >= gone)
        return NV_RS_HMM_TARGET_GONE;
    return page_of(address) == owned ? NV_RS_HMM_TARGET_NOT_PAGEABLE : NV_RS_HMM_TARGET_LIVE;
}
static void nv_rs_uvm_hmm_migrated_prepare(void *file, u32 gpu_id, u64 va_space, u64 tree_gen, u64 address)
{
    (void)file; (void)gpu_id; (void)va_space; (void)tree_gen; (void)address;
}
static u32 nv_rs_uvm_hmm_resolved(u32 gpu_id, u64 va_space, u64 address, bool write, u64 dma, bool video,
                                  bool writable, bool requeue, bool page_ok, struct nv_rs_hmm_pte_slot *slot)
{
    (void)gpu_id; (void)va_space; (void)address; (void)write; (void)dma; (void)video; (void)writable; (void)requeue;
    (void)page_ok; (void)slot;
    abort(); /* there is no fault to answer */
}

static u64 unmappable = ~0ull;
static unsigned maps, dma_unmaps;
static u64 nv_rs_hmm_dma_map(u32 gpu_id, u64 pfn, void **dev)
{
    (void)gpu_id;
    *dev = &unmappable;
    return pfn - PFN == unmappable ? 0 : DMA + ((pfn - PFN) << PAGE_SHIFT);
}
static void nv_rs_hmm_dma_unmap(void *dev, u64 dma) { (void)dev; (void)dma; dma_unmaps++; }
static u32 nv_rs_uvm_hmm_migrated_map(void *file, u32 gpu_id, u64 va_space, u64 tree_gen, u64 address, u64 vid,
                                      bool video, bool writable, struct nv_rs_hmm_pte_slot *slot)
{
    (void)file; (void)tree_gen; (void)writable; (void)slot;
    assert(hmm_locked && !video && va_space == gpu_id && page_of(address) != owned);
    assert(vid == DMA + (page_of(address) << PAGE_SHIFT));
    maps++;
    return NV_RS_HMM_MAPPED;
}
static bool nv_rs_uvm_hmm_tlb_invalidate(u32 gpu_id) { (void)gpu_id; abort(); }
static void nv_rs_uvm_hmm_stale_drop(struct nv_rs_hmm_block *block, u64 i) { (void)block; (void)i; }
static void nv_rs_uvm_hmm_page_replaced(struct nv_rs_hmm_block *block, u64 i, u64 dma, u64 pfn)
{
    (void)block; (void)i; (void)dma; (void)pfn;
    abort();
}

/* the remote unmap: a retirement is confirmed unless the block is `unconfirmed` */
static const struct nv_rs_hmm_block *unconfirmed;
static unsigned retires, retired_pages;
static bool nv_rs_uvm_hmm_retire_mask(struct nv_rs_hmm_block *block, u64 first, u64 last, const unsigned long *only)
{
    assert(node_locked && hmm_locked);
    retires++;
    for (u64 i = first; i <= last; i++)
        retired_pages += test_bit(i, only);
    return block != unconfirmed;
}
"""

CHECKS = r"""
static void reset(void)
{
    struct list_head *at = &handle.hmm_blocks;

    memset(blocks, 0, sizeof(blocks));
    for (unsigned g = 0; g < 2; g++) {
        for (unsigned n = 0; n < 4; n++) {
            struct nv_rs_hmm_block *b = &blocks[g][n];

            b->mm = &mm;
            b->gpu_id = 100 + g;
            b->start = VMA_START + n * NV_RS_HMM_BLOCK_SIZE;
            b->end = b->start + NV_RS_HMM_BLOCK_SIZE;
            at->next = &b->link;
            b->link.prev = at;
            at = &b->link;
        }
    }
    at->next = &handle.hmm_blocks;
    handle.hmm_blocks.prev = at;
    handle.mm_alive = true;
    handle.policy = &handle;
    unmappable = hole = owned = gone = ~0ull;
    maps = dma_unmaps = retires = retired_pages = 0;
}

static bool mapped(unsigned gpu, u64 page)
{
    return test_bit(page % NV_RS_HMM_BLOCK_PAGES, blocks[gpu][page / NV_RS_HMM_BLOCK_PAGES].mapped);
}

static void migrated(u64 first, u64 pages)
{
    policy_entry[0] = VMA_START + first * PAGE_SIZE;
    policy_entry[1] = policy_entry[0] + pages * PAGE_SIZE - 1;
    policy_entry[2] = 3; /* GPUs 0 and 1 */
    assert(nv_rs_uvm_hmm_migrated_accessed(&handle, &mm, policy_entry[0], pages * PAGE_SIZE) == 0);
    assert(!node_locked && !uvm_locked && !hmm_locked);
}

int main(void)
{
    u64 ranges[1][2];

    /* both GPUs get every page, over two blocks; a page that GPU 1 mapped before is mapped for neither */
    reset();
    set_bit(513 % NV_RS_HMM_BLOCK_PAGES, blocks[1][1].mapped);
    migrated(510, 5);
    for (u64 p = 509; p < 516; p++) {
        bool in = p >= 510 && p < 515 && p != 513;

        assert(mapped(0, p) == in);
        assert(mapped(1, p) == (in || p == 513));
    }
    assert(maps == 8 && !dma_unmaps);

    /* a page with no dma address is left unmapped, the others are not */
    reset();
    unmappable = 2;
    migrated(1, 3);
    for (unsigned g = 0; g < 2; g++)
        assert(mapped(g, 1) && !mapped(g, 2) && mapped(g, 3) && !blocks[g][0].dma[2] && !blocks[g][0].pfn[2]);
    assert(maps == 4 && !dma_unmaps);

    /* two VMAs in one block: each is walked for itself, and what lies between them is left out */
    reset();
    hole = 3;
    migrated(1, 5);
    for (unsigned g = 0; g < 2; g++) {
        for (u64 p = 0; p < 7; p++)
            assert(mapped(g, p) == (p >= 1 && p < 6 && p != hole));
    }
    assert(maps == 8);

    /* a page that a range owns by now is not touched, whether it is the first of the walk or not */
    for (u64 at = 1; at < 4; at++) {
        reset();
        owned = at;
        migrated(1, 3);
        for (unsigned g = 0; g < 2; g++) {
            for (u64 p = 1; p < 4; p++)
                assert(mapped(g, p) == (p != at) && test_bit(p, blocks[g][0].cpu_resident) == (p != at));
        }
        assert(maps == 4);
    }

    /* the trees went: the block where that shows gets nothing, its earlier pages neither */
    reset();
    gone = 513;
    migrated(510, 5);
    for (unsigned g = 0; g < 2; g++)
        assert(mapped(g, 510) && mapped(g, 511) && !mapped(g, 512) && !mapped(g, 513) && !mapped(g, 514));
    assert(maps == 4);

    /* the remote unmap of GPU 1: its pages with a dma address, in every block; an unconfirmed one is reported */
    reset();
    migrated(510, 4);
    set_bit(5, blocks[1][0].mapped); /* a page in its video memory */
    ranges[0][0] = VMA_START;
    ranges[0][1] = VMA_END - 1;
    assert(nv_rs_uvm_hmm_unmap_remote(&handle, &mm, 3, (const u64 (*)[2])ranges, 1));
    assert(retires == 2 && retired_pages == 4);
    for (unsigned n = 0; n < 2; n++) {
        retires = 0;
        unconfirmed = &blocks[1][n];
        assert(!nv_rs_uvm_hmm_unmap_remote(&handle, &mm, 3, (const u64 (*)[2])ranges, 1));
        assert(retires == 2);
    }
    /* nothing of the range is mapped: nothing to confirm */
    ranges[0][0] = VMA_START + 600 * PAGE_SIZE;
    assert(nv_rs_uvm_hmm_unmap_remote(&handle, &mm, 3, (const u64 (*)[2])ranges, 1));
    assert(!node_locked && !uvm_locked && !hmm_locked);
    puts("ok");
    return 0;
}
"""

DEFINES = (
    "NV_RS_HMM_BLOCK_SIZE",
    "NV_RS_HMM_BLOCK_PAGES",
    "NV_RS_HMM_NOT_MAPPED",
    "NV_RS_HMM_MAPPED",
    "NV_RS_HMM_WRITTEN",
    "NV_RS_HMM_NO_PTE",
    "NV_RS_HMM_TARGET_LIVE",
    "NV_RS_HMM_TARGET_NOT_PAGEABLE",
    "NV_RS_HMM_TARGET_GONE",
    "NV_RS_HMM_TARGET_WITHDRAWN",
    "NV_RS_HMM_POLICY_SPANS",
    "NV_RS_HMM_ACCESSED_KNOWN",
    "NV_RS_HMM_ACCESSED_FIRST",
    "NV_RS_HMM_ACCESSED_MIGRATED",
    "NV_RS_UVM_HMM_MIGRATE_TRIES",
)
STRUCTURES = ("nv_rs_hmm_pte_slot", "nv_rs_hmm_block", "nv_rs_uvm_deferred", "nv_rs_uvm_hmm_accessed")
FUNCTIONS = (
    "nv_rs_uvm_hmm_unanswered",
    "nv_rs_uvm_hmm_map",
    "nv_rs_uvm_hmm_unmapped_pages",
    "nv_rs_uvm_hmm_accessed_stop",
    "nv_rs_uvm_hmm_accessed_block",
    "nv_rs_uvm_hmm_map_accessed",
    "nv_rs_uvm_hmm_migrated_accessed",
    "nv_rs_uvm_hmm_unmap_remote",
)


class UvmHmmAccessed(unittest.TestCase):
    def test_every_accessed_by_gpu_is_mapped(self):
        source = SOURCE.read_text()
        parts = [FIXTURE]
        parts += [define(source, name) for name in DEFINES]
        parts += [structure(source, name) for name in STRUCTURES]
        parts.append(MOCKS)
        parts += [function(source, name) for name in FUNCTIONS]
        parts.append(CHECKS)
        with tempfile.TemporaryDirectory() as directory:
            program = Path(directory) / "accessed.c"
            binary = Path(directory) / "accessed"
            program.write_text("\n".join(parts))
            subprocess.run(
                [os.environ.get("CC", "cc"), "-std=gnu11", "-O1", "-Wall", "-Wextra", "-Werror",
                 str(program), "-o", str(binary)],
                check=True,
            )
            result = subprocess.run([str(binary)], capture_output=True, text=True, timeout=30, check=False)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout, "ok\n")


if __name__ == "__main__":
    unittest.main()
