"""Host C test of the procfs files a default (non-GPL) build of gsp_log_adapter.c serves."""

import re
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/kernel-module-gate"))
from c_fixture import run_c_harness  # noqa: E402

SOURCE = ROOT / "kernel-open/nvidia/gsp_log_adapter.c"

MOCKS = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>

typedef uint8_t u8; typedef uint32_t u32; typedef uint64_t u64;
#define loff_t long long
#define __user
#define GFP_KERNEL 0
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))
struct mutex { int depth; };
#define DEFINE_MUTEX(name) struct mutex name
static void mutex_init(struct mutex *m) { m->depth = 0; }
static void mutex_lock(struct mutex *m) { assert(m->depth++ == 0); }
static void mutex_unlock(struct mutex *m) { assert(--m->depth == 0); }
static void *kzalloc(size_t n, int gfp) { (void)gfp; return calloc(1, n); }
static void *kvmalloc(size_t n, int gfp) { (void)gfp; return malloc(n); }
#define kfree free
#define kvfree free
static unsigned long copy_to_user(void *to, const void *from, size_t n) { memcpy(to, from, n); return 0; }
static int kstrtobool_from_user(const char *s, size_t n, bool *on)
{ if (n == 0 || (*s != '0' && *s != '1')) return -EINVAL; *on = *s == '1'; return 0; }

struct inode { void *data; };
struct file { void *private_data; };
#define PROC_DATA(inode) ((inode)->data)
#ifdef NV_RS_HAVE_PDE_DATA
#define pde_data PROC_DATA
#else
#define PDE_DATA PROC_DATA
#endif
struct proc_ops {
    int (*proc_open)(struct inode *, struct file *);
    int (*proc_release)(struct inode *, struct file *);
    ssize_t (*proc_read)(struct file *, char *, size_t, loff_t *);
    ssize_t (*proc_write)(struct file *, const char *, size_t, loff_t *);
    loff_t (*proc_lseek)(struct file *, loff_t, int);
};
static loff_t default_llseek(struct file *f, loff_t off, int whence) { (void)f; (void)whence; return off; }

struct pci_dev { const char *name; };
static const char *pci_name(struct pci_dev *p) { return p->name; }
struct proc_dir_entry {
    bool used; char name[32]; int mode; struct proc_dir_entry *parent; const struct proc_ops *ops; void *data;
};
static struct proc_dir_entry entries[16];
static bool fail_mkdir;
static struct proc_dir_entry *find(const char *name, struct proc_dir_entry *parent)
{
    for (int i = 0; i < 16; i++)
        if (entries[i].used && entries[i].parent == parent && !strcmp(entries[i].name, name))
            return &entries[i];
    return NULL;
}
static int live(void) { int n = 0; for (int i = 0; i < 16; i++) n += entries[i].used; return n; }
static struct proc_dir_entry *proc_create_data(const char *name, int mode, struct proc_dir_entry *parent,
                                               const struct proc_ops *ops, void *data)
{
    assert(!find(name, parent));
    for (int i = 0; i < 16; i++) {
        struct proc_dir_entry *e = &entries[i];

        if (e->used)
            continue;
        e->used = true; e->mode = mode; e->parent = parent; e->ops = ops; e->data = data;
        snprintf(e->name, sizeof(e->name), "%s", name);
        return e;
    }
    abort();
}
static struct proc_dir_entry *proc_mkdir(const char *name, struct proc_dir_entry *parent)
{ return fail_mkdir ? NULL : proc_create_data(name, 0555, parent, NULL, NULL); }
static void proc_remove(struct proc_dir_entry *e)
{
    if (!e)
        return;
    for (int i = 0; i < 16; i++)
        if (entries[i].used && entries[i].parent == e)
            proc_remove(&entries[i]);
    e->used = false;
}
static int remove_proc_subtree(const char *name, struct proc_dir_entry *parent)
{ proc_remove(find(name, parent)); return 0; }

