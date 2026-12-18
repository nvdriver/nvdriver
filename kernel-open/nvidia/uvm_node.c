// SPDX-License-Identifier: MIT
/* Character-device adapter for /dev/nvidia-rs-uvm. User memory is copied here;
 * all UVM ioctl and VA-space rules live in Rust (src/nvidia/src/uvm). */
#include <linux/device.h>
#include <linux/dma-mapping.h>
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/fs_struct.h>
#include <linux/miscdevice.h>
#include <linux/version.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/namei.h>
#include <linux/numa.h>
#include <linux/pid.h>
#include <linux/pid_namespace.h>
#include <linux/rcupdate.h>
#include <linux/pci.h>
#include <linux/proc_fs.h>
#include <linux/sched/task.h>
#include <linux/seq_file.h>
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
#include "nv_rs_wq.h"
#include "rmapi_node.h"
#include "uvm_node.h"

#define NV_RS_UVM_MAP_EXTERNAL_ALLOCATION 0x21
struct nv_rs_external_map_diagnostic {
    const char *stage;
    s32 gpu_minor;
    u64 mapped_bytes;
};

#define NV_RS_UVM_REGISTER_GPU 0x25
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
extern void nv_rs_uvm_vid_area_lost(u32 gpu_id);
extern bool nv_rs_uvm_drain_deferred_frees(void);
extern u32 nv_rs_uvm_service_replayable_faults(u32 *pages_mapped_out, u32 *replays_out,
                                               u32 *cancelled_gpu_id_out,
                                               u64 *cancelled_inst_ptr_out,
                                               u64 *cancelled_va_out);

static DEFINE_MUTEX(nv_rs_uvm_lock);
static unsigned int nv_rs_uvm_proc_live;
/* The last unlocked lookup's result (a registration's, or nv_rs_uvm_proc_reap's before it
 * publishes), used under nv_rs_uvm_lock. */
static bool nv_rs_uvm_proc_exists;
/* A stock nvidia_uvm is loading or loaded: leave driver/nvidia-uvm to it. */
static bool nv_rs_uvm_proc_yield;
/* Bumped under nv_rs_uvm_lock whenever the built-in tree is created or removed, so a
 * registration can tell that its unlocked lookup raced with a tree change. */
static unsigned int nv_rs_uvm_proc_gen;

/* Entries taken out of use under nv_rs_uvm_lock and not removed yet: a bit per slot, and the
 * old tree. proc_remove waits for the readers of an info file or a link, and a reader keeps
 * the entry while it copies to its user buffer, which can fault for as long as userspace
 * wants (userfaultfd, FUSE). So no proc_remove runs under nv_rs_uvm_lock or the RM node lock:
 * nv_rs_uvm_proc_reap_work removes them with no driver lock held. Until it is done a dying
 * slot keeps its data for the old info file and its names stay taken, so nothing publishes
 * while a removal is pending (nv_rs_uvm_procfs_add_gpu). A GPU registered meanwhile is retained
 * without entries, and the work publishes it once the removal is done
 * (nv_rs_uvm_proc_publish_deferred): no registration waits for a reader. */
static u32 nv_rs_uvm_proc_dying;
static struct proc_dir_entry *nv_rs_uvm_proc_dying_root;
#define NV_RS_UVM_PROCFS_SLOTS 32 /* uvm::gpu_slots::PARENT_SLOTS */
/* The lowest slot whose GPU nv_rs_uvm_procfs_add_gpu put off because a removal was pending;
 * NV_RS_UVM_PROCFS_SLOTS when none was. */
static u32 nv_rs_uvm_proc_deferred_from = NV_RS_UVM_PROCFS_SLOTS;

static bool nv_rs_uvm_proc_reap_pending(void)
{
    return READ_ONCE(nv_rs_uvm_proc_dying) || READ_ONCE(nv_rs_uvm_proc_dying_root);
}

