/* SPDX-License-Identifier: MIT */
/* Fallbacks for kernel interfaces newer than the Linux 5.10 Jetson kernels (L4T R35, JetPack 5).
 * Each one is selected by a header probe in kernel-open/compat_probes.mk or by the macro itself,
 * so newer kernels compile exactly the code they did before. */
#ifndef NV_RS_COMPAT_H
#define NV_RS_COMPAT_H

/* Host fixtures (no Kbuild probes) see none of this. */
#if defined(NV_RS_KBUILD_PROBED)

#include <linux/preempt.h>
#include <linux/sched.h>
#include <linux/scatterlist.h>
#include <linux/err.h>
#include <linux/log2.h>
#include <linux/pci.h>

/* UVM charges its user-visible pages to the memcg only where stock does: from the kernel that
 * exports int_active_memcg (commit c74d40e8b5e2a, 5.14; `NV_UVM_GFP_FLAGS_ACCOUNT` in
 * nvidia-uvm/uvm_linux.h). Before 5.11 an accounted page is also typed PageKmemcg, which
 * vm_insert_page() refuses with -EINVAL. */
#include <linux/version.h>
#if LINUX_VERSION_CODE < KERNEL_VERSION(5, 14, 0)
#define NV_RS_UVM_GFP_ACCOUNT 0
/* set_active_memcg() needs that export too: nothing is charged to another cgroup either. */
#define NV_RS_UVM_NO_ACTIVE_MEMCG 1
#endif

/* in_hardirq() appeared in 5.11; in_irq() is the same test before it. */
#ifndef in_hardirq
#define in_hardirq() in_irq()
#endif

/* arm64 defines TASK_SIZE_MAX from 5.11 on; the 64-bit task size is the same bound. */
#if !defined(TASK_SIZE_MAX) && defined(TASK_SIZE_64)
#define TASK_SIZE_MAX TASK_SIZE_64
#endif

#if !defined(NV_RS_HAVE_SG_ALLOC_TABLE_FROM_PAGES_SEGMENT)
/* sg_alloc_table_from_pages_segment() (5.15) wraps __sg_alloc_table_from_pages(). */
static inline int sg_alloc_table_from_pages_segment(struct sg_table *sgt, struct page **pages,
                                                    unsigned int n_pages, unsigned int offset,
                                                    unsigned long size, unsigned int max_segment,
                                                    gfp_t gfp_mask)
{
    struct scatterlist *sg = __sg_alloc_table_from_pages(sgt, pages, n_pages, offset, size,
                                                         max_segment, NULL, 0, gfp_mask);

    /* As the 5.15 helper does: a failed later chunk leaves the earlier ones allocated. */
    if (IS_ERR(sg)) {
        sg_free_table(sgt);
        return PTR_ERR(sg);
    }
    return 0;
}
#endif

#if !defined(NV_RS_HAVE_PCI_REBAR_SIZES)
/* pci_rebar_bytes_to_size() and pci_rebar_get_possible_sizes() are public from 5.12. Before it the
 * supported sizes cannot be read from a module, so no size is reported and BAR1 is never resized. */
static inline int pci_rebar_bytes_to_size(u64 bytes)
{
    bytes = roundup_pow_of_two(bytes);
    return max(ilog2(bytes), 20) - 20;
}
static inline u32 pci_rebar_get_possible_sizes(struct pci_dev *pdev, int bar)
{
    (void)pdev;
    (void)bar;
    return 0;
}
/* Only the Resizable BAR path asks for the host bridge, and it never runs without the sizes above;
 * pci_find_host_bridge() is not exported to modules on these kernels. Callers accept NULL. */
#define pci_find_host_bridge(bus) ((void)(bus), (struct pci_host_bridge *)NULL)
#endif

#if !defined(NV_RS_HAVE_PCIE_RESET_FLR)
/* pcie_reset_flr(dev, probe) (5.15) is pcie_has_flr() for a probe, else pcie_flr(); both are
 * exported before it, and pcie_has_flr() checks PCI_DEV_FLAGS_NO_FLR_RESET as it does. */
static inline int pcie_reset_flr(struct pci_dev *dev, bool probe)
{
    if (!pcie_has_flr(dev))
        return -ENOTTY;
    return probe ? 0 : pcie_flr(dev);
}
#endif

#if !defined(NV_RS_HAVE_PCI_DEV_TRYLOCK)
/* pci_dev_trylock()/pci_dev_unlock() are static in drivers/pci/pci.c before they were exported;
 * these are their bodies there (the device lock, then config-space access). */
static inline int pci_dev_trylock(struct pci_dev *dev)
{
    if (device_trylock(&dev->dev)) {
        if (pci_cfg_access_trylock(dev))
            return 1;
        device_unlock(&dev->dev);
    }
    return 0;
}
static inline void pci_dev_unlock(struct pci_dev *dev)
{
    pci_cfg_access_unlock(dev);
    device_unlock(&dev->dev);
}
#endif

#if !defined(NV_RS_HAVE_FILE_OPEN_ROOT_PATH)
/* file_open_root() takes the root as a struct path from 5.12; before it, as its dentry and mount. */
#include <linux/fs.h>
#include <linux/path.h>
#define file_open_root(root, name, flags, mode) \
    file_open_root((root)->dentry, (root)->mnt, (name), (flags), (mode))
#endif

#if !defined(NV_RS_HAVE_DMA_RESV_WAIT_TIMEOUT)
/* dma_resv_wait_timeout() is the 5.14 name of dma_resv_wait_timeout_rcu() (same arguments). */
#define dma_resv_wait_timeout dma_resv_wait_timeout_rcu
#endif

#if !defined(NV_RS_HAVE_IS_SWIOTLB_FORCE_BOUNCE)
/* is_swiotlb_force_bounce() appeared in 5.16. Before it the only way to force bouncing is the
 * swiotlb=force boot option, whose state (swiotlb_force) is not exported to modules; the Jetson
 * kernels do not boot with it, so no device is forced to bounce. */
struct device;
static inline bool is_swiotlb_force_bounce(struct device *dev)
{
    (void)dev;
    return false;
}
#endif

#endif /* NV_RS_KBUILD_PROBED */

#endif
