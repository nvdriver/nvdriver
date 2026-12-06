/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_RM_CAPS_SHIM_H
#define NV_RS_RM_CAPS_SHIM_H

/* Capability fd validation matching 580.178.04 osRmCapAcquire / nv_cap_validate_and_dup_fd.
 * Retains a struct file reference via fget() until nv_rs_caps_release_token() drops it. */
#ifndef NV_RS_RM_CAPS_HOST_FIXTURE
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/types.h>
#endif

#define NV_RS_RM_CAP_SYS_SMC_CONFIG  2u
#define NV_RS_RM_CAP_SYS_SMC_MONITOR 3u

#ifndef NV_RS_CAP_MINOR_MIG_CONFIG
#define NV_RS_CAP_MINOR_MIG_CONFIG 1u
#endif
#ifndef NV_RS_CAP_MINOR_MIG_MONITOR
#define NV_RS_CAP_MINOR_MIG_MONITOR 2u
#endif

#define NV_RS_CAP_STATUS_OK                       0u
#define NV_RS_CAP_STATUS_INSUFFICIENT_PERMISSIONS 0x1bu
#define NV_RS_CAP_STATUS_INVALID_ARGUMENT         0x1fu
#define NV_RS_CAP_STATUS_NOT_SUPPORTED            0x56u

static inline u32 nv_rs_caps_acquire_fd(bool caps_ready,
                                        const struct file_operations *caps_fops,
                                        u32 cap_kind,
                                        u64 cap_descriptor,
                                        u64 *token_out)
{
    u32 expected_minor;
    s32 fd;
    struct file *file;
    struct inode *inode;

    if (token_out)
        *token_out = 0;

    switch (cap_kind) {
    case NV_RS_RM_CAP_SYS_SMC_CONFIG:
        expected_minor = NV_RS_CAP_MINOR_MIG_CONFIG;
        break;
    case NV_RS_RM_CAP_SYS_SMC_MONITOR:
        expected_minor = NV_RS_CAP_MINOR_MIG_MONITOR;
        break;
    default:
        return NV_RS_CAP_STATUS_INVALID_ARGUMENT;
    }

    if (!caps_ready || !caps_fops || !token_out)
        return NV_RS_CAP_STATUS_NOT_SUPPORTED;

    fd = (s32)cap_descriptor;
    if (fd < 0)
        return NV_RS_CAP_STATUS_INSUFFICIENT_PERMISSIONS;

    file = fget((unsigned int)fd);
    if (!file)
        return NV_RS_CAP_STATUS_INSUFFICIENT_PERMISSIONS;

    inode = file_inode(file);
    if (!inode || file->f_op != caps_fops || iminor(inode) != expected_minor) {
        fput(file);
        return NV_RS_CAP_STATUS_INSUFFICIENT_PERMISSIONS;
    }

    *token_out = (u64)(uintptr_t)file;
    return NV_RS_CAP_STATUS_OK;
}

static inline void nv_rs_caps_release_token(u64 token)
{
    if (token)
        fput((struct file *)(uintptr_t)token);
}

#endif
