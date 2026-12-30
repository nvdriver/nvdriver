// SPDX-License-Identifier: MIT
/*
 * Clean-room standalone kernel modeset module for nvdriver/nvdriver (nvidia_rs_modeset.ko).
 *
 * Implements:
 *  1. Live GSP-RM / Display RM session management via nvidia_rs.ko's exported
 *     nv_rs_modeset_* interface (0x0073 DispCommon, NvDisplay *70, DispSfUser *71,
 *     Core *7d, Window *7e channels, NV0073 connector/EDID/SOR discovery).
 *  2. Clean-room KAPI (`nv_rs_kms_get_ops_v2`) exported directly to `nvidia_rs_drm.ko`:
 *     GPU discovery, connector/EDID enumeration, real page-backed GEM/scanout
 *     memory allocation & handle sharing, atomic head/window commit + vblank
 *     dispatch, and semaphore surface explicit-sync primitives.
 *  3. Userspace `/dev/nvidia-rs-modeset` chardev (symlinked to `/dev/nvidia-modeset`)
 *     implementing the exact 580.178.04 `NVKMS_IOCTL_IOWR` wrapper + `poll()`.
 */
#include <linux/atomic.h>
#include <linux/bitmap.h>
#include <linux/delay.h>
#include <linux/dma-buf.h>
#include <linux/dma-mapping.h>
#include <linux/file.h>
#include <linux/fs.h>
#ifdef NV_RS_HAVE_LINUX_HEX_H
#include <linux/hex.h>
#else
#include <linux/kernel.h>
#endif
#include <linux/highmem.h>
#include <linux/idr.h>
#include <linux/io.h>
#include <linux/ioctl.h>
#include <linux/hrtimer.h>
#include <linux/ktime.h>
#include <linux/list.h>
#include <linux/miscdevice.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/pm_runtime.h>
#include <linux/poll.h>
#include <linux/random.h>
#include <linux/refcount.h>
#include <linux/rwsem.h>
#include <linux/scatterlist.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/sysfs.h>
#include <linux/uaccess.h>
#include <linux/version.h>
#include <linux/vmalloc.h>
#include <linux/wait.h>
#include <linux/workqueue.h>
#include <uapi/drm/drm_mode.h>

#include "nv_rs_kms_abi.h"
#include "nv_rs_surface_valid.h"
#include "dp_sink_caps.h"
#include "hdmi_sink_caps.h"
#include "nvkms_mode_reply.h"
#include "nv_rs_trace_emit.h"

/* A display path that fails says why, named by the failing function. */
#define kms_fail(rc, fmt, ...) NV_RS_FAIL("nvidia_rs_modeset", rc, fmt, ##__VA_ARGS__)

/* Exported by nvidia_rs.ko (modeset_iface_exports.c). */
extern u32 nv_rs_modeset_get_rm_ops(void *rm_ops);
extern int nv_rs_modeset_alloc_stack(void **sp);
extern void nv_rs_modeset_free_stack(void *sp);
extern u32 nv_rs_modeset_enumerate_gpus(void *gpu_info);
extern int nv_rs_modeset_open_gpu(u32 gpu_id, void *sp);
extern void nv_rs_modeset_close_gpu(u32 gpu_id, void *sp);
extern void nv_rs_modeset_op(void *sp, void *ops_cmd);
extern int nv_rs_modeset_set_callbacks(const void *cb);
extern int nv_rs_modeset_query_gpu_caps(u32 gpu_id, void *out_caps);
extern int nv_rs_modeset_query_gpu_caps_v2(u32 gpu_id,
					   struct nv_rs_kms_gpu_caps *out_caps);
extern int nv_rs_modeset_query_bound_gpu_caps(u32 gpu_id, void *out_caps);
extern int nv_rs_modeset_register_irq_callback(u32 kind, u32 gpu_id,
					       u32 head_or_dpy_mask,
					       u32 rg_line_num,
					       unsigned long callback_fn,
					       unsigned long user_data,
					       bool *out_armed);
extern bool nv_rs_modeset_unregister_irq_callback(u32 slot);
#ifdef __KERNEL__
extern int nv_rs_modeset_rearm_vblank_intr(u32 gpu_id, u32 head);
#endif
extern int nv_rs_modeset_vram_alloc(u32 gpu_id, u64 size, u64 align, u32 flags,
				    struct nv_rs_modeset_vram_alloc *out);
extern int nv_rs_modeset_vram_free(u32 gpu_id, u64 token);
extern int nv_rs_modeset_vram_bar1_info(u32 gpu_id, u64 vram_offset, u64 size,
					u64 *out_bar1_phys);
extern int nv_rs_modeset_bar1_map(u32 gpu_id, u64 vram_offset, u64 size,
				  u64 *out_bar1_phys, u64 *out_cookie);
extern void nv_rs_modeset_bar1_unmap(u32 gpu_id, u64 cookie);
extern void nv_rs_modeset_register_bar1_revoke(int (*fn)(u32 gpu_id, u32 op, bool has_deadline, unsigned long deadline));
extern int nv_rs_kepler_publish_vram(u32 gpu_id,
				     int (*read32)(void *cookie, u32 offset, u32 *value),
				     void *cookie, u64 *vram_user_last);
extern int nv_rs_modeset_query_rm_mem(u32 h_client, u32 h_memory,
				      struct nv_rs_modeset_vram_alloc *out);
extern int nv_rs_modeset_import_rm_file(u32 h_client, struct file *filp, u32 h_parent,
					u32 *h_object);
extern int nv_rs_modeset_acquire_rm_sysmem_pages_v2(u32 h_client, u32 h_memory,
						    struct page ***out_pages,
						    u32 *out_page_count,
						    u64 *out_size,
						    u32 *out_cache,
						    u64 *out_pin_token);
extern int nv_rs_modeset_read_semsurf(u32 h_client, u32 h_semsurf,
				      u64 index, u64 *out_value);
extern int nv_rs_rmapi_register_kms_pages(u32 client, u32 device, u32 handle,
					  u32 gpu_id, struct page *const *pages,
					  u32 page_count);
extern void nv_rs_rmapi_os_release_kms_pages(u64 token);
extern int nv_rs_modeset_dma_alloc(u32 gpu_id, u64 size,
				   struct nv_rs_modeset_dma_buf *out);
extern void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *buf);
/* A notifier buffer the firmware may still own stays parked in the core module, which outlives
 * this one; reclaim() retries the client free and only then hands the buffer back. */
extern void nv_rs_modeset_dma_park(struct nv_rs_modeset_dma_buf *buf, u32 gpu_id,
				   u32 h_client);
extern u32 nv_rs_modeset_dma_reclaim(u32 gpu_id);
/* Settles the buffers parked for a client whose free was confirmed by another path, so they are
 * released with their retention slots instead of waiting for a second free that handle cannot
 * answer. */
extern void nv_rs_modeset_dma_release_client(u32 gpu_id, u32 h_client);
/* Hands the host backing of a retained scanout entry to the core module at unload; its free follows
 * the same evidence as a parked buffer's. */
extern void nv_rs_modeset_sysmem_park(struct nv_rs_modeset_sysmem_park *p, u32 gpu_id,
				      u32 h_client);
extern int nv_rs_modeset_set_bus_master(u32 gpu_id, bool enable);
extern u32 nv_rs_modeset_gsp_register_mem(u32 gpu_id, u32 h_client, u32 h_device,
					  u32 h_memory, u32 h_class,
					  u64 phys_addr, u64 size,
					  u32 pte_kind, u32 flags);
extern u32 nv_rs_modeset_gsp_alloc_ctxdma(u32 gpu_id, u32 h_client, u32 h_device,
					  u32 h_subdevice, u32 h_ctxdma,
					  u32 h_memory, u32 flags,
					  u64 offset, u64 limit);
extern u32 nv_rs_modeset_gsp_bind_ctxdma(u32 gpu_id, u32 h_client, u32 h_channel,
					 u32 h_ctxdma);
extern u32 nv_rs_modeset_gsp_detach_pushbuf(u32 gpu_id, u32 h_client, u32 h_class,
					    u32 h_instance);
extern bool nv_rs_modeset_save_disp_instmem(u32 gpu_id, u32 cfg, u32 addr);
extern bool nv_rs_modeset_get_disp_instmem(u32 gpu_id, u32 *out_cfg, u32 *out_addr);
extern void nv_rs_irq_stats_dump(void);
/* Exported by nvidia_rs.ko (rmapi_node.c, EXPORT_SYMBOL_GPL). */
extern void nv_rs_gpu_nice_set_drm_master(u32 gpu_id, u32 pid, u64 start_time);
extern int nv_rs_modeset_plan_dp_dsc(const u8 *dp_caps_raw, u32 dp_caps_len,
				     const u8 *sink_dpcd_60, u32 sink_dpcd_60_len,
				     const void *mode, void *out_plan);
extern int nv_rs_modeset_calc_dp_sst_watermark(const u8 *dp_caps_raw, u32 dp_caps_len,
					       u32 link_bw, u32 lanes, u64 pclk_hz,
					       u32 hactive, u32 htotal, u32 bpc,
					       u32 *out_tu_size, u32 *out_watermark,
					       u32 *out_hblank_sym, u32 *out_vblank_sym);
extern u32 nv_rs_nvkms_param_size_580(u32 cmd);
extern u32 nv_rs_nvkms_param_size(u32 cmd, u32 abi);
extern int nv_rs_nvkms_cmd_from_615(u32 cmd);
extern bool nv_rs_nvkms_cmd_size_since_615(u32 cmd, u32 size);
extern u32 nv_rs_nvkms_dpy_attr_from_615(u32 attr);
extern int nv_rs_nvkms_validate_alloc_device(u64 address, u32 size, u32 rm_device_id,
					     u32 mig_device);
extern int nv_rs_nvkms_validate_event_interest(u64 address, u32 size, u32 mask);
extern int nv_rs_nvkms_validate_alloc_swap_group(u64 address, u32 size, bool since_615,
						const u32 *head_masks);
extern int nv_rs_nvkms_validate_free_device(u64 address, u32 size, u32 device_handle);
extern int nv_rs_nvkms_validate_query_disp(u64 address, u32 size, u8 device_exists,
					   u32 disp_handle, u32 num_disps);
extern int nv_rs_nvkms_validate_query_framelock(u64 address, u32 size, u32 framelock_handle,
						u32 num_framelocks);
extern int nv_rs_nvkms_validate_get_next_event(u64 address, u32 size);
extern int nv_rs_nvkms_validate_free_swap_group(u64 address, u32 size, u32 device_handle,
						u32 swap_group_handle);
extern int nv_rs_nvkms_ownership_grab(u32 rm_device_id, u64 file_id, u32 device_handle);
extern int nv_rs_nvkms_ownership_release(u32 rm_device_id, u64 file_id, u32 device_handle);
extern u8 nv_rs_nvkms_ownership_is_owner(u32 rm_device_id, u64 file_id, u32 device_handle);
extern void nv_rs_nvkms_ownership_release_device(u64 file_id, u32 device_handle);
extern void nv_rs_nvkms_ownership_release_file(u64 file_id);
extern int nv_rs_nvkms_surface_register(u64 file_id, u32 device_handle, u32 rm_device_id,
					u8 use_fd, s32 plane0_fd, u64 plane0_offset,
					u32 plane0_pitch, u64 plane0_size, u32 width,
					u32 height, u32 layout, u32 format,
					u64 backing_token, u32 *out_surface_handle);
extern int nv_rs_nvkms_surface_unregister(u64 file_id, u32 device_handle, u32 surface_handle,
					  u8 skip_sync);
extern int nv_rs_nvkms_surface_grant(u64 owner_file_id, u32 device_handle, u32 surface_handle,
				     u64 grant_file_id);
extern int nv_rs_nvkms_surface_grant_rm_device(u64 grant_file_id, u32 *out_rm_device_id);
extern int nv_rs_nvkms_surface_acquire(u64 acquirer_file_id, u32 acquirer_device_handle,
				       u32 acquirer_rm_device_id, u64 grant_file_id,
				       u32 *out_surface_handle);
extern int nv_rs_nvkms_surface_release(u64 acquirer_file_id, u32 device_handle, u32 surface_handle);
extern void nv_rs_nvkms_surface_release_device(u64 file_id, u32 device_handle);
extern void nv_rs_nvkms_surface_release_file(u64 file_id);
extern u64 nv_rs_nvkms_surface_pop_reaped_backing(void);
extern int nv_rs_nvkms_validate_fbcon_disabled_userspace(u64 address, u32 size, u8 device_exists);
extern int nv_rs_nvkms_validate_set_cursor_image(u64 address, u32 size, u32 device_handle,
						 u32 disp_handle, u32 head);
extern int nv_rs_nvkms_validate_move_cursor(u64 address, u32 size, u32 device_handle,
					    u32 disp_handle, u32 head);
extern int nv_rs_nvkms_validate_set_lut(u64 address, u32 size, u32 device_handle,
					u32 disp_handle, u32 head);
extern int nv_rs_nvkms_validate_check_lut_notifier(u64 address, u32 size, u32 device_handle,
						   u32 disp_handle, u32 head);
extern int nv_rs_nvkms_validate_idle_base_channel(u64 address, u32 size, u32 device_handle);
extern int nv_rs_nvkms_validate_declare_dynamic_dpy_interest(u64 address, u32 size);
extern int nv_rs_nvkms_validate_grant_permissions(u64 address, u32 size, bool since_615, u32 device_handle,
						  s32 fd, u32 perm_type);
extern int nv_rs_nvkms_validate_acquire_permissions(u64 address, u32 size, bool since_615, u32 device_handle,
						    s32 fd);
extern int nv_rs_nvkms_validate_revoke_permissions(u64 address, u32 size, bool since_615, u32 device_handle,
						   u32 perm_type);
extern int nv_rs_nvkms_validate_query_dpy_crc32(u64 address, u32 size, u32 device_handle,
						u32 disp_handle, u32 dpy_id);
extern int nv_rs_nvkms_validate_join_swap_group(u64 address, u32 size, u32 device_handle,
						u32 swap_group_handle);
extern int nv_rs_nvkms_validate_leave_swap_group(u64 address, u32 size, u32 device_handle,
						 u32 swap_group_handle);
extern int nv_rs_nvkms_validate_set_swap_group_clip_list(u64 address, u32 size, u32 device_handle,
							 u32 swap_group_handle, u32 n_clip_rects);
extern int nv_rs_nvkms_validate_enable_vblank_sync_object(u64 address, u32 size, u32 device_handle,
							  u32 disp_handle, u32 head);
extern int nv_rs_nvkms_validate_disable_vblank_sync_object(u64 address, u32 size, u32 device_handle,
							   u32 disp_handle, u32 head);
extern int nv_rs_nvkms_validate_notify_vblank(u64 address, u32 size, u32 device_handle,
					      u32 disp_handle, u32 head);
extern int nv_rs_nvkms_validate_query_connector_static_data(u64 address, u32 size, u32 device_handle,
							    u32 disp_handle, u32 connector_handle);
extern int nv_rs_nvkms_validate_query_connector_dynamic_data(u64 address, u32 size, u32 device_handle,
							     u32 disp_handle, u32 connector_handle);
extern int nv_rs_nvkms_validate_query_dpy_static_data(u64 address, u32 size, bool since_615,
						      u32 device_handle,
						      u32 disp_handle, u32 dpy_id);
extern int nv_rs_nvkms_validate_query_dpy_dynamic_data(u64 address, u32 size, bool since_615,
						       u32 device_handle,
						       u32 disp_handle, u32 dpy_id);
extern int nv_rs_nvkms_validate_mode_index(u64 address, u32 size, bool since_615,
					   u32 device_handle,
					   u32 disp_handle, u32 dpy_id);
extern int nv_rs_nvkms_validate_mode(u64 address, u32 size, u32 abi, u32 device_handle,
				     u32 disp_handle, u32 dpy_id);
extern int nv_rs_nvkms_validate_set_mode(u64 address, u32 size, u32 abi, u32 device_handle,
					 u32 requested_disps_bitmask);
extern int nv_rs_nvkms_validate_set_dpy_attribute(u64 address, u32 size, u32 device_handle,
						  u32 disp_handle, u32 dpy_id);
extern int nv_rs_nvkms_validate_get_dpy_attribute(u64 address, u32 size, u32 device_handle,
						  u32 disp_handle, u32 dpy_id);
extern int nv_rs_nvkms_validate_get_dpy_attribute_valid_values(u64 address, u32 size, u32 device_handle,
							       u32 disp_handle, u32 dpy_id);
extern int nv_rs_nvkms_validate_set_disp_attribute(u64 address, u32 size, u32 device_handle,
						   u32 disp_handle);
extern int nv_rs_nvkms_validate_get_disp_attribute(u64 address, u32 size, u32 device_handle,
						   u32 disp_handle);
extern int nv_rs_nvkms_validate_get_disp_attribute_valid_values(u64 address, u32 size, u32 device_handle,
								u32 disp_handle);
extern int nv_rs_nvkms_validate_set_framelock_attribute(u64 address, u32 size, u32 framelock_handle);
extern int nv_rs_nvkms_validate_get_framelock_attribute(u64 address, u32 size, u32 framelock_handle);
extern int nv_rs_nvkms_validate_get_framelock_attr_valid_values(u64 address, u32 size,
								     u32 framelock_handle);
extern int nv_rs_nvkms_validate_clear_unicast_event(u64 address, u32 size, s32 event_fd);
extern int nv_rs_nvkms_validate_get_3dvision_dongle_param_bytes(u64 address, u32 size,
								u32 device_handle, u32 disp_handle);
extern int nv_rs_nvkms_validate_set_3dvision_aegis_params(u64 address, u32 size,
							  u32 device_handle, u32 disp_handle);
extern int nv_rs_nvkms_validate_set_layer_position(u64 address, u32 size, u32 device_handle,
						   u32 disp_handle, u32 head);
extern int nv_rs_nvkms_validate_register_deferred_request_fifo(u64 address, u32 size,
							       u32 device_handle, u32 surface_handle);
extern int nv_rs_nvkms_validate_unregister_deferred_request_fifo(u64 address, u32 size,
								 u32 device_handle, u32 fifo_handle);
extern int nv_rs_nvkms_validate_grant_swap_group(u64 address, u32 size, u32 device_handle,
						 u32 swap_group_handle, s32 fd);
extern int nv_rs_nvkms_validate_acquire_swap_group(u64 address, u32 size, u32 device_handle, s32 fd);
extern int nv_rs_nvkms_validate_release_swap_group(u64 address, u32 size, u32 device_handle,
						   u32 swap_group_handle);
extern int nv_rs_nvkms_validate_switch_mux(u64 address, u32 size, u32 device_handle, u32 disp_handle);
extern int nv_rs_nvkms_validate_get_mux_state(u64 address, u32 size, u32 device_handle, u32 disp_handle);
extern int nv_rs_nvkms_validate_vblank_sem_control(u64 address, u32 size, u32 cmd,
						   u32 device_handle, u32 disp_handle);
extern u8 nv_rs_nvkms_vblank_sem_offset_ok(u64 offset, u64 surface_size);
extern u32 nv_rs_nvkms_vblank_sem_action(u32 request_counter, u32 previous_request_counter,
					 u32 flags, u64 vblank_count, u64 previous_vblank_count);
extern int nv_rs_nvkms_validate_vrr_semaphore_request(u64 address, u32 size, u32 device_handle);
extern int nv_rs_nvkms_mode_from_edid(const u8 *edid, u32 edid_len, u32 mode_index,
				      void *out_timing);
extern int nv_rs_nvkms_output_bpc(const u8 *edid, u32 edid_len, bool dp, const u8 color[16]);
extern int nv_rs_nvkms_mode_validate(const void *timing, u32 max_w, u32 max_h,
				     u32 max_pclk_khz);
extern u32 nv_rs_nvkms_edid_name(const u8 *edid, u32 edid_len, u8 *out_name, u32 out_cap);
extern u8 nv_rs_nvkms_edid_sync_limits(const u8 *edid, u32 edid_len, u32 out_limits[4]);
extern u8 nv_rs_nvkms_surface_exists(u64 file_id, u32 device_handle, u32 surface_handle);
extern u64 nv_rs_nvkms_surface_backing(u64 file_id, u32 device_handle, u32 surface_handle);
extern int nv_rs_nvkms_validate_flip(u64 address, u32 size, u32 abi, u32 device_handle,
					 u64 p_flip_head, u32 num_flip_heads);
extern int nv_rs_nvkms_event_interest_ok(u64 address, u32 size, bool since_615, u32 mask);
extern int nv_rs_nvkms_perm_grant(u64 owner_file_id, u32 owner_device_handle, u32 rm_device_id,
				  u64 grant_file_id, u32 perm_type, const u8 *payload,
				  u8 from_sub_owner);
extern int nv_rs_nvkms_perm_grant_rm_dev(u64 grant_file_id, u32 *out_rm_device_id);
extern int nv_rs_nvkms_perm_acquire(u64 acquirer_file_id, u32 acquirer_device_handle,
				    u32 acquirer_rm_device_id, u64 grant_file_id,
				    u32 *out_perm_type, u8 *out_payload, u64 *out_pending_token);
extern int nv_rs_nvkms_perm_commit(u64 grant_file_id, u64 pending_token);
extern void nv_rs_nvkms_perm_rollback(u64 acquirer_file_id, u32 acquirer_device_handle,
				      u64 grant_file_id, u64 pending_token);
extern int nv_rs_nvkms_perm_revoke_expl(u64 owner_file_id, u32 rm_device_id,
					u32 perm_type, const u8 *payload);
extern int nv_rs_nvkms_perm_revoke(u64 owner_file_id, u32 rm_device_id,
				   u32 type_mask, u32 dpy_mask);
extern u8 nv_rs_nvkms_perm_has(u64 file_id, u32 rm_device_id, u32 perm_type);
extern u8 nv_rs_nvkms_perm_has_head(u64 file_id, u32 rm_device_id, u32 disp_idx, u32 head,
				    u32 head_dpy_mask, u8 required_layers);
extern int nv_rs_nvkms_fifo_register(u64 file_id, u32 device_handle, u32 surface_handle,
				     u32 *out_fifo_handle);
extern int nv_rs_nvkms_fifo_unregister(u64 file_id, u32 device_handle, u32 fifo_handle);
extern int nv_rs_nvkms_sg_alloc(u64 owner_file_id, u32 owner_device_handle, u32 rm_device_id,
				const u32 *head_masks, u32 num_disps, u32 num_heads,
				u32 *out_handle);
extern int nv_rs_nvkms_sg_free(u64 owner_file_id, u32 device_handle, u32 handle);
extern int nv_rs_nvkms_sg_grant(u64 owner_file_id, u32 device_handle, u32 handle,
				u64 grant_file_id);
extern int nv_rs_nvkms_sg_grant_rm_dev(u64 grant_file_id, u32 *out_rm_device_id);
extern int nv_rs_nvkms_sg_acquire(u64 acquirer_file_id, u32 acquirer_device_handle,
				  u32 acquirer_rm_device_id, u64 grant_file_id,
				  u32 *out_handle, u64 *out_pending_token);
extern void nv_rs_nvkms_sg_commit(u64 grant_file_id, u64 pending_token);
extern void nv_rs_nvkms_sg_rollback(u64 grant_file_id, u64 acquirer_file_id,
				    u32 device_handle, u32 handle, u64 pending_token);
extern int nv_rs_nvkms_sg_release(u64 acquirer_file_id, u32 device_handle, u32 handle);
extern int nv_rs_nvkms_sg_join(u64 file_id, u32 device_handle, u32 handle, u32 member_id);
extern int nv_rs_nvkms_sg_leave(u64 file_id, u32 device_handle, u32 handle, u32 member_id);
extern int nv_rs_nvkms_sg_set_clip(u64 file_id, u32 device_handle, u32 handle, u32 n_clip_rects);
extern int nv_rs_nvkms_dpy_attr_set(u32 rm_device_id, u32 dpy_id, u32 attr, s64 value);
extern int nv_rs_nvkms_dpy_attr_get(u32 rm_device_id, u32 dpy_id, u32 attr, s64 *out_val);
extern int nv_rs_nvkms_dpy_attr_valid(u32 attr, void *out_valid);
extern int nv_rs_nvkms_disp_attr_set(u32 rm_device_id, u32 disp_handle, u32 attr, s64 value);
extern int nv_rs_nvkms_disp_attr_get(u32 rm_device_id, u32 disp_handle, u32 attr, s64 *out_val);
extern int nv_rs_nvkms_disp_attr_valid(u32 attr, void *out_valid);
extern int nv_rs_nvkms_vblank_sync_en(u64 file_id, u32 device_handle, u32 rm_device_id,
				      u32 head, u32 *out_handle);
extern int nv_rs_nvkms_vblank_sync_dis(u64 file_id, u32 device_handle, u32 head, u32 handle);
extern int nv_rs_nvkms_mux_switch(u32 rm_device_id, u32 target_state);
extern int nv_rs_nvkms_mux_get(u32 rm_device_id, u32 *out_state);
extern int nv_rs_nvkms_decode_crc32_notifier(const u32 *words, u32 *comp_out,
					     u32 *rg_out, u32 *out_out);
extern void nv_rs_nvkms_state_rel_dev(u64 file_id, u32 device_handle);
extern void nv_rs_nvkms_state_rel_file(u64 file_id);
#ifdef __KERNEL__
extern unsigned int nv_rs_modeset_audio_dynamic_power_get(struct pci_dev *hda_pdev,
							  struct device **devs,
							  unsigned int max_devs);
extern void nv_rs_modeset_audio_dynamic_power_put(struct device **devs,
						  unsigned int count);
#endif

/* Matches Rust #[repr(C)] nv_rs_core::nvkms::modes::NvkmsModeTiming. */
struct nv_rs_nvkms_mode_timing {
	u32 pixel_clock_khz;
	u32 hdisplay;
	u32 hsync_start;
	u32 hsync_end;
	u32 htotal;
	u32 vdisplay;
	u32 vsync_start;
	u32 vsync_end;
	u32 vtotal;
	u32 flags;
	u32 width_mm;
	u32 height_mm;
	u16 image_size_mm[2];
	u32 refresh_mhz;
	u8  preferred;
	u8  source;
	u8  cta_vic;
	u8  pad;
};

/* Matches Rust #[repr(C)] nv_rs_core::nvkms::state::NvkmsAttrValidValues. */
struct nv_rs_nvkms_attr_valid_values {
	u32 value_type;
	u32 flags;
	s64 min_or_mask;
	s64 max_val;
};

/* Matches Rust #[repr(C)] NvRsDpDscMode in src/nvidia/kernel/modeset_ffi.rs. */
struct nv_rs_dp_dsc_mode {
	u64 pclk_hz;
	u32 core_class;
	u32 hactive;
	u32 htotal;
	u32 vactive;
	u32 bpc;
	u32 override_bpp_x16;
	u8  sink_fec_cap;
	u8  dual_mode;
	u8  sink_max_link_bw;
	u8  sink_max_lanes;
	u8  pad[4];
};

/* Matches Rust #[repr(C)] NvRsDpDscPlan in src/nvidia/kernel/modeset_ffi.rs. */
struct nv_rs_dp_dsc_plan {
	u32 dsc_enabled;
	u32 dual_mode;
	u32 bpp_x16;
	u32 slice_count;
	u32 slice_width;
	u32 slice_height;
	u32 slice_count_mask;
	u32 link_bw;
	u32 lane_count;
	u32 tu_size;
	u32 watermark;
	u32 hblank_sym;
	u32 vblank_sym;
	u32 dsc_ctrl_val;
	u32 dsc_pps_ctrl_val;
	u32 dsc_pps_head_val;
	u32 pps[32];
};

static bool ca_multi;
module_param(ca_multi, bool, 0444);
MODULE_PARM_DESC(ca_multi, "CA7D independent secondary display tiles");
static bool ca_rgb8;
module_param(ca_rgb8, bool, 0444);
MODULE_PARM_DESC(ca_rgb8, "Prefer an 8 bpc SDR link on CA7D external DP and HDMI");
static bool ca_sst;
module_param(ca_sst, bool, 0444);
MODULE_PARM_DESC(ca_sst, "CA7D firmware DisplayPort SST handover");
/* Backward compatibility for existing installations and boot profiles. */
module_param_named(hp_x34_165, ca_rgb8, bool, 0444);
module_param_named(hp_sst_trial, ca_sst, bool, 0444);

static bool virtual_display = true;
module_param(virtual_display, bool, 0444);
MODULE_PARM_DESC(virtual_display,
		 "Expose a virtual DP connector when no physical display is attached (default 1)");

static unsigned int virtual_heads = 1;
module_param(virtual_heads, uint, 0444);
MODULE_PARM_DESC(virtual_heads,
		 "Number of DisplayPort outputs on the virtual platform device (1-4, default 1)");

static unsigned int max_alloc_mb = 512;
module_param(max_alloc_mb, uint, 0644);
MODULE_PARM_DESC(max_alloc_mb,
		 "Maximum single KMS/GEM buffer allocation in MiB (default 512)");

/* Detach every display channel from its push buffer through GSP-RM before the
 * client is freed.  nouveau does the same in r535_chan_fini() ->
 * r535_disp_chan_set_pushbuf(..., NULL): the control
 * NV2080_CTRL_CMD_INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER (0x20800a58) with
 * nothing bound.  Freeing the root client instead destroys the channels
 * without a per-channel destructor, leaving the FE push-buffer client armed
 * against display instance memory that goes away with our GSP-RM instance. */
static bool detach_pushbuf = true;
module_param(detach_pushbuf, bool, 0644);
MODULE_PARM_DESC(detach_pushbuf,
		 "Detach display channels from their push buffer at teardown (default 1)");

static bool modeset_sysfs_compat = true;
module_param(modeset_sysfs_compat, bool, 0444);
MODULE_PARM_DESC(modeset_sysfs_compat,
		 "Expose /sys/module/nvidia_modeset when /dev/nvidia-modeset compat node is registered (default 1)");

/* Stock sends this once from the EvoMainLink constructor (dp_evoadapter.cpp:159-165).
 * Off unless asked: it latches manual DP for the whole GPU. stock divergence SD-19. */
static bool dp_manual_at_init;
module_param(dp_manual_at_init, bool, 0644);
MODULE_PARM_DESC(dp_manual_at_init,
		 "Send SET_MANUAL_DISPLAYPORT once when a DP connector is probed (stock EvoMainLink ctor; default 0)");

/* Stock 620 brackets training with NV0073_CTRL_CMD_DP_NOTIFY_LT (dp_evoadapter.cpp
 * ~1446 and ~1676). The control is absent on 580, so it also requires the GMC ABI.
 * stock divergence SD-20. */
static bool dp_notify_lt;
module_param(dp_notify_lt, bool, 0644);
MODULE_PARM_DESC(dp_notify_lt,
		 "Bracket DP_CTRL with NV0073_CTRL_CMD_DP_NOTIFY_LT 0x73138f (stock 620 train; default 0)");
static bool nv_rs_sysfs_nvidia_modeset_linked;

static char *virtual_edid_hex;
module_param(virtual_edid_hex, charp, 0400);
MODULE_PARM_DESC(virtual_edid_hex,
		 "128-byte EDID for the virtual connector as 256 hex digits, so a real panel's "
		 "native mode can be driven without RM (default: built-in 1920x1080@60)");

/* Run-11 Kepler B1 discriminators (evidence/kepler-470/REA.md §B9.1). The
 * stall fingerprint (commit 1 executes but the mirror keeps block defaults,
 * commits 2+ pin after 6 method+data pairs, sup 0x1 unserviced, vblank never
 * fires) is consistent with an interlocked UPDATE whose apply only latches at
 * a vsync that never arrives. These knobs let one build run several boot
 * configurations so real silicon picks the path; see the REA run-11 plan. */
static bool kep_super_ack = true;
module_param(kep_super_ack, bool, 0444);
MODULE_PARM_DESC(kep_super_ack,
		 "Kepler B1: service a pending display-super request (0x6100ac) while waiting for "
		 "an interlocked UPDATE to apply. With kep_super_full=0 this reproduces the run-11 "
		 "behaviour (W1C-ack supervisor 1 only; supervisor 2/3 reported but left pending); "
		 "with kep_super_full=1 the supervisor-2 clock work runs and the tail is acked "
		 "(default 1)");

static bool kep_super_full = true;
module_param(kep_super_full, bool, 0444);
MODULE_PARM_DESC(kep_super_full,
		 "Kepler B1: when servicing the display supervisor, run the supervisor-2 body the "
		 "way nv50_disp_super_2_0/2_1/2_2 do (2.1 programs the head VPLL to its asy pixel "
		 "clock when kep_vpll_prog=1; 2.2 writes the head RG clock divider and the SOR "
		 "clock divider), then clear the per-head super masks and write the 0x6101d0 tail. "
		 "Supervisor 1 (a read-only arm/asy state resync) is acked as-is; the supervisor-3 "
		 "OnInt3 IED script needs a VBIOS script runner and is reported only (default 1)");

/* Run-17 wedge: with kep_vpll_prog=1 the supervisor-2.1 coef/fN writes to the
 * live VPLL0 (0x614140) land (readback confirms) and the box hard-resets via
 * the chipset watchdog a moment later -- no oops/panic/Call Trace reaches the
 * console, panic_on_oops=0. Reprogramming the pixel PLL that is actively driving
 * the panel under scanout wedges the display engine. The healthy baseline never
 * does this: nouveau leaves VPLL0 at its VBIOS/fbcon rate (337.75 MHz) and the
 * head is driven at that same rate via the 2x scaler (kep_native_timing=1). So
 * the default is now OFF and the mismatch is closed from the head side, not the
 * PLL side. Re-enabling requires a modeset that blanks the panel first (REA the
 * exact VPLL power sequence before any retry). */
static bool kep_vpll_prog;
module_param(kep_vpll_prog, bool, 0444);
MODULE_PARM_DESC(kep_vpll_prog,
		 "Kepler B1: in supervisor 2.1, program the head's pixel PLL (VBIOS-derived VPLL "
		 "register, gf100_devinit_pll_set sequence + gt215_pll_calc fractional math) to the "
		 "head's asy pixel clock, mirroring nv50_disp_super_2_1. Run 12 skipped this on the "
		 "assumption nouveau's fbcon-rate PLL survived the unbind: 337.75 MHz against the "
		 "106.441 MHz the head was pushed with, and head0 rgpos stayed frozen. Run-17 found "
		 "actually writing it under scanout hard-resets mbp113 (chipset watchdog, no oops), "
		 "so the default is 0 and kep_native_timing=1 closes the clock mismatch from the "
		 "head side instead (default 0)");

static bool kep_no_interlock;
module_param(kep_no_interlock, bool, 0444);
MODULE_PARM_DESC(kep_no_interlock,
		 "Kepler B1: send the core/base UPDATE with interlock data 0 instead of the "
		 "interlock bitmask, to test whether the apply is gated on the vsync latch "
		 "(default 0 = keep the interlock)");

static bool kep_sor_restore;
module_param(kep_sor_restore, bool, 0444);
MODULE_PARM_DESC(kep_sor_restore,
		 "Kepler B1: after sor_up, rewrite the selected SOR's power/link/DP window and "
		 "clksor wholesale from the bound-healthy anchor table (only SOR2 has anchors: "
		 "REA B9.0b capture 2026-12-12). The post-unbind clksor lost bits 6/16/24/25 and "
		 "gained bit 7, and neither nouveau nor 470 rewrites bits outside 0x007c0000, so "
		 "the masked sor_up write cannot reach them (default 0 = run-13 Boot A, masked "
		 "write only)");

static uint kep_dump_ranges;
module_param(kep_dump_ranges, uint, 0444);
MODULE_PARM_DESC(kep_dump_ranges,
		 "Kepler B1: at every stall site and after a successful post-commit probe, dump the "
		 "full healthy-capture BAR0 ranges (VPLL0..3, head-core live regs, SOR power, arm/asy "
		 "windows) in gists/kepler_bar0_read.py's format, so the bound state can be diffed "
		 "word-for-word against the nouveau-bound baseline (the empirical \"what does B1 not "
		 "write\" survey, REA run-13 follow-up). 2 adds a dump at every step of the commit "
		 "path (sor_up+restore, pre-kick, post-kick core, post-kick base) so one boot can "
		 "bisect which write changes the head's live block. ~8k readl per site, bring-up "
		 "only (default 0 = off, 1 = stall/post-commit sites, 2 = every step)");

static uint kep_zoom = 1;
module_param(kep_zoom, uint, 0644);
MODULE_PARM_DESC(kep_zoom,
		 "Kepler B1: scan out only the top-left fb_w/zoom x fb_h/zoom source rect "
		 "and let the head scaler magnify it to the mode, keeping the surface pitch "
		 "and fetch layout unchanged. 4 gives 8x magnification of 360x225 surface "
		 "pixels on the 2880x1800 panel so camera-backed pixel-level probes can "
		 "resolve 1-word detail (default 1 = full 1440x900 source)");

static bool kep_super_dp = true;
module_param(kep_super_dp, bool, 0444);
MODULE_PARM_DESC(kep_super_dp,
		 "Kepler B1: in supervisor 2.2, run the DP-only internal configuration that "
		 "nv50_disp_super_2_2 performs for a SOR in DP protocol (nv50_disp_super_2_2_dp -> "
		 "gf119_sor_dp_audio_sym + gf119_sor_dp_watermark: 0x616620/0x616624 h/v symbol "
		 "counts and the 0x616610 FIFO watermark with bit 27 set). Run 15 never wrote that "
		 "block although the healthy capture holds live values there (default 1)");

static bool kep_super_ack31 = true;
module_param(kep_super_ack31, bool, 0444);
MODULE_PARM_DESC(kep_super_ack31,
		 "Kepler B1: when the display-super register 0x6100ac holds only its spare bits "
		 "(bit 31 = display already taken from the VBIOS) and none of supervisors 1/2/3, "
		 "W1C those bits the way gf119_disp_intr does instead of returning with them "
		 "pending. Run 15 measured a 4.2 s delay before supervisor 2 was serviced because "
		 "the 0x80000000 bit was never acked (default 1)");

static bool kep_native_timing;
module_param(kep_native_timing, bool, 0444);
MODULE_PARM_DESC(kep_native_timing,
		 "Kepler B1: push the recorded healthy head0 timing block instead of the DRM "
		 "mode's (raster 3040x1852, overscan/polarity word 0x150, pixel clock 337.75 MHz, "
		 "scaler out 2880x1800, base bounds 0x20301), i.e. exactly the mode the bound "
		 "nouveau baseline scans on this panel. The surface stays the committed 1440x900 "
		 "and the head scaler doubles it, as the baseline does (default 0)");

static bool kep_sor_reassert;
module_param(kep_sor_reassert, bool, 0444);
MODULE_PARM_DESC(kep_sor_reassert,
		 "Kepler B1: rewrite the SOR2 anchor set right after the core UPDATE kick, to "
		 "test whether the interlocked apply is what clears the SOR's link/DP window (the "
		 "run-15 b1-init readback already showed the anchors not sticking: 0x61d030 came "
		 "back as 0x9c840 and 0x61d034 as 0x1103ff) (default 0)");

static uint kep_go;
module_param(kep_go, uint, 0444);
MODULE_PARM_DESC(kep_go,
		 "Kepler B1: post-commit bring-up lever battery, one bit per candidate and a raster "
		 "position probe before and after each, so a single boot reports which candidate (if "
		 "any) unlocks the RG. 1 = clear the OffInt2 power-down residue in the SOR2 window "
		 "(0x61d004 bit 28, 0x61d00c bit 0, 0x61d014 bits 22:23, 0x61d030 bit 19, 0x61d034 "
		 "bits 12/16, 0x61d008 bits 9:10), which the bound-healthy baseline does not hold, "
		 "2 = set bit 0 of the SOR DP control 0x61d10c (healthy 0x000f4001 vs B1 "
		 "0x000f4000), 4 = set bit 0 of the head DP control 0x616600 (healthy 0x000f4101 vs "
		 "B1 0x000f4100), 8 = run nv50_sor_power(normal,pu,data,vsync,hsync) on the selected "
		 "SOR, 16 = service the supervisor ten more times, 32 = rewrite the whole "
		 "bound-healthy SOR anchor set (kep_sor_restore_regs + link), 64 = restore the core "
		 "channel's SET_PRESENT_CONTROL/SET_SEMAPHORE_CONTROL words, 128 = replay the eDP "
		 "OnInt2 copy of 0x61d10c bits 2:8 into 0x616600, 256 = clear the core channel's "
		 "pending bit (0x610490 = 0; ends pushbuffer submission, so it runs last), "
		 "512 = write the supervisor 0x61943c back to its bound-healthy 0x03000000 "
		 "(nouveau's remove path clears it and nothing restores it, B9.0b), "
		 "1024 = write SOR2 0x61d0e4 back to 0x80005500 (the dark state holds bits 9/13 "
		 "extra), 2048 = write the head0 sideband words 0x6163d0/0x616538/0x616604 back "
		 "to their healthy values, 4096 = write 0x619008/0x619500 back to their healthy "
		 "values; the four run-48 candidates each probe the SOR2 canary word 0x61d000 and "
		 "abort the battery if it reads 0 after a write (run-42: a wholesale clksor write "
		 "powered the whole block down) (default 0; bit 13/8192, the run-50 "
		 "clksor bit-16 RMW, is refuted -- it powers the block down and is removed)");

static bool kep_restore_globals = true;
module_param(kep_restore_globals, bool, 0444);
MODULE_PARM_DESC(kep_restore_globals,
		 "Kepler B1: restore the three display-engine global words that only the VBIOS "
		 "init writes and that the unbind clears (0x610058=0x01000000, 0x610074=0x2, "
		 "0x6101e0=0x200, recorded from the bound-healthy baseline). SEARCH: none of them "
		 "is written by nouveau or 470, so this is a data-only hypothesis "
		 "(default 0)");

/* Run-16: the SOR2 BAR0 window still held nouveau's trained link state at
 * b1-init (0x61d000=0x1000100, 0x61d004=0x10000001, 0x61d008=0x800000,
 * 0x61d00c=0x1000301, p2 0x9c840, dpctrl 0xf4000) and reads all-zero after
 * our commit, because programming SOR_SET_CONTROL resets the GPU-side link
 * and nothing re-powers or re-trains it. The healthy capture of the same
 * panel carries the post-training words below; writing them back after the
 * commit tests whether the SOR power/link window is what gates the raster
 * (default 0). */
static bool kep_sor_full_restore;
module_param(kep_sor_full_restore, bool, 0444);
MODULE_PARM_DESC(kep_sor_full_restore,
		 "Kepler B1: after the commit kick, write the recorded healthy SOR2 "
		 "power/link/drive window (0x61d000..0x61d01c, 0x61d030/0x61d034, dpctrl, "
		 "drive) from the bound-nouveau baseline and run the nv50_sor_power(1,1) "
		 "bit-31 power handshake (default 0)");

static bool kep_dp_power = true;
module_param(kep_dp_power, bool, 0444);
MODULE_PARM_DESC(kep_dp_power,
		 "Kepler B1: power the DP link's physical lanes the way g94_sor_dp_power does "
		 "(0x61c130 lane mask, then the 0x61c034 bit-31 sequencer handshake) before the "
		 "commit. Run-19 read 0x61d130 back as 0x00400400 at every site including b1-init "
		 "where the bound-healthy baseline holds 0x0040040f: the unbind powers the lanes "
		 "down and nothing re-powers them, so the SOR has no output clock for the head to "
		 "run on (default 1)");

static uint kep_dp_lanes = 4U;
module_param(kep_dp_lanes, uint, 0444);
MODULE_PARM_DESC(kep_dp_lanes,
		 "Kepler B1: how many DP link lanes to power in kep_dp_power (0..4, default 4). "
		 "The lane bit for logical lane i is 1 << gf119_sor_dp.lanes[i] with lanes[] = "
		 "{2,1,0,3}, so 1 lane masks 0x4, 2 lanes 0x6 and 4 lanes 0xf -- the bound-healthy "
		 "0x61d130 = 0x0040040f is the 4-lane case. 0 disables the lane write without "
		 "touching the A/B knob, so one build can let the silicon pick the link width");

static bool kep_dp_enable = true;
module_param(kep_dp_enable, bool, 0444);
MODULE_PARM_DESC(kep_dp_enable,
		 "Kepler B1: set bit 0 of the selected SOR's DP control 0x61c10c and of its "
		 "head-side mirror 0x616600 once the DP link is configured. Run-21 lever battery "
		 "(mbp113 2026-12-15) proved this is the raster gate: with every other readable "
		 "register already equal to the bound-healthy baseline (head arm == asy, ctrl "
		 "0x31ec6000, raster/sync/blank, VPLL0 M/N/P + fN + enable, RG divider, SOR "
		 "clock) the RG stayed at rgpos 0/0 through the whole commit and through every "
		 "other candidate, and it began scanning in the same 20 ms probe after this one "
		 "bit was set (head310's idle bit cleared, 0x616340/0x616344 started counting). "
		 "The SOR bit alone is sufficient: 0x616600 bit 0 was still clear when the RG "
		 "started, so it is written for parity with the bound state, not because the "
		 "raster needs it. The unbind leaves 0x61c10c bit 0 clear because the SOR's DP "
		 "power-down path clears it (g94_sor_dp_power, and the VBIOS OffInt2 script for "
		 "this panel's output writes 0x61c00c bit 0), and only g94's TMDS-only war_2 or "
		 "RM's _nv038003rm set it back; a bound-healthy boot keeps the bit the VBIOS left "
		 "(default 1)");

static bool kep_dpcd_probe;
module_param(kep_dpcd_probe, bool, 0444);
MODULE_PARM_DESC(kep_dpcd_probe,
		 "Kepler B1: read the panel's DPCD over the SOR's DP AUX channel once, "
		 "after the first commit, and log the link configuration, the sink's lane "
		 "status and the eDP power/backlight registers. Run-28 proved the head fetches "
		 "and checksums the committed surface while the panel stayed black with the "
		 "backlight on, so the remaining gap is on the link/sink side; DPCD is the only "
		 "place that says whether the sink is powered, trained and receiving a stream. "
		 "The AUX block is BAR0 0xe4c0 + ch*0x50 (nvkm's g94/gf119 i2c aux), which sits "
		 "outside the 0x600000 display window, so the low end of BAR0 (0x0000..0xf000, "
		 "covering the GPIO block too) gets its own mapping and the absolute register "
		 "offsets address it directly; run-29 mapped a sub-base and added the absolute "
		 "offsets on top, which hit an unrelated vmalloc region and invalidated its "
		 "\"no AUX channel answered\" verdict. Channels 0..3 are probed, each one's "
		 "pad/ctrl/stat and errno are logged whether it answers or not, and the "
		 "GPIO block is dumped before the probe. Run-30 found ch1 asserting "
		 "sink-detect (stat bit 28) and completing a 16-byte read whose bytes "
		 "(11 0a 84 41 ...) failed the strict caps gate on 0x002 bit 7; the "
		 "gate now accepts the lane count in bits 3:0 and, when nothing "
		 "passes, dumps the whole map on the channel that did complete "
		 "(default 0)");

static bool kep_panel_power;
module_param(kep_panel_power, bool, 0444);
MODULE_PARM_DESC(kep_panel_power,
		 "Kepler B1: drive the eDP panel-power GPIO high before the DPCD probe -- "
		 "line 3 per this board's VBIOS GPIO table (func 0x01, defs=1), using "
		 "gf119_gpio_drive's drive/latch sequence plus the unconditional 300 ms "
		 "delay nvkm_dp_enable puts before its first AUX transaction -- and log "
		 "the GPIO block before and after. A healthy nouveau boot keeps "
		 "0xd61c = 0x00007000 (out=1) even with the console blanked; if a B1 run "
		 "finds it low instead, the handoff dropped panel power and the sink "
		 "cannot answer AUX (default 0)");

static bool kep_edp_wake;
module_param(kep_edp_wake, bool, 0444);
MODULE_PARM_DESC(kep_edp_wake,
		 "Kepler B1: after the DPCD probe finds the answering AUX channel, wake the "
		 "eDP panel out of power-save and try the AUX backlight path. The wake is the "
		 "DP 1.1 spec sequence (drm_dp_link_power_up, DP 1.1 spec 2.5.3.1 / register "
		 "0x600): read SET_POWER, clear the 0x3 power-state field, set D0 (0x1), write "
		 "it back, wait 2 ms, then poll 0x600 a bounded number of times for D0. Run-31 "
		 "read 0x600 = 0x02 (D3, asleep) with AUX fully working, so this writes 0x01 and "
		 "re-dumps the whole map to see what the wake changed. Then a best-effort AUX "
		 "backlight attempt in the drm_edp_backlight_enable order -- mode 0x721 = DPCD "
		 "(2), brightness 0x722/0x723 = full, enable 0x720 bit 0 -- each written and "
		 "read back. This panel advertises no DPCD backlight capability (run-31 read "
		 "0x700..0x703 and 0x720..0x723 all zero), so the backlight part is an explicit "
		 "experiment, not a proven path; success is the panel waking D3 -> D0 (default 0)");

static bool kep_dp_train;
module_param(kep_dp_train, bool, 0444);
MODULE_PARM_DESC(kep_dp_train,
		 "Kepler B1: train the DP main link after the panel is awake (run-33). Run-32 "
		 "left the sink in D0 with 0x202/0x203 = 0x33 (CR_DONE + CHANNEL_EQ_DONE per "
		 "pair) but SYMBOL_LOCKED (bit 2) clear and 0x204 = 0x80 (LINK_STATUS_UPDATED "
		 "without INTERLANE_ALIGN_DONE), i.e. the receiver is powered but the link was "
		 "never trained by this driver. This runs the DP 1.1 3.5.1.2 sequence: set the "
		 "GPU's SOR DP training pattern (0x61c110 + sor*0x800, gf119_sor_dp_pattern, "
		 "verified against 470 _nv018296rm), TP1 with the per-lane set in 0x103..0x106 "
		 "and 0x102, poll 0x202/0x203 for CR_DONE, then TP2 (TP3 fallback), and finally "
		 "pattern off with 0x102 = 0. The drive/emphasis registers are left at the "
		 "bound-healthy words the unbind preserved, because the sink's own lane set "
		 "already reads level 0 (default 0)");

static uint kep_dp_tp = 2U;
module_param(kep_dp_tp, uint, 0444);
MODULE_PARM_DESC(kep_dp_tp,
		 "Kepler B1: channel-equalisation training pattern to try first in kep_dp_train "
		 "(2 = TP2 for DP 1.1 sinks, 3 = TP3). The DPCD revision here is 0x11, so TP2 is "
		 "the spec choice; TP3 is still attempted as a fallback when TP2 fails to reach "
		 "symbol lock or interlane alignment, and is logged separately (default 2)");

static bool kep_dp_scripts;
module_param(kep_dp_scripts, bool, 0444);
MODULE_PARM_DESC(kep_dp_scripts,
		 "Kepler B1: replace the manual DP training path with the panel output's own "
		 "VBIOS DP scripts in nouveau's order (run-52). nvkm_dp_train does: spread "
		 "EnableSpread/DisableSpread (script[2]/[3] selected by DPCD 0x003 bit 0), "
		 "BeforeLinkTraining (script[0]), the lnkcmp entry selected for HBR, "
		 "gf119_sor_dp_links + g94_sor_dp_power, then CR/EQ with every drive iteration "
		 "re-reading the sink's 0x206/0x207 adjust requests, selecting the VBIOS dpcfg "
		 "entry and driving the GPU lanes; AfterLinkTraining (script[1]) runs last. "
		 "The decoded sequences and the dpcfg table below are this board's "
		 "gk107-vbios.rom output idx 4 (OR2/SOR2, eDP), verified against "
		 "drm-misc nouveau nvkm/engine/disp/dp.c + subdev/bios/{dp,init}.c. This is the "
		 "first run that writes BeforeLinkTraining's clksor bits 25:24 before its bit 16 "
		 "and its 0xe800/0xe820 + 0x61d010/014/130/138/034 sequence, instead of the "
		 "manual partial anchors that run-42/50 showed cannot be pulled in isolation "
		 "(default 0)");

static bool kep_crc_probe;
module_param(kep_crc_probe, bool, 0444);
MODULE_PARM_DESC(kep_crc_probe,
		 "Kepler B1: machine-verifiable fetch proof. Allocate a 4 KiB VRAM CRC "
		 "notifier, bind it as the head's SET_CONTEXT_DMA_CRC object and enable "
		 "SET_CRC_CONTROL with the selected SOR as primary output (core917d binds "
		 "crc907d, so the 907D map applies to the 917D head class). The head then "
		 "writes one 16-byte {status, compositor_crc, output_crc[0], output_crc[1]} "
		 "entry into the ring per finished raster, so a userspace repaint that changes "
		 "the CRC word proves the head is fetching the committed surface and not just "
		 "free-running its timing generator (default 0: keeps the proven raster-gate "
		 "run bit-identical)");

static bool kep_cursor_log;
module_param(kep_cursor_log, bool, 0444);
MODULE_PARM_DESC(kep_cursor_log,
		 "Kepler B1: log each cursor Core program (with head cursor register readback "
		 "and CursorImm free count) and each DRM CursorImm move (default 0: quiet)");

/* Supervisor handshakes are verbose on purpose, but a handshake that never
 * completes would otherwise flood dmesg and push earlier evidence out of the
 * captured tail. Log the first few per b1-init, then stay quiet. */
static u32 kep_super_verbose = 8U;

/* Exact rm_kernel_rmapi_op opcodes (580.178.04). */
#define NV_RM_OP_ALLOC      0x15U
#define NV_RM_OP_CONTROL    0x36U
#define NV_RM_OP_DUP_OBJECT 0x37U

/* Exact NV0073 control IDs (580.178.04 & 620.73.04 SDK headers). */
/* Hotplug event of a subdevice, as nvkms-rm.c registers it (nvRmRegisterCallback, AllocDisplays). */
#define NV01_EVENT_KERNEL_CALLBACK_EX         0x0000007eU
#define NV2080_NOTIFIERS_HOTPLUG              1U
#define NV2080_CMD_EVENT_SET_NOTIFICATION     0x20800301U
#define NV2080_EVENT_SET_NOTIFICATION_REPEAT  2U
#define NV0073_CMD_SYSTEM_GET_NUM_HEADS       0x00730102U
#define NV0073_CMD_SYSTEM_GET_SUPPORTED       0x00730107U
#define NV0073_CMD_SYSTEM_GET_CONNECT_STATE   0x00730108U
#define NV0073_CMD_SYSTEM_GET_ACTIVE          0x0073010cU
#define NV0073_CMD_SYSTEM_GET_BOOT_DISPLAYS   0x0073011eU
#define NV0073_CMD_SPECIFIC_GET_TYPE          0x00730240U
#define NV0073_CMD_SPECIFIC_GET_EDID_V2       0x00730245U
#define NV0073_CMD_SPECIFIC_GET_CONNECTOR     0x00730250U
#define NV0073_CMD_DFP_GET_INFO               0x00731140U
#define NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE   0x00730273U
#define NV0073_CMD_SPECIFIC_SET_OD_PACKET     0x00730288U
#define NVC370_CMD_GET_CHANNEL_INFO           0xc3700104U
#define NV0073_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM 0x00730275U
#define NV0073_CMD_SPECIFIC_OR_GET_INFO       0x0073028bU
#define NV0073_CMD_SPECIFIC_SET_MONITOR_POWER 0x00730295U
#define NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG  0x0073029aU
#define NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS     0x00731144U
#define NV0073_CMD_DFP_SET_AUDIO_ENABLE       0x00731150U
#define NV0073_CMD_DFP_ASSIGN_SOR             0x00731152U
#define NV0073_CMD_DP_AUXCH_CTRL              0x00731341U
#define NV0073_CMD_DP_CTRL                    0x00731343U
#define NV0073_CMD_DP_MAIN_LINK_CTRL          0x00731356U
#define NV0073_CMD_DP_SET_AUDIO_MUTESTREAM    0x00731359U
#define NV0073_CMD_DP_GET_LINK_CONFIG         0x00731360U
#define NV0073_CMD_DP_GET_EDP_DATA            0x00731361U
#define NV0073_CMD_DP_CONFIG_STREAM           0x00731362U
#define NV0073_CMD_DP_SET_MANUAL_DISPLAYPORT  0x00731365U
#define NV0073_CMD_DP_GET_CAPS                0x00731369U
#define NV0073_CMD_DP_CONFIGURE_FEC           0x0073137aU
#define NV0073_CMD_DP_NOTIFY_LT               0x0073138fU
#define NV0073_CMD_DP2X_LINK_TRAINING_CTRL    0x00731383U
#define NV5070_CMD_SET_SOR_FLUSH_MODE         0x50700457U

/* NV0073_CTRL_DP_MAIN_LINK_CTRL & GET_EDP_DATA flags (ogkm-580.178.04 ctrl0073dp.h:1055,1419). */
#define NV0073_DP_MAIN_LINK_CTRL_POWERDOWN             0x00000000U
#define NV0073_DP_MAIN_LINK_CTRL_POWERUP               0x00000001U
#define NV0073_DP_GET_EDP_DATA_PANEL_POWER_ON          (1U << 0)
#define NV0073_DP_GET_EDP_DATA_DPCD_POWER_STATE_D3     (1U << 2)

/* ABI-aware NV0073 parameter sizes (580.178.04 vs 620.73.04):
 * - DP_GET_CAPS (0x00731369): 60 B on R580, 64 B on GMCAPI/R620+ (ctrl0073dp.h:1725-1745).
 * - SYSTEM_GET_ACTIVE (0x0073010c): 16 B on R580, 20 B on GMCAPI/R620+ (ctrl0073system.h:664-670).
 */
#define NV0073_DP_GET_CAPS_SIZE_580           60U
#define NV0073_DP_GET_CAPS_SIZE_620           64U
#define NV0073_SYSTEM_GET_ACTIVE_SIZE_580     16U
#define NV0073_SYSTEM_GET_ACTIVE_SIZE_620     20U

/* NV0073 DP 1.4a DSC / FEC / AUX constants (ogkm-620.73.04 ctrl0073dp.h & dpcd14.h). */
#define NV0073_DP_CMD_ENABLE_FEC_TRUE         (1U << 15)
#define NV0073_DP_CMD_DISABLE_DOWNSPREAD      (1U << 2)
#define NV0073_DP_CMD_USE_DOWNSPREAD_FORCE    (1U << 8)
/* ctrl0073dp.h:486-489 (12:11) & :2938-2941 (20:19): fake LT programs enough
 * SOR hardware to prevent an EVO hang when leaving flush mode on an active head. */
#define NV0073_DP_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION   (1U << 11)
#define NV0073_DP_CMD_TRAIN_PHY_REPEATER      (1U << 13)
#define NV0073_DP_CMD_FALLBACK_CONFIG         (1U << 14)
#define NV0073_DP2X_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION (1U << 19)
#define NV0073_DP_ERR_ENABLE_FEC              (1U << 7)
#define NV0073_DP_AUXCH_CMD_NATIVE_WRITE      0x08U
#define NV0073_DP_AUXCH_CMD_NATIVE_READ       0x09U
#define NV_ERR_NO_MEMORY                      0x00000051U
#define NV_ERR_BUSY_RETRY                     0x00000003U
#define NV_ERR_TIMEOUT                        0x00000065U
#define NV_ERR_TIMEOUT_RETRY                  0x00000066U
#define NV_DPCD_REV                           0x00000U
#define NV_DPCD_MAX_LINK_RATE                 0x00001U
#define NV_DPCD_MAIN_LINK_CODING_CAP          0x00006U
#define NV_DPCD_MAX_LANE_COUNT                0x00002U
#define NV_DPCD14_TRAINING_AUX_RD_INTERVAL    0x0000eU
#define NV_DPCD14_EXTENDED_RX_CAP_BIT         0x80U
#define NV_DPCD14_EXTENDED_REV                0x02200U
#define NV_DPCD14_EXTENDED_MAX_LINK_RATE      0x02201U
#define NV_DPCD14_LTTPR_REV                   0xf0000U
#define NV_DPCD14_DSC_CAPS_BASE               0x00060U
#define NV_DPCD14_DSC_CAPS_LEN                16U
#define NV_DPCD14_FEC_CAPABILITY              0x00090U
#define NV_DPCD14_FEC_CONFIGURATION           0x00120U
#define NV_DPCD14_DSC_ENABLE                  0x00160U
#define NV_DPCD20_MAIN_LINK_CODING_CAP        0x02206U
#define NV_DPCD20_128B_132B_LINK_RATES        0x02215U

/* NV0073_CTRL_SPECIFIC_GET_CONNECTOR_DATA type encodings. */
#define NV0073_CONN_TYPE_VGA      0x00U
#define NV0073_CONN_TYPE_DVI_I    0x30U
#define NV0073_CONN_TYPE_DVI_D    0x31U
#define NV0073_CONN_TYPE_DP_EXT   0x46U
#define NV0073_CONN_TYPE_DP_INT   0x47U
#define NV0073_CONN_TYPE_HDMI_A   0x61U
#define NV0073_CONN_TYPE_HDMI_C   0x63U

/* NvDisplay BAR0 user-area bases & pushbuffer ring constants (REA nv-modeset-kernel.o_binary). */
#define NV_UDISP_NVDISP_CORE_BASE      0x00680000U
#define NV_UDISP_NVDISP_NONCORE_BASE   0x0068f000U
#define NV_UDISP_CHANNEL_STRIDE        0x00001000U
#define NVDISP_PB_RING_BYTES           0x00001000U
#define NVDISP_PB_PUT_LIMIT            0x00000fd0U
#define NVDISP_PB_JUMP_0               0x20000000U

/* Exact NvDisplay Core / Window / CursorImm method byte offsets (580.178.04 REA). */
#define NVDISP_CORE_UPDATE             0x0200U
#define NVDISP_CORE_SET_INTERLOCK_FLAGS 0x0218U
#define NVDISP_CORE_SET_WINDOW_INTERLOCK_FLAGS 0x021cU
#define NVDISP_CORE_SOR_SET_CTRL_BASE  0x0300U
#define NVDISP_SOR_NONE                0xffffffffU
#define NVDISP_CORE_WIN_SET_CTRL_BASE  0x1000U
#define NVDISP_CORE_WIN_FMT_BOUNDS_OFF 0x0004U
#define NVDISP_CORE_WIN_MAX_SCALE_OFF  0x000cU
#define NVDISP_CORE_WIN_USAGE_BOUNDS_OFF 0x0010U
#define NVDISP_CORE_HEAD_BASE          0x2000U
#define NVDISP_HEAD_SET_CONTROL_OR     0x0004U
#define NVDISP_HEAD_SET_CONTROL        0x0008U
#define NVDISP_HEAD_SET_PCLK_FREQ      0x000cU
#define NVDISP_HEAD_SET_OUTPUT_SCALER  0x0014U
#define NVDISP_HEAD_SET_PCLK_CFG       0x001cU
#define NVDISP_HEAD_SET_DISPLAY_ID0    0x0020U
#define NVDISP_HEAD_SET_PCLK_MAX       0x0028U
#define NVDISP_HEAD_SET_MAX_OUT_SCALE  0x002cU
#define NVDISP_HEAD_SET_USAGE_BOUNDS   0x0030U
#define NVDISP_HEAD_SET_VP_POINT_IN    0x0048U
#define NVDISP_HEAD_SET_VP_SIZE_IN     0x004cU
#define NVDISP_HEAD_SET_VP_SIZE_OUT    0x0058U
#define NVDISP_HEAD_SET_VP_OUT_ADJUST  0x005cU
#define NVDISP_HEAD_SET_RASTER_SIZE    0x0064U
#define NVDISP_HEAD_SET_RASTER_SYNC    0x0068U
#define NVDISP_HEAD_SET_RASTER_BLK_END 0x006cU
#define NVDISP_HEAD_SET_RASTER_BLK_ST  0x0070U
#define NVDISP_HEAD_SET_CTX_CURSOR0    0x0088U
#define NVDISP_HEAD_SET_CTX_CURSOR1    0x008cU
#define NVDISP_HEAD_SET_OFF_CURSOR0    0x0090U
#define NVDISP_HEAD_SET_OFF_CURSOR1    0x0094U
#define NVDISP_HEAD_SET_STORAGE_CURSOR 0x0098U
#define NVDISP_HEAD_SET_CTRL_CURSOR    0x009cU
#define NVDISP_HEAD_SET_CTRL_CURSOR_COMP 0x00a0U
#define NVDISP_HEAD_SET_PCLK_FREQ_HI   0x00c0U
#define NVDISP_HEAD_SET_PCLK_MAX_HI    0x00c4U
#define NVDISP_HEAD_SET_CUR_ADDR_HI    0x0170U
#define NVDISP_HEAD_SET_CUR_ADDR_LO    0x0178U
#define NVDISP_HEAD_SET_MIN_FRAME_IDLE 0x0218U
#define NVDISP_HEAD_SET_DSC_CONTROL    0x02d4U
#define NVDISP_HEAD_SET_DSC_PPS_CTRL   0x02d8U
#define NVDISP_HEAD_SET_DSC_PPS_HEAD   0x02dcU
#define NVDISP_HEAD_SET_DSC_PPS_DATA0  0x02e0U
#define NVDISP_HEAD_DSC_PPS_DWORDS     32U
#define NVDISP_HEAD_SET_HBLANK_DELAY   0x0364U
#define NVDISP_SCALE_FACTOR_1X_XY      0x04000400U

#define NVDISP_SOR_PROTO_SINGLE_TMDS_A 0x1U
#define NVDISP_SOR_PROTO_SINGLE_TMDS_B 0x2U
#define NVDISP_SOR_PROTO_DUAL_TMDS     0x5U
#define NVDISP_SOR_PROTO_DP_A          0x8U
#define NVDISP_SOR_PROTO_DP_B          0x9U
#define NVDISP_SOR_PROTO_HDMI_FRL      0xcU

#define NV_RS_OR_TYPE_DAC              1U
#define NV_RS_OR_TYPE_SOR              2U
#define NV_RS_OR_TYPE_PIOR             3U
#define NV_RS_OR_TYPE_DSI              5U
#define NV_RS_OR_PROTO_SOR_LVDS_CUSTOM 0U

#define NVDISP_WIN_UPDATE              0x0200U
#define NVDISP_WIN_SET_SIZE            0x0224U
#define NVDISP_WIN_SET_STORAGE         0x0228U
#define NVDISP_WIN_SET_PARAMS          0x022cU
#define NVDISP_WIN_SET_PLANAR_STRG0    0x0230U
#define NVDISP_WIN_SET_CTX_DMA_ISO0    0x0240U
#define NVDISP_WIN_SET_OFFSET_ISO0     0x0260U
#define NVDISP_WIN_SET_POINT_IN0       0x0290U /* NVC37E..NVCC7E_SET_POINT_IN(0): (y << 16) | x */
#define NVDISP_WIN_SET_CROPPED_SIZE_IN 0x0298U
#define NVDISP_WIN_SET_SIZE_OUT        0x02a4U
#define NVDISP_WIN_SET_CONTROL         0x0308U
/* NVC37E/NVC67E/NVC97E_SET_PRESENT_CONTROL (0x0308):
 * bits [3:0] = MIN_PRESENT_INTERVAL, bits [6:4] = BEGIN_MODE (0=NON_TEARING, 1=IMMEDIATE). */
#define NVDISP_WIN_PRESENT_CTRL_NON_TEARING 0x00000001U
#define NVDISP_WIN_PRESENT_CTRL_IMMEDIATE   (1U << 4)
#define NVDISP_WIN_SET_SURF_HI_ISO0    0x0658U
#define NVDISP_WIN_SET_SURF_LO_ISO0    0x0670U
/* A window channel's 4 KiB user area is 2 KiB of assembly state (what was pushed), then 2 KiB of armed
 * state (what the display uses): 580.178.04 kern_disp_0300.c:233-236. */
#define NVDISP_WIN_ARMED               0x0800U
/* Window ring space that a commit reserves. A window-off before a detach reserves the same: a detach in the middle of
 * a modeset must not use up the space of the flip that follows it. */
#define NVDISP_WIN_COMMIT_BYTES        128U

/* Standard DRM fourcc codes (inline so nvidia_rs_modeset.ko has zero DRM dependency). */
#define NV_FOURCC(a, b, c, d) \
	((u32)(a) | ((u32)(b) << 8) | ((u32)(c) << 16) | ((u32)(d) << 24))
#define NV_DRM_FMT_RGB565        NV_FOURCC('R', 'G', '1', '6')
#define NV_DRM_FMT_ARGB8888      NV_FOURCC('A', 'R', '2', '4')
#define NV_DRM_FMT_XRGB8888      NV_FOURCC('X', 'R', '2', '4')
#define NV_DRM_FMT_ABGR8888      NV_FOURCC('A', 'B', '2', '4')
#define NV_DRM_FMT_XBGR8888      NV_FOURCC('X', 'B', '2', '4')
#define NV_DRM_FMT_ABGR2101010   NV_FOURCC('A', 'B', '3', '0')
#define NV_DRM_FMT_XBGR2101010   NV_FOURCC('X', 'B', '3', '0')
#define NV_DRM_FMT_ABGR16161616F NV_FOURCC('A', 'B', '4', 'H')
#define NV_DRM_FMT_XBGR16161616F NV_FOURCC('X', 'B', '4', 'H')

/* RM handles allocated per display device. */
#define NV_KMS_H_CLIENT_BASE     0xc1d00000U
#define NV_KMS_H_DEVICE          0x00080001U
#define NV_KMS_H_SUBDEVICE       0x00080002U
#define NV_KMS_H_DISP_COMMON     0x00080003U
#define NV_KMS_H_NVDISPLAY       0x00080004U
#define NV_KMS_H_SF_USER         0x00080005U
#define NV_KMS_H_HOTPLUG_EVENT   0x00080006U
#define NV_KMS_H_CORE_PB_MEM     0x00080008U
#define NV_KMS_H_CORE_PB_CTX     0x00080009U
#define NV_KMS_H_WIN_PB_MEM_BASE 0x00080010U
#define NV_KMS_H_WIN_PB_CTX_BASE 0x00080018U
#define NV_KMS_H_CORE_CH         0x00080020U
#define NV_KMS_H_WIN_CH_BASE     0x00080030U
#define NV_KMS_H_CURSOR_CH_BASE  0x00080040U
#define NV_KMS_H_CRC_MEM_BASE    0x00080050U
#define NV_KMS_H_CRC_CTX_BASE    0x00080058U
#define NVDISP_HEAD_SET_CONTEXT_DMA_CRC 0x0180U
#define NVDISP_HEAD_SET_CRC_CONTROL     0x0184U
#define NV_KMS_H_FB_MEM_BASE     0x00090000U
#define NV_KMS_H_FB_CTX_BASE     0x000a0000U
#define NV_KMS_H_SYNC_PB_MEM     0x0040U
#define NV_KMS_H_SYNC_PB_CTX     0x0041U

#define NVDISP_NOTIFIER_SIZE     0x1000U
#define NVDISP_CORE_SET_CONTEXT_DMA_NOTIFIER 0x0208U
/* NVC37D_SET_NOTIFIER_CONTROL: OFFSET 11:4 (16-byte units), NOTIFY 12:12, MODE 0:0 (WRITE = 0). */
#define NVDISP_CORE_SET_NOTIFIER_CONTROL 0x020CU
#define NVDISP_NOTIFIER_CONTROL_NOTIFY_ENABLE (1U << 12)
#define NVDISP_NOTIFIER_SLOTS    (NVDISP_NOTIFIER_SIZE / 16U)
/* Ring room of kms_core_update_sync(): nine methods on C9+, seven before. */
#define KMS_CORE_SYNC_BYTES      72U
/* Blackwell C9+ Core channel notifier surface address: the same surface the C3..C7 classes take as
 * a ctxdma handle is a 64-bit address split over two methods
 * (EvoSetCoreNotifierSurfaceAddressAndControlC9), the split CoreEncoder::set_notifier() in
 * src/nvidia/src/gpu/nvdisp_pushbuf.rs emits. */
#define NVDISP_CORE_SET_NOTIFIER_ADDR_HI 0x0260U
#define NVDISP_CORE_SET_NOTIFIER_ADDR_LO 0x0264U
/* Blackwell C9+ surface address LO flags: aperture bits [3:2] plus VALID.  The notifier buffer is
 * dma-coherent system memory, so it carries the coherent system memory aperture. */
#define NVDISP_C9_ADDR_APERTURE_SYSMEM_COH 0x0000000cU
#define NVDISP_C9_ADDR_VALID               0x00000001U
#define NVDISP_CORE_WIN_ROTATED_FMT_BOUNDS_OFF 0x0008U

/*
 * Kepler (GK107, display class 0x9170) pre-GSP EVO restore-from-snapshot (B1).
 *
 * All offsets below are relative to the BAR0 display block at 0x600000 and are
 * derived from drm-misc nouveau (nvkm/engine/disp/gf119.c, nvkm/nv50.c,
 * nvkm/core/ramht.c, dispnv50/{head907d,head917d,base907c,core507d,wndw}.c) and
 * the nvhw class headers cl907c.h/cl907d.h/cl917d.h. See
 * evidence/kepler-470/REA.md §B9.1. These are the pre-NVDISPLAY (class 0x507x/
 * 0x907x/0x917x) method numbers; the 0x200/0x2000 offsets used by the existing
 * NVDISP_* constants belong to the C57D+ NVDISPLAY block and do not apply.
 */
#define NV_RS_KEP_BAR0_BASE            0x00600000U
#define NV_RS_KEP_BAR0_SIZE            0x00070000U

/* Display instance + RAMHT (nv50_disp_oneinit: 0x10000 @ 64 KiB, RAMHT 0x1000). */
#define NV_KEP_INST_SIZE               0x00010000U
#define NV_KEP_RAMHT_SIZE              0x00001000U
#define NV_KEP_RAMHT_SLOTS             (NV_KEP_RAMHT_SIZE / 8U)   /* 512 */
#define NV_KEP_RAMHT_BITS              9U
#define NV_KEP_CORE_CTXDMA_OFF         0x00001000U
#define NV_KEP_FB_PITCH_CTXDMA_OFF     0x00001020U
#define NV_KEP_FB_KIND_CTXDMA_OFF      0x00001040U
#define NV_KEP_HANDLE_VRAM             0xf0000001U
#define NV_KEP_HANDLE_FB               0xfb000000U
/* gf119 ctxdma (dma-usergf119.c + dispnv50/wndw.c, chipset >= 0xd0): the
 * object's kind is its own low byte, and the handle is NV50_DISP_HANDLE_FB_CTX
 * (kind) = 0xfb000000 | kind. kind 0xfe is the generic Fermi-Volta block-linear
 * page kind mutter's live scanout uses.
 *
 * Page field (flags0 bit 6, GF119_DMA_V0_PAGE): LP (0) selects Kepler's 64 KiB
 * big-page physical addressing, which applies the big-page address swizzle
 * inside every 64 KiB page (UVM uvm_gpu_swizzle_phys / uvm_gpu.h
 * big_page.swizzling; run-105 fetch probes measured word-address bits 8..13
 * rotated right by 2). Stock 470/nouveau use LP because their VRAM BOs are
 * mapped through BAR1/VM page tables with the same big-page swizzle. This
 * driver's modeset VRAM is mapped through the identity BAR1 window and written
 * unswizzled (CPU physical / fb_dirty / CE physical), so the display fetch must
 * use small-page (SP, bit 6) addressing to match it; otherwise every scanout
 * is physically address-swizzled regardless of surface layout/kind. */
#define NV_KEP_FB_KIND                 0xfeU
#define NV_KEP_HANDLE_FB_KIND          0xfb0000feU
#define NV_KEP_DMA_FLAGS0_VRAM(kind)   ((((kind) & 0xffU) << 20) | 0x00000049U)
/* nouveau's zero-size non-VM default: PITCH kind (0), page SP (1<<6), VRAM RW. */
#define NV_KEP_DMA_FLAGS0_VRAM_SP      0x00000049U

/* Channel control/user windows inside the 0x600000 BAR0 block. */
#define NV_KEP_DISP_INST_PTR           0x00010010U   /* 0x610010 */
#define NV_KEP_CH_CTRL                 0x0010490U    /* 0x610490 + ctrl*0x10 */
#define NV_KEP_CH_USER                 0x00040000U   /* 0x640000 + user*0x1000 */
#define NV_KEP_CH_ASY                  0x00060000U   /* 0x660000 + user*0x1000 (asy/shadow) */
/* The ASY mirror of the head window sits 0x20000 above the ARM window
 * (nv50_head_state: hoff = (state == &head->asy) * 0x20000 + id * 0x300). */
#define NV_KEP_HEAD_ASY_OFFSET         0x00020000U
#define NV_KEP_SOR_CTRL(sor)           (0x001c000U + (sor) * 0x800U)  /* 0x61c000 */
#define NV_KEP_SOR_POWER(sor)          (0x001c004U + (sor) * 0x800U)  /* 0x61c004 */
#define NV_KEP_SOR_POWER2(sor)         (0x001c030U + (sor) * 0x800U)  /* 0x61c030 */
#define NV_KEP_SOR_CLOCK(sor)          (0x0012300U + (sor) * 0x800U)  /* 0x612300 */
/* gf119 DP link block, loff = nv50_sor_link = sor*0x800 (+0x80 when asy.link==2;
 * the 4-lane eDP uses link!=2 so the plain stride applies). dpctrl lane count is
 * bits 20:16 (gf119_sor_dp_links), drive is the gf119_sor_dp_drive dc register. */
#define NV_KEP_SOR_DPCTRL(sor)         (0x001c10cU + (sor) * 0x800U)  /* 0x61c10c */
#define NV_KEP_SOR_DRIVE(sor)          (0x001c118U + (sor) * 0x800U)  /* 0x61c118 */
/* g94_sor_dp_power: 0x61c130+loff bits 3:0 are the per-lane power mask (one bit
 * per physical lane, set for the lanes the link drives) and 0x61c034+soff bit
 * 31 is the sequencer handshake that commits it. Run-19 read 0x61d130 back as
 * 0x00400400 (no lane powered) at every site, b1-init included, while the
 * bound-healthy baseline holds 0x0040040f: the unbind powers the DP lanes down
 * and nothing in the commit re-powers them. */
#define NV_KEP_SOR_LANE(sor)           (0x001c130U + (sor) * 0x800U)  /* 0x61c130 */
#define NV_KEP_SOR_LANE_TRIG(sor)      (0x001c034U + (sor) * 0x800U)  /* 0x61c034 */
/* gf119_sor_dp_pattern: 0x61c110+loff holds one 5-bit field per lane byte
 * (mask 0x1f1f1f1f, lane i in byte i). 0x10 is the idle code and 1..3 are
 * TP1..TP3. Verified against 470 _nv018296rm, which read-modify-writes
 * 0x61c110 + sor*0x800 through exactly that per-byte 0x1f mask. */
#define NV_KEP_SOR_DP_PATTERN(sor)     (0x001c110U + (sor) * 0x800U)  /* 0x61c110 */
/* One SOR window by raw offset: the DP power/sequencer words (0x04..0x38) and
 * the transmit-status words (0x140/0x1b8/0x1e0) have no named helper here. */
#define NV_KEP_SOR_W(sor, off)         (0x001c000U + (sor) * 0x800U + (off))

/* gf119_disp_init parity registers (REA B9.1). kep_bar0 = BAR0 + 0x600000, so
 * BAR0 0x61xxxx/0x63xxxx map to kep 0x1xxxx/0x3xxxx. These are the EVO
 * capability copy, vbios-steal, interrupt-enable and underflow-mask steps B1
 * previously skipped. Head id comes from 0x612004 bits 0:3 bounded by the PFB
 * head count 0x022448 (gf119_head_cnt, read through a transient low-BAR0 map).
 * The SOR caps source 0x61c000+sor*0x800 is NV_KEP_SOR_CTRL above. */
#define NV_KEP_HEAD_MASK               0x00012004U   /* 0x612004, bits 0:3 */
#define NV_KEP_PFB_HEAD_CNT            0x00000448U   /* 0x022448 within a 0x22000 map */
#define NV_KEP_CRTC_CAPS_SRC(hoff)     (0x00016104U + (hoff))  /* 0x616104 */
#define NV_KEP_CRTC_CAPS_DST(hoff)     (0x000101b4U + (hoff))  /* 0x6101b4 */
#define NV_KEP_DAC_CAPS_SRC(i)         (0x0001a000U + (i) * 0x800U)  /* 0x61a000 */
#define NV_KEP_DAC_CAPS_DST(i)         (0x000101c0U + (i) * 0x800U)  /* 0x6101c0 */
#define NV_KEP_SOR_CAPS_DST(i)         (0x000301c4U + (i) * 0x800U)  /* 0x6301c4 */
#define NV_KEP_STEAL_CTRL              0x000100acU   /* 0x6100ac, bit 8 = vbios owns */
#define NV_KEP_STEAL_HANDSHAKE         0x000194e8U   /* 0x6194e8, bit0 req / bit1 done */
#define NV_KEP_INTR_MASK               0x00010090U   /* 0x610090 */
#define NV_KEP_INTR_ERR                0x000100a0U   /* 0x6100a0 */
#define NV_KEP_INTR_ENABLE             0x000100b0U   /* 0x6100b0 */
#define NV_KEP_UNDERFLOW(hoff)         (0x00016308U + (hoff))  /* 0x616308 */
/* 0x616310: head engine state (bit 0 toggles with the raster phase on a healthy
 * bound boot, so it is only ever logged, never used as a gate). */
#define NV_KEP_HEAD_STATE(head)        (0x00016310U + (head) * 0x800U)

/* EVO channel fault / interrupt state (gf119_disp_intr_error + gf119_disp_intr,
 * REA §B9.1). kep_bar0 = BAR0 + 0x600000, so BAR0 0x61xxxx -> kep 0x1xxxx.
 * Per-channel error block is 0x6101f0 + chid*12: {stat, data, code}. stat bits
 * 12:14 = fault type (nv50_disp_intr_error_type), bits 0:11 = mthd. 0x61009c is
 * the per-chid error-interrupt latch, 0x610088 the display interrupt status. */
#define NV_KEP_ERR_STAT(chid)          (0x000101f0U + (chid) * 12U)  /* 0x6101f0 */
#define NV_KEP_ERR_DATA(chid)          (0x000101f4U + (chid) * 12U)  /* 0x6101f4 */
#define NV_KEP_ERR_CODE(chid)          (0x000101f8U + (chid) * 12U)  /* 0x6101f8 */
#define NV_KEP_ERR_INTR                0x0001009cU   /* 0x61009c */
#define NV_KEP_INTR_STATUS             0x00010088U   /* 0x610088 */
#define NV_KEP_DISP_ACCESS             0x00010488U   /* 0x610488, bit0 cleared by 470 _nv017043rm */
#define NV_KEP_UEVENT_STATUS           0x0001008cU   /* 0x61008c */
#define NV_KEP_SUPER_INTR              0x000100acU   /* 0x6100ac */
#define NV_KEP_INTR_1                  0x00010024U   /* 0x610024, NV50_PDISPLAY_INTR_1 */
#define NV_KEP_CH_PUSH(ctrl)           (NV_KEP_CH_CTRL + (ctrl) * 0x10U + 0x04U)  /* 0x610494 */
#define NV_KEP_CH_PUSH_CTL(ctrl)       (NV_KEP_CH_CTRL + (ctrl) * 0x10U + 0x08U)  /* 0x610498 */
#define NV_KEP_CH_PUSH_CTL2(ctrl)      (NV_KEP_CH_CTRL + (ctrl) * 0x10U + 0x0cU)  /* 0x61049c */

/* gf119 super handshake + head timing-generator liveness (REA §B9.1, gf119.c
 * gf119_disp_super / gf119_disp_intr, nv50.c nv50_head_rgpos). 0x6100ac bits
 * 0:2 are the per-head super request (W1C); 0x6101d4 + head*0x800 is the
 * per-head super mask; 0x6101d0 bit 31 is the super tail ack. rgpos
 * 0x616340/0x616344 (+ head*0x800) report the head's vertical/horizontal line
 * counter: if they advance, that head's raster/timing generator is running and
 * vsync will fire; if frozen, the apply an interlocked UPDATE waits on can
 * never latch. The head mirror window (0x640000 + head*0x1000 + 0x400) is the
 * same offset scheme the pushbuffer uses (NV_KEP_CH_USER + NV_KEP_CORE_HEAD_BASE). */
#define NV_KEP_SUP_MASK(head)          (0x000101d4U + (head) * 0x800U)  /* 0x6101d4 */
#define NV_KEP_SUP_TAIL                0x000101d0U   /* 0x6101d0, bit 31 = ack */

/* Run-48 lever battery targets: the stable bound-healthy-vs-dark words the
 * commit never writes, from the full 0x610000:0x620000 diff (run-47 passes
 * vs tmp/healthy-full). 0x61943c is the supervisor word nouveau's remove path
 * clears and nothing restores (B9.0b); 0x619008/0x619500 are supervisor-window
 * words the 470 state readers (_nv040583rm/_nv040580rm) sample; the head
 * window gets a raw-offset helper for the sideband words. */
#define NV_KEP_SUP_619008              0x00019008U   /* 0x619008, healthy 0x0000000d */
#define NV_KEP_SUP_61943C              0x0001943cU   /* 0x61943c, healthy 0x03000000 */
#define NV_KEP_SUP_619500              0x00019500U   /* 0x619500, healthy 0x000000e8 */
#define NV_KEP_HEAD_W(head, off)       (0x00016000U + (head) * 0x800U + (off))
#define NV_KEP_RGPOS_V(head)           (0x00016340U + (head) * 0x800U)  /* 0x616340 */
#define NV_KEP_RGPOS_H(head)           (0x00016344U + (head) * 0x800U)  /* 0x616344 */

/* Per-head internal-DP block, stride 0x800 (head*0x800). gf119 writes these
 * only from nv50_disp_super_2_2_dp -> gf119_sor_dp_watermark/-_audio_sym, and
 * 470 has the same two writers (_nv037988rm: `and $0x3f,%edx` + `or $0x8000000`
 * at 0x616610+head*0x800; _nv037978rm: 0x616620/0x616624). Values are the DP
 * packetizer's audio symbol counts and the FIFO watermark. */
#define NV_KEP_DP_WATERMARK(head)      (0x00016610U + (head) * 0x800U)  /* 0x616610 */
#define NV_KEP_DP_AUDIO_H(head)        (0x00016620U + (head) * 0x800U)  /* 0x616620 */
#define NV_KEP_DP_AUDIO_V(head)        (0x00016624U + (head) * 0x800U)  /* 0x616624 */

/* Display-engine globals that neither nouveau nor 470 writes: their healthy
 * values come from the VBIOS init and survive a nouveau load, so they are
 * recorded data (evidence/kepler-470/display-state/healthy-run14.txt), not an
 * algorithm. The b1-init capture shows the unbind clears them. */
#define NV_KEP_GLOBAL_610058           0x00010058U   /* 0x610058, healthy 0x01000000 */
#define NV_KEP_GLOBAL_610074           0x00010074U   /* 0x610074, healthy 0x00000002 */
#define NV_KEP_GLOBAL_6101e0           0x000101e0U   /* 0x6101e0, healthy 0x00000200 */

/* The active head timing state the raster generator is actually using: the
 * four words nv50_head_state reads (0x610ae8..0x610b00, stride 0x540 per head),
 * {vblanke,hblanke},{vblanks,hblanks},{vtotal,htotal},{vsynce,hsynce}. If the
 * head mirror (pending) holds the pushed timing but these still hold the old
 * (or block-default) values, the interlocked apply has not latched. 0x612200 is
 * the gf119/gk104 RG clock divider (gf119_head_rgclk). */
#define NV_KEP_HEAD_ASY(head)          (0x00010ae8U + (head) * 0x540U)  /* 0x610ae8 */
#define NV_KEP_HEAD_RGCLK(head)        (0x00012200U + (head) * 0x800U)  /* 0x612200 */
/* Per-head pixel PLL (VPLL0..3). Base register read from this board's VBIOS
 * BIT 'C' PLL table (ver 0x40, parsed by rea-projects/scripts/vbios_pll.py):
 * VPLL0 = 0x00614140, stride 0x800. gf100_devinit_pll_set writes
 * reg+0x04 = (P<<16)|(N<<8)|M, reg+0x10 = fN<<16 and sets reg+0x0c bit 8.
 * Limits for this entry: refclk 27000 kHz, VCO 600..1200 MHz, input
 * 25..75 MHz, M 1..255, N 8..255, P 1..63. */
#define NV_KEP_VPLL(head)              (0x0014140U + (head) * 0x800U)  /* 0x614140 */

/* Core channel (class 0x917d) method offsets. */
#define NV_KEP_CORE_UPDATE             0x080U
#define NV_KEP_CORE_SOR_SET_CTRL(sor)  (0x200U + (sor) * 0x20U)
#define NV_KEP_CORE_HEAD_BASE(head)    (0x400U + (head) * 0x300U)
#define NV_KEP_HEAD_OR                 0x004U   /* HEAD_SET_CONTROL_OUTPUT_RESOURCE */
#define NV_KEP_HEAD_CONTROL            0x008U
#define NV_KEP_HEAD_OVERSCAN           0x010U
#define NV_KEP_HEAD_RASTER_SIZE        0x014U
#define NV_KEP_HEAD_RASTER_SYNC_END    0x018U
#define NV_KEP_HEAD_RASTER_BLANK_END   0x01cU
#define NV_KEP_HEAD_RASTER_BLANK_START 0x020U
#define NV_KEP_HEAD_RASTER_VBLANK2     0x024U
#define NV_KEP_HEAD_DEFAULT_BASE_COLOR 0x02cU
#define NV_KEP_HEAD_PCLK               0x050U
#define NV_KEP_HEAD_PCLK_CFG           0x054U
#define NV_KEP_HEAD_PCLK_MAX           0x058U
#define NV_KEP_HEAD_OFFSET             0x060U
#define NV_KEP_HEAD_SIZE               0x068U
#define NV_KEP_HEAD_STORAGE            0x06cU
#define NV_KEP_HEAD_PARAMS             0x070U
#define NV_KEP_HEAD_CTX_DMAS           0x074U
#define NV_KEP_HEAD_SCALER             0x094U
#define NV_KEP_HEAD_PROCAMP            0x098U
#define NV_KEP_HEAD_DITHER             0x0a0U   /* 917d: 0x4A0 (not 907d 0x490) */
#define NV_KEP_HEAD_CURSOR_CTRL        0x080U   /* HEAD_SET_CONTROL_CURSOR (0x480) */
#define NV_KEP_HEAD_PRESENT_CURSOR     0x07cU   /* HEAD_SET_PRESENT_CONTROL_CURSOR (0x47c) */
#define NV_KEP_HEAD_OFFSETS_CURSOR     0x084U   /* HEAD_SET_OFFSETS_CURSOR(0) (0x484) */
#define NV_KEP_HEAD_CTX_DMAS_CURSOR    0x08cU   /* HEAD_SET_CONTEXT_DMAS_CURSOR(0) (0x48c) */
/* CursorImm PIO channel (cl917a.h): per-user window at BAR0+0x640000+user*0x1000
 * (nv50_disp_chan_user).  gf119_disp_curs is ctrl/user 13 for head0, so the
 * window is BAR0+0x64d000: Free count at +0x08, UPDATE at +0x80 (INTERLOCK_WITH_CORE
 * bits 3:0), hotspot out at +0x84 (x bits 15:0, y bits 31:16).  Kepler B1 maps
 * kep_bar0 at bar0_phys+0x600000, so the head0 window is kep_bar0 + 0x4d000
 * (0x40000 + 13*0x1000); head N would be ctrl/user 13+N (NV_KEP_CURSOR_CHAN_*). */
#define NV_KEP_CURSOR_IMM_BASE         0x04d000U  /* kep_bar0-relative; abs 0x64d000 */
#define NV_KEP_CURSOR_IMM_STRIDE       0x1000U
#define NV_KEP_CURSOR_IMM_FREE         0x008U
#define NV_KEP_CURSOR_IMM_UPDATE       0x080U
#define NV_KEP_CURSOR_IMM_POINT_OUT    0x084U
#define NV_KEP_CURSOR_IMM_FREE_MIN     4U       /* curs507a_space: FREE_COUNT >= 4 */
#define NV_KEP_HEAD_DPCTRL(head)       (0x0016600U + (head) * 0x800U)  /* 0x616600 */
#define NV_KEP_HEAD_LUT_LO             0x048U   /* HEAD_SET_OUTPUT_LUT_LO (0x448) */
#define NV_KEP_HEAD_LUT_HI             0x04cU   /* HEAD_SET_OUTPUT_LUT_HI (0x44c) */
#define NV_KEP_HEAD_LUT_DMA            0x05cU   /* HEAD_SET_CONTEXT_DMA_LUT (0x45c) */
/* head907d_olut: two 1025-entry output LUT buffers in VRAM (8 bytes per entry:
 * 16-bit R/G/B at +0/+2/+4, 2 bytes pad).  Each entry is 14-bit RGB plus the
 * 0x6000 unity-range bias, and one extra replicated entry terminates the
 * INTERPOLATE range.  The buffers are 256-byte aligned so ORIGIN=addr>>8. */
#define NV_KEP_LUT_BUFFER_STRIDE       0x2100U
#define NV_KEP_LUT_TOTAL_BYTES         (2U * NV_KEP_LUT_BUFFER_STRIDE)
#define NV_KEP_LUT_ENTRY_BYTES         8U
#define NV_KEP_LUT_UNITY_BIAS          0x6000U
#define NV_KEP_LUT_LO_ENABLE           (1U << 31)
#define NV_KEP_LUT_MODE_1025           (4U << 24) /* INTERPOLATE_1025_UNITY_RANGE */
#define NV_KEP_LUT_MODE_257            (7U << 24) /* INTERPOLATE_257_UNITY_RANGE */
/* head917d CRC notifier: cl907d.h has SET_CRC_CONTROL(a) = 0x430 + a*0x300 and
 * SET_CONTEXT_DMA_CRC(a) = 0x438 + a*0x300, i.e. plain head-window offsets
 * (core917d.c binds .crc = &crc907d, and cl917d.h carries no CRC map, so the
 * 907D map is the right one for this class). The notifier is a VRAM ring of
 * 255 16-byte entries behind a 2-word header; the head fills entries while CRC
 * is enabled, which is what makes a repaint observable from userspace. */
#define NV_KEP_HEAD_CRC_CONTROL        0x030U   /* SET_CRC_CONTROL (0x430) */
#define NV_KEP_HEAD_CRC_DMA            0x038U  /* SET_CONTEXT_DMA_CRC 0x438 */
#define NV_KEP_CRC_NOTIFIER_SIZE       0x00001000U
#define NV_KEP_CRC_ENTRIES             255U  /* 2 header words + 255*16 = 4088 B */
#define NV_KEP_CRC_CTXDMA_OFF          0x00001060U
#define NV_KEP_HANDLE_CRC              0xfc000000U
/* Core-channel completion notifier (cl507d.h/cl917d.h): SET_CONTEXT_DMA_NOTIFIER
 * (0x088) binds the sync dmaobj, SET_NOTIFIER_CONTROL (0x084) enables NOTIFY
 * (bit 31) at OFFSET (bits 11:2), and NV_DISP_CORE_NOTIFIER_1 COMPLETION_0.DONE
 * (word 0 bit 0) is written when the channel completes UPDATE.  A dedicated
 * 4 KiB VRAM allocation holds NV_KEP_SYNC_SLOTS separate 0x80-byte notifiers;
 * each submission clears and waits on a free slot, so a fresh DONE can never
 * come from an earlier update. */
#define NV_KEP_CORE_SET_NOTIFIER_CONTROL 0x084U
#define NV_KEP_CORE_SET_CONTEXT_DMA_NOTIFIER 0x088U
#define NV_KEP_CORE_NOTIFIER_NOTIFY     0x80000000U
#define NV_KEP_CORE_NOTIFIER_DONE       0x00000001U
#define NV_KEP_SYNC_NOTIFIER_SIZE      0x00001000U
#define NV_KEP_SYNC_SLOT_STRIDE        0x00000080U  /* >= NV_DISP_CORE_NOTIFIER_1 (0x54) */
#define NV_KEP_SYNC_SLOTS              32U
#define NV_KEP_SYNC_CTXDMA_OFF         0x00001080U
#define NV_KEP_HANDLE_SYNC             0xf0000000U
#define NV_KEP_HEAD_VP_POINT_IN        0x0b0U
#define NV_KEP_HEAD_VP_SIZE_IN         0x0b8U
#define NV_KEP_HEAD_VP_SIZE_OUT        0x0c0U
#define NV_KEP_HEAD_VP_OUT_MIN         0x0c4U
#define NV_KEP_HEAD_VP_OUT_MAX         0x0c8U
#define NV_KEP_HEAD_BASE_BOUNDS        0x0d0U

/* Base channel (class 0x917c) method offsets. */
#define NV_KEP_BASE_UPDATE             0x080U
#define NV_KEP_BASE_PRESENT_CONTROL    0x084U
#define NV_KEP_BASE_CTX_DMAS           0x0c0U   /* SET_CONTEXT_DMAS_ISO(0) */
#define NV_KEP_BASE_OUTPUT_LUT_LO      0x0e8U   /* SET_OUTPUT_LUT_LO */
#define NV_KEP_BASE_OUTPUT_LUT_CORE    0x40000000U /* ENABLE_USE_CORE_LUT */
#define NV_KEP_BASE_SURF_OFFSET0       0x400U
#define NV_KEP_BASE_SURF_OFFSET1       0x404U
#define NV_KEP_BASE_SURF_SIZE          0x408U
#define NV_KEP_BASE_SURF_STORAGE       0x40cU
#define NV_KEP_BASE_SURF_PARAMS        0x410U

/* Keystone register values (REA B9.1.2/B9.1.6, live decode). */
#define NV_KEP_HEAD_CONTROL_VAL        0x31ec6000U
#define NV_KEP_BASE_BOUNDS_LUT         0x00020000U  /* BASE_LUT = USAGE_1025 */
/* 470-exact cursor control words (REA B9.1 _nv002246kms):
 * ENABLE(31) | COMPOSITION(29:28) | SIZE(27:26) | FORMAT(25:24) | HOTSPOT.
 * FORMAT A8R8G8B8 = 1<<24 = 0x01000000.  SIZE W32/64/128 = 0/1/2 << 26.
 * COMPOSITION ALPHA_BLEND=0, PREMULT_ALPHA_BLEND=1<<28 = 0x10000000.
 * NULL descriptor -> 0x01000000 (disabled, format set, W32).
 * Valid 32/64/128 -> 0x81/0x85/0x89000000 (enabled). */
#define NV_KEP_CURSOR_FMT_A8R8G8B8     (1U << 24)
#define NV_KEP_CURSOR_SIZE_W32         (0U << 26)
#define NV_KEP_CURSOR_SIZE_W64         (1U << 26)
#define NV_KEP_CURSOR_SIZE_W128        (2U << 26)
#define NV_KEP_CURSOR_ENABLE           (1U << 31)
#define NV_KEP_CURSOR_COMPOSITION_PREMULT (1U << 28)
#define NV_KEP_CURSOR_CTRL_NULL        (NV_KEP_CURSOR_FMT_A8R8G8B8 | NV_KEP_CURSOR_SIZE_W32)
#define NV_KEP_SOR_CLOCK_MASK          0x007c0f4fU  /* clksor 22:18, div2 11:8, div1 3:0, bit 6 */
#define NV_KEP_PROCAMP_VAL             0x00040000U
#define NV_KEP_PCLK_CFG_CUSTOM         0x00200000U
#define NV_KEP_PRESENT_NON_TEARING     0x00000010U  /* NON_TEARING, interval 1 */
#define NV_KEP_PRESENT_IMMEDIATE       0x00000100U  /* IMMEDIATE, interval 0 */
/* base507c_image_clr parks the window with BEGIN_MODE=NON_TEARING and
 * MIN_PRESENT_INTERVAL=0 before clearing SET_CONTEXT_DMA_ISO, so the interlocked
 * UPDATE sees a quiescent present state instead of the enable's interval. */
#define NV_KEP_PRESENT_NON_TEARING_I0  0x00000000U
#define NV_KEP_OR_DEPTH_BPP_24_444     0x00000005U
#define NV_KEP_BASE_FORMAT_A8R8G8B8    0x000000cfU
#define NV_KEP_BASE_FORMAT_A2B10G10R10 0x000000d1U
#define NV_KEP_BASE_FORMAT_A8B8G8R8    0x000000d5U
#define NV_KEP_BASE_FORMAT_R5G6B5      0x000000e8U
#define NV_KEP_FORMAT_MOD_LINEAR       0x0000000000000000ULL
#define NV_KEP_FORMAT_MOD_INVALID      0x00ffffffffffffffULL

/* NV50VAIO_CHANNELDMA_ALLOCATION_PARAMETERS (40 bytes, REA RmAllocEvoChannel). */
struct nvdisp_dma_ch_alloc_params {
	u32 channel_instance;
	u32 h_object_buffer;
	u32 h_object_notify;
	u32 offset;
	u64 p_control;
	u32 flags;
	u32 initial_get_put_offset;
	u32 h_object_error;
	u32 pad;
};

/* NV50VAIO_CHANNELPIO_ALLOCATION_PARAMETERS (16 bytes, REA nvAllocCursorEvo). */
struct nvdisp_pio_ch_alloc_params {
	u32 channel_instance;
	u32 h_object_notify;
	u64 p_control;
};

/* Exact rm_kernel_rmapi_op command wrappers (580.178.04 `rm_kernel_rmapi_op`:
 * op=0x15 carries 48-byte NVOS64_PARAMETERS with `status` at +0x28). */
struct nv_rm_op_alloc_cmd {
	u32 op;
	u32 pad;
	u32 h_root;
	u32 h_parent;
	u32 h_new;
	u32 h_class;
	u64 p_alloc_params;
	u64 p_rights_requested;
	u32 params_size;
	u32 flags;
	u32 status;
	u32 pad2;
};

struct nv_rm_op_control_cmd {
	u32 op;
	u32 pad;
	u32 h_client;
	u32 h_object;
	u32 cmd;
	u32 flags;
	u64 params;
	u32 params_size;
	u32 status;
};

struct nv_rm_op_dup_cmd {
	u32 op;
	u32 pad;
	u32 h_client;
	u32 h_parent;
	u32 h_object;
	u32 h_client_src;
	u32 h_object_src;
	u32 flags;
	u32 status;
	u32 pad2;
};

/* Exact NV0073 parameter structs matching 580.178.04 control_table.rs. */
struct nv0073_get_num_heads_params {
	u32 sub_device_instance;
	u32 flags;
	u32 num_heads;
};

struct nv0073_get_supported_params {
	u32 sub_device_instance;
	u32 display_mask;
	u32 display_mask_ddc;
};

/* NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_PARAMS (0x00730108, 16 bytes, REA nvRmGetConnectedDpys). */
struct nv0073_get_connect_state_params {
	u32 sub_device_instance;
	u32 flags;
	u32 display_mask;
	u32 retry_time_ms;
};

struct nv0073_specific_get_type_params {
	u32 sub_device_instance;
	u32 display_id;
	u32 display_type;
};

struct nv0073_specific_get_edid_v2_params {
	u32 sub_device_instance;
	u32 display_id;
	u32 buffer_size;
	u32 flags;
	u8  edid_buffer[NV_RS_KMS_EDID_MAX_BYTES];
};

/* NV0073_CTRL_SPECIFIC_GET_CONNECTOR_DATA_PARAMS (0x00730250, 72 bytes, REA nvRmAllocDisplays). */
struct nv0073_connector_entry {
	u32 index;
	u32 type;
	u32 location;
};

struct nv0073_specific_get_connector_data_params {
	u32 sub_device_instance;
	u32 display_id;
	u32 flags;
	u32 ddc_partners;
	u32 count;
	struct nv0073_connector_entry data[4];
	u32 platform;
};

struct nv0073_dfp_get_info_params {
	u32 sub_device_instance;
	u32 display_id;
	u32 flags;
	u32 flags2;
};

/* Valid 128-byte VESA EDID 1.4 block for virtual/headless display testing (1920x1080@60).
 * virtual_edid_hex replaces it at load time when a real panel has to be driven. */
#define NV_RS_VIRTUAL_EDID_BYTES 128
#define NV_RS_VIRTUAL_EDID_HEX_LEN (NV_RS_VIRTUAL_EDID_BYTES * 2)

static u8 nv_rs_virtual_edid[NV_RS_VIRTUAL_EDID_BYTES] = {
#include "virtual_edid.inc"
};

/*
 * Parses virtual_edid_hex into nv_rs_virtual_edid. Only one complete,
 * self-consistent block is accepted: get_edid serves exactly 128 bytes and
 * drm_edid_read_custom aborts the whole read when the block claims an
 * extension, which would silently fall back to the 1920x1080 no-EDID modes.
 */
static int nv_rs_virtual_edid_parse(const char *hex)
{
	u8 *edid = nv_rs_virtual_edid;
	u32 sum = 0;
	u32 i;

	if (strlen(hex) != NV_RS_VIRTUAL_EDID_HEX_LEN)
		return -EINVAL;
	if (hex2bin(edid, hex, NV_RS_VIRTUAL_EDID_BYTES) != 0)
		return -EINVAL;
	if (edid[0] != 0x00 ||
	    edid[1] != 0xff || edid[2] != 0xff || edid[3] != 0xff ||
	    edid[4] != 0xff || edid[5] != 0xff || edid[6] != 0xff ||
	    edid[7] != 0x00)
		return -EINVAL;
	if (edid[126] != 0)
		return -EINVAL;
	for (i = 0; i < NV_RS_VIRTUAL_EDID_BYTES; i++)
		sum += edid[i];
	return (sum & 0xffU) ? -EINVAL : 0;
}

struct nv_rs_kms_mem_entry {
	struct list_head link;
	struct nv_rs_kms_memory mem;
	u64 export_token;
	u32 fb_slot;
	u8 scanout_vram_valid;
	u32 unconfirmed_ctxdma_handle;
	struct sg_table *sysmem_dma_sgt;
	struct device *sysmem_dma_dev;
	bool exported;
	/* Off its device's mem_list (kms_disown_memory): only its host backing is left, freed by
	 * kms_free_memory() without a device. Under nv_rs_kms_lock. */
	bool disowned;
	/* Video memory whose VRAM token could not be handed back while display DMA
	 * was unconfirmed. The entry stays on the module-wide Kepler retention list
	 * until a later B1 initialization confirms the channels stopped. */
	bool vram_retained;
	u32 retained_gpu;
	/* Set while a Kepler B1 head may still fetch this video-memory buffer:
	 * from submission until a confirmed flip replaces it or a confirmed
	 * disable stops every head. Unreferenced buffers may free immediately. */
	atomic_t kep_hw_ref;
	/* Disowned with a scanout DMA mapping whose RM free was not confirmed: the mapping and its pages have
	 * two owners, the device's retained-memory list (then its retained session) for the RM side and the
	 * DRM consumer for the pages. `rm_pending` holds until the client's free is confirmed
	 * (kms_release_retained_mem_list), `consumer_held` until the consumer's final kms_free_memory(); the
	 * one that clears the last of them frees the backing. `link` is the RM side's then. Under
	 * nv_rs_kms_disowned_lock. */
	bool dma_unconfirmed;
	bool rm_pending;
	bool consumer_held;
	/* Filled only when this module unloads with the entry still retained (kms_park_retained_mem_list):
	 * the core module then owns the backing and the entry's allocation, and frees both. */
	struct nv_rs_modeset_sysmem_park park;
	/* Intrusive zero-allocation deferred BAR1 ref release (under kms_deferred_put_lock). */
	struct list_head bar1_put_link;
	struct nv_rs_kms_device *bar1_put_dev;
	unsigned int bar1_deferred_puts;
	bool bar1_put_queued;
	u32 quarantine_gpu_id;
	u32 quarantine_h_client;
};

static DEFINE_SPINLOCK(nv_rs_kms_disowned_lock);

#define NV_SEMSURF_CMD_REF_MEMORY        0x00da0001U
#define NV_SEMSURF_CMD_REGISTER_WAITER   0x00da0003U
#define NV_SEMSURF_CMD_SET_VALUE         0x00da0004U
#define NV_SEMSURF_CMD_UNREGISTER_WAITER 0x00da0005U
#define NV_RM_STATUS_ALREADY_SIGNALLED   0x0000007bU

/* Exact NVOS10_EVENT_KERNEL_CALLBACK_EX layout read by nvidia_rs.ko's
 * read_kernel_callback_ex() (rmapi_memory.rs) and dispatched by ga10x_events.rs. */
struct nv_rs_rm_kernel_cb_ex {
	void (*func)(void *arg, void *data, u32 h_event, u32 data_val, u32 status);
	void *arg;
};

struct nv_rs_kms_semsurf_waiter {
	struct list_head link;
	struct nv_rs_kms_semsurf *ss;
	struct nv_rs_rm_kernel_cb_ex kcb;
	refcount_t refs;
	unsigned long id;
	u64 index;
	u64 wait_value;
	u64 post;
	nv_rs_kms_semsurf_cb_t cb;
	void *ctx;
	bool armed;
	bool rm_backed;
};

static atomic_long_t nv_rs_kms_waiter_id_gen = ATOMIC_LONG_INIT(0);

struct nv_rs_kms_semsurf {
	spinlock_t lock;
	u64 *values;
	u64 count;
	u32 rm_client;
	u32 rm_semsurf_handle;
	u32 rm_sem_mem_handle;
	u32 rm_max_mem_handle;
	struct list_head waiters;
	struct nv_rs_kms_semsurf_waiter *last_advance;
};

struct nv_rs_modeset_file;

struct nv_rs_vblank_waiter {
	struct list_head link;
	struct nv_rs_modeset_file *owner_file;
	u32 owner_device_handle;
	struct file *ev_filp;
	u64 arm_seq;
	bool is_hw;
};

/* Bitmask of pending per-head audio teardown controls retained across retries. */
#define NV_KMS_AUDIO_CLEANUP_ELD        (1U << 0)
#define NV_KMS_AUDIO_CLEANUP_MUTE       (1U << 1)
#define NV_KMS_AUDIO_CLEANUP_DP_DISABLE (1U << 2)

struct nv_rs_kms_head_state {
	struct nv_rs_kms_device *dev;
	u32 head;
	u8  active;
	atomic_t vblank_enabled;
	atomic_t hw_vblank_seen;
	u32 dpy_id;
	u32 vblank_seq;
	u64 virt_vblank_seq;	/* 64-bit semaphore count on virtual heads */
	u64 sem_hw_seq;		/* last hw_vblank_seq processed for semaphore controls */
	u32 flip_seq;
	u32 lut_seq;
	u32 cursor_surface_handle;
	s32 cursor_x;
	s32 cursor_y;
	s32 layer_x;
	s32 layer_y;
	int vblank_irq_slot;
	bool vblank_irq_armed;	/* the GPU raises this head's vblank IRQ; a slot alone does not say so */
	struct delayed_work vblank_work;
	/* Platform heads only. Both fields are protected by vblank_work_lock. */
	struct hrtimer virtual_timer;
	u64 virtual_deadline_ns;
	u64 virtual_period_ns;
	/* Nonzero when an older NVKMS one-shot precedes the next DRM frame. */
	u64 virtual_next_frame_ns;
	struct list_head vblank_waiters;
	atomic_t vblank_waiters_count;
	atomic64_t hw_vblank_seq;
	spinlock_t vblank_work_lock;
	struct mutex vblank_deliver_lock;
	struct nv_rs_kms_mode_timings mode;
	/* Last programmed hardware display state so page flips skip full modeset/link training. */
	bool hw_active;
	u32  hw_dpy_id;
	u32  hw_sor; /* NVDISP_SOR_NONE: another head has taken the SOR this head had */
	u32  hw_sor_proto;
	u64  hw_cursor_handle_id;
	u32  hw_cursor_w;
	u32  hw_fb_format;
	bool hw_10bpc; /* Actual programmed output depth after kms_validate_output_bpc_locked */
	/* The last window update sent turned the window off. False = it may hold a surface, also one from
	 * before this driver. */
	bool hw_win_off;
	bool hw_win_off_unconfirmed; /* sent, but not seen to take effect: the window may still show the old surface */
	struct nv_rs_kms_mode_timings hw_mode;
	/* Per-head DP 1.4a DSC state (stored in head_state to keep kernel stack tiny). */
	bool hw_detach_pending;          /* Core disable timed out; force quiesce + full modeset */
	bool hw_disable_cleanup_pending; /* Core detach confirmed; retry DSC teardown + DPMS off only */
	u32  hw_pending_cleanup_dpy_mask;/* Attempted displays needing DSC teardown retry */
	bool hw_dsc_enabled;
	struct nv_rs_dp_dsc_plan hw_dsc_plan;
	struct nv_rs_dp_dsc_plan pending_dsc_plan;
	/* Per-head NVDisplay CRC32 DMA notifier (clc37dcrcnotif.h / nvkms-dma.c). */
	struct nv_rs_modeset_dma_buf crc_notifier_buf;
	u32 crc_notifier_ctxdma;
	bool crc_notifier_ready;
	bool crc_stop_pending;	/* a CRC stop update did not latch; capture may still be armed */
	/* Per-head HDMI/DP HDA audio ELD state (nvkms-hdmi.c). */
	bool hw_audio_active;
	u32  hw_audio_dpy_id;
	u32  hw_audio_conn_type;
	u8   hw_audio_eld[NV_RS_KMS_ELD_MAX_BYTES];
	u8   hw_audio_eld_len;
	u8   hw_audio_max_freq;
	u32  hw_audio_cleanup_mask;
	u32  hw_audio_cleanup_dpy_id;
	u32  hw_audio_cleanup_conn_type;
};

/* Unconfirmed display session resources and unquiesced DSC cleanup bits
 * retained when root RM FREE fails at final close, so neither channel DMA
 * buffers nor sink DSC teardown run until RM confirms teardown of h_client. */
struct nv_rs_kms_retained_session {
	struct list_head link;
	struct list_head retiring_link;
	bool retiring;
	/* Kepler B1 head teardown was not confirmed; the root client must stay
	 * alive until a later quarantine check confirms the channels stopped. */
	bool kep_unquiesced;
	u64 seq;
	u32 gpu_id;
	u32 h_client;
	u32 unquiesced_sink_mask;
	u32 unquiesced_fec_mask;
	u32 unquiesced_fec_ready_mask;
	struct nv_rs_modeset_dma_buf core_pb;
	struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
	struct nv_rs_modeset_dma_buf crc_notifier_buf[NV_RS_KMS_MAX_HEADS];
	struct list_head retained_mem_list;
};

/* Kepler B1 uses two display DMA channels (Core ctrl 0, Base ctrl 1).  A
 * channel becomes B1-owned on its first programming write, so an init failure
 * or timeout can stop exactly the channels that may be running. */
#define NV_KEP_CHAN_CORE	(1U << 0)
#define NV_KEP_CHAN_BASE	(1U << 1)
#define NV_KEP_CURSOR_CHAN_CTRL	13U
#define NV_KEP_CURSOR_CHAN_USER	13U
#define NV_KEP_CHAN_CURSOR	(1U << NV_KEP_CURSOR_CHAN_CTRL)

/* Resources held by B1's display channels until the channels are confirmed
 * stopped.  Normal teardown releases them immediately; a channel-stop timeout
 * moves the record here, where it stays until a retry on the next Kepler
 * initialization (or module exit) confirms the stop. */
struct nv_rs_kms_kepler_quarantine {
	struct list_head link;
	u32 gpu_id;
	u32 chan_touched;
	bool bus_master_on;
	void __iomem *bar0;
	void __iomem *aux;
	u64 inst_token;
	void __iomem *inst;
	u64 crc_token;
	void __iomem *crc_va;
	u64 sync_token;
	void __iomem *sync_va;
	u64 lut_token;
	void __iomem *lut_va;
	struct nv_rs_modeset_dma_buf core_pb;
	struct nv_rs_modeset_dma_buf base_pb[NV_RS_KMS_MAX_HEADS];
};

struct nv_rs_kms_device {
	struct list_head link;
	struct list_head closing_link;
	u32 refcount;
	u32 gpu_id;
	u32 h_client;
	bool perm_rm_inst_latched;
	u32 perm_rm_inst;
	bool rm_open;
	/* The removal of the GPU instance this device was opened on has begun: set by kms_set_gpu_removing for a listed
	 * device, or when the device is listed after a removal that began during its creation (kms_open_device,
	 * nv_rs_kms_creating). Never cleared: a probe that brings the GPU back gets a new device. Under nv_rs_kms_lock. */
	bool removing;
	bool is_placeholder;
	bool rm_disp_ready;
	bool hw_channels_ready;
	/* The core channel object exists, whether or not its initialization
	 * batch completed.  Teardown must free it either way: leaving it to the
	 * client cascade is exactly what wedged the display engine. */
	bool core_ch_ready;
	bool has_physical_connectors;
	u32 dp_dpy_mask;                 /* DP/eDP displayIds from the last connector probe */
	u32 edp_dpy_mask;                /* eDP displayIds from the last connector probe */
	u32 dp_link_down_mask;           /* DP/eDP displayIds powered down by DPMS (nv_rs_dp_sink_lock) */
	u32 hdmi_dpy_mask;               /* HDMI displayIds from the last connector probe */
	u32 hdmi_pending_disable_mask;   /* HDMI displayIds with unconfirmed rollback SET_HDMI_ENABLE(0) */
	bool connector_probe_ok;
	bool dp_manual_enabled;
	bool dp_uhbr_capable;
	/* Per-display sink caps. Refreshed on probe and hotplug; atomic_check
	 * and link training read this and do not issue AUX. */
	struct nv_rs_kms_dp_sink dp_sink[32];
	struct nv_rs_kms_hdmi_sink hdmi_sink[32];
	/* Observation generation from the connection sample. A later sample
	 * bumps this under conn_probe_lock; a store with an older gen is dropped.
	 * hdmi_sink_gen records the generation stored into hdmi_sink[idx]. */
	u32 dp_sink_gen[32];
	u32 hdmi_sink_gen[32];
	struct nv_rs_kms_gpu_caps caps;
	bool notify_ready;
	void __iomem *disp_bar0;
	/* BAR0 window over the NVDISP front end (0x610000..0x640000).  Diagnostic
	 * mapping: the FE registers show whether the raster and the push-buffer
	 * client are still armed when we hand the engine back.  At teardown,
	 * FE_PBCLIENT (0x10010/0x10014) stays live through detach_pushbuf and
	 * RmFree, then is saved (SD-98) and cleared before pushbuffer DMA is freed. */
	void __iomem *disp_fe;
	struct nv_rs_modeset_dma_buf core_pb;
	u32 core_put;
	struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
	u32 win_put[NV_RS_KMS_MAX_HEADS];
	bool win_ready[NV_RS_KMS_MAX_HEADS];
	bool cursor_ready[NV_RS_KMS_MAX_HEADS];
	u32 num_heads;
	u32 boot_display_mask;
	/* Captured before the first KMS client. Zero means no unique DP owner. */
	u32 ca_boot_dpy, ca_boot_head, ca_boot_sor;
	u32 dsc_teardown_sink_mask;      /* displayId bits needing DPCD 0x00160 = 0 */
	u32 dsc_teardown_fec_mask;       /* displayId bits needing DP_CONFIGURE_FEC(false) */
	u32 dsc_teardown_fec_ready_mask; /* displayId bits needing DPCD 0x00120 = 0 */
	u32 dsc_teardown_sleep_mask;     /* displayId bits needing post-teardown D3/eDP sleep restore */
	u32 dsc_disconnected_mask;       /* displayId bits confirmed disconnected by probe */
	u64 dsc_teardown_gen;            /* bumped under nv_rs_kms_lock on cleanup/reuse */
	struct mutex conn_probe_lock;    /* serializes RM GET_CONNECT_STATE sample + publish */
	struct nv_rs_kms_retained_session *session_retention;
	/* Intrusive zero-allocation deferred BAR1 ref release (under kms_deferred_put_lock). */
	struct list_head bar1_put_link;
	unsigned int bar1_deferred_puts;
	bool bar1_put_queued;
	int hotplug_irq_slot;
	struct work_struct hotplug_work;
	atomic_t hotplug_dpy_mask;       /* plug mask not yet taken by hotplug_work */
	atomic_t dp_unplug_seq[32];      /* per-displayId unplug sequence bumped on unplug IRQs */
	struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
	/* Kepler (class 0x9170) pre-GSP EVO restore-from-snapshot (REA §B9.1). */
	bool kep_b1_ready;
	/* Set only after every submitted Kepler head has a confirmed disable. Scanout
	 * VRAM and DRM framebuffer ownership stay retained until this is true. */
	bool kep_quiesce_confirmed;
	/* B1 was torn down for system sleep; the resume callback re-runs B1 init
	 * before DRM's hotplug commit can program the head. */
	bool kep_suspend_restore;
	bool kep_bus_master_on; /* B1 turned on PCI bus master; fini must turn it back off. */
	void __iomem *kep_bar0;
	u64 kep_inst_vram;
	u64 kep_inst_token;
	void __iomem *kep_inst;
	u64 kep_ram_user_last;
	u32 kep_fb_kind;
	u64 kep_crc_vram;
	u64 kep_crc_token;
	void __iomem *kep_crc_va;
	bool kep_crc_ready;
	/* Dedicated completion notifier for B1 UPDATE submissions (NV_DISP_CORE_NOTIFIER_1 at offset 0). */
	u64 kep_sync_token;
	void __iomem *kep_sync_va;
	bool kep_sync_ready;
	u32 kep_sync_busy;
	/* Kepler output LUT VRAM (two buffers) and the last programmed table. */
	u64 kep_lut_token;
	u64 kep_lut_vram;
	void __iomem *kep_lut_va;
	bool kep_lut_ready;
	bool kep_lut_loaded;
	bool kep_lut_active;
	u8 kep_lut_buffer;
	u8 kep_lut_active_buffer;
	bool kep_lut_pending;
	const void *kep_lut_cur;
	u32 kep_lut_size;
	u32 kep_lut_lo;
	u32 kep_lut_origin;
	void __iomem *kep_aux;
	bool kep_dpcd_done;
	bool kep_dp_ch_valid;
	u32 kep_dp_ch;
	bool kep_dp_trained;
	u32 kep_sor;
	u32 kep_resume_sor;
	u32 kep_resume_sor_head;
	u32 kep_resume_sor_proto;
	u32 kep_resume_sor_clock;
	bool kep_resume_sor_valid;
	u32 kep_sor_head;
	u32 kep_sor_proto;
	u32 kep_sor_clock;
	struct nv_rs_modeset_dma_buf kep_core_pb;
	u32 kep_core_put;
	struct nv_rs_modeset_dma_buf kep_base_pb[NV_RS_KMS_MAX_HEADS];
	u32 kep_base_put[NV_RS_KMS_MAX_HEADS];
	/* Submitted is set once both batches for a head are kicked and stays
	 * set until a disable is confirmed; done is the confirmed-active state. */
	bool kep_head_submitted[NV_RS_KMS_MAX_HEADS];
	bool kep_head_done[NV_RS_KMS_MAX_HEADS];
	bool kep_head_logged[NV_RS_KMS_MAX_HEADS];
	struct nv_rs_kms_mem_entry *kep_active_primary[NV_RS_KMS_MAX_HEADS];
	struct nv_rs_kms_mem_entry *kep_active_cursor[NV_RS_KMS_MAX_HEADS];
	/* Last SOR/timing state B1 brought up; page flips and cursor moves keep
	 * the live link instead of re-running SOR power/route every commit. */
	bool kep_b1_mode_valid;
	struct nv_rs_kms_mode_timings kep_b1_mode;
	u32 kep_b1_mode_sor;
	u32 kep_b1_mode_sor_head;
	u32 kep_b1_mode_sor_proto;
	u32 kep_b1_mode_sor_clock;
	u32 kep_b1_mode_or;
	u32 kep_b1_mode_out_w;
	u32 kep_b1_mode_out_h;
	/* Last committed B1 head/base/cursor state for incremental flips/moves. */
	bool kep_b1_commit_valid;
	bool kep_b1_cached_tearing;
	u32 kep_b1_cached_or;
	u32 kep_b1_cached_ctrl;
	u32 kep_b1_cached_crop_xy;
	u32 kep_b1_cached_crop_wh;
	u32 kep_b1_cached_core_storage;
	u32 kep_b1_cached_base_bounds;
	u32 kep_b1_cached_fb_off;
	u32 kep_b1_cached_storage;
	u32 kep_b1_cached_param;
	u32 kep_b1_cached_handle;
	u32 kep_b1_cached_cursor_ctrl;
	u32 kep_b1_cached_cursor_off;
	u32 kep_b1_cached_cursor_ctxdma;
	/* Last cursor Core state logged with kep_cursor_log=1. */
	bool kep_cursor_log_valid;
	u32 kep_cursor_log_ctrl;
	u32 kep_cursor_log_off;
	u32 kep_cursor_log_ctxdma;
	/* A disable batch for this head is queued but not yet confirmed. While
	 * set, further disable submissions must not append another batch onto a
	 * channel that has not drained the first one; a retry instead checks
	 * whether the queued batch has completed via its notifier slot. */
	bool kep_head_disable_pending[NV_RS_KMS_MAX_HEADS];
	u32 kep_head_disable_sync_off[NV_RS_KMS_MAX_HEADS];
	u32 kep_chan_touched;
	struct nv_rs_kms_kepler_quarantine *kep_q_slot;
	bool kep_commit_warned;
	struct list_head mem_list;
	spinlock_t retained_mem_lock;
	struct list_head retained_mem_list;
	/* nv_rs_kms_vblank_sem.dev_link, under nv_rs_kms_lock */
	struct list_head vblank_sem_list;
	atomic_t vblank_sem_count;
	struct nv_rs_modeset_dma_buf notify_pb;
	u32 notify_slot; /* the 16-byte notifier of the next synchronous core update (kms_core_update_sync) */
	u64 bar1_revoke_epoch;
	u64 bar1_restore_pass;
	struct nv_rs_kms_mem_entry *bar1_restore_next;
	bool bar1_restore_done;
	bool bar1_restore_retry_needed;
	struct ida fb_slot_ida;
	struct mutex scanout_bind_lock;
	bool bar1_quiesced;
	/* Serializes hardware head commits per GPU so a slow commit / Core wait
	 * on one GPU never blocks global nv_rs_kms_lock or other GPUs (#1650).
	 * Lock order: nv_rs_kms_open_lock -> dev->commit_lock -> nv_rs_kms_lock. */
	struct mutex commit_lock;
	/* One per displayId bit (kms_dp_aux_mutex), held across a whole AUX sequence of that output: capability
	 * refresh, link training with its DSC/FEC enable, DSC/FEC teardown, EDID read. Never two at once.
	 * Lock order: nv_rs_kms_open_lock -> commit_lock -> dp_aux_lock -> conn_probe_lock ->
	 * nv_rs_kms_lock -> nv_rs_dp_sink_lock. Training can hold it for over a second, so no IRQ thread takes it.
	 * stock divergence SD-44: stock holds one nvkms_lock for all outputs. */
	struct mutex dp_aux_lock[32];
};

static DEFINE_MUTEX(nv_rs_kms_open_lock);
static DEFINE_MUTEX(nv_rs_kms_lock);
/* Sink slots are read from kms_validate_mode(), which already holds nv_rs_kms_lock.
 * A second lock on that mutex would deadlock, so the cache has its own. */
static DEFINE_MUTEX(nv_rs_dp_sink_lock);
/*
 * Module-wide lock guarding Rust NVKMS global state tables (OwnershipTable,
 * SurfaceRegistry, PermissionTable, DeferredFifoRegistry, SwapGroupRegistry,
 * DisplayControlState).
 * Lock ordering: nv_rs_modeset_owner_lock -> f->lock -> nv_rs_kms_lock.
 * kms_close_device() is ALWAYS invoked with none of these locks held.
 */
static DEFINE_MUTEX(nv_rs_modeset_owner_lock);
/* Lock order: nv_rs_drm_lifecycle_rwsem (outer, probe/remove/suspend/resume) ->
 * nv_rs_drm_cbs_rwsem (inner, vblank/hotplug). Splitting lifecycle from vblank
 * prevents cancel_delayed_work_sync() in gpu_remove -> kms_close_device from
 * deadlocking against kms_vblank_work_fn() when kms_set_drm_callbacks(NULL) is
 * waiting for a write lock. */
static DECLARE_RWSEM(nv_rs_drm_lifecycle_rwsem);
static DECLARE_RWSEM(nv_rs_drm_cbs_rwsem);
static LIST_HEAD(nv_rs_kms_devices);
static DEFINE_SPINLOCK(nv_rs_kms_closing_lock);
static LIST_HEAD(nv_rs_kms_closing_devices);
static DECLARE_WAIT_QUEUE_HEAD(nv_rs_kms_close_wq);
#define NV_RS_KMS_MAX_RETAINED_DSC 32U
struct nv_rs_kms_retained_dsc_cleanup {
	bool active;
	u32 gpu_id;
	u32 sink_mask;
	u32 fec_mask;
	u32 fec_ready_mask;
};
static struct nv_rs_kms_retained_dsc_cleanup
	nv_rs_retained_dsc_cleanups[NV_RS_KMS_MAX_RETAINED_DSC];

/* The display engine's instance-memory pointer, FE registers 0x610010 (enable and
 * aperture) and 0x610014 (address >> 16), as RM left it.  RM programs them once, at
 * GPU state init, through NV2080_CTRL_CMD_INTERNAL_DISPLAY_WRITE_INST_MEM
 * (620.85.02 disp_inst_mem.c:362-399 instmemStateInitLocked), and never on a channel
 * allocation.  Teardown stops the FE by clearing both, so the next display session on
 * the same GPU writes back what RM had there; without it the new core channel never
 * reads its push buffer.  Stored in nvidia_rs.ko per GPU so it survives unloading and
 * reloading nvidia_rs_modeset while GSP-RM stays live, and cleared on GPU remove,
 * PM suspend, or FLR.  stock divergence SD-98. */
struct nv_rs_kms_saved_instmem {
	u32 cfg;
	u32 addr;
};

static void kms_save_disp_instmem(u32 gpu_id, u32 cfg, u32 addr)
{
	if (cfg == 0U)
		return;
	if (!nv_rs_modeset_save_disp_instmem(gpu_id, cfg, addr))
		pr_warn("nvidia_rs_modeset: no slot to keep the display instance memory pointer of gpu_id=%u\n",
			gpu_id);
}

/* Writes back the pointer kms_save_disp_instmem() kept, when both registers still
 * read 0 (the value teardown left).  Anything else came from RM and is left alone. */
static void kms_restore_disp_instmem(struct nv_rs_kms_device *dev)
{
	struct nv_rs_kms_saved_instmem saved = { 0 };

	if (!dev->disp_fe)
		return;
	if (!nv_rs_modeset_get_disp_instmem(dev->gpu_id, &saved.cfg, &saved.addr))
		return;
	if (readl(dev->disp_fe + 0x10010U) != 0U || readl(dev->disp_fe + 0x10014U) != 0U)
		return;
	/* Address first, so the enable bit never points the engine at address 0. */
	writel(saved.addr, dev->disp_fe + 0x10014U);
	writel(saved.cfg, dev->disp_fe + 0x10010U);
	pr_info("nvidia_rs_modeset: display instance memory pointer restored: cfg 0x%08x addr 0x%08x\n",
		readl(dev->disp_fe + 0x10010U), readl(dev->disp_fe + 0x10014U));
}
static LIST_HEAD(nv_rs_retained_session_list);
static LIST_HEAD(nv_rs_kep_quarantine_list);
static DEFINE_MUTEX(nv_rs_kep_quarantine_lock);
/* Video-memory entries whose VRAM token could not be returned while their
 * display channels were unconfirmed. They outlive the KMS device that allocated
 * them and are retried by the next confirmed B1 close or B1 initialization. */
static LIST_HEAD(nv_rs_kep_retained_mem_list);
static DEFINE_MUTEX(nv_rs_kep_retained_mem_lock);
static void kms_kepler_retained_mem_process(u32 gpu_id);
static LIST_HEAD(nv_rs_kms_retiring_sessions);
static atomic64_t nv_rs_retire_seq_gen = ATOMIC64_INIT(0);
static atomic64_t nv_rs_kms_handle_gen = ATOMIC64_INIT(1);
static struct nv_rs_kms_drm_callbacks nv_rs_drm_cbs;
static bool nv_rs_drm_cbs_set;
static struct workqueue_struct *nv_rs_kms_wq;

/*
 * GPUs whose removal has begun (nv_rs_ms_cb_remove) and that no probe has brought back: no new KMS device is opened
 * for them. Their live devices carry the mark themselves (nv_rs_kms_device::removing), so no further reference to
 * one is handed out, by an open or by an ioctl's temporary hold, whatever happens to this table. The removal itself
 * retires every modeset file's reference (nv_rs_modeset_revoke_gpu_devices); the DRM device gives its own back when
 * it is unplugged (nv_rs_drm_detach_kms). Under nv_rs_kms_lock.
 */
static u32 nv_rs_kms_removing_gpus[NV_RS_KMS_MAX_GPUS];
static u32 nv_rs_kms_removing_count;

/*
 * The device kms_open_device is creating, from its decision to create one (under nv_rs_kms_lock, after the removal
 * check) until it is listed or dropped. There is at most one: creation runs under nv_rs_kms_open_lock. A removal of
 * its GPU that begins meanwhile cannot mark it on the device list, so it marks it here, and the open carries the mark
 * into the device when it lists it. This holds when a probe has brought the GPU back by then and cleared its entry
 * in the removal table: the device belongs to the removed instance either way. Under nv_rs_kms_lock.
 */
static bool nv_rs_kms_creating;
static u32 nv_rs_kms_creating_gpu;
static bool nv_rs_kms_creating_removed;

static void kms_creating_begin_locked(u32 gpu_id)
{
	lockdep_assert_held(&nv_rs_kms_lock);
	nv_rs_kms_creating = true;
	nv_rs_kms_creating_gpu = gpu_id;
	nv_rs_kms_creating_removed = false;
}

/* Ends the creation; returns whether its GPU's removal began since kms_creating_begin_locked. */
static bool kms_creating_end_locked(void)
{
	lockdep_assert_held(&nv_rs_kms_lock);
	nv_rs_kms_creating = false;
	return nv_rs_kms_creating_removed;
}

static void kms_creating_drop(void)
{
	mutex_lock(&nv_rs_kms_lock);
	(void)kms_creating_end_locked();
	mutex_unlock(&nv_rs_kms_lock);
}

static bool kms_gpu_removing_locked(u32 gpu_id)
{
	u32 i;

	lockdep_assert_held(&nv_rs_kms_lock);
	for (i = 0; i < nv_rs_kms_removing_count; i++) {
		if (nv_rs_kms_removing_gpus[i] == gpu_id)
			return true;
	}
	return false;
}

static bool kms_dev_removing_locked(const struct nv_rs_kms_device *dev)
{
	lockdep_assert_held(&nv_rs_kms_lock);
	return dev->removing || kms_gpu_removing_locked(dev->gpu_id);
}

static void kms_set_gpu_removing(u32 gpu_id, bool removing)
{
	struct nv_rs_kms_device *dev;
	u32 i;

	mutex_lock(&nv_rs_kms_lock);
	for (i = 0; i < nv_rs_kms_removing_count; i++) {
		if (nv_rs_kms_removing_gpus[i] == gpu_id)
			break;
	}
	if (removing && i == nv_rs_kms_removing_count) {
		/* full only with more removed, never reprobed GPUs than the module drives at once: the oldest goes. Its
		 * live devices keep their own mark (below); a device opened for it afterwards gets no RM open, which
		 * the core refuses for a GPU being removed (nv_rs_modeset_unregister_gpu), so it holds no removal. */
		if (nv_rs_kms_removing_count == NV_RS_KMS_MAX_GPUS) {
			memmove(&nv_rs_kms_removing_gpus[0], &nv_rs_kms_removing_gpus[1],
				(NV_RS_KMS_MAX_GPUS - 1) * sizeof(nv_rs_kms_removing_gpus[0]));
			nv_rs_kms_removing_count--;
		}
		nv_rs_kms_removing_gpus[nv_rs_kms_removing_count++] = gpu_id;
	} else if (!removing && i < nv_rs_kms_removing_count) {
		nv_rs_kms_removing_gpus[i] = nv_rs_kms_removing_gpus[--nv_rs_kms_removing_count];
	}
	if (removing) {
		list_for_each_entry(dev, &nv_rs_kms_devices, link) {
			if (dev->gpu_id == gpu_id)
				dev->removing = true;
		}
		if (nv_rs_kms_creating && nv_rs_kms_creating_gpu == gpu_id)
			nv_rs_kms_creating_removed = true;
	}
	mutex_unlock(&nv_rs_kms_lock);
}

static u32 kms_rm_control(u32 h_client, u32 h_object, u32 cmd, void *params, u32 size);
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *dev, u32 sink_bits,
				    u32 fec_bits, u32 fec_ready_bits);
static u32 kms_dp_pending_dsc_mask_locked(const struct nv_rs_kms_device *dev);
static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *dev);
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *dev, u32 dpy_id);
static bool kms_head_needs_quiesce(const struct nv_rs_kms_head_state *hs);
static int kms_hw_detach_head_core(struct nv_rs_kms_device *dev, u32 head, bool audio_returns);
static bool kms_core_update_sync(struct nv_rs_kms_device *dev, unsigned long limit);
static void kms_audio_disable_head(struct nv_rs_kms_device *dev,
				   struct nv_rs_kms_head_state *hs,
				   bool pre_modeset);

/* ---- Low-level RM kernel op helpers ---- */

static u32 kms_rm_alloc_root(u32 *out_client)
{
	struct nv_rm_op_alloc_cmd cmd;

	memset(&cmd, 0, sizeof(cmd));
	cmd.op = NV_RM_OP_ALLOC;
	cmd.h_root = 0;
	cmd.h_parent = 0;
	cmd.h_new = 0;
	cmd.h_class = 0x0000U;
	cmd.p_alloc_params = 0;
	cmd.status = 0xffffU;
	nv_rs_modeset_op(NULL, &cmd);
	if (cmd.status == 0 && out_client)
		*out_client = cmd.h_new ? cmd.h_new : cmd.h_root;
	return cmd.status;
}

static u32 kms_rm_alloc_sized(u32 h_root, u32 h_parent, u32 h_new, u32 h_class,
			      void *params, u32 params_size)
{
	struct nv_rm_op_alloc_cmd cmd;

	memset(&cmd, 0, sizeof(cmd));
	cmd.op = NV_RM_OP_ALLOC;
	cmd.h_root = h_root;
	cmd.h_parent = h_parent;
	cmd.h_new = h_new;
	cmd.h_class = h_class;
	cmd.p_alloc_params = (u64)(uintptr_t)params;
	cmd.params_size = params_size;
	cmd.status = 0xffffU;
	nv_rs_modeset_op(NULL, &cmd);
	return cmd.status;
}

static u32 kms_rm_alloc(u32 h_root, u32 h_parent, u32 h_new, u32 h_class,
			void *params)
{
	return kms_rm_alloc_sized(h_root, h_parent, h_new, h_class, params, 0);
}

static u32 kms_rm_control(u32 h_client, u32 h_object, u32 ctrl_cmd,
			  void *params, u32 params_size)
{
	struct nv_rm_op_control_cmd cmd;

	memset(&cmd, 0, sizeof(cmd));
	cmd.op = NV_RM_OP_CONTROL;
	cmd.h_client = h_client;
	cmd.h_object = h_object;
	cmd.cmd = ctrl_cmd;
	cmd.params = (u64)(uintptr_t)params;
	cmd.params_size = params_size;
	cmd.status = 0xffffU;
	nv_rs_modeset_op(NULL, &cmd);
	return cmd.status;
}

static u32 kms_rm_free_status(u32 h_root, u32 h_parent, u32 h_old)
{
	struct nv_rs_rm_free_cmd cmd;

	memset(&cmd, 0, sizeof(cmd));
	cmd.op = NV_RS_RM_OP_FREE;
	cmd.h_root = h_root;
	cmd.h_parent = h_parent;
	cmd.h_old = h_old;
	/* The status word is the only evidence that the free ran: the kernel RM
	 * op returns without touching it when the node is not usable, and a zero
	 * would then read as a confirmed free.  A failure value makes an
	 * unreachable node indistinguishable from a refused free, which is what
	 * the teardown needs -- neither may hand a bound buffer back. */
	cmd.status = 0xffffU;
	nv_rs_modeset_op(NULL, &cmd);
	return cmd.status;
}

/* Returns a firmware-bound buffer to the allocator, or parks its descriptor in the core module when the
 * client free that would release the binding never went through. */
static void kms_dma_release(struct nv_rs_modeset_dma_buf *buf, u32 gpu_id,
			    u32 client_h, bool client_freed)
{
	if (!buf->os_handle)
		return;
	if (client_freed)
		nv_rs_modeset_dma_free(buf);
	else
		nv_rs_modeset_dma_park(buf, gpu_id, client_h);
}

/* 0 = NV_OK, 0x57 = NV_ERR_OBJECT_NOT_FOUND (object already absent). */
static bool kms_rm_free_done(u32 st)
{
	return st == 0U || st == 0x57U;
}

static bool kms_rm_free_confirmed(u32 h_root, u32 h_parent, u32 h_old)
{
	return kms_rm_free_done(kms_rm_free_status(h_root, h_parent, h_old));
}

static void kms_rm_free(u32 h_root, u32 h_parent, u32 h_old)
{
	u32 st = kms_rm_free_status(h_root, h_parent, h_old);

	if (!kms_rm_free_done(st))
		kms_fail(st, "RM free of 0x%x under 0x%x: RM status 0x%x", h_old, h_parent, st);
}

static u32 kms_rm_dup(u32 h_client, u32 h_parent, u32 h_object,
		      u32 h_client_src, u32 h_object_src, u32 flags)
{
	struct nv_rm_op_dup_cmd cmd;

	memset(&cmd, 0, sizeof(cmd));
	cmd.op = NV_RM_OP_DUP_OBJECT;
	cmd.h_client = h_client;
	cmd.h_parent = h_parent;
	cmd.h_object = h_object;
	cmd.h_client_src = h_client_src;
	cmd.h_object_src = h_object_src;
	cmd.flags = flags;
	cmd.status = 0xffffU;
	nv_rs_modeset_op(NULL, &cmd);
	return cmd.status;
}

static u64 kms_vblank_ticks(const struct nv_rs_kms_head_state *hs, u32 frequency)
{
	u64 clock_hz, ticks;
	u32 htotal, vtotal, flags;

	if (!hs)
		return 0;
	htotal = READ_ONCE(hs->mode.htotal);
	vtotal = READ_ONCE(hs->mode.vtotal);
	clock_hz = (u64)READ_ONCE(hs->mode.pixel_clock_khz) * 1000;
	if (!htotal || !vtotal || !clock_hz)
		return 0;

	/* DRM totals are 16-bit. This also keeps double-scan nanoseconds
	 * representable if a non-DRM caller supplies malformed timings. */
	if (htotal > U16_MAX || vtotal > U16_MAX)
		return 0;
	flags = READ_ONCE(hs->mode.flags);
	ticks = (u64)htotal * vtotal * frequency;
	if (flags & DRM_MODE_FLAG_INTERLACE)
		clock_hz *= 2;
	if (flags & DRM_MODE_FLAG_DBLSCAN)
		ticks *= 2;
	return max_t(u64, div64_u64(ticks + clock_hz / 2, clock_hz), 1);
}

static unsigned long kms_vblank_delay_jiffies(const struct nv_rs_kms_head_state *hs)
{
	return kms_vblank_ticks(hs, HZ) ?: msecs_to_jiffies(16);
}

/* gpu_id == 0 is the standalone platform device. Never substitute this
 * clock for a real GPU, even if its connectors temporarily disappear. */
static void kms_virtual_arm_locked(struct nv_rs_kms_head_state *hs, u64 deadline)
{
	hs->virtual_deadline_ns = deadline;
	hrtimer_start(&hs->virtual_timer, ns_to_ktime(deadline), HRTIMER_MODE_ABS);
}

static void kms_start_vblank_locked(struct nv_rs_kms_head_state *hs)
{
	if (hs->dev->gpu_id)
		queue_delayed_work(nv_rs_kms_wq, &hs->vblank_work,
				   kms_vblank_delay_jiffies(hs));
	else if (!hs->virtual_deadline_ns)
		kms_virtual_arm_locked(hs, ktime_get_ns() + hs->virtual_period_ns);
}

/* A modeset may publish its timings after DRM has already enabled vblank.
 * Ordinary flips at the same rate must leave the current deadline alone. */
static void kms_virtual_set_period(struct nv_rs_kms_head_state *hs)
{
	unsigned long flags;
	u64 period;

	if (hs->dev->gpu_id)
		return;
	period = kms_vblank_ticks(hs, NSEC_PER_SEC) ?: 16 * NSEC_PER_MSEC;
	/* Even a very small synthetic mode must not run the clock above
	 * 1000 Hz. Keep sub-jiffy precision on kernels with a lower HZ. */
	period = max_t(u64, period, NSEC_PER_MSEC);
	spin_lock_irqsave(&hs->vblank_work_lock, flags);
	if (hs->virtual_period_ns != period) {
		hs->virtual_period_ns = period;
		if (hs->virtual_deadline_ns) {
			u64 next = ktime_get_ns() + period;

			/* A NOTIFY_VBLANK may already be due with its worker
			 * blocked on the KMS mutex. Never postpone it or let
			 * the old deadline signal an early DRM vblank. */
			if (atomic_read(&hs->vblank_waiters_count) &&
			    hs->virtual_deadline_ns < next) {
				hs->virtual_next_frame_ns = next;
			} else {
				hs->virtual_next_frame_ns = 0;
				kms_virtual_arm_locked(hs, next);
			}
		}
	}
	spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
}

static bool kms_vblank_sem_active(struct nv_rs_kms_head_state *hs)
{
	return atomic_read(&hs->dev->vblank_sem_count) > 0 && READ_ONCE(hs->active);
}

/* Semaphore clients need periodic frames even when DRM disables vblank. */
static bool kms_virtual_periodic(struct nv_rs_kms_head_state *hs)
{
	return atomic_read(&hs->vblank_enabled) || kms_vblank_sem_active(hs);
}

enum kms_virtual_delivery {
	KMS_VBLANK_NONE,
	KMS_VBLANK_WAITERS,
	KMS_VBLANK_FRAME,
};

/* A stale work item after disable or a mode change cannot signal an
 * early frame. Skip missed periods without firing a burst of callbacks
 * or accumulating the time spent waiting for the worker and KMS lock. */
static enum kms_virtual_delivery kms_virtual_tick(struct nv_rs_kms_head_state *hs)
{
	enum kms_virtual_delivery due = KMS_VBLANK_NONE;
	unsigned long flags;
	u64 now, late;

	if (hs->dev->gpu_id)
		return KMS_VBLANK_FRAME;
	spin_lock_irqsave(&hs->vblank_work_lock, flags);
	now = ktime_get_ns();
	if (hs->virtual_deadline_ns && now >= hs->virtual_deadline_ns) {
		u64 frame = hs->virtual_next_frame_ns ?: hs->virtual_deadline_ns;

		hs->virtual_next_frame_ns = 0;
		due = now < frame ? KMS_VBLANK_WAITERS : KMS_VBLANK_FRAME;
		if (!kms_virtual_periodic(hs)) {
			/* A one-shot NOTIFY_VBLANK is the only consumer. */
			hs->virtual_deadline_ns = 0;
		} else if (due == KMS_VBLANK_WAITERS) {
			kms_virtual_arm_locked(hs, frame);
		} else {
			div64_u64_rem(now - frame, hs->virtual_period_ns, &late);
			kms_virtual_arm_locked(hs, now + hs->virtual_period_ns - late);
		}
	}
	spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
	return due;
}

static enum hrtimer_restart kms_virtual_timer_fn(struct hrtimer *timer)
{
	struct nv_rs_kms_head_state *hs =
		container_of(timer, struct nv_rs_kms_head_state, virtual_timer);

	/* Delivery of DRM events and NVKMS waiters requires process context. */
	queue_delayed_work(nv_rs_kms_wq, &hs->vblank_work, 0);
	return HRTIMER_NORESTART;
}

static void kms_virtual_timer_init(struct nv_rs_kms_head_state *hs)
{
	if (hs->dev->gpu_id)
		return;
	hs->virtual_period_ns = 16 * NSEC_PER_MSEC;
#ifdef NV_RS_HAVE_HRTIMER_SETUP
	hrtimer_setup(&hs->virtual_timer, kms_virtual_timer_fn,
		      CLOCK_MONOTONIC, HRTIMER_MODE_ABS);
#else
	hrtimer_init(&hs->virtual_timer, CLOCK_MONOTONIC, HRTIMER_MODE_ABS);
	hs->virtual_timer.function = kms_virtual_timer_fn;
#endif
}

/* Called with nv_rs_kms_lock held after the last pending one-shot was
 * removed. A queued worker rechecks the deadline under the same lock. */
static void kms_virtual_last_waiter_cancelled(struct nv_rs_kms_head_state *hs)
{
	unsigned long flags;

	spin_lock_irqsave(&hs->vblank_work_lock, flags);
	if (!kms_virtual_periodic(hs)) {
		hs->virtual_deadline_ns = 0;
		hrtimer_try_to_cancel(&hs->virtual_timer);
	} else if (hs->virtual_next_frame_ns) {
		kms_virtual_arm_locked(hs, hs->virtual_next_frame_ns);
	}
	hs->virtual_next_frame_ns = 0;
	spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
}

static void kms_virtual_timer_fini(struct nv_rs_kms_head_state *hs)
{
	unsigned long flags;

	if (hs->dev->gpu_id)
		return;
	/* Invalidate the work item's right to rearm before synchronously
	 * draining the timer, then the caller drains the work itself. */
	spin_lock_irqsave(&hs->vblank_work_lock, flags);
	hs->virtual_deadline_ns = 0;
	hs->virtual_next_frame_ns = 0;
	spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
	hrtimer_cancel(&hs->virtual_timer);
}

/* Stock struct NvKmsVblankSemControlDataOneHead, shared with the client and the GPU;
 * struct NvKmsVblankSemControlData is NV_MAX_HEADS of them. */
struct nv_rs_kms_vblank_sem_data_one_head {
	u32 request_counter_accel;
	u32 request_counter;
	u32 flags;
	u32 semaphore;
	u64 vblank_count;
};

/* One ENABLE_VBLANK_SEM_CONTROL (stock NVVblankSemControl with its per-head entries). */
struct nv_rs_kms_vblank_sem {
	struct list_head dev_link;	/* kms_dev->vblank_sem_list, under nv_rs_kms_lock */
	struct list_head file_link;	/* f->vblank_sems, under f->lock */
	struct nv_rs_kms_device *kms_dev;
	struct nv_rs_kms_memory *mem;
	volatile struct nv_rs_kms_vblank_sem_data_one_head *data;
	u32 device_handle;
	u32 disp_handle;
	u32 handle;
	u32 prev_request[NV_RS_KMS_MAX_HEADS];
	u64 prev_vblank[NV_RS_KMS_MAX_HEADS];
	struct nv_rs_kms_bar1_revoker bar1_revoker;
	bool bar1_revoker_attached;
};

/* Stock vblankCount is NvU64 (`nvkms-types.h`). Physical heads follow the hardware
 * IRQ sequence; virtual heads use a dedicated 64-bit timer count. */
static u64 kms_head_vblank_count(const struct nv_rs_kms_head_state *hs)
{
	if (hs->dev && hs->dev->has_physical_connectors)
		return (u64)atomic64_read(&hs->hw_vblank_seq);
	return hs->virt_vblank_seq;
}

#define NV_RS_KMS_VBLANK_SEM_UPDATE_COUNT 0u
#define NV_RS_KMS_VBLANK_SEM_RELEASE      2u

/* Starts the vblank work of a head that has semaphore controls. It stops itself while the head
 * is inactive, and without a hardware vblank IRQ (virtual heads) nothing else restarts it.
 * Caller has published the head state or the control under nv_rs_kms_lock; vblank_work_lock
 * keeps a concurrent kms_disable_vblank from cancelling the work on the state before that. */
static void kms_vblank_sem_start(struct nv_rs_kms_head_state *hs)
{
	unsigned long flags;

	spin_lock_irqsave(&hs->vblank_work_lock, flags);
	if (kms_vblank_sem_active(hs) && nv_rs_kms_wq)
		kms_start_vblank_locked(hs);
	spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
}

/* Stock VblankSemControlWrite; caller holds s->mem->bar1_lock when s->mem->is_vidmem. */
static void kms_vblank_sem_write_locked(struct nv_rs_kms_vblank_sem *s, u32 head,
					u64 vblank_count, bool accel)
{
	volatile struct nv_rs_kms_vblank_sem_data_one_head *d;
	u32 req;

	if (!s->data)
		return;
	d = &s->data[head];
	req = accel ? d->request_counter_accel : d->request_counter;

	d->vblank_count = vblank_count;
	mb();
	d->semaphore = req;
	s->prev_request[head] = req;
	s->prev_vblank[head] = vblank_count;
}

static void kms_vblank_sem_write(struct nv_rs_kms_vblank_sem *s, u32 head, u64 vblank_count,
				 bool accel)
{
	if (s->mem && s->mem->is_vidmem) {
		mutex_lock(&s->mem->bar1_lock);
		if (!s->mem->bar1_revoked && !s->mem->bar1_suspended)
			kms_vblank_sem_write_locked(s, head, vblank_count, accel);
		mutex_unlock(&s->mem->bar1_lock);
		return;
	}
	kms_vblank_sem_write_locked(s, head, vblank_count, accel);
}

/* Stock VblankSemControlCallback; caller holds nv_rs_kms_lock. */
static void kms_vblank_sem_process_locked(struct nv_rs_kms_device *dev, u32 head,
					  u64 vblank_count)
{
	struct nv_rs_kms_vblank_sem *s;

	list_for_each_entry(s, &dev->vblank_sem_list, dev_link) {
		volatile struct nv_rs_kms_vblank_sem_data_one_head *d;
		bool locked = false;
		u32 req;
		u32 action;

		if (s->mem && s->mem->is_vidmem) {
			mutex_lock(&s->mem->bar1_lock);
			if (s->mem->bar1_revoked || s->mem->bar1_suspended) {
				mutex_unlock(&s->mem->bar1_lock);
				continue;
			}
			locked = true;
		}
		if (!s->data) {
			if (locked)
				mutex_unlock(&s->mem->bar1_lock);
			continue;
		}
		d = &s->data[head];
		req = d->request_counter;
		mb();
		action = nv_rs_nvkms_vblank_sem_action(req, s->prev_request[head], d->flags,
						       vblank_count, s->prev_vblank[head]);
		if (action == NV_RS_KMS_VBLANK_SEM_UPDATE_COUNT)
			d->vblank_count = vblank_count;
		else if (action == NV_RS_KMS_VBLANK_SEM_RELEASE)
			kms_vblank_sem_write_locked(s, head, vblank_count, false);
		if (locked)
			mutex_unlock(&s->mem->bar1_lock);
	}
}

static void nv_rs_modeset_signal_unicast_file(struct file *ev_filp);

static void kms_vblank_work_fn(struct work_struct *work)
{
	struct nv_rs_kms_head_state *hs =
		container_of(to_delayed_work(work), struct nv_rs_kms_head_state, vblank_work);
	struct nv_rs_kms_device *dev = hs->dev;
	LIST_HEAD(pending);
	struct nv_rs_vblank_waiter *w, *tmp;
	enum kms_virtual_delivery tick;
	u64 cur_hw_seq;
	bool keep_running;
	bool sem_active;
	bool need_virtual_rearm = false;

	if (!dev)
		return;

	/* Hold vblank_deliver_lock across detach + delivery so FREE_DEVICE can
	 * synchronize with already-detached waiters without cancelling other clients. */
	mutex_lock(&hs->vblank_deliver_lock);
	mutex_lock(&nv_rs_kms_lock);
	tick = kms_virtual_tick(hs);
	if (tick == KMS_VBLANK_NONE) {
		mutex_unlock(&nv_rs_kms_lock);
		mutex_unlock(&hs->vblank_deliver_lock);
		return;
	}
	cur_hw_seq = (u64)atomic64_read(&hs->hw_vblank_seq);
	list_for_each_entry_safe(w, tmp, &hs->vblank_waiters, link) {
		/* On physical heads, deliver only waiters armed BEFORE the IRQ that
		 * incremented hw_vblank_seq; newer waiters stay queued for the next IRQ. */
		if (!w->is_hw || w->arm_seq < cur_hw_seq) {
			list_move_tail(&w->link, &pending);
			atomic_dec(&hs->vblank_waiters_count);
		}
	}
	keep_running = tick == KMS_VBLANK_FRAME && atomic_read(&hs->vblank_enabled);
	sem_active = tick == KMS_VBLANK_FRAME && kms_vblank_sem_active(hs);
	if (!dev->has_physical_connectors && atomic_read(&hs->vblank_waiters_count) > 0)
		need_virtual_rearm = true;
	if (!keep_running && !sem_active && list_empty(&pending)) {
		mutex_unlock(&nv_rs_kms_lock);
		mutex_unlock(&hs->vblank_deliver_lock);
		return;
	}
	if (tick == KMS_VBLANK_FRAME) {
		hs->vblank_seq++;
		if (!dev->has_physical_connectors)
			hs->virt_vblank_seq++;
	}
	/* stock runs vblank sem controls before NotifyVblank callbacks.
	 * Physical heads advance only when a hardware IRQ raised hw_vblank_seq;
	 * the work pass ENABLE starts and the watchdog must not release a
	 * swapInterval request. Virtual heads keep timer-driven progress. */
	if (sem_active) {
		if (!dev->has_physical_connectors || hs->sem_hw_seq != cur_hw_seq) {
			kms_vblank_sem_process_locked(dev, hs->head,
						      kms_head_vblank_count(hs));
			if (dev->has_physical_connectors)
				hs->sem_hw_seq = cur_hw_seq;
		}
	}
	mutex_unlock(&nv_rs_kms_lock);

	list_for_each_entry_safe(w, tmp, &pending, link) {
		list_del(&w->link);
		if (w->ev_filp) {
			nv_rs_modeset_signal_unicast_file(w->ev_filp);
			fput(w->ev_filp);
		}
		kfree(w);
	}
	mutex_unlock(&hs->vblank_deliver_lock);

	if (keep_running) {
		down_read(&nv_rs_drm_cbs_rwsem);
		if (nv_rs_drm_cbs_set && nv_rs_drm_cbs.vblank)
			nv_rs_drm_cbs.vblank(dev->gpu_id, hs->head);
		up_read(&nv_rs_drm_cbs_rwsem);
	}

	if (dev->gpu_id && nv_rs_kms_wq) {
		unsigned long flags;

		/* Re-check under vblank_work_lock before requeueing: kms_disable_vblank()
		 * clears vblank_enabled and cancels the work under that lock, so a work
		 * pass that already decided to run on must not queue itself again after
		 * the disable and leave a delayed work pending across system suspend. */
		spin_lock_irqsave(&hs->vblank_work_lock, flags);
		if (atomic_read(&hs->vblank_enabled) ||
		    kms_vblank_sem_active(hs) || need_virtual_rearm) {
			unsigned long delay = kms_vblank_delay_jiffies(hs);

			/* Consume hw_vblank_seen on each work pass: while real HW vblank IRQs keep
			 * arriving, back off the synthetic timer to a watchdog interval; if HW IRQs
			 * stop and the watchdog expires, resume mode-rate cadence immediately. */
			if (!need_virtual_rearm && atomic_xchg(&hs->hw_vblank_seen, 0))
				delay = max_t(unsigned long, delay * 4UL, msecs_to_jiffies(100));
			queue_delayed_work(nv_rs_kms_wq, &hs->vblank_work, delay);
		}
		spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
	}
}

static void kms_vblank_irq_trampoline(unsigned long user_data, u32 head, u32 unplug_mask)
{
	struct nv_rs_kms_device *dev = (struct nv_rs_kms_device *)user_data;
	struct nv_rs_kms_head_state *hs;
	unsigned long flags;

	(void)unplug_mask;
	if (!dev || head >= NV_RS_KMS_MAX_HEADS)
		return;
	hs = &dev->heads[head];
	atomic_set(&hs->hw_vblank_seen, 1);
	atomic64_inc(&hs->hw_vblank_seq);
	smp_mb__after_atomic();
	spin_lock_irqsave(&hs->vblank_work_lock, flags);
	if ((atomic_read(&hs->vblank_enabled) ||
	     atomic_read(&hs->vblank_waiters_count) > 0 ||
	     kms_vblank_sem_active(hs)) && nv_rs_kms_wq)
		mod_delayed_work(nv_rs_kms_wq, &hs->vblank_work, 0);
	spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
}

static void nv_rs_modeset_broadcast_hotplug_event(u32 gpu_id, u32 dpy_mask);

static void kms_dp_refresh_sink_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
					   bool connected, u32 gen);
static void kms_hdmi_refresh_sink_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
					   bool connected, u32 gen);
static u32 kms_hdmi_begin_edid_obs_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
					  u32 req_len);
static void kms_hdmi_note_edid_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
				      const u8 *edid_buf, u32 edid_len, u32 req_len,
				      u32 gen);
static void kms_hdmi_sink_load(struct nv_rs_kms_device *dev, u32 dpy_id,
			       struct nv_rs_kms_hdmi_sink *out);
static bool kms_hdmi_sink_load_current(struct nv_rs_kms_device *dev, u32 dpy_id,
				       struct nv_rs_kms_hdmi_sink *out, u32 *out_gen);
static bool kms_hdmi_obs_gen_matches(struct nv_rs_kms_device *dev, u32 dpy_id,
				     u32 expected_gen);
static bool kms_set_hdmi_sink_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				       const struct nv_rs_kms_hdmi_sink *sink);
static bool kms_hdmi_drain_pending_disable(struct nv_rs_kms_device *dev,
					   u32 skip_dpy_mask);
static u32 kms_dp_sink_bump_obs_locked(struct nv_rs_kms_device *dev, u32 bit);
static u32 kms_dp_sink_begin_obs(struct nv_rs_kms_device *dev, u32 dpy_id);
static bool kms_enable_dp_manual_mode_gsp(struct nv_rs_kms_device *dev);

static void kms_hotplug_work_fn(struct work_struct *work)
{
	struct nv_rs_kms_device *dev = container_of(work, struct nv_rs_kms_device, hotplug_work);
	u32 dpy_mask = (u32)atomic_xchg(&dev->hotplug_dpy_mask, 0);
	u32 dp_mask, hdmi_mask, bit;

	pr_info("nvidia_rs_modeset: hotplug/IRQ_HPD gpu=%u dpy_mask=0x%x boot_ns=%llu\n",
		dev->gpu_id, dpy_mask,
		(unsigned long long)ktime_get_boottime_ns());
	/* The work item only carries the plug mask (unplug bits are consumed
	 * directly in kms_hotplug_irq_trampoline()); disconnected sinks are
	 * faked from probe. */
	if (dev->h_client && dev->rm_disp_ready && dpy_mask != 0U) {
		mutex_lock(&dev->conn_probe_lock);
		dp_mask = dev->dp_dpy_mask;
		hdmi_mask = dev->hdmi_dpy_mask;
		mutex_unlock(&dev->conn_probe_lock);
		for (bit = 0; bit < 32U; bit++) {
			u32 id = 1U << bit;
			u32 gen;

			if ((dpy_mask & id) == 0U)
				continue;
			if (hdmi_mask != 0U && (hdmi_mask & id) != 0U) {
				gen = kms_dp_sink_begin_obs(dev, id);
				kms_hdmi_refresh_sink_caps_gsp(dev, id, true, gen);
				continue;
			}
			if ((dp_mask != 0U || hdmi_mask != 0U) && (dp_mask & id) == 0U)
				continue;
			gen = kms_dp_sink_begin_obs(dev, id);
			kms_dp_refresh_sink_caps_gsp(dev, id, true, gen);
		}
	}
	nv_rs_modeset_broadcast_hotplug_event(dev->gpu_id, dpy_mask);
	down_read(&nv_rs_drm_cbs_rwsem);
	if (nv_rs_drm_cbs_set && nv_rs_drm_cbs.hotplug)
		nv_rs_drm_cbs.hotplug(dev->gpu_id, dpy_mask);
	up_read(&nv_rs_drm_cbs_rwsem);
}

/* Kernel callback of the NV2080_NOTIFIERS_HOTPLUG event. It has nothing to do: nvidia_rs.ko reads the plug
 * and unplug masks from the same GSP-RM post and delivers them through the hotplug IRQ slot, which runs
 * kms_hotplug_irq_trampoline(). The event exists because GSP-RM posts hotplugs only to a registered one. */
static void kms_rm_hotplug_event(void *arg, void *data, u32 h_event, u32 data_val, u32 status)
{
}

static struct nv_rs_rm_kernel_cb_ex kms_rm_hotplug_kcb = { .func = kms_rm_hotplug_event };

/* NV0005_ALLOC_PARAMETERS (24 bytes). */
struct nv_rs_kms_event_alloc_params {
	u32 h_parent_client;
	u32 h_src_resource;
	u32 h_class;
	u32 notify_index;
	u64 data;
};

/* Ask GSP-RM for hotplug events of the subdevice: the event object, then EVENT_SET_NOTIFICATION with
 * ACTION_REPEAT (nvkms-rm.c AllocDisplays). Without both, GSP-RM posts nothing when a monitor is plugged
 * in or pulled. A failure is logged and the session goes on without hotplug, as stock does. */
static void kms_register_hotplug_event(u32 h_client)
{
	struct nv_rs_kms_event_alloc_params ev = {
		.h_parent_client = h_client,
		.h_class = NV01_EVENT_KERNEL_CALLBACK_EX,
		.notify_index = NV2080_NOTIFIERS_HOTPLUG,
		.data = (u64)(uintptr_t)&kms_rm_hotplug_kcb,
	};
	/* NV2080_CTRL_EVENT_SET_NOTIFICATION_PARAMS (20 bytes): event, action, bNotifyState, info32, info16. */
	u32 set[5] = { NV2080_NOTIFIERS_HOTPLUG, NV2080_EVENT_SET_NOTIFICATION_REPEAT, 0, 0, 0 };
	u32 st;

	BUILD_BUG_ON(sizeof(ev) != 24);
	st = kms_rm_alloc_sized(h_client, NV_KMS_H_SUBDEVICE, NV_KMS_H_HOTPLUG_EVENT,
				NV01_EVENT_KERNEL_CALLBACK_EX, &ev, sizeof(ev));
	if (st != 0) {
		pr_warn("nvidia_rs_modeset: failed to register the display hotplug event: 0x%x\n", st);
		return;
	}
	st = kms_rm_control(h_client, NV_KMS_H_SUBDEVICE, NV2080_CMD_EVENT_SET_NOTIFICATION,
			    set, sizeof(set));
	if (st != 0)
		pr_warn("nvidia_rs_modeset: failed to enable display hotplug notifications: 0x%x\n", st);
}

/* Runs on the GPU's interrupt thread or the RM event worker, which also deliver the
 * vblanks of every head: the work item waits for dp_aux_lock instead. `unplug_mask`
 * carries every displayId unplugged in this batch (including coalesced unplug+plug
 * callbacks), bumping only those displays' dp_unplug_seq[] counters so unrelated
 * sleeping sinks keep their cached capabilities. The queue is freezable: a system
 * suspend waits for a running item and holds a queued one until the GPU has resumed,
 * as stock holds its deferred work with nvkms_pm_lock. */
static void kms_hotplug_irq_trampoline(unsigned long user_data, u32 dpy_mask,
				       u32 unplug_mask)
{
	struct nv_rs_kms_device *dev = (struct nv_rs_kms_device *)user_data;
	u32 mask = unplug_mask;

	if (!dev)
		return;
	while (mask != 0U) {
		u32 bit = __ffs(mask);

		atomic_inc(&dev->dp_unplug_seq[bit]);
		mask &= ~(1U << bit);
	}
	if (dpy_mask != 0U)
		atomic_or((int)dpy_mask, &dev->hotplug_dpy_mask);
	queue_work(system_freezable_wq, &dev->hotplug_work);
}

/* stock divergence SD-1951e: restore the low BAR/PRAMIN window state (region 0)
 * and the display block (region 3).  The FBPA/MC/LTC/clock regions
 * (1/2/4/5/6) must be left as the VBIOS replay initialized them: restoring
 * their boot snapshots over the replay clobbers the trained memory system and
 * loses a quarter of VRAM writebacks. */
static bool kep_restore_state = true;
module_param(kep_restore_state, bool, 0644);
static unsigned int kep_restore_mask = 0x9;
module_param(kep_restore_mask, uint, 0644);
/* Replay the VBIOS POST scripts after D3hot: script 0 (bit 8) brings up the
 * memory/display controller and script 1 (bit 16) reinitializes VRAM. */
static unsigned int kep_resume_vbios_post = 24U;
module_param(kep_resume_vbios_post, uint, 0644);

/* ---- Callbacks from nvidia_rs.ko ---- */

static void nv_rs_modeset_revoke_gpu_devices(u32 gpu_id);
static void kms_bar1_quiesce_reset_locked(u32 gpu_id);
static int kms_kepler_b1_init(struct nv_rs_kms_device *dev);
static void kms_kepler_b1_fini(struct nv_rs_kms_device *dev);
static bool kms_kepler_b1_quiesce(struct nv_rs_kms_device *dev);
static int kms_kepler_quarantine_process(u32 gpu_id);
static void kep_gpu_state_free_gpu(u32 gpu_id);
static void kep_gpu_state_free_all(void);

/* The open KMS device of `gpu_id`, with a temporary reference for the caller,
 * or NULL when none is open. */
static struct nv_rs_kms_device *kms_get_open_device_by_gpu(u32 gpu_id)
{
	struct nv_rs_kms_device *dev, *found = NULL;

	mutex_lock(&nv_rs_kms_lock);
	list_for_each_entry(dev, &nv_rs_kms_devices, link) {
		if (dev->gpu_id == gpu_id && dev->refcount > 0 &&
		    !kms_dev_removing_locked(dev)) {
			dev->refcount++;
			found = dev;
			break;
		}
	}
	mutex_unlock(&nv_rs_kms_lock);
	return found;
}

static void kms_put_open_device_ref(struct nv_rs_kms_device *dev)
{
	if (!dev)
		return;
	mutex_lock(&nv_rs_kms_lock);
	if (dev->refcount > 0)
		dev->refcount--;
	mutex_unlock(&nv_rs_kms_lock);
}

static void nv_rs_ms_cb_probe(const struct nv_rs_modeset_gpu_info *info)
{
	if (!info)
		return;
	/* a GPU registered again at this address takes opens again */
	kms_set_gpu_removing(info->gpu_id, false);
	if (info->gpu_id) {
		mutex_lock(&nv_rs_kms_lock);
		kms_bar1_quiesce_reset_locked(info->gpu_id);
		mutex_unlock(&nv_rs_kms_lock);
	}
	down_read(&nv_rs_drm_lifecycle_rwsem);
	if (nv_rs_drm_cbs_set && nv_rs_drm_cbs.gpu_probe)
		nv_rs_drm_cbs.gpu_probe(info->gpu_id);
	up_read(&nv_rs_drm_lifecycle_rwsem);
}

static int kms_revoke_bar1_deadline(u32 gpu_id, bool include_static,
				    bool permanent, bool runtime_owner,
				    bool has_deadline, unsigned long deadline);

/*
 * The GPU goes (nvidia_rs's removal, before it waits for this GPU's modeset opens to be given back). No new reference
 * to its KMS device is admitted from here on, and every modeset file's device on this GPU is freed as by FREE_DEVICE,
 * so no /dev/nvidia-modeset file keeps the KMS device, and with it the GPU's RM open, after the removal. The DRM device
 * gives its own reference back when it is unplugged (nv_rs_drm_detach_kms), as stock nvidia-drm frees its device at
 * the removal. Stock NVKMS instead leaves its clients to userspace and the removal waits for them (615.71.09
 * nvidia-modeset-linux.c:889-896, nv-pci.c:2822-2858).
 */
static void nv_rs_ms_cb_remove(u32 gpu_id)
{
	unsigned long next_log = jiffies + 10 * HZ;
	int rc;

	kms_set_gpu_removing(gpu_id, true);
	/* Revoke and drain all static and dynamic BAR1 mappings (including external
	 * PRIME vidmem DMA-BUF revokers) BEFORE gpu_remove detaches GEM revokers and
	 * frees KMS memory (#1525). Keep retrying until every importer has acquired
	 * invalidation, retired its fences, and unmapped, matching native DMA-BUF
	 * removal semantics so no live BAR1 mapping can outlive GPU handoff. */
	for (;;) {
		rc = kms_revoke_bar1_deadline(gpu_id, true, true, false,
					      true, jiffies + 10 * HZ);
		if (rc != -EBUSY)
			break;
		if (time_after_eq(jiffies, next_log)) {
			pr_warn("nvidia_rs_modeset: still waiting for BAR1 drain on removed GPU 0x%08x\n",
				gpu_id);
			next_log = jiffies + 10 * HZ;
		}
		msleep(10);
	}
	if (rc) {
		pr_warn("nvidia_rs_modeset: BAR1 revoke on removed GPU 0x%08x returned %d\n",
			gpu_id, rc);
	}
	down_read(&nv_rs_drm_lifecycle_rwsem);
	if (nv_rs_drm_cbs_set && nv_rs_drm_cbs.gpu_remove)
		nv_rs_drm_cbs.gpu_remove(gpu_id);
	up_read(&nv_rs_drm_lifecycle_rwsem);
	nv_rs_modeset_revoke_gpu_devices(gpu_id);
	kep_gpu_state_free_gpu(gpu_id);
}

struct kep_gpu_reg_region {
	u32 offset;
	u32 bytes;
};

static struct kep_gpu_reg_region kep_gpu_reg_regions[] = {
	{ 0x000000U, 0x024000U },
	{ 0x100000U, 0x020000U },
	{ 0x130000U, 0x010000U },
	{ 0x600000U, 0x044000U },
	/* MC/TOP window between the FB and MC blocks, LTC slices
	 * (0x140000 + c*0x2000 + s*0x400) and LTC common (0x17e000):
	 * L2 is not usable without its tag/LTC configuration, and all
	 * are reset by D3hot. */
	{ 0x120000U, 0x010000U },
	{ 0x140000U, 0x010000U },
	{ 0x17e000U, 0x002000U },
};

struct kep_gpu_snapshot {
	u32 gpu_id;
	bool used;
	bool have_boot;
	void *buf[ARRAY_SIZE(kep_gpu_reg_regions)];
	struct nv_rs_modeset_dma_buf sysmem_flush;
};

/* A gpu_id is a PCI domain/bus/device/function word, not an index. */
static struct kep_gpu_snapshot kep_gpu_snapshots[NV_RS_KMS_MAX_GPUS];

static struct kep_gpu_snapshot *kep_gpu_snapshot_find(u32 gpu_id)
{
	unsigned int i;

	for (i = 0; i < ARRAY_SIZE(kep_gpu_snapshots); i++) {
		if (kep_gpu_snapshots[i].used && kep_gpu_snapshots[i].gpu_id == gpu_id)
			return &kep_gpu_snapshots[i];
	}
	return NULL;
}

static struct kep_gpu_snapshot *kep_gpu_snapshot_get(u32 gpu_id)
{
	struct kep_gpu_snapshot *s = kep_gpu_snapshot_find(gpu_id);
	unsigned int i;

	if (s)
		return s;
	for (i = 0; i < ARRAY_SIZE(kep_gpu_snapshots); i++) {
		if (!kep_gpu_snapshots[i].used) {
			kep_gpu_snapshots[i].gpu_id = gpu_id;
			kep_gpu_snapshots[i].used = true;
			return &kep_gpu_snapshots[i];
		}
	}
	return NULL;
}

static bool kep_gpu_state_have_boot(u32 gpu_id)
{
	struct kep_gpu_snapshot *s = kep_gpu_snapshot_find(gpu_id);

	return s && s->have_boot;
}

static void kep_gpu_snapshot_free_bufs(struct kep_gpu_snapshot *s)
{
	unsigned int i;

	for (i = 0; i < ARRAY_SIZE(kep_gpu_reg_regions); i++) {
		vfree(s->buf[i]);
		s->buf[i] = NULL;
	}
	s->have_boot = false;
}

static void kep_gpu_state_save(u32 gpu_id, u64 bar0_phys)
{
	struct kep_gpu_snapshot *s = kep_gpu_snapshot_get(gpu_id);
	unsigned int i;

	if (!s)
		return;
	kep_gpu_snapshot_free_bufs(s);
	s->have_boot = true;
	for (i = 0; i < ARRAY_SIZE(kep_gpu_reg_regions); i++) {
		struct kep_gpu_reg_region *r = &kep_gpu_reg_regions[i];
		void __iomem *map;
		void *buf = vmalloc(r->bytes);

		if (!buf)
			continue;
		map = ioremap(bar0_phys + r->offset, r->bytes);
		if (!map) {
			vfree(buf);
			continue;
		}
		{
			u32 off;

			for (off = 0; off < r->bytes; off += 4U) {
				u32 v = readl(map + off);

				memcpy((u8 *)buf + off, &v, 4U);
			}
		}
		iounmap(map);
		s->buf[i] = buf;
	}
}

static void kep_gpu_state_restore(u32 gpu_id, u64 bar0_phys, u32 restore_mask)
{
	struct kep_gpu_snapshot *s = kep_gpu_snapshot_find(gpu_id);
	unsigned int i;

	if (!s)
		return;
	for (i = 0; i < ARRAY_SIZE(kep_gpu_reg_regions); i++) {
		struct kep_gpu_reg_region *r = &kep_gpu_reg_regions[i];
		void __iomem *map;

		if (!s->buf[i] || !(restore_mask & (1U << i)))
			continue;
		map = ioremap(bar0_phys + r->offset, r->bytes);
		if (map) {
			u32 off;

			for (off = 0; off < r->bytes; off += 4U) {
				u32 v;

				if (i == 3 &&
				    ((off >= 0x10490U && off < 0x104b0U) ||
				     (off >= 0x10560U && off < 0x10570U) ||
				     (off >= 0x40000U && off < 0x40010U) ||
				     (off >= 0x41000U && off < 0x41010U) ||
				     (off == 0x10010U)))
					continue;
				memcpy(&v, (const u8 *)s->buf[i] + off, 4U);
				/* Unimplemented offsets read back the PRI error sentinel
				 * (0xbadxxxxx on Kepler); writing it back can disturb the
				 * block, so restore only real words. */
				if ((v >> 20) == 0xbadU)
					continue;
				writel(v, map + off);
			}
			iounmap(map);
		}
	}
}

/* Whether B1 may still have a channel using this GPU's sysmem flush buffer. */
static bool kep_gpu_has_unresolved_kepler(u32 gpu_id)
{
	struct nv_rs_kms_kepler_quarantine *q;
	struct nv_rs_kms_retained_session *s;
	bool unresolved = false;

	mutex_lock(&nv_rs_kep_quarantine_lock);
	list_for_each_entry(q, &nv_rs_kep_quarantine_list, link) {
		if (q->gpu_id == gpu_id) {
			unresolved = true;
			break;
		}
	}
	mutex_unlock(&nv_rs_kep_quarantine_lock);
	if (unresolved)
		return true;
	mutex_lock(&nv_rs_kms_lock);
	list_for_each_entry(s, &nv_rs_retained_session_list, link) {
		if (s->gpu_id == gpu_id) {
			unresolved = true;
			break;
		}
	}
	mutex_unlock(&nv_rs_kms_lock);
	return unresolved;
}

static void kep_sysmem_flush_release_gpu(u32 gpu_id)
{
	struct kep_gpu_snapshot *s = kep_gpu_snapshot_find(gpu_id);

	if (!s || !s->sysmem_flush.os_handle)
		return;
	if (kep_gpu_has_unresolved_kepler(gpu_id))
		nv_rs_modeset_dma_park(&s->sysmem_flush, gpu_id, 0U);
	else
		nv_rs_modeset_dma_free(&s->sysmem_flush);
	memset(&s->sysmem_flush, 0, sizeof(s->sysmem_flush));
}

static void kep_gpu_state_free_gpu(u32 gpu_id)
{
	struct kep_gpu_snapshot *s = kep_gpu_snapshot_find(gpu_id);

	if (!s)
		return;
	kep_sysmem_flush_release_gpu(gpu_id);
	kep_gpu_snapshot_free_bufs(s);
	s->gpu_id = 0;
	s->used = false;
}

static void kep_gpu_state_free_all(void)
{
	unsigned int i;

	for (i = 0; i < ARRAY_SIZE(kep_gpu_snapshots); i++)
		if (kep_gpu_snapshots[i].used)
			kep_gpu_state_free_gpu(kep_gpu_snapshots[i].gpu_id);
}

static void kep_program_sysmem_flush(struct nv_rs_kms_device *dev)
{
	struct kep_gpu_snapshot *s;
	void __iomem *map;
	u32 val, rb;

	if (!dev || !dev->caps.bar0_phys)
		return;
	s = kep_gpu_snapshot_get(dev->gpu_id);
	if (!s)
		return;
	if (!s->sysmem_flush.os_handle) {
		int rc = nv_rs_modeset_dma_alloc(dev->gpu_id, 4096,
						 &s->sysmem_flush);
		if (rc != 0) {
			pr_warn("nvidia_rs_modeset: sysmem flush DMA alloc failed (%d)\n", rc);
			return;
		}
	}
	val = (u32)(s->sysmem_flush.dma_addr >> 8);
	map = ioremap(dev->caps.bar0_phys + 0x00100000U, 0x1000U);
	if (!map)
		return;
	writel(val, map + 0x0c10U);
	rb = readl(map + 0x0c10U);
	iounmap(map);
	pr_info("nvidia_rs_modeset: sysmem flush page dma %#llx programmed %#x readback %#x\n",
		(unsigned long long)s->sysmem_flush.dma_addr, val, rb);
}


#include "kepler_vbios_rom.h"

#define KEP_VBIOS_SCRIPT0 0x8d26U
#define KEP_VBIOS_SCRIPT1 0x9592U
#define KEP_VBIOS_COND_TBL 0x5113U
#define KEP_VBIOS_IO_COND_TBL 0x530bU

struct kep_vbios_ctx {
	void __iomem *bar;
	u8 execute;
	u32 off;
	u32 stack_off[16];
	u8 stack_kind[16]; /* 0 sub return, 1 repeat */
	u16 stack_rep_start[16];
	u8 stack_rep_left[16];
	int depth;
};

static u32 kvb_rd32(const struct kep_vbios_ctx *c, u32 off)
{
	u32 v = 0;
	if (off + 4U <= sizeof(kep_vbios_rom))
		v = (u32)kep_vbios_rom[off] |
		    ((u32)kep_vbios_rom[off + 1] << 8) |
		    ((u32)kep_vbios_rom[off + 2] << 16) |
		    ((u32)kep_vbios_rom[off + 3] << 24);
	return v;
}
static u16 kvb_rd16(const struct kep_vbios_ctx *c, u32 off)
{
	return (u16)(kvb_rd32(c, off) & 0xffffU);
}
static u8 kvb_rd8(const struct kep_vbios_ctx *c, u32 off)
{
	return off < sizeof(kep_vbios_rom) ? kep_vbios_rom[off] : 0;
}
static bool kvb_exec_(const struct kep_vbios_ctx *c)
{
	return c->execute == 1U || (c->execute & 5U) == 5U;
}
static void kvb_set_exec(struct kep_vbios_ctx *c, bool en)
{
	if (en) c->execute &= ~2U; else c->execute |= 2U;
}
static u32 kvb_reg(u32 r)
{
	r &= ~3U;
	if (r & 0x80000000U) r &= ~0x80000000U;
	if (r & 0x40000000U) {
		r &= ~0x40000000U;
		if (r & 0x20000000U) r += 0x80U;
		r &= ~0x20000000U;
	}
	return r;
}
static u32 kvb_virt(struct kep_vbios_ctx *c, u32 r)
{
	return kvb_reg(r);
}
static u32 kvb_read(struct kep_vbios_ctx *c, u32 r)
{
	u32 a;
	if (!kvb_exec_(c)) return 0;
	a = kvb_virt(c, r);
	return (a + 4U <= 0x700000U) ? readl(c->bar + a) : 0;
}
static void kvb_write(struct kep_vbios_ctx *c, u32 r, u32 v)
{
	u32 a;
	if (!kvb_exec_(c)) return;
	a = kvb_virt(c, r);
	if (a == 0x200U) v |= 1U;
	if (a + 4U <= 0x700000U) writel(v, c->bar + a);
}
static void kvb_mask(struct kep_vbios_ctx *c, u32 r, u32 mask_keep, u32 v)
{
	u32 t = kvb_read(c, r);
	kvb_write(c, r, (t & mask_keep) | v);
}

/* Nouveau init_mask() clears `mask` bits and ORs `val` (callers that invert
 * do it explicitly). */
static void kvb_clrmask(struct kep_vbios_ctx *c, u32 r, u32 mask, u32 v)
{
	u32 t = kvb_read(c, r);
	kvb_write(c, r, (t & ~mask) | v);
}
static void kvb_vga_wr(struct kep_vbios_ctx *c, u16 port, u8 idx, u8 val)
{
	if (!kvb_exec_(c)) return;
	if (port == 0x03d4U) {
		writeb(idx, c->bar + 0x6013d4U);
		writeb(val, c->bar + 0x6013d5U);
	} else if (port == 0x03c4U) {
		writeb(idx, c->bar + 0x6013c4U);
		writeb(val, c->bar + 0x6013c5U);
	} else if (port == 0x03ceU) {
		writeb(idx, c->bar + 0x6013ceU);
		writeb(val, c->bar + 0x6013cfU);
	}
}
static u8 kvb_vga_rd(struct kep_vbios_ctx *c, u16 port, u8 idx)
{
	u8 v = 0;
	if (!kvb_exec_(c)) return 0;
	if (port == 0x03d4U) {
		writeb(idx, c->bar + 0x6013d4U);
		v = readb(c->bar + 0x6013d5U);
	} else if (port == 0x03c4U) {
		writeb(idx, c->bar + 0x6013c4U);
		v = readb(c->bar + 0x6013c5U);
	} else if (port == 0x03ceU) {
		writeb(idx, c->bar + 0x6013ceU);
		v = readb(c->bar + 0x6013cfU);
	}
	return v;
}
static bool kvb_cond_met(struct kep_vbios_ctx *c, u8 cond)
{
	u32 ent = KEP_VBIOS_COND_TBL + (u32)cond * 12U;
	u32 r = kvb_rd32(c, ent), mask = kvb_rd32(c, ent + 4U), val = kvb_rd32(c, ent + 8U);
	u32 a = kvb_virt(c, r);
	if (a + 4U > 0x700000U) return false;
	return (readl(c->bar + a) & mask) == val;
}
static bool kvb_io_cond_met(struct kep_vbios_ctx *c, u8 cond)
{
	u32 ent = KEP_VBIOS_IO_COND_TBL + (u32)cond * 5U;
	u16 port = kvb_rd16(c, ent);
	u8 idx = kvb_rd8(c, ent + 2U), mask = kvb_rd8(c, ent + 3U), val = kvb_rd8(c, ent + 4U);
	return (kvb_vga_rd(c, port, idx) & mask) == val;
}
static u32 kvb_shift(u32 data, u8 sh)
{
	return sh < 0x80U ? (data >> sh) : (data << (0x100U - sh));
}
static void kvb_io_op(struct kep_vbios_ctx *c, u32 off)
{
	u16 port = kvb_rd16(c, off + 1U);
	u8 mask = kvb_rd16(c, off + 3U);
	u8 data = kvb_rd16(c, off + 4U);
	u8 val;
	if (!kvb_exec_(c)) return;
	if (port == 0x03c3U && data == 0x01U) {
		kvb_clrmask(c, 0x614100U, 0xf0800000U, 0x00800000U);
		kvb_clrmask(c, 0x00e18cU, 0x00020000U, 0x00020000U);
		kvb_clrmask(c, 0x614900U, 0xf0800000U, 0x00800000U);
		kvb_clrmask(c, 0x000200U, 0x40000000U, 0U);
		mdelay(10);
		kvb_clrmask(c, 0x00e18cU, 0x00020000U, 0U);
		kvb_clrmask(c, 0x000200U, 0x40000000U, 0x40000000U);
		kvb_write(c, 0x614100U, 0x00800018U);
		kvb_write(c, 0x614900U, 0x00800018U);
		mdelay(10);
		kvb_write(c, 0x614100U, 0x10000018U);
		kvb_write(c, 0x614900U, 0x10000018U);
	}
	val = readb(c->bar + 0x601000U + port) & mask;
	writeb((u8)(data | val), c->bar + 0x601000U + port);
}

static void kvb_run_script(struct kep_vbios_ctx *c, u32 start)
{
	u32 steps = 0;
	c->execute = 1;
	c->off = start;
	c->depth = 0;
	while (c->off && steps++ < 100000U) {
		u32 o = c->off;
		u8 op;

		op = kvb_rd8(c, o);
		u32 n = 0;
		switch (op) {
		case 0x8c: case 0x8d: n = 1; break;
		case 0x8e: n = 1; break; /* GPIO reset skipped */
		case 0x71: /* DONE */
			if (c->depth > 0 && c->stack_kind[c->depth - 1] == 0) {
				c->off = c->stack_off[--c->depth];
			} else {
				c->off = 0;
			}
			continue;
		case 0x72: kvb_set_exec(c, true); n = 1; break;
		case 0x38: c->execute ^= 2U; n = 1; break;
		case 0x33: {
			u8 cnt = kvb_rd8(c, o + 1U);
			if (cnt > 1 && c->depth < 16) {
				c->stack_kind[c->depth] = 1;
				c->stack_rep_start[c->depth] = (u16)(o + 2U);
				c->stack_rep_left[c->depth] = cnt - 1;
				c->stack_off[c->depth] = 0;
				c->depth++;
			}
			c->off = o + 2U;
			continue;
		}
		case 0x36:
			if (c->depth > 0 && c->stack_kind[c->depth - 1] == 1) {
				int d = c->depth - 1;
				if (c->stack_rep_left[d]) {
					c->stack_rep_left[d]--;
					c->off = c->stack_rep_start[d];
				} else {
					c->depth--;
					c->off = o + 1U;
				}
			} else {
				c->off = o + 1U;
			}
			continue;
		case 0x58: {
			u32 base = kvb_rd32(c, o + 1U);
			u8 cnt = kvb_rd8(c, o + 5U);
			u32 i;
			for (i = 0; i < cnt; i++)
				kvb_write(c, base + 4U * i, kvb_rd32(c, o + 6U + 4U * i));
			n = 6U + 4U * cnt;
			break;
		}
		case 0x7a:
			kvb_write(c, kvb_rd32(c, o + 1U), kvb_rd32(c, o + 5U));
			n = 9; break;
		case 0x6e:
			kvb_mask(c, kvb_rd32(c, o + 1U), kvb_rd32(c, o + 5U),
				 kvb_rd32(c, o + 9U));
			n = 13; break;
		case 0x97: {
			u32 addr = kvb_rd32(c, o + 1U);
			u32 mask = kvb_rd32(c, o + 5U);
			u32 add = kvb_rd32(c, o + 9U);
			u32 data = kvb_read(c, addr);
			data = (data & mask) | ((data + add) & ~mask);
			kvb_write(c, addr, data);
			n = 13; break;
		}
		case 0x96: {
			u32 saddr = kvb_rd32(c, o + 1U);
			u8 sshift = kvb_rd8(c, o + 5U);
			u8 smask = kvb_rd8(c, o + 6U);
			u8 index = kvb_rd8(c, o + 7U);
			u32 daddr = kvb_rd32(c, o + 8U);
			u32 dmask = kvb_rd32(c, o + 12U);
			u8 shift = kvb_rd8(c, o + 16U);
			u16 xtbl = (u16)kvb_rd32(c, 0x2c2U + 0x10U); /* BIT I word8 */
			u16 xptr = xtbl ? kvb_rd16(c, xtbl + 2U * index) : 0;
			u8 dv = xptr ? kvb_rd8(c, xptr + (kvb_shift(kvb_read(c, saddr), sshift) & smask)) : 0;
			u32 data = (u32)dv << shift;
			/* init_mask(daddr, ~dmask, data) keeps dmask bits. */
			kvb_mask(c, daddr, dmask, data);
			n = 17; break;
		}
		case 0x90:
			kvb_write(c, kvb_rd32(c, o + 5U), kvb_read(c, kvb_rd32(c, o + 1U)));
			n = 9; break;
		case 0x5f: {
			u32 sreg = kvb_rd32(c, o + 1U);
			u8 shift = kvb_rd8(c, o + 5U);
			u32 smask = kvb_rd32(c, o + 6U);
			u32 sxor = kvb_rd32(c, o + 10U);
			u32 dreg = kvb_rd32(c, o + 14U);
			u32 dmask = kvb_rd32(c, o + 18U);
			u32 data = (kvb_shift(kvb_read(c, sreg), shift) & smask) ^ sxor;
			kvb_mask(c, dreg, dmask, data);
			n = 22; break;
		}
		case 0x5b: {
			u16 tgt = kvb_rd16(c, o + 1U);
			if (kvb_exec_(c) && tgt && c->depth < 16) {
				c->stack_kind[c->depth] = 0;
				c->stack_off[c->depth] = o + 3U;
				c->depth++;
				c->off = tgt;
			} else {
				c->off = o + 3U;
			}
			continue;
		}
		case 0x5c: c->off = kvb_rd16(c, o + 1U); continue;
		case 0x53:
			kvb_vga_wr(c, 0x03d4U, kvb_rd8(c, o + 1U), kvb_rd8(c, o + 2U));
			n = 3; break;
		case 0x52: {
			u8 idx = kvb_rd8(c, o + 1U), mask = kvb_rd8(c, o + 2U), data = kvb_rd8(c, o + 3U);
			u8 val = kvb_vga_rd(c, 0x03d4U, idx) & mask;
			kvb_vga_wr(c, 0x03d4U, idx, (u8)(val | data));
			n = 4; break;
		}
		case 0x69:
			kvb_io_op(c, o);
			n = 5; break;
		case 0x4c: n = 4U + 3U * kvb_rd8(c, o + 3U); break;
		case 0x4d: n = 4U + 2U * kvb_rd8(c, o + 3U); break;
		case 0x4e: n = 4U + kvb_rd8(c, o + 3U); break;
		case 0x75:
			if (!kvb_cond_met(c, kvb_rd8(c, o + 1U)))
				kvb_set_exec(c, false);
			n = 2; break;
		case 0x76:
			if (!kvb_io_cond_met(c, kvb_rd8(c, o + 1U)))
				kvb_set_exec(c, false);
			n = 2; break;
		case 0x56: {
			u8 cond = kvb_rd8(c, o + 1U);
			u8 retry = kvb_rd8(c, o + 2U);
			u16 wait = retry * 50U;
			bool met = false;
			if (wait > 100U) wait = 100U;
			if (kvb_exec_(c)) {
				while (wait--) {
					if (kvb_cond_met(c, cond)) {
						met = true;
						break;
					}
					mdelay(20);
				}
				if (!met)
					kvb_set_exec(c, false);
				pr_info("nvidia_rs_modeset: VBIOS script0 wait cond %#x at %#x met=%u\n",
					cond, o, met);
			}
			n = 3; break;
		}
		case 0x6f: {
			u8 macro = kvb_rd8(c, o + 1U);
			u16 table = kvb_rd16(c, 0x2c2U + 4U);
			if (table) {
				u32 addr = kvb_rd32(c, table + macro * 8U);
				u32 data = kvb_rd32(c, table + macro * 8U + 4U);
				kvb_write(c, addr, data);
			}
			n = 2; break;
		}
		case 0x8f: {
			u32 addr = kvb_rd32(c, o + 1U);
			u8 incr = kvb_rd8(c, o + 5U);
			u8 num = kvb_rd8(c, o + 6U);
			u8 count = kvb_rd8(c, 0x2d6U); /* BIT M ramcfg count */
			u8 strap = (c->bar != NULL)
				? (u8)((readl(c->bar + 0x101000U) & 0x3cU) >> 2) : 0U;
			u8 idx = kvb_rd8(c, 0x4f42U + strap);
			u32 p = o + 7U, i, j;

			for (i = 0; i < num; i++) {
				for (j = 0; j < count; j++) {
					u32 data = kvb_rd32(c, p);
					p += 4U;
					if (j == idx)
						kvb_write(c, addr + incr * i, data);
				}
			}
			n = 7U + (u32)num * count * 4U;
			break;
		}
		case 0x74:
			if (kvb_exec_(c)) {
				u16 us = kvb_rd16(c, o + 1U);
				if (us < 1000U) udelay(us); else mdelay((us + 900U) / 1000U);
			}
			n = 3; break;
		case 0x91: {
			u32 addr = kvb_rd32(c, o + 1U);
			u8 cnt = kvb_rd8(c, o + 5U);
			u32 i;
			for (i = 0; i < cnt; i++)
				kvb_write(c, addr, kvb_rd32(c, o + 6U + 4U * i));
			n = 6U + 4U * cnt; break;
		}
		default:
			pr_warn("nvidia_rs_modeset: VBIOS script0 unknown op %#x at %#x\n",
				op, o);
			c->off = 0;
			continue;
		}
		c->off = o + n;
	}
}

static void kep_vbios_display_init(u32 gpu_id, u64 bar0_phys, u32 mode)
{
	void __iomem *bar = ioremap(bar0_phys, 0x700000U);

	if (!bar)
		return;
	pr_info("nvidia_rs_modeset: VBIOS post replay mode=%#x\n", mode);
	if (mode & 8U) {
		struct kep_vbios_ctx c;

		memset(&c, 0, sizeof(c));
		c.bar = bar;
		pr_info("nvidia_rs_modeset: VBIOS post script0 begin 200=%#x 208=%#x 1000c=%#x 10034=%#x\n",
			readl(bar + 0x200U), readl(bar + 0x208U),
			readl(bar + 0x61000cU), readl(bar + 0x610034U));
		kvb_run_script(&c, KEP_VBIOS_SCRIPT0);
		pr_info("nvidia_rs_modeset: VBIOS post script0 end off=%#x exec=%#x 200=%#x 208=%#x 1000c=%#x 10034=%#x\n",
			c.off, c.execute,
			readl(bar + 0x200U), readl(bar + 0x208U),
			readl(bar + 0x61000cU), readl(bar + 0x610034U));
	}
	if (mode & 0x10U) {
		struct kep_vbios_ctx c1;

		memset(&c1, 0, sizeof(c1));
		c1.bar = bar;
		pr_info("nvidia_rs_modeset: VBIOS post script1 begin 0xc800=%#x 131c20=%#x 137330=%#x\n",
			readl(bar + 0xc800U), readl(bar + 0x131c20U),
			readl(bar + 0x137330U));
		kvb_run_script(&c1, KEP_VBIOS_SCRIPT1);
		pr_info("nvidia_rs_modeset: VBIOS post script1 end off=%#x exec=%#x 0xc800=%#x c804=%#x 131c20=%#x 137330=%#x\n",
			c1.off, c1.execute,
			readl(bar + 0xc800U), readl(bar + 0xc804U),
			readl(bar + 0x131c20U), readl(bar + 0x137330U));
	}
	iounmap(bar);
}

static void kep_ltc_cache_flush(u64 bar0_phys, const char *tag);

static void nv_rs_ms_cb_suspend(u32 gpu_id)
{
	struct nv_rs_kms_device *dev = kms_get_open_device_by_gpu(gpu_id);

	pr_info("nvidia_rs_modeset: pm suspend cb enter gpu=%u dev=%px\n",
		gpu_id, dev);
	/* Kepler B1 drives the display engine through its own VRAM instance,
	 * pushbuffers and completion notifier, and neither the GPU state nor
	 * that instance survives the D3hot power transition.  Stop the B1
	 * channels and release their resources while the GPU is still alive, so
	 * the resume callback can rebuild them before DRM's hotplug commit. */
	if (dev) {
		if (dev->caps.disp_class == 0x9170U &&
		    dev->rm_open && dev->kep_b1_ready) {
			dev->kep_resume_sor = dev->kep_sor;
			dev->kep_resume_sor_head = dev->kep_sor_head;
			dev->kep_resume_sor_proto = dev->kep_sor_proto;
			dev->kep_resume_sor_clock = dev->kep_sor_clock;
			dev->kep_resume_sor_valid = true;
			(void)kms_kepler_b1_quiesce(dev);
			kms_kepler_b1_fini(dev);
			dev->kep_suspend_restore = true;
		}
		kms_put_open_device_ref(dev);
	}
	down_read(&nv_rs_drm_lifecycle_rwsem);
	if (nv_rs_drm_cbs_set && nv_rs_drm_cbs.gpu_suspend)
		nv_rs_drm_cbs.gpu_suspend(gpu_id);
	up_read(&nv_rs_drm_lifecycle_rwsem);
	pr_info("nvidia_rs_modeset: pm suspend cb done gpu=%u\n", gpu_id);
}

static void kep_ltc_cache_flush(u64 bar0_phys, const char *tag)
{
	static const u32 regs[] = { 0x00070000U, 0x00070010U, 0x00070004U, 0x00070008U, 0x0007000cU };
	void __iomem *bar = ioremap(bar0_phys, 0x00080000U);
	u32 r;

	if (!bar)
		return;
	for (r = 0; r < ARRAY_SIZE(regs); r++) {
		u32 reg = regs[r];
		u32 i, val = 0;

		writel(1U, bar + reg);
		for (i = 0; i < 1000U; i++) {
			val = readl(bar + reg);
			if (!(val & 3U))
				break;
			usleep_range(500, 1000);
		}
		pr_info("nvidia_rs_modeset: LTC flush %s reg %#x status %#x tries %u\n",
			tag, reg, val, i);
	}
	iounmap(bar);
}

static void nv_rs_ms_cb_resume(u32 gpu_id)
{
	struct nv_rs_kms_device *dev = kms_get_open_device_by_gpu(gpu_id);

	pr_info("nvidia_rs_modeset: pm resume cb enter gpu=%u dev=%px\n",
		gpu_id, dev);
	if (dev) {
		/* The embedded Kepler VBIOS scripts, snapshot and flush window belong
		 * only to a Kepler device that actually went through B1 suspend. */
		if (dev->caps.disp_class == 0x9170U && dev->kep_suspend_restore) {
			int rc = 0;

			/* stock divergence SD-1951e: replay the VBIOS POST scripts
			 * from the D3hot reset state before any snapshot restore. */
			if (kep_resume_vbios_post && dev->caps.bar0_phys) {
				kep_vbios_display_init(gpu_id, dev->caps.bar0_phys,
						      kep_resume_vbios_post);
				if (kep_resume_vbios_post & 8U)
					msleep(100);
			}
			/* Re-apply this GPU's low snapshot after the script; the
			 * memory/LTC regions stay as the replay left them, and the
			 * display snapshot is restored after B1 init. */
			if (kep_restore_state && dev->caps.bar0_phys)
				kep_gpu_state_restore(gpu_id, dev->caps.bar0_phys,
						      kep_restore_mask & ~8U);
			kep_program_sysmem_flush(dev);
			if (kep_restore_state && dev->caps.bar0_phys)
				kep_ltc_cache_flush(dev->caps.bar0_phys, "resume");
			/* Rebuild B1 before nv_rs_drm_cbs.gpu_resume sends its
			 * hotplug so the first commit sees live channels. */
			if (dev->rm_open)
				rc = kms_kepler_b1_init(dev);
			if (rc != 0) {
				pr_warn("nvidia_rs_modeset: Kepler B1 suspend restore failed (%d)\n",
					rc);
			} else {
				dev->kep_suspend_restore = false;
				pr_info("nvidia_rs_modeset: Kepler B1 restored after resume\n");
			}
			/* Restore the display block only after B1 rebuilt the
			 * instance and channels. */
			if (kep_restore_state && dev->caps.bar0_phys &&
			    (kep_restore_mask & 8U))
				kep_gpu_state_restore(gpu_id, dev->caps.bar0_phys, 8U);
		}
		kms_put_open_device_ref(dev);
	}
	down_read(&nv_rs_drm_lifecycle_rwsem);
	if (nv_rs_drm_cbs_set && nv_rs_drm_cbs.gpu_resume)
		nv_rs_drm_cbs.gpu_resume(gpu_id);
	up_read(&nv_rs_drm_lifecycle_rwsem);
	pr_info("nvidia_rs_modeset: pm resume cb done gpu=%u\n", gpu_id);
}

static const struct nv_rs_modeset_callbacks nv_rs_ms_rm_callbacks = {
	.suspend = nv_rs_ms_cb_suspend,
	.resume  = nv_rs_ms_cb_resume,
	.remove  = nv_rs_ms_cb_remove,
	.probe   = nv_rs_ms_cb_probe,
};

/* ---- KAPI Implementation ---- */

static u32 kms_enumerate_gpus(u32 *gpu_ids, u32 max_gpus)
{
	struct nv_rs_modeset_gpu_info *infos;
	u32 count, i, out_n = 0;

	if (!gpu_ids || max_gpus == 0)
		return 0;
	infos = kcalloc(NV_RS_KMS_MAX_GPUS, sizeof(*infos), GFP_KERNEL);
	if (!infos)
		return 0;
	count = nv_rs_modeset_enumerate_gpus(infos);
	if (count > NV_RS_KMS_MAX_GPUS)
		count = NV_RS_KMS_MAX_GPUS;
	for (i = 0; i < count && out_n < max_gpus; i++)
		gpu_ids[out_n++] = infos[i].gpu_id;
	kfree(infos);
	return out_n;
}

/* The core checks the start of the removal and reads the caps under its own lock: it still lists a GPU until its
 * removal is done, and a removal that begins before this module's callback is installed sets no mark here. A removal
 * that starts after that query calls the DRM gpu_remove callback later (nv_rs_ms_cb_remove). The modeset mark is
 * checked too: a probe clears it only after the core has listed the GPU again. */
static int kms_query_bound_gpu(u32 gpu_id, struct nv_rs_kms_gpu_caps *out_caps)
{
	bool removing;

	mutex_lock(&nv_rs_kms_lock);
	removing = kms_gpu_removing_locked(gpu_id);
	mutex_unlock(&nv_rs_kms_lock);
	if (removing || nv_rs_modeset_query_bound_gpu_caps(gpu_id, out_caps) != 0 ||
	    !out_caps->os_device_ptr)
		return -ENODEV;
	return 0;
}

static int kms_set_drm_callbacks(const struct nv_rs_kms_drm_callbacks *cb)
{
	/* Write-lock waits for any in-flight lifecycle (probe/remove/suspend/resume)
	 * callbacks first, then any in-flight hotplug/vblank callbacks before
	 * updating or clearing the table. */
	down_write(&nv_rs_drm_lifecycle_rwsem);
	down_write(&nv_rs_drm_cbs_rwsem);
	if (cb) {
		nv_rs_drm_cbs = *cb;
		nv_rs_drm_cbs_set = true;
	} else {
		memset(&nv_rs_drm_cbs, 0, sizeof(nv_rs_drm_cbs));
		nv_rs_drm_cbs_set = false;
	}
	up_write(&nv_rs_drm_cbs_rwsem);
	up_write(&nv_rs_drm_lifecycle_rwsem);
	if (!cb && nv_rs_kms_wq)
		flush_workqueue(nv_rs_kms_wq);
	return 0;
}

static int kms_find_device_instance_strict(u32 gpu_id, u32 *out_inst)
{
	struct nv_rs_modeset_gpu_info *infos;
	u32 count, i;
	int rc = -ENODEV;

	if (!out_inst)
		return -EINVAL;
	infos = kcalloc(NV_RS_KMS_MAX_GPUS, sizeof(*infos), GFP_KERNEL);
	if (!infos)
		return -ENOMEM;
	count = nv_rs_modeset_enumerate_gpus(infos);
	if (count > NV_RS_KMS_MAX_GPUS)
		count = NV_RS_KMS_MAX_GPUS;
	if (count == 0 && gpu_id == 0) {
		*out_inst = 0;
		rc = 0;
	} else {
		for (i = 0; i < count; i++) {
			if (infos[i].gpu_id == gpu_id) {
				*out_inst = i;
				rc = 0;
				break;
			}
		}
	}
	kfree(infos);
	return rc;
}

static u32 kms_find_device_instance(u32 gpu_id)
{
	u32 inst = 0;

	(void)kms_find_device_instance_strict(gpu_id, &inst);
	return inst;
}

/* RM's own deviceInstance/subDeviceInstance for `gpu_id`, from
 * NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 (0x00000205, 32 bytes). Returns 0 on a
 * valid answer, -ENODATA when RM does not answer (no client, or the GPU is not
 * attached yet), and -EPROTO when RM returns 0 with an out-of-range
 * deviceInstance (>= NV_RS_KMS_MAX_GPUS) so callers fail closed instead of
 * treating an invalid RM response as an offline/unattached GPU. */
static int kms_rm_query_device_instance(u32 h_client, u32 gpu_id,
					u32 *out_inst, u32 *out_sub_inst)
{
	u32 id_info[8];

	if (!out_inst)
		return -EINVAL;
	if (h_client == 0)
		return -ENODATA;
	memset(id_info, 0, sizeof(id_info));
	id_info[0] = gpu_id;
	if (kms_rm_control(h_client, h_client, 0x00000205U,
			   id_info, sizeof(id_info)) != 0)
		return -ENODATA;
	if (id_info[2] >= NV_RS_KMS_MAX_GPUS)
		return -EPROTO;
	*out_inst = id_info[2];
	if (out_sub_inst)
		*out_sub_inst = id_info[3];
	return 0;
}

/* Resolve RM's authoritative deviceInstance/subDeviceInstance for an attached
 * `gpu_id` on `h_client` via NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 (0x00000205).
 * Never falls back to PCI enumeration order: stock 580.178.04 _nv003166kms
 * (.text+0x62f1c..0x62f1e, 0x63697..0x63699) and 620.85.02 nvRmAllocDeviceEvo
 * (.text+0x89668..0x89681, 0x89f5c..0x89f72) abort session setup when RM
 * cannot identify the attached GPU rather than risking a cross-GPU 0x0080 bind. */
static int kms_resolve_rm_device_instance(u32 h_client, u32 gpu_id,
					  u32 *out_inst, u32 *out_sub_inst)
{
	if (!out_inst || h_client == 0)
		return -EINVAL;
	return kms_rm_query_device_instance(h_client, gpu_id, out_inst, out_sub_inst);
}

static u32 kms_get_boot_displays(u32 h_client)
{
	struct {
		u32 sub_device_instance;
		u32 boot_display_mask;
	} params = { 0 };

	if (kms_rm_control(h_client, NV_KMS_H_DISP_COMMON,
			   NV0073_CMD_SYSTEM_GET_BOOT_DISPLAYS, &params, sizeof(params)) != 0)
		return 0;
	return params.boot_display_mask;
}

/* Push-buffer helpers, defined below; the display-session init programs the
 * core bounds block before any flip, so it needs them early. */
static bool nvdisp_pb_make_room(void __iomem *ch_ctrl,
				struct nv_rs_modeset_dma_buf *pb,
				u32 *put, u32 need_bytes);
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put,
			    u32 method, u32 data);
static void nvdisp_pb_push_n(struct nv_rs_modeset_dma_buf *pb, u32 *put,
			     u32 method, const u32 *data, u32 count);
static void nvdisp_pb_kickoff(void __iomem *ch_ctrl, u32 put_byte_off);
static bool nvdisp_pb_wait_idle(void __iomem *ch_ctrl, u32 target_put);
static int kms_kepler_b1_commit_head(struct nv_rs_kms_device *dev,
				     const struct nv_rs_kms_head_commit *commit);

/* The Core channel class decides how a surface reaches the hardware: C3..C7 take a ctxdma
 * handle, C97D+ (Blackwell) take a 64-bit surface address.  The host-side encoder makes the same
 * cut (CoreEncoder in src/nvidia/src/gpu/nvdisp_pushbuf.rs), so every class-dependent encoding in
 * this file asks this instead of open-coding the compare. */
static inline bool nvdisp_core_is_c9_plus(const struct nv_rs_kms_device *dev)
{
	return dev->caps.core_channel_class >= 0xc97dU;
}

/* GetSurfaceAddress and EvoSetCoreNotifierSurfaceAddressAndControlC9 (620.85.02 nvkms-evo4.c): the core notifier's
 * address on C9+. 0 turns it off. */
static void kms_push_notifier_addr_c9(struct nv_rs_kms_device *dev, u64 addr)
{
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_NOTIFIER_ADDR_HI, (u32)(addr >> 32));
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_NOTIFIER_ADDR_LO,
			addr ? ((u32)addr & ~0xfU) | NVDISP_C9_ADDR_APERTURE_SYSMEM_COH | NVDISP_C9_ADDR_VALID : 0U);
}

/* A connector ID and a serializer index are independent of the head.
 * Only adopt an unambiguous external DP owner; never detach a guessed SOR. */
static bool ca_dp_route_matches(u32 ctrl, u32 head)
{
	u32 proto = (ctrl >> 8) & 0xfU;

	return head < 4U && (ctrl & 0xffU) == BIT(head) &&
	       (proto == NVDISP_SOR_PROTO_DP_A || proto == NVDISP_SOR_PROTO_DP_B);
}

static void ca_capture_boot_route(struct nv_rs_kms_device *dev, u32 heads)
{
	u32 dpy = dev->boot_display_mask;
	u32 count = dev->caps.max_sors ? dev->caps.max_sors : 4U;
	u32 head, sor, found = 0;
	void __iomem *bar = dev->disp_bar0;

	dev->ca_boot_dpy = 0;
	if (!ca_sst || dev->caps.core_channel_class != 0xca7dU ||
	    !bar || !dev->hw_channels_ready || !dpy || (dpy & (dpy - 1U)))
		return;
	for (sor = 0; sor < count && sor < 4U; sor++) {
		u32 ctrl = readl(bar + NVDISP_CORE_SOR_SET_CTRL_BASE + sor * 0x20U);

		for (head = 0; head < heads && head < 4U; head++) {
			u32 id;

			if (!ca_dp_route_matches(ctrl, head))
				continue;
			id = readl(bar + NVDISP_CORE_HEAD_BASE + head * 0x800U +
				   NVDISP_HEAD_SET_DISPLAY_ID0);
			if (id && id != dpy)
				continue;
			if (++found > 1U)
				return;
			dev->ca_boot_head = head;
			dev->ca_boot_sor = sor;
		}
	}
	if (found == 1U)
		dev->ca_boot_dpy = dpy;
}

/* Keep the firmware head available for its monitor even if a client lists
 * HDMI first. Other displays can use either of the two single-tile heads. */
static u32 ca_possible_heads(const struct nv_rs_kms_device *dev, u32 dpy,
			     u32 connected, u32 mask)
{
	u32 primary, others;

	if (!ca_multi || !dev->ca_boot_dpy || !(connected & dev->ca_boot_dpy))
		return mask;
	primary = BIT(dev->ca_boot_head);
	others = mask & ~primary;
	if (!(mask & primary) || !others)
		return mask;
	if (dpy == dev->ca_boot_dpy)
		return primary;
	/* Reserve only as many secondary heads as we have free tiles. */
	mask = others & -others;
	others &= ~mask;
	return mask | (others & -others);
}

/* Manual mode persists until reset. An inactive software head alone
 * does not prove its SOR detached after a failed modeset. */
static bool ca_can_switch_sst(struct nv_rs_kms_device *dev)
{
	u32 i, count = dev->caps.max_sors ? dev->caps.max_sors : 4U;

	if (dev->dp_uhbr_capable || !dev->disp_bar0 || count > 4U)
		return false;
	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++)
		if (dev->heads[i].hw_active || dev->heads[i].hw_detach_pending)
			return false;
	for (i = 0; i < count; i++)
		if (readl(dev->disp_bar0 + NVDISP_CORE_SOR_SET_CTRL_BASE + i * 0x20U) & 0xffU)
			return false;
	return true;
}

/* Core channel method base of `head`: heads are 0x800 apart from C97D on, 0x400 before. */
static inline u32 nvdisp_head_base(const struct nv_rs_kms_device *dev, u32 head)
{
	return NVDISP_CORE_HEAD_BASE + head * (nvdisp_core_is_c9_plus(dev) ? 0x800U : 0x400U);
}

/* Registers a system memory buffer with RM and creates the ctxdma a display channel uses it through.
 * Returns the RM status of the step that failed; without a GSP-RM session that is NOT_SUPPORTED (0x56). */
static u32 kms_register_sysmem_ctxdma(struct nv_rs_kms_device *dev, u32 h_client,
				      u32 h_mem, u32 h_ctxdma,
				      const struct nv_rs_modeset_dma_buf *buf)
{
	u32 st = nv_rs_modeset_gsp_register_mem(dev->gpu_id, h_client, NV_KMS_H_DEVICE,
						h_mem, 0x003eU, buf->dma_addr, buf->size,
						0, 0);

	if (st != 0)
		return st;
	return nv_rs_modeset_gsp_alloc_ctxdma(dev->gpu_id, h_client, NV_KMS_H_DEVICE,
					      NV_KMS_H_SUBDEVICE, h_ctxdma, h_mem, 0, 0,
					      buf->size - 1);
}

static void kms_init_rm_display_session(struct nv_rs_kms_device *dev)
{
	u32 h_client = 0;
	u8 dev_params[56];
	u32 enum_inst = kms_find_device_instance(dev->gpu_id);
	u32 dev_inst = 0;
	u32 sub_params = 0;
	u32 disp_params = 0;
	u32 st, h, head_count;
	struct nv0073_get_num_heads_params heads_p;
	ktime_t t_start = ktime_get(), t_mark = t_start;
	/* The first step that failed, for the last log line: its RM status, or its errno if it is no RM call.
	 * The hotplug event and the boot display query are not covered: their helpers return no status. */
	const char *fail_step = NULL;
	u32 fail_rc = 0;
	int fail_err = 0, rc = 0;

#define KMS_STEP_FAILED(step, rm_status, err) do {				\
	if (!fail_step) {							\
		fail_step = (step);						\
		fail_rc = (rm_status);						\
		fail_err = (err);						\
	}									\
} while (0)

/* A second nvdriver load in the same boot spends four seconds somewhere
 * between this entry and the first window push: name the calls that eat it,
 * one line per stage, so the next run answers it from dmesg alone. */
#define KMS_MARK(label) do {							\
	ktime_t kms_now = ktime_get();						\
	pr_info("nvidia_rs_modeset: display session mark %s %lld ms (total %lld ms)\n", \
		(label), ktime_to_ms(ktime_sub(kms_now, t_mark)),		\
		ktime_to_ms(ktime_sub(kms_now, t_start)));			\
	t_mark = kms_now;							\
} while (0)

	/* One line at entry: without it a silent early return in this function is
	 * indistinguishable from "channels were never attempted" in dmesg, which
	 * is exactly the ambiguity the teardown A/B experiment ran into. */
	pr_info("nvidia_rs_modeset: display session init: gpu_id=%u dev_inst=%u core_class=0x%x win_class=0x%x display_present=%u disp_bar0=%u\n",
		dev->gpu_id, enum_inst, dev->caps.core_channel_class,
		dev->caps.window_channel_class, dev->caps.display_present,
		dev->disp_bar0 ? 1U : 0U);
	kms_restore_disp_instmem(dev);

	/* Root client (NV01_ROOT_CLIENT = 0x0000): capture RM-assigned client handle. */
	st = kms_rm_alloc_root(&h_client);
	if (st != 0 || h_client == 0) {
		KMS_STEP_FAILED("root client", st, 0);
		goto done;
	}
	dev->h_client = h_client;
	KMS_MARK("root-client");

	/* Resolve RM's authoritative deviceInstance/subDeviceInstance for dev->gpu_id
	 * via NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 (0x00000205, 32 bytes). Matches stock
	 * 580.178.04 _nv003166kms (.text+0x62f0a..0x62f1e, 0x6366f..0x63699) and
	 * 620.85.02 nvRmAllocDeviceEvo: abort before 0x0080 if RM cannot identify the
	 * attached GPU, never substituting PCI enumeration order. */
	{
		int inst_rc = kms_resolve_rm_device_instance(h_client, dev->gpu_id,
							     &dev_inst, &sub_params);

		if (inst_rc != 0) {
			pr_warn("nvidia_rs_modeset: gpu_id=%u RM deviceInstance query failed (%d)\n",
				dev->gpu_id, inst_rc);
			if (kms_rm_free_confirmed(h_client, 0, h_client))
				dev->h_client = 0;
			KMS_STEP_FAILED("device instance query", 0, inst_rc);
			goto done;
		}
		if (dev_inst != enum_inst)
			pr_info("nvidia_rs_modeset: gpu_id=%u RM deviceInstance=%u (enum index=%u)\n",
				dev->gpu_id, dev_inst, enum_inst);
	}

	/* Device (0x0080): bind to the exact device instance matching dev->gpu_id. */
	memset(dev_params, 0, sizeof(dev_params));
	memcpy(dev_params, &dev_inst, sizeof(dev_inst));
	st = kms_rm_alloc(h_client, h_client, NV_KMS_H_DEVICE, 0x0080U, dev_params);
	if (st != 0) {
		KMS_STEP_FAILED("device", st, 0);
		goto done;
	}

	/* Subdevice (0x2080). */
	st = kms_rm_alloc(h_client, NV_KMS_H_DEVICE, NV_KMS_H_SUBDEVICE,
			  0x2080U, &sub_params);
	if (st != 0) {
		KMS_STEP_FAILED("subdevice", st, 0);
		goto done;
	}
	KMS_MARK("device+subdevice");

	/* NV04_DISPLAY_COMMON (0x0073) -> routed to GSP-RM on Turing-Blackwell. */
	st = kms_rm_alloc(h_client, NV_KMS_H_DEVICE, NV_KMS_H_DISP_COMMON,
			  0x0073U, NULL);
	if (st != 0) {
		KMS_STEP_FAILED("display common", st, 0);
		goto done;
	}

	kms_register_hotplug_event(h_client);

	/* Arch NvDisplay object (e.g. 0xc570/0xc670/0xc770/0xc970/0xca70/0xcb70; 0-byte params). */
	if (dev->caps.disp_class != 0) {
		(void)disp_params;
		u32 ast = kms_rm_alloc(h_client, NV_KMS_H_DEVICE, NV_KMS_H_NVDISPLAY,
				       dev->caps.disp_class, NULL);

		if (ast != 0U) {
			KMS_STEP_FAILED("NvDisplay class alloc", ast, 0);
			kms_fail(ast, "NvDisplay class 0x%x alloc: RM status 0x%x",
				 dev->caps.disp_class, ast);
		}
	}
	if (dev->caps.sf_user_class != 0) {
		u32 ast = kms_rm_alloc(h_client, NV_KMS_H_SUBDEVICE, NV_KMS_H_SF_USER,
				       dev->caps.sf_user_class, NULL);

		if (ast != 0U) {
			KMS_STEP_FAILED("SF user class alloc", ast, 0);
			kms_fail(ast, "SF user class 0x%x alloc: RM status 0x%x",
				 dev->caps.sf_user_class, ast);
		}
	}
	KMS_MARK("display-class-objects");

	/* Query hardware head count via NV0073_CTRL_CMD_SYSTEM_GET_NUM_HEADS. */
	memset(&heads_p, 0, sizeof(heads_p));
	st = kms_rm_control(h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_SYSTEM_GET_NUM_HEADS,
			    &heads_p, sizeof(heads_p));
	if (st == 0 && heads_p.num_heads > 0 && heads_p.num_heads <= NV_RS_KMS_MAX_HEADS)
		dev->num_heads = heads_p.num_heads;
	else if (st != 0)
		KMS_STEP_FAILED("head count query", st, 0);
	dev->boot_display_mask = kms_get_boot_displays(h_client);
	KMS_MARK("num-heads+boot-displays");

	head_count = dev->num_heads ? dev->num_heads : dev->caps.max_heads;
	if (head_count == 0 || head_count > NV_RS_KMS_MAX_HEADS)
		head_count = 1;

	/* Notifier ctxdma: nouveau corec57d_init() programs SET_CONTEXT_DMA_NOTIFIER
	 * first, before any window/head method; without it the engine rejects the
	 * channel's methods (Xid 56, runlist/chid = 0xffffffff).
	 * The buffer is sysmem, so it is registered as SYSMEM (0x003e) like stock's
	 * core notifier (nvRmAllocEvoDma, NISO sysmem): with the VIDMEM class the
	 * ctxdma targets VRAM, and a completion notification lands in VRAM at the
	 * buffer's DMA address. It is the target only while kms_core_update_sync()
	 * asks for a notification; otherwise the handle stays 0. */
	if (dev->caps.display_present) {
		rc = nv_rs_modeset_dma_alloc(dev->gpu_id, NVDISP_NOTIFIER_SIZE,
					     &dev->notify_pb);
		if (rc != 0) {
			KMS_STEP_FAILED("notifier DMA alloc", 0, rc);
			pr_warn("nvidia_rs_modeset: display notifier DMA alloc failed err=%d\n", rc);
		} else {
			st = kms_register_sysmem_ctxdma(dev, h_client, NV_KMS_H_SYNC_PB_MEM,
							NV_KMS_H_SYNC_PB_CTX, &dev->notify_pb);
			if (st == 0) {
				dev->notify_ready = true;
			} else {
				KMS_STEP_FAILED("notifier ctxdma", st, 0);
				pr_warn("nvidia_rs_modeset: display notifier ctxdma setup failed rc=0x%x\n",
					st);
			}
		}
	}
	KMS_MARK("notifier-ctxdma");

	/* Allocate DMA-coherent Core + per-head Window & CursorImm channels on display GPUs. */
	if (dev->caps.display_present && dev->caps.core_channel_class != 0 &&
	    dev->caps.window_channel_class != 0 &&
	    (rc = nv_rs_modeset_dma_alloc(dev->gpu_id, NVDISP_PB_RING_BYTES, &dev->core_pb)) == 0) {
		struct nvdisp_dma_ch_alloc_params ch_p;
		struct nvdisp_pio_ch_alloc_params cur_p;
		bool core_init_ok = false;

		st = kms_register_sysmem_ctxdma(dev, h_client, NV_KMS_H_CORE_PB_MEM,
						NV_KMS_H_CORE_PB_CTX, &dev->core_pb);
		if (st == 0) {
			memset(&ch_p, 0, sizeof(ch_p));
			ch_p.channel_instance = 0;
			ch_p.h_object_buffer = NV_KMS_H_CORE_PB_CTX;
			ch_p.p_control = dev->core_pb.dma_addr;
			st = kms_rm_alloc_sized(h_client, NV_KMS_H_NVDISPLAY, NV_KMS_H_CORE_CH,
						dev->caps.core_channel_class,
						&ch_p, sizeof(ch_p));
			KMS_MARK("core-channel-alloc");
			if (st == 0) {
				dev->core_ch_ready = true;
				/* Program the core window bounds the engine needs before
				 * any window channel runs (nouveau corec57d_init()).
				 * The batch is one notifier packet plus three packets per
				 * window for all eight windows, 25 * 8 bytes, and one
				 * packet more on C9+, where the notifier address takes two. */
				if (dev->notify_ready && dev->disp_bar0 &&
				    nvdisp_pb_make_room(dev->disp_bar0, &dev->core_pb,
							&dev->core_put, 208U)) {
					u32 b;
					bool notifier_ok = true;

					if (!nvdisp_core_is_c9_plus(dev)) {
						u32 bind_st = nv_rs_modeset_gsp_bind_ctxdma(
							dev->gpu_id, h_client,
							NV_KMS_H_CORE_CH,
							NV_KMS_H_SYNC_PB_CTX);

						if (bind_st == 0) {
							nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
									NVDISP_CORE_SET_CONTEXT_DMA_NOTIFIER,
									NV_KMS_H_SYNC_PB_CTX);
						} else {
							KMS_STEP_FAILED("core notifier bind", bind_st, 0);
							pr_warn("nvidia_rs_modeset: failed to bind core notifier ctxdma (rc=0x%x)\n",
								bind_st);
							notifier_ok = false;
						}
					} else {
						kms_push_notifier_addr_c9(dev, dev->notify_pb.dma_addr);
					}
					if (notifier_ok) {
						for (b = 0; b < 8U; b++) {
							nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
									NVDISP_CORE_WIN_SET_CTRL_BASE + NVDISP_CORE_WIN_FMT_BOUNDS_OFF + b * 0x80U,
									0x0000000fU);
							nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
									NVDISP_CORE_WIN_SET_CTRL_BASE + NVDISP_CORE_WIN_ROTATED_FMT_BOUNDS_OFF + b * 0x80U,
									0x00000000U);
							nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
									NVDISP_CORE_WIN_SET_CTRL_BASE + NVDISP_CORE_WIN_USAGE_BOUNDS_OFF + b * 0x80U,
									0x00117fffU);
						}
						nvdisp_pb_kickoff(dev->disp_bar0, dev->core_put);
						core_init_ok = nvdisp_pb_wait_idle(dev->disp_bar0,
										  dev->core_put);
					}
				}
				if (!core_init_ok) {
					KMS_STEP_FAILED("core channel init", 0, 0);
					pr_warn("nvidia_rs_modeset: core channel init did not complete\n");
				}
				for (h = 0; core_init_ok && h < head_count; h++) {
					u32 h_pb_mem = NV_KMS_H_WIN_PB_MEM_BASE + h;
					u32 h_pb_ctx = NV_KMS_H_WIN_PB_CTX_BASE + h;

					rc = nv_rs_modeset_dma_alloc(dev->gpu_id,
								     NVDISP_PB_RING_BYTES,
								     &dev->win_pb[h]);
					if (rc != 0) {
						KMS_STEP_FAILED("window push buffer DMA alloc", 0, rc);
						break;
					}
					st = kms_register_sysmem_ctxdma(dev, h_client, h_pb_mem,
									h_pb_ctx, &dev->win_pb[h]);
					if (st != 0) {
						KMS_STEP_FAILED("window push buffer ctxdma", st, 0);
						break;
					}
					memset(&ch_p, 0, sizeof(ch_p));
					ch_p.channel_instance = h;
					ch_p.h_object_buffer = h_pb_ctx;
					/* Window channel pushbuffer base: without it the
					 * channel never runs, GET stays 0xffffffff and every
					 * flip fails with -EBUSY in nvdisp_pb_make_room(). */
					ch_p.p_control = dev->win_pb[h].dma_addr;
					st = kms_rm_alloc_sized(h_client, NV_KMS_H_NVDISPLAY,
								NV_KMS_H_WIN_CH_BASE + h,
								dev->caps.window_channel_class,
								&ch_p, sizeof(ch_p));
					if (st == 0) {
						void __iomem *wc;

						dev->win_ready[h] = true;
						KMS_MARK("win-channel-alloc");
						/* The window channel may inherit a non-zero GET
						 * from the previous owner of the physical
						 * channel (stock driver).  Align the software
						 * PUT with it, otherwise the first flips land
						 * behind GET and make_room() starves
						 * (GET=0x138 vs PUT=240).  Virtual/headless
						 * devices have no BAR0 window area at all. */
						if (!dev->disp_bar0)
							goto win_crc_notifier;
						wc = dev->disp_bar0 + 0x10000U +
						     h * NV_UDISP_CHANNEL_STRIDE;
						{
							u32 get = readl(wc + 0x004U);

							pr_info("nvidia_rs_modeset: win ch %u initial GET=0x%08x\n",
								h, get);
							if (get != 0xffffffffU &&
							    get < NVDISP_PB_PUT_LIMIT) {
								dev->win_put[h] = get;
							} else if (get != 0xffffffffU) {
								/* GET sits at/past the wrap limit:
								 * wrap before the first flip writes
								 * from 0. */
								dev->win_put[h] = 0;
								nvdisp_pb_kickoff(wc, 0);
							}
						}
win_crc_notifier:
						/* Allocate & bind per-head CRC32 DMA notifier (clc37dcrcnotif.h). */
						/* C97D/CA7D have CRC surface addresses at 0x2150/54, not
						 * SET_CONTEXT_DMA_CRC at 0x2180. Leave optional CRC off
						 * until the address-based notifier is implemented. */
						if (!nvdisp_core_is_c9_plus(dev)) {
							struct nv_rs_modeset_dma_buf *crc_buf =
								&dev->heads[h].crc_notifier_buf;
							u32 h_crc_mem = NV_KMS_H_CRC_MEM_BASE + h;
							u32 h_crc_ctx = NV_KMS_H_CRC_CTX_BASE + h;
							const char *crc_step = "CRC notifier DMA alloc";

							st = 0;
							rc = nv_rs_modeset_dma_alloc(dev->gpu_id,
										     PAGE_SIZE, crc_buf);
							if (rc == 0) {
								memset(crc_buf->cpu_va, 0, crc_buf->size);
								crc_step = "CRC notifier ctxdma";
								st = kms_register_sysmem_ctxdma(
									dev, h_client, h_crc_mem,
									h_crc_ctx, crc_buf);
								if (st == 0) {
									crc_step = "CRC notifier bind";
									st = nv_rs_modeset_gsp_bind_ctxdma(
										dev->gpu_id, h_client,
										NV_KMS_H_CORE_CH, h_crc_ctx);
								}
								if (st != 0)
									nv_rs_modeset_dma_free(crc_buf);
							}
							if (rc == 0 && st == 0) {
								dev->heads[h].crc_notifier_ctxdma =
									h_crc_ctx;
								dev->heads[h].crc_notifier_ready =
									true;
							} else {
								KMS_STEP_FAILED(crc_step, st, rc);
								pr_warn("nvidia_rs_modeset: head %u: %s failed rc=0x%x err=%d; no CRC capture\n",
									h, crc_step, st, rc);
							}
						}
					} else {
						KMS_STEP_FAILED("window channel alloc", st, 0);
						break;
					}
					if (dev->caps.cursor_channel_class != 0) {
						memset(&cur_p, 0, sizeof(cur_p));
						cur_p.channel_instance = h;
						st = kms_rm_alloc(h_client, NV_KMS_H_NVDISPLAY,
								  NV_KMS_H_CURSOR_CH_BASE + h,
								  dev->caps.cursor_channel_class,
								  &cur_p);
						if (st == 0) {
							dev->cursor_ready[h] = true;
						} else {
							KMS_STEP_FAILED("cursor channel alloc", st, 0);
							pr_warn("nvidia_rs_modeset: head %u: cursor channel alloc failed rc=0x%x\n",
								h, st);
						}
					}
				}
				/* Keep the initialized Core and each allocated Window visible
				 * to teardown even after a later allocation fails. */
				dev->hw_channels_ready = core_init_ok;
				if (core_init_ok && h == head_count)
					ca_capture_boot_route(dev, head_count);
			} else {
				KMS_STEP_FAILED("core channel alloc", st, 0);
				pr_warn("nvidia_rs_modeset: core channel alloc failed rc=0x%x\n", st);
			}
		} else {
			KMS_STEP_FAILED("core push buffer ctxdma", st, 0);
			pr_warn("nvidia_rs_modeset: core push buffer setup (register_mem/alloc_ctxdma) failed rc=0x%x\n",
				st);
		}
	} else if (dev->caps.display_present && dev->caps.core_channel_class != 0 &&
		   dev->caps.window_channel_class != 0) {
		KMS_STEP_FAILED("core push buffer DMA alloc", 0, rc);
		pr_warn("nvidia_rs_modeset: core push buffer DMA alloc failed err=%d\n", rc);
	}

	dev->rm_disp_ready = true;

done:
	pr_info("nvidia_rs_modeset: display session init done: h_client=0x%x notify=%u core=%u win=%u%u%u%u failed=%s rc=0x%x err=%d\n",
		dev->h_client, dev->notify_ready, dev->hw_channels_ready,
		dev->win_ready[0] ? 1U : 0U, dev->win_ready[1] ? 1U : 0U,
		dev->win_ready[2] ? 1U : 0U, dev->win_ready[3] ? 1U : 0U,
		fail_step ? fail_step : "none", fail_rc, fail_err);
	KMS_MARK("done");
#undef KMS_STEP_FAILED
#undef KMS_MARK
}

static struct nv_rs_kms_device *kms_dev_get(struct nv_rs_kms_device *dev)
{
	if (!dev)
		return NULL;
	mutex_lock(&nv_rs_kms_lock);
	if (dev->refcount == 0 || kms_dev_removing_locked(dev)) {
		mutex_unlock(&nv_rs_kms_lock);
		return NULL;
	}
	dev->refcount++;
	mutex_unlock(&nv_rs_kms_lock);
	return dev;
}

static void kms_cancel_vblank_waiters(struct nv_rs_kms_device *dev,
				      struct nv_rs_modeset_file *owner_file,
				      u32 owner_device_handle, bool all)
{
	LIST_HEAD(dropped);
	struct nv_rs_vblank_waiter *w, *tmp;
	int i;

	if (!dev)
		return;
	mutex_lock(&nv_rs_kms_lock);
	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
		list_for_each_entry_safe(w, tmp, &dev->heads[i].vblank_waiters, link) {
			if (all ||
			    (w->owner_file == owner_file &&
			     (owner_device_handle == 0 ||
			      w->owner_device_handle == owner_device_handle))) {
				list_move_tail(&w->link, &dropped);
				if (atomic_dec_and_test(&dev->heads[i].vblank_waiters_count) &&
				    !dev->gpu_id)
					kms_virtual_last_waiter_cancelled(&dev->heads[i]);
			}
		}
	}
	mutex_unlock(&nv_rs_kms_lock);

	list_for_each_entry_safe(w, tmp, &dropped, link) {
		list_del(&w->link);
		if (w->ev_filp)
			fput(w->ev_filp);
		kfree(w);
	}

	/* Wait for any in-flight worker delivery pass that already detached a waiter
	 * for this device handle before FREE_DEVICE returns (without disturbing other
	 * clients' queued waiters). */
	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
		mutex_lock(&dev->heads[i].vblank_deliver_lock);
		mutex_unlock(&dev->heads[i].vblank_deliver_lock);
	}
}

/* Map the NvDisplay user area (0x680000..0x6e0000: Core, Window, WindowImm,
 * CursorImm).  kms_init_rm_display_session() programs the core channel and
 * aligns the window push-buffer PUT against the inherited GET, so the mapping
 * must exist before that call -- upstream maps it later only because its
 * display session never touches disp_bar0. */
static void kms_map_disp_bar0(struct nv_rs_kms_device *dev)
{
	if (!dev->caps.display_present || dev->caps.bar0_phys == 0 ||
	    dev->caps.bar0_size < (NV_UDISP_NVDISP_CORE_BASE + 0x60000ULL))
		return;
	/* Guard each mapping by its own pointer: a retry after only one of the
	 * two ioremaps failed must not throw away the mapping that worked. */
	if (!dev->disp_bar0)
		dev->disp_bar0 = ioremap(dev->caps.bar0_phys + NV_UDISP_NVDISP_CORE_BASE,
					 0x60000UL);
	if (!dev->disp_fe)
		dev->disp_fe = ioremap(dev->caps.bar0_phys + 0x600000ULL, 0x40000UL);
}

/* Drops both mappings of kms_map_disp_bar0(). */
static void kms_unmap_disp_bar0(struct nv_rs_kms_device *dev)
{
	if (dev->disp_bar0) {
		iounmap(dev->disp_bar0);
		dev->disp_bar0 = NULL;
	}
	if (dev->disp_fe) {
		iounmap(dev->disp_fe);
		dev->disp_fe = NULL;
	}
}

static void kms_dp_retain_masks_locked(u32 gpu_id, u32 sink, u32 fec,
				       u32 fec_ready)
{
	struct nv_rs_kms_retained_dsc_cleanup *dst = NULL;
	struct nv_rs_kms_device *live;
	u32 i;

	if ((sink | fec | fec_ready) == 0U)
		return;
	/* If a live device for this GPU already holds an active RM client,
	 * deliver newly-retired masks directly so it never misses them. */
	list_for_each_entry(live, &nv_rs_kms_devices, link) {
		if (live->gpu_id == gpu_id && live->refcount > 0 && live->h_client != 0U) {
			live->dsc_teardown_sink_mask |= sink;
			live->dsc_teardown_fec_mask |= fec;
			live->dsc_teardown_fec_ready_mask |= fec_ready;
			live->heads[0].hw_pending_cleanup_dpy_mask |= sink | fec | fec_ready;
			live->dsc_teardown_gen++;
			return;
		}
	}
	for (i = 0; i < NV_RS_KMS_MAX_RETAINED_DSC; i++) {
		if (nv_rs_retained_dsc_cleanups[i].active &&
		    nv_rs_retained_dsc_cleanups[i].gpu_id == gpu_id) {
			dst = &nv_rs_retained_dsc_cleanups[i];
			break;
		}
		if (!nv_rs_retained_dsc_cleanups[i].active && !dst)
			dst = &nv_rs_retained_dsc_cleanups[i];
	}
	if (dst) {
		dst->active = true;
		dst->gpu_id = gpu_id;
		dst->sink_mask |= sink;
		dst->fec_mask |= fec;
		dst->fec_ready_mask |= fec_ready;
	}
}

static void kms_dp_retain_pending_cleanups(struct nv_rs_kms_device *dev,
					   u32 exclude_mask)
{
	u32 sink, fec, fec_ready;

	if (!dev)
		return;
	mutex_lock(&nv_rs_kms_lock);
	sink = dev->dsc_teardown_sink_mask & ~exclude_mask;
	fec = dev->dsc_teardown_fec_mask & ~exclude_mask;
	fec_ready = dev->dsc_teardown_fec_ready_mask & ~exclude_mask;
	kms_dp_retain_masks_locked(dev->gpu_id, sink, fec, fec_ready);
	dev->dsc_teardown_sink_mask &= exclude_mask;
	dev->dsc_teardown_fec_mask &= exclude_mask;
	dev->dsc_teardown_fec_ready_mask &= exclude_mask;
	mutex_unlock(&nv_rs_kms_lock);
}

/* The client is gone: either the firmware confirmed its free or the teardown of its GPU confirmed
 * the firmware stopped.  The record can go, but the sink-side work it still holds cannot: a stopped
 * firmware proves nothing about whether the monitor was told to disable DSC or FEC,
 * so those masks move to the retained-DSC table where the next device on this GPU adopts them
 * and retries the link work.  The caller has already marked the record retiring and linked it into
 * the retiring list, so a concurrent open cannot pick the same record. */
static void kms_bar1_restore_cursor_del_locked(struct nv_rs_kms_device *dev,
					       struct nv_rs_kms_mem_entry *entry)
{
	if (dev && dev->bar1_restore_next == entry)
		dev->bar1_restore_next = (entry->link.next == &dev->mem_list) ?
			NULL : list_next_entry(entry, link);
}

static void kms_bar1_restore_reset_dev_locked(struct nv_rs_kms_device *dev)
{
	dev->bar1_restore_pass = 0;
	dev->bar1_restore_next = NULL;
	dev->bar1_restore_done = false;
	dev->bar1_restore_retry_needed = false;
}

static void kms_release_retained_mem_list(struct list_head *list, u32 gpu_id);

static void kms_retained_session_release(struct nv_rs_kms_retained_session *s)
{
	unsigned long flags;
	int i;

	mutex_lock(&nv_rs_kms_lock);
	spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
	list_del_init(&s->retiring_link);
	spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
	list_del_init(&s->link);
	kms_dp_retain_masks_locked(s->gpu_id, s->unquiesced_sink_mask,
				   s->unquiesced_fec_mask,
				   s->unquiesced_fec_ready_mask);
	mutex_unlock(&nv_rs_kms_lock);
	if (s->core_pb.os_handle)
		nv_rs_modeset_dma_free(&s->core_pb);
	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
		if (s->crc_notifier_buf[i].os_handle)
			nv_rs_modeset_dma_free(&s->crc_notifier_buf[i]);
		if (s->win_pb[i].os_handle)
			nv_rs_modeset_dma_free(&s->win_pb[i]);
	}
	kms_release_retained_mem_list(&s->retained_mem_list, s->gpu_id);
	/* One free covers the whole client, so any buffer the core module still holds
	 * for it is free too: a second free of the same handle would only come back
	 * invalid and leave those buffers parked. */
	nv_rs_modeset_dma_release_client(s->gpu_id, s->h_client);
	kfree(s);
}

/* Releases the retained records of a GPU whose teardown confirmed that the firmware stopped.  The
 * verdict means the handles of that generation are dead, so freeing one of them can only answer
 * INVALID_OBJECT_HANDLE; a record that keeps such a handle would answer -EBUSY to every reopen,
 * because local retirement gives a record up only on a confirmed free.
 *
 * The caller must hold nv_rs_kms_open_lock, and that is what binds the verdict to these records: a
 * session is created and closed only under that mutex, and the reclaimer that consumes the verdict
 * runs inside the open it belongs to, also under it.  With the mutex held no successor session can
 * start, close, or consume the verdict, so every record this scan sees predates the verdict that is
 * about to release it.
 *
 * Returns false when a record of this GPU was left behind because another caller is retiring it.
 * The caller then has to wait and scan again: a record can hold buffers without holding any sink
 * mask, so the -EBUSY gate would not see it, the open would go on to spend the verdict in the
 * reclaimer, and the stopped path would never release that record again.  Reading the verdict without the mutex, as the first version did, let a
 * second opener retire the old records, consume the verdict itself, open, close and publish a fresh
 * record while the first opener was paused -- and that fresh record was then released with DMA
 * buffers its own firmware still owned. */
static bool kms_release_stopped_retained_sessions(u32 gpu_id)
{
	if (gpu_id == 0U || !nv_rs_modeset_dma_gpu_stop_confirmed(gpu_id))
		return true;

	for (;;) {
		struct nv_rs_kms_retained_session *s, *victim = NULL;
		unsigned long flags;

		mutex_lock(&nv_rs_kms_lock);
		list_for_each_entry(s, &nv_rs_retained_session_list, link) {
			/* A retry on the lockless path may already be freeing this record; it
			 * holds no open lock, so the scan has to skip it instead of linking
			 * retiring_link a second time.  The skip is reported to the caller,
			 * which waits for that retry and scans again before the verdict can be
			 * spent. */
			if (s->gpu_id == gpu_id && !s->retiring) {
				victim = s;
				break;
			}
		}
		if (victim) {
			victim->retiring = true;
			spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
			list_add_tail(&victim->retiring_link,
				      &nv_rs_kms_retiring_sessions);
			spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
		}
		mutex_unlock(&nv_rs_kms_lock);
		if (!victim) {
			/* Nothing selectable, but a record of this GPU may still exist under
			 * another caller's retirement.  Report that instead of claiming the set
			 * is settled: the caller must not let the reclaimer spend the verdict
			 * while such a record can come back into the scan. */
			mutex_lock(&nv_rs_kms_lock);
			list_for_each_entry(s, &nv_rs_retained_session_list, link) {
				if (s->gpu_id == gpu_id && s->retiring) {
					mutex_unlock(&nv_rs_kms_lock);
					return false;
				}
			}
			mutex_unlock(&nv_rs_kms_lock);
			return true;
		}
		pr_info("nvidia_rs_modeset: gpu %u firmware confirmed stopped, releasing retained client 0x%x without an RM free\n",
			gpu_id, victim->h_client);
		kms_retained_session_release(victim);
		wake_up_all(&nv_rs_kms_close_wq);
	}
}

static void kms_retire_retained_sessions(u32 gpu_id, bool filter_gpu)
{
	u64 cursor_seq = 0ULL;
	u64 limit_seq = 0ULL;
	bool have_limit = false;

	for (;;) {
		struct nv_rs_kms_retained_session *s, *target = NULL;
		u64 target_seq = U64_MAX;
		u32 h_client = 0U, st;

		mutex_lock(&nv_rs_kms_lock);
		if (!have_limit) {
			list_for_each_entry(s, &nv_rs_retained_session_list, link) {
				if (s->seq == 0ULL)
					s->seq = (u64)atomic64_inc_return(&nv_rs_retire_seq_gen);
				if (s->seq > limit_seq)
					limit_seq = s->seq;
			}
			have_limit = true;
		}
		list_for_each_entry(s, &nv_rs_retained_session_list, link) {
			if (s->seq == 0ULL)
				s->seq = (u64)atomic64_inc_return(&nv_rs_retire_seq_gen);
			if (filter_gpu && s->gpu_id != gpu_id)
				continue;
			if (s->retiring || s->seq <= cursor_seq || s->seq > limit_seq)
				continue;
			if (s->seq < target_seq) {
				target = s;
				target_seq = s->seq;
			}
		}
		if (target) {
			unsigned long flags;

			target->retiring = true;
			spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
			list_add_tail(&target->retiring_link, &nv_rs_kms_retiring_sessions);
			spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
			cursor_seq = target_seq;
			h_client = target->h_client;
		}
		mutex_unlock(&nv_rs_kms_lock);
		if (!target)
			break;
		if (target->kep_unquiesced) {
			if (kms_kepler_quarantine_process(target->gpu_id) != 0) {
				unsigned long flags;

				mutex_lock(&nv_rs_kms_lock);
				spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
				list_del_init(&target->retiring_link);
				spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
				target->retiring = false;
				mutex_unlock(&nv_rs_kms_lock);
				cursor_seq = target_seq;
				wake_up_all(&nv_rs_kms_close_wq);
				continue;
			}
			kms_kepler_retained_mem_process(target->gpu_id);
			mutex_lock(&nv_rs_kms_lock);
			target->kep_unquiesced = false;
			mutex_unlock(&nv_rs_kms_lock);
		}

		st = kms_rm_free_status(h_client, 0, h_client);
		if (st == 0U || st == 0x57U /* NV_ERR_OBJECT_NOT_FOUND */) {
			kms_retained_session_release(target);
		} else {
			unsigned long flags;

			mutex_lock(&nv_rs_kms_lock);
			spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
			list_del_init(&target->retiring_link);
			spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
			target->retiring = false;
			mutex_unlock(&nv_rs_kms_lock);
		}
		wake_up_all(&nv_rs_kms_close_wq);
	}
}

static bool kms_has_retiring_session_locked(u32 gpu_id)
{
	struct nv_rs_kms_retained_session *s;

	list_for_each_entry(s, &nv_rs_retained_session_list, link) {
		if (s->gpu_id == gpu_id && s->retiring)
			return true;
	}
	return false;
}

static bool kms_has_retiring_session(u32 gpu_id)
{
	struct nv_rs_kms_retained_session *s;
	unsigned long flags;
	bool found = false;

	spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
	list_for_each_entry(s, &nv_rs_kms_retiring_sessions, retiring_link) {
		if (s->gpu_id == gpu_id) {
			found = true;
			break;
		}
	}
	spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
	return found;
}

static bool kms_has_unquiesced_retained_session_locked(u32 gpu_id)
{
	struct nv_rs_kms_retained_session *s;

	list_for_each_entry(s, &nv_rs_retained_session_list, link) {
		if (s->gpu_id == gpu_id &&
		    (s->kep_unquiesced ||
		     (s->unquiesced_sink_mask | s->unquiesced_fec_mask |
		      s->unquiesced_fec_ready_mask) != 0U))
			return true;
	}
	return false;
}

static void kms_dp_adopt_retained_cleanups_locked(struct nv_rs_kms_device *dev)
{
	u32 i;

	if (!dev)
		return;
	for (i = 0; i < NV_RS_KMS_MAX_RETAINED_DSC; i++) {
		struct nv_rs_kms_retained_dsc_cleanup *r =
			&nv_rs_retained_dsc_cleanups[i];

		if (!r->active || r->gpu_id != dev->gpu_id)
			continue;
		dev->dsc_teardown_sink_mask |= r->sink_mask;
		dev->dsc_teardown_fec_mask |= r->fec_mask;
		dev->dsc_teardown_fec_ready_mask |= r->fec_ready_mask;
		dev->heads[0].hw_pending_cleanup_dpy_mask |=
			r->sink_mask | r->fec_mask | r->fec_ready_mask;
		if ((r->sink_mask | r->fec_mask | r->fec_ready_mask) != 0U)
			dev->dsc_teardown_gen++;
		memset(r, 0, sizeof(*r));
	}
}

static bool kms_has_closing_device(u32 gpu_id)
{
	struct nv_rs_kms_device *cdev;
	unsigned long flags;
	bool found = false;

	spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
	list_for_each_entry(cdev, &nv_rs_kms_closing_devices, closing_link) {
		if (cdev->gpu_id == gpu_id) {
			found = true;
			break;
		}
	}
	spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
	return found;
}

/*
 * Kepler pre-GSP EVO restore (REA §B9.1). B1 rebuilds only what a nouveau
 * unbind cleared, reusing the surviving trained DP link and powered panel. It
 * refuses unless the display instance pointer is still live, which proves the
 * card was left in the exact post-unbind state B1 was derived for.
 */
static u32 kep_ramht_hash9(u32 chid, u32 handle)
{
	u32 hash = 0;

	while (handle) {
		hash ^= handle & ((1U << NV_KEP_RAMHT_BITS) - 1U);
		handle >>= NV_KEP_RAMHT_BITS;
	}
	hash ^= chid << (NV_KEP_RAMHT_BITS - 4U);
	return hash;
}

static int kep_ramht_insert(void __iomem *inst, u32 *used, u32 *nused,
			    u32 chid, u32 handle, u32 obj_off)
{
	u32 slot = kep_ramht_hash9(chid, handle);
	u32 context = (obj_off << 9) | (chid << 27) | 1U;
	u32 probes;

	for (probes = 0; probes < NV_KEP_RAMHT_SLOTS; probes++) {
		u32 i;
		bool busy = false;

		for (i = 0; i < *nused; i++) {
			if (used[i] == slot) {
				busy = true;
				break;			}
		}
		if (!busy) {
			writel(handle, inst + slot * 8U);
			writel(context, inst + slot * 8U + 4U);
			used[(*nused)++] = slot;
			return 0;
		}
		if (++slot >= NV_KEP_RAMHT_SLOTS)
			slot = 0;
	}
	return -ENOSPC;
}

static void kep_ctxdma_write(void __iomem *inst, u32 off, u32 flags0,
			     u32 start8, u32 limit8)
{
	writel(flags0, inst + off + 0x00U);
	writel(start8, inst + off + 0x04U);   /* start >> 8 */
	writel(limit8, inst + off + 0x08U);   /* limit >> 8 */
	writel(0U, inst + off + 0x0cU);
	writel(0U, inst + off + 0x10U);
	writel(0U, inst + off + 0x14U);
	wmb();
}

/* Bind one VRAM-backed notifier/context-DMA object into the fresh display
 * instance: RAMHT slot plus its 24-byte gf119 ctxdma (VRAM, page SP).  Shared
 * by the optional head CRC notifier and the mandatory core completion notifier
 * so both use the same identity/range encoding. */
static int kep_bind_vram_ctxdma(void __iomem *inst, u32 *used, u32 *nused,
				u32 chid, u32 handle, u32 ctx_off,
				u64 vram, u32 size)
{
	int rc;

	rc = kep_ramht_insert(inst, used, nused, chid, handle, ctx_off);
	if (rc != 0)
		return rc;
	kep_ctxdma_write(inst, ctx_off, 0x00000049U,
			 (u32)(vram >> 8),
			 (u32)((vram + size - 1U) >> 8));
	return 0;
}

/* Poll a register until (value & mask) == want within nouveau's 2000 ms budget
 * (nvkm_msec parity). B1's earlier 2000 x udelay(1) was only ~4 ms, which a DP
 * power-up can exceed; poll finely for the first ~200 us, then sleep to the
 * full budget. True = match in budget. Shared by the SOR power-up sequence
 * and the gf119 vbios-steal handshake. */
static bool kep_reg_mask_wait(void __iomem *reg, u32 mask, u32 want)
{
	u32 i;
	for (i = 0; i < 2000U; i++) {
		if ((readl(reg) & mask) == want)
			return true;
		if (i < 200U)
			udelay(1);
		else
			msleep(1);
	}
	return false;
}

static bool kep_bit_clear_wait(void __iomem *reg, u32 bit)
{
	return kep_reg_mask_wait(reg, bit, 0U);
}

/* gf119_sor_dp.lanes: logical link lane i is driven by hardware lane lanes[i]. */
static const u8 kep_dp_lane_map[4] = { 2U, 1U, 0U, 3U };
/* g94_sor_dp_power(nr) -- power the DP link's physical lanes:
 *
 *   for (i = 0; i < nr; i++) mask |= 1 << lanes[i];
 *   nvkm_mask(0x61c130 + loff, 0x0000000f, mask);
 *   nvkm_mask(0x61c034 + soff, 0x80000000, 0x80000000);   // wait bit31 clear
 *
 * plus the lane field of gf119_sor_dp_links (0x61c10c bits 20:16 = (1<<nr)-1).
 * nouveau runs links() then power() right before it trains a DP link, and the
 * unbind only powers the lanes down, so this is the one step of the recorded
 * link state B1 has to redo. Everything else in the trained window (drive
 * 0x61d118 = 0x25252525, emphasis 0x61d120 = 0x0f0f0f0f, pre-emphasis bits of
 * 0x61d130, 0x61d13c) survived the unbind and already matches the healthy
 * baseline; 0x61d130's lane mask is the sole word that reads back empty.
 *
 * The bitmap at 0x61c130 is the same physical-lane numbering the DP DPCD
 * training uses, which is why it is not simply (1 << nr) - 1. */
/* Run-42: the SOR2 window reads all-zero after the commit, while the same
 * words read back programmed microseconds earlier inside link_up (run-41:
 * dpctrl 0xf4001 at 61.307498, 0x0 at 61.308038). Two explanations fit -- a
 * write in between powers the block down, or the aperture is gated and the
 * reads are unreliable -- and they need different fixes. This tap prints the
 * discriminating word set plus a repeated read of dpctrl (so one sample cannot
 * hide an unstable aperture) around every write on the SOR path. Read-only. */
static void kep_sor_tap(struct nv_rs_kms_device *dev, const char *site, u32 reg)
{
	void __iomem *b = dev->kep_bar0 + NV_KEP_SOR_CTRL(dev->kep_sor);

	pr_info("nvidia_rs_modeset: Kepler B1 sor tap %s %#06x win %#x/%#x/%#x/%#x p2 %#x/%#x dp %#x/%#x/%#x clk %#x/%#x\n",
		site, reg,
		readl(b + 0x000U), readl(b + 0x004U),
		readl(b + 0x008U), readl(b + 0x00cU),
		readl(b + 0x030U), readl(b + 0x034U),
		readl(b + 0x10cU), readl(b + 0x110U), readl(b + 0x118U),
		readl(dev->kep_bar0 + NV_KEP_SOR_CLOCK(dev->kep_sor)),
		readl(b + 0x10cU));
}

/* g94_sor_dp_power's physical-lane half: mask the logical lanes into
 * 0x61c130+loff, then pulse 0x61c034+soff bit 31 and wait for the sequencer.
 * Shared by the legacy kep_sor_dp_power tail and the run-52 VBIOS script path
 * (which programs the dpctrl lane count separately, as gf119_sor_dp_links
 * does, before calling this). */
static void kep_dp_lane_power(struct nv_rs_kms_device *dev, u32 nr)
{
	void __iomem *lane = dev->kep_bar0 + NV_KEP_SOR_LANE(dev->kep_sor);
	void __iomem *trig = dev->kep_bar0 + NV_KEP_SOR_LANE_TRIG(dev->kep_sor);
	u32 mask = 0U;
	u32 i;

	if (nr == 0U)
		return;
	if (nr > 4U)
		nr = 4U;
	for (i = 0; i < nr; i++)
		mask |= 1U << kep_dp_lane_map[i];

	writel((readl(lane) & ~0x0000000fU) | mask, lane);
	writel(readl(trig) | 0x80000000U, trig);
	if (!kep_bit_clear_wait(trig, 0x80000000U))
		pr_warn("nvidia_rs_modeset: Kepler B1 dp lane power: SOR%u lane handshake stuck (%#x)\n",
			dev->kep_sor, readl(trig));
}

static void kep_sor_dp_power(struct nv_rs_kms_device *dev)
{
	void __iomem *dpctrl = dev->kep_bar0 + NV_KEP_SOR_DPCTRL(dev->kep_sor);
	void __iomem *lane = dev->kep_bar0 + NV_KEP_SOR_LANE(dev->kep_sor);
	void __iomem *trig = dev->kep_bar0 + NV_KEP_SOR_LANE_TRIG(dev->kep_sor);
	u32 nr = kep_dp_lanes;
	u32 v;

	if (!kep_dp_power)
		return;
	if (nr == 0U)
		return;
	if (nr > 4U)
		nr = 4U;

	/* gf119_sor_dp_links: lane count only, the ef/mst bits are left as read. */
	kep_sor_tap(dev, "dp-power-in", 0U);
	v = readl(dpctrl);
	writel((v & ~0x001f0000U) | (((1U << nr) - 1U) << 16U), dpctrl);
	kep_dp_lane_power(dev, nr);
	kep_sor_tap(dev, "dp-power-lane", 0U);
	pr_info("nvidia_rs_modeset: Kepler B1 sor dp power: SOR%u %u lanes dpctrl %#x lane %#x trig %#x\n",
		dev->kep_sor, nr, readl(dpctrl), readl(lane), readl(trig));
}

/* Enable the DP output of the selected SOR, and its head-side mirror.
 *
 * Run-21 (mbp113 2026-12-15, kep_go battery) isolated this as the raster gate:
 * the head was fully latched (arm == asy, ctrl/raster/sync/blank identical to
 * the bound-healthy baseline), VPLL0 and the RG divider matched, the SOR clock
 * and power words matched, and rgpos still read 0/0 -- until bit 0 of 0x61c10c
 * was set, at which point the RG started scanning within the same 20 ms probe
 * (0x616310's idle bit cleared and 0x616340/0x616344 began counting). The
 * head-side mirror 0x616600 bit 0 was still clear at that moment, so the SOR
 * bit alone is what the raster needs; both are written because the bound-healthy
 * baseline holds both, and because RM's own enable path (_nv038003rm, which
 * does reg | 1 on 0x616600 + head*0x800) sets the head copy too.
 *
 * Why it is clear after an unbind: the SOR power-down path clears it
 * (g94_sor_dp_power masks 0x61c10c bit 0 to 0 before powering the lanes down,
 * and the VBIOS OffInt2 script for this panel's output writes 0x61c00c bit 0).
 * Only g94's TMDS-only war_2 and RM's enable path set it back, and neither runs
 * in a fresh B1 bring-up, so a bound-healthy boot keeps the bit the VBIOS left
 * while a B1 bring-up inherits it clear. */
static void kep_sor_dp_enable(struct nv_rs_kms_device *dev)
{
	void __iomem *dpctrl = dev->kep_bar0 + NV_KEP_SOR_DPCTRL(dev->kep_sor);
	void __iomem *hdp = dev->kep_bar0 + NV_KEP_HEAD_DPCTRL(dev->kep_sor_head);

	if (!kep_dp_enable)
		return;

	kep_sor_tap(dev, "dp-enable-in", 0U);
	writel(readl(dpctrl) | 0x00000001U, dpctrl);
	writel(readl(hdp) | 0x00000001U, hdp);
	kep_sor_tap(dev, "dp-enable-out", 0U);
	pr_info("nvidia_rs_modeset: Kepler B1 sor dp enable: SOR%u head%u dpctrl %#x head dp %#x\n",
		dev->kep_sor, dev->kep_sor_head, readl(dpctrl), readl(hdp));
}

/* Run-34: is the SOR actually transmitting?  Every other stage is proven --
 * the raster generator runs (run-21/22), the sink is awake and holds a trained
 * link (run-32/33), the head fetches and checksums the committed surface
 * (run-28 CRC proof) -- so the open question is whether the SOR emits symbols
 * at all.  The words below are set by hardware, not by this driver: with the
 * eDP link up the bound-healthy baseline reads 0x61d140 = 0x00000003 and
 * 0x61d1e0 = 0x00000200, while an idle SOR (SOR0/DP-1, disconnected) reads 0
 * for both, so they do discriminate.  0x61c140 / 0x61c1b8 / 0x61c1e4 are the
 * words 470's _nv038275rm / _nv038303rm / _nv038411rm read back after a link
 * enable, which makes a zero there the missing pre-transmit step rather than a
 * timing or mode problem.  Logged only: no writes, no gating. */
static void kep_sor_dp_status(struct nv_rs_kms_device *dev, u32 head,
			      const char *site)
{
	void __iomem *sor = dev->kep_bar0 + NV_KEP_SOR_W(dev->kep_sor, 0U);
	void __iomem *hdp = dev->kep_bar0 + NV_KEP_HEAD_DPCTRL(head);

	pr_info("nvidia_rs_modeset: Kepler B1 sor%u dp %s power: %#x/%#x/%#x/%#x/%#x lane %#x/%#x/%#x\n",
		dev->kep_sor, site,
		readl(sor + 0x004U), readl(sor + 0x008U), readl(sor + 0x00cU),
		readl(sor + 0x010U), readl(sor + 0x014U),
		readl(sor + 0x02cU), readl(sor + 0x030U), readl(sor + 0x034U));
	pr_info("nvidia_rs_modeset: Kepler B1 sor%u dp %s link: ctrl %#x pattern %#x drv %#x/%#x emph %#x/%#x\n",
		dev->kep_sor, site,
		readl(sor + 0x10cU), readl(sor + 0x110U),
		readl(sor + 0x118U), readl(sor + 0x11cU),
		readl(sor + 0x120U), readl(sor + 0x12cU));
	pr_info("nvidia_rs_modeset: Kepler B1 sor%u dp %s tx: %#x/%#x/%#x/%#x/%#x head dp %#x\n",
		dev->kep_sor, site,
		readl(sor + 0x130U), readl(sor + 0x138U), readl(sor + 0x140U),
		readl(sor + 0x144U), readl(sor + 0x1e0U), readl(hdp));
}

/* Kepler DP AUX channel + DPCD readback (nvkm's g94/gf119 i2c aux block, which
 * gf119_i2c_aux_new selects with the same xfer routine). The AUX engine sits
 * *outside* the 0x600000 display window at BAR0 0x00e4c0 + ch*0x50, so it gets
 * its own mapping; run-28 showed why it is needed at all: the head fetches and
 * checksums the committed surface (kep_crc_probe) while the panel stays black
 * with the backlight on, and only the sink's own registers can say whether the
 * sink is powered, trained and receiving a stream.
 *
 * Transaction (nvkm subdev/i2c/auxg94.c + auxch.c):
 *   1. pad mode -> AUX: 0x00e500 + ch*0x50 bits 1:0 = 2, bits 15:14 clear, and
 *      0x00e50c + ch*0x50 bit 0 clear (nvkm_i2c_pad_mode(NVKM_I2C_PAD_AUX));
 *   2. wait for the channel to be idle (ctrl bits 16, 24, 25 clear), grab it
 *      (bits 21:20 = 0x1 and 0x03000000 reading back 0x01000000);
 *   3. stat bit 28 is "sink not detected"; without it no transaction can work;
 *   4. a write pushes up to 16 bytes into 0x00e4c0 + ch*0x50; the address goes
 *      to 0x00e4e0 and ctrl gets cmd = type << 12 (9 = native read, 8 = native
 *      write) and size-1 in bits 8:0 (bit 8 set for a zero-length request);
 *   5. the request is the ctrl word with bit 16 set, polled clear (bit 16), and
 *      0x00e4e8 reports the result: bits 19:16 = 0x8 (ack) or 0x2 (nack but
 *      complete) are OK, bit 8 is a timeout and bits 11:9 an error. A read takes
 *      its payload from 0x00e4d0 and the byte count from stat bits 4:0. */
/* Display diagnostics window: the GPIO block (0xd600..0xd800) and the AUX
 * block (0xe4c0..0xe5ff) both sit below the 0x600000 display window, so
 * kep_dpcd_probe maps the low end of BAR0 and every offset below is an
 * absolute BAR0 offset that addresses `kep_aux` directly. The run-29 probe
 * mapped only 0xe000..0xf000 and then added these absolute offsets on top of
 * that base, so its reads and writes landed in an unrelated vmalloc region
 * around BAR0 0x1c4xx; that run's "no AUX channel answered" verdict was an
 * artifact of the bad mapping, not evidence about the sink. */
#define NV_KEP_DIAG_SIZE       0x0000f000U
/* gf119 GPIO (nvkm/subdev/gpio/gf119.c): per-line drive/sense register at
 * 0xd610 + line*4, bit 13 = dir^1 (1 = output), bit 12 = out, bit 14 = sense;
 * 0xd604 bit 0 latches a drive change; gf119_gpio_reset also fills the low
 * byte of each line register from the VBIOS entry's unk0 and writes VBIOS
 * unk1 lines into the 0xd740 table. This board's VBIOS GPIO table (ver 0x41,
 * 32 entries of 5 bytes at DCB+0x0a) has PANEL_POWER (func 0x01) on line 3
 * with defs=1, and a healthy boot keeps 0xd61c = 0x00007000 (out=1) even with
 * the console blanked. */
#define NV_KEP_GPIO_DRV(l)     (0x0000d610U + (l) * 4U)
#define NV_KEP_GPIO_CTL        0x0000d600U
#define NV_KEP_GPIO_UPD        0x0000d604U
#define NV_KEP_GPIO_TABLE      0x0000d740U
#define NV_KEP_GPIO_LINES      16U   /* lines 0..15 logged; panel power is 3 */
#define NV_KEP_GPIO_PANEL_LINE 3U
#define NV_KEP_AUX_ADDR(ch)    (0x0000e4e0U + (ch) * 0x50U)
#define NV_KEP_AUX_CTRL(ch)    (0x0000e4e4U + (ch) * 0x50U)
#define NV_KEP_AUX_STAT(ch)    (0x0000e4e8U + (ch) * 0x50U)
#define NV_KEP_AUX_WR(ch, i)   (0x0000e4c0U + (ch) * 0x50U + (i))
#define NV_KEP_AUX_RD(ch, i)   (0x0000e4d0U + (ch) * 0x50U + (i))
#define NV_KEP_AUX_PAD(ch)     (0x0000e500U + (ch) * 0x50U)
#define NV_KEP_AUX_PAD_OFF(ch) (0x0000e50cU + (ch) * 0x50U)
#define NV_KEP_AUX_CMD_WRITE   0x08U
#define NV_KEP_AUX_CMD_READ    0x09U
#define NV_KEP_AUX_MAX         16U
#define NV_KEP_AUX_TIMEOUT     2000U   /* ~2 ms, nvkm's budget */

/* Put one SOR's pad in AUX mode (nvkm_i2c_pad_mode(NVKM_I2C_PAD_AUX)) and leave
 * it there: nvkm keeps the pad in AUX mode while the output is live and only
 * powers the pad down when the pad is released. */
static void kep_aux_pad_mode(struct nv_rs_kms_device *dev, u32 ch)
{
	void __iomem *aux = dev->kep_aux;

	writel((readl(aux + NV_KEP_AUX_PAD(ch)) & ~0x0000c003U) | 0x00000002U,
	       aux + NV_KEP_AUX_PAD(ch));
	writel(readl(aux + NV_KEP_AUX_PAD_OFF(ch)) & ~0x00000001U,
	       aux + NV_KEP_AUX_PAD_OFF(ch));
}

/* One AUX transaction. `data` is up to NV_KEP_AUX_MAX bytes; on return *len is
 * the byte count the sink reported (read) or unchanged (write). Returns 0 on a
 * successful transaction, otherwise a negative errno. The hardware always
 * moves a 16-byte register block, but only the requested `req` bytes are ever
 * stored into `data`: callers such as kep_dpcd_rmw8 and kep_dp_sense pass
 * 1..3-byte fields, and writing the full block past them corrupts the stack
 * (run-62 panicked with stack-protector in kep_dpcd_rmw8). */
static int kep_aux_xfer(struct nv_rs_kms_device *dev, u32 ch, bool read,
			u32 addr, u8 *data, u8 *len)
{
	void __iomem *aux = dev->kep_aux;
	u32 ctrl = 0U, stat = 0U, tries = 0U;
	u8 req = *len;
	u8 retries = 0U;
	int rc = -EIO;

	if (!aux)
		return -ENODEV;
	if (req > NV_KEP_AUX_MAX)
		req = NV_KEP_AUX_MAX;

	for (tries = 0U; tries < NV_KEP_AUX_TIMEOUT; tries++) {
		ctrl = readl(aux + NV_KEP_AUX_CTRL(ch));
		if ((ctrl & 0x03010000U) == 0U)
			break;
		udelay(1);
	}
	if (tries == NV_KEP_AUX_TIMEOUT)
		return -EBUSY;

	writel((ctrl & ~0x00300000U) | 0x00100000U, aux + NV_KEP_AUX_CTRL(ch));
	for (tries = 0U; tries < NV_KEP_AUX_TIMEOUT; tries++) {
		ctrl = readl(aux + NV_KEP_AUX_CTRL(ch));
		if ((ctrl & 0x03000000U) == 0x01000000U)
			break;
		udelay(1);
	}
	if (tries == NV_KEP_AUX_TIMEOUT) {
		writel(ctrl & ~0x00310000U, aux + NV_KEP_AUX_CTRL(ch));
		return -EBUSY;
	}

	stat = readl(aux + NV_KEP_AUX_STAT(ch));
	if (!(stat & 0x10000000U)) {
		/* g94_i2c_aux_fini parity: drop the init magic bits (run-30 left
		 * ch0's ctrl at 0x01100000 because nothing cleared them) so the
		 * channel is idle-clean for the next transaction. */
		writel(readl(aux + NV_KEP_AUX_CTRL(ch)) & ~0x00310000U,
		       aux + NV_KEP_AUX_CTRL(ch));
		return -ENXIO;   /* sink not detected: nothing will answer */
	}

	if (!read) {
		u32 i, b;

		/* The register block is 16 bytes wide whatever the transfer is, so
		 * the unused tail is zero-filled rather than left over. */
		for (i = 0; i < NV_KEP_AUX_MAX; i += 4U) {
			u32 word = 0U;

			for (b = 0U; b < 4U && i + b < (u32)req; b++)
				word |= (u32)data[i + b] << (8U * b);
			writel(word, aux + NV_KEP_AUX_WR(ch, i));
		}
	}

	ctrl = readl(aux + NV_KEP_AUX_CTRL(ch)) & ~0x0001f1ffU;
	ctrl |= (read ? NV_KEP_AUX_CMD_READ : NV_KEP_AUX_CMD_WRITE) << 12U;
	ctrl |= req ? (u32)(req - 1U) : 0x100U;
	writel(addr, aux + NV_KEP_AUX_ADDR(ch));

	do {
		writel(0x80000000U | ctrl, aux + NV_KEP_AUX_CTRL(ch));
		writel(ctrl, aux + NV_KEP_AUX_CTRL(ch));
		if (retries)
			udelay(400);

		writel(0x00010000U | ctrl, aux + NV_KEP_AUX_CTRL(ch));
		for (tries = 0U; tries < NV_KEP_AUX_TIMEOUT; tries++) {
			ctrl = readl(aux + NV_KEP_AUX_CTRL(ch));
			if ((ctrl & 0x00010000U) == 0U)
				break;
			udelay(1);
		}
		if (tries == NV_KEP_AUX_TIMEOUT) {
			rc = -ETIMEDOUT;
		} else {
			/* g94_i2c_aux_xfer reads the status here and maps bit 8 to
			 * -ETIMEDOUT and 0xe00 to -EIO; the 0xf0000 response field
			 * (which nouveau retries on when retry=true, but the DP path
			 * always passes retry=false) is not an error by itself. The
			 * caller logs the raw field and judges the transaction by the
			 * data it got: run-29 could not tell because its mapping was
			 * wrong, so keep every raw value here. */
			stat = readl(aux + NV_KEP_AUX_STAT(ch));
			rc = 0;
			if (stat & 0x00000100U)
				rc = -ETIMEDOUT;
			if (stat & 0x00000e00U)
				rc = -EIO;
		}
	} while (rc && retries++ < 32U);

	if (read) {
		u32 i, b;
		u8 got = (u8)(stat & 0x1fU);

		for (i = 0; i < NV_KEP_AUX_MAX; i += 4U) {
			u32 word = readl(aux + NV_KEP_AUX_RD(ch, i));

			for (b = 0U; b < 4U && i + b < (u32)req; b++)
				data[i + b] = (u8)(word >> (8U * b));
		}
		/* A zero-byte or overlong reply cannot advance kep_aux_read() and
		 * would loop forever on the same request; keep accepting valid
		 * short reads that make progress. */
		if (rc == 0 && (got == 0U || got > req))
			rc = -EIO;
		else if (rc == 0)
			*len = got;
	}

	/* g94_i2c_aux_fini parity: clear the init magic (bits 16/20/24) so the
	 * channel is left where a bound driver leaves it. */
	writel(readl(aux + NV_KEP_AUX_CTRL(ch)) & ~0x00310000U,
	       aux + NV_KEP_AUX_CTRL(ch));
	return rc;
}

/* Read `len` DPCD bytes in chunks of NV_KEP_AUX_MAX. */
static int kep_aux_read(struct nv_rs_kms_device *dev, u32 ch, u32 addr,
			u8 *buf, u32 len)
{
	u32 off = 0U;

	while (off < len) {
		u8 chunk = (u8)((len - off) > NV_KEP_AUX_MAX ? NV_KEP_AUX_MAX
							     : (len - off));
		int rc = kep_aux_xfer(dev, ch, true, addr + off, buf + off, &chunk);

		if (rc != 0)
			return rc;
		off += chunk;
	}
	return 0;
}

/* Write `len` DPCD bytes in chunks of NV_KEP_AUX_MAX. Mirror of kep_aux_read;
 * kep_aux_xfer only reads `buf` on the write path, so the chunk pointer walks
 * the same way. */
static int kep_aux_write(struct nv_rs_kms_device *dev, u32 ch, u32 addr,
			u8 *buf, u32 len)
{
	u32 off = 0U;

	while (off < len) {
		u8 chunk = (u8)((len - off) > NV_KEP_AUX_MAX ? NV_KEP_AUX_MAX
							     : (len - off));
		int rc = kep_aux_xfer(dev, ch, false, addr + off, buf + off, &chunk);

		if (rc != 0)
			return rc;
		off += chunk;
	}
	return 0;
}

/* One DPCD byte. The AUX block always moves a 16-byte window but ships the
 * requested length, so a single-byte write is a 1-byte request. Every
 * single-byte DPCD write (training pattern, lane set, eDP power/backlight)
 * goes through here. */
static int kep_dpcd_wr8(struct nv_rs_kms_device *dev, u32 ch, u32 addr, u8 val)
{
	return kep_aux_write(dev, ch, addr, &val, 1U);
}

/* GPIO block state (gf119_gpio.c). nvkm_dp_enable drives PANEL_POWER before
 * the first AUX transaction on an eDP panel, and gf119_gpio_reset drives every
 * DCB GPIO entry to its VBIOS default at init -- on this board line 3
 * (PANEL_POWER, defs=1) is what the display path touches, but the whole window
 * is logged so a diff against the healthy boot is complete. */
static void kep_gpio_dump(struct nv_rs_kms_device *dev, const char *when)
{
	void __iomem *aux = dev->kep_aux;
	u32 l;

	if (!aux)
		return;
	pr_info("nvidia_rs_modeset: Kepler B1 gpio %s: %08x %08x table:",
		when, readl(aux + NV_KEP_GPIO_CTL), readl(aux + NV_KEP_GPIO_UPD));
	for (l = 0U; l < 4U; l++)
		pr_cont(" %08x", readl(aux + NV_KEP_GPIO_TABLE + l * 4U));
	pr_cont("\n");
	for (l = 0U; l < NV_KEP_GPIO_LINES; l++) {
		if ((l & 7U) == 0U)
			pr_info("nvidia_rs_modeset: Kepler B1 gpio %s lines:", when);
		if (l == 8U)
			pr_info("nvidia_rs_modeset: Kepler B1 hb gpio %s: about to read lines 8-15", when);
		pr_cont(" %2u:%08x", l, readl(aux + NV_KEP_GPIO_DRV(l)));
		if ((l & 7U) == 7U)
			pr_cont("\n");
	}
}

/* gf119_gpio_drive(line, dir=0 output, out=1) plus the 0xd604 latch, then the
 * unconditional 300 ms delay nvkm_dp_enable puts before its first AUX
 * transaction ("some laptop panels having a significant resume delay before
 * the panel begins responding"). */
static void kep_panel_power_on(struct nv_rs_kms_device *dev)
{
	void __iomem *aux = dev->kep_aux;
	void __iomem *drive = aux + NV_KEP_GPIO_DRV(NV_KEP_GPIO_PANEL_LINE);
	u32 data = ((0U ^ 1U) << 13) | (1U << 12);

	writel((readl(drive) & ~0x00003000U) | data, drive);
	writel(readl(aux + NV_KEP_GPIO_UPD) | 0x1U, aux + NV_KEP_GPIO_UPD);
	msleep(300);
}

/* Read and log the grouped DPCD map -- core caps 0x000..0x00f, link config
 * 0x100..0x107, sink status 0x200..0x207, power 0x600, eDP control
 * 0x700..0x703, eDP backlight 0x720..0x723 -- on channel `ch`. Shared by the
 * one-shot probe dump and the post-wake re-dump (kep_edp_wake), so both log the
 * identical register groups and a diff between the two is apples-to-apples. */
static void kep_dpcd_read_map(struct nv_rs_kms_device *dev, u32 ch)
{
	static const char *const names[] = {
		"0x000 caps", "0x100 link cfg", "0x200 status",
		"0x600 power", "0x700 edp ctrl", "0x720 edp backlight",
	};
	static const u32 addrs[] = { 0x000U, 0x100U, 0x200U, 0x600U, 0x700U, 0x720U };
	static const u32 lens[] = { 0x10U, 0x08U, 0x08U, 0x01U, 0x04U, 0x04U };
	u8 buf[NV_KEP_AUX_MAX] = { 0 };
	u32 i, j;

	for (i = 0U; i < ARRAY_SIZE(addrs); i++) {
		u32 len = lens[i];

		pr_info("nvidia_rs_modeset: Kepler B1 hb dpcd map ch%u: about to read %s\n",
			ch, names[i]);
		if (kep_aux_read(dev, ch, addrs[i], buf, len) != 0) {
			pr_warn("nvidia_rs_modeset: Kepler B1 dpcd read %s failed\n",
				names[i]);
			continue;
		}
		pr_info("nvidia_rs_modeset: Kepler B1 dpcd %s:", names[i]);
		for (j = 0U; j < len; j++)
			pr_cont(" %02x", buf[j]);
		pr_cont("\n");
	}
}

/* One-shot DPCD dump: which AUX channel answers, and what the sink says about
 * itself. The registers are grouped the way the DP spec groups them, so the
 * output reads against the spec: 0x000..0x00f core caps, 0x100..0x107 the link
 * configuration and the last training command, 0x200..0x207 the sink's status
 * and per-lane CR/EQ state, 0x600 the power state the sink is in, 0x700..0x703
 * the eDP general control, 0x720..0x723 the eDP backlight/brightness.
 *
 * Every channel is logged with the raw pad/ctrl/stat words before and after
 * the transaction and the errno that came back, so a run where nothing answers
 * is still attributable (run-29 lumped all four failures into one line and
 * could not tell -EBUSY, -ENXIO and -ETIMEDOUT apart -- and its mapping was
 * wrong besides). A channel counts as answering only when the bytes it
 * returned look like DPCD 0x000..0x002 (revision, max link rate, max lane
 * count); the raw response field (0xe4e8 bits 16..19, which nouveau retries on
 * only in its retry=true paths) is logged either way.
 *
 * Returns the channel that answered (the caps-gated channel, or the fallback
 * that completed a read), or 0xffffffffU when no channel answered plausibly, so
 * a caller such as kep_edp_wake can act on the same channel the dump used. */
static u32 kep_dpcd_dump(struct nv_rs_kms_device *dev)
{
	void __iomem *aux = dev->kep_aux;
	u8 buf[NV_KEP_AUX_MAX] = { 0 };
	u32 found = 0xffffffffU;
	u32 fallback = 0xffffffffU;
	u32 ch, j;

	if (!aux)
		return 0xffffffffU;

	kep_gpio_dump(dev, "pre-probe");
	if (kep_panel_power) {
		kep_panel_power_on(dev);
		kep_gpio_dump(dev, "post-power");
	}

	for (ch = 0U; ch < 4U; ch++) {
		u8 len = (u8)NV_KEP_AUX_MAX;
		u32 pad0 = readl(aux + NV_KEP_AUX_PAD(ch));
		u32 padoff0 = readl(aux + NV_KEP_AUX_PAD_OFF(ch));
		u32 ctrl0 = readl(aux + NV_KEP_AUX_CTRL(ch));
		u32 stat0 = readl(aux + NV_KEP_AUX_STAT(ch));
		int rc;

		kep_aux_pad_mode(dev, ch);
		rc = kep_aux_xfer(dev, ch, true, 0x000U, buf, &len);
		pr_info("nvidia_rs_modeset: Kepler B1 dpcd ch%u: pad %08x->%08x off %08x->%08x ctrl %08x->%08x stat %08x->%08x rc %d len %u data:",
			ch, pad0, readl(aux + NV_KEP_AUX_PAD(ch)),
			padoff0, readl(aux + NV_KEP_AUX_PAD_OFF(ch)),
			ctrl0, readl(aux + NV_KEP_AUX_CTRL(ch)),
			stat0, readl(aux + NV_KEP_AUX_STAT(ch)), rc, len);
		for (j = 0U; j < NV_KEP_AUX_MAX; j++)
			pr_cont(" %02x", buf[j]);
		pr_cont("\n");

		if (rc == 0 && fallback == 0xffffffffU)
			fallback = ch;   /* sink detected and the read completed */
		if (rc == 0 && len >= 3U && (buf[2] & 0x0fU) >= 1U &&
		    (buf[2] & 0x0fU) <= 4U && buf[1] >= 0x06U && buf[1] <= 0x20U) {
			found = ch;
			break;
		}
	}
	if (found == 0xffffffffU && fallback != 0xffffffffU) {
		/* Run-30: ch1 completed the read (sink detect set, rc 0, 16 bytes)
		 * but DPCD 0x002 came back 0x84 -- bits 3:0 = 4 lanes plus bit 7,
		 * which the strict "whole byte <= 4" gate rejected. The bytes may
		 * still be the panel's real caps; internal consistency across the
		 * rest of the map is what decides, so dump on the fallback channel
		 * too and name it. */
		pr_warn("nvidia_rs_modeset: Kepler B1 dpcd ch%u answered but failed the caps gate; dumping its map anyway\n",
			fallback);
		found = fallback;
	}
	if (found == 0xffffffffU) {
		pr_warn("nvidia_rs_modeset: Kepler B1 dpcd: no AUX channel answered plausibly (see the per-channel lines above)\n");
		return 0xffffffffU;
	}

	pr_info("nvidia_rs_modeset: Kepler B1 dpcd ch%u answers: rev %#x "
		"max_link_rate %#x max_lanes %#x\n",
		found, buf[0], buf[1], buf[2]);

	/* Stability: the same read twice must return the same bytes; a flapping
	 * bus or a NACK masquerading as data shows up as a diff here. */
	{
		u8 a[NV_KEP_AUX_MAX] = { 0 }, b[NV_KEP_AUX_MAX] = { 0 };
		u32 k, diff = 0;

		if (kep_aux_read(dev, found, 0x000U, a, NV_KEP_AUX_MAX) == 0 &&
		    kep_aux_read(dev, found, 0x000U, b, NV_KEP_AUX_MAX) == 0) {
			for (k = 0U; k < NV_KEP_AUX_MAX; k++)
				if (a[k] != b[k])
					diff++;
			pr_info("nvidia_rs_modeset: Kepler B1 dpcd reread 0x000: %u/16 bytes differ, a:",
				diff);
			for (k = 0U; k < NV_KEP_AUX_MAX; k++)
				pr_cont(" %02x", a[k]);
			pr_cont(" b:");
			for (k = 0U; k < NV_KEP_AUX_MAX; k++)
				pr_cont(" %02x", b[k]);
			pr_cont("\n");
		}
	}

	kep_dpcd_read_map(dev, found);
	return found;
}

/* Best-effort AUX backlight attempt in the drm_edp_backlight_enable order:
 * mode 0x721 = DPCD (2), brightness 0x722/0x723 = full, enable 0x720 bit 0,
 * each written and read back. This panel advertises no DPCD backlight caps
 * (run-31 read 0x700..0x703 and 0x720..0x723 all zero), so a DRM core would
 * set aux_enable=false and skip all of this; it runs here as an explicit
 * logged experiment and every result -- including a NACK -- is logged.
 * kep_aux_xfer fills a whole 16-byte block on every read, so reads use rbuf. */
static void kep_edp_backlight(struct nv_rs_kms_device *dev, u32 ch)
{
	u8 rbuf[NV_KEP_AUX_MAX];
	u8 payload[2];
	u8 val;
	u8 len;
	int rc;
	int rrc;

	/* caps context: 0x701 bit 2 = BACKLIGHT_AUX_ENABLE_CAP, 0x702 bit 1 =
	 * BACKLIGHT_BRIGHTNESS_AUX_SET_CAP (drm_dp.h). Logged so the run shows what
	 * the panel advertises right next to what was tried anyway. */
	len = (u8)NV_KEP_AUX_MAX;
	/* Run-62 heartbeats: prints BEFORE the op, not after. netconsole proved
	 * lossless in normal operation (run-61: capture == on-box stream, 355/355
	 * lines), and an "about to" message is on the wire before the op that may
	 * kill the link -- so the last received line names the fatal op. */
	pr_info("nvidia_rs_modeset: Kepler B1 hb edp blen ch%u: about to read 0x700 caps\n", ch);
	rc = kep_aux_xfer(dev, ch, true, 0x700U, rbuf, &len);
	pr_info("nvidia_rs_modeset: Kepler B1 edp blen ch%u: caps 0x700 rc %d: %02x %02x %02x %02x (0x701 aux_enable_cap %s, 0x702 aux_set_cap %s)\n",
		ch, rc, rbuf[0], rbuf[1], rbuf[2], rbuf[3],
		(rbuf[1] & 0x04U) ? "set" : "clear",
		(rbuf[2] & 0x02U) ? "set" : "clear");

	/* mode 0x721 = DPCD (2) */
	val = 0x02U;
	len = 1U;
	pr_info("nvidia_rs_modeset: Kepler B1 hb edp blen ch%u: about to write 0x721\n", ch);
	rc = kep_dpcd_wr8(dev, ch, 0x721U, val);
	len = 1U;
	rrc = kep_aux_xfer(dev, ch, true, 0x721U, rbuf, &len);
	pr_info("nvidia_rs_modeset: Kepler B1 edp blen ch%u: write 0x721 = 02 wrc %d, readback rrc %d val %02x\n",
		ch, rc, rrc, rbuf[0]);

	/* brightness 0x722/0x723 = full (0xffff) */
	payload[0] = 0xffU;
	payload[1] = 0xffU;
	len = 2U;
	pr_info("nvidia_rs_modeset: Kepler B1 hb edp blen ch%u: about to write 0x722/0x723\n", ch);
	rc = kep_aux_write(dev, ch, 0x722U, payload, 2U);
	len = 2U;
	rrc = kep_aux_xfer(dev, ch, true, 0x722U, rbuf, &len);
	pr_info("nvidia_rs_modeset: Kepler B1 edp blen ch%u: write 0x722/0x723 = ff ff wrc %d, readback rrc %d val %02x %02x\n",
		ch, rc, rrc, rbuf[0], rbuf[1]);

	/* enable 0x720 bit 0 */
	len = 1U;
	pr_info("nvidia_rs_modeset: Kepler B1 hb edp blen ch%u: about to read 0x720\n", ch);
	rc = kep_aux_xfer(dev, ch, true, 0x720U, rbuf, &len);
	val = (rc == 0) ? (u8)(rbuf[0] | 0x01U) : 0x01U;
	pr_info("nvidia_rs_modeset: Kepler B1 edp blen ch%u: read 0x720 rc %d val %02x, write %02x\n",
		ch, rc, (rc == 0) ? rbuf[0] : 0U, val);
	len = 1U;
	pr_info("nvidia_rs_modeset: Kepler B1 hb edp blen ch%u: about to write 0x720\n", ch);
	rc = kep_dpcd_wr8(dev, ch, 0x720U, val);
	len = 1U;
	rrc = kep_aux_xfer(dev, ch, true, 0x720U, rbuf, &len);
	pr_info("nvidia_rs_modeset: Kepler B1 edp blen ch%u: write 0x720 wrc %d, readback rrc %d val %02x\n",
		ch, rc, rrc, rbuf[0]);
}

/* kep_edp_wake=1: bring the eDP panel out of power-save over the AUX channel
 * the DPCD probe found, then try the AUX backlight path.
 *
 * The wake is the DP 1.1 spec sequence (drm_dp_link_power_up; DP 1.1 spec
 * 2.5.3.1, register 0x600): read SET_POWER, clear the 0x3 power-state field,
 * set D0 (0x1), write it back, wait 2 ms (the sink must leave power save within
 * 1 ms), then poll 0x600 a bounded number of times for D0. Run-31 read 0x600 =
 * 0x02 (D3, asleep) with AUX fully working, so this writes 0x01 and re-dumps the
 * map to see what the wake changed.
 *
 * The backlight is an explicit experiment (kep_edp_backlight), not a proven
 * path: this panel advertises no DPCD backlight caps, so a DRM core would skip
 * it. 470 nevertheless has an AUX-backlight path (RmEdpBlenByAuxEnable,
 * _nv016163rm) and the eDP backlight registers are spec-defined. Success is the
 * panel waking D3 -> D0; whether the backlight lights is observed, not assumed.
 * `ch` is the channel kep_dpcd_dump answered on. kep_aux_xfer fills a whole
 * 16-byte block on every read, so reads use rbuf. */
static void kep_edp_wake_run(struct nv_rs_kms_device *dev, u32 ch)
{
	u8 rbuf[NV_KEP_AUX_MAX];
	u8 val;
	u8 len;
	int rc;
	u32 i;

	pr_info("nvidia_rs_modeset: Kepler B1 edp wake ch%u: start\n", ch);

	/* --- wake: DPCD 0x600 SET_POWER D3 -> D0 --- */
	len = (u8)NV_KEP_AUX_MAX;
	pr_info("nvidia_rs_modeset: Kepler B1 hb edp wake ch%u: about to read 0x600\n", ch);
	rc = kep_aux_xfer(dev, ch, true, 0x600U, rbuf, &len);
	val = (rc == 0) ? rbuf[0] : 0U;
	pr_info("nvidia_rs_modeset: Kepler B1 edp wake ch%u: read 0x600 rc %d len %u val %02x\n",
		ch, rc, len, val);
	if (rc != 0) {
		pr_warn("nvidia_rs_modeset: Kepler B1 edp wake ch%u: cannot read SET_POWER, aborting\n",
			ch);
		return;
	}

	val = (u8)((val & ~0x03U) | 0x01U);   /* clear the state field, set D0 */
	pr_info("nvidia_rs_modeset: Kepler B1 hb edp wake ch%u: about to write 0x600 = %02x\n", ch, val);
	rc = kep_dpcd_wr8(dev, ch, 0x600U, val);
	pr_info("nvidia_rs_modeset: Kepler B1 edp wake ch%u: write 0x600 = %02x rc %d\n",
		ch, val, rc);
	if (rc != 0) {
		pr_warn("nvidia_rs_modeset: Kepler B1 edp wake ch%u: SET_POWER write failed\n",
			ch);
		return;
	}

	/* DP 1.1 2.5.3.1: the sink must exit power save within 1 ms; wait 2 ms,
	 * then poll 0x600 a bounded number of times for D0. */
	msleep(2);
	pr_info("nvidia_rs_modeset: Kepler B1 hb edp wake ch%u: about to poll 0x600 for D0\n", ch);
	for (i = 0U; i < 10U; i++) {
		len = (u8)NV_KEP_AUX_MAX;
		rc = kep_aux_xfer(dev, ch, true, 0x600U, rbuf, &len);
		if (rc != 0) {
			pr_warn("nvidia_rs_modeset: Kepler B1 edp wake poll %u: read 0x600 rc %d\n",
				i, rc);
			break;
		}
		pr_info("nvidia_rs_modeset: Kepler B1 edp wake poll %u: 0x600 = %02x\n",
			i, rbuf[0]);
		if ((rbuf[0] & 0x03U) == 0x01U) {
			pr_info("nvidia_rs_modeset: Kepler B1 edp wake: panel is D0 after %u poll(s)\n",
				i);
			break;
		}
		msleep(2);
	}

	/* --- re-dump the map: what did the wake change? --- */
	pr_info("nvidia_rs_modeset: Kepler B1 edp wake ch%u: post-wake DPCD map\n", ch);
	kep_dpcd_read_map(dev, ch);

	/* --- best-effort AUX backlight (drm_edp_backlight_enable order) --- */
	kep_edp_backlight(dev, ch);

	/* Final power + backlight state so the run ends on the panel's verdict. */
	len = (u8)NV_KEP_AUX_MAX;
	rc = kep_aux_xfer(dev, ch, true, 0x600U, rbuf, &len);
	{
		u8 power = (rc == 0) ? rbuf[0] : 0U;

		len = 1U;
		rc = kep_aux_xfer(dev, ch, true, 0x720U, rbuf, &len);
		pr_info("nvidia_rs_modeset: Kepler B1 edp wake ch%u: final 0x600 = %02x (D%s), 0x720 = %02x\n",
			ch, power, (power & 0x03U) == 0x01U ? "0" : "3?",
			(rc == 0) ? rbuf[0] : 0U);
	}
}

/* Run-33: train the DP main link.
 *
 * Run-32 woke the sink from D3 and left it in D0, but its lane status read
 * 0x202/0x203 = 0x33 (CR_DONE + CHANNEL_EQ_DONE on both pairs) with
 * SYMBOL_LOCKED (bit 2) clear, and 0x204 = 0x80 (LINK_STATUS_UPDATED without
 * INTERLANE_ALIGN_DONE). Those status bits are latched leftovers: this driver
 * has never asked the sink to train, and the GPU-side pattern register reads
 * back whatever the unbind left. So the receiver is powered and configured but
 * the main link is not trained, which is consistent with a black panel over a
 * live raster (run-28/29's CRC-fetch proof).
 *
 * The sequence is DP 1.1 spec 3.5.1.2 (clock recovery on TP1, channel
 * equalisation and symbol lock on TP2/TP3, then pattern off), which is what
 * nouveau's nvkm_dp_train_cr/eq/link do and what supports the sink's own
 * DPCD: revision 0x11, HBR (0x100 = 0x0a), 4 lanes (0x101 low field = 4), and
 * a lane set already at level 0 (0x103..0x106 = 0). The GPU side is
 * gf119_sor_dp_pattern (GK104/GK107 dispatch .dp = &gf119_sor_dp), i.e. one
 * 5-bit field per lane byte of 0x61c110 + sor*0x800 with 0x1f1f1f1f mask and
 * 0x10 as the idle code. That address and field layout were verified against
 * 470 _nv018296rm, which read-modify-writes 0x61c110 + sor*0x800 through the
 * same per-byte 0x1f mask, and against the board's own 0x61d10c = 0x000f4001
 * (4 lanes, enhanced framing) and 0x61d118/0x61d120 drive words, which the
 * unbind preserved -- so the drive/emphasis registers are left untouched and
 * only the pattern, the sink lane set and 0x102 change.
 *
 * Training is a request by the source, so a failing lane set has to be
 * retried, not ignored: CR is stepped through the four voltage-swing levels
 * and EQ falls back from TP2 to TP3. Every attempt logs the raw status words,
 * so a fully failed run still says which bit the sink refused to set. */
#define NV_KEP_DPCD_LINK_BW     0x100U   /* LINK_BW_SET */
#define NV_KEP_DPCD_LANE_CNT    0x101U   /* LANE_COUNT_SET */
#define NV_KEP_DPCD_TP_SET      0x102U   /* TRAINING_PATTERN_SET */
#define NV_KEP_DPCD_LANE_SET    0x103U   /* LANE0..LANE3_SET, 4 bytes */
#define NV_KEP_DPCD_LANE_STAT   0x202U   /* LANE0..LANE3_STATUS, then 0x204 */
#define NV_KEP_DPCD_TP_OFF      0x00U
#define NV_KEP_DPCD_TP_1        0x01U
#define NV_KEP_DPCD_TP_2        0x02U
#define NV_KEP_DPCD_TP_3        0x03U
#define NV_KEP_DPCD_SCRAMBLE_OFF 0x20U  /* 0x102 bit 5: scrambling disable */
#define NV_KEP_DPCD_LANE_CR_DONE     0x01U
#define NV_KEP_DPCD_LANE_EQ_DONE     0x02U
#define NV_KEP_DPCD_LANE_SYMBOL_LOCK 0x04U
#define NV_KEP_DPCD_ALIGN_DONE       0x01U  /* 0x204 bit 0 */
#define NV_KEP_DP_TRAIN_POLLS   6U      /* per lane-set attempt */
#define NV_KEP_DP_TRAIN_SETTLE_MS 2U    /* spec floor is 400 us for TP2/TP3 */

/* gf119_sor_dp_pattern: lane i lives in byte i of 0x61c110 + sor*0x800 as a
 * 5-bit field; 0x10 is the idle code and TP1..TP3 are 1..3. */
static void kep_sor_dp_pattern(struct nv_rs_kms_device *dev, u8 pattern)
{
	void __iomem *pat = dev->kep_bar0 + NV_KEP_SOR_DP_PATTERN(dev->kep_sor);
	u32 v = (pattern == NV_KEP_DPCD_TP_OFF) ? 0x10101010U
					       : (0x01010101U * (u32)pattern);

	writel((readl(pat) & ~0x1f1f1f1fU) | v, pat);
}

/* Lane status nibble for logical lane `lane` out of a 16-byte read taken at
 * 0x202: lanes 0/1 are the two nibbles of 0x202, lanes 2/3 those of 0x203. */
static u8 kep_dp_lane_status(const u8 *blk, u32 lane)
{
	return (u8)((blk[lane >> 1] >> ((lane & 1U) * 4U)) & 0x0fU);
}

/* Run-52: the panel output's own VBIOS DP scripts (gk107-vbios.rom output idx
 * 4, OR2/SOR2 eDP) in nouveau's nvkm_dp_train order. The sequences below are
 * the decoded script bodies, not a re-derivation: every mask/value/order comes
 * from the ROM, and the algorithm (which script runs when, how the lnkcmp and
 * dpcfg entries are selected, and the CR/EQ loop) comes from drm-misc nouveau
 * nvkm/engine/disp/dp.c + gf119.c + g94.c + subdev/bios/{dp,init}.c. The raw
 * script addresses are already mangled for head0 / OR2 / link1 (init_nvreg),
 * so they address BAR0 directly: 0x600000+ goes through kep_bar0, the SPLL /
 * spread words below 0x600000 through the low kep_aux map. */
#define NV_KEP_DPCD_RC03_MAX_DOWNSPREAD 0x01U   /* DPCD 0x003 bit 0 */
#define NV_KEP_DPCD_RC02_ENHANCED_FRAME_CAP 0x80U
#define NV_KEP_DPCD_RC02_TPS3_SUPPORTED 0x40U
#define NV_KEP_DPCD_RC0E_AUX_RD_INTERVAL 0x7fU
#define NV_KEP_DPCD_LC02_TRAINING_PATTERN_SET 0x0fU
#define NV_KEP_DPCD_LC03_MAX_SWING_REACHED 0x04U
#define NV_KEP_DPCD_LC03_VOLTAGE_SWING_SET 0x03U
#define NV_KEP_DPCD_LC0F_MAX_POST_CURSOR2_REACHED 0x04U
#define NV_KEP_DPCD_LC01_ENHANCED_FRAME_EN 0x80U
#define NV_KEP_DP_BW_HBR 0x0aU

struct kep_dp_lt {
	const u8 *caps;
	u32 nr;
	u8 stat[6];       /* 0x202..0x204, then the 0x206/0x207 adjust requests */
	u8 conf[4];       /* DPCD 0x103..0x106 */
	u8 pc2stat;       /* DPCD 0x20c when post-cursor2 training is used */
	u8 pc2conf[2];    /* DPCD 0x10f/0x110 */
	bool pc2;
};

/* This board's VBIOS dpcfg table (DP table ver 0x40, 4-byte entries, 80 of
 * them), read verbatim from gk107-vbios.rom @ 0x6772. Entry = {pc, dc, pe,
 * tx_pu}; the index formula is nvbios_dpcfg_match's for ver >= 0x30. */
struct kep_dp_dpcfg {
	u8 pc;
	u8 dc;
	u8 pe;
	u8 tx_pu;
};

static const struct kep_dp_dpcfg kep_dp_dpcfg_tbl[] = {
	{ 0x00, 0x25, 0x0f, 0x04 }, { 0x00, 0x25, 0x0f, 0x04 }, { 0x00, 0x25, 0x0f, 0x04 }, { 0x00, 0x25, 0x0f, 0x04 }, { 0x00, 0x25, 0x0f, 0x04 }, { 0x00, 0x25, 0x0f, 0x04 }, { 0x00, 0x25, 0x0f, 0x04 }, { 0x00, 0x25, 0x0f, 0x04 }, { 0x00, 0x25, 0x0f, 0x04 }, { 0x00, 0x25, 0x0f, 0x04 },
	{ 0x04, 0x23, 0x0f, 0x04 }, { 0x04, 0x23, 0x0f, 0x04 }, { 0x04, 0x23, 0x0f, 0x04 }, { 0x04, 0x23, 0x0f, 0x04 }, { 0x04, 0x23, 0x0f, 0x04 }, { 0x04, 0x23, 0x0f, 0x04 }, { 0x04, 0x23, 0x0f, 0x04 }, { 0x04, 0x23, 0x0f, 0x04 }, { 0x04, 0x23, 0x0f, 0x04 }, { 0x04, 0x23, 0x0f, 0x04 },
	{ 0x09, 0x20, 0x0f, 0x03 }, { 0x09, 0x20, 0x0f, 0x03 }, { 0x09, 0x20, 0x0f, 0x03 }, { 0x09, 0x20, 0x0f, 0x03 }, { 0x09, 0x20, 0x0f, 0x03 }, { 0x09, 0x20, 0x0f, 0x03 }, { 0x09, 0x20, 0x0f, 0x03 }, { 0x09, 0x20, 0x0f, 0x03 }, { 0x09, 0x20, 0x0f, 0x03 }, { 0x09, 0x20, 0x0f, 0x03 },
	{ 0x0d, 0x1e, 0x0f, 0x03 }, { 0x0d, 0x1e, 0x0f, 0x03 }, { 0x0d, 0x1e, 0x0f, 0x03 }, { 0x0d, 0x1e, 0x0f, 0x03 }, { 0x0d, 0x1e, 0x0f, 0x03 }, { 0x0d, 0x1e, 0x0f, 0x03 }, { 0x0d, 0x1e, 0x0f, 0x03 }, { 0x0d, 0x1e, 0x0f, 0x03 }, { 0x0d, 0x1e, 0x0f, 0x03 }, { 0x0d, 0x1e, 0x0f, 0x03 },
	{ 0x00, 0x14, 0x00, 0x22 }, { 0x00, 0x19, 0x0a, 0x33 }, { 0x00, 0x1e, 0x14, 0x44 }, { 0x00, 0x2b, 0x28, 0x66 }, { 0x00, 0x1e, 0x00, 0x33 }, { 0x00, 0x25, 0x0f, 0x44 }, { 0x00, 0x2f, 0x21, 0x66 }, { 0x00, 0x28, 0x00, 0x44 }, { 0x00, 0x32, 0x14, 0x66 }, { 0x00, 0x3c, 0x00, 0x66 },
	{ 0x03, 0x12, 0x00, 0x22 }, { 0x03, 0x17, 0x0a, 0x22 }, { 0x04, 0x1b, 0x14, 0x33 }, { 0x05, 0x25, 0x28, 0x55 }, { 0x04, 0x1c, 0x00, 0x33 }, { 0x04, 0x23, 0x0f, 0x44 }, { 0x05, 0x28, 0x19, 0x66 }, { 0x04, 0x25, 0x00, 0x44 }, { 0x05, 0x2f, 0x14, 0x55 }, { 0x05, 0x37, 0x00, 0x66 },
	{ 0x06, 0x12, 0x00, 0x22 }, { 0x06, 0x16, 0x0a, 0x22 }, { 0x08, 0x1a, 0x14, 0x33 }, { 0x0b, 0x22, 0x28, 0x44 }, { 0x07, 0x1b, 0x00, 0x33 }, { 0x09, 0x20, 0x0f, 0x33 }, { 0x12, 0x27, 0x19, 0x66 }, { 0x08, 0x24, 0x00, 0x44 }, { 0x0a, 0x2d, 0x14, 0x55 }, { 0x0b, 0x36, 0x00, 0x66 },
	{ 0x08, 0x11, 0x00, 0x22 }, { 0x09, 0x14, 0x0a, 0x22 }, { 0x0b, 0x17, 0x14, 0x22 }, { 0x12, 0x1f, 0x28, 0x44 }, { 0x0b, 0x19, 0x00, 0x33 }, { 0x0d, 0x1e, 0x0f, 0x33 }, { 0x19, 0x25, 0x19, 0x66 }, { 0x0d, 0x22, 0x00, 0x44 }, { 0x0f, 0x2a, 0x14, 0x44 }, { 0x0f, 0x30, 0x00, 0x66 }
};

static const u8 kep_dp_dpcfg_vs_off[4] = { 0U, 4U, 7U, 9U };

/* Absolute BAR0 address through whichever map covers it: the display window
 * (kep_bar0 = BAR0 + 0x600000) or the low diagnostic map (kep_aux = BAR0 +
 * 0). NULL when neither covers the word, so a script typo cannot write into
 * an unrelated mapping (the run-29 failure). */
static void __iomem *kep_dp_ptr(struct nv_rs_kms_device *dev, u32 addr)
{
	if (addr >= NV_RS_KEP_BAR0_BASE) {
		if (!dev->kep_bar0 ||
		    addr + 4U > NV_RS_KEP_BAR0_BASE + NV_RS_KEP_BAR0_SIZE)
			return NULL;
		return dev->kep_bar0 + (addr - NV_RS_KEP_BAR0_BASE);
	}
	if (!dev->kep_aux || addr + 4U > NV_KEP_DIAG_SIZE)
		return NULL;
	return dev->kep_aux + addr;
}

static u32 kep_dp_read32(struct nv_rs_kms_device *dev, u32 addr)
{
	void __iomem *p = kep_dp_ptr(dev, addr);

	if (!p) {
		pr_warn("nvidia_rs_modeset: Kepler B1 dp script: %#08x unmapped, read as 0\n",
			addr);
		return 0U;
	}
	return readl(p);
}

/* init_nvreg's RMW: keep `keep`, OR in `set`. Every script write goes through
 * here so the log line is the script line (old -> new), which is what makes a
 * dark run attributable register by register. */
static void kep_dp_mask32(struct nv_rs_kms_device *dev, u32 addr, u32 keep,
			  u32 set, const char *tag)
{
	void __iomem *p = kep_dp_ptr(dev, addr);
	u32 old, v;

	if (!p) {
		pr_warn("nvidia_rs_modeset: Kepler B1 dp script %s: %#08x unmapped, skipped\n",
			tag, addr);
		return;
	}
	old = readl(p);
	v = (old & keep) | set;
	writel(v, p);
	pr_info("nvidia_rs_modeset: Kepler B1 dp script %s: R[%08x] %08x &= %08x |= %08x -> %08x\n",
		tag, addr, old, keep, set, v);
}

static void kep_dp_write32(struct nv_rs_kms_device *dev, u32 addr, u32 val,
			   const char *tag)
{
	/* INIT_ZM_REG is a full write, not a merge: 0x61d014's post-unbind
	 * 0x00c20000 must clear bits 23:22 back to the script's 0x00020000
	 * before BeforeLinkTraining raises clksor bit 16. Run-63 kept the old
	 * bits via an OR and the SOR2 block died when bit 16 was set. */
	kep_dp_mask32(dev, addr, 0U, val, tag);
}

/* init_time's exact delay shape: sub-ms through udelay, otherwise mdelay of
 * (usec + 900) / 1000. */
static void kep_dp_time(u16 usec)
{
	if (usec < 1000U)
		udelay(usec);
	else
		mdelay((usec + 900U) / 1000U);
}

/* init_condition_time: wait = min(retry * 50, 100) checks, mdelay(20) between
 * them; false means the script's init_exec was cleared and the rest of that
 * script is skipped (a RESUME would re-enable it -- none follows these). */
static bool kep_dp_condition_time(struct nv_rs_kms_device *dev, u32 addr,
				  u32 mask, u32 val, u8 retry, const char *tag)
{
	u16 wait = (retry * 50U > 100U) ? 100U : (u16)(retry * 50U);

	while (wait--) {
		if ((kep_dp_read32(dev, addr) & mask) == val)
			return true;
		mdelay(20);
	}
	pr_warn("nvidia_rs_modeset: Kepler B1 dp script %s: condition (%#08x & %#x) == %#x timed out, skipping the rest\n",
		tag, addr, mask, val);
	return false;
}

/* One DPCD byte RMW (init_auxch): read, keep `mask`, OR in `val`, write. */
static int kep_dpcd_rmw8(struct nv_rs_kms_device *dev, u32 ch, u32 addr,
			 u8 mask, u8 val)
{
	u8 buf = 0U;
	int rc = kep_aux_read(dev, ch, addr, &buf, 1U);
	u8 v;

	if (rc != 0) {
		pr_warn("nvidia_rs_modeset: Kepler B1 dp script: DPCD 0x%03x read rc %d, writing %#x anyway\n",
			addr, rc, (u8)((0U & mask) | val));
		v = (u8)val;
	} else {
		v = (u8)((buf & mask) | val);
	}
	return kep_dpcd_wr8(dev, ch, addr, v);
}

/* EnableSpread (0x6505) / DisableSpread (0x64f4), selected by DPCD 0x003 bit
 * 0 (MAX_DOWNSPREAD) exactly as nvkm_dp_train_init does. */
static void kep_dp_spread(struct nv_rs_kms_device *dev, u32 ch, bool on)
{
	kep_dp_mask32(dev, 0x00ea80U, 0xfffffffdU, on ? 0x00000002U : 0U,
		      on ? "spread-on" : "spread-off");
	/* SUB_DIRECT 0x66f6 / 0x66ff: the AUX RMW is the whole sub-table. */
	kep_dpcd_rmw8(dev, ch, 0x107U, 0xefU, on ? 0x10U : 0x00U);
}

/* BeforeLinkTraining (0x5f1b). The 0x61d010 bit 12..9 pulses are the part the
 * manual anchors never wrote: each sets one bit, waits 100 us, and clears it
 * only when condition 6 (0x61d010 bit 15) is set -- a failed condition skips
 * just that clear and the following RESUME re-enables the next pulse. The
 * clksor write order here is the whole point of run-52: bits 25:24 first, the
 * SPLL0/SPLL1 words 0xe800/0xe820 before them, then bit 16 after the link
 * window and the 0x61d034 sequencer handshake. */
static void kep_dp_before(struct nv_rs_kms_device *dev, u32 ch)
{
	static const u32 pulse_set[] = { 0x00001000U, 0x00000800U,
					 0x00000400U, 0x00000200U };
	static const u32 pulse_keep[] = { 0xffffe1ffU, 0xfffff7ffU,
					  0xfffffbffU, 0xfffffdffU };
	/* The script's clear of pulse 1 uses 0xffffefff (bit 12 only); the
	 * others reuse their set mask. Bits 9..11 are already zero by the
	 * first clear, so this is faithful rather than load-bearing. */
	static const u32 pulse_clear[] = { 0xffffefffU, 0xfffff7ffU,
					   0xfffffbffU, 0xfffffdffU };
	u8 assr;
	u32 i;

	kep_dp_mask32(dev, 0x00e800U, 0xfffffcffU, 0x00000300U, "before-spll0");
	kep_dp_mask32(dev, 0x00e820U, 0xfffffcffU, 0x00000300U, "before-spll1");
	kep_dp_mask32(dev, 0x0061d10cU, 0xffffbffeU, 0x00004001U, "before-dpctrl");
	kep_dp_mask32(dev, 0x00613300U, 0xfcffffffU, 0x03000000U, "before-clksor-hi");
	kep_dp_mask32(dev, 0x0061d138U, 0xfffffffcU, 0x00000002U, "before-138-set");
	kep_dp_write32(dev, 0x0061d00cU, 0x01000300U, "before-00c");
	kep_dp_write32(dev, 0x0061d010U, 0x0040152fU, "before-010");
	kep_dp_write32(dev, 0x0061d014U, 0x00020000U, "before-014");
	kep_dp_mask32(dev, 0x0061d138U, 0xfffffffcU, 0x00000000U, "before-138-clear");
	kep_dp_time(1000U);

	for (i = 0U; i < ARRAY_SIZE(pulse_set); i++) {
		kep_dp_mask32(dev, 0x0061d010U, pulse_keep[i], pulse_set[i],
			      "before-pulse-set");
		kep_dp_time(100U);
		if ((kep_dp_read32(dev, 0x0061d010U) & 0x00008000U) == 0x00008000U)
			kep_dp_mask32(dev, 0x0061d010U, pulse_clear[i], 0U,
				      "before-pulse-clear");
		else
			pr_warn("nvidia_rs_modeset: Kepler B1 dp script before-pulse %u: bit 15 clear, skip\n",
				i);
	}

	/* Set clksor bit 16 and clear bit 17 -- after bits 25:24, the SPLL words
	 * and the link window above, never as the isolated run-50 lever. */
	kep_dp_mask32(dev, 0x00613300U, 0xfffcffffU, 0x00010000U, "before-clksor-b16");
	kep_dp_time(50U);
	kep_dp_mask32(dev, 0x0061d130U, 0xffbfff00U, 0x004000ffU, "before-130");
	kep_dp_mask32(dev, 0x0061d034U, 0x7fee0fffU, 0x80000000U, "before-034");
	if (!kep_dp_condition_time(dev, 0x0061d034U, 0x80000000U, 0x0U, 0xffU,
				   "before-034-wait"))
		return;
	kep_dp_time(10U);
	kep_dp_mask32(dev, 0x0061d130U, 0xffffff0fU, 0x00000000U, "before-130-low");
	kep_dp_mask32(dev, 0x0061d110U, 0xe0e0e0e0U, 0x00000000U, "before-pattern-idle");
	kep_dpcd_rmw8(dev, ch, 0x102U, 0xdfU, 0x20U);

	/* GENERIC_CONDITION 5 (ASSR support): DPCD 0x00d bit 0. A read failure
	 * returns 0 in nouveau, which disables the rest of the script. */
	assr = 0U;
	if (kep_aux_read(dev, ch, 0x00dU, &assr, 1U) == 0)
		assr &= 1U;
	if (!assr) {
		pr_warn("nvidia_rs_modeset: Kepler B1 dp script before: DPCD 0x00d bit 0 clear, skipping 0x61d140/0x10a\n");
		return;
	}
	kep_dp_mask32(dev, 0x0061d140U, 0xfffffffdU, 0x00000002U, "before-140");
	kep_dpcd_rmw8(dev, ch, 0x10aU, 0xfeU, 0x01U);
}

/* The lnkcmp entry HBR (0x0a) selects: 0x6440. */
static void kep_dp_lnkcmp(struct nv_rs_kms_device *dev)
{
	kep_dp_write32(dev, 0x0061d00cU, 0x01000300U, "lnkcmp-00c");
	kep_dp_mask32(dev, 0x0061d010U, 0xff0fffffU, 0x00400000U, "lnkcmp-010");
	kep_dp_mask32(dev, 0x0061d014U, 0xffffffffU, 0x00000000U, "lnkcmp-014");
}

/* gf119_sor_dp_links: the link rate into clksor bits 22:18 and the lane/ef
 * fields into 0x61d10c (mask 0x401f4000). mst is false for this single-stream
 * eDP output. */
static void kep_dp_links(struct nv_rs_kms_device *dev, u32 nr, bool ef, u8 bw)
{
	/* gf119_sor_dp_links: clksor = 0x612300 + nv50_ior_base(sor), dpctrl =
	 * 0x61c10c + nv50_sor_link(sor). The macros carry the sor*0x800 stride,
	 * so the absolute BAR0 word is the window base plus the macro offset. */
	u32 clksor;
	u32 dpctrl;

	/* Zero lanes means there is no link geometry to program. Leave the
	 * clock/DP window untouched rather than writing an empty lane mask. */
	if (nr == 0U)
		return;
	clksor = (u32)bw << 18;
	dpctrl = ((1U << nr) - 1U) << 16;

	if (ef)
		dpctrl |= 0x00004000U;
	/* nvkm_mask's m argument is a CLEAR mask (rd & ~m | v); kep_dp_mask32
	 * takes the KEEP form, so invert here. Passing the raw clear mask would
	 * zero bit0 (enable, set by BeforeLinkTraining) and the dividers. */
	kep_dp_mask32(dev, NV_RS_KEP_BAR0_BASE + NV_KEP_SOR_CLOCK(dev->kep_sor),
		      ~0x007c0000U, clksor, "gf119-links-clksor");
	kep_dp_mask32(dev, NV_RS_KEP_BAR0_BASE + NV_KEP_SOR_DPCTRL(dev->kep_sor),
		      ~0x401f4000U, dpctrl, "gf119-links-dpctrl");
}

/* gf119_sor_dp_drive for one logical lane. loff is nv50_sor_link: this board's
 * panel is SOR2/link1, so the +0x80 dual-link term is zero and the macros'
 * sor*0x800 stride is the whole offset. */
static void kep_dp_drive_lane(struct nv_rs_kms_device *dev, u32 ln,
			      const struct kep_dp_dpcfg *cfg)
{
	void __iomem *dc = dev->kep_bar0 + NV_KEP_SOR_DRIVE(dev->kep_sor);
	void __iomem *pe = dev->kep_bar0 + NV_KEP_SOR_DRIVE(dev->kep_sor) + 8U;
	void __iomem *lane = dev->kep_bar0 + NV_KEP_SOR_LANE(dev->kep_sor);
	void __iomem *pc = dev->kep_bar0 + NV_KEP_SOR_DRIVE(dev->kep_sor) + 0x24U;
	u32 shift = (u32)kep_dp_lane_map[ln] * 8U;
	u32 data0, data1, data2;

	data0 = readl(dc) & ~(0x000000ffU << shift);
	data1 = readl(pe) & ~(0x000000ffU << shift);
	data2 = readl(lane);
	if ((data2 & 0x0000ff00U) < ((u32)cfg->tx_pu << 8) || ln == 0U)
		data2 = (data2 & ~0x0000ff00U) | ((u32)cfg->tx_pu << 8);
	writel(data0 | ((u32)cfg->dc << shift), dc);
	writel(data1 | ((u32)cfg->pe << shift), pe);
	writel(data2, lane);
	data2 = readl(pc) & ~(0x000000ffU << shift);
	writel(data2 | ((u32)cfg->pc << shift), pc);
}

/* nvkm_dp_train_drive: read the sink's per-lane adjust requests, clamp them
 * the way nouveau does, write the lane set back to DPCD 0x103..0x106, and
 * drive every GPU lane from the matching VBIOS dpcfg entry. */
static int kep_dp_drive(struct nv_rs_kms_device *dev, u32 ch,
			struct kep_dp_lt *lt, bool pc)
{
	u32 i;
	int rc;

	for (i = 0U; i < lt->nr; i++) {
		u8 lane = kep_dp_lane_status(&lt->stat[4], i);
		u8 lpc2 = (u8)((lt->pc2stat >> (i * 2U)) & 3U);
		u8 lpre = (u8)((lane & 0x0cU) >> 2);
		u8 lvsw = (u8)(lane & 0x03U);
		u8 hivs = (u8)(3U - lpre);
		u8 hipe = 3U;
		u8 hipc = 3U;
		u32 idx;

		if (lpc2 >= hipc)
			lpc2 = (u8)(hipc | NV_KEP_DPCD_LC0F_MAX_POST_CURSOR2_REACHED);
		if (lpre >= hipe) {
			lpre = (u8)(hipe | NV_KEP_DPCD_LC03_MAX_SWING_REACHED);
			lvsw = (u8)(hivs = (u8)(3U - (lpre & 3U)));
		} else if (lvsw >= hivs) {
			lvsw = (u8)(hivs | NV_KEP_DPCD_LC03_MAX_SWING_REACHED);
		}

		lt->conf[i] = (u8)((lpre << 3) | lvsw);
		lt->pc2conf[i >> 1] |= (u8)(lpc2 << ((i & 1U) * 4U));
		pr_info("nvidia_rs_modeset: Kepler B1 dp script drive: lane %u adjust %02x conf %02x pc2 %02x\n",
			i, lane, lt->conf[i], lpc2);

		idx = ((u32)(lpc2 & 3U) * 10U) + kep_dp_dpcfg_vs_off[lvsw & 3U] +
		      (lpre & 3U);
		if (idx >= ARRAY_SIZE(kep_dp_dpcfg_tbl)) {
			pr_warn("nvidia_rs_modeset: Kepler B1 dp script drive: lane %u dpcfg idx %u out of range, skipped\n",
				i, idx);
			continue;
		}
		kep_dp_drive_lane(dev, i, &kep_dp_dpcfg_tbl[idx]);
	}

	/* nvkm_dp_train_drive tail: the lane-set conf to DPCD 0x103, and the
	 * post-cursor2 conf to 0x10f only when pc2 training is in use. */
	rc = kep_aux_write(dev, ch, 0x103U, lt->conf, 4U);
	if (rc != 0)
		return rc;
	if (pc)
		return kep_aux_write(dev, ch, 0x10fU, lt->pc2conf, 2U);
	return 0;
}

/* nvkm_dp_train_sense: the sink's status and adjust-request words, after the
 * same usleep_range(delay, delay*2) settle nouveau uses. */
static int kep_dp_sense(struct nv_rs_kms_device *dev, u32 ch,
			struct kep_dp_lt *lt, bool pc, u32 delay)
{
	int rc;

	usleep_range(delay, delay * 2U);
	rc = kep_aux_read(dev, ch, 0x202U, &lt->stat[0], 3U);
	if (rc != 0)
		return rc;
	rc = kep_aux_read(dev, ch, 0x206U, &lt->stat[4], 2U);
	if (rc != 0)
		return rc;
	if (pc) {
		rc = kep_aux_read(dev, ch, 0x20cU, &lt->pc2stat, 1U);
		if (rc != 0)
			lt->pc2stat = 0U;
	}
	pr_info("nvidia_rs_modeset: Kepler B1 dp script sense: stat %02x %02x %02x adj %02x %02x pc2 %02x\n",
		lt->stat[0], lt->stat[1], lt->stat[2], lt->stat[4], lt->stat[5],
		lt->pc2stat);
	return 0;
}

/* gf119_sor_dp_pattern plus the sink side of nvkm_dp_train_pattern: the GPU
 * pattern register and DPCD 0x102 must move together, and 0x102 is a RMW (the
 * training-pattern field is 0x0f, the scrambling-disable bit is 0x20). */
static void kep_dp_pattern(struct nv_rs_kms_device *dev, u32 ch, u8 pattern)
{
	u8 tp = 0U;

	kep_sor_dp_pattern(dev, pattern);
	(void)kep_aux_read(dev, ch, 0x102U, &tp, 1U);
	tp &= (u8)~NV_KEP_DPCD_LC02_TRAINING_PATTERN_SET;
	tp |= (u8)(pattern ? pattern : 0U);
	if (pattern)
		tp |= NV_KEP_DPCD_SCRAMBLE_OFF;
	else
		tp &= (u8)~NV_KEP_DPCD_SCRAMBLE_OFF;
	(void)kep_dpcd_wr8(dev, ch, 0x102U, tp);
	pr_info("nvidia_rs_modeset: Kepler B1 dp script pattern %u: GPU %#x, 0x102 = %#x\n",
		pattern,
		readl(dev->kep_bar0 + NV_KEP_SOR_DP_PATTERN(dev->kep_sor)), tp);
}

/* nvkm_dp_train_cr: TP1, then drive/sense until every lane reports CR_DONE.
 * A lane at MAX_SWING_REACHED aborts the sweep; a voltage-swing change resets
 * the retry count. */
static int kep_dp_train_cr(struct nv_rs_kms_device *dev, u32 ch,
			   struct kep_dp_lt *lt)
{
	u32 usec = (u32)(lt->caps[0x00eU] & NV_KEP_DPCD_RC0E_AUX_RD_INTERVAL) * 4000U;
	int voltage = (int)(lt->conf[0] & NV_KEP_DPCD_LC03_VOLTAGE_SWING_SET);
	u32 lane, total = 0U;
	const u32 max_total = 5U * 4U;
	int tries = 0;
	bool cr_done = false, abort = false;
	int rc;

	kep_dp_pattern(dev, ch, NV_KEP_DPCD_TP_1);
	do {
		rc = kep_dp_drive(dev, ch, lt, false);
		if (rc == 0)
			rc = kep_dp_sense(dev, ch, lt, false, usec ? usec : 100U);
		if (rc != 0)
			break;

		cr_done = true;
		for (lane = 0U; lane < lt->nr; lane++) {
			u8 st = kep_dp_lane_status(lt->stat, lane);

			if (!(st & NV_KEP_DPCD_LANE_CR_DONE)) {
				cr_done = false;
				if (lt->conf[lane] & NV_KEP_DPCD_LC03_MAX_SWING_REACHED)
					abort = true;
				break;
			}
		}
		total++;
		if ((lt->conf[0] & NV_KEP_DPCD_LC03_VOLTAGE_SWING_SET) !=
		    (u8)voltage) {
			voltage = (int)(lt->conf[0] & NV_KEP_DPCD_LC03_VOLTAGE_SWING_SET);
			tries = 0;
		}
	} while (!cr_done && !abort && ++tries < 5 && total < max_total);

	pr_info("nvidia_rs_modeset: Kepler B1 dp script cr: done %d abort %d tries %d total %u rc %d\n",
		cr_done, abort, tries, total, rc);
	return cr_done ? 0 : -1;
}

/* nvkm_dp_train_eq: TP2 for this DP 1.1 sink (rev 0x11 < 0x12), first a
 * sense-only poll, then drive+sense retries while CR is still done. */
static int kep_dp_train_eq(struct nv_rs_kms_device *dev, u32 ch,
			   struct kep_dp_lt *lt)
{
	u32 usec = (u32)(lt->caps[0x00eU] & NV_KEP_DPCD_RC0E_AUX_RD_INTERVAL) * 4000U;
	u8 tp = NV_KEP_DPCD_TP_2;
	u32 lane;
	int tries = 0;
	bool eq_done = false, cr_done = true;
	int rc = 0;

	if (lt->caps[0x000U] >= 0x12U &&
	    (lt->caps[0x002U] & NV_KEP_DPCD_RC02_TPS3_SUPPORTED))
		tp = NV_KEP_DPCD_TP_3;
	kep_dp_pattern(dev, ch, tp);

	do {
		if ((tries && (rc = kep_dp_drive(dev, ch, lt, lt->pc2))) ||
		    (rc = kep_dp_sense(dev, ch, lt, lt->pc2, usec ? usec : 400U)))
			break;

		eq_done = !!(lt->stat[2] & NV_KEP_DPCD_ALIGN_DONE);
		for (lane = 0U; lane < lt->nr && eq_done; lane++) {
			u8 st = kep_dp_lane_status(lt->stat, lane);

			if (!(st & NV_KEP_DPCD_LANE_CR_DONE))
				cr_done = false;
			if (!(st & NV_KEP_DPCD_LANE_EQ_DONE) ||
			    !(st & NV_KEP_DPCD_LANE_SYMBOL_LOCK))
				eq_done = false;
		}
	} while (!eq_done && cr_done && ++tries <= 5);

	pr_info("nvidia_rs_modeset: Kepler B1 dp script eq: tp%u done %d cr %d tries %d rc %d\n",
		tp, eq_done, cr_done, tries, rc);
	return eq_done ? 0 : -1;
}

/* AfterLinkTraining (0x5ff5): idle pattern code on the GPU side and DPCD 0x102
 * cleared of the training/scramble bits. */
static void kep_dp_after(struct nv_rs_kms_device *dev, u32 ch)
{
	kep_dp_mask32(dev, 0x0061d110U, 0xe0e0e0e0U, 0x10101010U, "after-pattern");
	kep_dpcd_rmw8(dev, ch, 0x102U, 0xdcU, 0x00U);
}

/* The whole run-52 sequence, in nvkm_dp_train's order. Returns true when CR
 * and EQ both completed; the AfterLinkTraining script and the final DPCD map
 * run either way, exactly as nvkm_dp_train does. */
static bool kep_dp_scripts_train(struct nv_rs_kms_device *dev, u32 ch)
{
	struct kep_dp_lt lt = { 0 };
	u8 caps[NV_KEP_AUX_MAX] = { 0 };
	u8 sink[2];
	u32 nr = kep_dp_lanes;
	bool ef, cr_ok = false, eq_ok = false;
	int rc;

	if (dev->kep_sor != 2U) {
		pr_warn("nvidia_rs_modeset: Kepler B1 dp scripts: SOR%u has no decoded VBIOS output, skipped\n",
			dev->kep_sor);
		return false;
	}
	if (nr > 4U)
		nr = 4U;
	pr_info("nvidia_rs_modeset: Kepler B1 hb dp scripts ch%u: entered, about to read DPCD caps 0x000\n", ch);
	if (kep_aux_read(dev, ch, 0x000U, caps, NV_KEP_AUX_MAX) != 0) {
		pr_warn("nvidia_rs_modeset: Kepler B1 dp scripts: DPCD caps read failed, aborting\n");
		return false;
	}

	lt.caps = caps;
	lt.nr = nr;
	lt.pc2 = !!(caps[0x002U] & NV_KEP_DPCD_RC02_TPS3_SUPPORTED);
	ef = !!(caps[0x002U] & NV_KEP_DPCD_RC02_ENHANCED_FRAME_CAP);
	pr_info("nvidia_rs_modeset: Kepler B1 dp scripts ch%u: caps %02x %02x %02x %02x ... %02x, nr %u bw %02x ef %d pc2 %d\n",
		ch, caps[0], caps[1], caps[2], caps[3], caps[0x00eU], nr,
		NV_KEP_DP_BW_HBR, ef, lt.pc2);

	/* nvkm_dp_train_init: spread script selected by DPCD 0x003 bit 0, then
	 * BeforeLinkTraining. */
	pr_info("nvidia_rs_modeset: Kepler B1 hb dp scripts ch%u: about to run spread + BeforeLinkTraining\n", ch);
	kep_dp_spread(dev, ch, !!(caps[0x003U] & NV_KEP_DPCD_RC03_MAX_DOWNSPREAD));
	kep_dp_before(dev, ch);

	/* nvkm_dp_train_links: the HBR lnkcmp entry, then the source-side link
	 * programming and lane power. */
	pr_info("nvidia_rs_modeset: Kepler B1 hb dp scripts ch%u: about to run lnkcmp + links + lane power\n", ch);
	kep_dp_lnkcmp(dev);
	kep_dp_links(dev, nr, ef, NV_KEP_DP_BW_HBR);
	kep_dp_lane_power(dev, nr);

	/* nvkm_dp_train_link: one 2-byte link-config write (bw, lanes + enhanced
	 * framing), then CR/EQ. post_adj is false: this output's DPCD 0x101 bit 5
	 * is clear, and the decoded VBIOS has no post-LT adjust flag for it. */
	sink[0] = NV_KEP_DP_BW_HBR;
	sink[1] = (u8)(nr | (ef ? NV_KEP_DPCD_LC01_ENHANCED_FRAME_EN : 0U));
	pr_info("nvidia_rs_modeset: Kepler B1 hb dp scripts ch%u: about to write 0x100/0x101\n", ch);
	rc = kep_aux_write(dev, ch, 0x100U, sink, 2U);
	pr_info("nvidia_rs_modeset: Kepler B1 dp scripts: write 0x100/0x101 = %02x %02x rc %d\n",
		sink[0], sink[1], rc);
	if (rc == 0) {
		pr_info("nvidia_rs_modeset: Kepler B1 hb dp scripts ch%u: about to CR train\n", ch);
		rc = kep_dp_train_cr(dev, ch, &lt);
		cr_ok = (rc == 0);
		if (rc == 0) {
			pr_info("nvidia_rs_modeset: Kepler B1 hb dp scripts ch%u: about to EQ train\n", ch);
			rc = kep_dp_train_eq(dev, ch, &lt);
			eq_ok = (rc == 0);
		}
		pr_info("nvidia_rs_modeset: Kepler B1 hb dp scripts ch%u: about to disable pattern\n", ch);
		kep_dp_pattern(dev, ch, NV_KEP_DPCD_TP_OFF);
	}

	/* nvkm_dp_train_fini runs even when training failed. */
	pr_info("nvidia_rs_modeset: Kepler B1 hb dp scripts ch%u: about to run AfterLinkTraining\n", ch);
	kep_dp_after(dev, ch);
	pr_info("nvidia_rs_modeset: Kepler B1 dp scripts verdict: cr %d eq %d\n",
		cr_ok, eq_ok);
	kep_dpcd_read_map(dev, ch);
	return cr_ok && eq_ok;
}

static bool kep_dp_train_run(struct nv_rs_kms_device *dev, u32 ch)
{
	void __iomem *pat = dev->kep_bar0 + NV_KEP_SOR_DP_PATTERN(dev->kep_sor);
	u8 blk[NV_KEP_AUX_MAX];
	u8 tx[4];
	u8 len;
	u32 tp, lane, attempt, swing;
	bool cr_done, eq_done, align_done;
	int rc;

	pr_info("nvidia_rs_modeset: Kepler B1 dp train ch%u: start, tp%u first, sor%u pattern %#x\n",
		ch, kep_dp_tp, dev->kep_sor, readl(pat));

	/* Both sides must agree on the link before a training request means
	 * anything. The sink kept HBR/4-lane across the unbind (run-32), so the
	 * only word worth rewriting is the bandwidth when it differs; 0x101 is
	 * left exactly as the sink holds it because bit 5 (enhanced framing) is
	 * the sink's own record of how it was last trained. */
	len = (u8)NV_KEP_AUX_MAX;
	rc = kep_aux_xfer(dev, ch, true, NV_KEP_DPCD_LINK_BW, blk, &len);
	if (rc != 0) {
		pr_warn("nvidia_rs_modeset: Kepler B1 dp train ch%u: read 0x100 rc %d, aborting\n",
			ch, rc);
		return false;
	}
	pr_info("nvidia_rs_modeset: Kepler B1 dp train ch%u: pre-train 0x100 = %02x 0x101 = %02x (lanes %u)\n",
		ch, blk[0], blk[1], blk[1] & 0x1fU);
	if (blk[0] != 0x0aU) {
		rc = kep_dpcd_wr8(dev, ch, NV_KEP_DPCD_LINK_BW, 0x0aU);
		pr_info("nvidia_rs_modeset: Kepler B1 dp train ch%u: write 0x100 = 0x0a rc %d\n",
			ch, rc);
	}

	/* --- clock recovery: TP1, then the four voltage-swing levels --- */
	kep_sor_dp_pattern(dev, NV_KEP_DPCD_TP_1);
	rc = kep_dpcd_wr8(dev, ch, NV_KEP_DPCD_TP_SET,
			  (u8)(NV_KEP_DPCD_SCRAMBLE_OFF | NV_KEP_DPCD_TP_1));
	pr_info("nvidia_rs_modeset: Kepler B1 dp train ch%u: tp1 pattern %#x, 0x102 = %#x rc %d\n",
		ch, readl(pat), NV_KEP_DPCD_SCRAMBLE_OFF | NV_KEP_DPCD_TP_1, rc);

	/* Run-50: the sink reports CR_DONE|EQ_DONE (0x33) as its power-on default
	 * before any pattern reaches it, so the old loop's "all lanes CR done"
	 * test was satisfied by that stale value at swing 0 and the sweep never
	 * left minimum voltage. Sweep every swing level and latch the flag, so a
	 * genuinely untrained sink still sees the full handshake. The 16-byte
	 * read at 0x202 also returns the sink's per-lane adjust request at
	 * 0x206/0x207 (blk[4]/blk[5]): voltage swing in bits 1:0, pre-emphasis in
	 * bits 3:2, per lane -- logged so a dark panel can be told apart from a
	 * sink that is simply never asked for more drive. */
	cr_done = false;
	for (swing = 0U; swing <= 3U; swing++) {
		tx[0] = (u8)swing;
		tx[1] = (u8)swing;
		tx[2] = (u8)swing;
		tx[3] = (u8)swing;
		rc = kep_aux_write(dev, ch, NV_KEP_DPCD_LANE_SET, tx, 4U);
		if (rc != 0)
			pr_warn("nvidia_rs_modeset: Kepler B1 dp train ch%u: swing %u lane set rc %d\n",
				ch, swing, rc);

		for (attempt = 0U; attempt < NV_KEP_DP_TRAIN_POLLS; attempt++) {
			bool swing_cr;

			msleep(NV_KEP_DP_TRAIN_SETTLE_MS);
			len = (u8)NV_KEP_AUX_MAX;
			rc = kep_aux_xfer(dev, ch, true, NV_KEP_DPCD_LANE_STAT,
					  blk, &len);
			if (rc != 0)
				break;
			swing_cr = true;
			for (lane = 0U; lane < 4U; lane++)
				if (!(kep_dp_lane_status(blk, lane) &
				      NV_KEP_DPCD_LANE_CR_DONE))
					swing_cr = false;
			if (swing_cr) {
				cr_done = true;
				break;
			}
		}
		pr_info("nvidia_rs_modeset: Kepler B1 dp train ch%u: tp1 swing %u poll %u: 0x202 = %02x 0x203 = %02x adj %02x %02x cr %d\n",
			ch, swing, attempt, blk[0], blk[1],
			(rc == 0) ? blk[4] : 0U, (rc == 0) ? blk[5] : 0U,
			cr_done);
		if (rc != 0)
			break;
	}

	/* --- channel equalisation + symbol lock: TP2, TP3 fallback --- */
	eq_done = false;
	align_done = false;
	for (tp = (kep_dp_tp == NV_KEP_DPCD_TP_3) ? NV_KEP_DPCD_TP_3
						  : NV_KEP_DPCD_TP_2;; tp = NV_KEP_DPCD_TP_3) {
		kep_sor_dp_pattern(dev, (u8)tp);
		rc = kep_dpcd_wr8(dev, ch, NV_KEP_DPCD_TP_SET,
				  (u8)(NV_KEP_DPCD_SCRAMBLE_OFF | tp));
		pr_info("nvidia_rs_modeset: Kepler B1 dp train ch%u: tp%u pattern %#x, 0x102 = %#x rc %d\n",
			ch, tp, readl(pat), NV_KEP_DPCD_SCRAMBLE_OFF | tp, rc);

		for (attempt = 0U; attempt < NV_KEP_DP_TRAIN_POLLS; attempt++) {
			msleep(NV_KEP_DP_TRAIN_SETTLE_MS);
			len = (u8)NV_KEP_AUX_MAX;
			rc = kep_aux_xfer(dev, ch, true, NV_KEP_DPCD_LANE_STAT,
					  blk, &len);
			if (rc != 0)
				break;
			eq_done = true;
			for (lane = 0U; lane < 4U; lane++) {
				u8 st = kep_dp_lane_status(blk, lane);

				if ((st & (NV_KEP_DPCD_LANE_EQ_DONE |
					   NV_KEP_DPCD_LANE_SYMBOL_LOCK)) !=
				    (NV_KEP_DPCD_LANE_EQ_DONE |
				     NV_KEP_DPCD_LANE_SYMBOL_LOCK))
					eq_done = false;
			}
			align_done = !!(blk[2] & NV_KEP_DPCD_ALIGN_DONE);
			if (eq_done && align_done)
				break;
		}
		pr_info("nvidia_rs_modeset: Kepler B1 dp train ch%u: tp%u poll %u: 0x202 = %02x 0x203 = %02x 0x204 = %02x adj %02x %02x eq %d align %d\n",
			ch, tp, attempt, blk[0], blk[1], blk[2],
			(rc == 0) ? blk[4] : 0U, (rc == 0) ? blk[5] : 0U,
			eq_done, align_done);
		if ((eq_done && align_done) || tp == NV_KEP_DPCD_TP_3)
			break;
		pr_info("nvidia_rs_modeset: Kepler B1 dp train ch%u: tp%u did not lock, retrying with tp3\n",
			ch, tp);
	}

	/* --- training off: idle pattern, 0x102 = 0 --- */
	kep_sor_dp_pattern(dev, NV_KEP_DPCD_TP_OFF);
	rc = kep_dpcd_wr8(dev, ch, NV_KEP_DPCD_TP_SET, NV_KEP_DPCD_TP_OFF);
	msleep(NV_KEP_DP_TRAIN_SETTLE_MS);

	/* The sink latches its status until the next training request, so this
	 * final read is the trained state, not a stale one. */
	len = (u8)NV_KEP_AUX_MAX;
	rc = kep_aux_xfer(dev, ch, true, NV_KEP_DPCD_LANE_STAT, blk, &len);
	pr_info("nvidia_rs_modeset: Kepler B1 dp train ch%u: verdict cr %d eq %d align %d, 0x202 = %02x 0x203 = %02x 0x204 = %02x adj %02x %02x, 0x102 = %#x rc %d, pattern %#x\n",
		ch, cr_done, eq_done, align_done,
		(rc == 0) ? blk[0] : 0U, (rc == 0) ? blk[1] : 0U,
		(rc == 0) ? blk[2] : 0U,
		(rc == 0) ? blk[4] : 0U, (rc == 0) ? blk[5] : 0U,
		NV_KEP_DPCD_TP_OFF, rc, readl(pat));

	/* Full post-training map so the next run can tell a trained sink from a
	 * merely awake one without guessing which words the training touched. */
	pr_info("nvidia_rs_modeset: Kepler B1 dp train ch%u: post-train DPCD map\n", ch);
	kep_dpcd_read_map(dev, ch);
	return rc == 0 && cr_done && eq_done && align_done;
}

/* Bound-healthy SOR register anchors: values read with nouveau bound and the
 * panel live (REA B9.0b capture 2026-12-12, evidence/kepler-470/display-state/
 * B9.0b-FINDINGS.md). Unbind corrupts part of the SOR2 window (power bit 28
 * set, link ctl bit 0 set, 0x61d1e0 cleared, clksor loses bits 6/16/24/25 and
 * gains bit 7), and neither nouveau nor 470 ever rewrites clksor bits outside
 * 0x007c0000 (gf119_sor_dp_links masks bw<<18 only), so a B1-only bring-up
 * starts from the corrupted state and the healthy word is unreachable through
 * the masked write. These are observed values -- data, not an algorithm:
 * kep_sor_restore writes them wholesale to the matching SOR. Only SOR2 (this
 * board's panel) has an anchor; a commit selecting any other SOR logs a skip.
 * Offsets are kep_bar0-relative (BAR0 = kep + 0x600000). */
struct kep_sor_anchor {
	u32 sor;
	u32 reg;
	u32 val;
};

static const struct kep_sor_anchor kep_sor_anchors[] = {
	{ 2U, NV_KEP_SOR_POWER(2U),       0x00000001U },  /* 0x61d004 power ctl */
	{ 2U, NV_KEP_SOR_POWER(2U) + 4U,  0x00800600U },  /* 0x61d008 */
	{ 2U, NV_KEP_SOR_POWER(2U) + 8U,  0x01000300U },  /* 0x61d00c link ctl */
	{ 2U, NV_KEP_SOR_POWER2(2U),      0x0001c840U },  /* 0x61d030 */
	{ 2U, NV_KEP_SOR_POWER2(2U) + 4U, 0x000003e8U },  /* 0x61d034 */
	{ 2U, NV_KEP_SOR_DPCTRL(2U),      0x000f4001U },  /* 0x61d10c dpctrl */
	/* No clksor (0x613300) anchor: run-42's per-write tap proved that the
	 * wholesale anchor write powers the whole SOR2 block down. With the link
	 * alive and idle the tap reads win 0x1000100/0x10000001/0x800000/0x1000300,
	 * p2 0x9c840/0x3e8, dp 0xf4001, pattern 0x50505050, clksor 0xa80080, and
	 * immediately after writing the recorded 0x03a90040 there every word of
	 * 0x61d000.. reads 0. The difference is bits 25:24 (0x03000000): the live
	 * word has them clear like g94_sor_war_3 leaves them, while the recorded
	 * word has them set (they are the TMDS workaround's bits in this bank).
	 * The only clksor write a Kepler DP link needs is nv50_sor_clock's masked
	 * one (bits 22:18 bw, divider, bit 6) that kms_kepler_sor_up already
	 * does, and on this link it is a no-op: clksor stays 0xa80080. */
};

/* Rank a SOR's surviving link state when choosing which SOR drives the
 * panel at B1 init. A live DP route word is strongest, then a programmed DP
 * control register, then a nonzero lane drive, then a DP rate. SOR0's
 * TMDS/legacy state can leave a nonzero drive word with dpctrl clear, so the
 * drive word alone is not enough to prefer it over the panel's enabled DP SOR. */
static u32 kep_sor_state_rank(u32 route, u32 dpctrl, u32 drive, u32 clksor)
{
	u32 owner = route & 0xfU;
	u32 proto = (route >> 8) & 0xfU;

	if (owner != 0U &&
	    (proto == NVDISP_SOR_PROTO_DP_A || proto == NVDISP_SOR_PROTO_DP_B))
		return 4U;
	if (dpctrl != 0U)
		return 3U;
	if (drive != 0U)
		return 2U;
	if (clksor != 0U)
		return 1U;
	return 0U;
}

/* The anchor-table word for `sor` at `reg`, or 0 when this SOR has no
 * bound-healthy anchor for it. */
static u32 kep_sor_anchor_word(u32 sor, u32 reg)
{
	const struct kep_sor_anchor *a;
	u32 i;

	for (i = 0; i < ARRAY_SIZE(kep_sor_anchors); i++) {
		a = &kep_sor_anchors[i];
		if (a->sor == sor && a->reg == reg)
			return a->val;
	}
	return 0U;
}

/* kep_sor_restore=1: rewrite the selected SOR's power/link/DP window and
 * clksor from the anchors above. Wholesale writes on purpose: the healthy
 * clksor word carries bits outside NV_KEP_SOR_CLOCK_MASK (6/16/24/25 set,
 * 7 clear) that kms_kepler_sor_up's masked write cannot reach. Called after
 * sor_up so the power sequence runs first and the end state is the anchor. */
static int kep_sor_restore_regs(struct nv_rs_kms_device *dev)
{
	const struct kep_sor_anchor *a;
	u32 i, n = 0U;

	if (!kep_sor_restore)
		return 0;

	for (i = 0; i < ARRAY_SIZE(kep_sor_anchors); i++) {
		a = &kep_sor_anchors[i];
		if (a->sor != dev->kep_sor)
			continue;
		writel(a->val, dev->kep_bar0 + a->reg);
		kep_sor_tap(dev, "restore", a->reg);
		n++;
	}

	if (n == 0U) {
		pr_warn("nvidia_rs_modeset: Kepler B1 sor restore: SOR%u has no bound-healthy anchor, refused\n",
			dev->kep_sor);
		return -EOPNOTSUPP;
	}
	pr_info("nvidia_rs_modeset: Kepler B1 sor restore: SOR%u %u regs from anchors (clksor now %#x)\n",
		dev->kep_sor, n,
		readl(dev->kep_bar0 + NV_KEP_SOR_CLOCK(dev->kep_sor)));
	return 0;
}

/* Run-16: the SOR BAR0 window the commit leaves at zero. At b1-init it still
 * held nouveau's trained link state, so programming SOR_SET_CONTROL reset the
 * GPU-side link and nothing re-powered or re-trained it. These are the words
 * the bound-healthy baseline reads on this panel, as data (offsets relative to
 * NV_KEP_SOR_CTRL(sor)): 0x61d000/04/08/0c/10/14/18/1c and the two drive
 * words 0x61d118/1c. dpctrl is already in the anchor table above. */
static const struct {
	u16 off;
	u32 val;
} kep_sor_link_anchors[] = {
	{ 0x00U, 0x01000100U },  /* 0x61d000 DP link ctl */
	{ 0x04U, 0x00000001U },  /* 0x61d004 power ctl (on) */
	{ 0x08U, 0x00800600U },  /* 0x61d008 */
	{ 0x0cU, 0x01000300U },  /* 0x61d00c link ctl */
	/* Run-46/47: the one word this table had wrong. 0x61d010 bit 15 is set in
	 * every capture where the panel displays (bound-healthy 0x00408d2f, B9.0b
	 * rebind 0x00408f2f) and clear in every capture where it is dark (post-
	 * unbind B9.0b 0x00400d2f, and our post-commit, which the run-45/46 full
	 * window diff showed byte-identical to post-unbind). The earlier table
	 * carried the post-unbind 0x00400d2f, so kep_sor_full_restore "restored"
	 * the window to the dark state -- which is why runs 39/40 stayed dark with
	 * every other verdict green. Observed values, data not algorithm. */
	{ 0x10U, 0x00408d2fU },  /* 0x61d010 link enable (bit 15) */
	{ 0x14U, 0x00020000U },  /* 0x61d014 */
	{ 0x18U, 0x0001c800U },  /* 0x61d018 */
	{ 0x1cU, 0x0001c800U },  /* 0x61d01c */
};

/* kep_sor_full_restore=1: put the recorded healthy SOR2 power/link/drive
 * window back after the anchor restore, so a run tests the hypothesis that the
 * SOR power/link state is what keeps rgpos frozen rather than assuming it.
 * SOR2-only, like the anchor table: the recorded words belong to this panel. */
static int kep_sor_restore_link(struct nv_rs_kms_device *dev)
{
	u32 i, base, pwr;

	if (!kep_sor_full_restore)
		return 0;
	if (dev->kep_sor != 2U) {
		pr_warn("nvidia_rs_modeset: Kepler B1 sor link restore: SOR%u has no recorded link state, refused\n",
			dev->kep_sor);
		return -EOPNOTSUPP;
	}
	base = NV_KEP_SOR_CTRL(2U);
	for (i = 0; i < ARRAY_SIZE(kep_sor_link_anchors); i++)
		writel(kep_sor_link_anchors[i].val,
		       dev->kep_bar0 + base + kep_sor_link_anchors[i].off);
	writel(0x25252525U, dev->kep_bar0 + NV_KEP_SOR_DRIVE(2U));
	writel(0x00000080U, dev->kep_bar0 + NV_KEP_SOR_DRIVE(2U) + 4U);
	/* The window writes above only take effect once the SOR is powered, and
	 * the power state is requested with the bit-31 handshake of
	 * nv50_sor_power(normal=true, pu=true): set 0x61c004 bit31|bit0, wait
	 * for bit31 to clear, then wait for the 0x61c030 sequencer bit 28. */
	pwr = readl(dev->kep_bar0 + NV_KEP_SOR_POWER(2U)) | 0x80000001U;
	writel(pwr, dev->kep_bar0 + NV_KEP_SOR_POWER(2U));
	if (!kep_bit_clear_wait(dev->kep_bar0 + NV_KEP_SOR_POWER(2U), 0x80000000U)) {
		pr_warn("nvidia_rs_modeset: Kepler B1 sor link restore: SOR2 power ack stuck (%#x)\n",
			readl(dev->kep_bar0 + NV_KEP_SOR_POWER(2U)));
		return -EIO;
	}
	if (!kep_bit_clear_wait(dev->kep_bar0 + NV_KEP_SOR_POWER2(2U), 0x10000000U)) {
		pr_warn("nvidia_rs_modeset: Kepler B1 sor link restore: SOR2 sequencer busy (%#x)\n",
			readl(dev->kep_bar0 + NV_KEP_SOR_POWER2(2U)));
		return -EIO;
	}
	pr_info("nvidia_rs_modeset: Kepler B1 sor link restore: SOR2 %zu link/drive words (win %#x) pwr %#x p2 %#x\n",
		ARRAY_SIZE(kep_sor_link_anchors) + 2U,
		readl(dev->kep_bar0 + base + 0x00U),
		readl(dev->kep_bar0 + NV_KEP_SOR_POWER(2U)),
		readl(dev->kep_bar0 + NV_KEP_SOR_POWER2(2U)));
	return 0;
}

/* Restore the surviving DP link's SOR power and clock (REA B9.1.1/B9.1.6 step 6-7).
 * Mirrors nv50_sor_power(normal=true) plus a masked write of the observed PLL
 * word: clksor/div1/div2/bit 6 only, so status bits in the register survive.
 * `dp_tail` runs the legacy lane-power + DP-enable tail. The run-52 VBIOS
 * script path passes false here and lets BeforeLinkTraining / gf119_sor_dp_links
 * / g94_sor_dp_power program those words in the VBIOS order instead. */
static int kms_kepler_sor_up(struct nv_rs_kms_device *dev, bool dp_tail)
{
	void __iomem *clk = dev->kep_bar0 + NV_KEP_SOR_CLOCK(dev->kep_sor);
	void __iomem *pwr = dev->kep_bar0 + NV_KEP_SOR_POWER(dev->kep_sor);
	void __iomem *pwr2 = dev->kep_bar0 + NV_KEP_SOR_POWER2(dev->kep_sor);
	u32 v;

	if (!kep_bit_clear_wait(pwr, 0x80000000U)) {
		pr_warn("nvidia_rs_modeset: Kepler B1 sor_up SOR%u: power SM busy pre-write (pwr %#x pwr2 %#x clk %#x)\n",
			dev->kep_sor, readl(pwr), readl(pwr2), readl(clk));
		return -EBUSY;
	}

	kep_sor_tap(dev, "sor-up-in", 0U);
	v = readl(clk);
	writel((v & ~NV_KEP_SOR_CLOCK_MASK) |
	       (dev->kep_sor_clock & NV_KEP_SOR_CLOCK_MASK), clk);
	kep_sor_tap(dev, "sor-up-clk", 0U);

	/* Run-50 refuted the clksor bit-16 hypothesis on Kepler: the
	 * ga102_sor_dp_links nvkm_mask(0x612300+soff, 0x00030000, 0x00010000)
	 * does NOT transfer. Setting bit 16 alone (0xa80080 -> 0xa90080) powers
	 * the whole SOR2 DP block down on this chip -- the same failure
	 * signature as run-42's wholesale anchor: link tx words read 0x0, head
	 * dp 0x0, supervisor dies, flip commit -16 (B1-NOT-CONFIRMED). The
	 * bound-healthy capture's bit 16 is a consequence of the real driver's
	 * full init, not a lever that can be pulled in isolation. Do not retry
	 * a clksor bit-16 RMW here. */

	/* nvkm_mask(0x61c004+soff, 0x80000001, 0x80000001): normal power on. */
	writel((readl(pwr) & ~0x80000001U) | 0x80000001U, pwr);
	kep_sor_tap(dev, "sor-up-pwr", 0U);

	if (!kep_bit_clear_wait(pwr, 0x80000000U)) {
		pr_warn("nvidia_rs_modeset: Kepler B1 sor_up SOR%u: power SM busy post-write (pwr %#x pwr2 %#x)\n",
			dev->kep_sor, readl(pwr), readl(pwr2));
		return -EBUSY;
	}

	if (!kep_bit_clear_wait(pwr2, 0x10000000U)) {
		pr_warn("nvidia_rs_modeset: Kepler B1 sor_up SOR%u: link status busy (pwr %#x pwr2 %#x)\n",
			dev->kep_sor, readl(pwr), readl(pwr2));
		return -EBUSY;
	}

	if (!dp_tail) {
		kep_sor_tap(dev, "sor-up-power-only", 0U);
		return 0;
	}

	/* Last step of the recorded link state: the DP lanes themselves. The
	 * SOR's output clock (and, through nv50_head_rgclk, the head raster) is
	 * gated on this, and nothing else in the commit path writes it. */
	kep_sor_dp_power(dev);
	/* And last of all the enable bit the DP power-down path clears, which
	 * is what actually starts the raster generator (run-21). */
	kep_sor_dp_enable(dev);
	kep_sor_tap(dev, "sor-up-out", 0U);
	return 0;
}

static void kep_b1_dump_chan(struct nv_rs_kms_device *dev, u32 ctrl,
			     const char *site);
static void kep_rgpos_probe(struct nv_rs_kms_device *dev, const char *tag);
static void kep_b1_stall_dump(struct nv_rs_kms_device *dev, const char *site);
static void kep_b1_dump_bar0_ranges(struct nv_rs_kms_device *dev, const char *site);
static void kep_b1_dump_step(struct nv_rs_kms_device *dev, const char *site);
static bool kep_super_service(struct nv_rs_kms_device *dev);

/* gf119_disp_chan_intr(chan, en): enabling sets the channel's bit in 0x6100a0
 * (the error/irq mask); disabling clears it in both 0x610090 and 0x6100a0.
 * Core, base and cursor have chid.user 0, 1 and 13 respectively, equal to their
 * chid.ctrl, so user == ctrl for all three channels. */
static void kep_chan_intr_enable(struct nv_rs_kms_device *dev, u32 user)
{
	void __iomem *reg = dev->kep_bar0 + NV_KEP_INTR_ERR;

	writel(readl(reg) | (1U << user), reg);
}

static void kep_chan_intr_disable(void __iomem *bar0, u32 user)
{
	u32 bit = 1U << user;
	void __iomem *mask = bar0 + NV_KEP_INTR_MASK;
	void __iomem *err = bar0 + NV_KEP_INTR_ERR;

	writel(readl(mask) & ~bit, mask);
	writel(readl(err) & ~bit, err);
}

/* Program a gf119/gk104 DMAC channel (core or base) exactly as
 * gf119_disp_core_init / gf119_disp_dmac_init (REA §B9.1.4). Both write the
 * pushbuffer target, the suspend PUT and 0x01000013, then poll bit 31 of the
 * channel ctrl for up to 2 s and **return -EBUSY** if the channel never goes
 * inactive (gf119.c). Return the same error here: run-24's nouveau unbind timed
 * out in its own core fini and left bit 31 set, and carrying on with a channel
 * that cannot reach idle only produced a 30 s wait_idle timeout and a failed
 * flip later. Failing at init makes the caller report "Kepler B1 disabled
 * (-EBUSY)", which is what the original driver's object init would do. */
static int kms_kepler_chan_init(struct nv_rs_kms_device *dev, u32 ctrl,
				u64 pb_dma, bool core)
{
	void __iomem *ch_ctrl = dev->kep_bar0 + NV_KEP_CH_CTRL + ctrl * 0x10U;
	void __iomem *ch_user = dev->kep_bar0 + NV_KEP_CH_USER + ctrl * 0x1000U;
	u32 push = 3U | (u32)(pb_dma >> 8);   /* target 3 = HOST (coherent sysmem) */
	u32 tries;

	/* Ownership starts at the first programming write, not at BAR0 mapping:
	 * a timed-out init still owns a channel that may be running and must be
	 * stopped, while a failure before this point must not be touched. */
	dev->kep_chan_touched |= 1U << ctrl;

	/* nvkm_disp_chan_init enables the channel interrupt before func->init. */
	kep_chan_intr_enable(dev, ctrl);

	writel(push, ch_ctrl + 0x04U);
	writel(0x00010000U, ch_ctrl + 0x08U);
	writel(0x00000001U, ch_ctrl + 0x0cU);
	writel(readl(ch_ctrl) | 0x00000010U, ch_ctrl);
	writel(0U, ch_user);                  /* suspend_put = 0 */
	writel(core ? 0x01000013U : 0x00000013U, ch_ctrl);
	for (tries = 0; tries < 2000U; tries++) {
		if (!(readl(ch_ctrl) & 0x80000000U))
			break;
		udelay(1000);
	}
	if (readl(ch_ctrl) & 0x80000000U) {
		pr_warn("nvidia_rs_modeset: Kepler B1 ch%u init: still busy %08x push %#x dma %#llx ctl2 %#x pct1 %#x\n",
			ctrl, readl(ch_ctrl), readl(ch_ctrl + 0x04U),
			(unsigned long long)pb_dma,
			readl(ch_ctrl + 0x08U), readl(ch_ctrl + 0x0cU));
		return -EBUSY;
	}

	kep_b1_dump_chan(dev, ctrl, core ? "chan_init core" : "chan_init base");
	return 0;
}

/* gf119_disp_core_fini (core, ctrl 0) / gf119_disp_dmac_fini (base) parity:
 * clear the run bits (core: bit 4; base: bit 4 off, bit 12 on), then wait up
 * to 2 s for the 0x001e0000 halt/error bits to clear, log-and-continue like
 * nouveau on timeout. Run 6's fini never drained, leaving 0x610490 =
 * 0x490e0088 (bits 17-19 stuck) so the next nouveau rebind timed out -110. */
static bool kms_kepler_chan_fini(void __iomem *bar0, u32 ctrl, bool core)
{
	void __iomem *ch_ctrl = bar0 + NV_KEP_CH_CTRL + ctrl * 0x10U;
	bool stopped = false;
	u32 tries;

	if (core)
		writel(readl(ch_ctrl) & ~0x00000010U, ch_ctrl);
	else
		writel((readl(ch_ctrl) & ~0x00001010U) | 0x00001000U, ch_ctrl);
	writel(readl(ch_ctrl) & ~0x00000003U, ch_ctrl);
	for (tries = 0; tries < 2000U; tries++) {
		if (!(readl(ch_ctrl) & (0x001e0000U | 0x80000000U))) {
			stopped = true;
			break;
		}
		msleep(1);
	}
	if (!stopped)
		pr_warn("nvidia_rs_modeset: Kepler B1 ch%u fini: %08x\n",
			ctrl, readl(ch_ctrl));
	/* nvkm_disp_chan_fini calls func->fini then func->intr(false). */
	kep_chan_intr_disable(bar0, ctrl);
	return stopped;
}

/* gf119_disp_pioc_init/fini (gf119.c): the cursor immediate channel has its
 * own PIO state machine.  Activation is a full write of 1 to
 * 0x610490 + ctrl*0x10 (0x610560 for cursor ctrl13), then status bits 17:16
 * must read 01.  Deactivation clears bit 0 and waits for bits 17:16 to read 00.
 * nvkm_disp_chan_init enables the channel interrupt before init and
 * nvkm_disp_chan_fini disables it after fini. */
static int kms_kepler_pioc_init(struct nv_rs_kms_device *dev, u32 ctrl, u32 user)
{
	void __iomem *ch_ctrl = dev->kep_bar0 + NV_KEP_CH_CTRL + ctrl * 0x10U;

	dev->kep_chan_touched |= 1U << ctrl;
	kep_chan_intr_enable(dev, user);
	writel(0x00000001U, ch_ctrl);
	if (!kep_reg_mask_wait(ch_ctrl, 0x00030000U, 0x00010000U)) {
		pr_warn("nvidia_rs_modeset: Kepler B1 pioc ch%u init: %08x\n",
			user, readl(ch_ctrl));
		return -EBUSY;
	}
	if (kep_cursor_log)
		pr_info("nvidia_rs_modeset: Kepler B1 pioc ch%u init: ctrl %#x\n",
			user, readl(ch_ctrl));
	return 0;
}

static bool kms_kepler_pioc_fini(void __iomem *bar0, u32 ctrl, u32 user)
{
	void __iomem *ch_ctrl = bar0 + NV_KEP_CH_CTRL + ctrl * 0x10U;
	bool stopped;

	writel(readl(ch_ctrl) & ~0x00000001U, ch_ctrl);
	stopped = kep_reg_mask_wait(ch_ctrl, 0x00030000U, 0U);
	if (!stopped)
		pr_warn("nvidia_rs_modeset: Kepler B1 pioc ch%u fini: %08x\n",
			user, readl(ch_ctrl));
	else if (kep_cursor_log)
		pr_info("nvidia_rs_modeset: Kepler B1 pioc ch%u fini: ctrl %#x\n",
			user, readl(ch_ctrl));
	kep_chan_intr_disable(bar0, user);
	return stopped;
}

/* Stop only the channels B1 actually programmed.  A confirmed channel clears
 * its bit so a quarantined retry does not touch it again. */
static bool kms_kepler_stop_channels(void __iomem *bar0, u32 *touched)
{
	bool ok = true;

	if (!*touched)
		return true;
	if (!bar0)
		return false;
	if (*touched & NV_KEP_CHAN_CURSOR) {
		if (kms_kepler_pioc_fini(bar0, NV_KEP_CURSOR_CHAN_CTRL,
					 NV_KEP_CURSOR_CHAN_USER))
			*touched &= ~NV_KEP_CHAN_CURSOR;
		else
			ok = false;
	}
	if (*touched & NV_KEP_CHAN_CORE) {
		if (kms_kepler_chan_fini(bar0, 0U, true))
			*touched &= ~NV_KEP_CHAN_CORE;
		else
			ok = false;
	}
	if (*touched & NV_KEP_CHAN_BASE) {
		if (kms_kepler_chan_fini(bar0, 1U, false))
			*touched &= ~NV_KEP_CHAN_BASE;
		else
			ok = false;
	}
	return ok;
}

/* Return one quarantined VRAM token only after the core module confirms it
 * removed the corresponding RM object. */
static int kms_kepler_quarantine_token_free(u32 gpu_id, u64 *token)
{
	if (!token || *token == 0)
		return 0;
	if (nv_rs_modeset_vram_free(gpu_id, *token) == 0)
		return -EBUSY;
	*token = 0;
	return 0;
}

/* Release a Kepler B1 ownership record only after both channels are confirmed
 * stopped.  DMA buffers, instance memory, BAR0 mappings and the bus-master
 * enable are all retained together while the stop is unconfirmed. */
static int kms_kepler_quarantine_release(struct nv_rs_kms_kepler_quarantine *q)
{
	u32 h;
	int rc;

	if (!kms_kepler_stop_channels(q->bar0, &q->chan_touched))
		return -EBUSY;
	if (q->bus_master_on) {
		rc = nv_rs_modeset_set_bus_master(q->gpu_id, false);
		if (rc != 0)
			return rc;
		q->bus_master_on = false;
	}
	if (q->aux) {
		iounmap(q->aux);
		q->aux = NULL;
	}
	if (q->inst) {
		iounmap(q->inst);
		q->inst = NULL;
	}
	rc = kms_kepler_quarantine_token_free(q->gpu_id, &q->inst_token);
	if (rc != 0)
		return rc;
	if (q->crc_va) {
		iounmap(q->crc_va);
		q->crc_va = NULL;
	}
	rc = kms_kepler_quarantine_token_free(q->gpu_id, &q->crc_token);
	if (rc != 0)
		return rc;
	if (q->sync_va) {
		iounmap(q->sync_va);
		q->sync_va = NULL;
	}
	rc = kms_kepler_quarantine_token_free(q->gpu_id, &q->sync_token);
	if (rc != 0)
		return rc;
	if (q->lut_va) {
		iounmap(q->lut_va);
		q->lut_va = NULL;
	}
	rc = kms_kepler_quarantine_token_free(q->gpu_id, &q->lut_token);
	if (rc != 0)
		return rc;
	if (q->core_pb.os_handle)
		nv_rs_modeset_dma_free(&q->core_pb);
	for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++) {
		if (q->base_pb[h].os_handle)
			nv_rs_modeset_dma_free(&q->base_pb[h]);
	}
	if (q->bar0) {
		iounmap(q->bar0);
		q->bar0 = NULL;
	}
	return 0;
}

/* Retry any quarantined B1 teardown for this GPU.  New B1 initialization is
 * blocked while the previous channels cannot be confirmed stopped.  The list
 * lock is not held across the release: stopping channels and toggling bus
 * master sleep and take PCI/RM locks. */
static int kms_kepler_quarantine_process(u32 gpu_id)
{
	for (;;) {
		struct nv_rs_kms_kepler_quarantine *q = NULL, *iter;
		int rc;

		mutex_lock(&nv_rs_kep_quarantine_lock);
		list_for_each_entry(iter, &nv_rs_kep_quarantine_list, link) {
			if (iter->gpu_id == gpu_id) {
				q = iter;
				break;
			}
		}
		if (q)
			list_del_init(&q->link);
		mutex_unlock(&nv_rs_kep_quarantine_lock);
		if (!q)
			return 0;

		rc = kms_kepler_quarantine_release(q);
		if (rc != 0) {
			pr_warn_ratelimited("nvidia_rs_modeset: Kepler B1 quarantine on gpu_id=%u still unresolved (%d, touched %#x)\n",
					    gpu_id, rc, q->chan_touched);
			mutex_lock(&nv_rs_kep_quarantine_lock);
			list_add_tail(&q->link, &nv_rs_kep_quarantine_list);
			mutex_unlock(&nv_rs_kep_quarantine_lock);
			return rc;
		}
		kfree(q);
	}
}

/* Module unload cannot keep the quarantine list: the device records are gone
 * and nothing will retry them.  Attempt a release per entry; if the channels
 * still cannot be confirmed stopped, stop further DMA as best we can, park the
 * DMA buffers in the core module (client 0, released only on a confirmed GPU
 * quiesce), unmap ioremaps, and leave the VRAM tokens allocated rather than
 * return memory a live channel may still fetch. */
static void kms_kepler_quarantine_exit(void)
{
	for (;;) {
		struct nv_rs_kms_kepler_quarantine *q;
		u32 h;
		int rc;

		mutex_lock(&nv_rs_kep_quarantine_lock);
		if (list_empty(&nv_rs_kep_quarantine_list)) {
			mutex_unlock(&nv_rs_kep_quarantine_lock);
			return;
		}
		q = list_first_entry(&nv_rs_kep_quarantine_list,
				     struct nv_rs_kms_kepler_quarantine, link);
		list_del_init(&q->link);
		mutex_unlock(&nv_rs_kep_quarantine_lock);

		rc = kms_kepler_quarantine_release(q);
		if (rc == 0) {
			kfree(q);
			continue;
		}

		pr_err("nvidia_rs_modeset: Kepler B1 quarantine on gpu_id=%u unresolved at unload (%d, touched %#x); parking DMA resources and leaking VRAM tokens\n",
		       q->gpu_id, rc, q->chan_touched);
		if (q->bus_master_on) {
			rc = nv_rs_modeset_set_bus_master(q->gpu_id, false);
			if (rc != 0)
				pr_warn("nvidia_rs_modeset: could not disable bus master for gpu_id=%u at unload (%d)\n",
					q->gpu_id, rc);
		}
		if (q->core_pb.os_handle)
			nv_rs_modeset_dma_park(&q->core_pb, q->gpu_id, 0U);
		for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++) {
			if (q->base_pb[h].os_handle)
				nv_rs_modeset_dma_park(&q->base_pb[h], q->gpu_id, 0U);
		}
		if (q->aux)
			iounmap(q->aux);
		if (q->inst)
			iounmap(q->inst);
		if (q->crc_va)
			iounmap(q->crc_va);
		if (q->sync_va)
			iounmap(q->sync_va);
		if (q->lut_va)
			iounmap(q->lut_va);
		if (q->bar0)
			iounmap(q->bar0);
		kfree(q);
	}
}

static void kms_kepler_b1_fini(struct nv_rs_kms_device *dev)
{
	struct nv_rs_kms_kepler_quarantine q;
	struct nv_rs_kms_kepler_quarantine *slot = dev->kep_q_slot;
	u32 h;
	int rc;

	memset(&q, 0, sizeof(q));
	q.gpu_id = dev->gpu_id;
	q.chan_touched = dev->kep_chan_touched;
	q.bus_master_on = dev->kep_bus_master_on;
	q.bar0 = dev->kep_bar0;
	q.aux = dev->kep_aux;
	q.inst_token = dev->kep_inst_token;
	q.inst = dev->kep_inst;
	q.crc_token = dev->kep_crc_token;
	q.crc_va = dev->kep_crc_va;
	q.sync_token = dev->kep_sync_token;
	q.sync_va = dev->kep_sync_va;
	q.lut_token = dev->kep_lut_token;
	q.lut_va = dev->kep_lut_va;
	q.core_pb = dev->kep_core_pb;
	for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++)
		q.base_pb[h] = dev->kep_base_pb[h];

	/* gf119_disp_fini: disable all display interrupts before the GPU loses
	 * context.  Otherwise the inherited supervisor/display IRQ can fire
	 * before the GPU resumes from S3 and storm the boot CPU. */
	if (dev->kep_bar0)
		writel(0U, dev->kep_bar0 + NV_KEP_INTR_ENABLE);

	dev->kep_q_slot = NULL;
	dev->kep_b1_ready = false;
	dev->kep_chan_touched = 0;
	dev->kep_bus_master_on = false;
	dev->kep_bar0 = NULL;
	dev->kep_aux = NULL;
	dev->kep_dpcd_done = false;
	dev->kep_dp_ch_valid = false;
	dev->kep_dp_ch = 0xffffffffU;
	dev->kep_dp_trained = false;
	dev->kep_inst_token = 0;
	dev->kep_inst = NULL;
	dev->kep_crc_token = 0;
	dev->kep_crc_va = NULL;
	dev->kep_crc_ready = false;
	dev->kep_sync_token = 0;
	dev->kep_sync_va = NULL;
	dev->kep_sync_ready = false;
	dev->kep_sync_busy = 0;
	dev->kep_lut_token = 0;
	dev->kep_lut_vram = 0;
	dev->kep_lut_va = NULL;
	dev->kep_lut_ready = false;
	dev->kep_lut_loaded = false;
	dev->kep_lut_active = false;
	dev->kep_lut_buffer = 0;
	dev->kep_lut_active_buffer = 0;
	dev->kep_lut_pending = false;
	dev->kep_lut_cur = NULL;
	dev->kep_lut_size = 0;
	dev->kep_lut_lo = 0;
	dev->kep_lut_origin = 0;
	memset(&dev->kep_core_pb, 0, sizeof(dev->kep_core_pb));
	for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++) {
		memset(&dev->kep_base_pb[h], 0, sizeof(dev->kep_base_pb[h]));
		dev->kep_head_submitted[h] = false;
		dev->kep_head_done[h] = false;
		dev->kep_head_logged[h] = false;
		dev->kep_head_disable_pending[h] = false;
		dev->kep_head_disable_sync_off[h] = 0;
	}
	dev->kep_b1_mode_valid = false;
	dev->kep_b1_commit_valid = false;

	if (!q.chan_touched && !q.bus_master_on && !q.bar0 && !q.aux &&
	    !q.inst && !q.inst_token && !q.crc_va && !q.crc_token &&
	    !q.sync_va && !q.sync_token && !q.lut_va && !q.lut_token &&
	    !q.core_pb.os_handle) {
		bool any_base = false;

		for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++)
			if (q.base_pb[h].os_handle)
				any_base = true;
		if (!any_base) {
			kfree(slot);
			return;
		}
	}

	rc = kms_kepler_quarantine_release(&q);
	if (rc == 0) {
		kfree(slot);
		return;
	}

	pr_warn("nvidia_rs_modeset: Kepler B1 teardown unresolved (%d); quarantining display DMA resources on gpu_id=%u\n",
		rc, q.gpu_id);
	if (!slot)
		slot = kzalloc(sizeof(*slot), GFP_KERNEL);
	if (!slot) {
		pr_err("nvidia_rs_modeset: Kepler B1 quarantine allocation failed; retaining resources without teardown\n");
		return;
	}
	*slot = q;
	INIT_LIST_HEAD(&slot->link);
	mutex_lock(&nv_rs_kep_quarantine_lock);
	list_add_tail(&slot->link, &nv_rs_kep_quarantine_list);
	mutex_unlock(&nv_rs_kep_quarantine_lock);
}

/* 470.256.02 Kepler FB sizing reaches 0x11f20c; map two MiB for the read-only probe. */
#define NV_KEP_PROBE_SIZE		0x00200000U

static int kms_kepler_bar0_read32(void *cookie, u32 offset, u32 *value)
{
	void __iomem *bar0 = cookie;

	if (!bar0 || !value || offset > (NV_KEP_PROBE_SIZE - 4U))
		return -1;
	*value = readl(bar0 + offset);
	return 0;
}

/* Kepler has no pre-GSP engine activation path, so nothing publishes the user VRAM
 * region that nv_rs_modeset_vram_alloc() (the B1 display instance and every DRM
 * scanout buffer) and the display caps need. Measure the FB with the 470.256.02
 * sizing arm -- the same read_kepler_fb_bytes() read_vram_bytes_for_family() uses --
 * through a read-only BAR0 map, and publish the legacy_vram_window() region exactly
 * as activate_legacy_runtime() does for Maxwell/Pascal. No register is written. */
static void kep_io_zero32(void __iomem *base, u32 bytes)
{
	u32 i;

	for (i = 0; i < bytes; i += 4U)
		writel(0U, base + i);
	/* Flush posted writes before any hardware pointer publishes this RAM. */
	wmb();
	(void)readl(base + bytes - 4U);
}

static void kms_kepler_publish_vram(struct nv_rs_kms_device *dev)
{
	void __iomem *bar0;
	u64 last = 0;

	if (dev->caps.vram_user_last != 0 || dev->caps.bar0_phys == 0 ||
	    dev->caps.bar0_size < NV_KEP_PROBE_SIZE)
		return;
	bar0 = ioremap(dev->caps.bar0_phys, NV_KEP_PROBE_SIZE);
	if (!bar0)
		return;
	if (nv_rs_kepler_publish_vram(dev->gpu_id, kms_kepler_bar0_read32,
				      bar0, &last) == 0 && last != 0) {
		dev->caps.vram_user_last = last;
		pr_info("nvidia_rs_modeset: Kepler VRAM user range ends at %#llx (ctxdma limit %#x)\n",
			(unsigned long long)last, (u32)(last >> 8));
	}
	iounmap(bar0);
}

static int kms_kepler_b1_init(struct nv_rs_kms_device *dev)
{
	struct nv_rs_modeset_vram_alloc inst;
	u32 used[8];
	u32 nused = 0;
	u32 inst_ptr, clk = 0, sor = 0;
	u32 sor_head, sor_proto;
	u32 limit8;
	u32 i;
	int rc;

	rc = kms_kepler_quarantine_process(dev->gpu_id);
	if (rc != 0) {
		pr_warn("nvidia_rs_modeset: Kepler B1 initialization blocked by unresolved prior teardown (%d)\n",
			rc);
		return rc;
	}

	if (!dev->caps.display_present || dev->caps.disp_class != 0x9170U ||
	    dev->caps.bar0_phys == 0 ||
	    dev->caps.bar0_size < (NV_RS_KEP_BAR0_BASE + NV_RS_KEP_BAR0_SIZE) ||
	    !dev->rm_open) {
		pr_info("nvidia_rs_modeset: Kepler B1 unavailable (display %u, class %#x, BAR0 %#llx+%#llx, rm %u)\n",
			dev->caps.display_present, dev->caps.disp_class,
			(unsigned long long)dev->caps.bar0_phys,
			(unsigned long long)dev->caps.bar0_size, dev->rm_open);
		return -EOPNOTSUPP;
	}

	/* The quarantine retry above confirmed that the previous B1 channels
	 * stopped, so retained scanout VRAM can be handed back now. */
	kms_kepler_retained_mem_process(dev->gpu_id);

	kms_kepler_publish_vram(dev);
	if (dev->caps.vram_user_last == 0) {
		pr_info("nvidia_rs_modeset: Kepler B1 unavailable (no VRAM user range)\n");
		return -EOPNOTSUPP;
	}

	/* Reserve the quarantine container before creating any resource so a
	 * later channel-stop failure never has to free or lose them. */
	dev->kep_q_slot = kzalloc(sizeof(*dev->kep_q_slot), GFP_KERNEL);
	if (!dev->kep_q_slot)
		return -ENOMEM;

	kep_super_verbose = 8U;

	dev->kep_bar0 = ioremap(dev->caps.bar0_phys + NV_RS_KEP_BAR0_BASE,
				NV_RS_KEP_BAR0_SIZE);
	if (!dev->kep_bar0) {
		rc = -ENOMEM;
		goto fail;
	}
	{
		u32 acc = readl(dev->kep_bar0 + NV_KEP_DISP_ACCESS);

		if (acc & 1U) {
			writel(acc & ~1U, dev->kep_bar0 + NV_KEP_DISP_ACCESS);
			pr_info("nvidia_rs_modeset: Kepler B1 cleared display access bit0 %#x -> %#x\n",
				acc, readl(dev->kep_bar0 + NV_KEP_DISP_ACCESS));
		}
	}

	/* The AUX block (0xe4c0..0xe5ff), the GPIO block (0xd600..0xd800) and the
	 * VBIOS script's SPLL/spread words (0xe800/0xe820/0xea80) are well below
	 * the display window (0x600000), so kep_dpcd_probe and kep_dp_scripts get
	 * their own map of the low end of BAR0; the register offsets are absolute
	 * BAR0 offsets and address this map directly (see NV_KEP_DIAG_SIZE above --
	 * mapping a sub-base and adding absolute offsets on top is what broke
	 * run-29). It is optional: a failed map must not fail B1 bring-up
	 * (default 0 leaves it NULL). */
	if (kep_dpcd_probe || kep_dp_scripts) {
		dev->kep_aux = ioremap(dev->caps.bar0_phys, NV_KEP_DIAG_SIZE);
		if (!dev->kep_aux)
			pr_warn("nvidia_rs_modeset: Kepler B1 diag map failed; dpcd probe/scripts off\n");
	}

	/* Log the display instance pointer left by the previous display owner:
	 * nouveau's unbind leaves a live instance ((addr >> 8) | 9), while a
	 * cold boot with no prior driver leaves the firmware's enable-only
	 * value (0x00000001 observed on mbp113) or 0.  B1 builds and publishes
	 * its own instance below, so none of these values is a refusal. */
	inst_ptr = readl(dev->kep_bar0 + NV_KEP_DISP_INST_PTR);
	pr_info("nvidia_rs_modeset: Kepler B1 display instance pointer %#x (%s)\n",
		inst_ptr,
		inst_ptr == 0U ? "cold boot" :
		((inst_ptr & 0xffU) == 9U ? "live" : "firmware"));

	/* Locate the SOR still driving the panel. The SOR->head route is the core
	 * channel's SOR_SET_CONTROL method (0x200 + sor*0x20, class 0x917d), but
	 * B9.0b shows nouveau's unbind clears both the cur method window
	 * (0x640200+sor*0x20) and the head shadow, so the route word reads 0 after
	 * unbind and cannot identify the panel SOR (runs 4/5: all four read 0x0).
	 * What survives unbind and is SOR-specific is the DP link state: the link
	 * clock field clksor = bits 22:18 of 0x612300+sor*0x800 (gf119_sor_dp_links;
	 * SOR2 holds 0xa = 2.7 Gb/s for the panel while the TMDS SORs hold 0x6) and
	 * the trained 4-lane drive at 0x61c118+sor*0x800 (gf119_sor_dp_drive; SOR2
	 * holds 0x25252525). Sample every candidate discriminator for all four SORs
	 * and log them, then rank: a live DP route word wins, else a programmed DP
	 * control register, else a nonzero lane drive, else a programmed DP rate;
	 * within a rank the higher clksor (the rate the panel negotiated) wins.
	 * The commit re-derives the route word as proto << 8 | BIT(head), so only
	 * sor/clock are load-bearing here. */
	sor_head = 0;
	sor_proto = 0;
	if (dev->kep_suspend_restore && dev->kep_resume_sor_valid) {
		sor = dev->kep_resume_sor;
		sor_head = dev->kep_resume_sor_head;
		sor_proto = dev->kep_resume_sor_proto;
		clk = dev->kep_resume_sor_clock;
		pr_info("nvidia_rs_modeset: Kepler B1 resume SOR%u head%u proto %u clock %#x (saved)\n",
			sor, sor_head, sor_proto, clk);
	} else {
		u32 rank = 0, rank_clksor = 0;

		for (i = 0; i < 4U; i++) {
			u32 ctl = readl(dev->kep_bar0 + NV_KEP_SOR_CTRL(i));
			u32 pwr = readl(dev->kep_bar0 + NV_KEP_SOR_POWER(i));
			u32 seq = readl(dev->kep_bar0 + NV_KEP_SOR_POWER2(i));
			u32 c = readl(dev->kep_bar0 + NV_KEP_SOR_CLOCK(i));
			u32 clksor = (c >> 18) & 0x1fU;
			u32 dpctrl = readl(dev->kep_bar0 + NV_KEP_SOR_DPCTRL(i));
			u32 drive = readl(dev->kep_bar0 + NV_KEP_SOR_DRIVE(i));
			u32 route = readl(dev->kep_bar0 + NV_KEP_CH_USER +
					  NV_KEP_CORE_SOR_SET_CTRL(i));
			u32 asy = readl(dev->kep_bar0 + NV_KEP_CH_ASY +
					NV_KEP_CORE_SOR_SET_CTRL(i));
			u32 owner = route & 0xfU;
			u32 proto = (route >> 8) & 0xfU;
			u32 here = kep_sor_state_rank(route, dpctrl, drive, clksor);

			pr_info("nvidia_rs_modeset: SOR%u route %#x asy %#x power %#x seq %#x clock %#x clksor %#x dpctrl %#x drive %#x caps %#x\n",
				i, route, asy, pwr, seq, c, clksor, dpctrl,
				drive, ctl);

			if (here == 0U)
				continue;

			if (here > rank || (here == rank && clksor > rank_clksor)) {
				rank = here;
				rank_clksor = clksor;
				sor = i;
				clk = c;
				sor_head = (owner != 0U) ?
					(u32)__builtin_ctz(owner) : 0U;
				sor_proto = (proto == 8U || proto == 9U) ?
					proto : 0U;
			}
		}
		if (rank != 0U)
			pr_info("nvidia_rs_modeset: Kepler B1 SOR%u selected (rank %u, clksor %#x)\n",
				sor, rank, rank_clksor);
	}
	if (clk == 0U) {
		rc = -EAGAIN;
		goto fail;
	}

	dev->kep_sor = sor;
	dev->kep_sor_head = sor_head;
	dev->kep_sor_proto = sor_proto;
	dev->kep_sor_clock = clk;
	if (kep_sor_restore) {
		u32 anchor = kep_sor_anchor_word(sor, NV_KEP_SOR_CLOCK(sor));

		if (anchor != 0U) {
			pr_info("nvidia_rs_modeset: Kepler B1 SOR%u clksor: anchor %#x overrides post-unbind %#x (kep_sor_restore)\n",
				sor, anchor, clk);
			dev->kep_sor_clock = anchor;
		}
	}
	dev->kep_ram_user_last = dev->caps.vram_user_last;
	dev->kep_fb_kind = dev->caps.generic_page_kind;

	memset(&inst, 0, sizeof(inst));
	/* FROM_TOP: the instance must not land in low VRAM (the core channel's
	 * surface offset 0 and the firmware areas live there). */
	rc = nv_rs_modeset_vram_alloc(dev->gpu_id, NV_KEP_INST_SIZE,
				      NV_KEP_INST_SIZE, 1U | 4U, &inst);
	if (rc != 0 || inst.size < NV_KEP_INST_SIZE || !inst.bar1_mappable) {
		rc = rc ? rc : -ENOMEM;
		goto fail;
	}
	dev->kep_inst_token = inst.token;
	dev->kep_inst_vram = inst.vram_offset;
	dev->kep_inst = ioremap(inst.bar1_phys, NV_KEP_INST_SIZE);
	if (!dev->kep_inst) {
		rc = -ENOMEM;
		goto fail;
	}

	/* Fresh instance: RAMHT at 0, then the 24-byte ctxdma gpuobjs. */
	kep_io_zero32(dev->kep_inst, 0x00002000U);
	memset(used, 0, sizeof(used));

	/* facts.video.last is already the inclusive last byte, i.e. exactly
	 * ram_user - 1. */
	limit8 = (u32)(dev->kep_ram_user_last >> 8);

	/* GK107 is chipset 0xe7 (>= 0xd0): the display parses gf119-format
	 * ctxdma objects (dma-usergf119.c), so the VRAM dummy is nouveau's
	 * zero-size non-VM default: kind PITCH (0), page SP (1<<6), VRAM RW
	 * (0x9) -> flags0 0x49, start 0, limit ram_user-1 in >>8 units. */
	rc = kep_ramht_insert(dev->kep_inst, used, &nused, 0U,
			      NV_KEP_HANDLE_VRAM, NV_KEP_CORE_CTXDMA_OFF);
	if (rc != 0)
		goto fail;
	kep_ctxdma_write(dev->kep_inst, NV_KEP_CORE_CTXDMA_OFF,
			 NV_KEP_DMA_FLAGS0_VRAM_SP, 0U, limit8);

	/* gf119 FB ctxdma, handle 0xfb000000 (kind 0, PITCH storage in the
	 * base surface); page SP keeps the fetch unswizzled for identity-BAR1
	 * VRAM. */
	rc = kep_ramht_insert(dev->kep_inst, used, &nused, 1U,
			      NV_KEP_HANDLE_FB, NV_KEP_FB_PITCH_CTXDMA_OFF);
	if (rc != 0)
		goto fail;
	kep_ctxdma_write(dev->kep_inst, NV_KEP_FB_PITCH_CTXDMA_OFF,
			 NV_KEP_DMA_FLAGS0_VRAM(0U), 0U, limit8);

	/* Block-linear equivalent: gf119 FB ctxdma with page kind 0xfe and
	 * handle 0xfb0000fe (NV50_DISP_HANDLE_WNDW_CTX(0xfe)), coupled with the
	 * BLOCKLINEAR base surface; page SP as above. Both objects cover all of
	 * user VRAM in the gf119 >>8 form. */
	rc = kep_ramht_insert(dev->kep_inst, used, &nused, 1U,
			      NV_KEP_HANDLE_FB_KIND, NV_KEP_FB_KIND_CTXDMA_OFF);
	if (rc != 0)
		goto fail;
	kep_ctxdma_write(dev->kep_inst, NV_KEP_FB_KIND_CTXDMA_OFF,
			 NV_KEP_DMA_FLAGS0_VRAM(NV_KEP_FB_KIND), 0U, limit8);

	/* kep_crc_probe: one 4 KiB VRAM ring as its own dmaobj, exactly like
	 * nouveau's kmsCrcNtfy (a per-notifier handle, VRAM target, page SP).
	 * The RAMHT/ctxdma go in with the instance, before 0x610010 publishes it,
	 * and the ring is zeroed so an untouched entry reads as output_crc 0. */
	if (kep_crc_probe && dev->caps.bar1_phys != 0) {
		struct nv_rs_modeset_vram_alloc crc;

		memset(&crc, 0, sizeof(crc));
		rc = nv_rs_modeset_vram_alloc(dev->gpu_id, NV_KEP_CRC_NOTIFIER_SIZE,
					      4096ULL, 1U | 4U, &crc);
		if (rc != 0 || crc.size < NV_KEP_CRC_NOTIFIER_SIZE ||
		    !crc.bar1_mappable) {
			pr_warn("nvidia_rs_modeset: Kepler B1 CRC notifier alloc failed (%d, %llu bytes)\n",
				rc, (unsigned long long)crc.size);
			rc = 0;   /* the proof is optional; do not fail B1 for it */
		} else {
			dev->kep_crc_token = crc.token;
			dev->kep_crc_vram = crc.vram_offset;
			dev->kep_crc_va = ioremap(crc.bar1_phys,
						  NV_KEP_CRC_NOTIFIER_SIZE);
			rc = kep_bind_vram_ctxdma(dev->kep_inst, used, &nused,
						  0U, NV_KEP_HANDLE_CRC,
						  NV_KEP_CRC_CTXDMA_OFF,
						  dev->kep_crc_vram,
						  NV_KEP_CRC_NOTIFIER_SIZE);
			if (rc != 0 || !dev->kep_crc_va) {
				pr_warn("nvidia_rs_modeset: Kepler B1 CRC notifier bind failed (%d)\n",
					rc);
				rc = 0;
			} else {
				kep_io_zero32(dev->kep_crc_va,
					      NV_KEP_CRC_NOTIFIER_SIZE);
				dev->kep_crc_ready = true;
				pr_info("nvidia_rs_modeset: Kepler B1 crc notifier vram %#llx bar1 %#llx handle %#x\n",
					(unsigned long long)dev->kep_crc_vram,
					(unsigned long long)crc.bar1_phys,
					NV_KEP_HANDLE_CRC);
			}
		}
	}

	/* Mandatory core completion notifier: every B1 UPDATE is confirmed by a
	 * fresh COMPLETION_0.DONE write from the channel, never by comparing arm
	 * registers that may still hold an older submission with identical
	 * values.  Fail initialization rather than publish a device that cannot
	 * prove per-submission apply. */
	if (dev->caps.bar1_phys != 0) {
		struct nv_rs_modeset_vram_alloc sync;

		memset(&sync, 0, sizeof(sync));
		rc = nv_rs_modeset_vram_alloc(dev->gpu_id, NV_KEP_SYNC_NOTIFIER_SIZE,
					      4096ULL, 1U | 4U, &sync);
		if (rc != 0 || sync.size < NV_KEP_SYNC_NOTIFIER_SIZE ||
		    !sync.bar1_mappable) {
			rc = rc ? rc : -ENOMEM;
			pr_warn("nvidia_rs_modeset: Kepler B1 sync notifier alloc failed (%d)\n",
				rc);
			goto fail;
		}
		dev->kep_sync_token = sync.token;
		dev->kep_sync_va = ioremap(sync.bar1_phys, NV_KEP_SYNC_NOTIFIER_SIZE);
		if (!dev->kep_sync_va) {
			rc = -ENOMEM;
			pr_warn("nvidia_rs_modeset: Kepler B1 sync notifier map failed\n");
			goto fail;
		}
		kep_io_zero32(dev->kep_sync_va, NV_KEP_SYNC_NOTIFIER_SIZE);
		rc = kep_bind_vram_ctxdma(dev->kep_inst, used, &nused, 0U,
					  NV_KEP_HANDLE_SYNC,
					  NV_KEP_SYNC_CTXDMA_OFF,
					  sync.vram_offset,
					  NV_KEP_SYNC_NOTIFIER_SIZE);
		if (rc != 0) {
			pr_warn("nvidia_rs_modeset: Kepler B1 sync notifier bind failed (%d)\n",
				rc);
			goto fail;
		}
		dev->kep_sync_ready = true;
		pr_info("nvidia_rs_modeset: Kepler B1 sync notifier vram %#llx bar1 %#llx handle %#x ctxrb %#x/%#x/%#x/%#x/%#x/%#x ch %#x/%#x\n",
			(unsigned long long)sync.vram_offset,
			(unsigned long long)sync.bar1_phys,
			NV_KEP_HANDLE_SYNC,
			readl(dev->kep_inst + NV_KEP_SYNC_CTXDMA_OFF),
			readl(dev->kep_inst + NV_KEP_SYNC_CTXDMA_OFF + 4U),
			readl(dev->kep_inst + NV_KEP_SYNC_CTXDMA_OFF + 8U),
			readl(dev->kep_inst + NV_KEP_SYNC_CTXDMA_OFF + 12U),
			readl(dev->kep_inst + NV_KEP_SYNC_CTXDMA_OFF + 16U),
			readl(dev->kep_inst + NV_KEP_SYNC_CTXDMA_OFF + 20U),
			readl(dev->kep_bar0 + NV_KEP_CH_CTRL),
			readl(dev->kep_bar0 + NV_KEP_CH_CTRL + 0x10U));
	} else {
		rc = -EOPNOTSUPP;
		pr_warn("nvidia_rs_modeset: Kepler B1 sync notifier unavailable without BAR1\n");
		goto fail;
	}

	/* Output gamma LUT memory: two 1025-entry buffers behind the same whole-VRAM
	 * ctxdma the head/cursor use.  Kept BAR1-mappable so the CPU writes the
	 * table directly before the Core commit switches ORIGIN to the new buffer. */
	{
		struct nv_rs_modeset_vram_alloc lut;

		memset(&lut, 0, sizeof(lut));
		rc = nv_rs_modeset_vram_alloc(dev->gpu_id, NV_KEP_LUT_TOTAL_BYTES,
					      4096ULL, 1U | 4U, &lut);
		if (rc != 0 || lut.size < NV_KEP_LUT_TOTAL_BYTES ||
		    !lut.bar1_mappable) {
			rc = rc ? rc : -ENOMEM;
			pr_warn("nvidia_rs_modeset: Kepler B1 output LUT alloc failed (%d)\n",
				rc);
			goto fail;
		}
		dev->kep_lut_token = lut.token;
		dev->kep_lut_vram = lut.vram_offset;
		dev->kep_lut_va = ioremap(lut.bar1_phys, NV_KEP_LUT_TOTAL_BYTES);
		if (!dev->kep_lut_va) {
			rc = -ENOMEM;
			pr_warn("nvidia_rs_modeset: Kepler B1 output LUT map failed\n");
			goto fail;
		}
		kep_io_zero32(dev->kep_lut_va, NV_KEP_LUT_TOTAL_BYTES);
		dev->kep_lut_ready = true;
		dev->kep_lut_loaded = false;
		dev->kep_lut_active = false;
		dev->kep_lut_buffer = 0;
		dev->kep_lut_active_buffer = 0;
		dev->kep_lut_pending = false;
		dev->kep_lut_cur = NULL;
		dev->kep_lut_size = 0;
		dev->kep_lut_lo = 0;
		dev->kep_lut_origin = 0;
		pr_info("nvidia_rs_modeset: Kepler B1 output LUT vram %#llx bar1 %#llx\n",
			(unsigned long long)dev->kep_lut_vram,
			(unsigned long long)lut.bar1_phys);
	}

	if (kep_restore_globals) {
		writel(0x01000000U, dev->kep_bar0 + NV_KEP_GLOBAL_610058);
		writel(0x00000002U, dev->kep_bar0 + NV_KEP_GLOBAL_610074);
		writel(0x00000200U, dev->kep_bar0 + NV_KEP_GLOBAL_6101e0);
		pr_info("nvidia_rs_modeset: Kepler B1 b1-init: display globals restored %#x/%#x/%#x\n",
			readl(dev->kep_bar0 + NV_KEP_GLOBAL_610058),
			readl(dev->kep_bar0 + NV_KEP_GLOBAL_610074),
			readl(dev->kep_bar0 + NV_KEP_GLOBAL_6101e0));
	}

	/* gf119_disp_init parity (REA B9.1): the EVO capability copy, the vbios
	 * steal, interrupt enable and the underflow mask that B1 previously
	 * skipped. Order mirrors gf119.c exactly (caps -> steal -> inst ptr ->
	 * interrupts -> underflow); offsets are gf119's, not nv50's. Head ids come
	 * from 0x612004 bits 0:3 bounded by the PFB head count 0x022448. */
	{
		void __iomem *pfb;
		u32 head_mask, head_nr, heads[4], nheads = 0, h;

		head_mask = readl(dev->kep_bar0 + NV_KEP_HEAD_MASK) & 0xfU;
		pfb = ioremap(dev->caps.bar0_phys + 0x22000U, 0x1000U);
		if (pfb) {
			head_nr = readl(pfb + NV_KEP_PFB_HEAD_CNT);   /* 0x022448 */
			iounmap(pfb);
		} else {
			head_nr = 4U;
			pr_warn("nvidia_rs_modeset: Kepler B1 PFB head-count map failed, head_mask %#x, assuming 4 heads\n",
				head_mask);
		}
		pr_info("nvidia_rs_modeset: Kepler B1 gf119_disp_init: head_mask %#x head_nr %#x steal_ctl %#x\n",
			head_mask, head_nr,
			readl(dev->kep_bar0 + NV_KEP_STEAL_CTRL));
		for (h = 0; h < 4U && h < head_nr; h++)
			if ((head_mask >> h) & 1U)
				heads[nheads++] = h;

		/* CRTC caps per head. */
		for (h = 0; h < nheads; h++) {
			u32 hoff = heads[h] * 0x800U;

			writel(readl(dev->kep_bar0 + NV_KEP_CRTC_CAPS_SRC(hoff)),
			       dev->kep_bar0 + NV_KEP_CRTC_CAPS_DST(hoff));
			writel(readl(dev->kep_bar0 + NV_KEP_CRTC_CAPS_SRC(hoff) + 4U),
			       dev->kep_bar0 + NV_KEP_CRTC_CAPS_DST(hoff) + 4U);
			writel(readl(dev->kep_bar0 + NV_KEP_CRTC_CAPS_SRC(hoff) + 8U),
			       dev->kep_bar0 + NV_KEP_CRTC_CAPS_DST(hoff) + 8U);
		}
		/* DAC caps (gf119_dac_cnt = 4, unconditional). */
		for (h = 0; h < 4U; h++)
			writel(readl(dev->kep_bar0 + NV_KEP_DAC_CAPS_SRC(h)),
			       dev->kep_bar0 + NV_KEP_DAC_CAPS_DST(h));
		/* SOR caps (gf119_sor_cnt = 8, unconditional); the source
		 * 0x61c000+sor*0x800 is NV_KEP_SOR_CTRL, the caps register the
		 * scan above reads. */
		for (h = 0; h < 8U; h++)
			writel(readl(dev->kep_bar0 + NV_KEP_SOR_CTRL(h)),
			       dev->kep_bar0 + NV_KEP_SOR_CAPS_DST(h));

		/* Steal the display from the VBIOS if it still owns it. */
		if (readl(dev->kep_bar0 + NV_KEP_STEAL_CTRL) & 0x100U) {
			writel(0x100U, dev->kep_bar0 + NV_KEP_STEAL_CTRL);
			writel(readl(dev->kep_bar0 + NV_KEP_STEAL_HANDSHAKE) & ~0x1U,
			       dev->kep_bar0 + NV_KEP_STEAL_HANDSHAKE);
			if (!kep_bit_clear_wait(dev->kep_bar0 + NV_KEP_STEAL_HANDSHAKE,
						0x2U)) {
				pr_warn("nvidia_rs_modeset: Kepler B1 vbios steal handshake timeout (%#x)\n",
					readl(dev->kep_bar0 + NV_KEP_STEAL_HANDSHAKE));
				rc = -EBUSY;
				goto fail;
			}
			pr_info("nvidia_rs_modeset: Kepler B1 stole display from VBIOS\n");
		}

		/* Point EVO at the display instance (hash table + objects). */
		writel(((u32)(dev->kep_inst_vram >> 8)) | 9U,
		       dev->kep_bar0 + NV_KEP_DISP_INST_PTR);

		/* Enable supervisor interrupts, disable everything else. */
		writel(0U, dev->kep_bar0 + NV_KEP_INTR_MASK);
		writel(0U, dev->kep_bar0 + NV_KEP_INTR_ERR);
		writel(0x307U, dev->kep_bar0 + NV_KEP_INTR_ENABLE);

		/* Disable underflow reporting (gk104 boards whose production vbios
		 * leaves it enabled by default). */
		for (h = 0; h < nheads; h++) {
			u32 hoff = heads[h] * 0x800U;

			writel((readl(dev->kep_bar0 + NV_KEP_UNDERFLOW(hoff)) & ~0x111U) |
			       0x10U, dev->kep_bar0 + NV_KEP_UNDERFLOW(hoff));
		}
	}

	/* The display engine fetches the pushbuffer and instance by host DMA, so PCI
	 * bus mastering must be on before the channels can make progress. The Kepler RM
	 * open refuses (-95) before the legacy bus-master enable, so turn it on here via
	 * the main module (it owns the pci_dev for this gpu_id). */
	rc = nv_rs_modeset_set_bus_master(dev->gpu_id, true);
	if (rc != 0) {
		pr_warn("nvidia_rs_modeset: Kepler B1 bus-master enable failed (%d)\n", rc);
		/* -EIO means pci_set_master() ran and its readback failed; the
		 * bus-master enable may still be active, so record it and let the
		 * failure cleanup try to disable it. Other errors (removed,
		 * suspend-revoked, no lease) return before touching PCI_COMMAND. */
		if (rc == -EIO)
			dev->kep_bus_master_on = true;
		goto fail;
	}
	dev->kep_bus_master_on = true;

	rc = nv_rs_modeset_dma_alloc(dev->gpu_id, NVDISP_PB_RING_BYTES,
				     &dev->kep_core_pb);
	if (rc != 0 || (dev->kep_core_pb.dma_addr & 0x3ffULL)) {
		rc = rc ? rc : -EINVAL;
		goto fail;
	}
	rc = nv_rs_modeset_dma_alloc(dev->gpu_id, NVDISP_PB_RING_BYTES,
				     &dev->kep_base_pb[0]);
	if (rc != 0 || (dev->kep_base_pb[0].dma_addr & 0x3ffULL)) {
		rc = rc ? rc : -EINVAL;
		goto fail;
	}
	/* Fresh pushbuffers start empty: reset write cursors that a torn-down
	 * prior B1 instance left near the end of its old ring. */
	dev->kep_core_put = 0;
	memset(dev->kep_base_put, 0, sizeof(dev->kep_base_put));

	/* Core channel ctrl 0, base head0 channel ctrl 1. */
	rc = kms_kepler_chan_init(dev, 0U, dev->kep_core_pb.dma_addr, true);
	if (rc != 0)
		goto fail;
	rc = kms_kepler_chan_init(dev, 1U, dev->kep_base_pb[0].dma_addr, false);
	if (rc != 0)
		goto fail;
	/* gf119_disp_pioc_init for head0 cursor: ctrl/user 13, activating the
	 * PIO channel behind the CursorImm user window at BAR0 0x64d000. */
	rc = kms_kepler_pioc_init(dev, NV_KEP_CURSOR_CHAN_CTRL,
				  NV_KEP_CURSOR_CHAN_USER);
	if (rc != 0)
		goto fail;
	if (kep_cursor_log)
		pr_info("nvidia_rs_modeset: Kepler B1 head0 CursorImm PIO ready: ctrl %#x free %u\n",
			readl(dev->kep_bar0 + NV_KEP_CH_CTRL +
			      NV_KEP_CURSOR_CHAN_CTRL * 0x10U),
			readl(dev->kep_bar0 + NV_KEP_CURSOR_IMM_BASE +
			      NV_KEP_CURSOR_IMM_FREE) & 0x3fU);

	pr_info("nvidia_rs_modeset: Kepler B1 channels up: ch0 ctl %#x put/get %#x/%#x, ch1 ctl %#x put/get %#x/%#x, ch13 ctl %#x free %u\n",
		readl(dev->kep_bar0 + NV_KEP_CH_CTRL),
		readl(dev->kep_bar0 + NV_KEP_CH_USER),
		readl(dev->kep_bar0 + NV_KEP_CH_USER + 4U),
		readl(dev->kep_bar0 + NV_KEP_CH_CTRL + 0x10U),
		readl(dev->kep_bar0 + NV_KEP_CH_USER + 0x1000U),
		readl(dev->kep_bar0 + NV_KEP_CH_USER + 0x1004U),
		readl(dev->kep_bar0 + NV_KEP_CH_CTRL +
		      NV_KEP_CURSOR_CHAN_CTRL * 0x10U),
		readl(dev->kep_bar0 + NV_KEP_CURSOR_IMM_BASE +
		      NV_KEP_CURSOR_IMM_FREE) & 0x3fU);

	dev->kep_quiesce_confirmed = false;
	dev->kep_b1_mode_valid = false;
	dev->kep_b1_commit_valid = false;
	dev->kep_b1_ready = true;
	pr_info("nvidia_rs_modeset: Kepler B1 ready (inst %#llx, SOR%u head%u proto %u clock %#x, ch ctl %#x/%#x curs ctl %#x)\n",
		(unsigned long long)dev->kep_inst_vram, dev->kep_sor,
		dev->kep_sor_head, dev->kep_sor_proto, dev->kep_sor_clock,
		readl(dev->kep_bar0 + NV_KEP_CH_CTRL),
		readl(dev->kep_bar0 + NV_KEP_CH_CTRL + 0x10U),
		readl(dev->kep_bar0 + NV_KEP_CH_CTRL +
		      NV_KEP_CURSOR_CHAN_CTRL * 0x10U));

	/* kep_restore_globals: run-14's b1-init diff showed the unbind clearing
	 * 0x610058 (healthy 0x01000000), 0x610074 (0x2) and 0x6101e0 (0x200).
	 * None of the three is written by nouveau or by 470 at runtime; their
	 * healthy values come from the VBIOS display init, so this is a data-only
	 * hypothesis recorded in evidence/kepler-470/display-state/healthy-run14.txt. */
	/* D2 baseline: is head0's timing generator already running from the
	 * pre-unbind nouveau session, or did the unbind leave it stopped? This
	 * separates "B1 must restart the generator" from "B1 breaks a running
	 * one" before the first commit ever touches the head. */
	kep_rgpos_probe(dev, "b1-init");
	kep_b1_stall_dump(dev, "b1-init");
	/* A supervisor request can survive the unbind (run-11 found sup 0x1 at
	 * b1-init and 0x2 once 0x1 was acked). Finish any such leftover
	 * transaction before B1 programs the channels, so the first commit starts
	 * from an idle supervisor instead of inheriting a half-driven handshake. */
	if (kep_super_ack && kep_super_service(dev))
		pr_info("nvidia_rs_modeset: Kepler B1 b1-init: completed a pending super request\n");
	if (!kep_gpu_state_have_boot(dev->gpu_id) && dev->caps.bar0_phys)
		kep_gpu_state_save(dev->gpu_id, dev->caps.bar0_phys);
	return 0;

fail:
	pr_warn("nvidia_rs_modeset: Kepler B1 disabled (%d)\n", rc);
	kms_kepler_b1_fini(dev);
	return rc;
}

static int kms_put_device_locked(struct nv_rs_kms_device *dev);
static bool kms_bar1_quiesce_active_locked(u32 gpu_id);

static int kms_open_device(u32 gpu_id, struct nv_rs_kms_device **out_dev)
{
	struct nv_rs_kms_device *dev, *existing;
	struct nv_rs_kms_gpu_caps probe_caps;
	bool gpu_bound;
	bool settled;
	int i, rc;

	if (!out_dev)
		return -EINVAL;

	/* Probe outside nv_rs_kms_lock (queries nvidia_rs under nv_rs_rmapi_lock)
	 * so a GPU bound after a placeholder was opened never reuses the placeholder
	 * (#1674). */
	gpu_bound = (gpu_id != 0 &&
		     nv_rs_modeset_query_gpu_caps_v2(gpu_id, &probe_caps) == 0);

	/* Fast path for an already-live device runs without nv_rs_kms_open_lock
	 * so opens on an active GPU never block behind another GPU's RM init or
	 * retained-session retirement. First-open retries ONLY this GPU's retained
	 * sessions outside nv_rs_kms_open_lock and refuses to publish a new device
	 * while an unretired session still holds unquiesced DSC/power-off work. */
	for (;;) {
		mutex_lock(&nv_rs_kms_lock);
		/* the GPU's removal has begun: neither the live device nor a new one is handed out */
		if (kms_gpu_removing_locked(gpu_id)) {
			mutex_unlock(&nv_rs_kms_lock);
			return -ENODEV;
		}
		list_for_each_entry(existing, &nv_rs_kms_devices, link) {
			if (existing->gpu_id == gpu_id && existing->refcount > 0 && !existing->removing &&
			    !(gpu_bound && existing->is_placeholder)) {
				if (existing->h_client != 0U)
					kms_dp_adopt_retained_cleanups_locked(existing);
				existing->refcount++;
				mutex_unlock(&nv_rs_kms_lock);
				*out_dev = existing;
				return 0;
			}
		}
		mutex_unlock(&nv_rs_kms_lock);

		kms_retire_retained_sessions(gpu_id, true);
		if (kms_has_closing_device(gpu_id) || kms_has_retiring_session(gpu_id)) {
			wait_event(nv_rs_kms_close_wq,
				   !kms_has_closing_device(gpu_id) &&
				   !kms_has_retiring_session(gpu_id));
			continue;
		}

		mutex_lock(&nv_rs_kms_open_lock);
		settled = kms_release_stopped_retained_sessions(gpu_id);
		mutex_lock(&nv_rs_kms_lock);
		if (kms_gpu_removing_locked(gpu_id)) {
			mutex_unlock(&nv_rs_kms_lock);
			mutex_unlock(&nv_rs_kms_open_lock);
			return -ENODEV;
		}
		list_for_each_entry(existing, &nv_rs_kms_devices, link) {
			if (existing->gpu_id == gpu_id && existing->refcount > 0 && !existing->removing &&
			    !(gpu_bound && existing->is_placeholder)) {
				if (existing->h_client != 0U)
					kms_dp_adopt_retained_cleanups_locked(existing);
				existing->refcount++;
				mutex_unlock(&nv_rs_kms_lock);
				mutex_unlock(&nv_rs_kms_open_lock);
				*out_dev = existing;
				return 0;
			}
		}
		if (!settled || kms_has_closing_device(gpu_id) ||
		    kms_has_retiring_session_locked(gpu_id)) {
			mutex_unlock(&nv_rs_kms_lock);
			mutex_unlock(&nv_rs_kms_open_lock);
			wait_event(nv_rs_kms_close_wq,
				   !kms_has_closing_device(gpu_id) &&
				   !kms_has_retiring_session(gpu_id));
			continue;
		}
		if (kms_has_unquiesced_retained_session_locked(gpu_id)) {
			mutex_unlock(&nv_rs_kms_lock);
			mutex_unlock(&nv_rs_kms_open_lock);
			return -EBUSY;
		}
		break;
	}
	kms_creating_begin_locked(gpu_id);
	mutex_unlock(&nv_rs_kms_lock);

	dev = kzalloc(sizeof(*dev), GFP_KERNEL);
	if (!dev) {
		kms_creating_drop();
		mutex_unlock(&nv_rs_kms_open_lock);
		return -ENOMEM;
	}
	dev->session_retention = kzalloc(sizeof(*dev->session_retention), GFP_KERNEL);
	if (!dev->session_retention) {
		kfree(dev);
		kms_creating_drop();
		mutex_unlock(&nv_rs_kms_open_lock);
		return -ENOMEM;
	}
	INIT_LIST_HEAD(&dev->bar1_put_link);

	INIT_LIST_HEAD(&dev->closing_link);
	mutex_init(&dev->conn_probe_lock);
	ida_init(&dev->fb_slot_ida);
	mutex_init(&dev->scanout_bind_lock);
	mutex_init(&dev->commit_lock);
	for (i = 0; i < (int)ARRAY_SIZE(dev->dp_aux_lock); i++)
		mutex_init(&dev->dp_aux_lock[i]);
	INIT_WORK(&dev->hotplug_work, kms_hotplug_work_fn);
	INIT_LIST_HEAD(&dev->link); /* Also valid for rollback before publication. */
	dev->refcount = 1;
	dev->gpu_id = gpu_id;
	dev->hotplug_irq_slot = -1;
	INIT_LIST_HEAD(&dev->mem_list);
	spin_lock_init(&dev->retained_mem_lock);
	INIT_LIST_HEAD(&dev->retained_mem_list);
	INIT_LIST_HEAD(&dev->vblank_sem_list);
	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
		dev->heads[i].dev = dev;
		dev->heads[i].head = (u32)i;
		atomic_set(&dev->heads[i].vblank_enabled, 0);
		atomic_set(&dev->heads[i].vblank_waiters_count, 0);
		atomic64_set(&dev->heads[i].hw_vblank_seq, 0);
		dev->heads[i].virt_vblank_seq = 0;
		dev->heads[i].sem_hw_seq = 0;
		spin_lock_init(&dev->heads[i].vblank_work_lock);
		mutex_init(&dev->heads[i].vblank_deliver_lock);
		dev->heads[i].vblank_irq_slot = -1;
		INIT_LIST_HEAD(&dev->heads[i].vblank_waiters);
		INIT_DELAYED_WORK(&dev->heads[i].vblank_work, kms_vblank_work_fn);
		kms_virtual_timer_init(&dev->heads[i]);
	}

	if (gpu_id != 0) {
		rc = nv_rs_modeset_query_gpu_caps_v2(gpu_id, &dev->caps);
		if (rc == 0) {
			/* The display session programs the core channel and aligns the
			 * window PUT against the inherited GET, so the user area has to be
			 * mapped before it runs.  A display device whose mapping did not
			 * come up can never submit a commit, and no later call redoes the
			 * channel setup, so it is refused here -- while no RM object exists
			 * to unwind.  Publishing it instead would answer -EIO to every flip
			 * for the rest of the device's life. */
			kms_map_disp_bar0(dev);
			if (dev->caps.display_present && dev->caps.bar0_phys != 0 &&
			    !dev->disp_bar0) {
				pr_warn("nvidia_rs_modeset: display user area unmappable, refusing to open gpu_id=%u\n",
					gpu_id);
				/* The front-end mapping is separate and may have come
				 * up while the user area did not; nothing else owns it
				 * once the device is dropped here. */
				kms_unmap_disp_bar0(dev);
				ida_destroy(&dev->fb_slot_ida);
				mutex_destroy(&dev->scanout_bind_lock);
				mutex_destroy(&dev->commit_lock);
				for (i = 0; i < (int)ARRAY_SIZE(dev->dp_aux_lock); i++)
					mutex_destroy(&dev->dp_aux_lock[i]);
				kfree(dev->session_retention);
				kfree(dev);
				kms_creating_drop();
				mutex_unlock(&nv_rs_kms_open_lock);
				return -ENODEV;
			}
			if (nv_rs_modeset_open_gpu(gpu_id, NULL) == 0) {
				dev->rm_open = true;
				/* A teardown whose client free GSP-RM refused parked its
				 * buffers in the core module.  Retry that free here: the RM
				 * path is alive again, and no client of this open exists yet,
				 * so the numeric handle the parked entry names cannot belong
				 * to a live client of ours. */
				nv_rs_modeset_dma_reclaim(gpu_id);
				kms_init_rm_display_session(dev);
			} else {
				/* The device is published without a display session, so a
				 * failed RM open costs no DRM node. It holds no power
				 * reference: the GPU may sleep (rtd3_enable), and the
				 * teardown reads whatever is still mapped. */
				kms_unmap_disp_bar0(dev);
			}
		} else {
			/* Fallback defaults for non-registered / synthetic PCI device. */
			dev->is_placeholder = true;
			dev->caps.gpu_id = gpu_id;
			dev->caps.display_present = 1;
			dev->caps.max_heads = 2;
			dev->caps.max_sors = 4;
			dev->caps.max_windows = 4;
			dev->caps.generic_page_kind = 0x06;
			dev->caps.page_kind_generation = 2;
			dev->caps.sector_layout = 1;
		}
	} else {
		/* Headless / QEMU platform fallback device. */
		dev->caps.gpu_id = 0;
		dev->caps.display_present = 1;
		dev->caps.max_heads = virtual_heads;
		dev->caps.max_sors = virtual_heads;
		dev->caps.max_windows = 2 * virtual_heads;
		dev->caps.generic_page_kind = 0x06;
		dev->caps.page_kind_generation = 2;
		dev->caps.sector_layout = 1;
	}

	if (dev->num_heads == 0) {
		dev->num_heads = dev->caps.max_heads;
		if (dev->num_heads == 0 || dev->num_heads > NV_RS_KMS_MAX_HEADS)
			dev->num_heads = 1;
	}

	/* 580.178.04 _nv003147kms -> _nv002625kms: a failed Window
	 * allocation tears down the whole session. Once RM has granted Core,
	 * every exposed head needs its primary Window. Keep software and
	 * non-Core devices on their existing paths. Never publish or register
	 * callbacks for a partial session: another open must be able to retry. */
	if (dev->core_ch_ready) {
		for (i = 0; i < (int)dev->num_heads; i++) {
			if (!dev->win_ready[i]) {
				pr_warn("nvidia_rs_modeset: gpu_id=%u missing Window for head %d\n",
					gpu_id, i);
				break;
			}
		}
		if (!dev->hw_channels_ready || i != (int)dev->num_heads) {
			kms_put_device_locked(dev);
			mutex_unlock(&nv_rs_kms_open_lock);
			return -EIO;
		}
	}

	/* NvDisplay user area (0x680000..0x6e0000: Core, Window, WindowImm,
	 * CursorImm) is already mapped above, before the display session that needs
	 * it; the mapping is idempotent and gated on its own pointers. */

	/* Kepler pre-GSP display restore. A device whose B1 initialization refuses
	 * cannot submit or confirm scanout, so fail the open instead of publishing
	 * enabled display state that DRM would adopt without hardware work. */
	if (dev->rm_open && dev->caps.disp_class == 0x9170U) {
		rc = kms_kepler_b1_init(dev);
		if (rc != 0) {
			kms_put_device_locked(dev);
			mutex_unlock(&nv_rs_kms_open_lock);
			return rc;
		}
	}

	if (dev->rm_open) {
		dev->hotplug_irq_slot = nv_rs_modeset_register_irq_callback(
			1, gpu_id, 0xffffffffU, 0,
			(unsigned long)kms_hotplug_irq_trampoline,
			(unsigned long)dev, NULL);
		for (i = 0; i < (int)dev->num_heads && i < NV_RS_KMS_MAX_HEADS; i++) {
			dev->heads[i].vblank_irq_slot = nv_rs_modeset_register_irq_callback(
				2, gpu_id, (u32)i, 0,
				(unsigned long)kms_vblank_irq_trampoline,
				(unsigned long)dev, &dev->heads[i].vblank_irq_armed);
		}
	}

	mutex_lock(&nv_rs_kms_lock);
	dev->bar1_quiesced = kms_bar1_quiesce_active_locked(gpu_id);
	if (dev->h_client != 0U)
		kms_dp_adopt_retained_cleanups_locked(dev);
	/* A removal that began while this device was being set up found it on no list: it marked the creation
	 * (kms_set_gpu_removing), and the device takes that mark here, under the same lock, before anything can reach
	 * it. ALLOC_DEVICE and kms_dev_get then refuse it, whether the GPU's table entry is still there, was evicted,
	 * or was cleared by a probe that brought the GPU back. */
	if (kms_creating_end_locked())
		dev->removing = true;
	list_add_tail(&dev->link, &nv_rs_kms_devices);
	mutex_unlock(&nv_rs_kms_lock);
	mutex_unlock(&nv_rs_kms_open_lock);

	*out_dev = dev;
	return 0;
}

static void kms_init_mem_entry_sync(struct nv_rs_kms_mem_entry *entry)
{
	mutex_init(&entry->mem.bar1_lock);
	mutex_init(&entry->mem.bar1_revoke_lock);
	INIT_LIST_HEAD(&entry->mem.bar1_revokers);
	INIT_LIST_HEAD(&entry->bar1_put_link);
	entry->mem.bar1_vmap_count = 0;
	init_waitqueue_head(&entry->mem.bar1_vmap_wq);
}

static void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *entry)
{
	mutex_destroy(&entry->mem.bar1_lock);
	mutex_destroy(&entry->mem.bar1_revoke_lock);
}

static struct nv_rs_kms_mem_entry *kms_mem_entry(struct nv_rs_kms_memory *mem)
{
	return mem ? container_of(mem, struct nv_rs_kms_mem_entry, mem) : NULL;
}

/* A Kepler video-memory entry may be freed before close only when no head can
 * still fetch it; failed, pending or unconfirmed submissions keep the flag. */
static bool kms_kepler_mem_may_retain(struct nv_rs_kms_device *dev,
				      struct nv_rs_kms_mem_entry *entry)
{
	return dev && entry && dev->caps.disp_class == 0x9170U &&
	       !dev->kep_quiesce_confirmed &&
	       atomic_read(&entry->kep_hw_ref) != 0;
}

static void kms_kepler_mark_hw_ref(struct nv_rs_kms_memory *mem)
{
	if (mem && mem->is_vidmem)
		atomic_set(&kms_mem_entry(mem)->kep_hw_ref, 1);
}

static void kms_kepler_clear_hw_ref(struct nv_rs_kms_mem_entry *entry)
{
	if (entry)
		atomic_set(&entry->kep_hw_ref, 0);
}

/* Record the confirmed primary/cursor set for `head`. Both planes may share one allocation or swap
 * allocations, so clear an old reference only when neither new plane still names it. */
static void kms_kepler_commit_active_planes(struct nv_rs_kms_device *dev, u32 head,
					    struct nv_rs_kms_mem_entry *new_primary,
					    struct nv_rs_kms_mem_entry *new_cursor)
{
	struct nv_rs_kms_mem_entry *old_primary = dev->kep_active_primary[head];
	struct nv_rs_kms_mem_entry *old_cursor = dev->kep_active_cursor[head];

	if (new_primary)
		kms_kepler_mark_hw_ref(&new_primary->mem);
	if (new_cursor)
		kms_kepler_mark_hw_ref(&new_cursor->mem);
	if (old_primary && old_primary != new_primary && old_primary != new_cursor)
		kms_kepler_clear_hw_ref(old_primary);
	if (old_cursor && old_cursor != old_primary &&
	    old_cursor != new_primary && old_cursor != new_cursor)
		kms_kepler_clear_hw_ref(old_cursor);
	dev->kep_active_primary[head] = new_primary;
	dev->kep_active_cursor[head] = new_cursor;
}

static bool kms_bar1_vmap_idle(struct nv_rs_kms_memory *mem)
{
	bool idle;

	mutex_lock(&mem->bar1_lock);
	idle = (mem->bar1_vmap_count == 0);
	mutex_unlock(&mem->bar1_lock);
	return idle;
}

/* fbdev-private scoped mapping of pre-GSP static BAR1 video memory.  The
 * shared GEM vmap callback refuses all BAR1 video memory, so a PRIME importer
 * cannot pin the GPU through this path.  The vmap count is drained by
 * kms_zap_mem_bar1_revokers_until() before the aperture is detached or freed. */
static int kms_fbdev_vmap(struct nv_rs_kms_device *dev,
			  struct nv_rs_kms_memory *mem, void **out_addr)
{
	void *addr;

	if (!dev || !mem || !out_addr)
		return -EINVAL;
	if (dev->caps.is_gsp_rm || !mem->is_vidmem || !mem->bar1_phys ||
	    mem->bar1_cookie)
		return -EOPNOTSUPP;

	mutex_lock(&mem->bar1_lock);
	if (mem->bar1_revoked || !mem->bar1_phys) {
		mutex_unlock(&mem->bar1_lock);
		return -EOPNOTSUPP;
	}
	if (!mem->kmap_addr) {
		void __iomem *io = ioremap_wc(mem->bar1_phys, mem->size);

		if (!io) {
			mutex_unlock(&mem->bar1_lock);
			return -ENOMEM;
		}
		mem->kmap_addr = (void __force *)io;
	}
	if (mem->bar1_vmap_count == U32_MAX) {
		mutex_unlock(&mem->bar1_lock);
		return -EBUSY;
	}
	mem->bar1_vmap_count++;
	addr = mem->kmap_addr;
	mutex_unlock(&mem->bar1_lock);
	*out_addr = addr;
	return 0;
}

static void kms_fbdev_vunmap(struct nv_rs_kms_device *dev,
			     struct nv_rs_kms_memory *mem, void *addr)
{
	(void)dev;
	(void)addr;
	if (!mem || !mem->is_vidmem)
		return;
	mutex_lock(&mem->bar1_lock);
	if (mem->bar1_vmap_count > 0) {
		mem->bar1_vmap_count--;
		if (mem->bar1_vmap_count == 0)
			wake_up_all(&mem->bar1_vmap_wq);
	}
	mutex_unlock(&mem->bar1_lock);
}

static bool kms_mutex_lock_until(struct mutex *lock, unsigned long deadline);

static int kms_zap_mem_bar1_revokers_until(struct nv_rs_kms_memory *mem,
					   unsigned long deadline,
					   bool permanent)
{
	struct nv_rs_kms_bar1_revoker *rev;
	void __iomem *unmap_io = NULL;
	int ret = 0;

	/* Mark revoked or peer-suspended under bar1_lock. Reversible prepare
	 * (`!permanent`) only sets bar1_peer_suspended so DRM GEM CPU clients
	 * remain unaffected while waiting for peer DMA-BUF drains. */
	if (!time_after(deadline, jiffies) ||
	    !kms_mutex_lock_until(&mem->bar1_lock, deadline))
		return -EBUSY;
	if (permanent) {
		mem->bar1_revoked = true;
		mem->bar1_suspended = false;
		mem->bar1_peer_suspended = false;
	} else {
		mem->bar1_peer_suspended = true;
	}
	mutex_unlock(&mem->bar1_lock);

	if (!time_after(deadline, jiffies) ||
	    !kms_mutex_lock_until(&mem->bar1_revoke_lock, deadline))
		return -EBUSY;
	list_for_each_entry(rev, &mem->bar1_revokers, link) {
		if (rev->revoke) {
			int err = rev->revoke(rev, deadline, permanent);

			if (err && !ret)
				ret = err;
		}
	}
	mutex_unlock(&mem->bar1_revoke_lock);

	/* Keep mem->kmap_addr mapped until every revoker confirms it dropped
	 * its cached pointer (e.g. s->data); retries or free own the unmap. */
	if (permanent && ret == 0) {
		/* Synchronously drain the fbdev-private scoped BAR1 kernel mappings
		 * before detaching and iounmapping kmap_addr or letting device/VRAM
		 * teardown proceed. kms_fbdev_vunmap() only takes bar1_lock, which is
		 * not held here, so waiting is deadlock-free. */
		if (mem->is_vidmem && !mem->bar1_cookie)
			wait_event(mem->bar1_vmap_wq, kms_bar1_vmap_idle(mem));

		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&mem->bar1_lock, deadline))
			return -EBUSY;
		if (mem->is_vidmem && mem->kmap_addr) {
			unmap_io = (void __iomem __force *)mem->kmap_addr;
			mem->kmap_addr = NULL;
		}
		mutex_unlock(&mem->bar1_lock);
		if (unmap_io)
			iounmap(unmap_io);
	}
	return ret;
}

static int kms_commit_mem_bar1_revokers(struct nv_rs_kms_memory *mem,
					bool permanent,
					bool has_deadline,
					unsigned long deadline)
{
	struct nv_rs_kms_bar1_revoker *rev;
	void __iomem *unmap_io = NULL;
	int ret = 0;

	if (!mem)
		return 0;
	if (has_deadline) {
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&mem->bar1_lock, deadline))
			return -EBUSY;
	} else {
		mutex_lock(&mem->bar1_lock);
	}
	if (permanent) {
		mem->bar1_revoked = true;
		mem->bar1_suspended = false;
		mem->bar1_peer_suspended = false;
	} else if (!mem->bar1_revoked) {
		mem->bar1_suspended = true;
		mem->bar1_peer_suspended = false;
	}
	mutex_unlock(&mem->bar1_lock);

	if (has_deadline) {
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&mem->bar1_revoke_lock, deadline))
			return -EBUSY;
	} else {
		mutex_lock(&mem->bar1_revoke_lock);
	}
	list_for_each_entry(rev, &mem->bar1_revokers, link) {
		if (rev->commit) {
			int err = rev->commit(rev, permanent, has_deadline, deadline);

			if (err && !ret)
				ret = err;
		}
	}
	mutex_unlock(&mem->bar1_revoke_lock);

	if (permanent && ret == 0) {
		/* Synchronously drain static BAR1 kernel vmap holders (e.g. fbdev or
		 * PRIME importers) before detaching and iounmapping kmap_addr or letting
		 * device/VRAM teardown proceed. nv_rs_gem_vunmap() only takes bar1_lock,
		 * which is not held here, so waiting is deadlock-free. */
		if (mem->is_vidmem && !mem->bar1_cookie)
			wait_event(mem->bar1_vmap_wq, kms_bar1_vmap_idle(mem));

		if (has_deadline) {
			if (!time_after(deadline, jiffies) ||
			    !kms_mutex_lock_until(&mem->bar1_lock, deadline))
				return -EBUSY;
		} else {
			mutex_lock(&mem->bar1_lock);
		}
		if (mem->is_vidmem && mem->kmap_addr) {
			unmap_io = (void __iomem __force *)mem->kmap_addr;
			mem->kmap_addr = NULL;
		}
		mutex_unlock(&mem->bar1_lock);
		if (unmap_io)
			iounmap(unmap_io);
	}
	return ret;
}

static bool kms_restore_mem_bar1_revokers(u32 gpu_id, struct nv_rs_kms_memory *mem,
					  bool has_deadline, unsigned long deadline)
{
	struct nv_rs_kms_bar1_revoker *rev;
	bool keep_revoked;

	if (!mem)
		return true;
	/* Recheck quiesce state under nv_rs_kms_lock -> bar1_lock so a deferred
	 * rollback worker can never clear a hold installed by a later suspend/commit. */
	if (has_deadline) {
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&nv_rs_kms_lock, deadline))
			return false;
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&mem->bar1_lock, deadline)) {
			mutex_unlock(&nv_rs_kms_lock);
			return false;
		}
	} else {
		mutex_lock(&nv_rs_kms_lock);
		mutex_lock(&mem->bar1_lock);
	}
	keep_revoked = mem->bar1_revoked || kms_bar1_quiesce_active_locked(gpu_id);
	if (!keep_revoked) {
		mem->bar1_suspended = false;
		mem->bar1_peer_suspended = false;
	}
	mutex_unlock(&mem->bar1_lock);
	mutex_unlock(&nv_rs_kms_lock);
	if (keep_revoked)
		return true;

	if (has_deadline) {
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&mem->bar1_revoke_lock, deadline))
			return false;
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&mem->bar1_lock, deadline)) {
			mutex_unlock(&mem->bar1_revoke_lock);
			return false;
		}
	} else {
		mutex_lock(&mem->bar1_revoke_lock);
		mutex_lock(&mem->bar1_lock);
	}
	keep_revoked = mem->bar1_revoked || mem->bar1_suspended ||
		       mem->bar1_peer_suspended;
	mutex_unlock(&mem->bar1_lock);
	if (!keep_revoked) {
		list_for_each_entry(rev, &mem->bar1_revokers, link) {
			if (rev->restore &&
			    rev->restore(rev, has_deadline, deadline) != 0) {
				mutex_unlock(&mem->bar1_revoke_lock);
				return false;
			}
		}
	}
	mutex_unlock(&mem->bar1_revoke_lock);
	return true;
}

static bool kms_release_entry_rm_handles(struct nv_rs_kms_device *dev,
					 struct nv_rs_kms_mem_entry *entry,
					 bool free_vram)
{
	bool slot_free_ok = true;
	u32 h_ctx = entry->mem.rm_ctxdma_handle ?
		    entry->mem.rm_ctxdma_handle :
		    entry->unconfirmed_ctxdma_handle;

	if (h_ctx) {
		if (dev && dev->h_client &&
		    kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_ctx)) {
			entry->mem.rm_ctxdma_handle = 0;
			entry->unconfirmed_ctxdma_handle = 0;
		} else {
			slot_free_ok = false;
			entry->mem.rm_ctxdma_handle = 0;
			entry->unconfirmed_ctxdma_handle = h_ctx;
		}
	}
	if (entry->mem.rm_mem_handle) {
		if (dev && dev->h_client &&
		    kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE,
					  entry->mem.rm_mem_handle)) {
			entry->mem.rm_mem_handle = 0;
		} else {
			slot_free_ok = false;
		}
	}
	/* otherwise the caller retains the entry with its memory */
	if (free_vram && slot_free_ok && dev && entry->mem.vram_token) {
		/* The core module confirms that it found and removed the RM
		 * object for this token.  If it cannot, keep the token (and the
		 * entry's ownership of it) instead of losing the allocation. */
		if (nv_rs_modeset_vram_free(dev->gpu_id, entry->mem.vram_token) != 0)
			entry->mem.vram_token = 0;
		else
			slot_free_ok = false;
	}
	if (dev && entry->fb_slot != 0 && slot_free_ok) {
		ida_free(&dev->fb_slot_ida, entry->fb_slot);
		entry->fb_slot = 0;
	}
	return slot_free_ok;
}

static void kms_release_sysmem_pages(struct nv_rs_kms_mem_entry *entry)
{
	u32 i;

	if (entry->mem.pages) {
		for (i = 0; i < entry->mem.page_count; i++) {
			if (entry->mem.pages[i])
				put_page(entry->mem.pages[i]);
		}
		kvfree(entry->mem.pages);
		entry->mem.pages = NULL;
	}
	if (entry->mem.sysmem_pin_token) {
		nv_rs_rmapi_os_release_kms_pages(entry->mem.sysmem_pin_token);
		entry->mem.sysmem_pin_token = 0;
	}
}

static void kms_release_sysmem_dma(struct nv_rs_kms_mem_entry *entry)
{
	if (entry->sysmem_dma_sgt) {
		dma_unmap_sgtable(entry->sysmem_dma_dev,
				  entry->sysmem_dma_sgt,
				  DMA_TO_DEVICE, 0);
		sg_free_table(entry->sysmem_dma_sgt);
		kfree(entry->sysmem_dma_sgt);
		entry->sysmem_dma_sgt = NULL;
	}
	if (entry->sysmem_dma_dev) {
		put_device(entry->sysmem_dma_dev);
		entry->sysmem_dma_dev = NULL;
	}
}

/* Keeps an entry whose RM free was not confirmed, as GSP-RM may still use its memory, until the free of
 * the device's client is confirmed (stock divergence SD-73). */
static void kms_retain_mem_entry(struct nv_rs_kms_device *dev,
				 struct nv_rs_kms_mem_entry *entry)
{
	unsigned long flags;

	spin_lock_irqsave(&dev->retained_mem_lock, flags);
	list_add_tail(&entry->link, &dev->retained_mem_list);
	spin_unlock_irqrestore(&dev->retained_mem_lock, flags);
}

static void kms_release_retained_mem_list(struct list_head *list, u32 gpu_id)
{
	struct nv_rs_kms_mem_entry *entry, *tmp;

	list_for_each_entry_safe(entry, tmp, list, link) {
		list_del_init(&entry->link);
		if (entry->dma_unconfirmed) {
			unsigned long flags;
			bool held;

			/* the client's free is confirmed: a consumer still using the pages frees them at its release */
			spin_lock_irqsave(&nv_rs_kms_disowned_lock, flags);
			entry->rm_pending = false;
			held = entry->consumer_held;
			spin_unlock_irqrestore(&nv_rs_kms_disowned_lock, flags);
			if (held)
				continue;
		}
		if (entry->mem.vram_token)
			nv_rs_modeset_vram_free(gpu_id, entry->mem.vram_token);
		kms_release_sysmem_dma(entry);
		kms_release_sysmem_pages(entry);
		kms_destroy_mem_entry_sync(entry);
		kfree(entry);
	}
}

/* This module is unloading while a retained session's client free is still unconfirmed, so the
 * backings on its list cannot be released yet and nothing here outlives the unload to release them
 * later.  The core module takes each over (nv_rs_modeset_sysmem_park) with the entry that embeds its
 * record, and releases it on the evidence the session would have waited for: a confirmed free of the
 * client on the next open of the GPU, or the GPU's stop verdict.  No DRM consumer can still hold one
 * here: nvidia_rs_drm links against this module, so it is gone and its last kms_free_memory() has
 * cleared `consumer_held`.  An entry that still claims a consumer is left alone; it leaks, but
 * nothing is freed under a holder. */
static void kms_park_retained_mem_list(struct list_head *list, u32 gpu_id, u32 h_client)
{
	struct nv_rs_kms_mem_entry *entry, *tmp;

	list_for_each_entry_safe(entry, tmp, list, link) {
		struct nv_rs_modeset_sysmem_park *p = &entry->park;

		list_del_init(&entry->link);
		if (entry->dma_unconfirmed) {
			unsigned long flags;
			bool held;

			spin_lock_irqsave(&nv_rs_kms_disowned_lock, flags);
			held = entry->consumer_held;
			spin_unlock_irqrestore(&nv_rs_kms_disowned_lock, flags);
			if (WARN_ON_ONCE(held))
				continue;
		}
		INIT_LIST_HEAD(&p->link);
		p->pages = entry->mem.pages;
		p->page_count = entry->mem.page_count;
		p->pin_token = entry->mem.sysmem_pin_token;
		p->sgt = entry->sysmem_dma_sgt;
		p->dma_dev = entry->sysmem_dma_dev;
		p->owner = entry;
		p->vram_token = entry->mem.vram_token;
		entry->mem.pages = NULL;
		entry->mem.sysmem_pin_token = 0;
		entry->mem.vram_token = 0;
		entry->sysmem_dma_sgt = NULL;
		entry->sysmem_dma_dev = NULL;
		kms_destroy_mem_entry_sync(entry);
		nv_rs_modeset_sysmem_park(p, gpu_id, h_client);
	}
}

static DEFINE_SPINLOCK(nv_rs_kms_quarantined_lock);
static LIST_HEAD(nv_rs_kms_quarantined_vidmem);
static bool kms_quarantine_exiting;
static void kms_quarantine_work_fn(struct work_struct *work);
static DECLARE_DELAYED_WORK(kms_quarantine_work, kms_quarantine_work_fn);

static void kms_quarantine_reclaim_one_drained(struct nv_rs_kms_mem_entry *entry)
{
	void __iomem *kmap_io = NULL;

	mutex_lock(&entry->mem.bar1_lock);
	if (entry->mem.kmap_addr) {
		kmap_io = (void __iomem __force *)entry->mem.kmap_addr;
		entry->mem.kmap_addr = NULL;
	}
	mutex_unlock(&entry->mem.bar1_lock);
	if (kmap_io)
		iounmap(kmap_io);
	if (entry->quarantine_gpu_id && entry->mem.bar1_cookie) {
		nv_rs_modeset_bar1_unmap(entry->quarantine_gpu_id, entry->mem.bar1_cookie);
		entry->mem.bar1_cookie = 0;
		entry->mem.bar1_phys = 0;
	}
	if (entry->quarantine_h_client) {
		u32 h_ctx = entry->mem.rm_ctxdma_handle ?
			    entry->mem.rm_ctxdma_handle :
			    entry->unconfirmed_ctxdma_handle;

		if (h_ctx && kms_rm_free_confirmed(entry->quarantine_h_client,
						   NV_KMS_H_DEVICE, h_ctx)) {
			entry->mem.rm_ctxdma_handle = 0;
			entry->unconfirmed_ctxdma_handle = 0;
		}
		if (entry->mem.rm_mem_handle &&
		    kms_rm_free_confirmed(entry->quarantine_h_client,
					  NV_KMS_H_DEVICE,
					  entry->mem.rm_mem_handle)) {
			entry->mem.rm_mem_handle = 0;
		}
	}
	if (entry->quarantine_gpu_id && entry->mem.vram_token &&
	    !entry->mem.rm_mem_handle && !entry->mem.rm_ctxdma_handle &&
	    !entry->unconfirmed_ctxdma_handle) {
		nv_rs_modeset_vram_free(entry->quarantine_gpu_id, entry->mem.vram_token);
		entry->mem.vram_token = 0;
	}
}

static void kms_quarantine_work_fn(struct work_struct *work)
{
	LIST_HEAD(pending);
	LIST_HEAD(still_busy);
	struct nv_rs_kms_mem_entry *entry, *tmp;
	unsigned long flags;
	bool requeue = false;

	(void)work;
	spin_lock_irqsave(&nv_rs_kms_quarantined_lock, flags);
	list_splice_init(&nv_rs_kms_quarantined_vidmem, &pending);
	spin_unlock_irqrestore(&nv_rs_kms_quarantined_lock, flags);

	list_for_each_entry_safe(entry, tmp, &pending, link) {
		list_del_init(&entry->link);
		if (!entry->mem.bar1_phys || entry->mem.bar1_zap_done ||
		    kms_zap_mem_bar1_revokers_until(&entry->mem, jiffies + HZ,
						    true) == 0) {
			entry->mem.bar1_zap_done = true;
			entry->mem.bar1_drain_failed = false;
			kms_quarantine_reclaim_one_drained(entry);
			if (!entry->mem.bar1_cookie && !entry->mem.rm_mem_handle &&
			    !entry->mem.rm_ctxdma_handle &&
			    !entry->unconfirmed_ctxdma_handle &&
			    !entry->mem.vram_token) {
				kms_destroy_mem_entry_sync(entry);
				kfree(entry);
				continue;
			}
		}
		list_add_tail(&entry->link, &still_busy);
	}

	if (!list_empty(&still_busy)) {
		spin_lock_irqsave(&nv_rs_kms_quarantined_lock, flags);
		list_splice_tail(&still_busy, &nv_rs_kms_quarantined_vidmem);
		requeue = !kms_quarantine_exiting && nv_rs_kms_wq != NULL;
		if (requeue)
			queue_delayed_work(nv_rs_kms_wq, &kms_quarantine_work,
					   msecs_to_jiffies(1000));
		spin_unlock_irqrestore(&nv_rs_kms_quarantined_lock, flags);
	}
}

static void kms_quarantined_vidmem_free_all(void)
{
	LIST_HEAD(reclaim);
	struct nv_rs_kms_mem_entry *entry, *tmp;
	unsigned long flags;

	/* At module exit all DRM/NVKMS consumers are gone; attempt a final drain
	 * before reclaiming descriptors, and warn if a backing remained undrained. */
	spin_lock_irqsave(&nv_rs_kms_quarantined_lock, flags);
	list_splice_init(&nv_rs_kms_quarantined_vidmem, &reclaim);
	spin_unlock_irqrestore(&nv_rs_kms_quarantined_lock, flags);

	list_for_each_entry_safe(entry, tmp, &reclaim, link) {
		list_del_init(&entry->link);
		if (entry->mem.bar1_phys && !entry->mem.bar1_zap_done &&
		    kms_zap_mem_bar1_revokers_until(&entry->mem,
						    jiffies + 2 * HZ,
						    true) == 0) {
			entry->mem.bar1_zap_done = true;
			entry->mem.bar1_drain_failed = false;
		}
		if (entry->mem.bar1_zap_done || !entry->mem.bar1_phys)
			kms_quarantine_reclaim_one_drained(entry);
		else
			pr_err("nvidia_rs_modeset: unloading with undrained quarantined BAR1/VRAM handle 0x%llx on GPU 0x%08x\n",
			       entry->mem.handle_id, entry->quarantine_gpu_id);
		kms_destroy_mem_entry_sync(entry);
		kfree(entry);
	}
}
static void kms_retain_vidmem_entry(struct nv_rs_kms_device *dev,
				     struct nv_rs_kms_mem_entry *entry);

/* Returns true once the entry and its backing are released; false when a
 * refusal retained it for a later confirmed teardown. */
static bool kms_free_memory_entry(struct nv_rs_kms_device *dev,
				  struct nv_rs_kms_mem_entry *entry)
{
	if (!entry)
		return true;
	/* The module retention list owns an unconfirmed scanout buffer; a later
	 * consumer release must not free it a second time. */
	if (entry->vram_retained)
		return true;
	if (entry->mem.is_vidmem) {
		void __iomem *kmap_io = NULL;
		bool drain_failed = READ_ONCE(entry->mem.bar1_drain_failed);
		bool bar1_drained = !entry->mem.bar1_phys || entry->mem.bar1_zap_done;

		/* Never treat an already-failed drain (possibly with an empty revoker
		 * list after GEM detach) as drained. */
		if (!bar1_drained && !drain_failed) {
			unsigned long zap_deadline = jiffies + 10 * HZ;

			if (kms_zap_mem_bar1_revokers_until(&entry->mem, zap_deadline,
							    true) == 0) {
				entry->mem.bar1_zap_done = true;
				bar1_drained = true;
			}
		}
		if (bar1_drained) {
			mutex_lock(&entry->mem.bar1_lock);
			if (entry->mem.kmap_addr) {
				kmap_io = (void __iomem __force *)entry->mem.kmap_addr;
				entry->mem.kmap_addr = NULL;
			}
			mutex_unlock(&entry->mem.bar1_lock);
			if (kmap_io)
				iounmap(kmap_io);
			if (dev && entry->mem.bar1_cookie) {
				nv_rs_modeset_bar1_unmap(dev->gpu_id, entry->mem.bar1_cookie);
				entry->mem.bar1_cookie = 0;
				entry->mem.bar1_phys = 0;
			}
			/* A Kepler scanout buffer the hardware may still fetch must keep its
			 * VRAM token (and through it the RM allocation) until the head disable
			 * is confirmed. Buffers never submitted or replaced by a confirmed
			 * flip are free immediately. */
			if (kms_kepler_mem_may_retain(dev, entry)) {
				kms_retain_vidmem_entry(dev, entry);
				return false;
			}
			{
				bool vram_pending = entry->mem.vram_token != 0;
				bool handles_ok = kms_release_entry_rm_handles(dev, entry, true);

				if (vram_pending && entry->mem.vram_token) {
					if (dev && dev->caps.disp_class == 0x9170U)
						kms_retain_vidmem_entry(dev, entry);
					else if (dev)
						kms_retain_mem_entry(dev, entry);
					return false;
				}
				if (!handles_ok && dev) {
					kms_retain_mem_entry(dev, entry);
					return false;
				}
			}
			kms_destroy_mem_entry_sync(entry);
			kfree(entry);
			return true;
		} else {
			unsigned long qflags;

			/* Removal drain timed out with live peer DMA-BUF mappings/fences:
			 * retain the full entry (bar1_cookie, rm_mem_handle, vram_token,
			 * and sync state) rather than freeing the RM object or entry while
			 * its BAR1 window is still live. */
			pr_err("nvidia_rs_modeset: retaining undrained BAR1/VRAM backing for handle 0x%llx on GPU 0x%08x\n",
			       entry->mem.handle_id, dev ? dev->gpu_id : 0U);
			entry->quarantine_gpu_id = dev ? dev->gpu_id : 0U;
			entry->quarantine_h_client = dev ? dev->h_client : 0U;
			spin_lock_irqsave(&nv_rs_kms_quarantined_lock, qflags);
			list_add_tail(&entry->link, &nv_rs_kms_quarantined_vidmem);
			if (!kms_quarantine_exiting && nv_rs_kms_wq)
				queue_delayed_work(nv_rs_kms_wq, &kms_quarantine_work,
						   msecs_to_jiffies(250));
			spin_unlock_irqrestore(&nv_rs_kms_quarantined_lock, qflags);
			return false;
		}
	}
	if (entry->mem.kmap_addr) {
		vunmap(entry->mem.kmap_addr);
		entry->mem.kmap_addr = NULL;
	}
	if (entry->sysmem_dma_sgt) {
		/* A GSP-mirrored pre-C9 scanout sysmem handle holds a live GPU DMA
		 * mapping. Confirm the RM/GSP free before unmapping DMA or releasing
		 * page references; on refusal, transfer ownership to the GPU session's
		 * retained-memory list so cleanup runs once client teardown is confirmed. */
		if (entry->dma_unconfirmed) {
			unsigned long flags;
			bool pending;

			/* the consumer's final release: until the client's free is confirmed, the RM side's owner
			 * (the retained-memory list) keeps the entry and frees it then */
			spin_lock_irqsave(&nv_rs_kms_disowned_lock, flags);
			entry->consumer_held = false;
			pending = entry->rm_pending;
			spin_unlock_irqrestore(&nv_rs_kms_disowned_lock, flags);
			if (pending)
				return false;
			kms_release_sysmem_dma(entry);
			kms_release_sysmem_pages(entry);
			kms_destroy_mem_entry_sync(entry);
			kfree(entry);
			return true;
		}
		if (!kms_release_entry_rm_handles(dev, entry, false)) {
			if (dev)
				kms_retain_mem_entry(dev, entry);
			return false;
		}
		kms_release_sysmem_dma(entry);
		kms_release_sysmem_pages(entry);
	} else {
		/* Release KMS page references before dropping the RM allocation retention / handle
		 * so an imported 0x003e allocation cannot return pages to the sysmem reuse pool
		 * while KMS still holds page references. */
		kms_release_sysmem_pages(entry);
		(void)kms_release_entry_rm_handles(dev, entry, false);
	}
	kms_destroy_mem_entry_sync(entry);
	kfree(entry);
	return true;
}

/* Move one video-memory entry to the module-wide retention list. The caller has
 * already taken it off its device list; the entry and its VRAM token stay alive
 * until kms_kepler_retained_mem_process() confirms the channels stopped. */
static void kms_retain_vidmem_entry(struct nv_rs_kms_device *dev,
				     struct nv_rs_kms_mem_entry *entry)
{
	if (!dev || !entry || entry->vram_retained)
		return;
	list_del_init(&entry->link);
	entry->vram_retained = true;
	entry->retained_gpu = dev->gpu_id;
	mutex_lock(&nv_rs_kep_retained_mem_lock);
	list_add_tail(&entry->link, &nv_rs_kep_retained_mem_list);
	mutex_unlock(&nv_rs_kep_retained_mem_lock);
}

/* Retry retained Kepler video memory after a confirmed channel stop. A token
 * that cannot be handed back stays on the list for the next attempt. */
static void kms_kepler_retained_mem_process(u32 gpu_id)
{
	for (;;) {
		struct nv_rs_kms_mem_entry *entry = NULL, *iter;

		mutex_lock(&nv_rs_kep_retained_mem_lock);
		list_for_each_entry(iter, &nv_rs_kep_retained_mem_list, link) {
			if (iter->retained_gpu == gpu_id) {
				entry = iter;
				break;
			}
		}
		if (entry)
			list_del_init(&entry->link);
		mutex_unlock(&nv_rs_kep_retained_mem_lock);
		if (!entry)
			return;
		if (entry->mem.vram_token &&
		    nv_rs_modeset_vram_free(gpu_id, entry->mem.vram_token) == 0) {
			mutex_lock(&nv_rs_kep_retained_mem_lock);
			list_add_tail(&entry->link, &nv_rs_kep_retained_mem_list);
			mutex_unlock(&nv_rs_kep_retained_mem_lock);
			return;
		}
		entry->mem.vram_token = 0;
		kms_destroy_mem_entry_sync(entry);
		kfree(entry);
	}
}

/* Leave no Kepler head scanning out before its channels are stopped and the
 * device memory is handed back.  Commit disable runs the full pending-disable
 * path, including a retry when a previous detach was not confirmed. Returns
 * false while any submitted head still lacks a confirmed disable. */
static bool kms_kepler_b1_quiesce(struct nv_rs_kms_device *dev)
{
	struct nv_rs_kms_head_commit commit;
	bool ok = true;
	u32 head;

	if (!dev->kep_b1_ready || !dev->kep_bar0) {
		int rc = kms_kepler_quarantine_process(dev->gpu_id);

		dev->kep_quiesce_confirmed = (rc == 0);
		return rc == 0;
	}
	dev->kep_quiesce_confirmed = false;
	mutex_lock(&dev->commit_lock);
	for (head = 0; head < NV_RS_KMS_MAX_HEADS; head++) {
		int rc;

		if (!dev->kep_head_submitted[head] && !dev->kep_head_done[head])
			continue;
		memset(&commit, 0, sizeof(commit));
		commit.head = head;
		commit.enable = 0;
		rc = kms_kepler_b1_commit_head(dev, &commit);
		if (rc != 0) {
			ok = false;
			pr_warn("nvidia_rs_modeset: Kepler B1 head%u close disable failed (%d)\n",
				head, rc);
		}
	}
	mutex_unlock(&dev->commit_lock);
	dev->kep_quiesce_confirmed = ok;
	return ok;
}

/* Called with nv_rs_kms_open_lock held throughout close or open rollback.
 * Returns 0 only when every Kepler head that was submitted has a confirmed
 * disable; on -EBUSY the scanout VRAM remains on the module retention list. */
static int kms_put_device_locked(struct nv_rs_kms_device *dev)
{
	struct nv_rs_kms_mem_entry *entry, *tmp;
	bool client_freed = true;
	bool kep_quiesced = true;
	bool mem_freed = true;
	u32 client_h = 0;
	int i;

	mutex_lock(&nv_rs_kms_lock);
	if (dev->refcount > 1) {
		dev->refcount--;
		mutex_unlock(&nv_rs_kms_lock);
		return 0;
	}
	dev->refcount = 0;
	list_del_init(&dev->link);
	{
		unsigned long flags;

		spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
		list_add_tail(&dev->closing_link, &nv_rs_kms_closing_devices);
		spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
	}
	mutex_unlock(&nv_rs_kms_lock);

	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
		atomic_set(&dev->heads[i].vblank_enabled, 0);
		kms_virtual_timer_fini(&dev->heads[i]);
		if (dev->heads[i].vblank_irq_slot >= 0) {
			nv_rs_modeset_unregister_irq_callback(
				(u32)dev->heads[i].vblank_irq_slot);
			dev->heads[i].vblank_irq_slot = -1;
		}
	}
	if (dev->hotplug_irq_slot >= 0) {
		nv_rs_modeset_unregister_irq_callback((u32)dev->hotplug_irq_slot);
		dev->hotplug_irq_slot = -1;
	}
	/* Safe under nv_rs_kms_open_lock: the work and the DRM callback it runs
	 * neither open nor close a KMS device. */
	cancel_work_sync(&dev->hotplug_work);
	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++)
		cancel_delayed_work_sync(&dev->heads[i].vblank_work);
	kms_cancel_vblank_waiters(dev, NULL, 0, true);

	/* Quiesce the display engine before the DMA-backed push buffers are
	 * freed.  A ring left with in-flight methods keeps the display PBDMA
	 * reading memory that we are about to hand back to the allocator; the
	 * engine then wedges and the next driver (stock nvidia) times out
	 * allocating its own display push buffer (NV_ERR_TIMEOUT 0x65).
	 * nouveau only destroys the channels once GET has reached PUT. */
	if (dev->disp_bar0 && dev->hw_channels_ready) {
		for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
			void __iomem *wctrl;
			u32 tries;

			if (!dev->win_ready[i])
				continue;
			wctrl = dev->disp_bar0 + 0x10000U + i * NV_UDISP_CHANNEL_STRIDE;
			for (tries = 0; tries < 4000U; tries++) {
				if (readl(wctrl + 0x004U) == dev->win_put[i])
					break;
				udelay(5);
			}
			if (tries == 4000U)
				pr_warn_ratelimited("nvidia_rs_modeset: win ch %u not drained at teardown (put=%u get=0x%08x)\n",
						    i, dev->win_put[i], readl(wctrl + 0x004U));
		}
		for (i = 0; i < 4000; i++) {
			if (readl(dev->disp_bar0 + 0x004U) == dev->core_put)
				break;
			udelay(5);
		}
		if (i == 4000)
			pr_warn_ratelimited("nvidia_rs_modeset: core ch not drained at teardown (put=%u get=0x%08x)\n",
					    dev->core_put, readl(dev->disp_bar0 + 0x004U));
	}

	if (dev->disp_bar0) {
		u32 s, hh;

		/* Snapshot the display engine exactly as we hand it back, so the
		 * next driver's alloc timeout can be correlated with what we left
		 * behind (SOR still clocking, head raster armed, PUT/GET skew). */
		pr_info("nvidia_rs_modeset: teardown core put=%u get=0x%08x\n",
			dev->core_put, readl(dev->disp_bar0 + 0x004U));
		for (hh = 0; hh < NV_RS_KMS_MAX_HEADS; hh++) {
			void __iomem *wctrl = dev->disp_bar0 + 0x10000U +
					      hh * NV_UDISP_CHANNEL_STRIDE;

			if (dev->win_ready[hh])
				pr_info("nvidia_rs_modeset: teardown win %u put=%u get=0x%08x\n",
					hh, dev->win_put[hh], readl(wctrl + 0x004U));
		}
		for (s = 0; s < 4U; s++)
			pr_info("nvidia_rs_modeset: teardown SOR[%u] ctrl=0x%08x\n", s,
				readl(dev->disp_bar0 + 0x0300U + s * 0x20U));
		for (hh = 0; hh < NV_RS_KMS_MAX_HEADS; hh++) {
			void __iomem *hb = dev->disp_bar0 + 0x2000U + hh * 0x400U;

			pr_info("nvidia_rs_modeset: teardown head %u r00=0x%08x r04=0x%08x r08=0x%08x r20=0x%08x r74=0x%08x\n",
				hh, readl(hb + 0x0000U), readl(hb + 0x0004U),
				readl(hb + 0x0008U), readl(hb + 0x0020U),
				readl(hb + 0x0074U));
		}
		if (dev->disp_fe && dev->rm_disp_ready) {
			pr_info("nvidia_rs_modeset: teardown FE pbclient cfg=0x%08x addr=0x%08x\n",
				readl(dev->disp_fe + 0x10010U),
				readl(dev->disp_fe + 0x10014U));
		}
	}

	/* Vblank provenance: hw counts interrupts delivered by the engine
	 * through nv_rs_modeset_irq, sw counts deliveries made by the synthetic
	 * timer in kms_vblank_deliver_work().  hw == sw means every flip
	 * completion we reported came from the fallback timer, not from the
	 * display engine.  Logged outside the disp_bar0 block so it also shows
	 * up for virtual display sessions. */
	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
		struct nv_rs_kms_head_state *hs = &dev->heads[i];

		pr_info("nvidia_rs_modeset: teardown vblank head %d hw=%llu sw=%u enabled=%d\n",
			i,
			(unsigned long long)atomic64_read(&hs->hw_vblank_seq),
			hs->vblank_seq,
			atomic_read(&hs->vblank_enabled));
	}

	/* Per-vector IRQ accounting for the same session: separates "the engine
	 * never raised the display interrupt" from "it was raised and the top
	 * half returned IRQ_NONE". */
	nv_rs_irq_stats_dump();

	if (dev->disp_fe) {
		iounmap(dev->disp_fe);
		dev->disp_fe = NULL;
	}
	/* Kepler B1 teardown must run before the refactored close below: it drains
	 * the Kepler channels and frees their pushbuffers / BAR0 maps, which the
	 * shared disp_bar0 unmap in the h_client branches must not race.  If a
	 * channel cannot be confirmed stopped, b1_fini quarantines the DMA
	 * resources instead of freeing them. No-op on non-Kepler devices. */
	kep_quiesced = kms_kepler_b1_quiesce(dev);
	kms_kepler_b1_fini(dev);
	if (kep_quiesced && dev->caps.disp_class == 0x9170U)
		kms_kepler_retained_mem_process(dev->gpu_id);

	{
		u32 unquiesced_mask = 0U;
		u32 h_client = dev->h_client;
		bool root_freed = true;

		if (h_client != 0U) {
			u32 pending_mask;
			bool need_quiesce = (kms_dp_pending_dsc_mask(dev) != 0U);

			for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
				kms_audio_disable_head(dev, &dev->heads[i], false);
				if (kms_head_needs_quiesce(&dev->heads[i])) {
					need_quiesce = true;
					if (kms_hw_detach_head_core(dev, (u32)i, false) == 0) {
						dev->heads[i].hw_active = false;
						dev->heads[i].hw_detach_pending = false;
					} else if (dev->heads[i].hw_dsc_enabled &&
						   dev->heads[i].hw_dpy_id != 0) {
						unquiesced_mask |= dev->heads[i].hw_dpy_id;
					}
				}
				if (dev->heads[i].hw_dsc_enabled && dev->heads[i].hw_dpy_id != 0) {
					u32 dpy = dev->heads[i].hw_dpy_id;

					kms_dp_mark_dsc_cleanup(dev, dpy, dpy, dpy);
					dev->heads[i].hw_dsc_enabled = false;
				}
			}
			if (dev->disp_bar0) {
				iounmap(dev->disp_bar0);
				dev->disp_bar0 = NULL;
			}
			/* Unbind every display channel from its push buffer while both the
			 * channel and the display instance memory it reads still exist, then
			 * free each channel as its own RM object the way upstream does it
			 * (`r535_chan_fini` -> `nvkm_gsp_rm_free(&chan->rm.object)`).  Client
			 * destroy cascades to the children, but the cascade is what leaves the
			 * display engine wedged for the next driver: after a session that really
			 * scanned out, the stock driver's own core-channel alloc (class 0xc57d)
			 * fails with NV_ERR_TIMEOUT 0x65.  Channels are allocated with fixed
			 * pseudo handles, so they can be freed by handle without a descriptor. */
			if (detach_pushbuf && dev->rm_disp_ready) {
				u32 rc;

				rc = nv_rs_modeset_gsp_detach_pushbuf(dev->gpu_id, h_client,
								      dev->caps.core_channel_class, 0U);
				pr_info("nvidia_rs_modeset: teardown detach core class=0x%x rc=0x%x\n",
					dev->caps.core_channel_class, rc);
				for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
					if (dev->win_ready[i]) {
						rc = nv_rs_modeset_gsp_detach_pushbuf(
							dev->gpu_id, h_client,
							dev->caps.window_channel_class, (u32)i);
						pr_info("nvidia_rs_modeset: teardown detach win %d rc=0x%x\n", i, rc);
					}
					if (dev->cursor_ready[i]) {
						rc = nv_rs_modeset_gsp_detach_pushbuf(
							dev->gpu_id, h_client,
							dev->caps.cursor_channel_class, (u32)i);
						pr_info("nvidia_rs_modeset: teardown detach cursor %d rc=0x%x\n", i, rc);
					}
				}
			}
			if (dev->rm_disp_ready) {
				u32 rc;

				for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
					if (dev->cursor_ready[i]) {
						rc = kms_rm_free_status(h_client, NV_KMS_H_NVDISPLAY,
									NV_KMS_H_CURSOR_CH_BASE + (u32)i);
						pr_info("nvidia_rs_modeset: teardown free cursor %d rc=0x%x\n",
							i, rc);
					}
					if (dev->win_ready[i]) {
						rc = kms_rm_free_status(h_client, NV_KMS_H_NVDISPLAY,
								    NV_KMS_H_WIN_CH_BASE + (u32)i);
						pr_info("nvidia_rs_modeset: teardown free win %d rc=0x%x\n",
							i, rc);
					}
				}
				if (dev->core_ch_ready) {
					rc = kms_rm_free_status(h_client, NV_KMS_H_NVDISPLAY,
								NV_KMS_H_CORE_CH);
					pr_info("nvidia_rs_modeset: teardown free core rc=0x%x\n", rc);
				}
			}
			pending_mask = kms_dp_pending_dsc_mask(dev);
			if (need_quiesce && dev->hw_channels_ready && dev->caps.disp_class != 0) {
				/* Free NvDisplay (parent of Core/Window/Cursor channels) before
				 * mutating DP sink DSC/FEC via NV_KMS_H_DISP_COMMON so even a
				 * stalled Core channel cannot still be scanning out compressed pixels. */
				u32 disp_st = kms_rm_free_status(h_client, NV_KMS_H_DEVICE,
								 NV_KMS_H_NVDISPLAY);

				if (disp_st == 0U || disp_st == 0x57U /* NV_ERR_OBJECT_NOT_FOUND */) {
					dev->hw_channels_ready = false;
					unquiesced_mask = 0U;
				}
			}
			pending_mask &= ~unquiesced_mask;
			for (i = 0; i < 32 && pending_mask != 0U; i++) {
				u32 dpy_bit = 1U << i;

				if (pending_mask & dpy_bit) {
					kms_dp_teardown_dsc_gsp(dev, dpy_bit);
					pending_mask &= ~dpy_bit;
				}
			}
			(void)kms_hdmi_drain_pending_disable(dev, 0U);
			{
				u32 root_st = 0xffffU;
				u32 tries = 0;

				/* A B1 channel whose disable is unconfirmed may still fetch
				 * the RM-owned scanout allocation, so keep its root client
				 * alive and let the retained session retire it only after the
				 * quarantine confirms the channels stopped. */
				if (dev->caps.disp_class == 0x9170U && !kep_quiesced) {
					pr_warn("nvidia_rs_modeset: Kepler B1 not quiesced; retaining root client 0x%x\n",
						h_client);
					root_freed = false;
					client_freed = false;
					client_h = h_client;
				} else {
					/* A channel still mid-flip made the cascading client destroy
					 * time out (NV_ERR_TIMEOUT 0x65), and the client then stayed in
					 * GSP-RM with its channels pinned.  The channels are freed above;
					 * keep a retry here for the client object itself and log the
					 * status so a leftover stays visible. */
					for (tries = 0; tries < 40U; tries++) {
						root_st = kms_rm_free_status(h_client, 0, h_client);
						if (root_st != 0x65U)
							break;
						usleep_range(5000, 10000);
					}
					pr_info("nvidia_rs_modeset: teardown client free rc=0x%x tries=%u\n",
						root_st, tries);
					root_freed = (root_st == 0U ||
						      root_st == 0x57U /* NV_ERR_OBJECT_NOT_FOUND */);
					if (root_freed)
						unquiesced_mask = 0U;
					client_freed = root_freed;
					client_h = h_client;
				}
			}
			dev->h_client = 0;
		} else if (dev->disp_bar0) {
			iounmap(dev->disp_bar0);
			dev->disp_bar0 = NULL;
		}
		/* Already-quiesced displays remain eligible for successor adoption; any
		 * displays still unquiesced after a failed root FREE stay gated until RM
		 * confirms teardown of h_client. */
		kms_dp_retain_pending_cleanups(dev, root_freed ? 0U : unquiesced_mask);
		kms_retire_retained_sessions(dev->gpu_id, true);
		/* Keep FE_PBCLIENT live while GSP-RM executes detach_pushbuf and RmFree
		 * on display channels (prevents 0xffffff92 teardown RPC timeouts on TU102,
		 * refs #2048), then save (SD-98) and stop it before pushbuffer DMA is freed. */
		if (dev->disp_fe && dev->rm_disp_ready) {
			u32 cfg_before = readl(dev->disp_fe + 0x10010U);
			u32 addr_before = readl(dev->disp_fe + 0x10014U);

			kms_save_disp_instmem(dev->gpu_id, cfg_before, addr_before);
			writel(0U, dev->disp_fe + 0x10010U);
			writel(0U, dev->disp_fe + 0x10014U);
			/* Read back: the write is posted only once the
			 * register returns the new value. */
			(void)readl(dev->disp_fe + 0x10014U);
			usleep_range(200, 500);
			pr_info("nvidia_rs_modeset: teardown FE pbclient cfg 0x%08x->0x%08x addr 0x%08x->0x%08x\n",
				cfg_before,
				readl(dev->disp_fe + 0x10010U),
				addr_before,
				readl(dev->disp_fe + 0x10014U));
		}
		if (dev->disp_fe) {
			iounmap(dev->disp_fe);
			dev->disp_fe = NULL;
		}
		if (root_freed) {
			LIST_HEAD(retained_mem);
			unsigned long flags;

			if (dev->core_pb.os_handle)
				nv_rs_modeset_dma_free(&dev->core_pb);
			for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
				dev->heads[i].crc_notifier_ready = false;
				dev->heads[i].crc_notifier_ctxdma = 0;
				dev->heads[i].crc_stop_pending = false;
				if (dev->heads[i].crc_notifier_buf.os_handle)
					nv_rs_modeset_dma_free(&dev->heads[i].crc_notifier_buf);
				if (dev->win_pb[i].os_handle)
					nv_rs_modeset_dma_free(&dev->win_pb[i]);
			}
			spin_lock_irqsave(&dev->retained_mem_lock, flags);
			list_splice_init(&dev->retained_mem_list, &retained_mem);
			spin_unlock_irqrestore(&dev->retained_mem_lock, flags);
			kms_release_retained_mem_list(&retained_mem, dev->gpu_id);
		} else {
			LIST_HEAD(retained_mem);
			unsigned long flags;
			bool has_unconfirmed;

			spin_lock_irqsave(&dev->retained_mem_lock, flags);
			list_splice_init(&dev->retained_mem_list, &retained_mem);
			spin_unlock_irqrestore(&dev->retained_mem_lock, flags);

			has_unconfirmed = (unquiesced_mask != 0U) ||
					  (dev->caps.disp_class == 0x9170U &&
					   !kep_quiesced) ||
					  !root_freed ||
					  (dev->core_pb.os_handle != NULL) ||
					  !list_empty(&retained_mem);

			for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
				dev->heads[i].crc_notifier_ready = false;
				dev->heads[i].crc_notifier_ctxdma = 0;
				dev->heads[i].crc_stop_pending = false;
				if (dev->heads[i].crc_notifier_buf.os_handle ||
				    dev->win_pb[i].os_handle)
					has_unconfirmed = true;
			}
			if (has_unconfirmed) {
				struct nv_rs_kms_retained_session *ret = dev->session_retention;

				dev->session_retention = NULL;
				pr_warn("nvidia_rs_modeset: root RM FREE failed for client 0x%x; retaining channel DMA and unquiesced DSC mask 0x%x\n",
					h_client, unquiesced_mask);
				if (ret) {
					INIT_LIST_HEAD(&ret->link);
					INIT_LIST_HEAD(&ret->retiring_link);
					INIT_LIST_HEAD(&ret->retained_mem_list);
					list_splice_init(&retained_mem, &ret->retained_mem_list);
					ret->seq = (u64)atomic64_inc_return(&nv_rs_retire_seq_gen);
					ret->gpu_id = dev->gpu_id;
					ret->h_client = h_client;
					ret->kep_unquiesced = (dev->caps.disp_class == 0x9170U &&
							      !kep_quiesced);
					ret->unquiesced_sink_mask =
						dev->dsc_teardown_sink_mask & unquiesced_mask;
					ret->unquiesced_fec_mask =
						dev->dsc_teardown_fec_mask & unquiesced_mask;
					ret->unquiesced_fec_ready_mask =
						dev->dsc_teardown_fec_ready_mask & unquiesced_mask;
					ret->core_pb = dev->core_pb;
					memset(&dev->core_pb, 0, sizeof(dev->core_pb));
					for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
						ret->crc_notifier_buf[i] =
							dev->heads[i].crc_notifier_buf;
						memset(&dev->heads[i].crc_notifier_buf, 0,
						       sizeof(dev->heads[i].crc_notifier_buf));
						ret->win_pb[i] = dev->win_pb[i];
						memset(&dev->win_pb[i], 0,
						       sizeof(dev->win_pb[i]));
					}
					mutex_lock(&nv_rs_kms_lock);
					list_add_tail(&ret->link, &nv_rs_retained_session_list);
					mutex_unlock(&nv_rs_kms_lock);
				}
			}
			dev->dsc_teardown_sink_mask = 0U;
			dev->dsc_teardown_fec_mask = 0U;
			dev->dsc_teardown_fec_ready_mask = 0U;
			dev->dsc_teardown_sleep_mask = 0U;
		}
		/* notify_pb is not part of the upstream retained-session set: GSP-RM
		 * reaches it through a ctxdma of the client that is going away, so it
		 * is parked when the client free is unconfirmed and freed when it is. */
		kms_dma_release(&dev->notify_pb, dev->gpu_id, client_h, client_freed);
		kfree(dev->session_retention);
		dev->session_retention = NULL;
	}
	/* Free client buffer mappings only after display/Kepler head and channel
	 * teardown has quiesced DMA, and before the RM client closes. A Kepler
	 * scanout buffer whose disable was not confirmed stays on the module
	 * retention list with its VRAM token instead of being handed back. */
	mutex_lock(&nv_rs_kms_lock);
	list_for_each_entry_safe(entry, tmp, &dev->mem_list, link) {
		kms_bar1_restore_cursor_del_locked(dev, entry);
		/* kms_retain_vidmem_entry() takes ownership through list_del_init();
		 * a bare list_del() would leave LIST_POISON in the node it reinitializes. */
		list_del_init(&entry->link);
		if (entry->mem.is_vidmem &&
		    kms_kepler_mem_may_retain(dev, entry)) {
			kms_retain_vidmem_entry(dev, entry);
			mem_freed = false;
			continue;
		}
		if (!kms_free_memory_entry(dev, entry))
			mem_freed = false;
	}
	mutex_unlock(&nv_rs_kms_lock);
	if (dev->rm_open) {
		nv_rs_modeset_close_gpu(dev->gpu_id, NULL);
		dev->rm_open = false;
	}
	{
		unsigned long flags;

		spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
		list_del_init(&dev->closing_link);
		spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
	}
	wake_up_all(&nv_rs_kms_close_wq);
	ida_destroy(&dev->fb_slot_ida);
	mutex_destroy(&dev->scanout_bind_lock);
	mutex_destroy(&dev->commit_lock);
	for (i = 0; i < (int)ARRAY_SIZE(dev->dp_aux_lock); i++)
		mutex_destroy(&dev->dp_aux_lock[i]);
	kfree(dev);
	return (kep_quiesced && mem_freed) ? 0 : -EBUSY;
}

static int kms_close_device(struct nv_rs_kms_device *dev)
{
	int rc;

	if (!dev)
		return 0;

	/* Final close programs the same display registers a concurrent open
	 * would initialize for a new session on this GPU.  The device is off the
	 * list by then, so the open side cannot see it; holding the open lock
	 * across the whole teardown makes the next open wait until the hardware
	 * is quiet.  Openers take this lock first, and close is always entered
	 * with no other nv_rs lock held. */
	mutex_lock(&nv_rs_kms_open_lock);
	rc = kms_put_device_locked(dev);
	mutex_unlock(&nv_rs_kms_open_lock);
	return rc;
}

static int kms_get_gpu_caps(struct nv_rs_kms_device *dev,
			    struct nv_rs_kms_gpu_caps *out_caps)
{
	if (!dev || !out_caps)
		return -EINVAL;
	*out_caps = dev->caps;
	out_caps->max_heads = (u8)dev->num_heads;
	return 0;
}

/* NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO (0x0073028b, 56 bytes): type +0x0c, protocol +0x10,
 * location +0x1c. Stock nvkms reads it once per display ID when it allocates the connector
 * (nvRmGetConnectorORInfo) and derives signalFormat, isDP, isLvds and locationOnChip from it.
 * A display ID on a DP++ port has its own OR protocol: DP_A/B for the DP one, SINGLE_TMDS
 * for the TMDS one, under the same connector type. */
static void kms_query_connector_or_info(struct nv_rs_kms_device *dev,
					struct nv_rs_kms_connector_info *c)
{
	u8 params[56];

	c->or_type = 0;
	c->or_protocol = U32_MAX;
	c->or_location = 0;
	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &c->dpy_id, sizeof(c->dpy_id));
	if (kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			   NV0073_CMD_SPECIFIC_OR_GET_INFO, params, sizeof(params)) != 0)
		return;
	memcpy(&c->or_type, params + 0x0c, sizeof(c->or_type));
	memcpy(&c->or_protocol, params + 0x10, sizeof(c->or_protocol));
	memcpy(&c->or_location, params + 0x1c, sizeof(c->or_location));
}

/* Stock AllocConnector (ogkm-580.178.04 nvkms-rm.c:610-616): a connector uses
 * DPLib iff its OR is a SOR carrying DP_A or DP_B. The TMDS displayId of a DP++
 * connector reports SOR + TMDS and stays on the non-DP path; without OR info
 * (or_type == 0), fall back to the connector type. */
static bool kms_connector_is_dp_signal(const struct nv_rs_kms_connector_info *c)
{
	if (c->or_type != 0U)
		return c->or_type == NV_RS_OR_TYPE_SOR &&
		       (c->or_protocol == NVDISP_SOR_PROTO_DP_A ||
			c->or_protocol == NVDISP_SOR_PROTO_DP_B);
	return c->type == NV_RS_KMS_CONN_DP || c->type == NV_RS_KMS_CONN_EDP;
}

static u32 kms_map_nv0073_connector_type(u32 nv0073_type, u32 disp_type,
					 u8 *out_internal)
{
	*out_internal = 0;
	switch (nv0073_type) {
	case NV0073_CONN_TYPE_DP_INT:
		*out_internal = 1;
		return NV_RS_KMS_CONN_EDP;
	case NV0073_CONN_TYPE_DP_EXT:
		return NV_RS_KMS_CONN_DP;
	case NV0073_CONN_TYPE_HDMI_A:
	case NV0073_CONN_TYPE_HDMI_C:
		return NV_RS_KMS_CONN_HDMI;
	case NV0073_CONN_TYPE_DVI_I:
	case NV0073_CONN_TYPE_DVI_D:
		return NV_RS_KMS_CONN_DVI;
	case NV0073_CONN_TYPE_VGA:
		return NV_RS_KMS_CONN_VGA;
	default:
		if (disp_type == 1)
			return NV_RS_KMS_CONN_VGA;
		return NV_RS_KMS_CONN_DP;
	}
}

/* A registered GPU keeps its single headless fallback. Only the platform device
 * exposes the configurable virtual topology. */
static u32 kms_virtual_connector_count(const struct nv_rs_kms_device *dev)
{
	if (!virtual_display || dev->has_physical_connectors)
		return 0;
	return dev->gpu_id == 0 ? dev->num_heads : 1;
}

static int kms_query_connectors(struct nv_rs_kms_device *dev,
				struct nv_rs_kms_connector_info *out_conns,
				u32 max_conns, u32 *out_count)
{
	u32 supported_mask = 0;
	u32 connected_mask = 0;
	u32 count = 0;
	u32 head_mask;
	u32 bit, dp_mask = 0, edp_mask = 0, hdmi_mask = 0;
	u32 sink_obs_gen[32];
	bool probe_ok = false;

	memset(sink_obs_gen, 0, sizeof(sink_obs_gen));

	if (!dev || !out_conns || !out_count || max_conns == 0)
		return -EINVAL;

	head_mask = (dev->num_heads >= 32) ? 0xffffffffU : ((1U << dev->num_heads) - 1U);
	/* Kepler's B1 commit supports head 0 only (the commit guard refuses any
	 * other head), so never advertise additional possible CRTCs. */
	if (dev->caps.disp_class == 0x9170U)
		head_mask = 1U;

	if (dev->rm_disp_ready) {
		struct nv0073_get_supported_params sup;
		struct nv0073_get_connect_state_params conn;

		memset(&sup, 0, sizeof(sup));
		if (kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
				   NV0073_CMD_SYSTEM_GET_SUPPORTED,
				   &sup, sizeof(sup)) == 0) {
			supported_mask = sup.display_mask;
			probe_ok = true;
		} else {
			bool had_phys;

			mutex_lock(&dev->conn_probe_lock);
			had_phys = dev->has_physical_connectors;
			mutex_unlock(&dev->conn_probe_lock);
			if (had_phys) {
				/* Preserve physical-display classification on transient RM probe failure
				 * so DRM hardware commits are never silently disabled. */
				*out_count = 0;
				return -EIO;
			}
		}
		/* Without the Core and Window channels no commit can reach a monitor (kms_hw_commit_head() returns -EIO).
		 * Report no connector, and no virtual one in place of a real display.
		 * stock divergence SD-62: stock does not register the DRM device at all. */
		if (supported_mask != 0 && !dev->hw_channels_ready) {
			mutex_lock(&dev->conn_probe_lock);
			dev->has_physical_connectors = true;
			dev->connector_probe_ok = true;
			mutex_unlock(&dev->conn_probe_lock);
			pr_warn("nvidia_rs_modeset: no display channels, so displays 0x%x are not offered\n",
				supported_mask);
			*out_count = 0;
			return 0;
		}
		if (supported_mask != 0) {
			u32 retries;
			bool conn_state_ok = false;
			u64 probe_gen;

			/* Record physical-connector presence as soon as GET_SUPPORTED reports
			 * hardware displays so a transient GET_CONNECT_STATE failure never leaves
			 * has_physical_connectors == false on a new device. */
			mutex_lock(&dev->conn_probe_lock);
			dev->has_physical_connectors = true;
			mutex_unlock(&dev->conn_probe_lock);
			for (retries = 0; retries < 5; retries++) {
				u32 st;

				/* Serialize each device's RM GET_CONNECT_STATE sample with its
				 * publication so observations always follow RM sample order,
				 * while dsc_teardown_gen still catches intervening modesets. */
				mutex_lock(&dev->conn_probe_lock);
				mutex_lock(&nv_rs_kms_lock);
				probe_gen = dev->dsc_teardown_gen;
				mutex_unlock(&nv_rs_kms_lock);
				memset(&conn, 0, sizeof(conn));
				conn.display_mask = supported_mask;
				st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
						    NV0073_CMD_SYSTEM_GET_CONNECT_STATE,
						    &conn, sizeof(conn));
				if (st == 0) {
					u32 disconnected;

					connected_mask = conn.display_mask;
					conn_state_ok = true;
					disconnected = supported_mask & ~connected_mask;
					/* Update confirmed disconnect observation and retire stale
					 * absent-sink AUX bits ONLY if no DSC commit/reuse
					 * interleaved; preserve source-side GPU FEC cleanup until
					 * DP_CONFIGURE_FEC(false) succeeds. */
					mutex_lock(&nv_rs_kms_lock);
					if (dev->dsc_teardown_gen == probe_gen) {
						dev->dsc_disconnected_mask =
							(dev->dsc_disconnected_mask & ~connected_mask) |
							disconnected;
						if (disconnected != 0U) {
							dev->dsc_teardown_sink_mask &= ~disconnected;
							dev->dsc_teardown_fec_ready_mask &= ~disconnected;
							dev->dsc_teardown_sleep_mask &= ~disconnected;
						}
					}
					mutex_unlock(&nv_rs_kms_lock);
					/* Generation follows sample order so a later refresh
					 * cannot publish an older connected_mask. The lock is
					 * already held, so this cannot call begin_obs. */
					for (bit = 0; bit < 32U; bit++) {
						u32 id = 1U << bit;

						if ((supported_mask & id) == 0U)
							continue;
						sink_obs_gen[bit] =
							kms_dp_sink_bump_obs_locked(dev, bit);
					}
					mutex_unlock(&dev->conn_probe_lock);
					break;
				}
				mutex_unlock(&dev->conn_probe_lock);
				if (st != 0x55U) /* NV_ERR_NOT_READY */
					break;
				msleep(conn.retry_time_ms ? min_t(u32, conn.retry_time_ms, 100U) : 20U);
			}
			if (!conn_state_ok) {
				*out_count = 0;
				return -EIO;
			}
		}
	}

	for (bit = 0; bit < 32 && count < max_conns; bit++) {
		u32 dpy_id = 1U << bit;
		struct nv_rs_kms_connector_info *c;
		struct nv0073_specific_get_type_params tp;
		struct nv0073_specific_get_connector_data_params cd;
		u32 nv_conn_type = 0;

		if (!(supported_mask & dpy_id))
			continue;

		c = &out_conns[count];
		memset(c, 0, sizeof(*c));
		c->dpy_id = dpy_id;
		c->physical_index = U32_MAX; /* GET_CONNECTOR may not supply an index. */
		c->physical_location = U32_MAX;
		c->sor_index = count % (dev->caps.max_sors ? dev->caps.max_sors : 4);
		/* The encoder mask is immutable after registration. Atomic
		 * validation applies the current firmware-route restrictions. */
		c->possible_heads = head_mask;
		c->connected = (connected_mask & dpy_id) ? 1 : 0;

		memset(&tp, 0, sizeof(tp));
		tp.display_id = dpy_id;
		if (kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
				   NV0073_CMD_SPECIFIC_GET_TYPE, &tp, sizeof(tp)) == 0)
			c->display_type = (u8)tp.display_type;

		memset(&cd, 0, sizeof(cd));
		cd.display_id = dpy_id;
		if (kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
				   NV0073_CMD_SPECIFIC_GET_CONNECTOR,
				   &cd, sizeof(cd)) == 0 && cd.count > 0) {
			nv_conn_type = cd.data[0].type;
			c->physical_index = cd.data[0].index;
			c->physical_location = cd.data[0].location;
		}
		c->type = kms_map_nv0073_connector_type(nv_conn_type,
							tp.display_type,
							&c->internal);
		kms_query_connector_or_info(dev, c);
		if (kms_connector_is_dp_signal(c)) {
			dp_mask |= dpy_id;
			if (c->type == NV_RS_KMS_CONN_EDP)
				edp_mask |= dpy_id;
		} else if (c->type == NV_RS_KMS_CONN_HDMI) {
			hdmi_mask |= dpy_id;
		}
		count++;
	}

	if (!dev->rm_disp_ready || probe_ok) {
		mutex_lock(&dev->conn_probe_lock);
		dev->has_physical_connectors = (count > 0);
		WRITE_ONCE(dev->dp_dpy_mask, dp_mask);
		WRITE_ONCE(dev->edp_dpy_mask, edp_mask);
		dev->hdmi_dpy_mask = hdmi_mask;
		dev->connector_probe_ok = true;
		mutex_unlock(&dev->conn_probe_lock);
	}

	if (dev->rm_disp_ready && !probe_ok) {
		*out_count = 0;
		return -EIO;
	}

	/* Physical DP/eDP only. Virtual fallback connectors are not sinks.
	 * stock divergence SD-19: SET_MANUAL_DISPLAYPORT stays off unless
	 * dp_manual_at_init=1. Stock sends it from the EvoMainLink ctor. */
	if (probe_ok && dev->rm_disp_ready && dp_mask != 0U) {
		u32 id;

		if (dp_manual_at_init) {
			u32 h;
			bool heads_busy = false;

			/* Latch under commit_lock so an SST commit cannot skip
			 * DP_CONFIG_STREAM and then lose RM auto-watermarks.
			 * Heads already attached in automatic mode keep that mode. */
			mutex_lock(&dev->commit_lock);
			for (h = 0; h < dev->num_heads && h < NV_RS_KMS_MAX_HEADS; h++) {
				if (dev->heads[h].hw_active ||
				    dev->heads[h].hw_detach_pending ||
				    dev->heads[h].hw_disable_cleanup_pending) {
					heads_busy = true;
					break;
				}
			}
			if (!heads_busy)
				(void)kms_enable_dp_manual_mode_gsp(dev);
			else
				pr_warn("nvidia_rs_modeset: skip SET_MANUAL_DISPLAYPORT at probe; a head is already attached in automatic DP\n");
			mutex_unlock(&dev->commit_lock);
		}
		for (bit = 0; bit < 32U; bit++) {
			id = 1U << bit;
			if (dp_mask & id)
				kms_dp_refresh_sink_caps_gsp(dev, id,
							     (connected_mask & id) != 0U,
							     sink_obs_gen[bit]);
		}
	}
	if (probe_ok && dev->rm_disp_ready && hdmi_mask != 0U) {
		for (bit = 0; bit < 32U; bit++) {
			u32 id = 1U << bit;

			if (hdmi_mask & id)
				kms_hdmi_refresh_sink_caps_gsp(dev, id,
							       (connected_mask & id) != 0U,
							       sink_obs_gen[bit]);
		}
	}

	/* Headless/VM virtual display fallback when no physical display connectors exist. */
	if (count == 0) {
		u32 virtual_count = min(max_conns, kms_virtual_connector_count(dev));

		for (; count < virtual_count; count++) {
			struct nv_rs_kms_connector_info *c = &out_conns[count];

			memset(c, 0, sizeof(*c));
			c->dpy_id = BIT(count);
			c->physical_index = count;
			c->sor_index = count;
			c->possible_heads = head_mask;
			/* A supplied real-panel EDID is this laptop's internal eDP
			 * panel. Reporting it as DP made Mutter set is-builtin=false,
			 * so gsd-power held the handle-lid-switch block inhibitor as
			 * though an external monitor were attached. */
			if (virtual_edid_hex) {
				c->type = NV_RS_KMS_CONN_EDP;
				c->internal = 1u;
			} else {
				c->type = NV_RS_KMS_CONN_DP;
			}
			c->display_type = 2u; /* NV0073_CTRL_SPECIFIC_DISPLAY_TYPE_DFP */
			c->connected = 1;
		}
	}

	*out_count = count;
	return 0;
}

static struct mutex *kms_dp_aux_mutex(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	return &dev->dp_aux_lock[dpy_id ? __ffs(dpy_id) : 0];
}

static void kms_dp_sink_record_edid_war(struct nv_rs_kms_device *dev, u32 dpy_id,
					const u8 *edid, u32 len);

/* Shared RM EDID v2 fetch under already-held dp_aux_lock (used by kms_get_edid,
 * kms_dp_fetch_edid_war_locked, and kms_dp_edid_identity_matches_locked). When
 * hdr16_out is NULL, records Stock's EDID disableDpcdPowerOff WAR and 8-byte sink
 * identity on dev->dp_sink; when hdr16_out is non-NULL, copies the first 16 bytes
 * to hdr16_out without mutating dev->dp_sink directly. When note_hdmi is true,
 * also refreshes HDMI Forum SCDS sink caps under the same dp_aux_lock window. */
static int kms_fetch_edid_rm_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
				    u8 *buf, u32 buf_len, u32 min_len,
				    u32 *out_len, u8 *hdr16_out, bool note_hdmi)
{
	struct nv0073_specific_get_edid_v2_params *edid;
	u32 hdmi_gen = 0U;
	u32 st;
	int rc = -ENODATA;

	edid = kzalloc(sizeof(*edid), GFP_KERNEL);
	if (!edid)
		return -ENOMEM;
	if (note_hdmi)
		hdmi_gen = kms_hdmi_begin_edid_obs_locked(dev, dpy_id, buf_len);
	edid->display_id = dpy_id;
	edid->buffer_size = min_t(u32, buf_len, NV_RS_KMS_EDID_MAX_BYTES);
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_SPECIFIC_GET_EDID_V2,
			    edid, sizeof(*edid));
	if (st == 0U && edid->buffer_size >= min_len &&
	    edid->buffer_size <= buf_len &&
	    edid->buffer_size <= NV_RS_KMS_EDID_MAX_BYTES) {
		if (hdmi_gen != 0U)
			kms_hdmi_note_edid_locked(dev, dpy_id, edid->edid_buffer,
						  edid->buffer_size, buf_len,
						  hdmi_gen);
		if (hdr16_out) {
			if (edid->buffer_size >= 16U)
				memcpy(hdr16_out, edid->edid_buffer, 16U);
		} else if (edid->buffer_size >= 12U) {
			kms_dp_sink_record_edid_war(dev, dpy_id, edid->edid_buffer,
						    edid->buffer_size);
		}
		if (buf)
			memcpy(buf, edid->edid_buffer, edid->buffer_size);
		if (out_len)
			*out_len = edid->buffer_size;
		rc = 0;
	} else if (hdmi_gen != 0U) {
		kms_hdmi_note_edid_locked(dev, dpy_id, NULL, 0U, buf_len, hdmi_gen);
	}
	kfree(edid);
	return rc;
}

static int kms_get_edid(struct nv_rs_kms_device *dev, u32 dpy_id,
			u8 *buf, u32 buf_len, u32 *out_len)
{
	int rc;

	if (!dev || !buf || !out_len || buf_len < 128)
		return -EINVAL;
	*out_len = 0;

	if (dev->rm_disp_ready && dev->has_physical_connectors) {
		mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
		rc = kms_fetch_edid_rm_locked(dev, dpy_id, buf, buf_len, 128U,
					      out_len, NULL, true);
		mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
		return rc;
	}

	if (is_power_of_2(dpy_id) && dpy_id < BIT(kms_virtual_connector_count(dev))) {
		memcpy(buf, nv_rs_virtual_edid, sizeof(nv_rs_virtual_edid));
		*out_len = sizeof(nv_rs_virtual_edid);
		return 0;
	}
	return -ENODATA;
}

extern int nv_rs_rmapi_register_external_sgt(u32 client, u32 device, u32 handle,
					     u32 gpu_id,
					     const struct sg_table *sgt,
					     u64 size,
					     void (*release_fn)(void *),
					     void *release_priv,
					     struct module *release_owner);

/* Registers a page-backed fallback buffer under `dev->h_client` (class 0x0071) so
 * `0x00003d05` (`EXPORT_OBJECT_TO_FD`) and `0x00003d06` (`IMPORT_OBJECT_FROM_FD`)
 * preserve both RM-exportable ownership and recoverable CPU `struct page *` backing
 * when dynamic BAR1 cannot map a VRAM buffer. Coherency/no-bounce is enforced by
 * `nv_rs_rmapi_register_kms_pages()` (rejecting non-coherent or SWIOTLB-bounced
 * devices so GEM CPU mmap writes can never diverge from GPU DMA views). */
static bool kms_bind_fb_ctxdma(struct nv_rs_kms_device *dev,
			       struct nv_rs_kms_mem_entry *entry,
			       u32 h_mem, u32 h_ctx, bool *ctx_freed_out)
{
	bool bind_ok = true;

	if (dev->caps.window_channel_class >= 0xc97eU)
		return false;
	if (nv_rs_modeset_gsp_alloc_ctxdma(dev->gpu_id, dev->h_client, NV_KMS_H_DEVICE,
					   NV_KMS_H_SUBDEVICE, h_ctx, h_mem, 0, 0,
					   entry->mem.size - 1) != 0)
		return false;
	if (dev->hw_channels_ready) {
		u32 h;

		if (nv_rs_modeset_gsp_bind_ctxdma(dev->gpu_id, dev->h_client,
						  NV_KMS_H_CORE_CH, h_ctx) != 0)
			bind_ok = false;
		for (h = 0; h < NV_RS_KMS_MAX_HEADS && bind_ok; h++) {
			if (dev->win_ready[h] &&
			    nv_rs_modeset_gsp_bind_ctxdma(dev->gpu_id, dev->h_client,
							  NV_KMS_H_WIN_CH_BASE + h,
							  h_ctx) != 0)
				bind_ok = false;
		}
	}
	if (bind_ok) {
		entry->mem.rm_ctxdma_handle = h_ctx;
		return true;
	}
	if (ctx_freed_out)
		*ctx_freed_out = kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_ctx);
	else
		kms_rm_free(dev->h_client, NV_KMS_H_DEVICE, h_ctx);
	return false;
}

static bool kms_sgt_dma_contiguous(struct sg_table *sgt, u64 expected_size,
				   dma_addr_t *base_out)
{
	struct scatterlist *sg;
	unsigned int i;
	dma_addr_t base = 0, cursor = 0;
	u64 total = 0;

	if (!sgt || sgt->nents == 0 || !base_out)
		return false;
	for_each_sg(sgt->sgl, sg, sgt->nents, i) {
		dma_addr_t addr = sg_dma_address(sg);
		unsigned int len = sg_dma_len(sg);

		if (len == 0)
			continue;
		if (total == 0) {
			base = addr;
			cursor = addr + len;
		} else {
			if (addr != cursor)
				return false;
			cursor += len;
		}
		total += len;
	}
	if (total != expected_size)
		return false;
	*base_out = base;
	return true;
}

static int kms_attach_sysmem_rm_handle(struct nv_rs_kms_device *dev,
				       struct nv_rs_kms_mem_entry *entry)
{
	int slot_id = ida_alloc_range(&dev->fb_slot_ida, 1, 0xffff, GFP_KERNEL);
	u32 h_mem, h_ctx;
	int ret;

	if (slot_id < 0)
		return slot_id;
	h_mem = NV_KMS_H_FB_MEM_BASE + (u32)slot_id;
	h_ctx = NV_KMS_H_FB_CTX_BASE + (u32)slot_id;
	ret = nv_rs_rmapi_register_kms_pages(dev->h_client, NV_KMS_H_DEVICE, h_mem,
					     dev->gpu_id, entry->mem.pages,
					     entry->mem.page_count);
	if (ret) {
		ida_free(&dev->fb_slot_ida, (u32)slot_id);
		return ret;
	}
	entry->fb_slot = (u32)slot_id;
	entry->mem.rm_mem_handle = h_mem;
	if (!entry->mem.no_scanout && dev->caps.window_channel_class < 0xc97eU &&
	    dev->caps.os_device_ptr && entry->mem.pages && entry->mem.page_count > 0) {
		struct device *dma_dev = (struct device *)dev->caps.os_device_ptr;
		struct sg_table *sgt = kzalloc(sizeof(*sgt), GFP_KERNEL);

		if (sgt) {
			dma_addr_t dma_base = 0;

			if (sg_alloc_table_from_pages(sgt, entry->mem.pages,
						      entry->mem.page_count, 0,
						      entry->mem.size,
						      GFP_KERNEL) == 0) {
				if (dma_map_sgtable(dma_dev, sgt, DMA_TO_DEVICE, 0) == 0) {
					if (kms_sgt_dma_contiguous(sgt, entry->mem.size,
								   &dma_base) &&
					    nv_rs_modeset_gsp_register_mem(
						    dev->gpu_id, dev->h_client,
						    NV_KMS_H_DEVICE, h_mem, 0x003eU,
						    (u64)dma_base, entry->mem.size,
						    0, 0) == 0) {
						bool ctx_freed = true;

						entry->sysmem_dma_sgt = sgt;
						entry->sysmem_dma_dev = get_device(dma_dev);
						if (!kms_bind_fb_ctxdma(dev, entry, h_mem,
									h_ctx, &ctx_freed) &&
						    !ctx_freed)
							entry->unconfirmed_ctxdma_handle = h_ctx;
						return 0;
					}
					dma_unmap_sgtable(dma_dev, sgt, DMA_TO_DEVICE, 0);
				}
				sg_free_table(sgt);
			}
			kfree(sgt);
		}
	}
	return 0;
}

static struct nv_rs_kms_memory *kms_alloc_memory(struct nv_rs_kms_device *dev,
						 u64 size, u8 block_linear,
						 u8 compressible, u32 flags)
{
	struct nv_rs_kms_mem_entry *entry;
	u64 aligned_size, max_bytes;
	u32 page_count, i;

	if (!dev || size == 0)
		return NULL;

	/* All three paths below allocate uncompressed memory; callers read back
	 * entry->mem.compressible == 0 (DRM GEM_ALLOC_NVKMS_MEMORY IN/OUT). */
	(void)compressible;

	max_bytes = (u64)max_alloc_mb << 20;
	aligned_size = PAGE_ALIGN(size);
	if (aligned_size == 0 || aligned_size > max_bytes)
		return NULL;

	page_count = (u32)(aligned_size >> PAGE_SHIFT);
	entry = kzalloc(sizeof(*entry), GFP_KERNEL);
	if (!entry)
		return NULL;
	kms_init_mem_entry_sync(entry);

	/*
	 * Prefer RM-owned BAR1-mappable GPU VRAM (`0x0040` NV01_MEMORY_LOCAL_USER) when an
	 * active RM display client is open so `0x00003d05` (`EXPORT_OBJECT_TO_FD`) finds the
	 * object in Node's RM handle table, falling back to `nv_rs_modeset_vram_alloc` or
	 * page-backed sysmem.
	 */
	if (dev->rm_disp_ready && dev->h_client != 0 && dev->caps.bar1_phys != 0 &&
	    !(flags & (1U | NV_RS_KMS_ALLOC_FORCE_SYSMEM))) {
		int slot_id = ida_alloc_range(&dev->fb_slot_ida, 1, 0xffff, GFP_KERNEL);

		if (slot_id >= 0) {
			u64 hid = (u64)atomic64_inc_return(&nv_rs_kms_handle_gen);
			u32 slot = (u32)slot_id;
			u32 h_mem = NV_KMS_H_FB_MEM_BASE + slot;
			u32 h_ctx = NV_KMS_H_FB_CTX_BASE + slot;
			u8 mp[128];
			u32 owner_tag = 0x4b4d5300U; /* "KMS\0" */
			u32 alloc_flags = 0U;
			u32 alloc_attr = 2U << 27; /* CONTIGUOUS | VIDMEM */
			u32 alloc_attr2 = 2U << 2; /* GPU_CACHEABLE_NO */
			u32 req_pte_kind = block_linear ? dev->caps.generic_page_kind : 0U;
			u64 req_align = 65536ULL;
			u32 st;

			memset(mp, 0, sizeof(mp));
			memcpy(mp + 0x00, &owner_tag, 4);
			memcpy(mp + 0x08, &alloc_flags, 4);
			memcpy(mp + 0x18, &alloc_attr, 4);
			memcpy(mp + 0x1c, &alloc_attr2, 4);
			memcpy(mp + 0x20, &req_pte_kind, 4);
			memcpy(mp + 0x40, &aligned_size, 8);
			memcpy(mp + 0x48, &req_align, 8);
			st = kms_rm_alloc_sized(dev->h_client, NV_KMS_H_DEVICE, h_mem, 0x0040U,
						mp, sizeof(mp));
			if (st != 0) {
				ida_free(&dev->fb_slot_ida, slot);
			} else {
				struct nv_rs_modeset_vram_alloc qinfo;
				u64 vram_size = aligned_size;
				u64 vram_off = 0;
				u64 bar1_phys = 0;
				u64 bar1_cookie = 0;
				u64 revoke_epoch = READ_ONCE(dev->bar1_revoke_epoch);
				u32 pte_kind = req_pte_kind;
				bool bar1_ok = false;

				memcpy(&vram_size, mp + 0x40, 8);
				memcpy(&vram_off, mp + 0x50, 8);
				if (vram_size < aligned_size)
					vram_size = aligned_size;

				memset(&qinfo, 0, sizeof(qinfo));
				if (nv_rs_modeset_query_rm_mem(dev->h_client, h_mem, &qinfo) == 0 &&
				    qinfo.bar1_phys != 0) {
					bar1_phys = qinfo.bar1_phys;
					bar1_ok = true;
				} else if (nv_rs_modeset_vram_bar1_info(dev->gpu_id, vram_off,
									vram_size, &bar1_phys) == 0 &&
					   bar1_phys != 0) {
					bar1_ok = true;
				} else if (nv_rs_modeset_bar1_map(dev->gpu_id, vram_off, vram_size,
								  &bar1_phys, &bar1_cookie) == 0) {
					if (bar1_phys != 0 && bar1_cookie != 0) {
						bar1_ok = true;
					} else if (bar1_cookie != 0) {
						nv_rs_modeset_bar1_unmap(dev->gpu_id, bar1_cookie);
						bar1_cookie = 0;
						bar1_phys = 0;
					}
				}

				if (!bar1_ok) {
					/* Non-ReBAR GPU (e.g. 256 MiB BAR1): allocation landed above BAR1
					 * or dynamic BAR1 window is full; free and fall through. */
					if (kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_mem))
						ida_free(&dev->fb_slot_ida, slot);
				} else {
					entry->fb_slot = slot;
					entry->scanout_vram_valid = 1;
					entry->mem.handle_id = hid;
					entry->mem.size = vram_size;
					entry->mem.page_count = (u32)(vram_size >> PAGE_SHIFT);
					entry->mem.block_linear = block_linear;
					entry->mem.compressible = 0;
					entry->mem.is_vidmem = 1;
					entry->mem.no_scanout = 0;
					entry->mem.vram_offset = vram_off;
					entry->mem.vram_token = 0;
					entry->mem.bar1_phys = bar1_phys;
					entry->mem.bar1_cookie = bar1_cookie;
					entry->mem.rm_mem_handle = h_mem;
					entry->mem.refcount = 1;

					/* Binding display memory to a ctxdma object is a GSP-RM
					 * mechanism (nv_rs_modeset_gsp_register_mem only resolves
					 * on GSP-RM GPUs). Kepler is pre-GSP, so the registration
					 * always fails there and the ctx_ok gate below would refuse
					 * every allocation; Kepler scanout programs the physical
					 * VRAM offset directly (kms_kepler_b1_commit_head), so skip
					 * the whole register/gate block and keep the entry. */
					if (dev->caps.is_gsp_rm) {
						bool ctx_ok = false;
						bool ctx_freed = true;

						if (dev->caps.window_channel_class < 0xc97eU &&
						    nv_rs_modeset_gsp_register_mem(
							    dev->gpu_id, dev->h_client, NV_KMS_H_DEVICE,
							    h_mem, 0x0040U, vram_off, vram_size,
							    pte_kind, 0) == 0 &&
						    nv_rs_modeset_gsp_alloc_ctxdma(
							    dev->gpu_id, dev->h_client, NV_KMS_H_DEVICE,
							    NV_KMS_H_SUBDEVICE, h_ctx, h_mem, 0, 0,
							    vram_size - 1) == 0) {
							bool bind_ok = true;

							if (dev->hw_channels_ready) {
								u32 h;

								if (nv_rs_modeset_gsp_bind_ctxdma(
									    dev->gpu_id, dev->h_client,
									    NV_KMS_H_CORE_CH, h_ctx) != 0)
									bind_ok = false;
								for (h = 0; h < NV_RS_KMS_MAX_HEADS && bind_ok; h++) {
									if (dev->win_ready[h] &&
									    nv_rs_modeset_gsp_bind_ctxdma(
										    dev->gpu_id,
										    dev->h_client,
										    NV_KMS_H_WIN_CH_BASE + h,
										    h_ctx) != 0)
										bind_ok = false;
								}
							}
							if (bind_ok) {
								entry->mem.rm_ctxdma_handle = h_ctx;
								ctx_ok = true;
							} else {
								ctx_freed = kms_rm_free_confirmed(
									dev->h_client, NV_KMS_H_DEVICE, h_ctx);
							}
						}
						if (!ctx_ok && dev->caps.window_channel_class < 0xc97eU) {
							bool mem_freed;

							/* Drop the dynamic BAR1 window BEFORE freeing the RM
							 * memory handle so BAR1 PTEs never outlive VRAM (#1272). */
							if (bar1_cookie) {
								nv_rs_modeset_bar1_unmap(dev->gpu_id, bar1_cookie);
								entry->mem.bar1_cookie = 0;
								entry->mem.bar1_phys = 0;
							}
							mem_freed = (ctx_freed &&
								     kms_rm_free_confirmed(
									     dev->h_client,
									     NV_KMS_H_DEVICE,
									     h_mem));
							if (ctx_freed && mem_freed)
								ida_free(&dev->fb_slot_ida, slot);
							entry->fb_slot = 0;
							kms_destroy_mem_entry_sync(entry);
							kfree(entry);
							return NULL;
						}
					}

					mutex_lock(&nv_rs_kms_lock);
					if (bar1_cookie &&
					    (dev->bar1_quiesced ||
					     dev->bar1_revoke_epoch != revoke_epoch)) {
						entry->mem.bar1_revoked = true;
						entry->mem.bar1_zap_done = true;
						entry->mem.bar1_cookie = 0;
						entry->mem.bar1_phys = 0;
						mutex_unlock(&nv_rs_kms_lock);
						nv_rs_modeset_bar1_unmap(dev->gpu_id, bar1_cookie);
						kms_free_memory_entry(dev, entry);
						return NULL;
					}
					if (dev->bar1_quiesced && entry->mem.is_vidmem &&
					    entry->mem.bar1_phys) {
						entry->mem.bar1_suspended = true;
						entry->mem.bar1_peer_suspended = true;
					}
					list_add_tail(&entry->link, &dev->mem_list);
					mutex_unlock(&nv_rs_kms_lock);
					return &entry->mem;
				}
			}
		}
	}

	if (dev->rm_open && dev->caps.bar1_phys != 0 &&
	    !(flags & (1U | NV_RS_KMS_ALLOC_FORCE_SYSMEM))) {
		struct nv_rs_modeset_vram_alloc va;
		int vrc;

		memset(&va, 0, sizeof(va));
		vrc = nv_rs_modeset_vram_alloc(dev->gpu_id, aligned_size, 65536ULL,
					       1U | (block_linear ? 2U : 0U),
					       &va);
		if (vrc != 0) {
			pr_warn("nvidia_rs_modeset: VRAM alloc of %llu bytes failed (%d); falling back to sysmem\n",
				aligned_size, vrc);
		} else {
			pr_info("nvidia_rs_modeset: VRAM alloc %llu bytes at %#llx (BAR1 %#llx)\n",
				va.size, (unsigned long long)va.vram_offset,
				(unsigned long long)va.bar1_phys);
		}
		if (vrc == 0 && va.size >= aligned_size) {
			u64 hid = (u64)atomic64_inc_return(&nv_rs_kms_handle_gen);

			entry->scanout_vram_valid = 1;
			entry->mem.handle_id = hid;
			entry->mem.size = va.size;
			entry->mem.page_count = (u32)(va.size >> PAGE_SHIFT);
			entry->mem.block_linear = block_linear;
			entry->mem.compressible = 0;
			entry->mem.is_vidmem = 1;
			entry->mem.no_scanout = 0;
			entry->mem.vram_offset = va.vram_offset;
			entry->mem.vram_token = va.token;
			entry->mem.bar1_phys = va.bar1_phys;
			entry->mem.refcount = 1;

			/* Binding display memory to a context DMA object is a GSP-RM
			 * mechanism (nv_rs_modeset_gsp_register_mem only resolves on
			 * GSP-RM GPUs). Kepler is pre-GSP, so the registration always
			 * fails there and the ctx_ok gate below would refuse every
			 * allocation; Kepler scanout instead programs the physical
			 * VRAM offset directly (kms_kepler_b1_commit_head), so it must
			 * not be gated on a ctxdma handle it can never obtain. */
			if (dev->rm_disp_ready && dev->h_client != 0 &&
			    dev->caps.is_gsp_rm) {
				int slot_id = ida_alloc_range(&dev->fb_slot_ida, 1, 0xffff, GFP_KERNEL);
				u32 slot, h_mem, h_ctx;
				bool ctx_ok = false;
				bool ctx_freed = true;

				if (slot_id < 0) {
					nv_rs_modeset_vram_free(dev->gpu_id, va.token);
					kms_destroy_mem_entry_sync(entry);
					kfree(entry);
					return NULL;
				}
				slot = (u32)slot_id;
				h_mem = NV_KMS_H_FB_MEM_BASE + slot;
				h_ctx = NV_KMS_H_FB_CTX_BASE + slot;
				entry->fb_slot = slot;

				if (nv_rs_modeset_gsp_register_mem(
					    dev->gpu_id, dev->h_client, NV_KMS_H_DEVICE,
					    h_mem, 0x0040U, va.vram_offset, va.size,
					    va.pte_kind, 0) == 0) {
					entry->mem.rm_mem_handle = h_mem;
					ctx_ok = kms_bind_fb_ctxdma(dev, entry, h_mem, h_ctx,
								    &ctx_freed);
				}
				if (!ctx_ok && dev->caps.window_channel_class < 0xc97eU) {
					bool mem_freed = true;

					if (entry->mem.rm_mem_handle)
						mem_freed = kms_rm_free_confirmed(
							dev->h_client, NV_KMS_H_DEVICE,
							entry->mem.rm_mem_handle);
					if (!ctx_freed || !mem_freed) {
						kms_retain_mem_entry(dev, entry);
						return NULL;
					}
					ida_free(&dev->fb_slot_ida, slot);
					nv_rs_modeset_vram_free(dev->gpu_id, va.token);
					kms_destroy_mem_entry_sync(entry);
					kfree(entry);
					return NULL;
				}
			}

			mutex_lock(&nv_rs_kms_lock);
			if (dev->bar1_quiesced && entry->mem.is_vidmem &&
			    entry->mem.bar1_phys) {
				entry->mem.bar1_suspended = true;
				entry->mem.bar1_peer_suspended = true;
			}
			list_add_tail(&entry->link, &dev->mem_list);
			mutex_unlock(&nv_rs_kms_lock);
			return &entry->mem;
		}
	}

	entry->mem.pages = kvcalloc(page_count, sizeof(struct page *), GFP_KERNEL);
	if (!entry->mem.pages) {
		kms_destroy_mem_entry_sync(entry);
		kfree(entry);
		return NULL;
	}

#ifdef MAX_PAGE_ORDER
	if ((flags & NV_RS_KMS_ALLOC_FORCE_SYSMEM) &&
	    get_order(aligned_size) <= MAX_PAGE_ORDER) {
#else
	if ((flags & NV_RS_KMS_ALLOC_FORCE_SYSMEM) &&
	    get_order(aligned_size) < MAX_ORDER) {
#endif
		unsigned int order = get_order(aligned_size);
		struct page *base_page = alloc_pages(GFP_KERNEL | __GFP_ZERO | __GFP_NOWARN, order);

		if (base_page) {
			unsigned int total_pages = 1U << order;

			split_page(base_page, order);
			for (i = 0; i < page_count; i++)
				entry->mem.pages[i] = base_page + i;
			for (; i < total_pages; i++)
				__free_page(base_page + i);
		}
	}
	if (!entry->mem.pages[0]) {
		for (i = 0; i < page_count; i++) {
			entry->mem.pages[i] = alloc_page(GFP_KERNEL | __GFP_ZERO);
			if (!entry->mem.pages[i]) {
				entry->mem.page_count = i;
				kms_free_memory_entry(dev, entry);
				return NULL;
			}
		}
	}

	entry->mem.handle_id = (u64)atomic64_inc_return(&nv_rs_kms_handle_gen);
	entry->mem.size = aligned_size;
	entry->mem.page_count = page_count;
	entry->mem.block_linear = block_linear;
	entry->mem.compressible = 0;
	entry->mem.no_scanout = (flags & 1U) ? 1 : 0;
	entry->mem.refcount = 1;

	/* Preserve RM-exportable ownership (`0x00003d05`) on an active RM display client even
	 * when dynamic BAR1 fell back to system pages. For forced-sysmem pre-C9 scanout
	 * (fbdev=1), require a bound display ctxdma so commits never silently skip ISO0. */
	if (dev->rm_disp_ready && dev->h_client != 0) {
		(void)kms_attach_sysmem_rm_handle(dev, entry);
		if ((flags & NV_RS_KMS_ALLOC_FORCE_SYSMEM) && !entry->mem.no_scanout &&
		    dev->caps.window_channel_class < 0xc97eU &&
		    entry->mem.rm_ctxdma_handle == 0U) {
			kms_free_memory_entry(dev, entry);
			return NULL;
		}
	}

	mutex_lock(&nv_rs_kms_lock);
	list_add_tail(&entry->link, &dev->mem_list);
	mutex_unlock(&nv_rs_kms_lock);

	return &entry->mem;
}

static struct nv_rs_kms_memory *kms_import_memory(struct nv_rs_kms_device *dev,
						  u64 handle_id, u64 size)
{
	struct nv_rs_kms_mem_entry *entry;

	(void)size;
	if (!dev || handle_id == 0)
		return NULL;

	mutex_lock(&nv_rs_kms_lock);
	list_for_each_entry(entry, &dev->mem_list, link) {
		if (entry->exported && entry->export_token == handle_id) {
			entry->mem.refcount++;
			mutex_unlock(&nv_rs_kms_lock);
			return &entry->mem;
		}
	}
	mutex_unlock(&nv_rs_kms_lock);
	return NULL;
}

/* Exact 580.178.04 ImportMemory (`nv-modeset-kernel.o_binary`):
 * issues NV0000_CTRL_CMD_OS_UNIX_IMPORT_OBJECT_FROM_FD (0x00003d06, 20 bytes)
 * so the imported memory object owns a real RM handle in `dev->h_client` and can
 * later be re-exported via `0x00003d05` (`EXPORT_OBJECT_TO_FD`) or bound to display. */
static struct nv_rs_kms_memory *kms_import_memory_fd_ex(struct nv_rs_kms_device *dev,
							u32 fd, struct file *rm_filp, u64 size,
							u8 is_vidmem, bool map_bar1)
{
	struct nv_rs_kms_mem_entry *entry;
	u64 hid, aligned_size;
	u32 slot, h_mem, h_dev, type_rm, st;
	int slot_id;
	u8 p[20];

	if (!dev || !dev->h_client || size == 0)
		return NULL;

	aligned_size = PAGE_ALIGN(size);
	if (aligned_size == 0)
		return NULL;

	slot_id = ida_alloc_range(&dev->fb_slot_ida, 1, 0xffff, GFP_KERNEL);
	if (slot_id < 0)
		return NULL;

	hid = (u64)atomic64_inc_return(&nv_rs_kms_handle_gen);
	slot = (u32)slot_id;
	h_mem = NV_KMS_H_FB_MEM_BASE + slot;
	h_dev = NV_KMS_H_DEVICE;
	type_rm = 1U;

	if (rm_filp) {
		if (nv_rs_modeset_import_rm_file(dev->h_client, rm_filp, h_dev, &h_mem) != 0) {
			ida_free(&dev->fb_slot_ida, slot);
			return NULL;
		}
	} else {
		memset(p, 0, sizeof(p));
		memcpy(p + 0x00, &fd, 4);
		memcpy(p + 0x04, &type_rm, 4);
		memcpy(p + 0x08, &h_dev, 4);
		memcpy(p + 0x0c, &h_dev, 4);
		memcpy(p + 0x10, &h_mem, 4);
		st = kms_rm_control(dev->h_client, dev->h_client, 0x00003d06U, p, sizeof(p));
		if (st != 0) {
			ida_free(&dev->fb_slot_ida, slot);
			return NULL;
		}
	}

	entry = kzalloc(sizeof(*entry), GFP_KERNEL);
	if (!entry) {
		if (kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_mem))
			ida_free(&dev->fb_slot_ida, slot);
		return NULL;
	}
	kms_init_mem_entry_sync(entry);
	entry->fb_slot = slot;
	entry->mem.handle_id = hid;
	entry->mem.size = aligned_size;
	entry->mem.page_count = (u32)(aligned_size >> PAGE_SHIFT);
	entry->mem.is_vidmem = is_vidmem ? 1 : 0;
	entry->mem.rm_mem_handle = h_mem;
	entry->mem.refcount = 1;

	/* Resolve imported VRAM backing; defer NV01_CONTEXT_DMA allocation and
	 * display channel binding to kms_prepare_scanout() on FB creation. */
	{
		struct nv_rs_modeset_vram_alloc va;
		u64 bar1_cookie = 0;
		u64 revoke_epoch = READ_ONCE(dev->bar1_revoke_epoch);
		int q_rc;

		memset(&va, 0, sizeof(va));
		q_rc = nv_rs_modeset_query_rm_mem(dev->h_client, h_mem, &va);
		if (q_rc == 0) {
			/* RM's allocation size is authoritative: reject callers asking for a
			 * larger extent so GEM/BAR1 mmap cannot reach beyond the exported object. */
			if (va.size == 0 || aligned_size > va.size) {
				kms_destroy_mem_entry_sync(entry);
				kfree(entry);
				if (kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_mem))
					ida_free(&dev->fb_slot_ida, slot);
				return NULL;
			}
			if (va.bar1_phys == 0 && map_bar1) {
				u64 dyn_phys = 0;

				if (nv_rs_modeset_bar1_map(dev->gpu_id, va.vram_offset, va.size,
							   &dyn_phys, &bar1_cookie) == 0 &&
				    dyn_phys != 0 && bar1_cookie != 0) {
					va.bar1_phys = dyn_phys;
				} else {
					bar1_cookie = 0;
				}
			}
			entry->mem.is_vidmem = 1;
			entry->mem.vram_offset = va.vram_offset;
			entry->mem.bar1_phys = va.bar1_phys;
			entry->mem.bar1_cookie = bar1_cookie;
			entry->mem.block_linear = (va.pte_kind != 0) ? 1 : 0;
			entry->mem.size = va.size;
			entry->mem.page_count = (u32)(va.size >> PAGE_SHIFT);
			entry->scanout_vram_valid = 1;

			if (bar1_cookie) {
				mutex_lock(&nv_rs_kms_lock);
				if (dev->bar1_quiesced ||
				    kms_dev_removing_locked(dev) ||
				    dev->bar1_revoke_epoch != revoke_epoch) {
					entry->mem.bar1_revoked = true;
					entry->mem.bar1_zap_done = true;
					entry->mem.bar1_cookie = 0;
					entry->mem.bar1_phys = 0;
					mutex_unlock(&nv_rs_kms_lock);
					nv_rs_modeset_bar1_unmap(dev->gpu_id, bar1_cookie);
					kms_free_memory_entry(dev, entry);
					return NULL;
				}
				list_add_tail(&entry->link, &dev->mem_list);
				mutex_unlock(&nv_rs_kms_lock);
				return &entry->mem;
			}
		} else if (q_rc == -ENODEV) {
			struct page **sys_pages = NULL;
			u32 sys_page_count = 0;
			u64 sys_size = 0;
			u32 sys_cache = 0;
			u64 sys_pin_token = 0;
			int sys_rc = nv_rs_modeset_acquire_rm_sysmem_pages_v2(
				dev->h_client, h_mem, &sys_pages, &sys_page_count,
				&sys_size, &sys_cache, &sys_pin_token);

			if (sys_rc == 0) {
				if (sys_size == 0 || aligned_size > sys_size) {
					u32 i;

					for (i = 0; i < sys_page_count; i++) {
						if (sys_pages[i])
							put_page(sys_pages[i]);
					}
					kvfree(sys_pages);
					nv_rs_rmapi_os_release_kms_pages(sys_pin_token);
					kms_destroy_mem_entry_sync(entry);
					kfree(entry);
					if (kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_mem))
						ida_free(&dev->fb_slot_ida, slot);
					return NULL;
				}
				entry->mem.is_vidmem = 0;
				entry->mem.pages = sys_pages;
				entry->mem.page_count = sys_page_count;
				entry->mem.size = sys_size;
				entry->mem.cpu_cache = sys_cache;
				entry->mem.sysmem_pin_token = sys_pin_token;
			} else if (sys_rc == -ENOMEM || sys_rc == -EBUSY) {
				kms_destroy_mem_entry_sync(entry);
				kfree(entry);
				if (kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_mem))
					ida_free(&dev->fb_slot_ida, slot);
				return NULL;
			} else {
				entry->mem.is_vidmem = 0;
			}
		}
	}

	mutex_lock(&nv_rs_kms_lock);
	if (dev->bar1_quiesced && entry->mem.is_vidmem && entry->mem.bar1_phys) {
		entry->mem.bar1_suspended = true;
		entry->mem.bar1_peer_suspended = true;
	}
	list_add_tail(&entry->link, &dev->mem_list);
	mutex_unlock(&nv_rs_kms_lock);
	return &entry->mem;
}

static struct nv_rs_kms_memory *kms_import_memory_fd(struct nv_rs_kms_device *dev,
						     u32 fd, u64 size, u8 is_vidmem)
{
	return kms_import_memory_fd_ex(dev, fd, NULL, size, is_vidmem, true);
}

static int kms_export_memory(struct nv_rs_kms_device *dev,
			     struct nv_rs_kms_memory *mem, u64 *out_handle_id)
{
	struct nv_rs_kms_mem_entry *entry, *target = NULL;
	u64 token;

	if (!dev || !mem || !out_handle_id)
		return -EINVAL;

	mutex_lock(&nv_rs_kms_lock);
	list_for_each_entry(entry, &dev->mem_list, link) {
		if (&entry->mem == mem) {
			target = entry;
			break;
		}
	}
	if (!target) {
		mutex_unlock(&nv_rs_kms_lock);
		return -ENOENT;
	}
	if (!target->exported) {
		for (;;) {
			bool collision = false;

			token = get_random_u64();
			if (token == 0)
				continue;
			list_for_each_entry(entry, &dev->mem_list, link) {
				if (entry->exported && entry->export_token == token) {
					collision = true;
					break;
				}
			}
			if (!collision)
				break;
		}
		target->export_token = token;
		target->exported = true;
	}
	*out_handle_id = target->export_token;
	mutex_unlock(&nv_rs_kms_lock);
	return 0;
}

/* Exact 580.178.04 ExportMemory (`nv-modeset-kernel.o_binary`):
 * issues NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECT_TO_FD (0x00003d05, 24 bytes). */
static int kms_export_memory_fd(struct nv_rs_kms_device *dev,
				struct nv_rs_kms_memory *mem, u32 fd)
{
	u8 p[24];
	u32 type_rm = 1U;
	u32 h_dev = NV_KMS_H_DEVICE;
	u32 st;

	if (!dev || !mem)
		return -EINVAL;
	if (!dev->h_client)
		return 0; /* Synthetic/guest mode without RM client. */
	if (!mem->rm_mem_handle)
		return -EINVAL; /* CPU-backed buffer has no RM memory handle to export via 0x3d05. */
	memset(p, 0, sizeof(p));
	memcpy(p + 0x00, &type_rm, 4);
	memcpy(p + 0x04, &h_dev, 4);
	memcpy(p + 0x08, &h_dev, 4);
	memcpy(p + 0x0c, &mem->rm_mem_handle, 4);
	memcpy(p + 0x10, &fd, 4);
	st = kms_rm_control(dev->h_client, dev->h_client, 0x00003d05U, p, sizeof(p));
	return (st == 0) ? 0 : -EINVAL;
}

/* Exact 580.178.04 GetSystemMemoryHandleFromSgt + ExportMemory + FreeMemory
 * (`nvkms-kapi.c:1939-2013`, `nvidia-drm-gem-dma-buf.c:168-249`):
 * wraps `sgt` in a temporary RM 0x0071 handle, binds it to RM export FD `fd`
 * via 0x00003d05, and frees the temporary handle (the export FD pin keeps the
 * DMA-BUF attachment alive until the FD and all imported RM handles close).
 * Always consumes `(release_priv, release_owner)` on both success and error. */
static int kms_export_dmabuf_sgt_fd(struct nv_rs_kms_device *dev,
				    const struct sg_table *sgt, u64 size, u32 fd,
				    void (*release_fn)(void *),
				    void *release_priv,
				    struct module *release_owner)
{
	u8 p[24];
	u32 slot = 0, h_tmp, type_rm = 1U, h_dev = NV_KMS_H_DEVICE, st;
	int slot_id, ret;

	if (!dev || !dev->h_client || !sgt || size == 0 || (size & (PAGE_SIZE - 1))) {
		ret = -EINVAL;
		goto err_release;
	}

	slot_id = ida_alloc_range(&dev->fb_slot_ida, 1, 0xffff, GFP_KERNEL);
	if (slot_id < 0) {
		ret = slot_id;
		goto err_release;
	}
	slot = (u32)slot_id;
	h_tmp = NV_KMS_H_FB_MEM_BASE + slot;

	ret = nv_rs_rmapi_register_external_sgt(dev->h_client, NV_KMS_H_DEVICE,
						h_tmp, dev->gpu_id, sgt, size,
						release_fn, release_priv,
						release_owner);
	if (ret != 0)
		goto err_release;

	/* Ownership of `(release_priv, release_owner)` is now held by `h_tmp`. */
	memset(p, 0, sizeof(p));
	memcpy(p + 0x00, &type_rm, 4);
	memcpy(p + 0x04, &h_dev, 4);
	memcpy(p + 0x08, &h_dev, 4);
	memcpy(p + 0x0c, &h_tmp, 4);
	memcpy(p + 0x10, &fd, 4);
	st = kms_rm_control(dev->h_client, dev->h_client, 0x00003d05U, p, sizeof(p));

	/* Always drop the temporary handle to avoid circular refcounting:
	 * on success, the export FD holds the pin; on failure, freeing `h_tmp`
	 * releases the backing and schedules `release_fn(release_priv)`. */
	if (kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_tmp))
		ida_free(&dev->fb_slot_ida, slot);
	return (st == 0) ? 0 : -EINVAL;

err_release:
	if (slot != 0)
		ida_free(&dev->fb_slot_ida, slot);
	if (release_fn)
		release_fn(release_priv);
	if (release_owner)
		module_put(release_owner);
	return ret;
}

/* Lazy scanout ContextDma allocation & channel binding (matches ogkm-620.73.04
 * nvkms-kapi.c:1677-1804): offscreen Vulkan/DMA-BUF imports never consume
 * MODESET_CTXS or display channel bindings unless promoted to a DRM FB. */
static int kms_prepare_scanout(struct nv_rs_kms_device *dev,
			       struct nv_rs_kms_memory *mem)
{
	struct nv_rs_kms_mem_entry *entry;
	u32 h_ctx;

	if (!dev || !mem)
		return -EINVAL;
	if (smp_load_acquire(&mem->rm_ctxdma_handle) != 0U)
		return 0;
	/* ContextDma binding is a GSP-RM scanout mechanism. Pre-GSP devices
	 * (Kepler etc.) program the physical VRAM offset directly in their
	 * display channel commit, so there is no RM handle/ctxdma to bind. */
	if (!dev->rm_disp_ready || !dev->caps.is_gsp_rm ||
	    dev->caps.window_channel_class >= 0xc97eU || !mem->is_vidmem)
		return 0;

	/* Lock order: scanout_bind_lock -> nv_rs_rm_api_lock -> nv_rs_rmapi_lock
	 * (never hold nv_rs_kms_lock across GSP/RM calls). */
	mutex_lock(&dev->scanout_bind_lock);
	if (READ_ONCE(mem->rm_ctxdma_handle) != 0U) {
		mutex_unlock(&dev->scanout_bind_lock);
		return 0;
	}

	entry = container_of(mem, struct nv_rs_kms_mem_entry, mem);
	if (!entry->scanout_vram_valid || !mem->rm_mem_handle ||
	    !entry->fb_slot || !mem->size) {
		mutex_unlock(&dev->scanout_bind_lock);
		return -EINVAL;
	}

	/* If a previous failed bind left context cleanup unconfirmed, confirm the
	 * old handle is absent before allocating the same handle again. */
	if (entry->unconfirmed_ctxdma_handle) {
		if (!kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE,
					   entry->unconfirmed_ctxdma_handle)) {
			mutex_unlock(&dev->scanout_bind_lock);
			return -ENOMEM;
		}
		entry->unconfirmed_ctxdma_handle = 0;
	}

	h_ctx = NV_KMS_H_FB_CTX_BASE + entry->fb_slot;
	if (nv_rs_modeset_gsp_alloc_ctxdma(dev->gpu_id, dev->h_client,
					   NV_KMS_H_DEVICE, NV_KMS_H_SUBDEVICE,
					   h_ctx, mem->rm_mem_handle, 0, 0,
					   mem->size - 1) != 0) {
		mutex_unlock(&dev->scanout_bind_lock);
		return -ENOMEM;
	}

	if (dev->hw_channels_ready) {
		bool bind_ok = true;
		u32 h;

		if (nv_rs_modeset_gsp_bind_ctxdma(dev->gpu_id, dev->h_client,
						  NV_KMS_H_CORE_CH, h_ctx) != 0)
			bind_ok = false;
		for (h = 0; h < NV_RS_KMS_MAX_HEADS && bind_ok; h++) {
			if (dev->win_ready[h] &&
			    nv_rs_modeset_gsp_bind_ctxdma(dev->gpu_id,
							  dev->h_client,
							  NV_KMS_H_WIN_CH_BASE + h,
							  h_ctx) != 0)
				bind_ok = false;
		}
		if (!bind_ok) {
			if (!kms_rm_free_confirmed(dev->h_client, NV_KMS_H_DEVICE, h_ctx))
				entry->unconfirmed_ctxdma_handle = h_ctx;
			mutex_unlock(&dev->scanout_bind_lock);
			return -ENOMEM;
		}
	}

	entry->unconfirmed_ctxdma_handle = 0;
	smp_store_release(&mem->rm_ctxdma_handle, h_ctx);
	mutex_unlock(&dev->scanout_bind_lock);
	return 0;
}

static void kms_free_memory(struct nv_rs_kms_device *dev,
			    struct nv_rs_kms_memory *mem)
{
	struct nv_rs_kms_mem_entry *entry;
	bool disowned;

	if (!mem)
		return;

	entry = container_of(mem, struct nv_rs_kms_mem_entry, mem);
	mutex_lock(&nv_rs_kms_lock);
	disowned = entry->disowned;
	/* only a disowned entry is freed without its device */
	if (!dev && !disowned) {
		mutex_unlock(&nv_rs_kms_lock);
		return;
	}
	if (entry->mem.refcount > 1) {
		entry->mem.refcount--;
		mutex_unlock(&nv_rs_kms_lock);
		return;
	}
	/* a disowned entry with an unconfirmed DMA mapping is linked on the RM side's list, which it leaves there */
	if (!entry->dma_unconfirmed) {
		if (!disowned)
			kms_bar1_restore_cursor_del_locked(dev, entry);
		list_del_init(&entry->link);
	}
	mutex_unlock(&nv_rs_kms_lock);
	kms_free_memory_entry(disowned ? NULL : dev, entry);
}

/*
 * The GPU goes while the DRM side still holds `mem`: a PRIME importer or a kernel vmap may still use a system-memory
 * object's pages and kernel mapping, which have to stay valid until that consumer lets go (stock nvidia-drm keeps a
 * GEM object's pages until the object's final release, nvidia-drm-gem-nvkms-memory.c:39-76). The entry leaves the
 * device's list, so the device's final close does not free it, and its RM handles are freed now, while the device's
 * client is still there (the display is shut down, so nothing scans out of them). The page retention stays with the
 * entry and keeps the RM allocation's pages until kms_free_memory(NULL, mem) frees the host backing (pages, kernel
 * mapping, page retention, and a scanout DMA mapping, which holds its own device reference). A handle whose free is
 * not confirmed is left to the client's free, and its framebuffer slot to the device's slot table. A scanout DMA
 * mapping behind such a handle goes on the device's retained-memory list as well (dma_unconfirmed): it is unmapped
 * once both the client's free is confirmed and the consumer has let go, whichever comes last. Video memory has no
 * host backing, but a Kepler buffer whose display stop is unconfirmed stays on the module retention list with its
 * VRAM token. Called under no nv_rs lock.
 */
static void kms_disown_memory(struct nv_rs_kms_device *dev,
			      struct nv_rs_kms_memory *mem)
{
	struct nv_rs_kms_mem_entry *entry;

	if (!dev || !mem)
		return;
	entry = container_of(mem, struct nv_rs_kms_mem_entry, mem);
	if (mem->is_vidmem) {
		mutex_lock(&nv_rs_kms_lock);
		if (!entry->disowned) {
			list_del_init(&entry->link);
			entry->disowned = true;
		}
		if (entry->mem.refcount > 1) {
			entry->mem.refcount--;
			mutex_unlock(&nv_rs_kms_lock);
			return;
		}
		mutex_unlock(&nv_rs_kms_lock);
		/* The GPU is going while its display channels may still fetch this
		 * VRAM. Retain only entries with an unresolved hardware reference;
		 * the confirmed-close path releases them. */
		if (kms_kepler_mem_may_retain(dev, entry)) {
			kms_retain_vidmem_entry(dev, entry);
			return;
		}
		kms_free_memory_entry(dev, entry);
		return;
	}
	mutex_lock(&nv_rs_kms_lock);
	if (!entry->disowned) {
		kms_bar1_restore_cursor_del_locked(dev, entry);
		list_del_init(&entry->link);
		entry->disowned = true;
		if (!kms_release_entry_rm_handles(dev, entry, false)) {
			/* left to the device's RM client free at its final close */
			if (entry->sysmem_dma_sgt) {
				unsigned long flags;

				spin_lock_irqsave(&nv_rs_kms_disowned_lock, flags);
				entry->dma_unconfirmed = true;
				entry->rm_pending = true;
				entry->consumer_held = true;
				spin_unlock_irqrestore(&nv_rs_kms_disowned_lock, flags);
				kms_retain_mem_entry(dev, entry);
			}
			entry->mem.rm_ctxdma_handle = 0;
			entry->unconfirmed_ctxdma_handle = 0;
			entry->mem.rm_mem_handle = 0;
			entry->fb_slot = 0;
		}
	}
	mutex_unlock(&nv_rs_kms_lock);
}

/* ---- NvDisplay Core / Window / CursorImm hardware pushbuffer commit (REA 580.178.04) ---- */

/* Polls BAR0 GET (ch_ctrl + 0x04) to ensure `need_bytes` of pushbuffer space
 * are free ahead of `*put` (clean-room equivalent of `nvEvoMakeRoom`).
 * Returns false if hardware GET did not advance within the timeout window. */
static bool nvdisp_pb_make_room(void __iomem *ch_ctrl,
				struct nv_rs_modeset_dma_buf *pb,
				u32 *put, u32 need_bytes)
{
	u32 *ring = (u32 *)pb->cpu_va;
	u32 tries;
	bool ready = false;

	if (!ring || !ch_ctrl)
		return false;
	if (*put + need_bytes + 4U > NVDISP_PB_PUT_LIMIT) {
		/* Wait until GPU GET has crossed any prior wrap (get <= *put) AND cleared
		 * [0 .. need_bytes + 16] before writing JUMP_0 or mutating *put. */
		for (tries = 0; tries < 4000; tries++) {
			u32 get = readl(ch_ctrl + 0x004U);

			if (get != 0xffffffffU && get <= *put && get > need_bytes + 16U) {
				ready = true;
				break;
			}
			udelay(5);
		}
		if (!ready) {
			pr_info_ratelimited("nvidia_rs_modeset: pb wrap timeout put=%u need=%u get=0x%08x\n",
					    *put, need_bytes,
					    readl(ch_ctrl + 0x004U));
			return false;
		}
		WRITE_ONCE(ring[*put >> 2], NVDISP_PB_JUMP_0);
		*put = 0;
		/* Commit the wrap to hardware immediately.  Otherwise the stale PUT
		 * keeps GET reading the old lap past the new software PUT (GET=0x138
		 * vs PUT=240) and the next flip starves in make_room.  Mirrors
		 * nouveau nv50_dmac_wind() -> nv50_dmac_kick(PUT=0). */
		nvdisp_pb_kickoff(ch_ctrl, 0);
		return true;
	}
	ready = false;
	for (tries = 0; tries < 4000; tries++) {
		u32 get = readl(ch_ctrl + 0x004U);

		if (get != 0xffffffffU) {
			/* Free space ahead of put: (RING_BYTES - put + get) % RING_BYTES.
			 * Must cover need_bytes + 16 (header/overhead). */
			int free_space = (NVDISP_PB_RING_BYTES - *put + get) %
					 NVDISP_PB_RING_BYTES;

			if ((get <= *put) || (free_space >= (int)need_bytes + 16)) {
				ready = true;
				break;
			}
		}
		udelay(5);
	}
	if (!ready)
		pr_info_ratelimited("nvidia_rs_modeset: pb make_room timeout put=%u need=%u get=0x%08x\n",
				    *put, need_bytes,
				    readl(ch_ctrl + 0x004U));
	return ready;
}

/* Incrementing multi-data-word packet (cl507c opcode 0, METHOD_COUNT = n).
 * Header: (n << 18) | (method_byte_off & 0xfffc).  Followed by n data words
 * written to consecutive method addresses starting at method_byte_off.
 * Used by the 470 cursor sequence for the 4-data-word 0x484 packet
 * (offsets[0..1] + ctxdmas[0..1]).  nvdisp_pb_push1() is the 1-data-word
 * instance.  Caller must have reserved 4 + n*4 bytes via
 * nvdisp_pb_make_room. */
static inline void nvdisp_pb_push_n(struct nv_rs_modeset_dma_buf *pb, u32 *put,
				    u32 method_byte_off, const u32 *data, u32 count)
{
	u32 *ring = (u32 *)pb->cpu_va;
	u32 i;

	if (!ring || count == 0U)
		return;
	if (*put + 4U + count * 4U > NVDISP_PB_PUT_LIMIT) {
		WRITE_ONCE(ring[*put >> 2], NVDISP_PB_JUMP_0);
		*put = 0;
	}
	WRITE_ONCE(ring[*put >> 2], (count << 18) | (method_byte_off & 0xfffcU));
	*put += 4U;
	for (i = 0; i < count; i++) {
		WRITE_ONCE(ring[*put >> 2], data[i]);
		*put += 4U;
	}
}

static inline void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put,
				   u32 method_byte_off, u32 data)
{
	nvdisp_pb_push_n(pb, put, method_byte_off, &data, 1U);
}

static inline void nvdisp_pb_kickoff(void __iomem *ch_ctrl, u32 put_byte_off)
{
	/* Flush DMA-coherent pushbuffer writes before ringing BAR0 PUT (byte offset). */
	wmb();
	writel(put_byte_off, ch_ctrl);
}

/* Decode the gf119 EVO channel fault type (nv50_disp_intr_error_type,
 * REA §B9.1). stat bits 12:14 carry the type, bits 0:11 the method number. */
static const char *kep_b1_err_type_str(u32 type)
{
	switch (type) {
	case 0U: return "NONE";
	case 1U: return "PUSHBUFFER_ERR";
	case 2U: return "TRAP";
	case 3U: return "RESERVED_METHOD";
	case 4U: return "INVALID_ARG";
	case 5U: return "INVALID_STATE";
	case 7U: return "UNRESOLVABLE_HANDLE";
	default: return "RESERVED";
	}
}

/* Full per-channel fault/state fingerprint for the Kepler B1 path. Dumps the
 * 0x6101f0+chid*12 error block (stat/data/code, decoded), the 0x61009c error
 * latch, the display interrupt status, and the channel control/push/user
 * registers, so a channel that never consumes can be classified as a push
 * fetch fault (PUSHBUFFER_ERR), a handle resolution fault (UNRESOLVABLE_HANDLE),
 * a method fault (RESERVED_METHOD/INVALID_*) or a silently-stopped sequencer. */
static void kep_b1_dump_chan(struct nv_rs_kms_device *dev, u32 ctrl,
			     const char *site)
{
	void __iomem *ctrl_reg = dev->kep_bar0 + NV_KEP_CH_CTRL + ctrl * 0x10U;
	void __iomem *user = dev->kep_bar0 + NV_KEP_CH_USER + ctrl * 0x1000U;
	u32 stat = readl(dev->kep_bar0 + NV_KEP_ERR_STAT(ctrl));
	u32 type = (stat & 0x00007000U) >> 12;
	u32 mthd = stat & 0x00000ffcU;

	pr_warn("nvidia_rs_modeset: Kepler B1 %s: ch%u stat %#x [%s] mthd %#x data %#x code %#x "
		"errintr %#x intr %#x uev %#x sup %#x\n",
		site, ctrl, stat, kep_b1_err_type_str(type), mthd,
		readl(dev->kep_bar0 + NV_KEP_ERR_DATA(ctrl)),
		readl(dev->kep_bar0 + NV_KEP_ERR_CODE(ctrl)),
		readl(dev->kep_bar0 + NV_KEP_ERR_INTR),
		readl(dev->kep_bar0 + NV_KEP_INTR_STATUS),
		readl(dev->kep_bar0 + NV_KEP_UEVENT_STATUS),
		readl(dev->kep_bar0 + NV_KEP_SUPER_INTR));
	pr_warn("nvidia_rs_modeset: Kepler B1 %s: ch%u ctl %#x push %#x pct1 %#x pct2 %#x "
		"put %#x get %#x\n",
		site, ctrl,
		readl(ctrl_reg),
		readl(dev->kep_bar0 + NV_KEP_CH_PUSH(ctrl)),
		readl(dev->kep_bar0 + NV_KEP_CH_PUSH_CTL(ctrl)),
		readl(dev->kep_bar0 + NV_KEP_CH_PUSH_CTL2(ctrl)),
		readl(user), readl(user + 4U));
}

/* Per-site -EBUSY fingerprint for the Kepler B1 commit path. Run 6 logged two
 * bare (-16) lines and the failing stage could only be inferred from timings
 * (sor_up ~ms, make_room ~20 ms, wait_idle ~100 ms per attempt). Dumps the
 * channel control word, the user-window PUT/GET and the pushbuffer word GET
 * points at, so a stall on the UPDATE interlock (GET advanced, next word
 * 0x...0080) is distinguishable from a channel that never consumes (GET
 * pinned at the pre-kick value). */
static void kep_b1_busy_warn(struct nv_rs_kms_device *dev, u32 ctrl,
			     const char *site,
			     struct nv_rs_modeset_dma_buf *pb, u32 put)
{
	void __iomem *user = dev->kep_bar0 + NV_KEP_CH_USER + ctrl * 0x1000U;
	const u32 *ring = (const u32 *)pb->cpu_va;
	u32 get = readl(user + 4U);
	u32 word = (ring && get < put) ? ring[get >> 2] : 0U;
	u32 i;

	kep_b1_dump_chan(dev, ctrl, site);
	pr_warn("nvidia_rs_modeset: Kepler B1 %s: ch%u ctl %#x put %#x get %#x next %#x\n",
		site, ctrl,
		readl(dev->kep_bar0 + NV_KEP_CH_CTRL + ctrl * 0x10U),
		put, get, word);

	/* Words still queued from GET (header + data), so the exact method that
	 * pinned the channel is readable from the log without a second dump. */
	if (!ring || get >= put)
		return;
	pr_warn("nvidia_rs_modeset: Kepler B1 %s: ch%u queue from get %#x:\n",
		site, ctrl, get);
	for (i = 0; i < 12U && (get + i * 4U) < put; i++)
		pr_warn("nvidia_rs_modeset:   [%05x] %08x\n",
			get + i * 4U, ring[(get >> 2) + i]);
}

/* Read the head0 raster position as a (v,h) pair in one latching sequence:
 * 0x616340 latches 0x616344, so read them in that order. */
static void kep_rgpos_snapshot(struct nv_rs_kms_device *dev, u32 *v, u32 *h)
{
	*v = readl(dev->kep_bar0 + NV_KEP_RGPOS_V(0)) & 0xffffU;
	*h = readl(dev->kep_bar0 + NV_KEP_RGPOS_H(0)) & 0xffffU;
}

/* kep_go battery step: name the lever, sample the raster position over ~10 ms
 * and log the resulting state of every register the battery can touch, so the
 * verdict for each candidate stands on its own line in the log. */
static bool kep_lever_probe(struct nv_rs_kms_device *dev, const char *tag)
{
	u32 v1, h1, v2, h2;

	kep_rgpos_snapshot(dev, &v1, &h1);
	usleep_range(20000, 21000);
	kep_rgpos_snapshot(dev, &v2, &h2);
	pr_info("nvidia_rs_modeset: Kepler B1 lever %s: rgpos v %u->%u h %u->%u [%s] sor pwr %#x dpctl %#x head dp %#x head310 %#x seq %#x/%#x ch %#x sup %#x/%#x\n",
		tag, v1, v2, h1, h2,
		(v1 != v2 || h1 != h2) ? "RUNNING" : "FROZEN",
		readl(dev->kep_bar0 + NV_KEP_SOR_POWER(dev->kep_sor)),
		readl(dev->kep_bar0 + NV_KEP_SOR_DPCTRL(dev->kep_sor)),
		readl(dev->kep_bar0 + NV_KEP_HEAD_DPCTRL(dev->kep_sor_head)),
		readl(dev->kep_bar0 + NV_KEP_HEAD_STATE(dev->kep_sor_head)),
		readl(dev->kep_bar0 + NV_KEP_SOR_POWER2(dev->kep_sor)),
		readl(dev->kep_bar0 + NV_KEP_SOR_LANE_TRIG(dev->kep_sor)),
		readl(dev->kep_bar0 + NV_KEP_CH_CTRL),
		readl(dev->kep_bar0 + NV_KEP_SUPER_INTR),
		readl(dev->kep_bar0 + NV_KEP_SUP_TAIL));
	return v1 != v2 || h1 != h2;
}

/* Run-48 battery guard: run-42 proved a wholesale SOR-bank write can power the
 * whole SOR2 block down (0x61d000.. reads back 0), so after each new lever the
 * canary word and every status word the levers target are logged, and a dead
 * block aborts the rest of the battery instead of piling writes onto it. */
static bool kep_lever_canary(struct nv_rs_kms_device *dev, const char *tag)
{
	u32 win = readl(dev->kep_bar0 + NV_KEP_SOR_CTRL(dev->kep_sor));

	pr_info("nvidia_rs_modeset: Kepler B1 lever %s: win %#x d010 %#x d0e4 %#x h604 %#x sup %#x/%#x/%#x\n",
		tag, win,
		readl(dev->kep_bar0 + NV_KEP_SOR_W(dev->kep_sor, 0x10U)),
		readl(dev->kep_bar0 + NV_KEP_SOR_W(dev->kep_sor, 0xe4U)),
		readl(dev->kep_bar0 + NV_KEP_HEAD_DPCTRL(dev->kep_sor_head) + 4U),
		readl(dev->kep_bar0 + NV_KEP_SUP_619008),
		readl(dev->kep_bar0 + NV_KEP_SUP_61943C),
		readl(dev->kep_bar0 + NV_KEP_SUP_619500));
	return win != 0U;
}

/* kep_go: write one candidate per bit, cheapest first, and probe the raster
 * after each. Every candidate is a word the bound-healthy baseline holds and
 * the B1 commit leaves different, so the battery turns "which write is the
 * gate" into a single boot's log instead of one hypothesis per run. Lever
 * order is deliberate: 256 clears the core channel's pending bit and therefore
 * ends the ability to run more pushbuffer work, so it is last.
 *
 * The SOR candidates are the exact residue of the VBIOS OffInt2 IED script for
 * this panel's output (OUTP idx 14 = eDP on OR2): the script's two writes are
 * 0x61c00c = (x & ~1) | 1 and 0x61c014 = (x & ~0x00c00000) | 0x00c00000, and
 * the bound-healthy baseline has neither bit, so an OffInt2 ran during the
 * unbind and B1 never ran the matching OnInt2/OnInt3 pair (super 2.2/3.0). */
static void kep_b1_levers(struct nv_rs_kms_device *dev, u32 head)
{
	u32 sor = dev->kep_sor;
	u32 i;

	if (!kep_go)
		return;

	pr_info("nvidia_rs_modeset: Kepler B1 levers: start mask %#x sor%u head%u\n",
		kep_go, sor, head);
	kep_lever_probe(dev, "baseline");
	if (kep_go & 0x1e00U)
		kep_lever_canary(dev, "baseline");

	if (kep_go & 8U) {
		/* nv50_sor_power(normal, pu, data, vsync, hsync): bit 31 is the
		 * "sequence busy" bit, bit 0 the normal-power request. */
		void __iomem *pwr = dev->kep_bar0 + NV_KEP_SOR_POWER(sor);

		writel(readl(pwr) | 0x80000001U, pwr);
		kep_bit_clear_wait(pwr, 0x80000000U);
		kep_bit_clear_wait(dev->kep_bar0 + NV_KEP_SOR_POWER2(sor),
				   0x10000000U);
		kep_lever_probe(dev, "sor-power-cycle");
	}
	if (kep_go & 1U) {
		/* Undo the OffInt2 residue across the SOR2 window: the power-down
		 * bits the IED script set and the bound-healthy baseline lacks. */
		static const u32 clear_at[] = { 0x00000004U, 0x0000000cU,
						0x00000014U, 0x00000030U,
						0x00000034U };
		static const u32 clear_mask[] = { 0x10000000U, 0x00000001U,
						  0x00c00000U, 0x00080000U,
						  0x00110000U };

		for (i = 0; i < ARRAY_SIZE(clear_at); i++) {
			void __iomem *r = dev->kep_bar0 + NV_KEP_SOR_CTRL(sor) +
					  clear_at[i];

			writel(readl(r) & ~clear_mask[i], r);
		}
		writel(readl(dev->kep_bar0 + NV_KEP_SOR_CTRL(sor) + 0x08U) |
		       0x00000600U,
		       dev->kep_bar0 + NV_KEP_SOR_CTRL(sor) + 0x08U);
		kep_lever_probe(dev, "sor-offint2-clear");
	}
	if (kep_go & 2U) {
		void __iomem *r = dev->kep_bar0 + NV_KEP_SOR_DPCTRL(sor);

		writel(readl(r) | 0x00000001U, r);
		kep_lever_probe(dev, "sor-dp-link");
	}
	if (kep_go & 4U) {
		void __iomem *r = dev->kep_bar0 + NV_KEP_HEAD_DPCTRL(head);

		writel(readl(r) | 0x00000001U, r);
		kep_lever_probe(dev, "head-dp-ctrl");
	}
	if (kep_go & 128U) {
		/* The eDP OnInt2 script's COPY_NV_REG: bits 2..8 of the SOR DP
		 * control are mirrored into the head's 0x616600 (mask 0x1fc). */
		void __iomem *h = dev->kep_bar0 + NV_KEP_HEAD_DPCTRL(head);
		void __iomem *s = dev->kep_bar0 + NV_KEP_SOR_DPCTRL(sor);

		writel((readl(h) & ~0x000001fcU) | (readl(s) & 0x000001fcU), h);
		kep_lever_probe(dev, "ied-onint2-copy");
	}
	if (kep_go & 64U) {
		/* Core-channel present/semaphore control: the bound-healthy core
		 * window holds SET_PRESENT_CONTROL 0x80000000 and
		 * SET_SEMAPHORE_CONTROL 0xf0000000 where B1 holds nothing. */
		writel(0x80000000U, dev->kep_bar0 + NV_KEP_CORE_HEAD_BASE(0) + 0x84U);
		writel(0xf0000000U, dev->kep_bar0 + NV_KEP_CORE_HEAD_BASE(0) + 0x88U);
		kep_lever_probe(dev, "core-present");
	}
	if (kep_go & 32U) {
		if (kep_sor_restore_regs(dev) != 0 ||
		    kep_sor_restore_link(dev) != 0) {
			pr_warn("nvidia_rs_modeset: Kepler B1 levers: sor-anchors restore failed\n");
			return;
		}
		kep_lever_probe(dev, "sor-anchors");
	}
	if (kep_go & 16U) {
		for (i = 0; i < 10U; i++) {
			kep_super_service(dev);
			usleep_range(10000, 11000);
		}
		kep_lever_probe(dev, "super-rerun");
	}
	/* Run-48: the four untested candidates the full-window diff localised
	 * (run-47 passes vs tmp/healthy-full: 142 stable words, ~120 of them
	 * unused-SOR0/1/3 state). Each is a word the bound-healthy window holds
	 * and the B1 commit leaves different. The values are head0/SOR2-recorded
	 * data; B1 drives head0 on this board, so the head parameter is the only
	 * indirection. */
	if (kep_go & 512U) {
		writel(0x03000000U, dev->kep_bar0 + NV_KEP_SUP_61943C);
		if (!kep_lever_canary(dev, "sup-61943c"))
			return;
	}
	if (kep_go & 1024U) {
		writel(0x80005500U, dev->kep_bar0 + NV_KEP_SOR_W(sor, 0xe4U));
		if (!kep_lever_canary(dev, "sor-d0e4"))
			return;
	}
	if (kep_go & 2048U) {
		/* 470 _nv016989rm reads 0x616604+head*0x800 through 0x1e0ff: the
		 * head-side DP window the super-2-2 mirror feeds. */
		writel(0x0000002aU, dev->kep_bar0 + NV_KEP_HEAD_W(head, 0x3d0U));
		writel(0x80002300U, dev->kep_bar0 + NV_KEP_HEAD_W(head, 0x538U));
		writel(0x00780000U,
		       dev->kep_bar0 + NV_KEP_HEAD_DPCTRL(head) + 4U);
		if (!kep_lever_canary(dev, "head0-sideband"))
			return;
	}
	if (kep_go & 4096U) {
		writel(0x0000000dU, dev->kep_bar0 + NV_KEP_SUP_619008);
		writel(0x000000e8U, dev->kep_bar0 + NV_KEP_SUP_619500);
		if (!kep_lever_canary(dev, "sup-619008-500"))
			return;
	}
	if (kep_go & 256U) {
		writel(0U, dev->kep_bar0 + NV_KEP_CH_CTRL);
		kep_lever_probe(dev, "ch-pending");
	}
}

/* D2: sample a head's raster position twice ~5 ms apart. rgpos reads vertical
 * first (0x616340), which latches the horizontal line in 0x616344, exactly as
 * nv50_head_rgpos does. If either counter moved, the head's timing generator
 * is running and vsync will fire, so an interlocked UPDATE's apply can latch;
 * if both are frozen the timing generator never started and the apply waits
 * forever. */
static void kep_rgpos_probe(struct nv_rs_kms_device *dev, const char *tag)
{
	u32 v1, h1, v2, h2;

	kep_rgpos_snapshot(dev, &v1, &h1);
	usleep_range(5000, 6000);
	kep_rgpos_snapshot(dev, &v2, &h2);
	pr_info("nvidia_rs_modeset: Kepler B1 %s: rgpos head0 v %u->%u h %u->%u [%s]\n",
		tag, v1, v2, h1, h2,
		(v1 != v2 || h1 != h2) ? "RUNNING" : "FROZEN");

	/* Run-13 context snapshot at the same instant: INTR_1, the steal
	 * handshake, the VPLL0 window and the selected SOR power/drive, so a
	 * FROZEN verdict carries the clock/link state that could explain it. */
	pr_info("nvidia_rs_modeset: Kepler B1 %s: intr1 %#x steal %#x vpll0 %#x/%#x/%#x/%#x sor%u pwr %#x/%#x drv %#x/%#x\n",
		tag,
		readl(dev->kep_bar0 + NV_KEP_INTR_1),
		readl(dev->kep_bar0 + NV_KEP_STEAL_HANDSHAKE),
		readl(dev->kep_bar0 + NV_KEP_VPLL(0)),
		readl(dev->kep_bar0 + NV_KEP_VPLL(0) + 0x04U),
		readl(dev->kep_bar0 + NV_KEP_VPLL(0) + 0x0cU),
		readl(dev->kep_bar0 + NV_KEP_VPLL(0) + 0x10U),
		dev->kep_sor,
		readl(dev->kep_bar0 + NV_KEP_SOR_POWER(dev->kep_sor)),
		readl(dev->kep_bar0 + NV_KEP_SOR_POWER(dev->kep_sor) + 4U),
		readl(dev->kep_bar0 + NV_KEP_SOR_DRIVE(dev->kep_sor)),
		readl(dev->kep_bar0 + NV_KEP_SOR_DRIVE(dev->kep_sor) + 4U));
}

/* gt215_pll_calc()'s fractional-feedback clone -- the path
 * gf100_devinit_pll_set() reaches, since it passes &fN: the first in-range M
 * wins (N-- when fN < refclk/2, then return), NOT the best-error search used
 * by the pfN==NULL integer path. Verified bit-for-bit against live GK107M
 * silicon via rea-projects/scripts/vbios_pll.py: 337750 kHz -> M=1/N=37/
 * P=3/fN=0xE4, equal to the healthy VPLL0 registers (coef 0x00032501, fN
 * 0x00e40000); 106441 kHz -> M=1/N=42/P=11/fN=0x1BAD. Limits are this board's
 * VBIOS BIT 'C' ver 0x40 PLL table (all four VPLL entries identical); B1 has
 * no VBIOS parser, so the parsed values are data here. Requires khz != 0. */
static bool kep_vpll_calc(u32 khz, u32 *pM, u32 *pN, u32 *pP, u32 *pfN)
{
	const u32 refclk = 27000U;		/* kHz */
	const u32 vco_max = 1200000U;		/* VCO max; min_freq is unused by gt215_pll_calc */
	const u32 in_min = 25000U, in_max = 75000U;
	const u32 min_m = 1U, max_m = 255U, min_n = 8U, max_n = 255U;
	const u32 min_p = 1U, max_p = 63U;
	u32 P, lM, hM, M, tmp, fN;
	int N;

	if (khz == 0U)
		return false;

	P = vco_max / khz;
	if (P > max_p)
		P = max_p;
	if (P < min_p)
		P = min_p;

	lM = (refclk + in_max) / in_max;
	if (lM < min_m)
		lM = min_m;
	hM = (refclk + in_min) / in_min;
	if (hM > max_m)
		hM = max_m;
	if (lM > hM)
		lM = hM;

	for (M = lM; M <= hM; M++) {
		tmp = khz * P * M;
		N = (int)(tmp / refclk);
		fN = tmp % refclk;

		if (fN < refclk / 2U)
			N--;
		fN = tmp - (u32)N * refclk;

		if ((u32)N < min_n)
			continue;
		if ((u32)N > max_n)
			break;

		*pM = M;
		*pN = (u32)N;
		*pP = P;
		*pfN = (((fN << 13) + refclk / 2U) / refclk - 4096U) & 0xffffU;
		return true;
	}
	return false;
}

/* nv50_disp_super_2_1 + gf100_devinit_pll_set() for one head: program the
 * head's VPLL to its asy pixel clock. The VPLL case writes reg+0x0c bit 8
 * (nvkm_mask(reg+0x0c, 0, 0x100): set only -- live reg+0x0c reads 0x00000100,
 * so 470's extra bit-11 clear is unneeded for parity and kept as a later A/B),
 * then the (P<<16)|(N<<8)|M coefficient to reg+0x04 and fN<<16 to reg+0x10.
 * Gated on kep_vpll_prog; a zero pclk is skipped exactly like nouveau's
 * if (khz). */
static void kep_super_vpll(struct nv_rs_kms_device *dev, u32 head, bool verbose)
{
	void __iomem *pll = dev->kep_bar0 + NV_KEP_VPLL(head);
	u32 khz = readl(dev->kep_bar0 + NV_KEP_CH_ASY +
			NV_KEP_CORE_HEAD_BASE(head) + NV_KEP_HEAD_PCLK) / 1000U;
	u32 M, N, P, fN, ctl, coef, fn;

	if (!kep_vpll_prog || khz == 0U)
		return;
	if (!kep_vpll_calc(khz, &M, &N, &P, &fN)) {
		pr_warn("nvidia_rs_modeset: Kepler B1 super 2.1 head%u: %u kHz has no VPLL solution, left ctl %#x coef %#x fn %#x\n",
			head, khz, readl(pll + 0x0cU), readl(pll + 0x04U),
			readl(pll + 0x10U));
		return;
	}

	ctl = readl(pll + 0x0cU);
	coef = readl(pll + 0x04U);
	fn = readl(pll + 0x10U);
	writel(ctl | 0x100U, pll + 0x0cU);
	writel((P << 16) | (N << 8) | M, pll + 0x04U);
	writel(fN << 16, pll + 0x10U);

	if (verbose)
		pr_info("nvidia_rs_modeset: Kepler B1 super 2.1 head%u: %u kHz -> M %u N %u P %u fN %#x, was ctl %#x coef %#x fn %#x, rb ctl %#x coef %#x fn %#x\n",
			head, khz, M, N, P, fN, ctl, coef, fn,
			readl(pll + 0x0cU), readl(pll + 0x04U),
			readl(pll + 0x10U));
}

/* Run-16: at supervisor time the committed timing lives in the ASY mirror and
 * the ARM head window can still read zero, so the callers pass the ASY base and
 * treat a zero word as absent. Run-35/36: the fallback used to add
 * NV_KEP_HEAD_ASY_OFFSET to a base that already contains NV_KEP_CH_ASY, i.e. it
 * read BAR0+0x80450, just past the 0x70000 ioremap; as soon as the restored SOR
 * made 0x660450 read zero (it is 337750000 on the run-34 path) that read was
 * taken and the kernel oopsed inside the fbcon commit. The mirror is below the
 * ASY window, so the fallback is a subtraction and stays in the mapping. */
static u32 kep_head_state_word(struct nv_rs_kms_device *dev, u32 hbase, u32 off)
{
	u32 v = readl(dev->kep_bar0 + hbase + off);

	if (!v)
		v = readl(dev->kep_bar0 + hbase - NV_KEP_HEAD_ASY_OFFSET + off);
	return v;
}

/* nv50_disp_super_2_2_dp: the DP-only internal configuration supervisor 2.2
 * runs before the SOR clock write. Both halves are read-modify-writes on the
 * per-head DP block; the numbers come from the head's asy timings and the SOR's
 * link geometry exactly as nv50_disp_super_2_2_dp derives them:
 *   khz = asy.hz / 1000            (gf119_head_state reads 0x660450)
 *   depth = OUTPUT_RESOURCE.PIXEL_DEPTH (0x660404 bits 9:6, 5 -> 24bpp)
 *   bw = clksor 22:18, nr = dpctrl 20:16 popcount, ef = dpctrl bit 14
 * gf119 has no activesym op, so the TU search is skipped and bestTU stays 64
 * (`else bestTU = 64` in nv50_disp_super_2_2_dp), which is what makes the
 * watermark a single fused multiply instead of a 33-iteration search. */
static void kep_super_dp_head(struct nv_rs_kms_device *dev, u32 head, bool verbose)
{
	u32 hbase = NV_KEP_CH_ASY + NV_KEP_CORE_HEAD_BASE(head);
	u32 rast = kep_head_state_word(dev, hbase, NV_KEP_HEAD_RASTER_SIZE);
	u32 blke = kep_head_state_word(dev, hbase, NV_KEP_HEAD_RASTER_BLANK_END);
	u32 blks = kep_head_state_word(dev, hbase, NV_KEP_HEAD_RASTER_BLANK_START);
	u32 orv = kep_head_state_word(dev, hbase, NV_KEP_HEAD_OR);
	u32 clksor = readl(dev->kep_bar0 + NV_KEP_SOR_CLOCK(dev->kep_sor));
	u32 dpctrl = readl(dev->kep_bar0 + NV_KEP_SOR_DPCTRL(dev->kep_sor));
	u32 khz = kep_head_state_word(dev, hbase, NV_KEP_HEAD_PCLK) / 1000U;
	u32 lane_mask;
	u32 link_kbps, nr = 0U, ef, depth, link_rate, link_ratio, wm, v, h;
	u64 unk;

	if (!kep_super_dp)
		return;
	/* Run-16: the commit's SOR_SET_CONTROL resets the GPU-side DP link, so
	 * 0x61d10c reads zero at supervisor time and the lane count would be 0.
	 * The link geometry we are driving is the recorded anchor, so use it
	 * when the window is unreadable. */
	if (dpctrl == 0U)
		dpctrl = kep_sor_anchor_word(dev->kep_sor, NV_KEP_SOR_DPCTRL(dev->kep_sor));

	lane_mask = (dpctrl >> 16) & 0x1fU;
	while ((lane_mask >> nr) != 0U)
		nr++;
	ef = (dpctrl >> 14) & 0x1U;
	link_kbps = ((clksor >> 18) & 0x1fU) * 27000U;
	switch ((orv >> 6) & 0xfU) {
	case 6U:
		depth = 30U;
		break;
	case 5U:
		depth = 24U;
		break;
	default:
		depth = 18U;
		break;
	}

	/* No pixel clock or no link geometry means there is nothing to pace. */
	if (khz == 0U || link_kbps == 0U || nr == 0U) {
		if (verbose)
			pr_warn("nvidia_rs_modeset: Kepler B1 super 2.2 head%u: dp skipped (khz %u bw %u nr %u)\n",
				head, khz, link_kbps / 27000U, nr);
		return;
	}

	/* symbols/hblank and symbols/vblank ("algorithm taken from comments in
	 * tegra driver" in the original): the blanking window in pixels scaled
	 * by the link rate, minus the FIFO/lane overheads. The additions run in
	 * u32 like the original (nvkm head state holds u16 fields widened to u32),
	 * then widen for the 64-bit divide. */
	unk = (u32)((blke & 0xffffU) + (rast & 0xffffU) -
		    (blks & 0xffffU) - 7U);
	unk = div_u64(unk * link_kbps, khz);
	unk -= 3ULL * ef + 12U / nr;
	h = (u32)unk;

	unk = (u32)((blks >> 16) - (blke >> 16) - 25U);
	unk = div_u64(unk * link_kbps, khz);
	unk -= (36U / nr + 3U) + 1U;
	v = (u32)unk;

	/* Watermark: packed-data rate to link-symbol rate ratio against one TU
	 * of 64 symbols (`XXX close to vbios numbers, but not right`). */
	link_rate = (khz * depth / 8U) / nr;
	link_ratio = (u32)div_u64((u64)link_rate * 100000ULL, link_kbps);
	unk = (u64)(100000U - link_ratio) * 64ULL;
	unk *= link_ratio;
	unk = div_u64(div_u64(unk, 100000U), 100000U) + 6ULL;
	wm = (u32)unk;

	/* gf119_sor_dp_audio_sym: mask 0x0000ffff / 0x00ffffff. */
	writel((readl(dev->kep_bar0 + NV_KEP_DP_AUDIO_H(head)) & ~0x0000ffffU) |
	       (h & 0x0000ffffU), dev->kep_bar0 + NV_KEP_DP_AUDIO_H(head));
	writel((readl(dev->kep_bar0 + NV_KEP_DP_AUDIO_V(head)) & ~0x00ffffffU) |
	       (v & 0x00ffffffU), dev->kep_bar0 + NV_KEP_DP_AUDIO_V(head));
	/* gf119_sor_dp_watermark: mask 0x0800003f, bit 27 marks the value valid. */
	writel((readl(dev->kep_bar0 + NV_KEP_DP_WATERMARK(head)) & ~0x0800003fU) |
	       0x08000000U | (wm & 0x3fU),
	       dev->kep_bar0 + NV_KEP_DP_WATERMARK(head));

	if (verbose)
		pr_info("nvidia_rs_modeset: Kepler B1 super 2.2 head%u: dp khz %u depth %u bw %u nr %u ef %u -> h %u v %u wm %u\n",
			head, khz, depth, link_kbps / 27000U, nr, ef, h, v, wm);
}

/* nv50_disp_super_2_2 for one head: the head RG clock divider
 * (gf119_head_rgclk), the DP-only internal configuration
 * (nv50_disp_super_2_2_dp) and the SOR output divider (gf119_sor_clock), in
 * that order. The SOR's pending control word 0x660200 + sor*0x20 carries
 * proto_evo in bits 11:8 and a head bitmask in bits 3:0, which
 * gf119_sor_state decodes exactly the same way. Only a dual-link TMDS link
 * (asy.link == 3, proto_evo 5) sets the divider, and gf119 never fills
 * ior->asy.rgdiv, so the head RG divider is 0. */
static void kep_super_2_2_head(struct nv_rs_kms_device *dev, u32 head,
			       bool verbose)
{
	u32 sor = dev->kep_sor;
	u32 ctrl = readl(dev->kep_bar0 + NV_KEP_CH_ASY + 0x200U + sor * 0x20U);
	u32 evo = (ctrl >> 8) & 0xfU;
	u32 div = (evo == 5U) ? 1U : 0U;
	u32 rgclk = readl(dev->kep_bar0 + NV_KEP_HEAD_RGCLK(head));
	u32 pclk = readl(dev->kep_bar0 + NV_KEP_CH_ASY + NV_KEP_CORE_HEAD_BASE(head) +
			 NV_KEP_HEAD_PCLK);

	rgclk &= ~0x0000000fU;
	writel(rgclk, dev->kep_bar0 + NV_KEP_HEAD_RGCLK(head));

	kep_super_dp_head(dev, head, verbose);

	writel((readl(dev->kep_bar0 + NV_KEP_SOR_CLOCK(sor)) & ~0x00000707U) |
	       (div << 8) | div, dev->kep_bar0 + NV_KEP_SOR_CLOCK(sor));

	/* Last write of supervisor 2.2, in the slot nv50_disp_super_2_2 gives
	 * ior->func->war_2: the DP enable bit that starts the raster (run-21). */
	kep_sor_dp_enable(dev);

	if (verbose)
		pr_info("nvidia_rs_modeset: Kepler B1 super 2.2 head%u: sor%u ctrl %#x evo %u div %u pclk %u kHz rgclk %#x clksor %#x\n",
			head, sor, ctrl, evo, div, pclk / 1000U,
			readl(dev->kep_bar0 + NV_KEP_HEAD_RGCLK(head)),
			readl(dev->kep_bar0 + NV_KEP_SOR_CLOCK(sor)));
}

/* D1: service a pending gf119 display-super request (gf119_disp_super). With
 * kep_super_full=0 this reproduces run-11: only supervisor 1 (a read-only
 * arm/asy resync) is acked and supervisor 2/3 are left pending. With it set,
 * supervisor 2 runs the body nv50_disp_super_2_0/2_1/2_2 perform: 2.1 programs
 * the head VPLL to its asy pixel clock (kep_super_vpll; run 12 skipped this on
 * the assumption nouveau's fbcon-rate PLL survived the unbind -- 337.75 MHz
 * against the 106.441 MHz the head was pushed with), 2.2 writes the RG/SOR
 * dividers. Supervisor 1 has no programming, and supervisor 3's OnInt3 IED
 * script needs a VBIOS script runner B1 does not have, so both are reported
 * and acked after the mask clear.
 * Returns true if a super request was serviced and acked. */
/* gf119_disp_intr: bits outside 0:2 of 0x6100ac are not a supervisor request.
 * It prints them ("intr24") and W1Cs them on the spot. Run 15 showed bit 31
 * sitting there for the whole 4.2 s our wait_idle polled, so the ack matters. */
static void kep_super_ack_extra(struct nv_rs_kms_device *dev, u32 extra)
{
	if (!extra || !kep_super_ack31)
		return;
	pr_warn("nvidia_rs_modeset: Kepler B1 super: intr24 %#x\n", extra);
	writel(extra, dev->kep_bar0 + NV_KEP_SUPER_INTR);
}

static bool kep_super_service(struct nv_rs_kms_device *dev)
{
	u32 sup = readl(dev->kep_bar0 + NV_KEP_SUPER_INTR);
	u32 req = sup & 0x7U;
	u32 mask[4];
	u32 h;
	bool verbose;

	if (!req) {
		kep_super_ack_extra(dev, sup & ~0x7U);
		return false;
	}

	verbose = kep_super_verbose != 0U;
	if (verbose)
		kep_super_verbose--;

	if (!kep_super_full) {
		/* Run-11 discriminator: supervisor 1 only. */
		if (!(sup & 0x1U)) {
			if (verbose)
				pr_warn("nvidia_rs_modeset: Kepler B1 super: %#x pending, not acking (kep_super_full=0)\n",
					sup & 0x6U);
			return false;
		}
	}

	/* gf119_disp_intr W1Cs 0x6100ac before it queues the worker, and
	 * gf119_disp_super snapshots the per-head masks inside the worker. Keep
	 * that order: the request must be acknowledged before the body runs.  In
	 * reduced mode only supervisor 1 is serviced; preserve any pending
	 * supervisor-2 bit instead of acknowledging it without running its body. */
	writel(kep_super_full ? req : (req & 0x1U),
	       dev->kep_bar0 + NV_KEP_SUPER_INTR);
	kep_super_ack_extra(dev, sup & ~0x7U);
	for (h = 0; h < 4U; h++)
		mask[h] = readl(dev->kep_bar0 + NV_KEP_SUP_MASK(h));
	if (verbose)
		pr_warn("nvidia_rs_modeset: Kepler B1 super: sup %#x masks %#x %#x %#x %#x tail %#x\n",
			sup, mask[0], mask[1], mask[2], mask[3],
			readl(dev->kep_bar0 + NV_KEP_SUP_TAIL));

	if (!kep_super_full) {
		if (verbose)
			pr_info("nvidia_rs_modeset: Kepler B1 super 1.0: arm/asy state resync\n");
	} else {
		if (verbose && (sup & 0x1U))
			pr_info("nvidia_rs_modeset: Kepler B1 super 1.0: arm/asy state resync\n");
		if (sup & 0x2U) {
			/* 2.0 detaches the OR found in the arm state (nothing to do
			 * on a fresh enable), 2.1 programs the VPLL, 2.2 runs the
			 * OnInt2 IED script and sets the RG/SOR dividers. */
			for (h = 0; h < 4U; h++) {
				if (verbose && (mask[h] & 0x00001000U))
					pr_info("nvidia_rs_modeset: Kepler B1 super 2.0 head%u: OffInt2 IED skipped\n",
						h);
			}
			for (h = 0; h < 4U; h++) {
				if (!(mask[h] & 0x00010000U))
					continue;
				kep_super_vpll(dev, h, verbose);
			}
			for (h = 0; h < 4U; h++) {
				if (!(mask[h] & 0x00001000U))
					continue;
				kep_super_2_2_head(dev, h, verbose);
			}
		}
		if (sup & 0x4U) {
			for (h = 0; h < 4U; h++) {
				if (verbose && (mask[h] & 0x00001000U))
					pr_info("nvidia_rs_modeset: Kepler B1 super 3.0 head%u: OnInt3 IED skipped\n",
						h);
			}
		}
	}

	for (h = 0; h < 4U; h++)
		writel(0U, dev->kep_bar0 + NV_KEP_SUP_MASK(h));
	writel(0x80000000U, dev->kep_bar0 + NV_KEP_SUP_TAIL);
	return true;
}

/* The pushbuffer writes head/SOR state into the *asy* window: gf119_disp_
 * core_mthd_head maps method 0x400 to 0x660400, gf119_disp_base_mthd_image
 * maps 0x400 to 0x661400, and nv50_head_state reads head->arm from 0x640400 and
 * head->asy from 0x660400. The interlocked UPDATE latches the pending (asy)
 * state into the active (arm) window that the raster generator uses, so the
 * apply is observable as the arm OR/control becoming the pushed values. */
/* Select and clear a notifier slot for one UPDATE submission.  Slots are
 * dedicated to individual submissions so a completion word from an earlier
 * (possibly still draining) submission can never satisfy this one. */
static int kep_b1_sync_prepare(struct nv_rs_kms_device *dev, u32 *off_out)
{
	u32 s;

	for (s = 0U; s < NV_KEP_SYNC_SLOTS; s++) {
		u32 bit = 1U << s;
		u32 off;

		if (dev->kep_sync_busy & bit)
			continue;
		dev->kep_sync_busy |= bit;
		off = s * NV_KEP_SYNC_SLOT_STRIDE;
		writel(0U, dev->kep_sync_va + off);
		dma_wmb();
		(void)readl(dev->kep_sync_va + off);
		*off_out = off;
		return 0;
	}
	return -EBUSY;
}

static void kep_b1_sync_release(struct nv_rs_kms_device *dev, u32 off)
{
	dev->kep_sync_busy &= ~(1U << (off / NV_KEP_SYNC_SLOT_STRIDE));
}

static bool kep_b1_sync_done(struct nv_rs_kms_device *dev, u32 off)
{
	return (readl(dev->kep_sync_va + off) & NV_KEP_CORE_NOTIFIER_DONE) != 0U;
}

/* A same-mode flip can leave the head OR/control words unchanged, so the
 * active proof also covers the Base surface window this commit pushed: the
 * framebuffer offset, size, storage layout and params must all have latched
 * into the arm mirror.  Comparing only OR/control would acknowledge the
 * previous surface after a channel diagnostic timeout.  The per-submission
 * completion notifier is required as well: register equality alone can also
 * match an older submission that happened to program the same values. */
static bool kep_b1_head_applied(struct nv_rs_kms_device *dev, u32 head,
				u32 or_val, u32 ctrl_val, u32 surf_off,
				u32 surf_size, u32 surf_storage, u32 surf_param)
{
	u32 hm = NV_KEP_CH_USER + NV_KEP_CORE_HEAD_BASE(head);
	u32 bm = NV_KEP_CH_USER + 0x1000U;

	return readl(dev->kep_bar0 + hm + NV_KEP_HEAD_OR) == or_val &&
	       readl(dev->kep_bar0 + hm + NV_KEP_HEAD_CONTROL) == ctrl_val &&
	       readl(dev->kep_bar0 + bm + NV_KEP_BASE_SURF_OFFSET0) == surf_off &&
	       readl(dev->kep_bar0 + bm + NV_KEP_BASE_SURF_OFFSET1) == 0U &&
	       readl(dev->kep_bar0 + bm + NV_KEP_BASE_SURF_SIZE) == surf_size &&
	       readl(dev->kep_bar0 + bm + NV_KEP_BASE_SURF_STORAGE) == surf_storage &&
	       readl(dev->kep_bar0 + bm + NV_KEP_BASE_SURF_PARAMS) == surf_param;
}

/* Wait for the interlocked UPDATE to actually latch. PUT==GET only proves the
 * channel consumed the UPDATE word; the apply completes once the supervisor
 * handshake does, so service any super request and watch the active mirror. */
static bool kep_b1_wait_apply(struct nv_rs_kms_device *dev, u32 head, u32 or_val,
			      u32 ctrl_val, u32 surf_off, u32 surf_size,
			      u32 surf_storage, u32 surf_param, u32 sync_off,
			      const char *label)
{
	u32 i;
	bool serviced = false;

	for (i = 0; i < 1000U; i++) {
		bool done;

		if (kep_super_ack && kep_super_service(dev))
			serviced = true;
		done = kep_b1_sync_done(dev, sync_off);
		if (done &&
		    kep_b1_head_applied(dev, head, or_val, ctrl_val,
					surf_off, surf_size, surf_storage,
					surf_param)) {
			kep_b1_sync_release(dev, sync_off);
			pr_info("nvidia_rs_modeset: Kepler B1 %s: completion notifier done after %u ms (rgpos %u/%u)\n",
				label, i,
				readl(dev->kep_bar0 + NV_KEP_RGPOS_V(head)) & 0xffffU,
				readl(dev->kep_bar0 + NV_KEP_RGPOS_H(head)) & 0xffffU);
			return true;
		}
		usleep_range(1000, 2000);
	}
	if (kep_b1_sync_done(dev, sync_off))
		kep_b1_sync_release(dev, sync_off);
	pr_warn("nvidia_rs_modeset: Kepler B1 %s: apply timeout (serviced %u, applied %u, notifier %u, sync off %#x val %#x, arm or %#x ctrl %#x base off %#x size %#x storage %#x params %#x want %#x/%#x %#x/%#x/%#x/%#x, sw put core %#x base %#x, hw core ctl %#x put %#x get %#x base ctl %#x put %#x get %#x flags %u/%u/%u)\n",
		label, serviced,
		kep_b1_head_applied(dev, head, or_val, ctrl_val, surf_off, surf_size,
				    surf_storage, surf_param),
		kep_b1_sync_done(dev, sync_off), sync_off,
		readl(dev->kep_sync_va + sync_off),
		readl(dev->kep_bar0 + NV_KEP_CH_USER + NV_KEP_CORE_HEAD_BASE(head) + NV_KEP_HEAD_OR),
		readl(dev->kep_bar0 + NV_KEP_CH_USER + NV_KEP_CORE_HEAD_BASE(head) + NV_KEP_HEAD_CONTROL),
		readl(dev->kep_bar0 + NV_KEP_CH_USER + 0x1000U + NV_KEP_BASE_SURF_OFFSET0),
		readl(dev->kep_bar0 + NV_KEP_CH_USER + 0x1000U + NV_KEP_BASE_SURF_SIZE),
		readl(dev->kep_bar0 + NV_KEP_CH_USER + 0x1000U + NV_KEP_BASE_SURF_STORAGE),
		readl(dev->kep_bar0 + NV_KEP_CH_USER + 0x1000U + NV_KEP_BASE_SURF_PARAMS),
		or_val, ctrl_val, surf_off, surf_size, surf_storage, surf_param,
		dev->kep_core_put, dev->kep_base_put[0],
		readl(dev->kep_bar0 + NV_KEP_CH_CTRL),
		readl(dev->kep_bar0 + NV_KEP_CH_USER),
		readl(dev->kep_bar0 + NV_KEP_CH_USER + 4U),
		readl(dev->kep_bar0 + NV_KEP_CH_CTRL + 0x10U),
		readl(dev->kep_bar0 + NV_KEP_CH_USER + 0x1000U),
		readl(dev->kep_bar0 + NV_KEP_CH_USER + 0x1004U),
		dev->kep_head_submitted[head], dev->kep_head_done[head],
		dev->kep_head_disable_pending[head]);
	return false;
}

/* Disable detach is confirmed when the submission's completion notifier fired
 * and the active head no longer references the Core surface context while the
 * Base channel cleared its image context. */
static bool kep_b1_detach_applied(struct nv_rs_kms_device *dev, u32 head,
				  u32 sync_off)
{
	u32 hm = NV_KEP_CH_USER + NV_KEP_CORE_HEAD_BASE(head);
	u32 bm = NV_KEP_CH_USER + 0x1000U;

	return kep_b1_sync_done(dev, sync_off) &&
	       readl(dev->kep_bar0 + hm + NV_KEP_HEAD_CTX_DMAS) == 0U &&
	       readl(dev->kep_bar0 + bm + NV_KEP_BASE_CTX_DMAS) == 0U;
}

static bool kep_b1_wait_detach(struct nv_rs_kms_device *dev, u32 head,
			       u32 sync_off)
{
	u32 i;

	for (i = 0; i < 1000U; i++) {
		if (kep_super_ack)
			(void)kep_super_service(dev);
		if (kep_b1_detach_applied(dev, head, sync_off)) {
			kep_b1_sync_release(dev, sync_off);
			return true;
		}
		usleep_range(1000, 2000);
	}
	if (kep_b1_sync_done(dev, sync_off))
		kep_b1_sync_release(dev, sync_off);
	return false;
}

/* Adopt a queued disable whose completion landed after its wait timed out.
 * Returns false while the submission is still outstanding. */
static bool kep_b1_finish_pending_disable(struct nv_rs_kms_device *dev, u32 head)
{
	u32 sync_off;

	if (!dev->kep_head_disable_pending[head])
		return false;
	sync_off = dev->kep_head_disable_sync_off[head];
	if (!kep_b1_detach_applied(dev, head, sync_off))
		return false;
	dev->kep_sync_busy = 0;
	dev->kep_head_submitted[head] = false;
	dev->kep_head_done[head] = false;
	dev->kep_head_logged[head] = false;
	kms_kepler_clear_hw_ref(dev->kep_active_primary[head]);
	kms_kepler_clear_hw_ref(dev->kep_active_cursor[head]);
	dev->kep_active_primary[head] = NULL;
	dev->kep_active_cursor[head] = NULL;
	dev->kep_head_disable_pending[head] = false;
	dev->kep_head_disable_sync_off[head] = 0;
	dev->kep_b1_mode_valid = false;
	dev->kep_b1_commit_valid = false;
	pr_info("nvidia_rs_modeset: Kepler B1 head%u disable confirmed on retry\n",
		head);
	return true;
}

/* One head-0 window (arm = applied, asy = pushed), same dump either way so the
 * two copies can be compared field by field. */
static void kep_b1_dump_head_win(struct nv_rs_kms_device *dev, const char *site,
				 const char *which, u32 win)
{
	pr_warn("nvidia_rs_modeset: Kepler B1 %s: head0 %s or %#x ctrl %#x osc %#x rast %#x synce %#x blke %#x blks %#x pclk %#x pcfg %#x sz %#x st %#x par %#x dma %#x bnd %#x\n",
		site, which,
		readl(dev->kep_bar0 + win + NV_KEP_HEAD_OR),
		readl(dev->kep_bar0 + win + NV_KEP_HEAD_CONTROL),
		readl(dev->kep_bar0 + win + NV_KEP_HEAD_OVERSCAN),
		readl(dev->kep_bar0 + win + NV_KEP_HEAD_RASTER_SIZE),
		readl(dev->kep_bar0 + win + NV_KEP_HEAD_RASTER_SYNC_END),
		readl(dev->kep_bar0 + win + NV_KEP_HEAD_RASTER_BLANK_END),
		readl(dev->kep_bar0 + win + NV_KEP_HEAD_RASTER_BLANK_START),
		readl(dev->kep_bar0 + win + NV_KEP_HEAD_PCLK),
		readl(dev->kep_bar0 + win + NV_KEP_HEAD_PCLK_CFG),
		readl(dev->kep_bar0 + win + NV_KEP_HEAD_SIZE),
		readl(dev->kep_bar0 + win + NV_KEP_HEAD_STORAGE),
		readl(dev->kep_bar0 + win + NV_KEP_HEAD_PARAMS),
		readl(dev->kep_bar0 + win + NV_KEP_HEAD_CTX_DMAS),
		readl(dev->kep_bar0 + win + NV_KEP_HEAD_BASE_BOUNDS));
}

/* D5: head-0 mirror window and channel/base surface window, read through the
 * display BAR0 mapping. The pushbuffer method offset and the mirror offset are
 * the same value (head: NV_KEP_CH_USER + NV_KEP_CORE_HEAD_BASE, base: the user
 * window plus the 0x400 surface block), so comparing these against the pushed
 * values shows exactly which methods applied and which are still pending. */
static void kep_b1_stall_dump(struct nv_rs_kms_device *dev, const char *site)
{
	u32 hm = NV_KEP_CH_USER + NV_KEP_CORE_HEAD_BASE(0);   /* arm: applied */
	u32 pm = NV_KEP_CH_ASY + NV_KEP_CORE_HEAD_BASE(0);    /* asy: pushed */
	u32 bm = NV_KEP_CH_USER + 0x1000U;                    /* arm base */
	u32 qm = NV_KEP_CH_ASY + 0x1000U;                     /* asy base */
	u32 i;

	pr_warn("nvidia_rs_modeset: Kepler B1 %s: intr %#x en %#x err %#x sup %#x tail %#x sup_mask %#x/%#x/%#x/%#x\n",
		site,
		readl(dev->kep_bar0 + NV_KEP_INTR_STATUS),
		readl(dev->kep_bar0 + NV_KEP_INTR_ENABLE),
		readl(dev->kep_bar0 + NV_KEP_INTR_ERR),
		readl(dev->kep_bar0 + NV_KEP_SUPER_INTR),
		readl(dev->kep_bar0 + NV_KEP_SUP_TAIL),
		readl(dev->kep_bar0 + NV_KEP_SUP_MASK(0)),
		readl(dev->kep_bar0 + NV_KEP_SUP_MASK(1)),
		readl(dev->kep_bar0 + NV_KEP_SUP_MASK(2)),
		readl(dev->kep_bar0 + NV_KEP_SUP_MASK(3)));
	pr_warn("nvidia_rs_modeset: Kepler B1 %s: ch_err 0x9c=%#x uev 0x8c=%#x e0=%#x/%#x/%#x e1=%#x/%#x/%#x e13=%#x/%#x/%#x\n",
		site,
		readl(dev->kep_bar0 + 0x0001009cU),
		readl(dev->kep_bar0 + 0x0001008cU),
		readl(dev->kep_bar0 + 0x000101f0U),
		readl(dev->kep_bar0 + 0x000101f4U),
		readl(dev->kep_bar0 + 0x000101f8U),
		readl(dev->kep_bar0 + 0x000101fcU),
		readl(dev->kep_bar0 + 0x00010200U),
		readl(dev->kep_bar0 + 0x00010204U),
		readl(dev->kep_bar0 + 0x00010288U),
		readl(dev->kep_bar0 + 0x0001028cU),
		readl(dev->kep_bar0 + 0x00010290U));
	kep_b1_dump_head_win(dev, site, "arm", hm);
	kep_b1_dump_head_win(dev, site, "asy", pm);
	pr_warn("nvidia_rs_modeset: Kepler B1 %s: base0 arm off0 %#x off1 %#x sz %#x st %#x par %#x | asy off0 %#x off1 %#x sz %#x st %#x par %#x\n",
		site,
		readl(dev->kep_bar0 + bm + NV_KEP_BASE_SURF_OFFSET0),
		readl(dev->kep_bar0 + bm + NV_KEP_BASE_SURF_OFFSET1),
		readl(dev->kep_bar0 + bm + NV_KEP_BASE_SURF_SIZE),
		readl(dev->kep_bar0 + bm + NV_KEP_BASE_SURF_STORAGE),
		readl(dev->kep_bar0 + bm + NV_KEP_BASE_SURF_PARAMS),
		readl(dev->kep_bar0 + qm + NV_KEP_BASE_SURF_OFFSET0),
		readl(dev->kep_bar0 + qm + NV_KEP_BASE_SURF_OFFSET1),
		readl(dev->kep_bar0 + qm + NV_KEP_BASE_SURF_SIZE),
		readl(dev->kep_bar0 + qm + NV_KEP_BASE_SURF_STORAGE),
		readl(dev->kep_bar0 + qm + NV_KEP_BASE_SURF_PARAMS));
	pr_warn("nvidia_rs_modeset: Kepler B1 %s: rgpos %u/%u rgclk %#x sor%u ctrl %#x clk %#x power %#x\n",
		site,
		readl(dev->kep_bar0 + NV_KEP_RGPOS_V(0)) & 0xffffU,
		readl(dev->kep_bar0 + NV_KEP_RGPOS_H(0)) & 0xffffU,
		readl(dev->kep_bar0 + NV_KEP_HEAD_RGCLK(0)),
		dev->kep_sor,
		readl(dev->kep_bar0 + NV_KEP_CH_ASY + 0x200U + dev->kep_sor * 0x20U),
		readl(dev->kep_bar0 + NV_KEP_SOR_CLOCK(dev->kep_sor)),
		readl(dev->kep_bar0 + NV_KEP_SOR_POWER(dev->kep_sor)));
	/* Run-13: INTR_1, the steal handshake, the VPLL0 window and the SOR
	 * window the commit actually programs, so a frozen rgpos can be tied
	 * to clock/link state without a second boot. */
	pr_warn("nvidia_rs_modeset: Kepler B1 %s: intr1 %#x steal %#x vpll0 %#x/%#x/%#x/%#x\n",
		site,
		readl(dev->kep_bar0 + NV_KEP_INTR_1),
		readl(dev->kep_bar0 + NV_KEP_STEAL_HANDSHAKE),
		readl(dev->kep_bar0 + NV_KEP_VPLL(0)),
		readl(dev->kep_bar0 + NV_KEP_VPLL(0) + 0x04U),
		readl(dev->kep_bar0 + NV_KEP_VPLL(0) + 0x0cU),
		readl(dev->kep_bar0 + NV_KEP_VPLL(0) + 0x10U));
	pr_warn("nvidia_rs_modeset: Kepler B1 %s: sor%u win %#x/%#x/%#x/%#x p2 %#x/%#x dpctrl %#x drive %#x/%#x\n",
		site, dev->kep_sor,
		readl(dev->kep_bar0 + NV_KEP_SOR_CTRL(dev->kep_sor)),
		readl(dev->kep_bar0 + NV_KEP_SOR_POWER(dev->kep_sor)),
		readl(dev->kep_bar0 + NV_KEP_SOR_POWER(dev->kep_sor) + 4U),
		readl(dev->kep_bar0 + NV_KEP_SOR_POWER(dev->kep_sor) + 8U),
		readl(dev->kep_bar0 + NV_KEP_SOR_POWER2(dev->kep_sor)),
		readl(dev->kep_bar0 + NV_KEP_SOR_POWER2(dev->kep_sor) + 4U),
		readl(dev->kep_bar0 + NV_KEP_SOR_DPCTRL(dev->kep_sor)),
		readl(dev->kep_bar0 + NV_KEP_SOR_DRIVE(dev->kep_sor)),
		readl(dev->kep_bar0 + NV_KEP_SOR_DRIVE(dev->kep_sor) + 4U));
	pr_warn("nvidia_rs_modeset: Kepler B1 %s: rgpos v %u/%u/%u/%u h %u/%u/%u/%u clksor %#x/%#x/%#x/%#x\n",
		site,
		readl(dev->kep_bar0 + NV_KEP_RGPOS_V(0)) & 0xffffU,
		readl(dev->kep_bar0 + NV_KEP_RGPOS_V(1)) & 0xffffU,
		readl(dev->kep_bar0 + NV_KEP_RGPOS_V(2)) & 0xffffU,
		readl(dev->kep_bar0 + NV_KEP_RGPOS_V(3)) & 0xffffU,
		readl(dev->kep_bar0 + NV_KEP_RGPOS_H(0)) & 0xffffU,
		readl(dev->kep_bar0 + NV_KEP_RGPOS_H(1)) & 0xffffU,
		readl(dev->kep_bar0 + NV_KEP_RGPOS_H(2)) & 0xffffU,
		readl(dev->kep_bar0 + NV_KEP_RGPOS_H(3)) & 0xffffU,
		readl(dev->kep_bar0 + NV_KEP_SOR_CLOCK(0)),
		readl(dev->kep_bar0 + NV_KEP_SOR_CLOCK(1)),
		readl(dev->kep_bar0 + NV_KEP_SOR_CLOCK(2)),
		readl(dev->kep_bar0 + NV_KEP_SOR_CLOCK(3)));
	for (i = 0; i < 8U; i++)
		pr_warn("nvidia_rs_modeset:   h%03x arm %08x %08x %08x %08x | asy %08x %08x %08x %08x\n",
			0x400U + i * 0x10U,
			readl(dev->kep_bar0 + hm + i * 0x10U + 0x00U),
			readl(dev->kep_bar0 + hm + i * 0x10U + 0x04U),
			readl(dev->kep_bar0 + hm + i * 0x10U + 0x08U),
			readl(dev->kep_bar0 + hm + i * 0x10U + 0x0cU),
			readl(dev->kep_bar0 + pm + i * 0x10U + 0x00U),
			readl(dev->kep_bar0 + pm + i * 0x10U + 0x04U),
			readl(dev->kep_bar0 + pm + i * 0x10U + 0x08U),
			readl(dev->kep_bar0 + pm + i * 0x10U + 0x0cU));
	/* kep_dump_ranges=2 is the per-step mode: at a stall only the head
	 * sideband block is dumped, once, so the step sites survive the ring
	 * buffer (run-16 lost every step dump to 1524 lines of wait_idle
	 * full-range dumps). */
	if (kep_dump_ranges >= 2U)
		kep_b1_dump_step(dev, site);
	else
		kep_b1_dump_bar0_ranges(dev, site);
}

/* Run-14: the empirical "what does B1 not write" survey. Dumps the exact
 * ranges of the healthy nouveau-bound capture (evidence/kepler-470/display-
 * state/kepler-display-regs.txt) plus the VPLL0..3 block the capture lacks,
 * in gists/kepler_bar0_read.py's format (offset + 8 words/line, BAR0-absolute)
 * so a B1 site can be diffed word-for-word against the baseline with
 * gists/kepler_range_diff.py. All ranges sit inside kep_bar0 (BAR0
 * 0x600000..0x670000) and are 32-byte aligned; reads are read-only and the
 * same words the out-of-module capture already reads safely. Gated on
 * kep_dump_ranges: ~8k readl (~10 ms) per site, bring-up only. */
struct kep_bar0_range {
	u32 lo;
	u32 hi;
};

static const struct kep_bar0_range kep_b1_capture_ranges[] = {
	{ 0x610000U, 0x610500U }, /* PFB head0 control / OR region */
	{ 0x610ac0U, 0x610b80U },
	{ 0x612200U, 0x613c00U }, /* rgclk + clksor, all four heads / SORs */
	{ 0x614140U, 0x615960U }, /* VPLL0..3 (stride 0x800; capture lacks this) */
	{ 0x616000U, 0x618000U }, /* head-core live regs, all 4 head slots */
	{ 0x619400U, 0x619500U },
	{ 0x61a000U, 0x61a100U },
	{ 0x61c000U, 0x61e000U }, /* SOR power/window region */
	{ 0x640000U, 0x640800U }, /* arm user0: chan ctl + head0 mirror */
	{ 0x660000U, 0x660600U }, /* asy user0: head0 pending mirror */
	{ 0x661000U, 0x661600U }, /* asy user1: base pending */
	{ 0x665000U, 0x665600U }, /* asy user5 */
};

/* kep_dump_ranges=3: the whole display engine block in one dump, exactly the
 * coverage of the bound-healthy baseline capture (tmp/healthy-full, both
 * files: 0x610000:0x620000 plus the two arm windows). Anything narrower leaves gaps,
 * and run-44's remaining candidates (0x616604/0x616614/0x61943c ...) sat in
 * ranges earlier runs happened to skip, so a complete diff is worth the ~2.2k
 * dmesg lines. Dumped once, after the lever battery. */
static const struct kep_bar0_range kep_b1_full_ranges[] = {
	{ 0x610000U, 0x620000U }, /* display engine: caps, heads, SORs, PIOR */
	{ 0x640000U, 0x640800U }, /* arm user0: chan ctl + head0 mirror */
	{ 0x660000U, 0x660600U }, /* asy user0: head0 pending mirror */
};

static void kep_b1_dump_range(struct nv_rs_kms_device *dev, const char *site,
			      u32 lo, u32 hi)
{
	u32 off;

	if (hi > NV_RS_KEP_BAR0_BASE + NV_RS_KEP_BAR0_SIZE)
		return;
	pr_warn("nvidia_rs_modeset: KepB1R %s # range %08x:%08x\n", site, lo, hi);
	for (off = lo; off < hi; off += 32U) {
		void __iomem *base = dev->kep_bar0 + (off - NV_RS_KEP_BAR0_BASE);

		pr_warn("nvidia_rs_modeset: KepB1R %s %08x %08x %08x %08x %08x %08x %08x %08x %08x\n",
			site, off,
			readl(base + 0x00U), readl(base + 0x04U),
			readl(base + 0x08U), readl(base + 0x0cU),
			readl(base + 0x10U), readl(base + 0x14U),
			readl(base + 0x18U), readl(base + 0x1cU));
	}
}

static void kep_b1_dump_bar0_ranges(struct nv_rs_kms_device *dev, const char *site)
{
	const struct kep_bar0_range *r, *end;

	if (!kep_dump_ranges)
		return;
	/* =3 is the exhaustive mode: the same coverage as the bound-healthy
	 * baseline, so one boot's post-commit dump diffs clean (no gaps to
	 * explain later). =1/=2 keep the smaller curated range set. */
	if (kep_dump_ranges >= 3U) {
		r = kep_b1_full_ranges;
		end = kep_b1_full_ranges + ARRAY_SIZE(kep_b1_full_ranges);
	} else {
		r = kep_b1_capture_ranges;
		end = kep_b1_capture_ranges + ARRAY_SIZE(kep_b1_capture_ranges);
	}
	for (; r < end; r++)
		kep_b1_dump_range(dev, site, r->lo, r->hi);
}

/* kep_dump_ranges=2: a dump at every step of the commit path, so one boot
 * bisects which write clears the head's live block instead of one dump per
 * boot. Only the head sideband block is dumped here: it is the range the
 * run-15 stall site showed wiped across all four heads, and keeping the step
 * dumps to 256 lines leaves room for all five sites in the ring buffer. */
static void kep_b1_dump_step(struct nv_rs_kms_device *dev, const char *site)
{
	if (kep_dump_ranges < 2U)
		return;
	kep_b1_dump_range(dev, site, 0x616000U, 0x618000U);
}
static bool nvdisp_poll_eq(void __iomem *reg, u32 want, u32 tries)
{
	while (tries--) {
		if (readl(reg) == want)
			return true;
		usleep_range(200, 500);
	}
	return false;
}

/* Run-11 commit kick + wait with the discriminator battery attached. On a
 * wait_idle timeout dump the channel, the head/base mirror windows and the
 * raster position, ack any pending super request when kep_super_ack is set,
 * then retry the wait once and report whether the stall cleared. Both the
 * core and base channels go through here so the two paths cannot drift. */
static bool kep_b1_wait_idle_disc(struct nv_rs_kms_device *dev, u32 ctrl,
				  const char *label,
				  struct nv_rs_modeset_dma_buf *pb, u32 put)
{
	void __iomem *user = dev->kep_bar0 + NV_KEP_CH_USER + ctrl * 0x1000U;
	bool ok = false;
	u32 tries;
	/* A bring-up run (kep_dump_ranges) wants the full 3 s window plus the
	 * dumps; a KMS run only needs a bounded diagnostic, because the commit
	 * is judged by the applied mirror (see kms_kepler_b1_commit_head). */
	const u32 tries_max = kep_dump_ranges ? 2000U : 100U;

	/* The channel drains the UPDATE word only after the supervisor
	 * handshake completes, so service any pending super request while
	 * waiting. Run-11 treated the drain as an independent completion
	 * signal, never ran the handshake, and pinned here. */
	for (tries = 0; tries < tries_max; tries++) {
		if (readl(user + 4U) == put) {
			ok = true;
			break;
		}
		if (kep_super_ack)
			kep_super_service(dev);
		usleep_range(1000, 2000);
	}
	if (ok)
		return true;

	kep_b1_busy_warn(dev, ctrl, label, pb, put);
	kep_rgpos_probe(dev, label);
	kep_b1_stall_dump(dev, label);
	return false;
}

static bool nvdisp_pb_wait_idle(void __iomem *ch_ctrl, u32 target_put)
{
	if (!ch_ctrl)
		return true;
	/* GET can be ahead of target only by wrapping to a new lap, which
	 * happens exactly when a disable batch starts at a low PUT while
	 * the engine is still finishing the previous lap.  Treating that
	 * as "already consumed" let the disable return before the batch
	 * ran, so wait for the counters to meet. */
	return nvdisp_poll_eq(ch_ctrl + 4U, target_put, 200U);
}

/* GET == PUT only says that the channel has read its methods; a non-tearing UPDATE takes effect at the next
 * frame. The window has let go of its surface when the armed surface is zero. At least 100 ms: two frames at 24 Hz.
 * stock divergence SD-53: stock asks RM, and forces a stuck channel idle. */
static bool nvdisp_win_wait_off(struct nv_rs_kms_device *dev, void __iomem *win_ctrl)
{
	u32 iso0 = dev->caps.window_channel_class >= 0xc97eU ? NVDISP_WIN_SET_SURF_LO_ISO0 :
							       NVDISP_WIN_SET_CTX_DMA_ISO0;

	return nvdisp_poll_eq(win_ctrl + NVDISP_WIN_ARMED + iso0, 0U, 500U);
}

static bool kms_hw_window_usable(const struct nv_rs_kms_device *dev, u32 head)
{
	return dev->win_ready[head] && dev->win_pb[head].cpu_va;
}

static void kms_hw_push_window_off(struct nv_rs_kms_device *dev, u32 head)
{
	bool addr = dev->caps.window_channel_class >= 0xc97eU;

	nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
			addr ? NVDISP_WIN_SET_SURF_HI_ISO0 : NVDISP_WIN_SET_CTX_DMA_ISO0, 0U);
	nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
			addr ? NVDISP_WIN_SET_SURF_LO_ISO0 : NVDISP_WIN_SET_OFFSET_ISO0, 0U);
}

static void kms_hw_kick_window_update(struct nv_rs_kms_device *dev, u32 head, void __iomem *win_ctrl, bool win_off)
{
	struct nv_rs_kms_head_state *hs = &dev->heads[head];

	/* stock divergence SD-51: no SW_SET_MCLK_SWITCH around the UPDATE when a surface comes or goes. */
	nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head], NVDISP_WIN_UPDATE, 0x1U);
	nvdisp_pb_kickoff(win_ctrl, dev->win_put[head]);
	/* Set when sent, not when latched: after a timed out wait the methods are still in the ring. */
	hs->hw_win_off = win_off;
	hs->hw_win_off_unconfirmed = win_off;
}

/* Turns the window of a head off before the core detaches the head, as stock does (580.178.04 nvkms-evo.c
 * nvEvoDetachConnector -> BlankHeadEvo). DRM frees the framebuffer after a disable, and the window would keep it armed.
 * The window keeps its owner: stock writes it only in EvoInitWindowMapping3 (nvkms-evo3.c:1268), because a window must
 * not change heads while its head is active (nvkms-modeset.c:3471).
 * stock divergence SD-89: two updates where stock interlocks them. The head is detached even when the window does not
 * go off in time, because that is what ends its scanout. */
static void kms_hw_detach_window(struct nv_rs_kms_device *dev, u32 head)
{
	void __iomem *win_ctrl = dev->disp_bar0 + 0x10000U + head * NV_UDISP_CHANNEL_STRIDE;
	struct nv_rs_kms_head_state *hs = &dev->heads[head];

	if (!kms_hw_window_usable(dev, head))
		return;
	if (!hs->hw_win_off &&
	    nvdisp_pb_make_room(win_ctrl, &dev->win_pb[head], &dev->win_put[head], NVDISP_WIN_COMMIT_BYTES)) {
		kms_hw_push_window_off(dev, head);
		kms_hw_kick_window_update(dev, head, win_ctrl, true);
	}
	if (hs->hw_win_off && hs->hw_win_off_unconfirmed)
		hs->hw_win_off_unconfirmed = !nvdisp_pb_wait_idle(win_ctrl, dev->win_put[head]) ||
					     !nvdisp_win_wait_off(dev, win_ctrl);
	if (!hs->hw_win_off || hs->hw_win_off_unconfirmed)
		pr_warn_ratelimited("nvidia_rs_modeset: head %u: window not off before the detach (put=%u get=0x%08x)\n",
				    head, dev->win_put[head], readl(win_ctrl + 0x004U));
}

static u32 kms_sor_protocol_for_conn(u32 conn_type)
{
	switch (conn_type) {
	case NV_RS_KMS_CONN_HDMI:
	case NV_RS_KMS_CONN_DVI:
		return NVDISP_SOR_PROTO_SINGLE_TMDS_A;
	case NV_RS_KMS_CONN_DP:
	case NV_RS_KMS_CONN_EDP:
	default:
		return NVDISP_SOR_PROTO_DP_A;
	}
}

/* Issues NV0073_CTRL_CMD_DFP_ASSIGN_SOR (0x00731152, 80 bytes, REA nvAssignSOREvo &
 * RefreshSORAssignments) so GSP-RM assigns the SOR crossbar for `dpy_id`, and returns
 * the assigned primary SOR index from `sorAssignList[4]` at +0x28 (stride 8:
 * `{ u32 displayMask, u32 sorType }`, sorType 1=primary / 2=secondary), or `fallback`. */
static u32 kms_assign_sor_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, u32 fallback)
{
	u8 params[80];
	u32 st, sor;

	if (!dev || !dev->h_client || dpy_id == 0)
		return fallback;
	memset(params, 0, sizeof(params));
	/* +0x00 subDeviceInstance = 0, +0x04 displayId = dpy_id, +0x08 sorExcludeMask = 0 */
	memcpy(params + 4, &dpy_id, sizeof(dpy_id));
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DFP_ASSIGN_SOR, params, sizeof(params));
	if (st != 0)
		return fallback;
	for (sor = 0; sor < 4U; sor++) {
		u32 dpy_mask = 0, sor_type = 0;

		memcpy(&dpy_mask, params + 0x28 + sor * 8U, sizeof(dpy_mask));
		memcpy(&sor_type, params + 0x2c + sor * 8U, sizeof(sor_type));
		if ((dpy_mask & dpy_id) == dpy_id && (sor_type == 1U || sor_type == 2U))
			return sor;
	}
	return fallback;
}

/* Issues NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_SINK_CAPS (0x00730293, 12 bytes, REA
 * _nv003229kms / _nv025547rm) so GSP-RM configures SCDC/scrambling (>340 MHz) and
 * FRL limits from the sink's HF-VSDB/HF-SCDB before HDMI modeset. */
static bool kms_set_hdmi_sink_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				       const struct nv_rs_kms_hdmi_sink *sink)
{
	u8 params[12];
	u32 caps, st;
	bool gpu_frl;

	if (!dev || !dev->caps.is_gsp_rm || !dev->h_client ||
	    !is_power_of_2(dpy_id))
		return true;
	gpu_frl = (dev->caps.core_channel_class >= 0xc67dU);
	caps = kms_pack_hdmi_sink_caps(sink, gpu_frl);
	memset(params, 0, sizeof(params));
	/* +0x00 u32 subDeviceInstance = 0, +0x04 u32 displayId, +0x08 u32 caps */
	memcpy(params + 4, &dpy_id, sizeof(dpy_id));
	memcpy(params + 8, &caps, sizeof(caps));
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS,
			    params, sizeof(params));
	if (st != 0U) {
		kms_fail(st, "HDMI sink caps (0x%x) for display 0x%x: RM status 0x%x",
			 caps, dpy_id, st);
		return false;
	}
	return true;
}

/* Validates the current (non-pending) HDMI sink snapshot against `tmds_hz` and
 * publishes SET_HDMI_SINK_CAPS to GSP-RM while holding `kms_dp_aux_mutex`.
 * Returns 0 on success, -EBUSY when a newer hotplug/connector observation is
 * pending or arrives during publication, -EINVAL when sink caps disallow
 * `tmds_hz`, and -EIO when RM refuses SET_HDMI_SINK_CAPS for a mode requiring
 * >340 MHz scrambling or FRL. */
static int kms_hdmi_validate_and_publish_locked(struct nv_rs_kms_device *dev,
						u32 dpy_id, u64 tmds_hz,
						u32 *out_gen)
{
	struct nv_rs_kms_hdmi_sink hdmi_sink;
	u32 obs_gen = 0U;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	if (!kms_hdmi_sink_load_current(dev, dpy_id, &hdmi_sink, &obs_gen)) {
		kms_fail(0, "HDMI display 0x%x: sink observation pending, retry commit",
			 dpy_id);
		return -EBUSY;
	}
	if (tmds_hz != 0ULL &&
	    !kms_hdmi_mode_allowed(&hdmi_sink, dev->caps.core_channel_class,
				   tmds_hz)) {
		kms_fail(0, "HDMI display 0x%x rejected: sink caps disallow tmds %llu Hz (scdc=%u max_tmds=%u MHz frl=%u)",
			 dpy_id, (unsigned long long)tmds_hz,
			 hdmi_sink.scdc_present ? 1U : 0U,
			 hdmi_sink.max_tmds_mhz,
			 hdmi_sink.max_frl_rate);
		return -EINVAL;
	}
	if (hdmi_sink.probed) {
		bool caps_ok = kms_set_hdmi_sink_caps_gsp(dev, dpy_id, &hdmi_sink);

		/* Only modes > 340 MHz depend on RM accepting SCDC/scrambling/FRL caps;
		 * standard HDMI 1.4 modes (<= 340 MHz) log the refusal and continue. */
		if (!caps_ok && (tmds_hz == 0ULL || tmds_hz > KMS_HDMI_14_MAX_TMDS_HZ))
			return -EIO;
	}
	if (!kms_hdmi_obs_gen_matches(dev, dpy_id, obs_gen)) {
		kms_fail(0, "HDMI display 0x%x: sink observation changed during caps publish, retry commit",
			 dpy_id);
		return -EBUSY;
	}
	if (out_gen)
		*out_gen = obs_gen;
	return 0;
}

/* Pre-commit HDMI sink-caps gate run before head quiesce or audio teardown so
 * a pending hotplug observation (-EBUSY), downgraded sink (-EINVAL), or RM
 * refusal of required >340 MHz caps (-EIO) never mutes active outgoing audio. */
static int kms_hdmi_precheck_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				 u64 tmds_hz)
{
	int rc;

	if (!dev || !dev->caps.is_gsp_rm || !dev->h_client ||
	    !is_power_of_2(dpy_id))
		return 0;
	mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
	rc = kms_hdmi_validate_and_publish_locked(dev, dpy_id, tmds_hz, NULL);
	mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
	return rc;
}

/* Issues NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_ENABLE (0x00730273, 12 bytes, REA
 * nvDpyUpdateHdmiPreModesetEvo). Returns 0 on success, -EINVAL on invalid
 * arguments, or -EIO on RM refusal. */
static int kms_set_hdmi_enable_rm(struct nv_rs_kms_device *dev, u32 dpy_id,
				  bool enable)
{
	u8 params[12];
	u32 st;

	if (!dev || !dev->h_client || dpy_id == 0U)
		return -EINVAL;
	memset(params, 0, sizeof(params));
	/* +0x00 u8 subDeviceInstance = 0, +0x04 u32 displayId, +0x08 u8 enable */
	memcpy(params + 4, &dpy_id, sizeof(dpy_id));
	params[8] = enable ? 1U : 0U;
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE,
			    params, sizeof(params));
	if (st != 0U) {
		kms_fail(st, "HDMI %s of display 0x%x: RM status 0x%x",
			 enable ? "enable" : "disable", dpy_id, st);
		return -EIO;
	}
	return 0;
}

static void kms_hdmi_unlock_aux(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
}

static void kms_hdmi_rollback_disable_locked(struct nv_rs_kms_device *dev,
					     u32 dpy_id, const char *reason,
					     int rc)
{
	if (kms_set_hdmi_enable_rm(dev, dpy_id, false) != 0) {
		dev->hdmi_pending_disable_mask |= dpy_id;
		kms_fail(0, "HDMI display 0x%x: rollback disable failed (%s, rc=%d)",
			 dpy_id, reason, rc);
	} else {
		dev->hdmi_pending_disable_mask &= ~dpy_id;
	}
}

/* Issues NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_ENABLE (0x00730273, 12 bytes, REA
 * nvDpyUpdateHdmiPreModesetEvo) before Core modeset kickoff on HDMI connectors.
 * On GSP-RM with a single displayId bit, acquires the per-display AUX mutex
 * across snapshot/generation check, revalidation against `tmds_hz`,
 * SET_HDMI_SINK_CAPS publication, SET_HDMI_ENABLE, and a post-enable
 * observation-generation recheck. When `out_aux_held != NULL` and this call
 * returns 0, keeps the AUX mutex held (`*out_aux_held = true`) so the caller
 * can hold it through FRL training and the Core modeset kickoff before
 * releasing it with `kms_hdmi_unlock_aux()`. Returns 0 on success, -EBUSY when
 * a newer sink observation is pending or arrives during enable (rolling back
 * SET_HDMI_ENABLE(0) and recording `hdmi_pending_disable_mask` if the rollback
 * itself fails), -EINVAL when sink caps disallow `tmds_hz`, or -EIO on RM
 * refusal. */
static int kms_enable_hdmi_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
			       bool enable, u64 tmds_hz, bool *out_aux_held)
{
	int rc;

	if (out_aux_held)
		*out_aux_held = false;
	if (!dev || !dev->h_client || dpy_id == 0U)
		return -EINVAL;

	if (enable && dev->caps.is_gsp_rm && is_power_of_2(dpy_id)) {
		u32 obs_gen = 0U;

		mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
		rc = kms_hdmi_validate_and_publish_locked(dev, dpy_id, tmds_hz,
							  &obs_gen);
		if (rc != 0) {
			mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
			return rc;
		}
		rc = kms_set_hdmi_enable_rm(dev, dpy_id, true);
		if (rc != 0) {
			mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
			return rc;
		}
		if (!kms_hdmi_obs_gen_matches(dev, dpy_id, obs_gen)) {
			kms_fail(0, "HDMI enable for display 0x%x aborted: sink observation changed during enable",
				 dpy_id);
			kms_hdmi_rollback_disable_locked(dev, dpy_id,
							 "observation changed",
							 -EBUSY);
			mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
			return -EBUSY;
		}
		dev->hdmi_pending_disable_mask &= ~dpy_id;
		if (out_aux_held)
			*out_aux_held = true;
		else
			mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
		return 0;
	}

	if (!enable && dev->caps.is_gsp_rm && is_power_of_2(dpy_id)) {
		mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
		rc = kms_set_hdmi_enable_rm(dev, dpy_id, false);
		if (rc == 0)
			dev->hdmi_pending_disable_mask &= ~dpy_id;
		mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
		return rc;
	}

	rc = kms_set_hdmi_enable_rm(dev, dpy_id, enable);
	if (rc == 0)
		dev->hdmi_pending_disable_mask &= ~dpy_id;
	return rc;
}

/* Retries any unconfirmed rollback SET_HDMI_ENABLE(0) recorded in
 * `dev->hdmi_pending_disable_mask` (excluding `skip_dpy_mask`). Caller holds
 * `dev->commit_lock` (or runs during final device teardown). */
static bool kms_hdmi_drain_pending_disable(struct nv_rs_kms_device *dev,
					   u32 skip_dpy_mask)
{
	u32 pending;
	bool all_ok = true;
	u32 bit;

	if (!dev || !dev->h_client)
		return true;
	pending = dev->hdmi_pending_disable_mask & ~skip_dpy_mask;
	for (bit = 0; bit < 32U && pending != 0U; bit++) {
		u32 dpy = 1U << bit;

		if (!(pending & dpy))
			continue;
		pending &= ~dpy;
		if (kms_enable_hdmi_gsp(dev, dpy, false, 0ULL, NULL) != 0)
			all_ok = false;
	}
	return all_ok;
}

/* Waits for RM to report the Core channel idle, as stock nvEvoIsChannelIdleC3. Until then the
 * new SOR route is not live and RM refuses packet and audio controls for it. A failed query and a
 * timeout are logged, as in stock's GetChannelState and EvoInitWindowMapping3 (580.178.04
 * nvkms-evo3.c): the refusals that follow do not say that the Core update is what hangs. */
static bool kms_wait_core_idle_gsp(struct nv_rs_kms_device *dev)
{
	u32 tries, st, state = 0U;

	for (tries = 0; tries < 250U; tries++) {
		/* subDevice, channelClass, channelInstance, bIsChannelInDebugMode, channelState */
		u32 params[5] = { 0, dev->caps.core_channel_class };

		st = kms_rm_control(dev->h_client, NV_KMS_H_NVDISPLAY,
				    NVC370_CMD_GET_CHANNEL_INFO, params, sizeof(params));
		if (st != 0U) {
			kms_fail(st, "Core channel state query: RM status 0x%x", st);
			return false;
		}
		state = params[4];
		if (state == 1U) /* STATE_IDLE */
			return true;
		usleep_range(1000, 2000);
	}
	kms_fail(-ETIMEDOUT, "timed out waiting for the Core channel to go idle (state 0x%x)", state);
	return false;
}

/* SET_OD_PACKET (60 bytes): the packet starts at +0x15, after the bUsePsrHead byte.
 * [D] 580.178.04 source: NV0073_CTRL_SPECIFIC_SET_OD_PACKET_PARAMS in
 * ctrl0073specific.h:805-819 (ID 0x730288, packet limit 36 bytes); stock callers
 * hdmiPacketWrite0073() and nvkms-hdmi.c:704-731. RM handler: _nv025553rm. */
static u32 kms_set_od_packet_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, u32 head,
				 const u8 *pkt, u32 len)
{
	u8 params[60] = { 0 };
	/* subDevice, displayId, transmitControl = ENABLE (every frame), packetSize, targetHead */
	u32 hdr[5] = { 0, dpy_id, 1U, len, head };

	memcpy(params, hdr, sizeof(hdr));
	memcpy(params + 0x15, pkt, len);
	return kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			      NV0073_CMD_SPECIFIC_SET_OD_PACKET, params, sizeof(params));
}

/* Without an AVI InfoFrame a sink may decode the link as DVI and show the guard band. */
static void kms_send_hdmi_packets_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, u32 head)
{
	/* AVI v2, 13 bytes, checksum 0x6f: RGB, no VIC, default range. */
	static const u8 avi[17] = { 0x82, 0x02, 0x0d, 0x6f };
	/* General Control Packet: clear AVMUTE. */
	static const u8 gcp[10] = { 0x03, 0x00, 0x00, 0x10 };
	u32 st_avi = kms_set_od_packet_gsp(dev, dpy_id, head, avi, sizeof(avi));
	u32 st_gcp = kms_set_od_packet_gsp(dev, dpy_id, head, gcp, sizeof(gcp));

	if (st_avi || st_gcp)
		pr_warn_ratelimited("nvidia_rs_modeset: head %u HDMI packets failed (avi=0x%x gcp=0x%x)\n",
				    head, st_avi, st_gcp);
}

/* Locate the GPU's sibling function-1 HDA audio PCI device (if present) so
 * runtime PM keeps it awake while RM writes the ELD buffer (matching stock
 * nvkms-hdmi.c:RmSetELDAudioCaps + NV2080_CTRL_CMD_OS_UNIX_AUDIO_DYNAMIC_POWER). */
static struct pci_dev *kms_hda_sibling_get(struct nv_rs_kms_device *dev)
{
	struct device *os_dev;
	struct pci_dev *gpu_pdev, *hda_pdev;

	if (!dev || !dev->caps.os_device_ptr)
		return NULL;
	os_dev = (struct device *)dev->caps.os_device_ptr;
	if (!dev_is_pci(os_dev))
		return NULL;
	gpu_pdev = to_pci_dev(os_dev);
	if (!gpu_pdev->bus)
		return NULL;
	hda_pdev = pci_get_slot(gpu_pdev->bus,
				PCI_DEVFN(PCI_SLOT(gpu_pdev->devfn), 1));
	if (!hda_pdev)
		return NULL;
	if ((hda_pdev->class >> 8) != PCI_CLASS_MULTIMEDIA_HD_AUDIO) {
		pci_dev_put(hda_pdev);
		return NULL;
	}
	return hda_pdev;
}

/* Issues NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM (0x00730275, 12 bytes,
 * ctrl0073specific.h: u8 subDeviceInstance, pad[3], u32 displayId, u8 mute, pad[3]). */
static u32 kms_set_hdmi_audio_mute_gsp(struct nv_rs_kms_device *dev,
				       u32 dpy_id, bool mute)
{
	u8 params[12];

	if (!dev || !dev->h_client || dpy_id == 0)
		return 0;
	memset(params, 0, sizeof(params));
	memcpy(params + 4, &dpy_id, sizeof(dpy_id));
	params[8] = mute ? 1U : 0U;
	return kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			      NV0073_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM,
			      params, sizeof(params));
}

/* Issues NV0073_CTRL_CMD_DP_SET_AUDIO_MUTESTREAM (0x00731359, 12 bytes,
 * ctrl0073dp.h: u32 subDeviceInstance, u32 displayId, u32 mute). */
static u32 kms_set_dp_audio_mute_gsp(struct nv_rs_kms_device *dev,
				     u32 dpy_id, bool mute)
{
	u32 params[3];

	if (!dev || !dev->h_client || dpy_id == 0)
		return 0;
	params[0] = 0U;
	params[1] = dpy_id;
	params[2] = mute ? 1U : 0U;
	return kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			      NV0073_CMD_DP_SET_AUDIO_MUTESTREAM,
			      params, sizeof(params));
}

/* Issues NV0073_CTRL_CMD_DFP_SET_AUDIO_ENABLE (0x00731150, 12 bytes,
 * ctrl0073dfp.h: u32 subDeviceInstance, u32 displayId, u8 enable, pad[3]). */
static u32 kms_set_dfp_audio_enable_gsp(struct nv_rs_kms_device *dev,
					u32 dpy_id, bool enable)
{
	u8 params[12];

	if (!dev || !dev->h_client || dpy_id == 0)
		return 0;
	memset(params, 0, sizeof(params));
	memcpy(params + 4, &dpy_id, sizeof(dpy_id));
	params[8] = enable ? 1U : 0U;
	return kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			      NV0073_CMD_DFP_SET_AUDIO_ENABLE,
			      params, sizeof(params));
}

/* Issues NV0073_CTRL_CMD_DFP_SET_ELD_AUDIO_CAPS (0x00731144, 120 bytes,
 * ctrl0073dfp.h: subDeviceInstance, displayId, numELDSize, bufferELD[96],
 * maxFreqSupported, ctrl(bit0=PD, bit1=ELDV), deviceEntry). */
static u32 kms_set_eld_audio_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				      const u8 *eld, u32 eld_len, u32 max_freq,
				      u32 ctrl, u32 device_entry)
{
	u8 params[120];
	struct pci_dev *hda_pdev;
#ifdef __KERNEL__
	struct device *hda_codecs[8] = { NULL };
	unsigned int n_codecs = 0U;
#endif
	u32 clamped_len = min_t(u32, eld_len, NV_RS_KMS_ELD_MAX_BYTES);
	u32 st;

	if (!dev || !dev->h_client || dpy_id == 0)
		return 0;
	memset(params, 0, sizeof(params));
	/* +0x00 subDeviceInstance = 0 */
	memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
	if ((ctrl & 0x2U) && eld && clamped_len > 0U) {
		memcpy(params + 0x08, &clamped_len, sizeof(clamped_len));
		memcpy(params + 0x0c, eld, clamped_len);
		memcpy(params + 0x6c, &max_freq, sizeof(max_freq));
	}
	memcpy(params + 0x70, &ctrl, sizeof(ctrl));
	memcpy(params + 0x74, &device_entry, sizeof(device_entry));

	hda_pdev = kms_hda_sibling_get(dev);
	if (hda_pdev) {
		int pm_rc = pm_runtime_resume_and_get(&hda_pdev->dev);

		if (pm_rc < 0) {
			pci_dev_put(hda_pdev);
			return 0x00000059U; /* NV_ERR_OPERATING_SYSTEM */
		}
#ifdef __KERNEL__
		n_codecs = nv_rs_modeset_audio_dynamic_power_get(
			hda_pdev, hda_codecs,
			(unsigned int)(sizeof(hda_codecs) / sizeof(hda_codecs[0])));
#endif
	}

	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS,
			    params, sizeof(params));

	if (hda_pdev) {
#ifdef __KERNEL__
		if (n_codecs > 0U)
			nv_rs_modeset_audio_dynamic_power_put(hda_codecs, n_codecs);
#endif
		pm_runtime_put_autosuspend(&hda_pdev->dev);
		pci_dev_put(hda_pdev);
	}
	return st;
}

static void kms_audio_disable_head(struct nv_rs_kms_device *dev,
				   struct nv_rs_kms_head_state *hs,
				   bool pre_modeset)
{
	u32 dpy_id, conn_type, mask;

	if (!dev || !hs)
		return;
	if (hs->hw_audio_active && hs->hw_audio_dpy_id != 0U) {
		hs->hw_audio_cleanup_dpy_id = hs->hw_audio_dpy_id;
		hs->hw_audio_cleanup_conn_type = hs->hw_audio_conn_type;
		hs->hw_audio_cleanup_mask |= NV_KMS_AUDIO_CLEANUP_ELD |
					     NV_KMS_AUDIO_CLEANUP_MUTE;
		if (hs->hw_audio_conn_type == NV_RS_KMS_CONN_DP)
			hs->hw_audio_cleanup_mask |= NV_KMS_AUDIO_CLEANUP_DP_DISABLE;
		hs->hw_audio_active = false;
		hs->hw_audio_dpy_id = 0U;
		hs->hw_audio_conn_type = NV_RS_KMS_CONN_UNKNOWN;
		hs->hw_audio_eld_len = 0U;
		hs->hw_audio_max_freq = 0U;
	}

	mask = hs->hw_audio_cleanup_mask;
	dpy_id = hs->hw_audio_cleanup_dpy_id;
	conn_type = hs->hw_audio_cleanup_conn_type;
	if (mask == 0U || dpy_id == 0U)
		return;

	/* Stock nvkms-hdmi.c:nvHdmiDpEnableDisableAudio(FALSE): invalidate ELD
	 * first (PD=1,ELDV=0 pre-modeset or PD=0,ELDV=0 on power-off/detach),
	 * then mute/disable stream on DP or mute stream on HDMI. Clear each
	 * pending bit only once RM confirms it so failed controls are retried.
	 * During pre-modeset (`pre_modeset == true`), PD stays asserted (ctrl=1),
	 * so retain NV_KMS_AUDIO_CLEANUP_ELD until either kms_audio_enable_head
	 * succeeds or a final disable sends ctrl=0 (PD=0,ELDV=0). */
	if ((mask & NV_KMS_AUDIO_CLEANUP_ELD) &&
	    kms_set_eld_audio_caps_gsp(dev, dpy_id, NULL, 0U, 0U,
				       pre_modeset ? 0x1U : 0x0U, 0U) == 0U &&
	    !pre_modeset)
		mask &= ~NV_KMS_AUDIO_CLEANUP_ELD;

	if (conn_type == NV_RS_KMS_CONN_DP) {
		if ((mask & NV_KMS_AUDIO_CLEANUP_MUTE) &&
		    kms_set_dp_audio_mute_gsp(dev, dpy_id, true) == 0U)
			mask &= ~NV_KMS_AUDIO_CLEANUP_MUTE;
		if ((mask & NV_KMS_AUDIO_CLEANUP_DP_DISABLE) &&
		    kms_set_dfp_audio_enable_gsp(dev, dpy_id, false) == 0U)
			mask &= ~NV_KMS_AUDIO_CLEANUP_DP_DISABLE;
	} else if (conn_type == NV_RS_KMS_CONN_HDMI) {
		if ((mask & NV_KMS_AUDIO_CLEANUP_MUTE) &&
		    kms_set_hdmi_audio_mute_gsp(dev, dpy_id, true) == 0U)
			mask &= ~NV_KMS_AUDIO_CLEANUP_MUTE;
		mask &= ~NV_KMS_AUDIO_CLEANUP_DP_DISABLE;
	} else {
		mask = 0U;
	}

	hs->hw_audio_cleanup_mask = mask;
	if (mask == 0U) {
		hs->hw_audio_cleanup_dpy_id = 0U;
		hs->hw_audio_cleanup_conn_type = NV_RS_KMS_CONN_UNKNOWN;
	}
}

static void kms_audio_enable_head(struct nv_rs_kms_device *dev, u32 head,
				  struct nv_rs_kms_head_state *hs,
				  const struct nv_rs_kms_head_commit *commit)
{
	u32 st_stream = 0U, st_eld = 0U, progressed_mask = 0U;
	u32 max_freq, i;

	if (!dev || !hs || !commit || commit->dpy_id == 0U)
		return;
	if (commit->audio_eld_len == 0U ||
	    (commit->connector_type != NV_RS_KMS_CONN_HDMI &&
	     commit->connector_type != NV_RS_KMS_CONN_DP)) {
		/* Incoming commit owns commit->dpy_id without audio: drain or adopt
		 * any leftover display-scoped audio obligations from other heads so
		 * later disables on this head do not leave them orphaned. */
		for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
			struct nv_rs_kms_head_state *other = &dev->heads[i];

			if (other == hs)
				continue;
			if ((other->hw_audio_active &&
			     other->hw_audio_dpy_id == commit->dpy_id) ||
			    (other->hw_audio_cleanup_mask != 0U &&
			     other->hw_audio_cleanup_dpy_id == commit->dpy_id)) {
				kms_audio_disable_head(dev, other, false);
				if (other->hw_audio_cleanup_mask != 0U &&
				    other->hw_audio_cleanup_dpy_id == commit->dpy_id &&
				    (hs->hw_audio_cleanup_mask == 0U ||
				     hs->hw_audio_cleanup_dpy_id == commit->dpy_id)) {
					hs->hw_audio_cleanup_dpy_id = other->hw_audio_cleanup_dpy_id;
					hs->hw_audio_cleanup_conn_type =
						other->hw_audio_cleanup_conn_type;
					hs->hw_audio_cleanup_mask |= other->hw_audio_cleanup_mask;
					other->hw_audio_cleanup_mask = 0U;
					other->hw_audio_cleanup_dpy_id = 0U;
					other->hw_audio_cleanup_conn_type = NV_RS_KMS_CONN_UNKNOWN;
				}
			}
		}
		return;
	}

	if ((hs->hw_audio_active && hs->hw_audio_dpy_id != commit->dpy_id) ||
	    (hs->hw_audio_cleanup_mask != 0U &&
	     hs->hw_audio_cleanup_dpy_id != commit->dpy_id)) {
		kms_audio_disable_head(dev, hs, false);
		/* Keep unresolved cleanup associated with the previous display
		 * rather than overwriting its display ID or clearing source heads. */
		if (hs->hw_audio_cleanup_mask != 0U &&
		    hs->hw_audio_cleanup_dpy_id != commit->dpy_id)
			return;
	}

	/* Retiring/handing off the same connector to another head transfers any active
	 * or pending cleanup obligations to this head before clearing the previous head,
	 * so an immediate enable failure here never drops outstanding teardown work. */
	for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
		struct nv_rs_kms_head_state *other = &dev->heads[i];

		if (other == hs)
			continue;
		if (other->hw_audio_active && other->hw_audio_dpy_id == commit->dpy_id) {
			progressed_mask |= NV_KMS_AUDIO_CLEANUP_ELD | NV_KMS_AUDIO_CLEANUP_MUTE;
			if (other->hw_audio_conn_type == NV_RS_KMS_CONN_DP)
				progressed_mask |= NV_KMS_AUDIO_CLEANUP_DP_DISABLE;
			other->hw_audio_active = false;
			other->hw_audio_dpy_id = 0U;
			other->hw_audio_conn_type = NV_RS_KMS_CONN_UNKNOWN;
			other->hw_audio_eld_len = 0U;
			other->hw_audio_max_freq = 0U;
		}
		if (other->hw_audio_cleanup_mask != 0U &&
		    other->hw_audio_cleanup_dpy_id == commit->dpy_id) {
			progressed_mask |= other->hw_audio_cleanup_mask;
			other->hw_audio_cleanup_mask = 0U;
			other->hw_audio_cleanup_dpy_id = 0U;
			other->hw_audio_cleanup_conn_type = NV_RS_KMS_CONN_UNKNOWN;
		}
	}

	/* If this display already had active audio (e.g. live ELD refresh), retain
	 * full teardown obligations if the refresh fails partway through. */
	if (hs->hw_audio_active && hs->hw_audio_dpy_id == commit->dpy_id) {
		progressed_mask |= NV_KMS_AUDIO_CLEANUP_ELD | NV_KMS_AUDIO_CLEANUP_MUTE;
		if (hs->hw_audio_conn_type == NV_RS_KMS_CONN_DP)
			progressed_mask |= NV_KMS_AUDIO_CLEANUP_DP_DISABLE;
	}

	max_freq = (commit->audio_max_freq >= 1U && commit->audio_max_freq <= 7U) ?
		   (u32)commit->audio_max_freq : 3U;

	/* Stock nvkms-hdmi.c:nvHdmiDpEnableDisableAudio(TRUE): unmute/enable
	 * audio stream, then push ELD with PD=1 | ELDV=1 (0x3). Mark audio
	 * active only after every required control succeeds; record any
	 * partial progress in hw_audio_cleanup_mask so teardown/retries undo it. */
	if (commit->connector_type == NV_RS_KMS_CONN_HDMI) {
		st_stream = kms_set_hdmi_audio_mute_gsp(dev, commit->dpy_id, false);
		if (st_stream == 0U)
			progressed_mask |= NV_KMS_AUDIO_CLEANUP_MUTE;
	} else {
		u32 st_en = kms_set_dfp_audio_enable_gsp(dev, commit->dpy_id, true);

		if (st_en == 0U) {
			progressed_mask |= NV_KMS_AUDIO_CLEANUP_DP_DISABLE;
			st_stream = kms_set_dp_audio_mute_gsp(dev, commit->dpy_id, false);
			if (st_stream == 0U)
				progressed_mask |= NV_KMS_AUDIO_CLEANUP_MUTE;
		} else {
			st_stream = st_en;
		}
	}

	if (st_stream == 0U) {
		st_eld = kms_set_eld_audio_caps_gsp(dev, commit->dpy_id,
						    commit->audio_eld,
						    commit->audio_eld_len,
						    max_freq, 0x3U, 0U);
		if (st_eld == 0U)
			progressed_mask |= NV_KMS_AUDIO_CLEANUP_ELD;
	}

	if (st_stream == 0U && st_eld == 0U) {
		hs->hw_audio_active = true;
		hs->hw_audio_dpy_id = commit->dpy_id;
		hs->hw_audio_conn_type = commit->connector_type;
		hs->hw_audio_eld_len = min_t(u8, commit->audio_eld_len,
					     (u8)NV_RS_KMS_ELD_MAX_BYTES);
		memcpy(hs->hw_audio_eld, commit->audio_eld, hs->hw_audio_eld_len);
		hs->hw_audio_max_freq = (u8)max_freq;
		if (hs->hw_audio_cleanup_dpy_id == commit->dpy_id) {
			hs->hw_audio_cleanup_mask = 0U;
			hs->hw_audio_cleanup_dpy_id = 0U;
			hs->hw_audio_cleanup_conn_type = NV_RS_KMS_CONN_UNKNOWN;
		}
		pr_info("nvidia_rs_modeset: head %u %s audio ELD programmed (dpy=0x%x max_freq=%u)\n",
			head,
			commit->connector_type == NV_RS_KMS_CONN_DP ? "DP" : "HDMI",
			commit->dpy_id, max_freq);
	} else {
		hs->hw_audio_active = false;
		hs->hw_audio_dpy_id = 0U;
		hs->hw_audio_conn_type = NV_RS_KMS_CONN_UNKNOWN;
		hs->hw_audio_eld_len = 0U;
		hs->hw_audio_max_freq = 0U;
		if (progressed_mask != 0U) {
			hs->hw_audio_cleanup_dpy_id = commit->dpy_id;
			hs->hw_audio_cleanup_conn_type = commit->connector_type;
			hs->hw_audio_cleanup_mask |= progressed_mask;
		}
		pr_warn_ratelimited("nvidia_rs_modeset: head %u %s audio enable failed (dpy=0x%x stream_rc=0x%x eld_rc=0x%x)\n",
				    head,
				    commit->connector_type == NV_RS_KMS_CONN_DP ? "DP" : "HDMI",
				    commit->dpy_id, st_stream, st_eld);
	}
}

/* Issues NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO (0x0073028b, 56 bytes, REA _nv003197kms)
 * to discover the board-wired SOR sublink protocol (SINGLE_TMDS_A/B, DUAL_TMDS, DP_A/B).
 * Promotes HDMI whose effective TMDS character clock (`pclk * bpc / 8`) exceeds 600 MHz
 * to SOR_PROTOCOL_HDMI_FRL (0xc). */
static u32 kms_query_or_protocol_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				     u32 conn_type, u64 tmds_hz)
{
	u8 params[56];
	u32 proto = kms_sor_protocol_for_conn(conn_type);

	if (conn_type == NV_RS_KMS_CONN_HDMI && tmds_hz > 600000000ULL)
		return NVDISP_SOR_PROTO_HDMI_FRL;

	if (!dev || !dev->h_client || dpy_id == 0)
		return proto;

	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
	if (kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			   NV0073_CMD_SPECIFIC_OR_GET_INFO, params, sizeof(params)) == 0) {
		u32 or_type = 0, or_proto = 0;

		memcpy(&or_type, params + 0x0c, sizeof(or_type));
		memcpy(&or_proto, params + 0x10, sizeof(or_proto));
		if (or_type == 2U) { /* SOR */
			switch (or_proto) {
			case NVDISP_SOR_PROTO_SINGLE_TMDS_A:
			case NVDISP_SOR_PROTO_SINGLE_TMDS_B:
			case NVDISP_SOR_PROTO_DUAL_TMDS:
			case NVDISP_SOR_PROTO_DP_A:
			case NVDISP_SOR_PROTO_DP_B:
				proto = or_proto;
				break;
			default:
				break;
			}
		}
	}
	return proto;
}

/* Issues NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_FRL_CONFIG (0x0073029a, 16 bytes)
 * to train an HDMI 2.1 FRL link for >600 MHz effective TMDS clocks (4K@120/144Hz, 10bpc, 8K).
 * Returns true if FRL training succeeded. */
static bool kms_train_hdmi_frl_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, u64 eff_pclk_hz)
{
	u8 params[16];
	u32 frl_rate;

	if (!dev || !dev->h_client || dpy_id == 0)
		return false;
	frl_rate = kms_hdmi_frl_required_rate(eff_pclk_hz);
	if (frl_rate == 0U)
		return false;
	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
	memcpy(params + 0x08, &frl_rate, sizeof(frl_rate));
	return kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			      NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG,
			      params, sizeof(params)) == 0;
}

/* Issues NV5070_CTRL_CMD_SET_SOR_FLUSH_MODE (0x50700457, 20 bytes, ctrl5070or.h)
 * around DisplayPort link training. Exiting flush mode MUST set bImmediate=1 (+0x09)
 * because RM does not support exit flush in LoadV mode. */
static bool kms_set_sor_flush_mode_gsp(struct nv_rs_kms_device *dev, u32 sor,
				       u32 head, bool enable)
{
	u8 params[20];
	u32 head_mask = (head < NV_RS_KMS_MAX_HEADS) ? (1U << head) : 0U;

	if (!dev || !dev->h_client)
		return false;
	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &sor, sizeof(sor));
	params[0x08] = enable ? 1U : 0U;
	params[0x09] = enable ? 0U : 1U; /* bImmediate=1 required on flush exit */
	memcpy(params + 0x0c, &head_mask, sizeof(head_mask));
	return kms_rm_control(dev->h_client, NV_KMS_H_NVDISPLAY,
			      NV5070_CMD_SET_SOR_FLUSH_MODE, params, sizeof(params)) == 0;
}

static bool kms_dp2x_uhbr_has_rate(u32 uhbr_mask, u32 lanes, u64 req_mbps)
{
	if (lanes != 1U && lanes != 2U && lanes != 4U)
		return false;
	if ((uhbr_mask & 0x1U) && req_mbps <= (38680ULL * lanes) / 4ULL)
		return true;
	if ((uhbr_mask & 0x2U) && req_mbps <= (52220ULL * lanes) / 4ULL)
		return true;
	if ((uhbr_mask & 0x4U) && req_mbps <= (77370ULL * lanes) / 4ULL)
		return true;
	return false;
}

static inline bool kms_dp_head_is_live(const struct nv_rs_kms_device *dev, u32 head)
{
	return dev && head < NV_RS_KMS_MAX_HEADS && dev->heads[head].hw_active;
}

static bool kms_dp2x_run_stages_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				    u32 data, u32 extra_cmd)
{
	static const u32 stages[4] = {
		0x00000003U, /* SETTING_TRUE | SET_PRE_LT  (1 << 1) */
		0x00000005U, /* SETTING_TRUE | SET_CHNL_EQ (2 << 1) */
		0x00000007U, /* SETTING_TRUE | SET_CDS     (3 << 1) */
		0x00000009U, /* SETTING_TRUE | SET_POST_LT (4 << 1) */
	};
	const bool is_fake =
		(extra_cmd & NV0073_DP2X_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION) != 0U;
	u32 i;

	for (i = 0; i < ARRAY_SIZE(stages); i++) {
		u8 params[24];
		u32 cmd = stages[i] | extra_cmd;
		u32 st, err = 0;

		memset(params, 0, sizeof(params));
		memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
		memcpy(params + 0x08, &cmd, sizeof(cmd));
		memcpy(params + 0x0c, &data, sizeof(data));
		st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
				    NV0073_CMD_DP2X_LINK_TRAINING_CTRL,
				    params, sizeof(params));
		memcpy(&err, params + 0x14, sizeof(err));
		/* Stock dp_evoadapter2x.cpp:631-635, 675-785: during fake training (force),
		 * polling short-circuits to success so only RM status != 0 stops the sequence. */
		if (st != 0 || (!is_fake && err != 0))
			return false;
	}
	return true;
}

/* Issues 4-stage NV0073_CTRL_CMD_DP2X_LINK_TRAINING_CTRL (0x00731383, 24 bytes) for
 * Blackwell RTX 50 DP 2.1 UHBR10 / UHBR13.5 / UHBR20 (128b/132b channel coding).
 * Tries each GPU-supported UHBR rate that carries req_mbps on `lanes` in ascending
 * order so a sink lacking an intermediate rate (e.g. UHBR13.5) cleanly falls through
 * to a higher mutually supported rate (e.g. UHBR20). Checks both RM control status
 * and the reply `err` field (+0x14) after every normal stage. On a failed retrain while
 * `head` is live, sends stock fake link training (DONOT_TOGGLE_TRANSMISSION) at the
 * highest supported UHBR rate before leaving flush mode (dp_connectorimpl.cpp:4611,
 * dp_evoadapter2x.cpp:631-635), checking only RM status per stage. Returns true only
 * when SOR flush entry, all four training stages for a candidate rate, and SOR flush
 * exit succeed. */
static bool kms_train_dp2x_uhbr_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				    u32 sor, u32 head, u32 lanes, u64 req_mbps,
				    u32 uhbr_mask)
{
	static const struct {
		u32 mask_bit;
		u32 bw_code;
		u64 max_mbps;
	} uhbr_rates[3] = {
		{ 0x1U, 0x0aU, 38680ULL }, /* UHBR10.0 (~38680 Mbps usable, 4 lanes) */
		{ 0x2U, 0x0bU, 52220ULL }, /* UHBR13.5 (~52220 Mbps usable, 4 lanes) */
		{ 0x4U, 0x0cU, 77370ULL }, /* UHBR20.0 (~77370 Mbps usable, 4 lanes) */
	};
	bool has_candidate = false;
	bool trained = false;
	bool flush_ok;
	u32 max_fake_data = 0U;
	u32 c;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	if (lanes != 1U && lanes != 2U && lanes != 4U)
		return false;

	for (c = 0; c < ARRAY_SIZE(uhbr_rates); c++) {
		if ((uhbr_mask & uhbr_rates[c].mask_bit) != 0U) {
			max_fake_data = ((uhbr_rates[c].bw_code & 0xfU) << 4) | (lanes & 0xfU);
			if (req_mbps <= (uhbr_rates[c].max_mbps * lanes) / 4ULL)
				has_candidate = true;
		}
	}
	if (!has_candidate)
		return false;

	if (!kms_set_sor_flush_mode_gsp(dev, sor, head, true))
		return false;

	for (c = 0; c < ARRAY_SIZE(uhbr_rates); c++) {
		u32 data;

		if (!(uhbr_mask & uhbr_rates[c].mask_bit) ||
		    req_mbps > (uhbr_rates[c].max_mbps * lanes) / 4ULL)
			continue;

		data = ((uhbr_rates[c].bw_code & 0xfU) << 4) | (lanes & 0xfU);
		if (kms_dp2x_run_stages_gsp(dev, dpy_id, data, 0U)) {
			trained = true;
			break;
		}
	}

	if (!trained && kms_dp_head_is_live(dev, head) && max_fake_data != 0U)
		(void)kms_dp2x_run_stages_gsp(dev, dpy_id, max_fake_data,
					      NV0073_DP2X_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION);

	flush_ok = kms_set_sor_flush_mode_gsp(dev, sor, head, false);
	return trained && flush_ok;
}

static inline u32 kms_dp_get_caps_param_size(const struct nv_rs_kms_device *dev)
{
	return (dev && (dev->caps.rm_abi_flags & NV_RS_KMS_ABI_FLAG_GMC)) ?
		NV0073_DP_GET_CAPS_SIZE_620 : NV0073_DP_GET_CAPS_SIZE_580;
}

static inline u32 kms_system_get_active_param_size(const struct nv_rs_kms_device *dev)
{
	return (dev && (dev->caps.rm_abi_flags & NV_RS_KMS_ABI_FLAG_GMC)) ?
		NV0073_SYSTEM_GET_ACTIVE_SIZE_620 : NV0073_SYSTEM_GET_ACTIVE_SIZE_580;
}

/* Queries NV0073_CTRL_CMD_DP_GET_CAPS (0x00731369), trying the R620+ 64-byte layout
 * first and falling back to the R580 60-byte layout so both GSP-RM ABIs succeed. */
static bool kms_query_dp_caps_gsp(struct nv_rs_kms_device *dev, u32 sor,
				  u8 caps_out[NV0073_DP_GET_CAPS_SIZE_620],
				  u32 *out_len)
{
	static const u32 sizes[2] = {
		NV0073_DP_GET_CAPS_SIZE_620,
		NV0073_DP_GET_CAPS_SIZE_580,
	};
	u32 i;

	if (!dev || !dev->h_client || !caps_out || !out_len)
		return false;

	for (i = 0; i < ARRAY_SIZE(sizes); i++) {
		memset(caps_out, 0, NV0073_DP_GET_CAPS_SIZE_620);
		memcpy(caps_out + 0x04, &sor, sizeof(sor));
		if (kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
				   NV0073_CMD_DP_GET_CAPS, caps_out,
				   sizes[i]) == 0) {
			*out_len = sizes[i];
			return true;
		}
	}
	*out_len = 0U;
	return false;
}

/* After a non-zero AUXCH or DP_CTRL, ask whether that display is still up.
 * Burst of 8 per display, then one line a second, so a retry loop cannot flood
 * dmesg and the ~40 ms 0x25 window stays visible. Not called for this query. */
static void kms_dp_log_connect_state(struct nv_rs_kms_device *dev, u32 dpy_id,
				     u32 ctrl_cmd, u32 ctrl_st)
{
	static u32 gate_dpy;
	static u32 gate_n;
	static u64 gate_ns;
	u64 now = ktime_get_boottime_ns();
	u32 st;

	u8 params[16];
	u32 mask = 0U, retry_ms = 0U;

	if (!dev || !dev->h_client || dpy_id == 0U)
		return;
	if (gate_dpy != dpy_id || gate_ns == 0ULL ||
	    now - gate_ns >= 1000000000ULL) {
		gate_dpy = dpy_id;
		gate_n = 0U;
		gate_ns = now ? now : 1ULL;
	}
	if (gate_n >= 8U)
		return;
	gate_n++;
	/* NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE_PARAMS, 16 bytes: displayMask
	 * at +8, retryTimeMs at +12. One display bit in, the connected subset out. */
	memset(params, 0, sizeof(params));
	memcpy(params + 8, &dpy_id, sizeof(dpy_id));
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_SYSTEM_GET_CONNECT_STATE,
			    params, sizeof(params));
	memcpy(&mask, params + 8, sizeof(mask));
	memcpy(&retry_ms, params + 12, sizeof(retry_ms));
	pr_info("nvidia_rs_modeset: DP ctrl 0x%x dpy=0x%x st=0x%x connect_state st=0x%x mask=0x%x dpy_up=%u retry_ms=%u\n",
		ctrl_cmd, dpy_id, ctrl_st, st, mask,
		(mask & dpy_id) ? 1U : 0U, retry_ms);
}

/* Same display and same bytes inside one second: keep the first line. */
static void kms_dp_log_caps(u32 dpy_id, u8 aux_rd, bool ext_block,
			    u8 base_bw, u8 base_lanes, bool base_ok,
			    u8 ext_bw, u8 ext_lanes, bool ext_ok,
			    u32 bw, u32 lanes, bool live)
{
	static u32 last_dpy, last_sig;
	static u64 last_ns;
	u32 sig;
	u64 now = ktime_get_boottime_ns();

	sig = (u32)aux_rd |
	      ((u32)base_bw << 8) | ((u32)base_lanes << 16) |
	      ((u32)ext_bw << 20) | ((u32)ext_lanes << 28) |
	      (base_ok ? 0x2U : 0U) | (ext_ok ? 0x4U : 0U) |
	      (ext_block ? 0x8U : 0U) | (live ? 0x10U : 0U) |
	      (bw << 1);
	if (last_dpy == dpy_id && last_sig == sig && last_ns != 0ULL &&
	    now - last_ns < 1000000000ULL)
		return;
	last_dpy = dpy_id;
	last_sig = sig;
	last_ns = now ? now : 1ULL;
	pr_info("nvidia_rs_modeset: dpy 0x%x DPCD caps: 0x000e=0x%02x ext_block=%s base 0x%02x/0x%02x%s ext 0x%02x/0x%02x%s -> bw 0x%02x lanes %u %s\n",
		dpy_id, aux_rd, ext_block ? "read" : "skipped",
		base_bw, base_lanes, base_ok ? "" : (ext_block ? " (skipped)" : " (read failed)"),
		ext_bw, ext_lanes, ext_ok ? "" : (ext_block ? " (read failed)" : " (skipped)"),
		bw, lanes, live ? "live" : "fake");
}

static int kms_dp_sink_index(u32 dpy_id)
{
	u32 bit;

	if (dpy_id == 0U || (dpy_id & (dpy_id - 1U)) != 0U)
		return -1;
	for (bit = 0; bit < 32U; bit++) {
		if (dpy_id & (1U << bit))
			return (int)bit;
	}
	return -1;
}

static void kms_dp_sink_make_fake(struct nv_rs_kms_dp_sink *slot)
{
	memset(slot, 0, sizeof(*slot));
	slot->state = KMS_DP_SINK_FAKE;
	slot->bw = KMS_DP_FAKE_LINK_BW;
	slot->lanes = KMS_DP_FAKE_LANES;
	slot->dpcd_rev = KMS_DP_FAKE_DPCD_REV;
}

/* Caller holds conn_probe_lock. Generation 0 is reserved so a store can reject
 * an unset observation. */
static u32 kms_dp_sink_bump_obs_locked(struct nv_rs_kms_device *dev, u32 bit)
{
	dev->dp_sink_gen[bit]++;
	if (dev->dp_sink_gen[bit] == 0U)
		dev->dp_sink_gen[bit] = 1U;
	return dev->dp_sink_gen[bit];
}

/* Bump the observation generation under conn_probe_lock. Callers that already
 * sampled connection state under that lock copy the generation out instead. */
static u32 kms_dp_sink_begin_obs(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	int idx = kms_dp_sink_index(dpy_id);
	u32 gen = 0U;

	if (!dev || idx < 0)
		return 0U;
	mutex_lock(&dev->conn_probe_lock);
	gen = kms_dp_sink_bump_obs_locked(dev, (u32)idx);
	mutex_unlock(&dev->conn_probe_lock);
	return gen;
}

static inline bool kms_dp_link_down_test(const struct nv_rs_kms_device *dev, u32 dpy_id)
{
	bool down;

	mutex_lock(&nv_rs_dp_sink_lock);
	down = (dev->dp_link_down_mask & dpy_id) != 0U;
	mutex_unlock(&nv_rs_dp_sink_lock);
	return down;
}

static inline void kms_dp_link_down_set(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	mutex_lock(&nv_rs_dp_sink_lock);
	dev->dp_link_down_mask |= dpy_id;
	mutex_unlock(&nv_rs_dp_sink_lock);
}

static inline void kms_dp_link_down_clear(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	mutex_lock(&nv_rs_dp_sink_lock);
	dev->dp_link_down_mask &= ~dpy_id;
	mutex_unlock(&nv_rs_dp_sink_lock);
}

/* Publishes a sink slot under conn_probe_lock -> nv_rs_dp_sink_lock when `gen`
 * is still current. When `check_unplug` is true (preserving sleeping-sink fields),
 * refuses to publish and returns false if `dp_unplug_seq[idx]` changed since
 * `expected_unplug_seq`, preventing a mid-refresh unplug IRQ from leaving stale
 * preserved capabilities published. */
static bool kms_dp_sink_store_checked(struct nv_rs_kms_device *dev, u32 dpy_id,
				      const struct nv_rs_kms_dp_sink *slot, u32 gen,
				      bool check_unplug, u32 expected_unplug_seq)
{
	int idx = kms_dp_sink_index(dpy_id);

	if (!dev || !slot || idx < 0 || gen == 0U)
		return false;
	mutex_lock(&dev->conn_probe_lock);
	if (dev->dp_sink_gen[idx] != gen) {
		mutex_unlock(&dev->conn_probe_lock);
		return true;
	}
	mutex_lock(&nv_rs_dp_sink_lock);
	if (check_unplug &&
	    (u32)atomic_read(&dev->dp_unplug_seq[idx]) != expected_unplug_seq) {
		mutex_unlock(&nv_rs_dp_sink_lock);
		mutex_unlock(&dev->conn_probe_lock);
		return false;
	}
	dev->dp_sink[idx] = *slot;
	/* Clear dp_link_down_mask on disconnect ONLY when this observation is current. */
	if (!slot->connected)
		dev->dp_link_down_mask &= ~dpy_id;
	mutex_unlock(&nv_rs_dp_sink_lock);
	mutex_unlock(&dev->conn_probe_lock);
	return true;
}

/* silent-ok: without the unplug check, false only means nothing to publish. */
static void kms_dp_sink_store(struct nv_rs_kms_device *dev, u32 dpy_id,
			      const struct nv_rs_kms_dp_sink *slot, u32 gen)
{
	(void)kms_dp_sink_store_checked(dev, dpy_id, slot, gen, false, 0U);
}

static void kms_dp_sink_load(struct nv_rs_kms_device *dev, u32 dpy_id,
			     struct nv_rs_kms_dp_sink *out)
{
	int idx = kms_dp_sink_index(dpy_id);

	if (!out)
		return;
	if (!dev || idx < 0) {
		kms_dp_sink_make_fake(out);
		return;
	}
	mutex_lock(&nv_rs_dp_sink_lock);
	*out = dev->dp_sink[idx];
	mutex_unlock(&nv_rs_dp_sink_lock);
	if (out->state != KMS_DP_SINK_LIVE && out->state != KMS_DP_SINK_FAKE)
		kms_dp_sink_make_fake(out);
}

static bool kms_hdmi_sink_store(struct nv_rs_kms_device *dev, u32 dpy_id,
				const struct nv_rs_kms_hdmi_sink *slot, u32 gen)
{
	int idx = kms_dp_sink_index(dpy_id);

	if (!dev || !slot || idx < 0 || gen == 0U)
		return false;
	mutex_lock(&dev->conn_probe_lock);
	if (dev->dp_sink_gen[idx] != gen) {
		mutex_unlock(&dev->conn_probe_lock);
		return false;
	}
	mutex_lock(&nv_rs_dp_sink_lock);
	dev->hdmi_sink[idx] = *slot;
	dev->hdmi_sink_gen[idx] = gen;
	mutex_unlock(&nv_rs_dp_sink_lock);
	mutex_unlock(&dev->conn_probe_lock);
	return true;
}

static void kms_hdmi_sink_load(struct nv_rs_kms_device *dev, u32 dpy_id,
			       struct nv_rs_kms_hdmi_sink *out)
{
	int idx = kms_dp_sink_index(dpy_id);

	if (!out)
		return;
	memset(out, 0, sizeof(*out));
	if (!dev || idx < 0)
		return;
	mutex_lock(&nv_rs_dp_sink_lock);
	*out = dev->hdmi_sink[idx];
	mutex_unlock(&nv_rs_dp_sink_lock);
}

static bool kms_hdmi_sink_load_current(struct nv_rs_kms_device *dev, u32 dpy_id,
				       struct nv_rs_kms_hdmi_sink *out, u32 *out_gen)
{
	int idx = kms_dp_sink_index(dpy_id);
	u32 cur_gen, stored_gen;

	if (out)
		memset(out, 0, sizeof(*out));
	if (out_gen)
		*out_gen = 0U;
	if (!dev || !out || idx < 0)
		return false;
	mutex_lock(&dev->conn_probe_lock);
	cur_gen = dev->dp_sink_gen[idx];
	mutex_lock(&nv_rs_dp_sink_lock);
	*out = dev->hdmi_sink[idx];
	stored_gen = dev->hdmi_sink_gen[idx];
	mutex_unlock(&nv_rs_dp_sink_lock);
	mutex_unlock(&dev->conn_probe_lock);
	if (cur_gen != 0U && stored_gen != cur_gen)
		return false;
	if (out_gen)
		*out_gen = cur_gen;
	return true;
}

static bool kms_hdmi_obs_gen_matches(struct nv_rs_kms_device *dev, u32 dpy_id,
				     u32 expected_gen)
{
	int idx = kms_dp_sink_index(dpy_id);
	bool match;

	if (!dev || idx < 0)
		return false;
	mutex_lock(&dev->conn_probe_lock);
	match = (dev->dp_sink_gen[idx] == expected_gen);
	mutex_unlock(&dev->conn_probe_lock);
	return match;
}

static void kms_hdmi_refresh_sink_caps_locked(struct nv_rs_kms_device *dev,
					      u32 dpy_id, bool connected,
					      u32 gen)
{
	struct nv_rs_kms_hdmi_sink slot;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	memset(&slot, 0, sizeof(slot));
	slot.probed = true;

	if (connected && dev->rm_disp_ready && dev->h_client != 0U) {
		struct nv0073_specific_get_edid_v2_params *edid;
		u32 st;

		edid = kzalloc(sizeof(*edid), GFP_KERNEL);
		if (edid) {
			edid->display_id = dpy_id;
			edid->buffer_size = NV_RS_KMS_EDID_MAX_BYTES;
			st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
					    NV0073_CMD_SPECIFIC_GET_EDID_V2,
					    edid, sizeof(*edid));
			if (st == 0U && edid->buffer_size >= 128U &&
			    edid->buffer_size <= NV_RS_KMS_EDID_MAX_BYTES)
				kms_parse_hdmi_sink_caps_from_edid(edid->edid_buffer,
								   edid->buffer_size,
								   &slot);
			kfree(edid);
		}
	}
	if (kms_hdmi_sink_store(dev, dpy_id, &slot, gen))
		(void)kms_set_hdmi_sink_caps_gsp(dev, dpy_id, &slot);
}

static void kms_hdmi_refresh_sink_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
					   bool connected, u32 gen)
{
	if (!dev || !dev->caps.is_gsp_rm || !is_power_of_2(dpy_id))
		return;
	mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
	kms_hdmi_refresh_sink_caps_locked(dev, dpy_id, connected, gen);
	mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
}

static u32 kms_hdmi_begin_edid_obs_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
					  u32 req_len)
{
	u32 gen = 0U;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	/* Short-buffer EDID requests may truncate CTA extension blocks; leave
	 * dp_sink_gen untouched so they never invalidate a pending full refresh. */
	if (!dev || !dev->caps.is_gsp_rm || !is_power_of_2(dpy_id) ||
	    req_len < NV_RS_KMS_EDID_MAX_BYTES)
		return 0U;
	mutex_lock(&dev->conn_probe_lock);
	if ((dev->hdmi_dpy_mask & dpy_id) != 0U)
		gen = kms_dp_sink_bump_obs_locked(dev, __ffs(dpy_id));
	mutex_unlock(&dev->conn_probe_lock);
	return gen;
}

static void kms_hdmi_note_edid_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
				      const u8 *edid_buf, u32 edid_len, u32 req_len,
				      u32 gen)
{
	struct nv_rs_kms_hdmi_sink slot;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	if (!dev || !dev->caps.is_gsp_rm || !is_power_of_2(dpy_id) || gen == 0U)
		return;
	/* Do not overwrite full cached caps when a caller requested only a truncated slice
	 * smaller than both NV_RS_KMS_EDID_MAX_BYTES and the EDID's declared block count. */
	if (edid_buf && edid_len >= 128U &&
	    req_len < NV_RS_KMS_EDID_MAX_BYTES &&
	    req_len < (1U + (u32)edid_buf[0x7e]) * 128U)
		return;
	memset(&slot, 0, sizeof(slot));
	slot.probed = true;
	if (edid_buf && edid_len >= 128U)
		kms_parse_hdmi_sink_caps_from_edid(edid_buf, edid_len, &slot);
	if (kms_hdmi_sink_store(dev, dpy_id, &slot, gen))
		(void)kms_set_hdmi_sink_caps_gsp(dev, dpy_id, &slot);
}

static void kms_dp_sink_record_edid_war(struct nv_rs_kms_device *dev, u32 dpy_id,
					const u8 *edid, u32 len)
{
	int idx = kms_dp_sink_index(dpy_id);

	if (!dev || idx < 0 || !edid || len < 12U)
		return;
	mutex_lock(&nv_rs_dp_sink_lock);
	kms_dp_sink_apply_edid(&dev->dp_sink[idx], edid, len);
	mutex_unlock(&nv_rs_dp_sink_lock);
}

static inline bool kms_dp_aux_is_ack(u32 st, u32 reply_type, u32 sz_out)
{
	return st == 0U && (reply_type & 0xfU) == 0U && sz_out > 0U;
}

static inline bool kms_dp_aux_status_retryable(u32 st)
{
	return st == 0U || st == NV_ERR_BUSY_RETRY ||
	       st == NV_ERR_TIMEOUT || st == NV_ERR_TIMEOUT_RETRY;
}

/* Single native DP AUX transaction via NV0073_CTRL_CMD_DP_AUXCH_CTRL (0x00731341, 48 B).
 * Stock dp_evoadapter.cpp:1100 passes 0-based `size = len - 1` on input and receives
 * 1-based bytes completed on output (`replyType == 0` = ACK). */
static u32 kms_dp_aux_xfer_once_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				    u32 addr, u8 *data, u32 len, bool is_write,
				    u32 *out_sz, u32 *out_reply, u32 *out_retry_ms)
{
	u8 params[48];
	u32 cmd = is_write ? NV0073_DP_AUXCH_CMD_NATIVE_WRITE
			   : NV0073_DP_AUXCH_CMD_NATIVE_READ;
	u32 sz_in = len - 1U;
	u32 sz_out = 0U, reply_type = 0xffU, retry_ms = 0U;
	u32 st;

	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
	memcpy(params + 0x0c, &cmd, sizeof(cmd));
	memcpy(params + 0x10, &addr, sizeof(addr));
	if (is_write)
		memcpy(params + 0x14, data, len);
	memcpy(params + 0x24, &sz_in, sizeof(sz_in));

	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DP_AUXCH_CTRL, params, sizeof(params));
	memcpy(&sz_out, params + 0x24, sizeof(sz_out));
	memcpy(&reply_type, params + 0x28, sizeof(reply_type));
	memcpy(&retry_ms, params + 0x2c, sizeof(retry_ms));

	if (kms_dp_aux_is_ack(st, reply_type, sz_out)) {
		if (sz_out > len)
			sz_out = len;
		if (!is_write)
			memcpy(data, params + 0x14, sz_out);
	}
	if (out_sz)
		*out_sz = sz_out;
	if (out_reply)
		*out_reply = reply_type;
	if (out_retry_ms)
		*out_retry_ms = retry_ms;
	return st;
}

/* Native DP AUX read/write via NV0073_CTRL_CMD_DP_AUXCH_CTRL (0x00731341, 48 bytes).
 * Stock dp_evoadapter.cpp:1100 passes 0-based `size = len - 1` on input and receives
 * 1-based bytes completed on output (`replyType == 0` = ACK). */
static bool kms_dp_aux_transfer_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				    u32 addr, u8 *data, u32 len, bool is_write)
{
	u32 done = 0U;

	if (!dev || !dev->h_client || dpy_id == 0 || !data || len == 0 || len > 16U)
		return false;
	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));

	/* Per ctrl0073dp.h:113, sinks may return fewer bytes than requested; advance
	 * through remaining chunks until all `len` bytes complete. */
	while (done < len) {
		u32 chunk = len - done;
		u32 attempt;
		u32 got = 0U;

		for (attempt = 0; attempt < 5U; attempt++) {
			u32 cur_addr = addr + done;
			u32 sz_out = 0U, reply_type = 0xffU, retry_ms = 0U;
			u32 st;

			st = kms_dp_aux_xfer_once_gsp(dev, dpy_id, cur_addr,
						      data + done, chunk, is_write,
						      &sz_out, &reply_type, &retry_ms);
			if (kms_dp_aux_is_ack(st, reply_type, sz_out)) {
				got = sz_out;
				break;
			}
			/* Stock dp_evoadapter.cpp:1152-1164 treats NV_ERR_TIMEOUT as AUX defer/retry
			 * alongside NV_ERR_BUSY_RETRY and NV_ERR_TIMEOUT_RETRY; stop on hard errors. */
			if (!kms_dp_aux_status_retryable(st)) {
				pr_warn("nvidia_rs_modeset: DP AUX %s addr=0x%x len=%u dpy=0x%x failed st=0x%x reply=0x%x sz=%u\n",
					is_write ? "wr" : "rd", cur_addr, chunk, dpy_id,
					st, reply_type, sz_out);
				kms_dp_log_connect_state(dev, dpy_id,
							 NV0073_CMD_DP_AUXCH_CTRL, st);
				return false;
			}
			if (retry_ms > 0U && attempt + 1U < 5U) {
				if (retry_ms > 50U)
					retry_ms = 50U;
				msleep(retry_ms);
			}
		}
		if (got == 0U) {
			pr_warn("nvidia_rs_modeset: DP AUX %s addr=0x%x len=%u dpy=0x%x exhausted retries\n",
				is_write ? "wr" : "rd", addr + done, chunk, dpy_id);
			kms_dp_log_connect_state(dev, dpy_id,
						 NV0073_CMD_DP_AUXCH_CTRL,
						 NV_ERR_TIMEOUT_RETRY);
			return false;
		}
		done += got;
	}
	return true;
}

/* Issues NV0073_CTRL_CMD_DP_MAIN_LINK_CTRL (0x00731356, 12 bytes, ogkm-580.178.04
 * dp_evoadapter.cpp:1330 EvoMainLink::configurePowerState). */
static u32 kms_dp_main_link_ctrl_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, bool power_up)
{
	u32 params[3];

	params[0] = 0U; /* subDeviceInstance */
	params[1] = dpy_id;
	params[2] = power_up ? NV0073_DP_MAIN_LINK_CTRL_POWERUP
			     : NV0073_DP_MAIN_LINK_CTRL_POWERDOWN;
	return kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			      NV0073_CMD_DP_MAIN_LINK_CTRL, params, sizeof(params));
}

/* Issues NV0073_CTRL_CMD_DP_GET_EDP_DATA (0x00731361, 12 bytes, ogkm-580.178.04
 * dp_evoadapter.cpp:221-255 EvoMainLink::getEdpPowerData). Decodes only panel power
 * and DPCD D0/D3; on error assumes panel off and D3. */
static bool kms_dp_get_edp_data_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				    bool *panel_on, bool *dpcd_d0)
{
	u32 params[3] = { 0U, dpy_id, 0U };
	u32 st;

	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DP_GET_EDP_DATA, params, sizeof(params));
	if (st != 0U) {
		*panel_on = false;
		*dpcd_d0 = false;
		return false;
	}
	*panel_on = (params[2] & NV0073_DP_GET_EDP_DATA_PANEL_POWER_ON) != 0U;
	*dpcd_d0 = (params[2] & NV0073_DP_GET_EDP_DATA_DPCD_POWER_STATE_D3) == 0U;
	return true;
}

/* Single-attempt DPCD 0x00600 read matching DPCDHALImpl::getPowerState
 * (ogkm-580.178.04 dp_configcaps.cpp:2096-2120): unreadable sink counts as D3. */
static bool kms_dp_read_power_state_d0_locked(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	u8 data = 0U;
	u32 sz_out = 0U, reply = 0xffU, st;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	st = kms_dp_aux_xfer_once_gsp(dev, dpy_id, NV_DPCD_SET_POWER, &data, 1U,
				      false, &sz_out, &reply, NULL);
	if (!kms_dp_aux_is_ack(st, reply, sz_out))
		return false;
	return (data & NV_DPCD_SET_POWER_VAL_MASK) == NV_DPCD_SET_POWER_VAL_D0_NORMAL;
}

/* Stock DPCDHALImpl::setPowerState (ogkm-580.178.04 dp_configcaps.cpp:1822-1895):
 * grants extended DPRX wake timeout (0x00119) before D3 when requested, then writes
 * DPCD 0x00600 (D0=1 / D3=2), retrying EVERY non-ACK result (including NACK, zero-byte
 * ACK, and RM errors such as 0x25) until ACK or both >= 40 retries and the wake timeout
 * have elapsed (stock divergence SD-4854: honors full u16 wake_timeout_ms up to 5100 ms
 * instead of stock's NvU8 timeout variable, and uses a single-layer loop with a 6000-try
 * runaway-clock guard instead of nested AuxRetry). */
static bool kms_dp_write_power_state_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
					    bool on, u16 wake_timeout_ms,
					    bool honor_removing)
{
	u16 timeout_ms = kms_dp_power_timeout_ms(on, wake_timeout_ms);
	u8 data = on ? NV_DPCD_SET_POWER_VAL_D0_NORMAL
		     : NV_DPCD_SET_POWER_VAL_D3_PWRDWN;
	u64 start_ns, deadline_ns;
	u32 retries = 0U, last_st = 0U, last_reply = 0xffU;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));

	if (!on && wake_timeout_ms > 1U) {
		u8 grant = NV_DPCD_EXTENDED_DPRX_WAKE_TIMEOUT_PERIOD_GRANTED;

		if (!kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD_EXTENDED_DPRX_WAKE_TIMEOUT,
					     &grant, 1U, true))
			pr_warn("nvidia_rs_modeset: DP dpy 0x%x extended wake-timeout grant (0x119) failed\n",
				dpy_id);
	}

	start_ns = ktime_get_boottime_ns();
	deadline_ns = start_ns + (u64)timeout_ms * 1000000ULL;

	for (;;) {
		u32 sz_out = 0U, reply = 0xffU, retry_ms = 0U;
		u64 now_ns;

		last_st = kms_dp_aux_xfer_once_gsp(dev, dpy_id, NV_DPCD_SET_POWER,
						   &data, 1U, true,
						   &sz_out, &reply, &retry_ms);
		last_reply = reply;
		if (kms_dp_aux_is_ack(last_st, reply, sz_out))
			return true;
		retries++;
		if (honor_removing && READ_ONCE(dev->removing))
			break;
		now_ns = ktime_get_boottime_ns();
		if ((retries >= 40U && now_ns >= deadline_ns) || retries >= 6000U)
			break;
		if (retry_ms > 0U) {
			msleep(retry_ms > 20U ? 20U : retry_ms);
		} else if (retries >= 40U && now_ns < deadline_ns) {
			u64 rem_ms = div_u64(deadline_ns - now_ns + 999999ULL, 1000000ULL);

			msleep(rem_ms > 10U ? 10U : (u32)rem_ms);
		} else {
			usleep_range(500, 1000);
		}
	}

	pr_warn("nvidia_rs_modeset: DPCD SET_POWER dpy 0x%x %s failed after %u tries (st=0x%x reply=0x%x)\n",
		dpy_id, on ? "D0" : "D3", retries, last_st, last_reply);
	return false;
}

/* Stock ConnectorImpl::isLinkLost() + DPCDHALImpl::fetchLinkStatusLegacy()
 * (ogkm-580.178.04 dp_connectorimpl.cpp:4862-4897, dp_configcaps.cpp:1711-1752):
 * checks RM link laneCount (NV0073_CTRL_CMD_DP_GET_LINK_CONFIG, 0x00731360, 24 B)
 * and sink DPCD 0x00202..0x00204 (CR/EQ/SL per active lane + INTERLANE_ALIGN_DONE). */
static bool kms_dp_link_is_lost_locked(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	u32 params[6];
	u8 lane_status[3];
	u32 st, lanes, i;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	memset(params, 0, sizeof(params));
	params[1] = dpy_id;
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DP_GET_LINK_CONFIG, params, sizeof(params));
	if (st != 0U)
		return true;
	lanes = params[2] & 0xfU;
	if (lanes == 0U)
		return true;
	if (lanes > 4U)
		lanes = 4U;

	memset(lane_status, 0, sizeof(lane_status));
	if (!kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD_LANE0_1_STATUS,
				     lane_status, sizeof(lane_status), false))
		return true;
	if ((lane_status[2] & 0x01U) == 0U)
		return true;
	for (i = 0U; i < lanes; i++) {
		u32 bits = (lane_status[i >> 1] >> (4U * (i & 1U))) & 0x07U;

		if (bits != 0x07U)
			return true;
	}
	return false;
}

/* Fetches EDID under already-held dp_aux_lock via kms_fetch_edid_rm_locked() to
 * populate Stock's EDID disableDpcdPowerOff WAR when DPMS OFF runs before any
 * kms_get_edid() call. */
static bool kms_dp_fetch_edid_war_locked(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	struct nv_rs_kms_dp_sink sink;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	if (!dev->rm_disp_ready || !dev->has_physical_connectors)
		return false;
	if (kms_fetch_edid_rm_locked(dev, dpy_id, NULL, NV_RS_KMS_EDID_MAX_BYTES,
				     12U, NULL, NULL, false) != 0)
		return false;
	kms_dp_sink_load(dev, dpy_id, &sink);
	return sink.edid_war_valid && sink.bypass_dpcd_off != 0U;
}

/* Issues NV0073_CTRL_CMD_DP_CONFIGURE_FEC (0x0073137a, 12 bytes, dp_connectorimpl.cpp:7350). */
static bool kms_dp_configure_fec_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				     bool enable)
{
	u8 params[12];

	if (!dev || !dev->h_client || dpy_id == 0)
		return false;
	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
	params[0x08] = enable ? 1U : 0U;
	return kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			      NV0073_CMD_DP_CONFIGURE_FEC, params,
			      sizeof(params)) == 0;
}

/* Writes Sink DPCD 0x00160 (DSC_ENABLE: bit 0 = DECOMPRESSION_ENABLE, dp_deviceimpl.cpp:3069). */
static bool kms_dp_set_sink_dsc_enable_gsp(struct nv_rs_kms_device *dev,
					   u32 dpy_id, bool enable)
{
	u8 val = enable ? 0x01U : 0x00U;

	return kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD14_DSC_ENABLE,
				       &val, 1U, true);
}

/* Clears Sink DPCD 0x00120 (FEC_CONFIGURATION: bit 0 = FEC_READY, dpcd14.h:257)
 * set by RM when NV0073_CTRL_CMD_DP_CTRL runs with ENABLE_FEC_TRUE. */
static bool kms_dp_clear_sink_fec_ready_gsp(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	u8 val = 0x00U;

	return kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD14_FEC_CONFIGURATION,
				       &val, 1U, true);
}

/* Issues NV0073_CTRL_CMD_DP_SET_MANUAL_DISPLAYPORT (0x00731365, 4 bytes; stock
 * dp_evoadapter.cpp:162-165). GSP-RM requires pDisp->bManualDisplayPort == 1 before
 * accepting NV0073_CTRL_CMD_DP_CONFIG_STREAM (0x00731362); otherwise headConfigDpStream
 * rejects it with NV_ERR_ILLEGAL_ACTION (0x16). Once enabled, RM disables automatic DP
 * watermark programming so every DP 1.4a SST stream (both DSC and uncompressed) must be
 * configured via 0x00731362. */
static bool kms_enable_dp_manual_mode_gsp(struct nv_rs_kms_device *dev)
{
	u32 subdev = 0U;
	u32 st;

	if (!dev || !dev->h_client)
		return false;
	if (dev->dp_manual_enabled)
		return true;
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DP_SET_MANUAL_DISPLAYPORT,
			    &subdev, sizeof(subdev));
	if (st == 0U) {
		dev->dp_manual_enabled = true;
		return true;
	}
	pr_warn("nvidia_rs_modeset: DP_SET_MANUAL_DISPLAYPORT (0x00731365) failed st=0x%x\n", st);
	return false;
}

/* Issues NV0073_CTRL_CMD_DP_CONFIG_STREAM (0x00731362, 84 bytes, dp_connectorimpl.cpp:8045)
 * for Single-Stream Transport (SST) DSC and uncompressed TU/watermark/HBlankSym/VBlankSym
 * overrides. */
static bool kms_dp_config_stream_sst_gsp(struct nv_rs_kms_device *dev, u32 head,
					 u32 sor, u32 sor_proto,
					 u32 tu_size, u32 watermark,
					 u32 hblank_sym, u32 vblank_sym,
					 bool dual_mode, u32 *out_st)
{
	u8 params[84];
	u32 dp_link = (sor_proto == NVDISP_SOR_PROTO_DP_B) ? 1U : 0U;
	u32 color_fmt = 0U; /* RGB */
	u32 st;

	if (out_st)
		*out_st = 0xffffffffU;
	if (!dev || !dev->h_client)
		return false;
	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &head, sizeof(head));
	memcpy(params + 0x08, &sor, sizeof(sor));
	memcpy(params + 0x0c, &dp_link, sizeof(dp_link));
	params[0x10] = 1U; /* bEnableOverride = TRUE */
	params[0x11] = 0U; /* bMST = FALSE (SST) */
	memcpy(params + 0x18, &hblank_sym, sizeof(hblank_sym));
	memcpy(params + 0x1c, &vblank_sym, sizeof(vblank_sym));
	memcpy(params + 0x20, &color_fmt, sizeof(color_fmt));
	params[0x24] = dual_mode ? 1U : 0U; /* bEnableTwoHeadOneOr */
	params[0x44] = 1U; /* SST.bEnhancedFraming = TRUE */
	memcpy(params + 0x48, &tu_size, sizeof(tu_size));
	memcpy(params + 0x4c, &watermark, sizeof(watermark));
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DP_CONFIG_STREAM, params,
			    sizeof(params));
	if (out_st)
		*out_st = st;
	return st == 0U;
}

static u32 kms_dp14_norm_link_bw(u8 raw)
{
	if (raw >= 0x1eU)
		return 0x1eU;
	if (raw >= 0x14U)
		return 0x14U;
	if (raw >= 0x0aU)
		return 0x0aU;
	if (raw >= 0x06U)
		return 0x06U;
	return 0U;
}

static u64 kms_dp14_uncomp_cap_mbps(u32 link_bw, u32 lanes)
{
	if ((link_bw != 0x06U && link_bw != 0x0aU &&
	     link_bw != 0x14U && link_bw != 0x1eU) ||
	    (lanes != 1U && lanes != 2U && lanes != 4U))
		return 0ULL;
	return (u64)link_bw * 216ULL * (u64)lanes;
}

static u64 kms_dp14_uncomp_cap_bps_margin(u32 link_bw, u32 lanes)
{
	/* Exact margin-adjusted capacity in bps: mbps * 10^6 * 994 / 1000 = mbps * 1000 * 994. */
	return kms_dp14_uncomp_cap_mbps(link_bw, lanes) * 1000ULL * 994ULL;
}

static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *dev, u32 sink_bits,
				    u32 fec_bits, u32 fec_ready_bits)
{
	u32 disconn;

	if (!dev || (sink_bits | fec_bits | fec_ready_bits) == 0U)
		return;
	/* Never re-arm absent-sink AUX writes once GET_CONNECT_STATE confirmed a
	 * disconnect on that display; keep source-side GPU FEC cleanup active. */
	mutex_lock(&nv_rs_kms_lock);
	disconn = dev->dsc_disconnected_mask;
	dev->dsc_teardown_sink_mask |= (sink_bits & ~disconn);
	dev->dsc_teardown_fec_mask |= fec_bits;
	dev->dsc_teardown_fec_ready_mask |= (fec_ready_bits & ~disconn);
	dev->dsc_teardown_gen++;
	mutex_unlock(&nv_rs_kms_lock);
}

static u32 kms_dp_pending_dsc_mask_locked(const struct nv_rs_kms_device *dev)
{
	return dev->dsc_teardown_sink_mask |
	       dev->dsc_teardown_fec_mask |
	       dev->dsc_teardown_fec_ready_mask |
	       dev->dsc_teardown_sleep_mask;
}

/* Commit-side update of the retry mask: a closing device sets bits in it under the same lock. */
static void kms_dp_update_head_cleanup(struct nv_rs_kms_head_state *hs, u32 set, u32 clear)
{
	mutex_lock(&nv_rs_kms_lock);
	hs->hw_pending_cleanup_dpy_mask = (hs->hw_pending_cleanup_dpy_mask | set) & ~clear;
	mutex_unlock(&nv_rs_kms_lock);
}

static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *dev)
{
	u32 mask;

	mutex_lock(&nv_rs_kms_lock);
	mask = kms_dp_pending_dsc_mask_locked(dev);
	mutex_unlock(&nv_rs_kms_lock);
	return mask;
}

static bool kms_dp_is_disconnected(const struct nv_rs_kms_device *dev, u32 dpy_id)
{
	bool disconnected;

	mutex_lock(&nv_rs_kms_lock);
	disconnected = (dev->dsc_disconnected_mask & dpy_id) != 0U;
	mutex_unlock(&nv_rs_kms_lock);
	return disconnected;
}

static void kms_dp_clear_disconnected(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	mutex_lock(&nv_rs_kms_lock);
	dev->dsc_disconnected_mask &= ~dpy_id;
	dev->dsc_teardown_gen++;
	mutex_unlock(&nv_rs_kms_lock);
}

/* Records that a modeset woke a DPMS-OFF sink and then aborted before scanout,
 * arming dsc_teardown_sleep_mask so rollback cleanup restores D3/eDP sleep (and
 * retains a retry obligation on failure). When rearm_link_down is true (the
 * modeset aborted after link training already cleared dp_link_down_mask),
 * re-arms dp_link_down_mask unless a disconnect was observed. */
static void kms_dp_mark_sleep_restore(struct nv_rs_kms_device *dev, u32 dpy_id,
				      bool rearm_link_down)
{
	if (!dev || dpy_id == 0U)
		return;
	mutex_lock(&nv_rs_kms_lock);
	if ((dev->dsc_disconnected_mask & dpy_id) == 0U) {
		if (rearm_link_down)
			kms_dp_link_down_set(dev, dpy_id);
		if (kms_dp_link_down_test(dev, dpy_id))
			dev->dsc_teardown_sleep_mask |= dpy_id;
	}
	mutex_unlock(&nv_rs_kms_lock);
}

/* Wakes a DPMS-powered-down sink (dp_link_down_mask set) back to D0 before AUX
 * or link-training traffic. Returns true if it powered up eDP or issued a D0 write.
 * Caller holds kms_dp_aux_mutex(dev, dpy_id). */
static bool kms_dp_wake_if_down_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
				       bool power_up_edp, bool honor_removing)
{
	struct nv_rs_kms_dp_sink sink;
	bool woke = false;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	if (!kms_dp_link_down_test(dev, dpy_id))
		return false;
	kms_dp_sink_load(dev, dpy_id, &sink);
	if (power_up_edp && (READ_ONCE(dev->edp_dpy_mask) & dpy_id) != 0U) {
		(void)kms_dp_main_link_ctrl_gsp(dev, dpy_id, true);
		woke = true;
	}
	if (kms_dp_supports_power_state(sink.state, sink.dpcd_rev)) {
		(void)kms_dp_write_power_state_locked(dev, dpy_id, true,
						      sink.wake_timeout_ms, honor_removing);
		woke = true;
	}
	return woke;
}

/* Restores DPMS sleep state (DPCD 0x00600 D3 and eDP main-link powerdown) after
 * post-detach DSC teardown temporarily woke a DPMS-OFF sink to D0. Returns false
 * if D3 write or eDP powerdown failed so teardown preserves a retry obligation.
 * Caller holds kms_dp_aux_mutex(dev, dpy_id). */
static bool kms_dp_restore_sleep_locked(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	struct nv_rs_kms_dp_sink sink;
	bool ok = true;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	if (!kms_dp_link_down_test(dev, dpy_id))
		return true;
	kms_dp_sink_load(dev, dpy_id, &sink);
	if (sink.edid_war_valid && sink.bypass_dpcd_off)
		return true;
	if (kms_dp_supports_power_state(sink.state, sink.dpcd_rev))
		ok = kms_dp_write_power_state_locked(dev, dpy_id, false,
						     sink.wake_timeout_ms, true);
	if ((READ_ONCE(dev->edp_dpy_mask) & dpy_id) != 0U) {
		u32 st = kms_dp_main_link_ctrl_gsp(dev, dpy_id, false);

		if (st != 0U) {
			pr_warn("nvidia_rs_modeset: DP_MAIN_LINK_CTRL dpy 0x%x restore powerdown: st=0x%x\n",
				dpy_id, st);
			ok = false;
		}
	}
	return ok;
}

/* Cleanly disables Sink DPCD 0x00160 DSC decompression, GPU FEC (dp_connectorimpl.cpp:4941),
 * and Sink DPCD 0x00120 FEC_READY. Preserves per-displayId pending cleanup masks on failure
 * so unfinished steps are retried before reusing the link, on head disable retry, or on device
 * close until confirmed or a fresh disconnect probe retires them. When restore_sleep is true
 * (post-detach/close cleanup), restores D3 and eDP main-link powerdown if teardown woke a
 * DPMS-OFF sink and retains dsc_teardown_sleep_mask on failure so subsequent cleanup retries
 * restoration even after the DSC masks clear; link-training callers pass false to keep the
 * sink awake and retire any pending sleep-restore obligation. */
static bool kms_dp_teardown_dsc_locked_ex(struct nv_rs_kms_device *dev, u32 dpy_id,
					  bool restore_sleep)
{
	bool sink_ok = true, fec_ok = true, fec_ready_ok = true, sleep_ok = true;
	bool need_sink, need_fec, need_fec_ready, need_sleep, woke = false;

	if (!dev || !dev->h_client || dpy_id == 0)
		return false;

	mutex_lock(&nv_rs_kms_lock);
	need_sink = (dev->dsc_teardown_sink_mask & dpy_id) != 0U;
	need_fec = (dev->dsc_teardown_fec_mask & dpy_id) != 0U;
	need_fec_ready = (dev->dsc_teardown_fec_ready_mask & dpy_id) != 0U;
	need_sleep = (dev->dsc_teardown_sleep_mask & dpy_id) != 0U;
	mutex_unlock(&nv_rs_kms_lock);
	if (!need_sink && !need_fec && !need_fec_ready && !need_sleep)
		return true;

	/* If the sink was put to sleep via DPMS D3 (possibly with an extended wake
	 * timeout of up to 5.1 s), wake it to D0 before issuing the 5-try AUX clears
	 * for DPCD 0x00160 / 0x00120 so head disable and close do not fail -EBUSY. */
	if (need_sink || need_fec_ready)
		woke = kms_dp_wake_if_down_locked(dev, dpy_id, true, false);

	if (need_sink) {
		sink_ok = kms_dp_set_sink_dsc_enable_gsp(dev, dpy_id, false);
		if (sink_ok) {
			mutex_lock(&nv_rs_kms_lock);
			dev->dsc_teardown_sink_mask &= ~dpy_id;
			mutex_unlock(&nv_rs_kms_lock);
		}
	}
	if (need_fec) {
		fec_ok = kms_dp_configure_fec_gsp(dev, dpy_id, false);
		if (fec_ok) {
			mutex_lock(&nv_rs_kms_lock);
			dev->dsc_teardown_fec_mask &= ~dpy_id;
			mutex_unlock(&nv_rs_kms_lock);
		}
	}
	if (need_fec_ready) {
		fec_ready_ok = kms_dp_clear_sink_fec_ready_gsp(dev, dpy_id);
		if (fec_ready_ok) {
			mutex_lock(&nv_rs_kms_lock);
			dev->dsc_teardown_fec_ready_mask &= ~dpy_id;
			mutex_unlock(&nv_rs_kms_lock);
		}
	}
	if (restore_sleep) {
		if (woke || need_sleep) {
			sleep_ok = kms_dp_restore_sleep_locked(dev, dpy_id);
			mutex_lock(&nv_rs_kms_lock);
			if (sleep_ok)
				dev->dsc_teardown_sleep_mask &= ~dpy_id;
			else
				dev->dsc_teardown_sleep_mask |= dpy_id;
			mutex_unlock(&nv_rs_kms_lock);
		}
	} else if (need_sleep) {
		mutex_lock(&nv_rs_kms_lock);
		dev->dsc_teardown_sleep_mask &= ~dpy_id;
		mutex_unlock(&nv_rs_kms_lock);
	}
	if (!(sink_ok && fec_ok && fec_ready_ok && sleep_ok))
		return kms_fail(false, "dpy 0x%x: sink DSC off %d, FEC off %d, sink FEC-ready clear %d, sleep restore %d",
				dpy_id, sink_ok, fec_ok, fec_ready_ok, sleep_ok);
	return true;
}

static bool kms_dp_teardown_dsc_locked(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	return kms_dp_teardown_dsc_locked_ex(dev, dpy_id, false);
}

static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	bool ok;

	mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
	ok = kms_dp_teardown_dsc_locked_ex(dev, dpy_id, true);
	mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
	return ok;
}

/* Issues NV0073_CTRL_CMD_DP_CTRL (0x00731343, 28 bytes, REA _nv000100kms / DPSerializerLinkTrain)
 * with NV5070_CTRL_CMD_SET_SOR_FLUSH_MODE bracketing, DP 2.1 UHBR10/13.5/20 (0x00731383) on
 * Blackwell+ when stream bitrate exceeds 4-lane HBR3 (25920 Mbps), DP 1.4a DSC + FEC
 * (`0x00731341` DPCD + `nv_rs_modeset_plan_dp_dsc` + `0x00731343` ENABLE_FEC +
 * `0x0073137a` CONFIGURE_FEC + DPCD `0x00160` + `0x00731362` CONFIG_STREAM) when
 * `req_mbps` exceeds available uncompressed source/sink DP 1.4a link capacity on Turing+
 * (`core_channel_class >= 0xc57d`), DP 1.4a rate/lane selection via 64B/60B `DP_GET_CAPS`
 * (`0x00731369`) + Sink DPCD `0x00001..0x00002`, and `FALLBACK_CONFIG` retry (`0x4000`).
 * Returns true only when link training (and DSC/FEC stream setup when used) and SOR flush exit succeed. */
static bool kms_dp_select_sst_rate(const u8 *caps, u32 caps_len,
				   bool manual_enabled, bool legacy_fallback,
				   u32 eff_max_bw, u32 eff_max_lanes,
				   const struct nv_rs_kms_mode_timings *mode,
				   u64 pclk_hz, u64 req_bps, bool is_10bpc,
				   u32 *out_bw, u32 *out_tu, u32 *out_wm,
				   u32 *out_hb, u32 *out_vb, int *out_last_wm_rc)
{
	static const u32 sst_rates[4] = { 0x06U, 0x0aU, 0x14U, 0x1eU };
	u32 r_idx;
	int last_wm_rc = 0;

	if (out_last_wm_rc)
		*out_last_wm_rc = 0;
	if (manual_enabled && !mode)
		return false;

	for (r_idx = 0; r_idx < ARRAY_SIZE(sst_rates); r_idx++) {
		u32 cand_bw = sst_rates[r_idx];
		u32 tu = 0U, wm = 0U, hb = 0U, vb = 0U;
		u64 cand_cap_bps;
		bool cand_exceeded;

		if (cand_bw > eff_max_bw)
			break;
		cand_cap_bps = legacy_fallback
			? (kms_dp14_uncomp_cap_mbps(cand_bw, eff_max_lanes) * 1000000ULL)
			: kms_dp14_uncomp_cap_bps_margin(cand_bw, eff_max_lanes);
		cand_exceeded = legacy_fallback ? (req_bps > cand_cap_bps)
						: (req_bps >= cand_cap_bps);
		if (cand_exceeded)
			continue;
		if (manual_enabled) {
			last_wm_rc = nv_rs_modeset_calc_dp_sst_watermark(
				caps, caps_len,
				cand_bw, eff_max_lanes, pclk_hz,
				mode->hdisplay, mode->htotal,
				is_10bpc ? 10U : 8U,
				&tu, &wm, &hb, &vb);
			if (last_wm_rc != 0)
				continue;
		}
		if (out_bw)
			*out_bw = cand_bw;
		if (out_tu)
			*out_tu = tu;
		if (out_wm)
			*out_wm = wm;
		if (out_hb)
			*out_hb = hb;
		if (out_vb)
			*out_vb = vb;
		if (out_last_wm_rc)
			*out_last_wm_rc = 0;
		return true;
	}
	if (out_last_wm_rc)
		*out_last_wm_rc = last_wm_rc;
	return false;
}

/* NV0073_CTRL_CMD_DP_CTRL (NV0073_CTRL_DP_CTRL_PARAMS, 28 bytes): cmd at +0x08, data at +0x0c,
 * which RM rewrites with the trained lane count / link bw, err at +0x10, retryTimeMs at +0x14. */
static u32 kms_dp_ctrl_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, u32 cmd, u32 data,
			   u32 *out_data, u32 *err, u32 *out_retry_ms)
{
	u8 params[28];
	u32 st, retry_ms = 0U;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
	memcpy(params + 0x08, &cmd, sizeof(cmd));
	memcpy(params + 0x0c, &data, sizeof(data));
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DP_CTRL, params, sizeof(params));
	memcpy(out_data, params + 0x0c, sizeof(*out_data));
	memcpy(err, params + 0x10, sizeof(*err));
	memcpy(&retry_ms, params + 0x14, sizeof(retry_ms));
	if (out_retry_ms)
		*out_retry_ms = retry_ms;
	if (st == 0U) {
		pr_info("nvidia_rs_modeset: DP_CTRL ok dpy=0x%x cmd=0x%x trained bw=0x%02x lanes=%u data=0x%x err=0x%x\n",
			dpy_id, cmd, (*out_data >> 8) & 0xffU, *out_data & 0x1fU,
			*out_data, *err);
	} else {
		kms_dp_log_connect_state(dev, dpy_id, NV0073_CMD_DP_CTRL, st);
	}
	return st;
}

/* NV0073_CTRL_CMD_DP_NOTIFY_LT (0x73138f, 12 bytes): subdevice, displayId, bLTInProgress. */
static bool kms_dp_notify_lt_send(struct nv_rs_kms_device *dev, u32 dpy_id,
				  bool in_progress)
{
	u8 params[12];
	u32 st;

	if (!dev || !dev->h_client || dpy_id == 0U)
		return false;
	memset(params, 0, sizeof(params));
	memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
	params[0x08] = in_progress ? 1U : 0U;
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_DP_NOTIFY_LT, params, sizeof(params));
	if (st != 0U)
		pr_warn("nvidia_rs_modeset: DP_NOTIFY_LT dpy=0x%x in_progress=%u st=0x%x\n",
			dpy_id, in_progress ? 1U : 0U, st);
	return st == 0U;
}

/* Downspread bits when a successful GET_CAPS says the GPU has no downspread.
 * PHY-repeater bit when that flag is set and the DPCD count equals the DFP count
 * (0 == 0 included). A failed LTTPR read leaves the DPCD count at 0, which is
 * stock's value before the read (dp_configcaps.cpp parseAndReadCaps). */
static u32 kms_dp_ornament_cmd(u32 cmd, const u8 *caps, u32 caps_len,
			       const struct nv_rs_kms_dp_sink *sink)
{
	if (caps && caps_len > 0x1dU && caps[0x1d] == 0U)
		cmd |= NV0073_DP_CMD_DISABLE_DOWNSPREAD |
		       NV0073_DP_CMD_USE_DOWNSPREAD_FORCE;
	if (caps && caps_len > 0x1aU && caps[0x1a] != 0U && sink &&
	    sink->phy_dpcd_ok && sink->phy_rm_ok &&
	    sink->phy_dpcd == sink->phy_rm)
		cmd |= NV0073_DP_CMD_TRAIN_PHY_REPEATER;
	return cmd;
}

/* Stock EvoMainLink::train inner loop: up to 3 DP_CTRL calls while RM returns
 * retryTimeMs, then one FALLBACK_CONFIG retry at the same bw/lanes.
 * stock divergence SD-21: stock then walks lowerConfig / CR_DONE_LANE. */
static u32 kms_dp_ctrl_train(struct nv_rs_kms_device *dev, u32 dpy_id,
			     u32 cmd, u32 bw, u32 lanes,
			     const struct nv_rs_kms_dp_sink *sink,
			     const u8 *caps, u32 caps_len,
			     u32 *out_data, u32 *err)
{
	u32 target = 0U;
	u32 st = 0xffffffffU;
	bool phy;
	bool notified;

	cmd = kms_dp_ornament_cmd(cmd, caps, caps_len, sink);
	phy = (cmd & NV0073_DP_CMD_TRAIN_PHY_REPEATER) != 0U;
	if (phy && sink)
		target = sink->phy_dpcd;
	/* stock divergence SD-20: NOTIFY_LT only when dp_notify_lt=1 and the
	 * GMC ABI is selected. Stock 620 always brackets training. */
	notified = false;
	if (dp_notify_lt && dev->caps.rm_abi_flags & NV_RS_KMS_ABI_FLAG_GMC)
		notified = kms_dp_notify_lt_send(dev, dpy_id, true);

	for (;;) {
		u32 attempt;
		u32 data = (bw << 8) | (lanes & 0x1fU) | ((target & 0xfU) << 19);
		u32 try_cmd = cmd & ~NV0073_DP_CMD_FALLBACK_CONFIG;
		bool fec_bad = false;

		for (attempt = 0U; attempt < 3U; attempt++) {
			u32 retry_ms = 0U;

			st = kms_dp_ctrl_gsp(dev, dpy_id, try_cmd, data,
					     out_data, err, &retry_ms);
			fec_bad = (try_cmd & NV0073_DP_CMD_ENABLE_FEC_TRUE) != 0U &&
				  err && (*err & NV0073_DP_ERR_ENABLE_FEC) != 0U;
			if (st == 0U && !fec_bad)
				break;
			/* A completed call that only failed FEC is not an RM retry. */
			if (st == 0U || retry_ms == 0U || attempt + 1U >= 3U)
				break;
			msleep(retry_ms);
		}
		if (st != 0U || fec_bad) {
			kms_fail(st, "dpy 0x%x: DP_CTRL bw=0x%x lanes=%u refused st=0x%x err=0x%x; retrying with fallback",
				 dpy_id, bw, lanes, st, err ? *err : 0U);
			try_cmd |= NV0073_DP_CMD_FALLBACK_CONFIG;
			st = kms_dp_ctrl_gsp(dev, dpy_id, try_cmd, data, out_data, err, NULL);
			fec_bad = (try_cmd & NV0073_DP_CMD_ENABLE_FEC_TRUE) != 0U &&
				  err && (*err & NV0073_DP_ERR_ENABLE_FEC) != 0U;
			if (st == 0U && fec_bad)
				st = 0xffffffffU;
		}
		if (st != 0U || fec_bad)
			break;
		if (!phy || target == 0U)
			break;
		target--;
	}
	if (notified && !kms_dp_notify_lt_send(dev, dpy_id, false))
		notified = false;
	return st;
}

/* Stock dp_connectorimpl.cpp:4611-4613 & dp_evoadapter.cpp:1020-1021: before
 * exiting flush mode on a live head after failed link training, send fake link
 * training (DONOT_TOGGLE_TRANSMISSION) at max link config so RM programs enough
 * SOR hardware to prevent an EVO hang (ctrl0073dp.h:308-312). */
static void kms_dp_fake_train_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
				     u32 bw, u32 lanes,
				     const struct nv_rs_kms_dp_sink *sink,
				     const u8 *caps, u32 caps_len)
{
	u32 fake_data = 0U, fake_err = 0U;
	u32 fake_cmd = 0x00000083U |
		       NV0073_DP_CMD_FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION;

	(void)kms_dp_ctrl_train(dev, dpy_id, fake_cmd, bw, lanes, sink,
				caps, caps_len, &fake_data, &fake_err);
}

static bool kms_train_dp_link_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
				     u32 sor, u32 head, u32 sor_proto,
				     const struct nv_rs_kms_mode_timings *mode,
				     u64 pclk_hz, bool is_10bpc,
				     bool prev_dsc_enabled,
				     struct nv_rs_dp_dsc_plan *out_plan)
{
	u8 caps[NV0073_DP_GET_CAPS_SIZE_620];
	struct nv_rs_kms_dp_sink sink;
	struct kms_dp_ceiling ceil;
	u32 caps_len = 0U;
	bool caps_ok;
	/* SET_LANE_COUNT_ENABLE | SET_LINK_BW_ENABLE | SET_ENHANCED_FRAMING (0x83). */
	u32 cmd = 0x00000083U;
	u32 max_bw = 0x1eU; /* Allow HBR3 (8.1G) on DP 1.4a GPUs (Ada/Ampere/Turing/Blackwell). */
	u32 eff_max_bw, eff_max_lanes = 4U;
	u32 sink_max_bw = 0U, sink_max_lanes = 0U;
	u32 dp_vers = 0U, uhbr_mask = 0U;
	u64 req_bps, req_mbps, max_uncomp_bps;
	u32 link_bw;
	u32 st;
	bool flush_entered, flush_ok = true, attached = true;
	bool head_live = kms_dp_head_is_live(dev, head);
	bool legacy_fallback, uncomp_exceeded;

	if (out_plan)
		memset(out_plan, 0, sizeof(*out_plan));
	if (!dev || !dev->h_client || dpy_id == 0)
		return false;
	lockdep_assert_held(&dev->commit_lock);

	/* Reusing the display link invalidates any prior disconnect observation. */
	kms_dp_clear_disconnected(dev, dpy_id);

	caps_ok = kms_query_dp_caps_gsp(dev, sor, caps, &caps_len);
	if (caps_ok) {
		u32 cap_rate = 0;

		/* NV0073_CTRL_CMD_DP_GET_CAPS (+0x08) returns maxLinkRate as enum 1..4
		 * (1=RBR 1.62G, 2=HBR 2.7G, 3=HBR2 5.4G, 4=HBR3 8.1G; REA _nv001208kms). */
		memcpy(&cap_rate, caps + 0x08, sizeof(cap_rate));
		memcpy(&dp_vers, caps + 0x0c, sizeof(dp_vers));
		memcpy(&uhbr_mask, caps + 0x10, sizeof(uhbr_mask));
		switch (cap_rate & 0x7U) {
		case 1U:
			max_bw = 0x06U;
			break;
		case 2U:
			max_bw = 0x0aU;
			break;
		case 3U:
			max_bw = 0x14U;
			break;
		case 4U:
			max_bw = 0x1eU;
			break;
		default:
			break;
		}
	}

	/* Cache only. An empty or unreadable slot is the stock fake DPCD
	 * (HBR3 x4), then min'd with this SOR. Never the raw GPU maximum. */
	kms_dp_sink_load(dev, dpy_id, &sink);
	ceil = kms_dp_ceiling(sink.state, sink.bw, sink.lanes, max_bw, 4U);
	sink_max_bw = ceil.bw;
	sink_max_lanes = ceil.lanes;
	eff_max_bw = sink_max_bw;
	eff_max_lanes = sink_max_lanes;
	legacy_fallback = false;

	/* Required stream bitrate (bps) = pclk_hz * (3 * bpc). The 0.6% margin
	 * applies to the sink-or-fake ceiling. allow_rm_nominal_sst below still
	 * accepts a mode that fits the unmargined ceiling when manual mode is off. */
	req_bps = pclk_hz * (is_10bpc ? 30ULL : 24ULL);
	req_mbps = div_u64(req_bps + 999999ULL, 1000000ULL);
	max_uncomp_bps = kms_dp14_uncomp_cap_bps_margin(eff_max_bw, eff_max_lanes);
	uncomp_exceeded = req_bps >= max_uncomp_bps;

	if ((dp_vers & 0x4U) && uhbr_mask != 0U)
		dev->dp_uhbr_capable = true;

	/* UHBR only when the cached sink advertised it. An unreadable sink UHBR
	 * byte is not the GPU mask. */
	{
		u32 sink_uhbr = (sink.state == KMS_DP_SINK_LIVE && sink.uhbr_known) ?
			sink.uhbr_mask : 0U;
		u32 eff_uhbr = uhbr_mask & sink_uhbr;

		if (!dev->dp_manual_enabled && uncomp_exceeded &&
		    (dp_vers & 0x4U) && eff_uhbr != 0U) {
			if (prev_dsc_enabled)
				kms_dp_mark_dsc_cleanup(dev, dpy_id, dpy_id, dpy_id);
			if (((kms_dp_pending_dsc_mask(dev) & dpy_id) == 0U ||
			     kms_dp_teardown_dsc_locked(dev, dpy_id)) &&
			    kms_train_dp2x_uhbr_gsp(dev, dpy_id, sor, head, eff_max_lanes,
						    req_mbps, eff_uhbr)) {
				kms_dp_link_down_clear(dev, dpy_id);
				return true;
			}
		}
	}

	if (uncomp_exceeded) {
		u8 dpcd_60[NV_DPCD14_DSC_CAPS_LEN];
		u8 fec_cap = 0U;
		struct nv_rs_dp_dsc_mode dsc_mode;
		u32 err = 0U, stream_st = 0U, trained_data = 0U;
		bool manual_ok = false, lt_ok = false, fec_ok = false;
		bool sink_dsc_ok = false, stream_ok = false;
		u64 nominal_uncomp_bps =
			kms_dp14_uncomp_cap_mbps(eff_max_bw, eff_max_lanes) * 1000000ULL;
		bool allow_rm_nominal_sst = !dev->dp_manual_enabled &&
					    req_bps <= nominal_uncomp_bps;

		/* NV0073_CTRL_CMD_DP_SET_MANUAL_DISPLAYPORT (0x00731365) irreversibly
		 * disables RM automatic DP stream/watermark programming device-wide.
		 * Without 128b/132b manual MTP programming, refuse latching manual mode
		 * on DP 2.1 UHBR-capable GPUs so a DSC attempt on output A can never
		 * disable RM-managed UHBR on output B. */
		if (!dev->dp_manual_enabled && dev->dp_uhbr_capable) {
			if (allow_rm_nominal_sst) {
				legacy_fallback = true;
				goto try_uncomp_sst;
			}
			pr_warn("nvidia_rs_modeset: refusing device-wide manual DP mode (0x00731365) on DP 2.1 UHBR-capable GPU (dpy=0x%x uhbr_mask=0x%x) to preserve RM-managed UHBR\n",
				dpy_id, uhbr_mask);
			if (out_plan)
				memset(out_plan, 0, sizeof(*out_plan));
			return false;
		}

		if (dev->caps.core_channel_class < 0xc57dU || !caps_ok ||
		    sink_max_bw == 0U || sink_max_lanes == 0U ||
		    !mode || !out_plan || mode->hdisplay == 0 ||
		    mode->vdisplay == 0 || mode->htotal <= mode->hdisplay) {
			if (allow_rm_nominal_sst) {
				legacy_fallback = true;
				goto try_uncomp_sst;
			}
			pr_warn("nvidia_rs_modeset: DSC precheck fail dpy=0x%x class=0x%x caps_ok=%u sink_state=%u sink_bw=0x%x sink_lanes=%u\n",
				dpy_id, dev->caps.core_channel_class, caps_ok ? 1U : 0U,
				sink.state, sink_max_bw, sink_max_lanes);
			return false;
		}

		if (sink.state != KMS_DP_SINK_LIVE || !sink.dsc_ok) {
			if (allow_rm_nominal_sst) {
				legacy_fallback = true;
				goto try_uncomp_sst;
			}
			pr_warn("nvidia_rs_modeset: DSC DPCD not cached dpy=0x%x state=%u\n",
				dpy_id, sink.state);
			return false;
		}
		memcpy(dpcd_60, sink.dsc, sizeof(dpcd_60));
		fec_cap = sink.fec_cap;

		memset(&dsc_mode, 0, sizeof(dsc_mode));
		dsc_mode.pclk_hz = pclk_hz;
		dsc_mode.core_class = dev->caps.core_channel_class;
		dsc_mode.hactive = mode->hdisplay;
		dsc_mode.htotal = mode->htotal;
		dsc_mode.vactive = mode->vdisplay;
		dsc_mode.bpc = is_10bpc ? 10U : 8U;
		dsc_mode.override_bpp_x16 = 0U;
		dsc_mode.sink_fec_cap = fec_cap;
		dsc_mode.dual_mode = 0U;
		dsc_mode.sink_max_link_bw = (u8)sink_max_bw;
		dsc_mode.sink_max_lanes = (u8)sink_max_lanes;

		{
			int plan_rc = nv_rs_modeset_plan_dp_dsc(caps, caps_len, dpcd_60,
								sizeof(dpcd_60), &dsc_mode,
								out_plan);
			if (plan_rc != 0 ||
			    !out_plan->dsc_enabled || out_plan->link_bw > eff_max_bw ||
			    out_plan->lane_count > eff_max_lanes) {
				memset(out_plan, 0, sizeof(*out_plan));
				if (allow_rm_nominal_sst) {
					legacy_fallback = true;
					goto try_uncomp_sst;
				}
				pr_warn("nvidia_rs_modeset: DSC plan fail dpy=0x%x rc=%d en=%u bw=0x%x/0x%x lanes=%u/%u caps_len=%u fec_cap=0x%x dpcd60=%02x,%02x,%02x,%02x,%02x,%02x,%02x,%02x\n",
					dpy_id, plan_rc, out_plan->dsc_enabled,
					out_plan->link_bw, eff_max_bw,
					out_plan->lane_count, eff_max_lanes, caps_len, fec_cap,
					dpcd_60[0], dpcd_60[1], dpcd_60[2], dpcd_60[3],
					dpcd_60[4], dpcd_60[5], dpcd_60[6], dpcd_60[7]);
				return false;
			}
		}

		manual_ok = kms_enable_dp_manual_mode_gsp(dev);
		if (!manual_ok) {
			memset(out_plan, 0, sizeof(*out_plan));
			return kms_fail(false, "dpy 0x%x: RM refused manual DP mode (0x00731365)", dpy_id);
		}

		cmd = 0x00000083U | NV0073_DP_CMD_ENABLE_FEC_TRUE;

		if (!kms_set_sor_flush_mode_gsp(dev, sor, head, true)) {
			memset(out_plan, 0, sizeof(*out_plan));
			return kms_fail(false, "dpy 0x%x: SOR %u flush mode not entered (DSC path)", dpy_id, sor);
		}

		/* NV0073_DP_CMD_ENABLE_FEC_TRUE causes RM to write Sink DPCD 0x00120 FEC_READY
		 * before link training; track it immediately so any abort/rejection clears it. */
		kms_dp_mark_dsc_cleanup(dev, 0U, 0U, dpy_id);
		st = kms_dp_ctrl_train(dev, dpy_id, cmd, out_plan->link_bw,
				       out_plan->lane_count, &sink, caps_ok ? caps : NULL,
				       caps_len, &trained_data, &err);
		lt_ok = (st == 0) && ((err & NV0073_DP_ERR_ENABLE_FEC) == 0U);

		/* Verify actual trained link rate & lane count returned in DP_CTRL params.data
		 * (ctrl0073dp.h:383-394); recompute PPS/watermarks if RM fell back. */
		if (lt_ok) {
			u32 trained_bw, trained_lanes;

			trained_lanes = trained_data & 0x1fU;
			trained_bw = (trained_data >> 8) & 0xffU;
			if ((trained_lanes != 1U && trained_lanes != 2U && trained_lanes != 4U) ||
			    kms_dp14_norm_link_bw((u8)trained_bw) != trained_bw ||
			    trained_bw > eff_max_bw || trained_lanes > eff_max_lanes) {
				lt_ok = false;
			} else if (trained_bw != out_plan->link_bw ||
				   trained_lanes != out_plan->lane_count) {
				dsc_mode.sink_max_link_bw = (u8)trained_bw;
				dsc_mode.sink_max_lanes = (u8)trained_lanes;
				if (nv_rs_modeset_plan_dp_dsc(caps, caps_len, dpcd_60,
							      sizeof(dpcd_60), &dsc_mode,
							      out_plan) != 0 ||
				    !out_plan->dsc_enabled ||
				    out_plan->link_bw != trained_bw ||
				    out_plan->lane_count != trained_lanes) {
					lt_ok = false;
				}
			}
		}

		if (lt_ok) {
			kms_dp_mark_dsc_cleanup(dev, 0U, dpy_id, 0U);
			fec_ok = kms_dp_configure_fec_gsp(dev, dpy_id, true);
		} else if (head_live) {
			kms_dp_fake_train_locked(dev, dpy_id, eff_max_bw, eff_max_lanes,
						 &sink, caps_ok ? caps : NULL, caps_len);
		}

		/* Stock dp_connectorimpl.cpp:6762 -> 4510 -> 4524: exit SOR flush mode after
		 * link training + FEC enable, then enable sink DSC (DPCD 0x00160) and call
		 * DP_CONFIG_STREAM (0x00731362). */
		flush_ok = kms_set_sor_flush_mode_gsp(dev, sor, head, false);

		if (fec_ok && flush_ok) {
			kms_dp_mark_dsc_cleanup(dev, dpy_id, 0U, 0U);
			sink_dsc_ok = kms_dp_set_sink_dsc_enable_gsp(dev, dpy_id, true);
		}
		if (sink_dsc_ok)
			stream_ok = kms_dp_config_stream_sst_gsp(dev, head, sor, sor_proto,
								 out_plan->tu_size,
								 out_plan->watermark,
								 out_plan->hblank_sym,
								 out_plan->vblank_sym,
								 out_plan->dual_mode != 0U,
								 &stream_st);

		if (!(lt_ok && fec_ok && sink_dsc_ok && stream_ok && flush_ok)) {
			pr_warn("nvidia_rs_modeset: DSC link/stream fail dpy=0x%x head=%u sor=%u proto=0x%x lt=%u(st=0x%x err=0x%x) fec=%u flush=%u sink_dsc=%u stream=%u(st=0x%x tu=%u wm=%u hb=%u vb=%u)\n",
				dpy_id, head, sor, sor_proto, lt_ok ? 1U : 0U, st, err,
				fec_ok ? 1U : 0U, flush_ok ? 1U : 0U,
				sink_dsc_ok ? 1U : 0U, stream_ok ? 1U : 0U, stream_st,
				out_plan->tu_size, out_plan->watermark,
				out_plan->hblank_sym, out_plan->vblank_sym);
			kms_dp_teardown_dsc_locked(dev, dpy_id);
			memset(out_plan, 0, sizeof(*out_plan));
			return false;
		}
		pr_info("nvidia_rs_modeset: DP 1.4a DSC head=%u dpy=0x%x %ux%u pclk=%lluHz %ubpc bpp=%u.%04u slices=%u bw=0x%x lanes=%u tu=%u wm=%u hblank=%u vblank=%u\n",
			head, dpy_id, mode->hdisplay, mode->vdisplay,
			(unsigned long long)pclk_hz, is_10bpc ? 10U : 8U,
			out_plan->bpp_x16 >> 4, (out_plan->bpp_x16 & 0xfU) * 625U,
			out_plan->slice_count, out_plan->link_bw, out_plan->lane_count,
			out_plan->tu_size, out_plan->watermark,
			out_plan->hblank_sym, out_plan->vblank_sym);
		kms_dp_link_down_clear(dev, dpy_id);
		return true;
	}

try_uncomp_sst:
	/* Only the firmware display can request a global SST transition. */
#ifdef __KERNEL__
	if (dev->ca_boot_dpy && dev->ca_boot_dpy == dpy_id &&
	    head == dev->ca_boot_head && !dev->dp_manual_enabled &&
	    !prev_dsc_enabled && mode && sink.state == KMS_DP_SINK_LIVE && caps_ok &&
	    !uncomp_exceeded &&
	    (((sink.ext_block ? sink.ext_lanes : sink.base_lanes) & 0x80U) != 0U) &&
	    ca_can_switch_sst(dev)) {
		u32 bw = 0, tu = 0, wm = 0, hb = 0, vb = 0;
		int rc = 0;
		u8 power = 0;

		if (!kms_dp_select_sst_rate(caps, caps_len, true, false,
					    eff_max_bw, eff_max_lanes, mode,
					    pclk_hz, req_bps, is_10bpc,
					    &bw, &tu, &wm, &hb, &vb, &rc)) {
			pr_warn_once("ca-sst: keeping RM link control after preflight rc=%d\n", rc);
			goto rm_sst;
		}
		if (kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD_SET_POWER, &power, 1, false)) {
			u8 pwr_state = power & NV_DPCD_SET_POWER_VAL_MASK;

			if (pwr_state == NV_DPCD_SET_POWER_VAL_D3_PWRDWN ||
			    pwr_state == NV_DPCD_SET_POWER_VAL_D3_AUX_ON) {
				if (!kms_dp_write_power_state_locked(dev, dpy_id, true,
								     sink.wake_timeout_ms, true))
					return false;
				usleep_range(1000, 2000);
			}
		}
		/* Success latches device-wide manual mode until device reset, even
		 * if later training fails and Core bindings are restored. On rejection
		 * DP_CTRL below still has RM-managed stream programming. */
		(void)kms_enable_dp_manual_mode_gsp(dev);
	}
rm_sst:
#endif
	if (prev_dsc_enabled)
		kms_dp_mark_dsc_cleanup(dev, dpy_id, dpy_id, dpy_id);
	if ((kms_dp_pending_dsc_mask(dev) & dpy_id) != 0U &&
	    !kms_dp_teardown_dsc_locked(dev, dpy_id))
		return kms_fail(false, "dpy 0x%x: pending DSC teardown failed", dpy_id);

	/* Once manual DP mode has been latched (e.g. by a prior DSC commit), RM disables
	 * automatic DP watermark programming for the device, so every subsequent SST stream
	 * must validate and submit NV0073_CTRL_CMD_DP_CONFIG_STREAM (0x00731362). When the
	 * lowest bitrate-fitting rate fails watermark/blanking checks (e.g. tight HBlank at
	 * RBR), step up through higher supported rates before rejecting the mode. Uncompressed
	 * sessions without boot takeover keep RM auto-watermarks. */
	{
		u32 tu = 0U, wm = 0U, hb = 0U, vb = 0U;
		u32 trained_data = 0U, dp_err = 0U;
		bool have_wm;
		int last_wm_rc = 0;

		if (dev->dp_manual_enabled && !mode) {
			pr_warn("nvidia_rs_modeset: DP SST missing mode timings in manual mode dpy=0x%x\n",
				dpy_id);
			return false;
		}

		link_bw = 0U;
		if (!kms_dp_select_sst_rate(caps_ok ? caps : NULL, caps_len,
					    dev->dp_manual_enabled, legacy_fallback,
					    eff_max_bw, eff_max_lanes, mode,
					    pclk_hz, req_bps, is_10bpc,
					    &link_bw, &tu, &wm, &hb, &vb,
					    &last_wm_rc)) {
			if (dev->dp_manual_enabled && last_wm_rc != 0)
				pr_warn("nvidia_rs_modeset: DP SST precheck fail dpy=0x%x max_bw=0x%x lanes=%u w=%u htot=%u rc=%d\n",
					dpy_id, eff_max_bw, eff_max_lanes,
					mode->hdisplay, mode->htotal, last_wm_rc);
			return false;
		}
		have_wm = dev->dp_manual_enabled;

		/* NVIDIA DP SST only flushes an attached head. After the
		 * separate firmware detach, there is no active SOR to flush. */
#ifdef __KERNEL__
		if (dev->ca_boot_dpy && (ca_multi || dev->ca_boot_dpy == dpy_id) &&
		    sor < 4U && !dev->heads[head].hw_active &&
		    !dev->heads[head].hw_detach_pending &&
		    !(readl(dev->disp_bar0 + NVDISP_CORE_SOR_SET_CTRL_BASE + sor * 0x20U) & 0xffU))
			attached = false;
#endif
		flush_entered = attached && kms_set_sor_flush_mode_gsp(dev, sor, head, true);
		/* Stock dp_connectorimpl.cpp:6001: never train a live head if flush mode
		 * could not be entered (nor under manual DP mode). */
		if ((dev->dp_manual_enabled || head_live) && attached && !flush_entered)
			return kms_fail(false, "dpy 0x%x: SOR %u flush mode not entered", dpy_id, sor);

		st = kms_dp_ctrl_train(dev, dpy_id, cmd, link_bw, eff_max_lanes, &sink,
				       caps_ok ? caps : NULL, caps_len,
				       &trained_data, &dp_err);

		if (st != 0U && flush_entered && head_live)
			kms_dp_fake_train_locked(dev, dpy_id, eff_max_bw, eff_max_lanes,
						 &sink, caps_ok ? caps : NULL, caps_len);

		if (flush_entered)
			flush_ok = kms_set_sor_flush_mode_gsp(dev, sor, head, false);

		if (st == 0U && flush_ok && dev->dp_manual_enabled) {
			u32 trained_bw, trained_lanes;
			u32 stream_st = 0U;
			int wm_rc = 0;

			trained_lanes = trained_data & 0x1fU;
			trained_bw = (trained_data >> 8) & 0xffU;
			if ((trained_lanes != 1U && trained_lanes != 2U && trained_lanes != 4U) ||
			    kms_dp14_norm_link_bw((u8)trained_bw) != trained_bw) {
				trained_bw = link_bw;
				trained_lanes = eff_max_lanes;
			}
			if (!have_wm || trained_bw != link_bw || trained_lanes != eff_max_lanes) {
				wm_rc = nv_rs_modeset_calc_dp_sst_watermark(caps_ok ? caps : NULL,
									    caps_len, trained_bw,
									    trained_lanes, pclk_hz,
									    mode->hdisplay,
									    mode->htotal,
									    is_10bpc ? 10U : 8U,
									    &tu, &wm, &hb, &vb);
			}
			if (wm_rc != 0 ||
			    !kms_dp_config_stream_sst_gsp(dev, head, sor, sor_proto,
							  tu, wm, hb, vb, false, &stream_st)) {
				pr_warn("nvidia_rs_modeset: DP SST config_stream fail dpy=0x%x head=%u sor=%u bw=0x%x lanes=%u wm_rc=%d st=0x%x tu=%u wm=%u hb=%u vb=%u\n",
					dpy_id, head, sor, trained_bw, trained_lanes,
					wm_rc, stream_st, tu, wm, hb, vb);
				return false;
			}
		}
		if (st != 0U || !flush_ok) {
			/* NV0073_CTRL_DP_CTRL_PARAMS.err: bit 4 CLOCK_RECOVERY, 5
			 * CHANNEL_EQUALIZATION, 11:8 CR_DONE_LANE, 15:12 EQ_DONE_LANE, 29
			 * LINK_STATUS_DISCONNECTED, 30 INVALID_PARAMETER, 31 LINK_TRAINING. */
			return kms_fail(false, "dpy 0x%x: DP_CTRL train bw=0x%x lanes=%u st=0x%x err=0x%x flush=%d",
					dpy_id, link_bw, eff_max_lanes, st, dp_err, flush_ok);
		}
	}
	kms_dp_link_down_clear(dev, dpy_id);
	return true;
}

/* Stock dp_connectorimpl.cpp:3420-3422 powers up the eDP main link on every
 * attach; also wakes any DPMS-powered-down DP/eDP sink to D0 before training
 * when a modeset follows DPMS OFF directly. Returns true if it woke a DPMS-OFF
 * sink (eDP power-up while down or DPCD D0 write). */
static bool kms_dp_prepare_modeset_power_locked(struct nv_rs_kms_device *dev, u32 dpy_id)
{
	bool woke = false;

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	if ((READ_ONCE(dev->edp_dpy_mask) & dpy_id) != 0U) {
		bool was_down = kms_dp_link_down_test(dev, dpy_id);

		(void)kms_dp_main_link_ctrl_gsp(dev, dpy_id, true);
		if (was_down)
			woke = true;
	}
	if (kms_dp_wake_if_down_locked(dev, dpy_id, false, true))
		woke = true;
	return woke;
}

static bool kms_train_dp_link_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
				  u32 sor, u32 head, u32 sor_proto,
				  const struct nv_rs_kms_mode_timings *mode,
				  u64 pclk_hz, bool is_10bpc,
				  bool prev_dsc_enabled,
				  struct nv_rs_dp_dsc_plan *out_plan)
{
	bool woke, ok;

	mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
	woke = kms_dp_prepare_modeset_power_locked(dev, dpy_id);
	ok = kms_train_dp_link_locked(dev, dpy_id, sor, head, sor_proto, mode, pclk_hz,
				      is_10bpc, prev_dsc_enabled, out_plan);
	if (!ok && woke)
		kms_dp_mark_sleep_restore(dev, dpy_id, false);
	mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
	return ok;
}

static u32 nvdisp_cursor_size_code(u32 w)
{
	if (w <= 32U)
		return 0U; /* 32x32 */
	if (w <= 64U)
		return 1U; /* 64x64 */
	if (w <= 128U)
		return 2U; /* 128x128 */
	return 3U;         /* 256x256 */
}

static bool nvdisp_fourcc_is_10bpc(u32 fourcc)
{
	switch (fourcc) {
	case NV_DRM_FMT_ABGR2101010:
	case NV_DRM_FMT_XBGR2101010:
	case NV_DRM_FMT_ABGR16161616F:
	case NV_DRM_FMT_XBGR16161616F:
		return true;
	default:
		return false;
	}
}

static void kms_dp_refresh_sink_caps_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
					    bool connected, u32 gen);

/* Guards DP_MAIN_LINK_CTRL(POWERDOWN) against powering down an SOR still driving
 * another active display on a different head (stock divergence SD-4854).
 * Caller holds dev->commit_lock. */
static bool kms_dp_sor_shared_with_other_dpy_locked(const struct nv_rs_kms_device *dev,
						    u32 dpy_id)
{
	u32 h, other;

	for (h = 0U; h < dev->num_heads && h < NV_RS_KMS_MAX_HEADS; h++) {
		const struct nv_rs_kms_head_state *hs = &dev->heads[h];

		if (!hs->hw_active || hs->hw_dpy_id != dpy_id ||
		    hs->hw_sor == NVDISP_SOR_NONE)
			continue;
		for (other = 0U; other < dev->num_heads && other < NV_RS_KMS_MAX_HEADS; other++) {
			const struct nv_rs_kms_head_state *oh = &dev->heads[other];

			if (other != h && oh->hw_active &&
			    oh->hw_dpy_id != dpy_id && oh->hw_sor == hs->hw_sor)
				return true;
		}
	}
	return false;
}

static bool kms_dp_head_active_on_dpy(const struct nv_rs_kms_head_state *hs, u32 dpy_id)
{
	return hs->hw_active && !hs->hw_detach_pending &&
	       hs->hw_dpy_id == dpy_id &&
	       hs->hw_sor != NVDISP_SOR_NONE &&
	       (hs->hw_sor_proto == NVDISP_SOR_PROTO_DP_A ||
		hs->hw_sor_proto == NVDISP_SOR_PROTO_DP_B) &&
	       hs->hw_mode.hdisplay != 0U &&
	       hs->hw_mode.pixel_clock_khz != 0U;
}

/* Stock nvDPDeviceSetPowerState -> DeviceImpl::setPanelPowerParams (ogkm-580.178.04
 * nvdp-device.cpp:34, dp_deviceimpl.cpp:1240-1370). Routes DisplayPort/eDP DPMS to
 * DPCD 0x00600 (D0/D3) and NV0073_CTRL_CMD_DP_MAIN_LINK_CTRL instead of
 * SET_MONITOR_POWER (0x00730295), and retrains active heads when waking from D3 or
 * when the link was lost. See stock divergence SD-4854 for error propagation,
 * shared-SOR guard, retry ceiling, and Adaptive-Sync omission.
 * Caller holds dev->commit_lock (lock order: commit_lock -> dp_aux_lock -> conn_probe_lock -> dp_sink_lock). */
static int kms_dp_set_power_state_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, bool on)
{
	struct nv_rs_kms_dp_sink sink;
	bool is_edp, can_dpcd_power, edp_data_ok = false;
	bool has_active_head = false, has_pending_detach_head = false;
	bool panel_power_on = true, bypass_dpcd_off = false, dpcd_was_d0 = true;
	u32 h;
	int rc = 0;

	lockdep_assert_held(&dev->commit_lock);
	if (READ_ONCE(dev->removing))
		return -ENODEV;
	if (kms_dp_sink_index(dpy_id) < 0)
		return -EINVAL;

	for (h = 0U; h < dev->num_heads && h < NV_RS_KMS_MAX_HEADS; h++) {
		if (kms_dp_head_active_on_dpy(&dev->heads[h], dpy_id))
			has_active_head = true;
		else if (dev->heads[h].hw_active && dev->heads[h].hw_detach_pending &&
			 dev->heads[h].hw_dpy_id == dpy_id)
			has_pending_detach_head = true;
	}

	/* Load the cached sink state first so a replugged monitor (sink.connected == 1
	 * refreshed by kms_hotplug_work_fn while dsc_disconnected_mask is still set until
	 * the next probe/modeset) does not falsely early-return 0 without 0x600/retrain.
	 * Stock nvdp-device.cpp:39-41: a truly disconnected display returns 0 immediately
	 * with zero AUX/RM/Core traffic (even if a head is still attached). */
	mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
	kms_dp_sink_load(dev, dpy_id, &sink);
	mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
	if (!sink.connected &&
	    (kms_dp_is_disconnected(dev, dpy_id) ||
	     (!has_active_head && !has_pending_detach_head)))
		return 0;

	if (dev->core_ch_ready)
		(void)kms_wait_core_idle_gsp(dev);

	mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
	kms_dp_sink_load(dev, dpy_id, &sink);
	is_edp = (READ_ONCE(dev->edp_dpy_mask) & dpy_id) != 0U;
	can_dpcd_power = kms_dp_supports_power_state(sink.state, sink.dpcd_rev);

	if (is_edp)
		edp_data_ok = kms_dp_get_edp_data_gsp(dev, dpy_id, &panel_power_on, &dpcd_was_d0);
	else if (can_dpcd_power)
		dpcd_was_d0 = kms_dp_read_power_state_d0_locked(dev, dpy_id);
	else
		/* stock divergence SD-4854: DP 1.0 sinks skip 0x00600 read on ON. */
		dpcd_was_d0 = true;

	if (!on) {
		bool wrote_dpcd = false;

		/* Stock dp_deviceimpl.cpp:1267-1271 & dp_wardatabase.cpp:273,401:
		 * EDID-matched AUO/HP panels bypass DPCD 0x00600 power-off and return
		 * early without powering down the main link. */
		bypass_dpcd_off = sink.edid_war_valid
			? (sink.bypass_dpcd_off != 0U)
			: kms_dp_fetch_edid_war_locked(dev, dpy_id);
		if (bypass_dpcd_off) {
			rc = 0;
			goto out_unlock;
		}

		/* Stock dp_configcaps.cpp:1841-1893: DP 1.0 sinks skip 0x00600 but still
		 * power down the main link below. */
		if (can_dpcd_power) {
			if (!is_edp || (panel_power_on && dpcd_was_d0)) {
				if (!kms_dp_write_power_state_locked(dev, dpy_id, false,
								     sink.wake_timeout_ms, true)) {
					/* stock divergence SD-4854: return -EIO and skip
					 * MAIN_LINK_CTRL(POWERDOWN) so attribute rollback matches HW. */
					rc = -EIO;
					goto out_unlock;
				}
				wrote_dpcd = true;
			}
		}
		if (wrote_dpcd || (is_edp && edp_data_ok && (!panel_power_on || !dpcd_was_d0)))
			kms_dp_link_down_set(dev, dpy_id);
		/* stock divergence SD-4854: guard against blanking another active head on a shared SOR. */
		if (!kms_dp_sor_shared_with_other_dpy_locked(dev, dpy_id)) {
			u32 st = kms_dp_main_link_ctrl_gsp(dev, dpy_id, false);

			if (st == 0U) {
				kms_dp_link_down_set(dev, dpy_id);
			} else {
				pr_warn("nvidia_rs_modeset: DP_MAIN_LINK_CTRL dpy 0x%x powerdown: st=0x%x\n",
					dpy_id, st);
				if (!wrote_dpcd && (!can_dpcd_power || (is_edp && !edp_data_ok))) {
					/* stock divergence SD-4854: propagate MAIN_LINK_CTRL(POWERDOWN)
					 * failure as -EIO when 0x00600 was not written and GET_EDP_DATA
					 * did not confirm the panel was already off or in D3. */
					rc = -EIO;
				}
			}
		}
	} else {
		if (is_edp && !panel_power_on) {
			u32 st = kms_dp_main_link_ctrl_gsp(dev, dpy_id, true);

			if (st != 0U) {
				pr_warn("nvidia_rs_modeset: DP_MAIN_LINK_CTRL dpy 0x%x powerup: st=0x%x\n",
					dpy_id, st);
				/* stock divergence SD-4854: propagate eDP power-up failure as -EIO. */
				rc = -EIO;
				goto out_unlock;
			}
		}
		if (can_dpcd_power &&
		    !kms_dp_write_power_state_locked(dev, dpy_id, true,
						     sink.wake_timeout_ms, true)) {
			/* stock divergence SD-4854: propagate D0 wake failure as -EIO. */
			rc = -EIO;
			goto out_unlock;
		}
		/* If cached capabilities fell back to fake while asleep or on an earlier
		 * transient probe error, refresh them now that the sink is awake in D0
		 * so DSC/UHBR/wake-timeout data are present before link training. */
		if (sink.state != KMS_DP_SINK_LIVE) {
			u32 gen = kms_dp_sink_begin_obs(dev, dpy_id);

			kms_dp_refresh_sink_caps_locked(dev, dpy_id, true, gen);
			kms_dp_sink_load(dev, dpy_id, &sink);
		}
		/* A head whose earlier DSC wake failed or changed plan still has its sink
		 * DSC decoder torn down until a full modeset recovers it; keep returning
		 * -EIO with dp_link_down_mask armed instead of falsely reporting ON. */
		if (has_pending_detach_head) {
			kms_dp_link_down_set(dev, dpy_id);
			rc = -EIO;
			goto out_unlock;
		}
		/* Stock dp_deviceimpl.cpp:1338-1365: when waking a sleeping sink, an
		 * eDP panel that was off, a link powered down by DPMS, or any link
		 * reported lost by RM/DPCD lane status while an active DP head drives
		 * it, retrain the DP link in place. */
		if (has_active_head &&
		    (!dpcd_was_d0 || (is_edp && !panel_power_on) ||
		     kms_dp_link_down_test(dev, dpy_id) ||
		     kms_dp_link_is_lost_locked(dev, dpy_id))) {
			/* Latch the retrain obligation before attempting link training so
			 * an externally sleeping sink whose D0 write succeeds still retrains
			 * on the next ON request if retraining fails here. */
			kms_dp_link_down_set(dev, dpy_id);
			for (h = 0U; h < dev->num_heads && h < NV_RS_KMS_MAX_HEADS; h++) {
				struct nv_rs_kms_head_state *hs = &dev->heads[h];
				u64 pclk_hz;
				bool is_10bpc;

				if (!kms_dp_head_active_on_dpy(hs, dpy_id))
					continue;
				pclk_hz = (u64)hs->hw_mode.pixel_clock_khz * 1000ULL;
				is_10bpc = hs->hw_10bpc;
				if (!kms_train_dp_link_locked(dev, dpy_id, hs->hw_sor, h,
							      hs->hw_sor_proto, &hs->hw_mode,
							      pclk_hz, is_10bpc,
							      hs->hw_dsc_enabled,
							      &hs->pending_dsc_plan)) {
					pr_warn("nvidia_rs_modeset: DPMS wake link retrain failed dpy=0x%x head=%u\n",
						dpy_id, h);
					if (hs->hw_dsc_enabled) {
						kms_dp_teardown_dsc_locked(dev, dpy_id);
						hs->hw_detach_pending = true;
					}
					kms_dp_link_down_set(dev, dpy_id);
					rc = -EIO;
					break;
				}
				if ((hs->pending_dsc_plan.dsc_enabled != 0U) != hs->hw_dsc_enabled ||
				    (hs->hw_dsc_enabled &&
				     memcmp(&hs->pending_dsc_plan, &hs->hw_dsc_plan,
					    sizeof(hs->hw_dsc_plan)) != 0)) {
					pr_warn("nvidia_rs_modeset: DPMS wake DSC plan changed dpy=0x%x head=%u; forcing full modeset\n",
						dpy_id, h);
					if (hs->hw_dsc_enabled ||
					    hs->pending_dsc_plan.dsc_enabled != 0U)
						kms_dp_teardown_dsc_locked(dev, dpy_id);
					hs->hw_detach_pending = true;
					kms_dp_link_down_set(dev, dpy_id);
					rc = -EIO;
					break;
				}
			}
		}
		if (rc == 0)
			kms_dp_link_down_clear(dev, dpy_id);
	}

out_unlock:
	mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
	return rc;
}

/* Stock nvRmSetDpmsEvo (ogkm-580.178.04 nvkms-rm.c:2333): routes DP/eDP displays to
 * DPLib DPCD 0x00600 D0/D3 + DP_MAIN_LINK_CTRL and non-DP displays to
 * NV0073_CTRL_CMD_SPECIFIC_SET_MONITOR_POWER (0x00730295, 20 bytes). A modeset never
 * sends 0x00730295: RM refuses ON before the Core update, so an OFF at detach would
 * leave the SOR dark. Caller holds dev->commit_lock. */
static int kms_set_monitor_power_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, bool on)
{
	u8 params[20];
	u32 pwr = on ? 1U : 0U;
	u32 st;

	if (!dev || !dev->h_client || dpy_id == 0 || READ_ONCE(dev->removing))
		return -ENODEV;
	lockdep_assert_held(&dev->commit_lock);
	if (READ_ONCE(dev->dp_dpy_mask) & dpy_id)
		return kms_dp_set_power_state_gsp(dev, dpy_id, on);
	memset(params, 0, sizeof(params));
	memcpy(params + 4, &dpy_id, sizeof(dpy_id));
	memcpy(params + 8, &pwr, sizeof(pwr));
	st = kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
			    NV0073_CMD_SPECIFIC_SET_MONITOR_POWER, params, sizeof(params));
	if (st != 0)
		pr_warn("nvidia_rs_modeset: SET_MONITOR_POWER dpy 0x%x %s: st=0x%x\n",
			dpy_id, on ? "on" : "off", st);
	return st == 0 ? 0 : -EIO;
}

/* Map the nine single-plane RGB formats advertised by nvidia_rs_drm onto
 * NVC37E..NVCC7E SET_PARAMS.FORMAT codes; YUV and 1555 formats are not yet
 * implemented and return 0 so callers reject them cleanly (stock divergence SD-4866). */
static u32 nvdisp_fourcc_to_hw_fmt(u32 win_class, u32 fourcc)
{
	switch (fourcc) {
	case NV_DRM_FMT_RGB565:
		return 0xe8U;
	case NV_DRM_FMT_ARGB8888:
		return 0xcfU;
	case NV_DRM_FMT_XRGB8888:
		return 0xe6U;
	case NV_DRM_FMT_ABGR8888:
		return 0xd5U;
	case NV_DRM_FMT_XBGR8888:
		return 0xf9U;
	case NV_DRM_FMT_ABGR2101010:
		return 0xd1U;
	case NV_DRM_FMT_XBGR2101010:
		return (win_class == 0xc37eU) ? 0x22U : 0xd1U;
	case NV_DRM_FMT_ABGR16161616F:
	case NV_DRM_FMT_XBGR16161616F:
		return 0xcaU;
	default:
		return 0U;
	}
}

static u32 nvdisp_cursor_ctrl_disabled(const struct nv_rs_kms_device *dev)
{
	/* C57D+ (Turing) and C67D/C77D+ still validate FORMAT with ENABLE clear: the
	 * class rejects the cursor method outright when it is sent as 0. */
	return dev->caps.core_channel_class >= 0xc57dU ? 0xcfU : 0U;
}

static void kms_hw_push_cursor_core(struct nv_rs_kms_device *dev, u32 hbase,
				    const struct nv_rs_kms_head_commit *commit)
{
	bool cur_valid = false;

	if (commit->cursor_mem && commit->cursor_w > 0) {
		u32 sz_code = nvdisp_cursor_size_code(commit->cursor_w);
		/* ENABLE=1 (bit 31) | SIZE (sz_code << 8, bits 9:8) | FORMAT=A8R8G8B8 (0xcf, bits 7:0). */
		u32 cur_ctrl_val = 0x800000cfU | ((sz_code & 0x3U) << 8);

		if (nvdisp_core_is_c9_plus(dev)) {
			/* Blackwell C9/CA: only enable HW cursor when backed by a real VRAM
			 * offset (never program VRAM address 0x0 for non-vidmem buffers). */
			if (commit->cursor_mem->is_vidmem && commit->cursor_mem->vram_offset != 0ULL) {
				u64 caddr = commit->cursor_mem->vram_offset;
				u32 clo = ((u32)(caddr & ~0xfULL)) | 0x5U; /* VIDMEM | VALID */

				nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
						hbase + NVDISP_HEAD_SET_CUR_ADDR_HI,
						(u32)(caddr >> 32));
				nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
						hbase + NVDISP_HEAD_SET_CUR_ADDR_LO, clo);
				cur_valid = true;
			}
		} else if (commit->cursor_mem->rm_ctxdma_handle != 0) {
			u32 hctx = commit->cursor_mem->rm_ctxdma_handle;

			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_CTX_CURSOR0, hctx);
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_CTX_CURSOR1, hctx);
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_OFF_CURSOR0, 0U);
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_OFF_CURSOR1, 0U);
			cur_valid = true;
		}
		if (cur_valid) {
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_STORAGE_CURSOR, 0U);
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_CTRL_CURSOR, cur_ctrl_val);
			/* Premultiplied alpha cursor blend (EvoSetCursorImageC3):
			 * K1=255 | CURSOR_COLOR_FACTOR=K1 (2<<8) |
			 * VIEWPORT_COLOR_FACTOR=NEG_K1_TIMES_SRC (7<<12) | MODE=BLEND (0). */
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_CTRL_CURSOR_COMP, 0x000072ffU);
		}
	}
	if (!cur_valid) {
		if (!nvdisp_core_is_c9_plus(dev)) {
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_CTX_CURSOR0, 0U);
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_CTX_CURSOR1, 0U);
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_OFF_CURSOR0, 0U);
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_OFF_CURSOR1, 0U);
		}
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_CTRL_CURSOR,
				nvdisp_cursor_ctrl_disabled(dev));
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_CTRL_CURSOR_COMP, 0x000072ffU);
	}
}

/* Emits EVO3/EVO4 Core channel per-head DSC methods matching EvoSetDscParamsC5
 * (nvkms-evo3.c:7312-7398) and EvoSetDscParamsC9 (nvkms-evo4.c:1450-1535).
 * Guarded by core_channel_class >= 0xc57d so Volta (C37D) never receives DSC methods.
 * Enabled emits 35 push1 calls (280 bytes); disabled emits 2 push1 calls (16 bytes). */
static void kms_hw_push_dsc_core(struct nv_rs_kms_device *dev, u32 hbase,
				 const struct nv_rs_dp_dsc_plan *plan)
{
	u32 i;

	if (dev->caps.core_channel_class < 0xc57dU)
		return;

	if (plan && plan->dsc_enabled) {
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_DSC_CONTROL,
				plan->dsc_ctrl_val);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_DSC_PPS_CTRL,
				plan->dsc_pps_ctrl_val);
		for (i = 0; i < NVDISP_HEAD_DSC_PPS_DWORDS; i++) {
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_DSC_PPS_DATA0 + i * 4U,
					plan->pps[i]);
		}
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_DSC_PPS_HEAD,
				plan->dsc_pps_head_val);
	} else {
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_DSC_CONTROL, 0U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_DSC_PPS_CTRL, 0U);
	}
}

static bool kms_head_needs_quiesce(const struct nv_rs_kms_head_state *hs)
{
	return hs->hw_dsc_enabled || hs->hw_detach_pending;
}

/* The GOP can leave a core-to-window interlock set. Our independent
 * updates have no matching interlocked window update (NVCA7D 0x218/21c).
 * Clear both fields before the first detach and the following modeset. */
static void ca_independent_core_update(struct nv_rs_kms_device *dev, u32 head)
{
#ifdef __KERNEL__
	if (dev->ca_boot_dpy && (head == dev->ca_boot_head || ca_multi)) {
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put, 0x218U, 0U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put, 0x21cU, 0U);
	}
#else
	(void)dev;
	(void)head;
#endif
}

/* The boot head of the opt-in takeover (ca_sst) before the takeover: its window shows the firmware's surface. Not a head
 * this driver has set a mode on (hw_mode stays after a failed link training) or turned off (hw_win_off). */
static bool ca_firmware_head(const struct nv_rs_kms_device *dev, u32 head)
{
	const struct nv_rs_kms_head_state *hs = &dev->heads[head];

	return dev->ca_boot_dpy && head == dev->ca_boot_head && !dev->dp_manual_enabled &&
	       !hs->hw_active && !hs->hw_mode.hdisplay && !hs->hw_win_off;
}

/* Submits Core channel head detach (window detach, cursor off, CRC off, DISPLAY_ID0=0,
 * CORE_UPDATE) and waits until the update has latched, as stock's heads-off update does (nvEvoUpdateAndKickOff with
 * sync, 620.85.02 nvkms-evo.c), so scanout is confirmed quiesced before the caller touches DP sink DSC / GPU FEC link
 * controls or frees the display channels. -EBUSY may be tried again at once; -ETIMEDOUT has already waited 3 s.
 * `audio_returns`: the mode set that follows turns this head's audio on again, so the sound device stays present
 * (NV_ELD_PRE_MODESET in stock's nvHdmiDpEnableDisableAudio). */
static int kms_hw_detach_head_core(struct nv_rs_kms_device *dev, u32 head, bool audio_returns)
{
	u32 hbase, win = head;
	void __iomem *core_ctrl;
	struct nv_rs_kms_head_state *hs;
	bool firmware_head;

	if (!dev || head >= NV_RS_KMS_MAX_HEADS || !dev->hw_channels_ready ||
	    !dev->disp_bar0 || !dev->core_pb.cpu_va)
		return -EBUSY;

	hbase = nvdisp_head_base(dev, head);
	core_ctrl = dev->disp_bar0;
	hs = &dev->heads[head];

	/* ca_restore_boot() can give the firmware's window its owner back, but not its surface. The window goes off before
	 * the core is asked for room: DRM frees the old framebuffer after a refused commit too. */
	firmware_head = ca_firmware_head(dev, head);
	if (!firmware_head)
		kms_hw_detach_window(dev, head);

	if (!nvdisp_pb_make_room(core_ctrl, &dev->core_pb, &dev->core_put, 80U + KMS_CORE_SYNC_BYTES))
		return -EBUSY;
	/* Tear down head audio only after confirming Core ring space for detach. */
	kms_audio_disable_head(dev, hs, audio_returns);
	/* Detach the SOR as well: nouveau does it in
	 * nv50_sor_atomic_disable() -> nv_encoder->update(..., NULL, ...)
	 * -> SOR_SET_CONTROL = 0.  Leaving the SOR enabled keeps the output
	 * clocking after the driver is gone, and a freshly booted GSP-RM then
	 * fails to allocate the display core push buffer with NV_ERR_TIMEOUT
	 * (0x65) when the next driver loads.  Only a head that was assigned a
	 * display owns an SOR: an unassigned one still has hw_sor == 0 from its
	 * initial state, and writing SOR[0] there would detach whatever head
	 * currently drives it.  hw_dpy_id survives a timed-out disable, so a
	 * retry still detaches the SOR it was left owning, unless RM has given
	 * that SOR to another head since (580.178.04 nvkms-evo.c:5614). */
	if (hs->hw_dpy_id != 0 && hs->hw_sor != NVDISP_SOR_NONE)
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				NVDISP_CORE_SOR_SET_CTRL_BASE + hs->hw_sor * 0x20U, 0U);
	if (firmware_head)
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				NVDISP_CORE_WIN_SET_CTRL_BASE + win * 0x80U, 0x0fU);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
			hbase + NVDISP_HEAD_SET_CTRL_CURSOR,
			nvdisp_cursor_ctrl_disabled(dev));
	if (hs->crc_notifier_ready) {
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_CRC_CONTROL, 0U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_CONTEXT_DMA_CRC, 0U);
	}
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
			hbase + NVDISP_HEAD_SET_DISPLAY_ID0, 0U);
	ca_independent_core_update(dev, head);
	/* An empty push buffer only means that the engine took the methods. With the head still on, GSP-RM stalls when it
	 * frees the window channel. hw_channels_ready means that there is a notifier.
	 * stock divergence SD-57: a lost notification is an error here; stock logs it and goes on. */
	return kms_core_update_sync(dev, jiffies + msecs_to_jiffies(3000U)) ? 0 : -ETIMEDOUT;
}

static bool kms_dp_dpy_owned_by_other_head(const struct nv_rs_kms_device *dev,
					   const struct nv_rs_kms_head_state *hs,
					   u32 dpy_id)
{
	u32 h;

	for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++) {
		const struct nv_rs_kms_head_state *oh = &dev->heads[h];

		if (oh != hs && (oh->hw_active || oh->hw_detach_pending) &&
		    oh->hw_dpy_id == dpy_id)
			return true;
	}
	return false;
}

static bool kms_dp_drain_head_pending_mask(struct nv_rs_kms_device *dev,
					   struct nv_rs_kms_head_state *hs,
					   u32 skip_dpy_mask)
{
	u32 pending = hs->hw_pending_cleanup_dpy_mask & ~skip_dpy_mask;
	bool all_ok = true;
	u32 bit;

	for (bit = 0; bit < 32 && pending != 0U; bit++) {
		u32 dpy = 1U << bit;

		if (!(pending & dpy))
			continue;
		pending &= ~dpy;
		if (kms_dp_dpy_owned_by_other_head(dev, hs, dpy)) {
			kms_dp_update_head_cleanup(hs, 0U, dpy);
		} else if ((kms_dp_pending_dsc_mask(dev) & dpy) == 0U ||
			   kms_dp_teardown_dsc_gsp(dev, dpy)) {
			kms_dp_update_head_cleanup(hs, 0U, dpy);
		} else {
			all_ok = false;
		}
	}
	return all_ok;
}

static void kms_dp_record_rollback_cleanup(struct nv_rs_kms_device *dev,
					   struct nv_rs_kms_head_state *hs,
					   u32 dpy_id)
{
	if (kms_dp_dpy_owned_by_other_head(dev, hs, dpy_id)) {
		kms_dp_update_head_cleanup(hs, 0U, dpy_id);
		return;
	}
	if ((kms_dp_pending_dsc_mask(dev) & dpy_id) != 0U) {
		if (!kms_dp_teardown_dsc_gsp(dev, dpy_id))
			kms_dp_update_head_cleanup(hs, dpy_id, 0U);
		else
			kms_dp_update_head_cleanup(hs, 0U, dpy_id);
	} else {
		kms_dp_update_head_cleanup(hs, 0U, dpy_id);
	}
}

static bool kms_audio_returns(const struct nv_rs_kms_head_state *hs, u32 dpy_id, bool eligible)
{
	return eligible && (hs->hw_audio_active ? hs->hw_audio_dpy_id : hs->hw_audio_cleanup_dpy_id) == dpy_id;
}

/* Turns off `head` and any other head still referencing `new_dpy_id`, if it is on or its
 * prior detach is unconfirmed, before SOR/DP link controls
 * or sink DSC/FEC state are mutated. Returns 0 once safe to proceed. */
static int kms_hw_quiesce_heads_for_enable(struct nv_rs_kms_device *dev,
					   u32 head, u32 new_dpy_id, bool audio_returns)
{
	u32 h;

	for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++) {
		struct nv_rs_kms_head_state *oh = &dev->heads[h];

		if (h != head && oh->hw_dpy_id != new_dpy_id)
			continue;
		/* GSP-RM refuses to train the link of a head that is on (0xffff). Stock turns a DisplayPort head off in an
		 * update of its own first (IsProposedModeSetStateOneApiHeadIncompatible, 620.85.02 nvkms-modeset.c).
		 * stock divergence SD-2334: here this goes for every output. */
		if (oh->hw_active || kms_head_needs_quiesce(oh)) {
			int rc = kms_hw_detach_head_core(dev, h, kms_audio_returns(oh, new_dpy_id, audio_returns));

			if (rc) {
				oh->hw_detach_pending = true;
				if (oh->hw_dsc_enabled && oh->hw_dpy_id != 0)
					kms_dp_mark_dsc_cleanup(dev, oh->hw_dpy_id,
								oh->hw_dpy_id,
								oh->hw_dpy_id);
				return rc;
			}
			oh->hw_active = false;
			oh->hw_detach_pending = false;
			if (oh->hw_dsc_enabled && oh->hw_dpy_id != 0) {
				kms_dp_mark_dsc_cleanup(dev, oh->hw_dpy_id,
							oh->hw_dpy_id,
							oh->hw_dpy_id);
				if (h != head)
					oh->hw_disable_cleanup_pending = true;
			}
			oh->hw_dsc_enabled = false;
			memset(&oh->hw_dsc_plan, 0, sizeof(oh->hw_dsc_plan));
		}
		/* Preserve oh->hw_disable_cleanup_pending and oh->hw_dpy_id on h != head
		 * until the enabling head completes link cleanup or takes Core ownership. */
	}
	return 0;
}

/* Reads sink DP 2.0/2.1 128b/132b UHBR capability (DPCD 0x02206/0x00006 bit 1 +
 * 0x02215 bits [2:0]) and maps it to NV0073_CTRL_CMD_DP_GET_CAPS::uhbr_mask
 * layout (bit 0 = UHBR10, bit 1 = UHBR13.5, bit 2 = UHBR20).
 * Returns 0 with `*out_mask` populated when DPCD reads succeeded (including a
 * confirmed zero mask for non-UHBR sinks), or -EIO when AUX reads failed. */
static int kms_dp_read_rx_uhbr_mask_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
					u32 *out_mask)
{
	u8 coding_cap = 0U, rates = 0U;
	u32 mask = 0U;
	bool coding_ok;

	if (!out_mask)
		return -EINVAL;
	*out_mask = 0U;

	coding_ok = kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD20_MAIN_LINK_CODING_CAP,
					    &coding_cap, 1U, false);
	if (!coding_ok || coding_cap == 0U) {
		u8 base_cap = 0U;

		coding_ok = kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD_MAIN_LINK_CODING_CAP,
						    &base_cap, 1U, false);
		if (coding_ok)
			coding_cap = base_cap;
	}
	if (!coding_ok)
		return -EIO;
	if ((coding_cap & 0x02U) == 0U)
		return 0;
	if (!kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD20_128B_132B_LINK_RATES,
				     &rates, 1U, false))
		return -EIO;
	if (rates & 0x01U)
		mask |= 0x1U; /* UHBR10 */
	if (rates & 0x04U)
		mask |= 0x2U; /* UHBR13.5 */
	if (rates & 0x02U)
		mask |= 0x4U; /* UHBR20 */
	*out_mask = mask;
	return 0;
}

/* An explicit wire format policy must agree at validation and submission.
 * The framebuffer format and the link depth are independent. */
static bool ca_use_rgb8(const struct nv_rs_kms_device *dev, u32 dpy, u32 type)
{
	if (!dev->ca_boot_dpy || !ca_rgb8)
		return false;
	if (dpy == dev->ca_boot_dpy)
		return type == NV_RS_KMS_CONN_DP;
	return ca_multi && (type == NV_RS_KMS_CONN_DP || type == NV_RS_KMS_CONN_HDMI);
}

/* CA7D has four tiles. Keep the firmware pair reserved and select a free
 * tile from the other two, taking both head and window ownership into account.
 * Never base this choice on connector order or a display ID. */
static int ca_secondary_tile(void __iomem *bar, u32 head, u32 win)
{
	u32 j, used = 0;

	for (j = 0; j < 4U; j++)
		if (j != head)
			used |= readl(bar + NVDISP_CORE_HEAD_BASE + j * 0x800U + 0x60U);
	for (j = 0; j < 8U; j++)
		if (j != win)
			used |= readl(bar + NVDISP_CORE_WIN_SET_CTRL_BASE + j * 0x80U + 0x14U);
	if (!(used & BIT(2)))
		return 2;
	if (!(used & BIT(3)))
		return 3;
	return -EBUSY;
}

/* Only the hardware commit requires a running boot head. Atomic
 * validation checks the proposed state, including simultaneous enables.
 * After boot-DP reconnect, existing side scanout may continue, but the next
 * modeset must enable the boot output too or disable all heads. */
static int ca_check_route(const struct nv_rs_kms_device *dev, u32 dpy, u32 head)
{
	u32 primary = dev->ca_boot_head;
	u32 mask;

	if (!ca_multi || !dev->ca_boot_dpy || kms_dp_is_disconnected(dev, dev->ca_boot_dpy))
		return 0;
	mask = ca_possible_heads(dev, dpy, dev->ca_boot_dpy, BIT(dev->num_heads) - 1U);
	if (head >= NV_RS_KMS_MAX_HEADS || !(mask & BIT(head)))
		return -EINVAL;
	if (dpy == dev->ca_boot_dpy)
		return 0;
	if (!dev->heads[primary].hw_active || dev->heads[primary].hw_detach_pending ||
	    dev->heads[primary].hw_dpy_id != dev->ca_boot_dpy)
		return -EINVAL;
	return 0;
}

/* The boot binding is immutable. Sample disconnect state once per
 * transaction so the allowed heads and dependency cannot disagree. */
void nv_rs_kms_boot_route(struct nv_rs_kms_device *dev, u32 *head,
			  u32 *dpy, u32 *side_mask)
{
	*head = 0;
	*dpy = 0;
	*side_mask = 0;
	if (!dev || !ca_multi || !dev->ca_boot_dpy)
		return;
	*head = dev->ca_boot_head;
	if (kms_dp_is_disconnected(dev, dev->ca_boot_dpy))
		return;
	*dpy = dev->ca_boot_dpy;
	*side_mask = ca_possible_heads(dev, 0, *dpy, BIT(dev->num_heads) - 1U) &
		     ~BIT(*head);
}
EXPORT_SYMBOL(nv_rs_kms_boot_route);

struct ca_boot_state {
	u32 sor, window, display, cursor;
};

/* Best effort only. Restoring the old Core bindings cannot undo a lost
 * physical link. Keep the binding pending for detach on the next attempt.
 */
static void ca_restore_boot(struct nv_rs_kms_device *dev, u32 head,
			    const struct ca_boot_state *boot)
{
	u32 hbase = NVDISP_CORE_HEAD_BASE + head * 0x800U;
	u32 sor = NVDISP_CORE_SOR_SET_CTRL_BASE + dev->ca_boot_sor * 0x20U;

	dev->heads[head].hw_detach_pending = true;
	if (!nvdisp_pb_make_room(dev->disp_bar0, &dev->core_pb, &dev->core_put, 64U))
		return;
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, sor, boot->sor);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
			NVDISP_CORE_WIN_SET_CTRL_BASE + head * 0x80U, boot->window);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
			hbase + NVDISP_HEAD_SET_CTRL_CURSOR, boot->cursor);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
			hbase + NVDISP_HEAD_SET_DISPLAY_ID0, boot->display);
	ca_independent_core_update(dev, head);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_UPDATE, 0U);
	nvdisp_pb_kickoff(dev->disp_bar0, dev->core_put);
	if (!nvdisp_pb_wait_idle(dev->disp_bar0, dev->core_put))
		pr_warn_ratelimited("nvidia_rs_modeset: firmware head %u restore timed out\n", head);
}

/* Loads the previous live sink slot when the display is currently asleep in DPMS D3
 * (dp_link_down_mask set) and no hotplug unplug IRQ has hit this displayId since that
 * slot was sampled, so probe/hotplug AUX failures during sleep do not overwrite cached
 * receiver capabilities with fake defaults without merging stale caps across a monitor
 * swap or invalidating unrelated sleeping displays (stock divergence SD-22). */
static bool kms_dp_load_asleep_live_sink(struct nv_rs_kms_device *dev, u32 dpy_id,
					 struct nv_rs_kms_dp_sink *out)
{
	int idx = kms_dp_sink_index(dpy_id);

	if (!dev || idx < 0 || !kms_dp_link_down_test(dev, dpy_id))
		return false;
	kms_dp_sink_load(dev, dpy_id, out);
	return out->state == KMS_DP_SINK_LIVE &&
	       out->unplug_seq == (u32)atomic_read(&dev->dp_unplug_seq[idx]);
}

static bool kms_dp_keep_live_caps_while_asleep(struct nv_rs_kms_device *dev,
					       u32 dpy_id, u32 gen)
{
	struct nv_rs_kms_dp_sink prev;

	if (!kms_dp_load_asleep_live_sink(dev, dpy_id, &prev))
		return false;
	prev.connected = 1U;
	return kms_dp_sink_store_checked(dev, dpy_id, &prev, gen, true, prev.unplug_seq);
}

/* Verifies that a connected sink's EDID identity (ManufID, ProductID, Serial: bytes
 * 8..15) does not conflict with a sleeping sink slot when the 16-byte primary DPCD
 * block matched. Populates the candidate slot's EDID fields when readable without
 * mutating dev->dp_sink directly (preserving generation-check safety). If EDID is
 * unreadable while the same monitor sleeps in D3, returns true so sleeping caps stay
 * intact. Caller holds kms_dp_aux_mutex(dev, dpy_id). */
static bool kms_dp_edid_identity_matches_locked(struct nv_rs_kms_device *dev,
						u32 dpy_id,
						const struct nv_rs_kms_dp_sink *prev,
						struct nv_rs_kms_dp_sink *slot)
{
	u8 hdr[16];

	lockdep_assert_held(kms_dp_aux_mutex(dev, dpy_id));
	if (!prev->edid_id_valid || !dev->rm_disp_ready || !dev->has_physical_connectors)
		return true;
	if (kms_fetch_edid_rm_locked(dev, dpy_id, NULL, NV_RS_KMS_EDID_MAX_BYTES,
				     sizeof(hdr), NULL, hdr, false) != 0)
		return true;
	kms_dp_sink_apply_edid(slot, hdr, sizeof(hdr));
	return slot->edid_id_valid &&
	       memcmp(slot->edid_id, prev->edid_id, sizeof(slot->edid_id)) == 0;
}

/* Probe and hotplug. Reads 0x000e, then the 16-byte block at 0x2200 when bit 7
 * is set and at 0x0000 otherwise (parseAndReadCaps). Diagnostic rate/lane bytes
 * come from that same block; the unused side is not read on this path.
 * A failure of either read installs populateFakeDpcd's HBR3 x4 and drops a
 * previous sink, except while dp_link_down_mask is set (DPMS D3 sleep) with an
 * unchanged unplug sequence, where a previously live sink slot and its optional
 * 0x02211/DSC/FEC/UHBR/EDID-WAR fields are preserved across failed probes only
 * when the sink identity (16-byte primary DPCD block + readable EDID bytes 8..15)
 * matches so replacement monitors never inherit stale caps. DSC, FEC, UHBR and
 * LTTPR land in the same slot, so atomic_check and training do not read
 * capabilities again; a failed read of one of those keeps the slot live. A failed
 * LTTPR read leaves the DPCD count at 0. A failed DFP_GET_INFO leaves the RM count
 * unknown, so training will not set TRAIN_PHY_REPEATER. A store whose generation
 * is older than the latest connection observation is dropped.
 * stock divergence SD-22: one attempt. Stock notifyHPD(true) retries while
 * dpcdOffline, and notifyHPD(false) reads REV before faking. */
static void kms_dp_refresh_sink_caps_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
					    bool connected, u32 gen)
{
	struct nv_rs_kms_dp_sink slot, prev;
	bool keep_asleep = false;
	int idx = kms_dp_sink_index(dpy_id);
	u32 unplug_seq;
	u8 aux_rd = 0U, block[16];
	u8 lttpr[3];
	bool base_ok = false, ext_ok = false, block_ok = false, ext_block = false;
	u32 bw, lanes;

	kms_dp_sink_make_fake(&slot);
	if (!dev || !dev->h_client || idx < 0 || !connected) {
		kms_dp_sink_store(dev, dpy_id, &slot, gen);
		return;
	}
	unplug_seq = (u32)atomic_read(&dev->dp_unplug_seq[idx]);
	slot.connected = 1U;

	if (!kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD14_TRAINING_AUX_RD_INTERVAL,
				     &aux_rd, 1U, false)) {
		if (kms_dp_keep_live_caps_while_asleep(dev, dpy_id, gen))
			return;
		kms_dp_log_caps(dpy_id, 0U, false, 0U, 0U, false, 0U, 0U, false,
				KMS_DP_FAKE_LINK_BW, KMS_DP_FAKE_LANES, false);
		kms_dp_sink_store(dev, dpy_id, &slot, gen);
		return;
	}
	slot.aux_rd = aux_rd;
	ext_block = kms_dp_ext_block_present(aux_rd);
	memset(block, 0, sizeof(block));
	block_ok = kms_dp_aux_transfer_gsp(dev, dpy_id,
					   ext_block ? NV_DPCD14_EXTENDED_REV : NV_DPCD_REV,
					   block, sizeof(block), false);
	if (block_ok && ext_block) {
		slot.ext_bw = block[1];
		slot.ext_lanes = block[2];
		slot.ext_ok = 1U;
		ext_ok = true;
	} else if (block_ok) {
		slot.base_bw = block[1];
		slot.base_lanes = block[2];
		slot.base_ok = 1U;
		base_ok = true;
	}
	slot.ext_block = ext_block ? 1U : 0U;
	if (!block_ok) {
		if (kms_dp_keep_live_caps_while_asleep(dev, dpy_id, gen))
			return;
		kms_dp_log_caps(dpy_id, aux_rd, ext_block, slot.base_bw, slot.base_lanes,
				base_ok, slot.ext_bw, slot.ext_lanes, ext_ok,
				KMS_DP_FAKE_LINK_BW, KMS_DP_FAKE_LANES, false);
		kms_dp_sink_make_fake(&slot);
		slot.connected = 1U;
		slot.aux_rd = aux_rd;
		slot.ext_block = ext_block ? 1U : 0U;
		kms_dp_sink_store(dev, dpy_id, &slot, gen);
		return;
	}

	memcpy(slot.cap_block, block, sizeof(slot.cap_block));
	slot.unplug_seq = unplug_seq;
	{
		u8 preserved_mask = 0U;

		keep_asleep = kms_dp_load_asleep_live_sink(dev, dpy_id, &prev) &&
			      kms_dp_sink_identity_matches(&prev, aux_rd, slot.ext_block, block) &&
			      kms_dp_edid_identity_matches_locked(dev, dpy_id, &prev, &slot);
		if (keep_asleep) {
			if (!slot.edid_war_valid && prev.edid_war_valid) {
				slot.edid_war_valid = 1U;
				slot.bypass_dpcd_off = prev.bypass_dpcd_off;
				preserved_mask |= 0x01U;
			}
			if (!slot.edid_id_valid && prev.edid_id_valid) {
				slot.edid_id_valid = 1U;
				memcpy(slot.edid_id, prev.edid_id, sizeof(slot.edid_id));
				preserved_mask |= 0x02U;
			}
		}

		bw = kms_dp_exact_link_bw(block[1]);
		lanes = kms_dp_exact_lanes(block[2]);
		slot.state = KMS_DP_SINK_LIVE;
		slot.connected = 1U;
		slot.bw = (u8)bw;
		slot.lanes = (u8)lanes;
		slot.dpcd_rev = block[0];
		/* Stock dp_configcaps.cpp:440-455 reads 0x02211 unconditionally on every live sink. */
		{
			u8 wake_req = 0U;
			u32 wake_sz = 0U, wake_reply = 0xffU, wake_st;

			wake_st = kms_dp_aux_xfer_once_gsp(dev, dpy_id,
							   NV_DPCD14_EXTENDED_DPRX_SLEEP_WAKE_TIMEOUT_REQUEST,
							   &wake_req, 1U, false,
							   &wake_sz, &wake_reply, NULL);
			if (kms_dp_aux_is_ack(wake_st, wake_reply, wake_sz)) {
				slot.wake_timeout_ms = kms_dp_parse_wake_timeout_ms(wake_req);
			} else if (keep_asleep) {
				slot.wake_timeout_ms = prev.wake_timeout_ms;
				preserved_mask |= 0x04U;
			}
		}
		{
			u8 fec = 0U;

			if (kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD14_DSC_CAPS_BASE,
						    slot.dsc, sizeof(slot.dsc), false) &&
			    kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD14_FEC_CAPABILITY,
						    &fec, 1U, false)) {
				slot.dsc_ok = 1U;
				slot.fec_cap = fec;
			} else if (keep_asleep && prev.dsc_ok) {
				memcpy(slot.dsc, prev.dsc, sizeof(slot.dsc));
				slot.dsc_ok = 1U;
				slot.fec_cap = prev.fec_cap;
				preserved_mask |= 0x08U;
			}
		}
		{
			u32 uhbr = 0U;

			if (kms_dp_read_rx_uhbr_mask_gsp(dev, dpy_id, &uhbr) == 0) {
				slot.uhbr_known = 1U;
				slot.uhbr_mask = (u8)uhbr;
			} else if (keep_asleep && prev.uhbr_known) {
				slot.uhbr_known = 1U;
				slot.uhbr_mask = prev.uhbr_mask;
				preserved_mask |= 0x10U;
			}
		}
		/* Stock resets phyRepeaterCount to 0 and only overwrites it after a
		 * successful LTTPR read. A NACK therefore compares as count 0. */
		slot.phy_dpcd = 0U;
		slot.phy_dpcd_ok = 1U;
		memset(lttpr, 0, sizeof(lttpr));
		if (kms_dp_aux_transfer_gsp(dev, dpy_id, NV_DPCD14_LTTPR_REV,
					    lttpr, sizeof(lttpr), false))
			slot.phy_dpcd = (u8)kms_dp_map_phy_repeater(lttpr[2]);
		{
			u8 params[16];
			u32 flags = 0U;

			memset(params, 0, sizeof(params));
			memcpy(params + 0x04, &dpy_id, sizeof(dpy_id));
			if (kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
					   NV0073_CMD_DFP_GET_INFO, params,
					   sizeof(params)) == 0) {
				memcpy(&flags, params + 0x08, sizeof(flags));
				slot.phy_rm = (u8)((flags >> 26) & 0xfU);
				slot.phy_rm_ok = 1U;
			}
		}
		kms_dp_log_caps(dpy_id, aux_rd, ext_block, slot.base_bw, slot.base_lanes,
				base_ok, slot.ext_bw, slot.ext_lanes, ext_ok, bw, lanes, true);
		/* Recheck dp_unplug_seq at publication so an unplug IRQ arriving mid-refresh
		 * invalidates any fields preserved from the previous sleeping sink. */
		if (preserved_mask != 0U) {
			if (!kms_dp_sink_store_checked(dev, dpy_id, &slot, gen, true, unplug_seq)) {
				if (preserved_mask & 0x01U) {
					slot.edid_war_valid = 0U;
					slot.bypass_dpcd_off = 0U;
				}
				if (preserved_mask & 0x02U) {
					slot.edid_id_valid = 0U;
					memset(slot.edid_id, 0, sizeof(slot.edid_id));
				}
				if (preserved_mask & 0x04U)
					slot.wake_timeout_ms = 0U;
				if (preserved_mask & 0x08U) {
					slot.dsc_ok = 0U;
					memset(slot.dsc, 0, sizeof(slot.dsc));
					slot.fec_cap = 0U;
				}
				if (preserved_mask & 0x10U) {
					slot.uhbr_known = 0U;
					slot.uhbr_mask = 0U;
				}
				kms_dp_sink_store(dev, dpy_id, &slot, gen);
			}
		} else {
			kms_dp_sink_store(dev, dpy_id, &slot, gen);
		}
	}
}

static void kms_dp_refresh_sink_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
					 bool connected, u32 gen)
{
	mutex_lock(kms_dp_aux_mutex(dev, dpy_id));
	kms_dp_refresh_sink_caps_locked(dev, dpy_id, connected, gen);
	mutex_unlock(kms_dp_aux_mutex(dev, dpy_id));
}

/* Side-effect-free mode validation shared between DRM mode_valid / atomic_check
 * and kms_hw_commit_head() (before quiescing any active head). Evaluates across
 * all eligible GPU SORs so a fallback connector sor_index with lower capability
 * never causes a false rejection when another eligible SOR can carry the mode.
 * Rejects pre-C97D >31-bit pixel clocks and DP modes requiring unavailable DSC
 * (including on DP 2.1 UHBR-capable GPUs where manual DP mode is refused to
 * preserve RM-managed UHBR across outputs when the sink lacks a fitting rate). */
static int kms_validate_mode_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
				    u32 connector_type, u32 sor_index,
				    const struct nv_rs_kms_mode_timings *mode,
				    const struct nv_rs_kms_dp_sink *sink,
				    bool is_10bpc)
{
	u64 pclk_hz, tmds_hz, req_bps, req_mbps;
	u32 max_sors, n_sors, pref_sor, sor_proto, s, idx;
	u8 sor_caps[4][NV0073_DP_GET_CAPS_SIZE_620];
	u32 sor_caps_len[4];
	bool sor_caps_ok[4];
	u32 sor_max_bw[4], sor_dp_vers[4], sor_uhbr_mask[4];
	u32 sink_max_bw = 0U, sink_max_lanes = 0U, eff_max_lanes = 4U;
	bool legacy_fallback;
	u8 dpcd_60[NV_DPCD14_DSC_CAPS_LEN];
	u8 fec_cap = 0U;
	struct nv_rs_dp_dsc_plan *plan = NULL;
	int rc = -EINVAL;

	if (!dev || !mode || mode->pixel_clock_khz == 0U ||
	    mode->hdisplay == 0U || mode->vdisplay == 0U)
		return -EINVAL;

	pclk_hz = (u64)mode->pixel_clock_khz * 1000ULL;
	if (dev->caps.core_channel_class != 0U &&
	    dev->caps.core_channel_class < 0xc97dU && pclk_hz > 0x7fffffffULL)
		return -EINVAL;

	if (!dev->rm_disp_ready || dev->h_client == 0U ||
	    !dev->has_physical_connectors || dpy_id == 0U)
		return 0;
	tmds_hz = is_10bpc ? div_u64(pclk_hz * 5ULL, 4U) : pclk_hz;
	if (connector_type == NV_RS_KMS_CONN_HDMI) {
		struct nv_rs_kms_hdmi_sink hdmi_sink;

		if (is_10bpc &&
		    !kms_hdmi_tmds_10bpc_allowed(dev->caps.core_channel_class,
						 pclk_hz, tmds_hz))
			return -EINVAL;
		kms_hdmi_sink_load(dev, dpy_id, &hdmi_sink);
		if (!kms_hdmi_mode_allowed(&hdmi_sink, dev->caps.core_channel_class,
					   tmds_hz)) {
			if (!is_10bpc)
				kms_fail(0, "dpy 0x%x: HDMI sink rejects %ux%u tmds %llu Hz (scdc=%u max_tmds=%u MHz frl=%u)",
					 dpy_id, mode->hdisplay, mode->vdisplay,
					 (unsigned long long)tmds_hz,
					 hdmi_sink.scdc_present ? 1U : 0U,
					 hdmi_sink.max_tmds_mhz,
					 hdmi_sink.max_frl_rate);
			return -EINVAL;
		}
		return 0;
	}
	if (connector_type != NV_RS_KMS_CONN_DP &&
	    connector_type != NV_RS_KMS_CONN_EDP)
		return 0;

	sor_proto = kms_query_or_protocol_gsp(dev, dpy_id, connector_type, tmds_hz);
	if (sor_proto != NVDISP_SOR_PROTO_DP_A && sor_proto != NVDISP_SOR_PROTO_DP_B)
		return 0;

	/* No AUX. Probe and hotplug filled the slot; empty is the fake ceiling.
	 * The caller supplies one snapshot so a 10-to-8 bpc retry cannot mix slots. */
	if (!sink)
		return -EINVAL;
	sink_max_bw = sink->bw;
	sink_max_lanes = sink->lanes;
	eff_max_lanes = sink_max_lanes;
	legacy_fallback = false;
	req_bps = pclk_hz * (is_10bpc ? 30ULL : 24ULL);
	req_mbps = div_u64(req_bps + 999999ULL, 1000000ULL);

	max_sors = dev->caps.max_sors ? dev->caps.max_sors : 4U;
	n_sors = (max_sors > 4U) ? 4U : max_sors;
	pref_sor = (sor_index < n_sors) ? sor_index : 0U;

	for (s = 0U; s < n_sors; s++) {
		u32 cap_rate = 0U, dp_vers = 0U, uhbr_mask = 0U, max_bw = 0x1eU;

		sor_caps_len[s] = 0U;
		sor_caps_ok[s] = kms_query_dp_caps_gsp(dev, s, sor_caps[s], &sor_caps_len[s]);
		if (sor_caps_ok[s]) {
			memcpy(&cap_rate, sor_caps[s] + 0x08, sizeof(cap_rate));
			memcpy(&dp_vers, sor_caps[s] + 0x0c, sizeof(dp_vers));
			memcpy(&uhbr_mask, sor_caps[s] + 0x10, sizeof(uhbr_mask));
			switch (cap_rate & 0x7U) {
			case 1U: max_bw = 0x06U; break;
			case 2U: max_bw = 0x0aU; break;
			case 3U: max_bw = 0x14U; break;
			case 4U: max_bw = 0x1eU; break;
			default: break;
			}
			if ((dp_vers & 0x4U) && uhbr_mask != 0U)
				dev->dp_uhbr_capable = true;
		}
		sor_max_bw[s] = max_bw;
		sor_dp_vers[s] = dp_vers;
		sor_uhbr_mask[s] = uhbr_mask;
	}

	for (idx = 0U; idx < n_sors; idx++) {
		u32 sor = (pref_sor + idx) % n_sors;
		bool is_alt_sor = (sor != pref_sor);
		u32 eff_max_bw = sor_max_bw[sor];
		u64 max_uncomp_bps, nominal_uncomp_bps;
		bool uncomp_exceeded;

		/* Only a verified capability read on an alternate SOR may override a
		 * preferred-SOR rejection; keep fallback defaults for pref_sor only. */
		if (is_alt_sor && !sor_caps_ok[sor])
			continue;

		if (sink_max_bw != 0U && sink_max_bw < eff_max_bw)
			eff_max_bw = sink_max_bw;

		max_uncomp_bps = kms_dp14_uncomp_cap_bps_margin(eff_max_bw, eff_max_lanes);
		uncomp_exceeded = req_bps >= max_uncomp_bps;
		if (!uncomp_exceeded) {
			if (!dev->dp_manual_enabled) {
				rc = 0;
				break;
			}
			if (kms_dp_select_sst_rate(sor_caps_ok[sor] ? sor_caps[sor] : NULL,
						   sor_caps_ok[sor] ? sor_caps_len[sor] : 0U,
						   true, legacy_fallback,
						   eff_max_bw, eff_max_lanes, mode,
						   pclk_hz, req_bps, is_10bpc,
						   NULL, NULL, NULL, NULL, NULL, NULL)) {
				rc = 0;
				break;
			}
			continue;
		}

		nominal_uncomp_bps =
			kms_dp14_uncomp_cap_mbps(eff_max_bw, eff_max_lanes) * 1000000ULL;

		if (!dev->dp_manual_enabled && dev->dp_uhbr_capable) {
			u32 sink_uhbr = (sink->state == KMS_DP_SINK_LIVE && sink->uhbr_known) ?
				sink->uhbr_mask : 0U;
			u32 eff_uhbr_mask = sor_uhbr_mask[sor] & sink_uhbr;

			if (((sor_dp_vers[sor] & 0x4U) &&
			     kms_dp2x_uhbr_has_rate(eff_uhbr_mask, eff_max_lanes, req_mbps)) ||
			    req_bps <= nominal_uncomp_bps) {
				rc = 0;
				break;
			}
			continue;
		}

		if (dev->caps.core_channel_class < 0xc57dU || !sor_caps_ok[sor] ||
		    sink_max_bw == 0U || sink_max_lanes == 0U ||
		    mode->htotal <= mode->hdisplay) {
			if (!dev->dp_manual_enabled && req_bps <= nominal_uncomp_bps) {
				rc = 0;
				break;
			}
			continue;
		}

		if (sink->state == KMS_DP_SINK_LIVE && sink->dsc_ok) {
			memcpy(dpcd_60, sink->dsc, sizeof(dpcd_60));
			fec_cap = sink->fec_cap;
		} else {
			fec_cap = 0U;
		}
		if (sink->state != KMS_DP_SINK_LIVE || !sink->dsc_ok) {
			if (!dev->dp_manual_enabled && req_bps <= nominal_uncomp_bps) {
				rc = 0;
				break;
			}
			continue;
		}
		if (!plan) {
			plan = kzalloc(sizeof(*plan), GFP_KERNEL);
			if (!plan) {
				rc = -ENOMEM;
				break;
			}
		}
		{
			struct nv_rs_dp_dsc_mode dsc_mode;
			int plan_rc;

			memset(&dsc_mode, 0, sizeof(dsc_mode));
			dsc_mode.pclk_hz = pclk_hz;
			dsc_mode.core_class = dev->caps.core_channel_class;
			dsc_mode.hactive = mode->hdisplay;
			dsc_mode.htotal = mode->htotal;
			dsc_mode.vactive = mode->vdisplay;
			dsc_mode.bpc = is_10bpc ? 10U : 8U;
			dsc_mode.sink_fec_cap = fec_cap;
			dsc_mode.sink_max_link_bw = (u8)sink_max_bw;
			dsc_mode.sink_max_lanes = (u8)sink_max_lanes;
			plan_rc = nv_rs_modeset_plan_dp_dsc(sor_caps[sor], sor_caps_len[sor],
							    dpcd_60, sizeof(dpcd_60),
							    &dsc_mode, plan);
			if ((plan_rc == 0 && plan->dsc_enabled &&
			     plan->link_bw <= eff_max_bw &&
			     plan->lane_count <= eff_max_lanes) ||
			    (!dev->dp_manual_enabled && req_bps <= nominal_uncomp_bps)) {
				rc = 0;
				break;
			}
		}
	}

	kfree(plan);
	/* A 10 bpc refusal is routine: the caller retries at 8 bpc, and only that failing is an error. */
	if (rc == -EINVAL && !is_10bpc)
		kms_fail(0, "dpy 0x%x: no SOR carries %ux%u pclk %llu at 8 bpc (%llu Mbps, sink bw 0x%x lanes %u, state %u, manual %d)",
			 dpy_id, mode->hdisplay, mode->vdisplay, pclk_hz,
			 req_mbps, sink_max_bw, sink_max_lanes, sink ? sink->state : 0U,
			 dev->dp_manual_enabled);
	return rc;
}

/* The output starts at the framebuffer's depth and, as stock nvDowngradeColorBpc after a failed
 * DP IsModePossible, drops from 10 to 8 bpc when the link cannot carry 10.
 * shortcut: stock goes on to 6 bpc for RGB; nothing here programs a 6 bpc PIXEL_DEPTH yet. */
static int kms_validate_output_bpc_locked(struct nv_rs_kms_device *dev, u32 dpy_id,
					  u32 connector_type, u32 sor_index,
					  const struct nv_rs_kms_mode_timings *mode,
					  u32 fb_format, bool *out_10bpc)
{
	bool is_10bpc = nvdisp_fourcc_is_10bpc(fb_format) &&
			!ca_use_rgb8(dev, dpy_id, connector_type);
	struct nv_rs_kms_dp_sink sink;
	int rc;

	kms_dp_sink_load(dev, dpy_id, &sink);
	rc = kms_validate_mode_locked(dev, dpy_id, connector_type, sor_index, mode,
				      &sink, is_10bpc);

	if (rc == -EINVAL && is_10bpc) {
		is_10bpc = false;
		rc = kms_validate_mode_locked(dev, dpy_id, connector_type, sor_index, mode,
					      &sink, false);
	}
	if (rc == 0 && out_10bpc)
		*out_10bpc = is_10bpc;
	return rc;
}

static int kms_validate_mode(struct nv_rs_kms_device *dev, u32 dpy_id,
			     u32 connector_type, u32 sor_index,
			     const struct nv_rs_kms_mode_timings *mode,
			     u32 fb_format)
{
	int rc;

	if (!dev)
		return -EINVAL;
	mutex_lock(&nv_rs_kms_lock);
	rc = kms_validate_output_bpc_locked(dev, dpy_id, connector_type, sor_index,
					    mode, fb_format, NULL);
	mutex_unlock(&nv_rs_kms_lock);
	return rc;
}

/* Wait up to 100 ms (curs507a_space -> nvif_msec 100) for the CursorImm PIO
 * channel's FREE_COUNT to reach free_min.  CursorImm writes are posted through
 * the PIO channel; point and update each wait separately in nouveau. */
static bool kms_kepler_cursor_imm_wait_free(void __iomem *cur_ctrl,
					    u32 free_min, u32 *free_out)
{
	ktime_t deadline = ktime_add_us(ktime_get(), 100000ULL);
	u32 reads = 0;
	u32 free_cnt;

	for (;;) {
		free_cnt = readl(cur_ctrl + NV_KEP_CURSOR_IMM_FREE) & 0x3fU;
		if (free_cnt >= free_min)
			break;
		if (ktime_after(ktime_get(), deadline))
			break;
		if (reads++ < 200U)
			udelay(1);
		else
			msleep(1);
	}
	*free_out = free_cnt;
	return free_cnt >= free_min;
}

/* Write CursorImm PIO hotspot coordinates and trigger immediate update (no Core/Window push).
 * Kepler (cl917a): kep_bar0 + 0x4d000 + head*0x1000 (user 13 + head),
 * Free>=4 before point +0x84 and again before update +0x80 (curs507a).
 * Pre-Kepler (cl507a/c37a/etc): disp_bar0 + 0x58000 + head*stride, Free>=2, point +0x208,
 * update +0x200.  Stock divergence SD-1951d: the Kepler CursorImm window lives at a different
 * BAR0 offset and uses different register offsets than the pre-Kepler path. */
static void kms_hw_cursor_imm_move(struct nv_rs_kms_device *dev, u32 head, s32 x, s32 y)
{
	bool kepler = (dev->caps.disp_class == 0x9170U);
	void __iomem *cur_ctrl;
	u32 pos = (((u32)y & 0xffffU) << 16) | ((u32)x & 0xffffU);
	u32 free_min, point_off, update_off, free_cnt = 0;
	u32 free0 = 0, free_p = 0, free_u = 0;
	u32 point_rb = 0, update_rb = 0;
	bool point_ok = false, update_ok = false;
	int tries;

	if (kepler) {
		if (!dev->kep_bar0)
			return;
		cur_ctrl = dev->kep_bar0 + NV_KEP_CURSOR_IMM_BASE +
			   head * NV_KEP_CURSOR_IMM_STRIDE;
		free_min = NV_KEP_CURSOR_IMM_FREE_MIN;
		point_off = NV_KEP_CURSOR_IMM_POINT_OUT;
		update_off = NV_KEP_CURSOR_IMM_UPDATE;
		free0 = readl(cur_ctrl + NV_KEP_CURSOR_IMM_FREE) & 0x3fU;
		point_ok = kms_kepler_cursor_imm_wait_free(cur_ctrl, free_min,
							    &free_p);
		if (point_ok) {
			writel(pos, cur_ctrl + point_off);
			point_rb = readl(cur_ctrl + point_off);
			update_ok = kms_kepler_cursor_imm_wait_free(cur_ctrl,
								     free_min,
								     &free_u);
		}
		if (update_ok) {
			writel(0U, cur_ctrl + update_off);
			update_rb = readl(cur_ctrl + update_off);
		}
		if (kep_cursor_log)
			pr_info("nvidia_rs_modeset: Kepler B1 head%u cursor imm move: pos %d,%d free %u/%u/%u point %#x update %#x ok %u/%u\n",
				head, x, y, free0, free_p, free_u,
				point_rb, update_rb,
				point_ok ? 1U : 0U, update_ok ? 1U : 0U);
		return;
	} else {
		if (!dev->disp_bar0)
			return;
		cur_ctrl = dev->disp_bar0 + 0x58000U +
			   head * NV_UDISP_CHANNEL_STRIDE;
		free_min = 2U;
		point_off = 0x208U;
		update_off = 0x200U;
	}

	/* FREE_COUNT is bits 5:0 (NV917A_FREE / cl507a FREE); mask so a stray
	 * upper-bit read cannot fake free space. */
	for (tries = 0; tries < 10; tries++) {
		free_cnt = readl(cur_ctrl + NV_KEP_CURSOR_IMM_FREE) & 0x3fU;
		if (free_cnt >= free_min)
			break;
		udelay(1);
	}
	if (free_cnt >= free_min) {
		writel(pos, cur_ctrl + point_off);
		writel(0U, cur_ctrl + update_off);
	}
}

static int nvdisp_win_resolve_src_rect(const struct nv_rs_kms_head_commit *commit,
				       u32 *out_point_in, u32 *out_crop_wh)
{
	u32 src_x, src_y, src_w, src_h;

	if (!commit || !out_point_in || !out_crop_wh)
		return -EINVAL;
	src_x = commit->src_x;
	src_y = commit->src_y;
	src_w = commit->src_w ? commit->src_w : commit->fb_width;
	src_h = commit->src_h ? commit->src_h : commit->fb_height;

	if (commit->fb_width == 0U || commit->fb_height == 0U ||
	    commit->fb_width > 0xffffU || commit->fb_height > 0xffffU ||
	    src_w == 0U || src_h == 0U ||
	    src_x >= commit->fb_width || src_y >= commit->fb_height ||
	    src_w > commit->fb_width - src_x || src_h > commit->fb_height - src_y ||
	    src_x > 0xffffU || src_y > 0xffffU ||
	    src_w > 0x7fffU || src_h > 0x7fffU)
		return -EINVAL;

	*out_point_in = ((src_y & 0xffffU) << 16) | (src_x & 0xffffU);
	*out_crop_wh = ((src_h & 0x7fffU) << 16) | (src_w & 0x7fffU);

	return 0;
}

/* is_vidmem of an import starts as what userspace asked for: only a video memory address that RM or the allocator
 * returned may be scanned out. Offset 0 is such an address, fbdev's buffer gets it on GB203 and GB206. */
static bool kms_scanout_vram_unresolved(const struct nv_rs_kms_memory *mem)
{
	return mem && mem->is_vidmem &&
	       !container_of(mem, struct nv_rs_kms_mem_entry, mem)->scanout_vram_valid;
}

/* Verifies/re-arms a physical head's HW vblank IRQ and publishes the result to
 * hs->vblank_irq_armed so callers never trust stale armed state or stay wedged
 * after a transient re-arm failure. */
static bool kms_rearm_head_vblank_irq(struct nv_rs_kms_device *dev, u32 head)
{
	struct nv_rs_kms_head_state *hs;

	if (!dev || head >= dev->num_heads || head >= NV_RS_KMS_MAX_HEADS)
		return false;
	hs = &dev->heads[head];
#ifdef __KERNEL__
	if (dev->rm_open && hs->vblank_irq_slot >= 0)
		WRITE_ONCE(hs->vblank_irq_armed,
			   nv_rs_modeset_rearm_vblank_intr(dev->gpu_id, head) == 0);
#endif
	return READ_ONCE(hs->vblank_irq_armed);
}

static u32 kms_kepler_base_format(u32 fourcc)
{
	switch (fourcc) {
	case NV_DRM_FMT_XRGB8888:
	case NV_DRM_FMT_ARGB8888:
		return NV_KEP_BASE_FORMAT_A8R8G8B8;
	case NV_DRM_FMT_XBGR8888:
	case NV_DRM_FMT_ABGR8888:
		return NV_KEP_BASE_FORMAT_A8B8G8R8;
	case NV_DRM_FMT_XBGR2101010:
	case NV_DRM_FMT_ABGR2101010:
		return NV_KEP_BASE_FORMAT_A2B10G10R10;
	case NV_DRM_FMT_RGB565:
		return NV_KEP_BASE_FORMAT_R5G6B5;
	default:
		return 0U;
	}
}

/* Shared Kepler B1 surface checks (SD-1951d): the VRAM-allocation predicate
 * (scannable, sized, with a token or RM handle) and the 256-aligned
 * base+offset -> 32-bit address>>8 encoding every SET_CONTEXT_DMA_* method
 * consumes.  Split in two so the primary and cursor validators keep their
 * existing check ordering (token check first, address encoding after the
 * per-surface geometry checks). */
static int kms_kepler_b1_mem_scannable(const struct nv_rs_kms_memory *mem)
{
	if (!mem->is_vidmem || mem->no_scanout || !mem->size ||
	    (!mem->vram_token && !mem->rm_mem_handle))
		return -EOPNOTSUPP;
	return 0;
}

static int kms_kepler_b1_mem_address(const struct nv_rs_kms_memory *mem,
				     u64 off, u64 *address_out)
{
	u64 address;

	if ((mem->vram_offset & 0xffULL) || (off & 0xffULL))
		return -EINVAL;
	if (check_add_overflow(mem->vram_offset, off, &address))
		return -EINVAL;
	if ((address >> 8) > 0xffffffffULL)
		return -EINVAL;
	*address_out = address;
	return 0;
}

/* Validate the surface B1 is about to program against the allocation DRM
 * authorized.  The EVO fetches through a GPU-wide user-VRAM context, so the
 * 256-byte encoded address, the layout selected from the framebuffer modifier
 * and the whole tiled/linear footprint (including fb_offset) must stay inside
 * that one allocation.  Fail closed before any pushbuffer method is encoded. */
static int kms_kepler_b1_validate_surface(const struct nv_rs_kms_device *dev,
					  const struct nv_rs_kms_head_commit *commit,
					  bool block_linear, u32 blockh,
					  u32 *fb_off_out)
{
	const struct nv_rs_kms_memory *mem = commit->primary_mem;
	u64 off, address, pitch, footprint, min_pitch;
	u64 width = commit->fb_width;
	u64 height = commit->fb_height;
	u32 format;

	if (!dev || !commit || !mem || !fb_off_out)
		return -EINVAL;
	if (kms_kepler_b1_mem_scannable(mem))
		return -EOPNOTSUPP;
	if (!width || !height || !commit->fb_pitch)
		return -EINVAL;

	format = kms_kepler_base_format(commit->fb_format);
	if (!format)
		return -EOPNOTSUPP;
	min_pitch = width * ((format == NV_KEP_BASE_FORMAT_R5G6B5) ? 2ULL : 4ULL);
	if ((u64)commit->fb_pitch < min_pitch)
		return -EINVAL;

	off = commit->fb_offset;
	pitch = commit->fb_pitch;
	if (kms_kepler_b1_mem_address(mem, off, &address))
		return -EINVAL;

	if (block_linear) {
		u64 rows_per_block, cols, rows, blocks;

		if (blockh > 5U)
			return -EINVAL;
		if ((pitch & 63ULL) || (pitch >> 6) > 0x1fffULL)
			return -EINVAL;
		rows_per_block = 8ULL << blockh;
		cols = (pitch + 63ULL) / 64ULL;
		rows = (height + rows_per_block - 1ULL) / rows_per_block;
		if (check_mul_overflow(cols, rows, &blocks) ||
		    check_mul_overflow(blocks, 1ULL << blockh, &blocks) ||
		    check_mul_overflow(blocks, 512ULL, &footprint))
			return -EINVAL;
	} else {
		if ((pitch & 0xffULL) || (pitch >> 8) > 0x1fffULL)
			return -EINVAL;
		if (check_mul_overflow(height - 1ULL, pitch, &footprint) ||
		    check_add_overflow(footprint, min_pitch, &footprint))
			return -EINVAL;
	}
	if (check_add_overflow(footprint, off, &footprint))
		return -EINVAL;
	if (footprint > mem->size)
		return -EINVAL;

	*fb_off_out = (u32)(address >> 8);
	return 0;
}

/* Validate the cursor surface for Kepler B1 Core channel programming and
 * compute the HEAD_SET_CONTROL_CURSOR value.  Returns 0 on success with
 * *off_out = encoded VRAM offset (address >> 8) and *ctrl_out = control word.
 *
 * Constraints (REA B9.1 _nv002246kms + nouveau curs507a_acquire + disp.c):
 *   - VRAM-backed memory with a valid token/handle
 *   - ARGB8888 format only (Kepler cursor format field is 1 = A8R8G8B8)
 *   - Square dimensions, one of 32/64/128 (Kepler max 128: nouveau disp.c
 *     forces 128 because 256 requires 4K-page migration not yet implemented)
 *   - Packed pitch (width * 4 bytes for ARGB8888)
 *   - LINEAR or INVALID modifier only (cursors are never block-linear)
 *   - 256-byte aligned VRAM offset, 32-bit encoded address
 *   - Single-plane footprint within the allocation
 *
 * Control word encoding (cl917d.h HEAD_SET_CONTROL_CURSOR):
 *   ENABLE(31) | COMPOSITION_PREMULT(29:28) | SIZE(27:26) | FORMAT(25:24)
 *   DRM_MODE_BLEND_PREMULTI(0) -> COMPOSITION bits = 01 (PREMULT_ALPHA_BLEND)
 *   DRM_MODE_BLEND_COVERAGE(1) -> COMPOSITION bits = 00 (ALPHA_BLEND)
 *
 * Stock divergence SD-1951d: the 470 _nv002246kms accepts 256x256 when the
 * device max exceeds 0xff; Kepler B1 caps at 128 following nouveau's
 * conservative limit (the 470 path uses a different cursor surface model).
 */
static int kms_kepler_b1_validate_cursor(const struct nv_rs_kms_device *dev,
					 const struct nv_rs_kms_head_commit *commit,
					 u32 *off_out, u32 *ctrl_out)
{
	const struct nv_rs_kms_memory *mem = commit->cursor_mem;
	u64 off, address, footprint;
	u32 w, h, size_code;

	if (!dev || !commit || !mem || !off_out || !ctrl_out)
		return -EINVAL;
	if (kms_kepler_b1_mem_scannable(mem))
		return -EOPNOTSUPP;

	/* Format: ARGB8888 only. */
	if (commit->cursor_format != NV_DRM_FMT_ARGB8888)
		return -EOPNOTSUPP;

	/* Modifier: LINEAR or INVALID only (no block-linear cursors). */
	if (commit->cursor_modifier != NV_KEP_FORMAT_MOD_LINEAR &&
	    commit->cursor_modifier != NV_KEP_FORMAT_MOD_INVALID)
		return -EOPNOTSUPP;

	w = commit->cursor_w;
	h = commit->cursor_h;
	if (!w || !h || w != h)
		return -EINVAL;

	switch (w) {
	case 32:  size_code = NV_KEP_CURSOR_SIZE_W32;  break;
	case 64:  size_code = NV_KEP_CURSOR_SIZE_W64;  break;
	case 128: size_code = NV_KEP_CURSOR_SIZE_W128; break;
	default:  return -EOPNOTSUPP;
	}

	/* Packed pitch required (curs507a_acquire). */
	if (commit->cursor_pitch != w * 4U)
		return -EINVAL;

	/* VRAM address: 256-byte aligned base and offset, 32-bit encoded. */
	off = commit->cursor_offset;
	if (kms_kepler_b1_mem_address(mem, off, &address))
		return -EINVAL;

	/* Single-plane packed footprint. */
	footprint = (u64)(h - 1U) * commit->cursor_pitch + (u64)w * 4U;
	if (check_add_overflow(footprint, off, &footprint))
		return -EINVAL;
	if (footprint > mem->size)
		return -EINVAL;

	/* Control word. */
	*ctrl_out = NV_KEP_CURSOR_ENABLE | NV_KEP_CURSOR_FMT_A8R8G8B8 |
		    size_code;
	if (commit->cursor_blend == 0U)  /* DRM_MODE_BLEND_PREMULTI */
		*ctrl_out |= NV_KEP_CURSOR_COMPOSITION_PREMULT;

	*off_out = (u32)(address >> 8);
	return 0;
}

/* Emit the 470-exact Kepler B1 cursor program sequence on the Core channel
 * (REA B9.1 _nv000274kms).  Nine DWORDs (36 bytes) in three packets:
 *
 *   1. HEAD_SET_PRESENT_CONTROL_CURSOR (0x47c) = 0  [2 DWORDs, count=1]
 *      MODE_MONO (bits 1:0 = 0).
 *   2. HEAD_SET_OFFSETS_CURSOR(0..1) + HEAD_SET_CONTEXT_DMAS_CURSOR(0..1)
 *      (0x484..0x490) = [off, off, ctxdma, ctxdma]  [5 DWORDs, count=4]
 *      Incrementing method packet: four consecutive methods from 0x484.
 *   3. HEAD_SET_CONTROL_CURSOR (0x480) = ctrl  [2 DWORDs, count=1]
 *
 * For disable / no cursor: off=0, ctxdma=0, ctrl=NV_KEP_CURSOR_CTRL_NULL.
 * For enable: off=validated VRAM offset>>8, ctxdma=NV_KEP_HANDLE_VRAM,
 * ctrl from kms_kepler_b1_validate_cursor().
 *
 * The caller must have reserved 36 bytes via nvdisp_pb_make_room().
 * Stock divergence SD-1951d: nouveau head917d_curs_set() omits the 0x47c
 * present-control write and uses non-incrementing single-method packets;
 * the 470 binary uses the incrementing 4-data-word form and always writes
 * 0x47c first.  We follow the 470 sequence for exact parity.
 */
static void kms_kepler_b1_push_cursor_core(struct nv_rs_kms_device *dev,
					   u32 hbase, u32 cursor_off,
					   u32 cursor_ctxdma, u32 cursor_ctrl)
{
	struct nv_rs_modeset_dma_buf *core_pb = &dev->kep_core_pb;
	u32 *put = &dev->kep_core_put;
	u32 packet[4];

	/* 1. PRESENT_CONTROL_CURSOR = 0 (MONO). */
	nvdisp_pb_push1(core_pb, put, hbase + NV_KEP_HEAD_PRESENT_CURSOR, 0U);

	/* 2. OFFSETS_CURSOR(0..1) + CONTEXT_DMAS_CURSOR(0..1), incrementing. */
	packet[0] = cursor_off;
	packet[1] = cursor_off;
	packet[2] = cursor_ctxdma;
	packet[3] = cursor_ctxdma;
	nvdisp_pb_push_n(core_pb, put, hbase + NV_KEP_HEAD_OFFSETS_CURSOR,
			 packet, 4U);

	/* 3. CONTROL_CURSOR = ctrl. */
	nvdisp_pb_push1(core_pb, put, hbase + NV_KEP_HEAD_CURSOR_CTRL,
			cursor_ctrl);
}

/* head917d_base: USABLE | PIXEL_DEPTH(BPP_32/BPP_16) | BASE_LUT USAGE_1025. */
static u32 kms_kepler_base_bounds(u32 format)
{
	u32 depth = (format == NV_KEP_BASE_FORMAT_R5G6B5) ? 1U : 3U;

	return NV_KEP_BASE_BOUNDS_LUT | 1U | (depth << 8);
}

/* kep_crc_probe readback: the notifier is a 2-word header {status, reserved}
 * followed by 16-byte entries {status, compositor_crc, output_crc[0],
 * output_crc[1]}. Print the head's own readback of the two methods (does the
 * class even latch them?), the ring header and a scan of the entries: how many
 * were written, the newest one and the first one. The differential part of the
 * fetch proof is userspace repainting the surface and re-reading the ring, so
 * this report only has to be an honest, complete snapshot. (gists/
 * kepler_crc_probe.py decodes the same ring from userspace through BAR1; that
 * copy is deliberately independent of the driver's own readback.) */
static void kep_crc_report(struct nv_rs_kms_device *dev, const char *tag)
{
	u32 written = 0, first = 0, last_i = 0, last = 0, diff = 0;
	u32 hbase = NV_KEP_CORE_HEAD_BASE(0);
	u32 i;

	if (!dev->kep_crc_ready || !dev->kep_crc_va)
		return;

	/* entry n lives at 0x08 + n*0x10; output_crc[0] is the 3rd word. */
	for (i = 0; i < NV_KEP_CRC_ENTRIES; i++) {
		u32 crc = readl(dev->kep_crc_va + 0x10U + i * 0x10U);

		if (crc == 0U)
			continue;
		if (written == 0U)
			first = crc;
		else if (crc != first)
			diff++;
		written++;
		last_i = i;
		last = crc;
	}
	pr_info("nvidia_rs_modeset: Kepler B1 crc %s: written %u diff %u first %#x last %u/%#x status %#x ctl %#x dma %#x\n",
		tag, written, diff, first, last_i, last,
		readl(dev->kep_crc_va),
		readl(dev->kep_bar0 + hbase + NV_KEP_HEAD_CRC_CONTROL),
		readl(dev->kep_bar0 + hbase + NV_KEP_HEAD_CRC_DMA));
}

/* Run-38: bring the DP link up *after* the commit's channel traffic.
 *
 * nvkm never powers an OR per commit: nvkm_disp_init leaves every OR in the
 * posted 'normal' state (base.c: ior->func->power(ior, true, true, true, true,
 * true)) and a DPMS-on programs links/power before the AUX training
 * (dp.c: nvkm_dp_train_links -> dp->links, dp->power, nvkm_dp_train_link).
 * The core channel's SOR_SET_CONTROL method (0x660240, gf119_sor_state's asy
 * route) resets the GPU-side link as part of the commit, so everything the
 * commit wrote into 0x61dxxx before the kick is gone by the time the channel
 * has drained: every run-37 wait_idle dump read 0x61d004 = 0, 0x613300 = 0 and
 * the SOR only came back at the *next* commit's sor_up -- four seconds later,
 * and then only until that commit's own kick reset it again. Re-power and
 * re-clock the SOR here, after the channel, and run the one-shot sink bring-up
 * (DPCD dump, D3->D0 wake, link training) against a live SOR. */
static int kep_b1_link_up(struct nv_rs_kms_device *dev, u32 head)
{
	u32 ch;
	int rc;

	kep_sor_tap(dev, "link-up-in", 0U);
	/* Run-55: keep link-up identical to run-51. Runs 52/53/54 passed
	 * dp_tail=false when kep_dp_scripts and tried to re-power the lanes
	 * after restore_regs; run-51 (dp_tail=true here) completed 70+ AUX
	 * transactions, while run-52 hung at tx 9, run-53 at tx 17 (with
	 * power after restore) and run-54 at tx 1 (with power+enable after
	 * restore). Order is the only remaining pre-dump difference: run-51
	 * runs power+enable inside kms_kepler_sor_up BEFORE restore_regs,
	 * while 53/54 ran them after. Call it exactly as run-51 does and let
	 * the scripts path only change the post-dump training sequence. */
	rc = kms_kepler_sor_up(dev, true);
	if (rc != 0)
		return rc;
	rc = kep_sor_restore_regs(dev);
	if (rc != 0)
		return rc;
	rc = kep_sor_restore_link(dev);
	if (rc != 0)
		return rc;
	{
		bool want_train = kep_dp_scripts || kep_dp_train;

		if (!kep_dpcd_probe && !want_train) {
			kep_sor_dp_status(dev, head, "post-link-up");
			return 0;
		}
		if (dev->kep_dpcd_done && (!want_train || dev->kep_dp_trained)) {
			kep_sor_dp_status(dev, head, "post-link-up");
			return 0;
		}
	}

	ch = 0xffffffffU;
	if (!dev->kep_dpcd_done) {
		dev->kep_dpcd_done = true;
		ch = kep_dpcd_dump(dev);
		if (ch != 0xffffffffU) {
			dev->kep_dp_ch = ch;
			dev->kep_dp_ch_valid = true;
			if (kep_edp_wake)
				kep_edp_wake_run(dev, ch);
		}
	} else if (dev->kep_dp_ch_valid) {
		ch = dev->kep_dp_ch;
	}
	if (ch != 0xffffffffU) {
		if (kep_dp_scripts) {
			if (!kep_dp_scripts_train(dev, ch)) {
				/* A script path that could not reach the sink or the
				 * SOR window must not leave the lanes unpowered: fall
				 * back to the legacy power tail, then re-assert the
				 * enable bit the scripts' BeforeLinkTraining set.
				 * The fallback is not completed CR/EQ training. */
				pr_warn("nvidia_rs_modeset: Kepler B1 dp scripts: failed, legacy lane power fallback\n");
				dev->kep_dp_trained = false;
				kep_sor_dp_power(dev);
				rc = -EIO;
			} else {
				dev->kep_dp_trained = true;
			}
			kep_sor_dp_enable(dev);
		} else if (kep_dp_train) {
			if (kep_dp_train_run(dev, ch)) {
				dev->kep_dp_trained = true;
			} else {
				dev->kep_dp_trained = false;
				rc = -EIO;
			}
		}
	} else if (kep_dp_scripts || kep_dp_train) {
		/* The one-shot DPCD probe did not find a channel, so training
		 * cannot run; report failure so commit does not adopt enabled
		 * display state without a trained link. */
		dev->kep_dp_trained = false;
		rc = -EIO;
	}
	kep_sor_dp_status(dev, head, "post-link-up");
	return rc;
}

/* 470 _nv002306kms output-LUT conversion: (value >> 2) & 0xfff8.  Stock
 * truncates to a 14-bit unity-range slot aligned to 8; caller adds 0x6000. */
static u16 kep_lut_extract14(u16 value)
{
	return (u16)((value >> 2) & 0xfff8U);
}

/* Program the output LUT state from the DRM GAMMA_LUT blob.  The table is
 * uploaded to the spare VRAM buffer only when it changed (or B1 was rebuilt),
 * matching head907d_olut_load + nv50_lut_load's double buffering.  Returns 0
 * and records the LUT_LO/HI values the Core batch must emit; gamma_lut == NULL
 * records the disabled state. */
static int kms_kepler_lut_prepare(struct nv_rs_kms_device *dev,
				  const struct nv_rs_kms_color_lut *in,
				  u32 size, bool changed)
{
	u32 buf, mode, i;
	u64 origin;

	if (!in || size == 0U) {
		dev->kep_lut_active = false;
		return 0;
	}
	if (!dev->kep_lut_ready || !dev->kep_lut_va)
		return -EOPNOTSUPP;
	if (size != 256U && size != 1024U)
		return -EINVAL;

	if (changed || !dev->kep_lut_loaded || dev->kep_lut_cur != (const void *)in ||
	    dev->kep_lut_size != size) {
		void __iomem *mem;

		/* Reuse an unsubmitted prepared buffer on retries so a pre-submit
		 * -EBUSY cannot rotate into the table hardware still scans out. */
		buf = dev->kep_lut_pending ? (u32)dev->kep_lut_buffer :
		      (dev->kep_lut_active_buffer ? 0U : 1U);
		origin = (dev->kep_lut_vram +
			  (u64)buf * NV_KEP_LUT_BUFFER_STRIDE) >> 8;
		if (origin > 0xffffffffULL)
			return -EINVAL;
		mem = dev->kep_lut_va +
		      (size_t)buf * NV_KEP_LUT_BUFFER_STRIDE;
		for (i = 0; i < size; i++) {
			writew((u16)(kep_lut_extract14(in[i].red) +
				     NV_KEP_LUT_UNITY_BIAS),
			       mem + (size_t)i * NV_KEP_LUT_ENTRY_BYTES + 0U);
			writew((u16)(kep_lut_extract14(in[i].green) +
				     NV_KEP_LUT_UNITY_BIAS),
			       mem + (size_t)i * NV_KEP_LUT_ENTRY_BYTES + 2U);
			writew((u16)(kep_lut_extract14(in[i].blue) +
				     NV_KEP_LUT_UNITY_BIAS),
			       mem + (size_t)i * NV_KEP_LUT_ENTRY_BYTES + 4U);
		}
		/* INTERPOLATE modes read one entry past the table. */
		writew((u16)(kep_lut_extract14(in[size - 1U].red) +
			     NV_KEP_LUT_UNITY_BIAS),
		       mem + (size_t)size * NV_KEP_LUT_ENTRY_BYTES + 0U);
		writew((u16)(kep_lut_extract14(in[size - 1U].green) +
			     NV_KEP_LUT_UNITY_BIAS),
		       mem + (size_t)size * NV_KEP_LUT_ENTRY_BYTES + 2U);
		writew((u16)(kep_lut_extract14(in[size - 1U].blue) +
			     NV_KEP_LUT_UNITY_BIAS),
		       mem + (size_t)size * NV_KEP_LUT_ENTRY_BYTES + 4U);
		wmb();
		mode = size == 1024U ? NV_KEP_LUT_MODE_1025 :
					  NV_KEP_LUT_MODE_257;
		dev->kep_lut_buffer = (u8)buf;
		dev->kep_lut_pending = true;
		dev->kep_lut_cur = (const void *)in;
		dev->kep_lut_size = size;
		dev->kep_lut_lo = NV_KEP_LUT_LO_ENABLE | mode;
		dev->kep_lut_origin = (u32)origin;
		dev->kep_lut_loaded = true;
		pr_info("nvidia_rs_modeset: Kepler B1 gamma LUT programmed size=%u buf=%u lo=%#x origin=%#x\n",
			size, buf, dev->kep_lut_lo, dev->kep_lut_origin);
	}
	dev->kep_lut_active = true;
	return 0;
}

/* Called once the Core/Base submission that carries the prepared LUT is kicked
 * and tracked: only then does the spare buffer become the confirmed active one. */
static void kms_kepler_lut_commit(struct nv_rs_kms_device *dev)
{
	if (!dev->kep_lut_active || !dev->kep_lut_pending)
		return;
	dev->kep_lut_active_buffer = dev->kep_lut_buffer;
	dev->kep_lut_pending = false;
}

/* Whether the live B1 link already carries this head's mode and SOR routing.
 * A redundant SOR_SET_CONTROL resets the GPU-side DP link, so only a first
 * bring-up or a mode/route change should re-run SOR power and link setup. */
static bool kep_b1_sor_mode_matches(const struct nv_rs_kms_device *dev,
				    const struct nv_rs_kms_head_commit *commit,
				    u32 or, u32 out_w, u32 out_h)
{
	const struct nv_rs_kms_mode_timings *m = &commit->mode;
	const struct nv_rs_kms_mode_timings *p = &dev->kep_b1_mode;

	if (!dev->kep_b1_mode_valid)
		return false;
	return dev->kep_b1_mode_sor == dev->kep_sor &&
	       dev->kep_b1_mode_sor_head == dev->kep_sor_head &&
	       dev->kep_b1_mode_sor_proto == dev->kep_sor_proto &&
	       dev->kep_b1_mode_sor_clock == dev->kep_sor_clock &&
	       dev->kep_b1_mode_or == or &&
	       dev->kep_b1_mode_out_w == out_w &&
	       dev->kep_b1_mode_out_h == out_h &&
	       p->pixel_clock_khz == m->pixel_clock_khz &&
	       p->hdisplay == m->hdisplay &&
	       p->hsync_start == m->hsync_start &&
	       p->hsync_end == m->hsync_end &&
	       p->htotal == m->htotal &&
	       p->vdisplay == m->vdisplay &&
	       p->vsync_start == m->vsync_start &&
	       p->vsync_end == m->vsync_end &&
	       p->vtotal == m->vtotal &&
	       p->flags == m->flags;
}

static void kep_b1_store_sor_mode(struct nv_rs_kms_device *dev,
				  const struct nv_rs_kms_mode_timings *m,
				  u32 or, u32 out_w, u32 out_h)
{
	dev->kep_b1_mode = *m;
	dev->kep_b1_mode_sor = dev->kep_sor;
	dev->kep_b1_mode_sor_head = dev->kep_sor_head;
	dev->kep_b1_mode_sor_proto = dev->kep_sor_proto;
	dev->kep_b1_mode_sor_clock = dev->kep_sor_clock;
	dev->kep_b1_mode_or = or;
	dev->kep_b1_mode_out_w = out_w;
	dev->kep_b1_mode_out_h = out_h;
	dev->kep_b1_mode_valid = true;
}

/*
 * Kepler head commit (REA §B9.1.6). Rebuilds the head timing/control, the core
 * dummy surface, and the base scanout surface every commit. The core channel
 * carries SOR + head methods; the base channel carries the image and one
 * interlocked UPDATE. The base UPDATE (0x1) is kicked before the core UPDATE
 * (0x2), matching nv50_disp_atomic_commit_wndw -> commit_core order.
 */
static int kms_kepler_b1_commit_head(struct nv_rs_kms_device *dev,
				     const struct nv_rs_kms_head_commit *commit)
{
	struct nv_rs_modeset_dma_buf *core_pb = &dev->kep_core_pb;
	struct nv_rs_modeset_dma_buf *base_pb = &dev->kep_base_pb[0];
	void __iomem *core_ctrl = dev->kep_bar0 + NV_KEP_CH_USER;
	void __iomem *base_ctrl = dev->kep_bar0 + NV_KEP_CH_USER + 0x1000U;
	const struct nv_rs_kms_mode_timings *m = &commit->mode;
	u32 head = commit->head;
	u32 hbase = NV_KEP_CORE_HEAD_BASE(head);
	u32 fb_w, fb_h, fb_pitch, fb_off;
	u32 src_w, src_h, zoom;
	u32 crop_xy = 0U, crop_wh = 0U;
	u32 blockh, layout, pitch_field, format, handle;
	u32 hactive, hsynce, hblanke, hblanks;
	u32 vactive, vsynce, vblanke, vblanks;
	u32 or, param, storage, core_pitch, core_storage;
	u32 base_update = kep_no_interlock ? 0U : 0x1U;   /* interlock[CORE] */
	u32 core_update = kep_no_interlock ? 0U : 0x2U;   /* interlock[BASE] head0 */
	u32 out_w, out_h;
	u64 pclk_hz;
	bool block_linear;
	u32 sync_off;
	u32 cursor_off = 0U, cursor_ctrl = NV_KEP_CURSOR_CTRL_NULL;
	u32 cursor_ctxdma = 0U;
	int link_rc;
	int validate_rc;
	bool sor_reinit;
	bool full_head;
	bool base_changed;
	bool cursor_changed;
	u32 head_ctrl_val;
	u32 base_bounds;

	if (!dev->kep_bar0 || !core_pb->cpu_va || !base_pb->cpu_va ||
	    !dev->kep_sync_ready || !dev->kep_sync_va)
		return -ENODEV;
	if (head != 0U)
		return -EOPNOTSUPP;

	if (!commit->enable) {
		bool base_ok, core_ok, detach_ok;
		u32 sync_off;

		/* A disable batch for this head is already queued and unconfirmed.
		 * Appending another would pile commands onto a channel that has not
		 * drained the first (run-114 pinned Core GET at the OLUT method
		 * while PUT ran ahead on each retry).  Do not resubmit; only adopt
		 * the queued batch as confirmed once its notifier and both context
		 * clears have landed, so a late completion still resolves. */
		if (dev->kep_head_disable_pending[head] &&
		    !kep_b1_finish_pending_disable(dev, head))
			return -EBUSY;
		if (!dev->kep_head_submitted[head] && !dev->kep_head_done[head])
			return 0;
		/* Reserve both rings before appending either batch: a Base-space
		 * timeout must not leave unkicked Core commands in the ring.
		 * 148 = 128 (original) + 20 (cursor sequence 36B replaces 16B). */
		if (!nvdisp_pb_make_room(core_ctrl, core_pb, &dev->kep_core_put, 148U)) {
			kep_b1_busy_warn(dev, 0U, "disable make_room core", core_pb,
					 dev->kep_core_put);
			return -EBUSY;
		}
		if (!nvdisp_pb_make_room(base_ctrl, base_pb, &dev->kep_base_put[0], 32U)) {
			kep_b1_busy_warn(dev, 1U, "disable make_room base", base_pb,
					 dev->kep_base_put[0]);
			return -EBUSY;
		}
		if (kep_b1_sync_prepare(dev, &sync_off) != 0) {
			pr_warn("nvidia_rs_modeset: Kepler B1 head%u disable: no free completion notifier slot\n",
				head);
			return -EBUSY;
		}
		/* nv50_head_flush_clr order is olut -> core -> curs, then the SOR
		 * detach (nv50_sor_atomic_disable).  head907d_olut_clr disables
		 * HEAD_SET_OUTPUT_LUT_LO before head907d_core_clr clears
		 * HEAD_SET_CONTEXT_DMAS_ISO; our previous core-first order cleared
		 * the head context while the OLUT/cursor were still live, which the
		 * EVO supervisor rejects (run-114 base UPDATE INVALID_STATE). */
		dev->kep_lut_active = false;
		nvdisp_pb_push1(core_pb, &dev->kep_core_put,
				hbase + NV_KEP_HEAD_LUT_LO, 0U);
		nvdisp_pb_push1(core_pb, &dev->kep_core_put,
				hbase + NV_KEP_HEAD_LUT_DMA, 0U);
		nvdisp_pb_push1(core_pb, &dev->kep_core_put,
				hbase + NV_KEP_HEAD_CTX_DMAS, 0U);
		/* 470-exact cursor disable sequence (SD-1951d): PRESENT_CONTROL=0,
		 * offsets/ctxdmas=0, CTRL=NULL descriptor word. */
		kms_kepler_b1_push_cursor_core(dev, hbase, 0U, 0U,
					       NV_KEP_CURSOR_CTRL_NULL);
		nvdisp_pb_push1(core_pb, &dev->kep_core_put,
				NV_KEP_CORE_SOR_SET_CTRL(dev->kep_sor), 0U);

		/* base507c_image_clr + base507c_update, kicked first. image_clr
		 * parks SET_PRESENT_CONTROL (NON_TEARING, interval 0) before
		 * clearing SET_CONTEXT_DMA_ISO so the interlocked UPDATE sees a
		 * quiescent present state. */
		nvdisp_pb_push1(base_pb, &dev->kep_base_put[0],
				NV_KEP_BASE_PRESENT_CONTROL,
				NV_KEP_PRESENT_NON_TEARING_I0);
		nvdisp_pb_push1(base_pb, &dev->kep_base_put[0],
				NV_KEP_BASE_CTX_DMAS, 0U);
		nvdisp_pb_push1(base_pb, &dev->kep_base_put[0],
				NV_KEP_BASE_UPDATE, base_update);
		nvdisp_pb_kickoff(base_ctrl, dev->kep_base_put[0]);

		nvdisp_pb_push1(core_pb, &dev->kep_core_put,
				NV_KEP_CORE_SET_CONTEXT_DMA_NOTIFIER,
				NV_KEP_HANDLE_SYNC);
		nvdisp_pb_push1(core_pb, &dev->kep_core_put,
				NV_KEP_CORE_SET_NOTIFIER_CONTROL,
				NV_KEP_CORE_NOTIFIER_NOTIFY | sync_off);
		nvdisp_pb_push1(core_pb, &dev->kep_core_put,
				NV_KEP_CORE_UPDATE, core_update);
		nvdisp_pb_push1(core_pb, &dev->kep_core_put,
				NV_KEP_CORE_SET_NOTIFIER_CONTROL, 0U);
		nvdisp_pb_kickoff(core_ctrl, dev->kep_core_put);
		/* Both batches are now queued and kicked; mark the disable pending
		 * so a retry cannot append a second batch before this one is
		 * confirmed (or the device is quarantined). */
		dev->kep_head_disable_pending[head] = true;
		dev->kep_head_disable_sync_off[head] = sync_off;
		base_ok = kep_b1_wait_idle_disc(dev, 1U, "disable wait_idle base",
						base_pb, dev->kep_base_put[0]);
		core_ok = kep_b1_wait_idle_disc(dev, 0U, "disable wait_idle core",
						core_pb, dev->kep_core_put);
		detach_ok = base_ok && core_ok;
		if (detach_ok) {
			detach_ok = kep_b1_wait_detach(dev, head, sync_off);
		} else if (kep_b1_sync_done(dev, sync_off)) {
			kep_b1_sync_release(dev, sync_off);
		}
		if (!detach_ok) {
			pr_warn("nvidia_rs_modeset: Kepler B1 head%u disable not confirmed (base %u core %u detach %u notifier %u)\n",
				head, base_ok, core_ok, detach_ok,
				kep_b1_sync_done(dev, sync_off));
			return -EBUSY;
		}
		/* A confirmed disable proves the channels drained every older
		 * submission, so any timed-out notifier slots from earlier applies
		 * can be safely cleared for reuse. */
		dev->kep_sync_busy = 0;
		dev->kep_head_submitted[head] = false;
		dev->kep_head_done[head] = false;
		dev->kep_head_logged[head] = false;
		dev->kep_head_disable_pending[head] = false;
		dev->kep_head_disable_sync_off[head] = 0;
		kms_kepler_clear_hw_ref(dev->kep_active_primary[head]);
		kms_kepler_clear_hw_ref(dev->kep_active_cursor[head]);
		dev->kep_active_primary[head] = NULL;
		dev->kep_active_cursor[head] = NULL;
		dev->kep_b1_mode_valid = false;
		dev->kep_b1_commit_valid = false;
		return 0;
	}

	/* One failed/ambiguous apply leaves the previous submission pending:
	 * do not overwrite the busy asy window with another enable until a
	 * disable has resolved and confirmed the channel state. A queued-but-
	 * unconfirmed disable batch likewise must not be overwritten by an
	 * enable, but first adopt it if its completion has since landed. */
	if (dev->kep_head_disable_pending[head])
		(void)kep_b1_finish_pending_disable(dev, head);
	if ((dev->kep_head_submitted[head] && !dev->kep_head_done[head]) ||
	    dev->kep_head_disable_pending[head])
		return -EBUSY;

	if (!commit->primary_mem || !commit->primary_mem->is_vidmem ||
	    !commit->fb_width || !commit->fb_height || !commit->fb_pitch)
		return -EOPNOTSUPP;
	if (!m->hdisplay || !m->vdisplay || !m->htotal || !m->vtotal ||
	    m->hsync_end <= m->hsync_start || m->htotal <= m->hsync_start ||
	    m->vsync_end <= m->vsync_start || m->vtotal <= m->vsync_start)
		return -EINVAL;
	if (commit->connector_type != NV_RS_KMS_CONN_EDP &&
	    commit->connector_type != NV_RS_KMS_CONN_DP)
		return -EOPNOTSUPP;

	format = kms_kepler_base_format(commit->fb_format);
	if (format == 0U)
		return -EOPNOTSUPP;

	/* Mirror nv50_wndw_atomic_check_acquire: the surface memory layout and
	 * the gf119 ctxdma kind must match the buffer's allocation.
	 *   - Block-linear buffers (generic page kind 0xfe) scan out with
	 *     MEMORY_LAYOUT_BLOCKLINEAR, PITCH field = blocks = stride / 64,
	 *     BLOCK_HEIGHT = log2 GOBs (>= 0xc0 chipsets) and ctxdma 0xfb0000fe
	 *     (flags0 kind 0xfe).  This is the nvkms GEM allocation path with
	 *     block_linear=1.
	 *   - Pitch-linear buffers (linear dumb/fbdev GEMs and explicit
	 *     DRM_FORMAT_MOD_LINEAR client GEMs) scan out with
	 *     MEMORY_LAYOUT_PITCH, PITCH = stride >> 8, blockh 0 and ctxdma
	 *     0xfb000000 (flags0 kind 0).
	 * An fbdev/dumb framebuffer carries DRM_FORMAT_MOD_INVALID, so it follows
	 * the GEM's block_linear allocation flag.  Fetching a buffer with the
	 * wrong layout/kind scrambles the surface (runs 95/96).  The ctxdmas
	 * additionally use page SP (bit 6) because this driver's VRAM is written
	 * through the identity BAR1 mapping without big-page swizzling. */
	layout = 1U;
	blockh = 0U;
	block_linear = false;
	{
		u64 mod = commit->fb_modifier;

		if ((mod >> 56) == 0x03ULL) {
			/* DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D */
			block_linear = true;
			blockh = (u32)(mod & 0xfU);
		} else if (mod == 0ULL) {
			/* DRM_FORMAT_MOD_LINEAR */
			block_linear = false;
		} else {
			/* DRM_FORMAT_MOD_INVALID: no modifier flag on the
			 * framebuffer (fbdev/dumb).  Follow the GEM allocation;
			 * kms_alloc_memory sizes block-linear client GEMs with
			 * block height 16 GOBs (h = 4).  Do not leak blockh into a
			 * pitch-linear storage word: the base channel rejects a
			 * nonzero block height with MEMORY_LAYOUT_PITCH. */
			block_linear = commit->primary_mem->block_linear != 0;
			blockh = block_linear ? 4U : 0U;
		}
	}
	validate_rc = kms_kepler_b1_validate_surface(dev, commit, block_linear,
						      blockh, &fb_off);
	if (validate_rc != 0)
		return validate_rc;
	if (block_linear) {
		layout = 0U;
		pitch_field = (commit->fb_pitch / 64U) << 8;
		handle = NV_KEP_HANDLE_FB_KIND;
	} else {
		blockh = 0U;
		pitch_field = (commit->fb_pitch >> 8) << 8;
		handle = NV_KEP_HANDLE_FB;
	}

	fb_w = commit->fb_width;
	fb_h = commit->fb_height;
	fb_pitch = commit->fb_pitch;

	/* nv50_head_atomic_check_mode: hardware timing starts one unit into sync. */
	hactive = m->htotal;
	hsynce  = m->hsync_end - m->hsync_start - 1U;
	hblanke = m->htotal - m->hsync_start - 1U;
	hblanks = hblanke + m->hdisplay;
	vactive = m->vtotal;
	vsynce  = m->vsync_end - m->vsync_start - 1U;
	vblanke = m->vtotal - m->vsync_start - 1U;
	vblanks = vblanke + m->vdisplay;

	/* head907d_or: ACTIVE_RASTER (CRC_MODE 0), polarity, 24bpp output depth. */
	or = NV_KEP_OR_DEPTH_BPP_24_444 << 6;
	if (m->flags & (1U << 1))   /* DRM_MODE_FLAG_NHSYNC */
		or |= 1U << 3;
	if (m->flags & (1U << 3))   /* DRM_MODE_FLAG_NVSYNC */
		or |= 1U << 4;

	pclk_hz = (u64)m->pixel_clock_khz * 1000ULL;
	if (pclk_hz == 0ULL || (pclk_hz & ~0x7fffffffULL))
		return -EINVAL;

	out_w = m->hdisplay;
	out_h = m->vdisplay;

	/* kep_native_timing: push the recorded bound-healthy head0 programming
	 * instead of the DRM mode's, i.e. the native 2880x1800 panel timing with
	 * the 1440x900 surface scaled 2x that the working driver actually scans
	 * here (healthy-run14 head0 asy: raster 0x073c0be0, sync 0x0005001f,
	 * blank 0x0030006f/0x07380baf, OR 0x150, pclk 0x1421a7f0, scaler out
	 * 0x07080b40). Run-16 A/Bs it against the mode-derived timing. */
	if (kep_native_timing) {
		hactive = 3040U;
		hsynce  = 0x1fU;
		hblanke = 0x6fU;
		hblanks = 0xbafU;
		vactive = 1852U;
		vsynce  = 5U;
		vblanke = 0x30U;
		vblanks = 0x738U;
		or = 0x150U;
		pclk_hz = 337750000ULL;
		out_w = 2880U;
		out_h = 1800U;
	}

	/* Honor the primary-plane source rectangle: the origin goes into
	 * VP_POINT_IN and the cropped dimensions into the core/base surface
	 * size words.  kep_zoom remains a probe lever for an uncropped frame. */
	if (nvdisp_win_resolve_src_rect(commit, &crop_xy, &crop_wh) != 0)
		return -EINVAL;
	src_w = crop_wh & 0x7fffU;
	src_h = (crop_wh >> 16) & 0x7fffU;
	zoom = READ_ONCE(kep_zoom);
	if (zoom != 2U && zoom != 4U && zoom != 8U)
		zoom = 1U;
	if (zoom != 1U && crop_xy == 0U && src_w == fb_w && src_h == fb_h) {
		src_w = fb_w / zoom;
		src_h = fb_h / zoom;
		if (src_w == 0U || src_h == 0U)
			return -EINVAL;
		crop_xy = 0U;
		crop_wh = (src_h << 16) | src_w;
	}

	/* head507d_core_calc: linear dummy surface matching the base rect. */
	core_pitch = ALIGN(src_w, 64) * 4U;
	core_storage = (((core_pitch >> 8) & 0x1fffU) << 8) | (1U << 24);
	storage = (blockh & 0xfU) | pitch_field | (layout << 24);
	param = format << 8;

	/* Validate and prepare the cursor surface (470-exact, SD-1951d).
	 * If no cursor is requested, use the NULL-descriptor control word.
	 * If a cursor is requested but invalid, fail closed before any push. */
	if (commit->cursor_mem && commit->cursor_w > 0U) {
		validate_rc = kms_kepler_b1_validate_cursor(dev, commit,
							   &cursor_off,
							   &cursor_ctrl);
		if (validate_rc != 0)
			return validate_rc;
		cursor_ctxdma = NV_KEP_HANDLE_VRAM;
	}
	validate_rc = kms_kepler_lut_prepare(dev, commit->gamma_lut,
					     commit->gamma_lut_size,
					     commit->gamma_lut_changed != 0U);
	if (validate_rc != 0)
		return validate_rc;

	head_ctrl_val = NV_KEP_HEAD_CONTROL_VAL | (head << 25U);
	base_bounds = kms_kepler_base_bounds(format);
	base_changed = !dev->kep_b1_commit_valid ||
		       dev->kep_b1_cached_fb_off != fb_off ||
		       dev->kep_b1_cached_crop_wh != crop_wh ||
		       dev->kep_b1_cached_storage != storage ||
		       dev->kep_b1_cached_param != param ||
		       dev->kep_b1_cached_handle != handle ||
		       dev->kep_b1_cached_tearing != (commit->tearing != 0U);
	cursor_changed = !dev->kep_b1_commit_valid ||
			 dev->kep_b1_cached_cursor_ctrl != cursor_ctrl ||
			 dev->kep_b1_cached_cursor_off != cursor_off ||
			 dev->kep_b1_cached_cursor_ctxdma != cursor_ctxdma;
	sor_reinit = !kep_b1_sor_mode_matches(dev, commit, or, out_w, out_h);
	full_head = sor_reinit || !dev->kep_b1_commit_valid ||
		    dev->kep_lut_pending || commit->gamma_lut_changed != 0U ||
		    dev->kep_b1_cached_or != or ||
		    dev->kep_b1_cached_ctrl != head_ctrl_val ||
		    dev->kep_b1_cached_crop_xy != crop_xy ||
		    dev->kep_b1_cached_crop_wh != crop_wh ||
		    dev->kep_b1_cached_core_storage != core_storage ||
		    dev->kep_b1_cached_base_bounds != base_bounds;

	/* Cursor position-only update: push nothing through the display
	 * channels, just move the live hardware cursor through CursorImm. This
	 * is the common case while dragging/moving the pointer and must not
	 * rewrite head state or trigger a flip. */
	if (!full_head && !base_changed && !cursor_changed) {
		if (commit->cursor_mem && commit->cursor_w > 0U)
			kms_hw_cursor_imm_move(dev, head, commit->cursor_x,
					       commit->cursor_y);
		return 0;
	}

	/* Core channel: SOR route + head flush order. Not kicked yet. Only a new
	 * mode/route re-powers and re-restores SOR; ordinary flips and cursor
	 * updates leave the live DP link alone (no per-flip flicker). */
	if (sor_reinit) {
		if (kms_kepler_sor_up(dev, true) != 0)
			return -EBUSY;
		link_rc = kep_sor_restore_regs(dev);
		if (link_rc != 0)
			return link_rc;
	} else {
		link_rc = 0;
	}
	/* kep_dump_ranges=2: which of the steps below disturbs the head's live
	 * 0x616000 block? Site order follows the writes. */
	kep_b1_dump_step(dev, "step-sorup");
	/* 342 = 320 (original) + 20 (cursor sequence 36B replaces 16B) + 2
	 * (enabled output LUT emits LUT_LO, LUT_HI and LUT_DMA). */
	if (!nvdisp_pb_make_room(core_ctrl, core_pb, &dev->kep_core_put, 342U)) {
		kep_b1_busy_warn(dev, 0U, "make_room core", core_pb, dev->kep_core_put);
		return -EBUSY;
	}
	if (!nvdisp_pb_make_room(base_ctrl, base_pb, &dev->kep_base_put[0], 128U)) {
		kep_b1_busy_warn(dev, 1U, "make_room base", base_pb, dev->kep_base_put[0]);
		return -EBUSY;
	}
	if (kep_b1_sync_prepare(dev, &sync_off) != 0) {
		pr_warn("nvidia_rs_modeset: Kepler B1 head%u enable: no free completion notifier slot\n",
			head);
		return -EBUSY;
	}

	/* sor907d_ctrl: proto << 8 | BIT(head), the inherited DP protocol and the head
	 * this commit actually drives (the SOR's head bit is the only head->SOR link).
	 * The method resets the GPU-side link, so push it only on SOR/mode bring-up. */
	if (sor_reinit)
		nvdisp_pb_push1(core_pb, &dev->kep_core_put,
				NV_KEP_CORE_SOR_SET_CTRL(dev->kep_sor),
				(dev->kep_sor_proto ? dev->kep_sor_proto : NVDISP_SOR_PROTO_DP_A) << 8 |
				((u32)1U << head));

	if (full_head) {
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_SCALER, 0U);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_VP_SIZE_IN, crop_wh);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_VP_SIZE_OUT, (out_h << 16) | out_w);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_VP_OUT_MIN, (out_h << 16) | out_w);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_VP_OUT_MAX, (out_h << 16) | out_w);

	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_OVERSCAN, 0U);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_RASTER_SIZE, (vactive << 16) | hactive);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_RASTER_SYNC_END, (vsynce << 16) | hsynce);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_RASTER_BLANK_END, (vblanke << 16) | hblanke);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_RASTER_BLANK_START, (vblanks << 16) | hblanks);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_RASTER_VBLANK2, (0U << 16) | 1U);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_DEFAULT_BASE_COLOR, 0U);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_PCLK, (u32)pclk_hz);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_PCLK_CFG, NV_KEP_PCLK_CFG_CUSTOM);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_PCLK_MAX, (u32)pclk_hz);

	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_OFFSET, 0U);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_SIZE, crop_wh);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_STORAGE, core_storage);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_PARAMS, NV_KEP_BASE_FORMAT_A8R8G8B8 << 8);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_CTX_DMAS, NV_KEP_HANDLE_VRAM);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_VP_POINT_IN, crop_xy);

	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_BASE_BOUNDS, base_bounds);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_DITHER, 0U);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_PROCAMP, NV_KEP_PROCAMP_VAL);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_OR, or);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			hbase + NV_KEP_HEAD_CONTROL, head_ctrl_val);
	}

	/* 470-exact cursor sequence (SD-1951d): PRESENT_CONTROL, offsets/ctxdmas,
	 * then CONTROL.  Enabled cursor uses validated VRAM offset + VRAM ctxdma;
	 * no cursor uses the NULL-descriptor control word with zero offset/dma. */
	if (full_head || cursor_changed)
		kms_kepler_b1_push_cursor_core(dev, hbase, cursor_off, cursor_ctxdma,
					       cursor_ctrl);
	if (full_head) {
		if (dev->kep_lut_active) {
			nvdisp_pb_push1(core_pb, &dev->kep_core_put,
					hbase + NV_KEP_HEAD_LUT_LO, dev->kep_lut_lo);
			nvdisp_pb_push1(core_pb, &dev->kep_core_put,
					hbase + NV_KEP_HEAD_LUT_HI, dev->kep_lut_origin);
			nvdisp_pb_push1(core_pb, &dev->kep_core_put,
					hbase + NV_KEP_HEAD_LUT_DMA, NV_KEP_HANDLE_VRAM);
		} else {
			nvdisp_pb_push1(core_pb, &dev->kep_core_put,
					hbase + NV_KEP_HEAD_LUT_LO, 0U);
			nvdisp_pb_push1(core_pb, &dev->kep_core_put,
					hbase + NV_KEP_HEAD_LUT_DMA, 0U);
		}
	}

	/* crc907d_set_src: context dma first, then the control word, both on the
	 * core channel with CONTROLLING_CHANNEL = CORE. Primary output bits 19:8
	 * select what is checksummed; RG(head) = 0xff8 + head is the raster
	 * generator, i.e. exactly the pixels the head fetched from the surface,
	 * while SOR(i) = 0xf0f + 16*i would also depend on the inherited DP link.
	 * Secondary output NONE = 0xfff (bits 31:20), WIDE_PIPE_CRC enabled
	 * (bit 6). The CRC_MODE bits 1:0 of OR are already ACTIVE_RASTER in every
	 * OR value B1 writes. */
	if (full_head && dev->kep_crc_ready) {
		/* crc907d_set_src: context dma first, then the control word. Run-27
		 * showed what must NOT be done here: zeroing the ring and pushing a
		 * disable/enable pair on every commit (the crc907d ctx flip) stops
		 * the capture instead of restarting it -- the ring then stayed empty
		 * for minutes across a parked screen. The capture starts once, at the
		 * first commit that enables it, writes its 255 entries in about 5 s
		 * and then stops, so the readback below is a trace of that one
		 * window and userspace samples inside it (gists/kepler_crc_probe.py,
		 * gists/kepler_crc_watch.py). Re-pushing the same dma + control is
		 * harmless and keeps the state the run-26 proof was taken in. */
		kep_crc_report(dev, "window");
		nvdisp_pb_push1(core_pb, &dev->kep_core_put,
				hbase + NV_KEP_HEAD_CRC_DMA, NV_KEP_HANDLE_CRC);
		nvdisp_pb_push1(core_pb, &dev->kep_core_put,
				hbase + NV_KEP_HEAD_CRC_CONTROL,
				((0x0ff8U + head) << 8) | (0xfffU << 20) |
				(1U << 6));
	}

	/* Base channel: image + update, kicked first. */
	nvdisp_pb_push1(base_pb, &dev->kep_base_put[0],
			NV_KEP_BASE_PRESENT_CONTROL,
			commit->tearing ? NV_KEP_PRESENT_IMMEDIATE :
					  NV_KEP_PRESENT_NON_TEARING);
	nvdisp_pb_push1(base_pb, &dev->kep_base_put[0],
			NV_KEP_BASE_CTX_DMAS, handle);
	nvdisp_pb_push1(base_pb, &dev->kep_base_put[0],
			NV_KEP_BASE_SURF_OFFSET0, fb_off);
	nvdisp_pb_push1(base_pb, &dev->kep_base_put[0],
			NV_KEP_BASE_SURF_OFFSET1, 0U);
	nvdisp_pb_push1(base_pb, &dev->kep_base_put[0],
			NV_KEP_BASE_SURF_SIZE, crop_wh);
	nvdisp_pb_push1(base_pb, &dev->kep_base_put[0],
			NV_KEP_BASE_SURF_STORAGE, storage);
	nvdisp_pb_push1(base_pb, &dev->kep_base_put[0],
			NV_KEP_BASE_SURF_PARAMS, param);
	/* Let the base channel's output path use the head's core output LUT;
	 * without USE_CORE_LUT the base window bypasses HEAD_SET_OUTPUT_LUT and
	 * DRM GAMMA_LUT never reaches the panel (healthy nouveau 0x6410e8 =
	 * 0x40000000). */
	if (full_head)
		nvdisp_pb_push1(base_pb, &dev->kep_base_put[0],
				NV_KEP_BASE_OUTPUT_LUT_LO,
				NV_KEP_BASE_OUTPUT_LUT_CORE);
	nvdisp_pb_push1(base_pb, &dev->kep_base_put[0],
			NV_KEP_BASE_UPDATE, base_update);
	/* Both surfaces may be fetched once the channels are kicked. Keep their
	 * entries alive until a confirmed flip replaces them or a confirmed
	 * disable stops the head. */
	kms_kepler_mark_hw_ref(commit->primary_mem);
	if (commit->cursor_mem && commit->cursor_w > 0U)
		kms_kepler_mark_hw_ref(commit->cursor_mem);
	kep_b1_dump_step(dev, "step-prekick");
	kep_sor_tap(dev, "pre-kick", 0U);
	nvdisp_pb_kickoff(base_ctrl, dev->kep_base_put[0]);
	kep_sor_tap(dev, "kick-base", 0U);
	kep_b1_dump_step(dev, "step-kick-base");

	/* Core channel: arm the completion notifier on this submission's slot,
	 * issue the interlocked UPDATE, then disable the notifier.  The channel
	 * cannot complete the UPDATE before the supervisor apply latches, so a
	 * fresh COMPLETION_0.DONE write is proof of this submission alone. */
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			NV_KEP_CORE_SET_CONTEXT_DMA_NOTIFIER,
			NV_KEP_HANDLE_SYNC);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			NV_KEP_CORE_SET_NOTIFIER_CONTROL,
			NV_KEP_CORE_NOTIFIER_NOTIFY | sync_off);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			NV_KEP_CORE_UPDATE, core_update);
	nvdisp_pb_push1(core_pb, &dev->kep_core_put,
			NV_KEP_CORE_SET_NOTIFIER_CONTROL, 0U);
	nvdisp_pb_kickoff(core_ctrl, dev->kep_core_put);
	dev->kep_head_submitted[head] = true;
	kms_kepler_lut_commit(dev);
	kep_sor_tap(dev, "kick-core", 0U);
	kep_b1_dump_step(dev, "step-kick-core");

	/* kep_sor_reassert / kep_sor_full_restore: the b1-init readback already
	 * showed part of the SOR anchor set not sticking (0x61d030 read back
	 * 0x9c840 instead of 0x1c840, 0x61d034 0x1103ff instead of 0x3e8), and
	 * the SOR_SET_CONTROL method reset the GPU-side link window. Rewrite it
	 * after the kick, when the routing is live, to test whether the
	 * interlocked apply or the link retrain is what clears it. */
	if (sor_reinit) {
		int reassert_rc = 0;

		if (kep_sor_reassert || kep_sor_full_restore) {
			reassert_rc = kep_sor_restore_regs(dev);
			if (reassert_rc == 0)
				reassert_rc = kep_sor_restore_link(dev);
			kep_b1_dump_step(dev, "step-sor-reassert");
		}
		if (reassert_rc != 0) {
			pr_warn("nvidia_rs_modeset: Kepler B1 head%u post-kick SOR reassert failed (%d)\n",
				head, reassert_rc);
			/* Folded into link_rc below, after the link-up call. */
			dev->kep_head_done[head] = false;
			link_rc = reassert_rc;
		} else {
			link_rc = 0;
		}
	}

	/* Both channels are only *diagnosed* here. An interlocked UPDATE
	 * completes with the supervisor handshake, not with GET == PUT: nvkm's
	 * atomic commit kicks the PUT and lets the supervisor / channel uevent
	 * signal the flip (nv50_disp_atomic_commit_wndw, nvkm_disp_chan_uevent),
	 * it never polls GET. Run-37..40 measured the base channel 0x50..0x90
	 * bytes behind PUT at every dump, advancing by exactly one commit's
	 * bytes per kick, so the exact-equality poll always timed out and every
	 * commit returned -EBUSY while the head and base state had latched and
	 * the raster was running -- the harness verdict then read "fbdev never
	 * committed" and KMS never came up. Keep the timeout (and its dumps) as
	 * the channel-lag diagnostic, and judge the commit by the applied
	 * mirror below, which is the state the raster generator actually uses.
	 * Those dumps are gated on kep_dump_step (kep_dump_ranges) and cost
	 * seconds per commit, so a KMS run leaves them off. */
	(void)kep_b1_wait_idle_disc(dev, 1U, "wait_idle base", base_pb,
				    dev->kep_base_put[0]);
	(void)kep_b1_wait_idle_disc(dev, 0U, "wait_idle core", core_pb,
				    dev->kep_core_put);

	/* Run-38: the kicked SOR_SET_CONTROL has reset the GPU-side link by now,
	 * so re-power/re-clock the SOR and bring the sink up from this point. */
	if (sor_reinit) {
		int link_up_rc = kep_b1_link_up(dev, head);

		if (link_rc == 0)
			link_rc = link_up_rc;
	}

	/* The two UPDATEs only arm the interlock. The channel drains the UPDATE
	 * word immediately (PUT==GET) but the apply completes with the supervisor
	 * handshake, so always wait for the active mirror to take the pushed state
	 * before a later commit is allowed to write the busy asy window again or
	 * the caller may retire the surface it replaced. */
	if (!kep_b1_wait_apply(dev, head, or, head_ctrl_val,
			       fb_off, crop_wh, storage, param, sync_off,
			       "apply")) {
		dev->kep_head_done[head] = false;
		kep_b1_stall_dump(dev, "apply-timeout");
		return -EBUSY;
	}

	if (link_rc != 0) {
		dev->kep_head_done[head] = false;
		return link_rc;
	}
	dev->kep_head_done[head] = true;
	{
		struct nv_rs_kms_mem_entry *new_primary =
			kms_mem_entry(commit->primary_mem);
		struct nv_rs_kms_mem_entry *new_cursor =
			(commit->cursor_mem && commit->cursor_w > 0U) ?
			kms_mem_entry(commit->cursor_mem) : NULL;

		kms_kepler_commit_active_planes(dev, head, new_primary,
						new_cursor);
	}
	if (sor_reinit)
		kep_b1_store_sor_mode(dev, m, or, out_w, out_h);
	dev->kep_b1_cached_tearing = commit->tearing != 0U;
	dev->kep_b1_cached_or = or;
	dev->kep_b1_cached_ctrl = head_ctrl_val;
	dev->kep_b1_cached_crop_xy = crop_xy;
	dev->kep_b1_cached_crop_wh = crop_wh;
	dev->kep_b1_cached_core_storage = core_storage;
	dev->kep_b1_cached_base_bounds = base_bounds;
	dev->kep_b1_cached_fb_off = fb_off;
	dev->kep_b1_cached_storage = storage;
	dev->kep_b1_cached_param = param;
	dev->kep_b1_cached_handle = handle;
	dev->kep_b1_cached_cursor_ctrl = cursor_ctrl;
	dev->kep_b1_cached_cursor_off = cursor_off;
	dev->kep_b1_cached_cursor_ctxdma = cursor_ctxdma;
	dev->kep_b1_commit_valid = true;

	/* Latch the cursor screen position through the CursorImm PIO window
	 * (cl917a SET_CURSOR_HOT_SPOT_POINTS_OUT +0x84, UPDATE +0x80) now that
	 * the Core channel has enabled the cursor surface.  The Core cursor
	 * methods (0x47c/0x484/0x480) carry only the surface address and control
	 * word; the on-screen position lives on the CursorImm channel, exactly as
	 * the generic path does at its out_cursor_imm step and as nouveau
	 * curs507a_point does.  Without this the head enables the cursor at a
	 * stale/zero position.  Stock divergence SD-1951d. */
	if (commit->cursor_mem && commit->cursor_w > 0U)
		kms_hw_cursor_imm_move(dev, head, commit->cursor_x,
				       commit->cursor_y);
	if (kep_cursor_log &&
	    (!dev->kep_cursor_log_valid ||
	     dev->kep_cursor_log_ctrl != cursor_ctrl ||
	     dev->kep_cursor_log_off != cursor_off ||
	     dev->kep_cursor_log_ctxdma != cursor_ctxdma)) {
		u32 ubase = NV_KEP_CH_USER + hbase;
		u32 imm = NV_KEP_CURSOR_IMM_BASE +
			  head * NV_KEP_CURSOR_IMM_STRIDE;

		pr_info("nvidia_rs_modeset: Kepler B1 head%u cursor program: ctrl %#x off %#x ctxdma %#x at %d,%d, hw ctrl %#x off %#x dma %#x imm free %u pioc ctrl %#x\n",
			head, cursor_ctrl, cursor_off, cursor_ctxdma,
			commit->cursor_x, commit->cursor_y,
			readl(dev->kep_bar0 + ubase + NV_KEP_HEAD_CURSOR_CTRL),
			readl(dev->kep_bar0 + ubase + NV_KEP_HEAD_OFFSETS_CURSOR),
			readl(dev->kep_bar0 + ubase + NV_KEP_HEAD_CTX_DMAS_CURSOR),
			readl(dev->kep_bar0 + imm + NV_KEP_CURSOR_IMM_FREE) & 0x3fU,
			readl(dev->kep_bar0 + NV_KEP_CH_CTRL +
			      NV_KEP_CURSOR_CHAN_CTRL * 0x10U));
		dev->kep_cursor_log_ctrl = cursor_ctrl;
		dev->kep_cursor_log_off = cursor_off;
		dev->kep_cursor_log_ctxdma = cursor_ctxdma;
		dev->kep_cursor_log_valid = true;
	}

	/* D2: after a wait_idle that passed, is the head timing generator actually
	 * running? If rgpos is FROZEN here, the channel consumed every method but
	 * the apply can still never latch (no vsync), which is the run-10 stall. */
	kep_rgpos_probe(dev, "post-commit");
	/* kep_go: run the candidate battery before the post-commit capture, so the
	 * dump shows the state the levers left behind and the per-lever probes are
	 * in the same log as the word-for-word diff. */
	kep_b1_levers(dev, head);

	/* Run-14: deterministic post-commit capture for the healthy-baseline diff
	 * (stall sites get the same dump from kep_b1_stall_dump). */
	kep_b1_dump_bar0_ranges(dev, "post-commit");
	kep_sor_dp_status(dev, head, "post-commit");

	/* One-shot readback through the display BAR0 mapping: sysfs resource0 cannot be
	 * mmapped while a driver owns the BAR, so record the landed state here. */
	if (!dev->kep_head_logged[head]) {
		u32 cuser = NV_KEP_CH_USER;
		u32 buser = NV_KEP_CH_USER + 0x1000U;

		pr_info("nvidia_rs_modeset: Kepler B1 head%u landed: ch %#x/%#x curs ctl %#x free %u put/get %#x/%#x %#x/%#x, sor %#x/%#x, or %#x, ctrl %#x, pclk %#x, raster %#x, size %#x, params %#x, bounds %#x, base size %#x params %#x storage %#x offset %#x, ctxdma base %#x head %#x, dp %#x state %#x\n",
			head,
			readl(dev->kep_bar0 + NV_KEP_CH_CTRL),
			readl(dev->kep_bar0 + NV_KEP_CH_CTRL + 0x10U),
			readl(dev->kep_bar0 + NV_KEP_CH_CTRL +
			      NV_KEP_CURSOR_CHAN_CTRL * 0x10U),
			readl(dev->kep_bar0 + NV_KEP_CURSOR_IMM_BASE +
			      NV_KEP_CURSOR_IMM_FREE) & 0x3fU,
			readl(dev->kep_bar0 + cuser),
			readl(dev->kep_bar0 + cuser + 4U),
			readl(dev->kep_bar0 + buser),
			readl(dev->kep_bar0 + buser + 4U),
			readl(dev->kep_bar0 + NV_KEP_SOR_POWER(dev->kep_sor)),
			readl(dev->kep_bar0 + NV_KEP_SOR_CLOCK(dev->kep_sor)),
			readl(dev->kep_bar0 + NV_KEP_CH_USER + hbase + NV_KEP_HEAD_OR),
			readl(dev->kep_bar0 + NV_KEP_CH_USER + hbase + NV_KEP_HEAD_CONTROL),
			readl(dev->kep_bar0 + NV_KEP_CH_USER + hbase + NV_KEP_HEAD_PCLK),
			readl(dev->kep_bar0 + NV_KEP_CH_USER + hbase + NV_KEP_HEAD_RASTER_SIZE),
			readl(dev->kep_bar0 + NV_KEP_CH_USER + hbase + NV_KEP_HEAD_SIZE),
			readl(dev->kep_bar0 + NV_KEP_CH_USER + hbase + NV_KEP_HEAD_PARAMS),
			readl(dev->kep_bar0 + NV_KEP_CH_USER + hbase + NV_KEP_HEAD_BASE_BOUNDS),
			readl(dev->kep_bar0 + buser + NV_KEP_BASE_SURF_SIZE),
			readl(dev->kep_bar0 + buser + NV_KEP_BASE_SURF_PARAMS),
			readl(dev->kep_bar0 + buser + NV_KEP_BASE_SURF_STORAGE),
			readl(dev->kep_bar0 + buser + NV_KEP_BASE_SURF_OFFSET0),
			readl(dev->kep_bar0 + buser + NV_KEP_BASE_CTX_DMAS),
			readl(dev->kep_bar0 + NV_KEP_CH_USER + hbase + NV_KEP_HEAD_CTX_DMAS),
			readl(dev->kep_bar0 + NV_KEP_SOR_DPCTRL(dev->kep_sor)),
			readl(dev->kep_bar0 + NV_KEP_UNDERFLOW(head * 0x800U)));
		pr_info("nvidia_rs_modeset: Kepler B1 head%u pushed: asy or %#x ctrl %#x pclk %#x raster %#x size %#x params %#x bounds %#x, base asy size %#x params %#x storage %#x offset %#x, sor ctrl %#x\n",
			head,
			readl(dev->kep_bar0 + NV_KEP_CH_ASY + hbase + NV_KEP_HEAD_OR),
			readl(dev->kep_bar0 + NV_KEP_CH_ASY + hbase + NV_KEP_HEAD_CONTROL),
			readl(dev->kep_bar0 + NV_KEP_CH_ASY + hbase + NV_KEP_HEAD_PCLK),
			readl(dev->kep_bar0 + NV_KEP_CH_ASY + hbase + NV_KEP_HEAD_RASTER_SIZE),
			readl(dev->kep_bar0 + NV_KEP_CH_ASY + hbase + NV_KEP_HEAD_SIZE),
			readl(dev->kep_bar0 + NV_KEP_CH_ASY + hbase + NV_KEP_HEAD_PARAMS),
			readl(dev->kep_bar0 + NV_KEP_CH_ASY + hbase + NV_KEP_HEAD_BASE_BOUNDS),
			readl(dev->kep_bar0 + NV_KEP_CH_ASY + 0x1000U + NV_KEP_BASE_SURF_SIZE),
			readl(dev->kep_bar0 + NV_KEP_CH_ASY + 0x1000U + NV_KEP_BASE_SURF_PARAMS),
			readl(dev->kep_bar0 + NV_KEP_CH_ASY + 0x1000U + NV_KEP_BASE_SURF_STORAGE),
			readl(dev->kep_bar0 + NV_KEP_CH_ASY + 0x1000U + NV_KEP_BASE_SURF_OFFSET0),
			readl(dev->kep_bar0 + NV_KEP_CH_ASY + 0x200U + dev->kep_sor * 0x20U));
		pr_info("nvidia_rs_modeset: Kepler B1 head%u surface: vram %#x fb_off %#x pitch %u %ux%u handle %#x layout %u blockh %u block_linear %u pitch_field %#x storage %#x\n",
			head,
			(u32)commit->primary_mem->vram_offset,
			fb_off, fb_pitch, fb_w, fb_h, handle, layout, blockh,
			block_linear ? 1U : 0U, pitch_field, storage);
		dev->kep_head_logged[head] = true;
	}
	return link_rc;
}

static int kms_hw_commit_head(struct nv_rs_kms_device *dev,
			      const struct nv_rs_kms_head_commit *commit,
			      void __iomem **out_wait_win_ctrl,
			      u32 *out_wait_win_put)
{
	u32 head = commit->head;
	u32 hbase = nvdisp_head_base(dev, head);
	u32 win = head;
	void __iomem *core_ctrl = dev->disp_bar0;
	void __iomem *win_ctrl = dev->disp_bar0 + 0x10000U + win * NV_UDISP_CHANNEL_STRIDE;
	struct nv_rs_kms_head_state *hs;
	u64 cur_handle_id;
	u32 crop_xy = 0U, crop_wh = 0U, hw_fmt = 0U;
	struct nv_rs_surface_resolved surf = { 0 };
	bool needs_modeset, cursor_changed, win_usable, will_flip, win_off;
	bool have_backing, have_surface, audio_returns;

	/* Kepler (class 0x9170) has no GSP-RM display path: B1 owns the commit. */
	if (dev->caps.disp_class == 0x9170U) {
		if (!dev->kep_b1_ready) {
			if (!dev->kep_commit_warned) {
				pr_warn("nvidia_rs_modeset: Kepler B1 has no hardware path (init refused); enabled head commits return -EOPNOTSUPP while hardware is unavailable\n");
				dev->kep_commit_warned = true;
			}
			return commit->enable ? -EOPNOTSUPP : 0;
		}
		return kms_kepler_b1_commit_head(dev, commit);
	}

	if (dev->rm_disp_ready && !dev->connector_probe_ok && !dev->has_physical_connectors)
		return -EIO;
	if (!dev->disp_bar0 || !dev->has_physical_connectors)
		return 0;
	/* On a GPU with real connectors nothing below can be submitted without the
	 * core channel, so a failed core initialization must not turn every commit
	 * into a silent success: userspace would wait for a vblank for a frame the
	 * hardware never received. */
	if (!dev->hw_channels_ready)
		return -EIO;
	if (head >= NV_RS_KMS_MAX_HEADS || !dev->core_pb.cpu_va)
		return 0;

	hs = &dev->heads[head];

	if (!commit->enable) {
		u32 prev_dpy = hs->hw_dpy_id;
		bool prev_dsc = hs->hw_dsc_enabled;

		if (!hs->hw_active && !hs->hw_detach_pending && prev_dpy == 0U &&
		    (hs->hw_pending_cleanup_dpy_mask != 0U ||
		     dev->hdmi_pending_disable_mask != 0U)) {
			/* Failed first enable never started active scanout: retry pending audio,
			 * DSC, and HDMI rollback cleanup directly without detaching Core. */
			bool dp_ok, hdmi_ok;

			kms_audio_disable_head(dev, hs, false);
			dp_ok = kms_dp_drain_head_pending_mask(dev, hs, 0U);
			hdmi_ok = kms_hdmi_drain_pending_disable(dev, 0U);
			if (!dp_ok || !hdmi_ok)
				return -EBUSY;
			return 0;
		}

		if (!hs->hw_disable_cleanup_pending) {
			int rc = kms_hw_detach_head_core(dev, head, false);

			if (rc) {
				/* Detach is unconfirmed; force quiesce + full Core modeset if
				 * re-enabled. Keep compressed link controls armed while Core may
				 * still be scanning out compressed pixels (`prev_dsc`), but when
				 * Core never started compressed scanout finish any leftover
				 * uncommitted DSC cleanup. */
				hs->hw_detach_pending = true;
				if (prev_dsc && prev_dpy != 0) {
					kms_dp_mark_dsc_cleanup(dev, prev_dpy, prev_dpy, prev_dpy);
				} else if ((kms_dp_pending_dsc_mask(dev) & prev_dpy) != 0U) {
					kms_dp_teardown_dsc_gsp(dev, prev_dpy);
				}
				return rc;
			}
			hs->hw_active = false;
			hs->hw_detach_pending = false;
			hs->hw_disable_cleanup_pending = true;
		} else {
			/* Retry unresolved audio cleanup independently of Core detach. */
			kms_audio_disable_head(dev, hs, false);
		}
		/* Core detach is confirmed (now or on a prior attempt). Stock
		 * ApplyProposedModeSetHwStateOneHeadShutDown does NOT push HEAD_SET_DSC_*
		 * during head disable; Sink DPCD 0x00160, GPU FEC, and 0x00120 tear down
		 * post-detach without resubmitting Core detach on cleanup-only retries. */
		if (prev_dpy != 0 &&
		    (prev_dsc || (kms_dp_pending_dsc_mask(dev) & prev_dpy) != 0U)) {
			if (prev_dsc)
				kms_dp_mark_dsc_cleanup(dev, prev_dpy, prev_dpy, prev_dpy);
			if (!kms_dp_teardown_dsc_gsp(dev, prev_dpy)) {
				kms_dp_update_head_cleanup(hs, prev_dpy, 0U);
				hs->hw_dsc_enabled = false;
				memset(&hs->hw_dsc_plan, 0, sizeof(hs->hw_dsc_plan));
				return -EBUSY;
			}
			kms_dp_update_head_cleanup(hs, 0U, prev_dpy);
		}
		hs->hw_active = false;
		hs->hw_detach_pending = false;
		hs->hw_disable_cleanup_pending = false;
		hs->hw_dpy_id = 0;
		hs->hw_dsc_enabled = false;
		memset(&hs->hw_dsc_plan, 0, sizeof(hs->hw_dsc_plan));
		hs->hw_cursor_handle_id = 0;
		hs->hw_cursor_w = 0;
		hs->hw_fb_format = 0;
		hs->hw_10bpc = false;
		memset(&hs->hw_mode, 0, sizeof(hs->hw_mode));
		{
			bool dp_ok = kms_dp_drain_head_pending_mask(dev, hs, prev_dpy);
			bool hdmi_ok = kms_hdmi_drain_pending_disable(dev, 0U);

			return (dp_ok && hdmi_ok) ? 0 : -EBUSY;
		}
	}

	cur_handle_id = commit->cursor_mem ? commit->cursor_mem->handle_id : 0ULL;
	have_backing = (commit->primary_mem != NULL || commit->primary_dma_addr != 0ULL);
	if (have_backing && (commit->fb_width == 0U || commit->fb_height == 0U))
		return -EINVAL;
	have_surface = have_backing;
	/* Without a surface there is no format, so the OR keeps its depth. */
	needs_modeset = !hs->hw_active ||
			hs->hw_detach_pending ||
			hs->hw_dpy_id != commit->dpy_id ||
			memcmp(&hs->hw_mode, &commit->mode, sizeof(hs->hw_mode)) != 0 ||
			(have_surface &&
			 nvdisp_fourcc_is_10bpc(commit->fb_format) !=
			 nvdisp_fourcc_is_10bpc(hs->hw_fb_format));
	cursor_changed = (hs->hw_cursor_handle_id != cur_handle_id) ||
			 (hs->hw_cursor_w != commit->cursor_w);
	if (have_surface) {
		/* Stock 580 nvkms-hal.c (ENTRY_NVD), nvkms-hw-flip.c (ValidateSurfaceSize),
		 * nvkms-evo1.c (nvEvoGetHeadSetStoragePitchValue), nvkms-evo3.c
		 * (EvoValidateWindowFormat*), and nvkms-surface.c (ValidatePlaneProperties):
		 * resolve layout/pitch/block-height once and validate format, class-specific
		 * dimensions (0x7fff on Volta NVC37E, 0xffff on Turing+ NVC57E..NVCC7E),
		 * crop rect, 256B linear / 64B BL pitch alignment and caps, 1 KiB offset
		 * alignment, and full pitched backing extent before modifying Core/Window
		 * state. Foreign primary_dma_addr-only direct commits without primary_mem
		 * rely on DRM registration bounds (stock divergence SD-4866c). */
		u32 max_dim = nv_rs_surface_max_dim(dev->caps.window_channel_class);
		struct nv_rs_surface_backing_meta meta = { 0 };
		u64 min_row_bytes;
		u32 bpp;

		hw_fmt = nvdisp_fourcc_to_hw_fmt(dev->caps.window_channel_class,
						 commit->fb_format);
		if (hw_fmt == 0U ||
		    commit->fb_width > max_dim || commit->fb_height > max_dim ||
		    nvdisp_win_resolve_src_rect(commit, &crop_xy, &crop_wh) != 0 ||
		    !nv_rs_surface_offset_aligned((u64)commit->fb_offset))
			return -EINVAL;
		nv_rs_surface_fill_backing_meta(commit->primary_mem, &meta);
		bpp = (hw_fmt == 0xe8U) ? 2U : ((hw_fmt == 0xcaU) ? 8U : 4U);
		min_row_bytes = (u64)commit->fb_width * (u64)bpp;
		if (!nv_rs_surface_resolve_layout(commit->fb_modifier, 0U,
						  commit->fb_width, commit->fb_height,
						  commit->fb_pitch,
						  dev->caps.sector_layout,
						  dev->caps.page_kind_generation,
						  dev->caps.generic_page_kind,
						  &meta, &surf) ||
		    !nv_rs_surface_pitch_valid_for_layer(surf.is_block_linear,
							 surf.pitch_bytes,
							 min_row_bytes))
			return -EINVAL;
		if (commit->primary_mem &&
		    !nv_rs_surface_extent_fits(commit->fb_height, surf.pitch_bytes,
					       (u64)commit->fb_offset,
					       commit->primary_mem->size))
			return -EINVAL;
	}
	win_usable = kms_hw_window_usable(dev, head);
	will_flip = win_usable && have_surface;
	/* Only once: a later commit without a surface, such as a cursor change, does not need the window. */
	win_off = win_usable && !have_surface && !hs->hw_win_off;
	/* A commit that carries a scanout surface has to go through the head's
	 * Window channel.  When that channel is not there nothing below submits
	 * the surface, and a zero return would have kms_commit_head() report the
	 * frame as flipped and advance flip_seq for content the hardware never
	 * received.  The core channel is checked the same way above. */
	if (have_surface && !will_flip) {
		pr_warn_ratelimited("nvidia_rs_modeset: head %u flip not programmed: %s\n",
				    head, dev->win_ready[head] ?
				    "window channel push buffer missing" :
				    "window channel not allocated");
		return -EIO;
	}

	if (have_surface && dev->caps.window_channel_class >= 0xc97eU &&
	    kms_scanout_vram_unresolved(commit->primary_mem)) {
		pr_warn_ratelimited("nvidia_rs_modeset: head %u flip not programmed: no video memory address\n",
				    head);
		return -EIO;
	}

	/* Reserve Window pushbuffer space up front so Core modeset/cursor submission is never
	 * split from a Window update that times out with -EBUSY. */
	if ((will_flip || win_off) &&
	    !nvdisp_pb_make_room(win_ctrl, &dev->win_pb[head], &dev->win_put[head], NVDISP_WIN_COMMIT_BYTES))
		return -EBUSY;

	/* 1. Full Core modeset (ONLY on off->on, mode change, connector change, or bpc change).
	 * Programming Core FIRST guarantees window ownership, format/usage bounds, SOR crossbar,
	 * and DP/HDMI link training are active before the first Window channel flip. */
	if (needs_modeset && commit->mode.hdisplay > 0 && commit->mode.vdisplay > 0) {
		const struct nv_rs_kms_mode_timings *m = &commit->mode;
		bool is_c67d_plus = dev->caps.core_channel_class >= 0xc67dU;
		/* Turing (C57D) already validates the format, usage and usage-bounds
		 * words the way C67D does: the older encodings below are rejected with a
		 * display command error on TU106, so the new ones must not be gated on
		 * C67D. */
		bool is_c57d_plus = dev->caps.core_channel_class >= 0xc57dU;
		struct ca_boot_state boot = {0};
		int secondary_tile = 0;
		int quiesce_rc;
		bool adopted = false;
		bool rgb8 = ca_use_rgb8(dev, commit->dpy_id, commit->connector_type);
		bool is_10bpc = false;
		u64 pclk_hz = (u64)m->pixel_clock_khz * 1000ULL;
		u32 pclk_lo = (u32)(pclk_hz & 0x7fffffffULL);
		u32 pclk_hi = (u32)((pclk_hz >> 31) & 0xfULL);
		u64 tmds_hz;
		u32 sync_w = (m->hsync_end > m->hsync_start) ?
			     (m->hsync_end - m->hsync_start) : 1U;
		u32 sync_h = (m->vsync_end > m->vsync_start) ?
			     (m->vsync_end - m->vsync_start) : 1U;
		u32 h_blank_end = (m->htotal > m->hsync_start) ?
				  (m->htotal - m->hsync_start) : sync_w;
		u32 v_blank_end = (m->vtotal > m->vsync_start) ?
				  (m->vtotal - m->vsync_start) : sync_h;
		u32 h_blank_start = h_blank_end + m->hdisplay;
		u32 v_blank_start = v_blank_end + m->vdisplay;
		u32 min_idle_lead = v_blank_end;
		u32 min_idle_trail = (m->vtotal > v_blank_start) ?
				     (m->vtotal - v_blank_start) : 0U;
		u32 vp = ((m->vdisplay & 0x7fffU) << 16) | (m->hdisplay & 0x7fffU);
		u32 max_sors = dev->caps.max_sors ? dev->caps.max_sors : 4U;
		u32 fallback_sor = (commit->sor_index < max_sors) ? commit->sor_index : (head % max_sors);
		u32 sor;
		u32 sor_proto;
		int link_rc = 0;
		bool dp_was_link_down = false;
		bool hdmi_aux_held = false;
		bool hdmi_enabled_by_commit = false;
		/* NVC57D/NVC67D/NVC77D/NVC97D/NVCA7D_HEAD_SET_CONTROL_OUTPUT_RESOURCE:
		 * bits [1:0]=COMPLETE_RASTER (1), bit 2=NHSYNC, bit 3=NVSYNC,
		 * bits [7:4]=PIXEL_DEPTH (4=BPP_24_444 8bpc, 5=BPP_30_444 10bpc),
		 * bits [31:26]=EXT_PACKET_WIN_NONE (0x3f on C57D+; 0 selects WIN0 and faults). */
		u32 ctrl_or;

		{
			int vrc = kms_validate_output_bpc_locked(dev, commit->dpy_id,
								 commit->connector_type,
								 commit->sor_index, m,
								 commit->fb_format, &is_10bpc);

			if (vrc != 0) {
				pr_warn("nvidia_rs_modeset: head %u mode validation failed dpy=0x%x pclk=%lluHz core=0x%x rc=%d\n",
					head, commit->dpy_id, (unsigned long long)pclk_hz,
					dev->caps.core_channel_class, vrc);
				return vrc;
			}
		}
		tmds_hz = is_10bpc ? div_u64(pclk_hz * 5ULL, 4U) : pclk_hz;
		ctrl_or = 0x00000001U |
			  (is_10bpc ? 0x50U : 0x40U) |
			  ((m->flags & (1U << 1)) ? (1U << 2) : 0U) |
			  ((m->flags & (1U << 3)) ? (1U << 3) : 0U) |
			  ((dev->caps.core_channel_class >= 0xc57dU) ? (0x3fU << 26) : 0U);
		if (ca_check_route(dev, commit->dpy_id, head))
			return -EINVAL;
		if (commit->connector_type == NV_RS_KMS_CONN_HDMI) {
			int pre_rc = kms_hdmi_precheck_gsp(dev, commit->dpy_id, tmds_hz);

			if (pre_rc != 0)
				return pre_rc;
		}
		if (ca_firmware_head(dev, head) && commit->connector_type == NV_RS_KMS_CONN_DP &&
		    commit->dpy_id == dev->ca_boot_dpy && !hs->hw_dpy_id &&
		    !hs->hw_detach_pending && dev->ca_boot_sor < max_sors) {
			u32 boot_id = readl(core_ctrl + hbase + NVDISP_HEAD_SET_DISPLAY_ID0);
			u32 ctrl = readl(core_ctrl + NVDISP_CORE_SOR_SET_CTRL_BASE +
					 dev->ca_boot_sor * 0x20U);
			u32 owner = readl(core_ctrl + NVDISP_CORE_WIN_SET_CTRL_BASE + win * 0x80U);

			/* Recheck ownership immediately before the first detach. */
			if ((!boot_id || boot_id == commit->dpy_id) &&
			    ca_dp_route_matches(ctrl, head) && (owner & 0xfU) == head) {
				/* Reserve detach plus the largest follow-up before blanking. */
				if (!nvdisp_pb_make_room(core_ctrl, &dev->core_pb, &dev->core_put, 800U))
					return -EBUSY;
				boot.sor = ctrl;
				boot.window = owner;
				boot.display = boot_id;
				boot.cursor = readl(core_ctrl + hbase + NVDISP_HEAD_SET_CTRL_CURSOR);
				hs->hw_sor = dev->ca_boot_sor;
				hs->hw_dpy_id = commit->dpy_id;
				hs->hw_detach_pending = true;
				adopted = true;
			}
		}
		if (ca_multi && dev->ca_boot_dpy && head != dev->ca_boot_head) {
			secondary_tile = ca_secondary_tile(core_ctrl, head, win);
			if (secondary_tile < 0)
				return secondary_tile;
		}
		audio_returns = commit->audio_eld_len > 0U &&
				(commit->connector_type == NV_RS_KMS_CONN_HDMI ||
				 commit->connector_type == NV_RS_KMS_CONN_DP);
		quiesce_rc = kms_hw_quiesce_heads_for_enable(dev, head, commit->dpy_id, audio_returns);
		if (quiesce_rc)
			return quiesce_rc;
		/* Only on CA7D. The detach has waited for its notifier; the pause stays until that has run on such a core. */
		if (adopted)
			msleep(40);
		/* A detach may have turned the window off already. */
		win_off = win_off && !hs->hw_win_off;
		if (!adopted && !nvdisp_pb_make_room(core_ctrl, &dev->core_pb, &dev->core_put, 352U))
			return -EBUSY;
		/* The quiesce above stopped the audio of a running head. This retries what a failed RM control left, and
		 * sends the PRE_MODESET ELD once more when the audio returns: its cleanup bit stays set until then. */
		if (hs->hw_audio_active || hs->hw_audio_cleanup_mask != 0U)
			kms_audio_disable_head(dev, hs, kms_audio_returns(hs, commit->dpy_id, audio_returns));
		/* Reusing commit->dpy_id invalidates any prior disconnect observation. */
		if (commit->dpy_id != 0U)
			kms_dp_clear_disconnected(dev, commit->dpy_id);
		memset(&hs->pending_dsc_plan, 0, sizeof(hs->pending_dsc_plan));
		if (!hs->hw_active && hs->hw_dpy_id != 0 && hs->hw_dpy_id != commit->dpy_id) {
			u32 old_dpy = hs->hw_dpy_id;

			if ((kms_dp_pending_dsc_mask(dev) & old_dpy) != 0U &&
			    !kms_dp_teardown_dsc_gsp(dev, old_dpy)) {
				kms_dp_update_head_cleanup(hs, old_dpy, 0U);
			} else {
				kms_dp_update_head_cleanup(hs, 0U, old_dpy);
			}
			hs->hw_dpy_id = 0;
			hs->hw_disable_cleanup_pending = false;
		} else if (hs->hw_dpy_id == commit->dpy_id) {
			hs->hw_disable_cleanup_pending = false;
		}
		(void)kms_dp_drain_head_pending_mask(dev, hs, commit->dpy_id);
		(void)kms_hdmi_drain_pending_disable(dev, commit->dpy_id);
		sor = kms_assign_sor_gsp(dev, commit->dpy_id, fallback_sor);
		if (sor >= max_sors)
			sor = fallback_sor;
		sor_proto = kms_query_or_protocol_gsp(dev, commit->dpy_id,
						      commit->connector_type, tmds_hz);
		/* Tear down any stale DP DSC state on commit->dpy_id before the HDMI
		 * branch acquires the per-display AUX mutex through Core kickoff. */
		if (!(sor_proto == NVDISP_SOR_PROTO_DP_A || sor_proto == NVDISP_SOR_PROTO_DP_B) &&
		    (kms_dp_pending_dsc_mask(dev) & commit->dpy_id) != 0U) {
			if (!kms_dp_teardown_dsc_gsp(dev, commit->dpy_id)) {
				kms_dp_update_head_cleanup(hs, commit->dpy_id, 0U);
				hs->hw_active = false;
				hs->hw_dsc_enabled = false;
				hs->hw_10bpc = false;
				memset(&hs->hw_dsc_plan, 0, sizeof(hs->hw_dsc_plan));
				return -EIO;
			}
			kms_dp_update_head_cleanup(hs, 0U, commit->dpy_id);
		}
		dp_was_link_down = kms_dp_link_down_test(dev, commit->dpy_id);
		if (commit->connector_type == NV_RS_KMS_CONN_HDMI) {
			link_rc = kms_enable_hdmi_gsp(dev, commit->dpy_id, true, tmds_hz,
						      &hdmi_aux_held);
			if (link_rc == 0) {
				hdmi_enabled_by_commit = true;
				if (sor_proto == NVDISP_SOR_PROTO_HDMI_FRL &&
				    !kms_train_hdmi_frl_gsp(dev, commit->dpy_id, tmds_hz))
					link_rc = -EIO;
			}
		} else if ((commit->connector_type == NV_RS_KMS_CONN_DP ||
			    commit->connector_type == NV_RS_KMS_CONN_EDP) &&
			   (sor_proto == NVDISP_SOR_PROTO_DP_A || sor_proto == NVDISP_SOR_PROTO_DP_B)) {
			/* A passive dual-mode adapter carries TMDS over the physical DP port. */
			if (!kms_train_dp_link_gsp(dev, commit->dpy_id, sor, head,
						   sor_proto, m, pclk_hz, is_10bpc,
						   hs->hw_dsc_enabled, &hs->pending_dsc_plan))
				link_rc = -EIO;
		}
		if (link_rc == 0 && !adopted &&
		    !nvdisp_pb_make_room(core_ctrl, &dev->core_pb, &dev->core_put,
					 hs->pending_dsc_plan.dsc_enabled ? 720U : 400U)) {
			if (dp_was_link_down &&
			    !kms_dp_link_down_test(dev, commit->dpy_id) &&
			    !kms_dp_dpy_owned_by_other_head(dev, hs, commit->dpy_id))
				kms_dp_mark_sleep_restore(dev, commit->dpy_id, true);
			link_rc = -EBUSY;
		}
		if (link_rc != 0) {
			if (hdmi_enabled_by_commit) {
				if (hdmi_aux_held) {
					kms_hdmi_rollback_disable_locked(dev, commit->dpy_id,
									 "commit rollback",
									 link_rc);
				} else if (kms_enable_hdmi_gsp(dev, commit->dpy_id, false, 0ULL,
							       NULL) != 0) {
					dev->hdmi_pending_disable_mask |= commit->dpy_id;
					kms_fail(0, "HDMI display 0x%x: rollback disable failed (rc=%d)",
						 commit->dpy_id, link_rc);
				}
			}
			if (hdmi_aux_held) {
				kms_hdmi_unlock_aux(dev, commit->dpy_id);
				hdmi_aux_held = false;
			}
			if (adopted)
				ca_restore_boot(dev, head, &boot);
			/* Any prior active/pending-detach compressed head was already quiesced
			 * above; tear down any remaining pending sink/FEC cleanup for this display,
			 * and keep its bit armed in hw_pending_cleanup_dpy_mask if rollback fails
			 * without clobbering any other display still queued on this head. */
			kms_dp_record_rollback_cleanup(dev, hs, commit->dpy_id);
			hs->hw_active = false;
			hs->hw_dsc_enabled = false;
			hs->hw_10bpc = false;
			memset(&hs->hw_dsc_plan, 0, sizeof(hs->hw_dsc_plan));
			return link_rc;
		}
		if (secondary_tile > 0) {
			u32 tile = (u32)secondary_tile;

			nvdisp_pb_push1(&dev->core_pb, &dev->core_put, hbase + 0x60U, BIT(tile));
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put, 0x1014U + win * 0x80U, BIT(tile));
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put, 0x6000U + tile * 0x200U,
							(u32)m->hdisplay << 16);
		}
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				NVDISP_CORE_WIN_SET_CTRL_BASE + win * 0x80U, head & 0xfU);
		/* The primary plane advertises packed RGB at 2, 4 and 8 bytes per pixel. */
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				NVDISP_CORE_WIN_SET_CTRL_BASE + NVDISP_CORE_WIN_FMT_BOUNDS_OFF +
				win * 0x80U, is_c57d_plus ? 0x0eU : 0x0003ffffU);
		if (dev->caps.core_channel_class >= 0xc57dU) {
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					NVDISP_CORE_WIN_SET_CTRL_BASE + NVDISP_CORE_WIN_MAX_SCALE_OFF +
					win * 0x80U, NVDISP_SCALE_FACTOR_1X_XY);
		}
		/* C57D+ unscaled viewport: allow ILUT/TMO LUT and two input taps.
		 * At unity scale nvGetMaxPixelsFetchedPerLine is width + 14 + 8. */
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				NVDISP_CORE_WIN_SET_CTRL_BASE + NVDISP_CORE_WIN_USAGE_BOUNDS_OFF +
				win * 0x80U, is_c57d_plus ? 0x10110000U | ((m->hdisplay + 22U) & 0x7fffU)
							  : 0x00120000U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				NVDISP_CORE_SOR_SET_CTRL_BASE + sor * 0x20U,
				((sor_proto & 0xfU) << 8) | (1U << head));
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_CONTROL_OR, ctrl_or);
#ifdef __KERNEL__
		if (dev->ca_boot_dpy && ca_rgb8 && (head == dev->ca_boot_head || ca_multi)) {
			/* NVCA7D_HEAD_SET_DITHER_CONTROL: 8-bit dynamic error accumulation. */
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put, hbase + 0x18U,
							rgb8 && nvdisp_fourcc_is_10bpc(commit->fb_format) ? 0x11U : 0U);
		}
#endif
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_CONTROL, 0U);
		/* [D] VERTICAL_TAPS (2:0) and HORIZONTAL_TAPS (6:4) = TAPS_2, as stock 580.178.04
		 * EvoSetOutputScalerC3 (nvkms-evo3.c) writes for up to two taps; clc37d.h:671-677. */
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_OUTPUT_SCALER, 0x00000011U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_PCLK_CFG, 0U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_DISPLAY_ID0, commit->dpy_id);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_PCLK_FREQ, pclk_lo);
		if (nvdisp_core_is_c9_plus(dev)) {
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_PCLK_FREQ_HI, pclk_hi);
		}
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_PCLK_MAX, pclk_lo);
		if (nvdisp_core_is_c9_plus(dev)) {
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_PCLK_MAX_HI, pclk_hi);
		}
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_MAX_OUT_SCALE, NVDISP_SCALE_FACTOR_1X_XY);
		/* C57D+ and C67D/C77D+: cursor up to 256x256, OLUT allowed, two output
		 * scaler taps. */
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_USAGE_BOUNDS, is_c57d_plus ? 0x1014U : 0x4U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_RASTER_SIZE,
				((m->vtotal & 0x7fffU) << 16) |
				(m->htotal & 0x7fffU));
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_RASTER_SYNC,
				(((sync_h - 1U) & 0x7fffU) << 16) |
				((sync_w - 1U) & 0x7fffU));
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_RASTER_BLK_END,
				(((v_blank_end - 1U) & 0x7fffU) << 16) |
				((h_blank_end - 1U) & 0x7fffU));
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_RASTER_BLK_ST,
				(((v_blank_start - 1U) & 0x7fffU) << 16) |
				((h_blank_start - 1U) & 0x7fffU));
		if (min_idle_lead < 2U) {
			min_idle_lead = 2U;
			min_idle_trail = 1U;
		}
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_MIN_FRAME_IDLE,
				((min_idle_trail & 0x7fffU) << 16) |
				(min_idle_lead & 0x7fffU));
		if (is_c67d_plus) {
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					hbase + NVDISP_HEAD_SET_HBLANK_DELAY, 0U);
		}
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_VP_POINT_IN,
				have_surface ? crop_xy : 0U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_VP_SIZE_IN,
				have_surface ? crop_wh : vp);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_VP_OUT_ADJUST, 0U);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				hbase + NVDISP_HEAD_SET_VP_SIZE_OUT, vp);
		/* CRC capture is not armed here: the engine appends one 32-byte entry per frame until
		 * capture stops, so an armed head runs past the 4 KiB notifier after 128 frames. */
		kms_hw_push_dsc_core(dev, hbase, &hs->pending_dsc_plan);
		kms_hw_push_cursor_core(dev, hbase, commit);

		ca_independent_core_update(dev, head);
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
				NVDISP_CORE_UPDATE, 0x1U);
		nvdisp_pb_kickoff(core_ctrl, dev->core_put);
		if (hdmi_aux_held) {
			kms_hdmi_unlock_aux(dev, commit->dpy_id);
			hdmi_aux_held = false;
		}

		hs->hw_active = true;
		hs->hw_detach_pending = false;
		hs->hw_disable_cleanup_pending = false;
		hs->hw_dpy_id = commit->dpy_id;
		kms_dp_update_head_cleanup(hs, 0U, commit->dpy_id);
		{
			u32 oh_idx;

			for (oh_idx = 0; oh_idx < NV_RS_KMS_MAX_HEADS; oh_idx++) {
				struct nv_rs_kms_head_state *oh = &dev->heads[oh_idx];

				if (oh_idx != head) {
					kms_dp_update_head_cleanup(oh, 0U, commit->dpy_id);
					/* SOR_SET_CTRL now names this head alone (stock or.ownerHeadMask). */
					if (oh->hw_sor == sor)
						oh->hw_sor = NVDISP_SOR_NONE;
					if (!oh->hw_active && oh->hw_dpy_id == commit->dpy_id) {
						oh->hw_disable_cleanup_pending = false;
						oh->hw_dpy_id = 0;
					}
				}
			}
		}
		hs->hw_sor = sor;
		hs->hw_sor_proto = sor_proto;
		hs->hw_dsc_enabled = (hs->pending_dsc_plan.dsc_enabled != 0U);
		hs->hw_dsc_plan = hs->pending_dsc_plan;
		hs->hw_mode = commit->mode;
		hs->hw_fb_format = commit->fb_format;
		hs->hw_10bpc = is_10bpc;
		hs->hw_cursor_handle_id = cur_handle_id;
		hs->hw_cursor_w = commit->cursor_w;
		if (dev->caps.is_gsp_rm) {
			if (commit->connector_type == NV_RS_KMS_CONN_HDMI) {
				(void)kms_wait_core_idle_gsp(dev);
				kms_send_hdmi_packets_gsp(dev, commit->dpy_id, head);
			} else if (commit->connector_type == NV_RS_KMS_CONN_DP &&
				   commit->audio_eld_len > 0U) {
				/* Stock 580.178.04 DFP_SET_AUDIO_ENABLE (0x00731150, _nv025303rm)
				 * matches the armed head displayId and DP_SET_AUDIO_MUTESTREAM
				 * (0x00731359, _nv026574rm) requires the SOR to be active (else 0x1f),
				 * so wait for the Core UPDATE to settle before enabling DP audio too. */
				(void)kms_wait_core_idle_gsp(dev);
			}
		}
		kms_audio_enable_head(dev, head, hs, commit);
		(void)kms_rearm_head_vblank_irq(dev, head);
	} else {
		if (cursor_changed) {
			/* Fast Core update for cursor image/enable change without modeset or link retrain. */
			if (!nvdisp_pb_make_room(core_ctrl, &dev->core_pb, &dev->core_put, 64U))
				return -EBUSY;
			kms_hw_push_cursor_core(dev, hbase, commit);
			nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
					NVDISP_CORE_UPDATE, 0x1U);
			nvdisp_pb_kickoff(core_ctrl, dev->core_put);
			hs->hw_cursor_handle_id = cur_handle_id;
			hs->hw_cursor_w = commit->cursor_w;
		}
		if (hs->hw_active) {
			bool want_audio = (commit->audio_eld_len > 0U &&
					   (commit->connector_type == NV_RS_KMS_CONN_HDMI ||
					    commit->connector_type == NV_RS_KMS_CONN_DP));
			if (!want_audio &&
			    (hs->hw_audio_active || hs->hw_audio_cleanup_mask != 0U)) {
				kms_audio_disable_head(dev, hs, false);
			} else if (want_audio &&
				   (!hs->hw_audio_active ||
				    hs->hw_audio_dpy_id != commit->dpy_id ||
				    hs->hw_audio_eld_len != commit->audio_eld_len ||
				    hs->hw_audio_max_freq != commit->audio_max_freq ||
				    memcmp(hs->hw_audio_eld, commit->audio_eld,
					   min_t(u32, commit->audio_eld_len,
						 NV_RS_KMS_ELD_MAX_BYTES)) != 0)) {
				kms_audio_enable_head(dev, head, hs, commit);
			}
		}
	}

	/* 2. Program Window[head] channel surface geometry, format, storage & address (fast flip path). */
	if (will_flip) {
		u32 wh = ((commit->fb_height & 0xffffU) << 16) |
			 (commit->fb_width & 0xffffU);
		bool is_bl = surf.is_block_linear;
		bool is_vid = commit->primary_mem ? (commit->primary_mem->is_vidmem != 0) : false;
		u32 storage;
		u64 addr = is_vid ? (commit->primary_mem->vram_offset + commit->fb_offset)
				  : (commit->primary_dma_addr + commit->fb_offset);

		/* Never emit a Blackwell C9/CA VALID=1 surface descriptor pointing at DMA 0x0.
		 * Video memory offset 0 is a valid address. */
		if (dev->caps.window_channel_class >= 0xc97eU && !is_vid && addr == 0ULL)
			goto out_cursor_imm;

		if (is_bl) {
			storage = surf.log2_gobs_y & 0xfU;
		} else {
			/* Pitch storage: 0x10 on C3/C5 (Volta/Turing), 0x00 on C6+ (Ampere/Ada+). */
			storage = (dev->caps.window_channel_class >= 0xc67eU) ? 0x00U : 0x10U;
		}

		nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
				NVDISP_WIN_SET_SIZE, wh);
		nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
				NVDISP_WIN_SET_STORAGE, storage);
		nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
				NVDISP_WIN_SET_PARAMS, hw_fmt);
		nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
				NVDISP_WIN_SET_PLANAR_STRG0,
				surf.hw_pitch_units & 0x1fffU);
		if (dev->caps.window_channel_class >= 0xc97eU) {
			/* Blackwell C9+ aperture: VIDMEM = 0x4, SYSMEM_COH = 0xc (nvdisp_pushbuf.rs). */
			u32 aperture = is_vid ? 0x4U : 0xcU;
			u32 lo = ((u32)(addr & ~0xfULL)) |
				 (is_bl ? 0x2U : 0x0U) | aperture | 0x1U;
			nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
					NVDISP_WIN_SET_SURF_HI_ISO0, (u32)(addr >> 32));
			nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
					NVDISP_WIN_SET_SURF_LO_ISO0, lo);
		} else if (commit->primary_mem && commit->primary_mem->rm_ctxdma_handle != 0) {
			nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
					NVDISP_WIN_SET_CTX_DMA_ISO0,
					commit->primary_mem->rm_ctxdma_handle);
			nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
					NVDISP_WIN_SET_OFFSET_ISO0,
					(u32)(commit->fb_offset >> 8));
		}
		nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
				NVDISP_WIN_SET_POINT_IN0, crop_xy);
		nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
				NVDISP_WIN_SET_CROPPED_SIZE_IN, crop_wh);
		nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
				NVDISP_WIN_SET_SIZE_OUT, crop_wh);
		/* Program NVC37E..NVC97E_SET_PRESENT_CONTROL (0x0308, EvoFlipC3Common):
		 * - async/tearing flip: BEGIN_MODE=IMMEDIATE (1<<4), MIN_PRESENT_INTERVAL=0
		 * - vsync flip:         BEGIN_MODE=NON_TEARING (0),  MIN_PRESENT_INTERVAL=1
		 * UPDATE (0x0200) is always the flip trigger (0x1). */
		nvdisp_pb_push1(&dev->win_pb[head], &dev->win_put[head],
				NVDISP_WIN_SET_CONTROL,
				commit->tearing ? NVDISP_WIN_PRESENT_CTRL_IMMEDIATE
						: NVDISP_WIN_PRESENT_CTRL_NON_TEARING);
	} else if (win_off) {
		/* No primary framebuffer: turn the window off (stock EvoFlipC3Common, nvkms-evo3.c).
		 * DRM frees the previous framebuffer after this commit, so the window must let go of it. */
		kms_hw_push_window_off(dev, head);
	}
	if (will_flip || win_off) {
		kms_hw_kick_window_update(dev, head, win_ctrl, win_off);
		/* For immediate tearing flips, defer the window-channel idle wait until
		 * after dev->commit_lock is released so a slow flip on one head does not
		 * block commits on other heads (#1650). A window-off waits there too. */
		if ((commit->tearing || win_off) && out_wait_win_ctrl && out_wait_win_put) {
			*out_wait_win_ctrl = win_ctrl;
			*out_wait_win_put = dev->win_put[head];
		}
	} else if (win_usable && hs->hw_win_off_unconfirmed && out_wait_win_ctrl && out_wait_win_put) {
		/* An earlier wait for the window-off timed out: wait again, or this commit would report success while the
		 * window may still show the old surface. */
		*out_wait_win_ctrl = win_ctrl;
		*out_wait_win_put = dev->win_put[head];
	}

	/* 3. Update CursorImm PIO hotspot position if a hardware cursor is attached. */
out_cursor_imm:
	if (commit->cursor_mem && dev->cursor_ready[head] &&
	    dev->caps.cursor_channel_class != 0)
		kms_hw_cursor_imm_move(dev, head, commit->cursor_x, commit->cursor_y);
	return 0;
}

static int kms_move_cursor(struct nv_rs_kms_device *dev, u32 head, s32 x, s32 y)
{
	struct nv_rs_kms_head_state *hs;
	bool kepler = (dev->caps.disp_class == 0x9170U);

	if (!dev || head >= dev->num_heads)
		return -EINVAL;

	mutex_lock(&nv_rs_kms_lock);
	hs = &dev->heads[head];
	/* Kepler B1: CursorImm lives at kep_bar0+0x4d000, no separate RM
	 * cursor channel or disp_bar0.  Head must be submitted/done. */
	if (kepler) {
		if (!dev->kep_b1_ready || !dev->kep_bar0 ||
		    !dev->kep_head_submitted[head]) {
			mutex_unlock(&nv_rs_kms_lock);
			return -EINVAL;
		}
	} else if (!dev->disp_bar0 || !dev->cursor_ready[head] ||
		   dev->caps.cursor_channel_class == 0 ||
		   !hs->hw_active || hs->hw_cursor_handle_id == 0) {
		mutex_unlock(&nv_rs_kms_lock);
		return -EINVAL;
	}
	kms_hw_cursor_imm_move(dev, head, x, y);
	mutex_unlock(&nv_rs_kms_lock);
	return 0;
}

static int kms_prepare_head_locked(struct nv_rs_kms_device *dev, u32 head,
				   bool enable)
{
	if (!dev || head >= dev->num_heads)
		return -EINVAL;
	if (dev->caps.disp_class != 0x9170U || !enable)
		return 0;
	if (dev->removing)
		return -ENODEV;
	/* Readiness is established once at device open; a commit must not retry
	 * initialization or acknowledge scanout when B1 never became ready. */
	return dev->kep_b1_ready ? 0 : -EOPNOTSUPP;
}

static int kms_prepare_head(struct nv_rs_kms_device *dev, u32 head, bool enable)
{
	int ret;

	if (!dev || head >= dev->num_heads)
		return -EINVAL;
	mutex_lock(&dev->commit_lock);
	ret = kms_prepare_head_locked(dev, head, enable);
	mutex_unlock(&dev->commit_lock);
	return ret;
}

static int kms_commit_head(struct nv_rs_kms_device *dev,
			   const struct nv_rs_kms_head_commit *commit)
{
	struct nv_rs_kms_head_state *hs;
	void __iomem *wait_win_ctrl = NULL;
	u32 wait_win_put = 0, i;
	bool win_off;
	int ret;

	if (!dev || !commit || commit->head >= dev->num_heads)
		return -EINVAL;

	hs = &dev->heads[commit->head];
	mutex_lock(&dev->commit_lock);
	if (dev->h_client != 0U) {
		mutex_lock(&nv_rs_kms_lock);
		kms_dp_adopt_retained_cleanups_locked(dev);
		mutex_unlock(&nv_rs_kms_lock);
	}
	ret = kms_prepare_head_locked(dev, commit->head, commit->enable != 0);
	if (ret != 0) {
		mutex_unlock(&dev->commit_lock);
		return ret;
	}
	ret = kms_hw_commit_head(dev, commit, &wait_win_ctrl, &wait_win_put);
	win_off = hs->hw_win_off;
	/* A detach keeps the sound device for the audio that this mode set turns on again. It has failed, so remove it. */
	for (i = 0; ret < 0 && commit->enable && i < NV_RS_KMS_MAX_HEADS; i++) {
		if (!dev->heads[i].hw_audio_active && dev->heads[i].hw_audio_cleanup_mask != 0U)
			kms_audio_disable_head(dev, &dev->heads[i], false);
	}
	if (ret == 0) {
		mutex_lock(&nv_rs_kms_lock);
		hs->active = commit->enable;
		hs->dpy_id = commit->dpy_id;
		if (commit->enable) {
			hs->mode = commit->mode;
			kms_virtual_set_period(hs);
			kms_vblank_sem_start(hs);
			hs->flip_seq++;
		}
		mutex_unlock(&nv_rs_kms_lock);
	}
	mutex_unlock(&dev->commit_lock);
	if (ret != 0 || !wait_win_ctrl)
		return ret;
	if (!nvdisp_pb_wait_idle(wait_win_ctrl, wait_win_put) ||
	    (win_off && !nvdisp_win_wait_off(dev, wait_win_ctrl)))
		return kms_fail(-ETIMEDOUT, "head %u: window channel did not go idle%s", commit->head,
				win_off ? " or did not let go of its surface" : "");
	if (win_off) {
		mutex_lock(&dev->commit_lock);
		if (dev->win_put[commit->head] == wait_win_put) /* nothing newer was sent while we waited unlocked */
			hs->hw_win_off_unconfirmed = false;
		mutex_unlock(&dev->commit_lock);
	}
	return 0;
}

static int kms_enable_vblank(struct nv_rs_kms_device *dev, u32 head)
{
	struct nv_rs_kms_head_state *hs;
	unsigned long flags;

	if (!dev || head >= dev->num_heads)
		return -EINVAL;

	hs = &dev->heads[head];
	spin_lock_irqsave(&hs->vblank_work_lock, flags);
	atomic_set(&hs->hw_vblank_seen, 0);
	if (atomic_xchg(&hs->vblank_enabled, 1) == 0 && nv_rs_kms_wq)
		kms_start_vblank_locked(hs);
	spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
	(void)kms_rearm_head_vblank_irq(dev, head);
	return 0;
}

static void kms_disable_vblank(struct nv_rs_kms_device *dev, u32 head)
{
	struct nv_rs_kms_head_state *hs;
	unsigned long flags;

	if (!dev || head >= dev->num_heads)
		return;

	hs = &dev->heads[head];
	/* Use irq-safe spinlock (never sleeping mutex) because DRM core invokes
	 * disable_vblank from its softirq vblank-disable timer with IRQs disabled. */
	spin_lock_irqsave(&hs->vblank_work_lock, flags);
	atomic_set(&hs->vblank_enabled, 0);
	if (atomic_read(&hs->vblank_waiters_count) == 0 && !kms_vblank_sem_active(hs)) {
		if (!dev->gpu_id) {
			hs->virtual_deadline_ns = 0;
			hs->virtual_next_frame_ns = 0;
			hrtimer_try_to_cancel(&hs->virtual_timer);
		}
		cancel_delayed_work(&hs->vblank_work);
	}
	spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
}

/* Waits up to 3 s (NV_EVO_NOTIFIER_SHORT_TIMEOUT_USEC, EvoCheckNotifier), and not past `limit`
 * (jiffies), until `done` holds for word 0 of a notifier the display engine writes; false on
 * timeout (the caller reports it). */
static bool kms_notifier_wait(volatile u32 *word, bool (*done)(u32), unsigned long limit)
{
	unsigned long deadline = jiffies + msecs_to_jiffies(3000);

	if (time_after(deadline, limit))
		deadline = limit;
	while (!done(READ_ONCE(word[0]))) {
		if (time_after(jiffies, deadline))
			return false;
		usleep_range(1000, 2000);
	}
	return true;
}

/* NV_DISP_NOTIFIER__0_STATUS (31:30) FINISHED. */
static bool kms_core_notifier_finished(u32 w)
{
	return (w >> 30) == 2U;
}

/* NVC37D_NOTIFIER_CRC_STATUS_0_DONE (0:0). */
static bool kms_crc_notifier_done(u32 w)
{
	return w & 1U;
}

/* Stock EvoUpdateAndKickOffWithNotifier(sync) (nvEvoSetNotifierC3,
 * nvEvoWaitForCompNotifierC3): mark the core notifier NOT_BEGUN, point SET_CONTEXT_DMA_NOTIFIER at
 * it (C9+: its address, which includes the slot) with SET_NOTIFIER_CONTROL NOTIFY_ENABLE for this one update, kick off, wait for STATUS
 * FINISHED, then put handle 0 back (HW bug 1945716). The push buffer draining only means the
 * engine took the methods; FINISHED means the update latched. As stock UpdateCoreC3, the update
 * writes both interlock words: the channel keeps them, and a window left interlocked by an earlier
 * update would hold this one back. Caller holds commit_lock and has made KMS_CORE_SYNC_BYTES of ring room. */
static bool kms_core_update_sync(struct nv_rs_kms_device *dev, unsigned long limit)
{
	bool c9 = nvdisp_core_is_c9_plus(dev);
	u32 slot = dev->notify_slot;
	volatile u32 *notifier = (volatile u32 *)dev->notify_pb.cpu_va + slot * 4U;
	bool finished;

	WRITE_ONCE(notifier[0], 0U);
	wmb();
	/* stock divergence SD-57: without stock's interrupt (MODE_WRITE_AWAKEN), as the wait below polls */
	if (c9)
		kms_push_notifier_addr_c9(dev, dev->notify_pb.dma_addr + slot * 16U);
	else
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_CONTEXT_DMA_NOTIFIER,
				NV_KMS_H_SYNC_PB_CTX);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_NOTIFIER_CONTROL,
			NVDISP_NOTIFIER_CONTROL_NOTIFY_ENABLE | (c9 ? 0U : slot << 4));
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_INTERLOCK_FLAGS, 0U);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_WINDOW_INTERLOCK_FLAGS, 0U);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_UPDATE, 0x1U);
	nvdisp_pb_kickoff(dev->disp_bar0, dev->core_put);
	finished = kms_notifier_wait(notifier, kms_core_notifier_finished, limit);
	/* This update may still finish later and must not pass for the next one (stock always uses slot 0). */
	if (!finished)
		dev->notify_slot = (slot + 1U) % NVDISP_NOTIFIER_SLOTS;
	if (c9)
		kms_push_notifier_addr_c9(dev, 0U);
	else
		nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_CONTEXT_DMA_NOTIFIER, 0U);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, NVDISP_CORE_SET_NOTIFIER_CONTROL, 0U);
	nvdisp_pb_kickoff(dev->disp_bar0, dev->core_put);
	return finished;
}

/* EvoStopHeadCRC32CaptureC3 (unselect the output, drop the CRC ctxdma) and a synchronous core
 * update; false when the update did not latch in time. */
static bool kms_crc_stop(struct nv_rs_kms_device *dev, u32 hbase, unsigned long limit)
{
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, hbase + NVDISP_HEAD_SET_CRC_CONTROL, 0U);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put, hbase + NVDISP_HEAD_SET_CONTEXT_DMA_CRC, 0U);
	return kms_core_update_sync(dev, limit);
}

/* Stock nvReadCRC32Evo: point the head at the CRC notifier and select the output
 * (EvoStartHeadCRC32CaptureC3), one synchronous core update (it produces one entry), then
 * unselect it and drop the notifier (EvoStopHeadCRC32CaptureC3) with a second synchronous update,
 * and wait up to 3 s for STATUS_0 DONE before copying 336 words out. The engine writes STATUS_0
 * only when capture stops, and on nvdisplay it appends one 32-byte entry per frame with no cap
 * for as long as capture stays armed, past the end of the notifier; both updates
 * must therefore complete, a drained push buffer is not enough. C97D+ has no CRC ctxdma method.
 * Caller holds commit_lock. The notifier words are copied by the caller under nv_rs_kms_lock
 * after this returns, so a concurrent close that frees the buffer is observed there. */
static int kms_capture_crc32(struct nv_rs_kms_device *dev, u32 head)
{
	struct nv_rs_kms_head_state *hs = &dev->heads[head];
	u32 hbase = nvdisp_head_base(dev, head);
	volatile u32 *src;
	u32 crc_src;
	bool started, stopped;
	/* commit_lock stalls flips on every head. Stock holds nvkms_lock over the same steps, for at most
	 * three notifier timeouts: start, stop and DONE. The retries below share that budget. */
	unsigned long limit = jiffies + msecs_to_jiffies(3U * 3000U);

	if (nvdisp_core_is_c9_plus(dev))
		return -EOPNOTSUPP;
	if (!dev->disp_bar0 || !dev->hw_channels_ready || !dev->core_pb.cpu_va ||
	    !dev->notify_ready || !hs->hw_active || !hs->crc_notifier_ready ||
	    !hs->crc_notifier_ctxdma || !hs->crc_notifier_buf.cpu_va)
		return -ENODEV;
	/* Worst path: pending stop, start, stop. Each start or stop with its update is 72 bytes. */
	if (!nvdisp_pb_make_room(dev->disp_bar0, &dev->core_pb, &dev->core_put, 216U))
		{
		pr_warn_ratelimited("nvidia_rs_modeset: head %u: no core ring space for CRC capture\n", head);
		return -EBUSY;
	}
	/* stock divergence SD-42: stock logs a lost notification and frees its per-query notifier
	 * (EvoCheckNotifier, nvReadCRC32Evo). Ours is per head and reused, so an unconfirmed stop
	 * is retried here, and capture is not armed again or the notifier cleared until it latches. */
	if (hs->crc_stop_pending) {
		stopped = kms_crc_stop(dev, hbase, limit);
		if (!stopped) {
			pr_warn_ratelimited("nvidia_rs_modeset: head %u: pending CRC stop still not FINISHED; not capturing\n",
					head);
			return -ETIMEDOUT;
		}
		hs->crc_stop_pending = false;
	}
	src = (volatile u32 *)hs->crc_notifier_buf.cpu_va;
	memset(hs->crc_notifier_buf.cpu_va, 0, hs->crc_notifier_buf.size);
	wmb();
	/* PRIMARY_CRC_SF (0x30) for DP, PRIMARY_CRC_SOR(sor) (0x50 + sor) otherwise;
	 * CONTROLLING_CHANNEL = the head's window (win = head). */
	crc_src = (hs->hw_sor_proto == NVDISP_SOR_PROTO_DP_A ||
		   hs->hw_sor_proto == NVDISP_SOR_PROTO_DP_B) ?
		  0x30U : (0x50U + (hs->hw_sor & 0x7U));
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
			hbase + NVDISP_HEAD_SET_CONTEXT_DMA_CRC, hs->crc_notifier_ctxdma);
	nvdisp_pb_push1(&dev->core_pb, &dev->core_put,
			hbase + NVDISP_HEAD_SET_CRC_CONTROL, (crc_src << 12) | (head & 0x1fU));
	started = kms_core_update_sync(dev, limit);
	/* Stop even when the start did not complete: an armed head never stops writing. */
	stopped = kms_crc_stop(dev, hbase, limit);
	hs->crc_stop_pending = !stopped;
	if (!started)
		{
		pr_warn_ratelimited("nvidia_rs_modeset: head %u: CRC start update not FINISHED in time\n", head);
		if (!stopped)
			pr_warn_ratelimited("nvidia_rs_modeset: head %u: CRC stop update not FINISHED in time; capture may still run\n",
					head);
		return -ETIMEDOUT;
	}
	if (!stopped)
		{
		pr_warn_ratelimited("nvidia_rs_modeset: head %u: CRC stop update not FINISHED in time; capture may still run\n",
				head);
		return -ETIMEDOUT;
	}
	if (!kms_notifier_wait(src, kms_crc_notifier_done, limit))
		{
		pr_warn_ratelimited("nvidia_rs_modeset: head %u: CRC notifier not DONE in time (status 0x%08x)\n",
				head, READ_ONCE(src[0]));
		return -ETIMEDOUT;
	}
	return 0;
}

/* True when this head can still supply a CRC notifier. Caller holds nv_rs_kms_lock.
 * `removing` is master's name for the GPU-removal mark (#2000 called it gpu_removed). */
static bool kms_crc32_ready_locked(struct nv_rs_kms_device *dev,
				   struct nv_rs_kms_head_state *hs)
{
	lockdep_assert_held(&nv_rs_kms_lock);
	return !kms_dev_removing_locked(dev) && dev->disp_bar0 &&
	       dev->hw_channels_ready && hs->crc_notifier_ready &&
	       hs->crc_notifier_buf.cpu_va;
}

/* The caller holds a device reference (nv_rs_modeset_get_device_info() took it), so the last put, which frees the CRC
 * notifier, cannot run during the capture below, where nv_rs_kms_lock is not held. */
static int kms_get_crc32(struct nv_rs_kms_device *dev, u32 head,
			 u32 *comp_crc, u32 *rg_crc, u32 *out_crc)
{
	struct nv_rs_kms_head_state *hs;
	const u32 *src;
	u32 *words;
	int i, rc;

	if (!dev || head >= dev->num_heads)
		return -EINVAL;
	if (comp_crc)
		*comp_crc = 0;
	if (rg_crc)
		*rg_crc = 0;
	if (out_crc)
		*out_crc = 0;
	hs = &dev->heads[head];
	words = kmalloc_array(336u, sizeof(u32), GFP_KERNEL);
	if (!words)
		return -ENOMEM;
	/* Capture waits for Core completion, which is too slow to hold nv_rs_kms_lock.
	 * Validate and copy the notifier under that lock; commit_lock serializes the
	 * Core submissions with modesets. Lock order: commit_lock -> nv_rs_kms_lock. */
	mutex_lock(&dev->commit_lock);
	mutex_lock(&nv_rs_kms_lock);
	if (!dev->disp_bar0 || !dev->hw_channels_ready ||
	    kms_dev_removing_locked(dev)) {
		mutex_unlock(&nv_rs_kms_lock);
		mutex_unlock(&dev->commit_lock);
		kfree(words);
		return -ENODEV;
	}
	if (nvdisp_core_is_c9_plus(dev)) {
		rc = READ_ONCE(hs->hw_active) ? -EOPNOTSUPP : -ENODEV;
		mutex_unlock(&nv_rs_kms_lock);
		mutex_unlock(&dev->commit_lock);
		kfree(words);
		return rc;
	}
	if (!hs->crc_notifier_ready || !hs->crc_notifier_buf.cpu_va) {
		mutex_unlock(&nv_rs_kms_lock);
		mutex_unlock(&dev->commit_lock);
		kfree(words);
		return -ENODEV;
	}
	mutex_unlock(&nv_rs_kms_lock);
	rc = kms_capture_crc32(dev, head);
	mutex_lock(&nv_rs_kms_lock);
	if (rc == 0) {
		if (!kms_crc32_ready_locked(dev, hs)) {
			rc = -ENODEV;
		} else {
			src = (const u32 *)hs->crc_notifier_buf.cpu_va;
			rmb();
			for (i = 0; i < 336; i++)
				words[i] = READ_ONCE(src[i]);
		}
	}
	mutex_unlock(&nv_rs_kms_lock);
	mutex_unlock(&dev->commit_lock);
	if (rc == 0)
		rc = nv_rs_nvkms_decode_crc32_notifier(words, comp_crc, rg_crc, out_crc);
	kfree(words);
	return rc;
}

/* ---- Semaphore Surface Explicit Sync Engine ---- */

static struct nv_rs_kms_semsurf *kms_semsurf_create(struct nv_rs_kms_device *dev,
						    u64 size)
{
	struct nv_rs_kms_semsurf *ss;
	u64 count;

	(void)dev;
	if (size < sizeof(u64))
		size = PAGE_SIZE;
	count = min_t(u64, size / sizeof(u64), 4096ULL);

	ss = kzalloc(sizeof(*ss), GFP_KERNEL);
	if (!ss)
		return NULL;
	ss->values = kvcalloc(count, sizeof(u64), GFP_KERNEL);
	if (!ss->values) {
		kfree(ss);
		return NULL;
	}
	ss->count = count;
	spin_lock_init(&ss->lock);
	INIT_LIST_HEAD(&ss->waiters);
	return ss;
}

static void kms_semsurf_destroy(struct nv_rs_kms_device *dev,
				struct nv_rs_kms_semsurf *ss);

static struct nv_rs_kms_semsurf *kms_semsurf_import(struct nv_rs_kms_device *dev,
						    u32 rm_client, u32 rm_object,
						    u64 size)
{
	struct nv_rs_kms_semsurf *ss;

	ss = kms_semsurf_create(dev, size);
	if (!ss)
		return NULL;
	if (rm_client != 0 || rm_object != 0) {
		u32 h_dup;
		u32 ref_mem[2] = { 0, 0 };

		if (!dev || !dev->h_client || rm_client == 0 || rm_object == 0 ||
		    rm_client == dev->h_client) {
			kms_semsurf_destroy(dev, ss);
			return NULL;
		}
		h_dup = 0x000b0000U +
			((u32)atomic64_inc_return(&nv_rs_kms_handle_gen) & 0xffffU);
		/* Exact `nvKmsKapiImportSemaphoreSurface` sequence:
		 * 1. DupObject (0x37) the user's 0x00da NV_SEMAPHORE_SURFACE under h_subdevice
		 *    (RM enforces requester share policy on non-modeset source clients).
		 * 2. NV_SEMSURF_CTRL_CMD_REF_MEMORY (0x00da0001, 8 bytes) to verify class 0x00da
		 *    and acquire backing memory handles. */
		if (kms_rm_dup(dev->h_client, NV_KMS_H_SUBDEVICE, h_dup,
			       rm_client, rm_object, 0) != 0) {
			kms_semsurf_destroy(dev, ss);
			return NULL;
		}
		ss->rm_client = dev->h_client;
		ss->rm_semsurf_handle = h_dup;
		if (kms_rm_control(dev->h_client, h_dup, NV_SEMSURF_CMD_REF_MEMORY,
				   ref_mem, sizeof(ref_mem)) != 0) {
			kms_semsurf_destroy(dev, ss);
			return NULL;
		}
		ss->rm_sem_mem_handle = ref_mem[0];
		ss->rm_max_mem_handle = ref_mem[1];
	}
	return ss;
}

static void kms_semsurf_waiter_put(struct nv_rs_kms_semsurf_waiter *w)
{
	if (w && refcount_dec_and_test(&w->refs))
		kfree(w);
}

static void kms_semsurf_rm_callback_ex(void *arg, void *data, u32 h_event,
				       u32 data_val, u32 status)
{
	struct nv_rs_kms_semsurf_waiter *w = arg;
	struct nv_rs_kms_semsurf *ss;
	nv_rs_kms_semsurf_cb_t cb = NULL;
	void *ctx = NULL;
	unsigned long flags;

	(void)data;
	(void)h_event;
	(void)data_val;

	if (w)
		nv_rs_trace_semsurf(NV_RS_SEMSURF_WAITER_FIRE, w->ss ? w->ss->rm_semsurf_handle : 0,
				    w->index, w->wait_value, w->id, (s32)status);
	if (!w || !w->ss)
		return;
	ss = w->ss;
	spin_lock_irqsave(&ss->lock, flags);
	if (w->armed) {
		w->armed = false;
		list_del_init(&w->link);
		cb = w->cb;
		ctx = w->ctx;
	}
	spin_unlock_irqrestore(&ss->lock, flags);

	/* RM reports a status only for a waiter it gives up because the GPU goes away (stock divergence SD-181). */
	if (cb)
		cb(ctx, status ? -ENODEV : 0);
	kms_semsurf_waiter_put(w);
}

static void kms_semsurf_destroy(struct nv_rs_kms_device *dev,
				struct nv_rs_kms_semsurf *ss)
{
	struct nv_rs_kms_semsurf_waiter *w, *tmp;
	LIST_HEAD(pending);
	unsigned long flags;

	if (!ss)
		return;

	/* Free the RM 0x00da object BEFORE freeing waiters/ss: kms_rm_free()
	 * purges queued kernel callbacks and waits for any in-flight callback
	 * on this handle to return, preventing use-after-free. */
	if (dev && ss->rm_client != 0) {
		if (ss->rm_semsurf_handle)
			kms_rm_free(ss->rm_client, NV_KMS_H_SUBDEVICE, ss->rm_semsurf_handle);
		if (ss->rm_max_mem_handle &&
		    ss->rm_max_mem_handle != ss->rm_sem_mem_handle)
			kms_rm_free(ss->rm_client, NV_KMS_H_DEVICE, ss->rm_max_mem_handle);
		if (ss->rm_sem_mem_handle)
			kms_rm_free(ss->rm_client, NV_KMS_H_DEVICE, ss->rm_sem_mem_handle);
	}

	spin_lock_irqsave(&ss->lock, flags);
	list_splice_init(&ss->waiters, &pending);
	spin_unlock_irqrestore(&ss->lock, flags);

	list_for_each_entry_safe(w, tmp, &pending, link) {
		list_del_init(&w->link);
		kms_semsurf_waiter_put(w);
	}
	kvfree(ss->values);
	kfree(ss);
}

static int kms_semsurf_read(struct nv_rs_kms_semsurf *ss, u64 index, u64 *value)
{
	unsigned long flags;

	if (!ss)
		return -EINVAL;
	if (ss->rm_client != 0U && ss->rm_semsurf_handle != 0U)
		return nv_rs_modeset_read_semsurf(ss->rm_client, ss->rm_semsurf_handle, index, value);
	if (index >= ss->count)
		return -EINVAL;
	spin_lock_irqsave(&ss->lock, flags);
	*value = ss->values[index];
	spin_unlock_irqrestore(&ss->lock, flags);
	return 0;
}

/* Sort software advances by threshold ahead of the FIFO of ordinary
 * callbacks. The subsequence for any index is then monotonic, so even
 * reverse-armed chains need only one pass with interrupts disabled.
 */
static void kms_semsurf_link_local(struct nv_rs_kms_semsurf *ss,
				   struct nv_rs_kms_semsurf_waiter *w)
{
	struct nv_rs_kms_semsurf_waiter *pos, *tmp;
	struct list_head *before = &ss->waiters;

	if (w->post) {
		struct nv_rs_kms_semsurf_waiter *last = ss->last_advance;

		/* Monotonic submissions append directly, before callbacks. */
		if (!last || last->wait_value <= w->wait_value) {
			before = last ? last->link.next : ss->waiters.next;
			ss->last_advance = w;
		} else {
			list_for_each_entry_safe(pos, tmp, &ss->waiters, link) {
				if (pos->wait_value > w->wait_value) {
					before = &pos->link;
					break;
				}
			}
		}
	}
	list_add_tail(&w->link, before);
}

static void kms_semsurf_unlink_local(struct nv_rs_kms_semsurf *ss,
				     struct nv_rs_kms_semsurf_waiter *w)
{
	if (ss->last_advance == w)
		ss->last_advance = w->link.prev == &ss->waiters ? NULL :
			container_of(w->link.prev, struct nv_rs_kms_semsurf_waiter, link);
	w->armed = false;
	list_del_init(&w->link);
}

/* Enter with ss->lock held and release it before notifying callbacks. */
static void kms_semsurf_publish_unlock(struct nv_rs_kms_semsurf *ss, u64 index,
				       u64 value, unsigned long flags)
{
	struct nv_rs_kms_semsurf_waiter *w, *tmp;
	LIST_HEAD(ready);

	list_for_each_entry_safe(w, tmp, &ss->waiters, link) {
		if (w->index != index || value < w->wait_value)
			continue;
		if (w->post > value)
			value = w->post;
		kms_semsurf_unlink_local(ss, w);
		list_add_tail(&w->link, &ready);
	}
	ss->values[index] = value;
	spin_unlock_irqrestore(&ss->lock, flags);

	list_for_each_entry_safe(w, tmp, &ready, link) {
		nv_rs_kms_semsurf_cb_t cb = w->cb;
		void *ctx = w->ctx;

		list_del_init(&w->link);
		kms_semsurf_waiter_put(w);
		if (cb)
			cb(ctx, 0);
	}
}

static int kms_semsurf_signal(struct nv_rs_kms_semsurf *ss, u64 index, u64 value)
{
	unsigned long flags;

	if (!ss)
		return -EINVAL;

	if (ss->rm_client != 0U && ss->rm_semsurf_handle != 0U) {
		u64 params[2] = { index, value };
		u32 st = kms_rm_control(ss->rm_client, ss->rm_semsurf_handle,
					NV_SEMSURF_CMD_SET_VALUE,
					params, sizeof(params));
		nv_rs_trace_semsurf(NV_RS_SEMSURF_SET_VALUE, ss->rm_semsurf_handle, index, value, 0,
				    (s32)st);
		if (st == NV_ERR_BUSY_RETRY)
			return -EAGAIN;
		if (st != 0U)
			return -EIO;
		return 0;
	}

	if (index >= ss->count)
		return -EINVAL;

	spin_lock_irqsave(&ss->lock, flags);
	kms_semsurf_publish_unlock(ss, index, value, flags);
	return 0;
}

static int kms_semsurf_arm(struct nv_rs_kms_semsurf *ss,
				       u64 index, u64 wait_value, u64 post,
				       nv_rs_kms_semsurf_cb_t cb, void *ctx,
				       struct nv_rs_kms_semsurf_waiter **out_waiter)
{
	struct nv_rs_kms_semsurf_waiter *w;
	unsigned long flags;
	unsigned long id;
	bool rm_backed;

	if (!ss || !out_waiter)
		return -EINVAL;
	rm_backed = (ss->rm_client != 0U && ss->rm_semsurf_handle != 0U);
	if (!rm_backed && index >= ss->count)
		return -EINVAL;
	*out_waiter = NULL;

	w = kzalloc(sizeof(*w), GFP_KERNEL);
	if (!w)
		return -ENOMEM;

	do {
		id = (unsigned long)atomic_long_inc_return(&nv_rs_kms_waiter_id_gen);
	} while (id == 0);

	INIT_LIST_HEAD(&w->link);
	w->ss = ss;
	w->id = id;
	w->index = index;
	w->wait_value = wait_value;
	w->post = post;
	w->cb = cb;
	w->ctx = ctx;
	w->armed = true;
	w->rm_backed = rm_backed;

	if (rm_backed) {
		u64 params[4];
		u32 st;

		/* Ref 1: RM callback/list ownership. Ref 2: local register_waiter
		 * ownership so an immediate callback on another CPU cannot free w
		 * before we inspect st below. */
		refcount_set(&w->refs, 2);
		w->kcb.func = kms_semsurf_rm_callback_ex;
		w->kcb.arg = w;

		spin_lock_irqsave(&ss->lock, flags);
		list_add_tail(&w->link, &ss->waiters);
		spin_unlock_irqrestore(&ss->lock, flags);

		*out_waiter = (struct nv_rs_kms_semsurf_waiter *)(uintptr_t)id;
		params[0] = index;
		params[1] = wait_value;
		params[2] = post;
		params[3] = (u64)(uintptr_t)&w->kcb;
		st = kms_rm_control(ss->rm_client, ss->rm_semsurf_handle,
				    NV_SEMSURF_CMD_REGISTER_WAITER,
				    params, sizeof(params));
		nv_rs_trace_semsurf(NV_RS_SEMSURF_WAITER_REGISTER, ss->rm_semsurf_handle, index,
				    wait_value, id, (s32)st);
		if (st == 0U) {
			kms_semsurf_waiter_put(w); /* Drop local ref; RM owns remaining ref. */
			return 0;
		}

		/* Not registered in RM (already signaled or error): unlink & free. */
		*out_waiter = NULL;
		spin_lock_irqsave(&ss->lock, flags);
		if (w->armed) {
			w->armed = false;
			list_del_init(&w->link);
		}
		spin_unlock_irqrestore(&ss->lock, flags);
		kms_semsurf_waiter_put(w); /* Drop RM/list ref. */
		kms_semsurf_waiter_put(w); /* Drop local ref. */

		if (st == NV_RM_STATUS_ALREADY_SIGNALLED)
			return 1;
		if (post && st == NV_ERR_NO_MEMORY)
			return -ENOMEM;
		if (st == NV_ERR_BUSY_RETRY)
			return -EAGAIN;
		return -EIO;
	}

	refcount_set(&w->refs, 1);
	spin_lock_irqsave(&ss->lock, flags);
	if (ss->values[index] >= wait_value) {
		if (post > ss->values[index]) {
			kfree(w);
			kms_semsurf_publish_unlock(ss, index, post, flags);
			return 1;
		}
		spin_unlock_irqrestore(&ss->lock, flags);
		kfree(w);
		return 1; /* Already signaled. */
	}
	*out_waiter = (struct nv_rs_kms_semsurf_waiter *)(uintptr_t)id;
	kms_semsurf_link_local(ss, w);
	spin_unlock_irqrestore(&ss->lock, flags);

	return 0;
}

static int kms_semsurf_register_waiter(struct nv_rs_kms_semsurf *ss,
				       u64 index, u64 wait_value,
				       nv_rs_kms_semsurf_cb_t cb, void *ctx,
				       struct nv_rs_kms_semsurf_waiter **out_waiter)
{
	return kms_semsurf_arm(ss, index, wait_value, 0, cb, ctx, out_waiter);
}

/* Use a distinct callback identity even for automatic advances. Other
 * imports can keep the same RM surface alive after our last handle closes.
 */
int nv_rs_kms_semsurf_advance(struct nv_rs_kms_semsurf *ss, u64 index,
			      u64 pre, u64 post)
{
	struct nv_rs_kms_semsurf_waiter *cookie;
	int ret;

	if (pre >= post)
		return -EINVAL;
	ret = kms_semsurf_arm(ss, index, pre, post, NULL, NULL, &cookie);
	return ret == 1 ? 0 : ret;
}
EXPORT_SYMBOL(nv_rs_kms_semsurf_advance);

static bool kms_semsurf_cancel_waiter(struct nv_rs_kms_semsurf *ss,
				      struct nv_rs_kms_semsurf_waiter *waiter)
{
	struct nv_rs_kms_semsurf_waiter *w, *tmp, *matched = NULL;
	unsigned long target_id = (unsigned long)(uintptr_t)waiter;
	unsigned long flags;
	u64 index = 0, wait_value = 0, notify_handle = 0;
	bool rm_backed = false;

	if (!ss || target_id == 0)
		return false;

	spin_lock_irqsave(&ss->lock, flags);
	list_for_each_entry_safe(w, tmp, &ss->waiters, link) {
		if (w->id == target_id && w->armed) {
			matched = w;
			rm_backed = w->rm_backed;
			if (rm_backed) {
				refcount_inc(&w->refs);
				index = w->index;
				wait_value = w->wait_value;
				notify_handle = (u64)(uintptr_t)&w->kcb;
			} else {
				kms_semsurf_unlink_local(ss, w);
			}
			break;
		}
	}
	spin_unlock_irqrestore(&ss->lock, flags);

	if (!matched)
		return false;

	if (!rm_backed) {
		kms_semsurf_waiter_put(matched);
		return true;
	}

	{
		u64 params[3] = { index, wait_value, notify_handle };
		u32 st;
		bool canceled = false;

		/* Keep the lookup ref across a claimed write. A rolled-back write
		 * can then be removed, without waiting for a future KCB. */
		for (;;) {
			st = kms_rm_control(ss->rm_client, ss->rm_semsurf_handle,
					    NV_SEMSURF_CMD_UNREGISTER_WAITER,
					    params, sizeof(params));
			if (!matched->post || st != NV_ERR_BUSY_RETRY)
				break;
			usleep_range(50, 100);
		}

		if (st == 0U) {
			spin_lock_irqsave(&ss->lock, flags);
			if (matched->armed) {
				matched->armed = false;
				list_del_init(&matched->link);
				canceled = true;
			}
			spin_unlock_irqrestore(&ss->lock, flags);
			if (canceled)
				kms_semsurf_waiter_put(matched); /* Drop RM/list ref. */
		} else if (matched->post && st == 0x57U /* NV_ERR_OBJECT_NOT_FOUND */) {
			/* The write is retired. RM still owns the callback reference. */
			spin_lock_irqsave(&ss->lock, flags);
			matched->post = 0;
			spin_unlock_irqrestore(&ss->lock, flags);
		}
		kms_semsurf_waiter_put(matched); /* Drop temporary lookup ref. */
		return canceled;
	}
}

/* The caller has drained all producers for this handle generation. */
bool nv_rs_kms_semsurf_cancel_advances(struct nv_rs_kms_semsurf *ss)
{
	struct nv_rs_kms_semsurf_waiter *w, *tmp;
	unsigned long flags, id, failed = 0;

	while (ss) {
		id = 0;
		spin_lock_irqsave(&ss->lock, flags);
		list_for_each_entry_safe(w, tmp, &ss->waiters, link) {
			if (w->armed && w->post) {
				id = w->id;
				break;
			}
		}
		spin_unlock_irqrestore(&ss->lock, flags);
		if (!id)
			break;
		if (id == failed)
			return false;
		if (!kms_semsurf_cancel_waiter(ss,
				(struct nv_rs_kms_semsurf_waiter *)(uintptr_t)id))
			failed = id;
	}
	return true;
}
EXPORT_SYMBOL(nv_rs_kms_semsurf_cancel_advances);

/* Resolve and latch a KMS device's permission-table RM device key once so
 * kms_grant_permissions and kms_revoke_permissions always address the exact
 * same key across the lifetime of `dev`. The enumeration index is the key only
 * of a clientless software device that never attached to RM (`!rm_open &&
 * h_client == 0`, stock divergence SD-242); any failed or invalid query on an
 * RM-attached device is refused, not latched. */
static int kms_device_perm_rm_inst(struct nv_rs_kms_device *dev, u32 *out_inst)
{
	u32 resolved = 0;
	int rc;

	if (!dev || !out_inst)
		return -EINVAL;
	if (smp_load_acquire(&dev->perm_rm_inst_latched)) {
		*out_inst = READ_ONCE(dev->perm_rm_inst);
		return 0;
	}
	rc = kms_rm_query_device_instance(dev->h_client, dev->gpu_id, &resolved, NULL);
	if (rc != 0) {
		if (rc != -ENODATA || dev->h_client != 0 || dev->rm_open)
			return rc;
		/* stock divergence SD-242: clientless software KMS devices (!dev->rm_open)
		 * never attach to RM, so key permissions by enumeration index. */
		rc = kms_find_device_instance_strict(dev->gpu_id, &resolved);
		if (rc != 0)
			return rc;
	}
	mutex_lock(&nv_rs_modeset_owner_lock);
	if (!dev->perm_rm_inst_latched) {
		WRITE_ONCE(dev->perm_rm_inst, resolved);
		smp_store_release(&dev->perm_rm_inst_latched, true);
	}
	*out_inst = dev->perm_rm_inst;
	mutex_unlock(&nv_rs_modeset_owner_lock);
	return 0;
}

/* Check already-live KMS devices whose RM attachment (`rm_open`), active RM
 * client (`h_client != 0`), and RM-verified latched `perm_rm_inst` are pinned,
 * avoiding a temporary RM root client when opening an additional handle to an
 * active KMS session while ignoring clientless enumeration-latched devices. */
static bool kms_live_gpu_id_for_rm_instance(u32 rm_device_id, u32 *out_gpu_id)
{
	struct nv_rs_kms_device *existing;
	bool found = false;

	mutex_lock(&nv_rs_kms_lock);
	list_for_each_entry(existing, &nv_rs_kms_devices, link) {
		if (existing->gpu_id != 0U && existing->refcount > 0U &&
		    !existing->removing && !existing->is_placeholder &&
		    existing->rm_open && existing->h_client != 0U &&
		    smp_load_acquire(&existing->perm_rm_inst_latched) &&
		    READ_ONCE(existing->perm_rm_inst) == rm_device_id) {
			*out_gpu_id = existing->gpu_id;
			found = true;
			break;
		}
	}
	mutex_unlock(&nv_rs_kms_lock);
	return found;
}

/* Open `gpu_id` and require a pinned RM attachment (`dev->rm_open`) plus a live
 * RM client (`dev->h_client != 0`) whose pinned `deviceInstance` matches
 * `rm_device_id`, failing closed if attachment churned, was never pinned, or
 * root-client creation failed. On the SD-242 sole-GPU fallback
 * (`allow_offline_mock`), a pure clientless offline device
 * (`!rm_open && h_client == 0`) is permitted, while any device with `rm_open`
 * or `h_client != 0` must be fully pinned and match `rm_device_id`. */
static int kms_open_verified_rm_device(u32 gpu_id, u32 rm_device_id,
				       bool allow_offline_mock,
				       struct nv_rs_kms_device **out_dev)
{
	u32 pinned_inst = 0;
	int rc = kms_open_device(gpu_id, out_dev);

	if (rc != 0 || !*out_dev)
		return rc;
	if (allow_offline_mock && !(*out_dev)->rm_open && (*out_dev)->h_client == 0U)
		return 0;
	if (!(*out_dev)->rm_open || (*out_dev)->h_client == 0U ||
	    kms_device_perm_rm_inst(*out_dev, &pinned_inst) != 0 ||
	    pinned_inst != rm_device_id) {
		kms_close_device(*out_dev);
		*out_dev = NULL;
		return -ENODEV;
	}
	return 0;
}

static void kms_free_or_retain_temp_root(u32 h_client,
					 struct nv_rs_kms_retained_session *ret)
{
	u32 tries;

	for (tries = 0; tries < 8U; tries++) {
		if (kms_rm_free_confirmed(h_client, 0, h_client)) {
			kfree(ret);
			return;
		}
		usleep_range(1000, 2000);
	}
	pr_warn("nvidia_rs_modeset: temporary root RM FREE unconfirmed for client 0x%x; retaining for later teardown\n",
		h_client);
	INIT_LIST_HEAD(&ret->link);
	INIT_LIST_HEAD(&ret->retiring_link);
	INIT_LIST_HEAD(&ret->retained_mem_list);
	ret->seq = (u64)atomic64_inc_return(&nv_rs_retire_seq_gen);
	ret->gpu_id = 0U;
	ret->h_client = h_client;
	mutex_lock(&nv_rs_kms_lock);
	list_add_tail(&ret->link, &nv_rs_retained_session_list);
	mutex_unlock(&nv_rs_kms_lock);
}

/* The enumerated GPU whose RM deviceInstance is `rm_device_id`, asked through a
 * root client of its own because no device session exists before the open.
 * Matches stock 580.178.04 nv-modeset-kernel.o_binary _nv003166kms
 * (.text+0x62e47..0x62f5b) and 620.85.02 nvRmAllocDeviceEvo (.text+0x89567..0x8969a).
 *
 * Returns 0 on match (`*out_gpu_id` set), -ENOENT when RM answered 0x00000205
 * validly for at least one attached GPU without matching `rm_device_id`,
 * -EPROTO if RM returned an out-of-range deviceInstance (>= NV_RS_KMS_MAX_GPUS),
 * -ENODATA when no GPU answered 0x00000205 (or 0 GPUs enumerated), -ENOMEM if
 * preallocating the fallback retention record failed, and -EIO if allocating
 * the temporary root client failed. */
static int kms_gpu_id_for_rm_instance(const u32 *gpu_ids, u32 count,
				      u32 rm_device_id, u32 *out_gpu_id)
{
	struct nv_rs_kms_retained_session *ret;
	u32 h_client = 0;
	u32 i;
	int rc = -ENODATA;

	if (count == 0)
		return -ENODATA;
	kms_retire_retained_sessions(0U, true);
	ret = kzalloc(sizeof(*ret), GFP_KERNEL);
	if (!ret)
		return -ENOMEM;
	if (kms_rm_alloc_root(&h_client) != 0 || h_client == 0) {
		kfree(ret);
		return -EIO;
	}
	for (i = 0; i < count; i++) {
		u32 inst = 0;
		int qrc = kms_rm_query_device_instance(h_client, gpu_ids[i], &inst, NULL);

		if (qrc == 0) {
			rc = -ENOENT;
			if (inst == rm_device_id) {
				*out_gpu_id = gpu_ids[i];
				rc = 0;
				break;
			}
		} else if (qrc != -ENODATA) {
			rc = qrc;
			break;
		}
	}
	kms_free_or_retain_temp_root(h_client, ret);
	return rc;
}

static int kms_open_for_rm_device(u32 rm_device_id,
				  struct nv_rs_kms_device **out_dev)
{
	u32 gpu_ids[NV_RS_KMS_MAX_GPUS];
	u32 count;
	u32 gpu_id = 0;
	int match_rc;

	if (!out_dev)
		return -EINVAL;
	*out_dev = NULL;

	if (kms_live_gpu_id_for_rm_instance(rm_device_id, &gpu_id))
		return kms_open_verified_rm_device(gpu_id, rm_device_id, false, out_dev);

	count = kms_enumerate_gpus(gpu_ids, NV_RS_KMS_MAX_GPUS);
	/* A client names its device by RM's deviceInstance (stock 580.178.04
	 * _nv003166kms .text+0x62e47..0x62fd3; 620.85.02 nvRmAllocDeviceEvo), the
	 * number the grant paths key by (kms_grant_permissions) and the display
	 * session binds its 0x0080 device to. Where RM answers for at least one
	 * GPU that number decides (-ENOENT if unmatched, -EPROTO if invalid), and
	 * the opened device re-verifies its pinned rm_open + instance. When RM
	 * answers for none (-ENODATA), index 0 stands in only for a sole
	 * enumerated clientless offline GPU (stock divergence SD-242; any RM
	 * session created by the open still verifies pinned rm_open + instance 0),
	 * while any nonzero sole-GPU request, multi-GPU -ENODATA, invalid RM
	 * response, or root-client error fails closed; only count == 0 reaches
	 * virtual_display. */
	match_rc = kms_gpu_id_for_rm_instance(gpu_ids, count, rm_device_id, &gpu_id);
	if (match_rc == 0)
		return kms_open_verified_rm_device(gpu_id, rm_device_id, false, out_dev);
	if (match_rc != -ENODATA)
		return match_rc;
	/* stock divergence SD-242 */
	if (count == 1 && rm_device_id == 0)
		return kms_open_verified_rm_device(gpu_ids[0], 0U, true, out_dev);
	if (count != 0)
		return -ENODATA;
	if (!virtual_display)
		return 0;

	if (kms_open_device(0U, out_dev) != 0)
		*out_dev = NULL;
	return 0;
}

static int kms_publish_perm_grant_fd(s32 fd, u64 owner_id, u32 owner_dev_handle,
				     u32 rm_dev_id, u32 gpu_id, u32 perm_type,
				     const u8 *payload);

static int kms_grant_permissions(struct nv_rs_kms_device *dev, u64 issuer_id,
				 s32 fd, u32 dpy_id, u32 type)
{
	u8 payload[128];
	u32 eff_dpy = dpy_id ? dpy_id : 1u;
	u32 rm_inst = 0;
	int rc;

	/* Stock 580.178.04 nvidia-drm-drv.c:1375 admits MODESET (2) and SUB_OWNER (3)
	 * on DRM_IOCTL_NVIDIA_GRANT_PERMISSIONS (NV_DRM_PERMISSIONS_TYPE_MODESET/SUB_OWNER). */
	if (!dev || issuer_id == 0 || fd < 0 || (type != 2U && type != 3U))
		return -EINVAL;
	rc = kms_device_perm_rm_inst(dev, &rm_inst);
	if (rc != 0)
		return rc;
	memset(payload, 0, sizeof(payload));
	if (type == 2U) {
		u32 h;

		for (h = 0; h < 4U; h++)
			memcpy(payload + h * sizeof(eff_dpy), &eff_dpy, sizeof(eff_dpy));
	} else {
		memcpy(payload, &eff_dpy, sizeof(eff_dpy));
	}
	return kms_publish_perm_grant_fd(fd, issuer_id, 1u, rm_inst,
					 dev->gpu_id, type, payload);
}

static int kms_revoke_permissions(struct nv_rs_kms_device *dev, u64 issuer_id,
				  u32 dpy_id, u32 type)
{
	u32 rm_inst = 0;
	int rc;

	if (!dev || issuer_id == 0 || (type != 2U && type != 3U))
		return -EINVAL;
	rc = kms_device_perm_rm_inst(dev, &rm_inst);
	if (rc != 0)
		return rc;
	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_perm_revoke(issuer_id, rm_inst, 1u << type, dpy_id);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	return rc;
}

static void kms_release_issuer_permissions(u64 issuer_id)
{
	if (issuer_id == 0)
		return;
	mutex_lock(&nv_rs_modeset_owner_lock);
	nv_rs_nvkms_state_rel_file(issuer_id);
	mutex_unlock(&nv_rs_modeset_owner_lock);
}

static void kms_set_drm_master(u32 gpu_id, u32 pid, u64 start_time)
{
	nv_rs_gpu_nice_set_drm_master(gpu_id, pid, start_time);
}

int nv_rs_kms_get_ops_v2(struct nv_rs_kms_ops *out_ops, u32 abi_version,
			 size_t ops_size, size_t head_commit_size)
{
	if (!out_ops || abi_version != NV_RS_KMS_ABI_VERSION ||
	    ops_size != sizeof(*out_ops) ||
	    head_commit_size != sizeof(struct nv_rs_kms_head_commit)) {
		pr_err("nvidia_rs_modeset: KMS ABI mismatch (got v%u ops=%zu commit=%zu, want v%u ops=%zu commit=%zu)\n",
		       abi_version, ops_size, head_commit_size,
		       NV_RS_KMS_ABI_VERSION, sizeof(*out_ops),
		       sizeof(struct nv_rs_kms_head_commit));
		return -EINVAL;
	}
	memset(out_ops, 0, sizeof(*out_ops));
	out_ops->enumerate_gpus          = kms_enumerate_gpus;
	out_ops->set_drm_callbacks       = kms_set_drm_callbacks;
	out_ops->open_device             = kms_open_device;
	out_ops->close_device            = kms_close_device;
	out_ops->get_gpu_caps            = kms_get_gpu_caps;
	out_ops->query_connectors        = kms_query_connectors;
	out_ops->get_edid                = kms_get_edid;
	out_ops->alloc_memory            = kms_alloc_memory;
	out_ops->import_memory           = kms_import_memory;
	out_ops->import_memory_fd        = kms_import_memory_fd;
	out_ops->export_memory           = kms_export_memory;
	out_ops->export_memory_fd        = kms_export_memory_fd;
	out_ops->export_dmabuf_sgt_fd    = kms_export_dmabuf_sgt_fd;
	out_ops->free_memory             = kms_free_memory;
	out_ops->disown_memory           = kms_disown_memory;
	out_ops->commit_head             = kms_commit_head;
	out_ops->move_cursor             = kms_move_cursor;
	out_ops->validate_mode           = kms_validate_mode;
	out_ops->enable_vblank           = kms_enable_vblank;
	out_ops->disable_vblank          = kms_disable_vblank;
	out_ops->get_crc32               = kms_get_crc32;
	out_ops->semsurf_create          = kms_semsurf_create;
	out_ops->semsurf_import          = kms_semsurf_import;
	out_ops->semsurf_destroy         = kms_semsurf_destroy;
	out_ops->semsurf_read            = kms_semsurf_read;
	out_ops->semsurf_signal          = kms_semsurf_signal;
	out_ops->semsurf_register_waiter = kms_semsurf_register_waiter;
	out_ops->semsurf_cancel_waiter   = kms_semsurf_cancel_waiter;
	out_ops->grant_permissions       = kms_grant_permissions;
	out_ops->revoke_permissions      = kms_revoke_permissions;
	out_ops->release_issuer_permissions = kms_release_issuer_permissions;
	out_ops->prepare_scanout         = kms_prepare_scanout;
	out_ops->set_drm_master          = kms_set_drm_master;
	out_ops->query_bound_gpu         = kms_query_bound_gpu;
	out_ops->prepare_head            = kms_prepare_head;
	out_ops->fbdev_vmap              = kms_fbdev_vmap;
	out_ops->fbdev_vunmap            = kms_fbdev_vunmap;
	return 0;
}
EXPORT_SYMBOL(nv_rs_kms_get_ops_v2);

/* ---- Userspace /dev/nvidia-rs-modeset (/dev/nvidia-modeset) chardev ---- */

/* Exact NvKmsIoctlParams UAPI from 580.178.04 nvkms-ioctl.h. */
struct nv_rs_kms_ioctl_params {
	u32 cmd;
	u32 size;
	u64 address;
};

#define NV_RS_KMS_IOCTL_MAGIC 'm'
#define NV_RS_KMS_IOCTL_CMD   0
#define NV_RS_KMS_IOCTL_IOWR \
	_IOWR(NV_RS_KMS_IOCTL_MAGIC, NV_RS_KMS_IOCTL_CMD, struct nv_rs_kms_ioctl_params)

/*
 * Exact NvKmsIoctlCommand values verified directly from stock 580.178.04
 * nvidia-modeset.ko nvKmsIoctl dispatch table (.rodata+0x25ee0, 66 entries,
 * which retains NVKMS_IOCTL_CHECK_LUT_NOTIFIER at index 13).
 */
#define NV_RS_KMS_CMD_ALLOC_DEVICE                 0u
#define NV_RS_KMS_CMD_FREE_DEVICE                  1u
#define NV_RS_KMS_CMD_QUERY_DISP                   2u
#define NV_RS_KMS_CMD_QUERY_CONNECTOR_STATIC_DATA  3u
#define NV_RS_KMS_CMD_QUERY_CONNECTOR_DYNAMIC_DATA 4u
#define NV_RS_KMS_CMD_QUERY_DPY_STATIC_DATA        5u
#define NV_RS_KMS_CMD_QUERY_DPY_DYNAMIC_DATA       6u
#define NV_RS_KMS_CMD_VALIDATE_MODE_INDEX          7u
#define NV_RS_KMS_CMD_VALIDATE_MODE                8u
#define NV_RS_KMS_CMD_SET_MODE                     9u
#define NV_RS_KMS_CMD_SET_CURSOR_IMAGE             10u
#define NV_RS_KMS_CMD_MOVE_CURSOR                  11u
#define NV_RS_KMS_CMD_SET_LUT                      12u
#define NV_RS_KMS_CMD_CHECK_LUT_NOTIFIER           13u
#define NV_RS_KMS_CMD_IDLE_BASE_CHANNEL            14u
#define NV_RS_KMS_CMD_FLIP                         15u
#define NV_RS_KMS_CMD_DECLARE_DYNAMIC_DPY_INTEREST 16u
#define NV_RS_KMS_CMD_REGISTER_SURFACE             17u
#define NV_RS_KMS_CMD_UNREGISTER_SURFACE           18u
#define NV_RS_KMS_CMD_GRANT_SURFACE                19u
#define NV_RS_KMS_CMD_ACQUIRE_SURFACE              20u
#define NV_RS_KMS_CMD_RELEASE_SURFACE              21u
#define NV_RS_KMS_CMD_SET_DPY_ATTRIBUTE            22u
#define NV_RS_KMS_CMD_GET_DPY_ATTRIBUTE            23u
#define NV_RS_KMS_CMD_GET_DPY_ATTRIBUTE_VALID_VALUES 24u
#define NV_RS_KMS_CMD_SET_DISP_ATTRIBUTE           25u
#define NV_RS_KMS_CMD_GET_DISP_ATTRIBUTE           26u
#define NV_RS_KMS_CMD_GET_DISP_ATTRIBUTE_VALID_VALUES 27u
#define NV_RS_KMS_CMD_QUERY_FRAMELOCK              28u
#define NV_RS_KMS_CMD_SET_FRAMELOCK_ATTRIBUTE      29u
#define NV_RS_KMS_CMD_GET_FRAMELOCK_ATTRIBUTE      30u
#define NV_RS_KMS_CMD_GET_FRAMELOCK_ATTRIBUTE_VALID_VALUES 31u
#define NV_RS_KMS_CMD_GET_NEXT_EVENT               32u
#define NV_RS_KMS_CMD_DECLARE_EVENT_INTEREST       33u
#define NV_RS_KMS_CMD_CLEAR_UNICAST_EVENT          34u
#define NV_RS_KMS_CMD_GET_3DVISION_DONGLE_PARAM_BYTES 35u
#define NV_RS_KMS_CMD_SET_3DVISION_AEGIS_PARAMS    36u
#define NV_RS_KMS_CMD_SET_LAYER_POSITION           37u
#define NV_RS_KMS_CMD_GRAB_OWNERSHIP               38u
#define NV_RS_KMS_CMD_RELEASE_OWNERSHIP            39u
#define NV_RS_KMS_CMD_GRANT_PERMISSIONS            40u
#define NV_RS_KMS_CMD_ACQUIRE_PERMISSIONS          41u
#define NV_RS_KMS_CMD_REVOKE_PERMISSIONS           42u
#define NV_RS_KMS_CMD_QUERY_DPY_CRC32              43u
#define NV_RS_KMS_CMD_REGISTER_DEFERRED_REQUEST_FIFO 44u
#define NV_RS_KMS_CMD_UNREGISTER_DEFERRED_REQUEST_FIFO 45u
#define NV_RS_KMS_CMD_ALLOC_SWAP_GROUP             46u
#define NV_RS_KMS_CMD_FREE_SWAP_GROUP              47u
#define NV_RS_KMS_CMD_JOIN_SWAP_GROUP              48u
#define NV_RS_KMS_CMD_LEAVE_SWAP_GROUP             49u
#define NV_RS_KMS_CMD_SET_SWAP_GROUP_CLIP_LIST     50u
#define NV_RS_KMS_CMD_GRANT_SWAP_GROUP             51u
#define NV_RS_KMS_CMD_ACQUIRE_SWAP_GROUP           52u
#define NV_RS_KMS_CMD_RELEASE_SWAP_GROUP           53u
#define NV_RS_KMS_CMD_SWITCH_MUX                   54u
#define NV_RS_KMS_CMD_GET_MUX_STATE                55u
#define NV_RS_KMS_CMD_EXPORT_VRR_SEMAPHORE_SURFACE 56u
#define NV_RS_KMS_CMD_ENABLE_VBLANK_SYNC_OBJECT    57u
#define NV_RS_KMS_CMD_DISABLE_VBLANK_SYNC_OBJECT   58u
#define NV_RS_KMS_CMD_NOTIFY_VBLANK                59u
#define NV_RS_KMS_CMD_SET_FLIPLOCK_GROUP           60u
#define NV_RS_KMS_CMD_ENABLE_VBLANK_SEM_CONTROL    61u
#define NV_RS_KMS_CMD_DISABLE_VBLANK_SEM_CONTROL   62u
#define NV_RS_KMS_CMD_ACCEL_VBLANK_SEM_CONTROLS    63u
#define NV_RS_KMS_CMD_VRR_SIGNAL_SEMAPHORE         64u
#define NV_RS_KMS_CMD_FRAMEBUFFER_CONSOLE_DISABLED 65u
#define NV_RS_KMS_CMD_MAX                          66u
#define NV_RS_KMS_VERSION_LEN                      32u
#define NV_RS_KMS_ALLOC_DEVICE_REPLY_OFFSET        624u
#define NV_RS_KMS_ALLOC_DEVICE_STATUS_SUCCESS      0u
/* The NVKMS interface a client speaks, by the first release that has it. 615.71.09 renumbered the commands and changed
 * layouts; 620.73.04 kept those numbers, dropped subDeviceMask and the dispHandle of events, and finds a display
 * without its dispHandle. 620.85.02 and 621.73.03 are identical to it. */
#define NV_RS_KMS_CLIENT_580                       0u
#define NV_RS_KMS_CLIENT_615                       1u
#define NV_RS_KMS_CLIENT_620                       2u
#define NV_RS_KMS_MAX_DEVICES_PER_FILE             16u
#define NV_RS_KMS_MAX_RM_DEVICES                   32u
#define NV_RS_KMS_MAX_SWAP_GROUPS_PER_FILE         16u
#define NV_RS_KMS_MAX_SURFACE_BACKINGS_PER_FILE    64u
#define NV_RS_KMS_REGISTER_SURFACE_SIZE            152u
#define NV_RS_KMS_REGISTER_SURFACE_REPLY_OFFSET    144u
#define NV_RS_KMS_UNREGISTER_SURFACE_SIZE          16u
#define NV_RS_KMS_GRANT_SURFACE_SIZE               16u
#define NV_RS_KMS_ACQUIRE_SURFACE_SIZE             12u
#define NV_RS_KMS_RELEASE_SURFACE_SIZE             12u
#define NV_RS_FD_ROLE_FRESH                        0
#define NV_RS_FD_ROLE_CLIENT                       1
#define NV_RS_FD_ROLE_GRANT                        2
#define NV_RS_FD_ROLE_GRANT_PERM                   3
#define NV_RS_FD_ROLE_GRANT_SG                     4
#define NV_RS_FD_ROLE_UNICAST_EVENT                5
#define NV_RS_FD_ROLE_RESERVING                    6
#define NV_RS_KMS_EVENT_QUEUE_CAP                  16u
#define NV_RS_KMS_GET_NEXT_EVENT_SIZE              48u
#define NV_RS_KMS_GET_NEXT_EVENT_REPLY_OFFSET      8u
#define NV_RS_KMS_GET_NEXT_EVENT_REPLY_SIZE        40u
#define NV_RS_KMS_SIMPLE_8B_SIZE                   8u
#define NV_RS_KMS_ALLOC_SWAP_GROUP_REPLY_OFFSET    36u
#define NV_RS_KMS_FREE_SWAP_GROUP_SIZE             12u
#define NV_RS_KMS_FREE_SWAP_GROUP_REPLY_OFFSET     8u

/*
 * Exact 580.178.04 sizeof(struct NvKms*Params) table lives in Rust
 * (nv_rs_core::nvkms::NVKMS_PARAM_SIZES_580) and is queried via
 * nv_rs_nvkms_param_size_580().
 */

struct nv_rs_kms_alloc_device_req_head {
	char version_string[NV_RS_KMS_VERSION_LEN];
	u32 rm_device_id;
	u32 mig_device;
};

struct nv_rs_kms_alloc_device_reply_head {
	u32 status;
	u32 device_handle;
	u32 subdevice_mask;
	u32 num_heads;
	u32 num_disps;
	u32 disp_handles[8];
};

struct nv_rs_kms_free_device_req {
	u32 device_handle;
};

struct nv_rs_kms_device_slot {
	bool in_use;
	bool has_ownership;
	bool conns_valid;
	u32 handle;
	u32 rm_device_id;
	u32 gpu_id;
	u32 mig_device;
	u32 num_disps;
	u32 num_heads;
	u32 num_conns;
	/* Set once ALLOC_DEVICE's reply has reached the client. Until then no event names the handle: each
	 * change waits here, in order and as many as f->events takes. An unplug's mask is empty. */
	bool handle_returned;
	u32 num_early;
	u32 early_dpy_mask[NV_RS_KMS_EVENT_QUEUE_CAP - 1u];
	struct nv_rs_kms_device *kms_dev;
	struct nv_rs_kms_connector_info conns[NV_RS_KMS_MAX_CONNECTORS];
};

/* One worker notification can cover several displays. Keep it in one slot until the last ID is read. */
struct nv_rs_kms_dpy_change {
	u32 device_handle;
	u32 dpy_mask;
};

/* struct NvKmsEvent of 580 and 615 (32 bytes): its union starts at +8. */
struct nv_rs_kms_event_item {
	u32 type;
	u32 reserved0;
	u32 device_handle;
	u32 disp_handle; /* absent since 620: nv_rs_modeset_get_next_event */
	u32 dpy_id;
	u32 reserved1[3];
};

struct nv_rs_kms_surface_backing {
	struct dma_buf *dmabuf;
	struct file *rm_filp;
	u64 size;	/* plane 0 rmObjectSizeInBytes */
};

struct nv_rs_modeset_file {
	struct list_head open_link;
	struct mutex lock;
	wait_queue_head_t event_wq;
	atomic_t fd_role;
	u32 grant_gpu_id;
	u32 next_handle;
	/* NV_RS_KMS_CLIENT_*, from the version string of the client; fixed by its first successful
	 * ALLOC_DEVICE and kept until fd close, even after the last FREE_DEVICE. abi_committed is set
	 * only after that first allocation's reply has been copied out; until then the
	 * allocations still copying theirs (abi_replies) hold the ABI. */
	u32 abi;
	bool abi_committed;
	u32 abi_replies;
	u32 event_interest_mask;
	bool unicast_event_pending;
	u32 ev_head;
	u32 ev_tail;
	struct nv_rs_kms_dpy_change events[NV_RS_KMS_EVENT_QUEUE_CAP];
	struct nv_rs_kms_device_slot devices[NV_RS_KMS_MAX_DEVICES_PER_FILE];
	struct list_head vblank_sems;	/* nv_rs_kms_vblank_sem.file_link */
};

static u32 nv_rs_kms_client_abi(const char *version)
{
	if (strncmp(version, "615.", 4) == 0)
		return NV_RS_KMS_CLIENT_615;
	if (strncmp(version, "620.", 4) == 0 || strncmp(version, "621.", 4) == 0)
		return NV_RS_KMS_CLIENT_620;
	return NV_RS_KMS_CLIENT_580;
}

static bool nv_rs_kms_client_since_615(const struct nv_rs_modeset_file *f)
{
	return READ_ONCE(f->abi) != NV_RS_KMS_CLIENT_580;
}

/* Stock 620 finds a display by deviceHandle and dpyId alone (GetPerOpenDpy) and ignores the dispHandle that its
 * requests still carry. A device here has the one disp 1. */
static u32 nv_rs_kms_client_disp(const struct nv_rs_modeset_file *f, u32 disp_handle)
{
	return READ_ONCE(f->abi) == NV_RS_KMS_CLIENT_620 ? 1u : disp_handle;
}

/* The bytes of NvKmsPermissions after its type. 580 has a layer mask byte or a dpy list word per head for each of
 * 8 disps; 615 dropped the disps, so its bytes are those of 580's disp 0, the one disp a device has here. */
#define NV_RS_KMS_PERM_BYTES_580                   128u
static u32 nv_rs_kms_client_perm_bytes(const struct nv_rs_modeset_file *f)
{
	return nv_rs_kms_client_since_615(f) ? 16u : NV_RS_KMS_PERM_BYTES_580;
}

/* Turns the display and attribute of a dpy attribute request into those the 580 tables know. */
static void nv_rs_kms_client_dpy_attr(const struct nv_rs_modeset_file *f, u32 *disp_handle, u32 *attr)
{
	*disp_handle = nv_rs_kms_client_disp(f, *disp_handle);
	if (nv_rs_kms_client_since_615(f))
		*attr = nv_rs_nvkms_dpy_attr_from_615(*attr);
}

static DEFINE_SPINLOCK(nv_rs_modeset_files_lock);
/* Held, outside nv_rs_modeset_files_lock, wherever a file joins or leaves nv_rs_modeset_open_files, so a GPU's removal
 * can walk the files and take each one's lock (nv_rs_modeset_revoke_gpu_devices).
 * Lock order: nv_rs_modeset_files_mutex -> nv_rs_modeset_owner_lock -> f->lock -> nv_rs_kms_lock. */
static DEFINE_MUTEX(nv_rs_modeset_files_mutex);
static LIST_HEAD(nv_rs_modeset_open_files);

/* Producers hold nv_rs_modeset_files_lock. The bounded ring drops a whole mask when full
 * (stock divergence SD-3438). Pair the head load with the reader releasing its slot. */
static void nv_rs_modeset_queue_dpy_changed(struct nv_rs_modeset_file *f, u32 device_handle, u32 dpy_mask)
{
	u32 tail = f->ev_tail;
	u32 next_tail = (tail + 1u) % NV_RS_KMS_EVENT_QUEUE_CAP;
	struct nv_rs_kms_dpy_change *change = &f->events[tail];

	if (next_tail == smp_load_acquire(&f->ev_head))
		return;
	change->device_handle = device_handle;
	change->dpy_mask = dpy_mask;
	smp_store_release(&f->ev_tail, next_tail);
	wake_up_interruptible(&f->event_wq);
}

static void nv_rs_modeset_broadcast_hotplug_event(u32 gpu_id, u32 dpy_mask)
{
	struct nv_rs_modeset_file *f;
	unsigned long flags;

	spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
	list_for_each_entry(f, &nv_rs_modeset_open_files, open_link) {
		u32 i;

		if (!(f->event_interest_mask & (1u << 0)))
			continue;
		for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
			struct nv_rs_kms_device_slot *slot = &f->devices[i];

			if (!slot->in_use || slot->gpu_id == 0U || slot->gpu_id != gpu_id)
				continue;
			if (slot->handle_returned)
				nv_rs_modeset_queue_dpy_changed(f, slot->handle, dpy_mask);
			else if (slot->num_early < ARRAY_SIZE(slot->early_dpy_mask))
				slot->early_dpy_mask[slot->num_early++] = dpy_mask;
		}
	}
	spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
}

static const struct file_operations nv_rs_modeset_fops;

static void nv_rs_modeset_drain_reaped_backings_locked(void)
{
	u64 tok;

	while ((tok = nv_rs_nvkms_surface_pop_reaped_backing()) != 0) {
		struct nv_rs_kms_surface_backing *b =
			(struct nv_rs_kms_surface_backing *)(uintptr_t)tok;

		if (b->dmabuf)
			dma_buf_put(b->dmabuf);
		if (b->rm_filp)
			fput(b->rm_filp);
		kfree(b);
	}
}

static int kms_vblank_sem_revoke_bar1(struct nv_rs_kms_bar1_revoker *rev,
				      unsigned long deadline, bool permanent)
{
	struct nv_rs_kms_vblank_sem *s =
		container_of(rev, struct nv_rs_kms_vblank_sem, bar1_revoker);

	if (!permanent)
		return 0;
	if (!time_after(deadline, jiffies) ||
	    !kms_mutex_lock_until(&nv_rs_kms_lock, deadline))
		return -EBUSY;
	s->data = NULL;
	mutex_unlock(&nv_rs_kms_lock);
	return 0;
}

static void kms_vblank_sem_detach_bar1_revoker(struct nv_rs_kms_vblank_sem *s)
{
	if (!s->bar1_revoker_attached || !s->mem)
		return;
	mutex_lock(&s->mem->bar1_revoke_lock);
	list_del_init(&s->bar1_revoker.link);
	s->bar1_revoker_attached = false;
	mutex_unlock(&s->mem->bar1_revoke_lock);
}

/* Stock nvEvoDisableVblankSemControl; caller holds f->lock. A control is on the device list
 * from its publication until here, also after a BAR1 revocation cleared s->data; a handle an
 * ENABLE has only reserved is not. */
static void kms_vblank_sem_free(struct nv_rs_kms_vblank_sem *s)
{
	struct nv_rs_kms_device *dev = s->kms_dev;
	u32 h;

	mutex_lock(&nv_rs_kms_lock);
	if (!list_empty(&s->dev_link)) {
		/* accelerate pending releases before disabling; no-op once the mapping is revoked */
		for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++)
			kms_vblank_sem_write(s, h, kms_head_vblank_count(&dev->heads[h]), true);
		list_del_init(&s->dev_link);
		atomic_dec(&dev->vblank_sem_count);
	}
	mutex_unlock(&nv_rs_kms_lock);
	list_del(&s->file_link);
	kms_vblank_sem_detach_bar1_revoker(s);
	kms_free_memory(dev, s->mem);
	kfree(s);
}

/* Stock FreeDeviceAndDisps implicit disable; caller holds owner_lock and f->lock. */
static void kms_vblank_sem_release_locked(struct nv_rs_modeset_file *f, u32 device_handle,
					  bool all_for_file)
{
	struct nv_rs_kms_vblank_sem *s, *tmp;

	list_for_each_entry_safe(s, tmp, &f->vblank_sems, file_link) {
		if (all_for_file || s->device_handle == device_handle)
			kms_vblank_sem_free(s);
	}
}

static void nv_rs_modeset_release_owner_locked(struct nv_rs_modeset_file *f,
					       u32 device_handle,
					       bool all_for_file)
{
	u64 file_id = (u64)(uintptr_t)f;

	kms_vblank_sem_release_locked(f, device_handle, all_for_file);
	if (all_for_file) {
		nv_rs_nvkms_ownership_release_file(file_id);
		nv_rs_nvkms_surface_release_file(file_id);
		nv_rs_nvkms_state_rel_file(file_id);
	} else {
		nv_rs_nvkms_ownership_release_device(file_id, device_handle);
		nv_rs_nvkms_surface_release_device(file_id, device_handle);
		nv_rs_nvkms_state_rel_dev(file_id, device_handle);
	}
	nv_rs_modeset_drain_reaped_backings_locked();
}

static bool nv_rs_modeset_is_owner_locked(const struct nv_rs_modeset_file *f,
					  const struct nv_rs_kms_device_slot *dev)
{
	if (!dev)
		return false;
	return nv_rs_nvkms_ownership_is_owner(dev->rm_device_id,
					      (u64)(uintptr_t)f,
					      dev->handle) != 0;
}

static int nv_rs_modeset_open(struct inode *inode, struct file *file)
{
	struct nv_rs_modeset_file *f;

	(void)inode;
	f = kzalloc(sizeof(*f), GFP_KERNEL);
	if (!f)
		return -ENOMEM;
	mutex_init(&f->lock);
	INIT_LIST_HEAD(&f->vblank_sems);
	init_waitqueue_head(&f->event_wq);
	f->next_handle = 1;
	{
		unsigned long flags;

		mutex_lock(&nv_rs_modeset_files_mutex);
		spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
		list_add_tail(&f->open_link, &nv_rs_modeset_open_files);
		spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
		mutex_unlock(&nv_rs_modeset_files_mutex);
	}
	file->private_data = f;
	return 0;
}

static int nv_rs_modeset_release(struct inode *inode, struct file *file)
{
	struct nv_rs_modeset_file *f = file->private_data;
	struct nv_rs_kms_device *to_close[NV_RS_KMS_MAX_DEVICES_PER_FILE];
	u32 n_close = 0;
	u32 i;

	(void)inode;
	if (f) {
		{
			unsigned long flags;

			mutex_lock(&nv_rs_modeset_files_mutex);
			spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
			list_del_init(&f->open_link);
			spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
			mutex_unlock(&nv_rs_modeset_files_mutex);
		}
		mutex_lock(&nv_rs_modeset_owner_lock);
		mutex_lock(&f->lock);
		for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
			if (f->devices[i].in_use && f->devices[i].kms_dev) {
				to_close[n_close++] = f->devices[i].kms_dev;
				f->devices[i].kms_dev = NULL;
			}
			f->devices[i].in_use = false;
			f->devices[i].gpu_id = 0;
		}
		nv_rs_modeset_release_owner_locked(f, 0, true);
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);

		for (i = 0; i < n_close; i++) {
			kms_cancel_vblank_waiters(to_close[i], f, 0, false);
			kms_close_device(to_close[i]);
		}
	}
	file->private_data = NULL;
	kfree(f);
	return 0;
}

/*
 * Frees, as FREE_DEVICE would, the next device of any modeset file that holds a KMS device of `gpu_id`, and returns
 * the reference it held (the caller closes it with no lock held), or NULL when none is left. The slot's handle is
 * gone afterwards, so the file's later requests on it fail as on any unknown handle.
 */
static struct nv_rs_kms_device *nv_rs_modeset_revoke_one_locked(u32 gpu_id, struct nv_rs_modeset_file **out_f,
								  u32 *out_handle)
{
	struct nv_rs_modeset_file *f;
	u32 i;

	lockdep_assert_held(&nv_rs_modeset_files_mutex);
	list_for_each_entry(f, &nv_rs_modeset_open_files, open_link) {
		mutex_lock(&nv_rs_modeset_owner_lock);
		mutex_lock(&f->lock);
		for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
			struct nv_rs_kms_device_slot *slot = &f->devices[i];
			struct nv_rs_kms_device *dev = slot->kms_dev;
			u32 handle = slot->handle;
			unsigned long flags;

			if (!slot->in_use || !dev || dev->gpu_id != gpu_id)
				continue;
			spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
			slot->kms_dev = NULL;
			slot->in_use = false;
			slot->gpu_id = 0;
			slot->has_ownership = false;
			slot->conns_valid = false;
			slot->handle = 0;
			slot->rm_device_id = 0;
			slot->mig_device = 0;
			slot->num_disps = 0;
			slot->num_heads = 0;
			slot->num_conns = 0;
			spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
			nv_rs_modeset_release_owner_locked(f, handle, false);
			mutex_unlock(&f->lock);
			mutex_unlock(&nv_rs_modeset_owner_lock);
			*out_f = f;
			*out_handle = handle;
			return dev;
		}
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
	}
	return NULL;
}

static void nv_rs_modeset_revoke_gpu_devices(u32 gpu_id)
{
	struct nv_rs_kms_device *dev;
	struct nv_rs_modeset_file *f;
	u32 handle;

	for (;;) {
		mutex_lock(&nv_rs_modeset_files_mutex);
		dev = nv_rs_modeset_revoke_one_locked(gpu_id, &f, &handle);
		mutex_unlock(&nv_rs_modeset_files_mutex);
		if (!dev)
			break;
		pr_info("nvidia_rs_modeset: gpu_id=0x%x removed: freeing device handle %u of an open modeset file\n",
			gpu_id, handle);
		/* `f` only names the waiters to drop; it is not dereferenced, and may be released by now */
		kms_cancel_vblank_waiters(dev, f, handle, false);
		kms_close_device(dev);
	}
}

static void nv_rs_modeset_signal_unicast_file(struct file *ev_filp)
{
	struct nv_rs_modeset_file *ev_f;

	if (!ev_filp || !ev_filp->private_data)
		return;
	ev_f = ev_filp->private_data;
	mutex_lock(&ev_f->lock);
	ev_f->unicast_event_pending = true;
	wake_up_interruptible(&ev_f->event_wq);
	mutex_unlock(&ev_f->lock);
}

/* Settles the role of a grant fd reserved for a grant on `gpu_id` that ended with `rc`. */
static void kms_settle_grant_fd(struct nv_rs_modeset_file *grant_f, u32 gpu_id, int rc)
{
	grant_f->grant_gpu_id = rc == 0 ? gpu_id : 0U;
	atomic_set(&grant_f->fd_role, rc == 0 ? NV_RS_FD_ROLE_GRANT_PERM : NV_RS_FD_ROLE_FRESH);
}

static int kms_publish_perm_grant_fd(s32 fd, u64 owner_id, u32 owner_dev_handle,
				     u32 rm_dev_id, u32 gpu_id, u32 perm_type,
				     const u8 *payload)
{
	struct file *filp;
	struct nv_rs_modeset_file *grant_f;
	int rc;

	if (fd < 0 || !payload)
		return -EINVAL;
	filp = fget(fd);
	if (!filp)
		return -EBADF;
	if (filp->f_op != &nv_rs_modeset_fops || !filp->private_data) {
		fput(filp);
		return -EINVAL;
	}
	grant_f = filp->private_data;
	if (atomic_cmpxchg(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH,
			   NV_RS_FD_ROLE_RESERVING) != NV_RS_FD_ROLE_FRESH) {
		fput(filp);
		return -EINVAL;
	}
	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_perm_grant(owner_id, owner_dev_handle, rm_dev_id,
				    (u64)(uintptr_t)grant_f, perm_type, payload, 0u);
	kms_settle_grant_fd(grant_f, gpu_id, rc);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	fput(filp);
	return rc;
}

/* An ALLOC_DEVICE could not deliver its reply. The last such call drops the ABI, unless an
 * allocation succeeded before or another one, which may yet succeed, is copying its reply. */
static void kms_alloc_reply_failed_locked(struct nv_rs_modeset_file *f)
{
	if (--f->abi_replies == 0 && !f->abi_committed)
		WRITE_ONCE(f->abi, NV_RS_KMS_CLIENT_580);
}

static long nv_rs_modeset_alloc_device(struct nv_rs_modeset_file *f,
				       const struct nv_rs_kms_ioctl_params *p)
{
	struct nv_rs_kms_alloc_device_req_head req;
	struct nv_rs_kms_alloc_device_reply_head head;
	struct nv_rs_kms_device_slot *slot = NULL;
	struct nv_rs_kms_device *kms_dev = NULL;
	struct nv_rs_kms_connector_info *conns = NULL;
	u32 num_conns = 0;
	bool conns_valid = false;
	u32 num_heads = 0;
	u32 num_disps = 0;
	u32 abi;
	bool mixed_abi;
	bool gpu_conflict = false;
	u32 new_gpu_id;
	size_t reply_len;
	u8 *zeros;
	u32 i;
	u32 handle = 0;

	if (!p->address || p->size < NV_RS_KMS_ALLOC_DEVICE_REPLY_OFFSET + sizeof(head))
		return -EINVAL;
	if (p->size > 65536u || p->address > U64_MAX - p->size)
		return -EINVAL;
	if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	{
		int rc = nv_rs_nvkms_validate_alloc_device(p->address, p->size,
							   req.rm_device_id, req.mig_device);
		if (rc)
			return rc;
	}

	conns = kcalloc(NV_RS_KMS_MAX_CONNECTORS, sizeof(*conns), GFP_KERNEL);
	if (!conns)
		return -ENOMEM;

	{
		int open_rc = kms_open_for_rm_device(req.rm_device_id, &kms_dev);

		if (open_rc != 0) {
			kfree(conns);
			return open_rc;
		}
	}
	if (kms_dev) {
		if (kms_query_connectors(kms_dev, conns, NV_RS_KMS_MAX_CONNECTORS,
					 &num_conns) == 0)
			conns_valid = true;
		if (kms_dev->caps.display_present || num_conns > 0) {
			num_heads = kms_dev->num_heads ? kms_dev->num_heads : 1u;
			if (num_heads > NV_RS_KMS_MAX_HEADS)
				num_heads = NV_RS_KMS_MAX_HEADS;
			num_disps = 1u;
		}
	}

	abi = nv_rs_kms_client_abi(req.version_string);
	new_gpu_id = kms_dev ? kms_dev->gpu_id : 0U;
	mutex_lock(&f->lock);
	for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
		if (!f->devices[i].in_use) {
			if (!slot)
				slot = &f->devices[i];
			continue;
		}
		if (f->devices[i].rm_device_id == req.rm_device_id &&
		    f->devices[i].gpu_id != new_gpu_id) {
			gpu_conflict = true;
			break;
		}
	}
	mixed_abi = (f->abi_committed || f->abi_replies) && f->abi != abi;
	if (!slot || mixed_abi || gpu_conflict) {
		mutex_unlock(&f->lock);
		kfree(conns);
		if (kms_dev)
			kms_close_device(kms_dev);
		return (mixed_abi || gpu_conflict) ? -EINVAL : -ENOSPC;
	}
	/* The GPU's removal may have begun since the open: it marks the GPU before it walks the files under their
	 * locks, so either it finds this slot below or this sees the mark and does not publish the device. */
	if (kms_dev && kms_dev->gpu_id != 0) {
		bool removing;

		mutex_lock(&nv_rs_kms_lock);
		removing = kms_dev_removing_locked(kms_dev);
		mutex_unlock(&nv_rs_kms_lock);
		if (removing) {
			mutex_unlock(&f->lock);
			kfree(conns);
			kms_close_device(kms_dev);
			return -ENODEV;
		}
	}
	WRITE_ONCE(f->abi, abi);
	f->abi_replies++;
	handle = f->next_handle++;
	if (handle == 0)
		handle = f->next_handle++;
	{
		unsigned long flags;

		spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
		slot->has_ownership = false;
		slot->conns_valid = conns_valid;
		slot->handle = handle;
		slot->rm_device_id = req.rm_device_id;
		slot->gpu_id = kms_dev ? kms_dev->gpu_id : 0U;
		slot->mig_device = req.mig_device;
		slot->num_disps = num_disps;
		slot->num_heads = num_heads;
		slot->num_conns = num_conns;
		slot->handle_returned = false;
		slot->num_early = 0;
		slot->kms_dev = kms_dev;
		if (num_conns > 0)
			memcpy(slot->conns, conns, num_conns * sizeof(*conns));
		slot->in_use = true;
		spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
	}
	mutex_unlock(&f->lock);
	kfree(conns);

	memset(&head, 0, sizeof(head));
	head.status = NV_RS_KMS_ALLOC_DEVICE_STATUS_SUCCESS;
	head.device_handle = handle;
	head.subdevice_mask = 1u;
	head.num_heads = num_heads;
	head.num_disps = num_disps;
	if (num_disps > 0)
		head.disp_handles[0] = 1u;
	if (abi == NV_RS_KMS_CLIENT_620) {
		/* 620 dropped subDeviceMask: the fields after it move up 4 bytes. */
		u32 *w = (u32 *)&head;
		u32 k;

		for (k = 2; k < sizeof(head) / sizeof(u32) - 1; k++)
			w[k] = w[k + 1];
		w[k] = 0;
	}

	reply_len = p->size - NV_RS_KMS_ALLOC_DEVICE_REPLY_OFFSET;
	zeros = kzalloc(reply_len, GFP_KERNEL);
	if (!zeros) {
		struct nv_rs_kms_device *drop_dev = NULL;

		mutex_lock(&nv_rs_modeset_owner_lock);
		mutex_lock(&f->lock);
		if (slot->in_use && slot->handle == handle) {
			unsigned long flags;

			spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
			drop_dev = slot->kms_dev;
			slot->kms_dev = NULL;
			slot->in_use = false;
			slot->has_ownership = false;
			slot->conns_valid = false;
			slot->handle = 0;
			slot->rm_device_id = 0;
			slot->gpu_id = 0;
			spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
			nv_rs_modeset_release_owner_locked(f, handle, false);
		}
		kms_alloc_reply_failed_locked(f);
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		if (drop_dev)
			kms_close_device(drop_dev);
		return -ENOMEM;
	}
	memcpy(zeros, &head, sizeof(head));
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + NV_RS_KMS_ALLOC_DEVICE_REPLY_OFFSET,
			 zeros, reply_len)) {
		struct nv_rs_kms_device *drop_dev = NULL;

		kfree(zeros);
		mutex_lock(&nv_rs_modeset_owner_lock);
		mutex_lock(&f->lock);
		if (slot->in_use && slot->handle == handle) {
			unsigned long flags;

			spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
			drop_dev = slot->kms_dev;
			slot->kms_dev = NULL;
			slot->in_use = false;
			slot->has_ownership = false;
			slot->conns_valid = false;
			slot->handle = 0;
			slot->rm_device_id = 0;
			slot->gpu_id = 0;
			spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
			nv_rs_modeset_release_owner_locked(f, handle, false);
		}
		kms_alloc_reply_failed_locked(f);
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		if (drop_dev) {
			kms_cancel_vblank_waiters(drop_dev, f, handle, false);
			kms_close_device(drop_dev);
		}
		return -EFAULT;
	}
	kfree(zeros);
	mutex_lock(&f->lock);
	if (slot->in_use && slot->handle == handle) {
		unsigned long flags;

		spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
		slot->handle_returned = true;
		for (i = 0; i < slot->num_early; i++)
			nv_rs_modeset_queue_dpy_changed(f, handle, slot->early_dpy_mask[i]);
		spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
	}
	f->abi_replies--;
	f->abi_committed = true;
	mutex_unlock(&f->lock);
	return 0;
}

static long nv_rs_modeset_free_device(struct nv_rs_modeset_file *f,
				      const struct nv_rs_kms_ioctl_params *p)
{
	struct nv_rs_kms_free_device_req req;
	struct nv_rs_kms_device *drop_dev = NULL;
	u32 i;
	bool found = false;

	if (!p->address || p->size < sizeof(req))
		return -EINVAL;
	if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	{
		int rc = nv_rs_nvkms_validate_free_device(p->address, p->size, req.device_handle);
		if (rc)
			return rc;
	}

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
		if (f->devices[i].in_use && f->devices[i].handle == req.device_handle) {
			unsigned long flags;

			spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
			drop_dev = f->devices[i].kms_dev;
			f->devices[i].kms_dev = NULL;
			f->devices[i].in_use = false;
			f->devices[i].gpu_id = 0;
			f->devices[i].has_ownership = false;
			f->devices[i].conns_valid = false;
			f->devices[i].handle = 0;
			f->devices[i].rm_device_id = 0;
			f->devices[i].gpu_id = 0;
			f->devices[i].mig_device = 0;
			f->devices[i].num_disps = 0;
			f->devices[i].num_heads = 0;
			f->devices[i].num_conns = 0;
			spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
			nv_rs_modeset_release_owner_locked(f, req.device_handle, false);
			found = true;
			break;
		}
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (drop_dev) {
		kms_cancel_vblank_waiters(drop_dev, f, req.device_handle, false);
		kms_close_device(drop_dev);
	}
	return found ? 0 : -EINVAL;
}

static struct nv_rs_kms_device_slot *
nv_rs_modeset_find_device_locked(struct nv_rs_modeset_file *f, u32 handle)
{
	u32 i;

	if (handle == 0)
		return NULL;
	for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
		if (f->devices[i].in_use && f->devices[i].handle == handle)
			return &f->devices[i];
	}
	return NULL;
}

static long nv_rs_modeset_register_surface(struct nv_rs_modeset_file *f,
					   const struct nv_rs_kms_ioctl_params *p)
{
	u8 *buf;
	u32 device_handle;
	u8 use_fd;
	s32 plane0_fd;
	u64 plane0_offset;
	u32 plane0_pitch;
	u64 plane0_size;
	u32 width;
	u32 height;
	u32 layout;
	u32 format;
	u32 rm_device_id = 0;
	u32 surface_handle = 0;
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_surface_backing *backing;
	struct dma_buf *dmabuf = NULL;
	struct file *rm_filp = NULL;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_REGISTER_SURFACE_SIZE)
		return -EINVAL;
	buf = kmalloc(NV_RS_KMS_REGISTER_SURFACE_SIZE, GFP_KERNEL);
	if (!buf)
		return -ENOMEM;
	if (copy_from_user(buf, (const void __user *)(uintptr_t)p->address,
			   NV_RS_KMS_REGISTER_SURFACE_SIZE)) {
		kfree(buf);
		return -EFAULT;
	}

	/* Exact 580.178.04 NvKmsRegisterSurfaceParams byte offsets (152 bytes). */
	memcpy(&device_handle, buf + 0, sizeof(device_handle));
	use_fd = buf[4];
	memcpy(&plane0_fd, buf + 16, sizeof(plane0_fd));
	memcpy(&plane0_offset, buf + 24, sizeof(plane0_offset));
	memcpy(&plane0_pitch, buf + 32, sizeof(plane0_pitch));
	memcpy(&plane0_size, buf + 40, sizeof(plane0_size));
	memcpy(&width, buf + 112, sizeof(width));
	memcpy(&height, buf + 116, sizeof(height));
	memcpy(&layout, buf + 120, sizeof(layout));
	memcpy(&format, buf + 124, sizeof(format));
	kfree(buf);

	if (!use_fd || plane0_fd < 0)
		return -EINVAL;

	dmabuf = dma_buf_get(plane0_fd);
	if (IS_ERR(dmabuf)) {
		struct file *cand = fget(plane0_fd);

		dmabuf = NULL;
		if (!cand)
			return -EBADF;
		if (!S_ISCHR(file_inode(cand)->i_mode) || imajor(file_inode(cand)) != 195) {
			fput(cand);
			return -EINVAL;
		}
		rm_filp = cand;
	} else if (plane0_size > dmabuf->size) {
		dma_buf_put(dmabuf);
		return -EINVAL;
	}

	backing = kzalloc(sizeof(*backing), GFP_KERNEL);
	if (!backing) {
		if (dmabuf)
			dma_buf_put(dmabuf);
		if (rm_filp)
			fput(rm_filp);
		return -ENOMEM;
	}
	backing->dmabuf = dmabuf;
	backing->rm_filp = rm_filp;
	backing->size = plane0_size;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		if (dmabuf)
			dma_buf_put(dmabuf);
		if (rm_filp)
			fput(rm_filp);
		kfree(backing);
		return -EINVAL;
	}
	rm_device_id = dev->rm_device_id;
	rc = nv_rs_nvkms_surface_register((u64)(uintptr_t)f, device_handle, rm_device_id,
					  use_fd, plane0_fd, plane0_offset, plane0_pitch,
					  plane0_size, width, height, layout, format,
					  (u64)(uintptr_t)backing, &surface_handle);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc) {
		if (dmabuf)
			dma_buf_put(dmabuf);
		if (rm_filp)
			fput(rm_filp);
		kfree(backing);
		return rc;
	}

	if (copy_to_user((u8 __user *)(uintptr_t)p->address +
			     NV_RS_KMS_REGISTER_SURFACE_REPLY_OFFSET,
			 &surface_handle, sizeof(surface_handle))) {
		mutex_lock(&nv_rs_modeset_owner_lock);
		nv_rs_nvkms_surface_unregister((u64)(uintptr_t)f, device_handle, surface_handle, 0);
		nv_rs_modeset_drain_reaped_backings_locked();
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EFAULT;
	}
	return 0;
}

static long nv_rs_modeset_unregister_surface(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	struct {
		u32 device_handle;
		u32 surface_handle;
		u8 skip_sync;
	} req;
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_UNREGISTER_SURFACE_SIZE)
		return -EINVAL;
	if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	if (!nv_rs_modeset_find_device_locked(f, req.device_handle)) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_surface_unregister((u64)(uintptr_t)f, req.device_handle,
					    req.surface_handle, req.skip_sync);
	if (rc == 0)
		nv_rs_modeset_drain_reaped_backings_locked();
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;

	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 12u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_grant_surface(struct nv_rs_modeset_file *f,
					const struct nv_rs_kms_ioctl_params *p)
{
	struct {
		u32 device_handle;
		u32 surface_handle;
		s32 fd;
	} req;
	u32 zero = 0;
	struct file *grant_filp;
	struct nv_rs_modeset_file *grant_f;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_GRANT_SURFACE_SIZE)
		return -EINVAL;
	if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	if (req.fd < 0)
		return -EBADF;

	grant_filp = fget(req.fd);
	if (!grant_filp)
		return -EBADF;
	if (grant_filp->f_op != &nv_rs_modeset_fops || !grant_filp->private_data) {
		fput(grant_filp);
		return -EINVAL;
	}
	grant_f = grant_filp->private_data;
	/* Stock nvkms-api.h:2689-2693: grant fd must be fresh (never used for ioctl or prior grant). */
	if (atomic_cmpxchg(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH, NV_RS_FD_ROLE_GRANT) !=
	    NV_RS_FD_ROLE_FRESH) {
		fput(grant_filp);
		return -EINVAL;
	}

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	if (!nv_rs_modeset_find_device_locked(f, req.device_handle)) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		atomic_set(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH);
		fput(grant_filp);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_surface_grant((u64)(uintptr_t)f, req.device_handle, req.surface_handle,
				       (u64)(uintptr_t)grant_f);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc) {
		atomic_set(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH);
		fput(grant_filp);
		return rc;
	}
	fput(grant_filp);

	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 12u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_acquire_surface(struct nv_rs_modeset_file *f,
					  const struct nv_rs_kms_ioctl_params *p)
{
	s32 grant_fd = -1;
	struct file *grant_filp;
	struct nv_rs_modeset_file *grant_f;
	u32 rm_device_id = 0;
	u32 reply[2] = { 0, 0 }; /* deviceHandle, surfaceHandle */
	u32 i;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_ACQUIRE_SURFACE_SIZE)
		return -EINVAL;
	if (copy_from_user(&grant_fd, (const void __user *)(uintptr_t)p->address, sizeof(grant_fd)))
		return -EFAULT;
	if (grant_fd < 0)
		return -EBADF;

	grant_filp = fget(grant_fd);
	if (!grant_filp)
		return -EBADF;
	if (grant_filp->f_op != &nv_rs_modeset_fops || !grant_filp->private_data) {
		fput(grant_filp);
		return -EINVAL;
	}
	grant_f = grant_filp->private_data;

	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_surface_grant_rm_device((u64)(uintptr_t)grant_f, &rm_device_id);
	if (rc) {
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(grant_filp);
		return rc;
	}

	mutex_lock(&f->lock);
	for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
		if (f->devices[i].in_use && f->devices[i].rm_device_id == rm_device_id) {
			reply[0] = f->devices[i].handle;
			break;
		}
	}
	if (reply[0] == 0) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(grant_filp);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_surface_acquire((u64)(uintptr_t)f, reply[0], rm_device_id,
					 (u64)(uintptr_t)grant_f, &reply[1]);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	fput(grant_filp);
	if (rc)
		return rc;

	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 4u, reply, sizeof(reply))) {
		mutex_lock(&nv_rs_modeset_owner_lock);
		nv_rs_nvkms_surface_release((u64)(uintptr_t)f, reply[0], reply[1]);
		nv_rs_modeset_drain_reaped_backings_locked();
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EFAULT;
	}
	return 0;
}

static long nv_rs_modeset_release_surface(struct nv_rs_modeset_file *f,
					  const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[2] = { 0, 0 }; /* deviceHandle, surfaceHandle */
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_RELEASE_SURFACE_SIZE)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	if (!nv_rs_modeset_find_device_locked(f, req[0])) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_surface_release((u64)(uintptr_t)f, req[0], req[1]);
	if (rc == 0)
		nv_rs_modeset_drain_reaped_backings_locked();
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;

	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 8u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

/* QUERY_DISP and both QUERY_CONNECTOR commands have a fixed-size request followed by a reply.
 * Stock 620 takes the first disp of the device and looks up connectors on that device, ignoring
 * the dispHandle word still present at +4. Translate only our copy, as for the dpy queries. */
static bool nv_rs_modeset_discovery_request(const struct nv_rs_modeset_file *f,
					    const struct nv_rs_kms_ioctl_params *p,
					    u32 *req, size_t req_size, size_t reply_size)
{
	if (!p->address || p->size != req_size + reply_size ||
	    copy_from_user(req, (const void __user *)(uintptr_t)p->address, req_size))
		return false;
	req[1] = nv_rs_kms_client_disp(f, req[1]);
	return true;
}

/* [D] nvKmsIoctl (580.178.04 .text+0x51f7 and 620.85.02 +0x88673) copies the zeroed reply
 * even after a failed lookup. Size and copy-in failures skip that step. nvkms_ioctl_common
 * maps FALSE to -EPERM in both cases. */
static long nv_rs_modeset_discovery_reply(const struct nv_rs_kms_ioctl_params *p,
					  const u8 *reply, size_t size, bool found)
{
	u8 __user *dst = (u8 __user *)(uintptr_t)p->address + (p->size - size);

	if (copy_to_user(dst, reply, size))
		return -EPERM;
	return found ? 0 : -EPERM;
}

static long nv_rs_modeset_query_disp(struct nv_rs_modeset_file *f,
				     const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[2] = { 0, 0 }; /* deviceHandle, dispHandle */
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_device *kms_dev = NULL;
	struct nv_rs_kms_connector_info *conns = NULL;
	u32 num_conns = 0;
	u32 num_disps = 0;
	bool exists = false;
	u8 reply[164] = { 0 };
	u32 valid_dpys = 0;
	u32 boot_dpys = 0;
	u32 i;
	int rc;

	if (!nv_rs_modeset_discovery_request(f, p, req, sizeof(req), sizeof(reply)))
		return -EPERM;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, req[0]);
	if (dev) {
		num_disps = dev->num_disps;
		kms_dev = kms_dev_get(dev->kms_dev);
		/* Removal can refuse the reference before it revokes the file slot. */
		exists = kms_dev != NULL;
	}
	mutex_unlock(&f->lock);

	rc = nv_rs_nvkms_validate_query_disp(p->address, p->size, exists ? 1 : 0, req[1],
					     num_disps);
	if (rc) {
		if (kms_dev)
			kms_close_device(kms_dev);
		goto out;
	}

	conns = kcalloc(NV_RS_KMS_MAX_CONNECTORS, sizeof(*conns), GFP_KERNEL);
	if (!conns) {
		if (kms_dev)
			kms_close_device(kms_dev);
		return -ENOMEM;
	}

	if (kms_dev) {
		int qrc = kms_query_connectors(kms_dev, conns, NV_RS_KMS_MAX_CONNECTORS, &num_conns);

		boot_dpys = kms_dev->boot_display_mask;
		kms_close_device(kms_dev);
		kms_dev = NULL;
		mutex_lock(&f->lock);
		dev = nv_rs_modeset_find_device_locked(f, req[0]);
		if (dev) {
			if (qrc == 0) {
				dev->num_conns = num_conns;
				dev->conns_valid = true;
				if (num_conns > 0)
					memcpy(dev->conns, conns, num_conns * sizeof(*conns));
			} else if (dev->conns_valid) {
				/* Keep previously cached connectors (including a confirmed empty
				 * result) on transient RM probe failure. */
				num_conns = dev->num_conns;
				if (num_conns > 0)
					memcpy(conns, dev->conns, num_conns * sizeof(*conns));
				qrc = 0;
			}
		}
		mutex_unlock(&f->lock);
		if (qrc != 0) {
			kfree(conns);
			return qrc;
		}
	}

	if (num_conns > 16u)
		num_conns = 16u;
	for (i = 0; i < num_conns; i++) {
		u32 conn_h = i + 1u;

		valid_dpys |= conns[i].dpy_id;
		memcpy(reply + 0x14u + i * 4u, &conn_h, sizeof(conn_h));
	}
	kfree(conns);

	/* Exact 580 NvKmsQueryDispReply starting at +0x08 (164 bytes):
	 * +0x00 validDpys, +0x04 bootDpys, +0x08 muxDpys, +0x0c frameLockHandle,
	 * +0x10 numConnectors, +0x14 connectorHandles[16], +0x54 gpuString[80]. */
	memcpy(reply + 0x00u, &valid_dpys, 4);
	memcpy(reply + 0x04u, &boot_dpys, 4);
	memcpy(reply + 0x10u, &num_conns, 4);
	strscpy((char *)(reply + 0x54u), "NVIDIA Clean-Room KMS", 80);

out:
	return nv_rs_modeset_discovery_reply(p, reply, sizeof(reply), !rc);
}

static long nv_rs_modeset_query_framelock(const struct nv_rs_kms_ioctl_params *p)
{
	u32 fl_handle = 0;

	if (!p->address || p->size != 20u)
		return -EINVAL;
	if (copy_from_user(&fl_handle, (const void __user *)(uintptr_t)p->address, sizeof(fl_handle)))
		return -EFAULT;
	/* No Quadro Sync / framelock boards attached (numFrameLocks == 0). */
	return nv_rs_nvkms_validate_query_framelock(p->address, p->size, fl_handle, 0);
}

static long nv_rs_modeset_get_next_event(struct nv_rs_modeset_file *f,
					 const struct nv_rs_kms_ioctl_params *p)
{
	u8 reply[NV_RS_KMS_GET_NEXT_EVENT_REPLY_SIZE];
	struct nv_rs_kms_event_item ev = { 0 };
	bool has_ev = false;
	int rc = nv_rs_nvkms_validate_get_next_event(p->address, p->size);

	if (rc)
		return rc;

	memset(reply, 0, sizeof(reply));
	mutex_lock(&f->lock);
	if (f->ev_head != smp_load_acquire(&f->ev_tail)) {
		struct nv_rs_kms_dpy_change *change = &f->events[f->ev_head];

		/* DPY_CHANGED takes one NVDpyId. Return the lowest pending bit in the order of
		 * nvNextDpyIdInDpyIdListUnsorted. A zero mask still reports one unplug (SD-3438). */
		ev.device_handle = change->device_handle;
		ev.disp_handle = 1u;
		ev.dpy_id = change->dpy_mask & -change->dpy_mask;
		change->dpy_mask ^= ev.dpy_id;
		if (!change->dpy_mask)
			smp_store_release(&f->ev_head, (f->ev_head + 1u) % NV_RS_KMS_EVENT_QUEUE_CAP);
		has_ev = true;
	}
	mutex_unlock(&f->lock);

	if (has_ev) {
		if (READ_ONCE(f->abi) == NV_RS_KMS_CLIENT_620) { /* deviceHandle, dpyId */
			ev.disp_handle = ev.dpy_id;
			ev.dpy_id = 0;
		}
		reply[0] = 1u; /* +0x08 valid = TRUE */
		memcpy(reply + 8u, &ev, sizeof(ev)); /* +0x10 struct NvKmsEvent */
	}
	if (copy_to_user((u8 __user *)(uintptr_t)p->address +
			     NV_RS_KMS_GET_NEXT_EVENT_REPLY_OFFSET,
			 reply, sizeof(reply)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_declare_event_interest(struct nv_rs_modeset_file *f,
						 const struct nv_rs_kms_ioctl_params *p,
						 bool since_615)
{
	u32 mask = 0;
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_SIMPLE_8B_SIZE)
		return -EINVAL;
	if (copy_from_user(&mask, (const void __user *)(uintptr_t)p->address, sizeof(mask)))
		return -EFAULT;
	rc = nv_rs_nvkms_event_interest_ok(p->address, p->size, since_615, mask);
	if (rc)
		return rc;
	{
		unsigned long flags;

		spin_lock_irqsave(&nv_rs_modeset_files_lock, flags);
		f->event_interest_mask = mask;
		spin_unlock_irqrestore(&nv_rs_modeset_files_lock, flags);
	}
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 4u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_clear_unicast_event(const struct nv_rs_kms_ioctl_params *p)
{
	s32 event_fd = -1;
	u32 zero = 0;
	struct file *filp;
	struct nv_rs_modeset_file *ev_f;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_SIMPLE_8B_SIZE)
		return -EINVAL;
	if (copy_from_user(&event_fd, (const void __user *)(uintptr_t)p->address,
			   sizeof(event_fd)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_clear_unicast_event(p->address, p->size, event_fd);
	if (rc)
		return rc;
	filp = fget(event_fd);
	if (!filp)
		return -EBADF;
	if (filp->f_op != &nv_rs_modeset_fops || !filp->private_data) {
		fput(filp);
		return -EINVAL;
	}
	ev_f = filp->private_data;
	if (atomic_read(&ev_f->fd_role) != NV_RS_FD_ROLE_UNICAST_EVENT) {
		fput(filp);
		return -EINVAL;
	}
	mutex_lock(&ev_f->lock);
	ev_f->unicast_event_pending = false;
	mutex_unlock(&ev_f->lock);
	fput(filp);
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 4u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_fbcon_disabled(struct nv_rs_modeset_file *f,
					 const struct nv_rs_kms_ioctl_params *p)
{
	u32 device_handle = 0;
	bool exists;

	if (!p->address || p->size != NV_RS_KMS_SIMPLE_8B_SIZE)
		return -EINVAL;
	if (copy_from_user(&device_handle, (const void __user *)(uintptr_t)p->address,
			   sizeof(device_handle)))
		return -EFAULT;
	mutex_lock(&f->lock);
	exists = nv_rs_modeset_find_device_locked(f, device_handle) != NULL;
	mutex_unlock(&f->lock);
	return nv_rs_nvkms_validate_fbcon_disabled_userspace(p->address, p->size, exists ? 1 : 0);
}

static long nv_rs_modeset_ownership(struct nv_rs_modeset_file *f,
				    const struct nv_rs_kms_ioctl_params *p,
				    bool grab)
{
	u32 device_handle = 0;
	u32 zero = 0;
	struct nv_rs_kms_device_slot *dev;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_SIMPLE_8B_SIZE)
		return -EINVAL;
	if (copy_from_user(&device_handle, (const void __user *)(uintptr_t)p->address,
			   sizeof(device_handle)))
		return -EFAULT;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}

	if (grab) {
		rc = nv_rs_nvkms_ownership_grab(dev->rm_device_id, (u64)(uintptr_t)f, device_handle);
		if (rc == 0)
			dev->has_ownership = true;
	} else {
		rc = nv_rs_nvkms_ownership_release(dev->rm_device_id, (u64)(uintptr_t)f, device_handle);
		if (rc == 0) {
			/* Stock ownership release frees swap groups allocated on this device. */
			nv_rs_nvkms_state_rel_dev((u64)(uintptr_t)f, device_handle);
			dev->has_ownership = false;
		}
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;

	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 4u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_alloc_swap_group(struct nv_rs_modeset_file *f,
					   const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[9] = { 0 }; /* deviceHandle + headMask[8] (36 bytes) */
	const bool since_615 = nv_rs_kms_client_since_615(f);
	/* 615 has one headMask, for its one disp: deviceHandle, headMask, reply. */
	const u32 req_len = since_615 ? 8u : NV_RS_KMS_ALLOC_SWAP_GROUP_REPLY_OFFSET;
	u32 sg_handle = 0;
	struct nv_rs_kms_device_slot *dev;
	int rc;

	/* 580.178.04 NvKmsAllocSwapGroupParams: 40 bytes (deviceHandle + headMask[8] + reply). */
	if (!p->address || p->size != req_len + sizeof(sg_handle))
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, req_len))
		return -EFAULT;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, req[0]);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	if (dev->num_disps == 0) {
		rc = nv_rs_nvkms_validate_alloc_swap_group(p->address, p->size, since_615, &req[1]);
		if (rc) {
			mutex_unlock(&f->lock);
			mutex_unlock(&nv_rs_modeset_owner_lock);
			return rc;
		}
	}
	if (!nv_rs_modeset_is_owner_locked(f, dev)) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EPERM;
	}
	rc = nv_rs_nvkms_sg_alloc((u64)(uintptr_t)f, req[0], dev->rm_device_id,
				  &req[1], dev->num_disps, dev->num_heads, &sg_handle);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;

	if (copy_to_user((u8 __user *)(uintptr_t)p->address + req_len,
			 &sg_handle, sizeof(sg_handle))) {
		mutex_lock(&nv_rs_modeset_owner_lock);
		(void)nv_rs_nvkms_sg_free((u64)(uintptr_t)f, req[0], sg_handle);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EFAULT;
	}
	return 0;
}

static long nv_rs_modeset_free_swap_group(struct nv_rs_modeset_file *f,
					  const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[2] = { 0, 0 };
	u32 zero = 0;
	struct nv_rs_kms_device_slot *dev;
	int rc;

	if (!p->address || p->size != NV_RS_KMS_FREE_SWAP_GROUP_SIZE)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_free_swap_group(p->address, p->size, req[0], req[1]);
	if (rc)
		return rc;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, req[0]);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	if (!nv_rs_modeset_is_owner_locked(f, dev)) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EPERM;
	}
	rc = nv_rs_nvkms_sg_free((u64)(uintptr_t)f, req[0], req[1]);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address +
			     NV_RS_KMS_FREE_SWAP_GROUP_REPLY_OFFSET,
			 &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static bool nv_rs_modeset_get_device_info(struct nv_rs_modeset_file *f,
					  u32 device_handle,
					  u32 *out_rm_dev_id,
					  u32 *out_num_disps,
					  u32 *out_num_heads,
					  struct nv_rs_kms_device **out_kms_dev)
{
	struct nv_rs_kms_device_slot *dev;
	bool found = false;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	if (dev) {
		if (out_rm_dev_id)
			*out_rm_dev_id = dev->rm_device_id;
		if (out_num_disps)
			*out_num_disps = dev->num_disps;
		if (out_num_heads)
			*out_num_heads = dev->num_heads;
		found = true;
		if (out_kms_dev) {
			*out_kms_dev = kms_dev_get(dev->kms_dev);
			/* kms_dev_get refuses a device whose GPU's removal has begun, before the removal revokes this
			 * slot: the handle then reads as already revoked, not as a device without display hardware
			 * (a NULL kms_dev), which IDLE_BASE_CHANNEL would answer with an empty success reply. */
			if (dev->kms_dev && !*out_kms_dev)
				found = false;
		}
	}
	mutex_unlock(&f->lock);
	return found;
}

static bool nv_rs_modeset_find_conn_type(struct nv_rs_modeset_file *f,
					 u32 device_handle, u32 disp_handle,
					 u32 dpy_id, u32 *out_rm_dev_id,
					 u32 *out_conn_type)
{
	struct nv_rs_kms_device_slot *dev;
	bool found = false;
	u32 i;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	if (dev && disp_handle >= 1u && disp_handle <= dev->num_disps) {
		for (i = 0; i < dev->num_conns; i++) {
			if (dev->conns[i].dpy_id == dpy_id) {
				if (out_rm_dev_id)
					*out_rm_dev_id = dev->rm_device_id;
				if (out_conn_type)
					*out_conn_type = dev->conns[i].type;
				found = true;
				break;
			}
		}
	}
	mutex_unlock(&f->lock);
	return found;
}

static bool nv_rs_modeset_has_disp(struct nv_rs_modeset_file *f,
				   u32 device_handle, u32 disp_handle)
{
	struct nv_rs_kms_device_slot *dev;
	bool found = false;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	if (dev && disp_handle >= 1u && disp_handle <= dev->num_disps)
		found = true;
	mutex_unlock(&f->lock);
	return found;
}

static bool nv_rs_modeset_has_disp_head(struct nv_rs_modeset_file *f,
					u32 device_handle, u32 disp_handle, u32 head)
{
	struct nv_rs_kms_device_slot *dev;
	bool found = false;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	if (dev && disp_handle >= 1u && disp_handle <= dev->num_disps &&
	    head < dev->num_heads)
		found = true;
	mutex_unlock(&f->lock);
	return found;
}

/* Caller must hold f->lock. */
static struct nv_rs_kms_device_slot *nv_rs_modeset_find_disp_head_locked(
	struct nv_rs_modeset_file *f, u32 device_handle, u32 disp_handle, u32 head)
{
	struct nv_rs_kms_device_slot *dev;

	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	if (!dev || disp_handle < 1u || disp_handle > dev->num_disps ||
	    head >= dev->num_heads || head >= NV_RS_KMS_MAX_HEADS)
		return NULL;
	return dev;
}

/* Caller must hold nv_rs_modeset_owner_lock and f->lock in that order. */
static int nv_rs_modeset_authorize_disp_head_locked(struct nv_rs_modeset_file *f,
						    u32 device_handle, u32 disp_handle,
						    u32 head, bool allow_layer_perms,
						    struct nv_rs_kms_device **out_kms_dev)
{
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_device *kms_dev;
	bool authorized = false;
	bool removing = false;
	u32 head_dpy_mask = 0;

	dev = nv_rs_modeset_find_disp_head_locked(f, device_handle, disp_handle, head);
	if (!dev)
		return -EINVAL;
	kms_dev = dev->kms_dev;
	if (kms_dev) {
		mutex_lock(&nv_rs_kms_lock);
		removing = kms_dev_removing_locked(kms_dev);
		head_dpy_mask = kms_dev->heads[head].hw_dpy_id ?
				kms_dev->heads[head].hw_dpy_id :
				kms_dev->heads[head].dpy_id;
		mutex_unlock(&nv_rs_kms_lock);
	}
	if (nv_rs_modeset_is_owner_locked(f, dev)) {
		authorized = true;
	} else if (allow_layer_perms) {
		if (nv_rs_nvkms_perm_has_head((u64)(uintptr_t)f, dev->rm_device_id,
					      disp_handle - 1u, head, head_dpy_mask,
					      1u /* main layer */) != 0)
			authorized = true;
	}
	if (!authorized)
		return -EPERM;
	if (!kms_dev || removing)
		return -ENODEV;
	if (out_kms_dev)
		*out_kms_dev = kms_dev;
	return 0;
}

static long nv_rs_modeset_set_cursor_image(struct nv_rs_modeset_file *f,
					   const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[4] = { 0, 0, 0, 0 }; /* deviceHandle, dispHandle, head, surfaceHandle */
	struct nv_rs_kms_device *kms_dev = NULL;
	bool removing = false;
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != 52u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_set_cursor_image(p->address, p->size, req[0], req[1], req[2]);
	if (rc)
		return rc;
	/* Hold owner_lock -> f->lock -> commit_lock -> nv_rs_kms_lock continuously across
	 * authorization, surface lookup, and Core cursor submission to prevent ownership TOCTOU. */
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	rc = nv_rs_modeset_authorize_disp_head_locked(f, req[0], req[1], req[2], false, &kms_dev);
	if (rc) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return rc;
	}
	if (req[3] != 0 && !nv_rs_nvkms_surface_exists((u64)(uintptr_t)f, req[0], req[3])) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	mutex_lock(&kms_dev->commit_lock);
	mutex_lock(&nv_rs_kms_lock);
	removing = kms_dev_removing_locked(kms_dev);
	mutex_unlock(&nv_rs_kms_lock);
	/* Kepler B1: cursor is programmed exclusively through the DRM atomic
	 * commit path (kms_kepler_b1_commit_head + nv_rs_kms_head_commit cursor
	 * metadata).  The legacy NVKMS set_cursor_image ioctl has no Kepler
	 * backing: no disp_bar0, no RM cursor channel, no core_pb.  Stock
	 * divergence SD-1951d: Kepler uses Core channel cursor methods instead of
	 * a separate CursorImm channel for image programming. */
	if (kms_dev->caps.disp_class == 0x9170U) {
		rc = -ENODEV;
	} else if (removing || !kms_dev->disp_bar0 || !kms_dev->hw_channels_ready ||
		   !kms_dev->cursor_ready[req[2]]) {
		rc = -ENODEV;
	} else if (req[3] == 0) {
		struct nv_rs_kms_head_commit c;
		void __iomem *core_ctrl = kms_dev->disp_bar0 + 0x000U;
		u32 head_stride = nvdisp_core_is_c9_plus(kms_dev) ? 0x800U : 0x400U;

		if (!kms_dev->core_pb.cpu_va ||
		    !nvdisp_pb_make_room(core_ctrl, &kms_dev->core_pb,
					 &kms_dev->core_put, 64U)) {
			rc = -EBUSY;
		} else {
			memset(&c, 0, sizeof(c));
			c.head = req[2];
			kms_hw_push_cursor_core(kms_dev,
						NVDISP_CORE_HEAD_BASE + req[2] * head_stride, &c);
			nvdisp_pb_push1(&kms_dev->core_pb, &kms_dev->core_put,
					NVDISP_CORE_UPDATE, 0x1U);
			nvdisp_pb_kickoff(core_ctrl, kms_dev->core_put);
			mutex_lock(&nv_rs_kms_lock);
			kms_dev->heads[req[2]].cursor_surface_handle = 0;
			kms_dev->heads[req[2]].hw_cursor_handle_id = 0;
			kms_dev->heads[req[2]].hw_cursor_w = 0;
			mutex_unlock(&nv_rs_kms_lock);
			rc = 0;
		}
	} else {
		rc = -ENODEV;
	}
	mutex_unlock(&kms_dev->commit_lock);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 48u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_move_cursor(struct nv_rs_modeset_file *f,
				      const struct nv_rs_kms_ioctl_params *p)
{
	struct {
		u32 device_handle;
		u32 disp_handle;
		u32 head;
		s16 x;
		s16 y;
	} req;
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_device *kms_dev = NULL;
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != 20u)
		return -EINVAL;
	if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_move_cursor(p->address, p->size, req.device_handle,
					      req.disp_handle, req.head);
	if (rc)
		return rc;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, req.device_handle);
	if (!dev || req.disp_handle < 1u || req.disp_handle > dev->num_disps ||
	    req.head >= dev->num_heads) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	/* Require exclusive display-control ownership before programming shared CursorImm MMIO. */
	if (!nv_rs_modeset_is_owner_locked(f, dev)) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EPERM;
	}
	kms_dev = dev->kms_dev;
	if (!kms_dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EOPNOTSUPP;
	}
	mutex_lock(&nv_rs_kms_lock);
	/* Kepler B1: CursorImm at kep_bar0+0x4d000, no disp_bar0 or RM cursor channel.
	 * Pre-Kepler: disp_bar0+0x58000 with RM-allocated cursor channel. */
	if (kms_dev->caps.disp_class == 0x9170U) {
		if (kms_dev->kep_b1_ready && kms_dev->kep_bar0 &&
		    kms_dev->kep_head_submitted[req.head]) {
			kms_hw_cursor_imm_move(kms_dev, req.head, req.x, req.y);
			kms_dev->heads[req.head].cursor_x = req.x;
			kms_dev->heads[req.head].cursor_y = req.y;
			rc = 0;
		} else {
			rc = -EOPNOTSUPP;
		}
	} else if (kms_dev->disp_bar0 && kms_dev->cursor_ready[req.head] &&
		   kms_dev->caps.cursor_channel_class != 0) {
		void __iomem *cur_ctrl = kms_dev->disp_bar0 + 0x58000U +
					 req.head * NV_UDISP_CHANNEL_STRIDE;
		u32 pos = (((u32)(s32)req.y & 0xffffU) << 16) |
			  ((u32)(s32)req.x & 0xffffU);

		if (readl(cur_ctrl + 0x008U) >= 2U) {
			writel(pos, cur_ctrl + 0x208U);
			writel(0U, cur_ctrl + 0x200U);
			kms_dev->heads[req.head].cursor_x = req.x;
			kms_dev->heads[req.head].cursor_y = req.y;
			rc = 0;
		} else {
			rc = -EBUSY;
		}
	} else {
		rc = -EOPNOTSUPP;
	}
	mutex_unlock(&nv_rs_kms_lock);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_set_lut(struct nv_rs_modeset_file *f,
				  const struct nv_rs_kms_ioctl_params *p)
{
	u8 req_buf[68];
	u32 req[3] = { 0, 0, 0 };
	u32 in_surf = 0, out_surf = 0;
	u8 in_en = 0, out_en = 0;
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_device *kms_dev = NULL;
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != 72u)
		return -EINVAL;
	if (copy_from_user(req_buf, (const void __user *)(uintptr_t)p->address, sizeof(req_buf)))
		return -EFAULT;
	memcpy(req, req_buf, sizeof(req));
	rc = nv_rs_nvkms_validate_set_lut(p->address, p->size, req[0], req[1], req[2]);
	if (rc)
		return rc;
	/* NvKmsSetLutCommonParams starts at +0x0c: inputLut/outputLut surface handles & enable flags. */
	memcpy(&in_surf, req_buf + 12u, 4u);
	in_en = req_buf[24u];
	memcpy(&out_surf, req_buf + 40u, 4u);
	out_en = req_buf[52u];
	/* Hold owner_lock -> f->lock -> commit_lock -> nv_rs_kms_lock continuously across
	 * head/display-scoped authorization, removal check, surface lookup, and Core LUT update. */
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_disp_head_locked(f, req[0], req[1], req[2]);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	kms_dev = dev->kms_dev;
	if (!kms_dev) {
		rc = nv_rs_modeset_authorize_disp_head_locked(f, req[0], req[1], req[2],
							      true, NULL);
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return rc ? rc : -ENODEV;
	}
	/* Reject callers with no candidate ownership or head layer permission before waiting
	 * on commit_lock so an unprivileged client cannot stall unrelated GPUs under owner_lock. */
	if (!nv_rs_modeset_is_owner_locked(f, dev) &&
	    nv_rs_nvkms_perm_has_head((u64)(uintptr_t)f, dev->rm_device_id,
				      req[1] - 1u, req[2], ~0u, 1u /* main layer */) == 0) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EPERM;
	}
	/* Serialize with concurrent DRM commits before reading the head's display binding so
	 * a delegated caller is judged against the post-commit binding and removal state. */
	mutex_lock(&kms_dev->commit_lock);
	rc = nv_rs_modeset_authorize_disp_head_locked(f, req[0], req[1], req[2], true, NULL);
	if (rc == 0) {
		if ((in_surf != 0 &&
		     !nv_rs_nvkms_surface_exists((u64)(uintptr_t)f, req[0], in_surf)) ||
		    (out_surf != 0 &&
		     !nv_rs_nvkms_surface_exists((u64)(uintptr_t)f, req[0], out_surf))) {
			rc = -EINVAL;
		} else if (!kms_dev->disp_bar0 || !kms_dev->hw_channels_ready ||
			   !kms_dev->core_pb.cpu_va) {
			rc = -ENODEV;
		} else if (in_en != 0 || out_en != 0 || in_surf != 0 || out_surf != 0) {
			/* Active LUT surface DMA upload requires LUT ctxdma binding; do not report fake success. */
			rc = -ENODEV;
		} else {
			void __iomem *core_ctrl = kms_dev->disp_bar0 + 0x000U;

			if (!nvdisp_pb_make_room(core_ctrl, &kms_dev->core_pb,
						 &kms_dev->core_put, 8U)) {
				rc = -EBUSY;
			} else {
				nvdisp_pb_push1(&kms_dev->core_pb, &kms_dev->core_put,
						NVDISP_CORE_UPDATE, 0x1U);
				nvdisp_pb_kickoff(core_ctrl, kms_dev->core_put);
				mutex_lock(&nv_rs_kms_lock);
				kms_dev->heads[req[2]].lut_seq++;
				mutex_unlock(&nv_rs_kms_lock);
				rc = 0;
			}
		}
	}
	mutex_unlock(&kms_dev->commit_lock);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 68u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_check_lut_notifier(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 };
	struct nv_rs_kms_device *kms_dev = NULL;
	u8 done = 0;
	int rc;

	if (!p->address || p->size != 20u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_check_lut_notifier(p->address, p->size, req[0], req[1], req[2]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp_head(f, req[0], req[1], req[2]))
		return -EINVAL;
	if (!nv_rs_modeset_get_device_info(f, req[0], NULL, NULL, NULL, &kms_dev) || !kms_dev)
		return -ENODEV;
	mutex_lock(&nv_rs_kms_lock);
	if (!kms_dev->disp_bar0 || !kms_dev->hw_channels_ready) {
		mutex_unlock(&nv_rs_kms_lock);
		kms_close_device(kms_dev);
		return -ENODEV;
	}
	done = (readl(kms_dev->disp_bar0 + 0x000U) == readl(kms_dev->disp_bar0 + 0x004U)) ? 1u : 0u;
	mutex_unlock(&nv_rs_kms_lock);
	kms_close_device(kms_dev);
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, &done, sizeof(done)))
		return -EFAULT;
	return 0;
}

/* Also the rule of QUERY_DPY_CRC32 (nvKmsOpenDevHasSubOwnerPermissionOrBetter in stock's QueryDpyCRC32).
 * [D] stock IdleBaseChannel (.text+0x1cb0, 580.178.04) returns FALSE, which nvkms_ioctl_common maps to -EPERM,
 * for an unknown device handle (handle 0 included) or a caller that is neither the modeset owner
 * (pDevEvo[0x4e]) nor the sub-owner. nv_rs_nvkms_perm_has is called under f->lock, as the other
 * SUB_OWNER-admitting gates do; it matches a committed SUB_OWNER acquire by this file on this GPU, where stock
 * matches the device handle (pDevEvo's sub-owner is one open device). Stock also admits a
 * privileged open (pOpenDev byte +0xe50), but only NVKMS's internal one has that flag, never an ioctl client. */
static bool nv_rs_modeset_file_is_owner(struct nv_rs_modeset_file *f, u32 device_handle)
{
	struct nv_rs_kms_device_slot *dev;
	bool owner;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	owner = dev && (nv_rs_modeset_is_owner_locked(f, dev) ||
			nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 3u /* SUB_OWNER */));
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	return owner;
}

/* [D] stock 580.178.04 (.text+0x1cb0) skips heads whose committed activeDpys is empty and polls every selected
 * head until all are idle or 2 s passed. hs->active is that committed state. A head without a window channel
 * (win_ready false) has no main layer to wait on; stock never has an active head in that state, so it is skipped. */
static bool kms_head_base_idle(struct nv_rs_kms_device *dev, u32 head)
{
	void __iomem *ctrl = dev->disp_bar0 + 0x10000U + head * NV_UDISP_CHANNEL_STRIDE;
	u32 get = readl(ctrl + 0x000U);

	/* An all-ones read means the device is gone: never idle. */
	return get != ~0U && get == readl(ctrl + 0x004U);
}

#define NV_RS_KMS_IDLE_TIMEOUT_US 2000000LL

/* NvKmsIdleBaseChannelParams, 36 bytes: request {deviceHandle, subDevicesPerHead[4]} at +0, reply
 * {stopSubDevicesPerHead[4]} at +20, the heads still busy at the timeout. The ioctl succeeds either way.
 * [D] Stock waits 200 s instead of 2 s when pDevEvo field 0x272 is neither 0 nor 7 (a simulation platform
 * in nvExceedsTimeoutUSec; not applicable to real GPUs).
 * [D] Stock does not stop the busy channels: IdleBaseChannelAll() only reports them, whatever its comment says.
 * [D] Stock decides "busy" per hw head from RM NVC370 GET_CHANNEL_INFO (state != IDLE) on the main layer
 * channel, and an RM failure counts as idle; a head with a headSurface channel (this driver has none) is
 * judged by its flip queue alone. Here the window channel's PUT (+0x000) != GET (+0x004) is used,
 * the offsets of NVC37E/NVC57E/NVC67E_PUT/GET and of this file's own nvdisp_pb_wait_idle(); a failed
 * (all-ones) read counts as busy instead. */
static long nv_rs_modeset_idle_base_channel(struct nv_rs_modeset_file *f,
					    const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[5] = { 0, 0, 0, 0, 0 }, stop[4];
	struct nv_rs_kms_device *kms_dev = NULL;
	ktime_t deadline;
	bool all_idle;
	u32 head;
	int rc;

	if (!p->address || p->size != 36u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_idle_base_channel(p->address, p->size, req[0]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_file_is_owner(f, req[0]))
		return -EPERM;
	/* The handle was freed since the owner check: unknown handle, as above. */
	if (!nv_rs_modeset_get_device_info(f, req[0], NULL, NULL, NULL, &kms_dev))
		return -EPERM;
	/* [D] stock returns TRUE with the reply zeroed when the device has no display (no pDispEvo). */
	if (!kms_dev) {
		memset(stop, 0, sizeof(stop));
		goto reply;
	}
	deadline = ktime_add_us(ktime_get(), NV_RS_KMS_IDLE_TIMEOUT_US);
	for (;;) {
		all_idle = true;
		memset(stop, 0, sizeof(stop));
		mutex_lock(&nv_rs_kms_lock);
		/* Stock reports success with an empty reply when there is no display hardware to poll. */
		if (!kms_dev->disp_bar0 || !kms_dev->hw_channels_ready) {
			mutex_unlock(&nv_rs_kms_lock);
			break;
		}
		for (head = 0; head < kms_dev->num_heads && head < 4u; head++) {
			if (!(req[1 + head] & 1u) || !kms_dev->heads[head].active ||
			    !kms_dev->win_ready[head])
				continue;
			if (!kms_head_base_idle(kms_dev, head)) {
				stop[head] = 1u;
				all_idle = false;
			}
		}
		/* The lock is dropped while waiting so a busy channel does not stall other ioctls. */
		mutex_unlock(&nv_rs_kms_lock);
		if (all_idle || ktime_after(ktime_get(), deadline))
			break;
		usleep_range(100, 200);
	}
	kms_close_device(kms_dev);
	/* shortcut: PUT/GET stands in for the RM channel state; switch to NVC370 GET_CHANNEL_INFO once the
	 * display RM control object (NVC372_DISPLAY_SW) is allocated by this driver. */
reply:
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 20u, stop, sizeof(stop)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_declare_dynamic_dpy_interest(const struct nv_rs_kms_ioctl_params *p)
{
	u32 zero = 0;
	/* Stock's handler does nothing and succeeds in every release (DeclareDynamicDpyInterest in nvkms.c of
	 * 580.178.04, 615.71.09 and 620.85.02): only DECLARE_EVENT_INTEREST selects events. */
	int rc = nv_rs_nvkms_validate_declare_dynamic_dpy_interest(p->address, p->size);

	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_grant_permissions(struct nv_rs_modeset_file *f,
					    const struct nv_rs_kms_ioctl_params *p)
{
	/* NvKmsGrantPermissionsRequest: +0x00 s32 fd, +0x04 u32 deviceHandle,
	 * +0x08 NvKmsPermissions { u32 type, u8 payload[] }. */
	const bool since_615 = nv_rs_kms_client_since_615(f);
	const u32 req_len = 12u + nv_rs_kms_client_perm_bytes(f);
	u8 req_buf[12u + NV_RS_KMS_PERM_BYTES_580] = { 0 };
	s32 grant_fd = -1;
	u32 dev_handle = 0, perm_type = 0;
	u32 zero = 0;
	struct file *filp;
	struct nv_rs_modeset_file *grant_f;
	struct nv_rs_kms_device_slot *dev;
	bool authorized = false;
	bool via_sub_owner = false;
	int rc;

	if (!p->address || p->size != req_len + sizeof(zero))
		return -EINVAL;
	if (copy_from_user(req_buf, (const void __user *)(uintptr_t)p->address, req_len))
		return -EFAULT;
	memcpy(&grant_fd, req_buf + 0x00, 4);
	memcpy(&dev_handle, req_buf + 0x04, 4);
	memcpy(&perm_type, req_buf + 0x08, 4);
	rc = nv_rs_nvkms_validate_grant_permissions(p->address, p->size, since_615, dev_handle,
						    grant_fd, perm_type);
	if (rc)
		return rc;
	filp = fget(grant_fd);
	if (!filp)
		return -EBADF;
	if (filp->f_op != &nv_rs_modeset_fops || !filp->private_data) {
		fput(filp);
		return -EINVAL;
	}
	grant_f = filp->private_data;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, dev_handle);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return -EINVAL;
	}
	/* Enforce stock 580 issuer authority: device owner may grant FLIPPING/MODESET/SUB_OWNER;
	 * SUB_OWNER may grant FLIPPING/MODESET; unauthorized clients receive -EPERM. */
	if (nv_rs_modeset_is_owner_locked(f, dev))
		authorized = true;
	else if ((perm_type == 1u || perm_type == 2u) &&
		 nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 3u /* SUB_OWNER */))
		authorized = true;
	if (!authorized) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return -EPERM;
	}
	if (atomic_cmpxchg(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH, NV_RS_FD_ROLE_RESERVING) !=
	    NV_RS_FD_ROLE_FRESH) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return -EINVAL;
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);

	/* Write the 4-byte zero reply BEFORE publishing the grant so a reply fault leaves
	 * zero grant published and restores grant_f to NV_RS_FD_ROLE_FRESH for retry. */
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + req_len, &zero, sizeof(zero))) {
		atomic_set(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH);
		fput(filp);
		return -EFAULT;
	}

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, dev_handle);
	authorized = false;
	via_sub_owner = false;
	if (dev) {
		if (nv_rs_modeset_is_owner_locked(f, dev))
			authorized = true;
		else if ((perm_type == 1u || perm_type == 2u) &&
			 nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 3u)) {
			authorized = true;
			via_sub_owner = true;
		}
	}
	if (!dev) {
		rc = -EINVAL;
	} else if (!authorized) {
		rc = -EPERM;
	} else {
		rc = nv_rs_nvkms_perm_grant((u64)(uintptr_t)f, dev_handle, dev->rm_device_id,
					    (u64)(uintptr_t)grant_f, perm_type, req_buf + 0x0c,
					    via_sub_owner ? 1u : 0u);
	}
	kms_settle_grant_fd(grant_f, dev ? dev->gpu_id : 0U, rc);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	fput(filp);
	return rc;
}

static long nv_rs_modeset_acquire_permissions(struct nv_rs_modeset_file *f,
					      const struct nv_rs_kms_ioctl_params *p)
{
	s32 grant_fd = -1;
	struct file *filp;
	struct nv_rs_modeset_file *grant_f;
	u32 rm_device_id = 0;
	u32 grant_gpu_id = 0;
	u32 dev_handle = 0;
	u32 perm_type = 0;
	u64 pending_token = 0;
	/* +0 deviceHandle, +4 NvKmsPermissions { u32 type, u8 payload[] } */
	u8 reply[8u + NV_RS_KMS_PERM_BYTES_580];
	const bool since_615 = nv_rs_kms_client_since_615(f);
	const u32 reply_len = 8u + nv_rs_kms_client_perm_bytes(f);
	u32 i;
	int rc;

	if (!p->address || p->size != sizeof(grant_fd) + reply_len)
		return -EINVAL;
	if (copy_from_user(&grant_fd, (const void __user *)(uintptr_t)p->address,
			   sizeof(grant_fd)))
		return -EFAULT;
	if (grant_fd < 0)
		return -EBADF;
	filp = fget(grant_fd);
	if (!filp)
		return -EBADF;
	if (filp->f_op != &nv_rs_modeset_fops || !filp->private_data) {
		fput(filp);
		return -EINVAL;
	}
	grant_f = filp->private_data;
	if (atomic_read(&grant_f->fd_role) != NV_RS_FD_ROLE_GRANT_PERM) {
		fput(filp);
		return -EINVAL;
	}

	memset(reply, 0, sizeof(reply));
	mutex_lock(&nv_rs_modeset_owner_lock);
	grant_gpu_id = grant_f->grant_gpu_id;
	rc = nv_rs_nvkms_perm_grant_rm_dev((u64)(uintptr_t)grant_f, &rm_device_id);
	if (rc) {
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return rc;
	}
	mutex_lock(&f->lock);
	for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
		if (f->devices[i].in_use &&
		    f->devices[i].rm_device_id == rm_device_id &&
		    f->devices[i].gpu_id == grant_gpu_id) {
			dev_handle = f->devices[i].handle;
			break;
		}
	}
	if (dev_handle == 0) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_validate_acquire_permissions(p->address, p->size, since_615, dev_handle,
						      grant_fd);
	if (rc == 0) {
		rc = nv_rs_nvkms_perm_acquire((u64)(uintptr_t)f, dev_handle, rm_device_id,
					      (u64)(uintptr_t)grant_f,
					      &perm_type, reply + 8u, &pending_token);
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc) {
		fput(filp);
		return rc;
	}

	memcpy(reply + 0u, &dev_handle, 4);
	memcpy(reply + 4u, &perm_type, 4);
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 4u, reply, reply_len)) {
		/* Un-reserve the held grant slot and remove acquisition so retry succeeds. */
		mutex_lock(&nv_rs_modeset_owner_lock);
		nv_rs_nvkms_perm_rollback((u64)(uintptr_t)f, dev_handle,
					  (u64)(uintptr_t)grant_f, pending_token);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return -EFAULT;
	}
	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_perm_commit((u64)(uintptr_t)grant_f, pending_token);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	fput(filp);
	return rc;
}

static long nv_rs_modeset_revoke_permissions(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	/* NvKmsRevokePermissionsRequest: +0x00 deviceHandle, +0x04 typeMask,
	 * +0x08 NvKmsPermissions { u32 type, u8 payload[] }. */
	const bool since_615 = nv_rs_kms_client_since_615(f);
	const u32 req_len = 12u + nv_rs_kms_client_perm_bytes(f);
	u8 req_buf[12u + NV_RS_KMS_PERM_BYTES_580] = { 0 };
	u32 dev_handle = 0, type_mask = 0, perm_type = 0;
	u32 zero = 0;
	struct nv_rs_kms_device_slot *dev;
	int rc;

	if (!p->address || p->size != req_len + sizeof(zero))
		return -EINVAL;
	if (copy_from_user(req_buf, (const void __user *)(uintptr_t)p->address, req_len))
		return -EFAULT;
	memcpy(&dev_handle, req_buf + 0x00, 4);
	memcpy(&type_mask, req_buf + 0x04, 4);
	memcpy(&perm_type, req_buf + 0x08, 4);
	rc = nv_rs_nvkms_validate_revoke_permissions(p->address, p->size, since_615, dev_handle,
						     type_mask);
	if (rc)
		return rc;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, dev_handle);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	if (type_mask == 0) {
		rc = nv_rs_nvkms_perm_revoke_expl((u64)(uintptr_t)f, dev->rm_device_id,
						  perm_type, req_buf + 0x0c);
	} else {
		/* Non-zero typeMask selects permission types only; ignore unused explicit payload. */
		rc = nv_rs_nvkms_perm_revoke((u64)(uintptr_t)f, dev->rm_device_id,
					     type_mask, 0u);
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + req_len, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_query_dpy_crc32(struct nv_rs_modeset_file *f,
					  const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* deviceHandle, dispHandle, head (0..=3) */
	struct nv_rs_kms_device *kms_dev = NULL;
	u32 comp_crc = 0, rg_crc = 0, out_crc = 0;
	u8 reply[24];
	int rc, crc_rc = -EOPNOTSUPP;

	if (!p->address || p->size != 36u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_query_dpy_crc32(p->address, p->size, req[0], req[1], req[2]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp_head(f, req[0], req[1], req[2]))
		return -EINVAL;
	/* Stock QueryDpyCRC32: only the modeset owner or sub-owner, as a query writes to the core channel. The
	 * lock is not held over the capture, which waits for the display engine: a file that loses
	 * ownership meanwhile finishes this one query. */
	if (!nv_rs_modeset_file_is_owner(f, req[0]))
		return -EPERM;
	if (nv_rs_modeset_get_device_info(f, req[0], NULL, NULL, NULL, &kms_dev) && kms_dev) {
		crc_rc = kms_get_crc32(kms_dev, req[2], &comp_crc, &rg_crc, &out_crc);
		kms_close_device(kms_dev);
	}

	/* Exact 580 reply at +0x0c (24 bytes): 3x { u32 value; u8 supported; u8 pad[3]; }.
	 * Only mark sources supported when backed by actual hardware CRC readout. */
	memset(reply, 0, sizeof(reply));
	if (crc_rc == 0) {
		memcpy(reply + 0u, &comp_crc, 4);
		reply[4] = 1u;
		memcpy(reply + 8u, &rg_crc, 4);
		reply[12] = 1u;
		memcpy(reply + 16u, &out_crc, 4);
		reply[20] = 1u;
	}
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 12u, reply, sizeof(reply)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_join_swap_group(struct nv_rs_modeset_file *f,
					  const struct nv_rs_kms_ioctl_params *p)
{
	/* Stock 580 NvKmsJoinSwapGroupRequest: +0x00 u32 numMembers,
	 * +0x04 member[128], each 20 B: deviceHandle, swapGroupHandle, fifoHandle, fd, specified. */
	u8 *buf;
	u8 newly_added[128];
	u32 num_members = 0, i, j;
	u32 zero = 0;
	int rc = 0;

	if (!p->address || p->size != 2568u)
		return -EINVAL;
	memset(newly_added, 0, sizeof(newly_added));
	buf = kzalloc(2564u, GFP_KERNEL);
	if (!buf)
		return -ENOMEM;
	if (copy_from_user(buf, (const void __user *)(uintptr_t)p->address, 2564u)) {
		kfree(buf);
		return -EFAULT;
	}
	memcpy(&num_members, buf, 4u);
	if (num_members == 0 || num_members > 128u) {
		kfree(buf);
		return -EINVAL;
	}
	/* Validate all declared members before mutating registry state. */
	for (i = 0; i < num_members; i++) {
		u32 m_dev = 0, m_sg = 0, m_fifo = 0;
		const u8 *mp = buf + 4u + i * 20u;

		memcpy(&m_dev, mp + 0u, 4u);
		memcpy(&m_sg, mp + 4u, 4u);
		memcpy(&m_fifo, mp + 8u, 4u);
		rc = nv_rs_nvkms_validate_join_swap_group(p->address, p->size, m_dev, m_sg);
		if (rc || m_fifo == 0) {
			kfree(buf);
			return rc ? rc : -EINVAL;
		}
	}
	mutex_lock(&nv_rs_modeset_owner_lock);
	for (i = 0; i < num_members; i++) {
		u32 m_dev = 0, m_sg = 0, m_fifo = 0;
		const u8 *mp = buf + 4u + i * 20u;

		memcpy(&m_dev, mp + 0u, 4u);
		memcpy(&m_sg, mp + 4u, 4u);
		memcpy(&m_fifo, mp + 8u, 4u);
		rc = nv_rs_nvkms_sg_join((u64)(uintptr_t)f, m_dev, m_sg, m_fifo);
		if (rc < 0) {
			for (j = 0; j < i; j++) {
				u32 r_dev = 0, r_sg = 0, r_fifo = 0;
				const u8 *rp = buf + 4u + j * 20u;

				if (!newly_added[j])
					continue;
				memcpy(&r_dev, rp + 0u, 4u);
				memcpy(&r_sg, rp + 4u, 4u);
				memcpy(&r_fifo, rp + 8u, 4u);
				(void)nv_rs_nvkms_sg_leave((u64)(uintptr_t)f, r_dev, r_sg, r_fifo);
			}
			break;
		}
		newly_added[i] = (rc == 0) ? 1u : 0u;
		rc = 0;
	}
	mutex_unlock(&nv_rs_modeset_owner_lock);
	kfree(buf);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 2564u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_leave_swap_group(struct nv_rs_modeset_file *f,
					   const struct nv_rs_kms_ioctl_params *p)
{
	/* Stock 580 NvKmsLeaveSwapGroupRequest: +0x00 u32 numMembers,
	 * +0x04 member[128], each 8 B: deviceHandle, deferredRequestFifoHandle. */
	u8 *buf;
	u32 num_members = 0, i;
	u32 zero = 0;
	int rc = 0;

	if (!p->address || p->size != 1032u)
		return -EINVAL;
	buf = kzalloc(1028u, GFP_KERNEL);
	if (!buf)
		return -ENOMEM;
	if (copy_from_user(buf, (const void __user *)(uintptr_t)p->address, 1028u)) {
		kfree(buf);
		return -EFAULT;
	}
	memcpy(&num_members, buf, 4u);
	if (num_members == 0 || num_members > 128u) {
		kfree(buf);
		return -EINVAL;
	}
	for (i = 0; i < num_members; i++) {
		u32 m_dev = 0, m_fifo = 0;
		const u8 *mp = buf + 4u + i * 8u;

		memcpy(&m_dev, mp + 0u, 4u);
		memcpy(&m_fifo, mp + 4u, 4u);
		rc = nv_rs_nvkms_validate_leave_swap_group(p->address, p->size, m_dev, m_fifo);
		if (rc) {
			kfree(buf);
			return rc;
		}
	}
	mutex_lock(&nv_rs_modeset_owner_lock);
	for (i = 0; i < num_members; i++) {
		u32 m_dev = 0, m_fifo = 0;
		const u8 *mp = buf + 4u + i * 8u;

		memcpy(&m_dev, mp + 0u, 4u);
		memcpy(&m_fifo, mp + 4u, 4u);
		/* Resolve recorded swap-group membership by FIFO handle (handle=0). */
		rc = nv_rs_nvkms_sg_leave((u64)(uintptr_t)f, m_dev, 0u, m_fifo);
		if (rc)
			break;
	}
	mutex_unlock(&nv_rs_modeset_owner_lock);
	kfree(buf);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 1028u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_set_swap_group_clip_list(struct nv_rs_modeset_file *f,
						   const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* deviceHandle, swapGroupHandle, nClipRects */
	struct nv_rs_kms_device_slot *dev;
	int rc;

	if (!p->address || p->size != 32u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_set_swap_group_clip_list(p->address, p->size,
							   req[0], req[1], req[2]);
	if (rc)
		return rc;
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, req[0]);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	if (!nv_rs_modeset_is_owner_locked(f, dev)) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EPERM;
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	/* Requires active hardware swap-group scanout channels. */
	return -ENODEV;
}

static long nv_rs_modeset_enable_vblank_sync_object(struct nv_rs_modeset_file *f,
						    const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* deviceHandle, dispHandle, head */
	int rc;

	if (!p->address || p->size != 20u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_enable_vblank_sync_object(p->address, p->size,
							    req[0], req[1], req[2]);
	if (rc)
		return rc;
	/* Stock EnableVblankSyncObject: GetPerOpenDisp, then !supportsSyncpts (Tegra-only) fails
	 * the call on a discrete GPU; nvKmsIoctl turns FALSE into -EINVAL. */
	return -EINVAL;
}

static long nv_rs_modeset_disable_vblank_sync_object(struct nv_rs_modeset_file *f,
						     const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[4] = { 0, 0, 0, 0 }; /* deviceHandle, dispHandle, head, handle */
	int rc;

	if (!p->address || p->size != 20u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_disable_vblank_sync_object(p->address, p->size,
							     req[0], req[1], req[2]);
	if (rc)
		return rc;
	/* Stock DisableVblankSyncObject fails on !supportsSyncpts like ENABLE. */
	return -EINVAL;
}

/* Two 12-byte stock commands with deviceHandle first; returns the device lookup result. */
static long kms_vrr_semaphore_request(struct nv_rs_modeset_file *f,
				      const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[2] = { 0, 0 }; /* deviceHandle, memFd / vrrSemaphoreIndex */
	int rc;

	if (!p->address || p->size != 12u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_vrr_semaphore_request(p->address, p->size, req[0]);
	if (rc)
		return rc;
	return nv_rs_modeset_get_device_info(f, req[0], NULL, NULL, NULL, NULL) ? 0 : -EINVAL;
}

/* Stock ExportVrrSemaphoreSurface: nvdisplay (C3 and later) sets supportsDisplayRate, so
 * nvAllocVrrEvo allocates no VRR semaphore surface and nvExportVrrSemaphoreSurface fails. */
static long nv_rs_modeset_export_vrr_semaphore_surface(struct nv_rs_modeset_file *f,
						       const struct nv_rs_kms_ioctl_params *p)
{
	long rc = kms_vrr_semaphore_request(f, p);

	return rc ? rc : -EINVAL;
}

/* Stock VrrSignalSemaphore: nvVrrSignalSemaphore is a no-op without the VRR semaphore surface. */
static long nv_rs_modeset_vrr_signal_semaphore(struct nv_rs_modeset_file *f,
					       const struct nv_rs_kms_ioctl_params *p)
{
	return kms_vrr_semaphore_request(f, p);
}

static long nv_rs_modeset_notify_vblank(struct nv_rs_modeset_file *f,
					const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[4] = { 0, 0, 0, 0 }; /* deviceHandle, dispHandle, head, eventFd */
	struct nv_rs_kms_device *kms_dev = NULL;
	struct nv_rs_kms_device_slot *dev;
	struct file *filp = NULL;
	struct nv_rs_modeset_file *ev_f = NULL;
	struct nv_rs_vblank_waiter *waiter = NULL;
	u32 zero = 0;
	s32 ev_fd;
	int rc, role;

	if (!p->address || p->size != 20u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_notify_vblank(p->address, p->size, req[0], req[1], req[2]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp_head(f, req[0], req[1], req[2]))
		return -EINVAL;

	ev_fd = (s32)req[3];
	if (ev_fd < 0)
		return -EBADF;
	filp = fget(ev_fd);
	if (!filp)
		return -EBADF;
	if (filp->f_op != &nv_rs_modeset_fops || !filp->private_data) {
		fput(filp);
		return -EINVAL;
	}
	ev_f = filp->private_data;
	role = atomic_read(&ev_f->fd_role);
	if (role != NV_RS_FD_ROLE_FRESH && role != NV_RS_FD_ROLE_UNICAST_EVENT) {
		fput(filp);
		return -EINVAL;
	}

	/* Write the zero reply before mutating ev_f->fd_role or linking the waiter so a
	 * fault here leaves zero side effects and cannot clobber concurrent registrations.
	 * It also goes before the KMS reference: the GPU's removal waits for every one of
	 * them, and a user page that faults or never resolves must not hold it. The device
	 * is taken afterwards and revalidated under f->lock below. */
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, &zero, sizeof(zero))) {
		fput(filp);
		return -EFAULT;
	}

	if (!nv_rs_modeset_get_device_info(f, req[0], NULL, NULL, NULL, &kms_dev) || !kms_dev) {
		fput(filp);
		return -EINVAL;
	}

	waiter = kzalloc(sizeof(*waiter), GFP_KERNEL);
	if (!waiter) {
		kms_close_device(kms_dev);
		fput(filp);
		return -ENOMEM;
	}
	waiter->owner_file = f;
	waiter->owner_device_handle = req[0];
	waiter->ev_filp = filp;

	/* Follow lock order (f->lock -> nv_rs_kms_lock) and revalidate the device slot so
	 * concurrent FREE_DEVICE either removes our linked waiter or causes us to reject. */
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, req[0]);
	if (!dev || dev->kms_dev != kms_dev || req[1] < 1u || req[1] > dev->num_disps ||
	    req[2] >= dev->num_heads) {
		mutex_unlock(&f->lock);
		kfree(waiter);
		kms_close_device(kms_dev);
		fput(filp);
		return -EINVAL;
	}
	/* Reject physical-display NOTIFY_VBLANK when the head's HW IRQ is not armed so the
	 * caller never blocks forever waiting on an IRQ that is never raised. */
	if (kms_dev->has_physical_connectors &&
	    !kms_rearm_head_vblank_irq(kms_dev, req[2])) {
		mutex_unlock(&f->lock);
		kfree(waiter);
		kms_close_device(kms_dev);
		fput(filp);
		return -EOPNOTSUPP;
	}
	role = atomic_cmpxchg(&ev_f->fd_role,
			      NV_RS_FD_ROLE_FRESH,
			      NV_RS_FD_ROLE_UNICAST_EVENT);
	if (role != NV_RS_FD_ROLE_FRESH && role != NV_RS_FD_ROLE_UNICAST_EVENT) {
		mutex_unlock(&f->lock);
		kfree(waiter);
		kms_close_device(kms_dev);
		fput(filp);
		return -EINVAL;
	}
	mutex_lock(&nv_rs_kms_lock);
	{
		struct nv_rs_kms_head_state *hs = &kms_dev->heads[req[2]];
		unsigned long flags;

		waiter->is_hw = kms_dev->has_physical_connectors;
		waiter->arm_seq = (u64)atomic64_read(&hs->hw_vblank_seq);
		list_add_tail(&waiter->link, &hs->vblank_waiters);
		spin_lock_irqsave(&hs->vblank_work_lock, flags);
		atomic_inc(&hs->vblank_waiters_count);
		smp_mb__after_atomic();
		/* On physical displays, real HW vblank IRQs wake vblank_work via kms_vblank_irq_trampoline;
		 * re-check hw_vblank_seq after publishing the waiter so an IRQ racing between arm_seq
		 * and vblank_waiters_count still delivers promptly. */
		if (kms_dev->has_physical_connectors) {
			if ((u64)atomic64_read(&hs->hw_vblank_seq) > waiter->arm_seq &&
			    nv_rs_kms_wq)
				queue_delayed_work(nv_rs_kms_wq, &hs->vblank_work, 0);
		} else if (nv_rs_kms_wq) {
			kms_start_vblank_locked(hs);
		}
		spin_unlock_irqrestore(&hs->vblank_work_lock, flags);
	}
	mutex_unlock(&nv_rs_kms_lock);
	mutex_unlock(&f->lock);
	kms_close_device(kms_dev);
	return 0;
}

struct nv_rs_connector_class {
	u32 type;
	u32 signal;
	const char *name;
};

static struct nv_rs_connector_class nv_rs_connector_class(u32 type)
{
	/* NvKmsConnectorType and NvKmsConnectorSignalFormat from nvkms-api-types.h. */
	switch (type) {
	case NV_RS_KMS_CONN_DP:
	case NV_RS_KMS_CONN_EDP:
		return (struct nv_rs_connector_class){ 0, 3, "DP" };
	case NV_RS_KMS_CONN_VGA:
		return (struct nv_rs_connector_class){ 1, 0, "VGA" };
	case NV_RS_KMS_CONN_DVI:
		return (struct nv_rs_connector_class){ 3, 2, "DVI-D" };
	case NV_RS_KMS_CONN_HDMI:
		return (struct nv_rs_connector_class){ 6, 2, "HDMI" };
	default:
		return (struct nv_rs_connector_class){ 10, 5, "Unknown" };
	}
}

static u32 nv_rs_connector_group(u32 type, bool legacy)
{
	u32 connector_type = nv_rs_connector_class(type).type;

	/* The legacy namespace numbers CRT and DFP connectors independently. */
	return legacy ? (connector_type == 1) : connector_type;
}

/* Stock nvkms (AllocConnector in nvkms-rm.c) makes one connector per display ID and numbers
 * them in display-ID order: typeIndex per NvKmsConnectorType, legacyTypeIndex per CRT/DFP.
 * The two display IDs of a DP++ port are two connectors with consecutive DP indices. */
static u32 nv_rs_connector_index(const struct nv_rs_kms_device_slot *dev, u32 index, bool legacy)
{
	u32 group = nv_rs_connector_group(dev->conns[index].type, legacy);
	u32 i, ordinal = 0;

	for (i = 0; i < index; i++)
		if (nv_rs_connector_group(dev->conns[i].type, legacy) == group)
			ordinal++;
	return ordinal;
}

/* GetSignalFormat (nvkms-rm.c): the OR type and protocol, not the connector type, so the
 * TMDS display ID of a DP++ port reports TMDS. Without OR info, the connector's class. */
static u32 nv_rs_connector_signal(const struct nv_rs_kms_connector_info *ci)
{
	switch (ci->or_type) {
	case NV_RS_OR_TYPE_DAC:
		return 0u; /* VGA */
	case NV_RS_OR_TYPE_SOR:
		if (ci->or_protocol == NV_RS_OR_PROTO_SOR_LVDS_CUSTOM)
			return 1u; /* LVDS */
		if (ci->or_protocol == NVDISP_SOR_PROTO_DP_A ||
		    ci->or_protocol == NVDISP_SOR_PROTO_DP_B)
			return 3u; /* DP */
		return 2u; /* TMDS */
	case NV_RS_OR_TYPE_PIOR:
		return 2u; /* TMDS */
	case NV_RS_OR_TYPE_DSI:
		return 4u; /* DSI */
	default:
		return nv_rs_connector_class(ci->type).signal;
	}
}

/* Display and connector handles are one-based indices in the inventory protected by f->lock. */
static struct nv_rs_kms_device_slot *
nv_rs_modeset_discovery_connector_locked(struct nv_rs_modeset_file *f, const u32 req[3])
{
	struct nv_rs_kms_device_slot *dev = nv_rs_modeset_find_device_locked(f, req[0]);

	if (!dev || !req[1] || req[1] > dev->num_disps || !req[2] || req[2] > dev->num_conns)
		return NULL;
	return dev;
}

static long nv_rs_modeset_query_connector_static_data(struct nv_rs_modeset_file *f,
						      const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* deviceHandle, dispHandle, connectorHandle (1-based) */
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_connector_info ci;
	bool found = false;
	u8 reply[32] = { 0 };
	struct nv_rs_connector_class cls;
	u32 type_index = 0, legacy_index = 0, signal;
	int rc;

	if (!nv_rs_modeset_discovery_request(f, p, req, sizeof(req), sizeof(reply)))
		return -EPERM;
	rc = nv_rs_nvkms_validate_query_connector_static_data(p->address, p->size,
							      req[0], req[1], req[2]);
	if (rc)
		goto out;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_discovery_connector_locked(f, req);
	if (dev) {
		ci = dev->conns[req[2] - 1u];
		type_index = nv_rs_connector_index(dev, req[2] - 1u, false);
		legacy_index = nv_rs_connector_index(dev, req[2] - 1u, true);
		if (ci.physical_index == U32_MAX)
			ci.physical_index = req[2] - 1u; /* Public fallback for this handle. */
		if (ci.physical_location == U32_MAX)
			ci.physical_location = 0u;
		found = true;
	}
	mutex_unlock(&f->lock);
	if (!found)
		goto out;

	cls = nv_rs_connector_class(ci.type);
	signal = nv_rs_connector_signal(&ci);

	/* Exact 580 NvKmsQueryConnectorStaticDataReply at +0x0c (32 bytes):
	 * dpyId(+0), isDP(+4), isLvds(+5), locationOnChip(+6), legacyTypeIndex(+8),
	 * type(+12), typeIndex(+16), signalFormat(+20), physicalIndex(+24),
	 * physicalLocation(+28). Internal eDP is DP (isDP=1, isLvds=0). */
	memcpy(reply + 0u, &ci.dpy_id, 4);
	/* QueryConnectorStaticData (nvkms.c): isDP when the connector uses the DP library, which
	 * stock binds only to a display ID whose OR protocol is DP; isLvds and locationOnChip
	 * from the OR too. */
	reply[4] = (signal == 3u &&
		    (ci.type == NV_RS_KMS_CONN_DP || ci.type == NV_RS_KMS_CONN_EDP)) ? 1u : 0u;
	reply[5] = signal == 1u ? 1u : 0u; /* isLvds */
	reply[6] = ci.or_location == 0u ? 1u : 0u; /* locationOnChip */
	memcpy(reply + 8u, &legacy_index, 4);        /* legacyTypeIndex */
	memcpy(reply + 12u, &cls.type, 4);         /* type */
	memcpy(reply + 16u, &type_index, 4);         /* typeIndex */
	memcpy(reply + 20u, &signal, 4);            /* signalFormat */
	memcpy(reply + 24u, &ci.physical_index, 4); /* physicalIndex */
	memcpy(reply + 28u, &ci.physical_location, 4); /* physicalLocation */
out:
	return nv_rs_modeset_discovery_reply(p, reply, sizeof(reply), found);
}

static long nv_rs_modeset_query_connector_dynamic_data(struct nv_rs_modeset_file *f,
						       const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 };
	bool found = false;
	u8 reply[8] = { 0 };
	int rc;

	if (!nv_rs_modeset_discovery_request(f, p, req, sizeof(req), sizeof(reply)))
		return -EPERM;
	rc = nv_rs_nvkms_validate_query_connector_dynamic_data(p->address, p->size,
							       req[0], req[1], req[2]);
	if (rc)
		goto out;
	mutex_lock(&f->lock);
	found = nv_rs_modeset_discovery_connector_locked(f, req) != NULL;
	mutex_unlock(&f->lock);

	reply[0] = found; /* detectComplete */
out:
	return nv_rs_modeset_discovery_reply(p, reply, sizeof(reply), found);
}

/* nvGetDpyEvoFromDispEvo takes the first entry that intersects the
 * supplied ID. Use that entry's own ID for the EDID. Hold f->lock. */
static int nv_rs_modeset_dpy_index_locked(const struct nv_rs_kms_device_slot *dev,
					 u32 disp_handle, u32 dpy_id)
{
	u32 i;

	if (!dev || disp_handle < 1u || disp_handle > dev->num_disps)
		return -EINVAL;
	for (i = 0; i < dev->num_conns; i++) {
		if (dev->conns[i].dpy_id & dpy_id)
			return (int)i;
	}
	return -EINVAL;
}

static long nv_rs_modeset_query_dpy_static_data(struct nv_rs_modeset_file *f,
						const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* deviceHandle, dispHandle, dpyId */
	struct nv_rs_kms_device_slot *dev;
	/* Stock NvKmsQueryDpyStaticDataReply (nvkms-api.h). isHDRCapable came with 615; it stays FALSE, like supportsHDR
	 * in the reply of QUERY_DPY_DYNAMIC_DATA. */
	struct {
		u32 connector_handle;
		u32 type;
		char dp_address[64];
		u8 mobile_internal;
		u8 is_dp_mst;
		u32 head_mask;
		u8 is_hdr_capable;
		u8 pad[3];
	} reply = { 0 };
	const bool since_615 = nv_rs_kms_client_since_615(f);
	const u32 reply_len = since_615 ? 84u : 80u;
	int index, rc;

	static_assert(sizeof(reply) == 84);
	if (!p->address || p->size != 12u + reply_len)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	req[1] = nv_rs_kms_client_disp(f, req[1]);
	rc = nv_rs_nvkms_validate_query_dpy_static_data(p->address, p->size, since_615,
							req[0], req[1], req[2]);
	if (rc)
		return rc;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, req[0]);
	index = nv_rs_modeset_dpy_index_locked(dev, req[1], req[2]);
	if (index >= 0) {
		const struct nv_rs_kms_connector_info *ci = &dev->conns[index];

		reply.connector_handle = (u32)index + 1u;
		reply.type = ci->display_type;
		reply.mobile_internal = ci->internal;
		reply.is_dp_mst = ci->is_dp_mst;
		reply.head_mask = ci->possible_heads;
	}
	mutex_unlock(&f->lock);
	if (!reply.connector_handle)
		return -EINVAL;

	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 12u, &reply, reply_len))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_query_dpy_dynamic_data(struct nv_rs_modeset_file *f,
						 const struct nv_rs_kms_ioctl_params *p)
{
	u8 req_hdr[22];
	u32 dev_h, disp_h, dpy_id;
	u8 force_conn, force_disconn, override_edid, ignore_edid;
	u16 ov_edid_len = 0;
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_device *kms_dev = NULL;
	struct nv_rs_kms_connector_info ci;
	u8 *edid_buf = NULL;
	u8 *reply = NULL;
	u32 edid_len = 0;
	u32 max_pclk_khz = 1620000u; /* 1.62 GHz display max pixel clock */
	u8 connected;
	u8 monitor_name[14] = { 0 }; /* E-EDID monitor name is at most 13 bytes. */
	u32 type_index = 0;
	struct nv_rs_connector_class cls;
	int index, rc;

	/* 615 adds maxWidthInPixels/maxHeightInPixels before vrrType (620 also allmCapable before
	 * supportsHDR, in padding) and edid.isNativeDID before edid.buffer: edid.bufferSize and edid.valid
	 * move up 8 bytes, edid.buffer 9. */
	const bool since_615 = nv_rs_kms_client_since_615(f);
	const u32 edid_off = since_615 ? 0x0d6u : 0x0ceu;
	const u32 edid_buf_off = since_615 ? 0x0dau : 0x0d1u;
	const u32 reply_len = since_615 ? 0x8918u : 0x8910u;

	if (!p->address || p->size != 0x818u + reply_len)
		return -EINVAL;
	if (copy_from_user(req_hdr, (const void __user *)(uintptr_t)p->address, sizeof(req_hdr)))
		return -EFAULT;
	memcpy(&dev_h, req_hdr + 0u, 4);
	memcpy(&disp_h, req_hdr + 4u, 4);
	disp_h = nv_rs_kms_client_disp(f, disp_h);
	memcpy(&dpy_id, req_hdr + 8u, 4);
	force_conn = req_hdr[12];
	force_disconn = req_hdr[13];
	override_edid = req_hdr[14];
	ignore_edid = req_hdr[15];
	memcpy(&ov_edid_len, req_hdr + 20u, sizeof(ov_edid_len));

	rc = nv_rs_nvkms_validate_query_dpy_dynamic_data(p->address, p->size, since_615,
							 dev_h, disp_h, dpy_id);
	if (rc)
		return rc;
	if (override_edid && (ov_edid_len < 128u || ov_edid_len > 2048u))
		return -EINVAL;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, dev_h);
	index = nv_rs_modeset_dpy_index_locked(dev, disp_h, dpy_id);
	if (index >= 0) {
		kms_dev = kms_dev_get(dev->kms_dev);
		ci = dev->conns[index];
		type_index = nv_rs_connector_index(dev, index, false);
	}
	mutex_unlock(&f->lock);
	if (!kms_dev)
		return -EINVAL;

	edid_buf = kzalloc(NV_RS_KMS_EDID_MAX_BYTES, GFP_KERNEL);
	if (!edid_buf) {
		kms_close_device(kms_dev);
		return -ENOMEM;
	}
	reply = kvzalloc(reply_len, GFP_KERNEL);
	if (!reply) {
		kfree(edid_buf);
		kms_close_device(kms_dev);
		return -ENOMEM;
	}

	connected = ci.connected ? 1u : 0u;
	if (force_conn)
		connected = 1u;
	if (force_disconn)
		connected = 0u;

	/* Only the sink's own EDID is read from the device. An override comes from the caller's memory, so the KMS
	 * reference goes before that copy: a user page that faults or never resolves must not hold the GPU's removal,
	 * which waits for every reference of the device. */
	if (kms_dev && (!connected || ignore_edid || override_edid)) {
		kms_close_device(kms_dev);
		kms_dev = NULL;
	}

	if (connected) {
		if (ignore_edid) {
			edid_len = 0;
		} else if (override_edid) {
			if (copy_from_user(edid_buf,
					   (const u8 __user *)(uintptr_t)p->address + 22u,
					   ov_edid_len)) {
				kvfree(reply);
				kfree(edid_buf);
				return -EFAULT;
			}
			edid_len = ov_edid_len;
		} else if (kms_dev) {
			(void)kms_get_edid(kms_dev, ci.dpy_id, edid_buf,
					   NV_RS_KMS_EDID_MAX_BYTES, &edid_len);
		}
	}
	if (kms_dev) {
		kms_close_device(kms_dev);
		kms_dev = NULL;
	}

	/* shortcut: maxWidth/HeightInPixels (615) and allmCapable (620) stay 0, like the
	 * device caps in this driver's ALLOC_DEVICE reply; fill them once caps are reported.
	 * edid.isNativeDID (615 reply+0x0d9) stays 0: only an EDID passes the header check below.
	 * Exact 580 NvKmsQueryDpyDynamicDataReply starting at +0x818 (0x8910 bytes):
	 * reply+0x000 name[128], reply+0x080 maxPixelClockKHz(u32), reply+0x084 connected(u8),
	 * reply+0x086 physicalDimensions{heightInCM,widthInCM},
	 * reply+0x0ce edid.bufferSize(u16), reply+0x0d0 edid.valid(u8), reply+0x0d1 edid.buffer[]. */
	if (edid_len >= 128u && edid_len <= 2048u) {
		static const u8 edid_hdr[8] = { 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00 };
		u8 csum = 0;
		u32 b;
		bool base_valid = (memcmp(edid_buf, edid_hdr, sizeof(edid_hdr)) == 0);

		for (b = 0; b < 128u && base_valid; b++)
			csum += edid_buf[b];
		if (base_valid && csum == 0u) {
			u16 bsz = (u16)edid_len;

			(void)nv_rs_nvkms_edid_name(edid_buf, edid_len, monitor_name,
						    sizeof(monitor_name));
			reply[0x086u] = edid_buf[22]; /* heightInCM */
			reply[0x087u] = edid_buf[21]; /* widthInCM */
			memcpy(reply + edid_off, &bsz, sizeof(bsz));
			reply[edid_off + 2u] = 1u; /* edid.valid */
			memcpy(reply + edid_buf_off, edid_buf, edid_len);
		}
	}
	cls = nv_rs_connector_class(ci.type);
	if (monitor_name[0])
		snprintf((char *)reply, 128, "%s (%s-%u)", monitor_name, cls.name, type_index);
	else
		snprintf((char *)reply, 128, "%s-%u", cls.name, type_index);
	memcpy(reply + 0x080u, &max_pclk_khz, sizeof(max_pclk_khz));
	reply[0x084u] = connected;
	/* E-EDID 1.4 Table 3.12 requires both values for a physical size. */
	if (!reply[0x086u] || !reply[0x087u])
		memset(reply + 0x086u, 0, 2);

	rc = copy_to_user((u8 __user *)(uintptr_t)p->address + 0x818u, reply, reply_len) ? -EFAULT : 0;
	kvfree(reply);
	kfree(edid_buf);
	return rc;
}

/* Validate stock 580 NvKmsModeValidationParams (176 bytes at req+12) against a candidate timing.
 * Returns true if the mode satisfies all supplied constraints, false otherwise. */
static bool nv_rs_frequency_in_ranges(const u8 *ranges, u64 frequency)
{
	u32 count, i;

	memcpy(&count, ranges + 4u, sizeof(count));
	if (!count)
		return true;
	if (count > 8u)
		return false;
	for (i = 0; i < count; i++) {
		u32 high, low;

		memcpy(&high, ranges + 8u + i * 8u, sizeof(high));
		memcpy(&low, ranges + 12u + i * 8u, sizeof(low));
		/* ValidateMode uses strict bounds and a rounded one-percent tolerance. */
		if (frequency > div_u64((u64)low * 99u + 50u, 100u) &&
		    frequency < div_u64((u64)high * 101u + 50u, 100u))
			return true;
	}
	return false;
}

static bool nv_rs_modeset_check_mode_validation(const u8 *mv,
						const u8 *resolved_syncs,
						const struct nv_rs_nvkms_mode_timing *mt,
						u64 pclk_hz, u32 refresh_mhz,
						bool hdmi3d,
						const char **out_reason)
{
	u32 stereo_mode, dsc_mode, dsc_bpp, overrides;
	u64 hsync_hz;
	bool h_ok, v_ok;

	if (out_reason)
		*out_reason = NULL;
	if (!mv || !resolved_syncs || !mt || mt->htotal == 0 || mt->vtotal == 0)
		return false;
	/* Stock ValidateModeTimings (nvkms-modepool.c:1535-1539): unconditionally
	 * reject interlaced frame-packed HDMI 3D modes. Stock's reason string ends
	 * with a period so LogModeValidationEnd (nvkms-modepool.c:917-929) emits
	 * "supported..\n". */
	if (hdmi3d && (mt->flags & 0x10u)) {
		if (out_reason)
			*out_reason = "Interlaced frame packed HDMI 3D modes are not supported.";
		return false;
	}
	if (nv_rs_nvkms_mode_validate(mt, 16384u, 16384u, 2400000u) != 0)
		return false;

	/* NvKmsModeValidationParams offsets (stock 580 nvkms-api.h):
	 * +4 stereoMode(u32), +12 validSyncs { +0 ignoreEdid(u8), +4 horizSyncHz(72 B),
	 * +76 vertRefreshHz1k(72 B) }, +160 dscMode(u32), +164 dscOverrideBitsPerPixelX16(u32). */
	memcpy(&stereo_mode, mv + 4u, 4);
	memcpy(&overrides, mv + 8u, 4);
	memcpy(&dsc_mode, mv + 160u, 4);
	memcpy(&dsc_bpp, mv + 164u, 4);
	if (stereo_mode != 0u || dsc_mode > 2u)
		return false;
	if (dsc_bpp != 0u && (dsc_bpp < 128u || dsc_bpp > 512u))
		return false;

	/* Clock per horizontal period, rounded as in stock axb_div_c(pixelClockHz, 1, hTotal).
	 * Enforce only resolved, validated client sync ranges (CLIENT_BEFORE_EDID, or
	 * CLIENT_AFTER_EDID when it won priority); deferring EDID/conservative enforcement
	 * is intentional (stock divergence SD-4863). */
	hsync_hz = (pclk_hz <= (~(u64)0) - (u64)(mt->htotal / 2u)) ?
		   div_u64(pclk_hz + (u64)(mt->htotal / 2u), mt->htotal) :
		   div_u64(pclk_hz, mt->htotal);
	h_ok = (overrides & (1u << 2)) ||
	       !nvkms_sync_source_is_client(resolved_syncs + 4u) ||
	       nv_rs_frequency_in_ranges(resolved_syncs + 4u, hsync_hz);
	v_ok = (overrides & (1u << 3)) ||
	       !nvkms_sync_source_is_client(resolved_syncs + 76u) ||
	       nv_rs_frequency_in_ranges(resolved_syncs + 76u, refresh_mhz);
	return h_ok && v_ok;
}

/* Encode nv_rs_nvkms_mode_timing into NvModeTimings (580.178.04,
 * src/common/unix/common/inc/nv_mode_timings.h). _nv000614kms clears 48
 * bytes and stores sizeMM.w and sizeMM.h at 0x1e and 0x20, respectively. */
static void nv_rs_modeset_encode_nv_mode_timings(u8 dst[48],
						 const struct nv_rs_nvkms_mode_timing *mt,
						 u32 abi)
{
	/* R580 _nv000614kms and R615 use the rounded 10 kHz clock. R620
	 * NVT_TIMINGtoNvModeTimings uses kHz but still tests VGA in 10 kHz. */
	u32 pclk_10khz = (mt->pixel_clock_khz + 5u) / 10u;
	u64 pclk_hz = abi == NV_RS_KMS_CLIENT_620 ? (u64)mt->pixel_clock_khz * 1000ULL :
						    (u64)pclk_10khz * 10000ULL;
	u32 refresh_mhz = mt->refresh_mhz;
	u16 hv = (u16)mt->hdisplay;
	u16 hss = (u16)mt->hsync_start;
	u16 hse = (u16)mt->hsync_end;
	u16 ht = (u16)mt->htotal;
	u16 vv = (u16)mt->vdisplay;
	u16 vss = (u16)mt->vsync_start;
	u16 vse = (u16)mt->vsync_end;
	u16 vt = (u16)mt->vtotal;
	u8 interlaced = (mt->flags & 0x10u) ? 1u : 0u;

	/* R580 NVT_TIMINGtoNvModeTimings doubles the whole lines per field.
	 * Keep the half-lines in the timing used for refresh calculations. */
	if (interlaced)
		vt &= ~1u;
	/* IsEdid640x480_60_NVT_TIMING restores the precise VGA clock. */
	if (pclk_10khz == 2518u && (mt->flags & 0x1fu) == 0x0au &&
	    hv == 640 && hss == 656 && hse == 752 && ht == 800 &&
	    vv == 480 && vss == 490 && vse == 492 && vt == 525 &&
	    (refresh_mhz == 60000u || refresh_mhz == 59940u)) {
		pclk_hz = 25175000ULL;
		refresh_mhz = 59940u;
	}
	memset(dst, 0, 48);
	memcpy(dst + 0u, &pclk_hz, 8);
	memcpy(dst + 8u, &refresh_mhz, 4);
	memcpy(dst + 12u, &hv, 2);
	memcpy(dst + 14u, &hss, 2);
	memcpy(dst + 16u, &hse, 2);
	memcpy(dst + 18u, &ht, 2);
	memcpy(dst + 22u, &vv, 2);
	memcpy(dst + 24u, &vss, 2);
	memcpy(dst + 26u, &vse, 2);
	memcpy(dst + 28u, &vt, 2);
	memcpy(dst + 30u, mt->image_size_mm, sizeof(mt->image_size_mm));
	dst[34] = interlaced;
	dst[36] = (mt->flags & 0x01u) ? 1u : 0u; /* hSyncPos */
	dst[37] = (mt->flags & 0x02u) ? 1u : 0u; /* hSyncNeg */
	dst[38] = (mt->flags & 0x04u) ? 1u : 0u; /* vSyncPos */
	dst[39] = (mt->flags & 0x08u) ? 1u : 0u; /* vSyncNeg */
}

/* The display that a request names (nv_rs_modeset_dpy_index_locked), with a reference on its device that the caller
 * gives back with kms_close_device(), or NULL. */
static struct nv_rs_kms_device *nv_rs_modeset_get_dpy(struct nv_rs_modeset_file *f, u32 device_handle,
						      u32 disp_handle, u32 dpy_id,
						      struct nv_rs_kms_connector_info *out_ci)
{
	struct nv_rs_kms_device *kms_dev = NULL;
	struct nv_rs_kms_device_slot *dev;
	int index;

	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, device_handle);
	index = nv_rs_modeset_dpy_index_locked(dev, disp_handle, dpy_id);
	if (index >= 0) {
		*out_ci = dev->conns[index];
		kms_dev = kms_dev_get(dev->kms_dev);
	}
	mutex_unlock(&f->lock);
	return kms_dev;
}

/* NvKmsDpyOutputColorParams, 16 bytes behind modeValidation in both VALIDATE_MODE requests since 615: format,
 * formatSpecified at +4, bpc at +8, bpcSpecified at +12. */
#define NV_RS_KMS_OUTPUT_COLOR_AT                  (12u + 176u)

/* 615's ValidateDpyOutputColor: a mode is not valid when the output cannot have the color the client asks for with it.
 * nvdriver's outputs are RGB with 8 or 10 bits per component (stock divergence SD-3536), and the link has to carry
 * the mode with the depth asked for. */
static bool nv_rs_modeset_output_color_valid(struct nv_rs_kms_device *kms_dev,
					     const struct nv_rs_kms_connector_info *ci,
					     const u8 *edid, u32 edid_len, const u8 color[16],
					     const struct nv_rs_nvkms_mode_timing *mt)
{
	struct nv_rs_kms_mode_timings mode;
	struct nv_rs_kms_dp_sink sink;
	int bpc = nv_rs_nvkms_output_bpc(edid, edid_len, nv_rs_connector_signal(ci) == 3u /* DP */, color);
	int rc;

	if (bpc <= 0)
		return bpc == 0;
	if (bpc == 10 && ca_use_rgb8(kms_dev, ci->dpy_id, ci->type))
		return false;
	BUILD_BUG_ON(offsetof(struct nv_rs_nvkms_mode_timing, width_mm) != sizeof(mode));
	memcpy(&mode, mt, sizeof(mode));
	mutex_lock(&nv_rs_kms_lock);
	kms_dp_sink_load(kms_dev, ci->dpy_id, &sink);
	rc = kms_validate_mode_locked(kms_dev, ci->dpy_id, ci->type, ci->sor_index, &mode, &sink, bpc == 10);
	mutex_unlock(&nv_rs_kms_lock);
	return rc == 0;
}

struct nv_rs_modeset_validate_ctx {
	u8 *req_buf;
	u8 *edid_buf;
	u8 *reply;
	char *info_buf;
	struct nv_rs_kms_device *kms_dev;
	struct nv_rs_kms_connector_info ci;
	u32 edid_len;
	u32 edid_limits[4];
	u32 core_class;
	u32 info_size;
	u32 info_len_written;
	u64 p_info;
};

/*
 * Stock InfoStringDoneUserCommon + nvKmsIoctl reply copyout + nvkms_ioctl_common
 * (nvkms.c:1933-1963, 5195-5222; nvidia-modeset-linux.c:1495-1515):
 * on any pInfoString copy residual (or NULL when bytes are due), zero the
 * reply's infoStringLenWritten, still attempt the main reply copy, and map any
 * failed dispatch/copyout to -EPERM.
 */
static long nv_rs_modeset_copy_validate_reply(u64 req_addr, u32 req_len,
					      u8 *reply, u32 reply_len,
					      u32 info_len_off,
					      u64 p_info, const char *info_buf,
					      u32 info_len, bool proc_ok)
{
	bool ok = proc_ok;

	if (info_buf && info_len > 0u) {
		if (!p_info ||
		    copy_to_user((void __user *)(uintptr_t)p_info, info_buf, info_len)) {
			u32 zero = 0u;

			memcpy(reply + info_len_off, &zero, sizeof(zero));
			ok = false;
		}
	}
	if (copy_to_user((u8 __user *)(uintptr_t)req_addr + req_len, reply, reply_len))
		ok = false;
	return ok ? 0 : -EPERM;
}

/* Shared prep for VALIDATE_MODE_INDEX (cmd 7) and VALIDATE_MODE (cmd 8): preserves
 * pre-existing -EINVAL/-EFAULT/-ENOMEM returns on envelope validation, request copy,
 * and kernel allocations (stock divergence SD-4863). */
static long nv_rs_modeset_validate_begin(struct nv_rs_modeset_file *f,
					 const struct nv_rs_kms_ioctl_params *p,
					 bool is_index, u32 abi,
					 u32 req_len, u32 reply_len,
					 struct nv_rs_modeset_validate_ctx *ctx)
{
	u32 dev_h = 0, disp_h = 0, dpy_id = 0;
	int rc;

	memset(ctx, 0, sizeof(*ctx));
	if (!p->address || p->size != req_len + reply_len)
		return -EINVAL;
	ctx->req_buf = kzalloc(req_len, GFP_KERNEL);
	if (!ctx->req_buf)
		return -ENOMEM;
	if (copy_from_user(ctx->req_buf, (const void __user *)(uintptr_t)p->address, req_len)) {
		kfree(ctx->req_buf);
		ctx->req_buf = NULL;
		return -EFAULT;
	}
	memcpy(&dev_h, ctx->req_buf + 0u, 4);
	memcpy(&disp_h, ctx->req_buf + 4u, 4);
	memcpy(&dpy_id, ctx->req_buf + 8u, 4);
	disp_h = nv_rs_kms_client_disp(f, disp_h);
	if (is_index)
		rc = nv_rs_nvkms_validate_mode_index(p->address, p->size,
						     abi != NV_RS_KMS_CLIENT_580,
						     dev_h, disp_h, dpy_id);
	else
		rc = nv_rs_nvkms_validate_mode(p->address, p->size, abi,
					       dev_h, disp_h, dpy_id);
	if (!rc)
		rc = nvkms_parse_info_string_req(ctx->req_buf, req_len,
						 &ctx->info_size, &ctx->p_info);
	if (rc) {
		kfree(ctx->req_buf);
		ctx->req_buf = NULL;
		return rc;
	}
	ctx->reply = kzalloc(reply_len, GFP_KERNEL);
	if (!ctx->reply) {
		kfree(ctx->req_buf);
		ctx->req_buf = NULL;
		return -ENOMEM;
	}
	ctx->kms_dev = nv_rs_modeset_get_dpy(f, dev_h, disp_h, dpy_id, &ctx->ci);
	if (!ctx->kms_dev)
		return 0;

	ctx->edid_buf = kzalloc(NV_RS_KMS_EDID_MAX_BYTES, GFP_KERNEL);
	if (!ctx->edid_buf) {
		kms_close_device(ctx->kms_dev);
		ctx->kms_dev = NULL;
		kfree(ctx->reply);
		ctx->reply = NULL;
		kfree(ctx->req_buf);
		ctx->req_buf = NULL;
		return -ENOMEM;
	}
	ctx->core_class = ctx->kms_dev->caps.core_channel_class;
	(void)kms_get_edid(ctx->kms_dev, ctx->ci.dpy_id, ctx->edid_buf,
			   NV_RS_KMS_EDID_MAX_BYTES, &ctx->edid_len);
	(void)nv_rs_nvkms_edid_sync_limits(ctx->edid_buf, ctx->edid_len, ctx->edid_limits);
	return 0;
}

/* Allocates the optional pInfoString staging buffer for both VALIDATE_MODE handlers,
 * releasing all ctx resources (including a live kms_dev ref in cmd 8) on OOM
 * (stock divergence SD-4863: returns -ENOMEM instead of stock -EPERM). */
static int nv_rs_modeset_validate_alloc_info(struct nv_rs_modeset_validate_ctx *ctx)
{
	if (ctx->info_size == 0u)
		return 0;
	ctx->info_buf = kzalloc(ctx->info_size, GFP_KERNEL);
	if (ctx->info_buf)
		return 0;
	if (ctx->kms_dev) {
		kms_close_device(ctx->kms_dev);
		ctx->kms_dev = NULL;
	}
	kfree(ctx->edid_buf);
	ctx->edid_buf = NULL;
	kfree(ctx->req_buf);
	ctx->req_buf = NULL;
	kfree(ctx->reply);
	ctx->reply = NULL;
	return -ENOMEM;
}

static long nv_rs_modeset_validate_finish(const struct nv_rs_kms_ioctl_params *p,
					  u32 req_len, u32 reply_len, u32 info_len_off,
					  struct nv_rs_modeset_validate_ctx *ctx,
					  bool proc_ok)
{
	long rc;

	kfree(ctx->edid_buf);
	kfree(ctx->req_buf);
	rc = nv_rs_modeset_copy_validate_reply(p->address, req_len,
					       ctx->reply, reply_len, info_len_off,
					       ctx->p_info, ctx->info_buf,
					       ctx->info_len_written, proc_ok);
	kfree(ctx->info_buf);
	kfree(ctx->reply);
	return rc;
}

static long nv_rs_modeset_validate_mode_index(struct nv_rs_modeset_file *f,
					      const struct nv_rs_kms_ioctl_params *p)
{
	struct nv_rs_modeset_validate_ctx ctx;
	struct nv_rs_nvkms_mode_timing mt;
	u8 wire_timings[48];
	u32 mode_idx = 0;
	int mrc;
	long rc;
	bool color_ok;
	/* 615 inserts a 16-byte dpyOutputColor before modeIndex, so its reply starts at
	 * +0xe0; inside the reply only yuv420Mode moved (in 620), and it stays 0 (NONE) here. */
	const u32 abi = READ_ONCE(f->abi);
	const bool since_615 = abi != NV_RS_KMS_CLIENT_580;
	const u32 req_len = since_615 ? 0xe0u : 0xd0u;

	rc = nv_rs_modeset_validate_begin(f, p, true, abi, req_len, 0x200u, &ctx);
	if (rc)
		return rc;
	if (!ctx.kms_dev)
		return nv_rs_modeset_validate_finish(p, req_len, 0x200u,
						     NVKMS_VAL_IDX_REP_INFO_LEN, &ctx, false);

	/* Stock NvKmsValidateModeIndexRequest: modeValidation is 176 B at +12; modeIndex is
	 * the u32 20 bytes before the reply (580 +0xbc, 615 +0xcc). */
	memcpy(&mode_idx, ctx.req_buf + req_len - 20u, 4);
	memset(&mt, 0, sizeof(mt));
	mrc = nv_rs_nvkms_mode_from_edid(ctx.edid_buf, ctx.edid_len, mode_idx, &mt);
	color_ok = mrc == 0 &&
		   (!since_615 ||
		    nv_rs_modeset_output_color_valid(ctx.kms_dev, &ctx.ci,
						     ctx.edid_buf, ctx.edid_len,
						     ctx.req_buf + NV_RS_KMS_OUTPUT_COLOR_AT,
						     &mt));
	kms_close_device(ctx.kms_dev);
	ctx.kms_dev = NULL;

	/* Exact 580/615/620 NvKmsValidateModeIndexReply (512 bytes):
	 * +0 end(u8), +1 valid(u8), +8 NvKmsMode { timings(48 B), name[32] },
	 * +88 validSyncs(148 B), +236 preferredMode(u8), +237 description[64],
	 * +304 source(u32), +308 infoStringLenWritten(u32), +312 modeUsage(192 B). */
	if (mrc == 0) {
		u32 source = mt.source;
		u64 wire_pclk_hz = 0;
		u32 wire_refresh_mhz = 0;
		bool valid;

		if (nv_rs_modeset_validate_alloc_info(&ctx))
			return -ENOMEM;
		nv_rs_modeset_encode_nv_mode_timings(wire_timings, &mt, abi);
		memcpy(&wire_pclk_hz, wire_timings + 0u, sizeof(wire_pclk_hz));
		memcpy(&wire_refresh_mhz, wire_timings + 8u, sizeof(wire_refresh_mhz));
		nvkms_fill_valid_syncs(ctx.reply + NVKMS_VAL_IDX_REP_VALID_SYNCS,
				       ctx.req_buf + 12u + NVKMS_MV_VALID_SYNCS_OFF,
				       ctx.edid_limits);
		valid = color_ok &&
			nv_rs_modeset_check_mode_validation(ctx.req_buf + 12u,
							    ctx.reply + NVKMS_VAL_IDX_REP_VALID_SYNCS,
							    &mt, wire_pclk_hz, wire_refresh_mhz,
							    false, NULL);
		ctx.reply[0] = 0u; /* end = FALSE */
		ctx.reply[1] = valid ? 1u : 0u;
		ctx.reply[236] = mt.preferred ? 1u : 0u;
		/* 580 _nv003280kms copies the CTA description even on failed
		 * validation. _nv003297kms leaves the VGA VIC without a CEA format. */
		if (mt.cta_vic > 1u)
			scnprintf((char *)(ctx.reply + 237u), 64,
				  "CTA-861G:#%3u:%5ux%4ux%3u.%03uHz/%c",
				  mt.cta_vic, mt.hdisplay, mt.vdisplay,
				  mt.refresh_mhz / 1000u, mt.refresh_mhz % 1000u,
				  (mt.flags & 0x10u) ? 'I' : 'P');
		memcpy(ctx.reply + 304u, &source, sizeof(source));
		/* 580 _nv003280kms and 620 nvValidateModeIndex return the selected
		 * timing and name even when validation fails. */
		memcpy(ctx.reply + 8u, wire_timings, sizeof(wire_timings));
		scnprintf((char *)(ctx.reply + 8u + 48u), 32, "%ux%u",
			  mt.hdisplay, mt.vdisplay);
		nvkms_fill_validate_reply_tail(
			ctx.reply, NVKMS_VAL_IDX_REP_INFO_LEN, NVKMS_VAL_IDX_REP_MODE_USAGE,
			ctx.req_buf + 12u, ctx.core_class, valid, wire_timings,
			ctx.info_buf, ctx.info_size, true,
			!color_ok ? "Requested output color is unsupported" :
				    "Mode validation constraints failed",
			&ctx.info_len_written);
	} else {
		ctx.reply[0] = 1u; /* end = TRUE */
		ctx.reply[1] = 0u; /* valid = FALSE */
	}

	return nv_rs_modeset_validate_finish(p, req_len, 0x200u,
					     NVKMS_VAL_IDX_REP_INFO_LEN, &ctx, true);
}

static long nv_rs_modeset_validate_mode(struct nv_rs_modeset_file *f,
					const struct nv_rs_kms_ioctl_params *p)
{
	struct nv_rs_modeset_validate_ctx ctx;
	struct nv_rs_nvkms_mode_timing mt;
	struct nvkms_wire_mode_timings wt;
	/* 615 inserts a 16-byte dpyOutputColor between modeValidation and mode; 620 adds yuv420Mode at the end of the
	 * reply, 0 (NONE) here. */
	const u32 abi = READ_ONCE(f->abi);
	const u32 mode_at = abi == NV_RS_KMS_CLIENT_580 ? 0xc0u : 0xd0u;
	const u32 req_len = mode_at + 0x60u;
	const u32 reply_len = abi == NV_RS_KMS_CLIENT_620 ? 0x168u : 0x160u;
	bool timings_valid, color_valid, valid;
	long rc;

	rc = nv_rs_modeset_validate_begin(f, p, false, abi, req_len, reply_len, &ctx);
	if (rc)
		return rc;
	if (!ctx.kms_dev)
		return nv_rs_modeset_validate_finish(p, req_len, reply_len,
						     NVKMS_VAL_MODE_REP_INFO_LEN, &ctx, false);

	if (nv_rs_modeset_validate_alloc_info(&ctx))
		return -ENOMEM;

	/* Stock NvKmsValidateModeRequest: modeValidation at +12 (176 B), mode (NvKmsMode: 48 B
	 * NvModeTimings + 32 B name) at mode_at, infoStringSize and pInfoString after it. */
	memset(&mt, 0, sizeof(mt));
	nvkms_read_wire_mode_timings(ctx.req_buf + mode_at, &wt);
	{
		u64 pclk_khz = nvkms_hz_to_khz(wt.pclk_hz);

		mt.pixel_clock_khz = (pclk_khz > 2400000ULL) ? 0u : (u32)pclk_khz;
	}
	mt.refresh_mhz = wt.refresh_mhz;
	mt.hdisplay = wt.hvisible;
	mt.hsync_start = wt.hsync_start;
	mt.hsync_end = wt.hsync_end;
	mt.htotal = wt.htotal;
	mt.vdisplay = wt.vvisible;
	mt.vsync_start = wt.vsync_start;
	mt.vsync_end = wt.vsync_end;
	mt.vtotal = wt.vtotal;
	if (ctx.req_buf[mode_at + 34u])
		mt.flags |= 0x10u;
	if (ctx.req_buf[mode_at + 36u])
		mt.flags |= 0x01u;
	if (ctx.req_buf[mode_at + 37u])
		mt.flags |= 0x02u;
	if (ctx.req_buf[mode_at + 38u])
		mt.flags |= 0x04u;
	if (ctx.req_buf[mode_at + 39u])
		mt.flags |= 0x08u;

	{
		const char *reject_reason = NULL;

		nvkms_fill_valid_syncs(ctx.reply + NVKMS_VAL_MODE_REP_VALID_SYNCS,
				       ctx.req_buf + 12u + NVKMS_MV_VALID_SYNCS_OFF,
				       ctx.edid_limits);
		timings_valid = (mt.pixel_clock_khz != 0u) &&
				nv_rs_modeset_check_mode_validation(ctx.req_buf + 12u,
								    ctx.reply + NVKMS_VAL_MODE_REP_VALID_SYNCS,
								    &mt, wt.pclk_hz, mt.refresh_mhz,
								    ctx.req_buf[mode_at + 40u] != 0u,
								    &reject_reason);
		color_valid = true;
		if (timings_valid && abi != NV_RS_KMS_CLIENT_580 &&
		    (ctx.req_buf[NV_RS_KMS_OUTPUT_COLOR_AT + 4u] ||
		     ctx.req_buf[NV_RS_KMS_OUTPUT_COLOR_AT + 12u]))
			color_valid = nv_rs_modeset_output_color_valid(
				ctx.kms_dev, &ctx.ci, ctx.edid_buf, ctx.edid_len,
				ctx.req_buf + NV_RS_KMS_OUTPUT_COLOR_AT, &mt);
		kms_close_device(ctx.kms_dev);
		ctx.kms_dev = NULL;

		/* Exact 580/615/620 NvKmsValidateModeReply:
		 * +0 valid(u8), +4 validSyncs(148 B), +152 infoStringLenWritten(u32),
		 * +160 modeUsage(192 B). */
		valid = timings_valid && color_valid;
		ctx.reply[0] = valid ? 1u : 0u;
		nvkms_fill_validate_reply_tail(
			ctx.reply, NVKMS_VAL_MODE_REP_INFO_LEN, NVKMS_VAL_MODE_REP_MODE_USAGE,
			ctx.req_buf + 12u, ctx.core_class, valid, ctx.req_buf + mode_at,
			ctx.info_buf, ctx.info_size, false,
			!timings_valid ? (reject_reason ? reject_reason :
					  "Mode validation constraints failed") :
					 "Requested output color is unsupported",
			&ctx.info_len_written);
	}

	return nv_rs_modeset_validate_finish(p, req_len, reply_len,
					     NVKMS_VAL_MODE_REP_INFO_LEN, &ctx, true);
}

struct nv_rs_kms_set_mode_targets {
	u32 heads;
	u32 dpys[4];
};

/* R580 NvKmsSetModeParams has the same layout on 32- and 64-bit clients. */
enum {
	NV_RS_SET_MODE_REQ_SIZE = 155992u,
	NV_RS_SET_MODE_REPLY_SIZE = 15944u,
	NV_RS_SET_MODE_DISP_SIZE = 0x4c28u,
};

/* Read the complete R580 request exactly once, including unused fields.
 * Only the target masks need to survive the copy. The first chunk includes
 * four bytes after the header, and the last includes eight trailing bytes.
 * R580 nvKmsIoctl returns FALSE on allocation, user copy or validation
 * failure. nvkms_ioctl_common maps that to -EPERM (nvidia-modeset-linux.c). */
static int nv_rs_modeset_read_set_mode_targets(const u8 __user *src, u8 *buf,
					       struct nv_rs_kms_set_mode_targets *targets)
{
	u32 sd, offset = 12u;

	for (sd = 0; sd < 8u; sd++) {
		u32 start = 16u + sd * NV_RS_SET_MODE_DISP_SIZE;
		u32 end = sd == 7u ? NV_RS_SET_MODE_REQ_SIZE : start + NV_RS_SET_MODE_DISP_SIZE;
		const u8 *disp = buf + (start - offset);
		u32 head;

		if (copy_from_user(buf, src + offset, end - offset))
			return -EPERM;
		memcpy(&targets[sd].heads, disp, sizeof(u32));
		/* dpyIdList starts NvKmsSetModeOneHeadRequest. */
		for (head = 0; head < 4u; head++)
			memcpy(&targets[sd].dpys[head], disp + 8u + head * 0x1308u, sizeof(u32));
		offset = end;
	}
	return 0;
}

/* The existing head query with no layers tests for any overlapping
 * modeset grant. A commit needs all requested IDs, or any grant at all
 * to disable a head. The owner lock keeps the grants stable throughout. */
static bool nv_rs_modeset_commit_head_allowed_locked(const struct nv_rs_modeset_file *f,
						     u32 rm_device_id, u32 sd, u32 head, u32 dpys)
{
	do {
		u32 mask = dpys ? dpys & -dpys : ~0u;

		if (!nv_rs_nvkms_perm_has_head((u64)(uintptr_t)f, rm_device_id, sd, head, mask, 0u))
			return false;
		dpys &= ~mask;
	} while (dpys);
	return true;
}

/* R580 nvSetDispModeEvo -> ValidateRequest, _nv003237kms at 0x5ab64.
 * Check every requested display and head, even after an earlier failure.
 * The caller holds nv_rs_modeset_owner_lock and f->lock. A
 * delegated MODESET commit needs to check individual grants. */
static int nv_rs_modeset_set_mode_targets(const struct nv_rs_kms_device_slot *dev,
					 const struct nv_rs_kms_set_mode_targets *targets,
					 u32 disps, u8 *reply, const struct nv_rs_modeset_file *grantee)
{
	u32 valid_dpys = 0, sd, i;
	int rc = 0;

	for (i = 0; i < dev->num_conns && i < NV_RS_KMS_MAX_CONNECTORS; i++)
		valid_dpys |= dev->conns[i].dpy_id;

	if (disps & ~0xffu) {
		*(u32 *)reply = 1u; /* INVALID_REQUESTED_DISPS_BITMASK */
		rc = -EPERM;
	}
	for (sd = 0; sd < 8u; sd++) {
		/* NvKmsSetModeOneDispReply stride in nvkms-api.h. */
		u8 *out = reply + 8u + sd * 0x7c8u;
		u32 heads, head;

		if (!(disps & (1u << sd)))
			continue;
		if (sd >= dev->num_disps) {
			*(u32 *)reply = 1u;
			rc = -EPERM;
			continue;
		}
		heads = targets[sd].heads;
		if (heads & ~0xfu) {
			*(u32 *)out = 1u; /* INVALID_REQUESTED_HEADS_BITMASK */
			rc = -EPERM;
		}
		for (head = 0; head < 4u; head++) {
			u32 *status = (u32 *)(out + 8u + head * 0x1f0u);
			u32 dpys;

			if (!(heads & (1u << head)))
				continue;
			if (head >= dev->num_heads) {
				*(u32 *)out = 1u;
				rc = -EPERM;
				continue;
			}
			dpys = targets[sd].dpys[head];
			if (grantee && !nv_rs_modeset_commit_head_allowed_locked(grantee, dev->rm_device_id,
									    sd, head, dpys)) {
				*status = 7u; /* INVALID_PERMISSIONS */
				rc = -EPERM;
				continue;
			}
			if (!dpys)
				continue;
			if (!dev->conns_valid) {
				/* Keep checking targets. A known invalid display or
				 * head takes precedence and needs its status copied. */
				if (!rc)
					rc = -ENODEV;
				continue;
			}
			if (dpys & ~valid_dpys) {
				*status = 2u; /* INVALID_DPY */
				rc = -EPERM;
			}
		}
	}
	return rc;
}

/* Caller holds nv_rs_modeset_owner_lock and f->lock. */
static int nv_rs_modeset_set_mode_access_locked(struct nv_rs_modeset_file *f,
					       const struct nv_rs_kms_device_slot *dev, u32 abi,
					       bool *limited)
{
	if (!dev || f->abi != abi)
		return -EINVAL;
	/* AssignFullNvKmsPermissions covers both the owner and SUB_OWNER. */
	*limited = false;
	if (nv_rs_modeset_is_owner_locked(f, dev))
		return 0;
	if (nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 3u /* SUB_OWNER */))
		return 0;
	*limited = nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 2u /* MODESET */);
	return *limited ? 0 : -EPERM;
}

static long nv_rs_modeset_set_mode(struct nv_rs_modeset_file *f,
				   const struct nv_rs_kms_ioctl_params *p)
{
	const u32 abi = READ_ONCE(f->abi);
	const u8 __user *src = (const u8 __user *)(uintptr_t)p->address;
	struct nv_rs_kms_set_mode_targets targets[8];
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_device *kms_dev = NULL;
	u8 *buf = NULL, *reply = NULL;
	u32 header[3]; /* deviceHandle, commit + padding, requestedDispsBitMask */
	bool limited;
	int rc;

	if (!p->address || p->size != nv_rs_nvkms_param_size(NV_RS_KMS_CMD_SET_MODE, abi))
		return -EINVAL;
	if (copy_from_user(header, src, sizeof(header)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_set_mode(p->address, p->size, abi, header[0], header[2]);
	if (rc)
		return rc;

	/* Only R580 uses the target and reply layout above. Reject unauthorized
	 * requests before allocating a display-sized buffer or reading the body. */
	if (abi == NV_RS_KMS_CLIENT_580) {
		mutex_lock(&nv_rs_modeset_owner_lock);
		mutex_lock(&f->lock);
		dev = nv_rs_modeset_find_device_locked(f, header[0]);
		rc = nv_rs_modeset_set_mode_access_locked(f, dev, abi, &limited);
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		if (rc)
			return rc;

		buf = kvmalloc(NV_RS_SET_MODE_DISP_SIZE + 8u, GFP_KERNEL_ACCOUNT);
		if (!buf)
			return -EPERM;
		rc = nv_rs_modeset_read_set_mode_targets(src, buf, targets);
		if (rc)
			goto out;
		memset(buf, 0, NV_RS_SET_MODE_REPLY_SIZE);
	}

	/* Check the current slot and permissions after any user copy. The slot
	 * still describes invalid targets when removal refuses a new KMS ref. */
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, header[0]);
	rc = nv_rs_modeset_set_mode_access_locked(f, dev, abi, &limited);
	if (!rc && abi == NV_RS_KMS_CLIENT_580) {
		reply = buf;
		rc = nv_rs_modeset_set_mode_targets(dev, targets, header[2], reply,
						    limited && (u8)header[1] ? f : NULL);
	}
	if (!rc) {
		kms_dev = kms_dev_get(dev->kms_dev);
		if (!kms_dev)
			rc = -ENODEV;
		else if (abi != NV_RS_KMS_CLIENT_580 &&
			 (!dev->num_disps || (header[2] & ~((1u << dev->num_disps) - 1u))))
			rc = -EINVAL;
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);

	if (!rc) {
		mutex_lock(&nv_rs_kms_lock);
		/* Commits still require DRM atomic/KAPI. Never acknowledge
		 * a chardev modeset that has not been applied. */
		if ((u8)header[1] || !kms_dev->disp_bar0 || !kms_dev->hw_channels_ready ||
		    !kms_dev->core_pb.cpu_va)
			rc = -ENODEV;
		mutex_unlock(&nv_rs_kms_lock);
	}
	if (kms_dev)
		kms_close_device(kms_dev);

	/* Stock nvKmsIoctl also copies out a failed validation's status.
	 * A user fault must never retain a KMS reference during removal. */
	if (reply && (rc == 0 || rc == -EPERM) &&
	    copy_to_user((u8 __user *)(uintptr_t)p->address + NV_RS_SET_MODE_REQ_SIZE,
			 reply, NV_RS_SET_MODE_REPLY_SIZE))
		rc = -EPERM;
out:
	kvfree(buf);
	return rc;
}

/*
 * The heads that a client's pFlipHead array names, as a mask. FlipPrepUser copies the complete array, so all entries
 * come from one snapshot; the layer and LUT payload of an entry stays opaque until FLIP can commit. ValidateFlipHeads
 * (_nv000399kms) rejects repeated (sd, head) pairs even on a validation-only flip. Only subdevice 0 exists here, and
 * 620 dropped the leading sd. An entry that names no such head leaves the mask empty: the caller refuses it when it
 * compares the mask with the device's heads.
 */
static int nv_rs_modeset_read_flip_heads(u64 p_flip_head, u32 num_flip_heads, u32 entry_size, bool has_sd,
					 u32 *out_heads)
{
	size_t bytes = (size_t)num_flip_heads * entry_size;
	u32 i, heads = 0;
	u8 *entries;

	*out_heads = 0;
	entries = kvzalloc(bytes, GFP_KERNEL);
	if (!entries)
		return -ENOMEM;
	if (copy_from_user(entries, (const void __user *)(uintptr_t)p_flip_head, bytes)) {
		kvfree(entries);
		return -EFAULT;
	}
	for (i = 0; i < num_flip_heads; i++) {
		u32 hdr[2]; /* NvKmsFlipRequestOneHead: sd, head; since 620: head, padding */
		u32 head;

		memcpy(hdr, entries + (size_t)i * entry_size, sizeof(hdr));
		head = has_sd ? hdr[1] : hdr[0];
		if ((has_sd && hdr[0] != 0) || head >= NV_RS_KMS_MAX_HEADS || (heads & (1u << head)))
			break;
		heads |= 1u << head;
	}
	kvfree(entries);
	if (i == num_flip_heads)
		*out_heads = heads;
	return 0;
}

static long nv_rs_modeset_flip(struct nv_rs_modeset_file *f,
			       const struct nv_rs_kms_ioctl_params *p)
{
	struct {
		u32 device_handle;
		u32 pad;
		u64 p_flip_head;
		u32 num_flip_heads;
		u8  commit;
		u8  pad2[3];
	} req;
	const u32 abi = READ_ONCE(f->abi);
	struct nv_rs_kms_device_slot *dev;
	bool authorized = false;
	int entry_size, rc;

	if (!p->address || p->size != nv_rs_nvkms_param_size(NV_RS_KMS_CMD_FLIP, abi))
		return -EINVAL;
	if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	entry_size = nv_rs_nvkms_validate_flip(p->address, p->size, abi, req.device_handle, req.p_flip_head,
					       req.num_flip_heads);
	if (entry_size < 0)
		return entry_size;

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = nv_rs_modeset_find_device_locked(f, req.device_handle);
	if (!dev) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	if (nv_rs_modeset_is_owner_locked(f, dev) ||
	    nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 1u /* FLIPPING */) ||
	    nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 2u /* MODESET */) ||
	    nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 3u /* SUB_OWNER */))
		authorized = true;
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);

	if (!authorized)
		return -EPERM;

	{
		struct nv_rs_kms_device *kms_dev = NULL;
		u32 num_heads = 0;
		u32 flip_heads;

		/* Read before the KMS reference: the GPU's removal waits for every one of them, and
		 * a user page that faults or never resolves must not hold it. */
		rc = nv_rs_modeset_read_flip_heads(req.p_flip_head, req.num_flip_heads, entry_size,
						   abi != NV_RS_KMS_CLIENT_620, &flip_heads);
		if (rc)
			return rc;
		if (!nv_rs_modeset_get_device_info(f, req.device_handle, NULL, NULL, &num_heads,
						   &kms_dev) ||
		    !kms_dev) {
			return -ENODEV;
		}
		if (!flip_heads || flip_heads >> num_heads) {
			kms_close_device(kms_dev);
			return -EINVAL;
		}
		mutex_lock(&nv_rs_kms_lock);
		if (!kms_dev->disp_bar0 || !kms_dev->hw_channels_ready ||
		    !kms_dev->core_pb.cpu_va) {
			mutex_unlock(&nv_rs_kms_lock);
			kms_close_device(kms_dev);
			return -ENODEV;
		}
		if (req.commit != 0) {
			/* Full per-head surface flip commit is served via DRM atomic/KAPI;
			 * do not report fake success without programming the requested surface. */
			mutex_unlock(&nv_rs_kms_lock);
			kms_close_device(kms_dev);
			return -ENODEV;
		}
		mutex_unlock(&nv_rs_kms_lock);
		kms_close_device(kms_dev);
	}
	return 0;
}

/* Caller must hold nv_rs_modeset_owner_lock and f->lock in that order. */
static bool nv_rs_modeset_perm_has_dpy_locked(struct nv_rs_modeset_file *f,
					      const struct nv_rs_kms_device_slot *dev,
					      u32 disp_handle, u32 dpy_id)
{
	u32 h, max_heads;

	if (!dev || disp_handle < 1u || disp_handle > dev->num_disps || dpy_id == 0u)
		return false;
	max_heads = dev->num_heads < NV_RS_KMS_MAX_HEADS ? dev->num_heads : NV_RS_KMS_MAX_HEADS;
	for (h = 0u; h < max_heads; h++) {
		if (nv_rs_nvkms_perm_has_head((u64)(uintptr_t)f, dev->rm_device_id,
					      disp_handle - 1u, h, dpy_id, 0u) != 0)
			return true;
	}
	return false;
}

static long nv_rs_modeset_set_dpy_attribute(struct nv_rs_modeset_file *f,
					    const struct nv_rs_kms_ioctl_params *p)
{
	struct {
		u32 device_handle;
		u32 disp_handle;
		u32 dpy_id;
		u32 attr;
		s64 value;
	} req;
	u32 rm_dev_id = 0;
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != 32u)
		return -EINVAL;
	if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	nv_rs_kms_client_dpy_attr(f, &req.disp_handle, &req.attr);
	rc = nv_rs_nvkms_validate_set_dpy_attribute(p->address, p->size, req.device_handle,
						    req.disp_handle, req.dpy_id);
	if (rc)
		return rc;
	if (!nv_rs_modeset_find_conn_type(f, req.device_handle, req.disp_handle,
					  req.dpy_id, &rm_dev_id, NULL))
		return -EINVAL;
	{
		struct nv_rs_nvkms_attr_valid_values vv;

		memset(&vv, 0, sizeof(vv));
		rc = nv_rs_nvkms_dpy_attr_valid(req.attr, &vv);
		if (rc)
			return rc;
		if (!(vv.flags & 2u))
			return -EPERM;
		if (req.value < vv.min_or_mask || req.value > vv.max_val)
			return -EINVAL;
	}
	if (req.attr == 29u) {
		/* NV_KMS_DPY_ATTRIBUTE_DPMS (29): hold owner_lock across authorization,
		 * hardware power control, and readable-state update (lock order:
		 * nv_rs_modeset_owner_lock -> f->lock -> nv_rs_kms_lock). */
		struct nv_rs_kms_device *kms_dev = NULL;
		struct nv_rs_kms_device_slot *dev_slot;
		bool authorized = false;
		s64 old_value = 0;

		mutex_lock(&nv_rs_modeset_owner_lock);
		mutex_lock(&f->lock);
		dev_slot = nv_rs_modeset_find_device_locked(f, req.device_handle);
		if (dev_slot &&
		    (nv_rs_modeset_is_owner_locked(f, dev_slot) ||
		     nv_rs_modeset_perm_has_dpy_locked(f, dev_slot, req.disp_handle,
						       req.dpy_id))) {
			authorized = true;
			kms_dev = dev_slot->kms_dev;
		}
		if (!authorized) {
			mutex_unlock(&f->lock);
			mutex_unlock(&nv_rs_modeset_owner_lock);
			return -EPERM;
		}
		if (!kms_dev) {
			mutex_unlock(&f->lock);
			mutex_unlock(&nv_rs_modeset_owner_lock);
			return -ENODEV;
		}
		/* Serialize DPMS with kms_hw_commit_head() (lock order: owner -> f->lock -> commit_lock). */
		mutex_lock(&kms_dev->commit_lock);
		rc = nv_rs_nvkms_dpy_attr_get(rm_dev_id, req.dpy_id, 29u, &old_value);
		/* Recorded first: with no room left for the value, the monitor's power must not change. Putting the
		 * old value back cannot fail: its entry exists by then, or it is the default and frees the new one. */
		if (!rc)
			rc = nv_rs_nvkms_dpy_attr_set(rm_dev_id, req.dpy_id, 29u, req.value);
		if (!rc) {
			rc = kms_set_monitor_power_gsp(kms_dev, req.dpy_id, req.value == 0);
			if (rc)
				(void)nv_rs_nvkms_dpy_attr_set(rm_dev_id, req.dpy_id, 29u, old_value);
		}
		mutex_unlock(&kms_dev->commit_lock);
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		if (rc)
			return rc;
		if (copy_to_user((u8 __user *)(uintptr_t)p->address + 24u, &zero, sizeof(zero)))
			return -EFAULT;
		return 0;
	}
	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_dpy_attr_set(rm_dev_id, req.dpy_id, req.attr, req.value);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc == -EOPNOTSUPP ? -ENODEV : rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 24u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_get_dpy_attribute(struct nv_rs_modeset_file *f,
					    const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[4] = { 0, 0, 0, 0 }; /* dev, disp, dpyId, attr */
	u32 rm_dev_id = 0, conn_type = NV_RS_KMS_CONN_DP;
	s64 val = 0;
	int rc;

	if (!p->address || p->size != 24u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	nv_rs_kms_client_dpy_attr(f, &req[1], &req[3]);
	rc = nv_rs_nvkms_validate_get_dpy_attribute(p->address, p->size, req[0], req[1], req[2]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_find_conn_type(f, req[0], req[1], req[2], &rm_dev_id, &conn_type))
		return -EINVAL;

	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_dpy_attr_get(rm_dev_id, req[2], req[3], &val);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	/* Resolve DigitalSignal (stock enum ID 19) from the actual queried connector type.
	 * Stock enum NvKmsDpyAttributeDigitalSignalValue: LVDS=0, TMDS=1, DISPLAYPORT=2. */
	if (req[3] == 19u) {
		switch (conn_type) {
		case NV_RS_KMS_CONN_HDMI:
		case NV_RS_KMS_CONN_DVI:
			val = 1; /* NV_KMS_DPY_ATTRIBUTE_DIGITAL_SIGNAL_TMDS */
			break;
		case NV_RS_KMS_CONN_VGA:
			val = 0;
			break;
		default:
			val = 2; /* NV_KMS_DPY_ATTRIBUTE_DIGITAL_SIGNAL_DISPLAYPORT */
			break;
		}
	}
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, &val, sizeof(val)))
		return -EFAULT;
	return 0;
}

/* Encode internal Rust NvkmsAttrValidValues into stock 580 24-byte
 * NvKmsAttributeValidValuesCommonReply: readable(+0), writable(+1), type(+4),
 * range{min(+8), max(+16)} or bits.ints(+8). */
static void nv_rs_modeset_encode_attr_valid_values(
	const struct nv_rs_nvkms_attr_valid_values *vv, u8 out[24])
{
	u32 api_type;

	memset(out, 0, 24);
	out[0] = (vv->flags & 1u) ? 1u : 0u; /* readable */
	out[1] = (vv->flags & 2u) ? 1u : 0u; /* writable */
	switch (vv->value_type) {
	case 1u:
		api_type = 2u; /* NV_KMS_ATTRIBUTE_TYPE_INTBITS */
		break;
	case 2u:
		api_type = 1u; /* NV_KMS_ATTRIBUTE_TYPE_BOOLEAN */
		break;
	case 0u:
	default:
		api_type = 3u; /* NV_KMS_ATTRIBUTE_TYPE_RANGE */
		break;
	}
	memcpy(out + 4u, &api_type, sizeof(api_type));
	if (api_type == 3u) {
		memcpy(out + 8u, &vv->min_or_mask, sizeof(vv->min_or_mask));
		memcpy(out + 16u, &vv->max_val, sizeof(vv->max_val));
	} else if (api_type == 2u) {
		u32 bits = (u32)vv->min_or_mask;

		memcpy(out + 8u, &bits, sizeof(bits));
	}
}

static long nv_rs_modeset_get_dpy_attribute_valid_values(struct nv_rs_modeset_file *f,
							 const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[4] = { 0, 0, 0, 0 }; /* dev, disp, dpyId, attr */
	struct nv_rs_nvkms_attr_valid_values vv;
	u8 reply[24];
	int rc;

	if (!p->address || p->size != 40u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	nv_rs_kms_client_dpy_attr(f, &req[1], &req[3]);
	rc = nv_rs_nvkms_validate_get_dpy_attribute_valid_values(p->address, p->size,
								 req[0], req[1], req[2]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_find_conn_type(f, req[0], req[1], req[2], NULL, NULL))
		return -EINVAL;
	memset(&vv, 0, sizeof(vv));
	rc = nv_rs_nvkms_dpy_attr_valid(req[3], &vv);
	if (rc)
		return rc;
	nv_rs_modeset_encode_attr_valid_values(&vv, reply);
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, reply, sizeof(reply)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_set_disp_attribute(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	struct {
		u32 device_handle;
		u32 disp_handle;
		u32 attr;
		u32 pad;
		s64 value;
	} req;
	u32 rm_dev_id = 0;
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != 32u)
		return -EINVAL;
	if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_set_disp_attribute(p->address, p->size, req.device_handle,
						     req.disp_handle);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp(f, req.device_handle, req.disp_handle))
		return -EINVAL;
	if (!nv_rs_modeset_get_device_info(f, req.device_handle, &rm_dev_id, NULL, NULL, NULL))
		return -EINVAL;
	{
		struct nv_rs_nvkms_attr_valid_values vv;

		memset(&vv, 0, sizeof(vv));
		rc = nv_rs_nvkms_disp_attr_valid(req.attr, &vv);
		if (rc)
			return rc;
		if (!(vv.flags & 2u))
			return -EPERM;
		if (req.value < vv.min_or_mask || req.value > vv.max_val)
			return -EINVAL;
	}
	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_disp_attr_set(rm_dev_id, req.disp_handle, req.attr, req.value);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc == -EOPNOTSUPP ? -ENODEV : rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 24u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_get_disp_attribute(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* dev, disp, attr */
	u32 rm_dev_id = 0;
	s64 val = 0;
	int rc;

	if (!p->address || p->size != 24u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_get_disp_attribute(p->address, p->size, req[0], req[1]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp(f, req[0], req[1]))
		return -EINVAL;
	if (!nv_rs_modeset_get_device_info(f, req[0], &rm_dev_id, NULL, NULL, NULL))
		return -EINVAL;

	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_disp_attr_get(rm_dev_id, req[1], req[2], &val);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, &val, sizeof(val)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_get_disp_attribute_valid_values(struct nv_rs_modeset_file *f,
							  const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* dev, disp, attr */
	struct nv_rs_nvkms_attr_valid_values vv;
	u8 reply[24];
	int rc;

	if (!p->address || p->size != 40u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_get_disp_attribute_valid_values(p->address, p->size,
								  req[0], req[1]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp(f, req[0], req[1]))
		return -EINVAL;
	memset(&vv, 0, sizeof(vv));
	rc = nv_rs_nvkms_disp_attr_valid(req[2], &vv);
	if (rc)
		return rc;
	nv_rs_modeset_encode_attr_valid_values(&vv, reply);
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 16u, reply, sizeof(reply)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_set_framelock_attribute(const struct nv_rs_kms_ioctl_params *p)
{
	u32 fl_handle = 0;
	int rc;

	if (!p->address || p->size != 24u)
		return -EINVAL;
	if (copy_from_user(&fl_handle, (const void __user *)(uintptr_t)p->address, sizeof(fl_handle)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_set_framelock_attribute(p->address, p->size, fl_handle);
	if (rc)
		return rc;
	/* No Quadro Sync / framelock boards attached (numFrameLocks == 0). */
	return -EINVAL;
}

static long nv_rs_modeset_get_framelock_attribute(const struct nv_rs_kms_ioctl_params *p)
{
	u32 fl_handle = 0;
	int rc;

	if (!p->address || p->size != 16u)
		return -EINVAL;
	if (copy_from_user(&fl_handle, (const void __user *)(uintptr_t)p->address, sizeof(fl_handle)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_get_framelock_attribute(p->address, p->size, fl_handle);
	if (rc)
		return rc;
	/* No Quadro Sync / framelock boards attached (numFrameLocks == 0). */
	return -EINVAL;
}

static long nv_rs_modeset_get_framelock_attribute_valid_values(
	const struct nv_rs_kms_ioctl_params *p)
{
	u32 fl_handle = 0;
	int rc;

	if (!p->address || p->size != 32u)
		return -EINVAL;
	if (copy_from_user(&fl_handle, (const void __user *)(uintptr_t)p->address, sizeof(fl_handle)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_get_framelock_attr_valid_values(p->address, p->size, fl_handle);
	if (rc)
		return rc;
	/* No Quadro Sync / framelock boards attached (numFrameLocks == 0). */
	return -EINVAL;
}

static long nv_rs_modeset_get_3dvision_dongle_param_bytes(struct nv_rs_modeset_file *f,
							  const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* dev, disp, dpyId */
	int rc;

	if (!p->address || p->size != 32u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_get_3dvision_dongle_param_bytes(p->address, p->size,
								  req[0], req[1]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp(f, req[0], req[1]))
		return -EINVAL;
	return -ENODEV;
}

static long nv_rs_modeset_set_3dvision_aegis_params(struct nv_rs_modeset_file *f,
						    const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 };
	int rc;

	if (!p->address || p->size != 24u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_set_3dvision_aegis_params(p->address, p->size, req[0], req[1]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp(f, req[0], req[1]))
		return -EINVAL;
	return -ENODEV;
}

static long nv_rs_modeset_set_layer_position(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	/* Exact 580.178.04 NvKmsSetLayerPositionRequest (1192 B + 4 B reply = 1196 B):
	 * +0x00 u32 deviceHandle
	 * +0x04 u32 requestedDispsBitMask
	 * +0x08 disp[8] (each 148 B: +0x00 requestedHeadsBitMask,
	 *        +0x04 head[4] (each 36 B: s16 layerPosition[8][2] + u32 requestedLayerBitMask)). */
	u8 *buf;
	u32 dev_handle = 0, disps_mask = 0;
	u32 num_disps = 0, num_heads = 0;
	struct nv_rs_kms_device *kms_dev = NULL;
	u32 d, h;
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != 1196u)
		return -EINVAL;
	buf = kzalloc(1192u, GFP_KERNEL);
	if (!buf)
		return -ENOMEM;
	if (copy_from_user(buf, (const void __user *)(uintptr_t)p->address, 1192u)) {
		kfree(buf);
		return -EFAULT;
	}
	memcpy(&dev_handle, buf + 0u, 4u);
	memcpy(&disps_mask, buf + 4u, 4u);
	rc = nv_rs_nvkms_validate_set_layer_position(p->address, p->size, dev_handle,
						     disps_mask, 0u);
	if (rc) {
		kfree(buf);
		return rc;
	}
	if (!nv_rs_modeset_get_device_info(f, dev_handle, NULL, &num_disps, &num_heads,
					   &kms_dev) ||
	    !kms_dev) {
		kfree(buf);
		return -EINVAL;
	}
	/* Validate all selected disps, heads, and layers before any hardware write. */
	if (disps_mask == 0 || (disps_mask & ~((1u << num_disps) - 1u)) != 0 ||
	    num_disps > 8u || num_heads > NV_RS_KMS_MAX_HEADS) {
		kms_close_device(kms_dev);
		kfree(buf);
		return -EINVAL;
	}
	for (d = 0; d < num_disps; d++) {
		u32 hmask = 0;
		const u8 *disp_p;

		if (!(disps_mask & BIT(d)))
			continue;
		disp_p = buf + 8u + d * 148u;
		memcpy(&hmask, disp_p, 4u);
		if ((hmask & ~((1u << num_heads) - 1u)) != 0) {
			kms_close_device(kms_dev);
			kfree(buf);
			return -EINVAL;
		}
		for (h = 0; h < num_heads; h++) {
			u32 lmask = 0;

			if (!(hmask & BIT(h)))
				continue;
			memcpy(&lmask, disp_p + 4u + h * 36u + 32u, 4u);
			/* Only primary layer 0 has an allocated Window channel per head. */
			if ((lmask & ~1u) != 0) {
				kms_close_device(kms_dev);
				kfree(buf);
				return -EINVAL;
			}
		}
	}
	mutex_lock(&nv_rs_kms_lock);
	if (!kms_dev->disp_bar0 || !kms_dev->hw_channels_ready) {
		mutex_unlock(&nv_rs_kms_lock);
		kms_close_device(kms_dev);
		kfree(buf);
		return -ENODEV;
	}
	/* Verify every targeted head has an allocated Window channel before any write. */
	for (d = 0; d < num_disps; d++) {
		u32 hmask = 0;
		const u8 *disp_p;

		if (!(disps_mask & BIT(d)))
			continue;
		disp_p = buf + 8u + d * 148u;
		memcpy(&hmask, disp_p, 4u);
		for (h = 0; h < num_heads; h++) {
			u32 lmask = 0;

			if (!(hmask & BIT(h)))
				continue;
			memcpy(&lmask, disp_p + 4u + h * 36u + 32u, 4u);
			if ((lmask & 1u) && !kms_dev->win_ready[h]) {
				mutex_unlock(&nv_rs_kms_lock);
				kms_close_device(kms_dev);
				kfree(buf);
				return -ENODEV;
			}
		}
	}
	for (d = 0; d < num_disps; d++) {
		u32 hmask = 0;
		const u8 *disp_p;

		if (!(disps_mask & BIT(d)))
			continue;
		disp_p = buf + 8u + d * 148u;
		memcpy(&hmask, disp_p, 4u);
		for (h = 0; h < num_heads; h++) {
			u32 lmask = 0;
			const u8 *head_p;

			if (!(hmask & BIT(h)))
				continue;
			head_p = disp_p + 4u + h * 36u;
			memcpy(&lmask, head_p + 32u, 4u);
			if (lmask & 1u) {
				s16 lx = 0, ly = 0;
				void __iomem *win_imm;
				u32 pos;

				memcpy(&lx, head_p, 2u);
				memcpy(&ly, head_p + 2u, 2u);
				win_imm = kms_dev->disp_bar0 + 0x38000U +
					  h * NV_UDISP_CHANNEL_STRIDE;
				pos = (((u32)(s32)ly & 0xffffU) << 16) |
				      ((u32)(s32)lx & 0xffffU);
				writel(pos, win_imm + 0x208U);
				writel(0U, win_imm + 0x200U);
				kms_dev->heads[h].layer_x = lx;
				kms_dev->heads[h].layer_y = ly;
			}
		}
	}
	mutex_unlock(&nv_rs_kms_lock);
	kms_close_device(kms_dev);
	kfree(buf);
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 1192u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_register_deferred_request_fifo(struct nv_rs_modeset_file *f,
							 const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[2] = { 0, 0 }; /* deviceHandle, surfaceHandle */
	u32 fifo_handle = 0;
	int rc;

	if (!p->address || p->size != 12u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_register_deferred_request_fifo(p->address, p->size,
								 req[0], req[1]);
	if (rc)
		return rc;
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	if (!nv_rs_modeset_find_device_locked(f, req[0])) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	if (!nv_rs_nvkms_surface_exists((u64)(uintptr_t)f, req[0], req[1])) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_fifo_register((u64)(uintptr_t)f, req[0], req[1], &fifo_handle);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 8u, &fifo_handle,
			 sizeof(fifo_handle))) {
		mutex_lock(&nv_rs_modeset_owner_lock);
		(void)nv_rs_nvkms_fifo_unregister((u64)(uintptr_t)f, req[0], fifo_handle);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EFAULT;
	}
	return 0;
}

static long nv_rs_modeset_unregister_deferred_request_fifo(struct nv_rs_modeset_file *f,
							   const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[2] = { 0, 0 }; /* deviceHandle, fifoHandle */
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != 12u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_unregister_deferred_request_fifo(p->address, p->size,
								   req[0], req[1]);
	if (rc)
		return rc;
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	if (!nv_rs_modeset_find_device_locked(f, req[0])) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_fifo_unregister((u64)(uintptr_t)f, req[0], req[1]);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 8u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_grant_swap_group(struct nv_rs_modeset_file *f,
					   const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* deviceHandle, swapGroupHandle, fd */
	u32 zero = 0;
	struct file *filp;
	struct nv_rs_modeset_file *grant_f;
	int rc;

	if (!p->address || p->size != 16u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_grant_swap_group(p->address, p->size,
						   req[0], req[1], (s32)req[2]);
	if (rc)
		return rc;
	filp = fget((s32)req[2]);
	if (!filp)
		return -EBADF;
	if (filp->f_op != &nv_rs_modeset_fops || !filp->private_data) {
		fput(filp);
		return -EINVAL;
	}
	grant_f = filp->private_data;
	if (atomic_cmpxchg(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH, NV_RS_FD_ROLE_RESERVING) !=
	    NV_RS_FD_ROLE_FRESH) {
		fput(filp);
		return -EINVAL;
	}

	/* Write the 4-byte zero reply BEFORE publishing the swap-group grant so a reply
	 * fault leaves zero grant published and restores grant_f to NV_RS_FD_ROLE_FRESH. */
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 12u, &zero, sizeof(zero))) {
		atomic_set(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH);
		fput(filp);
		return -EFAULT;
	}

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	if (!nv_rs_modeset_find_device_locked(f, req[0])) {
		rc = -EINVAL;
	} else {
		rc = nv_rs_nvkms_sg_grant((u64)(uintptr_t)f, req[0], req[1],
					  (u64)(uintptr_t)grant_f);
	}
	if (rc == 0)
		atomic_set(&grant_f->fd_role, NV_RS_FD_ROLE_GRANT_SG);
	else
		atomic_set(&grant_f->fd_role, NV_RS_FD_ROLE_FRESH);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	fput(filp);
	return rc;
}

static long nv_rs_modeset_acquire_swap_group(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	s32 grant_fd = -1;
	struct file *filp;
	struct nv_rs_modeset_file *grant_f;
	u32 rm_device_id = 0;
	u64 pending_token = 0;
	u32 reply[2] = { 0, 0 }; /* deviceHandle, swapGroupHandle */
	u32 i;
	int rc;

	if (!p->address || p->size != 12u)
		return -EINVAL;
	if (copy_from_user(&grant_fd, (const void __user *)(uintptr_t)p->address,
			   sizeof(grant_fd)))
		return -EFAULT;
	if (grant_fd < 0)
		return -EBADF;
	filp = fget(grant_fd);
	if (!filp)
		return -EBADF;
	if (filp->f_op != &nv_rs_modeset_fops || !filp->private_data) {
		fput(filp);
		return -EINVAL;
	}
	grant_f = filp->private_data;
	if (atomic_read(&grant_f->fd_role) != NV_RS_FD_ROLE_GRANT_SG) {
		fput(filp);
		return -EINVAL;
	}

	mutex_lock(&nv_rs_modeset_owner_lock);
	rc = nv_rs_nvkms_sg_grant_rm_dev((u64)(uintptr_t)grant_f, &rm_device_id);
	if (rc) {
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return rc;
	}
	mutex_lock(&f->lock);
	for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
		if (f->devices[i].in_use && f->devices[i].rm_device_id == rm_device_id) {
			reply[0] = f->devices[i].handle;
			break;
		}
	}
	if (reply[0] == 0) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_validate_acquire_swap_group(p->address, p->size, reply[0], grant_fd);
	if (rc == 0) {
		rc = nv_rs_nvkms_sg_acquire((u64)(uintptr_t)f, reply[0], rm_device_id,
					    (u64)(uintptr_t)grant_f, &reply[1], &pending_token);
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc) {
		fput(filp);
		return rc;
	}

	/* Keep filp reference alive until commit/rollback finishes so grant_f's address
	 * cannot be freed and reused before the terminal state transition completes. */
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 4u, reply, sizeof(reply))) {
		mutex_lock(&nv_rs_modeset_owner_lock);
		nv_rs_nvkms_sg_rollback((u64)(uintptr_t)grant_f, (u64)(uintptr_t)f,
					reply[0], reply[1], pending_token);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		fput(filp);
		return -EFAULT;
	}
	mutex_lock(&nv_rs_modeset_owner_lock);
	nv_rs_nvkms_sg_commit((u64)(uintptr_t)grant_f, pending_token);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	fput(filp);
	return 0;
}

static long nv_rs_modeset_release_swap_group(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[2] = { 0, 0 }; /* deviceHandle, swapGroupHandle */
	u32 zero = 0;
	int rc;

	if (!p->address || p->size != 12u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_release_swap_group(p->address, p->size, req[0], req[1]);
	if (rc)
		return rc;
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	if (!nv_rs_modeset_find_device_locked(f, req[0])) {
		mutex_unlock(&f->lock);
		mutex_unlock(&nv_rs_modeset_owner_lock);
		return -EINVAL;
	}
	rc = nv_rs_nvkms_sg_release((u64)(uintptr_t)f, req[0], req[1]);
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (rc)
		return rc;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 8u, &zero, sizeof(zero)))
		return -EFAULT;
	return 0;
}

static long nv_rs_modeset_switch_mux(struct nv_rs_modeset_file *f,
				     const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[4] = { 0, 0, 0, 0 }; /* dev, disp, dpyId, targetState */
	int rc;

	if (!p->address || p->size != 24u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_switch_mux(p->address, p->size, req[0], req[1]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp(f, req[0], req[1]))
		return -EINVAL;
	/* No ACPI Optimus display MUX present on discrete PCIe GPUs. */
	return -ENODEV;
}

static long nv_rs_modeset_get_mux_state(struct nv_rs_modeset_file *f,
					const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3] = { 0, 0, 0 }; /* dev, disp, dpyId */
	u32 state = 2; /* NV_KMS_MUX_STATE_DISCRETE */
	int rc;

	if (!p->address || p->size != 16u)
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
		return -EFAULT;
	rc = nv_rs_nvkms_validate_get_mux_state(p->address, p->size, req[0], req[1]);
	if (rc)
		return rc;
	if (!nv_rs_modeset_has_disp(f, req[0], req[1]))
		return -EINVAL;
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 12u, &state, sizeof(state)))
		return -EFAULT;
	return 0;
}

/* shortcut: stock SetFlipLockGroup validates the 580 request and programs hardware fliplock
 * across the requested heads; nothing here drives fliplock, so every request is refused
 * (stock divergence SD-15). */
static long nv_rs_modeset_set_fliplock_group(struct nv_rs_modeset_file *f,
					     const struct nv_rs_kms_ioctl_params *p)
{
	if (p->address && p->size == (nv_rs_kms_client_since_615(f) ? 72u : 328u))
		pr_warn_once("nvidia_rs_modeset: SET_FLIPLOCK_GROUP by %s refused: fliplock is not implemented (SD-15)\n",
			     current->comm);
	return -EINVAL;
}

/* Stock GetPerOpenDevAndDisp; caller holds f->lock. */
static struct nv_rs_kms_device_slot *kms_vblank_sem_disp_locked(struct nv_rs_modeset_file *f,
								 u32 device_handle,
								 u32 disp_handle)
{
	struct nv_rs_kms_device_slot *dev = nv_rs_modeset_find_device_locked(f, device_handle);

	if (!dev || !dev->kms_dev || disp_handle < 1u || disp_handle > dev->num_disps)
		return NULL;
	return dev;
}

/* Physical heads need an armed vblank IRQ before ENABLE can succeed. */
static bool kms_vblank_sem_physical_irq_ok(struct nv_rs_kms_device *kdev)
{
	u32 h;

	if (!kdev->has_physical_connectors)
		return true;
	for (h = 0; h < kdev->num_heads && h < NV_RS_KMS_MAX_HEADS; h++) {
		if (!kms_rearm_head_vblank_irq(kdev, h))
			return false;
	}
	return true;
}

/* The control `handle` of a disp, published or only reserved; caller holds f->lock. */
static struct nv_rs_kms_vblank_sem *kms_vblank_sem_find_locked(struct nv_rs_modeset_file *f,
							       u32 device_handle,
							       u32 disp_handle, u32 handle)
{
	struct nv_rs_kms_vblank_sem *s;

	list_for_each_entry(s, &f->vblank_sems, file_link) {
		if (s->device_handle == device_handle && s->disp_handle == disp_handle &&
		    s->handle == handle)
			return s;
	}
	return NULL;
}

/* Copies the request head of a vblank sem control command after the stock size check. */
static long kms_vblank_sem_request(const struct nv_rs_kms_ioctl_params *p, u32 cmd, void *req,
				   u32 req_size)
{
	const u32 *words = req;

	if (!p->address || p->size != nv_rs_nvkms_param_size_580(cmd))
		return -EINVAL;
	if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, req_size))
		return -EFAULT;
	if (nv_rs_nvkms_validate_vblank_sem_control(p->address, p->size, cmd, words[0], words[1]))
		return -EINVAL;
	return 0;
}

/* Stock nv_alloc_kernel_mapping: the same caching as the linear map (mem->cpu_cache). */
static pgprot_t kms_sysmem_prot(u32 cpu_cache)
{
	switch (cpu_cache) {
	case 0:
		return PAGE_KERNEL;
	case 2:
		return pgprot_writecombine(PAGE_KERNEL);
	default:
		return pgprot_noncached(PAGE_KERNEL);
	}
}

/*
 * shortcut: stock imports a useFd surface's RM object at REGISTER_SURFACE
 * (`nvkms-surface.c:506-526`); here the retained export file is imported at
 * ENABLE time (stock divergence SD-99). Vidmem uses an existing BAR1 mapping
 * only; ENABLE does not create a new one.
 */
static struct nv_rs_kms_memory *kms_vblank_sem_map(struct nv_rs_kms_device *dev,
						   struct file *rm_filp, u64 size)
{
	struct nv_rs_kms_memory *mem;

	mem = kms_import_memory_fd_ex(dev, 0, rm_filp, size, 0, false);
	if (!mem) {
		pr_warn_ratelimited("nvidia_rs_modeset: vblank sem surface import (0x3d06) failed\n");
		return NULL;
	}
	if (!mem->kmap_addr) {
		if (mem->is_vidmem && mem->bar1_phys)
			mem->kmap_addr = (void __force *)ioremap_wc(mem->bar1_phys, mem->size);
		else if (!mem->is_vidmem && mem->pages)
			mem->kmap_addr = vmap(mem->pages, mem->page_count, VM_MAP,
					      kms_sysmem_prot(mem->cpu_cache));
	}
	if (!mem->kmap_addr) {
		pr_warn_ratelimited("nvidia_rs_modeset: vblank sem surface not CPU-mappable (vidmem %u bar1 %d pages %d)\n",
				    mem->is_vidmem, mem->bar1_phys != 0, mem->pages != NULL);
		kms_free_memory(dev, mem);
		return NULL;
	}
	return mem;
}

/* Stock EnableVblankSemControl / nvEvoEnableVblankSemControl. */
static long nv_rs_modeset_enable_vblank_sem_control(struct nv_rs_modeset_file *f,
						    const struct nv_rs_kms_ioctl_params *p)
{
	struct {
		u32 device_handle;
		u32 disp_handle;
		u32 surface_handle;
		u32 pad;
		u64 surface_offset;
	} req;
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_surface_backing *b;
	struct nv_rs_kms_vblank_sem *s;
	struct nv_rs_kms_device *kdev, *held_dev = NULL;
	const char *why = "device/disp";
	u32 handle = 0;
	u32 h;
	bool reserved = false;
	long rc;

	BUILD_BUG_ON(sizeof(struct nv_rs_kms_vblank_sem_data_one_head) != 24);
	BUILD_BUG_ON(sizeof(req) != 24);
	rc = kms_vblank_sem_request(p, NV_RS_KMS_CMD_ENABLE_VBLANK_SEM_CONTROL, &req, sizeof(req));
	if (rc)
		return rc;
	s = kzalloc(sizeof(*s), GFP_KERNEL);
	if (!s)
		return -ENOMEM;

	rc = -EINVAL;
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = kms_vblank_sem_disp_locked(f, req.device_handle, req.disp_handle);
	if (!dev)
		goto out_unlock;
	b = (struct nv_rs_kms_surface_backing *)(uintptr_t)nv_rs_nvkms_surface_backing(
		(u64)(uintptr_t)f, req.device_handle, req.surface_handle);
	why = "surface/offset";
	if (!b || !b->rm_filp || !nv_rs_nvkms_vblank_sem_offset_ok(req.surface_offset, b->size))
		goto out_unlock;
	kdev = dev->kms_dev;
	/* Physical heads advance semaphore controls only from the vblank IRQ.
	 * Stock EnableVblankSemControlOneHead fails ENABLE when the head callback
	 * cannot be registered (`nvkms-vblank-sem-control.c:138-148`). */
	if (!kms_vblank_sem_physical_irq_ok(kdev)) {
		why = "irq";
		rc = -EOPNOTSUPP;
		goto out_unlock;
	}
	s->kms_dev = kdev;
	s->device_handle = req.device_handle;
	s->disp_handle = req.disp_handle;

	/* stock nvEvoCreateApiHandle: lowest free handle of the disp, from 1 */
	handle = 1;
	while (kms_vblank_sem_find_locked(f, req.device_handle, req.disp_handle, handle))
		handle++;
	s->handle = handle;
	INIT_LIST_HEAD(&s->dev_link);
	INIT_LIST_HEAD(&s->file_link);
	list_add_tail(&s->file_link, &f->vblank_sems);
	reserved = true;
	s = NULL;
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);

	/* Reply copy runs with both modeset locks dropped and before the KMS
	 * reference: a userfaultfd page must not stall GPU removal or other
	 * owner-locked display operations. The device is taken afterwards and
	 * revalidated under the same locks below. DISABLE does not see the reservation,
	 * so until this call publishes or frees it, only the release of the device
	 * handle, which is not reused, can take it off the list: the lookups below find
	 * this call's own reservation or none. */
	if (copy_to_user((u8 __user *)(uintptr_t)p->address + 24u, &handle, sizeof(handle))) {
		rc = -EFAULT;
		why = "reply";
		mutex_lock(&nv_rs_modeset_owner_lock);
		mutex_lock(&f->lock);
		goto out_unlock;
	}

	if (!nv_rs_modeset_get_device_info(f, req.device_handle, NULL, NULL, NULL, &held_dev) ||
	    !held_dev) {
		why = "device/disp";
		mutex_lock(&nv_rs_modeset_owner_lock);
		mutex_lock(&f->lock);
		goto out_unlock;
	}

	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = kms_vblank_sem_disp_locked(f, req.device_handle, req.disp_handle);
	b = (struct nv_rs_kms_surface_backing *)(uintptr_t)nv_rs_nvkms_surface_backing(
		(u64)(uintptr_t)f, req.device_handle, req.surface_handle);
	s = kms_vblank_sem_find_locked(f, req.device_handle, req.disp_handle, handle);
	why = "revalidate";
	if (!dev || dev->kms_dev != held_dev || !b || !b->rm_filp ||
	    !nv_rs_nvkms_vblank_sem_offset_ok(req.surface_offset, b->size) || !s ||
	    s->kms_dev != held_dev)
		goto out_unlock;
	if (!kms_vblank_sem_physical_irq_ok(held_dev)) {
		why = "irq";
		rc = -EOPNOTSUPP;
		goto out_unlock;
	}
	why = "map";
	s->mem = kms_vblank_sem_map(held_dev, b->rm_filp, b->size);
	if (!s->mem)
		goto out_unlock;
	if (s->mem->is_vidmem) {
		mutex_lock(&s->mem->bar1_lock);
		if (s->mem->bar1_revoked || !s->mem->kmap_addr) {
			mutex_unlock(&s->mem->bar1_lock);
			goto out_unlock;
		}
		mutex_unlock(&s->mem->bar1_lock);
		INIT_LIST_HEAD(&s->bar1_revoker.link);
		s->bar1_revoker.revoke = kms_vblank_sem_revoke_bar1;
		mutex_lock(&s->mem->bar1_revoke_lock);
		if (s->mem->bar1_revoked) {
			mutex_unlock(&s->mem->bar1_revoke_lock);
			goto out_unlock;
		}
		list_add_tail(&s->bar1_revoker.link, &s->mem->bar1_revokers);
		s->bar1_revoker_attached = true;
		mutex_unlock(&s->mem->bar1_revoke_lock);
	}

	/* Publish s->data under nv_rs_kms_lock so BAR1 revocation cannot unmap
	 * the surface between the mapping check and the first semaphore write. */
	mutex_lock(&nv_rs_kms_lock);
	if (s->mem->is_vidmem) {
		mutex_lock(&s->mem->bar1_lock);
		if (s->mem->bar1_revoked || !s->mem->kmap_addr) {
			mutex_unlock(&s->mem->bar1_lock);
			mutex_unlock(&nv_rs_kms_lock);
			goto out_unlock;
		}
		s->data = (void *)((u8 *)s->mem->kmap_addr + req.surface_offset);
		mutex_unlock(&s->mem->bar1_lock);
	} else {
		s->data = (void *)((u8 *)s->mem->kmap_addr + req.surface_offset);
	}
	for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++)
		s->prev_vblank[h] = kms_head_vblank_count(&held_dev->heads[h]);
	list_add(&s->dev_link, &held_dev->vblank_sem_list);
	atomic_inc(&held_dev->vblank_sem_count);
	mutex_unlock(&nv_rs_kms_lock);
	for (h = 0; h < held_dev->num_heads && h < NV_RS_KMS_MAX_HEADS; h++)
		kms_vblank_sem_start(&held_dev->heads[h]);
	s = NULL;
	reserved = false;
	rc = 0;
out_unlock:
	if (reserved) {
		s = kms_vblank_sem_find_locked(f, req.device_handle, req.disp_handle, handle);
		if (s)
			kms_vblank_sem_free(s);
		s = NULL;
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	if (held_dev)
		kms_close_device(held_dev);
	kfree(s);
	if (rc)
		pr_warn_ratelimited("nvidia_rs_modeset: ENABLE_VBLANK_SEM_CONTROL failed at %s (surface %u offset 0x%llx)\n",
				    why, req.surface_handle, req.surface_offset);
	return rc;
}

/* Stock DisableVblankSemControl. */
static long nv_rs_modeset_disable_vblank_sem_control(struct nv_rs_modeset_file *f,
						     const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3]; /* device, disp, vblankSemControlHandle */
	struct nv_rs_kms_vblank_sem *s;
	long rc;

	rc = kms_vblank_sem_request(p, NV_RS_KMS_CMD_DISABLE_VBLANK_SEM_CONTROL, req, sizeof(req));
	if (rc)
		return rc;
	rc = -EINVAL;
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	if (kms_vblank_sem_disp_locked(f, req[0], req[1])) {
		s = kms_vblank_sem_find_locked(f, req[0], req[1], req[2]);
		/* A handle an ENABLE has only reserved (dev_link not linked yet) is not
		 * valid until that ENABLE returns. */
		if (s && !list_empty(&s->dev_link)) {
			kms_vblank_sem_free(s);
			rc = 0;
		}
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	return rc;
}

/* Stock AccelVblankSemControls / nvEvoAccelVblankSemControls. */
static long nv_rs_modeset_accel_vblank_sem_controls(struct nv_rs_modeset_file *f,
						    const struct nv_rs_kms_ioctl_params *p)
{
	u32 req[3]; /* device, disp, headMask */
	struct nv_rs_kms_device_slot *dev;
	struct nv_rs_kms_vblank_sem *s;
	struct nv_rs_kms_device *kdev;
	u32 h;
	long rc;

	rc = kms_vblank_sem_request(p, NV_RS_KMS_CMD_ACCEL_VBLANK_SEM_CONTROLS, req, sizeof(req));
	if (rc)
		return rc;
	rc = -EINVAL;
	mutex_lock(&nv_rs_modeset_owner_lock);
	mutex_lock(&f->lock);
	dev = kms_vblank_sem_disp_locked(f, req[0], req[1]);
	if (dev && (nv_rs_modeset_is_owner_locked(f, dev) ||
		    nv_rs_nvkms_perm_has((u64)(uintptr_t)f, dev->rm_device_id, 3u /* SUB_OWNER */))) {
		kdev = dev->kms_dev;
		mutex_lock(&nv_rs_kms_lock);
		for (h = 0; h < NV_RS_KMS_MAX_HEADS; h++) {
			if (!(req[2] & (1u << h)))
				continue;
			list_for_each_entry(s, &kdev->vblank_sem_list, dev_link)
				kms_vblank_sem_write(s, h, kms_head_vblank_count(&kdev->heads[h]), true);
		}
		mutex_unlock(&nv_rs_kms_lock);
		rc = 0;
	}
	mutex_unlock(&f->lock);
	mutex_unlock(&nv_rs_modeset_owner_lock);
	return rc;
}

static long nv_rs_modeset_headless_disp_cmd(struct nv_rs_modeset_file *f,
					    const struct nv_rs_kms_ioctl_params *p)
{
	u32 expected;
	u32 device_handle = 0;

	expected = nv_rs_nvkms_param_size_580(p->cmd);
	if (expected == 0 || !p->address || p->size != expected)
		return -EINVAL;
	if (copy_from_user(&device_handle, (const void __user *)(uintptr_t)p->address,
			   sizeof(device_handle)))
		return -EFAULT;
	mutex_lock(&f->lock);
	if (!nv_rs_modeset_find_device_locked(f, device_handle)) {
		mutex_unlock(&f->lock);
		return -EINVAL;
	}
	mutex_unlock(&f->lock);
	return -EINVAL;
}

/* Whether p.cmd is a number of 615 or later. The first ALLOC_DEVICE tells the client's release; the size of the params
 * tells it for the commands before, such as DECLARE_EVENT_INTEREST. */
static bool nv_rs_kms_cmd_since_615(struct nv_rs_modeset_file *f, const struct nv_rs_kms_ioctl_params *p)
{
	bool since_615;

	if (p->cmd == NV_RS_KMS_CMD_ALLOC_DEVICE)
		return false;
	if (nv_rs_kms_client_since_615(f))
		return true;
	if (!nv_rs_nvkms_cmd_size_since_615(p->cmd, p->size))
		return false;
	mutex_lock(&f->lock);
	since_615 = nv_rs_kms_client_since_615(f) || !(f->abi_committed || f->abi_replies);
	mutex_unlock(&f->lock);
	return since_615;
}

static long nv_rs_modeset_ioctl(struct file *file, unsigned int cmd,
				unsigned long arg)
{
	struct nv_rs_modeset_file *f = file->private_data;
	struct nv_rs_kms_ioctl_params p;
	bool since_615;
	int role;

	if (!f)
		return -EINVAL;
	role = atomic_cmpxchg(&f->fd_role, NV_RS_FD_ROLE_FRESH, NV_RS_FD_ROLE_CLIENT);
	if (role == NV_RS_FD_ROLE_RESERVING || role == NV_RS_FD_ROLE_GRANT ||
	    role == NV_RS_FD_ROLE_GRANT_PERM || role == NV_RS_FD_ROLE_GRANT_SG)
		return -EINVAL;
	if (cmd != NV_RS_KMS_IOCTL_IOWR)
		return -ENOTTY;
	if (copy_from_user(&p, (void __user *)arg, sizeof(p)))
		return -EFAULT;

	pr_debug("nvidia_rs_modeset: nvkms ioctl cmd=%u size=%u\n", p.cmd, p.size);
	since_615 = nv_rs_kms_cmd_since_615(f, &p);
	if (since_615) {
		int cmd580 = nv_rs_nvkms_cmd_from_615(p.cmd);

		if (cmd580 < 0) {
			/* Once per command: the list of what 615 and later clients still need ported. */
			static DECLARE_BITMAP(refused, 128);

			if (p.cmd >= 128) {
				static atomic_t refused_oor = ATOMIC_INIT(0);

				if (atomic_cmpxchg(&refused_oor, 0, 1) == 0)
					pr_warn("nvidia_rs_modeset: NVKMS cmd %u of 615+ (size %u) by %s[%d] not ported: %d (out of range)\n",
						p.cmd, p.size, current->comm, task_pid_nr(current), cmd580);
			} else if (!test_and_set_bit(p.cmd, refused)) {
				pr_warn("nvidia_rs_modeset: NVKMS cmd %u of 615+ (size %u) by %s[%d] not ported: %d (first time)\n",
					p.cmd, p.size, current->comm, task_pid_nr(current), cmd580);
			}
			return cmd580;
		}
		p.cmd = cmd580;
	}
	switch (p.cmd) {
	case NV_RS_KMS_CMD_ALLOC_DEVICE:
		return nv_rs_modeset_alloc_device(f, &p);
	case NV_RS_KMS_CMD_FREE_DEVICE:
		return nv_rs_modeset_free_device(f, &p);
	case NV_RS_KMS_CMD_QUERY_DISP:
		return nv_rs_modeset_query_disp(f, &p);
	case NV_RS_KMS_CMD_QUERY_CONNECTOR_STATIC_DATA:
		return nv_rs_modeset_query_connector_static_data(f, &p);
	case NV_RS_KMS_CMD_QUERY_CONNECTOR_DYNAMIC_DATA:
		return nv_rs_modeset_query_connector_dynamic_data(f, &p);
	case NV_RS_KMS_CMD_QUERY_DPY_STATIC_DATA:
		return nv_rs_modeset_query_dpy_static_data(f, &p);
	case NV_RS_KMS_CMD_QUERY_DPY_DYNAMIC_DATA:
		return nv_rs_modeset_query_dpy_dynamic_data(f, &p);
	case NV_RS_KMS_CMD_VALIDATE_MODE_INDEX:
		return nv_rs_modeset_validate_mode_index(f, &p);
	case NV_RS_KMS_CMD_VALIDATE_MODE:
		return nv_rs_modeset_validate_mode(f, &p);
	case NV_RS_KMS_CMD_SET_MODE:
		return nv_rs_modeset_set_mode(f, &p);
	case NV_RS_KMS_CMD_SET_CURSOR_IMAGE:
		return nv_rs_modeset_set_cursor_image(f, &p);
	case NV_RS_KMS_CMD_MOVE_CURSOR:
		return nv_rs_modeset_move_cursor(f, &p);
	case NV_RS_KMS_CMD_SET_LUT:
		return nv_rs_modeset_set_lut(f, &p);
	case NV_RS_KMS_CMD_CHECK_LUT_NOTIFIER:
		return nv_rs_modeset_check_lut_notifier(f, &p);
	case NV_RS_KMS_CMD_IDLE_BASE_CHANNEL:
		return nv_rs_modeset_idle_base_channel(f, &p);
	case NV_RS_KMS_CMD_FLIP:
		return nv_rs_modeset_flip(f, &p);
	case NV_RS_KMS_CMD_DECLARE_DYNAMIC_DPY_INTEREST:
		return nv_rs_modeset_declare_dynamic_dpy_interest(&p);
	case NV_RS_KMS_CMD_REGISTER_SURFACE:
		return nv_rs_modeset_register_surface(f, &p);
	case NV_RS_KMS_CMD_UNREGISTER_SURFACE:
		return nv_rs_modeset_unregister_surface(f, &p);
	case NV_RS_KMS_CMD_GRANT_SURFACE:
		return nv_rs_modeset_grant_surface(f, &p);
	case NV_RS_KMS_CMD_ACQUIRE_SURFACE:
		return nv_rs_modeset_acquire_surface(f, &p);
	case NV_RS_KMS_CMD_RELEASE_SURFACE:
		return nv_rs_modeset_release_surface(f, &p);
	case NV_RS_KMS_CMD_SET_DPY_ATTRIBUTE:
		return nv_rs_modeset_set_dpy_attribute(f, &p);
	case NV_RS_KMS_CMD_GET_DPY_ATTRIBUTE:
		return nv_rs_modeset_get_dpy_attribute(f, &p);
	case NV_RS_KMS_CMD_GET_DPY_ATTRIBUTE_VALID_VALUES:
		return nv_rs_modeset_get_dpy_attribute_valid_values(f, &p);
	case NV_RS_KMS_CMD_SET_DISP_ATTRIBUTE:
		return nv_rs_modeset_set_disp_attribute(f, &p);
	case NV_RS_KMS_CMD_GET_DISP_ATTRIBUTE:
		return nv_rs_modeset_get_disp_attribute(f, &p);
	case NV_RS_KMS_CMD_GET_DISP_ATTRIBUTE_VALID_VALUES:
		return nv_rs_modeset_get_disp_attribute_valid_values(f, &p);
	case NV_RS_KMS_CMD_QUERY_FRAMELOCK:
		return nv_rs_modeset_query_framelock(&p);
	case NV_RS_KMS_CMD_SET_FRAMELOCK_ATTRIBUTE:
		return nv_rs_modeset_set_framelock_attribute(&p);
	case NV_RS_KMS_CMD_GET_FRAMELOCK_ATTRIBUTE:
		return nv_rs_modeset_get_framelock_attribute(&p);
	case NV_RS_KMS_CMD_GET_FRAMELOCK_ATTRIBUTE_VALID_VALUES:
		return nv_rs_modeset_get_framelock_attribute_valid_values(&p);
	case NV_RS_KMS_CMD_GET_NEXT_EVENT:
		return nv_rs_modeset_get_next_event(f, &p);
	case NV_RS_KMS_CMD_DECLARE_EVENT_INTEREST:
		return nv_rs_modeset_declare_event_interest(f, &p, since_615);
	case NV_RS_KMS_CMD_CLEAR_UNICAST_EVENT:
		return nv_rs_modeset_clear_unicast_event(&p);
	case NV_RS_KMS_CMD_GET_3DVISION_DONGLE_PARAM_BYTES:
		return nv_rs_modeset_get_3dvision_dongle_param_bytes(f, &p);
	case NV_RS_KMS_CMD_SET_3DVISION_AEGIS_PARAMS:
		return nv_rs_modeset_set_3dvision_aegis_params(f, &p);
	case NV_RS_KMS_CMD_SET_LAYER_POSITION:
		return nv_rs_modeset_set_layer_position(f, &p);
	case NV_RS_KMS_CMD_FRAMEBUFFER_CONSOLE_DISABLED:
		return nv_rs_modeset_fbcon_disabled(f, &p);
	case NV_RS_KMS_CMD_GRAB_OWNERSHIP:
		return nv_rs_modeset_ownership(f, &p, true);
	case NV_RS_KMS_CMD_RELEASE_OWNERSHIP:
		return nv_rs_modeset_ownership(f, &p, false);
	case NV_RS_KMS_CMD_GRANT_PERMISSIONS:
		return nv_rs_modeset_grant_permissions(f, &p);
	case NV_RS_KMS_CMD_ACQUIRE_PERMISSIONS:
		return nv_rs_modeset_acquire_permissions(f, &p);
	case NV_RS_KMS_CMD_REVOKE_PERMISSIONS:
		return nv_rs_modeset_revoke_permissions(f, &p);
	case NV_RS_KMS_CMD_QUERY_DPY_CRC32:
		return nv_rs_modeset_query_dpy_crc32(f, &p);
	case NV_RS_KMS_CMD_REGISTER_DEFERRED_REQUEST_FIFO:
		return nv_rs_modeset_register_deferred_request_fifo(f, &p);
	case NV_RS_KMS_CMD_UNREGISTER_DEFERRED_REQUEST_FIFO:
		return nv_rs_modeset_unregister_deferred_request_fifo(f, &p);
	case NV_RS_KMS_CMD_ALLOC_SWAP_GROUP:
		return nv_rs_modeset_alloc_swap_group(f, &p);
	case NV_RS_KMS_CMD_FREE_SWAP_GROUP:
		return nv_rs_modeset_free_swap_group(f, &p);
	case NV_RS_KMS_CMD_JOIN_SWAP_GROUP:
		return nv_rs_modeset_join_swap_group(f, &p);
	case NV_RS_KMS_CMD_LEAVE_SWAP_GROUP:
		return nv_rs_modeset_leave_swap_group(f, &p);
	case NV_RS_KMS_CMD_SET_SWAP_GROUP_CLIP_LIST:
		return nv_rs_modeset_set_swap_group_clip_list(f, &p);
	case NV_RS_KMS_CMD_GRANT_SWAP_GROUP:
		return nv_rs_modeset_grant_swap_group(f, &p);
	case NV_RS_KMS_CMD_ACQUIRE_SWAP_GROUP:
		return nv_rs_modeset_acquire_swap_group(f, &p);
	case NV_RS_KMS_CMD_RELEASE_SWAP_GROUP:
		return nv_rs_modeset_release_swap_group(f, &p);
	case NV_RS_KMS_CMD_SWITCH_MUX:
		return nv_rs_modeset_switch_mux(f, &p);
	case NV_RS_KMS_CMD_GET_MUX_STATE:
		return nv_rs_modeset_get_mux_state(f, &p);
	case NV_RS_KMS_CMD_EXPORT_VRR_SEMAPHORE_SURFACE:
		return nv_rs_modeset_export_vrr_semaphore_surface(f, &p);
	case NV_RS_KMS_CMD_ENABLE_VBLANK_SYNC_OBJECT:
		return nv_rs_modeset_enable_vblank_sync_object(f, &p);
	case NV_RS_KMS_CMD_DISABLE_VBLANK_SYNC_OBJECT:
		return nv_rs_modeset_disable_vblank_sync_object(f, &p);
	case NV_RS_KMS_CMD_NOTIFY_VBLANK:
		return nv_rs_modeset_notify_vblank(f, &p);
	case NV_RS_KMS_CMD_SET_FLIPLOCK_GROUP:
		return nv_rs_modeset_set_fliplock_group(f, &p);
	case NV_RS_KMS_CMD_ENABLE_VBLANK_SEM_CONTROL:
		return nv_rs_modeset_enable_vblank_sem_control(f, &p);
	case NV_RS_KMS_CMD_DISABLE_VBLANK_SEM_CONTROL:
		return nv_rs_modeset_disable_vblank_sem_control(f, &p);
	case NV_RS_KMS_CMD_ACCEL_VBLANK_SEM_CONTROLS:
		return nv_rs_modeset_accel_vblank_sem_controls(f, &p);
	case NV_RS_KMS_CMD_VRR_SIGNAL_SEMAPHORE:
		return nv_rs_modeset_vrr_signal_semaphore(f, &p);
	default:
		return nv_rs_modeset_headless_disp_cmd(f, &p);
	}
}

static __poll_t nv_rs_modeset_poll(struct file *file, poll_table *wait)
{
	struct nv_rs_modeset_file *f = file->private_data;
	__poll_t mask = 0;

	if (!f)
		return EPOLLERR;
	poll_wait(file, &f->event_wq, wait);
	mutex_lock(&f->lock);
	if (f->ev_head != smp_load_acquire(&f->ev_tail) || f->unicast_event_pending)
		mask = EPOLLIN | EPOLLRDNORM;
	mutex_unlock(&f->lock);
	return mask;
}

static const struct file_operations nv_rs_modeset_fops = {
	.owner          = THIS_MODULE,
	.open           = nv_rs_modeset_open,
	.release        = nv_rs_modeset_release,
	.poll           = nv_rs_modeset_poll,
	.unlocked_ioctl = nv_rs_modeset_ioctl,
#ifdef CONFIG_COMPAT
	.compat_ioctl   = compat_ptr_ioctl,
#endif
};

static struct miscdevice nv_rs_modeset_misc = {
	.minor = MISC_DYNAMIC_MINOR,
	.name  = "nvidia-rs-modeset",
	.fops  = &nv_rs_modeset_fops,
};

static struct miscdevice nv_rs_modeset_compat_misc = {
	.minor = MISC_DYNAMIC_MINOR,
	.name  = "nvidia-modeset",
	.fops  = &nv_rs_modeset_fops,
};

static bool nv_rs_modeset_compat_registered;

struct nv_rs_modeset_rm_ops_layout {
	unsigned long version_string;
	u8 system_info[8];
	unsigned long alloc_stack;
	unsigned long free_stack;
	unsigned long enumerate_gpus;
	unsigned long open_gpu;
	unsigned long close_gpu;
	unsigned long op;
	unsigned long set_callbacks;
};

static const char nv_rs_modeset_version[] = "580.178.04";
static struct nv_rs_modeset_rm_ops_layout nv_rs_rm_ops;

/* Revokes BAR1 KMS/DRM mappings on `gpu_id`. During reversible suspend and runtime
 * teardown (`OP_QUIESCE_*` / `OP_COMMIT_*`), dynamic BAR1 mappings (`bar1_cookie != 0`)
 * are permanently revoked at commit while static BAR1 allocations (`bar1_cookie == 0`)
 * have peers drained and access suspended without setting `bar1_revoked`, so surviving
 * static BAR1 allocations remain usable after PM resume / runtime restart (`OP_RESTORE_*`).
 * On `OP_REVOKE_DYN`, only dynamic BAR1 mappings are permanently revoked. On permanent
 * PCI removal (`OP_REVOKE_LOST`), static BAR1 mappings are also permanently revoked and drained (#1525). */
static u64 kms_bar1_revoke_pass;

struct nv_rs_kms_bar1_quiesce_state {
	struct list_head link;
	u32 gpu_id;
	bool pm_quiesced;
	bool runtime_quiesced;
	u64 pm_seq;
	u64 runtime_seq;
};
static LIST_HEAD(nv_rs_kms_bar1_quiesce_list);
static u64 kms_bar1_quiesce_seq_gen;

#define KMS_BAR1_ROLLBACK_SLOTS 16
struct kms_bar1_rollback_slot {
	struct work_struct work;
	u32 gpu_id;
	bool runtime_owner;
	bool resume_only;
	u64 seq;
	bool queued;
};
static DEFINE_SPINLOCK(kms_bar1_rollback_lock);
static struct kms_bar1_rollback_slot kms_bar1_rollback_slots[KMS_BAR1_ROLLBACK_SLOTS];

static struct nv_rs_kms_bar1_quiesce_state *kms_bar1_quiesce_find_locked(u32 gpu_id)
{
	struct nv_rs_kms_bar1_quiesce_state *st;

	list_for_each_entry(st, &nv_rs_kms_bar1_quiesce_list, link) {
		if (st->gpu_id == gpu_id)
			return st;
	}
	return NULL;
}

static void kms_bar1_quiesce_reset_locked(u32 gpu_id)
{
	struct nv_rs_kms_bar1_quiesce_state *st = kms_bar1_quiesce_find_locked(gpu_id);
	struct nv_rs_kms_device *dev;

	if (st) {
		list_del(&st->link);
		kfree(st);
	}
	list_for_each_entry(dev, &nv_rs_kms_devices, link) {
		if (dev->gpu_id == gpu_id)
			dev->bar1_quiesced = false;
	}
}

static void kms_bar1_quiesce_free_all(void)
{
	struct nv_rs_kms_bar1_quiesce_state *st, *tmp;

	mutex_lock(&nv_rs_kms_lock);
	list_for_each_entry_safe(st, tmp, &nv_rs_kms_bar1_quiesce_list, link) {
		list_del(&st->link);
		kfree(st);
	}
	mutex_unlock(&nv_rs_kms_lock);
}

static bool kms_bar1_quiesce_active_locked(u32 gpu_id)
{
	struct nv_rs_kms_bar1_quiesce_state *st = kms_bar1_quiesce_find_locked(gpu_id);

	return st && (st->pm_quiesced || st->runtime_quiesced);
}

static int kms_bar1_quiesce_update_locked(u32 gpu_id, bool set, bool runtime_owner,
					  struct nv_rs_kms_bar1_quiesce_state **spare,
					  bool *out_active, bool *out_prev_owner,
					  u64 *out_seq)
{
	struct nv_rs_kms_bar1_quiesce_state *st = kms_bar1_quiesce_find_locked(gpu_id);
	struct nv_rs_kms_device *dev;
	bool active, prev_owner = false;
	u64 seq = 0;

	if (st)
		prev_owner = runtime_owner ? st->runtime_quiesced : st->pm_quiesced;
	if (!st && set) {
		if (!spare || !*spare)
			return -ENOMEM;
		st = *spare;
		*spare = NULL;
		st->gpu_id = gpu_id;
		list_add_tail(&st->link, &nv_rs_kms_bar1_quiesce_list);
	}
	if (st) {
		if (set || prev_owner) {
			seq = ++kms_bar1_quiesce_seq_gen;
			if (runtime_owner)
				st->runtime_seq = seq;
			else
				st->pm_seq = seq;
		} else {
			seq = runtime_owner ? st->runtime_seq : st->pm_seq;
		}
		if (runtime_owner)
			st->runtime_quiesced = set;
		else
			st->pm_quiesced = set;
		active = st->pm_quiesced || st->runtime_quiesced;
		if (!active) {
			list_del(&st->link);
			kfree(st);
		}
	} else {
		active = false;
	}
	list_for_each_entry(dev, &nv_rs_kms_devices, link) {
		if (dev->gpu_id == gpu_id) {
			dev->bar1_quiesced = active;
			if (set)
				kms_bar1_restore_reset_dev_locked(dev);
		}
	}
	if (out_active)
		*out_active = active;
	if (out_prev_owner)
		*out_prev_owner = prev_owner;
	if (out_seq)
		*out_seq = seq;
	return 0;
}

static bool kms_mutex_lock_until(struct mutex *lock, unsigned long deadline)
{
	while (!mutex_trylock(lock)) {
		if (!time_after(deadline, jiffies))
			return false;
		schedule_timeout_uninterruptible(1);
	}
	return true;
}

static DEFINE_SPINLOCK(kms_deferred_put_lock);
static LIST_HEAD(kms_deferred_put_mem_list);
static LIST_HEAD(kms_deferred_put_dev_list);

static void kms_deferred_put_work_fn(struct work_struct *work)
{
	(void)work;
	for (;;) {
		struct nv_rs_kms_mem_entry *entry;
		struct nv_rs_kms_device *dev;
		unsigned int puts, i;
		unsigned long flags;

		spin_lock_irqsave(&kms_deferred_put_lock, flags);
		entry = list_first_entry_or_null(&kms_deferred_put_mem_list,
						 struct nv_rs_kms_mem_entry,
						 bar1_put_link);
		if (entry) {
			list_del_init(&entry->bar1_put_link);
			dev = entry->bar1_put_dev;
			puts = entry->bar1_deferred_puts;
			entry->bar1_put_dev = NULL;
			entry->bar1_deferred_puts = 0;
			entry->bar1_put_queued = false;
			spin_unlock_irqrestore(&kms_deferred_put_lock, flags);
			for (i = 0; i < puts; i++) {
				kms_free_memory(dev, &entry->mem);
				if (dev)
					kms_close_device(dev);
			}
			continue;
		}
		dev = list_first_entry_or_null(&kms_deferred_put_dev_list,
					       struct nv_rs_kms_device,
					       bar1_put_link);
		if (!dev) {
			spin_unlock_irqrestore(&kms_deferred_put_lock, flags);
			break;
		}
		list_del_init(&dev->bar1_put_link);
		puts = dev->bar1_deferred_puts;
		dev->bar1_deferred_puts = 0;
		dev->bar1_put_queued = false;
		spin_unlock_irqrestore(&kms_deferred_put_lock, flags);
		while (puts--)
			kms_close_device(dev);
	}
}

static DECLARE_WORK(kms_deferred_put_work, kms_deferred_put_work_fn);

/* Release BAR1 revoker loop references without blocking past `deadline`: fast-path
 * non-final decrements under bounded nv_rs_kms_lock, and defer final teardown or
 * contended lock waits to nv_rs_kms_wq via intrusive links (zero allocation) while
 * retaining full ownership. */
static void kms_release_bar1_refs(struct nv_rs_kms_device *dev,
				  struct nv_rs_kms_mem_entry *entry,
				  bool has_deadline, unsigned long deadline)
{
	unsigned long flags;

	if (!has_deadline) {
		if (entry)
			kms_free_memory(dev, &entry->mem);
		if (dev)
			kms_close_device(dev);
		return;
	}
	if (time_after(deadline, jiffies) &&
	    kms_mutex_lock_until(&nv_rs_kms_lock, deadline)) {
		if (entry && entry->mem.refcount > 1 &&
		    (dev || entry->disowned)) {
			entry->mem.refcount--;
			entry = NULL;
		}
		if (!entry && dev && dev->refcount > 1) {
			dev->refcount--;
			dev = NULL;
		}
		mutex_unlock(&nv_rs_kms_lock);
		if (!entry && !dev)
			return;
	}
	if (nv_rs_kms_wq) {
		spin_lock_irqsave(&kms_deferred_put_lock, flags);
		if (entry) {
			if (!entry->bar1_put_dev)
				entry->bar1_put_dev = dev;
			entry->bar1_deferred_puts++;
			if (!entry->bar1_put_queued) {
				entry->bar1_put_queued = true;
				list_add_tail(&entry->bar1_put_link,
					      &kms_deferred_put_mem_list);
			}
		} else if (dev) {
			dev->bar1_deferred_puts++;
			if (!dev->bar1_put_queued) {
				dev->bar1_put_queued = true;
				list_add_tail(&dev->bar1_put_link,
					      &kms_deferred_put_dev_list);
			}
		}
		spin_unlock_irqrestore(&kms_deferred_put_lock, flags);
		queue_work(nv_rs_kms_wq, &kms_deferred_put_work);
		return;
	}
	pr_warn("nvidia_rs_modeset: BAR1 deferred-put workqueue unavailable; releasing synchronously\n");
	if (entry)
		kms_free_memory(dev, &entry->mem);
	if (dev)
		kms_close_device(dev);
}

static DEFINE_MUTEX(kms_bar1_restore_lock);

static bool kms_restore_bar1_until(u32 gpu_id, bool runtime_owner,
				   bool has_deadline, unsigned long deadline,
				   u64 expected_seq, bool resume_only,
				   bool *out_hold_cleared)
{
	u64 pass;
	bool still_quiesced = false;
	bool ret = true;

	if (out_hold_cleared)
		*out_hold_cleared = resume_only;
	if (has_deadline) {
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&kms_bar1_restore_lock, deadline))
			return false;
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&nv_rs_kms_lock, deadline)) {
			mutex_unlock(&kms_bar1_restore_lock);
			return false;
		}
	} else {
		mutex_lock(&kms_bar1_restore_lock);
		mutex_lock(&nv_rs_kms_lock);
	}
	if (!resume_only) {
		if (expected_seq != 0) {
			struct nv_rs_kms_bar1_quiesce_state *st =
				kms_bar1_quiesce_find_locked(gpu_id);
			u64 cur_seq = st ? (runtime_owner ? st->runtime_seq : st->pm_seq) : 0;

			if (!st || cur_seq != expected_seq) {
				mutex_unlock(&nv_rs_kms_lock);
				mutex_unlock(&kms_bar1_restore_lock);
				return true;
			}
		}
		(void)kms_bar1_quiesce_update_locked(gpu_id, false, runtime_owner, NULL,
						     &still_quiesced, NULL, NULL);
		if (still_quiesced) {
			mutex_unlock(&nv_rs_kms_lock);
			mutex_unlock(&kms_bar1_restore_lock);
			return true;
		}
		if (out_hold_cleared)
			*out_hold_cleared = true;
	} else if (kms_bar1_quiesce_active_locked(gpu_id)) {
		mutex_unlock(&nv_rs_kms_lock);
		mutex_unlock(&kms_bar1_restore_lock);
		return true;
	}
	struct nv_rs_kms_device *scan_dev;

	pass = 0;
	list_for_each_entry(scan_dev, &nv_rs_kms_devices, link) {
		if (scan_dev->gpu_id == gpu_id && scan_dev->bar1_restore_pass != 0) {
			pass = scan_dev->bar1_restore_pass;
			break;
		}
	}
	if (!pass) {
		pass = ++kms_bar1_revoke_pass;
		if (!pass)
			pass = ++kms_bar1_revoke_pass;
	}
	list_for_each_entry(scan_dev, &nv_rs_kms_devices, link) {
		if (scan_dev->gpu_id == gpu_id && scan_dev->bar1_restore_pass != pass) {
			scan_dev->bar1_restore_pass = pass;
			scan_dev->bar1_restore_next = list_first_entry_or_null(
				&scan_dev->mem_list, struct nv_rs_kms_mem_entry, link);
			scan_dev->bar1_restore_done = false;
			scan_dev->bar1_restore_retry_needed = false;
		}
	}
	mutex_unlock(&nv_rs_kms_lock);

	for (;;) {
		struct nv_rs_kms_device *dev, *target_dev = NULL;
		struct nv_rs_kms_mem_entry *entry, *target_entry = NULL;

		if (has_deadline) {
			if (!time_after(deadline, jiffies) ||
			    !kms_mutex_lock_until(&nv_rs_kms_lock, deadline)) {
				ret = false;
				break;
			}
		} else {
			mutex_lock(&nv_rs_kms_lock);
		}
		if (kms_bar1_quiesce_active_locked(gpu_id)) {
			list_for_each_entry(dev, &nv_rs_kms_devices, link) {
				if (dev->gpu_id == gpu_id)
					kms_bar1_restore_reset_dev_locked(dev);
			}
			mutex_unlock(&nv_rs_kms_lock);
			break;
		}
		list_for_each_entry(dev, &nv_rs_kms_devices, link) {
			if (dev->gpu_id != gpu_id)
				continue;
			if (dev->bar1_restore_pass != pass) {
				dev->bar1_restore_pass = pass;
				dev->bar1_restore_next = list_first_entry_or_null(
					&dev->mem_list, struct nv_rs_kms_mem_entry, link);
				dev->bar1_restore_done = false;
				dev->bar1_restore_retry_needed = false;
			} else if (dev->bar1_restore_retry_needed) {
				dev->bar1_restore_next = list_first_entry_or_null(
					&dev->mem_list, struct nv_rs_kms_mem_entry, link);
				dev->bar1_restore_done = false;
				dev->bar1_restore_retry_needed = false;
			}
			if (dev->bar1_restore_done)
				continue;
			entry = dev->bar1_restore_next;
			while (entry) {
				struct nv_rs_kms_mem_entry *next =
					(entry->link.next == &dev->mem_list) ?
					NULL : list_next_entry(entry, link);

				dev->bar1_restore_next = next;
				if (entry->mem.is_vidmem && !entry->mem.bar1_revoked &&
				    entry->mem.bar1_restore_done_pass != pass) {
					entry->mem.refcount++;
					dev->refcount++;
					target_dev = dev;
					target_entry = entry;
					break;
				}
				entry = next;
			}
			if (target_entry)
				break;
			dev->bar1_restore_next = NULL;
			dev->bar1_restore_done = true;
		}
		if (!target_entry) {
			list_for_each_entry(dev, &nv_rs_kms_devices, link) {
				if (dev->gpu_id == gpu_id && dev->bar1_restore_pass == pass)
					kms_bar1_restore_reset_dev_locked(dev);
			}
			mutex_unlock(&nv_rs_kms_lock);
			break;
		}
		mutex_unlock(&nv_rs_kms_lock);

		if (!kms_restore_mem_bar1_revokers(gpu_id, &target_entry->mem,
						   has_deadline, deadline)) {
			if (!has_deadline ||
			    (time_after(deadline, jiffies) &&
			     kms_mutex_lock_until(&nv_rs_kms_lock, deadline))) {
				if (!has_deadline)
					mutex_lock(&nv_rs_kms_lock);
				if (target_dev->bar1_restore_pass == pass &&
				    !target_entry->disowned) {
					target_dev->bar1_restore_next = target_entry;
					target_dev->bar1_restore_done = false;
				} else if (target_dev->bar1_restore_pass == pass) {
					target_dev->bar1_restore_retry_needed = true;
					target_dev->bar1_restore_done = false;
				}
				mutex_unlock(&nv_rs_kms_lock);
			} else {
				target_dev->bar1_restore_retry_needed = true;
				target_dev->bar1_restore_done = false;
			}
			kms_release_bar1_refs(target_dev, target_entry,
					      has_deadline, deadline);
			ret = false;
			break;
		}
		target_entry->mem.bar1_restore_done_pass = pass;
		kms_release_bar1_refs(target_dev, target_entry,
				      has_deadline, deadline);
	}
	mutex_unlock(&kms_bar1_restore_lock);
	return ret;
}

static void kms_bar1_rollback_work_fn(struct work_struct *work)
{
	struct kms_bar1_rollback_slot *slot =
		container_of(work, struct kms_bar1_rollback_slot, work);
	unsigned long flags;
	u32 gpu_id;
	bool runtime_owner, resume_only;
	u64 seq;

	spin_lock_irqsave(&kms_bar1_rollback_lock, flags);
	gpu_id = slot->gpu_id;
	runtime_owner = slot->runtime_owner;
	resume_only = slot->resume_only;
	seq = slot->seq;
	slot->gpu_id = 0;
	slot->resume_only = false;
	slot->seq = 0;
	slot->queued = false;
	spin_unlock_irqrestore(&kms_bar1_rollback_lock, flags);

	if (gpu_id)
		(void)kms_restore_bar1_until(gpu_id, runtime_owner, false, 0, seq,
					     resume_only, NULL);
}

static void kms_schedule_bar1_rollback(u32 gpu_id, bool runtime_owner, u64 seq,
				       bool resume_only)
{
	unsigned long flags;
	bool queued = false;
	unsigned int i;

	spin_lock_irqsave(&kms_bar1_rollback_lock, flags);
	if (nv_rs_kms_wq) {
		for (i = 0; i < KMS_BAR1_ROLLBACK_SLOTS; i++) {
			struct kms_bar1_rollback_slot *s = &kms_bar1_rollback_slots[i];

			if (!s->queued) {
				s->gpu_id = gpu_id;
				s->runtime_owner = runtime_owner;
				s->resume_only = resume_only;
				s->seq = seq;
				s->queued = true;
				queue_work(nv_rs_kms_wq, &s->work);
				queued = true;
				break;
			}
		}
	}
	spin_unlock_irqrestore(&kms_bar1_rollback_lock, flags);

	if (!queued)
		pr_warn("nvidia_rs_modeset: BAR1 quiesce rollback queue unavailable for gpu_id=0x%08x; retaining containment\n",
			gpu_id);
}

static int kms_revoke_bar1_deadline(u32 gpu_id, bool include_static,
				    bool permanent, bool runtime_owner,
				    bool has_deadline, unsigned long deadline)
{
	struct nv_rs_kms_bar1_quiesce_state *spare = NULL;
	bool quiesce_set = false;
	u64 quiesce_seq = 0;
	int ret = 0;
	u64 pass;

	if (has_deadline && !time_after(deadline, jiffies))
		return -EBUSY;

	if (has_deadline) {
		if (!kms_mutex_lock_until(&nv_rs_kms_lock, deadline))
			return -EBUSY;
	} else {
		mutex_lock(&nv_rs_kms_lock);
	}
	if (!permanent) {
		bool prev_owner = false;

		if (!kms_bar1_quiesce_find_locked(gpu_id)) {
			if (has_deadline) {
				spare = kzalloc(sizeof(*spare), GFP_NOWAIT | __GFP_NOWARN);
				if (!spare) {
					mutex_unlock(&nv_rs_kms_lock);
					return -EBUSY;
				}
			} else {
				mutex_unlock(&nv_rs_kms_lock);
				spare = kzalloc(sizeof(*spare), GFP_KERNEL);
				mutex_lock(&nv_rs_kms_lock);
			}
		}
		ret = kms_bar1_quiesce_update_locked(gpu_id, true, runtime_owner,
						     &spare, NULL, &prev_owner,
						     &quiesce_seq);
		if (ret) {
			mutex_unlock(&nv_rs_kms_lock);
			kfree(spare);
			return ret;
		}
		/* Only roll back a hold this call transitioned from false to true;
		 * preserve an earlier failed stop's containment on retry. */
		quiesce_set = !prev_owner;
	}
	pass = ++kms_bar1_revoke_pass;
	{
		struct nv_rs_kms_device *dev;

		list_for_each_entry(dev, &nv_rs_kms_devices, link) {
			if (dev->gpu_id == gpu_id) {
				dev->bar1_revoke_epoch++;
				kms_bar1_restore_reset_dev_locked(dev);
			}
		}
	}
	mutex_unlock(&nv_rs_kms_lock);
	kfree(spare);

	for (;;) {
		struct nv_rs_kms_device *dev, *target_dev = NULL;
		struct nv_rs_kms_mem_entry *entry, *target_entry = NULL;
		int err;

		if (has_deadline) {
			if (!time_after(deadline, jiffies) ||
			    !kms_mutex_lock_until(&nv_rs_kms_lock, deadline)) {
				if (!ret)
					ret = -EBUSY;
				break;
			}
		} else {
			mutex_lock(&nv_rs_kms_lock);
		}
		list_for_each_entry(dev, &nv_rs_kms_devices, link) {
			if (dev->gpu_id != gpu_id)
				continue;
			list_for_each_entry(entry, &dev->mem_list, link) {
				bool match = include_static
					? (entry->mem.is_vidmem && entry->mem.bar1_phys != 0)
					: (entry->mem.bar1_cookie != 0);

				if (match && !entry->mem.bar1_zap_done &&
				    entry->mem.bar1_revoke_pass != pass) {
					entry->mem.bar1_revoke_pass = pass;
					entry->mem.refcount++;
					dev->refcount++;
					target_dev = dev;
					target_entry = entry;
					break;
				}
			}
			if (target_entry)
				break;
		}
		mutex_unlock(&nv_rs_kms_lock);

		if (!target_entry)
			break;
		err = kms_zap_mem_bar1_revokers_until(&target_entry->mem, deadline,
						      permanent);
		if (err == 0 && permanent) {
			if (has_deadline) {
				if (kms_mutex_lock_until(&nv_rs_kms_lock, deadline)) {
					target_entry->mem.bar1_zap_done = true;
					mutex_unlock(&nv_rs_kms_lock);
				} else if (!ret) {
					ret = -EBUSY;
				}
			} else {
				mutex_lock(&nv_rs_kms_lock);
				target_entry->mem.bar1_zap_done = true;
				mutex_unlock(&nv_rs_kms_lock);
			}
		} else if (err && !ret) {
			ret = err;
		}
		kms_release_bar1_refs(target_dev, target_entry,
				      has_deadline, deadline);
	}
	if (ret && !permanent && quiesce_set) {
		bool hold_cleared = false;

		if (!kms_restore_bar1_until(gpu_id, runtime_owner, has_deadline,
					    deadline, quiesce_seq, false,
					    &hold_cleared) && has_deadline)
			kms_schedule_bar1_rollback(gpu_id, runtime_owner,
						   hold_cleared ? 0 : quiesce_seq,
						   hold_cleared);
	}
	return ret;
}

/* Commit after NV_RS_BAR1_OP_QUIESCE_{SUSPEND,RUNTIME} has drained peers:
 * dynamic BAR1 (`bar1_cookie != 0`) is permanently revoked and surviving static BAR1 CPU
 * VMAs are zapped/suspended until the corresponding OP_RESTORE_* clears quiesce ownership.
 * Returns -EBUSY when `has_deadline` expires before acquiring `nv_rs_kms_lock`. */
static int kms_commit_bar1_suspend(u32 gpu_id, bool has_deadline,
				   unsigned long deadline)
{
	int ret = 0;
	u64 pass;

	if (has_deadline) {
		if (!time_after(deadline, jiffies) ||
		    !kms_mutex_lock_until(&nv_rs_kms_lock, deadline))
			return -EBUSY;
	} else {
		mutex_lock(&nv_rs_kms_lock);
	}
	pass = ++kms_bar1_revoke_pass;
	{
		struct nv_rs_kms_device *dev;

		list_for_each_entry(dev, &nv_rs_kms_devices, link) {
			if (dev->gpu_id == gpu_id) {
				dev->bar1_revoke_epoch++;
				kms_bar1_restore_reset_dev_locked(dev);
			}
		}
	}
	mutex_unlock(&nv_rs_kms_lock);

	for (;;) {
		struct nv_rs_kms_device *dev, *target_dev = NULL;
		struct nv_rs_kms_mem_entry *entry, *target_entry = NULL;
		bool permanent = false;

		if (has_deadline) {
			if (!time_after(deadline, jiffies) ||
			    !kms_mutex_lock_until(&nv_rs_kms_lock, deadline))
				return -EBUSY;
		} else {
			mutex_lock(&nv_rs_kms_lock);
		}
		list_for_each_entry(dev, &nv_rs_kms_devices, link) {
			if (dev->gpu_id != gpu_id)
				continue;
			list_for_each_entry(entry, &dev->mem_list, link) {
				bool match = entry->mem.is_vidmem && entry->mem.bar1_phys != 0;

				if (match && !entry->mem.bar1_zap_done &&
				    entry->mem.bar1_revoke_pass != pass) {
					entry->mem.bar1_revoke_pass = pass;
					permanent = entry->mem.bar1_cookie != 0;
					entry->mem.refcount++;
					dev->refcount++;
					target_dev = dev;
					target_entry = entry;
					break;
				}
			}
			if (target_entry)
				break;
		}
		mutex_unlock(&nv_rs_kms_lock);

		if (!target_entry)
			break;
		{
			int err = kms_commit_mem_bar1_revokers(&target_entry->mem,
							       permanent,
							       has_deadline,
							       deadline);

			if (err) {
				if (!ret)
					ret = err;
			} else if (permanent) {
				if (has_deadline) {
					if (kms_mutex_lock_until(&nv_rs_kms_lock, deadline)) {
						target_entry->mem.bar1_zap_done = true;
						mutex_unlock(&nv_rs_kms_lock);
					} else if (!ret) {
						ret = -EBUSY;
					}
				} else {
					mutex_lock(&nv_rs_kms_lock);
					target_entry->mem.bar1_zap_done = true;
					mutex_unlock(&nv_rs_kms_lock);
				}
			}
		}
		kms_release_bar1_refs(target_dev, target_entry,
				      has_deadline, deadline);
	}
	return ret;
}

/* Matches enum nv_rs_bar1_op in kernel-open/nvidia/rmapi_node.h. */
static int kms_bar1_op(u32 gpu_id, u32 op, bool has_deadline, unsigned long deadline)
{
	unsigned long dl = has_deadline ? deadline : (jiffies + 10 * HZ);

	switch (op) {
	case 0U: /* NV_RS_BAR1_OP_QUIESCE_SUSPEND: reversible PM peer drain (dyn + static) */
		return kms_revoke_bar1_deadline(gpu_id, true, false, false,
						has_deadline, dl);
	case 1U: /* NV_RS_BAR1_OP_COMMIT_PM_SUSPEND: commit dyn permanent + suspend static */
		return kms_commit_bar1_suspend(gpu_id, has_deadline, dl);
	case 2U: /* NV_RS_BAR1_OP_RESTORE_SUSPEND: clear PM quiesce + reopen if unquiesced */
		return kms_restore_bar1_until(gpu_id, false, has_deadline, deadline,
					      0, false, NULL) ? 0 : -EBUSY;
	case 3U: /* NV_RS_BAR1_OP_REVOKE_LOST: permanent revoke on lost GPU */
		return kms_revoke_bar1_deadline(gpu_id, true, true, false,
						has_deadline, dl);
	case 4U: /* NV_RS_BAR1_OP_REVOKE_DYN: full dynamic BAR1 revoke outside quiesce */
		return kms_revoke_bar1_deadline(gpu_id, false, true, false,
						has_deadline, dl);
	case 5U: /* NV_RS_BAR1_OP_QUIESCE_RUNTIME: reversible runtime peer drain (dyn + static) */
		return kms_revoke_bar1_deadline(gpu_id, true, false, true,
						has_deadline, dl);
	case 6U: /* NV_RS_BAR1_OP_COMMIT_RUNTIME: commit dyn permanent + suspend static */
		return kms_commit_bar1_suspend(gpu_id, has_deadline, dl);
	case 7U: /* NV_RS_BAR1_OP_RESTORE_RUNTIME: clear runtime quiesce + reopen if unquiesced */
		return kms_restore_bar1_until(gpu_id, true, has_deadline, deadline,
					      0, false, NULL) ? 0 : -EBUSY;
	default:
		return -EINVAL;
	}
}

static int __init nv_rs_modeset_init(void)
{
	int ret;
	u32 ops_st;
	umode_t devnode_mode;

	if (virtual_heads < 1 || virtual_heads > NV_RS_KMS_MAX_HEADS) {
		pr_err("nvidia_rs_modeset: virtual_heads must be between 1 and %u\n",
		       NV_RS_KMS_MAX_HEADS);
		return -EINVAL;
	}

	if (virtual_edid_hex) {
		ret = nv_rs_virtual_edid_parse(virtual_edid_hex);
		if (ret) {
			pr_err("nvidia_rs_modeset: virtual_edid_hex must be one valid 128-byte EDID block as 256 hex digits\n");
			return ret;
		}
		pr_info("nvidia_rs_modeset: virtual connector uses the supplied EDID\n");
	}

	/* Verify RM ops handshake with nvidia_rs.ko & register hotplug/PM callbacks (#466). */
	memset(&nv_rs_rm_ops, 0, sizeof(nv_rs_rm_ops));
	nv_rs_rm_ops.version_string = (unsigned long)nv_rs_modeset_version;
	ops_st = nv_rs_modeset_get_rm_ops(&nv_rs_rm_ops);
	if (ops_st != 0)
		pr_warn("nvidia_rs_modeset: nv_rs_modeset_get_rm_ops returned 0x%x\n", ops_st);
	nv_rs_kms_wq = alloc_workqueue("nv_rs_kms_wq", WQ_HIGHPRI | WQ_UNBOUND, 0);
	if (!nv_rs_kms_wq)
		return -ENOMEM;
	{
		unsigned int i;

		for (i = 0; i < KMS_BAR1_ROLLBACK_SLOTS; i++)
			INIT_WORK(&kms_bar1_rollback_slots[i].work,
				  kms_bar1_rollback_work_fn);
	}
	nv_rs_modeset_set_callbacks(&nv_rs_ms_rm_callbacks);
	nv_rs_modeset_register_bar1_revoke(kms_bar1_op);

	devnode_mode = nv_rs_device_file_initial_mode();
	nv_rs_modeset_misc.mode = devnode_mode;
	nv_rs_modeset_compat_misc.mode = devnode_mode;
	ret = misc_register(&nv_rs_modeset_misc);
	if (ret) {
		nv_rs_modeset_register_bar1_revoke(NULL);
		nv_rs_modeset_set_callbacks(NULL);
		destroy_workqueue(nv_rs_kms_wq);
		nv_rs_kms_wq = NULL;
		kms_bar1_quiesce_free_all();
		return ret;
	}
	if (misc_register(&nv_rs_modeset_compat_misc) == 0)
		nv_rs_modeset_compat_registered = true;
	if (modeset_sysfs_compat && nv_rs_modeset_compat_registered &&
	    THIS_MODULE->mkobj.kobj.parent)
		nv_rs_sysfs_nvidia_modeset_linked =
			sysfs_create_link_nowarn(THIS_MODULE->mkobj.kobj.parent,
						 &THIS_MODULE->mkobj.kobj,
						 "nvidia_modeset") == 0;

	pr_info("nvidia_rs_modeset: registered /dev/nvidia-rs-modeset%s (standalone KAPI, virtual_display=%u)\n",
		nv_rs_modeset_compat_registered ? " and /dev/nvidia-modeset" : "",
		virtual_display ? 1u : 0u);
	return 0;
}

static void __exit nv_rs_modeset_exit(void)
{
	nv_rs_modeset_register_bar1_revoke(NULL);
	nv_rs_modeset_set_callbacks(NULL);
	/* Drains kms_deferred_put_work and BAR1 rollback work before sessions are parked. */
	if (nv_rs_kms_wq)
		flush_workqueue(nv_rs_kms_wq);
	/* Buffers and scanout backings whose client free never confirmed stay parked in the core
	 * module: it owns them after this unload and releases them once the GPU itself is gone. */
	if (nv_rs_sysfs_nvidia_modeset_linked) {
		sysfs_remove_link(THIS_MODULE->mkobj.kobj.parent, "nvidia_modeset");
		nv_rs_sysfs_nvidia_modeset_linked = false;
	}
	kms_retire_retained_sessions(0U, false);
	/* Per-GPU snapshot buffers and sysmem flush buffers park/free while the unresolved-session
	 * and quarantine lists are still present to judge ownership. */
	kep_gpu_state_free_all();
	/* A session whose root free never confirmed still owns buffers the firmware may be writing
	 * through.  Upstream leaves them on this module's list, which the unload then destroys while
	 * their retention slots stay consumed in the core module.  Parking hands them to that module
	 * instead: it outlives this unload, retries the free on the next open of the GPU, and keeps
	 * them allocated when the GPU itself is gone. */
	for (;;) {
		struct nv_rs_kms_retained_session *s;
		int i;

		mutex_lock(&nv_rs_kms_lock);
		if (list_empty(&nv_rs_retained_session_list)) {
			mutex_unlock(&nv_rs_kms_lock);
			break;
		}
		s = list_first_entry(&nv_rs_retained_session_list,
				     struct nv_rs_kms_retained_session, link);
		list_del_init(&s->link);
		mutex_unlock(&nv_rs_kms_lock);
		pr_warn("nvidia_rs_modeset: parking the buffers of retained client 0x%x\n",
			s->h_client);
		if (s->core_pb.os_handle)
			nv_rs_modeset_dma_park(&s->core_pb, s->gpu_id, s->h_client);
		for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {
			if (s->crc_notifier_buf[i].os_handle)
				nv_rs_modeset_dma_park(&s->crc_notifier_buf[i],
						       s->gpu_id, s->h_client);
			if (s->win_pb[i].os_handle)
				nv_rs_modeset_dma_park(&s->win_pb[i], s->gpu_id,
						       s->h_client);
		}
		/* The scanout backings the session retained go the same way: freeing the session
		 * without them would leave their DMA mappings and pages unreachable. */
		kms_park_retained_mem_list(&s->retained_mem_list, s->gpu_id, s->h_client);
		kfree(s);
	}
	kms_kepler_quarantine_exit();
	if (nv_rs_modeset_compat_registered) {
		misc_deregister(&nv_rs_modeset_compat_misc);
		nv_rs_modeset_compat_registered = false;
	}
	misc_deregister(&nv_rs_modeset_misc);
	{
		unsigned long qflags;

		spin_lock_irqsave(&nv_rs_kms_quarantined_lock, qflags);
		kms_quarantine_exiting = true;
		spin_unlock_irqrestore(&nv_rs_kms_quarantined_lock, qflags);
	}
	cancel_delayed_work_sync(&kms_quarantine_work);
	if (nv_rs_kms_wq) {
		destroy_workqueue(nv_rs_kms_wq);
		nv_rs_kms_wq = NULL;
	}
	kms_bar1_quiesce_free_all();
	kms_quarantined_vidmem_free_all();
	pr_info("nvidia_rs_modeset: unloaded\n");
}

module_init(nv_rs_modeset_init);
module_exit(nv_rs_modeset_exit);
MODULE_LICENSE("Dual MIT/GPL");
MODULE_DESCRIPTION("nvdriver standalone modeset & KAPI module (/dev/nvidia-rs-modeset)");
#if defined(NV_RS_HAVE_MODULE_IMPORT_NS_STR) || LINUX_VERSION_CODE >= KERNEL_VERSION(6, 13, 0)
MODULE_IMPORT_NS("DMA_BUF");
#elif LINUX_VERSION_CODE >= KERNEL_VERSION(5, 16, 0) || defined(RHEL_RELEASE_CODE)
MODULE_IMPORT_NS(DMA_BUF);
#endif
