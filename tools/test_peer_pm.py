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
static unsigned tu116_native_mask = 1, nv_rs_force_p2p = 0x11;
static bool peer_route_probe, peer_vmm_read, peer_vmm_relay;
struct nv_peer_buf { struct pci_dev *owner, *requester; bool invalid, bulk_held; unsigned long long space; unsigned slot, status_errors; void *sgt, *att, *buf; struct { unsigned len; } vec; };
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define to_pci_dev(p) (p)
#define pci_channel_offline(d) false
#define pci_dev_is_disconnected(d) false
#define PCI_VENDOR_ID_NVIDIA 1
#define pci_domain_nr(b) 0
#define READ_ONCE(v) (v)
typedef unsigned long long u64;
static int nv_peer_active;
#define max(a,b) ((a)>(b)?(a):(b))
#define atomic_inc(p) (++*(p))
#define atomic_dec(p) (--*(p))
#define WARN_ON_ONCE(cond) assert(!(cond))
#define sg_dma_address(sg) 0
#define dma_buf_put(buf) ((void)0)
#define dev_info(...) ((void)0)
#define dev_info_ratelimited(...) ((void)0)
#define pr_info_ratelimited(...) ((void)0)
static unsigned long nv_peer_pm_holds;
static int provider_calls;
#define BIT(n) (1UL << (n))
#define pcim_p2pdma_init(d) (++provider_calls, 0)
static int nv_peer_refs[9], nv_peer_gate;
typedef int atomic_t;
static atomic_t nv_peer_inbound[9], nv_peer_outbound[9];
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
static unsigned long nv_peer_blocked, nv_peer_draining;
#define DEFINE_MUTEX(name) int name
#define mutex_lock(p) assert(!(*(p))++)
#define mutex_unlock(p) assert((*(p))-- == 1)
#define atomic_read(p) (*(p))
#define WRITE_ONCE(a,b) ((a)=(b))
"""
model += uvm[uvm.index("#define NV_PEER_PAIRS"):uvm.index("static int nv_peer_slot(")]
model += body((root / "kernel-open/nvidia/rmapi_node.c").read_text(), "bool nv_rs_native_policy_enabled(")
for name in ("u32 nv_rs_native_mask(", "static int nv_peer_slot(", "static int nv_peer_lab_slot(", "static bool nv_peer_member(", "static bool nv_peer_close_endpoint(", "bool nv_rs_peer_block_endpoint(", "static bool nv_peer_requester_available(", "static bool nv_peer_withdraw_pending(", "void nv_rs_peer_retire_requester("):
    model += "\n" + body(uvm, name)
for name in ("static bool nv_peer_registered(", "bool nv_rs_peer_endpoints_open(", "static bool nv_peer_endpoint(", "static bool nv_peer_fenceable(", "void nv_rs_peer_hold_space(", "bool nv_rs_peer_drainable(", "bool nv_rs_peer_dma_drainable(", "int nv_rs_peer_read_status(", "bool nv_rs_peer_valid(",
             "static bool nv_peer_pair_suspended(", "bool nv_rs_peer_pm_busy(", "void nv_rs_peer_pm_done(", "int nv_rs_peer_provider_init(",
             "static int nv_peer_native_slot(", "static void nv_peer_register_slot(", "static void nv_peer_detach_dma(",
             "void nv_rs_uvm_peer_unmap(", "bool nv_rs_peer_withdraw_dma(", "void nv_rs_peer_withdraw_provider("):
    model += "\n" + body(uvm, name)
model += """
static int asleep, runtime;
#define nv_rs_gpu_pm_is_suspended(gpu) asleep
#define nv_rs_gpu_pm_is_runtime_suspended(gpu) runtime
""" + body(pci, "static void nv_rs_pm_reopen_peer_if_active(")
model += r"""
static struct nv_peer_buf *removing;
static void nv_rs_uvm_withdraw_provider(unsigned gpu)
{
    assert(rm_lock && nv_rs_uvm_lock && !nv_peer_gate && gpu == 0x2100);
    if (removing) {
        assert(!nv_rs_peer_valid(removing) && nv_rs_peer_drainable(removing));
        assert(!nv_rs_peer_endpoints_open(0x2100, 0x2900));
        assert(nv_rs_peer_read_status(removing) == 0);
    }
    if (++attempts == 1) return;
    mutex_lock(&nv_peer_gate);
    assert(nv_rs_peer_withdraw_dma(removing ? removing : nv_peer_slots[0]));
    mutex_unlock(&nv_peer_gate);
}
static void publish(struct nv_peer_buf *p, struct pci_dev *requester, struct pci_dev *owner)
{
    int route = nv_peer_slot(true, requester->bus->number, owner->bus->number);
    int slot = nv_peer_native_slot(route, nv_rs_native_mask());

    assert(slot >= 0);
    p->requester = requester;
    p->owner = owner;
    p->sgt = p->att = p;
    nv_peer_register_slot(p, slot);
    nv_peer_active++;
    assert(nv_rs_peer_valid(p));
}

