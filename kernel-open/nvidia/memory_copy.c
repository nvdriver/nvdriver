/* SPDX-License-Identifier: MIT */
#ifdef NV_RS_COPY_HOST_FIXTURE
#include <stddef.h>
#include <string.h>
#else
#include <linux/slab.h>
#include <linux/string.h>
#endif
#include "memory_copy.h"
void nv_rs_copy_owned(void *destination, const void *source, size_t bytes)
{
    memcpy(destination, source, bytes);
}

#ifndef NV_RS_COPY_HOST_FIXTURE
void *nv_rs_uvm_kvzalloc(size_t size)
{
    return kvzalloc(size, GFP_KERNEL);
}

void nv_rs_uvm_kvfree(void *ptr)
{
    kvfree(ptr);
}
#endif
