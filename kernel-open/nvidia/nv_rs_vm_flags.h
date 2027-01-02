/* SPDX-License-Identifier: MIT */
/* Shared setters for vma->vm_flags, which is const since Linux 6.3 (backported by some
 * distributions). The helpers of the running kernel are probed in compat_probes.mk.
 *
 * Where __vma_start_write() is GPL-only (6.15+), vm_flags_set()/vm_flags_clear() cannot be used and
 * the flags are stored with vm_flags_init(), which takes no VMA lock. Call these only where none is
 * needed: in .mmap, before the VMA is in the tree, or in .open during fork, where dup_mmap() holds
 * the child's mmap_lock for write and nothing runs in the child yet. stock divergence SD-5483d.
 */
#ifndef NV_RS_VM_FLAGS_H
#define NV_RS_VM_FLAGS_H

#include <linux/mm.h>
#include <linux/version.h>

static inline void nv_rs_vm_flags_set(struct vm_area_struct *vma, vm_flags_t flags)
{
#if defined(NV_RS_HAVE_VMA_FLAGS_SET_WORD)
    vma_flags_set_word(&vma->flags, flags);
#elif defined(NV_RS_VMA_START_WRITE_GPL)
    vm_flags_init(vma, vma->vm_flags | flags);
#elif defined(NV_RS_HAVE_VM_FLAGS_SET) || LINUX_VERSION_CODE >= KERNEL_VERSION(6, 3, 0)
    vm_flags_set(vma, flags);
#else
    vma->vm_flags |= flags;
#endif
}

static inline void nv_rs_vm_flags_clear(struct vm_area_struct *vma, vm_flags_t flags)
{
#if defined(NV_RS_HAVE_VMA_FLAGS_SET_WORD)
    vma_flags_clear_word(&vma->flags, flags);
#elif defined(NV_RS_VMA_START_WRITE_GPL)
    vm_flags_init(vma, vma->vm_flags & ~flags);
#elif defined(NV_RS_HAVE_VM_FLAGS_SET) || LINUX_VERSION_CODE >= KERNEL_VERSION(6, 3, 0)
    vm_flags_clear(vma, flags);
#else
    vma->vm_flags &= ~flags;
#endif
}

#endif /* NV_RS_VM_FLAGS_H */
