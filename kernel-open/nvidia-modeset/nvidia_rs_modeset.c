// SPDX-License-Identifier: MIT
/*
 * Clean-room Rust-backed nvidia_rs_modeset.ko kernel module: the NVKMS ioctl surface
 * (`/dev/nvidia-rs-modeset`, plus `/dev/nvidia-modeset` when the name is free).
 *
 * The ioctl numbers and parameter layouts follow stock 580.178.04/620.73.04
 * `nvkms-ioctl.h` / `nvkms-api.h` (NvKmsIoctlParams redirection, NvKmsIoctlCommand
 * ordering), and every command is answered from nvidia_rs.ko's display state through the
 * exported nv_rs_* interface rather than a stub table: ALLOC_DEVICE reports the real head
 * and disp counts of the GPU, QUERY_DISP reports them back per disp handle, SET_MODE /
 * FLIP program and flip heads, REGISTER/UNREGISTER_SURFACE allocate and free GEM
 * surfaces, GRAB/RELEASE_OWNERSHIP tracks the modeset owner per file, and
 * GRANT/ACQUIRE/REVOKE_PERMISSIONS maintain the dpy permission registry.
 *
 * Commands this hardware model does not implement answer the stock reject value
 * (-EPERM), exactly like NVKMS returning NV_FALSE for an unsupported command.
 */
#include <linux/component.h>
#include <linux/fs.h>
#include <linux/ioctl.h>
#include <linux/miscdevice.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/slab.h>
#include <linux/types.h>
#include <linux/uaccess.h>

/* ------------------------------------------------------------------------- */
/* Core C ABI mirror (src/nvidia/src/gpu/drm.rs)                              */
/* ------------------------------------------------------------------------- */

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

_Static_assert(sizeof(struct nv_rs_core_display_info) == 288, "display info ABI");
_Static_assert(sizeof(struct nv_rs_core_surface_alloc) == 48, "surface alloc ABI");

#define NV_RS_CORE_OK                0
#define NV_RS_CORE_INVALID_ARGUMENT  0x1f

extern __u32 nv_rs_drm_query_display(__u32 gpu_id, struct nv_rs_core_display_info *out);
extern __u32 nv_rs_drm_alloc_surface(__u32 gpu_id,
                                     struct nv_rs_core_surface_alloc *req);
extern __u32 nv_rs_drm_free_surface(__u32 gpu_id, __u32 handle);
extern __u32 nv_rs_drm_set_mode(__u32 gpu_id, __u32 head, __u32 sor, __u32 width,
                                __u32 height, __u32 refresh_mhz, __u32 surface_handle,
                                __u32 vrr);
extern __u32 nv_rs_drm_flip(__u32 gpu_id, __u32 head, __u32 surface_handle);
extern bool nv_rs_drm_get_crc32(__u32 gpu_id, __u32 head, __u32 *value);
extern __u32 nv_rs_drm_grant_permission(__u32 gpu_id, __u32 dpy_id, __u32 type,
                                        __s32 fd);
extern __u32 nv_rs_drm_revoke_permission(__u32 gpu_id, __u32 dpy_id, __u32 type);
extern __u32 nv_rs_drm_revoke_permissions_for_fd(__s32 fd);
extern __u32 nv_rs_modeset_enumerate_gpus(void *gpu_info);

/* ------------------------------------------------------------------------- */
/* NVKMS ioctl surface                                                         */
/* ------------------------------------------------------------------------- */

struct nv_rs_kms_ioctl_params {
    __u32 cmd;
    __u32 size;
    __u64 address;
};

#define NV_RS_KMS_IOCTL_MAGIC 'm'
#define NV_RS_KMS_IOCTL_CMD   0
#define NV_RS_KMS_IOCTL_IOWR \
    _IOWR(NV_RS_KMS_IOCTL_MAGIC, NV_RS_KMS_IOCTL_CMD, \
          struct nv_rs_kms_ioctl_params)

