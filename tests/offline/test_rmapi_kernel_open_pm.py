#!/usr/bin/env python3
"""An in-kernel open (nvidia_rs_modeset) takes one runtime-PM usage reference and its close returns exactly that one.
A close whose attachment is stale must not release a reference, or an open, of the GPU now at the same minor.
Compiles the real open, close and attachment functions of rmapi_node.c against counting stubs."""

from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

if str(Path(__file__).resolve().parents[2] / "tests/vm") not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests/vm"))
from cc_helper import cc_cmd  # noqa: E402

SOURCE = (Path(__file__).resolve().parents[2] / "kernel-open/nvidia/rmapi_node.c").read_text()
NAMES = [
    "static u64 nv_rs_rmapi_attachment(int minor)",
    "static void nv_rs_rmapi_start_done(",
    "static bool nv_rs_rmapi_node_is_same(",
    "bool nv_rs_rmapi_kernel_gpu_starts(u32 gpu_id)\n{",
    "int nv_rs_rmapi_kernel_open_gpu(",
    "void nv_rs_rmapi_kernel_close_gpu(",
]

FIXTURE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
typedef uint64_t u64; typedef uint32_t u32; typedef uint8_t u8; typedef int atomic_t;
#define NV_RS_RMAPI_MAX_GPUS 4
#define WARN_ON(c) assert(!(c))
#define atomic_inc(a) (++*(a))
#define atomic_dec_and_test(a) (--*(a) == 0)
#define wake_up_all(q) ((void)(q))
#define lockdep_assert_held(l) assert(*(l) == 1)
struct nv_rs_pci { int refs, usage, wake_error; };
struct nv_rs_gpu_owner { struct nv_rs_pci *pci; };
struct nv_rs_rmapi_gpu_node {
    bool live; struct nv_rs_gpu_owner *owner; unsigned int generation; atomic_t runtime_start_users;
};
static struct nv_rs_rmapi_gpu_node nv_rs_rmapi_gpu_nodes[NV_RS_RMAPI_MAX_GPUS];
static int nv_rs_rmapi_lock, nv_rs_rmapi_owner_wq;
static void *nv_rs_rmapi_state = &nv_rs_rmapi_lock;
static void nv_rs_rmapi_lock_acquire(void) { assert(!nv_rs_rmapi_lock); nv_rs_rmapi_lock = 1; }
static void mutex_unlock(int *lock) { assert(*lock); *lock = 0; }
static struct nv_rs_pci *nv_rs_gpu_owner_pci_get(struct nv_rs_gpu_owner *o)
{ assert(nv_rs_rmapi_lock); if (!o || !o->pci) return NULL; o->pci->refs++; return o->pci; }
static void nv_rs_pci_put(struct nv_rs_pci *p) { if (p) assert(p->refs-- > 0); }
/* Both can sleep on a resume or suspend whose callbacks take nv_rs_rmapi_lock. */
static int nv_rs_pci_power_get(struct nv_rs_pci *p)
{ assert(!nv_rs_rmapi_lock); if (p->wake_error) return p->wake_error; p->usage++; return 0; }
static void nv_rs_pci_power_put_autosuspend(struct nv_rs_pci *p)
{ assert(!nv_rs_rmapi_lock && p->refs > 0 && p->usage > 0); p->usage--; }
static bool engines = true;
static bool nv_rs_runtime_engines(void) { return engines; }
static int start_rc, open_rc, opens, external;
static bool rebound_by_start;       /* removed and bound again while the open waits for the start */
static int nv_rs_gpu_owner_runtime_start(struct nv_rs_gpu_owner *o)
{ assert(o->pci->usage > 0); nv_rs_rmapi_gpu_nodes[1].generation += rebound_by_start; return start_rc; }
static int nv_rs_rmapi_gpu_minor(void *s, u32 d, u8 b, u8 l) { (void)s; (void)d; (void)l; return b == 1 ? 1 : -ENODEV; }
static int nv_rs_rmapi_gpu_open(void *s, u32 m) { (void)s; assert(m == 1); if (!open_rc) opens++; return open_rc; }
static void nv_rs_rmapi_gpu_release(void *s, u32 m) { (void)s; assert(m == 1 && opens > 0); opens--; }
static int nv_rs_rmapi_gpu_external_client(void *s, u32 m, int open)
{ (void)s; (void)m; external += open ? 1 : -1; return 0; }
static void nv_rs_rmapi_read_attach_registers(struct nv_rs_rmapi_gpu_node *n, u32 m) { (void)m; assert(n->owner == NULL || n->owner->pci->usage > 0); }

@FUNCTIONS@

