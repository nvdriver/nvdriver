// SPDX-License-Identifier: MIT
/*
 * Clean-room standalone Linux DRM Atomic KMS / GEM / PRIME / Syncobj / Explicit Sync
 * driver for nvdriver/nvdriver (nvidia_rs_drm.ko).
 *
 * Pairs directly with standalone `nvidia_rs_modeset.ko` (zero stock companion
 * modules required) and implements the complete NVIDIA 580.178.04
 * `nvidia-drm-ioctl.h` UAPI (all 24 DRM_IOCTL_NVIDIA_* ioctls 0x00..0x18) plus
 * R620 explicit-sync syncobj ioctls (0x1d/0x1e), multi-GPU PCI binding, Mesa GBM
 * auto-discovery (`compat_drm_name=1` -> `"nvidia-drm"`), Atomic KMS (CRTCs with
 * GAMMA_LUT/DEGAMMA_LUT/CTM and VRR_ENABLED, Planes with NVIDIA BlockLinear 2D
 * modifiers, Encoders, Connectors + live EDID + vrr_capable, Framebuffers, Dumb
 * Buffers, Vblank), PRIME DMA-BUF import/export, SEMSURF `dma_fence`/`sync_file`/
 * `drm_syncobj` explicit sync, and boot `simpledrm`/`efifb` handoff.
 */
#include <linux/atomic.h>
#include <linux/capability.h>
#include <linux/completion.h>
#include <linux/delay.h>
#include <linux/dma-buf.h>
#include <linux/dma-fence.h>
#include <linux/dma-fence-chain.h>
#include <linux/dma-resv.h>
#include <linux/fdtable.h>
#include <linux/file.h>
#ifdef NV_RS_HAVE_LINUX_IOSYS_MAP_H
#include <linux/iosys-map.h>
#endif
#include <linux/limits.h>
#include <linux/list.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/overflow.h>
#include <linux/pci.h>
#include <linux/platform_device.h>
#include <linux/sched/mm.h>
#include <linux/sched/signal.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/sync_file.h>
#include <linux/timer.h>
#include <linux/uaccess.h>
#include <linux/version.h>
#include <linux/vmalloc.h>

#ifdef NV_RS_HAVE_LINUX_APERTURE_H
#include <linux/aperture.h>
#elif defined(NV_RS_HAVE_DRM_APERTURE_H)
#include <drm/drm_aperture.h>
#endif

#include <drm/drm_atomic.h>
#include <drm/drm_atomic_helper.h>
#include <drm/drm_blend.h>
#include <drm/drm_color_mgmt.h>
#include <drm/drm_connector.h>
#include <drm/drm_crtc.h>
#include <drm/drm_drv.h>
#include <drm/drm_edid.h>
#include <drm/drm_encoder.h>
#include <drm/drm_file.h>
#include <drm/drm_fourcc.h>
#include <drm/drm_framebuffer.h>
#include <drm/drm_gem.h>
#include <drm/drm_gem_atomic_helper.h>
#include <drm/drm_gem_framebuffer_helper.h>
#include <drm/drm_ioctl.h>
#include <drm/drm_mode_config.h>
#include <drm/drm_modeset_helper.h>
#include <drm/drm_plane.h>
#include <drm/drm_prime.h>
#include <drm/drm_probe_helper.h>
#include <drm/drm_syncobj.h>
#include <drm/drm_vblank.h>

#ifdef NV_RS_HAVE_DRM_CLIENTS_CLIENT_SETUP_H
#include <drm/clients/drm_client_setup.h>
#elif defined(NV_RS_HAVE_DRM_CLIENT_SETUP_H)
#include <drm/drm_client_setup.h>
#endif

#ifdef NV_RS_HAVE_DRM_FBDEV_TTM_H
#include <drm/drm_fbdev_ttm.h>
#elif defined(NV_RS_HAVE_DRM_FBDEV_GENERIC_H)
#include <drm/drm_fbdev_generic.h>
#endif

#include "nv_rs_kms_abi.h"

#ifdef NV_RS_HAVE_MODULE_IMPORT_NS_STR
MODULE_IMPORT_NS("DMA_BUF");
#elif LINUX_VERSION_CODE >= KERNEL_VERSION(5, 16, 0) || defined(RHEL_RELEASE_CODE)
MODULE_IMPORT_NS(DMA_BUF);
#endif

static bool modeset = true;
module_param(modeset, bool, 0444);
MODULE_PARM_DESC(modeset, "Enable atomic kernel modesetting (default 1)");

static bool fbdev;
module_param(fbdev, bool, 0444);
MODULE_PARM_DESC(fbdev, "Enable DRM fbdev console emulation & boot simpledrm/efifb handoff (default 0)");

static bool compat_drm_name = true;
module_param(compat_drm_name, bool, 0444);
MODULE_PARM_DESC(compat_drm_name,
		 "Report DRM driver name \"nvidia-drm\" for Mesa GBM/EGL auto-discovery (default 1; 0=\"nvidia-rs-drm\")");

/* =========================================================================
 * Exact 580.178.04 + R620 nvidia-drm UAPI definitions (24 x 580 + 0x1d/0x1e)
 * ========================================================================= */

#define DRM_NVIDIA_GET_CRTC_CRC32                   0x00
#define DRM_NVIDIA_GEM_IMPORT_NVKMS_MEMORY          0x01
#define DRM_NVIDIA_GEM_IMPORT_USERSPACE_MEMORY      0x02
#define DRM_NVIDIA_GET_DEV_INFO                     0x03
#define DRM_NVIDIA_FENCE_SUPPORTED                  0x04
#define DRM_NVIDIA_PRIME_FENCE_CONTEXT_CREATE       0x05
#define DRM_NVIDIA_GEM_PRIME_FENCE_ATTACH           0x06
#define DRM_NVIDIA_GET_CLIENT_CAPABILITY            0x08
#define DRM_NVIDIA_GEM_EXPORT_NVKMS_MEMORY          0x09
#define DRM_NVIDIA_GEM_MAP_OFFSET                   0x0a
#define DRM_NVIDIA_GEM_ALLOC_NVKMS_MEMORY           0x0b
#define DRM_NVIDIA_GET_CRTC_CRC32_V2                0x0c
#define DRM_NVIDIA_GEM_EXPORT_DMABUF_MEMORY         0x0d
#define DRM_NVIDIA_GEM_IDENTIFY_OBJECT              0x0e
#define DRM_NVIDIA_DMABUF_SUPPORTED                 0x0f
#define DRM_NVIDIA_GET_DPY_ID_FOR_CONNECTOR_ID      0x10
#define DRM_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID      0x11
#define DRM_NVIDIA_GRANT_PERMISSIONS                0x12
#define DRM_NVIDIA_REVOKE_PERMISSIONS               0x13
#define DRM_NVIDIA_SEMSURF_FENCE_CTX_CREATE         0x14
#define DRM_NVIDIA_SEMSURF_FENCE_CREATE             0x15
#define DRM_NVIDIA_SEMSURF_FENCE_WAIT               0x16
#define DRM_NVIDIA_SEMSURF_FENCE_ATTACH             0x17
#define DRM_NVIDIA_GET_DRM_FILE_UNIQUE_ID           0x18
#define DRM_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT  0x1d
#define DRM_NVIDIA_SYNCOBJ_GET_SYNCFD               0x1e

#define NV_GEM_ALLOC_NO_SCANOUT                     (1U << 0)

struct drm_nvidia_gem_import_nvkms_memory_params {
	u64 mem_size;
	u64 nvkms_params_ptr;
	u64 nvkms_params_size;
	u32 handle;
	u32 __pad;
};

struct drm_nvidia_gem_import_userspace_memory_params {
	u64 size;
	u64 address;
	u32 handle;
};

struct drm_nvidia_get_dev_info_params {
	u32 gpu_id;
	u32 mig_device;
	u32 primary_index;
	u32 supports_alloc;
	u32 generic_page_kind;
	u32 page_kind_generation;
	u32 sector_layout;
	u32 supports_sync_fd;
	u32 supports_semsurf;
};

struct drm_nvidia_prime_fence_context_create_params {
	u32 handle;
	u32 index;
	u64 size;
	u64 import_mem_nvkms_params_ptr;
	u64 import_mem_nvkms_params_size;
	u64 event_nvkms_params_ptr;
	u64 event_nvkms_params_size;
};

struct drm_nvidia_gem_prime_fence_attach_params {
	u32 handle;
	u32 fence_context_handle;
	u32 sem_thresh;
	u32 __pad;
};

struct drm_nvidia_get_client_capability_params {
	u64 capability;
	u64 value;
};

struct drm_nvidia_crtc_crc32 {
	u32 value;
	u8  supported;
	u8  __pad0;
	u16 __pad1;
};

struct drm_nvidia_crtc_crc32_v2_out {
	struct drm_nvidia_crtc_crc32 compositorCrc32;
	struct drm_nvidia_crtc_crc32 rasterGeneratorCrc32;
	struct drm_nvidia_crtc_crc32 outputCrc32;
};

struct drm_nvidia_get_crtc_crc32_v2_params {
	u32 crtc_id;
	struct drm_nvidia_crtc_crc32_v2_out crc32;
};

struct drm_nvidia_get_crtc_crc32_params {
	u32 crtc_id;
	u32 crc32;
};

struct drm_nvidia_gem_export_nvkms_memory_params {
	u32 handle;
	u32 __pad;
	u64 nvkms_params_ptr;
	u64 nvkms_params_size;
};

struct drm_nvidia_gem_map_offset_params {
	u32 handle;
	u32 __pad;
	u64 offset;
};

struct drm_nvidia_gem_alloc_nvkms_memory_params {
	u32 handle;
	u8  block_linear;
	u8  compressible;
	u16 __pad0;
	u64 memory_size;
	u32 flags;
	u32 __pad1;
};

struct drm_nvidia_gem_export_dmabuf_memory_params {
	u32 handle;
	u32 __pad;
	u64 nvkms_params_ptr;
	u64 nvkms_params_size;
};

enum drm_nvidia_gem_object_type {
	NV_GEM_OBJECT_NVKMS      = 0,
	NV_GEM_OBJECT_DMABUF     = 1,
	NV_GEM_OBJECT_USERMEMORY = 2,
	NV_GEM_OBJECT_UNKNOWN    = 0x7fffffff,
};

struct drm_nvidia_gem_identify_object_params {
	u32 handle;
	u32 object_type;
};

struct drm_nvidia_get_dpy_id_for_connector_id_params {
	u32 connectorId;
	u32 dpyId;
};

struct drm_nvidia_get_connector_id_for_dpy_id_params {
	u32 dpyId;
	u32 connectorId;
};

struct drm_nvidia_grant_permissions_params {
	s32 fd;
	u32 dpyId;
	u32 type;
};

struct drm_nvidia_revoke_permissions_params {
	u32 dpyId;
	u32 type;
};

struct drm_nvidia_semsurf_fence_ctx_create_params {
	u64 index;
	u64 nvkms_params_ptr;
	u64 nvkms_params_size;
	u32 handle;
	u32 __pad;
};

struct drm_nvidia_semsurf_fence_create_params {
	u32 fence_context_handle;
	u32 timeout_value_ms;
	u64 wait_value;
	s32 fd;
	u32 __pad;
};

struct drm_nvidia_semsurf_fence_wait_params {
	u32 fence_context_handle;
	s32 fd;
	u64 pre_wait_value;
	u64 post_wait_value;
};

struct drm_nvidia_semsurf_fence_attach_params {
	u32 handle;
	u32 fence_context_handle;
	u32 timeout_value_ms;
	u32 shared;
	u64 wait_value;
};

struct drm_nvidia_get_drm_file_unique_id_params {
	u64 id;
};

struct drm_nvidia_semsurf_export_to_syncobj_point_params {
	u32 fence_context_handle;
	u32 syncobj_handle;
	u64 wait_value;
	u64 syncobj_point;
};

struct drm_nvidia_syncobj_get_syncfd_params {
	u32 syncobj_handle;
	s32 fd;
	u64 syncobj_point;
};

#define DRM_IOCTL_NVIDIA_GET_CRTC_CRC32 \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_CRTC_CRC32, \
		 struct drm_nvidia_get_crtc_crc32_params)
#define DRM_IOCTL_NVIDIA_GEM_IMPORT_NVKMS_MEMORY \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_IMPORT_NVKMS_MEMORY, \
		 struct drm_nvidia_gem_import_nvkms_memory_params)
#define DRM_IOCTL_NVIDIA_GEM_IMPORT_USERSPACE_MEMORY \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_IMPORT_USERSPACE_MEMORY, \
		 struct drm_nvidia_gem_import_userspace_memory_params)
#define DRM_IOCTL_NVIDIA_GET_DEV_INFO \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_DEV_INFO, \
		 struct drm_nvidia_get_dev_info_params)
#define DRM_IOCTL_NVIDIA_FENCE_SUPPORTED \
	DRM_IO(DRM_COMMAND_BASE + DRM_NVIDIA_FENCE_SUPPORTED)
#define DRM_IOCTL_NVIDIA_PRIME_FENCE_CONTEXT_CREATE \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_PRIME_FENCE_CONTEXT_CREATE, \
		 struct drm_nvidia_prime_fence_context_create_params)
#define DRM_IOCTL_NVIDIA_GEM_PRIME_FENCE_ATTACH \
	DRM_IOW(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_PRIME_FENCE_ATTACH, \
		struct drm_nvidia_gem_prime_fence_attach_params)
#define DRM_IOCTL_NVIDIA_GET_CLIENT_CAPABILITY \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_CLIENT_CAPABILITY, \
		 struct drm_nvidia_get_client_capability_params)
#define DRM_IOCTL_NVIDIA_GEM_EXPORT_NVKMS_MEMORY \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_EXPORT_NVKMS_MEMORY, \
		 struct drm_nvidia_gem_export_nvkms_memory_params)
#define DRM_IOCTL_NVIDIA_GEM_MAP_OFFSET \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_MAP_OFFSET, \
		 struct drm_nvidia_gem_map_offset_params)
#define DRM_IOCTL_NVIDIA_GEM_ALLOC_NVKMS_MEMORY \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_ALLOC_NVKMS_MEMORY, \
		 struct drm_nvidia_gem_alloc_nvkms_memory_params)
#define DRM_IOCTL_NVIDIA_GET_CRTC_CRC32_V2 \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_CRTC_CRC32_V2, \
		 struct drm_nvidia_get_crtc_crc32_v2_params)
#define DRM_IOCTL_NVIDIA_GEM_EXPORT_DMABUF_MEMORY \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_EXPORT_DMABUF_MEMORY, \
		 struct drm_nvidia_gem_export_dmabuf_memory_params)
#define DRM_IOCTL_NVIDIA_GEM_IDENTIFY_OBJECT \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_IDENTIFY_OBJECT, \
		 struct drm_nvidia_gem_identify_object_params)
#define DRM_IOCTL_NVIDIA_DMABUF_SUPPORTED \
	DRM_IO(DRM_COMMAND_BASE + DRM_NVIDIA_DMABUF_SUPPORTED)
#define DRM_IOCTL_NVIDIA_GET_DPY_ID_FOR_CONNECTOR_ID \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_DPY_ID_FOR_CONNECTOR_ID, \
		 struct drm_nvidia_get_dpy_id_for_connector_id_params)
#define DRM_IOCTL_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID, \
		 struct drm_nvidia_get_connector_id_for_dpy_id_params)
#define DRM_IOCTL_NVIDIA_GRANT_PERMISSIONS \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GRANT_PERMISSIONS, \
		 struct drm_nvidia_grant_permissions_params)
#define DRM_IOCTL_NVIDIA_REVOKE_PERMISSIONS \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_REVOKE_PERMISSIONS, \
		 struct drm_nvidia_revoke_permissions_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_FENCE_CTX_CREATE \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_SEMSURF_FENCE_CTX_CREATE, \
		 struct drm_nvidia_semsurf_fence_ctx_create_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_FENCE_CREATE \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_SEMSURF_FENCE_CREATE, \
		 struct drm_nvidia_semsurf_fence_create_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_FENCE_WAIT \
	DRM_IOW(DRM_COMMAND_BASE + DRM_NVIDIA_SEMSURF_FENCE_WAIT, \
		struct drm_nvidia_semsurf_fence_wait_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_FENCE_ATTACH \
	DRM_IOW(DRM_COMMAND_BASE + DRM_NVIDIA_SEMSURF_FENCE_ATTACH, \
		struct drm_nvidia_semsurf_fence_attach_params)
#define DRM_IOCTL_NVIDIA_GET_DRM_FILE_UNIQUE_ID \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_DRM_FILE_UNIQUE_ID, \
		 struct drm_nvidia_get_drm_file_unique_id_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT \
	DRM_IOW(DRM_COMMAND_BASE + DRM_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT, \
		struct drm_nvidia_semsurf_export_to_syncobj_point_params)
#define DRM_IOCTL_NVIDIA_SYNCOBJ_GET_SYNCFD \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_SYNCOBJ_GET_SYNCFD, \
		 struct drm_nvidia_syncobj_get_syncfd_params)

/* =========================================================================
 * Internal Driver Data Structures
 * ========================================================================= */

static struct nv_rs_kms_ops nv_kms;
static DEFINE_MUTEX(nv_rs_drm_list_lock);
static DEFINE_MUTEX(nv_rs_drm_reg_lock);
static bool nv_rs_drm_exiting;
static LIST_HEAD(nv_rs_drm_devices);
static atomic64_t nv_rs_drm_file_id_gen = ATOMIC64_INIT(1);

struct nv_rs_drm_file_priv {
	u64 unique_id;
};

#define NV_RS_CRTC_MAX_PENDING_FLIP_FBS 4U

struct nv_rs_drm_crtc {
	struct drm_crtc base;
	u32 head;
	struct mutex cursor_lock;
	u32 hw_cursor_fb_id;
	bool vrr_enabled;
	bool vrr_submitted;
	bool color_mgmt_supported;
	bool color_dirty;
	bool degamma_lut_enabled;
	bool gamma_lut_enabled;
	bool ctm_enabled;
	u32 degamma_lut_len;
	u32 gamma_lut_len;
	s32 ctm_csc[3][4];
	u64 color_seq;
	u64 color_dirty_gen;
	u64 pending_color_gen;
	struct drm_pending_vblank_event *pending_color_event;
	struct nv_rs_kms_color_state pending_color_req;
	struct drm_property_blob *pending_degamma_blob;
	struct drm_property_blob *pending_gamma_blob;
	struct delayed_work color_retry_work;
	u32 color_retry_attempts;
	bool pending_color_valid;
	struct drm_pending_vblank_event *pending_flip_event;
	struct drm_framebuffer *hw_scanout_fb;
	bool pending_detach_confirmed;
	struct drm_framebuffer *pending_flip_old_fbs[NV_RS_CRTC_MAX_PENDING_FLIP_FBS];
	u32 pending_flip_old_fb_count;
	struct delayed_work flip_latch_work;
};

struct nv_rs_drm_connector {
	struct drm_connector base;
	struct drm_encoder encoder;
	struct nv_rs_kms_connector_info info;
	spinlock_t vrr_lock;
	bool vrr_prop_attached;
	bool vrr_capable;
	u16 vrr_min_hz;
	u16 vrr_max_hz;
	bool dp_msa_last_read_unknown;
	bool edid_identity_valid;
	u8 edid_identity[10]; /* EDID bytes 8..17: mfg, product, serial, week/year */
#ifndef NV_RS_HAVE_DRM_DISPLAY_INFO_HAS_AUDIO
	bool edid_has_audio;
#endif
};

struct nv_rs_drm_device {
	struct list_head link;
	struct drm_device *dev;
	struct pci_dev *pdev;
	struct platform_device *plat_dev;
	struct nv_rs_kms_device *kms_dev;
	struct nv_rs_kms_gpu_caps caps;
	u32 gpu_id;
	u32 num_heads;
	u32 num_connectors;
	bool mode_config_inited;
	bool is_placeholder;
	bool removing;
	struct delayed_work vrr_reconcile_work;
	u32 vrr_reconcile_retries;
	struct mutex master_lock;
	struct drm_file *active_master_file;
	struct file *active_master_filp;
	atomic_t master_pid;
	atomic64_t master_start_time;
	u64 modifiers[8];
	struct nv_rs_drm_crtc crtcs[NV_RS_KMS_MAX_HEADS];
	struct drm_plane primary_planes[NV_RS_KMS_MAX_HEADS];
	struct drm_plane cursor_planes[NV_RS_KMS_MAX_HEADS];
	struct nv_rs_drm_connector connectors[NV_RS_KMS_MAX_CONNECTORS];
};

enum nv_rs_gem_kind {
	NV_RS_GEM_NVKMS           = 0,
	NV_RS_GEM_DMABUF          = 1,
	NV_RS_GEM_USERMEMORY      = 2,
	NV_RS_GEM_FENCE_CTX       = 3,
	NV_RS_GEM_PRIME_FENCE_CTX = 4,
};

struct nv_rs_gem_object {
	struct drm_gem_object base;
	struct nv_rs_drm_device *nv_dev;
	enum nv_rs_gem_kind kind;
	/* NVKMS memory backing */
	struct nv_rs_kms_memory *kms_mem;
	struct nv_rs_kms_bar1_revoker bar1_revoker;
	bool bar1_revoker_attached;
	void __iomem *prime_bar1_io;
	/* Userptr backing */
	struct page **user_pages;
	unsigned long user_pages_count;
	struct mm_struct *pinned_mm;
	/* Imported DMA-BUF sg_table */
	struct sg_table *import_sgt;
	/* Single-segment DMA mapping for forced-sysmem in-kernel scanout (e.g. fbdev=1 on C9+) */
	struct sg_table *fbdev_sgt;
	/* Fence context backing (SEMSURF / PRIME fence ctx) */
	struct nv_rs_kms_semsurf *semsurf;
	u64 fence_ctx_id;
	u64 fence_sem_index;
	atomic64_t fence_seqno;
	spinlock_t fence_signal_lock;
	struct list_head fence_signal_list;
	struct mutex fence_signal_mutex;
	struct mutex fence_ctx_lifecycle_lock;
	atomic_t fence_signal_err;
	unsigned int fence_ctx_open_handles;
	u64 fence_ctx_gen;
	bool fence_ctx_closing;
};

struct nv_rs_semsurf_fence {
	struct dma_fence base;
	spinlock_t lock;
	struct list_head active_link;
	struct nv_rs_gem_object *ctx_gem;
	struct nv_rs_kms_semsurf *semsurf;
	struct nv_rs_kms_semsurf_waiter *waiter;
	struct delayed_work timeout_work;
	struct work_struct release_work;
	u64 ctx_gen;
	u32 prime_thresh;
	unsigned long prime_deadline;
	bool done;
	bool timeout_armed;
};

static struct workqueue_struct *nv_rs_fence_wq;
static DEFINE_SPINLOCK(nv_rs_active_fences_lock);
static LIST_HEAD(nv_rs_active_fences);
static DEFINE_SPINLOCK(nv_rs_pending_waits_lock);
static LIST_HEAD(nv_rs_pending_waits);

struct nv_rs_semsurf_wait_cb {
	struct dma_fence_cb cb;
	struct list_head node;
	struct list_head pending_link;
	struct work_struct signal_work;
	struct completion handoff_done;
	struct dma_fence *in_fence;
	refcount_t refs;
	struct nv_rs_kms_semsurf *semsurf;
	struct nv_rs_gem_object *ctx_gem;
	u64 ctx_gen;
	u64 index;
	u64 pre_wait_value;
	u64 post_wait_value;
	bool fired;
	bool drop_only;
	unsigned int retry_us;
};

struct nv_rs_drm_fb {
	struct drm_framebuffer base;
	struct nv_rs_gem_object *nv_gem;
	bool has_modifier;
	bool has_unscannable_import;
};

static inline struct nv_rs_drm_device *to_nv_drm_dev(struct drm_device *dev)
{
	return (struct nv_rs_drm_device *)dev->dev_private;
}

static inline struct nv_rs_gem_object *to_nv_gem(struct drm_gem_object *obj)
{
	return container_of(obj, struct nv_rs_gem_object, base);
}

static inline struct nv_rs_drm_crtc *to_nv_crtc(struct drm_crtc *crtc)
{
	return container_of(crtc, struct nv_rs_drm_crtc, base);
}

static inline struct nv_rs_drm_connector *to_nv_conn(struct drm_connector *conn)
{
	return container_of(conn, struct nv_rs_drm_connector, base);
}

static inline struct nv_rs_drm_fb *to_nv_fb(struct drm_framebuffer *fb)
{
	return container_of(fb, struct nv_rs_drm_fb, base);
}

/* =========================================================================
 * Pixel Formats & NVIDIA BlockLinear 2D Modifiers
 * ========================================================================= */

static const u32 nv_rs_primary_formats[] = {
	DRM_FORMAT_XRGB8888,
	DRM_FORMAT_ARGB8888,
	DRM_FORMAT_XBGR8888,
	DRM_FORMAT_ABGR8888,
	DRM_FORMAT_ABGR2101010,
	DRM_FORMAT_XBGR2101010,
#ifdef DRM_FORMAT_ABGR16161616F
	DRM_FORMAT_ABGR16161616F,
#endif
#ifdef DRM_FORMAT_XBGR16161616F
	DRM_FORMAT_XBGR16161616F,
#endif
	DRM_FORMAT_RGB565,
};

static const u32 nv_rs_cursor_formats[] = {
	DRM_FORMAT_ARGB8888,
};

static void nv_rs_fill_modifiers(struct nv_rs_drm_device *nv_dev)
{
	int idx = 0;
#ifdef DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D
	u32 gob;
	u32 gen = nv_dev->caps.page_kind_generation;
	u32 kind = nv_dev->caps.generic_page_kind;
	u32 sector = nv_dev->caps.sector_layout;

	/* Match stock nvidia-drm-drv.c:779-788 descending GOB height order (5..0). */
	for (gob = 0; gob <= 5 && idx < 6; gob++) {
		nv_dev->modifiers[idx++] =
			DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D(0, sector, gen, kind, 5U - gob);
	}
#endif
	nv_dev->modifiers[idx++] = DRM_FORMAT_MOD_LINEAR;
	nv_dev->modifiers[idx] = DRM_FORMAT_MOD_INVALID;
}

/* =========================================================================
 * GEM / PRIME / DMA-BUF / mmap Operations
 * ========================================================================= */

static void nv_rs_gem_revoke_bar1(struct nv_rs_kms_bar1_revoker *rev)
{
	struct nv_rs_gem_object *nv_gem =
		container_of(rev, struct nv_rs_gem_object, bar1_revoker);
	struct drm_gem_object *obj = &nv_gem->base;

	if (!obj->dev || !obj->dev->anon_inode || !obj->dev->anon_inode->i_mapping)
		return;
	unmap_mapping_range(obj->dev->anon_inode->i_mapping,
			    (loff_t)drm_vma_node_start(&obj->vma_node) << PAGE_SHIFT,
			    obj->size, 1);
}

static void nv_rs_prime_fence_unmap_bar1(struct nv_rs_gem_object *nv_gem)
{
	struct nv_rs_kms_memory *mem = nv_gem ? nv_gem->kms_mem : NULL;
	void __iomem *io;

	if (!mem)
		return;
	mutex_lock(&mem->bar1_lock);
	io = nv_gem->prime_bar1_io;
	nv_gem->prime_bar1_io = NULL;
	mutex_unlock(&mem->bar1_lock);
	if (io)
		iounmap(io);
}

static void nv_rs_prime_fence_revoke_bar1(struct nv_rs_kms_bar1_revoker *rev)
{
	struct nv_rs_gem_object *nv_gem =
		container_of(rev, struct nv_rs_gem_object, bar1_revoker);

	nv_rs_prime_fence_unmap_bar1(nv_gem);
}

static void nv_rs_gem_attach_bar1_revoker_fn(
	struct nv_rs_gem_object *nv_gem,
	void (*revoke_fn)(struct nv_rs_kms_bar1_revoker *))
{
	if (!nv_gem || !nv_gem->kms_mem ||
	    !(nv_gem->kms_mem->is_vidmem && nv_gem->kms_mem->bar1_phys))
		return;
	INIT_LIST_HEAD(&nv_gem->bar1_revoker.link);
	nv_gem->bar1_revoker.revoke = revoke_fn;
	mutex_lock(&nv_gem->kms_mem->bar1_revoke_lock);
	list_add_tail(&nv_gem->bar1_revoker.link, &nv_gem->kms_mem->bar1_revokers);
	nv_gem->bar1_revoker_attached = true;
	mutex_unlock(&nv_gem->kms_mem->bar1_revoke_lock);
}

static void nv_rs_gem_attach_bar1_revoker(struct nv_rs_gem_object *nv_gem)
{
	nv_rs_gem_attach_bar1_revoker_fn(nv_gem, nv_rs_gem_revoke_bar1);
}

static void nv_rs_gem_detach_bar1_revoker(struct nv_rs_gem_object *nv_gem)
{
	if (!nv_gem || !nv_gem->kms_mem || !nv_gem->bar1_revoker_attached)
		return;
	mutex_lock(&nv_gem->kms_mem->bar1_revoke_lock);
	list_del_init(&nv_gem->bar1_revoker.link);
	nv_gem->bar1_revoker_attached = false;
	mutex_unlock(&nv_gem->kms_mem->bar1_revoke_lock);
}

static void nv_rs_gem_free_object(struct drm_gem_object *obj)
{
	struct drm_device *dev = obj->dev;
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);
	struct nv_rs_drm_device *nv_dev = nv_gem->nv_dev;

	if (nv_gem->kind == NV_RS_GEM_NVKMS && nv_gem->kms_mem && nv_dev->kms_dev) {
		if (nv_gem->fbdev_sgt) {
			if (nv_dev->pdev)
				dma_unmap_sgtable(&nv_dev->pdev->dev, nv_gem->fbdev_sgt,
						  DMA_TO_DEVICE, 0);
			sg_free_table(nv_gem->fbdev_sgt);
			kfree(nv_gem->fbdev_sgt);
			nv_gem->fbdev_sgt = NULL;
		}
		nv_rs_gem_detach_bar1_revoker(nv_gem);
		nv_kms.free_memory(nv_dev->kms_dev, nv_gem->kms_mem);
		nv_gem->kms_mem = NULL;
	} else if (nv_gem->kind == NV_RS_GEM_USERMEMORY && nv_gem->user_pages) {
		unpin_user_pages(nv_gem->user_pages, nv_gem->user_pages_count);
		kvfree(nv_gem->user_pages);
		nv_gem->user_pages = NULL;
		if (nv_gem->pinned_mm) {
			atomic64_sub(nv_gem->user_pages_count, &nv_gem->pinned_mm->pinned_vm);
			mmdrop(nv_gem->pinned_mm);
			nv_gem->pinned_mm = NULL;
		}
	} else if (nv_gem->kind == NV_RS_GEM_DMABUF) {
		if (nv_gem->kms_mem && nv_dev->kms_dev) {
			nv_kms.free_memory(nv_dev->kms_dev, nv_gem->kms_mem);
			nv_gem->kms_mem = NULL;
		}
		drm_prime_gem_destroy(obj, nv_gem->import_sgt);
		nv_gem->import_sgt = NULL;
	} else if (nv_gem->kind == NV_RS_GEM_FENCE_CTX) {
		mutex_destroy(&nv_gem->fence_ctx_lifecycle_lock);
		mutex_destroy(&nv_gem->fence_signal_mutex);
		if (nv_gem->semsurf && nv_dev->kms_dev) {
			nv_kms.semsurf_destroy(nv_dev->kms_dev, nv_gem->semsurf);
			nv_gem->semsurf = NULL;
		}
	} else if (nv_gem->kind == NV_RS_GEM_PRIME_FENCE_CTX) {
		mutex_destroy(&nv_gem->fence_ctx_lifecycle_lock);
		mutex_destroy(&nv_gem->fence_signal_mutex);
		if (nv_gem->kms_mem && nv_dev->kms_dev) {
			nv_rs_gem_detach_bar1_revoker(nv_gem);
			nv_rs_prime_fence_unmap_bar1(nv_gem);
			nv_kms.free_memory(nv_dev->kms_dev, nv_gem->kms_mem);
			nv_gem->kms_mem = NULL;
		}
	}

	drm_gem_object_release(obj);
	kfree(nv_gem);
	drm_dev_put(dev);
}

static struct sg_table *nv_rs_gem_get_sg_table(struct drm_gem_object *obj)
{
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);

	if (nv_gem->kind == NV_RS_GEM_NVKMS && nv_gem->kms_mem) {
		if (nv_gem->kms_mem->pages) {
			return drm_prime_pages_to_sg(obj->dev,
						     nv_gem->kms_mem->pages,
						     nv_gem->kms_mem->page_count);
		}
		if (nv_gem->kms_mem->is_vidmem)
			return ERR_PTR(-EOPNOTSUPP);
	}
	if (nv_gem->kind == NV_RS_GEM_USERMEMORY && nv_gem->user_pages) {
		return drm_prime_pages_to_sg(obj->dev,
					     nv_gem->user_pages,
					     (unsigned int)nv_gem->user_pages_count);
	}
	return ERR_PTR(-EINVAL);
}

#ifdef NV_RS_HAVE_DRM_IOSYS_MAP
static int nv_rs_gem_vmap(struct drm_gem_object *obj, struct iosys_map *map)
{
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);
	void *vaddr;

	if (nv_gem->kind == NV_RS_GEM_NVKMS && nv_gem->kms_mem) {
		struct nv_rs_kms_memory *mem = nv_gem->kms_mem;

		if (mem->is_vidmem && mem->bar1_phys) {
			/* Linux dma_buf_vmap() has no kernel-level revocation callback, so
			 * disallow direct BAR1 kernel vmaps for both static and dynamic BAR1
			 * to prevent unrevocable ioremap pointers from outliving GPU removal
			 * (#1525). Userspace mmap remains supported via nv_rs_gem_bar1_vm_ops. */
			return -EOPNOTSUPP;
		}
		if (mem->pages) {
			if (!mem->kmap_addr) {
				vaddr = vmap(mem->pages,
					     mem->page_count,
					     VM_MAP, PAGE_KERNEL);
				if (!vaddr)
					return -ENOMEM;
				mem->kmap_addr = vaddr;
			}
			iosys_map_set_vaddr(map, mem->kmap_addr);
			return 0;
		}
	}
	return -EINVAL;
}