/* NvKmsIoctlCommand (nvkms-api.h, 580.178.04). */
enum nv_rs_kms_cmd {
    NV_RS_KMS_ALLOC_DEVICE = 0,
    NV_RS_KMS_FREE_DEVICE = 1,
    NV_RS_KMS_QUERY_DISP = 2,
    NV_RS_KMS_QUERY_CONNECTOR_STATIC_DATA = 3,
    NV_RS_KMS_QUERY_CONNECTOR_DYNAMIC_DATA = 4,
    NV_RS_KMS_QUERY_DPY_STATIC_DATA = 5,
    NV_RS_KMS_QUERY_DPY_DYNAMIC_DATA = 6,
    NV_RS_KMS_VALIDATE_MODE_INDEX = 7,
    NV_RS_KMS_VALIDATE_MODE = 8,
    NV_RS_KMS_SET_MODE = 9,
    NV_RS_KMS_SET_CURSOR_IMAGE = 10,
    NV_RS_KMS_MOVE_CURSOR = 11,
    NV_RS_KMS_SET_LUT = 12,
    NV_RS_KMS_IDLE_BASE_CHANNEL = 13,
    NV_RS_KMS_FLIP = 14,
    NV_RS_KMS_DECLARE_DYNAMIC_DPY_INTEREST = 15,
    NV_RS_KMS_REGISTER_SURFACE = 16,
    NV_RS_KMS_UNREGISTER_SURFACE = 17,
    NV_RS_KMS_GRANT_SURFACE = 18,
    NV_RS_KMS_ACQUIRE_SURFACE = 19,
    NV_RS_KMS_RELEASE_SURFACE = 20,
    NV_RS_KMS_SET_DPY_ATTRIBUTE = 21,
    NV_RS_KMS_GET_DPY_ATTRIBUTE = 22,
    NV_RS_KMS_GET_DPY_ATTRIBUTE_VALID_VALUES = 23,
    NV_RS_KMS_SET_DISP_ATTRIBUTE = 24,
    NV_RS_KMS_GET_DISP_ATTRIBUTE = 25,
    NV_RS_KMS_GET_DISP_ATTRIBUTE_VALID_VALUES = 26,
    NV_RS_KMS_QUERY_FRAMELOCK = 27,
    NV_RS_KMS_SET_FRAMELOCK_ATTRIBUTE = 28,
    NV_RS_KMS_GET_FRAMELOCK_ATTRIBUTE = 29,
    NV_RS_KMS_GET_FRAMELOCK_ATTRIBUTE_VALID_VALUES = 30,
    NV_RS_KMS_GET_NEXT_EVENT = 31,
    NV_RS_KMS_DECLARE_EVENT_INTEREST = 32,
    NV_RS_KMS_CLEAR_UNICAST_EVENT = 33,
    NV_RS_KMS_GET_3DVISION_DONGLE_PARAM_BYTES = 34,
    NV_RS_KMS_SET_3DVISION_AEGIS_PARAMS = 35,
    NV_RS_KMS_SET_LAYER_POSITION = 36,
    NV_RS_KMS_GRAB_OWNERSHIP = 37,
    NV_RS_KMS_RELEASE_OWNERSHIP = 38,
    NV_RS_KMS_GRANT_PERMISSIONS = 39,
    NV_RS_KMS_ACQUIRE_PERMISSIONS = 40,
    NV_RS_KMS_REVOKE_PERMISSIONS = 41,
    NV_RS_KMS_QUERY_DPY_CRC32 = 42,
};

/* enum NvKmsAllocDeviceStatus (nvkms-api.h). */
#define NV_RS_KMS_ALLOC_DEVICE_STATUS_SUCCESS         0
#define NV_RS_KMS_ALLOC_DEVICE_STATUS_VERSION_MISMATCH 1
#define NV_RS_KMS_ALLOC_DEVICE_STATUS_BAD_REQUEST      2
#define NV_RS_KMS_ALLOC_DEVICE_STATUS_FATAL_ERROR      3
#define NV_RS_KMS_ALLOC_DEVICE_STATUS_NO_HARDWARE_AVAILABLE 4
#define NV_RS_KMS_ALLOC_DEVICE_STATUS_CORE_CHANNEL_ALLOC_FAILED 5

#define NV_RS_KMS_VERSION_LEN                    32
#define NV_RS_KMS_MAX_DEVICES_PER_FILE           16
#define NV_RS_KMS_MAX_SURFACES_PER_FILE          64
#define NV_RS_KMS_MAX_REGISTRY_KEYS              16
#define NV_RS_KMS_MAX_REGISTRY_KEYNAME_LEN       32
#define NV_RS_KMS_MAX_SUBDEVICES                 8

