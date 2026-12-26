import os
from pathlib import Path
import re
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]


def function(file, name):
    source = (ROOT / "kernel-open/nvidia" / file).read_text()
    return re.search(rf"(?m)^(?:static )?void {name}\([^;\n]*\)\n\{{[\s\S]*?\n\}}", source).group()


FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>

struct device { bool tree_backing, cpu_dma, rmapi_dma; };
struct nv_rs_pci { struct device dev; };
struct work_struct { int unused; };
struct delayed_work { struct work_struct work; };
struct nv_rs_gpu_owner { void *pci; void *gpu; struct delayed_work retry; bool retiring_dma; };

#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define to_delayed_work(ptr) container_of(ptr, struct delayed_work, work)
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define DECLARE_DELAYED_WORK(name, fn) struct delayed_work name
#define DEFINE_SPINLOCK(name) bool name
#define spin_lock_irqsave(lock, flags) do { (flags) = 0; assert(!*(lock)); *(lock) = true; } while (0)
#define spin_unlock_irqrestore(lock, flags) do { (void)(flags); assert(*(lock)); *(lock) = false; } while (0)
#define msecs_to_jiffies(ms) (ms)
#define atomic_read(x) (*(x))
#define wait_event(q, condition) assert(condition)

static bool drained, timer_pending, nv_rs_uvm_lock;
static struct nv_rs_pci pci;
static unsigned retries, released, callback_delay, pending_owners;
static void *cleanup_queue = (void *)1;
static struct nv_rs_gpu_owner owner;

static void destroy_workqueue(void *queue) { assert(queue && !timer_pending); }
static unsigned nv_rs_pci_gpu_id(void *lease) { assert(lease == &pci); return 7; }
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

static bool nv_rs_gpu_pm_retry_dma_leases(unsigned gpu)
{
    assert(gpu == 7);
    if (!drained)
        return false;
    nv_rs_rmapi_retire_pci_dma(&pci);
    return true;
}

static void schedule_retry(void *item) { assert(item == &owner); retries++; timer_pending = true; }
static void nv_rs_gpu_release_driver(void *gpu) { assert(gpu && pending_owners == 1); pending_owners--; released++; }
static void nv_rs_gpu_retry_cleanup(void *gpu) { assert(gpu && !"unexpected cleanup"); }

static void schedule_delayed_work(struct delayed_work *work, unsigned delay)
{
    assert(work);
    timer_pending = true;
    callback_delay = delay;
}

static void cancel_delayed_work_sync(struct delayed_work *work) { assert(work); timer_pending = false; }
"""

CHECKS = r"""
static void run_timer(void)
{
    assert(timer_pending);
    timer_pending = false;
    retry_worker(&owner.retry.work);
}

