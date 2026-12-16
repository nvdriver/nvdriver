/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_UVM_NODE_H
#define NV_RS_UVM_NODE_H
struct device;
struct pci_dev;
bool nv_rs_peer_pm_busy(struct pci_dev *d);
void nv_rs_peer_pm_done(struct pci_dev *d);
bool nv_rs_peer_block_endpoint(struct pci_dev *d);
void nv_rs_peer_withdraw_provider(struct pci_dev *d, unsigned int gpu);
struct nv_rs_pci;
void nv_rs_peer_retire_requester(struct pci_dev *d, struct nv_rs_pci *pci);
bool nv_rs_lab_no_unbind(void);
int nv_rs_peer_provider_init(struct pci_dev *d);
int nv_rs_uvm_node_init(void);
void nv_rs_uvm_node_exit(void);
void nv_rs_uvm_unmap_gpu_dev(struct device *dev);
void nv_rs_uvm_retire_pci_dma(struct device *dev);
void nv_rs_uvm_vid_area_ending(unsigned int gpu_id);
void nv_rs_uvm_schedule_deferred_drain(void);
#endif