static void nv_rs_gem_vunmap(struct drm_gem_object *obj, struct iosys_map *map)
{
	(void)obj;
	iosys_map_clear(map);
}
#endif

static vm_fault_t nv_rs_gem_vm_fault(struct vm_fault *vmf)
{
	struct vm_area_struct *vma = vmf->vma;
	struct drm_gem_object *obj = vma->vm_private_data;
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);
	unsigned long page_offset = vmf->pgoff - drm_vma_node_start(&obj->vma_node);
	struct page *page = NULL;

	if (nv_gem->kind == NV_RS_GEM_NVKMS && nv_gem->kms_mem &&
	    nv_gem->kms_mem->pages &&
	    page_offset < nv_gem->kms_mem->page_count) {
		page = nv_gem->kms_mem->pages[page_offset];
	} else if (nv_gem->kind == NV_RS_GEM_USERMEMORY &&
		   nv_gem->user_pages &&
		   page_offset < nv_gem->user_pages_count) {
		page = nv_gem->user_pages[page_offset];
	}
	if (!page)
		return VM_FAULT_SIGBUS;

	get_page(page);
	vmf->page = page;
	return 0;
}

static vm_fault_t nv_rs_gem_bar1_vm_fault(struct vm_fault *vmf)
{
	struct vm_area_struct *vma = vmf->vma;
	struct drm_gem_object *obj = vma->vm_private_data;
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);
	struct nv_rs_kms_memory *mem = nv_gem->kms_mem;
	unsigned long node_start = drm_vma_node_start(&obj->vma_node);
	unsigned long page_offset;
	vm_fault_t ret = VM_FAULT_SIGBUS;

	if (!mem || !mem->is_vidmem || vmf->pgoff < node_start)
		return VM_FAULT_SIGBUS;
	page_offset = vmf->pgoff - node_start;
	if (page_offset >= (mem->size >> PAGE_SHIFT))
		return VM_FAULT_SIGBUS;

	/* Sleepable lock shared with revocation: vmf_insert_pfn() can allocate PTEs with
	 * GFP_KERNEL, and holding bar1_lock across both the revoked check and PFN insertion
	 * ensures kms_zap_mem_bar1_revokers() cannot complete unmap_mapping_range() before
	 * an in-flight insertion finishes. */
	mutex_lock(&mem->bar1_lock);
	if (!mem->bar1_revoked && mem->bar1_phys)
		ret = vmf_insert_pfn(vma, vmf->address,
				     (mem->bar1_phys >> PAGE_SHIFT) + page_offset);
	mutex_unlock(&mem->bar1_lock);
	return ret;
}

static const struct vm_operations_struct nv_rs_gem_bar1_vm_ops = {
	.fault = nv_rs_gem_bar1_vm_fault,
	.open  = drm_gem_vm_open,
	.close = drm_gem_vm_close,
};

static const struct vm_operations_struct nv_rs_gem_vm_ops = {
	.fault = nv_rs_gem_vm_fault,
	.open  = drm_gem_vm_open,
	.close = drm_gem_vm_close,
};

static int nv_rs_gem_mmap(struct drm_gem_object *obj, struct vm_area_struct *vma)
{
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);

	if (nv_gem->kind == NV_RS_GEM_DMABUF && obj->import_attach &&
	    obj->import_attach->dmabuf && obj->import_attach->dmabuf->file &&
	    obj->import_attach->dmabuf->file->f_op->mmap) {
		int ret;

		vma->vm_pgoff -= drm_vma_node_start(&obj->vma_node);
		vma->vm_private_data = NULL;
		vma->vm_ops = NULL;
		ret = dma_buf_mmap(obj->import_attach->dmabuf, vma, vma->vm_pgoff);
		if (!ret) {
#ifdef NV_RS_HAVE_VM_FLAGS_SET
			vm_flags_set(vma, VM_DONTEXPAND);
#else
			vma->vm_flags |= VM_DONTEXPAND;
#endif
			/* Drop the reference drm_gem_mmap_obj() acquired. */
			drm_gem_object_put(obj);
		}
		return ret;
	}

	if (nv_gem->kind != NV_RS_GEM_NVKMS && nv_gem->kind != NV_RS_GEM_USERMEMORY)
		return -EINVAL;

	if (!(vma->vm_flags & VM_SHARED))
		return -EINVAL;

	if (nv_gem->kind == NV_RS_GEM_NVKMS) {
		if (!nv_gem->kms_mem)
			return -EINVAL;
		if (nv_gem->kms_mem->is_vidmem && nv_gem->kms_mem->bar1_phys) {
			unsigned long node_start = drm_vma_node_start(&obj->vma_node);
			unsigned long rel_pgoff;
			unsigned long size = vma->vm_end - vma->vm_start;
			u64 off_bytes;

			if (vma->vm_pgoff < node_start)
				return -EINVAL;
			rel_pgoff = vma->vm_pgoff - node_start;
			if (rel_pgoff > (nv_gem->kms_mem->size >> PAGE_SHIFT))
				return -EINVAL;
			off_bytes = (u64)rel_pgoff << PAGE_SHIFT;
			if (size > nv_gem->kms_mem->size - off_bytes)
				return -EINVAL;
#if defined(NV_RS_HAVE_VM_FLAGS_SET)
			vm_flags_set(vma, VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP);
#else
			vma->vm_flags |= VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP;
#endif
			vma->vm_page_prot = pgprot_writecombine(vm_get_page_prot(vma->vm_flags));
			/* Keep `vma->vm_pgoff` rooted at `obj->vma_node` for both static and
			 * dynamic BAR1 so `unmap_mapping_range` zaps every VMA on GPU removal,
			 * matching stock 580 `__nv_drm_gem_nvkms_handle_vma_fault` (#1525). */
			vma->vm_ops = &nv_rs_gem_bar1_vm_ops;
			return 0;
		}
		if (!nv_gem->kms_mem->pages)
			return -EINVAL;
	} else if (!nv_gem->user_pages) {
		return -EINVAL;
	}

	vma->vm_ops = &nv_rs_gem_vm_ops;
#if defined(NV_RS_HAVE_VM_FLAGS_SET)
	vm_flags_clear(vma, VM_PFNMAP);
	vm_flags_set(vma, VM_DONTEXPAND | VM_DONTDUMP);
#else
	vma->vm_flags &= ~VM_PFNMAP;
	vma->vm_flags |= VM_DONTEXPAND | VM_DONTDUMP;
#endif
	vma->vm_page_prot = vm_get_page_prot(vma->vm_flags);
	return 0;
}

static bool nv_rs_cancel_active_fences(struct nv_rs_gem_object *match_ctx);
static bool nv_rs_cancel_pending_waits(struct nv_rs_gem_object *match_ctx);
static void nv_rs_semsurf_drop_queued(struct nv_rs_gem_object *ctx_gem);

static int nv_rs_gem_open_object(struct drm_gem_object *obj,
				 struct drm_file *file_priv)
{
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);
	unsigned long flags;

	(void)file_priv;
	if (nv_gem->kind != NV_RS_GEM_FENCE_CTX &&
	    nv_gem->kind != NV_RS_GEM_PRIME_FENCE_CTX)
		return 0;

	mutex_lock(&nv_gem->fence_ctx_lifecycle_lock);
	if (nv_gem->fence_ctx_open_handles == UINT_MAX) {
		mutex_unlock(&nv_gem->fence_ctx_lifecycle_lock);
		return -EMFILE;
	}
	if (nv_gem->fence_ctx_open_handles == 0) {
		u64 next_gen = nv_gem->fence_ctx_gen + 1;

		if (nv_gem->kind == NV_RS_GEM_FENCE_CTX &&
		    nv_gem->fence_ctx_closing &&
		    !nv_rs_kms_semsurf_cancel_advances(nv_gem->semsurf)) {
			mutex_unlock(&nv_gem->fence_ctx_lifecycle_lock);
			return -EBUSY;
		}

		/* Any previous handle generation has completely drained while
		 * holding fence_ctx_lifecycle_lock. Advance the generation
		 * before clearing fence_ctx_closing so no stale work/ioctl
		 * from an earlier generation can publish into the reopened
		 * context (e.g. PRIME reimport after last handle close). */
		spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
		WRITE_ONCE(nv_gem->fence_ctx_gen, next_gen);
		spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);

		spin_lock_irqsave(&nv_rs_pending_waits_lock, flags);
		spin_lock(&nv_gem->fence_signal_lock);
		WRITE_ONCE(nv_gem->fence_ctx_gen, next_gen);
		WRITE_ONCE(nv_gem->fence_ctx_closing, false);
		spin_unlock(&nv_gem->fence_signal_lock);
		spin_unlock_irqrestore(&nv_rs_pending_waits_lock, flags);

		spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
		WRITE_ONCE(nv_gem->fence_ctx_closing, false);
		spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);

		atomic_set(&nv_gem->fence_signal_err, 0);
	}
	nv_gem->fence_ctx_open_handles++;
	mutex_unlock(&nv_gem->fence_ctx_lifecycle_lock);
	return 0;
}

static void nv_rs_gem_close_object(struct drm_gem_object *obj,
				   struct drm_file *file_priv)
{
	struct nv_rs_gem_object *nv_gem = to_nv_gem(obj);
	unsigned long flags;

	(void)file_priv;
	if (nv_gem->kind != NV_RS_GEM_FENCE_CTX &&
	    nv_gem->kind != NV_RS_GEM_PRIME_FENCE_CTX)
		return;

	/* Serialize the last-handle transition and full teardown against
	 * concurrent closes and PRIME reimports via fence_ctx_lifecycle_lock. */
	mutex_lock(&nv_gem->fence_ctx_lifecycle_lock);
	if (nv_gem->fence_ctx_open_handles == 0) {
		mutex_unlock(&nv_gem->fence_ctx_lifecycle_lock);
		return;
	}
	nv_gem->fence_ctx_open_handles--;
	if (nv_gem->fence_ctx_open_handles > 0) {
		mutex_unlock(&nv_gem->fence_ctx_lifecycle_lock);
		return;
	}

	/* Mark closing under all tracking locks before draining so concurrent
	 * ioctls and fired callbacks cannot publish new pending waits, active
	 * fences, or semaphore signals afterwards. */
	spin_lock_irqsave(&nv_rs_pending_waits_lock, flags);
	spin_lock(&nv_gem->fence_signal_lock);
	WRITE_ONCE(nv_gem->fence_ctx_closing, true);
	spin_unlock(&nv_gem->fence_signal_lock);
	spin_unlock_irqrestore(&nv_rs_pending_waits_lock, flags);

	spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
	WRITE_ONCE(nv_gem->fence_ctx_closing, true);
	spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);

	/* Match stock __nv_drm_semsurf_fence_ctx_destroy(): when the last
	 * userspace handle to a private fence context closes, cancel pending
	 * inbound waits, force-complete pending outbound fences, and drain
	 * queued signal_work / release_work so none pin ctx_gem / THIS_MODULE. */
	if (nv_gem->kind == NV_RS_GEM_FENCE_CTX)
		nv_rs_cancel_pending_waits(nv_gem);
	nv_rs_cancel_active_fences(nv_gem);
	if (nv_rs_fence_wq)
		flush_workqueue(nv_rs_fence_wq);
	if (nv_gem->kind == NV_RS_GEM_FENCE_CTX) {
		nv_rs_semsurf_drop_queued(nv_gem);
		nv_rs_kms_semsurf_cancel_advances(nv_gem->semsurf);
	}

	mutex_unlock(&nv_gem->fence_ctx_lifecycle_lock);
}

static const struct drm_gem_object_funcs nv_rs_gem_object_funcs = {
	.free         = nv_rs_gem_free_object,
	.open         = nv_rs_gem_open_object,
	.close        = nv_rs_gem_close_object,
	.export       = drm_gem_prime_export,
	.get_sg_table = nv_rs_gem_get_sg_table,
#ifdef NV_RS_HAVE_DRM_IOSYS_MAP
	.vmap         = nv_rs_gem_vmap,
	.vunmap       = nv_rs_gem_vunmap,
#endif
	.mmap         = nv_rs_gem_mmap,
	.vm_ops       = &nv_rs_gem_vm_ops,
};

static struct nv_rs_gem_object *nv_rs_gem_create_nvkms(struct nv_rs_drm_device *nv_dev,
						       u64 size, u8 block_linear,
						       u8 compressible, u32 flags)
{
	struct nv_rs_kms_memory *mem;
	struct nv_rs_gem_object *nv_gem;
	int ret;

	if (!nv_dev->kms_dev)
		return ERR_PTR(-ENODEV);

	mem = nv_kms.alloc_memory(nv_dev->kms_dev, size, block_linear,
				  compressible, flags);
	if (!mem)
		return ERR_PTR(-ENOMEM);

	nv_gem = kzalloc(sizeof(*nv_gem), GFP_KERNEL);
	if (!nv_gem) {
		nv_kms.free_memory(nv_dev->kms_dev, mem);
		return ERR_PTR(-ENOMEM);
	}

	nv_gem->nv_dev = nv_dev;
	nv_gem->kind = NV_RS_GEM_NVKMS;
	nv_gem->kms_mem = mem;
	nv_gem->base.funcs = &nv_rs_gem_object_funcs;

	ret = drm_gem_object_init(nv_dev->dev, &nv_gem->base, mem->size);
	if (ret) {
		nv_kms.free_memory(nv_dev->kms_dev, mem);
		kfree(nv_gem);
		return ERR_PTR(ret);
	}
	nv_rs_gem_attach_bar1_revoker(nv_gem);
	if ((flags & NV_RS_KMS_ALLOC_FORCE_SYSMEM) && !mem->is_vidmem &&
	    mem->pages && nv_dev->pdev) {
		struct sg_table *sgt = drm_prime_pages_to_sg(nv_dev->dev, mem->pages,
							     mem->page_count);
		if (!IS_ERR(sgt)) {
			int map_rc = dma_map_sgtable(&nv_dev->pdev->dev, sgt,
						     DMA_TO_DEVICE, 0);
			if (map_rc == 0 && sgt->nents == 1 && sgt->sgl) {
				nv_gem->fbdev_sgt = sgt;
			} else {
				if (map_rc == 0)
					dma_unmap_sgtable(&nv_dev->pdev->dev, sgt,
							  DMA_TO_DEVICE, 0);
				sg_free_table(sgt);
				kfree(sgt);
			}
		}
	}
	drm_dev_get(nv_dev->dev);
	return nv_gem;
}

static struct drm_gem_object *nv_rs_gem_prime_import_sg_table(
	struct drm_device *dev, struct dma_buf_attachment *attach,
	struct sg_table *sgt)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct nv_rs_gem_object *nv_gem;
	int ret;

	nv_gem = kzalloc(sizeof(*nv_gem), GFP_KERNEL);
	if (!nv_gem)
		return ERR_PTR(-ENOMEM);

	nv_gem->nv_dev = nv_dev;
	nv_gem->kind = NV_RS_GEM_DMABUF;
	nv_gem->import_sgt = sgt;
	nv_gem->base.funcs = &nv_rs_gem_object_funcs;

	ret = drm_gem_object_init(dev, &nv_gem->base, attach->dmabuf->size);
	if (ret) {
		kfree(nv_gem);
		return ERR_PTR(ret);
	}
	drm_dev_get(dev);
	return &nv_gem->base;
}

/* =========================================================================
 * SEMSURF / Explicit Sync dma_fence & sync_file Implementation
 * ========================================================================= */

static const char *nv_rs_fence_driver_name(struct dma_fence *fence)
{
	(void)fence;
	return "NVIDIA";
}

static const char *nv_rs_fence_timeline_name(struct dma_fence *fence)
{
	(void)fence;
	return "nvidia.semsurf";
}

static void nv_rs_fence_release_work(struct work_struct *work)
{
	struct nv_rs_semsurf_fence *nf =
		container_of(work, struct nv_rs_semsurf_fence, release_work);

	if (nf->ctx_gem) {
		drm_gem_object_put(&nf->ctx_gem->base);
		nf->ctx_gem = NULL;
	}
	dma_fence_free(&nf->base);
	module_put(THIS_MODULE);
}

static void nv_rs_fence_release(struct dma_fence *fence)
{
	struct nv_rs_semsurf_fence *nf =
		container_of(fence, struct nv_rs_semsurf_fence, base);
	unsigned long flags;

	spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
	if (!list_empty(&nf->active_link))
		list_del_init(&nf->active_link);
	spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);

	if (nv_rs_fence_wq)
		queue_work(nv_rs_fence_wq, &nf->release_work);
	else
		schedule_work(&nf->release_work);
}

static const struct dma_fence_ops nv_rs_semsurf_fence_ops = {
	.get_driver_name   = nv_rs_fence_driver_name,
	.get_timeline_name = nv_rs_fence_timeline_name,
	.release           = nv_rs_fence_release,
};

static void nv_rs_semsurf_waiter_fired(void *ctx)
{
	struct nv_rs_semsurf_fence *nf = ctx;
	unsigned long flags;
	bool do_signal;
	bool cancel_timeout;

	spin_lock_irqsave(&nf->lock, flags);
	do_signal = !nf->done;
	cancel_timeout = nf->timeout_armed;
	nf->done = true;
	nf->waiter = NULL;
	spin_unlock_irqrestore(&nf->lock, flags);

	if (do_signal)
		dma_fence_signal(&nf->base);
	if (cancel_timeout && cancel_delayed_work(&nf->timeout_work))
		dma_fence_put(&nf->base); /* Drop timeout_work ref. */
	dma_fence_put(&nf->base); /* Drop waiter ref. */
}

static void nv_rs_semsurf_timeout_work(struct work_struct *work)
{
	struct nv_rs_semsurf_fence *nf =
		container_of(work, struct nv_rs_semsurf_fence, timeout_work.work);
	struct nv_rs_kms_semsurf_waiter *w;
	unsigned long flags;
	bool do_signal;

	spin_lock_irqsave(&nf->lock, flags);
	do_signal = !nf->done;
	w = do_signal ? nf->waiter : NULL;
	nf->done = true;
	nf->waiter = NULL;
	spin_unlock_irqrestore(&nf->lock, flags);

	if (w && nf->semsurf && nv_kms.semsurf_cancel_waiter(nf->semsurf, w))
		dma_fence_put(&nf->base); /* Waiter unlinked before firing: drop waiter ref. */
	if (do_signal) {
		dma_fence_set_error(&nf->base, -ETIMEDOUT);
		dma_fence_signal(&nf->base);
	}
	dma_fence_put(&nf->base); /* Drop timeout_work ref. */
}

static bool nv_rs_cancel_active_fences(struct nv_rs_gem_object *match_ctx)
{
	bool canceled = false;

	for (;;) {
		struct nv_rs_semsurf_fence *nf = NULL;
		struct nv_rs_semsurf_fence *cand, *tmp;
		unsigned long flags;
		bool found = false;

		spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
		list_for_each_entry_safe(cand, tmp, &nv_rs_active_fences, active_link) {
			if (match_ctx && cand->ctx_gem != match_ctx)
				continue;
			list_del_init(&cand->active_link);
			found = true;
			if (dma_fence_get_rcu(&cand->base)) {
				nf = cand;
				break;
			}
		}
		spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);
		if (!nf) {
			if (!found)
				break;
			continue;
		}
		canceled = true;
		if (cancel_delayed_work_sync(&nf->timeout_work))
			nv_rs_semsurf_timeout_work(&nf->timeout_work.work);
		dma_fence_put(&nf->base);
	}
	return canceled;
}

#define NV_RS_SEMSURF_FENCE_MAX_TIMEOUT_MS 5000U

static bool nv_rs_prime_fence_read_sem(struct nv_rs_gem_object *ctx_gem, u32 *out_val)
{
	struct nv_rs_kms_memory *mem = ctx_gem ? ctx_gem->kms_mem : NULL;
	size_t byte_off;

	if (!mem || !out_val)
		return false;
	byte_off = (size_t)ctx_gem->fence_sem_index * 16U;
	if (byte_off + sizeof(u32) > mem->size)
		return false;
	if (mem->is_vidmem) {
		bool ok = false;

		mutex_lock(&mem->bar1_lock);
		if (!mem->bar1_revoked && ctx_gem->prime_bar1_io) {
			*out_val = readl(ctx_gem->prime_bar1_io + byte_off);
			ok = true;
		}
		mutex_unlock(&mem->bar1_lock);
		return ok;
	}
	if (!mem->kmap_addr)
		return false;
	*out_val = READ_ONCE(*(const u32 *)((const u8 *)mem->kmap_addr + byte_off));
	return true;
}

static void nv_rs_prime_poll_work(struct work_struct *work)
{
	struct nv_rs_semsurf_fence *nf =
		container_of(work, struct nv_rs_semsurf_fence, timeout_work.work);
	unsigned long flags;
	u32 sem_val = 0;
	bool done, readable, reached, timed_out;

	spin_lock_irqsave(&nf->lock, flags);
	done = nf->done;
	spin_unlock_irqrestore(&nf->lock, flags);
	if (done) {
		dma_fence_put(&nf->base);
		return;
	}

	readable = nv_rs_prime_fence_read_sem(nf->ctx_gem, &sem_val);
	reached = readable && sem_val >= nf->prime_thresh;
	timed_out = readable && !reached && time_after_eq(jiffies, nf->prime_deadline);
	if (!readable || reached || timed_out) {
		bool do_signal;

		spin_lock_irqsave(&nf->lock, flags);
		do_signal = !nf->done;
		nf->done = true;
		spin_unlock_irqrestore(&nf->lock, flags);
		if (do_signal) {
			if (!readable)
				dma_fence_set_error(&nf->base, -ENODEV);
			else if (timed_out)
				dma_fence_set_error(&nf->base, -ETIMEDOUT);
			dma_fence_signal(&nf->base);
		}
		dma_fence_put(&nf->base); /* Drop poll/timeout_work ref. */
		return;
	}

	if (!nv_rs_fence_wq || nv_rs_drm_exiting ||
	    READ_ONCE(nf->ctx_gem->fence_ctx_closing) ||
	    READ_ONCE(nf->ctx_gem->fence_ctx_gen) != nf->ctx_gen ||
	    !queue_delayed_work(nv_rs_fence_wq, &nf->timeout_work,
				msecs_to_jiffies(1))) {
		nv_rs_semsurf_timeout_work(&nf->timeout_work.work);
	}
}

static struct dma_fence *nv_rs_create_prime_fence(struct nv_rs_gem_object *ctx_gem,
						  u32 sem_thresh)
{
	struct nv_rs_semsurf_fence *nf;
	unsigned long flags;
	u64 ctx_gen;
	bool ctx_closing;
	u32 sem_val = 0;

	if (!ctx_gem || ctx_gem->kind != NV_RS_GEM_PRIME_FENCE_CTX ||
	    !ctx_gem->kms_mem ||
	    (!ctx_gem->kms_mem->kmap_addr && !ctx_gem->kms_mem->is_vidmem))
		return ERR_PTR(-EINVAL);

	if (!nv_rs_prime_fence_read_sem(ctx_gem, &sem_val))
		return ERR_PTR(-ENODEV);

	if (!try_module_get(THIS_MODULE))
		return ERR_PTR(-ENODEV);

	nf = kzalloc(sizeof(*nf), GFP_KERNEL);
	if (!nf) {
		module_put(THIS_MODULE);
		return ERR_PTR(-ENOMEM);
	}

	spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
	ctx_gen = READ_ONCE(ctx_gem->fence_ctx_gen);
	ctx_closing = READ_ONCE(ctx_gem->fence_ctx_closing);
	spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);

	spin_lock_init(&nf->lock);
	INIT_LIST_HEAD(&nf->active_link);
	INIT_DELAYED_WORK(&nf->timeout_work, nv_rs_prime_poll_work);
	INIT_WORK(&nf->release_work, nv_rs_fence_release_work);
	drm_gem_object_get(&ctx_gem->base);
	nf->ctx_gem = ctx_gem;
	nf->ctx_gen = ctx_gen;
	nf->prime_thresh = sem_thresh;
	nf->prime_deadline = jiffies + msecs_to_jiffies(NV_RS_SEMSURF_FENCE_MAX_TIMEOUT_MS);
	dma_fence_init(&nf->base, &nv_rs_semsurf_fence_ops, &nf->lock,
		       ctx_gem->fence_ctx_id,
		       (u64)atomic64_inc_return(&ctx_gem->fence_seqno));

	if (sem_val >= sem_thresh) {
		nf->done = true;
		dma_fence_signal(&nf->base);
		return &nf->base;
	}

	dma_fence_get(&nf->base); /* Ref held by poll/timeout_work until signaled or canceled. */
	if (nv_rs_fence_wq && !ctx_closing &&
	    queue_delayed_work(nv_rs_fence_wq, &nf->timeout_work,
			       msecs_to_jiffies(1))) {
		bool closing;

		spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
		closing = READ_ONCE(ctx_gem->fence_ctx_closing) ||
			  READ_ONCE(ctx_gem->fence_ctx_gen) != ctx_gen;
		if (!closing && !READ_ONCE(nf->done))
			list_add_tail(&nf->active_link, &nv_rs_active_fences);
		spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);
		if (closing && cancel_delayed_work_sync(&nf->timeout_work))
			nv_rs_semsurf_timeout_work(&nf->timeout_work.work);
	} else {
		nv_rs_semsurf_timeout_work(&nf->timeout_work.work);
	}

	return &nf->base;
}

static struct dma_fence *nv_rs_create_semsurf_fence(struct nv_rs_gem_object *ctx_gem,
						    u64 wait_value,
						    u32 timeout_ms)
{
	struct nv_rs_semsurf_fence *nf;
	unsigned long flags;
	u64 ctx_gen;
	int rc;

	if (!ctx_gem || ctx_gem->kind != NV_RS_GEM_FENCE_CTX || !ctx_gem->semsurf)
		return ERR_PTR(-EINVAL);

	if (!try_module_get(THIS_MODULE))
		return ERR_PTR(-ENODEV);

	nf = kzalloc(sizeof(*nf), GFP_KERNEL);
	if (!nf) {
		module_put(THIS_MODULE);
		return ERR_PTR(-ENOMEM);
	}

	spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
	ctx_gen = READ_ONCE(ctx_gem->fence_ctx_gen);
	spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);

	spin_lock_init(&nf->lock);
	INIT_LIST_HEAD(&nf->active_link);
	INIT_DELAYED_WORK(&nf->timeout_work, nv_rs_semsurf_timeout_work);
	INIT_WORK(&nf->release_work, nv_rs_fence_release_work);
	drm_gem_object_get(&ctx_gem->base);
	nf->ctx_gem = ctx_gem;
	nf->ctx_gen = ctx_gen;
	nf->semsurf = ctx_gem->semsurf;
	dma_fence_init(&nf->base, &nv_rs_semsurf_fence_ops, &nf->lock,
		       ctx_gem->fence_ctx_id,
		       (u64)atomic64_inc_return(&ctx_gem->fence_seqno));

	dma_fence_get(&nf->base); /* Ref held by waiter until fired or canceled. */
	dma_fence_get(&nf->base); /* Ref held by timeout_work until fired or canceled. */
	rc = nv_kms.semsurf_register_waiter(ctx_gem->semsurf,
					    ctx_gem->fence_sem_index,
					    wait_value,
					    nv_rs_semsurf_waiter_fired,
					    nf, &nf->waiter);
	if (rc == 1) {
		/* Already signaled. */
		nf->done = true;
		dma_fence_signal(&nf->base);
		dma_fence_put(&nf->base); /* waiter ref */
		dma_fence_put(&nf->base); /* timeout_work ref */
		return &nf->base;
	}
	if (rc < 0) {
		nf->done = true;
		dma_fence_put(&nf->base); /* waiter ref */
		dma_fence_put(&nf->base); /* timeout_work ref */
		dma_fence_put(&nf->base); /* caller ref */
		return ERR_PTR(rc);
	}

	if (atomic_read(&ctx_gem->fence_signal_err) < 0) {
		int sig_err = atomic_xchg(&ctx_gem->fence_signal_err, 0);

		if (sig_err < 0) {
			struct nv_rs_kms_semsurf_waiter *w;

			spin_lock_irqsave(&nf->lock, flags);
			w = nf->waiter;
			nf->done = true;
			nf->waiter = NULL;
			spin_unlock_irqrestore(&nf->lock, flags);
			if (w && nv_kms.semsurf_cancel_waiter &&
			    nv_kms.semsurf_cancel_waiter(nf->semsurf, w))
				dma_fence_put(&nf->base); /* waiter ref */
			dma_fence_put(&nf->base); /* timeout_work ref */
			dma_fence_put(&nf->base); /* caller ref */
			return ERR_PTR(sig_err);
		}
	}

	if (timeout_ms == 0 || timeout_ms > NV_RS_SEMSURF_FENCE_MAX_TIMEOUT_MS)
		timeout_ms = NV_RS_SEMSURF_FENCE_MAX_TIMEOUT_MS;

	{
		bool already_done;
		bool queued = false;

		spin_lock_irqsave(&nf->lock, flags);
		already_done = nf->done;
		if (!already_done) {
			if (nv_rs_fence_wq)
				queued = queue_delayed_work(nv_rs_fence_wq,
							    &nf->timeout_work,
							    msecs_to_jiffies(timeout_ms));
			else
				queued = schedule_delayed_work(&nf->timeout_work,
							       msecs_to_jiffies(timeout_ms));
			if (queued)
				nf->timeout_armed = true;
		}
		spin_unlock_irqrestore(&nf->lock, flags);

		if (already_done) {
			/* Waiter already fired before timeout_work was armed: drop timeout ref. */
			dma_fence_put(&nf->base);
		} else if (!queued) {
			nv_rs_semsurf_timeout_work(&nf->timeout_work.work);
		} else {
			bool closing;

			spin_lock_irqsave(&nv_rs_active_fences_lock, flags);
			closing = READ_ONCE(ctx_gem->fence_ctx_closing) ||
				  READ_ONCE(ctx_gem->fence_ctx_gen) != ctx_gen;
			if (!closing && !READ_ONCE(nf->done))
				list_add_tail(&nf->active_link, &nv_rs_active_fences);
			spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);
			if (closing && cancel_delayed_work_sync(&nf->timeout_work))
				nv_rs_semsurf_timeout_work(&nf->timeout_work.work);
		}
	}
	return &nf->base;
}

static void nv_rs_semsurf_put_wcb(struct nv_rs_semsurf_wait_cb *wcb)
{
	if (refcount_dec_and_test(&wcb->refs)) {
		if (wcb->in_fence)
			dma_fence_put(wcb->in_fence);
		drm_gem_object_put(&wcb->ctx_gem->base);
		kfree(wcb);
		module_put(THIS_MODULE);
	}
}

static void nv_rs_semsurf_drop_wcb_if_queued(struct nv_rs_gem_object *ctx_gem,
					     struct nv_rs_semsurf_wait_cb *wcb)
{
	unsigned long flags;
	bool removed = false;

	mutex_lock(&ctx_gem->fence_signal_mutex);
	spin_lock_irqsave(&ctx_gem->fence_signal_lock, flags);
	if (!list_empty(&wcb->node)) {
		list_del_init(&wcb->node);
		removed = true;
	}
	spin_unlock_irqrestore(&ctx_gem->fence_signal_lock, flags);
	mutex_unlock(&ctx_gem->fence_signal_mutex);

	if (removed)
		nv_rs_semsurf_put_wcb(wcb);
}

static bool nv_rs_cancel_pending_waits(struct nv_rs_gem_object *match_ctx)
{
	bool canceled = false;

	for (;;) {
		struct nv_rs_semsurf_wait_cb *wcb = NULL;
		struct nv_rs_semsurf_wait_cb *cand, *tmp;
		unsigned long flags;

		spin_lock_irqsave(&nv_rs_pending_waits_lock, flags);
		list_for_each_entry_safe(cand, tmp, &nv_rs_pending_waits, pending_link) {
			if (match_ctx && cand->ctx_gem != match_ctx)
				continue;
			list_del_init(&cand->pending_link);
			refcount_inc(&cand->refs); /* Temporary ref keeping wcb & in_fence alive. */
			wcb = cand;
			break;
		}
		spin_unlock_irqrestore(&nv_rs_pending_waits_lock, flags);
		if (!wcb)
			break;

		/* Invoke dma_fence_remove_callback outside nv_rs_pending_waits_lock
		 * to preserve lock order with fence->lock in nv_rs_semsurf_wait_cb_fn. */
		if (wcb->in_fence && dma_fence_remove_callback(wcb->in_fence, &wcb->cb)) {
			canceled = true;
			nv_rs_semsurf_put_wcb(wcb); /* Drop callback ownership ref. */
		} else if (wcb->in_fence) {
			/* Callback already fired concurrently on another CPU; wait until
			 * it publishes its work/FIFO entry and drain it before returning. */
			wait_for_completion(&wcb->handoff_done);
			flush_work(&wcb->signal_work);
			nv_rs_semsurf_drop_wcb_if_queued(wcb->ctx_gem, wcb);
		}
		nv_rs_semsurf_put_wcb(wcb); /* Drop temporary cancel ref. */
	}
	return canceled;
}

static void nv_rs_semsurf_drop_wait_list(struct list_head *drop)
{
	struct nv_rs_semsurf_wait_cb *wcb, *tmp;

	list_for_each_entry_safe(wcb, tmp, drop, node) {
		list_del_init(&wcb->node);
		nv_rs_semsurf_put_wcb(wcb);
	}
}

static void nv_rs_semsurf_drop_queued(struct nv_rs_gem_object *ctx_gem)
{
	LIST_HEAD(drop);
	unsigned long flags;

	mutex_lock(&ctx_gem->fence_signal_mutex);
	spin_lock_irqsave(&ctx_gem->fence_signal_lock, flags);
	list_splice_init(&ctx_gem->fence_signal_list, &drop);
	spin_unlock_irqrestore(&ctx_gem->fence_signal_lock, flags);
	mutex_unlock(&ctx_gem->fence_signal_mutex);

	if (!list_empty(&drop))
		nv_rs_semsurf_drop_wait_list(&drop);
}

