/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_PCI_DRIVER_H
#define NV_RS_PCI_DRIVER_H
int nv_rs_pci_driver_register(void);
void nv_rs_pci_driver_unregister(void);
int nv_rs_pci_gp104_probe_register(void);
void nv_rs_pci_gp104_probe_unregister(void);
#endif
