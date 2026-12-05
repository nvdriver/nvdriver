/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_GP100_COLD_BOUNDS_H
#define NV_RS_GP100_COLD_BOUNDS_H
#define GP100_LAST_FBPA_AMOUNT 0x0093c20cU
#define GP100_BAR0_MAPPED_BYTES (GP100_LAST_FBPA_AMOUNT + 4U)
#define GP100_BAR0_COVERS(length, offset) \
    ((length) >= GP100_BAR0_MAPPED_BYTES && \
     (offset) <= GP100_LAST_FBPA_AMOUNT && \
     (offset) + 4U <= (length))
#endif