static int nv_rs_semsurf_signal_retry(struct nv_rs_gem_object *ctx_gem,
				      struct nv_rs_kms_semsurf *semsurf,
				      u64 index, u64 pre, u64 value)
{
	int attempt, rc = -EINVAL;

	if (!semsurf || pre >= value)
		return -EINVAL;
	for (attempt = 0; attempt < 20; attempt++) {
		rc = nv_rs_kms_semsurf_advance(semsurf, index, pre, value);
		if (rc != -EAGAIN || nv_rs_drm_exiting ||
		    (ctx_gem && READ_ONCE(ctx_gem->fence_ctx_closing)))
			return rc;
		usleep_range(100, 300);
	}
	return rc;
}

static void nv_rs_semsurf_drain_pending(struct nv_rs_gem_object *ctx_gem)
{
	lockdep_assert_held(&ctx_gem->fence_signal_mutex);
	for (;;) {
		struct nv_rs_semsurf_wait_cb *wcb = NULL;
		unsigned long flags;
		bool drop_only = false;
		int rc;

		spin_lock_irqsave(&ctx_gem->fence_signal_lock, flags);
		if (!list_empty(&ctx_gem->fence_signal_list)) {
			wcb = list_first_entry(&ctx_gem->fence_signal_list,
					       struct nv_rs_semsurf_wait_cb, node);
			list_del_init(&wcb->node);
			drop_only = wcb->drop_only ||
				    READ_ONCE(ctx_gem->fence_ctx_closing) ||
				    READ_ONCE(ctx_gem->fence_ctx_gen) != wcb->ctx_gen ||
				    nv_rs_drm_exiting;
		}
		spin_unlock_irqrestore(&ctx_gem->fence_signal_lock, flags);
		if (!wcb)
			break;
		if (!drop_only) {
			rc = nv_rs_semsurf_signal_retry(ctx_gem, wcb->semsurf, wcb->index,
							wcb->pre_wait_value,
							wcb->post_wait_value);
			if (rc == -ENOMEM || rc == -EAGAIN) {
				/* Keep the list ref until registration succeeds or last
				 * close drains it. Back off outside the signal mutex. */
				unsigned int delay = READ_ONCE(wcb->retry_us);

				spin_lock_irqsave(&ctx_gem->fence_signal_lock, flags);
				if (!ctx_gem->fence_ctx_closing && !nv_rs_drm_exiting &&
				    ctx_gem->fence_ctx_gen == wcb->ctx_gen && nv_rs_fence_wq) {
					if (delay < 16000)
						WRITE_ONCE(wcb->retry_us, delay ? delay * 2 : 1000);
					list_add_tail(&wcb->node, &ctx_gem->fence_signal_list);
					refcount_inc(&wcb->refs);
					if (!queue_work(nv_rs_fence_wq, &wcb->signal_work))
						refcount_dec(&wcb->refs);
					spin_unlock_irqrestore(&ctx_gem->fence_signal_lock, flags);
					return;
				}
				spin_unlock_irqrestore(&ctx_gem->fence_signal_lock, flags);
			} else if (rc < 0) {
				pr_err_ratelimited("nvidia_rs_drm: deferred semsurf_signal failed (rc=%d, index=%llu, val=%llu)\n",
						   rc, wcb->index, wcb->post_wait_value);
				atomic_cmpxchg(&ctx_gem->fence_signal_err, 0, rc);
			}
		}
		nv_rs_semsurf_put_wcb(wcb);
	}
}

static void nv_rs_semsurf_wait_cb_work(struct work_struct *work)
{
	struct nv_rs_semsurf_wait_cb *wcb =
		container_of(work, struct nv_rs_semsurf_wait_cb, signal_work);
	struct nv_rs_gem_object *ctx_gem = wcb->ctx_gem;
	unsigned int delay = READ_ONCE(wcb->retry_us);

	if (delay && !READ_ONCE(ctx_gem->fence_ctx_closing))
		usleep_range(delay, delay + 500);
	mutex_lock(&ctx_gem->fence_signal_mutex);
	nv_rs_semsurf_drain_pending(ctx_gem);
	mutex_unlock(&ctx_gem->fence_signal_mutex);
	nv_rs_semsurf_put_wcb(wcb);
}

static void nv_rs_semsurf_wait_cb_fn(struct dma_fence *fence,
				     struct dma_fence_cb *cb)
{
	struct nv_rs_semsurf_wait_cb *wcb =
		container_of(cb, struct nv_rs_semsurf_wait_cb, cb);
	struct nv_rs_gem_object *ctx_gem = wcb->ctx_gem;
	unsigned long flags;
	bool closing;
	bool queued;

	(void)fence;
	/* Never call nv_rs_kms_semsurf_advance or drm_gem_object_put inside a
	 * dma_fence callback (runs with fence->lock held / IRQ context).
	 * Keep wcb tracked under nv_rs_pending_waits_lock across removing
	 * pending_link, checking fence_ctx_closing/gen, enqueuing onto the
	 * context FIFO, and queueing signal_work so nv_rs_gem_close_object
	 * cannot slip between pending_link removal and work publication. */
	spin_lock_irqsave(&nv_rs_pending_waits_lock, flags);
	spin_lock(&ctx_gem->fence_signal_lock);
	wcb->fired = true;
	if (!list_empty(&wcb->pending_link))
		list_del_init(&wcb->pending_link);
	closing = READ_ONCE(ctx_gem->fence_ctx_closing) ||
		  READ_ONCE(ctx_gem->fence_ctx_gen) != wcb->ctx_gen ||
		  nv_rs_drm_exiting;
	wcb->drop_only = closing;
	refcount_inc(&wcb->refs);
	list_add_tail(&wcb->node, &ctx_gem->fence_signal_list);
	if (nv_rs_fence_wq)
		queued = queue_work(nv_rs_fence_wq, &wcb->signal_work);
	else
		queued = schedule_work(&wcb->signal_work);
	if (!queued) {
		/* Keep wcb on fence_signal_list with its list ref (refs >= 2 while
		 * fence_signal_lock is held) so drain_pending / drop_queued drops
		 * the final ref safely in process context. */
		refcount_dec(&wcb->refs);
	}
	complete_all(&wcb->handoff_done);
	spin_unlock(&ctx_gem->fence_signal_lock);
	spin_unlock_irqrestore(&nv_rs_pending_waits_lock, flags);
}

/* =========================================================================
 * DRM_IOCTL_NVIDIA_* Handlers (24 x 580.178.04 + R620 0x1d/0x1e Syncobj)
 * ========================================================================= */

static int nv_rs_ioctl_get_dev_info(struct drm_device *dev, void *data,
				    struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_get_dev_info_params *p = data;
	int idx;

	(void)file_priv;
	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	if (!dev->primary) {
		drm_dev_exit(idx);
		return -ENOENT;
	}

	memset(p, 0, sizeof(*p));
	p->gpu_id = nv_dev->gpu_id;
	p->mig_device = 0;
	p->primary_index = (u32)dev->primary->index;
	if (modeset && nv_dev->kms_dev) {
		p->supports_alloc = 1;
		p->generic_page_kind = nv_dev->caps.generic_page_kind;
		p->page_kind_generation = nv_dev->caps.page_kind_generation;
		p->sector_layout = nv_dev->caps.sector_layout;
		p->supports_sync_fd = 1;
		p->supports_semsurf = 1;
	}
	drm_dev_exit(idx);
	return 0;
}

static int nv_rs_ioctl_get_client_capability(struct drm_device *dev, void *data,
					     struct drm_file *file_priv)
{
	struct drm_nvidia_get_client_capability_params *p = data;

	(void)dev;
	switch (p->capability) {
#ifdef DRM_CLIENT_CAP_STEREO_3D
	case DRM_CLIENT_CAP_STEREO_3D:
		p->value = file_priv->stereo_allowed ? 1 : 0;
		return 0;
#endif
#ifdef DRM_CLIENT_CAP_UNIVERSAL_PLANES
	case DRM_CLIENT_CAP_UNIVERSAL_PLANES:
		p->value = file_priv->universal_planes ? 1 : 0;
		return 0;
#endif
#ifdef DRM_CLIENT_CAP_ATOMIC
	case DRM_CLIENT_CAP_ATOMIC:
		p->value = file_priv->atomic ? 1 : 0;
		return 0;
#endif
	default:
		return -EINVAL;
	}
}

static int nv_rs_ioctl_get_drm_file_unique_id(struct drm_device *dev, void *data,
					      struct drm_file *file_priv)
{
	struct drm_nvidia_get_drm_file_unique_id_params *p = data;
	struct nv_rs_drm_file_priv *fp = file_priv->driver_priv;

	(void)dev;
	p->id = fp ? fp->unique_id : 0;
	return 0;
}