static void capacity(void)
{
    struct bus buses[] = {{0x21}, {0x25}, {0x26}, {0x27}, {0x28}, {0x29}};
    struct pci_dev gpu[6], *hub = &gpu[5];
    enum {
        shared = NV_PEER_DMA_LIMIT - NV_PEER_ROUTES * NV_PEER_RESERVE,
        max_direction = shared + NV_PEER_RESERVE,
    };
    /* One full module plus the shared capacity reused after withdrawal. */
    struct nv_peer_buf cookies[NV_PEER_DMA_LIMIT + shared] = {0};
    unsigned used = 0;

    for (int i = 0; i < 6; i++)
        gpu[i] = (struct pci_dev){true, &buses[i], 0x21c4};
    mutex_lock(&nv_peer_gate);
    assert(nv_peer_native_slot(-1, 31) < 0 && nv_peer_native_slot(10, 31) < 0);
    assert(nv_peer_native_slot(1, 1) < 0 && nv_peer_native_slot(6, 1) < 0);

    /* A client close only holds matching outbound cookies. An unknown
     * channel holds all old outbound cookies. Neither changes later maps. */
    struct nv_peer_buf old[5] = {0};
    for (int i = 0; i < 3; i++)
        publish(&old[i], hub, gpu);
    old[0].space = 7;
    old[1].space = 8;
    publish(&old[3], gpu, hub);
    old[3].space = 7;
    mutex_unlock(&nv_peer_gate);
    nv_rs_peer_hold_space(0x2900, 7);
    assert(!nv_rs_peer_drainable(&old[0]) && !nv_rs_peer_drainable(&old[2]));
    assert(nv_rs_peer_dma_drainable(&old[0]));
    assert(nv_rs_peer_drainable(&old[1]) && nv_rs_peer_drainable(&old[3]));
    nv_rs_peer_hold_space(0x2900, 0);
    assert(!nv_rs_peer_drainable(&old[1]) && nv_rs_peer_drainable(&old[3]));
    mutex_lock(&nv_peer_gate);
    publish(&old[4], hub, gpu);
    old[4].space = 7;
    assert(nv_rs_peer_drainable(&old[4]));
    for (int i = 0; i < 5; i++)
        nv_rs_uvm_peer_unmap(old[i].requester, &old[i], 0, 0);

    /* Unbound, with all hub requests on one pair. This formerly filled
     * the shared capacity with four unused directions. */
    for (int i = 0; i < 275; i++)
        publish(&cookies[used++], hub, gpu);
    for (int i = 0; i < 5; i++)
        for (int j = 0; j < 137; j++)
            publish(&cookies[used++], &gpu[i], hub);
    assert(used == 960 && nv_peer_attached[0] == 275);
    while (used) {
        struct nv_peer_buf *p = &cookies[--used];
        nv_rs_uvm_peer_unmap(p->requester, p, 0, 0);
    }

    /* Strata UD-IQ3_S reached 976 mappings with three unused directions.
     * Split the 282 hub requests across its two active directions. The
     * next 28->29 mapping used to fail during the final 5->4 handoff. */
    for (int i = 0; i < 282; i++)
        publish(&cookies[used++], hub, &gpu[3 + i % 2]);
    for (int i = 0; i < 5; i++)
        for (int j = 0; j < (i == 4 ? 106 : 147); j++)
            publish(&cookies[used++], &gpu[i], hub);
    assert(used == 976);
    int last = nv_peer_slot(true, 0x28, 0x29);
    assert(nv_peer_native_slot(last, 31) >= 0);
    publish(&cookies[used++], &gpu[4], hub);
    /* Grow past the old module cap and keep all three reserves intact. */
    while (used < NV_PEER_DMA_LIMIT - 3 * NV_PEER_RESERVE) {
        publish(&cookies[used], &gpu[used % 5], hub);
        used++;
    }
    assert(used == 2000 && nv_peer_native_slot(last, 31) < 0);
    assert(nv_peer_native_slot(0, 31) >= 0);
    /* A requester with outbound DMA only must still refuse reset. */
    mutex_unlock(&nv_peer_gate);
    assert(nv_rs_peer_block_endpoint(&gpu[2]));
    nv_peer_blocked = 0;
    mutex_lock(&nv_peer_gate);
    while (used) {
        struct nv_peer_buf *p = &cookies[--used];
        nv_rs_uvm_peer_unmap(p->requester, p, 0, 0);
    }
    assert(!nv_peer_active && unmaps == ARRAY_SIZE(old) + 960 + 2000 && detaches == unmaps);

    /* Saturate one direction, then claim all nine other reserves. */
    while (used < max_direction)
        publish(&cookies[used++], hub, gpu);
    assert(nv_peer_native_slot(0, 31) < 0 && nv_peer_native_slot(0, 1) >= 0);
    for (int i = 1; i < 10; i++) {
        struct pci_dev *outer = &gpu[i % 5];
        for (int j = 0; j < NV_PEER_RESERVE; j++)
            publish(&cookies[used++], i < 5 ? hub : outer, i < 5 ? outer : hub);
        assert(nv_peer_native_slot(i, 31) < 0);
    }
    assert(used == NV_PEER_DMA_LIMIT && !nv_rs_peer_withdraw_dma(cookies));
    mutex_unlock(&nv_peer_gate);
    assert(nv_rs_peer_block_endpoint(gpu));
    mutex_lock(&nv_peer_gate);
    assert(nv_peer_native_slot(1, 31) < 0);
    assert(nv_rs_peer_dma_drainable(cookies));
    assert(nv_rs_peer_withdraw_dma(cookies) && nv_rs_peer_withdraw_dma(cookies));
    assert(!nv_rs_peer_dma_drainable(cookies));
    assert(nv_rs_peer_drainable(cookies) && !nv_rs_peer_valid(cookies));
    assert(nv_peer_attached[0] == max_direction - 1 && nv_peer_refs[0] == max_direction + NV_PEER_RESERVE);
    publish(&cookies[used++], hub, &gpu[1]);
    assert(nv_peer_native_slot(1, 31) < 0 && nv_peer_active == NV_PEER_DMA_LIMIT + 1);
    nv_rs_uvm_peer_unmap(hub, cookies, 0, 0);
    assert(!nv_peer_registered(cookies) && nv_rs_peer_valid(&cookies[NV_PEER_DMA_LIMIT]));
    assert(nv_peer_native_slot(1, 31) < 0 && nv_peer_attached[0] == max_direction - 1);
    /* Withdraw the entire route. The remaining healthy direction can
     * borrow every shared slot while the old cookies stay registered. */
    for (int i = 1; i < max_direction; i++)
        assert(nv_rs_peer_withdraw_dma(&cookies[i]));
    assert(!nv_peer_attached[0] && nv_peer_refs[0] == max_direction + NV_PEER_RESERVE - 1);
    while (used < ARRAY_SIZE(cookies))
        publish(&cookies[used++], hub, &gpu[1]);
    assert(nv_peer_native_slot(1, 31) < 0 && nv_peer_attached[1] == max_direction);
    while (used > 1) {
        struct nv_peer_buf *p = &cookies[--used];
        nv_rs_uvm_peer_unmap(p->requester, p, 0, 0);
    }
    for (int i = 0; i < 10; i++)
        assert(!nv_peer_attached[i]);
    for (int i = 0; i < 9; i++)
        assert(!nv_peer_inbound[i] && !nv_peer_outbound[i] && !nv_peer_refs[i]);
    assert(!nv_peer_active && unmaps == ARRAY_SIZE(old) + 960 + 2000 + ARRAY_SIZE(cookies) && detaches == unmaps);
    mutex_unlock(&nv_peer_gate);
}

