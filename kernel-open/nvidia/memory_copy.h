/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_MEMORY_COPY_H
#define NV_RS_MEMORY_COPY_H
#include <linux/types.h>
/* Internal kernel buffers only; valid, non-overlapping ranges. Untyped copy
 * preserves struct padding and pointer bytes; ownership stays with the caller. */
void nv_rs_copy_owned(void *destination, const void *source, size_t bytes);
#endif