int main(void)
{
    pci.dev = (struct device){ true, true, true };
    owner = (struct nv_rs_gpu_owner){ .pci = &pci, .gpu = &owner, .retiring_dma = true };
    pending_owners = 1;
    retry_worker(&owner.retry.work);
    assert(retries == 1 && released == 0 && timer_pending);
    run_timer();
    assert(retries == 2 && released == 0 && timer_pending && owner.retiring_dma);
    assert(pci.dev.tree_backing && pci.dev.cpu_dma && pci.dev.rmapi_dma);
    drained = true;
    run_timer();
    nv_rs_gpu_owner_queue_destroy();
    assert(!cleanup_queue && !timer_pending && pending_owners == 0 && released == 1);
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


GPU_NICE_FIXTURE = """
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef int atomic_t;
#define ATOMIC_INIT(x) (x)
#define atomic_read(x) (*(x))
#define DEFINE_SPINLOCK(name) bool name = false
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define msecs_to_jiffies(ms) ((unsigned long)(ms))

struct work_struct { int unused; };
struct delayed_work { struct work_struct work; };
struct workqueue_struct { const char *name; };

#define WQ_UNBOUND 1
static struct workqueue_struct system_dfl_wq_inst = { "system_dfl" };
static struct workqueue_struct gpu_nice_wq_inst = { "nv_rs_gpu_nice" };
static struct workqueue_struct ext_release_wq_inst = { "nv_rs_ext_rel" };
#define NV_RS_SYSTEM_DFL_WQ (&system_dfl_wq_inst)

static void *nv_rs_rmapi_state = (void *)1;
static bool nv_rs_rmapi_lock;
static DEFINE_SPINLOCK(nv_rs_gpu_nice_sched_lock);
static atomic_t nv_rs_gpu_nice_stopping = ATOMIC_INIT(0);
static struct workqueue_struct *nv_rs_gpu_nice_wq = &gpu_nice_wq_inst;
static struct workqueue_struct *nv_rs_ext_release_wq;
static unsigned int nv_rs_gpu_nice_contend_misses;
static struct delayed_work nv_rs_gpu_nice_work;

static bool dwork_pending;
static struct workqueue_struct *dwork_last_wq;
static unsigned long dwork_last_delay;
static unsigned queue_calls;
static unsigned cancel_calls;
static unsigned destroy_calls;
static unsigned ext_destroy_calls;
static unsigned alloc_wq_calls;
static bool fail_gpu_nice_wq_alloc;
static unsigned warn_calls;
static void *last_kvfreed;
static unsigned mod_calls;
static bool stopping_set_under_sched_lock;
static bool inject_enqueue_during_shutdown_lock;
static bool stub_has_tracked = true;
static unsigned sync_all_calls;
static bool sync_all_last_tick_backoff;

static void atomic_set(atomic_t *x, int v)
{
    if (x == &nv_rs_gpu_nice_stopping && v == 1)
        stopping_set_under_sched_lock = nv_rs_gpu_nice_sched_lock;
    *x = v;
}

static void nv_rs_gpu_nice_schedule_if_active(bool has_tracked);

static void spin_lock_irqsave_impl(bool *lock, unsigned long *flags)
{
    if (inject_enqueue_during_shutdown_lock) {
        inject_enqueue_during_shutdown_lock = false;
        nv_rs_gpu_nice_schedule_if_active(true);
    }
    *flags = 0;
    assert(!*lock);
    *lock = true;
}

#define spin_lock_irqsave(lock, flags) spin_lock_irqsave_impl((lock), &(flags))
#define spin_unlock_irqrestore(lock, flags) do { \
    (void)(flags); \
    assert(*(lock)); \
    *(lock) = false; \
} while (0)

static bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork,
                               unsigned long delay)
{
    assert(wq && dwork == &nv_rs_gpu_nice_work);
    queue_calls++;
    if (dwork_pending)
        return false;
    dwork_pending = true;
    dwork_last_wq = wq;
    dwork_last_delay = delay;
    return true;
}

static bool mod_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork,
                             unsigned long delay)
{
    bool was_pending = dwork_pending;
    assert(wq && dwork == &nv_rs_gpu_nice_work);
    mod_calls++;
    dwork_pending = true;
    dwork_last_wq = wq;
    dwork_last_delay = delay;
    return was_pending;
}

static void cancel_delayed_work_sync(struct delayed_work *dwork)
{
    assert(dwork == &nv_rs_gpu_nice_work);
    assert(atomic_read(&nv_rs_gpu_nice_stopping) == 1 && stopping_set_under_sched_lock);
    cancel_calls++;
    dwork_pending = false;
}

static struct workqueue_struct *alloc_workqueue(const char *name, unsigned int flags,
                                                int max_active)
{
    (void)name;
    assert(flags == WQ_UNBOUND && max_active == 1);
    alloc_wq_calls++;
    if (fail_gpu_nice_wq_alloc)
        return NULL;
    return &gpu_nice_wq_inst;
}

static void pr_warn(const char *fmt, ...)
{
    (void)fmt;
    warn_calls++;
}

static void kvfree(const void *ptr)
{
    last_kvfreed = (void *)ptr;
}

static void destroy_workqueue(struct workqueue_struct *wq)
{
    if (wq == &gpu_nice_wq_inst) {
        assert(!dwork_pending);
        destroy_calls++;
    } else if (wq == &ext_release_wq_inst) {
        ext_destroy_calls++;
    } else {
        assert(0 && "unexpected workqueue pointer");
    }
}

static bool mutex_trylock(bool *lock)
{
    assert(lock == &nv_rs_rmapi_lock);
    if (*lock)
        return false;
    *lock = true;
    return true;
}

static void mutex_unlock(bool *lock)
{
    assert(lock == &nv_rs_rmapi_lock && *lock);
    *lock = false;
}

static void nv_rs_gpu_nice_sync_all_locked(bool tick_backoff)
{
    assert(nv_rs_rmapi_lock);
    sync_all_calls++;
    sync_all_last_tick_backoff = tick_backoff;
}

static bool nv_rs_gpu_nice_has_tracked(void *state)
{
    assert(state == nv_rs_rmapi_state && nv_rs_rmapi_lock);
    return stub_has_tracked;
}
"""

GPU_NICE_CHECKS = """
static void reset_state(void)
{
    nv_rs_rmapi_state = (void *)1;
    nv_rs_rmapi_lock = false;
    nv_rs_gpu_nice_sched_lock = false;
    atomic_set(&nv_rs_gpu_nice_stopping, 0);
    nv_rs_gpu_nice_wq = &gpu_nice_wq_inst;
    nv_rs_ext_release_wq = NULL;
    nv_rs_gpu_nice_contend_misses = 0;
    dwork_pending = false;
    dwork_last_wq = NULL;
    dwork_last_delay = 0;
    queue_calls = 0;
    mod_calls = 0;
    cancel_calls = 0;
    destroy_calls = 0;
    ext_destroy_calls = 0;
    alloc_wq_calls = 0;
    fail_gpu_nice_wq_alloc = false;
    warn_calls = 0;
    last_kvfreed = NULL;
    stopping_set_under_sched_lock = false;
    inject_enqueue_during_shutdown_lock = false;
    stub_has_tracked = true;
    sync_all_calls = 0;
    sync_all_last_tick_backoff = false;
}

int main(void)
{
    /* 1. Production init allocates the dedicated workqueue on success and falls back
     * to NV_RS_SYSTEM_DFL_WQ with a warning (without failing init) on alloc failure. */
    reset_state();
    nv_rs_gpu_nice_wq = NULL;
    nv_rs_gpu_nice_contend_misses = 4;
    nv_rs_gpu_nice_init_workqueue();
    assert(alloc_wq_calls == 1 && warn_calls == 0 && nv_rs_gpu_nice_wq == &gpu_nice_wq_inst);
    assert(nv_rs_gpu_nice_contend_misses == 0);
    nv_rs_gpu_nice_schedule_if_active(true);
    assert(dwork_pending && dwork_last_wq == &gpu_nice_wq_inst);
    assert(dwork_last_delay == NV_RS_GPU_NICE_POLL_MS);

    reset_state();
    nv_rs_gpu_nice_wq = &gpu_nice_wq_inst;
    fail_gpu_nice_wq_alloc = true;
    nv_rs_gpu_nice_init_workqueue();
    assert(alloc_wq_calls == 1 && warn_calls == 1 && nv_rs_gpu_nice_wq == NULL);
    nv_rs_gpu_nice_schedule_if_active(true);
    assert(dwork_pending && dwork_last_wq == NV_RS_SYSTEM_DFL_WQ);
    assert(dwork_last_delay == NV_RS_GPU_NICE_POLL_MS);

    /* 2. Non-blocking mutex_trylock() backs off along the full co-prime delay cycle
     * without spinning or running sync_all, then resets and runs cleanly once free. */
    reset_state();
    nv_rs_rmapi_lock = true;
    {
        unsigned expected[] = { 50U, 37U, 29U, 19U, 13U, 11U, 7U };
        for (size_t i = 0; i < 10; i++) {
            dwork_pending = false;
            nv_rs_gpu_nice_work_fn(&nv_rs_gpu_nice_work.work);
            assert(sync_all_calls == 0 && nv_rs_rmapi_lock);
            assert(dwork_pending && dwork_last_wq == &gpu_nice_wq_inst);
            assert(dwork_last_delay == expected[i % ARRAY_SIZE(expected)]);
        }
    }
    nv_rs_rmapi_lock = false;
    dwork_pending = false;
    nv_rs_gpu_nice_work_fn(&nv_rs_gpu_nice_work.work);
    assert(sync_all_calls == 1 && sync_all_last_tick_backoff && !nv_rs_rmapi_lock);
    assert(nv_rs_gpu_nice_contend_misses == 0);
    assert(dwork_pending && dwork_last_delay == NV_RS_GPU_NICE_POLL_MS);

    /* 2b. Concurrent 250 ms poll armed while worker misses trylock is shortened to the
     * 50 ms contention retry via mod_delayed_work(), and a subsequent 250 ms poll does
     * not postpone that pending 50 ms retry. */
    reset_state();
    nv_rs_rmapi_lock = true;
    nv_rs_gpu_nice_schedule_if_active(true);
    assert(dwork_pending && dwork_last_delay == NV_RS_GPU_NICE_POLL_MS);
    nv_rs_gpu_nice_work_fn(&nv_rs_gpu_nice_work.work);
    assert(mod_calls == 1 && dwork_pending && dwork_last_delay == 50U);
    nv_rs_gpu_nice_schedule_if_active(true);
    assert(dwork_pending && dwork_last_delay == 50U);

    /* 3. No re-arm when no TSGs remain tracked. */
    reset_state();
    stub_has_tracked = false;
    nv_rs_gpu_nice_work_fn(&nv_rs_gpu_nice_work.work);
    assert(sync_all_calls == 1 && !dwork_pending);

    /* 4. Serialized shutdown sets stopping under sched_lock before cancel_delayed_work_sync,
     * destroys the dedicated workqueue once, resets contend_misses, and blocks new queues. */
    reset_state();
    nv_rs_gpu_nice_contend_misses = 3;
    inject_enqueue_during_shutdown_lock = true;
    nv_rs_gpu_nice_shutdown_workqueue();
    assert(atomic_read(&nv_rs_gpu_nice_stopping) == 1 && stopping_set_under_sched_lock);
    assert(cancel_calls == 1 && destroy_calls == 1 && nv_rs_gpu_nice_wq == NULL);
    assert(!dwork_pending && nv_rs_gpu_nice_contend_misses == 0);
    nv_rs_gpu_nice_schedule_if_active(true);
    nv_rs_gpu_nice_work_fn(&nv_rs_gpu_nice_work.work);
    assert(!dwork_pending && sync_all_calls == 0);

    /* 5. Production nv_rs_rmapi_init_cleanup() cancels armed delayed work under stopping=1
     * BEFORE destroying nv_rs_gpu_nice_wq (preventing UAF/livelock on late init unwind),
     * destroys nv_rs_ext_release_wq, and kvfrees state. */
    reset_state();
    nv_rs_ext_release_wq = &ext_release_wq_inst;
    nv_rs_gpu_nice_contend_misses = 2;
    nv_rs_gpu_nice_schedule_if_active(true);
    assert(dwork_pending);
    {
        int fake_state = 0;
        nv_rs_rmapi_init_cleanup(&fake_state);
        assert(atomic_read(&nv_rs_gpu_nice_stopping) == 1 && stopping_set_under_sched_lock);
        assert(cancel_calls == 1 && !dwork_pending);
        assert(destroy_calls == 1 && nv_rs_gpu_nice_wq == NULL);
        assert(ext_destroy_calls == 1 && nv_rs_ext_release_wq == NULL);
        assert(nv_rs_gpu_nice_contend_misses == 0 && last_kvfreed == &fake_state);
    }
    return 0;
}
"""

if __name__ == "__main__":
    rmapi = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text()
    reclaim = re.search(r"static DECLARE_DELAYED_WORK\(nv_rs_uvm_backing_reclaim_work,.*?\n#endif", rmapi, re.S)
    out = ROOT / "target/pci-bridge"
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory(dir=out) as work:
        src = Path(tmp) / "rmapi-workqueues.c"
        binary = Path(work) / "rmapi-workqueues"
        src.write_text("\n".join((
            FIXTURE,
            function("uvm_node.c", "nv_rs_uvm_retire_pci_dma"),
            function("rmapi_node.c", "nv_rs_rmapi_retire_pci_dma"),
            function("gpu_owner.c", "retry_worker"),
            function("gpu_owner.c", "nv_rs_gpu_owner_queue_destroy"),
            reclaim.group().removesuffix("\n#endif"),
            function("rmapi_node.c", "nv_rs_rmapi_stop_backing_reclaim"),
            CHECKS,
        )))
        subprocess.run(
            [os.environ.get("CC", "cc"), "-std=c11", "-Wall", "-Wextra", "-Werror", src, "-o", binary],
            check=True,
        )
        subprocess.run([binary], check=True, timeout=5)
        print("DMA recovery, unconfirmed final drain, and reclaim shutdown passed")
        poll_def = re.search(r"(?m)^#define NV_RS_GPU_NICE_POLL_MS .*$", rmapi).group()
        contend_tbl = re.search(
            r"static const unsigned int nv_rs_gpu_nice_contend_delays_ms\[\] = \{[\s\S]*?\};",
            rmapi,
        ).group()
        gn_src = Path(tmp) / "gpu-nice-workqueue.c"
        gn_bin = Path(work) / "gpu-nice-workqueue"
        gn_src.write_text("\n".join((
            GPU_NICE_FIXTURE,
            poll_def,
            contend_tbl,
            function("rmapi_node.c", "nv_rs_gpu_nice_schedule_delay"),
            function("rmapi_node.c", "nv_rs_gpu_nice_schedule_if_active"),
            function("rmapi_node.c", "nv_rs_gpu_nice_init_workqueue"),
            function("rmapi_node.c", "nv_rs_gpu_nice_mark_stopping"),
            function("rmapi_node.c", "nv_rs_gpu_nice_shutdown_workqueue"),
            function("rmapi_node.c", "nv_rs_rmapi_init_cleanup"),
            function("rmapi_node.c", "nv_rs_gpu_nice_work_fn"),
            GPU_NICE_CHECKS,
        )))
        subprocess.run(
            [os.environ.get("CC", "cc"), "-std=c11", "-Wall", "-Wextra", "-Werror", gn_src, "-o", gn_bin],
            check=True,
        )
        subprocess.run([gn_bin], check=True, timeout=5)
        print("GPU-nice dedicated workqueue, non-blocking trylock backoff, and shutdown passed")