int main(void) {
    struct bus a = {0x21}, b = {0x29};
    struct pci_dev gpu = {true, &a, 0x21c4}, second = {true, &b, 0x21c4}, other = {false, &b};
    struct bus c = {0x28};
    struct pci_dev third = {true, &c, 0x21c4};
    tu116_native_mask = 31;
    capacity();
    nv_peer_blocked = unmaps = detaches = wakes = 0;
    tu116_native_mask = 1;
    assert(nv_peer_member(&gpu) && nv_peer_member(&second));
    assert(!nv_peer_member(&third) && !nv_rs_peer_block_endpoint(&third));
    assert(!nv_rs_peer_provider_init(&third) && provider_calls == 0);
    nv_rs_force_p2p = 0;
    assert(!nv_peer_member(&gpu) && !nv_peer_member(&second));
    nv_rs_force_p2p = 0x200;
    assert(!nv_peer_member(&gpu));
    nv_rs_force_p2p = 0x11;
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
    struct nv_peer_buf inbound = { &gpu, &second, .slot = 9 }, outbound = { &second, &gpu, .slot = 19 };
    peer_vmm_read = true;
    inbound.sgt = inbound.att = &inbound;
    outbound.sgt = outbound.att = &outbound;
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
    nv_peer_slots[9] = nv_peer_slots[19] = NULL;
    peer_vmm_read = false;
    mutex_lock(&nv_peer_gate);
    /* Remove a live requester first. Its provider must no longer wait for
     * an attachment once that requester is gone. Retain the backing pin. */
    struct nv_peer_buf one_way = {0};
    publish(&one_way, &gpu, &second);
    mutex_unlock(&nv_peer_gate);
    removing = &one_way;
    nv_rs_peer_withdraw_provider(&gpu, 0x2100);
    assert(attempts == 2 && !nv_peer_draining && !nv_rs_peer_drainable(removing));
    assert(!nv_peer_outbound[0] && !nv_peer_inbound[8] && !one_way.sgt);
    assert(nv_peer_refs[0] && nv_peer_refs[8]);
    nv_rs_peer_withdraw_provider(&second, 0x2900);
    assert(attempts == 2 && nv_peer_blocked == (BIT(0) | BIT(8)));
    nv_rs_uvm_peer_unmap(&gpu, &one_way, 0, 0);
    removing = NULL;
    nv_peer_blocked = attempts = detaches = wakes = unmaps = 0;
    mutex_lock(&nv_peer_gate);
    publish(&inbound, &second, &gpu);
    publish(&outbound, &gpu, &second);
    mutex_unlock(&nv_peer_gate);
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
    assert(nv_peer_close_endpoint(&gpu, true));
    assert(nv_peer_draining && !nv_rs_peer_valid(&outbound) && nv_rs_peer_drainable(&outbound));
    /* AER during withdrawal must win permanently. */
    assert(nv_rs_peer_block_endpoint(&gpu));
    assert(!nv_peer_draining);
    assert(!nv_rs_peer_endpoints_open(0x2100, 0x2900));
    assert(!nv_rs_peer_endpoints_open(0x2900, 0x2100));
    assert(nv_rs_peer_endpoints_open(0x2800, 0x2900));
    assert(nv_rs_peer_read_status(&outbound) == -ENODEV);
    assert(!nv_rs_peer_valid(&inbound) && !nv_rs_peer_valid(&outbound));
    assert(nv_rs_peer_drainable(&inbound) && !nv_rs_peer_drainable(&outbound));
    nv_rs_peer_withdraw_provider(&gpu, 0x2100);
    assert(attempts == 2 && !nv_peer_inbound[0] && nv_peer_inbound[8] == 1);
    assert(!inbound.sgt && !inbound.att && outbound.sgt && outbound.att);
    assert(nv_rs_peer_drainable(&inbound) && nv_peer_refs[0] == 2);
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
    /* Only the reverse mapping remains attached. Both endpoints still
     * have DMA exposure until it too has been detached. */
    assert(nv_rs_peer_block_endpoint(&gpu));
    nv_rs_uvm_peer_unmap(&gpu, &outbound, 0, 0);
    assert(nv_peer_refs[0] == 1 && nv_peer_refs[8] == 1);
    assert(nv_rs_peer_pm_busy(&second) && nv_rs_peer_drainable(&inbound));
    assert(!nv_rs_peer_block_endpoint(&gpu));
    assert(!nv_rs_peer_block_endpoint(&second));
    assert(!nv_rs_peer_endpoints_open(0x2100, 0x2900));
    assert(nv_peer_registered(&inbound) && !nv_rs_peer_drainable(&inbound));
    return 0;
}
"""
with tempfile.TemporaryDirectory() as t:
    exe = Path(t)/"test"
    subprocess.run(["cc", "-Wall", "-Werror", "-x", "c", "-", "-o", exe],
                   input=model, text=True, check=True)
    subprocess.run([exe], check=True)
def require(condition, message):
    # Explicit check: `assert` is removed under python -O / PYTHONOPTIMIZE.
    if not condition:
        raise AssertionError(message)


remove = body(pci, "static void nv_rs_remove(")
require(remove.index("nv_rs_peer_withdraw_provider(") < remove.index("nv_rs_rmapi_node_gpu_remove("),
        "peer withdrawal must precede RM node removal")
require("nv_peer_pair_suspended(" in body(uvm, "static int nv_peer_map_locked("),
        "map admission must check the PM pair hold")
for name in ("nv_rs_pm_do_suspend", "nv_rs_pmops_runtime_suspend"):
    require("nv_rs_peer_pm_busy(pdev)" in body(pci, "static int " + name + "("),
            name + " must refuse PM while peer leases exist")
aer = body(pci, "static pci_ers_result_t nv_rs_aer_error_detected(")
# The admission mutex can be held by a sleeping map on a different GPU pair.
clear_master = "pci_clear_master(pdev)"
gate_at = aer.index("nv_rs_peer_block_endpoint(pdev)")
require(aer.index("nv_rs_gpu_owner_set_aer_recovering(owner, true)") < aer.index(clear_master),
        "AER must mark recovery before clearing bus master")
require(aer.index(clear_master) < aer.index("nv_rs_dmabuf_block_pdev_reason("),
        "AER must clear bus master before the DMA-BUF block")
require(aer.index("nv_rs_rmapi_block_pm_bar1_admission(")
        < aer.index("nv_rs_gpu_owner_trylock_diagnostic_open(") < gate_at,
        "AER must close BAR1 admission before the peer gate")
require(aer.count("nv_rs_gpu_owner_runtime_stop_bounded(") == 1,
        "AER must call the runtime stop exactly once")
require(gate_at < aer.index("nv_rs_gpu_owner_runtime_stop_bounded("),
        "peer gate must close before the runtime stop")
require(aer.index("nv_rs_gpu_owner_runtime_stop_bounded(") < aer.rindex(clear_master),
        "runtime stop must precede the final bus-master clear")
reset = body(pci, "static pci_ers_result_t nv_rs_aer_slot_reset(")
require("nv_rs_peer_block_endpoint(pdev)" in reset,
        "slot reset must refuse while peer DMA is active")
resume = body(pci, "static void nv_rs_aer_resume(")
require(resume.index("nv_rs_rmapi_restore_bar1_suspend(") < resume.index("nv_rs_gpu_owner_set_aer_recovering("),
        "resume must restore BAR1 before clearing recovery")
print("PASS native DMA reservations, 976 to 2000 Strata mappings and withdrawal accounting")
print("PASS busy PM refusal preserves leases, fatal transitions remain terminal")

# Exercise the real lease and AER callback. At the peer gate, interleave
# the runtime worker's enable attempt before the callback can stop it.
owner_source = (root / "kernel-open/nvidia/gpu_owner.c").read_text()
set_recovering = body(owner_source, "void nv_rs_gpu_owner_set_aer_recovering(")
closed = body(pci, "static bool nv_rs_aer_access_closed(")
close_access = body(pci, "static void nv_rs_aer_close_access(")
aer_model = r"""
#include <stdio.h>
#define NV_RS_PCI_HOST_FIXTURE
#include "pci_adapter.c"