/* Whether driver/nvidia-uvm already exists in the global procfs tree (for example from a
 * loaded nvidia-uvm.ko). Every procfs mount shows the same proc_dir_entry tree, so look it
 * up from PID 1's root rather than the caller's, which a chroot or mount namespace can hide.
 * Not init_task's: from Linux 7.3 that is a private nullfs root, not the host's. The root is
 * taken as proc_root_link does (task_lock, then get_fs_root on task->fs).
 * May block on path lookup: call it with no driver locks held. */
static bool nv_rs_uvm_proc_tree_exists(void)
{
    struct task_struct *init;
    struct path root, existing;
    bool have_root = false;
    int err;

    rcu_read_lock();
    init = pid_task(find_pid_ns(1, &init_pid_ns), PIDTYPE_PID);
    if (init)
        get_task_struct(init);
    rcu_read_unlock();
    if (!init)
        return false;
    task_lock(init);
    if (init->fs) {
        get_fs_root(init->fs, &root);
        have_root = true;
    }
    task_unlock(init);
    put_task_struct(init);
    if (!have_root)
        return false;
    err = vfs_path_lookup(root.dentry, root.mnt, "proc/driver/nvidia-uvm", 0, &existing);
    path_put(&root);
    if (err)
        return false;
    path_put(&existing);
    return true;
}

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
static atomic_t nv_rs_uvm_fault_poll_active = ATOMIC_INIT(0);
static void nv_rs_uvm_fault_work_fn(struct work_struct *work);
static DECLARE_DELAYED_WORK(nv_rs_uvm_fault_work, nv_rs_uvm_fault_work_fn);
static const struct file_operations nv_rs_uvm_fops;

/* Zeroed 4 KiB sysmem page helpers for the 5-level GPU page-table tree
 * (streaming-mapped under the widened DMA mask) and UVM semaphore pools,
 * plus 16 KiB coherent contiguous ring for GV100 replayable faults. */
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
    u32 mapped = 0;
    u32 replays = 0;
    u32 raw = 0;
    u32 cancelled_gpu_id = 0;
    u64 cancelled_inst_ptr = 0;
    u64 cancelled_va = 0;
    (void)work;
    if (!atomic_read(&nv_rs_uvm_fault_poll_active))
        return;
    /* only tried: the RM API side may stop this worker while it holds the lock (same order as elsewhere) */
    if (nv_rs_rmapi_node_trylock()) {
        u32 chid = 0, tsg_id = 0, diag[3] = {0, 0, 0}, notified = 0;
        if (mutex_trylock(&nv_rs_uvm_lock)) {
            raw = nv_rs_uvm_service_replayable_faults(&mapped, &replays,
                                                      &cancelled_gpu_id,
                                                      &cancelled_inst_ptr,
                                                      &cancelled_va);
            mutex_unlock(&nv_rs_uvm_lock);
        }
        if (cancelled_inst_ptr != 0) {
            extern u32 nv_rs_rmapi_rc_recover_fault(u32 gpu_id, u64 inst_ptr, u32 xid_code,
                                                    u32 *ch_out, u32 *tsg_out, u32 *diag_out);
            notified = nv_rs_rmapi_rc_recover_fault(cancelled_gpu_id, cancelled_inst_ptr,
                                                    31, &chid, &tsg_id, diag);
        }
        nv_rs_rmapi_node_unlock();
        if (raw > 0) {
            pr_info("nvidia_rs: UVM replayable fault batch serviced: raw=%u mapped=%u replays=%u\n",
                    raw, mapped, replays);
        }
        if (cancelled_inst_ptr != 0) {
            pr_err("NVRM: Xid (PCI:%04x:%02x:%02x.0): 31, Channel %08x, TSG %u, FaultVA 0x%llx (inst=0x%llx notified=%u gr_st=0x%x ctx=0x%x eng=0x%x)\n",
                   (cancelled_gpu_id >> 16) & 0xffffu, (cancelled_gpu_id >> 8) & 0xffu,
                   cancelled_gpu_id & 0xffu,
                   chid, tsg_id, (unsigned long long)cancelled_va,
                   (unsigned long long)cancelled_inst_ptr, notified,
                   diag[0], diag[1], diag[2]);
        }
    }
    if (atomic_read(&nv_rs_uvm_fault_poll_active))
        queue_delayed_work(NV_RS_SYSTEM_DFL_WQ, &nv_rs_uvm_fault_work, 1);
}

