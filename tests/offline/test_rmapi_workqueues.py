import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


def call_pattern(api, arg=None):
    """A C call of api, with optional whitespace before "(" and around a single argument."""
    if arg is None:
        return rf"\b{api}\s*\("
    return rf"\b{api}\s*\(\s*{arg}\s*\)"


def function(file, name):
    source = (ROOT / "kernel-open/nvidia" / file).read_text()
    return re.search(rf"(?m)^(?:static )?(?:void|int) {name}\([^;]*?\)\n\{{[\s\S]*?\n\}}", source).group()


FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>

#include <stdint.h>

typedef uint32_t u32;
typedef uint64_t u64;

struct device { bool tree_backing, cpu_dma, rmapi_dma; };
struct pci_dev { struct device dev; };
struct nv_rs_pci {
    struct device dev;
    struct pci_dev *pdev;
    unsigned refs;
    bool access, gsp_dma_retained;
    u64 gsp_dma_retire_seq;
};
struct work_struct { int unused; };
struct delayed_work { struct work_struct work; };

#define WRITE_ONCE(x, v) ((x) = (v))
#define dev_warn(...) ((void)0)
#define DECLARE_DELAYED_WORK(name, fn) struct delayed_work name
#define DEFINE_SPINLOCK(name) bool name
#define spin_lock_irqsave(lock, flags) do { (flags) = 0; assert(!*(lock)); *(lock) = true; } while (0)
#define spin_unlock_irqrestore(lock, flags) do { (void)(flags); assert(*(lock)); *(lock) = false; } while (0)
#define msecs_to_jiffies(ms) (ms)
#define atomic_read(x) (*(x))
#define wait_event(q, condition) assert(condition)

static bool drained, timer_pending, nv_rs_uvm_lock;
static struct pci_dev pdev_stub;
static struct nv_rs_pci pci;
static unsigned callback_delay, pending_owners;
static void *cleanup_queue = (void *)1;

static void flush_workqueue(void *queue) { assert(queue); }
static u32 nv_rs_pci_gpu_id(struct nv_rs_pci *lease) { assert(lease == &pci); return 7; }
static void mutex_lock(bool *lock) { assert(!*lock); *lock = true; }
static void mutex_unlock(bool *lock) { assert(*lock); *lock = false; }
static struct device *nv_rs_pci_device(struct nv_rs_pci *lease) { return &lease->dev; }
static void nv_rs_rmapi_allocs_unmap_dev(struct device *dev)
{
    assert(drained && dev->rmapi_dma);
    dev->rmapi_dma = false;
}
static void nv_rs_uvm_retire_gpu_page_trees(struct device *dev)
{
    assert(nv_rs_uvm_lock && drained && dev->tree_backing && dev->cpu_dma);
    dev->tree_backing = false;
}
static void nv_rs_uvm_unmap_gpu_dev(struct device *dev)
{
    assert(nv_rs_uvm_lock && drained && !dev->tree_backing && dev->cpu_dma);
    dev->cpu_dma = false;
}
void nv_rs_uvm_retire_pci_dma(struct device *dev);
void nv_rs_rmapi_retire_pci_dma(struct nv_rs_pci *lease);

static bool nv_rs_gpu_pm_retry_dma_leases(u32 gpu)
{
    assert(gpu == 7 && !pci.access);
    if (!drained)
        return false;
    nv_rs_rmapi_retire_pci_dma(&pci);
    return true;
}

static void nv_rs_pci_track_retained_dma_locked(struct nv_rs_pci *lease)
{
    assert(lease == &pci && lease->access);
}
static void kref_get(unsigned *refs) { assert(*refs); (*refs)++; }
static void nv_rs_pci_put(struct nv_rs_pci *lease) { assert(lease->refs); lease->refs--; }

static void schedule_delayed_work(struct delayed_work *work, unsigned delay)
{
    assert(work);
    timer_pending = true;
    callback_delay = delay;
}