typedef int pci_ers_result_t;
typedef int pci_channel_state_t;
enum { pci_channel_io_perm_failure = 1, PCI_ERS_RESULT_DISCONNECT,
       PCI_ERS_RESULT_NEED_RESET, PCI_ERS_RESULT_RECOVERED };
enum { NV_RS_PM_QUARANTINE_NONE, NV_RS_PM_QUARANTINE_BOOT_IN_PROGRESS,
       NV_RS_PM_QUARANTINE_PERMANENT };
struct nv_rs_gpu_owner { struct nv_rs_pci *pci; bool drained, aer_quarantine_queued; };
static struct nv_rs_gpu_owner *attached;
static bool fixture_busy, fixture_diagnostic_only, skipped, live, stopped, permanent;

#undef dev_err
#define dev_err(d, ...) do { (void)(d); if (0) printf(__VA_ARGS__); } while (0)
#define HZ 100UL
static bool blocked, bar1_blocked, lost, invalidated, resuming;
static unsigned failure;
enum { OK, RETIRING, USERD, DMABUF, COMMIT_BAR1, COMMIT_DMA };
#define nv_rs_gpu_owner_set_aer_drain_ok(o, v) ((o)->drained = (v))
#define nv_rs_gpu_owner_aer_drain_ok(o) ((o)->drained)
#define nv_rs_dmabuf_block_pdev_reason(d, reason, v) (blocked = (v))
#define nv_rs_rmapi_block_pm_bar1_admission(id) (bar1_blocked = true)
#define nv_rs_rmapi_runtime_retirement_pending(id, defer) ((void)(defer), failure == RETIRING)
#define nv_rs_rmapi_schedule_revoke_lost(id) (lost = true)
#define nv_rs_dmabuf_invalidate_pdev_nowait(d) (invalidated = true)
#define nv_rs_rmapi_revoke_runtime_userd_bounded(id, fatal, end) ((void)(end), failure == USERD)
#define nv_rs_dmabuf_quiesce_pdev_bounded(d, end, terminal) ((void)(end), failure == DMABUF)
#define nv_rs_dmabuf_commit_pdev_suspend_bounded(d, end) ((void)(end), failure == COMMIT_DMA)
#define nv_rs_rmapi_commit_pm_bar1_suspend_bounded(id, end) ((void)(end), failure == COMMIT_BAR1)
#define nv_rs_rmapi_runtime_userd_ready(id, ready) assert(ready)
#define nv_rs_dmabuf_restore_aer_pdev(d) (blocked = false)
#define nv_rs_rmapi_restore_bar1_suspend(id) (bar1_blocked = false)
#define pci_get_drvdata(dev) attached
#define nv_rs_hwmon_worker_stop(d) assert(d)
#define nv_rs_gpu_owner_trylock_diagnostic_open(o) (!fixture_busy)
#define nv_rs_gpu_owner_unlock_diagnostic_open(o) assert(!fixture_busy)
#define nv_rs_gpu_pm_mark_suspend_teardown_skipped(id) (skipped = true)
static u64 session_gen;
static bool nv_rs_gpu_owner_runtime_stop_bounded(struct nv_rs_gpu_owner *o, unsigned ms)
{
    assert(blocked && bar1_blocked);
    assert(nv_rs_pci_is_aer_recovering(o->pci));
    if (resuming || !ms)
        return stopped;
    assert(!o->pci->pdev->master);
    assert(nv_rs_pci_bus_master(o->pci, true) == (permanent ? -ENODEV : -EACCES));
    if (ms && !fixture_busy && !live && !permanent) {
        /* A live GSP must be able to finish teardown with its boot generation.
         * A stale generation forces retention even when there are no peers. */
        assert(!nv_rs_pci_is_suspend_dma_revoked(o->pci));
        assert(nv_rs_pci_suspend_dma_gen(o->pci) == session_gen);
        assert(!nv_rs_pci_bus_master_disable_for_gen(o->pci, session_gen));
    }
    if (ms && (fixture_busy || live || permanent))
        assert(nv_rs_pci_is_suspend_dma_revoked(o->pci));
    return stopped;
}
#define nv_rs_gpu_owner_wait_diagnostic_open(o, ms) ((void)(ms), !fixture_busy)
#define nv_rs_gpu_owner_state(o) (o)
#define nv_rs_gpu_is_diagnostic_only(o) fixture_diagnostic_only
#define nv_rs_gpu_pm_verify_alive(g) ((g) ? 0 : -ENODEV)
#define nv_rs_pdev_gpu_id(d) 0x2100
#define nv_rs_gpu_pm_quarantine_state(id) ((void)(id), NV_RS_PM_QUARANTINE_NONE)
#define nv_rs_gpu_pm_retry_retained_cleanup(id) ((void)(id))
#define nv_rs_rmapi_engine_events_later() ((void)0)
#define wait_event_timeout(q, cond, ms) (cond)
#define pci_is_enabled(d) ((d)->enables > 0)