void nv_rs_uvm_fault_poll_start(void)
{
    atomic_set(&nv_rs_uvm_fault_poll_active, 1);
    queue_delayed_work(NV_RS_SYSTEM_DFL_WQ, &nv_rs_uvm_fault_work, 1);
}

void nv_rs_uvm_fault_poll_stop(void)
{
    atomic_set(&nv_rs_uvm_fault_poll_active, 0);
    cancel_delayed_work_sync(&nv_rs_uvm_fault_work);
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
    bool proc_checked = false, proc_exists = false;
    unsigned int proc_gen = 0;
    bool need_rm_lock;
    bool log_runtime, have_status = false;
    size_t size = 0, status_off = 0;
    u8 stack_buf[128];
    u8 *buf = NULL;
    int route, rc = 0;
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
    for (;;) {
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
        if (cmd != NV_RS_UVM_REGISTER_GPU || nv_rs_uvm_proc_live ||
            (proc_checked && proc_gen == nv_rs_uvm_proc_gen)) {
            if (proc_checked && !nv_rs_uvm_proc_live)
                nv_rs_uvm_proc_exists = proc_exists;
            rc = nv_rs_uvm_file_ioctl(handle->state, cmd, buf, size, mm_same, mm_other,
                                      &diagnostic, need_rm_lock);
            break;
        }

        /* Path lookup can block, so drop both locks for it. If the built-in tree is
         * created or removed meanwhile, the result may describe that tree: look again. */
        proc_gen = nv_rs_uvm_proc_gen;
        mutex_unlock(&nv_rs_uvm_lock);
        if (need_rm_lock)
            nv_rs_rmapi_node_unlock();
        proc_exists = nv_rs_uvm_proc_tree_exists();
        proc_checked = true;
    }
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
    .mode = 0666,
};

/* /proc/driver/nvidia-uvm: the entries stock nvidia-uvm creates without uvm_enable_debug_procfs
 * (uvm_procfs.c, uvm_gpu.c init_parent_procfs_dir / init_procfs_dirs / init_procfs_files).
 * Rust (uvm::procfs, kernel/uvm_node.rs) chooses the GPU ids and names and counts retains, under
 * nv_rs_uvm_lock; this file only owns the entries and the values the info file prints, so the
 * info reader takes no UVM lock (stock's reader only trylocks its PM lock).
 *
 * Stock creates driver/nvidia-uvm, gpus and cpu at load. Here the tree exists only while the
 * built-in UVM retains a GPU, and never when the directory already exists: made at load, it
 * would make a later stock nvidia-uvm.ko (bridge mode) fail uvm_procfs_init and not load.
 * A GPU whose entries are skipped (a foreign tree owns the path) or fail is still registered;
 * Rust offers it to nv_rs_uvm_procfs_add_gpu again on later registrations. A GPU that finds
 * all NV_RS_UVM_PROCFS_SLOTS parent slots taken is not registered (NV_ERR_INSUFFICIENT_RESOURCES).
 *
 * A stock nvidia-uvm.ko loaded later (stock NVIDIA kept for another GPU) fails uvm_procfs_init,
 * and so its load, if the name is taken. A module notifier therefore removes the built-in tree
 * while nvidia_uvm is coming up, before its init runs, and keeps the path free until it is gone
 * or its load failed; the retained GPUs become pending and are published again by a later
 * registration. A load that was already past that point when the notifier was registered is
 * found in /sys/module before the tree is made (nv_rs_uvm_stock_uvm_present). */
#define NV_RS_UVM_PROCFS_INFO_MAX 320 /* uvm::procfs::INFO_TEXT_MAX */
#define NV_RS_UVM_PROCFS_DIR_MODE (S_IFDIR | S_IRUGO | S_IXUGO) /* NV_CREATE_PROC_DIR */

