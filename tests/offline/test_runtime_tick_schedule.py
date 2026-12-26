"""The runtime worker keeps the pace of its live readings while programs send it requests (`nv_rs_runtime_park_wait`)."""

from pathlib import Path
import subprocess
import tempfile
import unittest

from test_runtime_owner_trace import ROOT, _c_compiler, section

# One worker on a clock of its own: only the wait and the served events move `jiffies`.
HARNESS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdio.h>
struct nv_rs_pci { int id; };
struct nv_rs_gpu_owner {
    void *runtime_task;
    bool runtime_parked, runtime_pm_parked, runtime_stop_req, runtime_hshub_req, runtime_clock_pending;
    bool runtime_wake_tick, runtime_abandon, runtime_clock_lock, runtime_ticked;
    unsigned long runtime_tick_done;
    int runtime_wq, runtime_gr_reset_state;
};
static struct nv_rs_gpu_owner worker = {.runtime_task = &worker, .runtime_parked = true};
static void *current = &worker;
static unsigned long jiffies = 5000, next_request, request_every;
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define smp_store_release(p, v) (*(p) = (v))
#define atomic_read(p) (*(p))
#define atomic_cmpxchg(p, old, new) (*(p) == (old) ? (*(p) = (new), (old)) : *(p))
#define msecs_to_jiffies(ms) ((unsigned long)(ms))
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
#define nv_rs_rm_api_lock() ((void)0)
#define nv_rs_rm_api_unlock() ((void)0)
#define nv_rs_pci_power_put_autosuspend(pci) ((void)(pci))
#define nv_rs_pci_power_get_noresume(pci) ((void)(pci))
#define nv_rs_pci_call_unless_suspend_revoked(pci, publish, ctx) (assert(false), -1)
#define find_runtime_owner(pci) ((void)(pci), &worker)
#define wait_event_idle_timeout(wq, cond, timeout)                              \
    for (unsigned long end = jiffies + (timeout); !(cond) && jiffies < end;) {  \
        ++jiffies;                                                              \
        worker.runtime_clock_pending = request_every && jiffies >= next_request; \
    }
#include "park_wait.inc"

/* Ticks in the 2 s after a tick, with a request `every` ms after the last one was answered and ticks that take `work` ms. */
static unsigned ticks(unsigned long every, unsigned long work)
{
    struct nv_rs_pci pci = {0};
    unsigned long end = jiffies + 2010; /* no tick is due just then */
    unsigned count = 0;

    worker.runtime_ticked = true;
    request_every = every;
    next_request = jiffies + every;
    while (jiffies < end) {
        switch (nv_rs_runtime_park_wait(&pci)) {
        case 2:
            count += jiffies < end;
            jiffies += work;
            break;
        case 4:
            next_request = jiffies + every;
            break;
        default:
            assert(false);
        }
    }
    return count;
}

int main(void)
{
    assert(nv_rs_runtime_park_wait(NULL) == 2); /* the first readings do not wait */
    printf("%u %u %u %u\n", ticks(0, 0), ticks(150, 0), ticks(5, 0), ticks(0, 300));
    worker.runtime_wake_tick = true;
    printf("%u %u\n", ticks(0, 0), ticks(5, 0));
    return 0;
}
"""


class RuntimeTickScheduleTests(unittest.TestCase):
    def test_requests_do_not_hold_up_the_readings(self):
        source = (ROOT / "kernel-open/nvidia/gpu_owner.c").read_text(encoding="utf-8")
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            (out / "park_wait.inc").write_text(section(source, "int nv_rs_runtime_park_wait("), encoding="utf-8")
            (out / "ticks.c").write_text(HARNESS, encoding="utf-8")
            subprocess.run(
                [*_c_compiler(), "-std=gnu11", "-Wall", "-Wextra", "-Werror", "-Wno-unused-variable",
                 "-I", tmp, str(out / "ticks.c"), "-o", str(out / "ticks")],
                check=True, timeout=60,
            )
            run = subprocess.run([str(out / "ticks")], check=True, capture_output=True, text=True, timeout=10)
        # At rest, under requests every 150 and 5 ms, and with ticks that take 300 ms: those still rest 200 ms.
        self.assertEqual(run.stdout.splitlines(), ["10 10 10 4", "100 100"])


if __name__ == "__main__":
    unittest.main()