static int nv_rs_ioctl_dmabuf_supported(struct drm_device *dev, void *data,
					struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	int idx, ret;

	(void)data;
	(void)file_priv;
	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	ret = (modeset && nv_dev->kms_dev) ? 0 : -EINVAL;
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_fence_supported(struct drm_device *dev, void *data,
				       struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	int idx, ret;

	(void)data;
	(void)file_priv;
	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	ret = (modeset && nv_dev->kms_dev) ? 0 : -EINVAL;
	drm_dev_exit(idx);
	return ret;
}

extern int nv_rs_drm_validate_gem_alloc_nvkms(u8 modeset_enabled, u16 pad0, u32 pad1,
					      u64 memory_size, u64 page_size,
					      u64 *out_aligned_size);
extern int nv_rs_drm_validate_gem_import_userspace(u64 address, u64 size, u64 page_size,
						   u64 *out_pages_count);
extern int nv_rs_drm_validate_gem_export_dmabuf(u8 modeset_enabled, u32 pad, u32 obj_type,
						u64 nvkms_params_ptr, u64 nvkms_params_size);
extern int nv_rs_drm_validate_semsurf_export_to_syncobj_point(u8 modeset_enabled, u32 ctx_type,
							      u8 syncobj_found);
extern int nv_rs_drm_validate_syncobj_get_syncfd(u8 modeset_enabled, u8 syncobj_found);
extern int nv_rs_drm_validate_color_mgmt(u64 degamma_bytes, u64 ctm_bytes, u64 gamma_bytes);
extern int nv_rs_drm_ctm_to_csc(const u64 *ctm_matrix_9, s32 *out_csc_12);
extern u8 nv_rs_drm_parse_edid_vrr(u32 conn_type, const u8 *edid, u32 edid_len,
				   u8 dp_msa_timing_par_ignored,
				   u16 *out_min_hz, u16 *out_max_hz);

static int nv_rs_ioctl_gem_alloc_nvkms_memory(struct drm_device *dev, void *data,
					      struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_gem_alloc_nvkms_memory_params *p = data;
	struct nv_rs_gem_object *nv_gem;
	u64 aligned_size = 0;
	int idx, ret;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	if (!modeset || !nv_dev->kms_dev) {
		ret = -EOPNOTSUPP;
		goto out_exit;
	}
	ret = nv_rs_drm_validate_gem_alloc_nvkms(modeset ? 1 : 0, p->__pad0, p->__pad1,
						 p->memory_size, PAGE_SIZE, &aligned_size);
	if (ret)
		goto out_exit;

	nv_gem = nv_rs_gem_create_nvkms(nv_dev, aligned_size,
					p->block_linear, p->compressible,
					p->flags);
	if (IS_ERR(nv_gem)) {
		ret = PTR_ERR(nv_gem);
		goto out_exit;
	}

	ret = drm_gem_handle_create(file_priv, &nv_gem->base, &p->handle);
	drm_gem_object_put(&nv_gem->base);
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_gem_import_nvkms_memory(struct drm_device *dev, void *data,
					       struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_gem_import_nvkms_memory_params *p = data;
	struct nv_rs_kms_memory *mem;
	struct nv_rs_gem_object *nv_gem;
	u64 import_id = 0;
	bool by_fd = false;
	int idx, ret;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	if (!modeset || !nv_dev->kms_dev || p->mem_size == 0) {
		ret = -EINVAL;
		goto out_exit;
	}

	if (p->nvkms_params_ptr && p->nvkms_params_size == 28U && nv_kms.import_memory_fd) {
		/* Exact 580.178.04 NvKmsKapiImportMemoryParams (0x1c bytes, REA ImportMemory):
		 * +0x00 u32 export_fd, +0x18 u8 is_vidmem. */
		u8 raw[28];
		u32 export_fd = 0;

		by_fd = true;
		if (copy_from_user(raw, (void __user *)(uintptr_t)p->nvkms_params_ptr,
				   sizeof(raw))) {
			ret = -EFAULT;
			goto out_exit;
		}
		memcpy(&export_fd, raw, sizeof(export_fd));
		mem = nv_kms.import_memory_fd(nv_dev->kms_dev, export_fd,
					      p->mem_size, raw[0x18]);
	} else {
		if (p->nvkms_params_ptr && p->nvkms_params_size >= sizeof(u64)) {
			if (copy_from_user(&import_id,
					   (void __user *)(uintptr_t)p->nvkms_params_ptr,
					   sizeof(import_id))) {
				ret = -EFAULT;
				goto out_exit;
			}
		}
		mem = nv_kms.import_memory(nv_dev->kms_dev, import_id, p->mem_size);
	}
	if (!mem) {
		ret = by_fd ? -ENOMEM : -ENOENT;
		goto out_exit;
	}

	nv_gem = kzalloc(sizeof(*nv_gem), GFP_KERNEL);
	if (!nv_gem) {
		nv_kms.free_memory(nv_dev->kms_dev, mem);
		ret = -ENOMEM;
		goto out_exit;
	}
	nv_gem->nv_dev = nv_dev;
	nv_gem->kind = NV_RS_GEM_NVKMS;
	nv_gem->kms_mem = mem;
	nv_gem->base.funcs = &nv_rs_gem_object_funcs;

	ret = drm_gem_object_init(dev, &nv_gem->base, mem->size);
	if (ret) {
		nv_kms.free_memory(nv_dev->kms_dev, mem);
		kfree(nv_gem);
		goto out_exit;
	}
	nv_rs_gem_attach_bar1_revoker(nv_gem);
	drm_dev_get(dev);

	ret = drm_gem_handle_create(file_priv, &nv_gem->base, &p->handle);
	drm_gem_object_put(&nv_gem->base);
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_gem_import_userspace_memory(struct drm_device *dev,
						   void *data,
						   struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_gem_import_userspace_memory_params *p = data;
	struct nv_rs_gem_object *nv_gem;
	struct mm_struct *mm = current->mm;
	u64 pages_count_u64 = 0;
	unsigned long nr_pages;
	unsigned long lock_limit;
	s64 new_pinned;
	struct page **pages;
	long pinned;
	int idx, ret;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	if (!mm) {
		drm_dev_exit(idx);
		return -EINVAL;
	}
	ret = nv_rs_drm_validate_gem_import_userspace(p->address, p->size, PAGE_SIZE,
						      &pages_count_u64);
	if (ret) {
		drm_dev_exit(idx);
		return ret;
	}
	nr_pages = (unsigned long)pages_count_u64;

	lock_limit = rlimit(RLIMIT_MEMLOCK) >> PAGE_SHIFT;
	new_pinned = atomic64_add_return(nr_pages, &mm->pinned_vm);
	if (new_pinned > (s64)lock_limit && !capable(CAP_IPC_LOCK)) {
		atomic64_sub(nr_pages, &mm->pinned_vm);
		drm_dev_exit(idx);
		return -ENOMEM;
	}

	pages = kvcalloc(nr_pages, sizeof(struct page *), GFP_KERNEL);
	if (!pages) {
		atomic64_sub(nr_pages, &mm->pinned_vm);
		drm_dev_exit(idx);
		return -ENOMEM;
	}

	pinned = pin_user_pages_fast((unsigned long)p->address, (int)nr_pages,
				     FOLL_WRITE | FOLL_LONGTERM, pages);
	if (pinned < 0 || (unsigned long)pinned != nr_pages) {
		if (pinned > 0)
			unpin_user_pages(pages, (unsigned long)pinned);
		kvfree(pages);
		atomic64_sub(nr_pages, &mm->pinned_vm);
		drm_dev_exit(idx);
		return (pinned < 0) ? (int)pinned : -EFAULT;
	}

	nv_gem = kzalloc(sizeof(*nv_gem), GFP_KERNEL);
	if (!nv_gem) {
		unpin_user_pages(pages, nr_pages);
		kvfree(pages);
		atomic64_sub(nr_pages, &mm->pinned_vm);
		drm_dev_exit(idx);
		return -ENOMEM;
	}
	mmgrab(mm);
	nv_gem->nv_dev = nv_dev;
	nv_gem->kind = NV_RS_GEM_USERMEMORY;
	nv_gem->user_pages = pages;
	nv_gem->user_pages_count = nr_pages;
	nv_gem->pinned_mm = mm;
	nv_gem->base.funcs = &nv_rs_gem_object_funcs;

	ret = drm_gem_object_init(dev, &nv_gem->base, p->size);
	if (ret) {
		unpin_user_pages(pages, nr_pages);
		kvfree(pages);
		atomic64_sub(nr_pages, &mm->pinned_vm);
		mmdrop(mm);
		kfree(nv_gem);
		drm_dev_exit(idx);
		return ret;
	}
	drm_dev_get(dev);

	ret = drm_gem_handle_create(file_priv, &nv_gem->base, &p->handle);
	drm_gem_object_put(&nv_gem->base);
	drm_dev_exit(idx);
	return ret;
}

extern bool nv_rs_rmapi_sgt_needs_sync(struct pci_dev *pdev,
				       const struct sg_table *sgt,
				       struct page *const *pages,
				       u32 page_count);

struct nv_rs_drm_nvkms_sgt_rel {
	struct drm_gem_object *obj;
	struct device *dma_dev;
	struct sg_table *sgt;
};

static void nv_rs_drm_nvkms_sgt_release(void *priv)
{
	struct nv_rs_drm_nvkms_sgt_rel *rel = priv;

	if (!rel)
		return;
	if (rel->sgt) {
		if (rel->dma_dev)
			dma_unmap_sgtable(rel->dma_dev, rel->sgt,
					  DMA_BIDIRECTIONAL, 0);
		sg_free_table(rel->sgt);
		kfree(rel->sgt);
	}
	if (rel->obj)
		drm_gem_object_put(rel->obj);
	kfree(rel);
}

static int nv_rs_export_nvkms_sysmem_pages(struct drm_device *dev,
					   struct nv_rs_drm_device *nv_dev,
					   struct drm_gem_object *obj,
					   struct nv_rs_gem_object *nv_gem,
					   u32 export_fd)
{
	struct nv_rs_drm_nvkms_sgt_rel *rel;
	struct sg_table *sgt;
	int ret;

	if (!nv_kms.export_dmabuf_sgt_fd)
		return -EOPNOTSUPP;
	if (!nv_dev->kms_dev || !nv_dev->pdev ||
	    obj->size == 0 || (obj->size & (PAGE_SIZE - 1)))
		return -EINVAL;

	rel = kzalloc(sizeof(*rel), GFP_KERNEL);
	if (!rel)
		return -ENOMEM;

	sgt = drm_prime_pages_to_sg(dev, nv_gem->kms_mem->pages,
				    nv_gem->kms_mem->page_count);
	if (IS_ERR(sgt)) {
		kfree(rel);
		return PTR_ERR(sgt);
	}

	ret = dma_map_sgtable(&nv_dev->pdev->dev, sgt, DMA_BIDIRECTIONAL, 0);
	if (ret) {
		sg_free_table(sgt);
		kfree(sgt);
		kfree(rel);
		return ret;
	}

	if (nv_rs_rmapi_sgt_needs_sync(nv_dev->pdev, sgt,
				       nv_gem->kms_mem->pages,
				       nv_gem->kms_mem->page_count)) {
		ret = -EOPNOTSUPP;
		goto err_unmap;
	}

	if (!try_module_get(THIS_MODULE)) {
		ret = -ENODEV;
		goto err_unmap;
	}

	drm_gem_object_get(obj);
	rel->obj = obj;
	rel->dma_dev = &nv_dev->pdev->dev;
	rel->sgt = sgt;
	return nv_kms.export_dmabuf_sgt_fd(nv_dev->kms_dev, sgt, obj->size,
					   export_fd,
					   nv_rs_drm_nvkms_sgt_release, rel,
					   THIS_MODULE);

err_unmap:
	dma_unmap_sgtable(&nv_dev->pdev->dev, sgt, DMA_BIDIRECTIONAL,
			  DMA_ATTR_SKIP_CPU_SYNC);
	sg_free_table(sgt);
	kfree(sgt);
	kfree(rel);
	return ret;
}

static int nv_rs_ioctl_gem_export_nvkms_memory(struct drm_device *dev, void *data,
					       struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_gem_export_nvkms_memory_params *p = data;
	struct drm_gem_object *obj;
	struct nv_rs_gem_object *nv_gem;
	u64 export_id = 0;
	int idx, ret = 0;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	obj = drm_gem_object_lookup(file_priv, p->handle);
	if (!obj) {
		drm_dev_exit(idx);
		return -ENOENT;
	}
	nv_gem = to_nv_gem(obj);
	if (nv_gem->kind != NV_RS_GEM_NVKMS || !nv_gem->kms_mem) {
		ret = -EINVAL;
		goto out;
	}
	if (p->nvkms_params_ptr && p->nvkms_params_size == sizeof(u32)) {
		u32 export_fd = 0;

		if (copy_from_user(&export_fd,
				   (void __user *)(uintptr_t)p->nvkms_params_ptr,
				   sizeof(export_fd))) {
			ret = -EFAULT;
			goto out;
		}
		if (nv_gem->kms_mem->rm_mem_handle == 0 &&
		    !nv_gem->kms_mem->is_vidmem &&
		    nv_gem->kms_mem->pages &&
		    nv_gem->kms_mem->page_count > 0)
			ret = nv_rs_export_nvkms_sysmem_pages(dev, nv_dev, obj,
							      nv_gem, export_fd);
		else if (nv_kms.export_memory_fd)
			ret = nv_kms.export_memory_fd(nv_dev->kms_dev,
						      nv_gem->kms_mem, export_fd);
		else
			ret = -EOPNOTSUPP;
		goto out;
	}
	ret = nv_kms.export_memory(nv_dev->kms_dev, nv_gem->kms_mem, &export_id);
	if (ret == 0 && p->nvkms_params_ptr && p->nvkms_params_size >= sizeof(export_id)) {
		if (copy_to_user((void __user *)(uintptr_t)p->nvkms_params_ptr,
				 &export_id, sizeof(export_id)))
			ret = -EFAULT;
	}
out:
	drm_gem_object_put(obj);
	drm_dev_exit(idx);
	return ret;
}

static void nv_rs_drm_gem_ext_release(void *priv)
{
	struct drm_gem_object *obj = priv;

	if (obj)
		drm_gem_object_put(obj);
}

static int nv_rs_ioctl_gem_export_dmabuf_memory(struct drm_device *dev,
						void *data,
						struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_gem_export_dmabuf_memory_params *p = data;
	struct drm_gem_object *obj;
	struct nv_rs_gem_object *nv_gem;
	u32 export_fd = 0;
	u32 obj_type;
	int idx, ret = 0;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	if (p->__pad != 0) {
		drm_dev_exit(idx);
		return -EINVAL;
	}
	obj = drm_gem_object_lookup(file_priv, p->handle);
	if (!obj) {
		drm_dev_exit(idx);
		return -ENOENT;
	}
	nv_gem = to_nv_gem(obj);
	switch (nv_gem->kind) {
	case NV_RS_GEM_NVKMS:
		obj_type = NV_GEM_OBJECT_NVKMS;
		break;
	case NV_RS_GEM_DMABUF:
		obj_type = NV_GEM_OBJECT_DMABUF;
		break;
	case NV_RS_GEM_USERMEMORY:
		obj_type = NV_GEM_OBJECT_USERMEMORY;
		break;
	default:
		obj_type = NV_GEM_OBJECT_UNKNOWN;
		break;
	}

	ret = nv_rs_drm_validate_gem_export_dmabuf(modeset ? 1 : 0, p->__pad, obj_type,
						   p->nvkms_params_ptr, p->nvkms_params_size);
	if (ret)
		goto out;
	if (!p->nvkms_params_ptr || p->nvkms_params_size != sizeof(u32) ||
	    !nv_dev->kms_dev || !nv_gem->import_sgt || !nv_gem->import_sgt->sgl ||
	    obj->size == 0 || (obj->size & (PAGE_SIZE - 1))) {
		ret = -EINVAL;
		goto out;
	}
	if (copy_from_user(&export_fd,
			   (void __user *)(uintptr_t)p->nvkms_params_ptr,
			   sizeof(export_fd))) {
		ret = -EFAULT;
		goto out;
	}
	if (!nv_kms.export_dmabuf_sgt_fd) {
		ret = -EOPNOTSUPP;
		goto out;
	}
	if (!try_module_get(THIS_MODULE)) {
		ret = -ENODEV;
		goto out;
	}
	drm_gem_object_get(obj);
	ret = nv_kms.export_dmabuf_sgt_fd(nv_dev->kms_dev,
					  nv_gem->import_sgt,
					  obj->size,
					  export_fd,
					  nv_rs_drm_gem_ext_release,
					  obj,
					  THIS_MODULE);
out:
	drm_gem_object_put(obj);
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_gem_map_offset(struct drm_device *dev, void *data,
				      struct drm_file *file_priv)
{
	struct drm_nvidia_gem_map_offset_params *p = data;
	struct drm_gem_object *obj;
	int ret;

	(void)dev;
	obj = drm_gem_object_lookup(file_priv, p->handle);
	if (!obj)
		return -ENOENT;
	ret = drm_gem_create_mmap_offset(obj);
	if (!ret)
		p->offset = drm_vma_node_offset_addr(&obj->vma_node);
	drm_gem_object_put(obj);
	return ret;
}

static int nv_rs_ioctl_gem_identify_object(struct drm_device *dev, void *data,
					   struct drm_file *file_priv)
{
	struct drm_nvidia_gem_identify_object_params *p = data;
	struct drm_gem_object *obj;
	struct nv_rs_gem_object *nv_gem;

	(void)dev;
	obj = drm_gem_object_lookup(file_priv, p->handle);
	if (!obj)
		return -ENOENT;
	nv_gem = to_nv_gem(obj);
	switch (nv_gem->kind) {
	case NV_RS_GEM_NVKMS:
		p->object_type = NV_GEM_OBJECT_NVKMS;
		break;
	case NV_RS_GEM_DMABUF:
		p->object_type = NV_GEM_OBJECT_DMABUF;
		break;
	case NV_RS_GEM_USERMEMORY:
		p->object_type = NV_GEM_OBJECT_USERMEMORY;
		break;
	default:
		p->object_type = NV_GEM_OBJECT_UNKNOWN;
		break;
	}
	drm_gem_object_put(obj);
	return 0;
}

static int nv_rs_dma_resv_attach_fence(struct dma_resv *resv,
				       struct dma_fence *fence,
				       bool shared)
{
	int ret;

	dma_resv_lock(resv, NULL);
#ifdef NV_RS_HAVE_DMA_RESV_RESERVE_FENCES
	ret = dma_resv_reserve_fences(resv, 1);
#else
	ret = shared ? dma_resv_reserve_shared(resv, 1) : 0;
#endif
	if (!ret) {
#ifdef NV_RS_HAVE_DMA_RESV_ADD_FENCE
		dma_resv_add_fence(resv, fence,
				   shared ? DMA_RESV_USAGE_READ
					  : DMA_RESV_USAGE_WRITE);
#else
		if (shared)
			dma_resv_add_shared_fence(resv, fence);
		else
			dma_resv_add_excl_fence(resv, fence);
#endif
	}
	dma_resv_unlock(resv);
	return ret;
}

static int nv_rs_ioctl_prime_fence_ctx_create(struct drm_device *dev, void *data,
					      struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_prime_fence_context_create_params *p = data;
	struct nv_rs_kms_memory *mem = NULL;
	struct nv_rs_gem_object *nv_gem;
	u64 byte_end;
	int idx, ret;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	if (!modeset || !nv_dev->kms_dev) {
		ret = -EOPNOTSUPP;
		goto out_exit;
	}
	if (p->size == 0 || !p->import_mem_nvkms_params_ptr ||
	    check_mul_overflow((u64)p->index, 16ULL, &byte_end) ||
	    check_add_overflow(byte_end, 16ULL, &byte_end) ||
	    byte_end > p->size) {
		ret = -EINVAL;
		goto out_exit;
	}

	/*
	 * Legacy 580.178.04 PRIME fence context contract: import the backing GPU
	 * semaphore memory via NVKMS importMemory (28-byte NvKmsKapiImportMemoryParams
	 * export FD or 8-byte internal import ID), map it into kernel VA space, and
	 * observe 32-bit GPU completion values at 16-byte-stride slots (`index * 16`).
	 */
	if (p->import_mem_nvkms_params_size == 28U) {
		u8 raw[28];
		u32 export_fd = 0;

		if (!nv_kms.import_memory_fd) {
			ret = -EOPNOTSUPP;
			goto out_exit;
		}
		if (copy_from_user(raw,
				   (void __user *)(uintptr_t)p->import_mem_nvkms_params_ptr,
				   sizeof(raw))) {
			ret = -EFAULT;
			goto out_exit;
		}
		memcpy(&export_fd, raw, sizeof(export_fd));
		mem = nv_kms.import_memory_fd(nv_dev->kms_dev, export_fd,
					      p->size, raw[0x18]);
	} else if (p->import_mem_nvkms_params_size == sizeof(u64)) {
		u64 import_id = 0;

		if (copy_from_user(&import_id,
				   (void __user *)(uintptr_t)p->import_mem_nvkms_params_ptr,
				   sizeof(import_id))) {
			ret = -EFAULT;
			goto out_exit;
		}
		mem = nv_kms.import_memory(nv_dev->kms_dev, import_id, p->size);
	} else {
		ret = -EINVAL;
		goto out_exit;
	}
	if (!mem) {
		ret = -ENOMEM;
		goto out_exit;
	}
	if (byte_end > mem->size) {
		ret = -EINVAL;
		goto err_free_mem;
	}
	nv_gem = kzalloc(sizeof(*nv_gem), GFP_KERNEL);
	if (!nv_gem) {
		ret = -ENOMEM;
		goto err_free_mem;
	}
	nv_gem->nv_dev = nv_dev;
	nv_gem->kind = NV_RS_GEM_PRIME_FENCE_CTX;
	nv_gem->kms_mem = mem;

	if (mem->is_vidmem && mem->bar1_phys) {
		void __iomem *io;

		nv_rs_gem_attach_bar1_revoker_fn(nv_gem, nv_rs_prime_fence_revoke_bar1);
		mutex_lock(&mem->bar1_lock);
		if (mem->bar1_revoked || !mem->bar1_phys) {
			mutex_unlock(&mem->bar1_lock);
			nv_rs_gem_detach_bar1_revoker(nv_gem);
			kfree(nv_gem);
			ret = -ENODEV;
			goto err_free_mem;
		}
		io = ioremap_wc(mem->bar1_phys, mem->size);
		if (!io) {
			mutex_unlock(&mem->bar1_lock);
			nv_rs_gem_detach_bar1_revoker(nv_gem);
			kfree(nv_gem);
			ret = -ENOMEM;
			goto err_free_mem;
		}
		nv_gem->prime_bar1_io = io;
		mutex_unlock(&mem->bar1_lock);
	} else if (mem->pages) {
		if (!mem->kmap_addr) {
			void *vaddr = vmap(mem->pages, mem->page_count,
					   VM_MAP, PAGE_KERNEL);

			if (!vaddr) {
				kfree(nv_gem);
				ret = -ENOMEM;
				goto err_free_mem;
			}
			mem->kmap_addr = vaddr;
		}
	} else {
		kfree(nv_gem);
		ret = -EINVAL;
		goto err_free_mem;
	}

	nv_gem->fence_ctx_id = dma_fence_context_alloc(1);
	nv_gem->fence_sem_index = p->index;
	atomic64_set(&nv_gem->fence_seqno, 0);
	spin_lock_init(&nv_gem->fence_signal_lock);
	INIT_LIST_HEAD(&nv_gem->fence_signal_list);
	mutex_init(&nv_gem->fence_signal_mutex);
	mutex_init(&nv_gem->fence_ctx_lifecycle_lock);
	atomic_set(&nv_gem->fence_signal_err, 0);
	nv_gem->base.funcs = &nv_rs_gem_object_funcs;

	ret = drm_gem_object_init(dev, &nv_gem->base, PAGE_SIZE);
	if (ret) {
		mutex_destroy(&nv_gem->fence_ctx_lifecycle_lock);
		mutex_destroy(&nv_gem->fence_signal_mutex);
		nv_rs_gem_detach_bar1_revoker(nv_gem);
		nv_rs_prime_fence_unmap_bar1(nv_gem);
		kfree(nv_gem);
		goto err_free_mem;
	}
	drm_dev_get(dev);
	ret = drm_gem_handle_create(file_priv, &nv_gem->base, &p->handle);
	drm_gem_object_put(&nv_gem->base);
	goto out_exit;

err_free_mem:
	nv_kms.free_memory(nv_dev->kms_dev, mem);
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_gem_prime_fence_attach(struct drm_device *dev, void *data,
					      struct drm_file *file_priv)
{
	struct drm_nvidia_gem_prime_fence_attach_params *p = data;
	struct drm_gem_object *buf_obj, *ctx_obj;
	struct dma_fence *fence;
	int idx, ret;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	buf_obj = drm_gem_object_lookup(file_priv, p->handle);
	if (!buf_obj) {
		drm_dev_exit(idx);
		return -ENOENT;
	}
	ctx_obj = drm_gem_object_lookup(file_priv, p->fence_context_handle);
	if (!ctx_obj) {
		drm_gem_object_put(buf_obj);
		drm_dev_exit(idx);
		return -ENOENT;
	}
	fence = nv_rs_create_prime_fence(to_nv_gem(ctx_obj), p->sem_thresh);
	if (IS_ERR(fence)) {
		ret = PTR_ERR(fence);
		goto out;
	}
	ret = nv_rs_dma_resv_attach_fence(buf_obj->resv, fence, false);
	dma_fence_put(fence);
out:
	drm_gem_object_put(ctx_obj);
	drm_gem_object_put(buf_obj);
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_semsurf_fence_ctx_create(struct drm_device *dev,
						void *data,
						struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_semsurf_fence_ctx_create_params *p = data;
	struct nv_rs_kms_semsurf *ss;
	struct nv_rs_gem_object *nv_gem;
	int idx, ret;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	if (!modeset || !nv_dev->kms_dev) {
		ret = -EOPNOTSUPP;
		goto out_exit;
	}
	if (p->nvkms_params_ptr) {
		struct {
			u32 rm_client;
			u32 rm_object;
			u64 size;
		} imp;

		if (p->nvkms_params_size != sizeof(imp) || !nv_kms.semsurf_import) {
			ret = -EINVAL;
			goto out_exit;
		}
		if (copy_from_user(&imp, (void __user *)(uintptr_t)p->nvkms_params_ptr,
				   sizeof(imp))) {
			ret = -EFAULT;
			goto out_exit;
		}
		ss = nv_kms.semsurf_import(nv_dev->kms_dev, imp.rm_client,
					   imp.rm_object,
					   imp.size ? imp.size : PAGE_SIZE);
	} else {
		ss = nv_kms.semsurf_create(nv_dev->kms_dev, PAGE_SIZE);
	}
	if (IS_ERR_OR_NULL(ss)) {
		ret = IS_ERR(ss) ? PTR_ERR(ss) : -ENOMEM;
		goto out_exit;
	}

	nv_gem = kzalloc(sizeof(*nv_gem), GFP_KERNEL);
	if (!nv_gem) {
		nv_kms.semsurf_destroy(nv_dev->kms_dev, ss);
		ret = -ENOMEM;
		goto out_exit;
	}
	nv_gem->nv_dev = nv_dev;
	nv_gem->kind = NV_RS_GEM_FENCE_CTX;
	nv_gem->semsurf = ss;
	nv_gem->fence_ctx_id = dma_fence_context_alloc(1);
	nv_gem->fence_sem_index = p->index;
	atomic64_set(&nv_gem->fence_seqno, 0);
	spin_lock_init(&nv_gem->fence_signal_lock);
	INIT_LIST_HEAD(&nv_gem->fence_signal_list);
	mutex_init(&nv_gem->fence_signal_mutex);
	mutex_init(&nv_gem->fence_ctx_lifecycle_lock);
	atomic_set(&nv_gem->fence_signal_err, 0);
	nv_gem->base.funcs = &nv_rs_gem_object_funcs;

	ret = drm_gem_object_init(dev, &nv_gem->base, PAGE_SIZE);
	if (ret) {
		mutex_destroy(&nv_gem->fence_ctx_lifecycle_lock);
		mutex_destroy(&nv_gem->fence_signal_mutex);
		nv_kms.semsurf_destroy(nv_dev->kms_dev, ss);
		kfree(nv_gem);
		goto out_exit;
	}
	drm_dev_get(dev);
	ret = drm_gem_handle_create(file_priv, &nv_gem->base, &p->handle);
	drm_gem_object_put(&nv_gem->base);
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_create_sync_file_fd(struct dma_fence *fence)
{
	struct sync_file *sync_file;
	int fd;

	fd = get_unused_fd_flags(O_CLOEXEC);
	if (fd < 0)
		return fd;

	sync_file = sync_file_create(fence);
	if (!sync_file) {
		put_unused_fd(fd);
		return -ENOMEM;
	}

	fd_install(fd, sync_file->file);
	return fd;
}

static int nv_rs_ioctl_semsurf_fence_create(struct drm_device *dev, void *data,
					    struct drm_file *file_priv)
{
	struct drm_nvidia_semsurf_fence_create_params *p = data;
	struct drm_gem_object *ctx_obj;
	struct dma_fence *fence;
	int idx, fd, ret = 0;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	ctx_obj = drm_gem_object_lookup(file_priv, p->fence_context_handle);
	if (!ctx_obj) {
		drm_dev_exit(idx);
		return -ENOENT;
	}

	fence = nv_rs_create_semsurf_fence(to_nv_gem(ctx_obj), p->wait_value,
					   p->timeout_value_ms);
	if (IS_ERR(fence)) {
		ret = PTR_ERR(fence);
		goto out_put_ctx;
	}

	fd = nv_rs_create_sync_file_fd(fence);
	dma_fence_put(fence);
	if (fd < 0) {
		ret = fd;
		goto out_put_ctx;
	}

	p->fd = fd;
out_put_ctx:
	drm_gem_object_put(ctx_obj);
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_semsurf_fence_wait(struct drm_device *dev, void *data,
					  struct drm_file *file_priv)
{
	struct drm_nvidia_semsurf_fence_wait_params *p = data;
	struct drm_gem_object *ctx_obj;
	struct nv_rs_gem_object *ctx_gem;
	struct dma_fence *in_fence;
	struct nv_rs_semsurf_wait_cb *wcb;
	unsigned long flags;
	u64 ctx_gen;
	bool closing_early;
	int idx, ret = 0;

	if (p->pre_wait_value >= p->post_wait_value)
		return -EINVAL;
	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	ctx_obj = drm_gem_object_lookup(file_priv, p->fence_context_handle);
	if (!ctx_obj) {
		drm_dev_exit(idx);
		return -ENOENT;
	}
	ctx_gem = to_nv_gem(ctx_obj);
	if (ctx_gem->kind != NV_RS_GEM_FENCE_CTX || !ctx_gem->semsurf) {
		ret = -EINVAL;
		goto out_put;
	}

	in_fence = sync_file_get_fence(p->fd);
	if (!in_fence) {
		ret = -EINVAL;
		goto out_put;
	}

	spin_lock_irqsave(&nv_rs_pending_waits_lock, flags);
	ctx_gen = READ_ONCE(ctx_gem->fence_ctx_gen);
	closing_early = READ_ONCE(ctx_gem->fence_ctx_closing);
	spin_unlock_irqrestore(&nv_rs_pending_waits_lock, flags);

	if (!nv_rs_fence_wq || nv_rs_drm_exiting || closing_early) {
		dma_fence_put(in_fence);
		ret = -ENODEV;
		goto out_put;
	}

	if (!try_module_get(THIS_MODULE)) {
		dma_fence_put(in_fence);
		ret = -ENODEV;
		goto out_put;
	}

	wcb = kzalloc(sizeof(*wcb), GFP_KERNEL);
	if (!wcb) {
		module_put(THIS_MODULE);
		dma_fence_put(in_fence);
		ret = -ENOMEM;
		goto out_put;
	}
	INIT_LIST_HEAD(&wcb->node);
	INIT_LIST_HEAD(&wcb->pending_link);
	INIT_WORK(&wcb->signal_work, nv_rs_semsurf_wait_cb_work);
	init_completion(&wcb->handoff_done);
	wcb->in_fence = in_fence; /* Retain fence ref until callback fires or is canceled. */
	refcount_set(&wcb->refs, 2); /* 1 temporary creator ref + 1 callback ownership ref. */
	wcb->semsurf = ctx_gem->semsurf;
	wcb->ctx_gem = ctx_gem;
	wcb->ctx_gen = ctx_gen;
	wcb->index = ctx_gem->fence_sem_index;
	wcb->pre_wait_value = p->pre_wait_value;
	wcb->post_wait_value = p->post_wait_value;

	drm_gem_object_get(ctx_obj);
	ret = dma_fence_add_callback(in_fence, &wcb->cb, nv_rs_semsurf_wait_cb_fn);
	if (ret == -ENOENT) {
		/* Input fence is already signaled; flush any older queued
		 * signals for this context first so inline completion stays ordered. */
		mutex_lock(&ctx_gem->fence_signal_mutex);
		nv_rs_semsurf_drain_pending(ctx_gem);
		if (READ_ONCE(ctx_gem->fence_ctx_closing) ||
		    READ_ONCE(ctx_gem->fence_ctx_gen) != ctx_gen ||
		    nv_rs_drm_exiting) {
			ret = -ENODEV;
		} else {
			ret = nv_rs_semsurf_signal_retry(ctx_gem, ctx_gem->semsurf,
							 ctx_gem->fence_sem_index,
							 p->pre_wait_value, p->post_wait_value);
		}
		mutex_unlock(&ctx_gem->fence_signal_mutex);
		nv_rs_semsurf_put_wcb(wcb); /* Drop unused callback ref. */
		nv_rs_semsurf_put_wcb(wcb); /* Drop temporary creator ref. */
	} else if (ret < 0) {
		nv_rs_semsurf_put_wcb(wcb); /* Drop unused callback ref. */
		nv_rs_semsurf_put_wcb(wcb); /* Drop temporary creator ref. */
	} else {
		bool closing;
		bool fired;

		spin_lock_irqsave(&nv_rs_pending_waits_lock, flags);
		fired = wcb->fired;
		closing = READ_ONCE(ctx_gem->fence_ctx_closing) ||
			  READ_ONCE(ctx_gem->fence_ctx_gen) != ctx_gen ||
			  nv_rs_drm_exiting;
		if (!fired && !closing)
			list_add_tail(&wcb->pending_link, &nv_rs_pending_waits);
		spin_unlock_irqrestore(&nv_rs_pending_waits_lock, flags);

		if (closing) {
			if (!fired && dma_fence_remove_callback(in_fence, &wcb->cb)) {
				ret = -ENODEV;
				nv_rs_semsurf_put_wcb(wcb); /* Drop callback ownership ref. */
			} else {
				wait_for_completion(&wcb->handoff_done);
				flush_work(&wcb->signal_work);
				nv_rs_semsurf_drop_wcb_if_queued(ctx_gem, wcb);
			}
		}
		nv_rs_semsurf_put_wcb(wcb); /* Drop temporary creator ref. */
	}
out_put:
	drm_gem_object_put(ctx_obj);
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_semsurf_fence_attach(struct drm_device *dev, void *data,
					    struct drm_file *file_priv)
{
	struct drm_nvidia_semsurf_fence_attach_params *p = data;
	struct drm_gem_object *buf_obj, *ctx_obj;
	struct dma_fence *fence;
	int idx, ret;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	buf_obj = drm_gem_object_lookup(file_priv, p->handle);
	if (!buf_obj) {
		drm_dev_exit(idx);
		return -ENOENT;
	}
	ctx_obj = drm_gem_object_lookup(file_priv, p->fence_context_handle);
	if (!ctx_obj) {
		drm_gem_object_put(buf_obj);
		drm_dev_exit(idx);
		return -ENOENT;
	}
	fence = nv_rs_create_semsurf_fence(to_nv_gem(ctx_obj), p->wait_value,
					   p->timeout_value_ms);
	if (IS_ERR(fence)) {
		ret = PTR_ERR(fence);
		goto out;
	}
	ret = nv_rs_dma_resv_attach_fence(buf_obj->resv, fence, p->shared != 0);
	dma_fence_put(fence);
out:
	drm_gem_object_put(ctx_obj);
	drm_gem_object_put(buf_obj);
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_semsurf_export_to_syncobj_point(struct drm_device *dev,
						       void *data,
						       struct drm_file *file_priv)
{
#if defined(NV_RS_HAVE_DRM_SYNCOBJ_TIMELINE) || !defined(NV_RS_KBUILD_PROBED)
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_semsurf_export_to_syncobj_point_params *p = data;
	struct drm_gem_object *ctx_obj = NULL;
	struct nv_rs_gem_object *ctx_gem = NULL;
	struct drm_syncobj *syncobj = NULL;
	struct dma_fence_chain *chain = NULL;
	struct dma_fence *fence = NULL;
	u32 ctx_type = NV_GEM_OBJECT_UNKNOWN;
	u8 kms_ready;
	int idx, ret;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;

	kms_ready = (modeset && nv_dev->kms_dev) ? 1 : 0;
	if (!kms_ready) {
		ret = nv_rs_drm_validate_semsurf_export_to_syncobj_point(0, ctx_type, 0);
		goto out_exit;
	}

	ctx_obj = drm_gem_object_lookup(file_priv, p->fence_context_handle);
	if (ctx_obj) {
		ctx_gem = to_nv_gem(ctx_obj);
		if (ctx_gem->kind == NV_RS_GEM_FENCE_CTX)
			ctx_type = ctx_gem->semsurf ? 3U : NV_GEM_OBJECT_UNKNOWN;
		else if (ctx_gem->kind == NV_RS_GEM_PRIME_FENCE_CTX)
			ctx_type = 4U; /* GemObjectType::PrimeFenceCtx */
		else
			ctx_type = (u32)ctx_gem->kind;
	}
	if (ctx_type != 3U) {
		ret = nv_rs_drm_validate_semsurf_export_to_syncobj_point(kms_ready, ctx_type, 0);
		goto out_put_ctx;
	}

	syncobj = drm_syncobj_find(file_priv, p->syncobj_handle);
	ret = nv_rs_drm_validate_semsurf_export_to_syncobj_point(kms_ready, ctx_type,
								 syncobj ? 1 : 0);
	if (ret)
		goto out_put_syncobj;

	/* Always allocate a timeline chain and publish via drm_syncobj_add_point(),
	 * including syncobj_point == 0, matching stock 620.73.04 nvidia-drm-fence.c:1883-1913.
	 * Per Linux dma_fence_chain_init(), adding an out-of-order point (such as 0 after
	 * a positive point) creates an unordered chain head inheriting the prior seqno,
	 * binding lookups at that seqno to both the prior chain and the newly added fence
	 * rather than replacing the syncobj fence. */
#ifdef NV_RS_HAVE_DMA_FENCE_CHAIN_ALLOC
	chain = dma_fence_chain_alloc();
#else
	chain = kzalloc(sizeof(*chain), GFP_KERNEL);
#endif
	if (!chain) {
		ret = -ENOMEM;
		goto out_put_syncobj;
	}

	fence = nv_rs_create_semsurf_fence(ctx_gem, p->wait_value,
					   NV_RS_SEMSURF_FENCE_MAX_TIMEOUT_MS);
	if (IS_ERR(fence)) {
		ret = PTR_ERR(fence);
		fence = NULL;
#ifdef NV_RS_HAVE_DMA_FENCE_CHAIN_ALLOC
		dma_fence_chain_free(chain);
#else
		kfree(chain);
#endif
		chain = NULL;
		goto out_put_syncobj;
	}

	drm_syncobj_add_point(syncobj, chain, fence, p->syncobj_point);

	dma_fence_put(fence);
	ret = 0;

out_put_syncobj:
	if (syncobj)
		drm_syncobj_put(syncobj);
out_put_ctx:
	if (ctx_obj)
		drm_gem_object_put(ctx_obj);
out_exit:
	drm_dev_exit(idx);
	return ret;
#else
	(void)dev;
	(void)data;
	(void)file_priv;
	return -EOPNOTSUPP;
#endif
}

static int nv_rs_ioctl_syncobj_get_syncfd(struct drm_device *dev,
					  void *data,
					  struct drm_file *file_priv)
{
#if defined(NV_RS_HAVE_DRM_SYNCOBJ_TIMELINE) || !defined(NV_RS_KBUILD_PROBED)
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_syncobj_get_syncfd_params *p = data;
	struct drm_syncobj *syncobj = NULL;
	struct dma_fence *fence = NULL;
	u8 kms_ready;
	int idx, fd, ret;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;

	kms_ready = (modeset && nv_dev->kms_dev) ? 1 : 0;
	if (!kms_ready) {
		ret = nv_rs_drm_validate_syncobj_get_syncfd(0, 0);
		goto out_exit;
	}

	syncobj = drm_syncobj_find(file_priv, p->syncobj_handle);
	ret = nv_rs_drm_validate_syncobj_get_syncfd(kms_ready, syncobj ? 1 : 0);
	if (ret)
		goto out_put_syncobj;

	ret = drm_syncobj_find_fence(file_priv, p->syncobj_handle, p->syncobj_point,
				     0, &fence);
	if (ret)
		goto out_put_syncobj;
	if (!fence) {
		ret = -EINVAL;
		goto out_put_syncobj;
	}

	fd = nv_rs_create_sync_file_fd(fence);
	dma_fence_put(fence);
	if (fd < 0) {
		ret = fd;
		goto out_put_syncobj;
	}

	p->fd = fd;
	ret = 0;

out_put_syncobj:
	if (syncobj)
		drm_syncobj_put(syncobj);
out_exit:
	drm_dev_exit(idx);
	return ret;
#else
	(void)dev;
	(void)data;
	(void)file_priv;
	return -EOPNOTSUPP;
#endif
}

static int nv_rs_ioctl_get_crtc_crc32(struct drm_device *dev, void *data,
				      struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_get_crtc_crc32_params *p = data;
	struct drm_crtc *crtc;
	u32 comp = 0, rg = 0, out = 0;
	int idx, ret = 0;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	if (!modeset || !nv_dev->kms_dev) {
		ret = -EOPNOTSUPP;
		goto out_exit;
	}
	crtc = drm_crtc_find(dev, file_priv, p->crtc_id);
	if (!crtc) {
		ret = -ENOENT;
		goto out_exit;
	}
	ret = nv_kms.get_crc32(nv_dev->kms_dev, to_nv_crtc(crtc)->head,
			       &comp, &rg, &out);
	if (ret != 0)
		goto out_exit;
	p->crc32 = comp;
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_get_crtc_crc32_v2(struct drm_device *dev, void *data,
					 struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_get_crtc_crc32_v2_params *p = data;
	struct drm_crtc *crtc;
	u32 comp = 0, rg = 0, out = 0;
	int idx, ret = 0, crc_rc;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	if (!modeset || !nv_dev->kms_dev) {
		ret = -EOPNOTSUPP;
		goto out_exit;
	}
	crtc = drm_crtc_find(dev, file_priv, p->crtc_id);
	if (!crtc) {
		ret = -ENOENT;
		goto out_exit;
	}
	memset(&p->crc32, 0, sizeof(p->crc32));
	crc_rc = nv_kms.get_crc32(nv_dev->kms_dev, to_nv_crtc(crtc)->head,
				  &comp, &rg, &out);
	if (crc_rc == 0) {
		p->crc32.compositorCrc32.value = comp;
		p->crc32.compositorCrc32.supported = 1;
		p->crc32.rasterGeneratorCrc32.value = rg;
		p->crc32.rasterGeneratorCrc32.supported = 1;
		p->crc32.outputCrc32.value = out;
		p->crc32.outputCrc32.supported = 1;
	} else if (crc_rc != -EOPNOTSUPP) {
		ret = crc_rc;
	}
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_get_dpy_for_conn(struct drm_device *dev, void *data,
					struct drm_file *file_priv)
{
	struct drm_nvidia_get_dpy_id_for_connector_id_params *p = data;
	struct drm_connector *conn;
	int idx, ret = 0;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	if (!modeset) {
		ret = -EOPNOTSUPP;
		goto out_exit;
	}
	conn = drm_connector_lookup(dev, file_priv, p->connectorId);
	if (!conn) {
		ret = -EINVAL;
		goto out_exit;
	}
	p->dpyId = to_nv_conn(conn)->info.dpy_id;
	drm_connector_put(conn);
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_get_conn_for_dpy(struct drm_device *dev, void *data,
					struct drm_file *file_priv)
{
	struct drm_nvidia_get_connector_id_for_dpy_id_params *p = data;
	struct drm_connector_list_iter iter;
	struct drm_connector *conn;
	int idx, ret = -EINVAL;

	(void)file_priv;
	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	if (!modeset) {
		ret = -EOPNOTSUPP;
		goto out_exit;
	}
	drm_connector_list_iter_begin(dev, &iter);
	drm_for_each_connector_iter(conn, &iter) {
		if (to_nv_conn(conn)->info.dpy_id == p->dpyId) {
			p->connectorId = conn->base.id;
			ret = 0;
			break;
		}
	}
	drm_connector_list_iter_end(&iter);
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static u64 nv_rs_drm_issuer_id(struct drm_file *file_priv)
{
	struct nv_rs_drm_file_priv *fp = file_priv ? file_priv->driver_priv : NULL;

	if (!fp || fp->unique_id == 0)
		return 0;
	/* Bit 63 separates DRM file issuer IDs from NVKMS kernel file pointer IDs. */
	return (1ULL << 63) | fp->unique_id;
}

static int nv_rs_ioctl_grant_permissions(struct drm_device *dev, void *data,
					 struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_grant_permissions_params *p = data;
	u64 issuer_id = nv_rs_drm_issuer_id(file_priv);
	int idx, ret;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	if (!modeset || !nv_dev->kms_dev) {
		ret = -EOPNOTSUPP;
		goto out_exit;
	}
	if (!issuer_id) {
		ret = -EINVAL;
		goto out_exit;
	}
	ret = nv_kms.grant_permissions(nv_dev->kms_dev, issuer_id,
				       p->fd, p->dpyId, p->type);
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static int nv_rs_ioctl_revoke_permissions(struct drm_device *dev, void *data,
					  struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct drm_nvidia_revoke_permissions_params *p = data;
	u64 issuer_id = nv_rs_drm_issuer_id(file_priv);
	int idx, ret;

	if (!drm_dev_enter(dev, &idx))
		return -ENODEV;
	if (!modeset || !nv_dev->kms_dev) {
		ret = -EOPNOTSUPP;
		goto out_exit;
	}
	if (!issuer_id) {
		ret = -EINVAL;
		goto out_exit;
	}
	ret = nv_kms.revoke_permissions(nv_dev->kms_dev, issuer_id,
					p->dpyId, p->type);
out_exit:
	drm_dev_exit(idx);
	return ret;
}

static const struct drm_ioctl_desc nv_rs_drm_ioctls[] = {
	DRM_IOCTL_DEF_DRV(NVIDIA_GET_CRTC_CRC32,
			  nv_rs_ioctl_get_crtc_crc32, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GEM_IMPORT_NVKMS_MEMORY,
			  nv_rs_ioctl_gem_import_nvkms_memory, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GEM_IMPORT_USERSPACE_MEMORY,
			  nv_rs_ioctl_gem_import_userspace_memory, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GET_DEV_INFO,
			  nv_rs_ioctl_get_dev_info, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_FENCE_SUPPORTED,
			  nv_rs_ioctl_fence_supported, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_PRIME_FENCE_CONTEXT_CREATE,
			  nv_rs_ioctl_prime_fence_ctx_create, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GEM_PRIME_FENCE_ATTACH,
			  nv_rs_ioctl_gem_prime_fence_attach, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GET_CLIENT_CAPABILITY,
			  nv_rs_ioctl_get_client_capability, 0),
	DRM_IOCTL_DEF_DRV(NVIDIA_GEM_EXPORT_NVKMS_MEMORY,
			  nv_rs_ioctl_gem_export_nvkms_memory, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GEM_MAP_OFFSET,
			  nv_rs_ioctl_gem_map_offset, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GEM_ALLOC_NVKMS_MEMORY,
			  nv_rs_ioctl_gem_alloc_nvkms_memory, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GET_CRTC_CRC32_V2,
			  nv_rs_ioctl_get_crtc_crc32_v2, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GEM_EXPORT_DMABUF_MEMORY,
			  nv_rs_ioctl_gem_export_dmabuf_memory, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GEM_IDENTIFY_OBJECT,
			  nv_rs_ioctl_gem_identify_object, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_DMABUF_SUPPORTED,
			  nv_rs_ioctl_dmabuf_supported, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GET_DPY_ID_FOR_CONNECTOR_ID,
			  nv_rs_ioctl_get_dpy_for_conn, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID,
			  nv_rs_ioctl_get_conn_for_dpy, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GRANT_PERMISSIONS,
			  nv_rs_ioctl_grant_permissions, DRM_MASTER),
	DRM_IOCTL_DEF_DRV(NVIDIA_REVOKE_PERMISSIONS,
			  nv_rs_ioctl_revoke_permissions, DRM_MASTER),
	DRM_IOCTL_DEF_DRV(NVIDIA_SEMSURF_FENCE_CTX_CREATE,
			  nv_rs_ioctl_semsurf_fence_ctx_create, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_SEMSURF_FENCE_CREATE,
			  nv_rs_ioctl_semsurf_fence_create, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_SEMSURF_FENCE_WAIT,
			  nv_rs_ioctl_semsurf_fence_wait, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_SEMSURF_FENCE_ATTACH,
			  nv_rs_ioctl_semsurf_fence_attach, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_GET_DRM_FILE_UNIQUE_ID,
			  nv_rs_ioctl_get_drm_file_unique_id, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT,
			  nv_rs_ioctl_semsurf_export_to_syncobj_point, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(NVIDIA_SYNCOBJ_GET_SYNCFD,
			  nv_rs_ioctl_syncobj_get_syncfd, DRM_RENDER_ALLOW),
};

/* =========================================================================
 * Atomic KMS Pipeline (FB, Dumb Buffers, Planes, CRTC, Encoders, Connectors)
 * ========================================================================= */

static void nv_rs_fb_destroy(struct drm_framebuffer *fb)
{
	struct nv_rs_drm_fb *nv_fb = to_nv_fb(fb);
	unsigned int i;

	for (i = 0; i < ARRAY_SIZE(fb->obj); i++) {
		if (fb->obj[i])
			drm_gem_object_put(fb->obj[i]);
	}
	drm_framebuffer_cleanup(fb);
	kfree(nv_fb);
}

static int nv_rs_fb_create_handle(struct drm_framebuffer *fb,
				  struct drm_file *file_priv,
				  unsigned int *handle)
{
	struct nv_rs_drm_fb *nv_fb = to_nv_fb(fb);

	if (!nv_fb->nv_gem)
		return -EINVAL;
	return drm_gem_handle_create(file_priv, &nv_fb->nv_gem->base, handle);
}

static const struct drm_framebuffer_funcs nv_rs_fb_funcs = {
	.destroy       = nv_rs_fb_destroy,
	.create_handle = nv_rs_fb_create_handle,
};

static struct drm_framebuffer *nv_rs_fb_create(
	struct drm_device *dev, struct drm_file *file_priv,
#ifdef NV_RS_HAVE_DRM_FB_CREATE_FORMAT_INFO
	const struct drm_format_info *info,
#endif
	const struct drm_mode_fb_cmd2 *mode_cmd)
{
#ifdef NV_RS_HAVE_DRM_FB_CREATE_FORMAT_INFO
	const struct drm_format_info *fmt_info = info;
#else
	const struct drm_format_info *fmt_info = drm_get_format_info(dev, mode_cmd);
#endif
	struct drm_gem_object *objs[4] = { NULL, NULL, NULL, NULL };
	struct nv_rs_drm_fb *nv_fb;
	unsigned int i, num_planes;
	bool has_unscannable_import = false;
	int ret;

	if (!fmt_info || fmt_info->num_planes == 0 ||
	    fmt_info->num_planes > ARRAY_SIZE(objs) ||
	    !mode_cmd->width || !mode_cmd->height)
		return ERR_PTR(-EINVAL);

	/* Validate explicit FB format modifiers against our advertised modifier list
	 * and reject compressible NVIDIA block-linear modifiers (stock nvidia-drm-fb.c). */
	if (mode_cmd->flags & DRM_MODE_FB_MODIFIERS) {
		struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
		u64 mod = mode_cmd->modifier[0];
		bool mod_ok = false;

		if ((mod >> 56) == 0x03ULL && ((mod >> 23) & 0x7ULL) != 0ULL)
			return ERR_PTR(-EINVAL);
		for (i = 0; i < ARRAY_SIZE(nv_dev->modifiers); i++) {
			if (nv_dev->modifiers[i] == DRM_FORMAT_MOD_INVALID)
				break;
			if (nv_dev->modifiers[i] == mod) {
				mod_ok = true;
				break;
			}
		}
		if (!mod_ok)
			return ERR_PTR(-EINVAL);
	}

	num_planes = fmt_info->num_planes;
	for (i = 0; i < num_planes; i++) {
		unsigned int width = mode_cmd->width / (i ? fmt_info->hsub : 1U);
		unsigned int height = mode_cmd->height / (i ? fmt_info->vsub : 1U);
		u64 min_pitch, min_size;

		if (width == 0 || height == 0) {
			ret = -EINVAL;
			goto err_put_objs;
		}
		min_pitch = drm_format_info_min_pitch(fmt_info, i, width);
		if (min_pitch == 0 || (u64)mode_cmd->pitches[i] < min_pitch) {
			ret = -EINVAL;
			goto err_put_objs;
		}
		objs[i] = drm_gem_object_lookup(file_priv, mode_cmd->handles[i]);
		if (!objs[i]) {
			ret = -ENOENT;
			goto err_put_objs;
		}
		if (check_mul_overflow((u64)(height - 1U),
				       (u64)mode_cmd->pitches[i], &min_size) ||
		    check_add_overflow(min_size, min_pitch, &min_size) ||
		    check_add_overflow(min_size, (u64)mode_cmd->offsets[i], &min_size) ||
		    min_size > objs[i]->size) {
			ret = -EINVAL;
			goto err_put_objs;
		}
		if (to_nv_gem(objs[i])->kind == NV_RS_GEM_DMABUF) {
			struct sg_table *sgt = to_nv_gem(objs[i])->import_sgt;

			if (!sgt || !sgt->nents || !sgt->sgl ||
			    (sgt->nents == 1 && (u64)sg_dma_len(sgt->sgl) < min_size)) {
				ret = -EINVAL;
				goto err_put_objs;
			}
			/*
			 * As in stock nv_drm_framebuffer_init(), a valid FB can
			 * exist without a scanout surface. Our PRIME scanout
			 * path supplies one DMA address for the entire plane.
			 */
			if (sgt->nents != 1)
				has_unscannable_import = true;
		}
	}

	nv_fb = kzalloc(sizeof(*nv_fb), GFP_KERNEL);
	if (!nv_fb) {
		ret = -ENOMEM;
		goto err_put_objs;
	}

	nv_fb->nv_gem = to_nv_gem(objs[0]);
	nv_fb->has_modifier = (mode_cmd->flags & DRM_MODE_FB_MODIFIERS) != 0;
	nv_fb->has_unscannable_import = has_unscannable_import;
	if (nv_fb->nv_gem->kind == NV_RS_GEM_NVKMS &&
	    nv_fb->nv_gem->kms_mem) {
		struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);

		if (nv_dev && nv_dev->kms_dev && nv_kms.prepare_scanout) {
			ret = nv_kms.prepare_scanout(nv_dev->kms_dev,
						     nv_fb->nv_gem->kms_mem);
			if (ret) {
				kfree(nv_fb);
				goto err_put_objs;
			}
		}
	}
	for (i = 0; i < num_planes; i++)
		nv_fb->base.obj[i] = objs[i];
#ifdef NV_RS_HAVE_DRM_FB_CREATE_FORMAT_INFO
	drm_helper_mode_fill_fb_struct(dev, &nv_fb->base, fmt_info, mode_cmd);
#else
	drm_helper_mode_fill_fb_struct(dev, &nv_fb->base, mode_cmd);
#endif
	ret = drm_framebuffer_init(dev, &nv_fb->base, &nv_rs_fb_funcs);
	if (ret) {
		kfree(nv_fb);
		goto err_put_objs;
	}
	return &nv_fb->base;

err_put_objs:
	for (i = 0; i < num_planes; i++) {
		if (objs[i])
			drm_gem_object_put(objs[i]);
	}
	return ERR_PTR(ret);
}

static int nv_rs_dumb_create(struct drm_file *file_priv, struct drm_device *dev,
			     struct drm_mode_create_dumb *args)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	struct nv_rs_gem_object *nv_gem;
	u64 pitch, size;
	int ret;

	if (!args->width || !args->height || !args->bpp)
		return -EINVAL;

	pitch = ALIGN((u64)args->width * DIV_ROUND_UP(args->bpp, 8), 256);
	size = PAGE_ALIGN(pitch * args->height);

	/* In-kernel DRM clients (e.g. fbdev=1 via drm_client_open, which has
	 * file_priv->filp == NULL) require kernel vmap(); back them with scannable
	 * page-backed sysmem since direct BAR1 kernel vmaps return -EOPNOTSUPP (#1525). */
	nv_gem = nv_rs_gem_create_nvkms(
		nv_dev, size, 0, 0,
		(!file_priv || !file_priv->filp) ? NV_RS_KMS_ALLOC_FORCE_SYSMEM : 0U);
	if (IS_ERR(nv_gem))
		return PTR_ERR(nv_gem);

	ret = drm_gem_handle_create(file_priv, &nv_gem->base, &args->handle);
	drm_gem_object_put(&nv_gem->base);
	if (ret)
		return ret;

	args->pitch = (u32)pitch;
	args->size = size;
	return 0;
}

/*
 * The helper callbacks below receive the atomic state container, which newer
 * kernels name struct drm_atomic_commit (NV_RS_HAVE_DRM_ATOMIC_COMMIT, probed
 * from <drm/drm_atomic.h> in compat_probes.mk) and older ones
 * struct drm_atomic_state.
 */
#ifdef NV_RS_HAVE_DRM_ATOMIC_COMMIT
typedef struct drm_atomic_commit nv_rs_drm_atomic_state_t;
#define nv_rs_drm_atomic_state_alloc(dev) drm_atomic_commit_alloc(dev)
#define nv_rs_drm_atomic_state_put(state) drm_atomic_commit_put(state)
#else
typedef struct drm_atomic_state nv_rs_drm_atomic_state_t;
#define nv_rs_drm_atomic_state_alloc(dev) drm_atomic_state_alloc(dev)
#define nv_rs_drm_atomic_state_put(state) drm_atomic_state_put(state)
#endif

static u64 nv_rs_drm_current_start_time(void)
{
	struct task_struct *leader;
	u64 start_time;

	rcu_read_lock();
	leader = READ_ONCE(current->group_leader);
	start_time = (u64)(leader ? leader : current)->start_boottime;
	rcu_read_unlock();
	return start_time;
}

static void nv_rs_drm_clear_master_locked(struct nv_rs_drm_device *nv_dev)
{
	u32 prev_pid = (u32)atomic_xchg(&nv_dev->master_pid, 0);
	u64 prev_start = (u64)atomic64_xchg(&nv_dev->master_start_time, 0);

	if ((prev_pid != 0 || prev_start != 0) && nv_kms.set_drm_master)
		nv_kms.set_drm_master(nv_dev->gpu_id, 0, 0);
}

static int nv_rs_drm_match_master_filp(const void *target, struct file *f,
				       unsigned fd)
{
	(void)fd;
	return f == target ? 1 : 0;
}

static void nv_rs_drm_clear_master(struct nv_rs_drm_device *nv_dev)
{
	if (!nv_dev)
		return;
	mutex_lock(&nv_dev->master_lock);
	nv_dev->active_master_file = NULL;
	nv_dev->active_master_filp = NULL;
	nv_rs_drm_clear_master_locked(nv_dev);
	mutex_unlock(&nv_dev->master_lock);
}

/* A published boot state can precede hardware programming by a nonblocking
 * worker. Hold its CRTC lock to stabilize the prerequisite until state swap.
 * Wait before entering KMS (and its commit_lock), without adding a boot flip.
 */
static int nv_rs_wait_boot_commit(struct nv_rs_drm_device *nv_dev,
				  nv_rs_drm_atomic_state_t *state, bool nonblock)
{
	u32 boot, dpy, sides, i;
	struct drm_crtc_state *cs;
	long ret;

	if (!nv_dev->kms_dev)
		return 0;
	nv_rs_kms_boot_route(nv_dev->kms_dev, &boot, &dpy, &sides);
	if (!dpy || boot >= nv_dev->num_heads ||
	    drm_atomic_get_new_crtc_state(state, &nv_dev->crtcs[boot].base))
		return 0;
	for (i = 0; i < nv_dev->num_heads; i++) {
		cs = drm_atomic_get_new_crtc_state(state, &nv_dev->crtcs[i].base);
		if ((sides & BIT(i)) && cs && cs->active && drm_atomic_crtc_needs_modeset(cs))
			break;
	}
	if (i == nv_dev->num_heads)
		return 0;
	ret = drm_modeset_lock(&nv_dev->crtcs[boot].base.mutex, state->acquire_ctx);
	if (ret)
		return (int)ret;
	cs = nv_dev->crtcs[boot].base.state;
	if (!cs || !cs->commit)
		return 0;
	if (nonblock)
		return completion_done(&cs->commit->hw_done) ? 0 : -EBUSY;
	ret = wait_for_completion_interruptible_timeout(&cs->commit->hw_done, 10 * HZ);
	if (!ret)
		return -ETIMEDOUT;
	return ret < 0 ? (int)ret : 0;
}

static int nv_rs_drm_atomic_commit(struct drm_device *dev,
				   nv_rs_drm_atomic_state_t *state,
				   bool nonblock)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	int ret = nv_rs_wait_boot_commit(nv_dev, state, nonblock);

	if (ret)
		return ret;

	/* DRM core enforces drm_is_current_master(file_priv) before invoking
	 * .atomic_commit from userspace (current->mm != NULL), which allows both
	 * the root DRM master and DRM lessees and can race with master transfer.
	 * Under master_lock, verify that current->files holds the active root
	 * master's exact struct file * (resolved from active_master_file after
	 * DRM open completes) so neither a stale pre-transfer master nor a lessee
	 * can replace the root compositor's desktop boost (while logind
	 * SCM_RIGHTS fd-passing preserves the exact struct file *). */
	if (nv_dev && current->mm != NULL && current->files != NULL) {
		u32 pid = (u32)task_tgid_nr(current);
		u64 start_time = nv_rs_drm_current_start_time();

		if (unlikely(pid != 0 &&
			     ((u32)atomic_read(&nv_dev->master_pid) != pid ||
			      (u64)atomic64_read(&nv_dev->master_start_time) != start_time))) {
			struct file *master_filp;

			mutex_lock(&nv_dev->master_lock);
			master_filp = nv_dev->active_master_filp;
			if (!master_filp && nv_dev->active_master_file != NULL) {
				/* On initial open (from_open=true), drm_master_open()
				 * calls master_set before drm_open_helper() assigns
				 * file_priv->filp. Resolve and cache it once open
				 * has completed. */
				master_filp = READ_ONCE(nv_dev->active_master_file->filp);
				if (master_filp)
					nv_dev->active_master_filp = master_filp;
			}
			if (!nv_dev->removing &&
			    nv_dev->active_master_file != NULL &&
			    master_filp != NULL &&
			    iterate_fd(current->files, 0,
				       nv_rs_drm_match_master_filp,
				       master_filp) != 0 &&
			    ((u32)atomic_read(&nv_dev->master_pid) != pid ||
			     (u64)atomic64_read(&nv_dev->master_start_time) != start_time)) {
				atomic64_set(&nv_dev->master_start_time, (s64)start_time);
				atomic_set(&nv_dev->master_pid, (int)pid);
				if (nv_kms.set_drm_master)
					nv_kms.set_drm_master(nv_dev->gpu_id,
							      pid, start_time);
			}
			mutex_unlock(&nv_dev->master_lock);
		}
	}
	return drm_atomic_helper_commit(dev, state, nonblock);
}

/* With the firmware DP connected every active secondary requires the
 * boot connector on its own active CRTC. Turning all heads off is legal.
 */
static bool nv_rs_boot_topology_valid(u32 active, u32 boot, u32 sides,
				      u32 boot_connector)
{
	return !active || (boot_connector == boot && (active & boot) &&
			   !(active & ~(sides | boot)));
}

static int nv_rs_drm_atomic_check(struct drm_device *dev,
				  nv_rs_drm_atomic_state_t *state)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	u32 i, boot, dpy, sides, active = 0, assigned = 0;
	int ret = drm_atomic_helper_check(dev, state);

	if (ret || !nv_dev->kms_dev)
		return ret;
	for (i = 0; i < nv_dev->num_heads; i++) {
		struct drm_crtc_state *cs =
			drm_atomic_get_new_crtc_state(state, &nv_dev->crtcs[i].base);

		if (cs && drm_atomic_crtc_needs_modeset(cs))
			break;
	}
	if (i == nv_dev->num_heads)
		return 0;
	nv_rs_kms_boot_route(nv_dev->kms_dev, &boot, &dpy, &sides);
	if (!dpy)
		return 0;

	/* Inspect unchanged state under its locks without adding extra CRTCs
	 * to the transaction or generating additional flips. */
	ret = drm_modeset_lock(&dev->mode_config.connection_mutex, state->acquire_ctx);
	if (ret)
		return ret;
	for (i = 0; i < nv_dev->num_heads; i++) {
		struct drm_crtc *crtc = &nv_dev->crtcs[i].base;
		struct drm_crtc_state *cs = drm_atomic_get_new_crtc_state(state, crtc);

		if (!cs) {
			ret = drm_modeset_lock(&crtc->mutex, state->acquire_ctx);
			if (ret)
				return ret;
			cs = crtc->state;
		}
		if (cs && cs->active)
			active |= BIT(i);
	}
	for (i = 0; i < nv_dev->num_connectors; i++) {
		struct nv_rs_drm_connector *conn = &nv_dev->connectors[i];
		struct drm_connector_state *cs;

		if (conn->info.dpy_id != dpy)
			continue;
		cs = drm_atomic_get_new_connector_state(state, &conn->base);
		if (!cs)
			cs = conn->base.state;
		if (cs && cs->crtc)
			assigned = BIT(to_nv_crtc(cs->crtc)->head);
		break;
	}
	return nv_rs_boot_topology_valid(active, BIT(boot), sides, assigned) ? 0 : -EINVAL;
}

static const struct drm_mode_config_funcs nv_rs_mode_config_funcs = {
	.fb_create     = nv_rs_fb_create,
	.atomic_check  = nv_rs_drm_atomic_check,
	.atomic_commit = nv_rs_drm_atomic_commit,
};

/* ---- Planes ---- */

/* Linux 6.1 renamed DRM_PLANE_HELPER_NO_SCALING (1 << 16) to DRM_PLANE_NO_SCALING. */
#ifndef DRM_PLANE_NO_SCALING
#ifdef DRM_PLANE_HELPER_NO_SCALING
#define DRM_PLANE_NO_SCALING DRM_PLANE_HELPER_NO_SCALING
#else
#define DRM_PLANE_NO_SCALING (1 << 16)
#endif
#endif

static int nv_rs_plane_atomic_check(struct drm_plane *plane,
				    nv_rs_drm_atomic_state_t *state)
{
	struct drm_plane_state *new_state = drm_atomic_get_new_plane_state(state, plane);
	struct drm_crtc_state *crtc_state;

	if (!new_state->crtc || !new_state->fb)
		return 0;
	if (to_nv_fb(new_state->fb)->has_unscannable_import)
		return -EINVAL;
	if (plane->type == DRM_PLANE_TYPE_PRIMARY && plane->dev) {
		struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(plane->dev);

		if (nv_dev && nv_dev->caps.display_present &&
		    nv_dev->caps.window_channel_class != 0U) {
			struct nv_rs_drm_fb *nv_fb = to_nv_fb(new_state->fb);

			if (nv_fb->nv_gem && nv_fb->nv_gem->kind == NV_RS_GEM_DMABUF) {
				u64 dma_addr;

				if (nv_dev->caps.window_channel_class < 0xc97eU)
					return -EINVAL;
				if (!nv_fb->nv_gem->import_sgt ||
				    nv_fb->nv_gem->import_sgt->nents != 1U ||
				    !nv_fb->nv_gem->import_sgt->sgl)
					return -EINVAL;
				dma_addr = sg_dma_address(nv_fb->nv_gem->import_sgt->sgl);
				if (dma_addr == 0ULL ||
				    (dma_addr + new_state->fb->offsets[0]) == 0ULL ||
				    ((dma_addr + new_state->fb->offsets[0]) & 0xfULL) != 0ULL)
					return -EINVAL;
			} else if (nv_dev->caps.window_channel_class >= 0xc97eU) {
				u64 scanout_addr = 0ULL;

				if (!nv_fb->nv_gem || !nv_fb->nv_gem->kms_mem ||
				    nv_fb->nv_gem->kms_mem->no_scanout)
					return -EINVAL;
				if (nv_fb->nv_gem->kms_mem->is_vidmem) {
					scanout_addr = nv_fb->nv_gem->kms_mem->vram_offset;
				} else if (nv_fb->nv_gem->fbdev_sgt &&
					   nv_fb->nv_gem->fbdev_sgt->nents == 1U &&
					   nv_fb->nv_gem->fbdev_sgt->sgl) {
					scanout_addr = sg_dma_address(nv_fb->nv_gem->fbdev_sgt->sgl);
				}
				if (scanout_addr == 0ULL ||
				    (scanout_addr + new_state->fb->offsets[0]) == 0ULL ||
				    ((scanout_addr + new_state->fb->offsets[0]) & 0xfULL) != 0ULL)
					return -EINVAL;
			} else if (!nv_fb->nv_gem || !nv_fb->nv_gem->kms_mem ||
				   nv_fb->nv_gem->kms_mem->no_scanout ||
				   nv_fb->nv_gem->kms_mem->rm_ctxdma_handle == 0U ||
				   (new_state->fb->offsets[0] & 0xffU) != 0U) {
				return -EINVAL;
			}
		}
	}
	if (plane->type == DRM_PLANE_TYPE_CURSOR &&
	    (new_state->crtc_w > 256 || new_state->crtc_h > 256))
		return -EINVAL;
	if (plane->type == DRM_PLANE_TYPE_PRIMARY) {
		if (((new_state->src_x | new_state->src_y |
		      new_state->src_w | new_state->src_h) & 0xffffU) != 0U)
			return -EINVAL;
		if ((new_state->src_x >> 16) > 0xffffU ||
		    (new_state->src_y >> 16) > 0xffffU ||
		    (new_state->src_w >> 16) > 0x7fffU ||
		    (new_state->src_h >> 16) > 0x7fffU)
			return -EINVAL;
	}
	crtc_state = drm_atomic_get_new_crtc_state(state, new_state->crtc);
	if (!crtc_state)
		return 0;
	return drm_atomic_helper_check_plane_state(new_state, crtc_state,
						   DRM_PLANE_NO_SCALING,
						   DRM_PLANE_NO_SCALING,
						   plane->type != DRM_PLANE_TYPE_PRIMARY,
						   true);
}

static void nv_rs_plane_atomic_update(struct drm_plane *plane,
				      nv_rs_drm_atomic_state_t *state)
{
	(void)plane;
	(void)state;
}

static bool nv_rs_plane_format_mod_supported(struct drm_plane *plane,
					     u32 format, u64 modifier)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(plane->dev);
	size_t i;

	(void)format;
	if (modifier == DRM_FORMAT_MOD_LINEAR)
		return true;
	for (i = 0; i < ARRAY_SIZE(nv_dev->modifiers); i++) {
		if (nv_dev->modifiers[i] == DRM_FORMAT_MOD_INVALID)
			break;
		if (nv_dev->modifiers[i] == modifier)
			return true;
	}
	return false;
}

#ifdef NV_RS_HAVE_DRM_ATOMIC_ASYNC_CHECK_FLIP
static int nv_rs_cursor_atomic_async_check(struct drm_plane *plane,
					   nv_rs_drm_atomic_state_t *state,
					   bool flip)
#else
static int nv_rs_cursor_atomic_async_check(struct drm_plane *plane,
					   nv_rs_drm_atomic_state_t *state)
#endif
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(plane->dev);
	struct drm_plane_state *old_state = drm_atomic_get_old_plane_state(state, plane);
	struct drm_plane_state *new_state = drm_atomic_get_new_plane_state(state, plane);
	struct drm_crtc_state *crtc_state;

#ifdef NV_RS_HAVE_DRM_ATOMIC_ASYNC_CHECK_FLIP
	if (flip)
		return -EINVAL;
#endif
	if (plane->type != DRM_PLANE_TYPE_CURSOR || !old_state || !new_state)
		return -EINVAL;
	if (!nv_dev->kms_dev || !nv_kms.move_cursor)
		return -EINVAL;
	/* Fast CursorImm PIO only moves an already-bound cursor surface on the same active CRTC. */
	if (!old_state->crtc || old_state->crtc != new_state->crtc)
		return -EINVAL;
	if (!old_state->fb || old_state->fb != new_state->fb)
		return -EINVAL;
	if (!new_state->fb->base.id ||
	    READ_ONCE(to_nv_crtc(new_state->crtc)->hw_cursor_fb_id) != new_state->fb->base.id)
		return -EINVAL;
	if (!old_state->visible || !new_state->visible || new_state->fence)
		return -EINVAL;
	if (old_state->crtc_w != new_state->crtc_w ||
	    old_state->crtc_h != new_state->crtc_h ||
	    old_state->src_w != new_state->src_w ||
	    old_state->src_h != new_state->src_h)
		return -EINVAL;
	crtc_state = drm_atomic_get_new_crtc_state(state, new_state->crtc);
	if (!crtc_state)
		crtc_state = new_state->crtc->state;
	if (!crtc_state || !crtc_state->active || drm_atomic_crtc_needs_modeset(crtc_state))
		return -EINVAL;
	return 0;
}

static void nv_rs_cursor_atomic_async_update(struct drm_plane *plane,
					     nv_rs_drm_atomic_state_t *state)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(plane->dev);
	struct drm_plane_state *new_state = drm_atomic_get_new_plane_state(state, plane);
	struct nv_rs_drm_crtc *nv_crtc = new_state->crtc ? to_nv_crtc(new_state->crtc) : NULL;

	if (nv_crtc)
		mutex_lock(&nv_crtc->cursor_lock);

	plane->state->src_x = new_state->src_x;
	plane->state->src_y = new_state->src_y;
	plane->state->src_w = new_state->src_w;
	plane->state->src_h = new_state->src_h;
	plane->state->crtc_x = new_state->crtc_x;
	plane->state->crtc_y = new_state->crtc_y;
	plane->state->crtc_w = new_state->crtc_w;
	plane->state->crtc_h = new_state->crtc_h;
	plane->state->src = new_state->src;
	plane->state->dst = new_state->dst;
	plane->state->visible = new_state->visible;

	if (nv_dev->kms_dev && nv_kms.move_cursor && nv_crtc) {
		if (nv_kms.move_cursor(nv_dev->kms_dev,
				       nv_crtc->head,
				       new_state->crtc_x,
				       new_state->crtc_y) != 0)
			WRITE_ONCE(nv_crtc->hw_cursor_fb_id, 0);
	}

	if (nv_crtc)
		mutex_unlock(&nv_crtc->cursor_lock);
}

static const struct drm_plane_helper_funcs nv_rs_plane_helper_funcs = {
	.prepare_fb    = drm_gem_plane_helper_prepare_fb,
	.atomic_check  = nv_rs_plane_atomic_check,
	.atomic_update = nv_rs_plane_atomic_update,
};

static const struct drm_plane_helper_funcs nv_rs_cursor_plane_helper_funcs = {
	.prepare_fb         = drm_gem_plane_helper_prepare_fb,
	.atomic_check       = nv_rs_plane_atomic_check,
	.atomic_update      = nv_rs_plane_atomic_update,
	.atomic_async_check = nv_rs_cursor_atomic_async_check,
	.atomic_async_update = nv_rs_cursor_atomic_async_update,
};

static const struct drm_plane_funcs nv_rs_plane_funcs = {
	.update_plane           = drm_atomic_helper_update_plane,
	.disable_plane          = drm_atomic_helper_disable_plane,
	.destroy                = drm_plane_cleanup,
#if defined(NV_RS_HAVE_DRM_ATOMIC_CREATE_STATE)
	.atomic_create_state    = drm_atomic_helper_plane_create_state,
#else
	.reset                  = drm_atomic_helper_plane_reset,
#endif
	.atomic_duplicate_state = drm_atomic_helper_plane_duplicate_state,
	.atomic_destroy_state   = drm_atomic_helper_plane_destroy_state,
	.format_mod_supported   = nv_rs_plane_format_mod_supported,
};

/* ---- CRTCs ---- */

static int nv_rs_crtc_enable_vblank(struct drm_crtc *crtc)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(crtc->dev);

	if (!nv_dev->kms_dev)
		return 0;
	return nv_kms.enable_vblank(nv_dev->kms_dev, to_nv_crtc(crtc)->head);
}

static void nv_rs_crtc_disable_vblank(struct drm_crtc *crtc)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(crtc->dev);

	if (nv_dev->kms_dev)
		nv_kms.disable_vblank(nv_dev->kms_dev, to_nv_crtc(crtc)->head);
}

static void nv_rs_drm_mode_to_kms_timings(const struct drm_display_mode *mode,
					  struct nv_rs_kms_mode_timings *out)
{
	memset(out, 0, sizeof(*out));
	if (!mode)
		return;
	out->pixel_clock_khz = mode->clock > 0 ? (u32)mode->clock : 0U;
	out->hdisplay = mode->hdisplay;
	out->hsync_start = mode->hsync_start;
	out->hsync_end = mode->hsync_end;
	out->htotal = mode->htotal;
	out->vdisplay = mode->vdisplay;
	out->vsync_start = mode->vsync_start;
	out->vsync_end = mode->vsync_end;
	out->vtotal = mode->vtotal;
	out->flags = mode->flags;
}

static bool nv_rs_drm_pclk_exceeds_31bit_limit(const struct nv_rs_drm_device *nv_dev,
					     int clock_khz)
{
	/* Pre-C97D single-head NVDISP only programs a 31-bit pixel clock (<= 2,147,483,647 Hz). */
	return nv_dev && nv_dev->caps.display_present &&
	       nv_dev->caps.core_channel_class != 0U &&
	       nv_dev->caps.core_channel_class < 0xc97dU &&
	       clock_khz > 0 &&
	       (u64)clock_khz * 1000ULL > 0x7fffffffULL;
}

static bool nv_rs_async_flip_fb_programmable(struct nv_rs_drm_device *nv_dev,
					     struct drm_plane_state *ps)
{
	struct nv_rs_drm_fb *afb;
	struct nv_rs_gem_object *agem;

	if (!ps || !ps->fb || ps->fb->width == 0 || ps->fb->height == 0)
		return false;
	afb = to_nv_fb(ps->fb);
	agem = afb->nv_gem;
	if (!agem)
		return false;
	if (nv_dev->caps.window_channel_class >= 0xc97eU) {
		if (agem->kind == NV_RS_GEM_DMABUF &&
		    agem->import_sgt &&
		    agem->import_sgt->nents == 1 &&
		    agem->import_sgt->sgl)
			return (sg_dma_address(agem->import_sgt->sgl) + ps->fb->offsets[0]) != 0;
		return agem->kms_mem != NULL &&
		       agem->kms_mem->is_vidmem != 0 &&
		       (agem->kms_mem->vram_offset + ps->fb->offsets[0]) != 0;
	}
	return agem->kms_mem != NULL && agem->kms_mem->rm_ctxdma_handle != 0;
}

static int nv_rs_crtc_atomic_check(struct drm_crtc *crtc,
				   nv_rs_drm_atomic_state_t *state)
{
	struct drm_crtc_state *crtc_state = drm_atomic_get_new_crtc_state(state, crtc);

	if (!crtc_state)
		return 0;
	if (crtc_state->async_flip && drm_atomic_crtc_needs_modeset(crtc_state))
		return -EINVAL;
	if (crtc_state->color_mgmt_changed) {
		u64 degamma_bytes = crtc_state->degamma_lut ? crtc_state->degamma_lut->length : 0;
		u64 ctm_bytes = crtc_state->ctm ? crtc_state->ctm->length : 0;
		u64 gamma_bytes = crtc_state->gamma_lut ? crtc_state->gamma_lut->length : 0;
		int ret = nv_rs_drm_validate_color_mgmt(degamma_bytes, ctm_bytes, gamma_bytes);

		if (ret)
			return ret;
		if (crtc_state->ctm && crtc_state->ctm->data &&
		    crtc_state->ctm->length == sizeof(struct drm_color_ctm)) {
			const struct drm_color_ctm *drm_ctm =
				(const struct drm_color_ctm *)crtc_state->ctm->data;
			s32 tmp_csc[12];

			ret = nv_rs_drm_ctm_to_csc(drm_ctm->matrix, tmp_csc);
			if (ret)
				return ret;
		}
	}
	if (!crtc_state->enable)
		return 0;
	if (crtc_state->active &&
	    (crtc_state->adjusted_mode.hdisplay == 0 ||
	     crtc_state->adjusted_mode.vdisplay == 0 ||
	     crtc_state->adjusted_mode.clock <= 0))
		return -EINVAL;
	if (crtc_state->active) {
		struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(crtc->dev);

		if (nv_rs_drm_pclk_exceeds_31bit_limit(nv_dev,
						       crtc_state->adjusted_mode.clock))
			return -EINVAL;
		if (crtc_state->async_flip) {
			struct nv_rs_drm_crtc *nv_crtc = to_nv_crtc(crtc);
			struct drm_plane_state *aps = crtc->primary ?
				drm_atomic_get_new_plane_state(state, crtc->primary) : NULL;

			if (!aps && crtc->primary)
				aps = crtc->primary->state;
			if (!nv_rs_async_flip_fb_programmable(nv_dev, aps))
				return -EINVAL;
			if (READ_ONCE(nv_crtc->pending_flip_old_fb_count) >=
			    NV_RS_CRTC_MAX_PENDING_FLIP_FBS)
				return -EBUSY;
		}
		if (nv_dev->kms_dev && nv_kms.validate_mode) {
			u32 fb_format = 0U, old_fb_format = 0U;
			bool need_validate = drm_atomic_crtc_needs_modeset(crtc_state);

			if (crtc->primary) {
				struct drm_plane_state *ps =
					drm_atomic_get_new_plane_state(state, crtc->primary);
				struct drm_plane_state *old_ps =
					drm_atomic_get_old_plane_state(state, crtc->primary);

				if (!ps)
					ps = crtc->primary->state;
				if (!old_ps)
					old_ps = crtc->primary->state;
				if (ps && ps->fb && ps->fb->format)
					fb_format = ps->fb->format->format;
				if (old_ps && old_ps->fb && old_ps->fb->format)
					old_fb_format = old_ps->fb->format->format;
				if (fb_format != old_fb_format)
					need_validate = true;
			}
			if (need_validate) {
				struct nv_rs_kms_mode_timings tm;
				u32 dpy_id = 0U, conn_type = 0U, sor_index = 0U, ci;

				for (ci = 0; ci < nv_dev->num_connectors; ci++) {
					struct nv_rs_drm_connector *nv_conn =
						&nv_dev->connectors[ci];
					struct drm_connector_state *cs =
						drm_atomic_get_new_connector_state(
							state, &nv_conn->base);

					if (!cs)
						cs = nv_conn->base.state;
					if (cs && cs->crtc == crtc) {
						dpy_id = nv_conn->info.dpy_id;
						conn_type = nv_conn->info.type;
						sor_index = nv_conn->info.sor_index;
						break;
					}
				}
				nv_rs_drm_mode_to_kms_timings(&crtc_state->adjusted_mode, &tm);
				if (nv_kms.validate_mode(nv_dev->kms_dev, dpy_id, conn_type,
							 sor_index, &tm, fb_format) != 0)
					return -EINVAL;
			}
		}
	}
	return 0;
}

static void nv_rs_crtc_publish_color_state(struct nv_rs_drm_crtc *nv_crtc,
					   const struct nv_rs_kms_color_state *color)
{
	nv_crtc->degamma_lut_enabled = color->degamma_enabled != 0;
	nv_crtc->degamma_lut_len = color->degamma_len;
	nv_crtc->gamma_lut_enabled = color->gamma_enabled != 0;
	nv_crtc->gamma_lut_len = color->gamma_len;
	nv_crtc->ctm_enabled = color->ctm_enabled != 0;
	memcpy(nv_crtc->ctm_csc, color->ctm_csc, sizeof(nv_crtc->ctm_csc));
	nv_crtc->color_seq++;
	nv_crtc->color_dirty = false;
}

static void nv_rs_crtc_clear_pending_color_locked(struct nv_rs_drm_crtc *nv_crtc)
{
	if (nv_crtc->pending_degamma_blob) {
		drm_property_blob_put(nv_crtc->pending_degamma_blob);
		nv_crtc->pending_degamma_blob = NULL;
	}
	if (nv_crtc->pending_gamma_blob) {
		drm_property_blob_put(nv_crtc->pending_gamma_blob);
		nv_crtc->pending_gamma_blob = NULL;
	}
	memset(&nv_crtc->pending_color_req, 0, sizeof(nv_crtc->pending_color_req));
	nv_crtc->color_retry_attempts = 0;
	nv_crtc->pending_color_valid = false;
}

static void nv_rs_crtc_deliver_event_locked(struct drm_crtc *crtc,
					    struct drm_pending_vblank_event *ev)
{
	if (!ev)
		return;
	if (drm_crtc_vblank_get(crtc) == 0)
		drm_crtc_arm_vblank_event(crtc, ev);
	else
		drm_crtc_send_vblank_event(crtc, ev);
}

/* Settle a failed or abandoned DRM event outside dev->event_lock:
 * 1) for event-only NONBLOCK | PAGE_FLIP_EVENT commits (file_priv != NULL and
 *    no OUT_FENCE), the atomic ioctl already returned 0 and drm_event_cancel_free()
 *    would discard the only userspace completion notification; deliver the event
 *    so the compositor does not hang (caller leaves color_dirty set so unapplied
 *    color updates are never published as applied);
 * 2) otherwise complete DRM's internal flip_done completion and release its commit
 *    ref so later nonblocking atomic commits on this CRTC never stall with -EBUSY,
 *    error-signal any attached OUT_FENCE, and cancel/free via drm_event_cancel_free()
 *    outside event_lock. */
static void nv_rs_crtc_cancel_failed_event(struct drm_crtc *crtc,
					   struct drm_pending_vblank_event *ev,
					   int err)
{
	struct completion *comp;
	void (*comp_release)(struct completion *);
	struct dma_fence *fence;
	unsigned long flags;

	if (!crtc || !crtc->dev || !ev)
		return;
	spin_lock_irqsave(&crtc->dev->event_lock, flags);
	if (!ev->base.fence && ev->base.file_priv) {
		drm_crtc_send_vblank_event(crtc, ev);
		spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
		return;
	}
	fence = ev->base.fence;
	ev->base.fence = NULL;
	if (ev->base.file_priv) {
		/* Commit requested both PAGE_FLIP_EVENT and OUT_FENCE_PTR on the same
		 * event object: error-signal the detached out-fence, then deliver the
		 * page-flip event (settling flip_done once). */
		spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
		if (fence) {
			dma_fence_set_error(fence, err ? err : -EIO);
			dma_fence_signal(fence);
			dma_fence_put(fence);
		}
		spin_lock_irqsave(&crtc->dev->event_lock, flags);
		drm_crtc_send_vblank_event(crtc, ev);
		spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
		return;
	}
	comp = ev->base.completion;
	comp_release = ev->base.completion_release;
	ev->base.completion = NULL;
	ev->base.completion_release = NULL;
	spin_unlock_irqrestore(&crtc->dev->event_lock, flags);

	if (fence) {
		dma_fence_set_error(fence, err ? err : -EIO);
		dma_fence_signal(fence);
		dma_fence_put(fence);
	}
	if (comp) {
		complete_all(comp);
		if (comp_release)
			comp_release(comp);
	}
	drm_event_cancel_free(crtc->dev, &ev->base);
}

static struct drm_pending_vblank_event *
nv_rs_crtc_take_pending_color_event_locked(struct drm_crtc *crtc)
{
	struct nv_rs_drm_crtc *nv_crtc = to_nv_crtc(crtc);
	struct drm_pending_vblank_event *ev = NULL;
	unsigned long flags;

	if (!crtc->dev)
		return NULL;
	spin_lock_irqsave(&crtc->dev->event_lock, flags);
	ev = nv_crtc->pending_color_event;
	nv_crtc->pending_color_event = NULL;
	spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
	return ev;
}

static void nv_rs_crtc_settle_color_event(struct drm_crtc *crtc,
					  struct drm_pending_vblank_event *ev,
					  bool cancel, int err)
{
	unsigned long flags;

	if (!crtc || !crtc->dev || !ev)
		return;
	if (cancel) {
		nv_rs_crtc_cancel_failed_event(crtc, ev, err);
		return;
	}
	spin_lock_irqsave(&crtc->dev->event_lock, flags);
	nv_rs_crtc_deliver_event_locked(crtc, ev);
	spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
}

static void nv_rs_crtc_pin_flip_old_fb_locked(struct nv_rs_drm_crtc *nv_crtc,
					      struct drm_framebuffer *fb)
{
	u32 i;

	if (!nv_crtc || !fb)
		return;
	for (i = 0; i < nv_crtc->pending_flip_old_fb_count; i++) {
		if (nv_crtc->pending_flip_old_fbs[i] == fb)
			return;
	}
	if (nv_crtc->pending_flip_old_fb_count < NV_RS_CRTC_MAX_PENDING_FLIP_FBS) {
		drm_framebuffer_get(fb);
		nv_crtc->pending_flip_old_fbs[nv_crtc->pending_flip_old_fb_count] = fb;
		WRITE_ONCE(nv_crtc->pending_flip_old_fb_count,
			   nv_crtc->pending_flip_old_fb_count + 1);
	}
}

static u32 nv_rs_crtc_take_flip_old_fbs_locked(
	struct nv_rs_drm_crtc *nv_crtc,
	struct drm_framebuffer *out_fbs[NV_RS_CRTC_MAX_PENDING_FLIP_FBS])
{
	u32 i, n = nv_crtc->pending_flip_old_fb_count;

	for (i = 0; i < n; i++) {
		out_fbs[i] = nv_crtc->pending_flip_old_fbs[i];
		nv_crtc->pending_flip_old_fbs[i] = NULL;
	}
	WRITE_ONCE(nv_crtc->pending_flip_old_fb_count, 0);
	return n;
}

static void nv_rs_crtc_put_flip_old_fbs(struct drm_framebuffer **fbs, u32 count)
{
	u32 i;

	for (i = 0; i < count; i++) {
		if (fbs[i])
			drm_framebuffer_put(fbs[i]);
	}
}

/* Track a driver-held reference to the framebuffer last accepted by the Window
 * channel (separate from pending_flip_old_fbs). When a newer framebuffer is
 * accepted while Window idle is not yet confirmed, pin the displaced scanout FB
 * into pending_flip_old_fbs before dropping its hw_scanout_fb slot. */
static struct drm_framebuffer *
nv_rs_crtc_swap_hw_scanout_fb_locked(struct nv_rs_drm_crtc *nv_crtc,
				     struct drm_framebuffer *new_fb,
				     bool win_idle)
{
	struct drm_framebuffer *prev = nv_crtc->hw_scanout_fb;

	if (new_fb == prev)
		return NULL;
	if (prev && !win_idle)
		nv_rs_crtc_pin_flip_old_fb_locked(nv_crtc, prev);
	if (new_fb)
		drm_framebuffer_get(new_fb);
	nv_crtc->hw_scanout_fb = new_fb;
	return prev;
}

static struct drm_framebuffer *
nv_rs_crtc_try_release_hw_scanout_fb_locked(struct nv_rs_drm_device *nv_dev,
					    struct nv_rs_drm_crtc *nv_crtc,
					    int idle_rc)
{
	struct drm_framebuffer *hw_fb = NULL;

	if (!nv_crtc->hw_scanout_fb)
		return NULL;
	if (!nv_dev->kms_dev || !nv_kms.commit_head ||
	    (idle_rc != 0 && idle_rc != -EAGAIN)) {
		hw_fb = nv_crtc->hw_scanout_fb;
		nv_crtc->hw_scanout_fb = NULL;
		return hw_fb;
	}
	if (idle_rc == 0) {
		struct nv_rs_kms_head_commit dis;
		int dis_rc;

		memset(&dis, 0, sizeof(dis));
		dis.head = nv_crtc->head;
		dis.enable = 0;
		dis_rc = nv_kms.commit_head(nv_dev->kms_dev, &dis);
		if (dis_rc == 0 || dis_rc == -ENODEV || dis.out_scanout_applied) {
			hw_fb = nv_crtc->hw_scanout_fb;
			nv_crtc->hw_scanout_fb = NULL;
		}
	}
	return hw_fb;
}

static struct drm_pending_vblank_event *
nv_rs_crtc_take_pending_flip_event_locked(struct drm_crtc *crtc)
{
	struct nv_rs_drm_crtc *nv_crtc = to_nv_crtc(crtc);
	struct drm_pending_vblank_event *ev = NULL;
	unsigned long flags;

	if (!crtc->dev)
		return NULL;
	spin_lock_irqsave(&crtc->dev->event_lock, flags);
	ev = nv_crtc->pending_flip_event;
	nv_crtc->pending_flip_event = NULL;
	spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
	return ev;
}

static int nv_rs_crtc_build_color_req(struct nv_rs_drm_crtc *nv_crtc,
				      const struct drm_crtc_state *crtc_state,
				      struct nv_rs_kms_color_state *color)
{
	memset(color, 0, sizeof(*color));
	color->head = nv_crtc->head;

	if (crtc_state->degamma_lut && crtc_state->degamma_lut->data &&
	    crtc_state->degamma_lut->length >= sizeof(struct drm_color_lut)) {
		u32 entries = (u32)(crtc_state->degamma_lut->length /
				    sizeof(struct drm_color_lut));

		if (entries <= NV_RS_KMS_LUT_MAX_ENTRIES) {
			color->degamma_enabled = 1;
			color->degamma_len = entries;
			color->degamma_lut =
				(const struct nv_rs_kms_lut_entry *)crtc_state->degamma_lut->data;
		}
	}

	if (crtc_state->gamma_lut && crtc_state->gamma_lut->data &&
	    crtc_state->gamma_lut->length >= sizeof(struct drm_color_lut)) {
		u32 entries = (u32)(crtc_state->gamma_lut->length /
				    sizeof(struct drm_color_lut));

		if (entries <= NV_RS_KMS_LUT_MAX_ENTRIES) {
			color->gamma_enabled = 1;
			color->gamma_len = entries;
			color->gamma_lut =
				(const struct nv_rs_kms_lut_entry *)crtc_state->gamma_lut->data;
		}
	}

	if (crtc_state->ctm && crtc_state->ctm->data &&
	    crtc_state->ctm->length == sizeof(struct drm_color_ctm)) {
		const struct drm_color_ctm *drm_ctm =
			(const struct drm_color_ctm *)crtc_state->ctm->data;

		if (nv_rs_drm_ctm_to_csc(drm_ctm->matrix, &color->ctm_csc[0][0]) != 0)
			return -EINVAL;
		color->ctm_enabled = 1;
	}
	return 0;
}

static noinline int nv_rs_crtc_apply_color_mgmt(struct nv_rs_drm_device *nv_dev,
						struct nv_rs_drm_crtc *nv_crtc,
						const struct drm_crtc_state *crtc_state)
{
	struct nv_rs_kms_color_state color;
	int rc;

	if (!nv_dev->kms_dev || !crtc_state->active || !nv_crtc->color_mgmt_supported ||
	    !nv_kms.set_lut)
		return -EOPNOTSUPP;

	rc = nv_rs_crtc_build_color_req(nv_crtc, crtc_state, &color);
	if (rc != 0)
		return rc;

	rc = nv_kms.set_lut(nv_dev->kms_dev, &color);
	if (rc != 0) {
		pr_warn_ratelimited("nvidia_rs_drm: head %u color mgmt update failed (%d)\n",
				    nv_crtc->head, rc);
		return rc;
	}

	/* Only publish cached color state and clear dirty once the KMS backend succeeded. */
	nv_rs_crtc_publish_color_state(nv_crtc, &color);
	return 0;
}

static void nv_rs_crtc_color_retry_work_fn(struct work_struct *work)
{
	struct nv_rs_drm_crtc *nv_crtc =
		container_of(work, struct nv_rs_drm_crtc, color_retry_work.work);
	struct drm_crtc *crtc = &nv_crtc->base;
	struct nv_rs_drm_device *nv_dev = crtc->dev ? to_nv_drm_dev(crtc->dev) : NULL;
	struct drm_pending_vblank_event *ev = NULL;
	int rc;

	if (!nv_dev)
		return;
	mutex_lock(&nv_crtc->cursor_lock);
	if (READ_ONCE(nv_dev->removing) || !nv_dev->kms_dev || !nv_kms.set_lut ||
	    !nv_crtc->pending_color_valid || !nv_crtc->color_dirty ||
	    nv_crtc->pending_color_gen != nv_crtc->color_dirty_gen) {
		nv_rs_crtc_clear_pending_color_locked(nv_crtc);
		ev = nv_rs_crtc_take_pending_color_event_locked(crtc);
		mutex_unlock(&nv_crtc->cursor_lock);
		nv_rs_crtc_settle_color_event(crtc, ev, true, -ECANCELED);
		return;
	}
	rc = nv_kms.set_lut(nv_dev->kms_dev, &nv_crtc->pending_color_req);
	if (rc == 0) {
		nv_rs_crtc_publish_color_state(nv_crtc, &nv_crtc->pending_color_req);
		nv_rs_crtc_clear_pending_color_locked(nv_crtc);
		ev = nv_rs_crtc_take_pending_color_event_locked(crtc);
		mutex_unlock(&nv_crtc->cursor_lock);
		nv_rs_crtc_settle_color_event(crtc, ev, false, 0);
		return;
	}
	if (rc == -EBUSY && nv_crtc->color_retry_attempts < 50U &&
	    !READ_ONCE(nv_dev->removing) && nv_rs_fence_wq) {
		nv_crtc->color_retry_attempts++;
		queue_delayed_work(nv_rs_fence_wq, &nv_crtc->color_retry_work,
				   msecs_to_jiffies(2));
		mutex_unlock(&nv_crtc->cursor_lock);
		return;
	}
	nv_rs_crtc_clear_pending_color_locked(nv_crtc);
	ev = nv_rs_crtc_take_pending_color_event_locked(crtc);
	mutex_unlock(&nv_crtc->cursor_lock);
	nv_rs_crtc_settle_color_event(crtc, ev, true, rc);
}

static void nv_rs_crtc_flip_latch_work_fn(struct work_struct *work)
{
	struct nv_rs_drm_crtc *nv_crtc =
		container_of(work, struct nv_rs_drm_crtc, flip_latch_work.work);
	struct drm_crtc *crtc = &nv_crtc->base;
	struct nv_rs_drm_device *nv_dev = crtc->dev ? to_nv_drm_dev(crtc->dev) : NULL;
	struct drm_pending_vblank_event *ev = NULL;
	struct drm_framebuffer *old_fbs[NV_RS_CRTC_MAX_PENDING_FLIP_FBS];
	struct drm_framebuffer *hw_fb = NULL;
	u32 old_fb_count = 0;
	unsigned long flags;
	bool file_closed = false;
	bool deliver = false;
	int cancel_rc = 0;
	int rc;

	if (!nv_dev)
		return;
	mutex_lock(&nv_crtc->cursor_lock);
	spin_lock_irqsave(&crtc->dev->event_lock, flags);
	if (!nv_crtc->pending_flip_event && nv_crtc->pending_flip_old_fb_count == 0 &&
	    !((READ_ONCE(nv_dev->removing) || nv_crtc->pending_detach_confirmed) &&
	      nv_crtc->hw_scanout_fb)) {
		spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
		mutex_unlock(&nv_crtc->cursor_lock);
		return;
	}
	if (nv_crtc->pending_flip_event)
		file_closed = (nv_crtc->pending_flip_event->base.file_priv == NULL);
	spin_unlock_irqrestore(&crtc->dev->event_lock, flags);

	if (!nv_dev->kms_dev) {
		ev = nv_rs_crtc_take_pending_flip_event_locked(crtc);
		old_fb_count = nv_rs_crtc_take_flip_old_fbs_locked(nv_crtc, old_fbs);
		hw_fb = nv_crtc->hw_scanout_fb;
		nv_crtc->hw_scanout_fb = NULL;
		cancel_rc = -ENODEV;
		mutex_unlock(&nv_crtc->cursor_lock);
		if (ev)
			nv_rs_crtc_cancel_failed_event(crtc, ev, cancel_rc);
		nv_rs_crtc_put_flip_old_fbs(old_fbs, old_fb_count);
		if (hw_fb)
			drm_framebuffer_put(hw_fb);
		return;
	}
	if (READ_ONCE(nv_dev->removing)) {
		/* Cancel any pending completion event immediately on removal,
		 * but keep pinned FBs until Window idle / confirmed disable /
		 * permanent error so scanout memory is never freed early. */
		ev = nv_rs_crtc_take_pending_flip_event_locked(crtc);
		cancel_rc = -ENODEV;
	} else if (file_closed) {
		/* Cancel the closed client's event immediately, but keep polling
		 * until Window latch confirms before dropping pending_flip_old_fbs. */
		ev = nv_rs_crtc_take_pending_flip_event_locked(crtc);
		cancel_rc = -ECANCELED;
	}
	rc = nv_kms.poll_win_idle ? nv_kms.poll_win_idle(nv_dev->kms_dev, nv_crtc->head) : 0;
	if (rc == 0) {
		if (!ev) {
			ev = nv_rs_crtc_take_pending_flip_event_locked(crtc);
			deliver = (ev != NULL);
		}
		old_fb_count = nv_rs_crtc_take_flip_old_fbs_locked(nv_crtc, old_fbs);
		if (nv_crtc->hw_scanout_fb) {
			if (nv_crtc->pending_detach_confirmed) {
				hw_fb = nv_crtc->hw_scanout_fb;
				nv_crtc->hw_scanout_fb = NULL;
				nv_crtc->pending_detach_confirmed = false;
			} else if (READ_ONCE(nv_dev->removing)) {
				hw_fb = nv_rs_crtc_try_release_hw_scanout_fb_locked(nv_dev, nv_crtc, 0);
				if (nv_crtc->hw_scanout_fb &&
				    !READ_ONCE(nv_rs_drm_exiting) && nv_rs_fence_wq)
					queue_delayed_work(nv_rs_fence_wq, &nv_crtc->flip_latch_work,
							   msecs_to_jiffies(2));
			}
		}
		mutex_unlock(&nv_crtc->cursor_lock);
		if (ev) {
			if (deliver) {
				spin_lock_irqsave(&crtc->dev->event_lock, flags);
				drm_crtc_send_vblank_event(crtc, ev);
				spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
			} else {
				nv_rs_crtc_cancel_failed_event(crtc, ev, cancel_rc);
			}
		}
		nv_rs_crtc_put_flip_old_fbs(old_fbs, old_fb_count);
		if (hw_fb)
			drm_framebuffer_put(hw_fb);
		return;
	}
	if (rc == -EAGAIN && !READ_ONCE(nv_rs_drm_exiting) && nv_rs_fence_wq &&
	    (nv_crtc->pending_flip_event || nv_crtc->pending_flip_old_fb_count > 0 ||
	     ((READ_ONCE(nv_dev->removing) || nv_crtc->pending_detach_confirmed) &&
	      nv_crtc->hw_scanout_fb))) {
		queue_delayed_work(nv_rs_fence_wq, &nv_crtc->flip_latch_work,
				   msecs_to_jiffies(2));
		mutex_unlock(&nv_crtc->cursor_lock);
		if (ev)
			nv_rs_crtc_cancel_failed_event(crtc, ev, cancel_rc);
		return;
	}
	if (rc != -EAGAIN) {
		if (!ev) {
			ev = nv_rs_crtc_take_pending_flip_event_locked(crtc);
			cancel_rc = rc;
		}
		old_fb_count = nv_rs_crtc_take_flip_old_fbs_locked(nv_crtc, old_fbs);
		if (nv_crtc->pending_detach_confirmed && nv_crtc->hw_scanout_fb) {
			hw_fb = nv_crtc->hw_scanout_fb;
			nv_crtc->hw_scanout_fb = NULL;
			nv_crtc->pending_detach_confirmed = false;
		} else if (READ_ONCE(nv_dev->removing)) {
			hw_fb = nv_rs_crtc_try_release_hw_scanout_fb_locked(nv_dev, nv_crtc, rc);
		}
	} else if (!ev) {
		ev = nv_rs_crtc_take_pending_flip_event_locked(crtc);
		cancel_rc = -ENODEV;
	}
	mutex_unlock(&nv_crtc->cursor_lock);
	if (ev)
		nv_rs_crtc_cancel_failed_event(crtc, ev, cancel_rc);
	nv_rs_crtc_put_flip_old_fbs(old_fbs, old_fb_count);
	if (hw_fb)
		drm_framebuffer_put(hw_fb);
}

static void nv_rs_crtc_atomic_enable(struct drm_crtc *crtc,
				     nv_rs_drm_atomic_state_t *state)
{
	(void)state;
	drm_crtc_vblank_on(crtc);
}

static void nv_rs_crtc_atomic_disable(struct drm_crtc *crtc,
				      nv_rs_drm_atomic_state_t *state)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(crtc->dev);
	struct nv_rs_drm_crtc *nv_crtc = to_nv_crtc(crtc);
	struct drm_pending_vblank_event *pending_color = NULL;
	struct drm_pending_vblank_event *pending_flip = NULL;
	struct drm_framebuffer *pending_flip_fbs[NV_RS_CRTC_MAX_PENDING_FLIP_FBS];
	struct drm_framebuffer *hw_fb = NULL;
	u32 pending_flip_fb_count = 0;
	struct nv_rs_kms_head_commit commit;
	int disable_rc = 0;
	bool disable_detached = false;

	(void)state;
	cancel_delayed_work_sync(&nv_crtc->color_retry_work);
	cancel_delayed_work_sync(&nv_crtc->flip_latch_work);
	/* Detach scanout window and wait for Core UPDATE completion before
	 * disabling vblank so atomic_flush never signals completion while scanout runs. */
	mutex_lock(&nv_crtc->cursor_lock);
	nv_crtc->vrr_enabled = false;
	nv_crtc->vrr_submitted = false;
	nv_rs_crtc_clear_pending_color_locked(nv_crtc);
	pending_color = nv_rs_crtc_take_pending_color_event_locked(crtc);
	if (nv_dev->kms_dev) {
		int tries;

		memset(&commit, 0, sizeof(commit));
		commit.head = nv_crtc->head;
		commit.enable = 0;
		for (tries = 0; tries < 3; tries++) {
			commit.out_applied = 0;
			commit.out_scanout_applied = 0;
			disable_rc = nv_kms.commit_head(nv_dev->kms_dev, &commit);
			disable_detached |= (commit.out_scanout_applied != 0);
			if (disable_rc != -EBUSY && disable_rc != -EIO)
				break;
			usleep_range(1000, 2000);
		}
		if (disable_rc != 0)
			pr_warn_ratelimited("nvidia_rs_drm: head %u disable commit failed (%d)\n",
					    commit.head, disable_rc);
	}
	if (disable_rc == 0 || !nv_dev->kms_dev || disable_rc == -ENODEV) {
		pending_flip = nv_rs_crtc_take_pending_flip_event_locked(crtc);
		pending_flip_fb_count =
			nv_rs_crtc_take_flip_old_fbs_locked(nv_crtc, pending_flip_fbs);
		hw_fb = nv_crtc->hw_scanout_fb;
		nv_crtc->hw_scanout_fb = NULL;
		nv_crtc->pending_detach_confirmed = false;
	} else {
		int idle_rc = nv_kms.poll_win_idle ?
			nv_kms.poll_win_idle(nv_dev->kms_dev, nv_crtc->head) : 0;

		if (idle_rc != -EAGAIN) {
			pending_flip = nv_rs_crtc_take_pending_flip_event_locked(crtc);
			pending_flip_fb_count =
				nv_rs_crtc_take_flip_old_fbs_locked(nv_crtc, pending_flip_fbs);
			if (idle_rc != 0 || disable_detached) {
				hw_fb = nv_crtc->hw_scanout_fb;
				nv_crtc->hw_scanout_fb = NULL;
				nv_crtc->pending_detach_confirmed = false;
			}
		} else {
			if (disable_detached && nv_crtc->hw_scanout_fb)
				nv_crtc->pending_detach_confirmed = true;
			if (READ_ONCE(nv_dev->removing))
				pending_flip = nv_rs_crtc_take_pending_flip_event_locked(crtc);
		}
		if (!READ_ONCE(nv_rs_drm_exiting) && nv_rs_fence_wq &&
		    (nv_crtc->pending_flip_event ||
		     nv_crtc->pending_flip_old_fb_count > 0 ||
		     ((READ_ONCE(nv_dev->removing) || nv_crtc->pending_detach_confirmed) &&
		      nv_crtc->hw_scanout_fb))) {
			queue_delayed_work(nv_rs_fence_wq, &nv_crtc->flip_latch_work,
					   msecs_to_jiffies(2));
		}
	}
	WRITE_ONCE(nv_crtc->hw_cursor_fb_id, 0);
	mutex_unlock(&nv_crtc->cursor_lock);
	nv_rs_crtc_settle_color_event(crtc, pending_color, true, -ECANCELED);
	if (pending_flip)
		nv_rs_crtc_cancel_failed_event(crtc, pending_flip,
					       disable_rc ? disable_rc : -ECANCELED);
	nv_rs_crtc_put_flip_old_fbs(pending_flip_fbs, pending_flip_fb_count);
	if (hw_fb)
		drm_framebuffer_put(hw_fb);
	drm_crtc_vblank_off(crtc);
	if (crtc->state && !crtc->state->active && crtc->state->event) {
		unsigned long flags;

		spin_lock_irqsave(&crtc->dev->event_lock, flags);
		drm_crtc_send_vblank_event(crtc, crtc->state->event);
		crtc->state->event = NULL;
		spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
	}
}

/* Extract highest CEA-861 SAD sample-rate code (1..7: 32..192 kHz) matching
 * NVIDIA 580.178.04 nvkms-hdmi.c:GetMaxSampleRateExtBlock(), defaulting to
 * 3 (48 kHz basic audio) when no SAD rate bits are present. */
static u8 nv_rs_eld_max_freq_code(const u8 *eld, u32 len)
{
	u32 ver, mnl, sad_count, i;
	u8 rate_mask = 0;

	if (!eld || len < 20U)
		return 3U;
	ver = (eld[0] >> 3) & 0x1fU;
	if (ver != 2U && ver != 31U)
		return 3U;
	mnl = eld[4] & 0x1fU;
	if (mnl > 16U)
		return 3U;
	sad_count = (eld[5] >> 4) & 0x0fU;
	for (i = 0; i < sad_count; i++) {
		u32 off = 20U + mnl + i * 3U;

		if (off + 2U >= len)
			break;
		if (eld[off] == 0U)
			continue;
		rate_mask |= eld[off + 1U] & 0x7fU;
	}
	for (i = 7U; i >= 1U; i--) {
		if (rate_mask & (1U << (i - 1U)))
			return (u8)i;
	}
	return 3U;
}

static void nv_rs_fill_commit_audio_eld(struct nv_rs_drm_connector *nv_conn,
					struct nv_rs_kms_head_commit *commit)
{
	struct drm_connector *conn = &nv_conn->base;
	u8 raw[NV_RS_KMS_ELD_MAX_BYTES];
	u32 ver, baseline_len, copy_len;

	if (nv_conn->info.internal ||
	    (nv_conn->info.type != NV_RS_KMS_CONN_HDMI &&
	     nv_conn->info.type != NV_RS_KMS_CONN_DP))
		return;
#ifdef NV_RS_HAVE_DRM_DISPLAY_INFO_HAS_AUDIO
	if (!conn->display_info.has_audio)
		return;
#else
	if (!nv_conn->edid_has_audio)
		return;
#endif

#ifdef NV_RS_HAVE_DRM_CONN_ELD_MUTEX
	mutex_lock(&conn->eld_mutex);
#endif
	memcpy(raw, conn->eld, sizeof(raw));
#ifdef NV_RS_HAVE_DRM_CONN_ELD_MUTEX
	mutex_unlock(&conn->eld_mutex);
#endif

	ver = (raw[0] >> 3) & 0x1fU;
	baseline_len = 4U + (u32)raw[2] * 4U;
	if ((ver != 2U && ver != 31U) || baseline_len < 20U)
		return;

	copy_len = min_t(u32, baseline_len, NV_RS_KMS_ELD_MAX_BYTES);
	memset(commit->audio_eld, 0, sizeof(commit->audio_eld));
	memcpy(commit->audio_eld, raw, copy_len);

	/* Stock nvkms-hdmi.c:FillELDBuffer sets Conn_Type (bits [3:2]) and
	 * Port_ID bytes 8..11 = displayId LE for HDA pin/device correlation. */
	commit->audio_eld[5] = (commit->audio_eld[5] & ~0x0cU) |
		((nv_conn->info.type == NV_RS_KMS_CONN_DP) ? (1U << 2) : 0U);
	commit->audio_eld[8]  = (u8)(commit->dpy_id & 0xffU);
	commit->audio_eld[9]  = (u8)((commit->dpy_id >> 8) & 0xffU);
	commit->audio_eld[10] = (u8)((commit->dpy_id >> 16) & 0xffU);
	commit->audio_eld[11] = (u8)((commit->dpy_id >> 24) & 0xffU);
	commit->audio_eld[12] = 0;
	commit->audio_eld[13] = 0;
	commit->audio_eld[14] = 0;
	commit->audio_eld[15] = 0;

	commit->audio_eld_len = NV_RS_KMS_ELD_MAX_BYTES;
	commit->audio_max_freq = nv_rs_eld_max_freq_code(commit->audio_eld, copy_len);
}

static void nv_rs_crtc_atomic_flush(struct drm_crtc *crtc,
				    nv_rs_drm_atomic_state_t *state)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(crtc->dev);
	struct nv_rs_drm_crtc *nv_crtc = to_nv_crtc(crtc);
	struct drm_crtc_state *crtc_state = drm_atomic_get_new_crtc_state(state, crtc);
	struct nv_rs_kms_head_commit commit;
	unsigned long flags;
	int head_commit_rc = 0;
	int color_rc = 0;
	bool head_applied = true;
	bool had_prev_hw_fb = false;
	bool color_requested = false;
	bool color_prepared_under_head = false;
	bool color_applied_with_head = false;
	bool color_tied_to_fb = false;
	bool flip_failed = false;
	struct nv_rs_kms_color_state staged_color;
	struct drm_pending_vblank_event *settled_flip = NULL;
	struct drm_pending_vblank_event *settled_color = NULL;
	bool settle_color_cancel = false;
	int settle_color_err = 0;
	struct drm_framebuffer *settled_flip_fbs[NV_RS_CRTC_MAX_PENDING_FLIP_FBS];
	u32 settled_flip_fb_count = 0;
	bool own_color_change = crtc_state &&
				(crtc_state->color_mgmt_changed ||
				 (crtc_state->active_changed && crtc_state->active));

	if (nv_dev->kms_dev && crtc_state && crtc_state->active) {
		struct drm_plane_state *ps = crtc->primary ? crtc->primary->state : NULL;
		struct drm_plane_state *cs = crtc->cursor ? crtc->cursor->state : NULL;
		struct nv_rs_drm_connector *active_conn = NULL;
		bool conn_vrr_capable = false;
		bool want_vrr = false;
		u16 conn_vrr_min_hz = 0;
		u32 ci;

		memset(&commit, 0, sizeof(commit));
		commit.head = nv_crtc->head;
		commit.enable = 1;
		commit.tearing = crtc_state->async_flip ? 1 : 0;

		/* Resolve active connector's dpy_id, signal type, and SOR index. */
		for (ci = 0; ci < nv_dev->num_connectors; ci++) {
			struct nv_rs_drm_connector *nv_conn = &nv_dev->connectors[ci];

			if (nv_conn->base.state && nv_conn->base.state->crtc == crtc) {
				commit.dpy_id = nv_conn->info.dpy_id;
				commit.connector_type = nv_conn->info.type;
				commit.sor_index = nv_conn->info.sor_index;
				active_conn = nv_conn;
				nv_rs_fill_commit_audio_eld(nv_conn, &commit);
				break;
			}
		}

		commit.mode.pixel_clock_khz = crtc_state->adjusted_mode.clock;
		commit.mode.hdisplay = crtc_state->adjusted_mode.hdisplay;
		commit.mode.hsync_start = crtc_state->adjusted_mode.hsync_start;
		commit.mode.hsync_end = crtc_state->adjusted_mode.hsync_end;
		commit.mode.htotal = crtc_state->adjusted_mode.htotal;
		commit.mode.vdisplay = crtc_state->adjusted_mode.vdisplay;
		commit.mode.vsync_start = crtc_state->adjusted_mode.vsync_start;
		commit.mode.vsync_end = crtc_state->adjusted_mode.vsync_end;
		commit.mode.vtotal = crtc_state->adjusted_mode.vtotal;
		commit.mode.flags = crtc_state->adjusted_mode.flags;
		if (ps && ps->fb) {
			struct nv_rs_drm_fb *nv_fb = to_nv_fb(ps->fb);

			commit.fb_width = ps->fb->width;
			commit.fb_height = ps->fb->height;
			commit.src_x = ps->src_x >> 16;
			commit.src_y = ps->src_y >> 16;
			commit.src_w = ps->src_w >> 16;
			commit.src_h = ps->src_h >> 16;
			commit.fb_pitch = ps->fb->pitches[0];
			commit.fb_format = ps->fb->format ? ps->fb->format->format : 0;
			commit.fb_modifier = nv_fb->has_modifier ?
					     ps->fb->modifier : DRM_FORMAT_MOD_INVALID;
			commit.fb_offset = ps->fb->offsets[0];
			if (nv_fb->nv_gem) {
				if (nv_fb->nv_gem->kind == NV_RS_GEM_DMABUF &&
				    nv_fb->nv_gem->import_sgt &&
				    nv_fb->nv_gem->import_sgt->nents == 1 &&
				    nv_fb->nv_gem->import_sgt->sgl)
					commit.primary_dma_addr =
						sg_dma_address(nv_fb->nv_gem->import_sgt->sgl);
				else if (nv_fb->nv_gem->kms_mem) {
					commit.primary_mem = nv_fb->nv_gem->kms_mem;
					if (!nv_fb->nv_gem->kms_mem->is_vidmem &&
					    nv_fb->nv_gem->fbdev_sgt &&
					    nv_fb->nv_gem->fbdev_sgt->sgl) {
						if (nv_dev->pdev)
							dma_sync_sgtable_for_device(
								&nv_dev->pdev->dev,
								nv_fb->nv_gem->fbdev_sgt,
								DMA_TO_DEVICE);
						commit.primary_dma_addr =
							sg_dma_address(nv_fb->nv_gem->fbdev_sgt->sgl);
					}
				}
			}
		}
		/* Serialize cursor capture, VRR capability check + vrr_enabled publication,
		 * and commit_head against CursorImm moves and VRR teardown reconciliation. */
		mutex_lock(&nv_crtc->cursor_lock);
		if (active_conn) {
			unsigned long vflags;

			spin_lock_irqsave(&active_conn->vrr_lock, vflags);
			conn_vrr_capable = active_conn->vrr_capable;
			conn_vrr_min_hz = active_conn->vrr_min_hz;
			spin_unlock_irqrestore(&active_conn->vrr_lock, vflags);
		}
		want_vrr = crtc_state->vrr_enabled && conn_vrr_capable;
		commit.vrr_enabled = want_vrr ? 1 : 0;
		commit.vrr_min_hz = want_vrr ? conn_vrr_min_hz : 0;
		if (cs && cs->fb && cs->visible) {
			struct nv_rs_drm_fb *cur_fb = to_nv_fb(cs->fb);

			commit.cursor_x = cs->crtc_x;
			commit.cursor_y = cs->crtc_y;
			commit.cursor_w = cs->crtc_w;
			commit.cursor_h = cs->crtc_h;
			if (cur_fb->nv_gem && cur_fb->nv_gem->kms_mem)
				commit.cursor_mem = cur_fb->nv_gem->kms_mem;
		}
		{
			struct drm_framebuffer *new_fb = (ps && ps->fb) ? ps->fb : NULL;
			struct drm_framebuffer *old_hw_fb = NULL;
			bool commit_has_surface = (commit.primary_mem != NULL ||
						   commit.primary_dma_addr != 0ULL);
			int tries;
			bool any_submitted = false;
			bool any_scanout_applied = false;
			bool any_color_applied = false;
			bool pin_slots_full = false;
			bool win_idle = false;

			if (nv_crtc->color_mgmt_supported) {
				color_prepared_under_head = true;
				if (own_color_change) {
					nv_crtc->color_dirty = true;
					nv_crtc->color_dirty_gen++;
					/* Supersede any older pending color retry BEFORE submitting
					 * commit_head so a stale worker cannot race with this commit. */
					nv_rs_crtc_clear_pending_color_locked(nv_crtc);
					settled_color = nv_rs_crtc_take_pending_color_event_locked(crtc);
					if (settled_color) {
						settle_color_cancel = true;
						settle_color_err = -ECANCELED;
					}
				}
				if (nv_crtc->color_dirty && commit_has_surface) {
					int brc = nv_rs_crtc_build_color_req(
						nv_crtc, crtc_state, &staged_color);

					if (!nv_crtc->hw_scanout_fb ||
					    new_fb != nv_crtc->hw_scanout_fb)
						color_tied_to_fb = true;
					if (brc == 0) {
						commit.color = &staged_color;
					} else {
						pin_slots_full = true;
						head_commit_rc = brc;
						head_applied = false;
					}
				}
			}

			if (!pin_slots_full && commit_has_surface &&
			    nv_crtc->pending_flip_old_fb_count >= NV_RS_CRTC_MAX_PENDING_FLIP_FBS &&
			    (!nv_crtc->hw_scanout_fb || new_fb != nv_crtc->hw_scanout_fb)) {
				if (!nv_kms.poll_win_idle ||
				    nv_kms.poll_win_idle(nv_dev->kms_dev, nv_crtc->head) == 0) {
					settled_flip =
						nv_rs_crtc_take_pending_flip_event_locked(crtc);
					settled_flip_fb_count =
						nv_rs_crtc_take_flip_old_fbs_locked(
							nv_crtc, settled_flip_fbs);
				} else {
					/* Every deferred FB pin slot is occupied while earlier
					 * Window updates have not latched yet: refuse submission
					 * instead of dropping an earlier pinned FB. hw_scanout_fb
					 * retains the driver reference to the FB still on Window. */
					pin_slots_full = true;
					head_commit_rc = -EBUSY;
					head_applied = false;
				}
			}
			if (!pin_slots_full) {
				for (tries = 0; tries < 3; tries++) {
					commit.out_applied = 0;
					commit.out_scanout_applied = 0;
					commit.out_color_applied = 0;
					head_commit_rc = nv_kms.commit_head(nv_dev->kms_dev, &commit);
					any_submitted |= (commit.out_applied != 0);
					any_scanout_applied |= (commit.out_scanout_applied != 0);
					any_color_applied |= (commit.out_color_applied != 0);
					if (head_commit_rc != -EBUSY)
						break;
					usleep_range(1000, 2000);
				}
				head_applied = any_scanout_applied;
			}
			if (any_color_applied) {
				color_applied_with_head = true;
				nv_rs_crtc_publish_color_state(nv_crtc, &staged_color);
				nv_rs_crtc_clear_pending_color_locked(nv_crtc);
				if (!settled_color)
					settled_color =
						nv_rs_crtc_take_pending_color_event_locked(crtc);
			}
			if (head_commit_rc == 0 && head_applied &&
			    (!nv_kms.poll_win_idle ||
			     nv_kms.poll_win_idle(nv_dev->kms_dev, nv_crtc->head) == 0))
				win_idle = true;
			if (head_applied) {
				nv_crtc->vrr_enabled = want_vrr;
				nv_crtc->vrr_submitted = want_vrr;
				if (commit_has_surface) {
					nv_crtc->pending_detach_confirmed = false;
					had_prev_hw_fb = (nv_crtc->hw_scanout_fb != NULL);
					old_hw_fb = nv_rs_crtc_swap_hw_scanout_fb_locked(
						nv_crtc, new_fb, win_idle);
					if (!win_idle && nv_crtc->pending_flip_old_fb_count > 0 &&
					    !READ_ONCE(nv_rs_drm_exiting) && nv_rs_fence_wq)
						mod_delayed_work(nv_rs_fence_wq,
								 &nv_crtc->flip_latch_work,
								 msecs_to_jiffies(2));
				}
			} else if (any_submitted && want_vrr) {
				/* Core accepted a VRR enable before timing out without a Window
				 * submission; KMS retains VRR setup + hw_vrr_dirty so capability
				 * loss must still reconcile this head. */
				nv_crtc->vrr_submitted = true;
			}
			if (head_commit_rc == 0) {
				WRITE_ONCE(nv_crtc->hw_cursor_fb_id,
					   (commit.cursor_mem && cs && cs->fb) ?
					   cs->fb->base.id : 0);
				if (win_idle) {
					if (!settled_flip)
						settled_flip =
							nv_rs_crtc_take_pending_flip_event_locked(
								crtc);
					if (settled_flip_fb_count == 0)
						settled_flip_fb_count =
							nv_rs_crtc_take_flip_old_fbs_locked(
								nv_crtc, settled_flip_fbs);
				}
			} else {
				/* Force subsequent cursor moves through a full commit
				 * until hardware programming succeeds again. */
				WRITE_ONCE(nv_crtc->hw_cursor_fb_id, 0);
				pr_warn_ratelimited("nvidia_rs_drm: head %u flip commit failed (%d)\n",
						    commit.head, head_commit_rc);
			}
			mutex_unlock(&nv_crtc->cursor_lock);
			if (settled_flip) {
				spin_lock_irqsave(&crtc->dev->event_lock, flags);
				drm_crtc_send_vblank_event(crtc, settled_flip);
				spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
			}
			nv_rs_crtc_put_flip_old_fbs(settled_flip_fbs, settled_flip_fb_count);
			if (old_hw_fb)
				drm_framebuffer_put(old_hw_fb);
		}
	}

	flip_failed = (head_commit_rc != 0 &&
		       (!head_applied || (crtc_state && crtc_state->async_flip)));
	if (color_applied_with_head) {
		nv_rs_crtc_settle_color_event(crtc, settled_color, settle_color_cancel,
					      settle_color_err);
	} else if (crtc_state && crtc_state->active && nv_crtc->color_mgmt_supported) {
		struct drm_pending_vblank_event *settled = settled_color;
		bool settle_cancel = settle_color_cancel;
		int settle_err = settle_color_err;

		mutex_lock(&nv_crtc->cursor_lock);
		if (own_color_change && !color_prepared_under_head) {
			nv_crtc->color_dirty = true;
			nv_crtc->color_dirty_gen++;
			/* Supersede any older pending color retry so an earlier CTM/LUT
			 * retry worker can never overwrite this commit or clear color_dirty. */
			nv_rs_crtc_clear_pending_color_locked(nv_crtc);
			settled = nv_rs_crtc_take_pending_color_event_locked(crtc);
			if (settled) {
				settle_cancel = true;
				settle_err = -ECANCELED;
			}
		}
		color_requested = nv_crtc->color_dirty;
		if (color_requested &&
		    (head_applied || (head_commit_rc == -EBUSY && !color_tied_to_fb))) {
			color_rc = head_applied
				? nv_rs_crtc_apply_color_mgmt(nv_dev, nv_crtc, crtc_state)
				: -EBUSY;
			if (color_rc == 0) {
				nv_rs_crtc_clear_pending_color_locked(nv_crtc);
				if (!settled)
					settled = nv_rs_crtc_take_pending_color_event_locked(crtc);
				mutex_unlock(&nv_crtc->cursor_lock);
				nv_rs_crtc_settle_color_event(crtc, settled, settle_cancel,
							      settle_err);
			} else if (color_rc == -EBUSY &&
				   !READ_ONCE(nv_dev->removing) && nv_rs_fence_wq &&
				   nv_rs_crtc_build_color_req(nv_crtc, crtc_state,
							      &nv_crtc->pending_color_req) == 0) {
				/* Hold the completion event until deferred retry actually applies
				 * the requested CTM/LUT, unless this commit also carries an
				 * unresolved flip error (in which case keep the event on the
				 * flip error/latch path so color retry never masks it). */
				struct drm_pending_vblank_event *stale = settled;

				if (nv_crtc->pending_degamma_blob)
					drm_property_blob_put(nv_crtc->pending_degamma_blob);
				if (nv_crtc->pending_gamma_blob)
					drm_property_blob_put(nv_crtc->pending_gamma_blob);
				nv_crtc->pending_degamma_blob = crtc_state->degamma_lut ?
					drm_property_blob_get(crtc_state->degamma_lut) : NULL;
				nv_crtc->pending_gamma_blob = crtc_state->gamma_lut ?
					drm_property_blob_get(crtc_state->gamma_lut) : NULL;
				nv_crtc->color_retry_attempts = 0;
				nv_crtc->pending_color_gen = nv_crtc->color_dirty_gen;
				nv_crtc->pending_color_valid = true;
				if (!flip_failed && crtc_state->event) {
					spin_lock_irqsave(&crtc->dev->event_lock, flags);
					if (!stale)
						stale = nv_crtc->pending_color_event;
					nv_crtc->pending_color_event = crtc_state->event;
					crtc_state->event = NULL;
					spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
				} else if (!stale) {
					stale = nv_rs_crtc_take_pending_color_event_locked(crtc);
				}
				if (!READ_ONCE(nv_dev->removing) && nv_rs_fence_wq)
					mod_delayed_work(nv_rs_fence_wq, &nv_crtc->color_retry_work,
							 msecs_to_jiffies(2));
				mutex_unlock(&nv_crtc->cursor_lock);
				if (stale)
					nv_rs_crtc_cancel_failed_event(crtc, stale, -ECANCELED);
				if (!flip_failed)
					return;
			} else {
				nv_rs_crtc_clear_pending_color_locked(nv_crtc);
				if (!settled) {
					settled = nv_rs_crtc_take_pending_color_event_locked(crtc);
					settle_cancel = true;
					settle_err = color_rc;
				}
				mutex_unlock(&nv_crtc->cursor_lock);
				nv_rs_crtc_settle_color_event(crtc, settled, settle_cancel,
							      settle_err);
			}
		} else {
			mutex_unlock(&nv_crtc->cursor_lock);
			nv_rs_crtc_settle_color_event(crtc, settled, settle_cancel,
						      settle_err);
		}
	} else if (own_color_change) {
		struct drm_pending_vblank_event *stale_color = NULL;

		mutex_lock(&nv_crtc->cursor_lock);
		nv_crtc->color_dirty = true;
		nv_crtc->color_dirty_gen++;
		nv_rs_crtc_clear_pending_color_locked(nv_crtc);
		stale_color = nv_rs_crtc_take_pending_color_event_locked(crtc);
		mutex_unlock(&nv_crtc->cursor_lock);
		nv_rs_crtc_settle_color_event(crtc, stale_color, true, -ECANCELED);
	}

	/* If a tearing flip submitted a Window UPDATE whose idle wait timed out,
	 * hold an explicit reference to the previous primary framebuffer (not
	 * relying on DRM's 10s flip_done timeout) until Window latch or scanout
	 * stop confirms, and keep any PAGE_FLIP_EVENT notification pending too.
	 * When the same commit also requested OUT_FENCE_PTR, detach and
	 * error-signal the out-fence immediately with -ETIMEDOUT while still
	 * deferring the page-flip event until Window latches. */
	if (head_commit_rc == -ETIMEDOUT && head_applied &&
	    crtc_state && crtc_state->async_flip && nv_dev->kms_dev) {
		struct drm_plane_state *old_ps =
			crtc->primary ? drm_atomic_get_old_plane_state(state, crtc->primary) : NULL;
		struct drm_framebuffer *old_fb = (old_ps && old_ps->fb) ? old_ps->fb : NULL;
		struct drm_pending_vblank_event *ev = crtc_state->event;
		struct drm_pending_vblank_event *stale_flip = NULL;
		struct dma_fence *timeout_fence = NULL;
		bool defer_page_flip_event = false;

		if (ev) {
			spin_lock_irqsave(&crtc->dev->event_lock, flags);
			defer_page_flip_event = (ev->base.file_priv != NULL);
			if (defer_page_flip_event && ev->base.fence) {
				timeout_fence = ev->base.fence;
				ev->base.fence = NULL;
			}
			spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
			/* Signal the detached out-fence outside event_lock and before
			 * exposing ev to flip_latch_work so a compositor can never
			 * observe PAGE_FLIP_EVENT while its out-fence is still pending. */
			if (timeout_fence) {
				dma_fence_set_error(timeout_fence, -ETIMEDOUT);
				dma_fence_signal(timeout_fence);
				dma_fence_put(timeout_fence);
			}
		}
		if (defer_page_flip_event || (!had_prev_hw_fb && old_fb)) {
			mutex_lock(&nv_crtc->cursor_lock);
			if (!had_prev_hw_fb && old_fb)
				nv_rs_crtc_pin_flip_old_fb_locked(nv_crtc, old_fb);
			if (defer_page_flip_event && !READ_ONCE(nv_dev->removing) && nv_rs_fence_wq) {
				spin_lock_irqsave(&crtc->dev->event_lock, flags);
				stale_flip = nv_crtc->pending_flip_event;
				nv_crtc->pending_flip_event = ev;
				crtc_state->event = NULL;
				spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
			}
			if ((nv_crtc->pending_flip_event || nv_crtc->pending_flip_old_fb_count > 0) &&
			    !READ_ONCE(nv_rs_drm_exiting) && nv_rs_fence_wq)
				mod_delayed_work(nv_rs_fence_wq,
						 &nv_crtc->flip_latch_work,
						 msecs_to_jiffies(2));
			mutex_unlock(&nv_crtc->cursor_lock);
			if (stale_flip)
				nv_rs_crtc_cancel_failed_event(crtc, stale_flip, -ECANCELED);
		}
	}

	if (crtc_state && crtc_state->event) {
		struct drm_pending_vblank_event *ev = crtc_state->event;
		int fail_rc = 0;

		crtc_state->event = NULL;
		if (flip_failed)
			fail_rc = head_commit_rc;
		else if (color_requested && (!head_applied || color_rc != 0))
			fail_rc = color_rc != 0 ? color_rc :
				  (head_commit_rc != 0 ? head_commit_rc : -EIO);

		if (fail_rc != 0) {
			nv_rs_crtc_cancel_failed_event(crtc, ev, fail_rc);
		} else {
			spin_lock_irqsave(&crtc->dev->event_lock, flags);
			if (crtc_state->async_flip)
				drm_crtc_send_vblank_event(crtc, ev);
			else
				nv_rs_crtc_deliver_event_locked(crtc, ev);
			spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
		}
	}
}

static const struct drm_crtc_helper_funcs nv_rs_crtc_helper_funcs = {
	.atomic_check   = nv_rs_crtc_atomic_check,
	.atomic_enable  = nv_rs_crtc_atomic_enable,
	.atomic_disable = nv_rs_crtc_atomic_disable,
	.atomic_flush   = nv_rs_crtc_atomic_flush,
};

static const struct drm_crtc_funcs nv_rs_crtc_funcs = {
	.set_config             = drm_atomic_helper_set_config,
	.page_flip              = drm_atomic_helper_page_flip,
	.destroy                = drm_crtc_cleanup,
#if defined(NV_RS_HAVE_DRM_ATOMIC_CREATE_STATE)
	.atomic_create_state    = drm_atomic_helper_crtc_create_state,
#else
	.reset                  = drm_atomic_helper_crtc_reset,
#endif
	.atomic_duplicate_state = drm_atomic_helper_crtc_duplicate_state,
	.atomic_destroy_state   = drm_atomic_helper_crtc_destroy_state,
#ifdef NV_RS_HAVE_DRM_ATOMIC_HELPER_LEGACY_GAMMA_SET
	.gamma_set              = drm_atomic_helper_legacy_gamma_set,
#endif
	.enable_vblank          = nv_rs_crtc_enable_vblank,
	.disable_vblank         = nv_rs_crtc_disable_vblank,
};

/* ---- Encoders & Connectors ---- */

static const struct drm_encoder_funcs nv_rs_encoder_funcs = {
	.destroy = drm_encoder_cleanup,
};

/* Reconcile VRR capability loss through a real DRM atomic commit so any in-flight
 * nonblocking commit's input fences and hw_done/flip_done dependencies are honored
 * before atomic_flush re-evaluates conn_vrr_capable and disables VRR in KMS. */
static void nv_rs_drm_vrr_reconcile_work_fn(struct work_struct *work)
{
	struct nv_rs_drm_device *nv_dev =
		container_of(work, struct nv_rs_drm_device, vrr_reconcile_work.work);
	struct drm_device *dev = nv_dev->dev;
	struct drm_modeset_acquire_ctx ctx;
	nv_rs_drm_atomic_state_t *state;
	struct nv_rs_drm_connector *checked_conns[NV_RS_KMS_MAX_HEADS];
	u32 checked_heads = 0U;
	bool need_commit = false;
	bool need_retry = false;
	u32 hi;
	int ret = 0;

	if (!dev || !nv_dev->kms_dev || READ_ONCE(nv_dev->removing))
		return;

	drm_modeset_acquire_init(&ctx, 0);
retry_acquire:
	state = nv_rs_drm_atomic_state_alloc(dev);
	if (!state) {
		need_retry = true;
		goto out_acquire_fini;
	}
	state->acquire_ctx = &ctx;
	memset(checked_conns, 0, sizeof(checked_conns));
	checked_heads = 0U;
	need_commit = false;
	ret = 0;

	for (hi = 0; hi < nv_dev->num_heads && hi < NV_RS_KMS_MAX_HEADS &&
		     !READ_ONCE(nv_dev->removing); hi++) {
		struct nv_rs_drm_crtc *nv_crtc = &nv_dev->crtcs[hi];
		struct drm_crtc *crtc = &nv_crtc->base;
		struct drm_crtc_state *crtc_state;
		struct nv_rs_drm_connector *active_conn = NULL;
		bool conn_vrr_capable = false;
		bool vrr_active;
		unsigned long vflags;
		u32 ci;

		ret = drm_modeset_lock(&crtc->mutex, &ctx);
		if (ret)
			goto err_state;
		if (!crtc->state || !crtc->state->active)
			continue;

		ret = drm_modeset_lock(&dev->mode_config.connection_mutex, &ctx);
		if (ret)
			goto err_state;
		for (ci = 0; ci < nv_dev->num_connectors; ci++) {
			struct nv_rs_drm_connector *c = &nv_dev->connectors[ci];

			if (c->base.state && c->base.state->crtc == crtc) {
				active_conn = c;
				break;
			}
		}
		if (!active_conn)
			continue;

		mutex_lock(&nv_crtc->cursor_lock);
		spin_lock_irqsave(&active_conn->vrr_lock, vflags);
		conn_vrr_capable = active_conn->vrr_capable;
		spin_unlock_irqrestore(&active_conn->vrr_lock, vflags);
		vrr_active = nv_crtc->vrr_enabled || nv_crtc->vrr_submitted;
		mutex_unlock(&nv_crtc->cursor_lock);
		if (!vrr_active || conn_vrr_capable)
			continue;

		crtc_state = drm_atomic_get_crtc_state(state, crtc);
		if (IS_ERR(crtc_state)) {
			ret = PTR_ERR(crtc_state);
			goto err_state;
		}
		if (crtc->primary) {
			struct drm_plane_state *ps =
				drm_atomic_get_plane_state(state, crtc->primary);

			if (IS_ERR(ps)) {
				ret = PTR_ERR(ps);
				goto err_state;
			}
		}
		checked_conns[hi] = active_conn;
		checked_heads |= (1U << hi);
		need_commit = true;
	}

	if (need_commit && !READ_ONCE(nv_dev->removing)) {
		ret = drm_atomic_commit(state);
		if (ret)
			goto err_state;
	}
	nv_rs_drm_atomic_state_put(state);
	goto check_remaining;

err_state:
	nv_rs_drm_atomic_state_put(state);
	if (ret == -EDEADLK) {
		drm_modeset_backoff(&ctx);
		goto retry_acquire;
	}
	if (ret != 0)
		need_retry = true;

check_remaining:
	drm_modeset_drop_locks(&ctx);
	for (hi = 0; hi < nv_dev->num_heads && hi < NV_RS_KMS_MAX_HEADS &&
		     !READ_ONCE(nv_dev->removing); hi++) {
		struct nv_rs_drm_crtc *nv_crtc = &nv_dev->crtcs[hi];
		struct nv_rs_drm_connector *c = checked_conns[hi];
		bool conn_vrr_capable = false;
		bool vrr_active;
		unsigned long vflags;

		if ((checked_heads & (1U << hi)) == 0U || !c)
			continue;
		mutex_lock(&nv_crtc->cursor_lock);
		spin_lock_irqsave(&c->vrr_lock, vflags);
		conn_vrr_capable = c->vrr_capable;
		spin_unlock_irqrestore(&c->vrr_lock, vflags);
		vrr_active = nv_crtc->vrr_enabled || nv_crtc->vrr_submitted;
		mutex_unlock(&nv_crtc->cursor_lock);
		if (vrr_active && !conn_vrr_capable)
			need_retry = true;
	}

out_acquire_fini:
	drm_modeset_drop_locks(&ctx);
	drm_modeset_acquire_fini(&ctx);

	if (need_retry && !READ_ONCE(nv_dev->removing) && nv_rs_fence_wq &&
	    nv_dev->vrr_reconcile_retries < 20U) {
		nv_dev->vrr_reconcile_retries++;
		queue_delayed_work(nv_rs_fence_wq, &nv_dev->vrr_reconcile_work,
				   msecs_to_jiffies(10));
	} else {
		nv_dev->vrr_reconcile_retries = 0U;
	}
}

#ifdef NV_RS_HAVE_DRM_EDID_READ_CUSTOM
struct nv_rs_edid_ctx {
	const u8 *buf;
	u32 len;
};

static int nv_rs_edid_read_block(void *context, u8 *buf, unsigned int block, size_t len)
{
	struct nv_rs_edid_ctx *ctx = context;
	size_t off = (size_t)block * 128;

	if (off + len > ctx->len)
		return -ENODATA;
	memcpy(buf, ctx->buf + off, len);
	return 0;
}
#endif

static bool nv_rs_conn_hw_supports_vrr(struct nv_rs_drm_device *nv_dev,
				       const struct nv_rs_drm_connector *nv_conn)
{
	u32 head, mask;

	if (!nv_dev || !nv_dev->kms_dev || !nv_kms.get_head_features)
		return false;
	/* possible_crtcs is indexed by DRM CRTC order (boot head first), not by
	 * hardware head; test the head mask the encoder was built from. */
	mask = nv_conn->info.possible_heads ? nv_conn->info.possible_heads
					    : ((1U << nv_dev->num_heads) - 1U);
	for (head = 0; head < nv_dev->num_heads; head++) {
		if ((mask & (1U << head)) != 0U &&
		    (nv_kms.get_head_features(nv_dev->kms_dev, head) &
		     NV_RS_KMS_HEAD_FEAT_VRR) != 0U)
			return true;
	}
	return false;
}

static bool nv_rs_edid_base_block_ok(const u8 *edid)
{
	static const u8 hdr[8] = { 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00 };
	u32 i, sum = 0;

	if (memcmp(edid, hdr, sizeof(hdr)) != 0)
		return false;
	for (i = 0; i < 128; i++)
		sum += edid[i];
	return (sum & 0xffU) == 0U;
}

static void nv_rs_conn_update_vrr_capable(struct nv_rs_drm_connector *nv_conn,
					  const u8 *edid_buf, u32 edid_len)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(nv_conn->base.dev);
	unsigned long vflags;
	u16 min_hz = 0, max_hz = 0;
	bool edid_ok = edid_buf && edid_len >= 128 && nv_rs_edid_base_block_ok(edid_buf);
	bool capable = false;
	bool was_capable;

	if (edid_ok) {
		if (nv_conn->edid_identity_valid &&
		    memcmp(nv_conn->edid_identity, edid_buf + 8,
			   sizeof(nv_conn->edid_identity)) != 0) {
			/* Sink was replaced without an intervening disconnect: if the
			 * latest DPCD read was unknown, drop any inherited capability. */
			if (nv_conn->dp_msa_last_read_unknown)
				nv_conn->info.dp_msa_timing_par_ignored =
					NV_RS_KMS_DP_MSA_UNKNOWN;
		}
		memcpy(nv_conn->edid_identity, edid_buf + 8,
		       sizeof(nv_conn->edid_identity));
		nv_conn->edid_identity_valid = true;
	}
	/* Keep edid_identity_valid across transient EDID read failures or corrupt
	 * base blocks while still connected so a silent swap to sink B with UNKNOWN
	 * AUX still trips the identity mismatch check above; disconnect/type-change
	 * resets it in detect. */
	if (edid_ok && nv_rs_conn_hw_supports_vrr(nv_dev, nv_conn))
		capable = nv_rs_drm_parse_edid_vrr(
			nv_conn->info.type, edid_buf, edid_len,
			nv_conn->info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_TRUE ? 1U : 0U,
			&min_hz, &max_hz) != 0;
	spin_lock_irqsave(&nv_conn->vrr_lock, vflags);
	was_capable = nv_conn->vrr_capable;
	nv_conn->vrr_capable = capable;
	nv_conn->vrr_min_hz = capable ? min_hz : 0;
	nv_conn->vrr_max_hz = capable ? max_hz : 0;
	spin_unlock_irqrestore(&nv_conn->vrr_lock, vflags);
#if defined(NV_RS_HAVE_DRM_VRR_CAPABLE_PROP) || !defined(NV_RS_KBUILD_PROBED)
	if (nv_conn->vrr_prop_attached)
		drm_connector_set_vrr_capable_property(&nv_conn->base, capable);
#endif
	if (was_capable && !capable && !READ_ONCE(nv_dev->removing) && nv_rs_fence_wq) {
		WRITE_ONCE(nv_dev->vrr_reconcile_retries, 0U);
		mod_delayed_work(nv_rs_fence_wq, &nv_dev->vrr_reconcile_work, 0);
	}
}

static int nv_rs_conn_get_modes(struct drm_connector *connector)
{
	struct nv_rs_drm_connector *nv_conn = to_nv_conn(connector);
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(connector->dev);
	u8 *edid_buf;
	u32 edid_len = 0;
	int count = 0;

	edid_buf = kzalloc(NV_RS_KMS_EDID_MAX_BYTES, GFP_KERNEL);
	if (edid_buf && nv_dev->kms_dev &&
	    nv_kms.get_edid(nv_dev->kms_dev, nv_conn->info.dpy_id,
			    edid_buf, NV_RS_KMS_EDID_MAX_BYTES, &edid_len) == 0 &&
	    edid_len >= 128) {
#ifdef NV_RS_HAVE_DRM_EDID_READ_CUSTOM
		struct nv_rs_edid_ctx ctx = { .buf = edid_buf, .len = edid_len };
		const struct drm_edid *drm_edid =
			drm_edid_read_custom(connector, nv_rs_edid_read_block, &ctx);

		drm_edid_connector_update(connector, drm_edid);
		if (drm_edid) {
			count = drm_edid_connector_add_modes(connector);
			drm_edid_free(drm_edid);
		}
#ifndef NV_RS_HAVE_DRM_DISPLAY_INFO_HAS_AUDIO
		nv_conn->edid_has_audio = drm_edid &&
			edid_len >= (1U + (u32)edid_buf[0x7e]) * 128U &&
			drm_detect_monitor_audio((const struct edid *)edid_buf);
#endif
#else
		drm_connector_update_edid_property(connector, (const struct edid *)edid_buf);
		count = drm_add_edid_modes(connector, (struct edid *)edid_buf);
#ifndef NV_RS_HAVE_DRM_DISPLAY_INFO_HAS_AUDIO
		nv_conn->edid_has_audio =
			edid_len >= (1U + (u32)edid_buf[0x7e]) * 128U &&
			drm_detect_monitor_audio((const struct edid *)edid_buf);
#endif
#endif
		nv_rs_conn_update_vrr_capable(nv_conn, edid_buf, edid_len);
	} else {
		/* A connected output may have lost its EDID since the previous probe. */
		nv_rs_conn_update_vrr_capable(nv_conn, NULL, 0);
#ifdef NV_RS_HAVE_DRM_EDID_READ_CUSTOM
		drm_edid_connector_update(connector, NULL);
#else
		drm_connector_update_edid_property(connector, NULL);
#endif
#ifndef NV_RS_HAVE_DRM_DISPLAY_INFO_HAS_AUDIO
		nv_conn->edid_has_audio = false;
#endif
	}
	kfree(edid_buf);

	if (count == 0) {
		count = drm_add_modes_noedid(connector, 1920, 1080);
		drm_set_preferred_mode(connector, 1920, 1080);
	}
	return count;
}

static enum drm_connector_status nv_rs_conn_detect(struct drm_connector *connector,
						   bool force)
{
	struct nv_rs_drm_connector *nv_conn = to_nv_conn(connector);
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(connector->dev);

	if (force && nv_dev->kms_dev) {
		struct nv_rs_kms_connector_info *conns;
		u32 count = 0, i;

		conns = kcalloc(NV_RS_KMS_MAX_CONNECTORS, sizeof(*conns), GFP_KERNEL);
		if (conns) {
			if (nv_kms.query_connectors(nv_dev->kms_dev, conns,
						    NV_RS_KMS_MAX_CONNECTORS, &count) == 0) {
				for (i = 0; i < count; i++) {
					if (conns[i].dpy_id == nv_conn->info.dpy_id) {
						bool was_connected = nv_conn->info.connected != 0;
						bool type_changed = nv_conn->info.type != conns[i].type;

						nv_conn->info.connected = conns[i].connected;
						nv_conn->info.sor_index = conns[i].sor_index;
						nv_conn->info.type = conns[i].type;
						if (!conns[i].connected) {
							nv_conn->info.dp_msa_timing_par_ignored =
								NV_RS_KMS_DP_MSA_FALSE;
							nv_conn->dp_msa_last_read_unknown = false;
							nv_conn->edid_identity_valid = false;
						} else if (conns[i].dp_msa_timing_par_ignored !=
							   NV_RS_KMS_DP_MSA_UNKNOWN) {
							nv_conn->info.dp_msa_timing_par_ignored =
								conns[i].dp_msa_timing_par_ignored;
							nv_conn->dp_msa_last_read_unknown = false;
						} else if (!was_connected || type_changed) {
							/* Newly connected or changed connector type
							 * with unread DPCD: do not inherit old state. */
							nv_conn->info.dp_msa_timing_par_ignored =
								NV_RS_KMS_DP_MSA_UNKNOWN;
							nv_conn->dp_msa_last_read_unknown = true;
							nv_conn->edid_identity_valid = false;
						} else {
							/* Transient DPCD read failure on the same
							 * connected sink: keep last confirmed value
							 * unless EDID identity changes on get_modes. */
							nv_conn->dp_msa_last_read_unknown = true;
						}
						break;
					}
				}
				/* A full snapshot may have more displays than fit in conns. */
				if (i == count && count < NV_RS_KMS_MAX_CONNECTORS) {
					nv_conn->info.connected = 0;
					nv_conn->info.dp_msa_timing_par_ignored =
						NV_RS_KMS_DP_MSA_FALSE;
					nv_conn->dp_msa_last_read_unknown = false;
					nv_conn->edid_identity_valid = false;
				}
			}
			kfree(conns);
		}
	}
	if (!nv_conn->info.connected) {
		nv_conn->info.dp_msa_timing_par_ignored = NV_RS_KMS_DP_MSA_FALSE;
		nv_conn->dp_msa_last_read_unknown = false;
		nv_conn->edid_identity_valid = false;
		nv_rs_conn_update_vrr_capable(nv_conn, NULL, 0);
		return connector_status_disconnected;
	}
	return connector_status_connected;
}

#ifdef NV_RS_HAVE_DRM_CONN_MODE_VALID_CONST
typedef const struct drm_display_mode nv_rs_drm_mode_valid_t;
#elif !defined(NV_RS_KBUILD_PROBED)
#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 15, 0)
typedef const struct drm_display_mode nv_rs_drm_mode_valid_t;
#else
typedef struct drm_display_mode nv_rs_drm_mode_valid_t;
#endif
#else
typedef struct drm_display_mode nv_rs_drm_mode_valid_t;
#endif

static enum drm_mode_status nv_rs_conn_mode_valid(
	struct drm_connector *connector,
	nv_rs_drm_mode_valid_t *mode)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(connector->dev);
	struct nv_rs_drm_connector *nv_conn = to_nv_conn(connector);

	if (!mode || mode->clock <= 0)
		return MODE_CLOCK_LOW;
	if (nv_rs_drm_pclk_exceeds_31bit_limit(nv_dev, mode->clock))
		return MODE_CLOCK_HIGH;
	if (nv_dev->kms_dev && nv_kms.validate_mode) {
		struct nv_rs_kms_mode_timings tm;

		nv_rs_drm_mode_to_kms_timings(mode, &tm);
		if (nv_kms.validate_mode(nv_dev->kms_dev, nv_conn->info.dpy_id,
					 nv_conn->info.type, nv_conn->info.sor_index,
					 &tm, 0U) != 0)
			return MODE_CLOCK_HIGH;
	}
	return MODE_OK;
}

static const struct drm_connector_helper_funcs nv_rs_conn_helper_funcs = {
	.get_modes  = nv_rs_conn_get_modes,
	.mode_valid = nv_rs_conn_mode_valid,
};

static const struct drm_connector_funcs nv_rs_conn_funcs = {
	.detect                 = nv_rs_conn_detect,
	.fill_modes             = drm_helper_probe_single_connector_modes,
	.destroy                = drm_connector_cleanup,
	.reset                  = drm_atomic_helper_connector_reset,
	.atomic_duplicate_state = drm_atomic_helper_connector_duplicate_state,
	.atomic_destroy_state   = drm_atomic_helper_connector_destroy_state,
};

static int nv_rs_drm_connector_type(u32 kms_type)
{
	switch (kms_type) {
	case NV_RS_KMS_CONN_DP:
		return DRM_MODE_CONNECTOR_DisplayPort;
	case NV_RS_KMS_CONN_HDMI:
		return DRM_MODE_CONNECTOR_HDMIA;
	case NV_RS_KMS_CONN_EDP:
		return DRM_MODE_CONNECTOR_eDP;
	case NV_RS_KMS_CONN_DVI:
		return DRM_MODE_CONNECTOR_DVID;
	case NV_RS_KMS_CONN_VGA:
		return DRM_MODE_CONNECTOR_VGA;
	default:
		return DRM_MODE_CONNECTOR_DisplayPort;
	}
}

/* Wait on flip_done rather than vblanks so async tearing flips retire old
 * framebuffers as soon as the immediate flip event fires, while synchronous
 * flips still wait for their armed vblank event. Keep enables before planes
 * (matching drm_atomic_helper_commit_tail_rpm) so vblank_on runs before flush. */
static void nv_rs_atomic_commit_tail(nv_rs_drm_atomic_state_t *old_state)
{
	struct drm_device *dev = old_state->dev;

	drm_atomic_helper_commit_modeset_disables(dev, old_state);
	drm_atomic_helper_commit_modeset_enables(dev, old_state);
	drm_atomic_helper_commit_planes(dev, old_state,
					DRM_PLANE_COMMIT_ACTIVE_ONLY);
	drm_atomic_helper_fake_vblank(old_state);
	drm_atomic_helper_commit_hw_done(old_state);
	drm_atomic_helper_wait_for_flip_done(dev, old_state);
	drm_atomic_helper_cleanup_planes(dev, old_state);
}

static const struct drm_mode_config_helper_funcs nv_rs_mode_config_helper_funcs = {
	.atomic_commit_tail = nv_rs_atomic_commit_tail,
};

static int nv_rs_setup_kms_objects(struct nv_rs_drm_device *nv_dev)
{
	struct drm_device *dev = nv_dev->dev;
	struct nv_rs_kms_connector_info *conns;
	u32 i, conn_count = 0, order, boot, dpy, sides;
	int ret;

	drm_mode_config_init(dev);
	nv_dev->mode_config_inited = true;
	dev->mode_config.min_width = 1;
	dev->mode_config.min_height = 1;
	dev->mode_config.max_width = 16384;
	dev->mode_config.max_height = 16384;
	dev->mode_config.cursor_width = 256;
	dev->mode_config.cursor_height = 256;
	dev->mode_config.preferred_depth = 24;
	dev->mode_config.async_page_flip = true;
#if LINUX_VERSION_CODE < KERNEL_VERSION(5, 18, 0)
	dev->mode_config.allow_fb_modifiers = true;
#endif
	dev->mode_config.funcs = &nv_rs_mode_config_funcs;
	dev->mode_config.helper_private = &nv_rs_mode_config_helper_funcs;

	nv_rs_fill_modifiers(nv_dev);

	nv_dev->num_heads = nv_dev->caps.max_heads;
	if (nv_dev->num_heads == 0 || nv_dev->num_heads > NV_RS_KMS_MAX_HEADS)
		nv_dev->num_heads = 1;

	/* The atomic helpers flush CRTCs in DRM index order. Register the
	 * firmware head first, keeping the hardware arrays indexed by head. */
	nv_rs_kms_boot_route(nv_dev->kms_dev, &boot, &dpy, &sides);
	if (boot >= nv_dev->num_heads)
		boot = 0;
	for (order = 0; order < nv_dev->num_heads; order++) {
		u32 crtc_mask = BIT(order);

		i = !order ? boot : (order <= boot ? order - 1U : order);

		ret = drm_universal_plane_init(dev, &nv_dev->primary_planes[i],
					       crtc_mask, &nv_rs_plane_funcs,
					       nv_rs_primary_formats,
					       ARRAY_SIZE(nv_rs_primary_formats),
					       nv_dev->modifiers,
					       DRM_PLANE_TYPE_PRIMARY, NULL);
		if (ret)
			goto err_cleanup;
		drm_plane_helper_add(&nv_dev->primary_planes[i],
				     &nv_rs_plane_helper_funcs);
#ifdef DRM_MODE_BLEND_PREMULTI
		drm_plane_create_blend_mode_property(&nv_dev->primary_planes[i],
						     BIT(DRM_MODE_BLEND_PREMULTI));
#endif

		ret = drm_universal_plane_init(dev, &nv_dev->cursor_planes[i],
					       crtc_mask, &nv_rs_plane_funcs,
					       nv_rs_cursor_formats,
					       ARRAY_SIZE(nv_rs_cursor_formats),
					       NULL, DRM_PLANE_TYPE_CURSOR, NULL);
		if (ret)
			goto err_cleanup;
		drm_plane_helper_add(&nv_dev->cursor_planes[i],
				     &nv_rs_cursor_plane_helper_funcs);
#ifdef DRM_MODE_BLEND_PREMULTI
		drm_plane_create_blend_mode_property(&nv_dev->cursor_planes[i],
						     BIT(DRM_MODE_BLEND_PREMULTI));
#endif

		nv_dev->crtcs[i].head = i;
		mutex_init(&nv_dev->crtcs[i].cursor_lock);
		INIT_DELAYED_WORK(&nv_dev->crtcs[i].color_retry_work,
				  nv_rs_crtc_color_retry_work_fn);
		INIT_DELAYED_WORK(&nv_dev->crtcs[i].flip_latch_work,
				  nv_rs_crtc_flip_latch_work_fn);
		ret = drm_crtc_init_with_planes(dev, &nv_dev->crtcs[i].base,
						&nv_dev->primary_planes[i],
						&nv_dev->cursor_planes[i],
						&nv_rs_crtc_funcs, NULL);
		if (ret)
			goto err_cleanup;
		drm_crtc_helper_add(&nv_dev->crtcs[i].base, &nv_rs_crtc_helper_funcs);
	}

	ret = drm_vblank_init(dev, nv_dev->num_heads);
	if (ret)
		goto err_cleanup;

	conns = kcalloc(NV_RS_KMS_MAX_CONNECTORS, sizeof(*conns), GFP_KERNEL);
	if (!conns) {
		ret = -ENOMEM;
		goto err_cleanup;
	}
	if (nv_dev->kms_dev) {
		u32 attempt;

		ret = -EIO;
		for (attempt = 0; attempt < 3; attempt++) {
			ret = nv_kms.query_connectors(nv_dev->kms_dev, conns,
						      NV_RS_KMS_MAX_CONNECTORS, &conn_count);
			if (ret == 0)
				break;
			usleep_range(5000, 10000);
		}
		if (ret) {
			kfree(conns);
			goto err_cleanup;
		}
	}
	if (conn_count > NV_RS_KMS_MAX_CONNECTORS)
		conn_count = NV_RS_KMS_MAX_CONNECTORS;

	/* Gate CRTC color management AFTER query_connectors() populates
	 * has_physical_connectors and BEFORE drm_dev_register() exposes properties. */
	for (i = 0; i < nv_dev->num_heads; i++) {
		if (nv_dev->kms_dev && nv_kms.set_lut && nv_kms.get_head_features &&
		    (nv_kms.get_head_features(nv_dev->kms_dev, i) &
		     NV_RS_KMS_HEAD_FEAT_COLOR_MGMT) != 0U) {
			nv_dev->crtcs[i].color_mgmt_supported = true;
			drm_crtc_enable_color_mgmt(&nv_dev->crtcs[i].base,
						   NV_RS_KMS_LUT_MAX_ENTRIES,
						   true,
						   NV_RS_KMS_LUT_MAX_ENTRIES);
			if (drm_mode_crtc_set_gamma_size(&nv_dev->crtcs[i].base,
							 NV_RS_KMS_LUT_MAX_ENTRIES) != 0) {
				pr_warn("nvidia_rs_drm: failed to set legacy gamma size for head %u\n", i);
			} else {
				struct drm_crtc *crtc = &nv_dev->crtcs[i].base;
				u16 *r = crtc->gamma_store;

				/* drm_mode_crtc_set_gamma_size() initializes entries as (i << 8)
				 * which wraps at entry 256 for 1024-entry tables; populate a full
				 * 16-bit identity ramp so GETGAMMA returns a valid curve. */
				if (r && crtc->gamma_size > 1U) {
					u16 *g = r + crtc->gamma_size;
					u16 *b = g + crtc->gamma_size;
					u32 j;

					for (j = 0; j < crtc->gamma_size; j++) {
						u16 v = (u16)((j * 65535U +
							       (crtc->gamma_size - 1U) / 2U) /
							      (crtc->gamma_size - 1U));

						r[j] = v;
						g[j] = v;
						b[j] = v;
					}
				}
			}
		}
	}

	for (i = 0; i < conn_count; i++) {
		struct nv_rs_drm_connector *nv_conn = &nv_dev->connectors[i];
		int enc_type = (conns[i].type == NV_RS_KMS_CONN_VGA)
				       ? DRM_MODE_ENCODER_DAC
				       : DRM_MODE_ENCODER_TMDS;

		nv_conn->info = conns[i];
		nv_conn->dp_msa_last_read_unknown =
			(conns[i].dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_UNKNOWN);
		spin_lock_init(&nv_conn->vrr_lock);
		nv_conn->encoder.possible_crtcs = 0;
		for (order = 0; order < nv_dev->num_heads; order++)
			if (!conns[i].possible_heads || (conns[i].possible_heads & BIT(order)))
				nv_conn->encoder.possible_crtcs |=
					drm_crtc_mask(&nv_dev->crtcs[order].base);
		ret = drm_encoder_init(dev, &nv_conn->encoder,
				       &nv_rs_encoder_funcs, enc_type, NULL);
		if (ret) {
			kfree(conns);
			goto err_cleanup;
		}

		ret = drm_connector_init(dev, &nv_conn->base, &nv_rs_conn_funcs,
					 nv_rs_drm_connector_type(conns[i].type));
		if (ret) {
			kfree(conns);
			goto err_cleanup;
		}
		drm_connector_helper_add(&nv_conn->base, &nv_rs_conn_helper_funcs);
		nv_conn->base.polled = DRM_CONNECTOR_POLL_HPD;
		nv_conn->base.status = conns[i].connected
					       ? connector_status_connected
					       : connector_status_disconnected;
		drm_connector_attach_encoder(&nv_conn->base, &nv_conn->encoder);
#if defined(NV_RS_HAVE_DRM_VRR_CAPABLE_PROP) || !defined(NV_RS_KBUILD_PROBED)
		if (nv_rs_conn_hw_supports_vrr(nv_dev, nv_conn)) {
			ret = drm_connector_attach_vrr_capable_property(&nv_conn->base);
			if (ret) {
				kfree(conns);
				goto err_cleanup;
			}
			nv_conn->vrr_prop_attached = true;
		}
#endif
	}
	nv_dev->num_connectors = conn_count;
	kfree(conns);

	INIT_DELAYED_WORK(&nv_dev->vrr_reconcile_work, nv_rs_drm_vrr_reconcile_work_fn);
	drm_mode_config_reset(dev);
	/* drm_mode_config_reset() drops a failed state allocation (.reset and, from 7.4, .atomic_create_state), and
	 * an object without state oopses at its first atomic check (a connector's at its first duplicate). Stock
	 * nvidia-drm allocates the initial plane and CRTC state when it creates them and fails the init on -ENOMEM
	 * (nvidia-drm-crtc.c); fail it here instead, for the connectors too, before they are probed. */
	{
		struct drm_plane *plane;
		struct drm_crtc *crtc;

		for (i = 0; i < nv_dev->num_connectors; i++) {
			if (!nv_dev->connectors[i].base.state) {
				ret = -ENOMEM;
				goto err_cleanup;
			}
		}

		drm_for_each_plane(plane, dev) {
			if (!plane->state) {
				ret = -ENOMEM;
				goto err_cleanup;
			}
		}
		drm_for_each_crtc(crtc, dev) {
			if (!crtc->state) {
				ret = -ENOMEM;
				goto err_cleanup;
			}
		}
	}
	mutex_lock(&dev->mode_config.mutex);
	for (i = 0; i < nv_dev->num_connectors; i++) {
		(void)drm_helper_probe_single_connector_modes(
			&nv_dev->connectors[i].base,
			dev->mode_config.max_width,
			dev->mode_config.max_height);
	}
	mutex_unlock(&dev->mode_config.mutex);
	drm_kms_helper_poll_init(dev);
	return 0;

err_cleanup:
	drm_mode_config_cleanup(dev);
	nv_dev->mode_config_inited = false;
	return ret;
}

/* =========================================================================
 * DRM File Open/Close & Driver Struct
 * ========================================================================= */

static int nv_rs_drm_open(struct drm_device *dev, struct drm_file *file_priv)
{
	struct nv_rs_drm_file_priv *fp;

	(void)dev;
	fp = kzalloc(sizeof(*fp), GFP_KERNEL);
	if (!fp)
		return -ENOMEM;
	fp->unique_id = (u64)atomic64_inc_return(&nv_rs_drm_file_id_gen);
	file_priv->driver_priv = fp;
	return 0;
}

static void nv_rs_drm_postclose(struct drm_device *dev, struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);
	u64 issuer_id = nv_rs_drm_issuer_id(file_priv);

	if (nv_dev) {
		mutex_lock(&nv_dev->master_lock);
		if (nv_dev->active_master_file == file_priv) {
			nv_dev->active_master_file = NULL;
			nv_dev->active_master_filp = NULL;
			nv_rs_drm_clear_master_locked(nv_dev);
		}
		mutex_unlock(&nv_dev->master_lock);
	}
	if (issuer_id && nv_kms.release_issuer_permissions)
		nv_kms.release_issuer_permissions(issuer_id);
	kfree(file_priv->driver_priv);
	file_priv->driver_priv = NULL;
}

static void nv_rs_drm_cancel_async_work(struct nv_rs_drm_device *nv_dev)
{
	u32 i;

	if (!nv_dev || !nv_dev->mode_config_inited)
		return;
	WRITE_ONCE(nv_dev->removing, true);
	cancel_delayed_work_sync(&nv_dev->vrr_reconcile_work);
	for (i = 0; i < nv_dev->num_heads; i++) {
		struct nv_rs_drm_crtc *nv_crtc = &nv_dev->crtcs[i];
		struct drm_pending_vblank_event *pending_color = NULL;
		struct drm_pending_vblank_event *pending_flip = NULL;
		struct drm_framebuffer *pending_flip_fbs[NV_RS_CRTC_MAX_PENDING_FLIP_FBS];
		struct drm_framebuffer *hw_fb = NULL;
		u32 pending_flip_fb_count = 0;
		bool self_flip_work = (current_work() == &nv_crtc->flip_latch_work.work);

		cancel_delayed_work_sync(&nv_crtc->color_retry_work);
		if (!self_flip_work)
			cancel_delayed_work_sync(&nv_crtc->flip_latch_work);
		mutex_lock(&nv_crtc->cursor_lock);
		nv_rs_crtc_clear_pending_color_locked(nv_crtc);
		pending_color = nv_rs_crtc_take_pending_color_event_locked(&nv_crtc->base);
		pending_flip = nv_rs_crtc_take_pending_flip_event_locked(&nv_crtc->base);
		if (nv_crtc->pending_flip_old_fb_count > 0 || nv_crtc->hw_scanout_fb) {
			if (!nv_dev->kms_dev) {
				pending_flip_fb_count =
					nv_rs_crtc_take_flip_old_fbs_locked(
						nv_crtc, pending_flip_fbs);
				hw_fb = nv_crtc->hw_scanout_fb;
				nv_crtc->hw_scanout_fb = NULL;
			} else {
				int idle_rc = nv_kms.poll_win_idle ?
					nv_kms.poll_win_idle(nv_dev->kms_dev, nv_crtc->head) : 0;

				if (idle_rc != -EAGAIN) {
					pending_flip_fb_count =
						nv_rs_crtc_take_flip_old_fbs_locked(
							nv_crtc, pending_flip_fbs);
					hw_fb = nv_rs_crtc_try_release_hw_scanout_fb_locked(
						nv_dev, nv_crtc, idle_rc);
				}
				if ((nv_crtc->pending_flip_old_fb_count > 0 ||
				     nv_crtc->hw_scanout_fb) &&
				    !READ_ONCE(nv_rs_drm_exiting) && nv_rs_fence_wq) {
					queue_delayed_work(nv_rs_fence_wq,
							   &nv_crtc->flip_latch_work,
							   msecs_to_jiffies(2));
				}
			}
		}
		mutex_unlock(&nv_crtc->cursor_lock);
		nv_rs_crtc_settle_color_event(&nv_crtc->base, pending_color, true, -ENODEV);
		if (pending_flip)
			nv_rs_crtc_cancel_failed_event(&nv_crtc->base, pending_flip, -ENODEV);
		nv_rs_crtc_put_flip_old_fbs(pending_flip_fbs, pending_flip_fb_count);
		if (hw_fb)
			drm_framebuffer_put(hw_fb);
	}
}

static void nv_rs_drm_master_set(struct drm_device *dev,
				 struct drm_file *file_priv,
				 bool from_open)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);

	if (!nv_dev)
		return;
	mutex_lock(&nv_dev->master_lock);
	if (nv_dev->active_master_file != file_priv) {
		nv_dev->active_master_file = file_priv;
		/* During initial open (from_open=true), drm_open_helper() has not yet
		 * assigned file_priv->filp; defer capture until the first post-open
		 * commit under master_lock. */
		nv_dev->active_master_filp =
			(!from_open && file_priv) ? READ_ONCE(file_priv->filp) : NULL;
		nv_rs_drm_clear_master_locked(nv_dev);
	} else if (!from_open && file_priv && !nv_dev->active_master_filp) {
		nv_dev->active_master_filp = READ_ONCE(file_priv->filp);
	}
	mutex_unlock(&nv_dev->master_lock);
}

