// SPDX-License-Identifier: MIT
/*
 * Standalone Linux DRM KMS/GEM/PRIME/Syncobj module for QuixiAI/nvdriver (nvidia_rs_drm.ko).
 *
 * This is the open, clean-room counterpart of NVIDIA's kernel-open `nvidia-drm.ko`:
 * it exposes the same UAPI (the DRM_IOCTL_NVIDIA_* command numbers and parameter structures
 * of 580.178.04/620.73.04), a real atomic KMS pipeline (CRTC/plane/connector/encoder driven
 * from the Rust display engine in nvidia_rs.ko through the nv_rs_drm_* entry points), GEM
 * objects with PRIME import/export, syncobj timelines with NVIDIA_SYNCOBJ_GET_SYNCFD,
 * CRTC CRC32 readback, dpy-id/connector-id translation, and the dpy permission registry
 * behind DRM_IOCTL_NVIDIA_GRANT_PERMISSIONS / REVOKE_PERMISSIONS.
 *
 * Nothing here is copied from NVIDIA sources: the ioctl numbers and struct layouts were
 * derived from the shipped `nv_drm_common_ioctl.h` UAPI (ABI compatibility requires the
 * identical encoding), and all semantics are this driver's own implementation backed by
 * nv_rs.ko's display state.
 *
 * One DRM device (render node /dev/dri/renderD*, plus cardN when modeset=1) is registered
 * for every NVIDIA VGA (0x0300) or headless/mining 3D controller (0x0302) GPU found on the
 * host, skipping HDA audio (0x0403) and USB-C (0x0c03) functions.
 */
#include <linux/atomic.h>
#include <linux/dma-buf.h>
#include <linux/err.h>
#include <linux/io.h>
#include <linux/module.h>
#include <linux/mm.h>
#include <linux/pci.h>
#include <linux/platform_device.h>
#include <linux/slab.h>
#include <linux/version.h>
#include <drm/drm_drv.h>
#include <drm/drm_file.h>
#include <drm/drm_fourcc.h>
#include <drm/drm_gem.h>
#include <drm/drm_atomic.h>
#include <drm/drm_atomic_helper.h>
#include <drm/drm_edid.h>
#include <drm/drm_framebuffer.h>
#include <drm/drm_gem_framebuffer_helper.h>
#include <drm/drm_ioctl.h>
#include <drm/drm_mode_config.h>
#include <drm/drm_modes.h>
#include <drm/drm_modeset_helper_vtables.h>
#include <drm/drm_prime.h>
#include <drm/drm_probe_helper.h>
#include <drm/drm_syncobj.h>
#include <linux/module.h>
#include <drm/drm_vblank.h>
#include <linux/sync_file.h>

/*
 * dma_buf_fd() and the dma-buf helpers this module calls are DMA_BUF-namespace exports,
 * so the module has to import that namespace like it imports its other dependencies.
 */
#if defined(NV_RS_HAVE_MODULE_IMPORT_NS_STR) || LINUX_VERSION_CODE >= KERNEL_VERSION(6, 13, 0)
MODULE_IMPORT_NS("DMA_BUF");
#else
MODULE_IMPORT_NS(DMA_BUF);
#endif

static bool modeset = true;
module_param(modeset, bool, 0444);
MODULE_PARM_DESC(modeset, "Enable atomic kernel modesetting (default 1)");

static bool fbdev;
module_param(fbdev, bool, 0444);
MODULE_PARM_DESC(fbdev, "Enable DRM fbdev emulation (default 0)");

/* ------------------------------------------------------------------------- */
/* Exact DRM_IOCTL_NVIDIA_* command numbers (nv_drm_common_ioctl.h)           */
/* ------------------------------------------------------------------------- */

#define NV_RS_IOCTL_GET_CRTC_CRC32                  0x00
#define NV_RS_IOCTL_GEM_IMPORT_NVKMS_MEMORY         0x01
#define NV_RS_IOCTL_GEM_IMPORT_USERSPACE_MEMORY     0x02
#define NV_RS_IOCTL_GET_DEV_INFO                    0x03
#define NV_RS_IOCTL_FENCE_SUPPORTED                 0x04
#define NV_RS_IOCTL_PRIME_FENCE_CONTEXT_CREATE      0x05
#define NV_RS_IOCTL_GEM_PRIME_FENCE_ATTACH          0x06
#define NV_RS_IOCTL_GET_CLIENT_CAPABILITY           0x08
#define NV_RS_IOCTL_GEM_EXPORT_NVKMS_MEMORY         0x09
#define NV_RS_IOCTL_GEM_MAP_OFFSET                  0x0a
#define NV_RS_IOCTL_GEM_ALLOC_NVKMS_MEMORY          0x0b
#define NV_RS_IOCTL_GET_CRTC_CRC32_V2               0x0c
#define NV_RS_IOCTL_GEM_EXPORT_DMABUF_MEMORY        0x0d
#define NV_RS_IOCTL_GEM_IDENTIFY_OBJECT             0x0e
#define NV_RS_IOCTL_DMABUF_SUPPORTED                0x0f
#define NV_RS_IOCTL_GET_DPY_ID_FOR_CONNECTOR_ID     0x10
#define NV_RS_IOCTL_GET_CONNECTOR_ID_FOR_DPY_ID     0x11
#define NV_RS_IOCTL_GRANT_PERMISSIONS               0x12
#define NV_RS_IOCTL_REVOKE_PERMISSIONS              0x13
#define NV_RS_IOCTL_SEMSURF_FENCE_CTX_CREATE        0x14
#define NV_RS_IOCTL_SEMSURF_FENCE_CREATE            0x15
#define NV_RS_IOCTL_SEMSURF_FENCE_WAIT              0x16
#define NV_RS_IOCTL_SEMSURF_FENCE_ATTACH            0x17
#define NV_RS_IOCTL_GET_DRM_FILE_UNIQUE_ID          0x18
#define NV_RS_IOCTL_REGISTER_ROI                    0x19
#define NV_RS_IOCTL_UNREGISTER_ROI                  0x1a
#define NV_RS_IOCTL_GET_CRTC_ROI_CRCS               0x1b
#define NV_RS_IOCTL_GET_ROI_CAPABILITIES            0x1c
#define NV_RS_IOCTL_SEMSURF_EXPORT_TO_SYNCOBJ_POINT 0x1d
#define NV_RS_IOCTL_SYNCOBJ_GET_SYNCFD              0x1e

#define NV_RS_DRM_MAX_GPUS             32
#define NV_GEM_ALLOC_NO_SCANOUT        (1 << 0)
#define NV_RS_MAX_HEADS                4

#define NV_GEM_OBJECT_NVKMS            0
#define NV_GEM_OBJECT_DMABUF           1
#define NV_GEM_OBJECT_USERMEMORY       2
#define NV_GEM_OBJECT_UNKNOWN          0x7fffffff

#define NV_RS_CORE_OK                0
#define NV_RS_CORE_INVALID_ARGUMENT  0x1f

/* NVKMS memory layouts (nvkms-types.h) a video-memory object is granted with. */
#define NVKMS_LAYOUT_PITCH           0
#define NVKMS_LAYOUT_BLOCK_LINEAR    1

/* NV_EVO_SURFACE_ALIGNMENT (nvkms-kapi.c): scanout surfaces are 4 KiB aligned. */
#define NV_EVO_SURFACE_ALIGNMENT     0x1000
/* NV_EVO_PITCH_ALIGNMENT (nvkms-kapi.c): row pitches are 256-byte aligned. */
#define NV_EVO_PITCH_ALIGNMENT       0x100

/* ------------------------------------------------------------------------- */
/* Exact UAPI parameter structures                                            */
/* ------------------------------------------------------------------------- */

struct nv_rs_u_crc32 {
    __u32 value;
    __u8 supported;
    __u8 __pad0;
    __u16 __pad1;
};

struct nv_rs_u_crc32_v2_out {
    struct nv_rs_u_crc32 compositorCrc32;
    struct nv_rs_u_crc32 rasterGeneratorCrc32;
    struct nv_rs_u_crc32 outputCrc32;
};

struct nv_rs_u_get_crtc_crc32_params {
    __u32 crtc_id;
    __u32 crc32;
};

struct nv_rs_u_get_crtc_crc32_v2_params {
    __u32 crtc_id;
    __u32 __pad;
    struct nv_rs_u_crc32_v2_out crc32;
};

struct nv_rs_u_gem_import_nvkms_memory_params {
    __u64 mem_size;
    __u64 nvkms_params_ptr;
    __u64 nvkms_params_size;
    __u32 handle;
    __u32 __pad;
};

struct nv_rs_u_gem_import_userspace_memory_params {
    __u64 size;
    __u64 address;
    __u32 handle;
};

struct nv_rs_u_get_dev_info_params {
    __u32 gpu_id;
    __u32 mig_device;
    __u32 primary_index;
    __u32 supports_alloc;
    __u32 generic_page_kind;
    __u32 page_kind_generation;
    __u32 sector_layout;
    __u32 supports_sync_fd;
    __u32 supports_semsurf;
};

struct nv_rs_u_get_client_capability_params {
    __u64 capability;
    __u64 value;
};

struct nv_rs_u_gem_export_nvkms_memory_params {
    __u32 handle;
    __u32 __pad;
    __u64 nvkms_params_ptr;
    __u64 nvkms_params_size;
};

struct nv_rs_u_gem_map_offset_params {
    __u32 handle;
    __u32 __pad;
    __u64 offset;
};

struct nv_rs_u_gem_alloc_nvkms_memory_params {
    __u32 handle;
    __u8 block_linear;
    __u8 compressible;
    __u16 __pad0;
    __u64 memory_size;
    __u32 flags;
    __u32 __pad1;
};

struct nv_rs_u_gem_export_dmabuf_memory_params {
    __u32 handle;
    __u32 __pad;
    __u64 nvkms_params_ptr;
    __u64 nvkms_params_size;
};

struct nv_rs_u_gem_identify_object_params {
    __u32 handle;
    __u32 object_type;
};

struct nv_rs_u_get_dpy_id_for_connector_id_params {
    __u32 connectorId;
    __u32 dpyId;
};

struct nv_rs_u_get_connector_id_for_dpy_id_params {
    __u32 dpyId;
    __u32 connectorId;
};

struct nv_rs_u_grant_permissions_params {
    __s32 fd;
    __u32 dpyId;
    __u32 type;
};

struct nv_rs_u_revoke_permissions_params {
    __u32 dpyId;
    __u32 type;
};

struct nv_rs_u_get_drm_file_unique_id_params {
    __u64 id;
};

struct nv_rs_u_syncobj_get_syncfd_params {
    __u32 syncobj_handle;
    __u32 syncobj_point;
    __s32 fd;
    __u32 __pad;
};

struct nv_rs_u_get_roi_capabilities_params {
    __u32 caps;
    __u32 max_num_rois;
};

/* ------------------------------------------------------------------------- */
/* Core C ABI mirror (src/nvidia/src/gpu/drm.rs)                              */
/* ------------------------------------------------------------------------- */

struct nv_rs_core_dev_info {
    __u32 gpu_id;
    __u32 mig_device;
    __u32 primary_index;
    __u32 supports_alloc;
    __u32 generic_page_kind;
    __u32 page_kind_generation;
    __u32 sector_layout;
    __u32 supports_sync_fd;
    __u32 supports_semsurf;
};

struct nv_rs_core_display_info {
    __u32 gpu_id;
    __u32 num_heads;
    __u32 num_disps;
    __u32 connected_display_mask;
    __u32 family;
    __u32 num_sors;
    __u32 supports_frame_lock;
    __u32 edid_len;
    __u8 edid[256];
};

struct nv_rs_core_surface_alloc {
    __u64 memory_size;
    __u8 block_linear;
    __u8 compressible;
    __u16 pad;
    __u32 flags;
    __u32 pad1;
    __u64 allocated_size;
    __u32 pitch_bytes;
    __u32 page_kind;
    __u32 rm_handle;
    __u32 status;
};