static struct nv_rs_rmapi_gpu_node *const node = &nv_rs_rmapi_gpu_nodes[1];

static void balanced(const struct nv_rs_pci *pci, int held)
{
    assert(pci->usage == held && opens == held && pci->refs == 0);
    assert(node->runtime_start_users == 0 && !nv_rs_rmapi_lock);
}

static void failed(struct nv_rs_pci *pci, int expected)
{
    u64 at = 0;

    assert(nv_rs_rmapi_kernel_open_gpu(0x100, true, &at) == expected);
    balanced(pci, 0);
    assert(external == 0);
}

int main(void)
{
    struct nv_rs_pci pci = { 0 }, next_pci = { 0 };
    struct nv_rs_gpu_owner owner = { &pci }, next_owner = { &next_pci };
    u64 a = 0, b = 0, next = 0;

    *node = (struct nv_rs_rmapi_gpu_node){ .live = true, .owner = &owner, .generation = 7 };
    assert(nv_rs_rmapi_kernel_gpu_starts(0x100) && !nv_rs_rmapi_kernel_gpu_starts(0x200));
    assert(nv_rs_rmapi_kernel_open_gpu(0x200, false, &a) == -ENODEV);

    /* one reference per open, one per close */
    assert(!nv_rs_rmapi_kernel_open_gpu(0x100, false, &a));
    balanced(&pci, 1);
    assert(!nv_rs_rmapi_kernel_open_gpu(0x100, true, &b) && a == b && external == 1);
    balanced(&pci, 2);
    nv_rs_rmapi_kernel_close_gpu(b, true);
    balanced(&pci, 1);
    nv_rs_rmapi_kernel_close_gpu(a, false);
    balanced(&pci, 0);
    assert(external == 0);

    /* runtime_engines=0: nothing starts, the GPU is still held awake */
    engines = false;
    assert(!nv_rs_rmapi_kernel_gpu_starts(0x100));
    assert(!nv_rs_rmapi_kernel_open_gpu(0x100, false, &a));
    balanced(&pci, 1);
    nv_rs_rmapi_kernel_close_gpu(a, false);
    balanced(&pci, 0);
    engines = true;

    /* every failure after the wake returns the reference */
    pci.wake_error = -EIO;
    failed(&pci, -EIO);
    pci.wake_error = 0;
    start_rc = -EPROTO;
    failed(&pci, -EPROTO);
    start_rc = 0;
    open_rc = -EBUSY;
    failed(&pci, -EBUSY);
    open_rc = 0;
    rebound_by_start = true;
    failed(&pci, -ENODEV);
    rebound_by_start = false;
    owner.pci = NULL;                               /* the PCI owner is being removed */
    failed(&pci, -ENODEV);
    owner.pci = &pci;

    /* the GPU was replaced at its minor: the old attachment names nothing, dead or live */
    assert(!nv_rs_rmapi_kernel_open_gpu(0x100, false, &a));
    nv_rs_rmapi_kernel_close_gpu(a, false);
    node->live = false;
    nv_rs_rmapi_kernel_close_gpu(a, false);
    balanced(&pci, 0);
    *node = (struct nv_rs_rmapi_gpu_node){ .live = true, .owner = &next_owner, .generation = node->generation + 1 };
    assert(!nv_rs_rmapi_kernel_open_gpu(0x100, true, &next) && next != a);
    nv_rs_rmapi_kernel_close_gpu(a, true);
    balanced(&next_pci, 1);
    assert(external == 1 && pci.usage == 0);
    nv_rs_rmapi_kernel_close_gpu(next, true);
    balanced(&next_pci, 0);

    /* ids that no open handed out */
    nv_rs_rmapi_kernel_close_gpu(0, false);
    nv_rs_rmapi_kernel_close_gpu((u64)(NV_RS_RMAPI_MAX_GPUS + 1) << 32, false);
    nv_rs_rmapi_kernel_close_gpu(~0ULL, false);
    balanced(&next_pci, 0);
    return 0;
}
"""


def function(start):
    return re.search(rf"(?m)^{re.escape(start)}[\s\S]*?\n\}}\n", SOURCE).group()


class KernelOpenPmTest(unittest.TestCase):
    def test_each_close_returns_the_reference_of_its_open(self):
        code = FIXTURE.replace("@FUNCTIONS@", "\n".join(function(n) for n in NAMES))
        with tempfile.TemporaryDirectory() as tmp:
            src, exe = Path(tmp) / "t.c", Path(tmp) / "t"
            src.write_text(code)
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Wextra", "-Werror", "-fsanitize=address,undefined",
                            src, "-o", exe], check=True)
            subprocess.run([exe], check=True, timeout=15)


if __name__ == "__main__":
    unittest.main()
