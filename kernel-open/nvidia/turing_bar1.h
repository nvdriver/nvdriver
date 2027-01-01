/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_TURING_BAR1_H
#define NV_RS_TURING_BAR1_H

struct pci_dev;

/* Opt-in (turing_bar1_straps=1): make a Turing GPU advertise a BAR1 that covers its VRAM, and bring the
 * ReBAR control back to the size BAR1 is assigned at after a reset or resume dropped the override.
 * Called at probe, PM resume, AER slot_reset, and from the reset_done handler. */
int nv_rs_turing_bar1_straps(struct pci_dev *pdev);
/* Write BAR1's assigned address while memory decode is off. Call before pci_enable_device_mem() on
 * resume: a previous failed restore can leave BAR1 undefined, and pci_restore_state() may skip once
 * the PCI core has already consumed the saved state. */
int nv_rs_turing_bar1_prepare_decode(struct pci_dev *pdev);

#endif
