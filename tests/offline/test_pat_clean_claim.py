"""Exercise the production PAT clean-only pool helpers with a host fixture.

The fixture extracts the real `nv_rs_ho_pool_*` functions from rmapi_node.c and
models only the lock, list, atomic and allocation primitives they use. Reclaim
accounting and credit helpers are no-ops because they do not change which pages
are reusable.
"""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]

EXTRACTED = (
    "static inline u64 nv_rs_ho_pool_total_pages(",
    "static inline u64 nv_rs_ho_pool_ready_pages_locked(",
    "static inline u64 nv_rs_ho_pool_cap_pages(",
    "static bool nv_rs_ho_pool_enabled(",
    "static bool nv_rs_ho_pool_can_reuse(",
    "static struct nv_rs_ho_chunk *nv_rs_ho_pool_scrub_take(",
    "static bool nv_rs_ho_pool_scrub_finish(",
    "static bool nv_rs_ho_pool_try_push_chunk(",
    "static u64 nv_rs_ho_pool_pop_pages(",
)

FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>
typedef unsigned long long u64;
typedef long long s64;
typedef unsigned int u32;
typedef unsigned char u8;
typedef int spinlock_t;
#define PAGE_SHIFT 12
#define NV_RS_HO_MAX_ORDER 9U
#define NV_RS_HO_MAX_NUM_ORDERS 5U
#define LIST_HEAD(name) struct list_head name = { &(name), &(name) }
#define GFP_KERNEL 0U
#define __GFP_NOWARN 0U
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))
#define max_t(t, a, b) ((t)(a) > (t)(b) ? (t)(a) : (t)(b))
#define spin_lock(p) ((void)(p))
#define spin_unlock(p) ((void)(p))
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
#define smp_load_acquire(p) (*(p))
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = list_entry((head)->next, __typeof__(*pos), member); \
         &pos->member != (head) && (n = list_entry(pos->member.next, __typeof__(*pos), member), 1); \
         pos = n)

struct list_head { struct list_head *next, *prev; };
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }
static inline int list_empty(const struct list_head *h) { return h->next == h; }
static inline void list_add(struct list_head *n, struct list_head *h)
{
    n->next = h->next;
    n->prev = h;
    h->next->prev = n;
    h->next = n;
}
static inline void list_del(struct list_head *e)
{
    e->prev->next = e->next;
    e->next->prev = e->prev;
}
static inline void list_del_init(struct list_head *e)
{
    list_del(e);
    INIT_LIST_HEAD(e);
}
static inline void list_move_tail(struct list_head *e, struct list_head *h)
{
    list_del(e);
    list_add(e, h->prev);
}

typedef struct { long long counter; } atomic64_t;
typedef struct { int counter; } atomic_t;
static inline long long atomic64_read(const atomic64_t *a) { return a->counter; }
static inline void atomic64_add(long long v, atomic64_t *a) { a->counter += v; }
static inline void atomic64_sub(long long v, atomic64_t *a) { a->counter -= v; }
static inline int atomic_read(const atomic_t *a) { return a->counter; }

static inline void *kmalloc(size_t n, unsigned int flags) { (void)flags; return malloc(n); }
static inline void kfree(void *p) { free(p); }

struct page { int id; };
enum nv_rs_pool_kind { NV_RS_POOL_NONE = 0, NV_RS_POOL_WB = 1, NV_RS_POOL_PAT = 2, NV_RS_POOL_WB_HO = 3 };
enum nv_rs_ho_pop_mode { NV_RS_HO_POP_ANY, NV_RS_HO_POP_FRESH_O9_NEXT, NV_RS_HO_POP_IF_UNCLAIMED };
struct nv_rs_ho_pool_cfg {
    const char *name;
    const char *label;
    enum nv_rs_pool_kind kind;
    unsigned int min_order;
    unsigned int max_order;
    unsigned int num_orders;
    u64 (*cap_mb_fn)(void);
    bool is_wc;
    bool clean_only;
};
struct nv_rs_ho_chunk {
    struct list_head node;
    struct page *head;
    u32 nr_pages;
    u8 order_idx;
    bool dirty;
};
/* Mirrors the fields of `struct nv_rs_ho_pool` that the extracted functions use. */
struct nv_rs_ho_pool {
    const struct nv_rs_ho_pool_cfg *cfg;
    spinlock_t lock;
    struct list_head clean_list[NV_RS_HO_MAX_NUM_ORDERS];
    struct list_head dirty_list[NV_RS_HO_MAX_NUM_ORDERS];
    u64 order_pages[NV_RS_HO_MAX_NUM_ORDERS];
    u64 pages;
    u64 in_scrub_pages;
    u64 clean_by_order[NV_RS_HO_MAX_NUM_ORDERS];
    u64 clean_pages;
    u64 scrubbed_pages;
    u64 reused_pages;
    atomic64_t total;
    atomic64_t in_scrub_total;
    atomic64_t pending_free_total;
    atomic_t stopping;
    atomic_t cap_trim_pending;
    bool inited;
};