static void nv_rs_drm_master_drop(struct drm_device *dev,
				  struct drm_file *file_priv)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);

	if (!nv_dev)
		return;
	mutex_lock(&nv_dev->master_lock);
	if (nv_dev->active_master_file == file_priv ||
	    nv_dev->active_master_file == NULL) {
		nv_dev->active_master_file = NULL;
		nv_dev->active_master_filp = NULL;
		nv_rs_drm_clear_master_locked(nv_dev);
	}
	mutex_unlock(&nv_dev->master_lock);
}

static void nv_rs_drm_release(struct drm_device *dev)
{
	struct nv_rs_drm_device *nv_dev = to_nv_drm_dev(dev);

	if (!nv_dev)
		return;
	nv_rs_drm_cancel_async_work(nv_dev);
	nv_rs_drm_clear_master(nv_dev);
	dev->dev_private = NULL;
	if (nv_dev->mode_config_inited) {
		drm_kms_helper_poll_fini(dev);
		drm_mode_config_cleanup(dev);
		nv_dev->mode_config_inited = false;
	}
	if (nv_dev->plat_dev)
		platform_device_unregister(nv_dev->plat_dev);
	if (nv_dev->pdev)
		pci_dev_put(nv_dev->pdev);
	if (nv_dev->kms_dev)
		nv_kms.close_device(nv_dev->kms_dev);
	kfree(nv_dev);
}