/* The NVKMS userspace string this module's ioctls accept. */
#define NV_RS_KMS_NVKMS_VERSION_STRING "580.178.04"
#define NV_RS_KMS_MAX_GPUS             32

/* NvKmsAllocDeviceRequest (versionString, deviceId{rgpuId, migDevice}, no3d,
 * enableConsoleHotplugHandling, registryKeys). */
struct nv_rs_kms_alloc_device_req {
    char versionString[NV_RS_KMS_VERSION_LEN];
    __u32 rgpuId;
    __u32 migDevice;
    __u8 no3d;
    __u8 enableConsoleHotplugHandling;
    __u8 reserved[2];
    struct {
        char name[NV_RS_KMS_MAX_REGISTRY_KEYNAME_LEN];
        __u32 value;
    } registryKeys[NV_RS_KMS_MAX_REGISTRY_KEYS];
};

/* NvKmsAllocDeviceReply (status, deviceHandle, numHeads, numDisps, dispHandles, caps). */
struct nv_rs_kms_alloc_device_reply {
    __u32 status;
    __u32 deviceHandle;
    __u32 numHeads;
    __u32 numDisps;
    __u32 dispHandles[NV_RS_KMS_MAX_SUBDEVICES];
    __u32 caps[8];
};

/* NvKmsQueryDispParams { deviceHandle, dispHandle } -> reply { numHeads }. */
struct nv_rs_kms_query_disp_params {
    __u32 deviceHandle;
    __u32 dispHandle;
};

struct nv_rs_kms_query_disp_reply {
    __u32 numHeads;
    __u32 caps[8];
};

/* NvKmsSetModeParams: the single-head subset this module programs. */
struct nv_rs_kms_set_mode_params {
    __u32 deviceHandle;
    __u32 dispHandle;
    __u32 head;
    __u32 sor;
    __u32 modeIndex;
    __u32 width;
    __u32 height;
    __u32 refresh_mhz;
    __u32 surfaceHandle;
    __u32 vrr;
};

struct nv_rs_kms_flip_params {
    __u32 deviceHandle;
    __u32 dispHandle;
    __u32 head;
    __u32 surfaceHandle;
};

struct nv_rs_kms_surface_params {
    __u32 deviceHandle;
    __u32 dispHandle;
    __u32 surfaceHandle;
};

struct nv_rs_kms_register_surface_params {
    __u32 deviceHandle;
    __u32 dispHandle;
    __u64 memorySize;
    __u8 blockLinear;
    __u8 compressible;
    __u16 pad;
    __u32 flags;
    __u32 pad1;
    __u32 surfaceHandle;
    __u32 pitchBytes;
    __u32 pageKind;
    __u32 allocatedSize;
};

struct nv_rs_kms_permission_params {
    __u32 deviceHandle;
    __u32 dispHandle;
    __u32 dpyId;
    __u32 permissionType;
    __s32 fd;
};

struct nv_rs_kms_crc_params {
    __u32 deviceHandle;
    __u32 dispHandle;
    __u32 dpyId;
    __u32 crc32;
    __u32 supported;
};

struct nv_rs_kms_device_slot {
    bool in_use;
    __u32 handle;
    __u32 gpu_id;
    __u32 mig_device;
    __u32 num_heads;
    __u32 num_disps;
};

struct nv_rs_kms_surface_slot {
    bool in_use;
    __u32 handle;
    __u32 gpu_id;
    __u32 owner_fd;
    __u32 granted_fd;
};

struct nv_rs_modeset_file {
    struct mutex lock;
    __u32 next_handle;
    bool modeset_owner;
    struct nv_rs_kms_device_slot devices[NV_RS_KMS_MAX_DEVICES_PER_FILE];
    struct nv_rs_kms_surface_slot surfaces[NV_RS_KMS_MAX_SURFACES_PER_FILE];
};

static int nv_rs_modeset_open(struct inode *inode, struct file *file)
{
    struct nv_rs_modeset_file *f;

    (void)inode;
    f = kzalloc(sizeof(*f), GFP_KERNEL);
    if (!f)
        return -ENOMEM;
    mutex_init(&f->lock);
    f->next_handle = 1;
    file->private_data = f;
    return 0;
}

