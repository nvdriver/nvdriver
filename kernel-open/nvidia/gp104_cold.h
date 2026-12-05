/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_GP104_COLD_H
#define NV_RS_GP104_COLD_H
#include <linux/types.h>

bool nv_rs_gp104_cold_enabled(void);
int nv_rs_gp104_cold_register(void);
void nv_rs_gp104_cold_unregister(void);

struct pci_dev;
bool nv_rs_gp104_same_owner_enabled(void);
bool nv_rs_gp104_same_owner_options_valid(void);
int nv_rs_gp104_same_owner_target(struct pci_dev *);
int nv_rs_gp104_same_owner_probe(struct pci_dev *);
void nv_rs_gp104_same_owner_remove(struct pci_dev *);
void nv_rs_gp104_same_owner_pci_lost(struct pci_dev *);
bool nv_rs_gp104_same_owner_retained(void);

#endif
