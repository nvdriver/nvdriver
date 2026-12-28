/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_MODESET_IFACE_EXPORTS_H
#define NV_RS_MODESET_IFACE_EXPORTS_H

#include <linux/types.h>

struct pci_dev;
struct device;

#ifdef __KERNEL__
unsigned int nv_rs_modeset_audio_dynamic_power_get(struct pci_dev *hda_pdev,
						   struct device **devs,
						   unsigned int max_devs);
void nv_rs_modeset_audio_dynamic_power_put(struct device **devs,
					   unsigned int count);
#endif

/* Records whether the last teardown/reset of `gpu_id` proved the GPU stopped writing to
 * parked modeset DMA buffers. False if the verdict table is full. */
bool nv_rs_modeset_dma_note_gpu_quiescence(u32 gpu_id, bool quiesced);

#endif
