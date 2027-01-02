#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Offline behavioral test for the lock-avoiding gpu_nice 250ms poller snapshot.

Extracts the production snapshot state, helpers, `nv_rs_gpu_nice_apply_params_locked`,
`nv_rs_gpu_nice_sync_all_locked`, and `nv_rs_gpu_nice_work_fn` directly from
`kernel-open/nvidia/rmapi_node.c`, compiles them with `-std=c11 -Wall -Wextra -Werror`
against instrumented stubs, and verifies every fast-path and slow-path transition.
"""

from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "kernel-open/nvidia/rmapi_node.c"

HARNESS = r"""
#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef int32_t s32;
typedef uint64_t u64;
typedef int64_t s64;

#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define READ_ONCE(x) (*(const volatile __typeof__(x) *)&(x))
#define WRITE_ONCE(x, v) (*(volatile __typeof__(x) *)&(x) = (v))
#define smp_rmb() __atomic_thread_fence(__ATOMIC_ACQUIRE)

typedef struct { int v; } atomic_t;
typedef struct { s64 v; } atomic64_t;
#define ATOMIC_INIT(x) { (x) }
#define ATOMIC64_INIT(x) { (x) }
static inline int atomic_read(const atomic_t *a) { return a->v; }
static inline s64 atomic64_read(const atomic64_t *a) { return a->v; }
static inline s64 atomic64_inc_return(atomic64_t *a) { return ++a->v; }
void nv_rs_gpu_nice_invalidate_snapshot(void);

typedef struct { bool locked; } spinlock_t;
#define DEFINE_SPINLOCK(name) spinlock_t name = { false }
#define spin_lock_irqsave(lock, flags) do { \
    assert(!(lock)->locked); (lock)->locked = true; (flags) = 1UL; \
} while (0)
#define spin_unlock_irqrestore(lock, flags) do { \
    assert((lock)->locked && (flags) == 1UL); (lock)->locked = false; \
} while (0)

struct mutex { bool locked; };
static struct mutex nv_rs_rmapi_lock = { false };
static unsigned int g_rmapi_lock_acquires;
static void nv_rs_rmapi_lock_acquire(void)
{
    assert(!nv_rs_rmapi_lock.locked);
    nv_rs_rmapi_lock.locked = true;
    g_rmapi_lock_acquires++;
}
static void nv_rs_rmapi_node_unlock(void)
{
    assert(nv_rs_rmapi_lock.locked);
    nv_rs_rmapi_lock.locked = false;
}

struct work_struct { int dummy; };
struct delayed_work { bool pending; };
static struct delayed_work nv_rs_gpu_nice_work;
static DEFINE_SPINLOCK(nv_rs_gpu_nice_sched_lock);
static atomic_t nv_rs_gpu_nice_stopping = ATOMIC_INIT(0);
static unsigned int g_queue_calls;
static int NV_RS_SYSTEM_PERCPU_WQ;
static inline unsigned long msecs_to_jiffies(unsigned int ms) { return ms; }
static inline bool delayed_work_pending(struct delayed_work *dw) { return dw->pending; }
static inline void queue_delayed_work(int wq, struct delayed_work *dw, unsigned long delay)
{
    (void)wq;
    (void)delay;
    g_queue_calls++;
    dw->pending = true;
}

static int g_dummy_state;
static void *nv_rs_rmapi_state = &g_dummy_state;

static unsigned int g_set_policy_calls;
static int g_last_policy_auto = -1;
static int g_last_policy_boost = -1;
static bool g_last_policy_drain;
static int nv_rs_gpu_nice_set_policy(void *node, int auto_nice, int desktop_boost,
                                     int preempt_policy, bool drain)
{
    (void)node;
    (void)preempt_policy;
    assert(nv_rs_rmapi_lock.locked);
    g_set_policy_calls++;
    g_last_policy_auto = auto_nice;
    g_last_policy_boost = desktop_boost;
    g_last_policy_drain = drain;
    return 0;
}