static int nv_rs_rmapi_alloc_lock;
static u64 nv_rs_pool_claims[4];
static inline bool nv_rs_pat_wc_supported(void) { return true; }
static inline void nv_rs_pool_sync_credit_locked(enum nv_rs_pool_kind kind, u64 avail_after)
{
    (void)kind;
    (void)avail_after;
}
static inline void nv_rs_ho_pool_mod_reclaimable(struct nv_rs_ho_pool *pool, struct page *head, long delta_pages)
{
    (void)pool;
    (void)head;
    (void)delta_pages;
}
static void nv_rs_ho_pool_maybe_trim_cap(struct nv_rs_ho_pool *pool) { (void)pool; }
static bool nv_rs_ho_pool_scrub_chunk(struct nv_rs_ho_pool *pool, struct nv_rs_ho_chunk *chunk, bool check_stop)
{
    (void)pool;
    (void)chunk;
    (void)check_stop;
    return true;
}
static u64 nv_rs_ho_chunk_free_list(struct nv_rs_ho_pool *pool, struct list_head *free_list)
{
    (void)pool;
    (void)free_list;
    return 0;
}

/*EXTRACTED*/

static void pool_init(struct nv_rs_ho_pool *p, const struct nv_rs_ho_pool_cfg *cfg)
{
    unsigned int oi;

    memset(p, 0, sizeof(*p));
    p->cfg = cfg;
    for (oi = 0; oi < cfg->num_orders; oi++) {
        INIT_LIST_HEAD(&p->clean_list[oi]);
        INIT_LIST_HEAD(&p->dirty_list[oi]);
    }
    p->inited = true;
}

static u64 cap_mb(void) { return 160; }
static const struct nv_rs_ho_pool_cfg pat_cfg = {
    "nv-rs-pat-pool", "PAT", NV_RS_POOL_PAT, 5, 9, 5, cap_mb, true, true,
};
static const struct nv_rs_ho_pool_cfg wb_cfg = {
    "nv-rs-wb-ho-pool", "WB high-order", NV_RS_POOL_WB_HO, 5, 9, 5, cap_mb, false, false,
};

int main(void)
{
    static struct page pages[64];
    struct page *out[64];
    struct nv_rs_ho_pool pat, wb;
    struct nv_rs_ho_chunk *chunk;
    u64 local_claim = 0, got;
    unsigned int k;

    pool_init(&pat, &pat_cfg);

    /* A dirty push counts toward the total but offers nothing to reserve or pop. */
    assert(nv_rs_ho_pool_try_push_chunk(&pat, 0, &pages[0], 32));
    assert(nv_rs_ho_pool_total_pages(&pat) == 32);
    assert(pat.pages == 32 && pat.clean_pages == 0);
    assert(!nv_rs_ho_pool_can_reuse(&pat, 32, 0));
    got = nv_rs_ho_pool_pop_pages(&pat, out, 32, 5, 9, NV_RS_HO_POP_ANY, NV_RS_POOL_NONE, &local_claim);
    assert(got == 0);
    assert(nv_rs_ho_pool_total_pages(&pat) == 32);

    /* In-flight scrubbing is not reservable either. */
    chunk = nv_rs_ho_pool_scrub_take(&pat);
    assert(chunk != NULL);
    assert(pat.in_scrub_pages == 32);
    assert(!nv_rs_ho_pool_can_reuse(&pat, 32, 0));

    /* Scrub completion publishes the chunk as clean and reservable. */
    assert(nv_rs_ho_pool_scrub_finish(&pat, chunk, true));
    assert(pat.clean_pages == 32 && pat.scrubbed_pages == 32 && pat.in_scrub_pages == 0);
    assert(nv_rs_ho_pool_can_reuse(&pat, 32, 0));

    /* Pop returns the scrubbed pages and leaves nothing behind. */
    got = nv_rs_ho_pool_pop_pages(&pat, out, 32, 5, 9, NV_RS_HO_POP_ANY, NV_RS_POOL_NONE, &local_claim);
    assert(got == 32);
    for (k = 0; k < 32; k++)
        assert(out[k] == &pages[k]);
    assert(pat.clean_pages == 0 && pat.reused_pages == 32);
    assert(nv_rs_ho_pool_total_pages(&pat) == 0);
    assert(!nv_rs_ho_pool_can_reuse(&pat, 32, 0));

    /* A non-clean-only pool still reserves its dirty chunks. */
    pool_init(&wb, &wb_cfg);
    assert(nv_rs_ho_pool_try_push_chunk(&wb, 0, &pages[32], 32));
    assert(nv_rs_ho_pool_can_reuse(&wb, 32, 0));
    return 0;
}
"""


class RegressionTest(unittest.TestCase):
    def test_pat_clean_claim(self):
        source = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text()
        functions = []
        for signature in EXTRACTED:
            start = source.index(signature)
            end = source.index("\n}\n", start) + len("\n}\n")
            functions.append(source[start:end])
        fixture = FIXTURE.replace("/*EXTRACTED*/", "\n".join(functions))
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "probe"
            subprocess.run(
                [os.environ.get("CC", "cc"), "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input=fixture, text=True, check=True,
            )
            subprocess.run([exe], check=True)


if __name__ == "__main__":
    unittest.main()