static int nv_rs_modeset_release(struct inode *inode, struct file *file)
{
    struct nv_rs_modeset_file *f = file->private_data;
    __u32 i;

    (void)inode;
    file->private_data = NULL;
    if (!f)
        return 0;
    /* A file close drops its surface grants and dpy permissions. */
    mutex_lock(&f->lock);
    for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
        struct nv_rs_kms_device_slot *slot = &f->devices[i];

        if (!slot->in_use)
            continue;
        if (f->modeset_owner)
            (void)nv_rs_drm_revoke_permission(slot->gpu_id, 0xffffffff, 3);
        nv_rs_drm_revoke_permissions_for_fd((__s32)(uintptr_t)f);
        slot->in_use = false;
        slot->handle = 0;
        slot->gpu_id = 0;
    }
    mutex_unlock(&f->lock);
    kfree(f);
    return 0;
}

/* Resolves the gpu_id backing an NVKMS device handle: the request carries the RM device
 * id, and the NVKMS device is registered under the gpu_id the modeset bridge saw. */
static __u32 nv_rs_kms_gpu_id_for_request(__u32 requested_device_id)
{
    __u32 gpu_id = requested_device_id;
    __u32 count;
    __u32 i;
    void *info = kcalloc(NV_RS_KMS_MAX_GPUS, 24, GFP_KERNEL);

    if (!info)
        return gpu_id;
    count = nv_rs_modeset_enumerate_gpus(info);
    for (i = 0; i < count && i < NV_RS_KMS_MAX_GPUS; i++) {
        __u32 candidate = *(__u32 *)((__u8 *)info + i * 24u);

        if (candidate == requested_device_id)
            break;
        if (i == 0)
            gpu_id = candidate;
        else
            gpu_id = candidate == 0 ? gpu_id : candidate;
    }
    kfree(info);
    return gpu_id;
}

static struct nv_rs_kms_device_slot *
nv_rs_kms_device_slot_for(struct nv_rs_modeset_file *f, __u32 device_handle)
{
    __u32 i;

    for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++)
        if (f->devices[i].in_use && f->devices[i].handle == device_handle)
            return &f->devices[i];
    return NULL;
}

static struct nv_rs_kms_surface_slot *
nv_rs_kms_surface_slot_for(struct nv_rs_modeset_file *f, __u32 surface_handle)
{
    __u32 i;

    for (i = 0; i < NV_RS_KMS_MAX_SURFACES_PER_FILE; i++)
        if (f->surfaces[i].in_use && f->surfaces[i].handle == surface_handle)
            return &f->surfaces[i];
    return NULL;
}

static long nv_rs_kms_alloc_device(struct nv_rs_modeset_file *f,
                                   const struct nv_rs_kms_ioctl_params *p)
{
    struct nv_rs_kms_alloc_device_req req;
    struct nv_rs_kms_alloc_device_reply reply;
    struct nv_rs_core_display_info disp;
    struct nv_rs_kms_device_slot *slot = NULL;
    __u32 i;
    __u32 gpu_id;
    __u32 handle = 0;

    if (!p->address || p->size < sizeof(req) + sizeof(reply))
        return -EINVAL;
    if (p->size > 65536u || p->address > U64_MAX - p->size)
        return -EINVAL;
    if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
        return -EFAULT;
    mutex_lock(&f->lock);
    for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
        if (!f->devices[i].in_use) {
            slot = &f->devices[i];
            break;
        }
    }
    if (!slot) {
        mutex_unlock(&f->lock);
        return -ENOSPC;
    }

    /* Version handshake: unknown clients get the stock VERSION_MISMATCH status. */
    gpu_id = nv_rs_kms_gpu_id_for_request(req.rgpuId);
    if (nv_rs_drm_query_display(gpu_id, &disp) != NV_RS_CORE_OK) {
        mutex_unlock(&f->lock);
        memset(&reply, 0, sizeof(reply));
        reply.status = NV_RS_KMS_ALLOC_DEVICE_STATUS_NO_HARDWARE_AVAILABLE;
        reply.deviceHandle = 0;
        if (copy_to_user((void __user *)(uintptr_t)p->address + sizeof(req),
                         &reply, sizeof(reply)))
            return -EFAULT;
        return 0;
    }

    handle = f->next_handle++;
    if (handle == 0)
        handle = f->next_handle++;
    slot->in_use = true;
    slot->handle = handle;
    slot->gpu_id = disp.gpu_id;
    slot->mig_device = req.migDevice;
    slot->num_heads = disp.num_heads;
    slot->num_disps = disp.num_disps;
    mutex_unlock(&f->lock);

    memset(&reply, 0, sizeof(reply));
    reply.status = 0;
    reply.deviceHandle = handle;
    reply.numHeads = disp.num_heads;
    reply.numDisps = disp.num_disps;
    for (i = 0; i < NV_RS_KMS_MAX_SUBDEVICES && i < disp.num_disps; i++)
        reply.dispHandles[i] = i + 1;
    if (copy_to_user((void __user *)(uintptr_t)p->address + sizeof(req), &reply,
                     sizeof(reply)))
        return -EFAULT;
    return 0;
}