DEFINE_DRM_GEM_FOPS(nv_rs_drm_fops);

static struct drm_driver nv_rs_drm_driver = {
	.driver_features           = DRIVER_GEM | DRIVER_RENDER |
				     DRIVER_SYNCOBJ | DRIVER_SYNCOBJ_TIMELINE,
	.open                      = nv_rs_drm_open,
	.postclose                 = nv_rs_drm_postclose,
	.master_set                = nv_rs_drm_master_set,
	.master_drop               = nv_rs_drm_master_drop,
	.release                   = nv_rs_drm_release,
	.fops                      = &nv_rs_drm_fops,
	.ioctls                    = nv_rs_drm_ioctls,
	.num_ioctls                = ARRAY_SIZE(nv_rs_drm_ioctls),
	.prime_handle_to_fd        = drm_gem_prime_handle_to_fd,
	.prime_fd_to_handle        = drm_gem_prime_fd_to_handle,
	.gem_prime_import_sg_table = nv_rs_gem_prime_import_sg_table,
	.dumb_create               = nv_rs_dumb_create,
	.name                      = "nvidia-drm",
	.desc                      = "nvdriver clean-room Rust standalone DRM/KMS/GEM/Syncobj driver",
#if defined(NV_RS_HAVE_DRM_DRIVER_DATE) || (!defined(NV_RS_KBUILD_PROBED) && LINUX_VERSION_CODE < KERNEL_VERSION(6, 14, 0))
	.date                      = "20261201",
#endif
	.major                     = 1,
	.minor                     = 0,
	.patchlevel                = 0,
#if defined(DRM_FBDEV_TTM_DRIVER_OPS)
	DRM_FBDEV_TTM_DRIVER_OPS,
#endif
};

