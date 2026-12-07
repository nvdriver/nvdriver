/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_RM_CAPS_SHIM_H
#define NV_RS_RM_CAPS_SHIM_H

/* Capability fd validation matching 580.178.04 osRmCapAcquire / nv_cap_validate_and_dup_fd.
 * Retains a struct file reference via fget() until nv_rs_caps_release_token() drops it. */
#ifndef NV_RS_RM_CAPS_HOST_FIXTURE
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/string.h>
#include <linux/types.h>
#else
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#endif

#define NV_RS_RM_CAP_SYS_SMC_CONFIG  2u
#define NV_RS_RM_CAP_SYS_SMC_MONITOR 3u

#ifndef NV_RS_CAP_MINOR_MIG_CONFIG
#define NV_RS_CAP_MINOR_MIG_CONFIG 1u
#endif
#ifndef NV_RS_CAP_MINOR_MIG_MONITOR
#define NV_RS_CAP_MINOR_MIG_MONITOR 2u
#endif

#define NV_RS_ESC_ROLLBACK_SMC_ALLOC 0xffffc639u

#define NV_RS_CAP_STATUS_OK                       0u
#define NV_RS_CAP_STATUS_INSUFFICIENT_PERMISSIONS 0x1bu
#define NV_RS_CAP_STATUS_INVALID_ARGUMENT         0x1fu
#define NV_RS_CAP_STATUS_NOT_SUPPORTED            0x56u

struct nv_rs_smc_alloc_track {
    u32 client;
    u32 object;
    u64 seq;
};

static inline u32 nv_rs_caps_read_u32_le(const u8 *p)
{
    return (u32)p[0] | ((u32)p[1] << 8) | ((u32)p[2] << 16) | ((u32)p[3] << 24);
}

static inline u64 nv_rs_caps_read_u64_le(const u8 *p)
{
    return (u64)p[0] | ((u64)p[1] << 8) | ((u64)p[2] << 16) | ((u64)p[3] << 24) |
           ((u64)p[4] << 32) | ((u64)p[5] << 40) | ((u64)p[6] << 48) | ((u64)p[7] << 56);
}

static inline void nv_rs_caps_write_u32_le(u8 *p, u32 v)
{
    p[0] = (u8)(v & 0xffu);
    p[1] = (u8)((v >> 8) & 0xffu);
    p[2] = (u8)((v >> 16) & 0xffu);
    p[3] = (u8)((v >> 24) & 0xffu);
}

static inline void nv_rs_caps_write_u64_le(u8 *p, u64 v)
{
    p[0] = (u8)(v & 0xffu);
    p[1] = (u8)((v >> 8) & 0xffu);
    p[2] = (u8)((v >> 16) & 0xffu);
    p[3] = (u8)((v >> 24) & 0xffu);
    p[4] = (u8)((v >> 32) & 0xffu);
    p[5] = (u8)((v >> 40) & 0xffu);
    p[6] = (u8)((v >> 48) & 0xffu);
    p[7] = (u8)((v >> 56) & 0xffu);
}

static inline bool nv_rs_caps_is_smc_alloc(u32 command,
                                           size_t top_size,
                                           const u8 *top,
                                           bool has_nested)
{
    u32 cls;

    if (command != 0x2bu || (top_size != 0x20u && top_size != 0x30u) || has_nested || !top)
        return false;
    cls = nv_rs_caps_read_u32_le(top + 12);
    return cls == 0xc639u || cls == 0xc640u;
}

static inline void nv_rs_caps_record_smc_alloc(int exec_rc,
                                               const u8 *top,
                                               const u8 seq_le[8],
                                               struct nv_rs_smc_alloc_track *out)
{
    u64 seq;

    if (!out)
        return;
    memset(out, 0, sizeof(*out));
    if (exec_rc != 0 || !top || !seq_le)
        return;
    seq = nv_rs_caps_read_u64_le(seq_le);
    if (seq == 0)
        return;
    out->client = nv_rs_caps_read_u32_le(top + 0);
    out->object = nv_rs_caps_read_u32_le(top + 8);
    out->seq = seq;
}

static inline bool nv_rs_caps_build_smc_rollback(bool copy_out_failed,
                                                 const struct nv_rs_smc_alloc_track *track,
                                                 u8 rb_top_out[16])
{
    if (!copy_out_failed || !track || track->seq == 0 || !rb_top_out)
        return false;
    nv_rs_caps_write_u32_le(rb_top_out + 0, track->client);
    nv_rs_caps_write_u32_le(rb_top_out + 4, track->object);
    nv_rs_caps_write_u64_le(rb_top_out + 8, track->seq);
    return true;
}

static inline u32 nv_rs_caps_acquire_fd(bool caps_ready,
                                        const struct file_operations *caps_fops,
                                        u32 cap_kind,
                                        u64 cap_descriptor,
                                        u64 *token_out)
{
    u32 expected_minor;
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

    if (cap_descriptor > 0x7fffffffULL)
        return NV_RS_CAP_STATUS_INSUFFICIENT_PERMISSIONS;

    file = fget((unsigned int)cap_descriptor);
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