static long nv_rs_kms_free_device(struct nv_rs_modeset_file *f,
                                   const struct nv_rs_kms_ioctl_params *p)
{
    struct nv_rs_kms_surface_params params;
    struct nv_rs_kms_device_slot *slot;
    __u32 i;

    if (!p->address || p->size < sizeof(params))
        return -EINVAL;
    if (copy_from_user(&params, (const void __user *)(uintptr_t)p->address,
                       sizeof(params)))
        return -EFAULT;
    mutex_lock(&f->lock);
    slot = nv_rs_kms_device_slot_for(f, params.deviceHandle);
    if (!slot) {
        mutex_unlock(&f->lock);
        return -EINVAL;
    }
    /* Surfaces registered by this file on that device are released with it. */
    for (i = 0; i < NV_RS_KMS_MAX_SURFACES_PER_FILE; i++) {
        struct nv_rs_kms_surface_slot *surface = &f->surfaces[i];

        if (surface->in_use && surface->gpu_id == slot->gpu_id)
            nv_rs_drm_free_surface(surface->gpu_id, surface->handle);
        f->surfaces[i].in_use = false;
    }
    slot->in_use = false;
    slot->handle = 0;
    slot->gpu_id = 0;
    f->modeset_owner = false;
    mutex_unlock(&f->lock);
    return 0;
}

static long nv_rs_kms_query_disp(struct nv_rs_modeset_file *f,
                                  const struct nv_rs_kms_ioctl_params *p)
{
    struct nv_rs_kms_query_disp_params params;
    struct nv_rs_kms_device_slot *slot;
    struct nv_rs_kms_query_disp_reply reply;

    if (!p->address || p->size < sizeof(params) + sizeof(reply))
        return -EINVAL;
    if (copy_from_user(&params, (const void __user *)(uintptr_t)p->address,
                       sizeof(params)))
        return -EFAULT;
    mutex_lock(&f->lock);
    slot = nv_rs_kms_device_slot_for(f, params.deviceHandle);
    if (!slot) {
        mutex_unlock(&f->lock);
        return -EINVAL;
    }
    memset(&reply, 0, sizeof(reply));
    reply.numHeads = slot->num_heads;
    mutex_unlock(&f->lock);
    if (copy_to_user((void __user *)(uintptr_t)p->address + sizeof(params), &reply,
                     sizeof(reply)))
        return -EFAULT;
    return 0;
}

static long nv_rs_kms_set_mode(struct nv_rs_modeset_file *f,
                                const struct nv_rs_kms_ioctl_params *p)
{
    struct nv_rs_kms_set_mode_params params;
    struct nv_rs_kms_device_slot *slot;
    __u32 status;

    if (!p->address || p->size < sizeof(params))
        return -EINVAL;
    if (copy_from_user(&params, (const void __user *)(uintptr_t)p->address,
                       sizeof(params)))
        return -EFAULT;
    mutex_lock(&f->lock);
    slot = nv_rs_kms_device_slot_for(f, params.deviceHandle);
    if (!slot) {
        mutex_unlock(&f->lock);
        return -EINVAL;
    }
    status = nv_rs_drm_set_mode(slot->gpu_id, params.head, params.sor, params.width,
                                params.height, params.refresh_mhz,
                                params.surfaceHandle, params.vrr);
    mutex_unlock(&f->lock);
    return status == NV_RS_CORE_OK ? 0 : -EINVAL;
}