static void cancel_delayed_work_sync(struct delayed_work *work) { assert(work); timer_pending = false; }
"""

CHECKS = r"""
int main(void)
{
    pci.dev = (struct device){ true, true, true };
    pci.pdev = &pdev_stub;
    pci.refs = 1;
    nv_rs_pci_retire_gsp_dma(&pci);
    assert(pci.refs == 2 && pci.gsp_dma_retained);
    nv_rs_pci_retire_gsp_dma(&pci);
    assert(pci.refs == 2 && pci.gsp_dma_retained);
    assert(pci.dev.tree_backing && pci.dev.cpu_dma && pci.dev.rmapi_dma);
    drained = true;
    nv_rs_pci_retire_gsp_dma(&pci);
    assert(pci.refs == 1 && !pci.gsp_dma_retained);
    nv_rs_gpu_owner_queue_destroy();
    assert(!cleanup_queue && !timer_pending && pending_owners == 0);
    assert(!pci.dev.tree_backing && !pci.dev.cpu_dma && !pci.dev.rmapi_dma);

    nv_rs_uvm_queue_backing_reclaim(false);
    assert(timer_pending && callback_delay == 0);
    timer_pending = false;
    nv_rs_uvm_queue_backing_reclaim(true);
    assert(timer_pending && callback_delay > 0);
    nv_rs_rmapi_stop_backing_reclaim();
    assert(!timer_pending);
    nv_rs_uvm_queue_backing_reclaim(true);
    nv_rs_uvm_queue_backing_reclaim(false);
    assert(!timer_pending);
}
"""


# The table from which the hard interrupt posts the events of the engines, while some call changes it.
NONSTALL_FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>

typedef unsigned int u32;
typedef unsigned long long u64;
#define NV_RS_RMAPI_MAX_GPUS 2
#define DEFINE_SPINLOCK(name) int name
#define spin_lock_irqsave(lock, flags) ((void)(flags = 0), assert(!*(lock)), *(lock) = 1)
#define spin_unlock_irqrestore(lock, flags) ((void)flags, assert(*(lock)), *(lock) = 0)
#define rcu_read_lock() ((void)0)
#define rcu_read_unlock() ((void)0)
#define unlikely(x) (x)
static unsigned posts[8];
static void nv_rs_rmapi_file_post(u64 owner) { posts[owner]++; }
"""

NONSTALL_CHECKS = r"""
enum { GPU = 7, GR = 1, CE = 2, A = 1, B = 2, C = 3 };

static void sync(u32 n, bool has_async, bool overflow)
{
    static const struct nv_rs_fast_nonstall_entry entries[] = {{GPU, GR, A}, {GPU, GR | CE, B}, {GPU, GR, C}};

    nv_rs_rmapi_nonstall_fast_sync(entries, n, NULL, 0, has_async, overflow);
}

int main(void)
{
    /* before the first table nothing can be posted: the thread has to */
    assert(nv_rs_rmapi_fast_post_nonstall(GPU, GR) == GR && !posts[A]);
    assert(nv_rs_rmapi_nonstall_fast_take_unposted(GPU, GR) == GR);
    sync(2, false, false);
    assert(nv_rs_rmapi_fast_post_nonstall(GPU, GR) == 0 && posts[A] == 1 && posts[B] == 1);

    /* another program allocates: the files are posted as before, nothing is owed, and the thread runs as well */
    nv_rs_rmapi_nonstall_fast_invalidate(false);
    assert(nv_rs_rmapi_fast_post_nonstall(GPU, GR) == GR && posts[A] == 2 && posts[B] == 2);
    assert(nv_rs_rmapi_nonstall_fast_take_unposted(GPU, GR | CE) == 0);
    /* a file closes meanwhile: it is out before it is freed, the other one stays */
    nv_rs_rmapi_fast_nonstall_purge_owner(A);
    assert(nv_rs_rmapi_fast_post_nonstall(GPU, GR) == GR && posts[A] == 2 && posts[B] == 3);
    /* the call ends: its new event is in, and the thread is needed only if a waiter is there */
    sync(3, false, false);
    assert(nv_rs_rmapi_fast_post_nonstall(GPU, GR) == 0 && posts[C] == 1);
    sync(3, true, false);
    assert(nv_rs_rmapi_fast_post_nonstall(GPU, GR) == GR && posts[C] == 2);

    /* too many files: the thread posts, also for what came during a change */
    sync(0, false, true);
    nv_rs_rmapi_nonstall_fast_invalidate(false);
    assert(nv_rs_rmapi_fast_post_nonstall(GPU, CE) == CE && posts[B] == 5);
    sync(3, false, false);
    assert(nv_rs_rmapi_nonstall_fast_take_unposted(GPU, GR | CE) == CE);

    /* the node goes: off, and it stays off */
    nv_rs_rmapi_nonstall_fast_invalidate(true);
    nv_rs_rmapi_nonstall_fast_invalidate(false);
    assert(nv_rs_rmapi_fast_post_nonstall(GPU, GR) == GR && posts[C] == 2);
    nv_rs_rmapi_fast_nonstall_reset();
    assert(nv_rs_rmapi_nonstall_fast_take_unposted(GPU, GR) == 0);
}
"""