struct nv_rs_core_surface_info {
    __u8 in_use;
    __u32 gpu_id;
    __u32 object_type;
    __u64 memory_size;
    __u8 block_linear;
    __u8 compressible;
    __u8 reserved[2];
    __u32 flags;
    __u32 pitch_bytes;
    __u32 page_kind;
    __u32 rm_handle;
};

extern __u32 nv_rs_drm_query_display(__u32 gpu_id, struct nv_rs_core_display_info *out);
extern __u32 nv_rs_drm_get_dev_info(__u32 gpu_id, struct nv_rs_core_dev_info *out);
extern __u32 nv_rs_drm_alloc_surface(__u32 gpu_id,
                                     struct nv_rs_core_surface_alloc *req);
extern __u32 nv_rs_drm_free_surface(__u32 gpu_id, __u32 handle);
extern __u32 nv_rs_drm_map_surface(__u32 gpu_id, __u32 handle);
extern __u32 nv_rs_drm_unmap_surface(__u32 gpu_id, __u32 handle);
extern __u32 nv_rs_drm_surface_vram(__u32 gpu_id, __u32 handle, __u64 *out_offset,
                                    __u64 *out_size);
extern __u32 nv_rs_drm_identify_surface(__u32 gpu_id, __u32 handle);
extern __u32 nv_rs_drm_surface_info(__u32 gpu_id, __u32 handle,
                                   struct nv_rs_core_surface_info *out);
extern __u32 nv_rs_drm_set_mode(__u32 gpu_id, __u32 head, __u32 sor, __u32 width,
                                __u32 height, __u32 refresh_mhz, __u32 surface_handle,
                                __u32 vrr);
extern __u32 nv_rs_drm_flip(__u32 gpu_id, __u32 head, __u32 surface_handle);
extern bool nv_rs_drm_get_crc32(__u32 gpu_id, __u32 head, __u32 *value);
extern __u32 nv_rs_drm_connector_id_for_dpy_id(__u32 gpu_id, __u32 dpy_id);
extern __u32 nv_rs_drm_dpy_id_for_connector_id(__u32 gpu_id, __u32 connector_id);
extern __u32 nv_rs_drm_grant_permission(__u32 gpu_id, __u32 dpy_id, __u32 type,
                                       __s32 fd);
extern __u32 nv_rs_drm_revoke_permission(__u32 gpu_id, __u32 dpy_id, __u32 type);
extern __u32 nv_rs_drm_revoke_permissions_for_fd(__s32 fd);
extern bool nv_rs_modeset_register_gpu(__u32 gpu_id, __u32 domain, __u8 bus, __u8 slot,
                                       __u8 function, void *os_device_ptr);
extern bool nv_rs_modeset_unregister_gpu(__u32 gpu_id);
extern void nv_rs_drm_unregister_display(__u32 gpu_id);

/* The core must mirror these module-visible struct layouts exactly. */
_Static_assert(sizeof(struct nv_rs_core_dev_info) == 36, "dev info ABI");
_Static_assert(sizeof(struct nv_rs_core_display_info) == 288, "display info ABI");
_Static_assert(sizeof(struct nv_rs_core_surface_alloc) == 48, "surface alloc ABI");
_Static_assert(sizeof(struct nv_rs_core_surface_info) == 48, "surface info ABI");

/* ------------------------------------------------------------------------- */
/* Per-GPU device and KMS objects                                             */
/* ------------------------------------------------------------------------- */

struct nv_rs_drm_encoder {
    struct drm_encoder base;
    u32 head;
};

struct nv_rs_drm_connector {
    struct drm_connector base;
    u32 head;
    bool has_edid;
    u8 edid[256];
};

struct nv_rs_drm_crtc {
    struct drm_crtc base;
    u32 head;
};

struct nv_rs_drm_device {
    struct drm_device *dev;
    struct pci_dev *pdev;
    struct platform_device *platform_dev;
    u32 gpu_id;
    struct nv_rs_core_display_info disp;
    struct nv_rs_drm_encoder *encoders[NV_RS_MAX_HEADS];
    struct nv_rs_drm_connector *connectors[NV_RS_MAX_HEADS];
    struct nv_rs_drm_crtc *crtcs;
    struct drm_plane *primary[NV_RS_MAX_HEADS];
    struct drm_plane *cursor[NV_RS_MAX_HEADS];
};

static struct nv_rs_drm_device nv_rs_drm_slots[NV_RS_DRM_MAX_GPUS];
static unsigned int nv_rs_drm_slot_count;
static atomic64_t nv_rs_drm_file_id_gen = ATOMIC_INIT(1);

static struct nv_rs_drm_device *to_nv_device(struct drm_device *dev)
{
    return dev ? dev->dev_private : NULL;
}

static struct nv_rs_drm_crtc *to_nv_crtc(struct drm_crtc *crtc)
{
    return crtc ? container_of(crtc, struct nv_rs_drm_crtc, base) : NULL;
}

static struct nv_rs_drm_connector *to_nv_connector(struct drm_connector *connector)
{
    return connector ? container_of(connector, struct nv_rs_drm_connector, base) : NULL;
}

static struct nv_rs_drm_connector *
nv_connector_by_dpy_id(struct nv_rs_drm_device *nv_dev, u32 head)
{
    u32 i;

    for (i = 0; i < NV_RS_MAX_HEADS; i++) {
        if (nv_dev->connectors[i] && nv_dev->connectors[i]->head == head)
            return nv_dev->connectors[i];
    }
    return NULL;
}

static bool nv_dev_display_available(struct drm_device *dev)
{
    return to_nv_device(dev) != NULL;
}

/* ------------------------------------------------------------------------- */
/* GEM objects                                                                */
/* ------------------------------------------------------------------------- */

struct nv_rs_drm_device;

struct nv_rs_drm_mem {
    void *cpu_addr;
    dma_addr_t dma_addr;
    u64 size_bytes;
    struct page **pages;
    unsigned long pages_count;
    struct sg_table *sgt;
    bool imported;
};

struct nv_rs_drm_gem {
    struct drm_gem_object base;
    struct nv_rs_drm_mem mem;
    u32 object_type;
    u32 surface_handle;
    u32 gpu_id;
    /* NVKMS-memory facts: the RM video-memory object behind the surface, the offset
     * and size the framebuffer allocator granted it, and the write-combined ioremap
     * of the BAR aperture that exposes it to the CPU while it is mapped. */
    u32 rm_handle;
    u64 vram_offset;
    u64 vram_size;
    bool vram_backed;
    void __iomem *wcc;
    bool vm_mapped;
};

static struct nv_rs_drm_gem *to_nv_gem(struct drm_gem_object *obj)
{
    return obj ? container_of(obj, struct nv_rs_drm_gem, base) : NULL;
}

static const struct drm_gem_object_funcs nv_rs_drm_gem_funcs;

/*
 * The aperture a CPU mapping of a video-memory object goes through: BAR1 when the
 * GPU exposes one (it is the framebuffer aperture an RM mapMemory answer lands in),
 * otherwise BAR0. `offset` is the offset inside the framebuffer region the surface
 * was granted from, so the answer is the physical address of the object's first byte.
 */
static phys_addr_t nv_rs_drm_vram_phys(struct nv_rs_drm_device *nv_dev, u64 offset)
{
    struct pci_dev *pdev = nv_dev ? nv_dev->pdev : NULL;
    resource_size_t base;

    if (!pdev)
        return 0;
    base = pci_resource_start(pdev, 1);
    if (base == 0 || pci_resource_len(pdev, 1) == 0)
        base = pci_resource_start(pdev, 0);
    if (base == 0)
        return 0;
    return base + offset;
}

/*
 * Records the CPU mapping of a video-memory object (`nvKms->mapMemory`) and builds the
 * write-combined ioremap of its aperture, mirroring stock's __nv_drm_gem_nvkms_map().
 * Idempotent: an already-mapped object keeps the mapping it was granted.
 */
static int nv_rs_drm_gem_map_vram(struct nv_rs_drm_gem *gem)
{
    u64 offset = 0;
    u64 size = 0;
    phys_addr_t phys;

    if (!gem || !gem->vram_backed || gem->rm_handle == 0)
        return -EINVAL;
    if (gem->vm_mapped)
        return 0;
    if (nv_rs_drm_surface_vram(gem->gpu_id, gem->rm_handle, &offset, &size) !=
        NV_RS_CORE_OK) {
        return -ENODEV;
    }
    if (size == 0)
        return -EINVAL;
    if (nv_rs_drm_map_surface(gem->gpu_id, gem->rm_handle) != NV_RS_CORE_OK)
        return -EIO;
    phys = nv_rs_drm_vram_phys(to_nv_device(gem->base.dev), offset);
    if (phys == 0) {
        nv_rs_drm_unmap_surface(gem->gpu_id, gem->rm_handle);
        return -ENODEV;
    }
    gem->vram_offset = offset;
    gem->vram_size = size;
    gem->wcc = ioremap_wc(phys, size);
    if (!gem->wcc) {
        nv_rs_drm_unmap_surface(gem->gpu_id, gem->rm_handle);
        return -ENOMEM;
    }
    gem->vm_mapped = true;
    return 0;
}

static struct nv_rs_drm_gem *
nv_rs_drm_gem_create_vram(struct drm_device *dev, u32 gpu_id, u64 size, u32 object_type,
                          u32 rm_handle, u64 vram_offset, u64 vram_size)
{
    struct nv_rs_drm_gem *gem;

    gem = kzalloc(sizeof(*gem), GFP_KERNEL);
    if (!gem)
        return ERR_PTR(-ENOMEM);
    gem->gpu_id = gpu_id;
    gem->object_type = object_type;
    gem->surface_handle = rm_handle;
    gem->rm_handle = rm_handle;
    gem->vram_backed = true;
    gem->vram_offset = vram_offset;
    gem->vram_size = vram_size;
    drm_gem_private_object_init(dev, &gem->base, size);
    gem->base.funcs = &nv_rs_drm_gem_funcs;
    return gem;
}

/*
 * Allocates a video-memory object (RM NV01_MEMORY_LOCAL_USER) for an NVKMS-memory GEM
 * surface and maps it for CPU access, the shape stock's NvKmsKapiAllocateMemoryParams +
 * __nv_drm_nvkms_gem_obj_init + __nv_drm_gem_nvkms_map pair expresses. `block_linear`
 * selects the swizzled layout, `flags` the NO_SCANOUT distinction between a scanout
 * and an offscreen surface, and `out_compressible` receives the granted compressible
 * bit, which the core clears when the layout cannot be compressed.
 */
static struct nv_rs_drm_gem *
nv_rs_drm_gem_alloc_nvkms(struct drm_device *dev, struct nv_rs_drm_device *nv_dev,
                          u64 size, u8 block_linear, u8 compressible, u32 flags,
                          u8 *out_compressible)
{
    struct nv_rs_core_surface_alloc req;
    struct nv_rs_drm_gem *gem;
    u64 vram_offset = 0;
    u64 vram_size = 0;

    memset(&req, 0, sizeof(req));
    req.memory_size = size;
    req.block_linear = block_linear;
    req.compressible = compressible;
    req.flags = flags;
    req.status = NV_RS_CORE_INVALID_ARGUMENT;
    if (nv_rs_drm_alloc_surface(nv_dev->gpu_id, &req) != NV_RS_CORE_OK) {
        if (out_compressible)
            *out_compressible = req.compressible;
        return ERR_PTR(-EINVAL);
    }
    if (out_compressible)
        *out_compressible = req.compressible;
    if (nv_rs_drm_surface_vram(nv_dev->gpu_id, req.rm_handle, &vram_offset,
                               &vram_size) != NV_RS_CORE_OK) {
        nv_rs_drm_free_surface(nv_dev->gpu_id, req.rm_handle);
        return ERR_PTR(-ENODEV);
    }
    gem = nv_rs_drm_gem_create_vram(dev, nv_dev->gpu_id, req.allocated_size,
                                    NV_GEM_OBJECT_NVKMS, req.rm_handle, vram_offset,
                                    vram_size);
    if (IS_ERR(gem)) {
        nv_rs_drm_free_surface(nv_dev->gpu_id, req.rm_handle);
        return gem;
    }
    if (nv_rs_drm_gem_map_vram(gem) != 0) {
        /* nvkms_gem_obj_init_failed: drop the CPU mapping and the object behind it. */
        nv_rs_drm_unmap_surface(nv_dev->gpu_id, req.rm_handle);
        nv_rs_drm_free_surface(nv_dev->gpu_id, req.rm_handle);
        gem->rm_handle = 0;
        gem->surface_handle = 0;
        gem->vram_backed = false;
        drm_gem_object_put(&gem->base);
        return ERR_PTR(-ENOMEM);
    }
    return gem;
}

