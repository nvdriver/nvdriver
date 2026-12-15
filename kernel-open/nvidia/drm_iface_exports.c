// SPDX-License-Identifier: MIT
/* Export all nv_rs_drm_* Rust FFI entry points from nvidia_rs.ko.

 * nv_rs_drm_register_display is deliberately not exported: the display facts come from
 * nvidia_rs.ko's own GPU attach registers, so there is no C caller.
 *
 * The standalone nvidia_rs_drm.ko (KMS/GEM/PRIME) and nvidia_rs_modeset.ko (NVKMS
 * ioctl surface) modules drive the Rust display engine through these exports; the
 * nv_rs_drm_* namespace avoids colliding with stock nvidia.ko during Dual-GPU
 * Parity runs. The struct layouts the modules pass live in
 * src/nvidia/src/gpu/drm.rs and are mirror-checked with _Static_assert in
 * nvidia-drm/nvidia_rs_drm.c. */
#include <linux/module.h>
#include <linux/types.h>

struct nv_rs_core_display_info;
struct nv_rs_core_dev_info;
struct nv_rs_core_surface_alloc;
struct nv_rs_core_surface_info;

extern void nv_rs_drm_unregister_display(u32 gpu_id);
extern u32 nv_rs_drm_query_display(u32 gpu_id, struct nv_rs_core_display_info *out);
extern u32 nv_rs_drm_get_dev_info(u32 gpu_id, struct nv_rs_core_dev_info *out);
extern u32 nv_rs_drm_alloc_surface(u32 gpu_id, struct nv_rs_core_surface_alloc *req);
extern u32 nv_rs_drm_free_surface(u32 gpu_id, u32 handle);
extern u32 nv_rs_drm_map_surface(u32 gpu_id, u32 handle);
extern u32 nv_rs_drm_unmap_surface(u32 gpu_id, u32 handle);
extern u32 nv_rs_drm_surface_vram(u32 gpu_id, u32 handle, u64 *out_offset,
                                  u64 *out_size);
extern u32 nv_rs_drm_identify_surface(u32 gpu_id, u32 handle);
extern u32 nv_rs_drm_surface_info(u32 gpu_id, u32 handle,
                                 struct nv_rs_core_surface_info *out);
extern u32 nv_rs_drm_set_mode(u32 gpu_id, u32 head, u32 sor, u32 width, u32 height,
                               u32 refresh_mhz, u32 surface_handle, u32 vrr);
extern u32 nv_rs_drm_flip(u32 gpu_id, u32 head, u32 surface_handle);
extern bool nv_rs_drm_get_crc32(u32 gpu_id, u32 head, u32 *value);
extern u32 nv_rs_drm_connector_id_for_dpy_id(u32 gpu_id, u32 dpy_id);
extern u32 nv_rs_drm_dpy_id_for_connector_id(u32 gpu_id, u32 connector_id);
extern u32 nv_rs_drm_grant_permission(u32 gpu_id, u32 dpy_id, u32 type, s32 fd);
extern u32 nv_rs_drm_revoke_permission(u32 gpu_id, u32 dpy_id, u32 type);
extern u32 nv_rs_drm_revoke_permissions_for_fd(s32 fd);
extern u32 nv_rs_drm_registered_count(void);

EXPORT_SYMBOL(nv_rs_drm_unregister_display);
EXPORT_SYMBOL(nv_rs_drm_query_display);
EXPORT_SYMBOL(nv_rs_drm_get_dev_info);
EXPORT_SYMBOL(nv_rs_drm_alloc_surface);
EXPORT_SYMBOL(nv_rs_drm_free_surface);
EXPORT_SYMBOL(nv_rs_drm_map_surface);
EXPORT_SYMBOL(nv_rs_drm_unmap_surface);
EXPORT_SYMBOL(nv_rs_drm_surface_vram);
EXPORT_SYMBOL(nv_rs_drm_identify_surface);
EXPORT_SYMBOL(nv_rs_drm_surface_info);
EXPORT_SYMBOL(nv_rs_drm_set_mode);
EXPORT_SYMBOL(nv_rs_drm_flip);
EXPORT_SYMBOL(nv_rs_drm_get_crc32);
EXPORT_SYMBOL(nv_rs_drm_connector_id_for_dpy_id);
EXPORT_SYMBOL(nv_rs_drm_dpy_id_for_connector_id);
EXPORT_SYMBOL(nv_rs_drm_grant_permission);
EXPORT_SYMBOL(nv_rs_drm_revoke_permission);
EXPORT_SYMBOL(nv_rs_drm_revoke_permissions_for_fd);
EXPORT_SYMBOL(nv_rs_drm_registered_count);