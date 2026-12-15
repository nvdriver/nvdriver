"""Compile the driver's actual PM gate against an offline peer-lease model."""
from pathlib import Path
import tempfile
import subprocess

root = Path(__file__).resolve().parents[1]
pci = (root / "kernel-open/nvidia/pci_driver.c").read_text()
uvm = (root / "kernel-open/nvidia/uvm_node.c").read_text()


def body(text, name):
    start = text.rindex("\n" + name) + 1
    return text[start:text.index("\n}", start) + 2]


model = r"""
#include <stdbool.h>
#include <stdio.h>
#include <assert.h>
struct bus { unsigned number; };
struct pci_dev { bool member; struct bus *bus; };
static unsigned long nv_peer_pm_holds;
static int provider_calls;
#define BIT(n) (1UL << (n))
#define pcim_p2pdma_init(d) (++provider_calls, 0)
static int nv_peer_active, nv_peer_gate;
static bool nv_peer_blocked;
#define nv_peer_member(d) ((d)->member)
#define mutex_lock(p) assert(!(*(p))++)
#define mutex_unlock(p) assert((*(p))-- == 1)
#define atomic_read(p) (*(p))
#define WRITE_ONCE(a,b) ((a)=(b))
"""
model += body(uvm, "bool nv_rs_peer_block_endpoint(")
for name in ("static bool nv_peer_pair_suspended(", "bool nv_rs_peer_pm_busy(", "void nv_rs_peer_pm_done(", "int nv_rs_peer_provider_init("):
    model += "\n" + body(uvm, name)
model += """
static int asleep, runtime;
#define nv_rs_gpu_pm_is_suspended(gpu) asleep
#define nv_rs_gpu_pm_is_runtime_suspended(gpu) runtime
""" + body(pci, "static void nv_rs_pm_reopen_peer_if_active(")
model += r"""
int main(void) {
    struct bus a = {0x21}, b = {0x29};
    struct pci_dev gpu = {true, &a}, second = {true, &b}, other = {false, &b};
    assert(!nv_rs_peer_provider_init(&other) && provider_calls == 0);
    assert(!nv_rs_peer_provider_init(&gpu) && provider_calls == 1);
    nv_peer_active = 1;
    assert(!nv_rs_peer_pm_busy(&other));
    assert(nv_rs_peer_pm_busy(&gpu));
    if (nv_peer_blocked) {
        puts("FAIL refusing suspend invalidated an existing lease");
        return 1;
    }
    assert(!nv_peer_gate && !nv_peer_pm_holds);
    nv_peer_active = 0;
    assert(!nv_rs_peer_pm_busy(&gpu) && !nv_rs_peer_pm_busy(&second));
    assert(nv_peer_pm_holds == (BIT(0) | BIT(8)));
    asleep = runtime = 1;
    nv_rs_pm_reopen_peer_if_active(&gpu, 0);
    asleep = 0;
    nv_rs_pm_reopen_peer_if_active(&gpu, 0);
    assert(nv_peer_pm_holds == (BIT(0) | BIT(8)));
    runtime = 0;
    nv_rs_pm_reopen_peer_if_active(&gpu, 0);
    assert(nv_peer_pm_holds == BIT(8));
    struct bus c = {0x28};
    struct pci_dev third = {true, &c};
    assert(nv_peer_pair_suspended(&gpu, &second));
    assert(nv_peer_pair_suspended(&second, &gpu));
    assert(!nv_peer_pair_suspended(&third, &gpu));
    nv_rs_peer_pm_done(&second);
    assert(!nv_peer_pm_holds && !nv_peer_blocked);
    assert(!nv_rs_peer_pm_busy(&third));
    assert(nv_peer_pair_suspended(&third, &second));
    assert(!nv_peer_pair_suspended(&gpu, &second));
    nv_rs_peer_pm_done(&third);
    nv_peer_active = 1;
    assert(nv_rs_peer_block_endpoint(&gpu));
    nv_rs_peer_pm_done(&gpu);
    assert(nv_peer_blocked);
    assert(nv_rs_peer_pm_busy(&gpu) && nv_peer_blocked);
    return 0;
}
"""
with tempfile.TemporaryDirectory() as t:
    exe = Path(t)/"test"
    subprocess.run(["cc", "-Wall", "-Werror", "-x", "c", "-", "-o", exe],
                   input=model, text=True, check=True)
    subprocess.run([exe], check=True)
assert "nv_peer_pair_suspended(" in body(uvm, "static int nv_peer_map_locked(")
for name in ("nv_rs_pm_do_suspend", "nv_rs_pmops_runtime_suspend"):
    assert "nv_rs_peer_pm_busy(pdev)" in body(pci, "static int " + name + "(")
for name in ("nv_rs_aer_error_detected", "nv_rs_aer_slot_reset"):
    assert "nv_rs_peer_block_endpoint(pdev)" in body(pci, "static pci_ers_result_t " + name + "(")
print("PASS busy PM refusal preserves leases, fatal transitions remain terminal")

# A new enough header may still ship with CONFIG_PCI_P2PDMA unset. In
# that case the kernel provider initializer is a stub returning -EOPNOTSUPP.
# Exercise the driver's feature selection and stubs without any provider API.
gate = uvm[uvm.index("#if __has_include(<linux/dma-buf-mapping.h>)"):]
gate = gate[:gate.index("#endif")+len("#endif")]
stubs = uvm.split("#if !NV_RS_HAS_PEER_DMA", 1)[1].split("#else", 1)[0]
with tempfile.TemporaryDirectory() as t:
    inc = Path(t)/"linux"
    inc.mkdir()
    (inc/"dma-buf-mapping.h").touch()
    (inc/"dma-buf.h").touch()
    src = """
#include <stdbool.h>
#include <errno.h>
#define IS_ENABLED(config) 0
typedef unsigned int u32;
typedef unsigned long long u64;
struct pci_dev;
""" + gate + "\n#if !NV_RS_HAS_PEER_DMA\n" + stubs + """
#endif
int main(void) {
    return nv_rs_peer_provider_init(0) || nv_rs_native_mask() || nv_rs_peer_pm_busy(0);
}
"""
    exe = Path(t)/"no-provider"
    for has_header in (True, False):
        if not has_header:
            (inc/"dma-buf-mapping.h").unlink()
        subprocess.run(["cc", "-Wall", "-Werror", "-I", t, "-x", "c", "-", "-o", exe],
                       input=src, text=True, check=True)
        subprocess.run([exe], check=True)
print("PASS provider-disabled and older-kernel stubs permit normal GPU probe")