/* =========================================================================
 * Multi-GPU Registration, Boot Aperture Handoff & KMS Callbacks
 * ========================================================================= */

static void nv_rs_drm_remove_conflicting_fb(struct pci_dev *pdev)
{
	if (!pdev)
		return;
#ifdef NV_RS_HAVE_LINUX_APERTURE_H
	aperture_remove_conflicting_pci_devices(pdev, nv_rs_drm_driver.name);
#elif defined(NV_RS_HAVE_DRM_APERTURE_H)
	drm_aperture_remove_conflicting_pci_framebuffers(pdev, &nv_rs_drm_driver);
#endif
}

static void nv_rs_drm_setup_fbdev(struct drm_device *dev)
{
	if (!modeset || !fbdev)
		return;
#if defined(NV_RS_HAVE_DRM_CLIENTS_CLIENT_SETUP_H) || defined(NV_RS_HAVE_DRM_CLIENT_SETUP_H)
	drm_client_setup(dev, NULL);
#elif defined(NV_RS_HAVE_DRM_FBDEV_TTM_H)
	drm_fbdev_ttm_setup(dev, 32);
#elif defined(NV_RS_HAVE_DRM_FBDEV_GENERIC_H)
	drm_fbdev_generic_setup(dev, 32);
#endif
}