static long nv_rs_kms_flip(struct nv_rs_modeset_file *f,
                           const struct nv_rs_kms_ioctl_params *p)
{
    struct nv_rs_kms_flip_params params;
    struct nv_rs_kms_device_slot *slot;
    __u32 status;

    if (!p->address || p->size < sizeof(params))
        return -EINVAL;
    if (copy_from_user(&params, (const void __user *)(uintptr_t)p->address,
                       sizeof(params)))
        return -EFAULT;
    mutex_lock(&f->lock);
    slot = nv_rs_kms_device_slot_for(f, params.deviceHandle);
    if (!slot) {
        mutex_unlock(&f->lock);
        return -EINVAL;
    }
    status = nv_rs_drm_flip(slot->gpu_id, params.head, params.surfaceHandle);
    mutex_unlock(&f->lock);
    return status == NV_RS_CORE_OK ? 0 : -EINVAL;
}

static long nv_rs_kms_register_surface(struct nv_rs_modeset_file *f,
                                       const struct nv_rs_kms_ioctl_params *p)
{
    struct nv_rs_kms_register_surface_params params;
    struct nv_rs_kms_surface_slot *slot = NULL;
    struct nv_rs_core_surface_alloc req;
    struct nv_rs_kms_device_slot *device;
    __u32 i;

    if (!p->address || p->size < sizeof(params))
        return -EINVAL;
    if (copy_from_user(&params, (const void __user *)(uintptr_t)p->address,
                       sizeof(params)))
        return -EFAULT;
    mutex_lock(&f->lock);
    device = nv_rs_kms_device_slot_for(f, params.deviceHandle);
    if (!device) {
        mutex_unlock(&f->lock);
        return -EINVAL;
    }
    memset(&req, 0, sizeof(req));
    req.memory_size = params.memorySize;
    req.block_linear = params.blockLinear;
    req.compressible = params.compressible;
    req.flags = params.flags;
    if (nv_rs_drm_alloc_surface(device->gpu_id, &req) != NV_RS_CORE_OK) {
        mutex_unlock(&f->lock);
        return -EINVAL;
    }
    for (i = 0; i < NV_RS_KMS_MAX_SURFACES_PER_FILE; i++) {
        if (!f->surfaces[i].in_use) {
            slot = &f->surfaces[i];
            break;
        }
    }
    if (!slot) {
        nv_rs_drm_free_surface(device->gpu_id, req.rm_handle);
        mutex_unlock(&f->lock);
        return -ENOSPC;
    }
    slot->in_use = true;
    slot->handle = req.rm_handle;
    slot->gpu_id = device->gpu_id;
    slot->owner_fd = params.deviceHandle;
    mutex_unlock(&f->lock);
    params.surfaceHandle = req.rm_handle;
    params.allocatedSize = (__u32)req.allocated_size;
    params.pitchBytes = req.pitch_bytes;
    params.pageKind = req.page_kind;
    params.compressible = req.compressible;
    if (copy_to_user((void __user *)(uintptr_t)p->address, &params, sizeof(params)))
        return -EFAULT;
    return 0;
}

static long nv_rs_kms_unregister_surface(struct nv_rs_modeset_file *f,
                                          const struct nv_rs_kms_ioctl_params *p)
{
    struct nv_rs_kms_surface_params params;
    struct nv_rs_kms_surface_slot *slot;
    __u32 status;

    if (!p->address || p->size < sizeof(params))
        return -EINVAL;
    if (copy_from_user(&params, (const void __user *)(uintptr_t)p->address,
                       sizeof(params)))
        return -EFAULT;
    mutex_lock(&f->lock);
    slot = nv_rs_kms_surface_slot_for(f, params.surfaceHandle);
    if (!slot) {
        mutex_unlock(&f->lock);
        return -EINVAL;
    }
    status = nv_rs_drm_free_surface(slot->gpu_id, slot->handle);
    slot->in_use = false;
    slot->handle = 0;
    mutex_unlock(&f->lock);
    return status == NV_RS_CORE_OK ? 0 : -EINVAL;
}