def run_c(name, text):
    out = ROOT / "target/pci-bridge"
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory(dir=out) as work:
        src = Path(tmp) / f"{name}.c"
        binary = Path(work) / name
        src.write_text(text)
        subprocess.run(
            [os.environ.get("CC", "cc"), "-std=c11", "-Wall", "-Wextra", "-Wno-unused-parameter", "-Werror", src, "-o", binary],
            check=True,
        )
        subprocess.run([binary], check=True, timeout=5)


EXT_REL_FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdlib.h>

struct list_head { struct list_head *next, *prev; };
struct work_struct { int unused; };
struct delayed_work { struct work_struct work; void (*fn)(struct work_struct *); bool queued; };
struct module { int puts; };

#define INIT_LIST_HEAD(h) do { (h)->next = (h); (h)->prev = (h); } while (0)
#define LIST_HEAD(name) struct list_head name = { &(name), &(name) }
#define list_empty(h) ((h)->next == (h))
#define list_add_tail(n, h) do { (n)->next = (h); (n)->prev = (h)->prev; (h)->prev->next = (n); (h)->prev = (n); } while (0)
#define list_del(e) do { (e)->prev->next = (e)->next; (e)->next->prev = (e)->prev; INIT_LIST_HEAD(e); } while (0)
#define list_splice_init(src, dst) do { \
    if (!list_empty(src)) { \
        struct list_head *f = (src)->next, *l = (src)->prev; \
        f->prev = (dst); l->next = (dst)->next; \
        (dst)->next->prev = l; (dst)->next = f; \
        INIT_LIST_HEAD(src); \
    } \
} while (0)
#define list_entry(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = list_entry((head)->next, __typeof__(*pos), member), \
         n = list_entry(pos->member.next, __typeof__(*pos), member); \
         &pos->member != (head); \
         pos = n, n = list_entry(n->member.next, __typeof__(*pos), member))

#define DEFINE_SPINLOCK(name) int name
#define spin_lock_irqsave(lock, flags) do { (flags) = 0; assert(!*(lock)); *(lock) = 1; } while (0)
#define spin_unlock_irqrestore(lock, flags) do { (void)(flags); assert(*(lock)); *(lock) = 0; } while (0)
#define DECLARE_DELAYED_WORK(name, cb) struct delayed_work name = { .fn = (cb) }
#define NV_RS_SYSTEM_PERCPU_WQ ((void *)1)
#define kfree free

static unsigned queue_calls;
static unsigned flush_calls;
static void queue_delayed_work(void *wq, struct delayed_work *dw, unsigned delay)
{
    assert(wq == NV_RS_SYSTEM_PERCPU_WQ && delay == 0);
    queue_calls++;
    dw->queued = true;
}
static void flush_delayed_work(struct delayed_work *dw)
{
    flush_calls++;
    if (dw->queued) {
        dw->queued = false;
        dw->fn(&dw->work);
    }
}
static void module_put(struct module *m) { m->puts++; }
"""

EXT_REL_CHECKS = r"""
static int g_order[8];
static int g_n;
static void record_cb(void *priv) { g_order[g_n++] = (int)(intptr_t)priv; }

