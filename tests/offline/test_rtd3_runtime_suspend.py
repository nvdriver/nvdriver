#!/usr/bin/env python3
"""The runtime-suspend callback asks for the video memory in use, refuses when it cannot learn it, and passes it to the
suspend decision. Runs the real nv_rs_pmops_runtime_suspend() (pci_driver.c) and nv_rs_rmapi_node_vram_used()
(rmapi_node.c). The decision itself is mocked with the rule of PmState::vram_keeps_d0: memory in use refuses."""

from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

if str(Path(__file__).resolve().parents[2] / "tests/vm") not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests/vm"))
from cc_helper import cc_cmd  # noqa: E402

NVIDIA = Path(__file__).resolve().parents[2] / "kernel-open/nvidia"
FIXTURE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
typedef uint32_t u32; typedef uint64_t u64; typedef uint8_t u8;
#define NV_RS_RMAPI_MAX_GPUS 32
#define PCI_SLOT(d) ((d) >> 3)
#define to_pci_dev(d) ((struct pci_dev *)(d))
struct device { int last_busy; };
struct pci_bus { u8 number; };
struct nv_rs_gpu_owner { bool locked, active, parked; };
struct pci_dev { struct device dev; struct pci_bus *bus; u32 devfn; struct nv_rs_gpu_owner *owner; };
struct mutex { bool held; };

static struct {
    bool owner_busy, node_busy, gone, asleep;
    u64 vram, empty_root;
    int query, decision, teardown, resume;
} in;
static struct { int decided, alive, lost, revoked, resumed; } out;

static struct mutex nv_rs_rmapi_lock;
static void *nv_rs_rmapi_state;
static struct { bool live; u32 gpu_id; } nv_rs_rmapi_gpu_nodes[NV_RS_RMAPI_MAX_GPUS] = { [2] = { true, 0x300 } };

static bool mutex_trylock(struct mutex *m) { if (in.node_busy) return false; assert(!m->held); return m->held = true; }
static void mutex_unlock(struct mutex *m) { assert(m->held); m->held = false; }
static int pci_domain_nr(struct pci_bus *b) { (void)b; return 0; }
static int nv_rs_rmapi_gpu_minor(void *s, u32 domain, u32 bus, u32 slot)
{ assert(s && nv_rs_rmapi_lock.held && !domain && bus == 3 && !slot); return 2; }
static void nv_rs_uvm_hmm_roots_trim(void) { assert(nv_rs_rmapi_lock.held); in.empty_root = 0; }
static int nv_rs_rmapi_video_allocated_bytes(void *s, u32 id, u64 *bytes)
{ assert(s && nv_rs_rmapi_lock.held && id == 0x300); if (!in.query) *bytes = in.vram + in.empty_root; return in.query; }

static void *pci_get_drvdata(struct pci_dev *p) { return p->owner; }
static void pm_runtime_mark_last_busy(struct device *d) { d->last_busy++; }
static bool nv_rs_gpu_owner_trylock_diagnostic_open(struct nv_rs_gpu_owner *o)
{ if (in.owner_busy) return false; assert(!o->locked); return o->locked = true; }
static void nv_rs_gpu_owner_unlock_diagnostic_open(struct nv_rs_gpu_owner *o) { assert(o->locked); o->locked = false; }
static void *nv_rs_gpu_owner_state(struct nv_rs_gpu_owner *o) { return o; }
static bool nv_rs_gpu_owner_runtime_active(struct nv_rs_gpu_owner *o) { return o->active; }
static bool *nv_rs_gpu_owner_runtime_pm_parked(struct nv_rs_gpu_owner *o) { return &o->parked; }
static u32 nv_rs_pdev_gpu_id(struct pci_dev *p) { return p->bus->number << 8; }
static bool nv_rs_ga10x_asleep(u32 id) { assert(id == 0x300); return in.asleep; }
static int nv_rs_gpu_pm_runtime_suspend(void *gpu, bool active, const bool *parked, u64 used)
{
    struct nv_rs_gpu_owner *o = gpu;
    assert(o->locked && !nv_rs_rmapi_lock.held && active == o->active && parked == &o->parked);
    out.decided++;
    return used ? -EBUSY : in.decision;
}
static int nv_rs_gpu_pm_verify_alive(void *gpu) { (void)gpu; return in.gone ? -ENODEV : 0; }
static void nv_rs_rmapi_revoke_runtime_userd(u32 id, bool runtime) { assert(id == 0x300 && runtime); out.revoked++; }
static int nv_rs_pm_suspend_lost(struct pci_dev *p, struct nv_rs_gpu_owner *o, u32 id, bool runtime)
{ assert(p && o->locked && id == 0x300 && runtime && out.revoked); out.lost++; return in.teardown; }
static int nv_rs_pm_suspend_alive(struct pci_dev *p, struct nv_rs_gpu_owner *o, u32 id, bool runtime)
{ assert(p && o->locked && id == 0x300 && runtime); out.alive++; return in.teardown; }
static int nv_rs_pmops_runtime_resume(struct device *d) { assert(d); out.resumed++; return in.resume; }

