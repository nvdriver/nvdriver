"""Exercise gpu_owner.c's GP107 PM suspend-runtime stop outcome in isolation.

The fixture compiles the extracted stop helpers with stub mutexes, completions
and timing. It shows which failures happen before a stop request and which
leave a worker teardown draining after the stop deadline.
"""
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
_VM_TESTS = str(ROOT / "tests/vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd  # noqa: E402

GPU_OWNER = ROOT / "kernel-open/nvidia/gpu_owner.c"


def extract_function(source: str, return_type: str, name: str) -> str:
    pattern = rf"(?m)^(?:static )?{re.escape(return_type)} {re.escape(name)}\([^;{{}}]*?\)\n\{{[\s\S]*?\n\}}"
    match = re.search(pattern, source)
    if match is None:
        raise AssertionError(f"could not extract {return_type} {name} from {GPU_OWNER}")
    return match.group()


FIXTURE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

typedef uint32_t u32;
typedef uint64_t u64;

struct nv_rs_gpu_key {
    u32 index, reserved;
    u64 generation;
};

struct mutex {
    bool locked;
};

struct completion {
    bool done;
};

struct wait_queue_head {
    int wakeups;
};

struct task_struct {
    int refs;
};

struct nv_rs_pci {
    bool quarantined;
    bool bar0_frozen;
};

struct nv_rs_gpu_owner {
    struct nv_rs_pci *pci;
    void *gpu;
    struct nv_rs_gpu_key key;
    bool gp107;
    struct mutex diagnostic_open;
    struct mutex runtime_lock;
    struct mutex runtime_clock_lock;
    struct completion runtime_stop;
    struct completion runtime_stopped;
    struct completion runtime_clock_done;
    struct wait_queue_head runtime_wq;
    struct task_struct *runtime_task;
    bool runtime_started;
    bool runtime_parked;
    bool runtime_stop_req;
    bool runtime_stopping;
    bool runtime_draining;
    bool runtime_abandon;
    bool runtime_lost;
    bool runtime_clock_available;
    bool runtime_clock_pending;
    u32 runtime_clock_status;
    bool runtime_fast_tick;
    bool runtime_wake_tick;
    int runtime_error;
};

#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define smp_load_acquire(p) (*(p))
#define smp_store_release(p, v) (*(p) = (v))
#define lockdep_assert_held(lock) ((void)(lock))

static unsigned long jiffies;
static int g_verify_alive_ok;
static int g_quiesce_ok;
static int g_wait_result;
static int g_kthread_stops;
static int g_freeze_calls;
static int g_userd_calls;

static unsigned long msecs_to_jiffies(unsigned int ms) { return ms; }
static bool time_before(unsigned long a, unsigned long b) { return (long)(b - a) > 0; }
static bool time_after_eq(unsigned long a, unsigned long b) { return (long)(b - a) <= 0; }

static bool mutex_trylock(struct mutex *m)
{
    if (m->locked)
        return false;
    m->locked = true;
    return true;
}
static void mutex_lock(struct mutex *m)
{
    assert(!m->locked && "self-deadlock on mutex_lock");
    m->locked = true;
}
static void mutex_unlock(struct mutex *m)
{
    assert(m->locked);
    m->locked = false;
}

static bool completion_done(const struct completion *c) { return c->done; }
static void complete(struct completion *c) { c->done = true; }
static void wake_up(struct wait_queue_head *wq) { wq->wakeups++; }
static void sched_show_task(struct task_struct *task) { (void)task; }
static void msleep(unsigned int ms) { (void)ms; jiffies += 10000; }

static unsigned long wait_for_completion_timeout(struct completion *c,
                                                 unsigned long timeout)
{
    (void)c;
    (void)timeout;
    return g_wait_result;
}
static long wait_for_completion_interruptible_timeout(struct completion *c,
                                                      unsigned long timeout)
{
    (void)c;
    (void)timeout;
    return g_wait_result;
}

static void put_task_struct(struct task_struct *t) { assert(t->refs > 0); t->refs--; }
static int kthread_stop(struct task_struct *t)
{
    (void)t;
    g_kthread_stops++;
    return 0;
}

static bool nv_rs_gp107_runtime_quarantined(struct nv_rs_pci *pci)
{
    return pci && pci->quarantined;
}
static bool nv_rs_gpu_pm_verify_alive(void *gpu)
{
    (void)gpu;
    return !g_verify_alive_ok;
}
static void nv_rs_pci_set_bar0_frozen(struct nv_rs_pci *pci, bool frozen)
{
    pci->bar0_frozen = frozen;
    g_freeze_calls++;
}
static void nv_rs_rmapi_revoke_runtime_userd(u32 gpu_id, bool lost)
{
    (void)gpu_id;
    (void)lost;
    g_userd_calls++;
}
static bool nv_rs_gpu_owner_quiesce_retained_dma(struct nv_rs_gpu_owner *owner)
{
    (void)owner;
    return g_quiesce_ok;
}
static void nv_rs_uvm_iface_gpu_dma_retired(u32 gpu_id, u64 device_lifetime)
{
    (void)gpu_id;
    (void)device_lifetime;
}
"""


CHECKS = r"""
static void reset_state(struct nv_rs_gpu_owner *owner, struct nv_rs_pci *pci,
                        struct task_struct *task)
{
    memset(owner, 0, sizeof(*owner));
    memset(pci, 0, sizeof(*pci));
    memset(task, 0, sizeof(*task));
    owner->pci = pci;
    owner->gpu = pci;
    owner->gp107 = true;
    jiffies = 0;
    g_verify_alive_ok = 1;
    g_quiesce_ok = 1;
    g_wait_result = 0;
    g_kthread_stops = 0;
    g_freeze_calls = 0;
    g_userd_calls = 0;
}

int main(void)
{
    struct nv_rs_gpu_owner owner;
    struct nv_rs_pci pci;
    struct task_struct task;
    bool lost, stop_requested;
    int rc;

    /* 1. Stop deadline expires after request_runtime_stop(): the caller is
     * told that a teardown is still draining so it can keep PM recovery
     * state instead of restoring a running state. */
    reset_state(&owner, &pci, &task);
    owner.runtime_started = true;
    owner.runtime_task = &task;
    task.refs = 1;
    g_wait_result = 0;
    rc = nv_rs_gpu_owner_gp107_suspend_runtime(&owner, 0x00000100, &lost, &stop_requested);
    assert(!rc);
    assert(!lost);
    assert(stop_requested);
    assert(owner.runtime_stop_req);
    assert(owner.runtime_stopping);
    assert(!owner.runtime_started);
    assert(owner.runtime_task == &task);
    assert(nv_rs_gpu_owner_runtime_stop_pending(&owner));
    assert(g_kthread_stops == 0 && task.refs == 1);
    assert(!owner.runtime_lock.locked && !owner.runtime_clock_lock.locked);
    owner.runtime_stopped.done = true;
    assert(!nv_rs_gpu_owner_runtime_stop_pending(&owner));

    /* 2. Failure before any stop request (runtime_lock held by a busy open)
     * leaves *stop_requested false so the caller can roll PM state back. */
    reset_state(&owner, &pci, &task);
    owner.runtime_started = true;
    owner.runtime_task = &task;
    task.refs = 1;
    owner.runtime_lock.locked = true;
    rc = nv_rs_gpu_owner_gp107_suspend_runtime(&owner, 0x00000100, &lost, &stop_requested);
    assert(!rc);
    assert(!lost);
    assert(!stop_requested);
    assert(!owner.runtime_stopping && !owner.runtime_stop_req);
    assert(owner.runtime_started);
    assert(!pci.bar0_frozen && g_freeze_calls == 0);
    owner.runtime_lock.locked = false;

    /* 3. A worker that retires and joins reports no pending teardown. */
    reset_state(&owner, &pci, &task);
    owner.runtime_started = true;
    owner.runtime_task = &task;
    task.refs = 1;
    g_wait_result = 1;
    rc = nv_rs_gpu_owner_gp107_suspend_runtime(&owner, 0x00000100, &lost, &stop_requested);
    assert(rc);
    assert(!lost);
    assert(!stop_requested);
    assert(owner.runtime_task == NULL);
    assert(!owner.runtime_stopping);
    assert(g_kthread_stops == 1);
    assert(task.refs == 0);
    assert(!nv_rs_gpu_owner_runtime_stop_pending(&owner));

    /* 4. A lost GPU whose stop deadline expires keeps both the lost outcome
     * and the pending-stop report. */
    reset_state(&owner, &pci, &task);
    owner.runtime_started = true;
    owner.runtime_task = &task;
    task.refs = 1;
    g_verify_alive_ok = 0;
    rc = nv_rs_gpu_owner_gp107_suspend_runtime(&owner, 0x00000100, &lost, &stop_requested);
    assert(!rc);
    assert(lost && stop_requested);
    assert(pci.bar0_frozen && g_freeze_calls == 1);
    assert(owner.runtime_lost && owner.runtime_draining && owner.runtime_abandon);
    assert(g_userd_calls == 1);

    return 0;
}
"""


class Gp107SuspendRuntimeRollbackTest(unittest.TestCase):
    def test_system_suspend_keeps_modeset_suspended_while_stop_is_pending(self):
        source = (ROOT / "kernel-open/nvidia/pci_driver.c").read_text()
        start = source.index("nv_rs_modeset_notify_suspend(gpu_id);")
        end = source.index("nv_rs_gpu_owner_unlock_diagnostic_open(owner);", start)
        body = source[start:end]
        self.assertRegex(
            body,
            r"if \(!lost && !stop_requested\)\s*\n\s*nv_rs_modeset_notify_resume\(gpu_id\);",
        )
        self.assertNotRegex(body, r"if \(!lost\)\s*\n\s*nv_rs_modeset_notify_resume")

    def test_gp107_suspend_runtime_reports_pending_stop(self):
        source = GPU_OWNER.read_text()
        extracted = "\n\n".join((
            extract_function(source, "bool", "nv_rs_gpu_owner_runtime_lost"),
            extract_function(source, "void", "request_runtime_stop"),
            extract_function(source, "int", "stop_runtime_locked"),
            extract_function(source, "bool", "lock_until"),
            extract_function(source, "bool", "nv_rs_gpu_owner_gp107_runtime_retired"),
            extract_function(source, "bool", "nv_rs_gpu_owner_runtime_stop_pending"),
            extract_function(source, "bool", "nv_rs_gpu_owner_gp107_suspend_runtime"),
        ))
        out = ROOT / "target/pci-bridge"
        out.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory(dir=out) as work:
            src = Path(tmp) / "gp107-suspend-runtime-rollback.c"
            binary = Path(work) / "gp107-suspend-runtime-rollback"
            src.write_text("\n".join((FIXTURE, extracted, CHECKS)))
            subprocess.run(
                [*cc_cmd(), "-std=c11", "-Wall", "-Wextra", "-Werror", src, "-o", binary],
                check=True,
                timeout=60,
            )
            subprocess.run([binary], check=True, timeout=5)


if __name__ == "__main__":
    unittest.main()