static struct nv_rs_pci *nv_rs_gpu_owner_pci_get(struct nv_rs_gpu_owner *o)
{
    if (!o) return NULL;
    assert(nv_rs_pci_get(o->pci));
    return o->pci;
}

static bool nv_rs_peer_block_endpoint(struct pci_dev *d)
{
    assert(blocked && bar1_blocked == !!attached);
    assert(!d->master);
    if (attached) {
        assert(nv_rs_pci_is_aer_recovering(attached->pci));
        assert(nv_rs_pci_bus_master(attached->pci, true) == (permanent ? -ENODEV : -EACCES));
        assert(!d->master);
    }
    return live;
}
#define NV_RS_AER_OFFLINE_TIMEOUT_MS 250
#define pci_channel_io_frozen 2
#define msecs_to_jiffies(ms) (ms)
#define jiffies_to_msecs(j) (j)
#define time_before(a,b) ((a)<(b))
#define nv_rs_gpu_owner_aer_quarantine_diagnostic(o,d) ((void)(d), skipped = true)
#define nv_rs_aer_quarantine_state(id,p,d) ((void)(d), NV_RS_PM_QUARANTINE_NONE)
#define nv_rs_aer_bus_master_disabled(p) (!(p)->master)
#define nv_rs_rmapi_aer_finish_retirement(p,id,ms) ((void)(ms), true)
""" + "\n".join((set_recovering, closed, close_access,
    body(pci, "static pci_ers_result_t nv_rs_aer_disconnect("), aer, reset, resume)) + r"""
