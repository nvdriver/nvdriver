// SPDX-License-Identifier: MIT
/* Character-device adapter for /dev/nvidia-rs-uvm. User memory is copied here;
 * all UVM ioctl and VA-space rules live in Rust (src/nvidia/src/uvm). */
#include <linux/device.h>
#include <linux/wait.h>
#include <linux/sizes.h>
#include <linux/dma-mapping.h>
#include <linux/iommu.h>
#include <linux/pci.h>
#include <linux/pci-p2pdma.h>
#if __has_include(<linux/dma-buf-mapping.h>)
#include <linux/dma-buf-mapping.h>
#define NV_RS_HAS_PEER_DMA IS_ENABLED(CONFIG_PCI_P2PDMA)
#else
#include <linux/dma-buf.h>
#define NV_RS_HAS_PEER_DMA 0
#endif
#include <linux/dma-resv.h>
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/miscdevice.h>
#include <linux/version.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/slab.h>
#include <linux/swiotlb.h>
#include <linux/sysfs.h>
#include <linux/uaccess.h>
#include <linux/vmalloc.h>
#include <linux/workqueue.h>
#ifdef CONFIG_COMPAT
#include <linux/compat.h>
#endif
#include "gpu_bridge.h"
#include "gpu_owner.h"
#include "dmabuf_p2p.h"
#include "pci_adapter.h"
#include "nv_rs_wq.h"
#include "rmapi_node.h"
#include "uvm_node.h"

#define NV_RS_UVM_MAP_EXTERNAL_ALLOCATION 0x21
struct nv_rs_external_map_diagnostic {
    const char *stage;
    s32 gpu_minor;
    u64 mapped_bytes;
};

#define NV_RS_UVM_MM_INITIALIZE 0x4b

extern size_t nv_rs_uvm_file_size(void);
extern size_t nv_rs_uvm_file_align(void);
extern int nv_rs_uvm_file_init(void *file);
extern int nv_rs_uvm_route_size(u32 command, size_t *size);
extern int nv_rs_uvm_route_status_offset(u32 command, size_t *offset);
extern int nv_rs_uvm_file_route_size(const void *file, u32 command, size_t *size);
extern int nv_rs_uvm_file_route_status_offset(const void *file, u32 command, size_t *offset);
extern int nv_rs_uvm_file_ioctl(void *file, u32 command, u8 *block, size_t length,
                                bool mm_same, void *mm_other, struct nv_rs_external_map_diagnostic *diagnostic,
                                bool rm_lock_held);
extern int nv_rs_uvm_file_tools_copy(void *file, u32 command, u8 *block, size_t length);
extern int nv_rs_uvm_file_mmap(void *file, void *vma, u64 start, u64 end,
                               u64 offset, bool shared_rw, bool same_mm);
extern void nv_rs_uvm_file_vma_closed(void *file, u64 start);
extern void nv_rs_uvm_file_release(void *file);
extern void nv_rs_uvm_node_cleanup(void);
extern void nv_rs_uvm_retire_gpu_page_trees(struct device *dev);
extern void nv_rs_uvm_withdraw_provider(u32 gpu);
bool nv_rs_peer_dma_drainable(void *cookie);
bool nv_rs_peer_withdraw_dma(void *cookie);
extern void nv_rs_uvm_vid_area_lost(u32 gpu_id);
extern bool nv_rs_uvm_drain_deferred_frees(void);
extern u32 nv_rs_uvm_service_replayable_faults(bool legacy, u32 *pages_mapped_out,
                                               u32 *replays_out,
                                               u32 *cancelled_gpu_id_out,
                                               u64 *cancelled_inst_ptr_out,
                                               u64 *cancelled_va_out);
extern u32 nv_rs_rmapi_rc_recover_fault(u32 gpu_id, u64 inst_ptr, u32 xid_code,
                                        bool mmu_already_cancelled, u32 *ch_out, u32 *tsg_out,
                                        u32 *diag_out, bool *retry_out);
extern void nv_rs_rmapi_requeue_replayable_cancelled(u32 gpu_id, u64 inst_ptr, u64 page_va);

static DEFINE_MUTEX(nv_rs_uvm_lock);
/* Acquire the RM node lock before nv_rs_uvm_lock when changing GPU state. It protects the
 * GPU's RM objects and GSP-RM's RPC channel. The fault worker trylocks both in this order.
 * The kernel calls our .mmap and vm_ops->close under mmap_lock. The RM ioctl pins user
 * pages before acquiring the RM node lock. The stock UVM bridge waits for the node lock
 * during page directory unset and channel stop with both rm_api and nv_rs_uvm_lock released. */
void nv_rs_rmapi_node_lock(void);
int nv_rs_rmapi_node_trylock(void);
void nv_rs_rmapi_node_unlock(void);

bool nv_rs_uvm_drain_deferred_work(void);
extern void nv_rs_uvm_queue_backing_reclaim(bool retry);

bool nv_rs_uvm_drain_deferred_work(void)
{
    bool pending;

    nv_rs_rmapi_node_lock();
    mutex_lock(&nv_rs_uvm_lock);
    pending = nv_rs_uvm_drain_deferred_frees();
    mutex_unlock(&nv_rs_uvm_lock);
    nv_rs_rmapi_node_unlock();
    return pending;
}

static void nv_rs_uvm_drain_work_fn(struct work_struct *work)
{
    (void)work;
    if (nv_rs_uvm_drain_deferred_work())
        nv_rs_uvm_queue_backing_reclaim(true);
}

static DECLARE_WORK(nv_rs_uvm_drain_work, nv_rs_uvm_drain_work_fn);

void nv_rs_uvm_schedule_deferred_drain(void)
{
    schedule_work(&nv_rs_uvm_drain_work);
}
/* Why the fault poll worker runs: the legacy fault rings (GV100 and the managed ranges on demand) and the GA10x
 * R620 replayable buffers registered with GSP-RM (`uvm_r620`, counted in `nv_rs_uvm_fault_poll_r620_count`). The
 * worker runs while either is set, so a stop meant for the legacy rings (a ring disabled, stock nvidia-uvm.ko
 * taking the interrupt) does not strand a buffer GSP-RM still writes. Changed only under
 * `nv_rs_uvm_fault_poll_mutex`, a leaf lock the worker never takes. */
#define NV_RS_UVM_FAULT_POLL_LEGACY 1
#define NV_RS_UVM_FAULT_POLL_R620 2
static atomic_t nv_rs_uvm_fault_poll_active = ATOMIC_INIT(0);
static DEFINE_MUTEX(nv_rs_uvm_fault_poll_mutex);
/* Held by the worker across one pass and its fault recovery, under the RM API node lock, with the legacy reason read
 * inside it: a legacy stop that leaves the worker running for R620 takes it once after clearing the reason, so no pass
 * that saw the reason set is still in flight when the stop returns (stock nvidia-uvm.ko may own the ring next). */
static DEFINE_MUTEX(nv_rs_uvm_fault_legacy_mutex);
static u32 nv_rs_uvm_fault_poll_r620_count;
/* Set at module exit: the worker is never queued again, whatever is unregistered after. */
static bool nv_rs_uvm_fault_poll_closed;
static void nv_rs_uvm_fault_work_fn(struct work_struct *work);
static DECLARE_DELAYED_WORK(nv_rs_uvm_fault_work, nv_rs_uvm_fault_work_fn);
static const struct file_operations nv_rs_uvm_fops;

/* Zeroed 4 KiB sysmem page helpers for the 5-level GPU page-table tree
 * (streaming-mapped under the widened DMA mask) and UVM semaphore pools,
 * plus 16 KiB coherent contiguous ring for GV100 replayable faults. */
int nv_rs_uvm_peer_map(void *local_dev, u32 owner_gpu, u64 cpu_resource, u64 bytes,
                       u64 *dma_out, void **owner_out, void *incumbent);
void nv_rs_uvm_peer_unmap(void *local_dev, void *owner_dev, u64 dma, u64 bytes);
void *nv_rs_uvm_dev_get(u32 gpu_id);
void nv_rs_uvm_dev_put(void *dev_ptr);
int nv_rs_uvm_alloc_pt_page_for_dev(void *dev_ptr, u64 *dma_out, void **cpu_out,
                                    bool *coherent_out);
void nv_rs_uvm_free_pt_page_for_dev(void *dev_ptr, void *cpu_ptr, u64 dma_addr,
                                    bool coherent);
int nv_rs_uvm_alloc_pt_page(u64 *phys_out, void **cpu_out);
void nv_rs_uvm_free_pt_page(void *cpu_ptr);
int nv_rs_uvm_alloc_fault_ring(u32 gpu_id, u64 *dma_out, void **cpu_out,
                               void **dev_out, u32 *entries_out);
void nv_rs_uvm_free_fault_ring(void *dev_ptr, void *cpu_ptr, u64 dma_addr);
u64 nv_rs_uvm_cpu_to_phys(void *cpu_ptr);
u64 nv_rs_uvm_cpu_to_dma(u32 gpu_id, void *cpu_ptr);
void nv_rs_uvm_fault_poll_start(void);
void nv_rs_uvm_fault_poll_stop(void);
void nv_rs_uvm_fault_poll_r620(bool on);
void nv_rs_uvm_write64_for_dev(void *dev_ptr, void *cpu_ptr, u64 dma_addr,
                               bool coherent, u32 offset, u64 val);
void nv_rs_uvm_write64_batch_for_dev(void *dev_ptr, void *cpu_ptr, u64 dma_addr,
                                     bool coherent, u32 first_offset,
                                     const u64 *vals, u32 count);
void nv_rs_uvm_zero64_batch_for_dev(void *dev_ptr, void *cpu_ptr, u64 dma_addr,
                                    bool coherent, u32 first_offset, u32 count);
void nv_rs_uvm_write32(void *cpu_ptr, u32 offset, u32 val);
int nv_rs_uvm_insert_page(void *vma_ptr, u64 addr, void *cpu_ptr);
void *nv_rs_uvm_kvzalloc(size_t size);
void nv_rs_uvm_kvfree(void *ptr);
void nv_rs_uvm_cond_resched(void);
void nv_rs_uvm_tools_lock(void);
void nv_rs_uvm_tools_unlock(void);
size_t nv_rs_uvm_copy_to_user(u64 user, const void *src, size_t len);
size_t nv_rs_uvm_copy_from_user(void *dst, u64 user, size_t len);

