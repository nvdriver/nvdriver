#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

typedef uint8_t u8;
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
static struct inode inode_config = { 1 };
static struct inode inode_monitor = { 2 };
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

void rm_caps_ffi_reset_fds(void)
{
    memset(fd_table, 0, sizeof(fd_table));
    fd_table[3] = (struct file){ .f_op = &caps_fops, .inode = &inode_config, .refcount = 0 };
    fd_table[4] = (struct file){ .f_op = &caps_fops, .inode = &inode_monitor, .refcount = 0 };
}

int rm_caps_ffi_fd_refcount(unsigned int fd)
{
    return fd < 8 ? fd_table[fd].refcount : -1;
}

u32 rm_caps_ffi_esc_rollback_smc_alloc(void)
{
    return NV_RS_ESC_ROLLBACK_SMC_ALLOC;
}

u32 rm_caps_ffi_acquire(u32 cap_kind, u64 cap_descriptor, u64 *token_out)
{
    return nv_rs_caps_acquire_fd(true, &caps_fops, cap_kind, cap_descriptor, token_out);
}

void rm_caps_ffi_release(u64 token)
{
    nv_rs_caps_release_token(token);
}

bool rm_caps_ffi_is_smc_alloc(u32 command, size_t top_size, const u8 *top, bool has_nested)
{
    return nv_rs_caps_is_smc_alloc(command, top_size, top, has_nested);
}

void rm_caps_ffi_record_smc_alloc(int exec_rc,
                                  const u8 *top,
                                  const u8 *seq_le,
                                  struct nv_rs_smc_alloc_track *out)
{
    nv_rs_caps_record_smc_alloc(exec_rc, top, seq_le, out);
}

bool rm_caps_ffi_build_smc_rollback(bool copy_out_failed,
                                    const struct nv_rs_smc_alloc_track *track,
                                    u8 *rb_top_out)
{
    return nv_rs_caps_build_smc_rollback(copy_out_failed, track, rb_top_out);
}