int main(void)
{
    struct pci_driver driver = { "nvidia_rs" };
    for (failure = OK; failure <= COMMIT_DMA; failure++) {
      for (unsigned i = 0; i < 6 * 128; i++) {
        if (i >= 128 && (failure != OK || (i & 127) != 24))
            continue;
        blocked = bar1_blocked = lost = invalidated = resuming = false;
        fixture_diagnostic_only = i & 32;
        struct pci_dev gpu = {
            .driver = &driver, .vendor = 0x10de, .class = 0x030200, .references = 1,
            .start = 0x100000, .length = sizeof mmio, .flags = IORESOURCE_MEM,
        };
        struct nv_rs_gpu_owner owner = {0};
        permanent = i & 1;
        fixture_busy = i & 2;
        live = i & 4;
        stopped = i & 8;
        attached = (i & 16) ? &owner : NULL;
        bool resume_timeout = i & 64;
        /* Replay only the combinations that can actually reach resume. */
        if (resume_timeout && (!attached || live || permanent || !stopped || failure != OK))
            continue;
        skipped = false;
        current = &gpu;
        if (attached) {
            assert(!nv_rs_pci_open(&gpu, &owner.pci));
            assert(!nv_rs_pci_bus_master(owner.pci, true));
            nv_rs_pci_advance_suspend_dma_gen(owner.pci);
            session_gen = nv_rs_pci_suspend_dma_gen(owner.pci);
        } else {
            pci_set_master(&gpu);
        }
        int result = nv_rs_aer_error_detected(&gpu, permanent);
        bool disconnect = live || permanent || failure == DMABUF || failure == COMMIT_DMA ||
            (attached && (!stopped || failure != OK));
        assert(blocked && bar1_blocked == !!attached);
        assert(invalidated == disconnect);
        if (attached) {
            assert(owner.drained == !disconnect);
            assert(nv_rs_pci_is_aer_recovering(owner.pci));
            assert(nv_rs_pci_is_removed(owner.pci) == (permanent || !stopped || (disconnect && (!live || failure == RETIRING))));
            assert(lost == (disconnect && (!stopped || failure == RETIRING || failure == USERD ||
                                         (!live && !permanent))));
            if (disconnect) {
                assert(nv_rs_aer_slot_reset(&gpu) == PCI_ERS_RESULT_DISCONNECT);
                assert(nv_rs_pci_bus_master(owner.pci, true) == -ENODEV);
                if (!stopped) {
                    /* A late stop cannot reopen a closed binding. */
                    resuming = stopped = true;
                    owner.drained = true;
                    assert(nv_rs_aer_slot_reset(&gpu) == PCI_ERS_RESULT_DISCONNECT);
                    nv_rs_aer_resume(&gpu);
                    assert(blocked && bar1_blocked && !gpu.master);
                    assert(nv_rs_pci_is_aer_recovering(owner.pci));
                }
            }
        }
        assert(result == (disconnect ? PCI_ERS_RESULT_DISCONNECT : PCI_ERS_RESULT_NEED_RESET));
        assert(!gpu.master && skipped == (attached && fixture_busy));
        if (!disconnect && attached) {
            /* The worker must still be stopped at reset. Exercise failed
             * readback and successful restoration after it retires. */
            fixture_busy = false;
            /* Each failed reset closes the binding permanently. */
            unsigned fault = i >> 7;
            if (fault) {
                live = fault == 1;
                stopped = fault != 2;
                failure = fault == 3 ? RETIRING : OK;
                gpu.ignore_set_master = fault == 4;
                gpu.command_read_error = fault == 5 ? -EIO : 0;
                assert(nv_rs_aer_slot_reset(&gpu) == PCI_ERS_RESULT_DISCONNECT);
                assert(!gpu.master && nv_rs_pci_is_removed(owner.pci));
                assert(nv_rs_pci_bus_master(owner.pci, true) == -ENODEV);
                failure = OK;
            } else {
                assert(nv_rs_aer_slot_reset(&gpu) == PCI_ERS_RESULT_RECOVERED);
                assert(gpu.master == !fixture_diagnostic_only);
                assert(nv_rs_pci_is_suspend_dma_revoked(owner.pci) == fixture_diagnostic_only);
                if (fixture_diagnostic_only) {
                    assert(nv_rs_pci_bus_master(owner.pci, true) == -EACCES);
                    assert(!gpu.master);
                }
                /* Only the verified AER restore can enable DMA before resume. */
                assert(nv_rs_pci_bus_master(owner.pci, true) == -EACCES);
                resuming = true;
                stopped = !resume_timeout;
                lost = invalidated = false;
                nv_rs_aer_resume(&gpu);
                if (!stopped) {
                    assert(lost && invalidated && blocked && bar1_blocked && !gpu.master);
                    assert(nv_rs_pci_is_aer_recovering(owner.pci));
                    assert(nv_rs_pci_bus_master(owner.pci, true) == -ENODEV);
                } else {
                    assert(!owner.drained && !bar1_blocked && !blocked);
                    assert(!nv_rs_pci_is_aer_recovering(owner.pci));
                    assert(nv_rs_pci_bus_master(owner.pci, true) == (fixture_diagnostic_only ? -EACCES : 0));
                }
                pci_disable_device(&gpu);
            }
        }
        nv_rs_pci_put(owner.pci);
        assert(gpu.references == 1 && !allocations && !gpu.enables);
      }
    }
}
"""
with tempfile.TemporaryDirectory() as t:
    exe = Path(t)/"aer"
    subprocess.run(["cc", "-std=c11", "-Wall", "-Werror", "-I", root/"kernel-open/nvidia",
                    "-I", root/"kernel-open/common", "-I", root/"src/nvidia/kernel", "-x", "c", "-", "-o", exe],
                   input=aer_model, text=True, check=True)
    subprocess.run([exe], check=True)
print("PASS AER generation, peer and BAR1 drains, DMA containment through reset and resume (384 cases + 4 resume timeouts + 5 reset failures)")

# A new enough header may still ship with CONFIG_PCI_P2PDMA unset. In
# that case the kernel provider initializer is a stub returning -EOPNOTSUPP.
# Exercise the driver's feature selection and stubs without any provider API.
gate = uvm[uvm.index("#if __has_include(<linux/dma-buf-mapping.h>)"):]
gate = gate[:gate.index("#endif")+len("#endif")]
start = uvm.index("static const struct dma_buf_attach_ops nv_peer_import =")
ops = uvm[start:uvm.index("};", start)+2]
stubs = uvm.split("#if !NV_RS_HAS_PEER_DMA", 1)[1].split("#else", 1)[0]
with tempfile.TemporaryDirectory() as t:
    inc = Path(t)/"linux"
    inc.mkdir()
    (inc/"dma-buf-mapping.h").touch()
    (inc/"dma-buf.h").touch()
    src = """