static void nv_rs_uvm_fault_work_fn(struct work_struct *work)
{
    int active = atomic_read(&nv_rs_uvm_fault_poll_active);
    u32 pass;
    (void)work;
    if (!active)
        return;
    /* Drain queued cancelled-fault recoveries across channels/GPUs within the same
     * worker tick (bounded to 16 passes, dropping locks between passes so teardown
     * and concurrent RM ioctls are never starved). */
    for (pass = 0; pass < 16u; pass++) {
        u32 mapped = 0;
        u32 replays = 0;
        u32 raw = 0;
        u32 cancelled_gpu_id = 0;
        u64 cancelled_inst_ptr = 0;
        u64 cancelled_va = 0;
        bool has_cancelled = false;

        if (!atomic_read(&nv_rs_uvm_fault_poll_active))
            break;
        /* only tried: the RM API side may stop this worker while it holds the lock (same order as elsewhere) */
        if (!nv_rs_rmapi_node_trylock())
            break;
        {
            u32 chid = 0, tsg_id = 0, diag[3] = {0, 0, 0}, notified = 0;
            bool legacy;
            bool retry = false;

            mutex_lock(&nv_rs_uvm_fault_legacy_mutex);
            legacy = (atomic_read(&nv_rs_uvm_fault_poll_active) & NV_RS_UVM_FAULT_POLL_LEGACY) != 0;
            if (mutex_trylock(&nv_rs_uvm_lock)) {
                raw = nv_rs_uvm_service_replayable_faults(legacy, &mapped, &replays,
                                                          &cancelled_gpu_id,
                                                          &cancelled_inst_ptr,
                                                          &cancelled_va);
                mutex_unlock(&nv_rs_uvm_lock);
            }
            has_cancelled = (cancelled_inst_ptr != 0 || cancelled_gpu_id != 0);
            if (cancelled_inst_ptr != 0) {
                /* ReplayableFaultRing already flushed REPLAY_CANCEL_GLOBAL in hardware before
                 * surfacing this identity, so channel recovery must not issue another global
                 * all-VA MMU cancel or clear unrelated pending HUB faults. */
                notified = nv_rs_rmapi_rc_recover_fault(cancelled_gpu_id, cancelled_inst_ptr,
                                                        31, true, &chid, &tsg_id, diag, &retry);
                if (retry) {
                    nv_rs_rmapi_requeue_replayable_cancelled(cancelled_gpu_id,
                                                             cancelled_inst_ptr,
                                                             cancelled_va);
                }
            }
            mutex_unlock(&nv_rs_uvm_fault_legacy_mutex);
            nv_rs_rmapi_node_unlock();
            if (raw > 0) {
                pr_info("nvidia_rs: UVM replayable fault batch serviced: raw=%u mapped=%u replays=%u\n",
                        raw, mapped, replays);
            }
            if (retry)
                break;
            if (cancelled_inst_ptr != 0) {
                pr_err("NVRM: Xid (PCI:%04x:%02x:%02x.0): 31, Channel %08x, TSG %u, FaultVA 0x%llx (inst=0x%llx notified=%u gr_st=0x%x ctx=0x%x eng=0x%x)\n",
                       (cancelled_gpu_id >> 16) & 0xffffu, (cancelled_gpu_id >> 8) & 0xffu,
                       cancelled_gpu_id & 0xffu,
                       chid, tsg_id, (unsigned long long)cancelled_va,
                       (unsigned long long)cancelled_inst_ptr, notified,
                       diag[0], diag[1], diag[2]);
            } else if (cancelled_gpu_id != 0) {
                pr_err("NVRM: Xid (PCI:%04x:%02x:%02x.0): 31, unattributable replayable MMU fault, FaultVA 0x%llx (inst=0x0)\n",
                       (cancelled_gpu_id >> 16) & 0xffffu, (cancelled_gpu_id >> 8) & 0xffu,
                       cancelled_gpu_id & 0xffu,
                       (unsigned long long)cancelled_va);
            }
        }
        if (!has_cancelled)
            break;
    }
    if (atomic_read(&nv_rs_uvm_fault_poll_active))
        queue_delayed_work(NV_RS_SYSTEM_DFL_WQ, &nv_rs_uvm_fault_work, 1);
}

/* Caller holds `nv_rs_uvm_fault_poll_mutex`. The worker is queued while a reason is set and cancelled (waiting for
 * a running pass) once none is. */
static void nv_rs_uvm_fault_poll_set_locked(int active)
{
    if (nv_rs_uvm_fault_poll_closed)
        active = 0;
    atomic_set(&nv_rs_uvm_fault_poll_active, active);
    if (active)
        queue_delayed_work(NV_RS_SYSTEM_DFL_WQ, &nv_rs_uvm_fault_work, 1);
    else
        cancel_delayed_work_sync(&nv_rs_uvm_fault_work);
}

/* The legacy fault rings want the worker. */
void nv_rs_uvm_fault_poll_start(void)
{
    mutex_lock(&nv_rs_uvm_fault_poll_mutex);
    nv_rs_uvm_fault_poll_set_locked(atomic_read(&nv_rs_uvm_fault_poll_active) |
                                    NV_RS_UVM_FAULT_POLL_LEGACY);
    mutex_unlock(&nv_rs_uvm_fault_poll_mutex);
}

/* The legacy fault rings no longer want the worker: it stops unless an R620 buffer is still registered, and then
 * passes without the legacy rings. Either way no pass that may service them is in flight on return: the cancel
 * waits for a running one, or, with the worker kept for R620, `nv_rs_uvm_fault_legacy_mutex` does. */
void nv_rs_uvm_fault_poll_stop(void)
{
    mutex_lock(&nv_rs_uvm_fault_poll_mutex);
    nv_rs_uvm_fault_poll_set_locked(atomic_read(&nv_rs_uvm_fault_poll_active) &
                                    ~NV_RS_UVM_FAULT_POLL_LEGACY);
    if (atomic_read(&nv_rs_uvm_fault_poll_active)) {
        mutex_lock(&nv_rs_uvm_fault_legacy_mutex);
        mutex_unlock(&nv_rs_uvm_fault_legacy_mutex);
    }
    mutex_unlock(&nv_rs_uvm_fault_poll_mutex);
}

/* One GA10x R620 replayable buffer registered with GSP-RM (`on`), or unregistered: the worker runs while any is. */
void nv_rs_uvm_fault_poll_r620(bool on)
{
    int active;

    mutex_lock(&nv_rs_uvm_fault_poll_mutex);
    if (on)
        nv_rs_uvm_fault_poll_r620_count++;
    else if (nv_rs_uvm_fault_poll_r620_count > 0)
        nv_rs_uvm_fault_poll_r620_count--;
    active = atomic_read(&nv_rs_uvm_fault_poll_active) & ~NV_RS_UVM_FAULT_POLL_R620;
    if (nv_rs_uvm_fault_poll_r620_count > 0)
        active |= NV_RS_UVM_FAULT_POLL_R620;
    nv_rs_uvm_fault_poll_set_locked(active);
    mutex_unlock(&nv_rs_uvm_fault_poll_mutex);
}

/* Module exit: the worker stops whatever still wants it. */
static void nv_rs_uvm_fault_poll_shutdown(void)
{
    mutex_lock(&nv_rs_uvm_fault_poll_mutex);
    nv_rs_uvm_fault_poll_closed = true;
    nv_rs_uvm_fault_poll_set_locked(0);
    mutex_unlock(&nv_rs_uvm_fault_poll_mutex);
}

/* Mirrors `UvmCpuDmaRecord` in `src/nvidia/src/rmapi/alloc_registry.rs`. */
struct nv_rs_uvm_cpu_dma_record {
    void *cpu_ptr;
    struct page *page;
    u32 gpu_id;
    struct device *dev;
    u64 dma;
};

extern bool nv_rs_uvm_dma_find(void *cpu_ptr, u32 gpu_id, u64 *dma_out);
extern int nv_rs_uvm_dma_cached_prefix(void *const *cpu_pages, u32 gpu_id, u64 first_dma, u32 count);
extern int nv_rs_uvm_dma_insert(void *cpu_ptr, struct page *page, u32 gpu_id,
                                struct device *dev, u64 dma, u64 *existing_dma_out);
extern bool nv_rs_uvm_dma_pop_cpu(void *cpu_ptr, struct nv_rs_uvm_cpu_dma_record *out);
extern u32 nv_rs_uvm_dma_detach_dev(struct device *dev);
extern u32 nv_rs_uvm_dma_pop_detached_batch(u32 *head,
                                          struct nv_rs_uvm_cpu_dma_record *out, u32 capacity);
extern u32 nv_rs_uvm_dma_pop_batch(struct nv_rs_uvm_cpu_dma_record *out, u32 capacity);
extern void nv_rs_uvm_dma_release_storage(void);

/* Leaf mutex serializing Rust's `UvmCpuDmaLedger` (never acquires uvm or rmapi locks). */
static DEFINE_MUTEX(nv_rs_uvm_cpu_dma_lock);

void *nv_rs_uvm_dev_get(u32 gpu_id)
{
    struct device *dev = nv_rs_rmapi_gpu_device_get(gpu_id);
    if (dev)
        nv_rs_rmapi_gpu_negotiate_dma(gpu_id, nv_rs_rmapi_gpu_dma_bits(gpu_id));
    return dev;
}

#if !NV_RS_HAS_PEER_DMA
/* Older kernels lack provider-backed DMA-BUF mappings. Keep SG21 disabled
 * and never substitute a physical BAR address for the requester DMA address. */
u32 nv_rs_native_mask(void);
bool nv_rs_lab_read_enabled(void);
bool nv_rs_peer_probe_enabled(void);
int nv_rs_peer_probe_once(void *dev, u32 owner, u64 resource);
void nv_rs_probe_stage(u32 gpu, u32 stage, u64 value);
bool nv_rs_peer_valid(void *cookie);
bool nv_rs_peer_drainable(void *cookie);
bool nv_rs_peer_retire_begin(void *cookie);
void nv_rs_peer_retire_end(void);
int nv_rs_peer_read_status(void *cookie);

u32 nv_rs_native_mask(void) { return 0; }
bool nv_rs_lab_read_configured(void);
bool nv_rs_peer_endpoints_open(u32 a, u32 b);
bool nv_rs_lab_read_configured(void) { return false; }
bool nv_rs_peer_endpoints_open(u32 a, u32 b) { return false; }
bool nv_rs_lab_read_enabled(void) { return false; }
bool nv_rs_lab_no_unbind(void) { return false; }
bool nv_rs_peer_probe_enabled(void) { return false; }
int nv_rs_peer_probe_once(void *dev, u32 owner, u64 resource) { return -EOPNOTSUPP; }
void nv_rs_peer_retire_requester(struct pci_dev *d, struct nv_rs_pci *pci) {}
bool nv_rs_peer_block_endpoint(struct pci_dev *d) { return false; }
void nv_rs_peer_withdraw_provider(struct pci_dev *d, unsigned int gpu) {}
bool nv_rs_peer_dma_drainable(void *cookie) { return false; }
bool nv_rs_peer_withdraw_dma(void *cookie) { return false; }
bool nv_rs_peer_pm_busy(struct pci_dev *d) { return false; }
void nv_rs_peer_pm_done(struct pci_dev *d) {}
int nv_rs_peer_provider_init(struct pci_dev *d) { return 0; }
void nv_rs_probe_stage(u32 gpu, u32 stage, u64 value) {}
bool nv_rs_peer_valid(void *cookie) { return false; }
bool nv_rs_peer_drainable(void *cookie) { return false; }
bool nv_rs_peer_retire_begin(void *cookie) { return false; }
void nv_rs_peer_retire_end(void) {}
int nv_rs_peer_read_status(void *cookie) { return -EOPNOTSUPP; }
int nv_rs_uvm_peer_map(void *local_dev, u32 owner_gpu, u64 resource,
                       u64 bytes, u64 *dma_out, void **owner_out, void *incumbent)
{
    return -EOPNOTSUPP;
}
void nv_rs_uvm_peer_unmap(void *local_dev, void *owner_dev, u64 dma, u64 bytes) {}
#else
/* PVE 7.0 laboratory path. A private, immutable, single-range dma-buf.
 * No fd, mmap or external attachment. RM holds a backing pin independently.
 * This is not authorization to install PTEs: admission remains closed. */
