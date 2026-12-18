/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_TURING_BAR1_H
#define NV_RS_TURING_BAR1_H

struct pci_dev;

/* Opt-in (turing_bar1_straps=1): make a Turing GPU advertise a BAR1 that covers its VRAM, and bring the
 * ReBAR control back to the size BAR1 is assigned at after a reset or resume dropped the override.
 * Called at probe, PM resume, AER slot_reset, and as the reset_done handler. */
int nv_rs_turing_bar1_straps(struct pci_dev *pdev);
void nv_rs_turing_bar1_reset_done(struct pci_dev *pdev);

#endif