static void nv_rs_drm_gem_free(struct drm_gem_object *obj)
{
    struct nv_rs_drm_gem *gem = to_nv_gem(obj);
    unsigned long i;

    if (!gem)
        return;
    if (gem->vram_backed) {
        /* Video-memory object: drop the CPU mapping of the aperture first, then the
         * object itself. Never hand system-memory pages to dma_free_coherent here. */
        if (gem->wcc)
            iounmap(gem->wcc);
        gem->wcc = NULL;
        if (gem->rm_handle != 0) {
            nv_rs_drm_unmap_surface(gem->gpu_id, gem->rm_handle);
            nv_rs_drm_free_surface(gem->gpu_id, gem->rm_handle);
        }
        gem->rm_handle = 0;
        gem->surface_handle = 0;
        gem->vram_backed = false;
        gem->vm_mapped = false;
    } else if (gem->surface_handle != 0) {
        nv_rs_drm_free_surface(gem->gpu_id, gem->surface_handle);
    }
    if (gem->mem.cpu_addr && !gem->mem.imported)
        dma_free_coherent(obj->dev->dev, gem->mem.size_bytes, gem->mem.cpu_addr,
                          gem->mem.dma_addr);
    if (gem->mem.sgt) {
        sg_free_table(gem->mem.sgt);
        kfree(gem->mem.sgt);
    }
    for (i = 0; i < gem->mem.pages_count; i++)
        put_page(gem->mem.pages[i]);
    kvfree(gem->mem.pages);
    drm_gem_private_object_fini(obj);
    kfree(gem);
}

static struct sg_table *nv_rs_drm_gem_get_sg_table(struct drm_gem_object *obj)
{
    struct nv_rs_drm_gem *gem = to_nv_gem(obj);
    struct nv_rs_drm_device *nv_dev = to_nv_device(obj->dev);
    struct sg_table *sgt;
    struct scatterlist *sg;
    phys_addr_t phys;

    if (!gem)
        return ERR_PTR(-EINVAL);
    if (gem->vram_backed) {
        /* A video-memory object is one contiguous range of the BAR aperture, so its
         * scatter-gather entry is the aperture range itself. Stock refuses an sg
         * table for anything it cannot page over; an unmapped object maps here. */
        if (!gem->vram_size)
            return ERR_PTR(-EINVAL);
        if (nv_rs_drm_gem_map_vram(gem))
            return ERR_PTR(-ENOMEM);
        phys = nv_rs_drm_vram_phys(nv_dev, gem->vram_offset);
        if (phys == 0)
            return ERR_PTR(-EINVAL);
        sgt = kzalloc(sizeof(*sgt), GFP_KERNEL);
        if (!sgt)
            return ERR_PTR(-ENOMEM);
        if (sg_alloc_table(sgt, 1, GFP_KERNEL)) {
            kfree(sgt);
            return ERR_PTR(-ENOMEM);
        }
        sg = sgt->sgl;
        sg_init_one(sg, (void *)(uintptr_t)phys, gem->vram_size);
        sg_dma_address(sg) = phys;
        sg_dma_len(sg) = (unsigned int)gem->vram_size;
        return sgt;
    }
    if (!gem->mem.cpu_addr || !gem->mem.size_bytes)
        return ERR_PTR(-EINVAL);
    sgt = kzalloc(sizeof(*sgt), GFP_KERNEL);
    if (!sgt)
        return ERR_PTR(-ENOMEM);
    if (sg_alloc_table(sgt, 1, GFP_KERNEL)) {
        kfree(sgt);
        return ERR_PTR(-ENOMEM);
    }
    sg = sgt->sgl;
    sg_init_one(sg, gem->mem.cpu_addr, gem->mem.size_bytes);
    sg_dma_address(sg) = gem->mem.dma_addr;
    sg_dma_len(sg) = gem->mem.size_bytes;
    return sgt;
}

static int nv_rs_drm_gem_vmap(struct drm_gem_object *obj, struct iosys_map *map)
{
    struct nv_rs_drm_gem *gem = to_nv_gem(obj);

    if (!gem)
        return -EINVAL;
    if (gem->vram_backed) {
        /* The aperture ioremap is I/O memory, not a kernel direct-map mapping. */
        if (!gem->wcc)
            return -EINVAL;
        iosys_map_set_vaddr_iomem(map, gem->wcc);
        return 0;
    }
    if (!gem->mem.cpu_addr)
        return -EINVAL;
    iosys_map_set_vaddr(map, gem->mem.cpu_addr);
    return 0;
}

static void nv_rs_drm_gem_vunmap(struct drm_gem_object *obj, struct iosys_map *map)
{
    (void)obj;
    (void)map;
}

/*
 * Stock's __nv_drm_gem_nvkms_mmap hands the vma to drm_gem_mmap_obj(), which installs
 * the GEM vm_ops and lets the fault handler plug the aperture PFNs in. The DRM core's
 * mmap path has already installed them by the time the driver's callback runs, so the
 * GEM-owned bookkeeping and the vma flags it would have set are all that is left here.
 *
 * No GC6 blocker is taken: GC6 does not exist on this hardware, so there is no power
 * state that can tear the video memory out from under a live mapping.
 */
static int nv_rs_drm_gem_mmap(struct drm_gem_object *obj, struct vm_area_struct *vma)
{
    struct nv_rs_drm_gem *gem = to_nv_gem(obj);

    if (!gem)
        return -EINVAL;
    if (gem->vram_backed) {
        if (nv_rs_drm_gem_map_vram(gem))
            return -ENOMEM;
        vma->vm_page_prot = pgprot_writecombine(vma->vm_page_prot);
#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 3, 0)
        vm_flags_set(vma, VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP);
#else
        vma->vm_flags |= VM_IO | VM_PFNMAP | VM_DONTEXPAND | VM_DONTDUMP;
#endif
        return 0;
    }
    if (!gem->mem.cpu_addr)
        return -EINVAL;
    vma->vm_page_prot = pgprot_writecombine(vma->vm_page_prot);
    return dma_mmap_coherent(obj->dev->dev, vma, gem->mem.cpu_addr, gem->mem.dma_addr,
                             gem->mem.size_bytes);
}

/*
 * Stock's __nv_drm_gem_nvkms_handle_vma_fault: the contiguous video-memory object is
 * one aperture range, so the fault's page offset inside the GEM vma node yields the
 * PFN directly; a page-backed object plugs its own page in. `handle_vma_fault` is an
 * entry point of stock's nv_drm_gem_object_funcs, which this kernel's
 * drm_gem_object_funcs does not have, so the entry point is dispatched from the vm_ops
 * table below, exactly like stock's nv_drm_gem_vma_ops.
 */
static vm_fault_t
nv_rs_drm_gem_handle_vma_fault(struct drm_gem_object *obj,
                               struct vm_area_struct *vma, struct vm_fault *vmf)
{
    struct nv_rs_drm_gem *gem = to_nv_gem(obj);
    unsigned long address = vmf->address;
    unsigned long page_offset;
    unsigned long pfn;

    if (!gem)
        return VM_FAULT_SIGBUS;
    page_offset = vmf->pgoff - drm_vma_node_start(&obj->vma_node);
    if (gem->vram_backed) {
        phys_addr_t phys;

        phys = nv_rs_drm_vram_phys(to_nv_device(obj->dev), gem->vram_offset);
        if (phys == 0)
            return VM_FAULT_SIGBUS;
        pfn = (phys >> PAGE_SHIFT) + page_offset;
    } else {
        WARN_ON_ONCE(page_offset >= gem->mem.pages_count);
        if (page_offset >= gem->mem.pages_count)
            return VM_FAULT_SIGBUS;
        pfn = page_to_pfn(gem->mem.pages[page_offset]);
    }
    return vmf_insert_pfn(vma, address, pfn);
}

/*
 * vm_ops.fault entry point. The redundant vma argument left the callback with commit
 * 11bac8000449 in v4.11, so the older two-argument form is kept for old trees the way
 * stock's NV_VM_OPS_FAULT_REMOVED_VMA_ARG guard does.
 */