static void nv_rs_drm_unplug_locked(struct nv_rs_drm_device *found,
				    struct drm_device *dev)
{
	/* Keep nv_dev on nv_rs_drm_devices while unplug/shutdown run so
	 * nv_rs_drm_cb_vblank() keeps delivering vblanks to teardown commits. */
	if (dev) {
		drm_dev_unplug(dev);
		if (modeset)
			drm_atomic_helper_shutdown(dev);
		nv_rs_drm_cancel_async_work(found);
	}

	mutex_lock(&nv_rs_drm_list_lock);
	list_del_init(&found->link);
	mutex_unlock(&nv_rs_drm_list_lock);
}

static void nv_rs_drm_destroy_device(struct nv_rs_drm_device *nv_dev);

static int nv_rs_drm_register_gpu(u32 gpu_id, struct pci_dev *fallback_pdev)
{
	struct nv_rs_drm_device *nv_dev, *placeholder = NULL;
	struct drm_device *placeholder_dev = NULL;
	struct device *parent_dev = NULL;
	int ret;

	mutex_lock(&nv_rs_drm_reg_lock);
	if (nv_rs_drm_exiting) {
		mutex_unlock(&nv_rs_drm_reg_lock);
		return -ENODEV;
	}

	mutex_lock(&nv_rs_drm_list_lock);
	list_for_each_entry(nv_dev, &nv_rs_drm_devices, link) {
		if (nv_dev->gpu_id == gpu_id) {
			/* If nvidia_rs binds a real GPU after nvidia_rs_drm created a
			 * placeholder for it, unplug the placeholder and register the
			 * live display device in its place (#1674). */
			if (!fallback_pdev && nv_dev->is_placeholder && !nv_dev->removing) {
				nv_dev->removing = true;
				placeholder = nv_dev;
				if (nv_dev->dev) {
					drm_dev_get(nv_dev->dev);
					placeholder_dev = nv_dev->dev;
				}
				break;
			}
			mutex_unlock(&nv_rs_drm_list_lock);
			mutex_unlock(&nv_rs_drm_reg_lock);
			return 0;
		}
	}
	mutex_unlock(&nv_rs_drm_list_lock);

	if (placeholder) {
		nv_rs_drm_clear_master(placeholder);
		nv_rs_drm_unplug_locked(placeholder, placeholder_dev);
		if (placeholder_dev) {
			drm_dev_put(placeholder_dev); /* temporary ref */
			drm_dev_put(placeholder_dev); /* list ownership ref */
		} else {
			nv_rs_drm_destroy_device(placeholder);
		}
	}

	nv_dev = kzalloc(sizeof(*nv_dev), GFP_KERNEL);
	if (!nv_dev) {
		mutex_unlock(&nv_rs_drm_reg_lock);
		return -ENOMEM;
	}
	INIT_LIST_HEAD(&nv_dev->link);
	mutex_init(&nv_dev->master_lock);
	atomic_set(&nv_dev->master_pid, 0);
	atomic64_set(&nv_dev->master_start_time, 0);

	nv_dev->gpu_id = gpu_id;
	ret = nv_kms.open_device(gpu_id, &nv_dev->kms_dev);
	if (ret)
		goto err_free;
	ret = nv_kms.get_gpu_caps(nv_dev->kms_dev, &nv_dev->caps);
	if (ret)
		goto err_close_kms;
	nv_dev->is_placeholder = (nv_dev->caps.os_device_ptr == 0);

	if (nv_dev->caps.os_device_ptr) {
		parent_dev = (struct device *)nv_dev->caps.os_device_ptr;
		if (parent_dev->bus == &pci_bus_type)
			nv_dev->pdev = pci_dev_get(to_pci_dev(parent_dev));
	} else if (fallback_pdev) {
		nv_dev->pdev = pci_dev_get(fallback_pdev);
		parent_dev = &nv_dev->pdev->dev;
	} else {
		nv_dev->plat_dev = platform_device_register_simple("nvidia-rs-drm", -1, NULL, 0);
		if (IS_ERR(nv_dev->plat_dev)) {
			ret = PTR_ERR(nv_dev->plat_dev);
			nv_dev->plat_dev = NULL;
			goto err_close_kms;
		}
		parent_dev = &nv_dev->plat_dev->dev;
	}

	nv_dev->dev = drm_dev_alloc(&nv_rs_drm_driver, parent_dev);
	if (IS_ERR(nv_dev->dev)) {
		ret = PTR_ERR(nv_dev->dev);
		nv_dev->dev = NULL;
		goto err_parent;
	}
	nv_dev->dev->dev_private = nv_dev;

	if (modeset) {
		ret = nv_rs_setup_kms_objects(nv_dev);
		if (ret)
			goto err_drm_put;
		/* Hand off simpledrm/efifb/vesafb only after KMS setup succeeds and before
		 * drm_dev_register so failed KMS init leaves the firmware framebuffer intact. */
		if (nv_dev->pdev && nv_dev->caps.display_present)
			nv_rs_drm_remove_conflicting_fb(nv_dev->pdev);
	}

	ret = drm_dev_register(nv_dev->dev, 0);
	if (ret)
		goto err_drm_put;

	/* Publish nv_dev before fbdev setup so nv_rs_drm_cb_vblank() can deliver
	 * vblank events to CRTCs brought up by drm_client_setup(). Hold
	 * nv_rs_drm_reg_lock across fbdev setup so nv_rs_drm_cb_gpu_remove() cannot
	 * finish drm_dev_unplug() before fbdev registers its DRM client, and hold a
	 * temporary DRM device reference across setup and logging. */
	{
		struct drm_device *drm_dev = nv_dev->dev;
		u32 num_heads = nv_dev->num_heads;
		u32 num_conns = nv_dev->num_connectors;

		drm_dev_get(drm_dev);
		mutex_lock(&nv_rs_drm_list_lock);
		list_add_tail(&nv_dev->link, &nv_rs_drm_devices);
		mutex_unlock(&nv_rs_drm_list_lock);

		nv_rs_drm_setup_fbdev(drm_dev);

		pr_info("nvidia_rs_drm: registered DRM device (name=%s gpu_id=0x%x heads=%u conns=%u modeset=%u fbdev=%u)\n",
			nv_rs_drm_driver.name, gpu_id, num_heads,
			num_conns, modeset ? 1u : 0u, fbdev ? 1u : 0u);
		drm_dev_put(drm_dev);
	}
	mutex_unlock(&nv_rs_drm_reg_lock);
	return 0;

err_drm_put:
	/* nv_rs_drm_release() frees mode_config, plat_dev, pdev, kms_dev, and nv_dev. */
	drm_dev_put(nv_dev->dev);
	mutex_unlock(&nv_rs_drm_reg_lock);
	return ret;
err_parent:
	if (nv_dev->plat_dev)
		platform_device_unregister(nv_dev->plat_dev);
	if (nv_dev->pdev)
		pci_dev_put(nv_dev->pdev);
err_close_kms:
	nv_kms.close_device(nv_dev->kms_dev);
err_free:
	kfree(nv_dev);
	mutex_unlock(&nv_rs_drm_reg_lock);
	return ret;
}

static void nv_rs_drm_destroy_device(struct nv_rs_drm_device *nv_dev)
{
	if (!nv_dev)
		return;
	nv_rs_drm_clear_master(nv_dev);
	if (nv_dev->dev) {
		WRITE_ONCE(nv_dev->removing, true);
		drm_dev_unplug(nv_dev->dev);
		if (modeset)
			drm_atomic_helper_shutdown(nv_dev->dev);
		nv_rs_drm_cancel_async_work(nv_dev);
		/* Final cleanup of mode_config, kms_dev, pdev, plat_dev, and nv_dev
		 * runs in nv_rs_drm_release() once the last DRM reference is dropped. */
		drm_dev_put(nv_dev->dev);
		return;
	}
	if (nv_dev->plat_dev)
		platform_device_unregister(nv_dev->plat_dev);
	if (nv_dev->pdev)
		pci_dev_put(nv_dev->pdev);
	if (nv_dev->kms_dev)
		nv_kms.close_device(nv_dev->kms_dev);
	kfree(nv_dev);
}

static void nv_rs_drm_cb_gpu_probe(u32 gpu_id)
{
	int ret = nv_rs_drm_register_gpu(gpu_id, NULL);

	if (ret && ret != -ENODEV)
		pr_warn("nvidia_rs_drm: failed to register probed gpu_id=0x%x: %d\n",
			gpu_id, ret);
}

static void nv_rs_drm_cb_gpu_remove(u32 gpu_id)
{
	struct nv_rs_drm_device *nv_dev, *found = NULL;
	struct drm_device *dev = NULL;

	/* Serialize with nv_rs_drm_register_gpu() so drm_dev_unplug() never races
	 * ahead of nv_rs_drm_setup_fbdev(). Do not hold nv_rs_drm_list_lock across
	 * unplug/shutdown because nv_rs_drm_cb_vblank() needs it for teardown flips. */
	mutex_lock(&nv_rs_drm_reg_lock);
	mutex_lock(&nv_rs_drm_list_lock);
	list_for_each_entry(nv_dev, &nv_rs_drm_devices, link) {
		if (nv_dev->gpu_id == gpu_id && !nv_dev->removing) {
			nv_dev->removing = true;
			found = nv_dev;
			if (nv_dev->dev) {
				drm_dev_get(nv_dev->dev);
				dev = nv_dev->dev;
			}
			break;
		}
	}
	mutex_unlock(&nv_rs_drm_list_lock);
	if (!found) {
		mutex_unlock(&nv_rs_drm_reg_lock);
		return;
	}
	nv_rs_drm_clear_master(found);

	nv_rs_drm_unplug_locked(found, dev);
	mutex_unlock(&nv_rs_drm_reg_lock);

	if (dev) {
		drm_dev_put(dev); /* temporary ref */
		drm_dev_put(dev); /* list ownership ref -> nv_rs_drm_release() */
		return;
	}
	nv_rs_drm_destroy_device(found);
}

static void nv_rs_drm_cb_gpu_suspend(u32 gpu_id)
{
	struct nv_rs_drm_device *nv_dev;

	mutex_lock(&nv_rs_drm_list_lock);
	list_for_each_entry(nv_dev, &nv_rs_drm_devices, link) {
		if (nv_dev->gpu_id == gpu_id && modeset && nv_dev->dev)
			drm_kms_helper_poll_disable(nv_dev->dev);
	}
	mutex_unlock(&nv_rs_drm_list_lock);
}

static void nv_rs_drm_cb_gpu_resume(u32 gpu_id)
{
	struct nv_rs_drm_device *nv_dev;

	mutex_lock(&nv_rs_drm_list_lock);
	list_for_each_entry(nv_dev, &nv_rs_drm_devices, link) {
		if (nv_dev->gpu_id == gpu_id && modeset && nv_dev->dev) {
			drm_kms_helper_poll_enable(nv_dev->dev);
			drm_kms_helper_hotplug_event(nv_dev->dev);
		}
	}
	mutex_unlock(&nv_rs_drm_list_lock);
}

static void nv_rs_drm_cb_hotplug(u32 gpu_id, u32 dpy_mask)
{
	struct nv_rs_drm_device *nv_dev;

	(void)dpy_mask;
	mutex_lock(&nv_rs_drm_list_lock);
	list_for_each_entry(nv_dev, &nv_rs_drm_devices, link) {
		if (nv_dev->gpu_id == gpu_id && modeset && nv_dev->dev)
			drm_kms_helper_hotplug_event(nv_dev->dev);
	}
	mutex_unlock(&nv_rs_drm_list_lock);
}

static void nv_rs_drm_cb_vblank(u32 gpu_id, u32 head)
{
	struct nv_rs_drm_device *nv_dev;

	mutex_lock(&nv_rs_drm_list_lock);
	list_for_each_entry(nv_dev, &nv_rs_drm_devices, link) {
		if (nv_dev->gpu_id == gpu_id && head < nv_dev->num_heads)
			drm_crtc_handle_vblank(&nv_dev->crtcs[head].base);
	}
	mutex_unlock(&nv_rs_drm_list_lock);
}

static const struct nv_rs_kms_drm_callbacks nv_rs_drm_kms_callbacks = {
	.gpu_probe   = nv_rs_drm_cb_gpu_probe,
	.gpu_remove  = nv_rs_drm_cb_gpu_remove,
	.gpu_suspend = nv_rs_drm_cb_gpu_suspend,
	.gpu_resume  = nv_rs_drm_cb_gpu_resume,
	.hotplug     = nv_rs_drm_cb_hotplug,
	.vblank      = nv_rs_drm_cb_vblank,
};

static struct pci_dev *nv_rs_drm_find_gpu_pci(void)
{
    struct pci_dev *pdev = NULL;

    while ((pdev = pci_get_device(PCI_VENDOR_ID_NVIDIA, PCI_ANY_ID, pdev)) != NULL) {
        if ((pdev->class >> 16) == PCI_BASE_CLASS_DISPLAY)
            return pdev;
    }
    return NULL;
}

static int __init nv_rs_drm_init(void)
{
	u32 gpu_ids[NV_RS_KMS_MAX_GPUS];
	u32 count, i;
	int ret;

	nv_rs_drm_exiting = false;
	ret = nv_rs_kms_get_ops_v2(&nv_kms, NV_RS_KMS_ABI_VERSION,
				   sizeof(nv_kms),
				   sizeof(struct nv_rs_kms_head_commit));
	if (ret)
		return ret;
	if (nv_kms.abi_version != NV_RS_KMS_OPS_ABI_VERSION ||
	    nv_kms.ops_size != sizeof(nv_kms))
		return -EINVAL;

	nv_rs_fence_wq = alloc_workqueue("nv_rs_drm_fence", WQ_UNBOUND, 0);
	if (!nv_rs_fence_wq)
		return -ENOMEM;

	if (!compat_drm_name)
		nv_rs_drm_driver.name = "nvidia-rs-drm";
	if (modeset)
		nv_rs_drm_driver.driver_features |= DRIVER_MODESET | DRIVER_ATOMIC;

	nv_kms.set_drm_callbacks(&nv_rs_drm_kms_callbacks);

	count = nv_kms.enumerate_gpus(gpu_ids, NV_RS_KMS_MAX_GPUS);
	for (i = 0; i < count; i++) {
		ret = nv_rs_drm_register_gpu(gpu_ids[i], NULL);
		if (ret)
			pr_warn("nvidia_rs_drm: failed to register gpu_id=0x%x: %d\n",
				gpu_ids[i], ret);
	}

	/* If nvidia_rs has not bound any GPU yet (e.g. headless/EDU VM), bind a PCI or platform node. */
	if (count == 0) {
		struct pci_dev *pdev = nv_rs_drm_find_gpu_pci();
		u32 fallback_id = 0;

		if (pdev) {
			fallback_id = (((u32)pci_domain_nr(pdev->bus) & 0xffffU) << 16) |
				      ((u32)pdev->bus->number << 8) |
				      (u32)PCI_SLOT(pdev->devfn);
		}
		ret = nv_rs_drm_register_gpu(fallback_id, pdev);
		if (pdev)
			pci_dev_put(pdev);
		if (ret) {
			nv_kms.set_drm_callbacks(NULL);
			destroy_workqueue(nv_rs_fence_wq);
			nv_rs_fence_wq = NULL;
			return ret;
		}
	}

	return 0;
}

static void __exit nv_rs_drm_exit(void)
{
	struct nv_rs_drm_device *nv_dev, *tmp;
	LIST_HEAD(to_free);

	mutex_lock(&nv_rs_drm_reg_lock);
	WRITE_ONCE(nv_rs_drm_exiting, true);
	mutex_unlock(&nv_rs_drm_reg_lock);

	/*
	 * Turn every head off while the KMS vblank callback is still connected.
	 * drm_atomic_helper_shutdown() (and the fbdev framebuffer removal done by
	 * drm_dev_unplug()) wait for vblank/flip_done on active CRTCs; once
	 * set_drm_callbacks(NULL) runs, nv_rs_drm_cb_vblank() is no longer called,
	 * the vblank counter freezes and every active CRTC costs a
	 * drm_atomic_helper_wait_for_vblanks WARN plus a 10 s flip_done timeout.
	 * Take DRM device references under the list lock and shut down without it:
	 * nv_rs_drm_cb_vblank() needs nv_rs_drm_list_lock to deliver the vblanks
	 * the shutdown commit is waiting for.
	 */
	if (modeset) {
		struct drm_device *devs[NV_RS_KMS_MAX_GPUS];
		unsigned int n = 0, i;

		mutex_lock(&nv_rs_drm_list_lock);
		list_for_each_entry(nv_dev, &nv_rs_drm_devices, link) {
			if (nv_dev->dev && n < ARRAY_SIZE(devs)) {
				drm_dev_get(nv_dev->dev);
				devs[n++] = nv_dev->dev;
			}
		}
		mutex_unlock(&nv_rs_drm_list_lock);
		for (i = 0; i < n; i++) {
			drm_atomic_helper_shutdown(devs[i]);
			drm_dev_put(devs[i]);
		}
	}

	nv_kms.set_drm_callbacks(NULL);

	mutex_lock(&nv_rs_drm_reg_lock);
	mutex_lock(&nv_rs_drm_list_lock);
	list_splice_init(&nv_rs_drm_devices, &to_free);
	mutex_unlock(&nv_rs_drm_list_lock);
	mutex_unlock(&nv_rs_drm_reg_lock);

	list_for_each_entry_safe(nv_dev, tmp, &to_free, link) {
		list_del(&nv_dev->link);
		nv_rs_drm_destroy_device(nv_dev);
	}

	/* Cancel any pending inbound waits, armed semsurf timeout works, and drain deferred fence releases. */
	nv_rs_cancel_pending_waits(NULL);
	nv_rs_cancel_active_fences(NULL);
	if (nv_rs_fence_wq) {
		destroy_workqueue(nv_rs_fence_wq);
		nv_rs_fence_wq = NULL;
	}
	rcu_barrier();

	pr_info("nvidia_rs_drm: unloaded\n");
}

module_init(nv_rs_drm_init);
module_exit(nv_rs_drm_exit);
MODULE_LICENSE("Dual MIT/GPL");
MODULE_DESCRIPTION("nvdriver standalone DRM Atomic KMS/GEM/PRIME/Syncobj/Explicit-Sync module");