/* Terminal for this module instance after either endpoint leaves. No BDF reuse. */
static DEFINE_MUTEX(nv_peer_gate);
static bool peer_route_probe;
static bool peer_vmm_read;
static bool peer_vmm_relay;
static unsigned int tu116_native_mask;
module_param(tu116_native_mask, uint, 0400);
MODULE_PARM_DESC(tu116_native_mask, "Native CUDA BAR1 to 29, bits 0..4 select 21,25,26,27,28");
u32 nv_rs_native_mask(void);
u32 nv_rs_native_mask(void)
{
    return !peer_vmm_read && !peer_route_probe && !peer_vmm_relay &&
           nv_rs_native_policy_enabled() && tu116_native_mask < 32 ? tu116_native_mask : 0;
}
module_param(peer_vmm_relay, bool, 0400);
MODULE_PARM_DESC(peer_vmm_relay, "Allow one RO window per direction per SG12 pair through GPU 29");
module_param(peer_vmm_read, bool, 0400);
MODULE_PARM_DESC(peer_vmm_read, "Maintenance only: explicit RO TU116 VMM, no implicit peer access");
bool nv_rs_lab_read_enabled(void);
bool nv_rs_lab_read_configured(void);
bool nv_rs_lab_read_configured(void)
{
    return peer_vmm_read && !peer_route_probe;
}
bool nv_rs_lab_read_enabled(void)
{
    return nv_rs_lab_read_configured() && capable(CAP_SYS_ADMIN);
}
bool nv_rs_lab_no_unbind(void) { return peer_vmm_read || nv_rs_native_mask(); }
module_param(peer_route_probe, bool, 0400);
MODULE_PARM_DESC(peer_route_probe, "Opt-in 4K map/unmap only, no peer PTE or transfer");
static unsigned int nv_peer_probed;
void nv_rs_probe_stage(u32 gpu, u32 stage, u64 value);
void nv_rs_probe_stage(u32 gpu, u32 stage, u64 value)
{
    if (nv_rs_native_mask() && stage >= 16)
        pr_info_ratelimited("nvidia_rs: TU116 BAR1 gpu=%x stage=%u value=%llu\n",gpu,stage,value);
    else if ((peer_route_probe || peer_vmm_read) && capable(CAP_SYS_ADMIN))
        pr_info_ratelimited("nvidia_rs: SG7 gpu=%x stage=%u value=%llu\n", gpu, stage, value);
}
bool nv_rs_peer_probe_enabled(void);
int nv_rs_peer_probe_once(void *dev, u32 owner, u64 resource);

bool nv_rs_peer_probe_enabled(void)
{
    return peer_route_probe && capable(CAP_SYS_ADMIN);
}
static unsigned long nv_peer_blocked;
/* Only an orderly removal may fence a blocked requester, and only until
 * it leaves the withdrawal loop. A concurrent AER permanently revokes it. */
static unsigned long nv_peer_draining;

/* RM queries are advisory. Publication revalidates the devices under the gate. */
bool nv_rs_peer_endpoints_open(u32 a, u32 b);
bool nv_rs_peer_endpoints_open(u32 a, u32 b)
{
    unsigned int i = (a >> 8) - 0x21, j = (b >> 8) - 0x21;

    return i <= 8 && j <= 8 && !(READ_ONCE(nv_peer_blocked) & (BIT(i) | BIT(j)));
}

/* Only bus 21 and 25..29 on domain zero are eligible. One admission hold
 * per device until it resumes. AER/removal use separate terminal flags. */
static unsigned long nv_peer_pm_holds;
static atomic_t nv_peer_refs[9];
/* Attached DMA by endpoint role. RM pins and PM holds can outlive both. */
static atomic_t nv_peer_inbound[9];
static atomic_t nv_peer_outbound[9];
static DECLARE_WAIT_QUEUE_HEAD(nv_peer_wait);
/* Counts live cookies, including withdrawn ones awaiting final retirement. */
static atomic_t nv_peer_active = ATOMIC_INIT(0);
bool nv_rs_peer_valid(void *cookie);
bool nv_rs_peer_drainable(void *cookie);
bool nv_rs_peer_retire_begin(void *cookie);
void nv_rs_peer_retire_end(void);
int nv_rs_peer_read_status(void *cookie);

struct nv_peer_buf {
    struct device *owner, *requester;
    struct phys_vec vec;
    struct dma_buf *buf;
    struct dma_buf_attachment *att;
    struct sg_table *sgt;
    unsigned int slot;
    unsigned int status_errors;
    bool invalid;
};

/* A native cookie keeps its identity until final unpin. Each direction has
 * its own range of indices so a withdrawn cookie cannot occupy another
 * route's entry. Withdrawal requires a terminally blocked owner, hence
 * that direction can never refill while its old cookies are registered.
 * The mutually exclusive lab and probe modes use the first 20 entries. */
#define NV_PEER_PAIRS 5
#define NV_PEER_ROUTES (2 * NV_PEER_PAIRS)
#define NV_PEER_DMA_LIMIT 1024
#define NV_PEER_RESERVE 16
static struct nv_peer_buf *nv_peer_slots[NV_PEER_ROUTES * NV_PEER_DMA_LIMIT];
static atomic_t nv_peer_attached[NV_PEER_ROUTES];

static int nv_peer_slot(bool relay, unsigned int requester, unsigned int owner)
{
    unsigned int other = requester == 0x29 ? owner : requester;
    unsigned int index;

    if ((requester == 0x29) == (owner == 0x29))
        return -1;
    if (other == 0x21)
        index = 0;
    else if (other >= 0x25 && other <= 0x28)
        index = other - 0x24;
    else
        return -1;
    if (!relay)
        return 0;
    return index + (owner == 0x29 ? NV_PEER_PAIRS : 0);
}

static bool nv_peer_registered(struct nv_peer_buf *p)
{
    return p && p->slot < ARRAY_SIZE(nv_peer_slots) &&
           READ_ONCE(nv_peer_slots[p->slot]) == p;
}

static bool nv_peer_extent(unsigned int n, u64 addr, u64 len, u64 bytes, u64 mask)
{
    return n == 1 && bytes && len == bytes && !((addr | bytes) & 4095) &&
           addr <= mask && bytes - 1 <= mask - addr;
}

static int nv_peer_attach(struct dma_buf *buf, struct dma_buf_attachment *att)
{
    struct nv_peer_buf *p = buf->priv;
    return att->dev == p->requester && att->peer2peer && att->importer_priv == p ? 0 : -EPERM;
}

static struct sg_table *nv_peer_map(struct dma_buf_attachment *att, enum dma_data_direction dir)
{
    struct nv_peer_buf *p = att->dmabuf->priv;
    struct p2pdma_provider *provider;
    dma_resv_assert_held(att->dmabuf->resv);
    if (READ_ONCE(p->invalid) || dir != (nv_rs_native_mask() ? DMA_BIDIRECTIONAL : DMA_TO_DEVICE) || att->dev != p->requester)
        return ERR_PTR(-EINVAL);
    provider = pcim_p2pdma_provider(to_pci_dev(p->owner), 1);
    if (!provider || provider->owner != p->owner)
        return ERR_PTR(-ENODEV);
    return dma_buf_phys_vec_to_sgt(att, provider, &p->vec, 1, p->vec.len, dir);
}

static void nv_peer_unmap(struct dma_buf_attachment *att, struct sg_table *sgt,
                          enum dma_data_direction dir)
{
    dma_buf_free_sgt(att, sgt, dir);
}

static void nv_peer_release(struct dma_buf *buf)
{
    struct nv_peer_buf *p = buf->priv;
    put_device(p->owner);
    put_device(p->requester);
    kfree(p);
}

static void nv_peer_moved(struct dma_buf_attachment *att)
{
    /* The private exporter cannot migrate. Do not admit a moved extent. */
    struct nv_peer_buf *p = att->importer_priv;
    WRITE_ONCE(p->invalid, true);
}

static const struct dma_buf_ops nv_peer_ops = {
    .attach = nv_peer_attach, .map_dma_buf = nv_peer_map,
    .unmap_dma_buf = nv_peer_unmap, .release = nv_peer_release,
};
static const struct dma_buf_attach_ops nv_peer_import = {
    .allow_peer2peer = true,
#ifdef NV_RS_HAVE_DMABUF_INVALIDATE_MAPPINGS
    .invalidate_mappings = nv_peer_moved,
#else
    .move_notify = nv_peer_moved,
#endif
};

static bool nv_peer_member(struct pci_dev *d)
{
    unsigned int mask = nv_rs_native_mask();
    int slot = nv_peer_slot(true, d->bus->number, 0x29);

    return d->vendor == PCI_VENDOR_ID_NVIDIA && d->device == 0x21c4 &&
           pci_domain_nr(d->bus) == 0 && !d->devfn &&
           ((mask && (d->bus->number == 0x29 ||
             (slot >= 0 && (mask & BIT(slot % NV_PEER_PAIRS))))) ||
            (peer_route_probe && !peer_vmm_read && (d->bus->number == 0x25 || d->bus->number == 0x26)) ||
            (peer_vmm_read && !peer_route_probe && (d->bus->number == 0x21 ||
             (d->bus->number >= 0x25 && d->bus->number <= 0x29))));
}

int nv_rs_peer_provider_init(struct pci_dev *d)
{
    if (!nv_peer_member(d))
        return 0;
    /* Never hand a retained mapping to a replacement at this BDF. */
    if (READ_ONCE(nv_peer_blocked) & BIT(d->bus->number - 0x21))
        return -EBUSY;
    return pcim_p2pdma_init(d);
}

static bool nv_peer_endpoint(struct pci_dev *d)
{
    return nv_peer_member(d) && !(READ_ONCE(nv_peer_blocked) & BIT(d->bus->number - 0x21)) &&
           !pci_channel_offline(d) && !pci_dev_is_disconnected(d);
}

/* Called after stopping runtime and RM, before retiring PCI access. Do
 * not wait for a client close under the PCI device lock. Only the stopped
 * requester can retire its trees here. Rust retains trees with native
 * leases because PCI quiescence alone cannot fence posted writes. */
void nv_rs_peer_retire_requester(struct pci_dev *d, struct nv_rs_pci *pci)
{
    if (!nv_peer_member(d) || !atomic_read(&nv_peer_refs[d->bus->number - 0x21]))
        return;
    nv_rs_rmapi_node_lock();
    if (!nv_rs_pci_quiesce_dma(pci)) {
        mutex_lock(&nv_rs_uvm_lock);
        nv_rs_uvm_retire_gpu_page_trees(&d->dev);
        mutex_unlock(&nv_rs_uvm_lock);
    } else {
        dev_warn(&d->dev, "peer DMA still unconfirmed, retaining page trees and pins\n");
    }
    nv_rs_rmapi_node_unlock();
}

/* Refuse PM while leases exist, without invalidating the leases needed
 * for normal drain. Serialize idle suspend with admission, not with RM. */
bool nv_rs_peer_pm_busy(struct pci_dev *d)
{
    bool busy;
    if (!nv_peer_member(d))
        return false;
    mutex_lock(&nv_peer_gate);
    busy = atomic_read(&nv_peer_refs[d->bus->number - 0x21]) != 0;
    if (!busy)
        nv_peer_pm_holds |= BIT(d->bus->number - 0x21);
    mutex_unlock(&nv_peer_gate);
    return busy;
}

void nv_rs_peer_pm_done(struct pci_dev *d)
{
    if (!nv_peer_member(d))
        return;
    mutex_lock(&nv_peer_gate);
    nv_peer_pm_holds &= ~BIT(d->bus->number - 0x21);
    mutex_unlock(&nv_peer_gate);
}

/* Do not take RM/UVM locks here: PCI remove holds the device lock.
 * Close admission permanently. Only DMA that could still cross this
 * endpoint prevents a recoverable PCI error from reaching slot reset. */