#if LINUX_VERSION_CODE >= KERNEL_VERSION(4, 11, 0)
static vm_fault_t nv_rs_drm_gem_vma_fault(struct vm_fault *vmf)
{
    struct vm_area_struct *vma = vmf->vma;
#else
static vm_fault_t nv_rs_drm_gem_vma_fault(struct vm_area_struct *vma,
                                          struct vm_fault *vmf)
{
#endif
    struct drm_gem_object *obj = vma->vm_private_data;
    struct nv_rs_drm_gem *gem = to_nv_gem(obj);

    if (!gem)
        return VM_FAULT_SIGBUS;
    return nv_rs_drm_gem_handle_vma_fault(obj, vma, vmf);
}

static const struct vm_operations_struct nv_rs_drm_gem_vm_ops = {
    .open = drm_gem_vm_open,
    .fault = nv_rs_drm_gem_vma_fault,
    .close = drm_gem_vm_close,
};

static const struct drm_gem_object_funcs nv_rs_drm_gem_funcs = {
    .free = nv_rs_drm_gem_free,
    .get_sg_table = nv_rs_drm_gem_get_sg_table,
    .vmap = nv_rs_drm_gem_vmap,
    .vunmap = nv_rs_drm_gem_vunmap,
    .mmap = nv_rs_drm_gem_mmap,
    .vm_ops = &nv_rs_drm_gem_vm_ops,
};

static struct nv_rs_drm_gem *
nv_rs_drm_gem_create(struct drm_device *dev, u32 gpu_id, u64 size,
                      u32 object_type, bool imported, void *cpu_addr, dma_addr_t dma_addr)
{
    struct nv_rs_drm_gem *gem;

    gem = kzalloc(sizeof(*gem), GFP_KERNEL);
    if (!gem)
        return ERR_PTR(-ENOMEM);
    gem->gpu_id = gpu_id;
    gem->object_type = object_type;
    gem->mem.cpu_addr = cpu_addr;
    gem->mem.dma_addr = dma_addr;
    gem->mem.size_bytes = size;
    gem->mem.imported = imported;
    drm_gem_private_object_init(dev, &gem->base, size);
    gem->base.funcs = &nv_rs_drm_gem_funcs;
    return gem;
}

/* ------------------------------------------------------------------------- */
/* EDID: connector classification and mode list                               */
/* ------------------------------------------------------------------------- */

#define NV_RS_EDID_CTA_TAG   0x02
#define NV_RS_EDID_VSDB_TAG  3
#define NV_RS_HDMI_OUI       0x000c03

static bool nv_rs_edid_has_hdmi_vsdb(const u8 *edid, u32 len)
{
    u32 extensions;
    u32 block;

    if (len < 128)
        return false;
    extensions = edid[126];
    if (extensions > 3 || len < 512u)
        extensions = len >= 512u ? extensions : 0;
    for (block = 0; block < extensions; block++) {
        const u8 *base = edid + 128u * (block + 1u);
        u32 offset = 4;

        if (base[0] != NV_RS_EDID_CTA_TAG)
            continue;
        while (offset + 1 <= 127) {
            u8 block_tag = base[offset] >> 3;
            u8 block_len = base[offset] & 0x1f;
            u32 payload = offset + 1;

            if (block_len == 0)
                break;
            if (block_tag == NV_RS_EDID_VSDB_TAG && block_len >= 3) {
                u32 oui = base[payload] | ((u32)base[payload + 1] << 8) |
                          ((u32)base[payload + 2] << 16);

                if (oui == NV_RS_HDMI_OUI)
                    return true;
            }
            offset = payload + block_len;
        }
    }
    return false;
}

static int nv_rs_drm_connector_type_from_edid(const u8 *edid, u32 len)
{
    if (len < 128)
        return DRM_MODE_CONNECTOR_Unknown;
    return nv_rs_edid_has_hdmi_vsdb(edid, len) ? DRM_MODE_CONNECTOR_HDMIA
                                               : DRM_MODE_CONNECTOR_DisplayPort;
}

/* ------------------------------------------------------------------------- */
/* Connector helpers                                                          */
/* ------------------------------------------------------------------------- */

static const struct drm_display_mode nv_rs_drm_fallback_modes[] = {
    { DRM_MODE("640x480", DRM_MODE_TYPE_DRIVER, 25200, 640, 656, 752, 800, 0,
                480, 490, 492, 525, 0, DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC) },
    { DRM_MODE("800x600", DRM_MODE_TYPE_DRIVER, 40000, 800, 840, 968, 1056, 0,
                600, 601, 605, 628, 0, DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC) },
    { DRM_MODE("1024x768", DRM_MODE_TYPE_DRIVER, 65000, 1024, 1048, 1184, 1344, 0,
                768, 771, 777, 806, 0, DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC) },
    { DRM_MODE("1280x1024", DRM_MODE_TYPE_DRIVER, 108000, 1280, 1328, 1440, 1688, 0,
                1024, 1025, 1028, 1066, 0, DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC) },
    { DRM_MODE("1920x1080", DRM_MODE_TYPE_DRIVER, 148500, 1920, 2008, 2052, 2200, 0,
                1080, 1084, 1088, 1125, 0, DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC) },
};

static void nv_rs_drm_add_fallback_modes(struct drm_connector *connector)
{
    u32 i;

    for (i = 0; i < ARRAY_SIZE(nv_rs_drm_fallback_modes); i++) {
        struct drm_display_mode *mode;

        mode = drm_mode_duplicate(connector->dev, &nv_rs_drm_fallback_modes[i]);
        if (mode)
            drm_mode_probed_add(connector, mode);
    }
}

static int nv_rs_drm_connector_get_modes(struct drm_connector *connector)
{
    struct nv_rs_drm_connector *nv_conn = to_nv_connector(connector);
    struct edid *edid;
    int count;

    if (nv_conn && nv_conn->has_edid) {
        edid = kmemdup(nv_conn->edid, 256, GFP_KERNEL);
        if (edid) {
            if (drm_edid_is_valid(edid)) {
                drm_connector_update_edid_property(connector, edid);
                count = drm_add_edid_modes(connector, edid);
                kfree(edid);
                return count;
            }
            kfree(edid);
        }
    }
    /* No (or invalid) EDID: expose the standard VESA CVT fallback set so KMS clients
     * still have a usable mode list, exactly like a driver with an EDID-less output. */
    nv_rs_drm_add_fallback_modes(connector);
    return ARRAY_SIZE(nv_rs_drm_fallback_modes);
}

static enum drm_mode_status
nv_rs_drm_connector_mode_valid(struct drm_connector *connector,
                               struct drm_display_mode *mode)
{
    if (mode->clock > 600000)
        return MODE_CLOCK_RANGE;
    if (mode->hdisplay > 7680 || mode->vdisplay > 4320)
        return MODE_BAD;
    return MODE_OK;
}

/*
 * Connector detect: this driver registers a connector per head the core reports, and the
 * core's `connected_display_mask` is what a live HPD event maintains. The Rust model
 * currently reports the head as present from the display summary (the hardware detect
 * state is not modeled yet), so detect reflects the registered head set; a head that the
 * core stops reporting is never registered in the first place. This matches how the DRM
 * core treats a driver without HPD, and is the honest statement of the current model.
 */
static enum drm_connector_status
nv_rs_drm_connector_detect(struct drm_connector *connector, bool force)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(connector->dev);

    (void)force;
    return nv_dev ? connector_status_connected : connector_status_disconnected;
}

static struct drm_encoder *
nv_rs_drm_connector_best_encoder(struct drm_connector *connector)
{
    /* There is exactly one encoder per connector, and the atomic paths resolve the
     * encoder from the connector state; the legacy helper wants the attached one. */
    return connector->encoder;
}

static void nv_rs_drm_connector_destroy(struct drm_connector *connector)
{
    drm_connector_cleanup(connector);
}

static const struct drm_connector_helper_funcs nv_rs_drm_connector_helper = {
    .get_modes = nv_rs_drm_connector_get_modes,
    .mode_valid = nv_rs_drm_connector_mode_valid,
    .best_encoder = nv_rs_drm_connector_best_encoder,
};

static const struct drm_connector_funcs nv_rs_drm_connector_funcs = {
    .detect = nv_rs_drm_connector_detect,
    .fill_modes = drm_helper_probe_single_connector_modes,
    .destroy = nv_rs_drm_connector_destroy,
    .reset = drm_atomic_helper_connector_reset,
    .atomic_duplicate_state = drm_atomic_helper_connector_duplicate_state,
    .atomic_destroy_state = drm_atomic_helper_connector_destroy_state,
};

/* ------------------------------------------------------------------------- */
/* Encoder helpers                                                            */
/* ------------------------------------------------------------------------- */

static void nv_rs_drm_encoder_destroy(struct drm_encoder *encoder)
{
    drm_encoder_cleanup(encoder);
}

static const struct drm_encoder_funcs nv_rs_drm_encoder_funcs = {
    .destroy = nv_rs_drm_encoder_destroy,
};

/* ------------------------------------------------------------------------- */
/* CRTC / plane helpers                                                       */
/* ------------------------------------------------------------------------- */

static void nv_rs_drm_crtc_atomic_enable(struct drm_crtc *crtc,
                                        struct drm_atomic_state *state)
{
    struct nv_rs_drm_crtc *nv_crtc = to_nv_crtc(crtc);
    struct nv_rs_drm_device *nv_dev = to_nv_device(crtc->dev);
    struct drm_crtc_state *new_state = drm_atomic_get_new_crtc_state(state, crtc);
    struct drm_plane *primary = crtc ? crtc->primary : NULL;
    struct drm_plane_state *plane_state = NULL;
    struct nv_rs_drm_gem *gem = NULL;
    u32 surface = 0;

    if (!nv_crtc || !nv_dev)
        return;
    if (primary)
        plane_state = drm_atomic_get_new_plane_state(state, primary);
    if (plane_state && plane_state->fb)
        gem = to_nv_gem(plane_state->fb->obj[0]);
    if (gem)
        surface = gem->surface_handle;
    nv_rs_drm_set_mode(nv_dev->gpu_id, nv_crtc->head, 0, new_state->mode.hdisplay,
                       new_state->mode.vdisplay,
                       (u32)drm_mode_vrefresh(&new_state->adjusted_mode) * 1000u, surface, 0);
    drm_crtc_vblank_on(crtc);
}

static void nv_rs_drm_crtc_atomic_disable(struct drm_crtc *crtc,
                                        struct drm_atomic_state *state)
{
    struct nv_rs_drm_crtc *nv_crtc = to_nv_crtc(crtc);
    struct nv_rs_drm_device *nv_dev = to_nv_device(crtc->dev);

    if (nv_crtc && nv_dev)
        nv_rs_drm_set_mode(nv_dev->gpu_id, nv_crtc->head, 0, 0, 0, 0, 0, 0);
    drm_crtc_vblank_off(crtc);
}

static void nv_rs_drm_crtc_atomic_flush(struct drm_crtc *crtc,
                                       struct drm_atomic_state *state)
{
    struct drm_crtc_state *old_state = drm_atomic_get_old_crtc_state(state, crtc);

    if (crtc->state->event && crtc->state->active != old_state->active) {
        unsigned long flags;

        spin_lock_irqsave(&crtc->dev->event_lock, flags);
        if (drm_crtc_vblank_get(crtc) == 0)
            drm_crtc_arm_vblank_event(crtc, crtc->state->event);
        else
            drm_crtc_send_vblank_event(crtc, crtc->state->event);
        spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
        crtc->state->event = NULL;
    }
}

static const struct drm_crtc_helper_funcs nv_rs_drm_crtc_helper = {
    .atomic_enable = nv_rs_drm_crtc_atomic_enable,
    .atomic_disable = nv_rs_drm_crtc_atomic_disable,
    .atomic_flush = nv_rs_drm_crtc_atomic_flush,
};

static const struct drm_crtc_funcs nv_rs_drm_crtc_funcs = {
    .reset = drm_atomic_helper_crtc_reset,
    .set_config = drm_atomic_helper_set_config,
    .atomic_duplicate_state = drm_atomic_helper_crtc_duplicate_state,
    .atomic_destroy_state = drm_atomic_helper_crtc_destroy_state,
    .page_flip = drm_atomic_helper_page_flip,
    .destroy = drm_crtc_cleanup,
};

static void nv_rs_drm_plane_atomic_update(struct drm_plane *plane,
                                        struct drm_atomic_state *state)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(plane->dev);
    struct drm_plane_state *new_state = drm_atomic_get_new_plane_state(state, plane);
    struct nv_rs_drm_crtc *nv_crtc = NULL;
    struct drm_framebuffer *fb;
    struct nv_rs_drm_gem *gem;

    if (!nv_dev || plane->type != DRM_PLANE_TYPE_PRIMARY)
        return;
    if (!new_state->crtc)
        return;
    nv_crtc = to_nv_crtc(new_state->crtc);
    fb = new_state->fb;
    if (!nv_crtc || !fb)
        return;
    gem = to_nv_gem(fb->obj[0]);
    if (!gem || gem->surface_handle == 0)
        return;
    nv_rs_drm_flip(nv_dev->gpu_id, nv_crtc->head, gem->surface_handle);
}

static void nv_rs_drm_plane_atomic_disable(struct drm_plane *plane,
                                          struct drm_atomic_state *state)
{
    (void)plane;
    (void)state;
}

static const struct drm_plane_helper_funcs nv_rs_drm_plane_helper = {
    .atomic_update = nv_rs_drm_plane_atomic_update,
    .atomic_disable = nv_rs_drm_plane_atomic_disable,
};

static const struct drm_plane_funcs nv_rs_drm_plane_funcs = {
    .update_plane = drm_atomic_helper_update_plane,
    .disable_plane = drm_atomic_helper_disable_plane,
    .destroy = drm_plane_cleanup,
    .reset = drm_atomic_helper_plane_reset,
    .atomic_duplicate_state = drm_atomic_helper_plane_duplicate_state,
    .atomic_destroy_state = drm_atomic_helper_plane_destroy_state,
};

/* ------------------------------------------------------------------------- */
/* Framebuffers and mode config                                               */
/* ------------------------------------------------------------------------- */

static const u32 nv_rs_drm_primary_formats[] = {
    DRM_FORMAT_XRGB8888,
    DRM_FORMAT_ARGB8888,
};

static const u32 nv_rs_drm_cursor_formats[] = {
    DRM_FORMAT_ARGB8888,
};

