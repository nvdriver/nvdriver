/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_GP100_COLD_H
#define NV_RS_GP100_COLD_H
#include <linux/types.h>

bool nv_rs_gp100_cold_enabled(void);
bool nv_rs_gp100_cold_options_valid(void);
int nv_rs_gp100_cold_register(void);
void nv_rs_gp100_cold_unregister(void);

#endif