struct mock_proc {
    u32 pid;
    u64 start_time;
    u32 uid;
    s32 lnice;
    bool alive;
    bool trusted_cap;
    char comm[16];
};
static struct mock_proc g_procs[8];
static u32 g_proc_count;
static bool g_has_pending_work;
static bool g_has_tracked = true;
static bool g_remove_last_on_drain;
static unsigned int g_pid_info_calls;
static unsigned int g_sync_pid_calls;
static unsigned int g_drain_calls;
static void (*g_on_pid_info_hook)(u32 pid);

static int nv_rs_pid_info(u32 init_pid, u64 *start_time_out, s32 *nice_out, u32 *uid_out,
                          u32 *euid_out, u8 *comm_out, size_t comm_len, bool *trusted_cap_out)
{
    u32 i;
    (void)euid_out;
    g_pid_info_calls++;
    if (g_on_pid_info_hook)
        g_on_pid_info_hook(init_pid);
    for (i = 0; i < g_proc_count; i++) {
        if (g_procs[i].pid == init_pid && g_procs[i].alive) {
            if (start_time_out) *start_time_out = g_procs[i].start_time;
            if (nice_out) *nice_out = g_procs[i].lnice;
            if (uid_out) *uid_out = g_procs[i].uid;
            if (trusted_cap_out) *trusted_cap_out = g_procs[i].trusted_cap;
            if (comm_out && comm_len) {
                size_t n = strnlen(g_procs[i].comm, comm_len - 1);
                memcpy(comm_out, g_procs[i].comm, n);
                comm_out[n] = '\0';
            }
            return 0;
        }
    }
    return -3; /* -ESRCH */
}

static u32 nv_rs_gpu_nice_list_pids(void *node, u32 *out_pids, u32 cap)
{
    u32 i, n = 0;
    (void)node;
    assert(nv_rs_rmapi_lock.locked);
    for (i = 0; g_has_tracked && i < g_proc_count && n < cap; i++)
        out_pids[n++] = g_procs[i].pid;
    return n;
}

static int nv_rs_gpu_nice_sync_pid(void *node, u32 pid, u64 start_time, u32 uid, s32 linux_nice,
                                   const u8 *comm, size_t comm_len, int has_desktop_cap,
                                   bool alive, bool drain)
{
    (void)node; (void)pid; (void)start_time; (void)uid; (void)linux_nice;
    (void)comm; (void)comm_len; (void)has_desktop_cap; (void)alive; (void)drain;
    assert(nv_rs_rmapi_lock.locked);
    g_sync_pid_calls++;
    return 0;
}

static void nv_rs_gpu_nice_drain(void *node, bool tick_backoff)
{
    (void)node;
    (void)tick_backoff;
    assert(nv_rs_rmapi_lock.locked);
    g_drain_calls++;
    if (g_remove_last_on_drain)
        g_has_tracked = false;
}

static bool nv_rs_gpu_nice_has_pending_work(void *node)
{
    (void)node;
    assert(nv_rs_rmapi_lock.locked);
    return g_has_pending_work;
}

static bool nv_rs_gpu_nice_has_tracked(void *node)
{
    (void)node;
    assert(nv_rs_rmapi_lock.locked);
    return g_has_tracked;
}

/* PRODUCTION_SLICE_1 */

/* PRODUCTION_SLICE_2 */

static void hook_bump_gen_mid_sample(u32 pid)
{
    (void)pid;
    g_on_pid_info_hook = NULL;
    nv_rs_gpu_nice_bump_gen();
}

static void hook_flip_auto_mid_sample(u32 pid)
{
    (void)pid;
    g_on_pid_info_hook = NULL;
    WRITE_ONCE(gpu_nice_auto, 0);
}

static void run_tick(void)
{
    /* Kernel clears delayed_work pending bit right before invoking work_fn. */
    nv_rs_gpu_nice_work.pending = false;
    nv_rs_gpu_nice_work_fn(NULL);
}