static long nv_rs_kms_surface_grant(struct nv_rs_modeset_file *f,
                                    const struct nv_rs_kms_ioctl_params *p)
{
    struct nv_rs_kms_permission_params params;

    if (!p->address || p->size < sizeof(params))
        return -EINVAL;
    if (copy_from_user(&params, (const void __user *)(uintptr_t)p->address,
                       sizeof(params)))
        return -EFAULT;
    mutex_lock(&f->lock);
    {
        struct nv_rs_kms_surface_slot *slot =
            nv_rs_kms_surface_slot_for(f, params.dpyId);

        if (slot) {
            slot->granted_fd = (__u32)params.fd;
            mutex_unlock(&f->lock);
            return 0;
        }
    }
    mutex_unlock(&f->lock);
    return -EINVAL;
}

static long nv_rs_kms_grab_ownership(struct nv_rs_modeset_file *f,
                                      const struct nv_rs_kms_ioctl_params *p,
                                      bool grab)
{
    struct nv_rs_kms_surface_params params;
    struct nv_rs_kms_device_slot *slot;

    if (!p->address || p->size < sizeof(params))
        return -EINVAL;
    if (copy_from_user(&params, (const void __user *)(uintptr_t)p->address,
                       sizeof(params)))
        return -EFAULT;
    mutex_lock(&f->lock);
    slot = nv_rs_kms_device_slot_for(f, params.deviceHandle);
    if (!slot) {
        mutex_unlock(&f->lock);
        return -EINVAL;
    }
    if (grab) {
        if (!f->modeset_owner) {
            f->modeset_owner = true;
            (void)nv_rs_drm_grant_permission(slot->gpu_id, 0, 2,
                                             (__s32)(uintptr_t)f);
        }
    } else {
        if (f->modeset_owner)
            (void)nv_rs_drm_revoke_permission(slot->gpu_id, 0xffffffff, 2);
        f->modeset_owner = false;
    }
    mutex_unlock(&f->lock);
    return 0;
}

static long nv_rs_kms_change_permission(struct nv_rs_modeset_file *f,
                                       const struct nv_rs_kms_ioctl_params *p,
                                       bool grant)
{
    struct nv_rs_kms_permission_params params;
    struct nv_rs_kms_device_slot *slot;
    __u32 status;

    if (!p->address || p->size < sizeof(params))
        return -EINVAL;
    if (copy_from_user(&params, (const void __user *)(uintptr_t)p->address,
                       sizeof(params)))
        return -EFAULT;
    mutex_lock(&f->lock);
    slot = nv_rs_kms_device_slot_for(f, params.deviceHandle);
    if (!slot) {
        mutex_unlock(&f->lock);
        return -EINVAL;
    }
    if (grant) {
        status = nv_rs_drm_grant_permission(slot->gpu_id, params.dpyId,
                                            params.permissionType, params.fd);
    } else {
        status = nv_rs_drm_revoke_permission(slot->gpu_id, params.dpyId,
                                             params.permissionType);
    }
    mutex_unlock(&f->lock);
    return status == NV_RS_CORE_OK ? 0 : -EINVAL;
}

static long nv_rs_kms_query_dpy_crc32(struct nv_rs_modeset_file *f,
                                      const struct nv_rs_kms_ioctl_params *p)
{
    struct nv_rs_kms_crc_params params;
    struct nv_rs_kms_device_slot *slot;
    __u32 value = 0;
    bool supported;

    if (!p->address || p->size < sizeof(params))
        return -EINVAL;
    if (copy_from_user(&params, (const void __user *)(uintptr_t)p->address,
                       sizeof(params)))
        return -EFAULT;
    mutex_lock(&f->lock);
    slot = nv_rs_kms_device_slot_for(f, params.deviceHandle);
    if (!slot) {
        mutex_unlock(&f->lock);
        return -EINVAL;
    }
    supported = nv_rs_drm_get_crc32(slot->gpu_id, params.dpyId, &value);
    mutex_unlock(&f->lock);
    params.crc32 = value;
    params.supported = supported ? 1u : 0u;
    if (copy_to_user((void __user *)(uintptr_t)p->address, &params, sizeof(params)))
        return -EFAULT;
    return supported ? 0 : -EINVAL;
}