static bool nv_peer_close_endpoint(struct pci_dev *d, bool orderly)
{
    unsigned int index;
    bool active;
    if (!nv_peer_member(d))
        return false;
    mutex_lock(&nv_peer_gate);
    index = d->bus->number - 0x21;
    if (orderly && !(nv_peer_blocked & BIT(index)))
        WRITE_ONCE(nv_peer_draining, nv_peer_draining | BIT(index));
    else
        WRITE_ONCE(nv_peer_draining, nv_peer_draining & ~BIT(index));
    WRITE_ONCE(nv_peer_blocked, nv_peer_blocked | BIT(index));
    active = atomic_read(&nv_peer_inbound[index]) || atomic_read(&nv_peer_outbound[index]);
    mutex_unlock(&nv_peer_gate);
    return active;
}

bool nv_rs_peer_block_endpoint(struct pci_dev *d)
{
    return nv_peer_close_endpoint(d, false);
}

static bool nv_peer_requester_available(struct pci_dev *d)
{
    unsigned long bit = BIT(d->bus->number - 0x21);

    return (!(READ_ONCE(nv_peer_blocked) & bit) || (READ_ONCE(nv_peer_draining) & bit)) &&
           !pci_channel_offline(d) && !pci_dev_is_disconnected(d);
}

static bool nv_peer_withdraw_pending(struct pci_dev *d, unsigned int i)
{
    return atomic_read(&nv_peer_inbound[i]) ||
           (atomic_read(&nv_peer_outbound[i]) && nv_peer_requester_available(d));
}

/* Admission stays closed. Fence outbound DMA while the original requester
 * is available, and always wait for inbound DMA before releasing BAR1.
 * An offline requester cannot authorize detach. Its backing stays pinned.
 * Drop all driver locks between passes, including on a failed fence. */
void nv_rs_peer_withdraw_provider(struct pci_dev *d, unsigned int gpu)
{
    unsigned int index, delay = 20;

    if (!nv_peer_member(d))
        return;
    index = d->bus->number - 0x21;
    nv_peer_close_endpoint(d, true);
    while (nv_peer_withdraw_pending(d, index)) {
        nv_rs_rmapi_node_lock();
        mutex_lock(&nv_rs_uvm_lock);
        nv_rs_uvm_withdraw_provider(gpu);
        mutex_unlock(&nv_rs_uvm_lock);
        nv_rs_rmapi_node_unlock();
        if (wait_event_timeout(nv_peer_wait, !nv_peer_withdraw_pending(d, index), msecs_to_jiffies(delay)))
            break;
        delay = min(delay * 2, 1000U);
        dev_warn_ratelimited(&d->dev, "waiting for BAR1 DMA mappings (%d inbound, %d outbound)\n",
                             atomic_read(&nv_peer_inbound[index]), atomic_read(&nv_peer_outbound[index]));
    }
    nv_rs_peer_block_endpoint(d);
}

/* Only the requester can issue DMA via this mapping. An offline owner
 * forbids publication, but must not prevent a healthy requester from
 * fencing its own transactions and detaching an existing mapping. */
bool nv_rs_peer_drainable(void *cookie)
{
    struct nv_peer_buf *p = cookie;
    return nv_peer_registered(p) && !READ_ONCE(p->invalid) &&
           nv_peer_member(to_pci_dev(p->requester)) &&
           nv_peer_requester_available(to_pci_dev(p->requester));
}

/* RM and UVM serialize detach. A withdrawn cookie can still be drained
 * for backing retirement, but has no DMA attachment left to fence. */
bool nv_rs_peer_dma_drainable(void *cookie)
{
    struct nv_peer_buf *p = cookie;
    return nv_rs_peer_drainable(p) && p->sgt;
}

bool nv_rs_peer_valid(void *cookie)
{
    struct nv_peer_buf *p = cookie;
    return nv_rs_peer_dma_drainable(p) &&
           nv_peer_endpoint(to_pci_dev(p->requester)) && nv_peer_endpoint(to_pci_dev(p->owner));
}

/* Lock order RM -> UVM -> peer_gate. Suspend/removal drops peer_gate
 * before entering RM. A successful begin serializes the final check,
 * DMA detach and unpin with the software endpoint transition. */
bool nv_rs_peer_retire_begin(void *cookie)
{
    mutex_lock(&nv_peer_gate);
    if (atomic_read(&nv_peer_active) > 0 && nv_rs_peer_drainable(cookie))
        return true;
    mutex_unlock(&nv_peer_gate);
    return false;
}

void nv_rs_peer_retire_end(void)
{
    mutex_unlock(&nv_peer_gate);
}

/* Non-posted transactions only. Never use as a fence for posted writes.
 * 1 means PCI explicitly reports outstanding work. 2 requests another
 * timed poll after a transient config failure. Bound consecutive failures
 * per cookie so a permanently unreadable device cannot spin the worker.
 * RM and UVM serialize all reads. Only a fresh zero permits retirement. */
int nv_rs_peer_read_status(void *cookie)
{
    struct nv_peer_buf *p = cookie;
    u16 status;
    if (!nv_rs_peer_drainable(p) || !pci_is_pcie(to_pci_dev(p->requester)))
        return -ENODEV;
    if (pcie_capability_read_word(to_pci_dev(p->requester), PCI_EXP_DEVSTA, &status)
        || status == 0xffff) {
        if (!nv_rs_peer_drainable(p))
            return -ENODEV;
        if (p->status_errors >= 3)
            return -EIO;
        p->status_errors++;
        return 2;
    }
    if (!nv_rs_peer_drainable(p))
        return -ENODEV;
    p->status_errors = 0;
    return !!(status & PCI_EXP_DEVSTA_TRPND);
}

/* Use the actual decoding windows on the requester's path. A firmware
 * change can move prefetchable memory above 4 GiB, leaving addresses in
 * the former PCI hole available to the translated DMA domain. Test in bus
 * coordinates, and require a positive description of root memory. */
static bool nv_peer_iova_outside_mmio(struct pci_bus *bus, u64 first, u64 last)
{
    struct resource *res;
    unsigned int i;

    if (first > last)
        return false;
    for (; bus; bus = bus->parent) {
        bool found = false;

        pci_bus_for_each_resource(bus, res, i) {
            struct pci_bus_region range;

            /* The PCI iterator visits NULL bridge slots before continuing
             * into the bus resource list, including on the root bus. */
            if (!res || !(res->flags & IORESOURCE_MEM) ||
                (res->flags & (IORESOURCE_UNSET | IORESOURCE_DISABLED)))
                continue;
            pcibios_resource_to_bus(bus, &range, res);
            if (range.start > range.end ||
                (first <= range.end && last >= range.start))
                return false;
            found = true;
        }
        if (!bus->parent)
            return found;
    }
    return false;
}

/* Both functions have passed nv_peer_endpoint under nv_peer_gate. */
static bool nv_peer_pair_suspended(struct pci_dev *a, struct pci_dev *b)
{
    return nv_peer_pm_holds & (BIT(a->bus->number - 0x21) |
                               BIT(b->bus->number - 0x21));
}

/* A read-only directed window has a second slot only for staging a
 * replacement of that same tree's live lease. Never evict on preflight. */
static int nv_peer_lab_slot(int route, struct nv_peer_buf *incumbent)
{
    struct nv_peer_buf *a, *b;

    if (route < 0 || route >= NV_PEER_ROUTES)
        return -1;
    a = READ_ONCE(nv_peer_slots[route]);
    b = READ_ONCE(nv_peer_slots[route + NV_PEER_ROUTES]);
    if (!incumbent)
        return !a && !b ? route : -1;
    if (a == incumbent && !b)
        return route + NV_PEER_ROUTES;
    if (b == incumbent && !a)
        return route;
    return -1;
}

/* Publication is serialized by peer_gate. Rollback may only reduce the
 * counts while we check them. Charge each enabled direction at least its
 * reserve, so unused reservations are never lent out to another route. */
static int nv_peer_native_slot(int route, unsigned int mask)
{
    unsigned int i, charged = 0, first;

    lockdep_assert_held(&nv_peer_gate);
    if (route < 0 || route >= NV_PEER_ROUTES || !(mask & BIT(route % NV_PEER_PAIRS)))
        return -1;
    for (i = 0; i < NV_PEER_ROUTES; i++) {
        unsigned int count;

        if (!(mask & BIT(i % NV_PEER_PAIRS)))
            continue;
        count = atomic_read(&nv_peer_attached[i]);
        if (i == route)
            count++;
        charged += max(count, NV_PEER_RESERVE);
    }
    if (charged > NV_PEER_DMA_LIMIT)
        return -1;

    first = route * NV_PEER_DMA_LIMIT;
    for (i = first; i < first + NV_PEER_DMA_LIMIT; i++)
        if (!READ_ONCE(nv_peer_slots[i]))
            return i;
    return -1;
}

static void nv_peer_register_slot(struct nv_peer_buf *p, unsigned int slot)
{
    unsigned int owner = to_pci_dev(p->owner)->bus->number - 0x21;
    unsigned int requester = to_pci_dev(p->requester)->bus->number - 0x21;

    lockdep_assert_held(&nv_peer_gate);
    atomic_inc(&nv_peer_inbound[owner]);
    atomic_inc(&nv_peer_outbound[requester]);
    atomic_inc(&nv_peer_refs[owner]);
    atomic_inc(&nv_peer_refs[requester]);
    p->slot = slot;
    if (nv_rs_native_mask())
        atomic_inc(&nv_peer_attached[slot / NV_PEER_DMA_LIMIT]);
    WRITE_ONCE(nv_peer_slots[slot], p);
}