int main(void)
{
    unsigned int checks = 0;
#define CHECK(cond) do { assert(cond); checks++; } while (0)

    g_procs[0] = (struct mock_proc){
        .pid = 1001, .start_time = 55500, .uid = 1000, .lnice = 0,
        .alive = true, .trusted_cap = false, .comm = "game-vk"
    };
    g_procs[1] = (struct mock_proc){
        .pid = 2002, .start_time = 66600, .uid = 1000, .lnice = -5,
        .alive = true, .trusted_cap = true, .comm = "kwin_wayland"
    };
    g_proc_count = 2;

    /* 1. Cold start (snap_count == 0) takes slow path and populates snapshot. */
    nv_rs_gpu_nice_snap_reset();
    run_tick();
    CHECK(g_rmapi_lock_acquires == 1);
    CHECK(g_set_policy_calls == 1);
    CHECK(g_sync_pid_calls == 2);
    CHECK(g_drain_calls == 1);
    CHECK(nv_rs_gpu_nice_work.pending);

    /* 2. Steady state: identical PIDs, gen, policy, !pending -> 0 lock acquires! */
    g_pid_info_calls = 0;
    run_tick();
    CHECK(g_rmapi_lock_acquires == 1);
    CHECK(g_pid_info_calls == 2);
    CHECK(nv_rs_gpu_nice_work.pending);

    /* 3. External renice detected outside lock -> acquires lock, syncs, then steady again. */
    g_procs[0].lnice = 10;
    run_tick();
    CHECK(g_rmapi_lock_acquires == 2);
    CHECK(g_set_policy_calls == 1); /* cached policy unchanged: no redundant FFI! */
    run_tick();
    CHECK(g_rmapi_lock_acquires == 2);

    /* 4. comm / uid / trusted_cap / start_time (PID reuse) mutations all break fast-path. */
    strcpy(g_procs[0].comm, "blender");
    run_tick();
    CHECK(g_rmapi_lock_acquires == 3);
    run_tick();
    CHECK(g_rmapi_lock_acquires == 3);

    g_procs[0].uid = 1001;
    run_tick();
    CHECK(g_rmapi_lock_acquires == 4);

    g_procs[0].trusted_cap = true;
    run_tick();
    CHECK(g_rmapi_lock_acquires == 5);

    g_procs[0].start_time = 99999;
    run_tick();
    CHECK(g_rmapi_lock_acquires == 6);

    /* 5. Generation bump (TSG alloc/free/control/DRM master) invalidates snapshot. */
    nv_rs_gpu_nice_bump_gen();
    run_tick();
    CHECK(g_rmapi_lock_acquires == 7);
    run_tick();
    CHECK(g_rmapi_lock_acquires == 7);

    /* 6. Concurrent generation bump DURING RCU PID sampling forces slow path. */
    g_on_pid_info_hook = hook_bump_gen_mid_sample;
    run_tick();
    CHECK(g_rmapi_lock_acquires == 8);
    run_tick();
    CHECK(g_rmapi_lock_acquires == 8);

    /* 7. Pending work keeps poller taking slow path until cleared. */
    g_has_pending_work = true;
    nv_rs_gpu_nice_bump_gen();
    run_tick();
    CHECK(g_rmapi_lock_acquires == 9);
    run_tick(); /* snap_has_pending == true -> must lock again */
    CHECK(g_rmapi_lock_acquires == 10);
    g_has_pending_work = false;
    run_tick(); /* clears snap_has_pending */
    CHECK(g_rmapi_lock_acquires == 11);
    run_tick(); /* back to lockless steady state */
    CHECK(g_rmapi_lock_acquires == 11);

    /* 8. Module parameter flip detected both before and mid-sample; apply_params updates policy. */
    g_on_pid_info_hook = hook_flip_auto_mid_sample;
    run_tick();
    CHECK(g_rmapi_lock_acquires == 12);
    CHECK(g_set_policy_calls == 2 && g_last_policy_auto == 0);
    run_tick();
    CHECK(g_rmapi_lock_acquires == 12);

    WRITE_ONCE(gpu_desktop_boost, 0);
    run_tick();
    CHECK(g_rmapi_lock_acquires == 13);
    CHECK(g_set_policy_calls == 3 && g_last_policy_boost == 0);
    run_tick();
    CHECK(g_rmapi_lock_acquires == 13);

    /* 9. PID exit invalidates snapshot via has_dead -> gen_now = 0 until reaped. */
    g_procs[1].alive = false;
    run_tick();
    CHECK(g_rmapi_lock_acquires == 14);
    /* Next tick must re-sync because has_dead set snap_gen = 0. */
    g_proc_count = 1; /* dead PID reaped from list_pids */
    run_tick();
    CHECK(g_rmapi_lock_acquires == 15);
    /* Once only live PIDs remain, steady state returns to lockless. */
    run_tick();
    CHECK(g_rmapi_lock_acquires == 15);

    /* 10. schedule_if_active skips spinlock/queue when delayed_work is already pending. */
    g_queue_calls = 0;
    nv_rs_gpu_nice_work.pending = true;
    nv_rs_gpu_nice_schedule_if_active(true);
    CHECK(g_queue_calls == 0);
    nv_rs_gpu_nice_work.pending = false;
    nv_rs_gpu_nice_schedule_if_active(true);
    CHECK(g_queue_calls == 1 && nv_rs_gpu_nice_work.pending);

    /* 11. nv_rs_gpu_nice_snap_reset invalidates snapshot cleanly. */
    nv_rs_gpu_nice_snap_reset();
    run_tick();
    CHECK(g_rmapi_lock_acquires == 16);

    /* 12. Temporary GSP teardown invalidates snapshot via nv_rs_gpu_nice_invalidate_snapshot()
     * so the next tick enters the slow path, observes has_tracked == false, and stops polling
     * even when the cached PID's metadata is unchanged. */
    run_tick();
    CHECK(g_rmapi_lock_acquires == 16); /* steady-state lockless fast path */
    CHECK(nv_rs_gpu_nice_work.pending);
    g_has_tracked = false;
    nv_rs_gpu_nice_invalidate_snapshot();
    run_tick();
    CHECK(g_rmapi_lock_acquires == 17);
    CHECK(!nv_rs_gpu_nice_work.pending);

    /* 13. Manual sync drains the last TSG while a tick is already queued. */
    g_has_tracked = true;
    run_tick();
    CHECK(nv_rs_gpu_nice_work.pending);
    g_remove_last_on_drain = true;
    nv_rs_rmapi_lock_acquire();
    nv_rs_gpu_nice_sync_all_locked(false);
    nv_rs_rmapi_node_unlock();
    CHECK(!g_has_tracked && nv_rs_gpu_nice_snap_count == 0);
    run_tick();
    CHECK(!nv_rs_gpu_nice_work.pending);

    printf("{\"gpu_nice_snapshot_checks\":%u}\n", checks);
    return 0;
}
"""


def extract_slice(src: str, start_marker: str, end_marker: str) -> str:
    start = src.index(start_marker)
    end = src.index(end_marker, start)
    return src[start:end]


class TestGpuNiceSnapshot(unittest.TestCase):
    def test_lockless_snapshot_fast_and_slow_paths(self) -> None:
        cc = shutil.which("cc") or shutil.which("gcc") or shutil.which("clang")
        self.assertIsNotNone(cc, "C compiler required")
        src = SOURCE.read_text()
        slice1 = extract_slice(
            src,
            "static int gpu_nice_auto = 1;",
            "static int nv_rs_gpu_nice_param_set(",
        )
        slice2 = extract_slice(
            src,
            "static void nv_rs_gpu_nice_sample_pid(",
            "/* Kernel-verified DRM Master hook",
        )
        code = (
            HARNESS.replace("/* PRODUCTION_SLICE_1 */", slice1)
            .replace("/* PRODUCTION_SLICE_2 */", slice2)
        )
        with tempfile.TemporaryDirectory(prefix="nv-rs-gpu-nice-snap-") as tmp:
            c_path = Path(tmp) / "harness.c"
            bin_path = Path(tmp) / "harness"
            c_path.write_text(code)
            subprocess.run(
                [cc, "-std=c11", "-Wall", "-Wextra", "-Werror", str(c_path), "-o", str(bin_path)],
                check=True,
            )
            res = subprocess.run([str(bin_path)], check=True, capture_output=True, text=True)
            self.assertIn('"gpu_nice_snapshot_checks":', res.stdout)


if __name__ == "__main__":
    unittest.main()