static int gate_rc, gate_depth, node_depth, end_rc;
static u32 read_gpu, ended_gpu;
static int nv_rs_gate_try_enter(void) { if (!gate_rc) gate_depth++; return gate_rc; }
static void nv_rs_gate_exit(void) { gate_depth--; }
void nv_rs_rmapi_node_lock(void) { node_depth++; }
void nv_rs_rmapi_node_unlock(void) { node_depth--; }
ssize_t nv_rs_ga10x_gsp_log_read(u32 gpu_id, u64 off, u8 *dst, size_t len, u32 *layout)
{
    assert(node_depth == 1 && len >= 4);
    read_gpu = gpu_id;
    *layout = 7;
    if (off)
        return 0;
    memcpy(dst, "logs", 4);
    return 4;
}
int nv_rs_ga10x_end_programs(u32 gpu_id) { assert(node_depth == 1 && gate_depth == 1); ended_gpu = gpu_id; return end_rc; }
void nv_rs_gsp_log_register(struct pci_dev *pdev, u32 gpu_id);
void nv_rs_gsp_log_unregister(struct pci_dev *pdev);
"""

MAIN = r"""
int main(void)
{
    struct pci_dev a = { "0000:01:00.0" }, b = { "0000:02:00.0" };
    struct proc_dir_entry *root, *log, *end;
    struct inode inode;
    struct file file = { NULL };
    char buf[8] = { 0 };
    loff_t pos = 0;

    /* a failed root is tried again by the next registration */
    fail_mkdir = true;
    nv_rs_gsp_log_register(&a, 0x100);
    assert(live() == 0);
    nv_rs_gsp_log_unregister(&a);
    fail_mkdir = false;

    nv_rs_gsp_log_register(&a, 0x100);
    nv_rs_gsp_log_register(&b, 0x200);
    root = find("nvidia_rs", NULL);
    assert(root && live() == 7);
    log = find("gsp_logs", find("0000:02:00.0", root));
    end = find("end_programs", find("0000:02:00.0", root));
    assert(log && log->mode == 0400 && end && end->mode == 0200);

    inode.data = log->data;
    assert(log->ops->proc_open(&inode, &file) == 0);
    assert(log->ops->proc_read(&file, buf, sizeof(buf), &pos) == 4 && pos == 4 && !strcmp(buf, "logs"));
    assert(log->ops->proc_read(&file, buf, sizeof(buf), &pos) == 0 && read_gpu == 0x200);
    assert(log->ops->proc_release(&inode, &file) == 0);

    inode.data = end->data;
    assert(end->ops->proc_open(&inode, &file) == 0);
    assert(end->ops->proc_write(&file, "0", 1, &pos) == -EINVAL && ended_gpu == 0);
    gate_rc = -EBUSY;
    assert(end->ops->proc_write(&file, "1", 1, &pos) == -EBUSY && ended_gpu == 0);
    gate_rc = 0;
    assert(end->ops->proc_write(&file, "1", 1, &pos) == 1 && ended_gpu == 0x200);
    end_rc = -ETIMEDOUT;
    assert(end->ops->proc_write(&file, "1", 1, &pos) == -ETIMEDOUT);
    assert(gate_depth == 0 && node_depth == 0);

    nv_rs_gsp_log_unregister(&b);
    assert(live() == 4 && find("0000:01:00.0", root));
    nv_rs_gsp_log_unregister(&a);
    assert(live() == 0);
    nv_rs_gsp_log_unregister(&a);
    return 0;
}
"""


class GspLogProcfsTests(unittest.TestCase):
    def test_default_module_build_serves_both_files_through_procfs(self) -> None:
        source = re.sub(r"^#include .*$", "", SOURCE.read_text(encoding="utf-8"), flags=re.M)
        for probe in ((), ("-DNV_RS_HAVE_PDE_DATA",)):
            with self.subTest(probe=probe):
                run_c_harness(
                    "gsp_log_procfs",
                    MOCKS + source + MAIN,
                    ("-std=gnu11", "-Wno-unused-parameter", "-Wno-sign-compare", "-DKBUILD_MODNAME=nvidia_rs", *probe),
                )


if __name__ == "__main__":
    unittest.main()