/* uvm::procfs::EntryNames */
struct nv_rs_uvm_procfs_names {
    char parent_dir[48];
    char gpu_dir[16];
    char id_link[16];
    char instance_link[48];
    char link_target[64];
};

struct nv_rs_uvm_procfs_gpu {
    struct proc_dir_entry *parent_dir;
    struct proc_dir_entry *gpu_dir;
    struct proc_dir_entry *id_link;
    struct proc_dir_entry *instance_link;
    u8 uuid[16];
    u32 id_value;
    int numa_node;
    atomic64_t retained;
};

extern size_t nv_rs_uvm_procfs_format_info(u32 id_value, const u8 *uuid, u64 retained_count,
                                           int closest_cpu_numa_node, char *out, size_t cap);
int nv_rs_uvm_procfs_add_gpu(u32 slot, u32 id_value, u32 gpu_id, const u8 *uuid, u64 retained,
                             const struct nv_rs_uvm_procfs_names *names);
void nv_rs_uvm_procfs_set_retained(u32 slot, u64 count);
void nv_rs_uvm_procfs_remove_gpu(u32 slot);

static struct proc_dir_entry *nv_rs_uvm_proc_root;
static struct proc_dir_entry *nv_rs_uvm_proc_gpus;
static struct nv_rs_uvm_procfs_gpu nv_rs_uvm_proc_gpu[NV_RS_UVM_PROCFS_SLOTS];

static void nv_rs_uvm_proc_reap(struct work_struct *work);
static DECLARE_WORK(nv_rs_uvm_proc_reap_work, nv_rs_uvm_proc_reap);
extern void nv_rs_uvm_procfs_publish_pending(u32 from);

/* GPUs were put off by a removal that is done, and the path is not left to a stock nvidia_uvm.
 * Called with nv_rs_uvm_lock held. */
static bool nv_rs_uvm_proc_publish_due(void)
{
    return nv_rs_uvm_proc_deferred_from < NV_RS_UVM_PROCFS_SLOTS &&
           !nv_rs_uvm_proc_reap_pending() && !nv_rs_uvm_proc_yield;
}

/* The GPUs registered while entries were being removed, published by nv_rs_uvm_proc_reap
 * once nothing is: what their registration would have done, under the same locks and after
 * the same lookup for a foreign tree (ours is gone when none is live). `gen` is the tree
 * generation after the removal; if the tree changed since and none is live, the lookup may
 * be stale, and whatever changed it publishes or defers again.
 *
 * The scan starts at the first GPU that was put off, and the request is taken before it runs.
 * When a publication fails, the removal of its partial entries is pending for the rest of the
 * scan, so every later GPU is put off again and asks for the next run, from its own slot on.
 * The GPU that failed is before that slot: it is left to the next registration, so that a
 * persistent failure cannot keep the work busy, and each run tries each GPU at most once. */
static void nv_rs_uvm_proc_publish_deferred(unsigned int gen)
{
    bool exists = nv_rs_uvm_proc_tree_exists();

    nv_rs_rmapi_node_lock();
    mutex_lock(&nv_rs_uvm_lock);
    if (nv_rs_uvm_proc_publish_due() && (nv_rs_uvm_proc_live || gen == nv_rs_uvm_proc_gen)) {
        u32 from = nv_rs_uvm_proc_deferred_from;

        if (!nv_rs_uvm_proc_live)
            nv_rs_uvm_proc_exists = exists;
        nv_rs_uvm_proc_deferred_from = NV_RS_UVM_PROCFS_SLOTS;
        nv_rs_uvm_procfs_publish_pending(from);
    }
    mutex_unlock(&nv_rs_uvm_lock);
    nv_rs_rmapi_node_unlock();
}

/* Removes the entries that were dying when it started, then frees their slots, then publishes
 * the GPUs put off meanwhile. Only this work touches a dying slot, so its entry pointers are
 * read without the lock. */
