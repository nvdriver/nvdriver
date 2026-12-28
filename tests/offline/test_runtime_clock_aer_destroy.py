#!/usr/bin/env python3
"""Offline C unit test for the AER destroy admission in nv_rs_runtime_request_clock()."""

from __future__ import annotations

import pathlib
import re
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
GPU_OWNER_C = ROOT / "kernel-open" / "nvidia" / "gpu_owner.c"


def extract_function(name: str) -> str:
    source = GPU_OWNER_C.read_text()
    match = re.search(rf"(?ms)^u32 {re.escape(name)}\(.*?^\}}", source)
    if not match:
        raise AssertionError(f"could not find `u32 {name}` in {GPU_OWNER_C}")
    return match.group()


FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>

typedef uint32_t u32;

struct nv_rs_pci {
    int dummy;
};

struct nv_rs_gpu_owner {
    bool runtime_parked;
    bool runtime_stop_req;
    bool aer_recovering;
    bool runtime_clock_available;
    bool runtime_clock_busy;
    bool runtime_clock_pending;
    u32 runtime_clock_args[5];
    u32 runtime_clock_status;
    int runtime_clock_done;
    int runtime_clock_lock;
    int runtime_wq;
};

u32 nv_rs_runtime_request_clock(struct nv_rs_pci *pci, u32 client, u32 handle,
                                u32 flags, u32 duration, bool destroy);

static struct nv_rs_gpu_owner g_owner;
static int g_worker_calls;
static u32 g_worker_args[5];

#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define smp_load_acquire(p) (*(p))

static struct nv_rs_gpu_owner *find_runtime_owner(struct nv_rs_pci *pci)
{
    (void)pci;
    return &g_owner;
}

static void mutex_lock(int *lock)
{
    assert(!*lock);
    *lock = 1;
}

static void mutex_unlock(int *lock)
{
    assert(*lock);
    *lock = 0;
}

static void reinit_completion(int *done)
{
    *done = 0;
}

static void complete(int *done)
{
    *done = 1;
}

static void wake_up(int *wq)
{
    (void)wq;
}

static void wait_for_completion(int *done)
{
    assert(g_owner.runtime_clock_pending);
    assert(g_owner.runtime_clock_busy);
    g_owner.runtime_clock_pending = false;
    g_worker_calls++;
    for (int i = 0; i < 5; i++)
        g_worker_args[i] = g_owner.runtime_clock_args[i];
    g_owner.runtime_clock_status = 0;
    complete(done);
}

static void reset_owner(void)
{
    g_owner.runtime_parked = true;
    g_owner.runtime_stop_req = false;
    g_owner.aer_recovering = false;
    g_owner.runtime_clock_available = false;
    g_owner.runtime_clock_busy = false;
    g_owner.runtime_clock_pending = false;
    g_owner.runtime_clock_status = 0xdeadbeefu;
    g_owner.runtime_clock_done = 0;
    g_owner.runtime_clock_lock = 0;
    g_worker_calls = 0;
    for (int i = 0; i < 5; i++)
        g_worker_args[i] = 0;
}

static void test_aer_admits_software_destroy_only(void)
{
    struct nv_rs_pci pci = {0};

    reset_owner();
    g_owner.aer_recovering = true;

    /* Ordinary clock requests remain refused while AER recovery is active. */
    assert(nv_rs_runtime_request_clock(&pci, 0x1111, 0x2222, 0x12, 0xffffffffu, false) == 0x56);
    assert(g_worker_calls == 0);
    assert(!g_owner.runtime_clock_pending);
    assert(!g_owner.runtime_clock_busy);

    /* A destroy is software-only and must still reach the parked worker so the
     * subdevice's boost owner is released before its handle is reused. */
    assert(nv_rs_runtime_request_clock(&pci, 0x1111, 0x2222, 0, 0, true) == 0);
    assert(g_worker_calls == 1);
    assert(g_worker_args[0] == 0x1111);
    assert(g_worker_args[1] == 0x2222);
    assert(g_worker_args[2] == 0);
    assert(g_worker_args[3] == 0);
    assert(g_worker_args[4] == 1);
    assert(!g_owner.runtime_clock_pending);
    assert(!g_owner.runtime_clock_busy);
    assert(g_owner.runtime_clock_lock == 0);

    /* A destroy is still refused once the worker is not parked or is stopping:
     * the runtime stop drops its clock and recorded owners itself. */
    reset_owner();
    g_owner.aer_recovering = true;
    g_owner.runtime_parked = false;
    assert(nv_rs_runtime_request_clock(&pci, 0x1111, 0x2222, 0, 0, true) == 0x56);
    assert(g_worker_calls == 0);

    reset_owner();
    g_owner.aer_recovering = true;
    g_owner.runtime_stop_req = true;
    assert(nv_rs_runtime_request_clock(&pci, 0x1111, 0x2222, 0, 0, true) == 0x56);
    assert(g_worker_calls == 0);

    /* With clock control disabled, a destroy still goes to the worker while an
     * ordinary request keeps the original no-op reply. */
    reset_owner();
    assert(nv_rs_runtime_request_clock(&pci, 0x1111, 0x2222, 0x12, 0xffffffffu, false) == 0);
    assert(g_worker_calls == 0);
    assert(nv_rs_runtime_request_clock(&pci, 0x1111, 0x2222, 0, 0, true) == 0);
    assert(g_worker_calls == 1);
}
"""


class RuntimeClockAerDestroyTests(unittest.TestCase):
    def test_aer_destroy_admission(self) -> None:
        harness = (
            FIXTURE
            + "\n"
            + extract_function("nv_rs_runtime_request_clock")
            + "\n"
            + r"""
int main(void)
{
    test_aer_admits_software_destroy_only();
    return 0;
}
"""
        )
        with tempfile.TemporaryDirectory(prefix="nv-runtime-clock-aer-") as tmp:
            src = pathlib.Path(tmp) / "harness.c"
            binary = pathlib.Path(tmp) / "test"
            src.write_text(harness, encoding="utf-8")
            compile_res = subprocess.run(
                ["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", str(src), "-o", str(binary)],
                check=False,
                capture_output=True,
                text=True,
                timeout=60,
            )
            self.assertEqual(
                compile_res.returncode,
                0,
                f"compile failed:\n{compile_res.stderr}",
            )
            run_res = subprocess.run(
                [str(binary)],
                check=False,
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(
                run_res.returncode,
                0,
                f"test failed:\nstdout:\n{run_res.stdout}\nstderr:\n{run_res.stderr}",
            )


if __name__ == "__main__":
    unittest.main()
