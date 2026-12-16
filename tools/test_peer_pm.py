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
#include <errno.h>
#include <assert.h>
struct bus { unsigned number; };
struct pci_dev { unsigned vendor; struct bus *bus; unsigned device, devfn, dev; };
struct nv_rs_pci { int error; };
static int nv_rs_uvm_lock, rm_lock, retired;
#define nv_rs_rmapi_node_lock() mutex_lock(&rm_lock)
#define nv_rs_rmapi_node_unlock() mutex_unlock(&rm_lock)
#define nv_rs_pci_quiesce_dma(p) ((p)->error)
#define nv_rs_uvm_retire_gpu_page_trees(d) do { assert(rm_lock && nv_rs_uvm_lock); retired++; } while(0)
#define dev_warn(...) ((void)0)
typedef unsigned u32;
typedef unsigned short u16;
static u16 devsta;
static int read_error;
#define PCI_EXP_DEVSTA_TRPND 0x20
#define pci_is_pcie(p) true
#define pcie_capability_read_word(dev, reg, out) (*(out) = devsta, read_error)
static unsigned tu116_native_mask = 1, force_p2p = 0x11;
static bool peer_route_probe, peer_vmm_read, peer_vmm_relay;
struct nv_peer_buf { struct pci_dev *owner, *requester; bool invalid; unsigned slot, status_errors; void *sgt, *att, *buf; };
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define to_pci_dev(p) (p)
#define pci_channel_offline(d) false
#define pci_dev_is_disconnected(d) false
#define PCI_VENDOR_ID_NVIDIA 1
#define pci_domain_nr(b) 0
#define READ_ONCE(v) (v)
static struct nv_peer_buf *nv_peer_slots[20];
static unsigned long nv_peer_pm_holds;
static int provider_calls;
#define BIT(n) (1UL << (n))
#define pcim_p2pdma_init(d) (++provider_calls, 0)
static int nv_peer_refs[9], nv_peer_gate;
typedef int atomic_t;
static atomic_t nv_peer_inbound[9];
static unsigned unmaps, detaches, wakes, attempts;
#define atomic_dec_and_test(v) (!--*(v))
#define wake_up_all(queue) (++wakes)
#define lockdep_assert_held(p) assert(*(p))
#define dma_buf_unmap_attachment_unlocked(att,sgt,dir) (++unmaps)
#define dma_buf_detach(buf,att) (++detaches)
#define min(a,b) ((a)<(b)?(a):(b))
#define dev_warn_ratelimited(...) ((void)0)
#define wait_event_timeout(q,condition,t) (assert(!rm_lock && !nv_rs_uvm_lock && !nv_peer_gate), (condition))
static void nv_rs_uvm_withdraw_provider(unsigned gpu);
static unsigned long nv_peer_blocked;
#define mutex_lock(p) assert(!(*(p))++)
#define mutex_unlock(p) assert((*(p))-- == 1)
#define atomic_read(p) (*(p))
#define WRITE_ONCE(a,b) ((a)=(b))
"""
model += body((root / "kernel-open/nvidia/rmapi_node.c").read_text(), "bool nv_rs_native_policy_enabled(")
for name in ("u32 nv_rs_native_mask(", "static int nv_peer_slot(", "static int nv_peer_lab_slot(", "static bool nv_peer_member(", "bool nv_rs_peer_block_endpoint(", "void nv_rs_peer_retire_requester("):
    model += "\n" + body(uvm, name)
for name in ("static bool nv_peer_registered(", "bool nv_rs_peer_endpoints_open(", "static bool nv_peer_endpoint(", "bool nv_rs_peer_drainable(", "int nv_rs_peer_read_status(", "bool nv_rs_peer_valid(",
             "static bool nv_peer_pair_suspended(", "bool nv_rs_peer_pm_busy(", "void nv_rs_peer_pm_done(", "int nv_rs_peer_provider_init(",
             "static void nv_peer_detach_dma(", "bool nv_rs_peer_withdraw_dma(", "void nv_rs_peer_withdraw_provider("):
    model += "\n" + body(uvm, name)
model += """
static int asleep, runtime;
#define nv_rs_gpu_pm_is_suspended(gpu) asleep
#define nv_rs_gpu_pm_is_runtime_suspended(gpu) runtime
""" + body(pci, "static void nv_rs_pm_reopen_peer_if_active(")
model += r"""
static void nv_rs_uvm_withdraw_provider(unsigned gpu)
{
    assert(rm_lock && nv_rs_uvm_lock && !nv_peer_gate && gpu == 0x2100);
    if (++attempts == 1) return;
    mutex_lock(&nv_peer_gate);
    assert(nv_rs_peer_withdraw_dma(nv_peer_slots[9]));
    mutex_unlock(&nv_peer_gate);
}
int main(void) {
    struct bus a = {0x21}, b = {0x29};
    struct pci_dev gpu = {true, &a, 0x21c4}, second = {true, &b, 0x21c4}, other = {false, &b};
    struct bus c = {0x28};
    struct pci_dev third = {true, &c, 0x21c4};
    assert(nv_peer_member(&gpu) && nv_peer_member(&second));
    assert(!nv_peer_member(&third) && !nv_rs_peer_block_endpoint(&third));
    assert(!nv_rs_peer_provider_init(&third) && provider_calls == 0);
    force_p2p = 0;
    assert(!nv_peer_member(&gpu) && !nv_peer_member(&second));
    force_p2p = 0x200;
    assert(!nv_peer_member(&gpu));
    force_p2p = 0x11;
    tu116_native_mask = 31;
    assert(!nv_rs_peer_provider_init(&other) && provider_calls == 0);
    assert(!nv_rs_peer_provider_init(&gpu) && provider_calls == 1);
    nv_peer_refs[0] = 1;
    assert(!nv_rs_peer_pm_busy(&other));
    assert(nv_rs_peer_pm_busy(&gpu));
    if (nv_peer_blocked) {
        puts("FAIL refusing suspend invalidated an existing lease");
        return 1;
    }
    assert(!nv_peer_gate && !nv_peer_pm_holds);
    nv_peer_refs[0] = 0;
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

    assert(nv_peer_pair_suspended(&gpu, &second));
    assert(nv_peer_pair_suspended(&second, &gpu));
    assert(!nv_peer_pair_suspended(&third, &gpu));
    nv_rs_peer_pm_done(&second);
    assert(!nv_peer_pm_holds && !nv_peer_blocked);
    assert(!nv_rs_peer_pm_busy(&third));
    assert(nv_peer_pair_suspended(&third, &second));
    assert(!nv_peer_pair_suspended(&gpu, &second));
    nv_rs_peer_pm_done(&third);
    nv_peer_refs[0] = 1;
    struct nv_peer_buf inbound = { &gpu, &second, .slot = 9 }, outbound = { &second, &gpu, .slot = 19 };
    inbound.sgt = inbound.att = &inbound;
    outbound.sgt = outbound.att = &outbound;
    nv_peer_inbound[0] = nv_peer_inbound[8] = 1;
    assert(nv_peer_lab_slot(9, NULL) == 9);
    nv_peer_slots[9] = &inbound;
    assert(nv_peer_lab_slot(9, NULL) < 0 && nv_peer_lab_slot(9, &outbound) < 0);
    assert(nv_peer_lab_slot(9, &inbound) == 19);
    nv_peer_slots[19] = &outbound;
    assert(nv_peer_lab_slot(9, &inbound) < 0);
    nv_peer_slots[9] = NULL;
    assert(nv_peer_lab_slot(9, &outbound) == 9);
    assert(!nv_rs_peer_valid(&inbound) && nv_rs_peer_valid(&outbound));
    nv_peer_slots[9] = &outbound;
    assert(!nv_rs_peer_valid(&inbound));
    nv_peer_slots[9] = &inbound;
    assert(nv_rs_peer_valid(&inbound) && nv_rs_peer_valid(&outbound));
    assert(nv_rs_peer_read_status(&outbound) == 0);
    devsta = PCI_EXP_DEVSTA_TRPND;
    assert(nv_rs_peer_read_status(&outbound) == 1);
    read_error = 1;
    assert(nv_rs_peer_read_status(&outbound) == 2);
    read_error = 0;
    devsta = 0;
    assert(nv_rs_peer_read_status(&outbound) == 0);
    devsta = 0xffff;
    for (int i = 0; i < 3; ++i)
        assert(nv_rs_peer_read_status(&outbound) == 2);
    assert(nv_rs_peer_read_status(&outbound) == -EIO);
    devsta = 0;
    assert(nv_rs_peer_read_status(&outbound) == 0);
    mutex_lock(&nv_peer_gate);
    assert(!nv_rs_peer_withdraw_dma(&inbound));
    mutex_unlock(&nv_peer_gate);
    assert(nv_rs_peer_endpoints_open(0x2100, 0x2900));
    assert(nv_rs_peer_block_endpoint(&gpu));
    assert(!nv_rs_peer_endpoints_open(0x2100, 0x2900));
    assert(!nv_rs_peer_endpoints_open(0x2900, 0x2100));
    assert(nv_rs_peer_endpoints_open(0x2800, 0x2900));
    assert(nv_rs_peer_read_status(&outbound) == -ENODEV);
    assert(!nv_rs_peer_valid(&inbound) && !nv_rs_peer_valid(&outbound));
    assert(nv_rs_peer_drainable(&inbound) && !nv_rs_peer_drainable(&outbound));
    nv_rs_peer_withdraw_provider(&gpu, 0x2100);
    assert(attempts == 2 && !nv_peer_inbound[0] && nv_peer_inbound[8] == 1);
    assert(!inbound.sgt && !inbound.att && outbound.sgt && outbound.att);
    assert(nv_rs_peer_drainable(&inbound) && nv_peer_refs[0] == 1);
    nv_peer_detach_dma(&inbound);
    assert(unmaps == 1 && detaches == 1 && wakes == 1);
    nv_rs_peer_pm_done(&gpu);
    assert(nv_peer_blocked == BIT(0));
    assert(!nv_rs_peer_pm_busy(&third));
    struct nv_rs_pci pci = { -1 };
    nv_rs_peer_retire_requester(&gpu, &pci);
    assert(!retired && !nv_peer_gate && !rm_lock && !nv_rs_uvm_lock);
    pci.error = 0;
    nv_rs_peer_retire_requester(&gpu, &pci);
    assert(retired == 1 && !nv_peer_gate && !rm_lock && !nv_rs_uvm_lock);
    assert(nv_rs_peer_provider_init(&gpu) == -EBUSY);
    assert(nv_rs_peer_pm_busy(&gpu) && nv_peer_blocked);
    return 0;
}
"""
with tempfile.TemporaryDirectory() as t:
    exe = Path(t)/"test"
    subprocess.run(["cc", "-Wall", "-Werror", "-x", "c", "-", "-o", exe],
                   input=model, text=True, check=True)
    subprocess.run([exe], check=True)
remove = body(pci, "static void nv_rs_remove(")
assert remove.index("nv_rs_peer_block_endpoint(") < remove.index("nv_rs_peer_withdraw_provider(") < remove.index("nv_rs_rmapi_node_gpu_remove(")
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
struct nv_rs_pci;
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