static void nv_rs_uvm_proc_reap(struct work_struct *work)
{
    struct proc_dir_entry *root;
    unsigned int gen;
    bool publish;
    u32 dying, slot;

    (void)work;
    mutex_lock(&nv_rs_uvm_lock);
    dying = nv_rs_uvm_proc_dying;
    root = nv_rs_uvm_proc_dying_root;
    mutex_unlock(&nv_rs_uvm_lock);
    for (slot = 0; slot < NV_RS_UVM_PROCFS_SLOTS; slot++) {
        struct nv_rs_uvm_procfs_gpu *gpu = &nv_rs_uvm_proc_gpu[slot];

        if (!(dying & BIT(slot)))
            continue;
        proc_remove(gpu->instance_link);
        proc_remove(gpu->id_link);
        proc_remove(gpu->parent_dir);
    }
    proc_remove(root);
    mutex_lock(&nv_rs_uvm_lock);
    for (slot = 0; slot < NV_RS_UVM_PROCFS_SLOTS; slot++)
        if (dying & BIT(slot))
            memset(&nv_rs_uvm_proc_gpu[slot], 0, sizeof(nv_rs_uvm_proc_gpu[slot]));
    WRITE_ONCE(nv_rs_uvm_proc_dying, nv_rs_uvm_proc_dying & ~dying);
    if (nv_rs_uvm_proc_dying_root == root)
        WRITE_ONCE(nv_rs_uvm_proc_dying_root, NULL);
    gen = ++nv_rs_uvm_proc_gen;
    /* With a removal still pending, the run it queued publishes. */
    publish = nv_rs_uvm_proc_publish_due();
    mutex_unlock(&nv_rs_uvm_lock);
    if (publish)
        nv_rs_uvm_proc_publish_deferred(gen);
}

/* deinit_procfs_files, deinit_procfs_dirs and deinit_parent_procfs_dir of the GPU in `slot`,
 * deferred to nv_rs_uvm_proc_reap. Called with nv_rs_uvm_lock held. */
static void nv_rs_uvm_proc_detach_gpu(u32 slot)
{
    WRITE_ONCE(nv_rs_uvm_proc_dying, nv_rs_uvm_proc_dying | BIT(slot));
    queue_work(NV_RS_SYSTEM_DFL_WQ, &nv_rs_uvm_proc_reap_work);
}

/* gpu_info_print_common, non-debug part. */
static int nv_rs_uvm_proc_gpu_info_show(struct seq_file *m, void *v)
{
    const struct nv_rs_uvm_procfs_gpu *gpu = m->private;
    char text[NV_RS_UVM_PROCFS_INFO_MAX];
    size_t len;

    (void)v;
    len = nv_rs_uvm_procfs_format_info(gpu->id_value, gpu->uuid, atomic64_read(&gpu->retained),
                                       gpu->numa_node, text, sizeof(text));
    seq_write(m, text, len);
    return 0;
}

/* uvm_procfs_exit, deferred to nv_rs_uvm_proc_reap. Called with nv_rs_uvm_lock held. */
static void nv_rs_uvm_proc_root_remove(void)
{
    if (nv_rs_uvm_proc_root) {
        WRITE_ONCE(nv_rs_uvm_proc_dying_root, nv_rs_uvm_proc_root);
        queue_work(NV_RS_SYSTEM_DFL_WQ, &nv_rs_uvm_proc_reap_work);
    }
    nv_rs_uvm_proc_root = NULL;
    nv_rs_uvm_proc_gpus = NULL;
    nv_rs_uvm_proc_gen++;
}

/* Whether a stock nvidia_uvm is loading or loaded: a live or coming module of that name in
 * module_kset (/sys/module, reached through our own module's kobject; the uvm_sysfs_compat
 * symlink is not a kset member). The module notifier is registered before the UVM device, so
 * it sees every load whose MODULE_STATE_COMING notification comes later. A load that was
 * notified earlier adds its kobject after that notification and before its init, which makes
 * /proc/driver/nvidia-uvm; this lookup finds it from then on. That leaves only a load still
 * between those two steps when the first GPU registers, so the startup of a mixed-driver host
 * (stock nvidia_uvm next to nvidia_rs) is safe without serializing the module loads unless
 * that window is hit. Called with nv_rs_uvm_lock held: a GOING notification takes it too, and
 * the state is GOING before that notification, so a module that is going away is never taken
 * for a coming one. kset_find_obj only takes a spinlock, and its reference keeps the module
 * (and so mk->mod) alive until kobject_put. */