#include <stdbool.h>
#include <errno.h>
#define IS_ENABLED(config) (config)
typedef unsigned int u32;
typedef unsigned long long u64;
struct pci_dev;
struct nv_rs_pci;
""" + gate + """
#if NV_RS_HAS_PEER_DMA != EXPECT_PEER_DMA
#error wrong provider selection
#endif
#if !NV_RS_HAS_PEER_DMA
""" + stubs + """
int main(void) {
    return nv_rs_peer_provider_init(0) || nv_rs_native_mask() || nv_rs_peer_pm_busy(0) || nv_rs_peer_dma_drainable(0);
}
#else
struct dma_buf_attachment;
struct dma_buf_attach_ops {
    bool allow_peer2peer;
    void (*CALLBACK)(struct dma_buf_attachment *);
};
static void nv_peer_moved(struct dma_buf_attachment *att) {}
""" + ops + """
int main(void) {
    return !nv_peer_import.allow_peer2peer || nv_peer_import.CALLBACK != nv_peer_moved;
}
#endif
"""
    exe = Path(t)/"provider"
    for has_header in (True, False):
        if not has_header:
            (inc/"dma-buf-mapping.h").unlink()
        for enabled in (0, 1):
            active = has_header and enabled
            callbacks = ("move_notify", "invalidate_mappings") if active else ("move_notify",)
            for callback in callbacks:
                flags = [f"-DCONFIG_PCI_P2PDMA={enabled}", f"-DEXPECT_PEER_DMA={int(active)}",
                         f"-DCALLBACK={callback}"]
                if callback == "invalidate_mappings":
                    flags.append("-DNV_RS_HAVE_DMABUF_OPS_INVALIDATE_MAPPINGS")
                subprocess.run(["cc", "-Wall", "-Werror", "-Wundef", *flags, "-I", t,
                                "-x", "c", "-", "-o", exe], input=src, text=True, check=True)
                subprocess.run([exe], check=True)
print("PASS provider feature selection, disabled stubs and both DMA-BUF importer layouts")