static int nv_peer_map_locked(void *local_dev, u32 owner_gpu, u64 cpu_resource, u64 bytes,
                              u64 *dma_out, void **owner_out, bool *pm_refused, void *incumbent)
{
    DEFINE_DMA_BUF_EXPORT_INFO(info);
    struct device *dev = local_dev, *owner;
    struct pci_dev *pdev;
    struct nv_peer_buf *p;
    struct scatterlist *sg;
    u64 start, end;
    int bar1, slot = 0;
    const char *rejection = "domain";
    int ret = -EOPNOTSUPP;
    if (!dev || !dev_is_pci(dev) || !dma_out || !owner_out || !bytes || bytes > UINT_MAX ||
        !IS_ALIGNED(cpu_resource | bytes, PAGE_SIZE) || !nv_peer_endpoint(to_pci_dev(dev)))
        return -EINVAL;
    owner = nv_rs_rmapi_gpu_device_get(owner_gpu);
    if (!owner)
        return -ENODEV;
    if (dev == owner || !dev_is_pci(owner) || !nv_peer_endpoint(to_pci_dev(owner)))
        goto put;
    pdev = to_pci_dev(owner);
    if (nv_peer_pair_suspended(to_pci_dev(dev), pdev)) {
        if (pm_refused)
            *pm_refused = true;
        ret = -EBUSY;
        goto put;
    }
    if (peer_vmm_read) {
        int route = nv_peer_slot(peer_vmm_relay, to_pci_dev(dev)->bus->number, pdev->bus->number);
        slot = nv_peer_lab_slot(route, incumbent);
    }
    if (nv_rs_native_mask()) {
        int route = nv_peer_slot(true, to_pci_dev(dev)->bus->number, pdev->bus->number);
        slot = nv_peer_native_slot(route, nv_rs_native_mask());
    }
    if (slot < 0 || READ_ONCE(nv_peer_slots[slot]))
        goto put;
    bar1 = nv_rs_pci_bar_index(pdev, 1);
    start = pci_resource_start(pdev, bar1);
    end = pci_resource_end(pdev, bar1);
    if (!start || !(pci_resource_flags(pdev, bar1) & IORESOURCE_MEM) ||
        cpu_resource < start || cpu_resource > end || bytes - 1 > end - cpu_resource ||
        pci_p2pdma_distance_many(pdev, &dev, 1, true) < 0)
        goto put;
    p = kzalloc(sizeof(*p), GFP_KERNEL);
    if (!p) { ret = -ENOMEM; goto put; }
    p->owner = owner;
    p->requester = get_device(dev);
    p->vec = (struct phys_vec){ .paddr = cpu_resource, .len = bytes };
    info.ops = &nv_peer_ops;
    info.size = bytes;
    info.flags = nv_rs_native_mask() ? O_RDWR : O_RDONLY;
    info.priv = p;
    p->buf = dma_buf_export(&info);
    if (IS_ERR(p->buf)) {
        ret = PTR_ERR(p->buf);
        put_device(p->requester);
        kfree(p);
        goto put;
    }
    p->att = dma_buf_dynamic_attach(p->buf, dev, &nv_peer_import, p);
    if (IS_ERR(p->att)) { ret = PTR_ERR(p->att); goto drop; }
    p->sgt = dma_buf_map_attachment_unlocked(p->att, nv_rs_native_mask() ? DMA_BIDIRECTIONAL : DMA_TO_DEVICE);
    if (IS_ERR(p->sgt)) { ret = PTR_ERR(p->sgt); goto detach; }
    sg = p->sgt->sgl;
    if (READ_ONCE(p->invalid) || !sg || !nv_peer_extent(p->sgt->nents, sg_dma_address(sg),
            sg_dma_len(sg), bytes, dma_get_mask(dev))) {
        ret = -ERANGE;
        dma_buf_unmap_attachment_unlocked(p->att, p->sgt, nv_rs_native_mask() ? DMA_BIDIRECTIONAL : DMA_TO_DEVICE);
        goto detach;
    }
    if (peer_vmm_read || nv_rs_native_mask()) {
        struct iommu_domain *dom = iommu_get_domain_for_dev(dev);
        u64 off;
        /* Different root ports: require requester translation of EVERY page.
         * Never use a raw bus address, nor accept an IOVA that decodes as
         * local switch MMIO before the TLP reaches the root complex. */
        u64 dma = sg_dma_address(sg);
        /* nv_peer_extent checked length, DMA mask and inclusive end. */
        if (!dom || !iommu_is_dma_domain(dom))
            goto translation_failed;
        if (dma == pci_bus_address(pdev, bar1) + (cpu_resource - start)) {
            rejection = "identity";
            goto translation_failed;
        }
        if (!nv_peer_iova_outside_mmio(to_pci_dev(dev)->bus, dma, dma + bytes - 1)) {
            rejection = "pci-window";
            goto translation_failed;
        }
        for (off = 0; off < bytes; off += PAGE_SIZE) {
            if (iommu_iova_to_phys(dom, dma + off) != cpu_resource + off) {
                rejection = "page-translation";
                goto translation_failed;
            }
        }
        /* Diagnostic only. Identify which verified mappings SG14 rejected. */
        if (dma <= 0xefffffffULL && dma + bytes - 1 >= 0x30000000ULL)
            dev_info_ratelimited(dev, "TU116 verified IOVA in former PCI window bytes=%llu\n",
                                 bytes);
        dev_info(dev, "TU116 translated IOVA verified pages=%llu\n", bytes >> PAGE_SHIFT);
    }
    if (nv_rs_native_mask())
        dev_info_ratelimited(dev,"TU116 native BAR1 verified owner=%s bytes=%llu slot=%d\n",
                             dev_name(owner),bytes,slot);
    nv_peer_register_slot(p, slot);
    *dma_out = sg_dma_address(sg);
    *owner_out = p;
    dev_info_ratelimited(dev, "P2PDMA owner=%s bytes=%llu dma_matches_bus=%d (not a transfer or route classification)\n",
                         dev_name(owner), bytes,
                         *dma_out == pci_bus_address(pdev, bar1) + (cpu_resource - start));
    return 0;
translation_failed:
    dev_info(dev, "TU116 translation rejected bytes=%llu reason=%s\n", bytes, rejection);
    ret = -ERANGE;
    dma_buf_unmap_attachment_unlocked(p->att, p->sgt, nv_rs_native_mask() ? DMA_BIDIRECTIONAL : DMA_TO_DEVICE);
detach:
    dma_buf_detach(p->buf, p->att);
drop:
    dma_buf_put(p->buf);
    return ret;
put:
    put_device(owner);
    return ret;
}

int nv_rs_uvm_peer_map(void *local_dev, u32 owner_gpu, u64 cpu_resource, u64 bytes,
                       u64 *dma_out, void **owner_out, void *incumbent)
{
    int ret = -EOPNOTSUPP;
    mutex_lock(&nv_peer_gate);
    if ((nv_rs_lab_read_enabled() && bytes <= SZ_2M) ||
         (nv_rs_native_mask() && capable(CAP_SYS_ADMIN) && bytes <= SZ_256M)) {
        ret = nv_peer_map_locked(local_dev, owner_gpu, cpu_resource, bytes, dma_out, owner_out, NULL, incumbent);
        if (!ret)
            atomic_inc(&nv_peer_active);
    }
    mutex_unlock(&nv_peer_gate);
    return ret;
}

/* Release the provider attachment exactly once. The cookie and backing
 * survive until the normal channel, generation and retirement checks. */
static void nv_peer_detach_dma(struct nv_peer_buf *p)
{
    unsigned int owner = to_pci_dev(p->owner)->bus->number - 0x21;
    bool last_outbound;

    if (!p->sgt)
        return;
    dma_buf_unmap_attachment_unlocked(p->att, p->sgt,
                                      nv_rs_native_mask() ? DMA_BIDIRECTIONAL : DMA_TO_DEVICE);
    dma_buf_detach(p->buf, p->att);
    p->sgt = NULL;
    p->att = NULL;
    if (nv_rs_native_mask())
        atomic_dec(&nv_peer_attached[p->slot / NV_PEER_DMA_LIMIT]);
    last_outbound = atomic_dec_and_test(&nv_peer_outbound[to_pci_dev(p->requester)->bus->number - 0x21]);
    if (atomic_dec_and_test(&nv_peer_inbound[owner]) || last_outbound)
        wake_up_all(&nv_peer_wait);
}

/* RM -> UVM -> peer_gate held. The requester just completed a checked
 * PTE downgrade, global system barrier and PCI transaction drain. */
bool nv_rs_peer_withdraw_dma(void *cookie)
{
    struct nv_peer_buf *p = cookie;

    lockdep_assert_held(&nv_peer_gate);
    if (!nv_rs_peer_drainable(p) ||
        (!(nv_peer_blocked & BIT(to_pci_dev(p->owner)->bus->number - 0x21)) &&
         !(nv_peer_draining & BIT(to_pci_dev(p->requester)->bus->number - 0x21))))
        return false;
    nv_peer_detach_dma(p);
    return true;
}

void nv_rs_uvm_peer_unmap(void *local_dev, void *owner_dev, u64 dma, u64 bytes)
{
    struct nv_peer_buf *p = owner_dev;
    unsigned int owner = to_pci_dev(p->owner)->bus->number - 0x21;
    unsigned int requester = to_pci_dev(p->requester)->bus->number - 0x21;

    WARN_ON_ONCE(p->requester != local_dev || p->vec.len != bytes ||
                 (p->sgt && sg_dma_address(p->sgt->sgl) != dma));
    nv_peer_detach_dma(p);
    WRITE_ONCE(nv_peer_slots[p->slot], NULL);
    dma_buf_put(p->buf);
    if (peer_vmm_read)
        dev_info((struct device *)local_dev, "TU116 RO DMA detached bytes=%llu\n", bytes);
    if (nv_rs_native_mask())
        dev_info_ratelimited((struct device *)local_dev, "TU116 native detached bytes=%llu\n", bytes);
    atomic_dec(&nv_peer_active);
    atomic_dec(&nv_peer_refs[requester]);
    atomic_dec(&nv_peer_refs[owner]);
}

/* No address or attachment escapes. PCI removal takes the same gate before
 * the provider can disappear. Never wait for a user or a GPU under it. */
int nv_rs_peer_probe_once(void *dev, u32 owner, u64 resource)
{
    unsigned int bit;
    bool pm_refused = false;
    int ret = -EBUSY;
    void *cookie = NULL;
    u64 dma = 0;
    if (!peer_route_probe || !capable(CAP_SYS_ADMIN) ||
        (owner != 0x2500 && owner != 0x2600))
        return -EPERM;
    bit = BIT(owner == 0x2500);
    mutex_lock(&nv_peer_gate);
    if (!nv_peer_blocked && !atomic_read(&nv_peer_active) && !(nv_peer_probed & bit)) {
        /* A PM refusal precedes the DMA attempt. Keep the one-shot probe
         * available when this pair becomes active again. */
        ret = nv_peer_map_locked(dev, owner, resource, PAGE_SIZE, &dma, &cookie, &pm_refused, NULL);
        if (!pm_refused)
            nv_peer_probed |= bit;
        if (!ret) {
            atomic_inc(&nv_peer_active);
            nv_rs_uvm_peer_unmap(dev, cookie, dma, PAGE_SIZE);
        }
        pr_info("nvidia_rs: route probe owner=%x rc=%d no peer PTE, no transfer\n", owner, ret);
    }
    mutex_unlock(&nv_peer_gate);
    return ret;
}

#endif

void nv_rs_uvm_dev_put(void *dev_ptr)
{
    if (dev_ptr)
        put_device(dev_ptr);
}

int nv_rs_uvm_alloc_pt_page_for_dev(void *dev_ptr, u64 *dma_out, void **cpu_out,
                                    bool *coherent_out)
{
    struct device *dev = dev_ptr;
    struct page *page;
    dma_addr_t dma = 0;
    void *cpu;

    if (!dma_out || !cpu_out || !coherent_out)
        return -EINVAL;
    *coherent_out = false;
    if (dev) {
        u64 mask = dma_get_mask(dev);
        u64 limit = dev->bus_dma_limit ? min(mask, dev->bus_dma_limit) : mask;

        /* Prefer normal-memory streaming DMA under the widened DMA mask rather
         * than dma_alloc_coherent(). Probe keeps coherent_dma_mask at 32 bits
         * for 32-bit DMA leases, so coherent page-table pages pull from
         * ZONE_DMA32 and exhaust it under large multi-GPU cudaHostRegister
         * mappings. Skip streaming DMA whenever swiotlb could bounce the page
         * (swiotlb=force, confidential computing, or a page above the device's
         * direct DMA limit), because dma_sync_single_for_device() copies into
         * a bounce buffer with memcpy (which is not guaranteed atomic for 8B
         * GPU PTE/PDE updates) and fall back to dma_alloc_coherent() instead. */
        if (!is_swiotlb_force_bounce(dev) && limit > DMA_BIT_MASK(32)) {
            page = alloc_page(GFP_KERNEL | __GFP_ZERO);
            if (!page)
                return -ENOMEM;
            if ((u64)PFN_PHYS(page_to_pfn(page)) + PAGE_SIZE - 1 <= limit) {
                dma = dma_map_page(dev, page, 0, PAGE_SIZE, DMA_TO_DEVICE);
                if (!dma_mapping_error(dev, dma)) {
                    *dma_out = (u64)dma;
                    *cpu_out = page_address(page);
                    *coherent_out = false;
                    return 0;
                }
            }
            __free_page(page);
        }

        cpu = dma_alloc_coherent(dev, PAGE_SIZE, &dma, GFP_KERNEL);
        if (!cpu)
            return -ENOMEM;
        memset(cpu, 0, PAGE_SIZE);
        *dma_out = (u64)dma;
        *cpu_out = cpu;
        *coherent_out = true;
        return 0;
    }
    return nv_rs_uvm_alloc_pt_page(dma_out, cpu_out);
}