static bool nv_rs_uvm_stock_uvm_present(void)
{
    struct kset *modules = THIS_MODULE->mkobj.kobj.kset;
    struct kobject *kobj;
    bool present = false;

    if (!modules)
        return false;
    kobj = kset_find_obj(modules, "nvidia_uvm");
    if (kobj) {
        struct module_kobject *mk = container_of(kobj, struct module_kobject, kobj);

        present = mk->mod && READ_ONCE(mk->mod->state) != MODULE_STATE_GOING;
        kobject_put(kobj);
    }
    return present;
}

/* uvm_procfs_init */
static int nv_rs_uvm_proc_root_create(void)
{
    if (nv_rs_uvm_proc_exists || nv_rs_uvm_proc_yield || nv_rs_uvm_stock_uvm_present()) {
        pr_info_once("nvidia_rs: /proc/driver/nvidia-uvm belongs to another driver; skipping built-in UVM procfs\n");
        return 0;
    }
    nv_rs_uvm_proc_root = proc_mkdir_mode("driver/nvidia-uvm", NV_RS_UVM_PROCFS_DIR_MODE, NULL);
    if (!nv_rs_uvm_proc_root)
        return -ENOMEM;
    nv_rs_uvm_proc_gen++;
    nv_rs_uvm_proc_gpus = proc_mkdir_mode("gpus", NV_RS_UVM_PROCFS_DIR_MODE, nv_rs_uvm_proc_root);
    if (!nv_rs_uvm_proc_gpus ||
        !proc_mkdir_mode("cpu", NV_RS_UVM_PROCFS_DIR_MODE, nv_rs_uvm_proc_root)) {
        nv_rs_uvm_proc_root_remove();
        return -ENOMEM;
    }
    return 0;
}

/* Last release of the GPU in `slot`, or a failed nv_rs_uvm_procfs_add_gpu: its entries, and the
 * tree after the last one, are removed by nv_rs_uvm_proc_reap. Until then a reader of its info
 * file sees retained_count 0, as stock's does while its remove_gpu runs (uvm_gpu_release_locked
 * drops the count first). Called with nv_rs_uvm_lock held. */
void nv_rs_uvm_procfs_remove_gpu(u32 slot)
{
    if (slot >= NV_RS_UVM_PROCFS_SLOTS || (nv_rs_uvm_proc_dying & BIT(slot)))
        return;
    atomic64_set(&nv_rs_uvm_proc_gpu[slot].retained, 0);
    nv_rs_uvm_proc_detach_gpu(slot);
    if (nv_rs_uvm_proc_live && --nv_rs_uvm_proc_live == 0)
        nv_rs_uvm_proc_root_remove();
}

extern void nv_rs_uvm_procfs_unpublish_all(void);

/* A module is coming up or going away. For nvidia_uvm (stock), step aside before its init runs
 * and take the path back only after it is gone. The notifier runs in the loader's context, with
 * no UVM lock held, and returns only once the built-in entries are removed, so that the path
 * is free when its init runs; it waits for that with no driver lock held. It has to wait:
 * proc_remove finds an entry by name under its parent, so a removal still to come after the
 * stock tree exists would remove that tree, and before ours is gone the stock proc_mkdir
 * fails. */