int main(void)
{
    struct module m = {0};
    struct nv_rs_ext_release_work *a = calloc(1, sizeof(*a));
    struct nv_rs_ext_release_work *b = calloc(1, sizeof(*b));
    struct nv_rs_ext_release_work *c = calloc(1, sizeof(*c));
    assert(a && b && c);
    INIT_LIST_HEAD(&a->list); a->release_fn = record_cb; a->release_priv = (void *)(intptr_t)1; a->release_owner = &m;
    INIT_LIST_HEAD(&b->list); b->release_fn = record_cb; b->release_priv = (void *)(intptr_t)2; b->release_owner = &m;
    INIT_LIST_HEAD(&c->list); c->release_fn = record_cb; c->release_priv = (void *)(intptr_t)3; c->release_owner = &m;

    nv_rs_ext_release_init();
    nv_rs_ext_release_enqueue(a);
    nv_rs_ext_release_enqueue(b);
    assert(queue_calls == 2 && g_n == 0 && m.puts == 0);

    nv_rs_ext_release_shutdown();
    assert(flush_calls == 1 && g_n == 2 && g_order[0] == 1 && g_order[1] == 2 && m.puts == 2);

    /* Post-shutdown enqueue executes synchronously without re-queuing. */
    nv_rs_ext_release_enqueue(c);
    assert(queue_calls == 2 && g_n == 3 && g_order[2] == 3 && m.puts == 3);
}
"""


class SystemWqFlushGuardTests(unittest.TestCase):
    """Guards against direct or aliased system-queue flushes that trigger Linux 7.3 __warn_flushing_systemwide_wq."""

    def test_no_direct_system_wq_flush(self) -> None:
        rmapi = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text()
        drm = (ROOT / "kernel-open/nvidia-drm/nvidia_rs_drm.c").read_text()
        for rel, text in (("kernel-open/nvidia/rmapi_node.c", rmapi), ("kernel-open/nvidia-drm/nvidia_rs_drm.c", drm)):
            for queue in ("NV_RS_SYSTEM_PERCPU_WQ", "system_wq"):
                self.assertNotRegex(text, call_pattern("flush_workqueue", queue),
                                    f"{rel} still calls flush_workqueue({queue})")
        # Follow aliases of the system queue (nv_rs_fence_wq = NV_RS_SYSTEM_PERCPU_WQ, local copies of it) and forbid flushing them.
        aliases = set(re.findall(r"\b(\w+)\s*=\s*(?:NV_RS_SYSTEM_PERCPU_WQ|system_wq)\s*;", drm))
        grew = True
        while grew:
            grew = False
            for dst, src in re.findall(r"\b(\w+)\s*=\s*(\w+)\s*;", drm):
                if src in aliases and dst not in aliases:
                    aliases.add(dst)
                    grew = True
        for name in sorted(aliases):
            self.assertNotRegex(drm, call_pattern("flush_workqueue", name),
                                f"nvidia_rs_drm.c flushes {name}, which aliases the system queue")
        # Optional whitespace before "(" is the same C call ("alloc_workqueue (" too).
        for forbidden in ("alloc_workqueue", "destroy_workqueue", "flush_workqueue", "flush_work"):
            self.assertNotRegex(drm, call_pattern(forbidden), f"nvidia_rs_drm.c must not call {forbidden}()")
        self.assertNotRegex(rmapi, call_pattern("flush_workqueue"),
                            "rmapi_node.c must not call flush_workqueue() on any queue alias")
        self.assertNotIn("nv_rs_ext_release_wq", rmapi, "rmapi_node.c must not retain nv_rs_ext_release_wq alias")

    def test_call_pattern_matches_spaced_calls(self) -> None:
        for call in ('alloc_workqueue("x", 0, 0)', 'alloc_workqueue ("x", 0, 0)', "alloc_workqueue\n\t(0)"):
            self.assertRegex(call, call_pattern("alloc_workqueue"))
        for call in ("flush_workqueue(system_wq)", "flush_workqueue ( system_wq )"):
            self.assertRegex(call, call_pattern("flush_workqueue", "system_wq"))
        # flush_delayed_work() and flush_workqueue() are not flush_work(); a longer name is not the alias.
        for call in ("flush_delayed_work(&w)", "flush_workqueue(q)"):
            self.assertNotRegex(call, call_pattern("flush_work"))
        self.assertNotRegex("flush_workqueue(system_wq_other)", call_pattern("flush_workqueue", "system_wq"))

    def test_ext_release_list_drain(self) -> None:
        rmapi = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text()
        block = re.search(
            r"struct nv_rs_ext_release_work \{.*?^static void nv_rs_ext_release_shutdown\(void\)\n\{.*?\n\}",
            rmapi,
            re.M | re.S,
        )
        self.assertIsNotNone(block)
        run_c("rmapi-ext-release", "\n".join(("#include <stdint.h>", EXT_REL_FIXTURE, block.group(), EXT_REL_CHECKS)))


if __name__ == "__main__":
    rmapi = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text()
    reclaim = re.search(r"static DECLARE_DELAYED_WORK\(nv_rs_uvm_backing_reclaim_work,.*?\n#endif", rmapi, re.S)
    run_c("rmapi-workqueues", "\n".join((
        FIXTURE,
        function("uvm_node.c", "nv_rs_uvm_retire_pci_dma"),
        function("rmapi_node.c", "nv_rs_rmapi_retire_pci_dma"),
        function("pci_adapter.c", "nv_rs_pci_retire_gsp_dma"),
        function("gpu_owner.c", "nv_rs_gpu_owner_queue_destroy"),
        reclaim.group().removesuffix("\n#endif"),
        function("rmapi_node.c", "nv_rs_rmapi_stop_backing_reclaim"),
        CHECKS,
    )))
    nonstall = re.search(r"#define NV_RS_FAST_NONSTALL_MAX .*?\nu32 nv_rs_rmapi_nonstall_fast_take_unposted\(u32 gpu_id, u32 mask\)\n\{.*?\n\}", rmapi, re.S)
    run_c("rmapi-fast-nonstall", "\n".join((NONSTALL_FIXTURE, nonstall.group(), NONSTALL_CHECKS)))
    unittest.main()