@FUNCTIONS@
/* Suspends once; a refusal must renew last_busy, so that the PM core tries again. */
static int suspend(bool refused)
{
    static struct pci_bus bus = { 3 };
    struct nv_rs_gpu_owner owner = { .active = true, .parked = true };
    struct pci_dev gpu = { .bus = &bus, .owner = &owner };
    int result;

    out = (typeof(out)){ 0 };
    result = nv_rs_pmops_runtime_suspend(&gpu.dev);
    assert(!owner.locked && !nv_rs_rmapi_lock.held);
    assert(gpu.dev.last_busy == refused);
    return result;
}

#define GIVEN(...) (in = (typeof(in)){ .decision = 1, __VA_ARGS__ })

int main(void)
{
    struct pci_dev no_owner = { 0 };

    assert(nv_rs_pmops_runtime_suspend(&no_owner.dev) == 0);
    nv_rs_rmapi_state = &nv_rs_rmapi_state;

    GIVEN();
    assert(suspend(false) == 0 && out.alive == 1 && !out.lost && !out.revoked && !out.resumed);
    GIVEN(.vram = 1);
    assert(suspend(true) == -EBUSY && out.decided == 1 && !out.alive);
    GIVEN(.empty_root = 2 << 20);                   /* an HMM root without pages is given back first */
    assert(suspend(false) == 0 && out.alive == 1);
    GIVEN(.vram = 1ull << 32);                      /* not cut to 32 bits */
    assert(suspend(true) == -EBUSY && !out.alive);

    /* the video memory in use is not known: nothing is decided or torn down */
    GIVEN(.node_busy = true);
    assert(suspend(true) == -EAGAIN && !out.decided && !out.alive);
    GIVEN(.query = -ENOMEM);
    assert(suspend(true) == -EAGAIN && !out.decided && !out.alive);
    GIVEN(.owner_busy = true);
    assert(suspend(true) == -EBUSY && !out.decided && !out.alive);

    GIVEN(.asleep = true);                          /* its saved state still waits to be restored */
    assert(suspend(true) == -EBUSY && !out.decided && !out.alive);

    GIVEN(.decision = 0);
    assert(suspend(false) == 0 && !out.alive);
    GIVEN(.decision = -EAGAIN);
    assert(suspend(true) == -EAGAIN && !out.alive);
    GIVEN(.decision = -ENODEV);
    assert(suspend(false) == -EIO && !out.alive);

    GIVEN(.gone = true);
    assert(suspend(false) == 0 && out.revoked == 1 && out.lost == 1 && !out.alive);
    GIVEN(.teardown = -EIO);
    assert(suspend(false) == -EBUSY && out.resumed == 1);
    GIVEN(.teardown = -EIO, .resume = -EIO);
    assert(suspend(false) == -EIO && out.resumed == 1);
    return 0;
}
"""


def function(name, start):
    return re.search(rf"(?m)^{re.escape(start)}[^;{{]*\n\{{[\s\S]*?\n\}}\n", (NVIDIA / name).read_text()).group()


class RuntimeSuspendTest(unittest.TestCase):
    def test_video_memory_in_use_refuses_the_suspend(self):
        code = FIXTURE.replace("@FUNCTIONS@", "\n".join([
            function("rmapi_node.c", "int nv_rs_rmapi_node_vram_used("),
            function("pci_driver.c", "static int nv_rs_pmops_runtime_suspend("),
        ]))
        with tempfile.TemporaryDirectory() as tmp:
            src, exe = Path(tmp) / "t.c", Path(tmp) / "t"
            src.write_text(code)
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Wextra", "-Werror", "-Wno-override-init",
                            "-fsanitize=address,undefined", src, "-o", exe], check=True)
            subprocess.run([exe], check=True, timeout=15)


if __name__ == "__main__":
    unittest.main()