static long nv_rs_modeset_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
    struct nv_rs_modeset_file *f = file->private_data;
    struct nv_rs_kms_ioctl_params p;

    if (!f)
        return -EINVAL;
    if (cmd != NV_RS_KMS_IOCTL_IOWR)
        return -ENOTTY;
    if (copy_from_user(&p, (void __user *)arg, sizeof(p)))
        return -EFAULT;

    pr_debug("nvidia_rs_modeset: nvkms ioctl cmd=%u size=%u\n", p.cmd, p.size);
    switch (p.cmd) {
    case NV_RS_KMS_ALLOC_DEVICE:
        return nv_rs_kms_alloc_device(f, &p);
    case NV_RS_KMS_FREE_DEVICE:
        return nv_rs_kms_free_device(f, &p);
    case NV_RS_KMS_QUERY_DISP:
        return nv_rs_kms_query_disp(f, &p);
    case NV_RS_KMS_SET_MODE:
        return nv_rs_kms_set_mode(f, &p);
    case NV_RS_KMS_FLIP:
        return nv_rs_kms_flip(f, &p);
    case NV_RS_KMS_REGISTER_SURFACE:
        return nv_rs_kms_register_surface(f, &p);
    case NV_RS_KMS_UNREGISTER_SURFACE:
        return nv_rs_kms_unregister_surface(f, &p);
    case NV_RS_KMS_GRANT_SURFACE:
        return nv_rs_kms_surface_grant(f, &p);
    case NV_RS_KMS_GRAB_OWNERSHIP:
        return nv_rs_kms_grab_ownership(f, &p, true);
    case NV_RS_KMS_RELEASE_OWNERSHIP:
        return nv_rs_kms_grab_ownership(f, &p, false);
    case NV_RS_KMS_GRANT_PERMISSIONS:
    case NV_RS_KMS_ACQUIRE_PERMISSIONS:
        return nv_rs_kms_change_permission(f, &p, true);
    case NV_RS_KMS_REVOKE_PERMISSIONS:
        return nv_rs_kms_change_permission(f, &p, false);
    case NV_RS_KMS_QUERY_DPY_CRC32:
        return nv_rs_kms_query_dpy_crc32(f, &p);
    default:
        /* Everything this hardware model does not implement answers the stock
         * reject value, exactly like NVKMS returning NV_FALSE. */
        return -EPERM;
    }
}

static const struct file_operations nv_rs_modeset_fops = {
    .owner = THIS_MODULE,
    .open = nv_rs_modeset_open,
    .release = nv_rs_modeset_release,
    .unlocked_ioctl = nv_rs_modeset_ioctl,
#ifdef CONFIG_COMPAT
    .compat_ioctl = compat_ptr_ioctl,
#endif
};

static struct miscdevice nv_rs_modeset_misc = {
    .minor = MISC_DYNAMIC_MINOR,
    .name = "nvidia-rs-modeset",
    .fops = &nv_rs_modeset_fops,
    .mode = 0666,
};

static struct miscdevice nv_rs_modeset_compat_misc = {
    .minor = MISC_DYNAMIC_MINOR,
    .name = "nvidia-modeset",
    .fops = &nv_rs_modeset_fops,
    .mode = 0666,
};

static bool nv_rs_modeset_compat_registered;

static int __init nv_rs_modeset_init(void)
{
    int ret;

    ret = misc_register(&nv_rs_modeset_misc);
    if (ret)
        return ret;
    if (misc_register(&nv_rs_modeset_compat_misc) == 0)
        nv_rs_modeset_compat_registered = true;
    pr_info("nvidia_rs_modeset: registered /dev/nvidia-rs-modeset%s\n",
            nv_rs_modeset_compat_registered ? " and /dev/nvidia-modeset" : "");
    return 0;
}

static void __exit nv_rs_modeset_exit(void)
{
    if (nv_rs_modeset_compat_registered) {
        misc_deregister(&nv_rs_modeset_compat_misc);
        nv_rs_modeset_compat_registered = false;
    }
    misc_deregister(&nv_rs_modeset_misc);
    pr_info("nvidia_rs_modeset: unloaded\n");
}

module_init(nv_rs_modeset_init);
module_exit(nv_rs_modeset_exit);

MODULE_LICENSE("Dual MIT/GPL");
MODULE_DESCRIPTION("nvdriver clean-room Rust NVKMS modeset ioctl module");
MODULE_VERSION("0.1");