void nv_rs_uvm_free_pt_page_for_dev(void *dev_ptr, void *cpu_ptr, u64 dma_addr,
                                    bool coherent)
{
    struct device *dev = dev_ptr;
    if (!cpu_ptr)
        return;
    if (dev) {
        if (coherent) {
            dma_free_coherent(dev, PAGE_SIZE, cpu_ptr, (dma_addr_t)dma_addr);
        } else {
            dma_unmap_page(dev, (dma_addr_t)dma_addr, PAGE_SIZE, DMA_TO_DEVICE);
            __free_page(virt_to_page(cpu_ptr));
        }
    } else {
        free_page((unsigned long)cpu_ptr);
    }
}

int nv_rs_uvm_alloc_fault_ring(u32 gpu_id, u64 *dma_out, void **cpu_out,
                               void **dev_out, u32 *entries_out)
{
    struct device *dev;
    dma_addr_t dma = 0;
    void *cpu;
    struct page *p;

    if (!dma_out || !cpu_out || !dev_out || !entries_out)
        return -EINVAL;
    dev = nv_rs_uvm_dev_get(gpu_id);
    if (dev) {
        cpu = dma_alloc_coherent(dev, 4 * PAGE_SIZE, &dma, GFP_KERNEL);
        if (!cpu) {
            put_device(dev);
            return -ENOMEM;
        }
        memset(cpu, 0, 4 * PAGE_SIZE);
        *dma_out = (u64)dma;
        *cpu_out = cpu;
        *dev_out = dev;
        *entries_out = (4 * PAGE_SIZE) / 32;
        return 0;
    }
    /* Order 2 = 4 pages = 16 KiB = 512 x 32-byte NVC369_BUF_ENTRY slots. */
    p = alloc_pages(GFP_KERNEL_ACCOUNT | __GFP_ZERO, 2);
    if (!p)
        return -ENOMEM;
    *dma_out = (u64)PFN_PHYS(page_to_pfn(p));
    *cpu_out = page_address(p);
    *dev_out = NULL;
    *entries_out = (4 * PAGE_SIZE) / 32;
    return 0;
}

void nv_rs_uvm_free_fault_ring(void *dev_ptr, void *cpu_ptr, u64 dma_addr)
{
    struct device *dev = dev_ptr;
    if (!cpu_ptr) {
        if (dev)
            put_device(dev);
        return;
    }
    if (dev) {
        dma_free_coherent(dev, 4 * PAGE_SIZE, cpu_ptr, (dma_addr_t)dma_addr);
        put_device(dev);
    } else {
        __free_pages(virt_to_page(cpu_ptr), 2);
    }
}

u64 nv_rs_uvm_cpu_to_phys(void *cpu_ptr)
{
    if (!cpu_ptr)
        return 0;
    return (u64)PFN_PHYS(page_to_pfn(virt_to_page(cpu_ptr)));
}

u64 nv_rs_uvm_cpu_to_dma(u32 gpu_id, void *cpu_ptr)
{
    struct device *dev;
    struct page *page;
    dma_addr_t dma;
    u64 existing = 0;
    int rc;

    if (!cpu_ptr)
        return 0;

    mutex_lock(&nv_rs_uvm_cpu_dma_lock);
    if (nv_rs_uvm_dma_find(cpu_ptr, gpu_id, &existing)) {
        mutex_unlock(&nv_rs_uvm_cpu_dma_lock);
        return existing;
    }
    mutex_unlock(&nv_rs_uvm_cpu_dma_lock);

    page = virt_to_page(cpu_ptr);
    dev = nv_rs_uvm_dev_get(gpu_id);
    if (!dev)
        return (u64)PFN_PHYS(page_to_pfn(page));
    /* Hold a page reference across the lifetime of the DMA mapping so concurrent
     * page release cannot reuse the page before dma_unmap_page() completes. */
    get_page(page);
    dma = dma_map_page(dev, page, 0, PAGE_SIZE, DMA_BIDIRECTIONAL);
    if (dma_mapping_error(dev, dma)) {
        put_page(page);
        put_device(dev);
        return 0;
    }

    mutex_lock(&nv_rs_uvm_cpu_dma_lock);
    rc = nv_rs_uvm_dma_insert(cpu_ptr, page, gpu_id, dev, (u64)dma, &existing);
    mutex_unlock(&nv_rs_uvm_cpu_dma_lock);
    if (rc == 0)
        return (u64)dma;

    dma_unmap_page(dev, dma, PAGE_SIZE, DMA_BIDIRECTIONAL);
    put_page(page);
    put_device(dev);
    return rc == 1 ? existing : 0;
}

/* Read-only batch of already mapped pages, never creates a DMA mapping.
 * The outer fault-service locks retain the existing range/engine lifetime;
 * this leaf mutex is acquired in the same order as cpu_to_dma(). */
int nv_rs_uvm_cached_dma_prefix(u32 gpu_id, void *const *cpu_pages, u64 first_dma, u32 count);
int nv_rs_uvm_cached_dma_prefix(u32 gpu_id, void *const *cpu_pages, u64 first_dma, u32 count)
{
    int matched;
    if (!cpu_pages || !count || count > 32 || !cpu_pages[0])
        return -1;
    mutex_lock(&nv_rs_uvm_cpu_dma_lock);
    matched = nv_rs_uvm_dma_cached_prefix(cpu_pages, gpu_id, first_dma, count);
    mutex_unlock(&nv_rs_uvm_cpu_dma_lock);
    return matched;
}

static void nv_rs_uvm_unmap_cpu_dma(void *cpu_ptr)
{
    struct nv_rs_uvm_cpu_dma_record rec;

    if (!cpu_ptr)
        return;
    for (;;) {
        bool found;

        mutex_lock(&nv_rs_uvm_cpu_dma_lock);
        found = nv_rs_uvm_dma_pop_cpu(cpu_ptr, &rec);
        mutex_unlock(&nv_rs_uvm_cpu_dma_lock);
        if (!found)
            break;
        dma_unmap_page(rec.dev, (dma_addr_t)rec.dma, PAGE_SIZE, DMA_BIDIRECTIONAL);
        put_page(rec.page);
        put_device(rec.dev);
    }
}

void nv_rs_uvm_unmap_gpu_dev(struct device *dev)
{
    struct nv_rs_uvm_cpu_dma_record records[16] = {};
    u32 dead_head;

    if (!dev)
        return;
    mutex_lock(&nv_rs_uvm_cpu_dma_lock);
    dead_head = nv_rs_uvm_dma_detach_dev(dev);
    mutex_unlock(&nv_rs_uvm_cpu_dma_lock);
    while (dead_head) {
        u32 count, i;

        mutex_lock(&nv_rs_uvm_cpu_dma_lock);
        count = nv_rs_uvm_dma_pop_detached_batch(&dead_head, records, ARRAY_SIZE(records));
        mutex_unlock(&nv_rs_uvm_cpu_dma_lock);
        if (!count)
            break;
        for (i = 0; i < count; i++) {
            dma_unmap_page(records[i].dev, (dma_addr_t)records[i].dma,
                           PAGE_SIZE, DMA_BIDIRECTIONAL);
            put_page(records[i].page);
            put_device(records[i].dev);
        }
    }
}

void nv_rs_uvm_retire_pci_dma(struct device *dev)
{
    mutex_lock(&nv_rs_uvm_lock);
    nv_rs_uvm_retire_gpu_page_trees(dev);
    nv_rs_uvm_unmap_gpu_dev(dev);
    mutex_unlock(&nv_rs_uvm_lock);
}

/* GA10x end (ga10x.rs) calls this under the RM API node lock, before the GPU's kernel-side video memory allocator
 * and its BAR1 window go: page trees with tables there stop using them (same rmapi -> uvm order as elsewhere). */
void nv_rs_uvm_vid_area_ending(u32 gpu_id)
{
    mutex_lock(&nv_rs_uvm_lock);
    nv_rs_uvm_vid_area_lost(gpu_id);
    mutex_unlock(&nv_rs_uvm_lock);
}

void nv_rs_uvm_write32(void *cpu_ptr, u32 offset, u32 val)
{
    if (cpu_ptr && offset <= PAGE_SIZE - sizeof(u32)) {
        smp_wmb();
        WRITE_ONCE(*(u32 *)((u8 *)cpu_ptr + offset), val);
    }
}

/* UVM kernel memory is charged to the caller's memory cgroup, as stock nvidia-uvm does
 * (uvm_mem.c NV_UVM_GFP_FLAGS_ACCOUNT). */
void *nv_rs_uvm_kvzalloc(size_t size)
{
    return kvzalloc(size, GFP_KERNEL_ACCOUNT);
}

/* Budget for eagerly allocated UVM kernel pages (semaphore pools, managed mmap ranges):
 * half of RAM, like the RM sysmem budget on a runtime engine. */
u64 nv_rs_uvm_eager_budget_bytes(void)
{
    return ((u64)totalram_pages() << PAGE_SHIFT) / 2;
}

void nv_rs_uvm_kvfree(void *ptr)
{
    kvfree(ptr);
}

void nv_rs_uvm_cond_resched(void)
{
    cond_resched();
}

/* The UVM tools commands that copy to or from user memory (nv_rs_uvm_file_tools_copy) run with no
 * lock held and take nv_rs_uvm_lock only around each look at the VA space, as stock uvm_tools.c
 * drops the VA space lock around its user copies: a user page fault under nv_rs_uvm_lock would
 * invert the order nv_rs_uvm_mmap takes (mmap_lock, then nv_rs_uvm_lock). */
void nv_rs_uvm_tools_lock(void)
{
    mutex_lock(&nv_rs_uvm_lock);
}

void nv_rs_uvm_tools_unlock(void)
{
    mutex_unlock(&nv_rs_uvm_lock);
}

/* Bytes not copied, as copy_to_user / copy_from_user. */
size_t nv_rs_uvm_copy_to_user(u64 user, const void *src, size_t len)
{
    return copy_to_user(u64_to_user_ptr(user), src, len);
}

size_t nv_rs_uvm_copy_from_user(void *dst, u64 user, size_t len)
{
    return copy_from_user(dst, u64_to_user_ptr(user), len);
}

int nv_rs_uvm_alloc_pt_page(u64 *phys_out, void **cpu_out)
{
    struct page *p;
    if (!phys_out || !cpu_out)
        return -EINVAL;
    p = alloc_page(GFP_KERNEL_ACCOUNT | __GFP_ZERO);
    if (!p)
        return -ENOMEM;
    *phys_out = (u64)PFN_PHYS(page_to_pfn(p));
    *cpu_out = page_address(p);
    return 0;
}

void nv_rs_uvm_free_pt_page(void *cpu_ptr)
{
    if (!cpu_ptr)
        return;
    nv_rs_uvm_unmap_cpu_dma(cpu_ptr);
    free_page((unsigned long)cpu_ptr);
}

void nv_rs_uvm_write64_for_dev(void *dev_ptr, void *cpu_ptr, u64 dma_addr,
                               bool coherent, u32 offset, u64 val)
{
    struct device *dev = dev_ptr;

    if (!cpu_ptr || offset > PAGE_SIZE - sizeof(u64))
        return;
    if (dev && !coherent)
        dma_sync_single_for_cpu(dev, (dma_addr_t)(dma_addr + offset),
                                sizeof(u64), DMA_TO_DEVICE);
    smp_wmb();
    WRITE_ONCE(*(u64 *)((u8 *)cpu_ptr + offset), val);
    if (dev && !coherent)
        dma_sync_single_for_device(dev, (dma_addr_t)(dma_addr + offset),
                                   sizeof(u64), DMA_TO_DEVICE);
}