static int nv_rs_uvm_proc_module_event(struct notifier_block *nb, unsigned long event,
                                       void *data)
{
    struct module *mod = data;
    bool reap = false;
    u32 slot;

    if (strcmp(mod->name, "nvidia_uvm") != 0)
        return NOTIFY_DONE;
    if (event != MODULE_STATE_COMING && event != MODULE_STATE_GOING)
        return NOTIFY_DONE;
    mutex_lock(&nv_rs_uvm_lock);
    if (event == MODULE_STATE_GOING) {
        nv_rs_uvm_proc_yield = false;
    } else if (!nv_rs_uvm_proc_yield) {
        nv_rs_uvm_proc_yield = true;
        if (nv_rs_uvm_proc_live) {
            /* A published slot has its parent directory. */
            for (slot = 0; slot < NV_RS_UVM_PROCFS_SLOTS; slot++)
                if (nv_rs_uvm_proc_gpu[slot].parent_dir && !(nv_rs_uvm_proc_dying & BIT(slot)))
                    nv_rs_uvm_proc_detach_gpu(slot);
            nv_rs_uvm_proc_live = 0;
            nv_rs_uvm_proc_root_remove();
            nv_rs_uvm_procfs_unpublish_all();
            pr_info("nvidia_rs: nvidia_uvm is loading; built-in /proc/driver/nvidia-uvm removed\n");
        }
        reap = nv_rs_uvm_proc_reap_pending();
    }
    mutex_unlock(&nv_rs_uvm_lock);
    if (reap)
        flush_work(&nv_rs_uvm_proc_reap_work);
    return NOTIFY_DONE;
}

static struct notifier_block nv_rs_uvm_proc_module_nb = {
    .notifier_call = nv_rs_uvm_proc_module_event,
};

/* First retain of a GPU (add_gpu), or a later try for one that has none: GPU-<uuid>/0 with its
 * info file and the gpus/<id> and gpus/GI-<uuid> symlinks. `retained` is its retained_count,
 * set before info exists. Nonzero when the entries do not exist: 1 when a foreign tree owns
 * the path or removed entries are still being removed (nv_rs_uvm_proc_reap publishes the GPU
 * after that), a negative errno
 * when an entry could not be made, after undoing the rest. Neither fails the GPU
 * registration, and only a published GPU counts as live. gpu_id is the device that has `uuid`
 * at this call (Rust looks it up again for a later try), which gives closest_cpu_numa_node.
 * Called with nv_rs_uvm_lock held. */
int nv_rs_uvm_procfs_add_gpu(u32 slot, u32 id_value, u32 gpu_id, const u8 *uuid, u64 retained,
                             const struct nv_rs_uvm_procfs_names *names)
{
    struct nv_rs_uvm_procfs_gpu *gpu;
    struct device *dev;

    if (slot >= NV_RS_UVM_PROCFS_SLOTS || !uuid || !names)
        return -EINVAL;
    if (nv_rs_uvm_proc_reap_pending()) {
        if (slot < nv_rs_uvm_proc_deferred_from)
            nv_rs_uvm_proc_deferred_from = slot;
        return 1;
    }
    if (nv_rs_uvm_proc_live == 0) {
        int err = nv_rs_uvm_proc_root_create();

        if (err) {
            pr_warn_once("nvidia_rs: cannot create /proc/driver/nvidia-uvm (%d); GPU registration continues without built-in UVM procfs\n",
                         err);
            return err;
        }
        if (!nv_rs_uvm_proc_gpus)
            return 1;
    }
    nv_rs_uvm_proc_live++;
    gpu = &nv_rs_uvm_proc_gpu[slot];
    memcpy(gpu->uuid, uuid, sizeof(gpu->uuid));
    gpu->id_value = id_value;
    atomic64_set(&gpu->retained, (s64)retained);
    /* closest_cpu_numa_node: dev_to_node(), or numa_mem_id() for an integrated GPU without one. */
    gpu->numa_node = NUMA_NO_NODE;
    dev = nv_rs_rmapi_gpu_device_get(gpu_id);
    if (dev) {
        gpu->numa_node = dev_to_node(dev);
        if (gpu->numa_node == NUMA_NO_NODE && !dev_is_pci(dev))
            gpu->numa_node = numa_mem_id();
        put_device(dev);
    }
    gpu->parent_dir = proc_mkdir_mode(names->parent_dir, NV_RS_UVM_PROCFS_DIR_MODE,
                                      nv_rs_uvm_proc_gpus);
    if (gpu->parent_dir)
        gpu->gpu_dir = proc_mkdir_mode(names->gpu_dir, NV_RS_UVM_PROCFS_DIR_MODE, gpu->parent_dir);
    if (gpu->gpu_dir)
        gpu->id_link = proc_symlink(names->id_link, nv_rs_uvm_proc_gpus, names->link_target);
    if (gpu->id_link)
        gpu->instance_link = proc_symlink(names->instance_link, nv_rs_uvm_proc_gpus,
                                          names->link_target);
    if (gpu->instance_link &&
        proc_create_single_data("info", 0444, gpu->gpu_dir, nv_rs_uvm_proc_gpu_info_show, gpu))
        return 0;
    nv_rs_uvm_procfs_remove_gpu(slot);
    pr_warn_once("nvidia_rs: cannot create the /proc/driver/nvidia-uvm entries of a GPU; GPU registration continues without them\n");
    return -ENOMEM;
}