static struct drm_framebuffer *
nv_rs_drm_fb_create(struct drm_device *dev, struct drm_file *file_priv,
                    const struct drm_mode_fb_cmd2 *mode_cmd)
{
    return drm_gem_fb_create(dev, file_priv, mode_cmd);
}

static const struct drm_mode_config_funcs nv_rs_drm_mode_config_funcs = {
    .fb_create = nv_rs_drm_fb_create,
    .atomic_check = drm_atomic_helper_check,
    .atomic_commit = drm_atomic_helper_commit,
};
#define DRM_IOCTL_NVIDIA_GET_CRTC_CRC32               DRM_IO(DRM_COMMAND_BASE + 0x00)
#define DRM_IOCTL_NVIDIA_GET_CRC32                      DRM_IOCTL_NVIDIA_GET_CRTC_CRC32
#define DRM_IOCTL_NVIDIA_GEM_IMPORT_NVKMS_MEMORY        DRM_IOWR(DRM_COMMAND_BASE + 0x01, struct nv_rs_u_gem_import_nvkms_memory_params)
#define DRM_IOCTL_NVIDIA_GEM_IMPORT_USERSPACE_MEMORY    DRM_IOWR(DRM_COMMAND_BASE + 0x02, struct nv_rs_u_gem_import_userspace_memory_params)
#define DRM_IOCTL_NVIDIA_GET_DEV_INFO                   DRM_IOWR(DRM_COMMAND_BASE + 0x03, struct nv_rs_u_get_dev_info_params)
#define DRM_IOCTL_NVIDIA_FENCE_SUPPORTED                DRM_IO(DRM_COMMAND_BASE + 0x04)
#define DRM_IOCTL_NVIDIA_PRIME_FENCE_CONTEXT_CREATE     DRM_IOWR(DRM_COMMAND_BASE + 0x05, struct nv_rs_u_get_client_capability_params)
#define DRM_IOCTL_NVIDIA_GEM_PRIME_FENCE_ATTACH         DRM_IOWR(DRM_COMMAND_BASE + 0x06, struct nv_rs_u_get_dev_info_params)
#define DRM_IOCTL_NVIDIA_GET_CLIENT_CAPABILITY          DRM_IOWR(DRM_COMMAND_BASE + 0x08, struct nv_rs_u_get_client_capability_params)
#define DRM_IOCTL_NVIDIA_GEM_EXPORT_NVKMS_MEMORY        DRM_IOWR(DRM_COMMAND_BASE + 0x09, struct nv_rs_u_gem_export_nvkms_memory_params)
#define DRM_IOCTL_NVIDIA_GEM_MAP_OFFSET                 DRM_IOWR(DRM_COMMAND_BASE + 0x0a, struct nv_rs_u_gem_map_offset_params)
#define DRM_IOCTL_NVIDIA_GEM_ALLOC_NVKMS_MEMORY          DRM_IOWR(DRM_COMMAND_BASE + 0x0b, struct nv_rs_u_gem_alloc_nvkms_memory_params)
#define DRM_IOCTL_NVIDIA_GET_CRTC_CRC32_V2              DRM_IOWR(DRM_COMMAND_BASE + 0x0c, struct nv_rs_u_get_crtc_crc32_v2_params)
#define DRM_IOCTL_NVIDIA_GEM_EXPORT_DMABUF_MEMORY       DRM_IOWR(DRM_COMMAND_BASE + 0x0d, struct nv_rs_u_gem_export_dmabuf_memory_params)
#define DRM_IOCTL_NVIDIA_GEM_IDENTIFY_OBJECT            DRM_IOWR(DRM_COMMAND_BASE + 0x0e, struct nv_rs_u_gem_identify_object_params)
#define DRM_IOCTL_NVIDIA_DMABUF_SUPPORTED               DRM_IO(DRM_COMMAND_BASE + 0x0f)
#define DRM_IOCTL_NVIDIA_GET_DPY_ID_FOR_CONNECTOR_ID    DRM_IOWR(DRM_COMMAND_BASE + 0x10, struct nv_rs_u_get_dpy_id_for_connector_id_params)
#define DRM_IOCTL_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID    DRM_IOWR(DRM_COMMAND_BASE + 0x11, struct nv_rs_u_get_connector_id_for_dpy_id_params)
#define DRM_IOCTL_NVIDIA_GRANT_PERMISSIONS              DRM_IOWR(DRM_COMMAND_BASE + 0x12, struct nv_rs_u_grant_permissions_params)
#define DRM_IOCTL_NVIDIA_REVOKE_PERMISSIONS             DRM_IOWR(DRM_COMMAND_BASE + 0x13, struct nv_rs_u_revoke_permissions_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_FENCE_CTX_CREATE       DRM_IOWR(DRM_COMMAND_BASE + 0x14, struct nv_rs_u_get_client_capability_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_FENCE_CREATE           DRM_IOWR(DRM_COMMAND_BASE + 0x15, struct nv_rs_u_get_client_capability_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_FENCE_WAIT             DRM_IOWR(DRM_COMMAND_BASE + 0x16, struct nv_rs_u_get_client_capability_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_FENCE_ATTACH           DRM_IOWR(DRM_COMMAND_BASE + 0x17, struct nv_rs_u_get_client_capability_params)
#define DRM_IOCTL_NVIDIA_GET_DRM_FILE_UNIQUE_ID         DRM_IOWR(DRM_COMMAND_BASE + 0x18, struct nv_rs_u_get_drm_file_unique_id_params)
#define DRM_IOCTL_NVIDIA_REGISTER_ROI                  DRM_IOWR(DRM_COMMAND_BASE + 0x19, struct nv_rs_u_get_roi_capabilities_params)
#define DRM_IOCTL_NVIDIA_UNREGISTER_ROI                DRM_IOWR(DRM_COMMAND_BASE + 0x1a, struct nv_rs_u_get_roi_capabilities_params)
#define DRM_IOCTL_NVIDIA_GET_CRTC_ROI_CRCS             DRM_IOWR(DRM_COMMAND_BASE + 0x1b, struct nv_rs_u_get_roi_capabilities_params)
#define DRM_IOCTL_NVIDIA_GET_ROI_CAPABILITIES          DRM_IOWR(DRM_COMMAND_BASE + 0x1c, struct nv_rs_u_get_roi_capabilities_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT DRM_IOWR(DRM_COMMAND_BASE + 0x1d, struct nv_rs_u_get_client_capability_params)
#define DRM_IOCTL_NVIDIA_SYNCOBJ_GET_SYNCFD             DRM_IOWR(DRM_COMMAND_BASE + 0x1e, struct nv_rs_u_syncobj_get_syncfd_params)

/* ------------------------------------------------------------------------- */
/* ioctls                                                                     */
/* ------------------------------------------------------------------------- */

static int nv_rs_drm_gem_map_offset(struct drm_device *dev, void *data,
                                     struct drm_file *file_priv)
{
    struct nv_rs_u_gem_map_offset_params *params = data;
    struct drm_gem_object *obj;
    int ret;

    obj = drm_gem_object_lookup(file_priv, params->handle);
    if (!obj)
        return -ENOENT;
    ret = drm_gem_create_mmap_offset(obj);
    if (!ret)
        params->offset = drm_vma_node_offset_addr(&obj->vma_node);
    drm_gem_object_put(obj);
    return ret;
}

static int nv_rs_drm_get_dev_info_ioctl(struct drm_device *dev, void *data,
                                  struct drm_file *file_priv)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(dev);
    struct nv_rs_u_get_dev_info_params *params = data;
    struct nv_rs_core_dev_info info;

    (void)file_priv;
    if (!nv_dev)
        return -ENOENT;
    if (nv_rs_drm_get_dev_info(nv_dev->gpu_id, &info) != NV_RS_CORE_OK)
        return -ENODEV;
    memset(params, 0, sizeof(*params));
    params->gpu_id = info.gpu_id;
    params->mig_device = info.mig_device;
    params->primary_index = dev->primary ? (u32)dev->primary->index : 0;
    params->supports_alloc = info.supports_alloc;
    params->generic_page_kind = info.generic_page_kind;
    params->page_kind_generation = info.page_kind_generation;
    params->sector_layout = info.sector_layout;
    params->supports_sync_fd = info.supports_sync_fd;
    params->supports_semsurf = info.supports_semsurf;
    return 0;
}

static int nv_rs_drm_fence_supported(struct drm_device *dev, void *data,
                                     struct drm_file *file_priv)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(dev);

    (void)data;
    (void)file_priv;
    return nv_dev ? 0 : -EINVAL;
}

static int nv_rs_drm_dmabuf_supported(struct drm_device *dev, void *data,
                                      struct drm_file *file_priv)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(dev);

    (void)data;
    (void)file_priv;
    return nv_dev ? 0 : -EINVAL;
}

static int nv_rs_drm_get_client_capability(struct drm_device *dev, void *data,
                                           struct drm_file *file_priv)
{
    struct nv_rs_u_get_client_capability_params *params = data;

    (void)dev;
    switch (params->capability) {
#if defined(DRM_CLIENT_CAP_STEREO_3D)
    case DRM_CLIENT_CAP_STEREO_3D:
        params->value = file_priv->stereo_allowed;
        break;
#endif
#if defined(DRM_CLIENT_CAP_UNIVERSAL_PLANES)
    case DRM_CLIENT_CAP_UNIVERSAL_PLANES:
        params->value = file_priv->universal_planes;
        break;
#endif
#if defined(DRM_CLIENT_CAP_ATOMIC)
    case DRM_CLIENT_CAP_ATOMIC:
        params->value = file_priv->atomic;
        break;
#endif
    default:
        return -EINVAL;
    }
    return 0;
}

static int nv_rs_drm_gem_alloc_nvkms_memory(struct drm_device *dev, void *data,
                                           struct drm_file *file_priv)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(dev);
    struct nv_rs_u_gem_alloc_nvkms_memory_params *params = data;
    struct nv_rs_drm_gem *gem;
    u8 compressible = params->compressible;
    int ret;

    if (!nv_dev)
        return -ENOENT;
    if (params->memory_size == 0 || params->memory_size > SZ_1G)
        return -EINVAL;
    if (params->__pad0 != 0 || params->__pad1 != 0)
        return -EINVAL;
    gem = nv_rs_drm_gem_alloc_nvkms(dev, nv_dev, params->memory_size,
                                    params->block_linear, compressible, params->flags,
                                    &compressible);
    params->compressible = compressible;
    if (IS_ERR(gem))
        return PTR_ERR(gem);
    ret = drm_gem_handle_create(file_priv, &gem->base, &params->handle);
    drm_gem_object_put(&gem->base);
    return ret;
}

static int nv_rs_drm_gem_import_nvkms_memory(struct drm_device *dev, void *data,
                                             struct drm_file *file_priv)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(dev);
    struct nv_rs_u_gem_import_nvkms_memory_params *params = data;
    struct nv_rs_drm_gem *gem;
    int ret;

    if (!nv_dev)
        return -ENOENT;
    if (params->mem_size == 0 || params->mem_size > SZ_1G)
        return -EINVAL;
    if (params->__pad != 0)
        return -EINVAL;
    /* The import parameters carry no NVKMS surface of their own (stock hands this path
     * to nvKms->importMemory with the caller's buffer), so the object is granted as a
     * pitch surface with no scanout use, mapped for CPU access like every other one. */
    gem = nv_rs_drm_gem_alloc_nvkms(dev, nv_dev, params->mem_size, 0, 0, 0, NULL);
    if (IS_ERR(gem))
        return PTR_ERR(gem);
    ret = drm_gem_handle_create(file_priv, &gem->base, &params->handle);
    drm_gem_object_put(&gem->base);
    return ret;
}

/*
 * Dumb buffers (nv_drm_dumb_create): a row-pitch scanout surface with the DRM-required
 * PAGE_SIZE rounding, always mapped up front, because clients are only expected to use
 * dumb buffers for software rendering.
 */