static void nv_rs_uvm_store64_batch_for_dev(void *dev_ptr, void *cpu_ptr, u64 dma_addr,
                                            bool coherent, u32 first_offset,
                                            const u64 *vals, u32 count)
{
    struct device *dev = dev_ptr;
    size_t bytes;
    u64 *dst;
    u32 i;

    if (!cpu_ptr || count == 0 || count > PAGE_SIZE / sizeof(u64))
        return;
    bytes = (size_t)count * sizeof(u64);
    if (first_offset > PAGE_SIZE - bytes || (first_offset & (sizeof(u64) - 1)) != 0)
        return;
    if (dev && !coherent)
        dma_sync_single_for_cpu(dev, (dma_addr_t)(dma_addr + first_offset),
                                bytes, DMA_TO_DEVICE);
    smp_wmb();
    dst = (u64 *)((u8 *)cpu_ptr + first_offset);
    if (vals) {
        for (i = 0; i < count; i++)
            WRITE_ONCE(dst[i], vals[i]);
    } else {
        for (i = 0; i < count; i++)
            WRITE_ONCE(dst[i], 0);
    }
    smp_wmb();
    if (dev && !coherent)
        dma_sync_single_for_device(dev, (dma_addr_t)(dma_addr + first_offset),
                                   bytes, DMA_TO_DEVICE);
}

void nv_rs_uvm_write64_batch_for_dev(void *dev_ptr, void *cpu_ptr, u64 dma_addr,
                                     bool coherent, u32 first_offset,
                                     const u64 *vals, u32 count)
{
    if (!vals)
        return;
    nv_rs_uvm_store64_batch_for_dev(dev_ptr, cpu_ptr, dma_addr, coherent,
                                    first_offset, vals, count);
}

void nv_rs_uvm_zero64_batch_for_dev(void *dev_ptr, void *cpu_ptr, u64 dma_addr,
                                    bool coherent, u32 first_offset, u32 count)
{
    nv_rs_uvm_store64_batch_for_dev(dev_ptr, cpu_ptr, dma_addr, coherent,
                                    first_offset, NULL, count);
}

int nv_rs_uvm_insert_page(void *vma_ptr, u64 addr, void *cpu_ptr)
{
    struct vm_area_struct *vma = vma_ptr;
    struct page *page;
    if (!vma || !cpu_ptr)
        return -EINVAL;
#ifdef CONFIG_X86
    /* Pre-set hardware _PAGE_DIRTY on writable anonymous UVM CPU PTEs (safe: _PAGE_RW is set
     * so x86 pfn_pte shadow-stack checks pass, and alloc_page() has mapping == NULL) to avoid
     * hardware dirty-bit RMW PTE walks on first CPU write to each 4 KiB page. */
    {
        pgprot_t cur_prot = READ_ONCE(vma->vm_page_prot);
        if ((vma->vm_flags & VM_WRITE) &&
            (pgprot_val(cur_prot) & _PAGE_RW) &&
            !(pgprot_val(cur_prot) & _PAGE_DIRTY))
            WRITE_ONCE(vma->vm_page_prot,
                       __pgprot(pgprot_val(cur_prot) | _PAGE_DIRTY));
    }
#endif
    page = virt_to_page(cpu_ptr);
    return vm_insert_page(vma, (unsigned long)addr, page);
}

struct nv_rs_uvm_handle {
    void *state;
};

static int nv_rs_uvm_open(struct inode *inode, struct file *file)
{
    struct nv_rs_uvm_handle *handle;
    int err;
    (void)inode;
    if (nv_rs_uvm_file_align() > ARCH_KMALLOC_MINALIGN ||
        nv_rs_uvm_file_size() > 4 * 1024 * 1024)
        return -EINVAL;
    handle = kzalloc(sizeof(*handle), GFP_KERNEL_ACCOUNT);
    if (!handle)
        return -ENOMEM;
    handle->state = kvzalloc(nv_rs_uvm_file_size(), GFP_KERNEL_ACCOUNT);
    if (!handle->state) {
        kfree(handle);
        return -ENOMEM;
    }
    nv_rs_rmapi_node_lock();
    err = nv_rs_uvm_file_init(handle->state);
    nv_rs_rmapi_node_unlock();
    if (err) {
        kvfree(handle->state);
        kfree(handle);
        return err;
    }
    file->private_data = handle;
    return 0;
}

static int nv_rs_uvm_release(struct inode *inode, struct file *file)
{
    struct nv_rs_uvm_handle *handle = file->private_data;
    (void)inode;
    if (!handle)
        return 0;
    nv_rs_rmapi_node_lock();
    mutex_lock(&nv_rs_uvm_lock);
    nv_rs_uvm_file_release(handle->state);
    mutex_unlock(&nv_rs_uvm_lock);
    nv_rs_rmapi_node_unlock();
    kvfree(handle->state);
    kfree(handle);
    return 0;
}

/* nvidia_rs extension (not in NVIDIA's UVM ABI): export the video memory behind a CUDA device pointer as a
 * dma-buf fd. libcuda's own cuMemGetHandleForAddressRange(DMA_BUF_FD) refuses this GPU in user space
 * (CU_DEVICE_ATTRIBUTE_DMA_BUF_SUPPORTED=0) before asking the kernel; this asks the kernel directly. Issued on
 * the process's own /dev/nvidia-uvm VA-space fd (the one libcuda opened): [va, va + size) must lie inside one
 * cuMemAlloc / cuMemMap external mapping of it, page aligned, and the memory's RM client must belong to rm_fd
 * (an RM file the caller holds, as for NV_ESC_EXPORT_TO_DMABUF_FD). status is the NV_STATUS (0 = fd is valid). */
#define NV_RS_UVM_EXPORT_DMABUF 0x4e520001u
struct nv_rs_uvm_export_dmabuf_params {
    u64 va;     /* IN: CUDA device pointer */
    u64 size;   /* IN: bytes */
    u32 flags;  /* IN: bit 0 = the dma-buf may be mmap()ed by the CPU (write-combined BAR1); others 0 */
    s32 fd;     /* OUT */
    u32 status; /* OUT */
    s32 rm_fd;  /* IN: the RM control (or device) fd whose client owns the memory, as UVM's rmCtrlFd */
};
extern int nv_rs_uvm_file_external_object(void *file, u64 va, u64 len, u32 *client, u32 *object,
                                          u64 *offset);
extern int nv_rs_rmapi_export_dmabuf_object(int rm_fd, u32 h_client, u32 h_memory, u64 offset,
                                            u64 size, bool allow_mmap, u32 *status_out,
                                            struct nv_rs_dmabuf_pending *pending);

static long nv_rs_uvm_export_dmabuf(struct nv_rs_uvm_handle *handle, unsigned long arg)
{
    struct nv_rs_uvm_export_dmabuf_params p;
    struct nv_rs_dmabuf_pending pending = { 0 };
    u32 client = 0, object = 0;
    u64 offset = 0;
    int rc;

    if (!handle)
        return -EBADFD;
    if (copy_from_user(&p, (void __user *)arg, sizeof(p)))
        return -EFAULT;
    p.fd = -1;
    p.status = 0;
    if (p.flags & ~1u) {
        p.status = 0x0000001fu; /* NV_ERR_INVALID_ARGUMENT */
        goto out;
    }
    /* the lookup only reads this file's VA space; the export resolves the memory again under
     * the RM API lock, so a mapping that changes in between exports memory the caller still
     * owns or fails */
    if (mutex_lock_interruptible(&nv_rs_uvm_lock))
        return -ERESTARTSYS;
    rc = nv_rs_uvm_file_external_object(handle->state, p.va, p.size, &client, &object, &offset);
    mutex_unlock(&nv_rs_uvm_lock);
    if (rc != 0) {
        p.status = 0x0000001eu; /* NV_ERR_INVALID_ADDRESS: no external mapping covers [va, va + size) */
    } else {
        rc = nv_rs_rmapi_export_dmabuf_object(p.rm_fd, client, object, offset, p.size,
                                              p.flags & 1u, &p.status, &pending);
        if (rc == -ERESTARTSYS)
            return rc; /* a signal, not a bad argument: restart the call */
        if (rc >= 0)
            p.fd = rc;
    }
    if (p.status != 0)
        pr_info_ratelimited("nvidia_rs: UVM export dmabuf va=0x%llx size=0x%llx (client 0x%x memory 0x%x offset 0x%llx): status 0x%x\n",
                            p.va, p.size, client, object, offset, p.status);
out:
    /* the fd is installed only once the reply carrying it has arrived */
    if (copy_to_user((void __user *)arg, &p, sizeof(p))) {
        nv_rs_dmabuf_publish_fd(&pending, false);
        return -EFAULT;
    }
    nv_rs_dmabuf_publish_fd(&pending, true);
    return 0;
}

/*
 * Returns false ONLY for UVM ioctls that are strictly host VA-space metadata
 * operations and never touch RM handles, GSP-RM, GPU teardown, page tables,
 * or rmapi_node state (protected by nv_rs_uvm_lock alone, while
 * drain_deferred_tlb_and_frees(false) uses non-blocking flush_gpu_tlb_trylock
 * to prevent lock-order inversion).
 *
 * [S] 580.178.04 OGKM evidence (zero uvm_rm_locked_call / uvm_va_space_down_read_rm /
 * nvUvmInterface* calls; hold only uvm_va_space_down_write or down_read):
 * - 0x2a UVM_SET_PREFERRED_LOCATION:   uvm_policy.c:322-454  (va_space.rs: ManagedPolicy only)
 * - 0x2b UVM_UNSET_PREFERRED_LOCATION: uvm_policy.c:456-501  (va_space.rs: ManagedPolicy only)
 * - 0x2c UVM_ENABLE_READ_DUPLICATION:  uvm_policy.c:949-954  (va_space.rs: ManagedPolicy only)
 * - 0x2d UVM_DISABLE_READ_DUPLICATION: uvm_policy.c:956-961  (va_space.rs: ManagedPolicy only)
 * - 0x2f UVM_UNSET_ACCESSED_BY:        uvm_policy.c:692-697  (va_space.rs: set_bit=false, no prefetch)
 * - 0x48 UVM_VALIDATE_VA_RANGE:        uvm_va_range.c:762-776 (va_space.rs: &self lookup only)
 *
 * All other opcodes — including 0x2e (UVM_SET_ACCESSED_BY -> managed_prefetch_gpu),
 * 0x17/0x18/0x28/0x29 (range groups), 0x49 (UVM_CREATE_EXTERNAL_RANGE),
 * 0x4e (UVM_ALLOC_DEVICE_P2P -> stock uvm_va_range_device_p2p.c:515 calls RM),
 * and 0x51 (R615+ query residency) — keep nv_rs_rmapi_node_lock held.
 */
static bool nv_rs_uvm_cmd_needs_rm_lock(unsigned int cmd)
{
    switch (cmd) {
    case 0x2a: /* UVM_SET_PREFERRED_LOCATION */
    case 0x2b: /* UVM_UNSET_PREFERRED_LOCATION */
    case 0x2c: /* UVM_ENABLE_READ_DUPLICATION */
    case 0x2d: /* UVM_DISABLE_READ_DUPLICATION */
    case 0x2f: /* UVM_UNSET_ACCESSED_BY (never calls RM / managed_prefetch_gpu) */
    case 0x48: /* UVM_VALIDATE_VA_RANGE */
        return false;
    default:
        return true;
    }
}