/* retained_count of the GPU in `slot` after another retain or a release that is not the last. */
void nv_rs_uvm_procfs_set_retained(u32 slot, u64 count)
{
    if (slot < NV_RS_UVM_PROCFS_SLOTS)
        atomic64_set(&nv_rs_uvm_proc_gpu[slot].retained, (s64)count);
}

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

static bool uvm_sysfs_compat;
module_param(uvm_sysfs_compat, bool, 0444);
MODULE_PARM_DESC(uvm_sysfs_compat,
                 "Expose /sys/module/nvidia_uvm for built-in UVM when nvidia_rs owns major 195 (default 0)");
static bool nv_rs_sysfs_nvidia_uvm_linked;
static bool nv_rs_uvm_proc_module_nb_registered;

int nv_rs_uvm_node_init(void)
{
    struct kobject *module = &THIS_MODULE->mkobj.kobj;
    int status;

    /* Before the device exists, so no GPU registration runs unwatched; a stock nvidia_uvm
     * notified earlier is found by nv_rs_uvm_stock_uvm_present. */
    nv_rs_uvm_proc_module_nb_registered = register_module_notifier(&nv_rs_uvm_proc_module_nb) == 0;
    if (!nv_rs_uvm_proc_module_nb_registered)
        pr_warn("nvidia_rs: cannot watch for nvidia_uvm; a later stock nvidia_uvm load may fail while built-in UVM holds /proc/driver/nvidia-uvm\n");
    status = misc_register(&nv_rs_uvm_device);
    if (status) {
        if (nv_rs_uvm_proc_module_nb_registered) {
            unregister_module_notifier(&nv_rs_uvm_proc_module_nb);
            nv_rs_uvm_proc_module_nb_registered = false;
        }
        return status;
    }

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
    nv_rs_uvm_fault_poll_stop();
    misc_deregister(&nv_rs_uvm_device);
    cancel_work_sync(&nv_rs_uvm_drain_work);
    nv_rs_rm_api_lock();
    nv_rs_rmapi_node_lock();
    mutex_lock(&nv_rs_uvm_lock);
    nv_rs_uvm_node_cleanup();
    nv_rs_uvm_proc_root_remove();
    /* Nothing is published from here on. */
    nv_rs_uvm_proc_deferred_from = NV_RS_UVM_PROCFS_SLOTS;
    mutex_unlock(&nv_rs_uvm_lock);
    nv_rs_rmapi_node_unlock();
    nv_rs_rm_api_unlock();
    /* The procfs removals queued above, with no driver lock held. Nothing queues more now. */
    flush_work(&nv_rs_uvm_proc_reap_work);
    /* Only now is driver/nvidia-uvm free: until here a stock nvidia_uvm coming up waits in the
     * notifier for the removal above instead of failing its proc_mkdir. */
    if (nv_rs_uvm_proc_module_nb_registered) {
        unregister_module_notifier(&nv_rs_uvm_proc_module_nb);
        nv_rs_uvm_proc_module_nb_registered = false;
    }
    cancel_work_sync(&nv_rs_uvm_drain_work);
    nv_rs_uvm_drain_cpu_dma_ht();
}
