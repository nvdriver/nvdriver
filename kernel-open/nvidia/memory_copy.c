/* SPDX-License-Identifier: MIT */
#ifdef NV_RS_COPY_HOST_FIXTURE
#include <stddef.h>
#include <string.h>
#else
#include <linux/string.h>
#endif
#include "memory_copy.h"
void nv_rs_copy_owned(void *destination, const void *source, size_t bytes)
{
    memcpy(destination, source, bytes);
}
