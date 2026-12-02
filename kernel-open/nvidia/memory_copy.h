/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_MEMORY_COPY_H
#define NV_RS_MEMORY_COPY_H
#include <linux/types.h>
/* Internal kernel buffers only; valid, non-overlapping ranges. Untyped copy
 * preserves struct padding and pointer bytes; ownership stays with the caller. */
void nv_rs_copy_owned(void *destination, const void *source, size_t bytes);
#ifndef NV_RS_COPY_HOST_FIXTURE
/* Backing allocation for the Rust kernel slab, shared with the EDU fixture. */
void *nv_rs_uvm_kvzalloc(size_t size);
void nv_rs_uvm_kvfree(void *ptr);
#endif
#endif