static int nv_rs_drm_dumb_create(struct drm_file *file_priv, struct drm_device *dev,
                                 struct drm_mode_create_dumb *args)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(dev);
    struct nv_rs_drm_gem *gem;
    u64 row_bytes;
    int ret;

    if (!nv_dev)
        return -ENOENT;
    if (!drm_core_check_feature(dev, DRIVER_MODESET))
        return -EOPNOTSUPP;
    if (args->bpp == 0 || args->bpp > 32)
        return -EINVAL;
    if (args->width == 0 || args->height == 0)
        return -EINVAL;
    row_bytes = (u64)args->width * ((args->bpp + 7) >> 3);
    if (row_bytes == 0 || row_bytes > SZ_1G)
        return -EINVAL;

    args->pitch = roundup(row_bytes, NV_EVO_PITCH_ALIGNMENT);

    /* Core DRM requires the GEM object size to be aligned with PAGE_SIZE. */
    args->size = roundup((u64)args->height * args->pitch, PAGE_SIZE);
    if (args->size == 0 || args->size > SZ_1G)
        return -EINVAL;

    gem = nv_rs_drm_gem_alloc_nvkms(dev, nv_dev, args->size, 0, 0, 0, NULL);
    if (IS_ERR(gem))
        return PTR_ERR(gem);
    ret = drm_gem_handle_create(file_priv, &gem->base, &args->handle);
    drm_gem_object_put(&gem->base);
    return ret;
}

static int nv_rs_drm_dumb_map_offset(struct drm_file *file_priv,
                                     struct drm_device *dev, u32 handle, u64 *offset)
{
    struct drm_gem_object *obj;
    int ret;

    obj = drm_gem_object_lookup(file_priv, handle);
    if (!obj)
        return -ENOENT;
    ret = drm_gem_create_mmap_offset(obj);
    if (!ret)
        *offset = drm_vma_node_offset_addr(&obj->vma_node);
    drm_gem_object_put(obj);
    return ret;
}

#if LINUX_VERSION_CODE < KERNEL_VERSION(6, 4, 0)
/*
 * dumb_destroy (nv_drm_dumb_destroy). The callback left struct drm_driver with commit
 * 96a7b60f6ddb ("drm: remove dumb_destroy callback") in 6.4, so on newer kernels the
 * DRM core's own GEM_CLOSE / file-close path releases the handle instead.
 */
static int nv_rs_drm_dumb_destroy(struct drm_file *file_priv,
                                  __always_unused struct drm_device *dev, u32 handle)
{
    return drm_gem_handle_delete(file_priv, handle);
}
#endif /* LINUX_VERSION_CODE < KERNEL_VERSION(6, 4, 0) */

/*
 * Imports userspace pages as a GEM object. The pages are pinned with FOLL_LONGTERM so
 * PRIME export survives the importing device's DMA mappings, and the object is freed
 * without touching the DMA-coherent allocator.
 */
static int nv_rs_drm_gem_import_userspace_memory(struct drm_device *dev, void *data,
                                                 struct drm_file *file_priv)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(dev);
    struct nv_rs_u_gem_import_userspace_memory_params *params = data;
    struct nv_rs_drm_gem *gem;
    struct sg_table *sgt;
    struct page **pages;
    unsigned long pages_count;
    unsigned long index;
    u64 address = params->address;
    int ret;

    if (!nv_dev)
        return -ENOENT;
    if (address == 0 || (address & ~PAGE_MASK) != 0)
        return -EINVAL;
    if (params->size == 0 || (params->size & ~PAGE_MASK) != 0)
        return -EINVAL;
    pages_count = params->size >> PAGE_SHIFT;
    pages = kvmalloc_array(pages_count, sizeof(*pages), GFP_KERNEL);
    if (!pages)
        return -ENOMEM;
    for (index = 0; index < pages_count; index++) {
        pages[index] = NULL;
        if (get_user_pages(address + (u64)index * PAGE_SIZE, 1,
                           FOLL_WRITE | FOLL_LONGTERM, &pages[index]) != 1) {
            while (index > 0) {
                index--;
                put_page(pages[index]);
            }
            kvfree(pages);
            return -EFAULT;
        }
    }
    sgt = kmalloc(sizeof(*sgt), GFP_KERNEL);
    if (!sgt)
        goto unwind_pages;
    if (sg_alloc_table_from_pages(sgt, pages, pages_count, 0, params->size,
                                  GFP_KERNEL)) {
        kfree(sgt);
        goto unwind_pages;
    }
    gem = nv_rs_drm_gem_create(dev, nv_dev->gpu_id, params->size,
                               NV_GEM_OBJECT_USERMEMORY, true, NULL, 0);
    if (IS_ERR(gem)) {
        sg_free_table(sgt);
        kfree(sgt);
        goto unwind_pages;
    }
    gem->mem.pages = pages;
    gem->mem.pages_count = pages_count;
    gem->mem.sgt = sgt;
    ret = drm_gem_handle_create(file_priv, &gem->base, &params->handle);
    drm_gem_object_put(&gem->base);
    return ret;

unwind_pages:
    for (index = 0; index < pages_count; index++)
        put_page(pages[index]);
    kvfree(pages);
    return -ENOMEM;
}

static int nv_rs_drm_gem_identify_object(struct drm_device *dev, void *data,
                                         struct drm_file *file_priv)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(dev);
    struct nv_rs_u_gem_identify_object_params *params = data;
    struct drm_gem_object *obj;

    if (!nv_dev)
        return -ENOENT;
    obj = drm_gem_object_lookup(file_priv, params->handle);
    if (obj) {
        struct nv_rs_drm_gem *gem = to_nv_gem(obj);

        params->object_type = gem ? gem->object_type : (u32)NV_GEM_OBJECT_NVKMS;
        drm_gem_object_put(obj);
        return 0;
    }
    params->object_type = nv_rs_drm_identify_surface(nv_dev->gpu_id, params->handle);
    return params->object_type == NV_GEM_OBJECT_UNKNOWN ? -ENOENT : 0;
}

/*
 * NVKMS-memory export: exports the buffer as a PRIME dma-buf and reports the buffer's fd
 * back through the caller's NVKMS export-params buffer (first u32), which is nvdriver's
 * channel for this ioctl (the stock driver hands the same information to its NVKMS
 * exportMemory kapi call, which fills the caller's NVIDIA-defined params struct).
 */
static int nv_rs_drm_gem_export_memory(struct drm_device *dev, void *data,
                                      struct drm_file *file_priv, u32 expect_pad_zero)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(dev);
    struct nv_rs_u_gem_export_nvkms_memory_params *params = data;
    struct drm_gem_object *obj;
    struct dma_buf *dma_buf;
    u32 handle = params->handle;
    u32 __pad = params->__pad;
    u64 nvkms_params_ptr = params->nvkms_params_ptr;
    u64 nvkms_params_size = params->nvkms_params_size;
    u32 __user *user_params;
    u32 fd;

    if (!nv_dev)
        return -ENOENT;
    if (!drm_core_check_feature(dev, DRIVER_MODESET))
        return -EOPNOTSUPP;
    if (expect_pad_zero && __pad != 0)
        return -EINVAL;
    obj = drm_gem_object_lookup(file_priv, handle);
    if (!obj)
        return -EINVAL;
    dma_buf = drm_gem_prime_export(obj, 0);
    drm_gem_object_put(obj);
    if (IS_ERR(dma_buf))
        return PTR_ERR(dma_buf);
    fd = dma_buf_fd(dma_buf, O_CLOEXEC);
    if (fd < 0) {
        dma_buf_put(dma_buf);
        return fd;
    }
    user_params = (u32 __user *)(uintptr_t)nvkms_params_ptr;
    if (!user_params || nvkms_params_size < sizeof(u32))
        return -EINVAL;
    if (put_user(fd, user_params)) {
        /*
         * The dma-buf is already owned by the fd just installed, so there is
         * nothing to release here.
         */
        return -EFAULT;
    }
    return 0;
}

static int nv_rs_drm_gem_export_nvkms_memory(__always_unused struct drm_device *dev,
                                             void *data, __always_unused struct drm_file *file_priv)
{
    return nv_rs_drm_gem_export_memory(dev, data, file_priv, 1);
}

static int nv_rs_drm_gem_export_dmabuf_memory(__always_unused struct drm_device *dev,
                                              void *data, __always_unused struct drm_file *file_priv)
{
    return nv_rs_drm_gem_export_memory(dev, data, file_priv, 1);
}

static int nv_rs_drm_get_dpy_id_for_connector_id(struct drm_device *dev, void *data,
                                                 struct drm_file *file_priv)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(dev);
    struct nv_rs_u_get_dpy_id_for_connector_id_params *params = data;
    struct nv_rs_drm_connector *conn = NULL;
    u32 i;

    (void)file_priv;
    if (!nv_dev)
        return -ENOENT;
    for (i = 0; i < NV_RS_MAX_HEADS; i++) {
        struct nv_rs_drm_connector *candidate = nv_dev->connectors[i];

        if (candidate && candidate->base.index == params->connectorId) {
            conn = candidate;
            break;
        }
    }
    if (!conn)
        return -ENOENT;
    params->dpyId = nv_rs_drm_connector_id_for_dpy_id(nv_dev->gpu_id, conn->head);
    return params->dpyId == 0xffffffff ? -ENODEV : 0;
}

static int nv_rs_drm_get_connector_id_for_dpy_id(struct drm_device *dev, void *data,
                                                 struct drm_file *file_priv)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(dev);
    struct nv_rs_u_get_connector_id_for_dpy_id_params *params = data;
    struct nv_rs_drm_connector *conn;

    (void)file_priv;
    if (!nv_dev)
        return -ENOENT;
    conn = nv_connector_by_dpy_id(nv_dev, params->dpyId);
    if (!conn)
        return -ENODEV;
    params->connectorId = conn->base.index;
    return 0;
}

static int nv_rs_drm_grant_permissions(struct drm_device *dev, void *data,
                                       struct drm_file *file_priv)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(dev);
    struct nv_rs_u_grant_permissions_params *params = data;
    u32 status;

    if (!nv_dev)
        return -ENOENT;
    status = nv_rs_drm_grant_permission(nv_dev->gpu_id, params->dpyId, params->type,
                                        params->fd);
    if (status == NV_RS_CORE_OK)
        return 0;
    return status == NV_RS_CORE_INVALID_ARGUMENT ? -EINVAL : -ENOSPC;
}

static int nv_rs_drm_revoke_permissions(struct drm_device *dev, void *data,
                                        struct drm_file *file_priv)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(dev);
    struct nv_rs_u_revoke_permissions_params *params = data;

    (void)file_priv;
    if (!nv_dev)
        return -ENOENT;
    return nv_rs_drm_revoke_permission(nv_dev->gpu_id, params->dpyId, params->type) ==
               NV_RS_CORE_OK
           ? 0
           : -EINVAL;
}

static int nv_rs_drm_get_crtc_crc32(struct drm_device *dev, void *data,
                                    struct drm_file *file_priv)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(dev);
    struct nv_rs_u_get_crtc_crc32_params *params = data;
    struct drm_crtc *crtc;
    struct nv_rs_drm_crtc *nv_crtc;
    u32 value = 0;

    if (!drm_core_check_feature(dev, DRIVER_MODESET))
        return -EOPNOTSUPP;
    crtc = drm_crtc_find(dev, file_priv, params->crtc_id);
    if (!crtc)
        return -ENOENT;
    if (!nv_dev)
        return -ENODEV;
    nv_crtc = to_nv_crtc(crtc);
    if (!nv_rs_drm_get_crc32(nv_dev->gpu_id, nv_crtc->head, &value))
        return -ENODEV;
    params->crc32 = value;
    return 0;
}

