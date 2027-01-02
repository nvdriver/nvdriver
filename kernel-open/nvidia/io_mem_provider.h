/* SPDX-License-Identifier: MIT */
/*
 * A PCIe BAR provider authorizes a contiguous, page-aligned extent for CUDA
 * registration with cudaHostRegisterMapped | cudaHostRegisterIoMemory.
 * A file or pci_dev reference alone cannot prevent the provider from
 * disabling BAR decode or reassigning the extent.
 *
 * nv_rs_io_mem_provider_register() returns a handle for one extent or an
 * ERR_PTR on failure. Imports match the VMA's file and physical range.
 * The file pointer is a borrowed key so file_operations.release can revoke
 * the extent. Revoke or unregister before the file can be freed or the
 * device removed. Revocation removes the lookup key even on -EBUSY.
 *
 * Registration copies the operations table. Each import pins ops.owner if
 * supplied. Keep priv and callback code valid until all acquire and release
 * calls have returned, including those outstanding after unregister. Both
 * callbacks run outside the mmap, RM and UVM locks.
 *
 * nv_rs_io_mem_provider_revoke() blocks new imports, waits for in-flight
 * imports and attempts to drain GPU mappings. Zero means all leases have
 * been released and their callbacks have returned. On -EBUSY, keep BAR
 * decode enabled and reserve the extent until the last release callback
 * finishes or nv_rs_io_mem_provider_wait_drained_timeout() returns zero.
 * Wait outside any RM, UVM or device lock needed by GPU retirement.
 *
 * nv_rs_io_mem_provider_unregister() revokes and drops the registration
 * handle. A retained lease keeps the provider alive until GPU page table
 * and TLB teardown or confirmed GPU quiescence, followed by DMA unmap.
 */
#ifndef NV_RS_IO_MEM_PROVIDER_H
#define NV_RS_IO_MEM_PROVIDER_H

#include <linux/types.h>

struct file;
struct module;
struct pci_dev;
struct nv_rs_io_mem_provider;

struct nv_rs_io_mem_provider_ops {
	struct module *owner;
	/* Optional. Return zero to admit this BAR subrange. The offset and length are in bytes. */
	int (*acquire)(void *priv, u64 bar_offset, u64 length, bool writable);
	/* Required. Called once per acquired lease, including an import that aborts. */
	void (*release)(void *priv);
};

struct nv_rs_io_mem_extent_desc {
	struct pci_dev *pdev;
	struct file *file;
	int bar;
	u64 bar_offset;
	u64 length;
	bool writable;
	const struct nv_rs_io_mem_provider_ops *ops;
	void *priv;
};

struct nv_rs_io_mem_provider *
nv_rs_io_mem_provider_register(const struct nv_rs_io_mem_extent_desc *desc);
int nv_rs_io_mem_provider_revoke(struct nv_rs_io_mem_provider *provider);
int nv_rs_io_mem_provider_wait_drained_timeout(struct nv_rs_io_mem_provider *provider,
					       unsigned long timeout_jiffies);
void nv_rs_io_mem_provider_unregister(struct nv_rs_io_mem_provider *provider);

#endif /* NV_RS_IO_MEM_PROVIDER_H */
