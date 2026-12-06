#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>

typedef uint32_t u32;
typedef int32_t s32;
typedef uint64_t u64;

struct file_operations {
    int dummy;
};

struct inode {
    unsigned int minor;
};

struct file {
    const struct file_operations *f_op;
    struct inode *inode;
    int refcount;
};

static const struct file_operations caps_fops = { 1 };
static const struct file_operations other_fops = { 2 };

static struct inode inode_nvlink = { 0 };
static struct inode inode_config = { 1 };
static struct inode inode_monitor = { 2 };
static struct inode inode_gpu0_gi0 = { 3 };

static struct file fd_table[8];

static struct file *fget(unsigned int fd)
{
    if (fd >= 8 || !fd_table[fd].f_op)
        return NULL;
    fd_table[fd].refcount++;
    return &fd_table[fd];
}

static void fput(struct file *file)
{
    assert(file && file->refcount > 0);
    file->refcount--;
}

static struct inode *file_inode(const struct file *file)
{
    return file->inode;
}

static unsigned int iminor(const struct inode *inode)
{
    return inode->minor;
}

#define NV_RS_RM_CAPS_HOST_FIXTURE
#include "../../kernel-open/nvidia/rm_caps_shim.h"

int main(void)
{
    u64 token = 0;

    fd_table[3] = (struct file){ .f_op = &caps_fops, .inode = &inode_config, .refcount = 0 };
    fd_table[4] = (struct file){ .f_op = &caps_fops, .inode = &inode_monitor, .refcount = 0 };
    fd_table[5] = (struct file){ .f_op = &other_fops, .inode = &inode_monitor, .refcount = 0 };
    fd_table[6] = (struct file){ .f_op = &caps_fops, .inode = &inode_nvlink, .refcount = 0 };
    fd_table[7] = (struct file){ .f_op = &caps_fops, .inode = &inode_gpu0_gi0, .refcount = 0 };

    /* Invalid capability ID returns 0x1f even when caps are not ready. */
    assert(nv_rs_caps_acquire_fd(false, &caps_fops, 99u, 3u, &token) == NV_RS_CAP_STATUS_INVALID_ARGUMENT);
    assert(token == 0);

    /* Unregistered caps return 0x56 so Rust falls back to admin-only. */
    assert(nv_rs_caps_acquire_fd(false, &caps_fops, NV_RS_RM_CAP_SYS_SMC_CONFIG, 3u, &token) ==
           NV_RS_CAP_STATUS_NOT_SUPPORTED);
    assert(nv_rs_caps_acquire_fd(true, NULL, NV_RS_RM_CAP_SYS_SMC_MONITOR, 4u, &token) ==
           NV_RS_CAP_STATUS_NOT_SUPPORTED);

    /* Negative / closed / wrong-ops / wrong-minor fds fail with 0x1b and leak no refcount. */
    assert(nv_rs_caps_acquire_fd(true, &caps_fops, NV_RS_RM_CAP_SYS_SMC_CONFIG, (u64)-1LL, &token) ==
           NV_RS_CAP_STATUS_INSUFFICIENT_PERMISSIONS);
    assert(nv_rs_caps_acquire_fd(true, &caps_fops, NV_RS_RM_CAP_SYS_SMC_CONFIG, 0xffffffffULL, &token) ==
           NV_RS_CAP_STATUS_INSUFFICIENT_PERMISSIONS);
    assert(nv_rs_caps_acquire_fd(true, &caps_fops, NV_RS_RM_CAP_SYS_SMC_CONFIG, 0x80000000ULL, &token) ==
           NV_RS_CAP_STATUS_INSUFFICIENT_PERMISSIONS);
    assert(nv_rs_caps_acquire_fd(true, &caps_fops, NV_RS_RM_CAP_SYS_SMC_CONFIG, 0u, &token) ==
           NV_RS_CAP_STATUS_INSUFFICIENT_PERMISSIONS);
    assert(nv_rs_caps_acquire_fd(true, &caps_fops, NV_RS_RM_CAP_SYS_SMC_MONITOR, 5u, &token) ==
           NV_RS_CAP_STATUS_INSUFFICIENT_PERMISSIONS);
    assert(nv_rs_caps_acquire_fd(true, &caps_fops, NV_RS_RM_CAP_SYS_SMC_CONFIG, 4u, &token) ==
           NV_RS_CAP_STATUS_INSUFFICIENT_PERMISSIONS);
    assert(nv_rs_caps_acquire_fd(true, &caps_fops, NV_RS_RM_CAP_SYS_SMC_MONITOR, 3u, &token) ==
           NV_RS_CAP_STATUS_INSUFFICIENT_PERMISSIONS);
    assert(nv_rs_caps_acquire_fd(true, &caps_fops, NV_RS_RM_CAP_SYS_SMC_CONFIG, 6u, &token) ==
           NV_RS_CAP_STATUS_INSUFFICIENT_PERMISSIONS);
    assert(nv_rs_caps_acquire_fd(true, &caps_fops, NV_RS_RM_CAP_SYS_SMC_MONITOR, 7u, &token) ==
           NV_RS_CAP_STATUS_INSUFFICIENT_PERMISSIONS);
    for (int i = 0; i < 8; i++)
        assert(fd_table[i].refcount == 0);

    /* Valid mig/config (minor 1) and mig/monitor (minor 2) acquire and release cleanly. */
    assert(nv_rs_caps_acquire_fd(true, &caps_fops, NV_RS_RM_CAP_SYS_SMC_CONFIG, 3u, &token) ==
           NV_RS_CAP_STATUS_OK);
    assert(token != 0 && fd_table[3].refcount == 1);
    nv_rs_caps_release_token(token);
    assert(fd_table[3].refcount == 0);

    token = 0;
    assert(nv_rs_caps_acquire_fd(true, &caps_fops, NV_RS_RM_CAP_SYS_SMC_MONITOR, 4u, &token) ==
           NV_RS_CAP_STATUS_OK);
    assert(token != 0 && fd_table[4].refcount == 1);
    nv_rs_caps_release_token(token);
    assert(fd_table[4].refcount == 0);

    puts("rm_caps: invalid kind, not-supported fallback, bad fds, and mig config/monitor refcounting passed");
    return 0;
}