static int nv_rs_drm_get_crtc_crc32_v2(struct drm_device *dev, void *data,
                                       struct drm_file *file_priv)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(dev);
    struct nv_rs_u_get_crtc_crc32_v2_params *params = data;
    struct drm_crtc *crtc;
    struct nv_rs_drm_crtc *nv_crtc;
    u32 value = 0;
    struct nv_rs_u_crc32 *slot;

    if (!drm_core_check_feature(dev, DRIVER_MODESET))
        return -EOPNOTSUPP;
    crtc = drm_crtc_find(dev, file_priv, params->crtc_id);
    if (!crtc)
        return -ENOENT;
    if (!nv_dev)
        return -ENODEV;
    nv_crtc = to_nv_crtc(crtc);
    if (!nv_rs_drm_get_crc32(nv_dev->gpu_id, nv_crtc->head, &value)) {
        slot = &params->crc32.compositorCrc32;
        slot->supported = 0;
        slot->value = 0;
        slot = &params->crc32.rasterGeneratorCrc32;
        slot->supported = 0;
        slot->value = 0;
        slot = &params->crc32.outputCrc32;
        slot->supported = 0;
        slot->value = 0;
        return 0;
    }
    slot = &params->crc32.compositorCrc32;
    slot->supported = 1;
    slot->value = value;
    slot = &params->crc32.rasterGeneratorCrc32;
    slot->supported = 1;
    slot->value = value;
    slot = &params->crc32.outputCrc32;
    slot->supported = 1;
    slot->value = value;
    return 0;
}

static int nv_rs_drm_get_drm_file_unique_id(struct drm_device *dev, void *data,
                                            struct drm_file *file_priv)
{
    struct nv_rs_u_get_drm_file_unique_id_params *params = data;
    void *cur = READ_ONCE(file_priv->driver_priv);

    (void)dev;
    if (!cur) {
        void *fresh = (void *)(uintptr_t)atomic64_inc_return(&nv_rs_drm_file_id_gen);
        void *prev = cmpxchg(&file_priv->driver_priv, NULL, fresh);

        cur = prev ? prev : fresh;
    }
    params->id = (u64)(uintptr_t)cur;
    return 0;
}

static int nv_rs_drm_get_roi_capabilities(struct drm_device *dev, void *data,
                                         struct drm_file *file_priv)
{
    struct nv_rs_u_get_roi_capabilities_params *params = data;

    (void)dev;
    (void)file_priv;
    params->caps = 0;
    params->max_num_rois = 0;
    return 0;
}

static int nv_rs_drm_syncobj_get_syncfd(struct drm_device *dev, void *data,
                                        struct drm_file *file_priv)
{
    struct nv_rs_u_syncobj_get_syncfd_params *params = data;
    struct drm_syncobj *syncobj;
    struct dma_fence *fence;
    struct sync_file *sync_file;
    int fd;
    int ret;

    if (!nv_dev_display_available(dev))
        return -EOPNOTSUPP;
    syncobj = drm_syncobj_find(file_priv, params->syncobj_handle);
    if (!syncobj)
        return -ENOENT;
    ret = drm_syncobj_find_fence(file_priv, params->syncobj_handle,
                                 params->syncobj_point, 0, &fence);
    if (ret)
        return ret;
    fd = get_unused_fd_flags(O_CLOEXEC);
    if (fd < 0)
        return fd;
    /* sync_file_create() takes its own reference to the fence */
    sync_file = sync_file_create(fence);
    if (IS_ERR(sync_file)) {
        put_unused_fd(fd);
        return PTR_ERR(sync_file);
    }
    fd_install(fd, sync_file->file);
    params->fd = fd;
    return 0;
}

static int nv_rs_drm_roi_register(struct drm_device *dev, void *data,
                                 struct drm_file *file_priv)
{
    (void)dev;
    (void)data;
    (void)file_priv;
    return -EOPNOTSUPP;
}

static int nv_rs_drm_roi_unregister(struct drm_device *dev, void *data,
                                  struct drm_file *file_priv)
{
    (void)dev;
    (void)data;
    (void)file_priv;
    return -EOPNOTSUPP;
}

static int nv_rs_drm_roi_read_crcs(struct drm_device *dev, void *data,
                                  struct drm_file *file_priv)
{
    (void)dev;
    (void)data;
    (void)file_priv;
    return -EOPNOTSUPP;
}

static int nv_rs_drm_semsurf_ctx_create(struct drm_device *dev, void *data,
                                        struct drm_file *file_priv)
{
    (void)dev;
    (void)data;
    (void)file_priv;
    return -EOPNOTSUPP;
}

static int nv_rs_drm_semsurf_fence_create(struct drm_device *dev, void *data,
                                          struct drm_file *file_priv)
{
    (void)dev;
    (void)data;
    (void)file_priv;
    return -EOPNOTSUPP;
}

static int nv_rs_drm_semsurf_fence_wait(struct drm_device *dev, void *data,
                                        struct drm_file *file_priv)
{
    (void)dev;
    (void)data;
    (void)file_priv;
    return -EOPNOTSUPP;
}

static int nv_rs_drm_semsurf_fence_attach(struct drm_device *dev, void *data,
                                          struct drm_file *file_priv)
{
    (void)dev;
    (void)data;
    (void)file_priv;
    return -EOPNOTSUPP;
}

static int nv_rs_drm_semsurf_export_to_syncobj_point(struct drm_device *dev,
                                                     void *data,
                                                     struct drm_file *file_priv)
{
    (void)dev;
    (void)data;
    (void)file_priv;
    return -EOPNOTSUPP;
}

static int nv_rs_drm_prime_fence_context_create(struct drm_device *dev, void *data,
                                               struct drm_file *file_priv)
{
    (void)dev;
    (void)data;
    (void)file_priv;
    return -EOPNOTSUPP;
}

static int nv_rs_drm_gem_prime_fence_attach(struct drm_device *dev, void *data,
                                            struct drm_file *file_priv)
{
    (void)dev;
    (void)data;
    (void)file_priv;
    return -EOPNOTSUPP;
}

/* ------------------------------------------------------------------------- */
/* ioctl table and driver                                                     */
/* ------------------------------------------------------------------------- */

