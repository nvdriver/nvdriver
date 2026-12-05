/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_GPU_BRIDGE_H
#define NV_RS_GPU_BRIDGE_H
#include <linux/types.h>
struct nv_rs_probe_info {
    u16 vendor, device, subvendor, subdevice;
    u32 boot0, boot1, boot42;
};
struct nv_rs_pci;
struct nv_rs_gp100_handoff_snapshot {
    u64 owner_cookie, pci_cookie;
    u32 boot0, post_status, cstatus, fbp_count, fbpa_per_fbp;
    u32 fbp_disable_mask, fbpa_disable_mask, ltc_masks[8], fbpa_amount_mb[16];
};
struct nv_rs_gp100_pre_acr_sample {
    u32 boot0, post, cstatus;
    u32 records, image_decoded_bytes, metadata_bytes, signature_mask;
};
struct nv_rs_gp100_acr_checkpoint {
    u32 boot0, post_before, cstatus_before;
    u32 wpr_lo_before, wpr_hi_before;
    u32 mailbox0, post_after, cstatus_after;
    u32 wpr_lo_after, wpr_hi_after;
    u32 records, image_decoded_bytes, metadata_bytes, signature_mask;
};
struct nv_rs_gp100_signature_proof {
    u32 pmc_enable, cpuctl, dmactl, selector, debug_signature;
};
struct nv_rs_gpu_key { u32 index,reserved; u64 generation; };
/* Internal prepared-instance key; neither a CUDA GPU_ID nor readiness. Driver
 * base remains owned until retire has unpublished it before final release. */
int nv_rs_gpu_registry_publish(void *storage,struct nv_rs_pci *,struct nv_rs_gpu_key *);
int nv_rs_gpu_registry_reserve_private(void *storage,struct nv_rs_pci *,struct nv_rs_gpu_key *);
int nv_rs_gpu_registry_check_private(struct nv_rs_pci *,const struct nv_rs_gpu_key *);
bool nv_rs_gpu_registry_private_p104(u32 gpu_id);
int nv_rs_gp104_reserve_private(struct nv_rs_pci *,const struct nv_rs_gpu_key *,u32 posted_cstatus);
int nv_rs_gp104_bootstrap_private(struct nv_rs_pci *, const struct nv_rs_gpu_key *,
        const u8 *, size_t, const u8 *, size_t, void **);
int nv_rs_gp104_probe_private_fecs(struct nv_rs_pci *, const struct nv_rs_gpu_key *, void *, unsigned int);
int nv_rs_gpu_registry_retire(void *storage,const struct nv_rs_gpu_key *);
/* Private terminal teardown only: reconciles a stale key solely from the
 * retained GPU+PCI identity. Non-negative outcomes have blocked new leases. */
int nv_rs_gpu_registry_retire_private_terminal(void *storage,struct nv_rs_pci *,
        const struct nv_rs_gpu_key *);
int nv_rs_gpu_first_open(const struct nv_rs_gpu_key *);
bool nv_rs_hardware_inventory(void);
u32 nv_rs_bringup_level(void);
bool nv_rs_bringup_bar1(void);
void nv_rs_bringup_note(struct nv_rs_pci *pci, u32 code, u32 value);
void nv_rs_hardware_inventory_log(struct nv_rs_pci *pci, u32 offset, u32 value);
void nv_rs_hardware_inventory_firmware(struct nv_rs_pci *pci, int error, u32 records, u32 bytes);
int nv_rs_firmware_request(struct nv_rs_pci *pci, const char *name, const u8 **data,
                           size_t *size, void **handle);
void nv_rs_firmware_release(void *handle);
void nv_rs_rm_api_lock(void);
void nv_rs_rm_api_unlock(void);
unsigned long nv_rs_gpu_registry_lock(void);
void nv_rs_gpu_registry_unlock(unsigned long flags);
size_t nv_rs_gpu_state_size(void);
size_t nv_rs_gpu_state_align(void);
int nv_rs_gpu_prepare(struct nv_rs_pci *, const struct nv_rs_probe_info *, void *storage);
/* Lock/unlock must both be provided or both NULL. NULL makes locked register
 * acquisition unsupported. Callback/context lifetime covers every GPU lease. */
int nv_rs_gpu_prepare_owned(struct nv_rs_pci *, const struct nv_rs_probe_info *,
        void *storage, void *owner, void (*destroy)(void *), void (*retry)(void *),
        int (*lock)(void *), void (*unlock)(void *));
int nv_rs_gpu_prepare_private_owned(struct nv_rs_pci *, const struct nv_rs_probe_info *,
        void *storage, void *owner, void (*destroy)(void *), void (*retry)(void *),
        int (*lock)(void *), void (*unlock)(void *));
int nv_rs_gp100_capture_handoff_snapshot(void *, int (*)(void *,u32,u32 *),
        u64,u64,struct nv_rs_gp100_handoff_snapshot *);
int nv_rs_gpu_qualify_private_gp100_handoff(struct nv_rs_pci *,
        void *,u64,
        const struct nv_rs_gp100_handoff_snapshot *,
        const struct nv_rs_gp100_handoff_snapshot *,u64 *);
int nv_rs_gpu_private_gp100_pre_acr_check(void *,struct nv_rs_pci *,
        struct nv_rs_gp100_pre_acr_sample *);
int nv_rs_gpu_private_gp100_signed_acr_checkpoint(void *,struct nv_rs_pci *,
        struct nv_rs_gp100_acr_checkpoint *);
int nv_rs_gpu_private_gp100_signature_proof(void *,struct nv_rs_pci *,
        struct nv_rs_gp100_signature_proof *);
int nv_rs_gpu_close(void *storage);
/* Exclusive successful probe only, before registry publication/lease exposure.
 * flags bit0 is Linux is_virtfn; other bits and truncated PCI fields rejected. */
int nv_rs_gpu_set_probe_identity(void *storage,u32 domain,u32 bus,u32 slot,
                               u32 function,u32 flags);
int nv_rs_gpu_set_cleanup(void *storage, void *owner,
        void (*destroy)(void *), void (*retry)(void *));
void nv_rs_gpu_mark_removed(void *storage);
void nv_rs_gpu_release_driver(void *storage);
void nv_rs_gpu_retry_cleanup(void *storage);
int nv_rs_gpu_retry_gp100_hbm_restore(void *storage);
#endif