static long nv_rs_uvm_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
    struct nv_rs_uvm_handle *handle = file->private_data;
    struct file *target_file = NULL;
    void *mm_other = NULL;
    bool mm_same = false;
    bool need_rm_lock;
    bool log_runtime, have_status = false;
    size_t size = 0, status_off = 0;
    u8 stack_buf[128];
    u8 *buf = NULL;
    int route, rc;
    struct nv_rs_external_map_diagnostic diagnostic = { 0 };

    if (!handle)
        return -EBADFD;
    if (cmd == NV_RS_UVM_EXPORT_DMABUF)
        return nv_rs_uvm_export_dmabuf(handle, arg);
    route = nv_rs_uvm_file_route_size(handle->state, cmd, &size);
    if (route < 0)
        return route;
    if (route == 1)
        return 0;
    buf = size <= sizeof(stack_buf) ? stack_buf : kvmalloc(size ? size : 1, GFP_KERNEL_ACCOUNT);
    if (!buf)
        return -ENOMEM;
    if (size && copy_from_user(buf, (void __user *)arg, size)) {
        if (buf != stack_buf)
            kvfree(buf);
        return -EFAULT;
    }
    if (unlikely(cmd == NV_RS_UVM_MM_INITIALIZE) && size >= 4) {
        s32 target_fd;
        memcpy(&target_fd, buf, sizeof(target_fd));
        target_file = fget(target_fd);
        if (target_file && target_file->f_op == &nv_rs_uvm_fops) {
            struct nv_rs_uvm_handle *other = target_file->private_data;
            if (other == handle)
                mm_same = true;
            else if (other)
                mm_other = other->state;
        }
    }
    need_rm_lock = nv_rs_uvm_cmd_needs_rm_lock(cmd);
    if (need_rm_lock)
        nv_rs_rmapi_node_lock();
    if (mutex_lock_interruptible(&nv_rs_uvm_lock)) {
        if (need_rm_lock)
            nv_rs_rmapi_node_unlock();
        if (target_file)
            fput(target_file);
        if (buf != stack_buf)
            kvfree(buf);
        return -ERESTARTSYS;
    }
    rc = nv_rs_uvm_file_ioctl(handle->state, cmd, buf, size, mm_same, mm_other,
                              &diagnostic, need_rm_lock);
    /* Resolve the per-file layout under the lock, then read the final status after tools copy. */
    log_runtime = nv_rs_runtime_engines();
    if (log_runtime)
        have_status = nv_rs_uvm_file_route_status_offset(handle->state, cmd, &status_off) == 0 &&
                      status_off + sizeof(u32) <= size;
    mutex_unlock(&nv_rs_uvm_lock);
    if (need_rm_lock)
        nv_rs_rmapi_node_unlock();
    if (target_file)
        fput(target_file);
    /* the tools commands that move data through user memory finish here, outside both locks */
    if (rc == 0)
        rc = nv_rs_uvm_file_tools_copy(handle->state, cmd, buf, size);
    if (log_runtime) {
        u32 rm_st = 0;
        if (have_status)
            memcpy(&rm_st, buf + status_off, sizeof(rm_st));
        /* Skip benign NV_WARN_* status codes (0x10000..=0x1ffff, e.g.
         * NV_WARN_NOTHING_TO_DO 0x10006 from UVM_MM_INITIALIZE when HMM is off)
         * when the ioctl itself succeeded. */
        if (rc != 0 || (rm_st != 0 && (rm_st < 0x10000u || rm_st > 0x1ffffu))) {
            u64 a0 = 0, a1 = 0;
            if (size >= 8)
                memcpy(&a0, buf, sizeof(a0));
            if (size >= 16)
                memcpy(&a1, buf + 8, sizeof(a1));
            if (cmd == NV_RS_UVM_MAP_EXTERNAL_ALLOCATION) {
                if (diagnostic.stage)
                    pr_info_ratelimited("nvidia_rs: rt UVM cmd=0x%x rc=%d rmStatus=0x%x stage=%s gpu_minor=%d mapped_bytes=%llu requested_bytes=%llu\n",
                                        cmd, rc, rm_st, diagnostic.stage, diagnostic.gpu_minor,
                                        diagnostic.mapped_bytes, a1);
                else
                    pr_info_ratelimited("nvidia_rs: rt UVM cmd=0x%x rc=%d rmStatus=0x%x requested_bytes=%llu\n",
                                        cmd, rc, rm_st, a1);
            } else
                pr_info_ratelimited("nvidia_rs: rt UVM cmd=0x%x rc=%d rmStatus=0x%x a0=0x%llx a1=0x%llx\n",
                    cmd, rc, rm_st, (unsigned long long)a0, (unsigned long long)a1);
        }
    }
    if (rc == 0 && size && copy_to_user((void __user *)arg, buf, size))
        rc = -EFAULT;
    if (buf != stack_buf)
        kvfree(buf);
    return rc;
}

#ifdef CONFIG_COMPAT
static long nv_rs_uvm_compat_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
    return nv_rs_uvm_ioctl(file, cmd, (unsigned long)compat_ptr(arg));
}
#endif

static void nv_rs_uvm_vma_close(struct vm_area_struct *vma)
{
    struct nv_rs_uvm_handle *handle;
    if (!vma || !vma->vm_file)
        return;
    handle = vma->vm_file->private_data;
    if (!handle)
        return;
    mutex_lock(&nv_rs_uvm_lock);
    nv_rs_uvm_file_vma_closed(handle->state, (u64)vma->vm_start);
    mutex_unlock(&nv_rs_uvm_lock);
}

static const struct vm_operations_struct nv_rs_uvm_vm_ops = {
    .close = nv_rs_uvm_vma_close,
};

static int nv_rs_uvm_mmap(struct file *file, struct vm_area_struct *vma)
{
    struct nv_rs_uvm_handle *handle = file->private_data;
    bool shared_rw;
    int rc;

    if (!handle)
        return -EBADFD;
    shared_rw = (vma->vm_flags & (VM_SHARED | VM_READ | VM_WRITE)) ==
                (VM_SHARED | VM_READ | VM_WRITE);
#if defined(NV_RS_HAVE_VMA_FLAGS_SET_WORD)
    vma_flags_set_word(&vma->flags, VM_MIXEDMAP | VM_DONTEXPAND | VM_DONTCOPY);
#elif defined(NV_RS_HAVE_VM_FLAGS_SET) || LINUX_VERSION_CODE >= KERNEL_VERSION(6, 3, 0)
    vm_flags_set(vma, VM_MIXEDMAP | VM_DONTEXPAND | VM_DONTCOPY);
#else
    vma->vm_flags |= VM_MIXEDMAP | VM_DONTEXPAND | VM_DONTCOPY;
#endif
    vma->vm_ops = &nv_rs_uvm_vm_ops;

    if (mutex_lock_interruptible(&nv_rs_uvm_lock))
        return -ERESTARTSYS;
    rc = nv_rs_uvm_file_mmap(handle->state, vma, (u64)vma->vm_start,
                             (u64)vma->vm_end,
                             (u64)vma->vm_pgoff << PAGE_SHIFT,
                             shared_rw, true);
    mutex_unlock(&nv_rs_uvm_lock);
    if (nv_rs_runtime_engines() && rc != 0)
        pr_info("nvidia_rs: rt UVM mmap [0x%lx, 0x%lx) off=0x%lx rc=%d\n",
                vma->vm_start, vma->vm_end, vma->vm_pgoff << PAGE_SHIFT, rc);
    return rc;
}

static const struct file_operations nv_rs_uvm_fops = {
    .owner = THIS_MODULE,
    .open = nv_rs_uvm_open,
    .release = nv_rs_uvm_release,
    .mmap = nv_rs_uvm_mmap,
    .unlocked_ioctl = nv_rs_uvm_ioctl,
#ifdef CONFIG_COMPAT
    .compat_ioctl = nv_rs_uvm_compat_ioctl,
#endif
    /* Match stock 580.178.04 uvm_fops: omit .llseek (NULL -> -ESPIPE on all kernels). */
};

static struct miscdevice nv_rs_uvm_device = {
    .minor = MISC_DYNAMIC_MINOR,
    .name = "nvidia-rs-uvm",
    .fops = &nv_rs_uvm_fops,
};

/* Stock 580.178.04 nvidia-uvm option (uvm_mmu.c:70-97): unset = video memory with a system memory fallback,
 * sys = system memory. vid keeps the fallback here: tables made under .mmap cannot reach the video memory
 * allocator. Other values keep the default, as in stock. */
static char *uvm_page_table_location;
module_param(uvm_page_table_location, charp, 0444);
MODULE_PARM_DESC(uvm_page_table_location,
                 "Set the location for UVM-allocated page tables. Choices are: vid, sys.");

bool nv_rs_uvm_pt_location_vid(void);
bool nv_rs_uvm_pt_location_vid(void)
{
    return !uvm_page_table_location || strcmp(uvm_page_table_location, "sys") != 0;
}

static bool uvm_sysfs_compat = true;
module_param(uvm_sysfs_compat, bool, 0444);
MODULE_PARM_DESC(uvm_sysfs_compat,
                 "Expose /sys/module/nvidia_uvm for built-in UVM when nvidia_rs owns major 195 (default 1; set 0 to disable)");
static bool nv_rs_sysfs_nvidia_uvm_linked;

int nv_rs_uvm_node_init(void)
{
    struct kobject *module = &THIS_MODULE->mkobj.kobj;
    int status;

    nv_rs_uvm_device.mode = nv_rs_device_file_initial_mode();
    status = misc_register(&nv_rs_uvm_device);

    if (status)
        return status;

    /* CUDA probes initstate before asking nvidia-modprobe to load stock UVM. */
    if (uvm_sysfs_compat && nv_rs_rmapi_owns_standard_nodes() && module->parent)
        nv_rs_sysfs_nvidia_uvm_linked =
            sysfs_create_link_nowarn(module->parent, module, "nvidia_uvm") == 0;
    return 0;
}

static void nv_rs_uvm_drain_cpu_dma_ht(void)
{
    struct nv_rs_uvm_cpu_dma_record records[16] = {};

    for (;;) {
        u32 count, i;

        mutex_lock(&nv_rs_uvm_cpu_dma_lock);
        count = nv_rs_uvm_dma_pop_batch(records, ARRAY_SIZE(records));
        mutex_unlock(&nv_rs_uvm_cpu_dma_lock);
        if (!count)
            break;
        for (i = 0; i < count; i++) {
            dma_unmap_page(records[i].dev, (dma_addr_t)records[i].dma,
                           PAGE_SIZE, DMA_BIDIRECTIONAL);
            put_page(records[i].page);
            put_device(records[i].dev);
        }
    }
    mutex_lock(&nv_rs_uvm_cpu_dma_lock);
    nv_rs_uvm_dma_release_storage();
    mutex_unlock(&nv_rs_uvm_cpu_dma_lock);
}

void nv_rs_uvm_node_exit(void)
{
    if (nv_rs_sysfs_nvidia_uvm_linked) {
        sysfs_remove_link(THIS_MODULE->mkobj.kobj.parent, "nvidia_uvm");
        nv_rs_sysfs_nvidia_uvm_linked = false;
    }
    nv_rs_uvm_fault_poll_shutdown();
    misc_deregister(&nv_rs_uvm_device);
    cancel_work_sync(&nv_rs_uvm_drain_work);
    nv_rs_rm_api_lock();
    nv_rs_rmapi_node_lock();
    mutex_lock(&nv_rs_uvm_lock);
    nv_rs_uvm_node_cleanup();
    mutex_unlock(&nv_rs_uvm_lock);
    nv_rs_rmapi_node_unlock();
    nv_rs_rm_api_unlock();
    cancel_work_sync(&nv_rs_uvm_drain_work);
    nv_rs_uvm_drain_cpu_dma_ht();
}