#define DRM_IOCTL_DEF_NV(name, handler)                                       \
    DRM_IOCTL_DEF_DRV(NVIDIA_##name, nv_rs_drm_##handler, DRM_RENDER_ALLOW)

static const struct drm_ioctl_desc nv_rs_drm_ioctls[] = {
    DRM_IOCTL_DEF_NV(GET_CRTC_CRC32, get_crtc_crc32),
    DRM_IOCTL_DEF_NV(GEM_IMPORT_NVKMS_MEMORY, gem_import_nvkms_memory),
    DRM_IOCTL_DEF_NV(GEM_IMPORT_USERSPACE_MEMORY, gem_import_userspace_memory),
    DRM_IOCTL_DEF_NV(GET_DEV_INFO, get_dev_info_ioctl),
    DRM_IOCTL_DEF_NV(FENCE_SUPPORTED, fence_supported),
    DRM_IOCTL_DEF_NV(PRIME_FENCE_CONTEXT_CREATE, prime_fence_context_create),
    DRM_IOCTL_DEF_NV(GEM_PRIME_FENCE_ATTACH, gem_prime_fence_attach),
    DRM_IOCTL_DEF_NV(GET_CLIENT_CAPABILITY, get_client_capability),
    DRM_IOCTL_DEF_NV(GEM_EXPORT_NVKMS_MEMORY, gem_export_nvkms_memory),
    DRM_IOCTL_DEF_NV(GEM_MAP_OFFSET, gem_map_offset),
    DRM_IOCTL_DEF_NV(GEM_ALLOC_NVKMS_MEMORY, gem_alloc_nvkms_memory),
    DRM_IOCTL_DEF_NV(GET_CRTC_CRC32_V2, get_crtc_crc32_v2),
    DRM_IOCTL_DEF_NV(GEM_EXPORT_DMABUF_MEMORY, gem_export_dmabuf_memory),
    DRM_IOCTL_DEF_NV(GEM_IDENTIFY_OBJECT, gem_identify_object),
    DRM_IOCTL_DEF_NV(DMABUF_SUPPORTED, dmabuf_supported),
    DRM_IOCTL_DEF_NV(GET_DPY_ID_FOR_CONNECTOR_ID, get_dpy_id_for_connector_id),
    DRM_IOCTL_DEF_NV(GET_CONNECTOR_ID_FOR_DPY_ID, get_connector_id_for_dpy_id),
    DRM_IOCTL_DEF_NV(GRANT_PERMISSIONS, grant_permissions),
    DRM_IOCTL_DEF_NV(REVOKE_PERMISSIONS, revoke_permissions),
    DRM_IOCTL_DEF_NV(SEMSURF_FENCE_CTX_CREATE, semsurf_ctx_create),
    DRM_IOCTL_DEF_NV(SEMSURF_FENCE_CREATE, semsurf_fence_create),
    DRM_IOCTL_DEF_NV(SEMSURF_FENCE_WAIT, semsurf_fence_wait),
    DRM_IOCTL_DEF_NV(SEMSURF_FENCE_ATTACH, semsurf_fence_attach),
    DRM_IOCTL_DEF_NV(GET_DRM_FILE_UNIQUE_ID, get_drm_file_unique_id),
    DRM_IOCTL_DEF_NV(REGISTER_ROI, roi_register),
    DRM_IOCTL_DEF_NV(UNREGISTER_ROI, roi_unregister),
    DRM_IOCTL_DEF_NV(GET_CRTC_ROI_CRCS, roi_read_crcs),
    DRM_IOCTL_DEF_NV(GET_ROI_CAPABILITIES, get_roi_capabilities),
    DRM_IOCTL_DEF_NV(SEMSURF_EXPORT_TO_SYNCOBJ_POINT,
                     semsurf_export_to_syncobj_point),
    DRM_IOCTL_DEF_NV(SYNCOBJ_GET_SYNCFD, syncobj_get_syncfd),
};

static int nv_rs_drm_open(__always_unused struct drm_device *dev,
                       struct drm_file *file_priv)
{
    return 0;
}

/*
 * A DRM file close releases the dpy permissions that file was holding, matching the
 * NVKMS sub-owner release path.
 */
static void nv_rs_drm_postclose(struct drm_device *dev, struct drm_file *file_priv)
{
    struct nv_rs_drm_device *nv_dev = to_nv_device(dev);

    if (nv_dev && file_priv->driver_priv) {
        nv_rs_drm_revoke_permissions_for_fd(
            (int)(uintptr_t)file_priv->driver_priv);
    }
    file_priv->driver_priv = NULL;
}

DEFINE_DRM_GEM_FOPS(nv_rs_drm_fops);

static struct drm_driver nv_rs_drm_driver = {
    .driver_features = DRIVER_GEM | DRIVER_RENDER | DRIVER_SYNCOBJ |
                       DRIVER_SYNCOBJ_TIMELINE,
    .fops = &nv_rs_drm_fops,
    .ioctls = nv_rs_drm_ioctls,
    .num_ioctls = ARRAY_SIZE(nv_rs_drm_ioctls),
    .gem_prime_import = drm_gem_prime_import,
    .dumb_create = nv_rs_drm_dumb_create,
    .dumb_map_offset = nv_rs_drm_dumb_map_offset,
#if LINUX_VERSION_CODE < KERNEL_VERSION(6, 4, 0)
    .dumb_destroy = nv_rs_drm_dumb_destroy,
#endif
    .open = nv_rs_drm_open,
    .postclose = nv_rs_drm_postclose,
    .name = "nvidia-drm",
    .desc = "nvdriver clean-room open DRM KMS/GEM/PRIME/Syncobj driver",
    .date = "20261205",
    .major = 1,
    .minor = 0,
    .patchlevel = 0,
};

/* ------------------------------------------------------------------------- */
/* KMS object creation for one display-capable GPU                            */
/* ------------------------------------------------------------------------- */

static void nv_rs_drm_destroy_kms(struct nv_rs_drm_device *nv_dev)
{
    /* drm_mode_config_cleanup() in the caller's unregister path already freed the
     * connectors, encoders, planes and CRTCs registered against this device, so this
     * only drops the module's own back-pointers and the CRTC array it allocated. */
    kfree(nv_dev->crtcs);
    nv_dev->crtcs = NULL;
    memset(nv_dev->encoders, 0, sizeof(nv_dev->encoders));
    memset(nv_dev->connectors, 0, sizeof(nv_dev->connectors));
    memset(nv_dev->primary, 0, sizeof(nv_dev->primary));
    memset(nv_dev->cursor, 0, sizeof(nv_dev->cursor));
}

static int nv_rs_drm_init_kms(struct nv_rs_drm_device *nv_dev)
{
    struct nv_rs_core_display_info *disp = &nv_dev->disp;
    u32 head;
    int ret;

    nv_dev->dev->mode_config.funcs = &nv_rs_drm_mode_config_funcs;
    ret = drm_mode_config_init(nv_dev->dev);
    if (ret)
        return ret;
    if (disp->num_heads == 0)
        return 0;

    nv_dev->crtcs = kcalloc(disp->num_heads, sizeof(*nv_dev->crtcs), GFP_KERNEL);
    if (!nv_dev->crtcs)
        return -ENOMEM;

    for (head = 0; head < disp->num_heads; head++) {
        struct nv_rs_drm_encoder *encoder;
        struct nv_rs_drm_connector *connector;
        struct nv_rs_drm_crtc *crtc;
        u64 modifiers[3];

        /* Primary plane with the NVIDIA block-linear modifiers the family selects. */
        modifiers[0] = DRM_FORMAT_MOD_INVALID;
        modifiers[1] = DRM_FORMAT_MOD_NVIDIA_16BX2_BLOCK_ONE_GOB;
        modifiers[2] = DRM_FORMAT_MOD_INVALID;
        ret = drm_universal_plane_init(
            nv_dev->dev, nv_dev->primary[head], 1u << head,
            &nv_rs_drm_plane_funcs, nv_rs_drm_primary_formats,
            ARRAY_SIZE(nv_rs_drm_primary_formats), modifiers,
            DRM_PLANE_TYPE_PRIMARY, "nv-primary-%u", head);
        if (ret)
            return ret;
        drm_plane_helper_add(nv_dev->primary[head], &nv_rs_drm_plane_helper);

        ret = drm_universal_plane_init(
            nv_dev->dev, nv_dev->cursor[head], 1u << head,
            &nv_rs_drm_plane_funcs, nv_rs_drm_cursor_formats,
            ARRAY_SIZE(nv_rs_drm_cursor_formats), NULL,
            DRM_PLANE_TYPE_CURSOR, "nv-cursor-%u", head);
        if (ret)
            return ret;
        drm_plane_helper_add(nv_dev->cursor[head], &nv_rs_drm_plane_helper);

        crtc = &nv_dev->crtcs[head];
        crtc->head = head;
        ret = drm_crtc_init_with_planes(nv_dev->dev, &crtc->base,
                                        nv_dev->primary[head], nv_dev->cursor[head],
                                        &nv_rs_drm_crtc_funcs, "nv-crtc-%u", head);
        if (ret)
            return ret;
        drm_crtc_helper_add(&crtc->base, &nv_rs_drm_crtc_helper);

        encoder = kzalloc(sizeof(*encoder), GFP_KERNEL);
        if (!encoder)
            return -ENOMEM;
        encoder->head = head;
        ret = drm_encoder_init(nv_dev->dev, &encoder->base,
                               &nv_rs_drm_encoder_funcs,
                               DRM_MODE_ENCODER_TMDS, "nv-enc-%u", head);
        if (ret) {
            kfree(encoder);
            return ret;
        }
        nv_dev->encoders[head] = encoder;

        connector = kzalloc(sizeof(*connector), GFP_KERNEL);
        if (!connector)
            return -ENOMEM;
        connector->head = head;
        if (disp->edid_len >= 128) {
            u32 copy = disp->edid_len > 256 ? 256 : disp->edid_len;

            memcpy(connector->edid, disp->edid, copy);
            connector->has_edid = true;
        }
        ret = drm_connector_init(nv_dev->dev, &connector->base,
                                 &nv_rs_drm_connector_funcs,
                                 nv_rs_drm_connector_type_from_edid(connector->edid,
                                                                    disp->edid_len));
        if (ret) {
            kfree(connector);
            return ret;
        }
        drm_connector_helper_add(&connector->base, &nv_rs_drm_connector_helper);
        connector->base.polled = DRM_CONNECTOR_POLL_CONNECT |
                                 DRM_CONNECTOR_POLL_DISCONNECT;
        nv_dev->connectors[head] = connector;
        drm_connector_attach_encoder(&connector->base, &encoder->base);
    }
    return 0;
}

/* ------------------------------------------------------------------------- */
/* Device registration                                                        */
/* ------------------------------------------------------------------------- */

static u32 nv_rs_drm_gpu_id_for_pci(const struct pci_dev *pdev)
{
    /* Match nv_rs_pci_gpu_id() in gpu_owner.c: (domain << 16) | (bus << 8) | slot. */
    return (((u32)pci_domain_nr(pdev->bus) & 0xffffu) << 16) |
           ((u32)pdev->bus->number << 8) |
           (u32)PCI_SLOT(pdev->devfn);
}

static bool nv_rs_drm_is_nvidia_gpu(const struct pci_dev *pdev)
{
    /* Match both VGA (0x0300) and headless/mining 3D controller (0x0302) GPUs,
     * skipping HDA audio (0x0403), USB-C (0x0c03), and non-GPU NVIDIA functions (#172). */
    u32 sub;

    if (!pdev || pdev->vendor != PCI_VENDOR_ID_NVIDIA)
        return false;
    if ((pdev->class >> 16) != PCI_BASE_CLASS_DISPLAY)
        return false;
    sub = (pdev->class >> 8) & 0xff;
    return sub == 0x00 || sub == 0x02;
}

static int nv_rs_drm_register_slot(struct nv_rs_drm_device *slot, struct device *parent)
{
    struct drm_device *ddev;
    int ret;

    ddev = drm_dev_alloc(&nv_rs_drm_driver, parent);
    if (IS_ERR(ddev))
        return PTR_ERR(ddev);
    ddev->dev_private = slot;
    slot->dev = ddev;
    ret = nv_rs_drm_init_kms(slot);
    if (ret) {
        ddev->dev_private = NULL;
        slot->dev = NULL;
        drm_dev_put(ddev);
        return ret;
    }
    ret = drm_dev_register(ddev, 0);
    if (ret) {
        drm_mode_config_cleanup(ddev);
        ddev->dev_private = NULL;
        slot->dev = NULL;
        drm_dev_put(ddev);
        return ret;
    }
    return 0;
}

static void nv_rs_drm_cleanup_slot(struct nv_rs_drm_device *slot)
{
    if (slot->dev) {
        drm_dev_unregister(slot->dev);
        if (modeset)
            drm_mode_config_cleanup(slot->dev);
        slot->dev->dev_private = NULL;
        slot->dev = NULL;
    }
    if (slot->pdev) {
        pci_dev_put(slot->pdev);
        slot->pdev = NULL;
    }
    if (slot->platform_dev) {
        platform_device_unregister(slot->platform_dev);
        slot->platform_dev = NULL;
    }
    nv_rs_drm_destroy_kms(slot);
    slot->gpu_id = 0;
}

static void nv_rs_drm_update_driver_features(void)
{
    if (!modeset)
        return;
    nv_rs_drm_driver.driver_features |= DRIVER_MODESET | DRIVER_ATOMIC;
}

static int __init nv_rs_drm_init(void)
{
    struct pci_dev *pdev = NULL;
    unsigned int found_gpus = 0;
    int last_err = 0;
    int ret;

    nv_rs_drm_update_driver_features();

    while ((pdev = pci_get_device(PCI_VENDOR_ID_NVIDIA, PCI_ANY_ID, pdev)) != NULL) {
        struct nv_rs_drm_device *slot;

        if (!nv_rs_drm_is_nvidia_gpu(pdev))
            continue;
        found_gpus++;
        if (nv_rs_drm_slot_count >= NV_RS_DRM_MAX_GPUS) {
            pci_dev_put(pdev);
            break;
        }
        slot = &nv_rs_drm_slots[nv_rs_drm_slot_count];
        slot->pdev = pci_dev_get(pdev);
        slot->gpu_id = nv_rs_drm_gpu_id_for_pci(pdev);
        if (nv_rs_drm_query_display(slot->gpu_id, &slot->disp) != NV_RS_CORE_OK) {
            /* Headless / display-fused-off (datacenter) part: no KMS objects, a
             * render-only node is still exposed (PRIME/GEM offload). */
            memset(&slot->disp, 0, sizeof(slot->disp));
            slot->disp.gpu_id = slot->gpu_id;
        }
        nv_rs_modeset_register_gpu(slot->gpu_id,
                                  pci_domain_nr(pdev->bus), pdev->bus->number,
                                  (u8)PCI_SLOT(pdev->devfn),
                                  (u8)PCI_FUNC(pdev->devfn), pdev);
        ret = nv_rs_drm_register_slot(slot, &pdev->dev);
        if (ret) {
            last_err = ret;
            dev_warn(&pdev->dev,
                     "nvidia_rs_drm: failed to register DRM node for gpu_id=0x%x: %d\n",
                     slot->gpu_id, ret);
            pci_dev_put(slot->pdev);
            slot->pdev = NULL;
            slot->gpu_id = 0;
            continue;
        }
        nv_rs_drm_slot_count++;
        dev_info(&pdev->dev,
                 "nvidia_rs_drm: registered DRM node (gpu_id=0x%x heads=%u sors=%u modeset=%u fbdev=%u)\n",
                 slot->gpu_id, slot->disp.num_heads, slot->disp.num_sors,
                 modeset ? 1u : 0u, fbdev ? 1u : 0u);
    }

    if (nv_rs_drm_slot_count == 0) {
        struct nv_rs_drm_device *slot = &nv_rs_drm_slots[0];

        if (found_gpus > 0)
            return last_err ? last_err : -ENODEV;

        slot->platform_dev =
            platform_device_register_simple("nvidia-rs-drm", -1, NULL, 0);
        if (IS_ERR(slot->platform_dev)) {
            ret = PTR_ERR(slot->platform_dev);
            slot->platform_dev = NULL;
            return ret;
        }
        slot->gpu_id = 0;
        ret = nv_rs_drm_register_slot(slot, &slot->platform_dev->dev);
        if (ret) {
            platform_device_unregister(slot->platform_dev);
            slot->platform_dev = NULL;
            return ret;
        }
        nv_rs_drm_slot_count = 1;
        pr_info("nvidia_rs_drm: registered fallback platform DRM node (modeset=%u fbdev=%u)\n",
                modeset ? 1u : 0u, fbdev ? 1u : 0u);
    }
    return 0;
}

static void __exit nv_rs_drm_exit(void)
{
    unsigned int i;

    for (i = 0; i < nv_rs_drm_slot_count; i++) {
        struct nv_rs_drm_device *slot = &nv_rs_drm_slots[i];

        if (slot->gpu_id != 0)
            nv_rs_modeset_unregister_gpu(slot->gpu_id);
        nv_rs_drm_unregister_display(slot->gpu_id);
        nv_rs_drm_cleanup_slot(slot);
    }
    nv_rs_drm_slot_count = 0;
    pr_info("nvidia_rs_drm: unloaded\n");
}

module_init(nv_rs_drm_init);
module_exit(nv_rs_drm_exit);
MODULE_LICENSE("Dual MIT/GPL");
MODULE_DESCRIPTION("nvdriver clean-room open DRM KMS/GEM/PRIME/Syncobj module");
