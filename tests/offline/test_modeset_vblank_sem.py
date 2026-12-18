"""Offline host-compiled tests for NVKMS ENABLE/DISABLE_VBLANK_SEM_CONTROL."""

from pathlib import Path
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
MODESET_C = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"


def extract_function(source: str, name: str) -> str:
    needle = name + "("
    pos = 0
    while True:
        found = source.find(needle, pos)
        if found < 0:
            raise AssertionError(f"function not found: {name}")
        line_start = source.rfind("\n", 0, found) + 1
        prefix = source[line_start:found]
        if prefix.strip() == "":
            prev_end = line_start - 1
            prev_start = source.rfind("\n", 0, prev_end) + 1
            prefix = source[prev_start:prev_end]
            line_start = prev_start
        if "static" in prefix or prefix.strip().endswith("*"):
            brace = source.find("{", found)
            if brace < 0:
                raise AssertionError(f"no body for {name}")
            depth = 0
            for i in range(brace, len(source)):
                ch = source[i]
                if ch == "{":
                    depth += 1
                elif ch == "}":
                    depth -= 1
                    if depth == 0:
                        return source[line_start : i + 1]
            raise AssertionError(f"unbalanced braces in {name}")
        pos = found + len(needle)


class ModesetVblankSemTests(unittest.TestCase):
    def test_enable_disable_handle_ownership_and_stock_validate(self) -> None:
        source = MODESET_C.read_text(encoding="utf-8")
        fns = "\n\n".join(
            extract_function(source, name)
            for name in (
                "kms_vblank_sem_write",
                "kms_vblank_sem_free",
                "nv_rs_modeset_find_device_locked",
                "kms_vblank_sem_disp_locked",
                "kms_vblank_sem_request",
                "nv_rs_modeset_enable_vblank_sem_control",
                "nv_rs_modeset_disable_vblank_sem_control",
            )
        )

        harness = (
            r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define __user

#define GFP_KERNEL 0
#define NV_RS_KMS_MAX_HEADS 4U
#define NV_RS_KMS_MAX_DEVICES_PER_FILE 16U
#define NV_RS_KMS_CMD_ENABLE_VBLANK_SEM_CONTROL 61u
#define NV_RS_KMS_CMD_DISABLE_VBLANK_SEM_CONTROL 62u
#define BUILD_BUG_ON(cond) ((void)sizeof(char[1 - 2 * !!(cond)]))
#define READ_ONCE(x) (x)
#define mb() do {} while (0)
static inline void ignore_warn(const char *fmt, ...) { (void)fmt; }
#define pr_warn_ratelimited(...) ignore_warn(__VA_ARGS__)

struct list_head { struct list_head *next, *prev; };
static inline void INIT_LIST_HEAD(struct list_head *l) { l->next = l; l->prev = l; }
static inline void list_add(struct list_head *n, struct list_head *h) {
    n->next = h->next; n->prev = h; h->next->prev = n; h->next = n;
}
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->next = h; n->prev = h->prev; h->prev->next = n; h->prev = n;
}
static inline void list_del(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev;
}
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_for_each_entry(pos, head, member) \
    for (pos = list_entry((head)->next, typeof(*pos), member); \
         &pos->member != (head); \
         pos = list_entry(pos->member.next, typeof(*pos), member))

struct mutex { int dummy; };
static struct mutex nv_rs_modeset_owner_lock;
static struct mutex nv_rs_kms_lock;
static void mutex_lock(struct mutex *m) { (void)m; }
static void mutex_unlock(struct mutex *m) { (void)m; }

typedef struct { int v; } atomic_t;
static inline int atomic_read(const atomic_t *a) { return a->v; }
static inline void atomic_inc(atomic_t *a) { a->v++; }
static inline void atomic_dec(atomic_t *a) { a->v--; }

static int live_allocs;
static void *kzalloc(size_t sz, int gfp) { (void)gfp; live_allocs++; return calloc(1, sz); }
static void kfree(void *p) { if (p) { live_allocs--; free(p); } }

static unsigned long copy_from_user(void *to, const void *from, unsigned long n)
{
    memcpy(to, from, n);
    return 0;
}
static unsigned long copy_to_user(void *to, const void *from, unsigned long n)
{
    memcpy(to, from, n);
    return 0;
}

struct file { int dummy; };
struct nv_rs_kms_ioctl_params { u32 cmd; u32 size; u64 address; };
struct nv_rs_kms_memory { void *kmap_addr; u64 size; };
struct nv_rs_kms_head_state { u32 vblank_seq; u8 active; int vblank_work; };
struct nv_rs_kms_device {
    struct list_head vblank_sem_list;
    atomic_t vblank_sem_count;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    u32 num_heads;
};
struct nv_rs_kms_device_slot {
    bool in_use;
    u32 handle;
    u32 num_disps;
    struct nv_rs_kms_device *kms_dev;
};
struct nv_rs_kms_surface_backing {
    struct file *rm_filp;
    u64 size;
};
struct nv_rs_modeset_file {
    struct mutex lock;
    struct nv_rs_kms_device_slot devices[NV_RS_KMS_MAX_DEVICES_PER_FILE];
    struct list_head vblank_sems;
};
struct nv_rs_kms_vblank_sem_data_one_head {
    u32 request_counter_accel;
    u32 request_counter;
    u32 flags;
    u32 semaphore;
    u64 vblank_count;
};
struct nv_rs_kms_vblank_sem {
    struct list_head dev_link;
    struct list_head file_link;
    struct nv_rs_kms_device *kms_dev;
    struct nv_rs_kms_memory *mem;
    volatile struct nv_rs_kms_vblank_sem_data_one_head *data;
    u32 device_handle;
    u32 disp_handle;
    u32 handle;
    u32 prev_request[NV_RS_KMS_MAX_HEADS];
    u64 prev_vblank[NV_RS_KMS_MAX_HEADS];
};

static void *nv_rs_kms_wq;
static void mod_delayed_work(void *wq, void *work, int delay)
{
    (void)wq; (void)work; (void)delay;
}

static u8 map_buf[256];
static struct file fake_rm_filp;
static struct nv_rs_kms_surface_backing backing_a;
static struct nv_rs_kms_surface_backing backing_b;
static struct nv_rs_modeset_file *backing_file_a;
static struct nv_rs_modeset_file *backing_file_b;

static u32 nv_rs_nvkms_param_size_580(u32 cmd)
{
    if (cmd == 61u) return 32u;
    if (cmd == 62u || cmd == 63u) return 16u;
    return 0u;
}

static int nv_rs_nvkms_validate_vblank_sem_control(u64 address, u32 size, u32 cmd,
                                                   u32 device_handle, u32 disp_handle)
{
    u32 expected = nv_rs_nvkms_param_size_580(cmd);
    if (cmd < 61u || cmd > 63u || address == 0 || size != expected ||
        device_handle == 0 || disp_handle == 0)
        return -EINVAL;
    return 0;
}

static u8 nv_rs_nvkms_vblank_sem_offset_ok(u64 offset, u64 surface_size)
{
    return (offset % 8u) == 0 && offset <= surface_size && surface_size - offset >= 96u;
}

static u64 nv_rs_nvkms_surface_backing(u64 file_id, u32 device_handle, u32 surface_handle)
{
    if (device_handle != 1u || surface_handle != 7u)
        return 0;
    if (backing_file_a && file_id == (u64)(uintptr_t)backing_file_a)
        return (u64)(uintptr_t)&backing_a;
    if (backing_file_b && file_id == (u64)(uintptr_t)backing_file_b)
        return (u64)(uintptr_t)&backing_b;
    return 0;
}

static struct nv_rs_kms_memory *kms_vblank_sem_map(struct nv_rs_kms_device *dev,
                                                   struct file *rm_filp, u64 size)
{
    struct nv_rs_kms_memory *mem;
    (void)dev;
    if (!rm_filp || size < 96u)
        return NULL;
    mem = kzalloc(sizeof(*mem), GFP_KERNEL);
    if (!mem)
        return NULL;
    mem->kmap_addr = map_buf;
    mem->size = size;
    return mem;
}

static void kms_free_memory(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem)
{
    (void)dev;
    kfree(mem);
}

"""
            + fns
            + r"""

struct enable_params {
    u32 device_handle;
    u32 disp_handle;
    u32 surface_handle;
    u32 pad;
    u64 surface_offset;
    u32 vblank_sem_control_handle;
    u32 reply_pad;
};

struct disable_params {
    u32 device_handle;
    u32 disp_handle;
    u32 vblank_sem_control_handle;
    u32 pad;
};

static void init_file(struct nv_rs_modeset_file *f, struct nv_rs_kms_device *kdev)
{
    memset(f, 0, sizeof(*f));
    INIT_LIST_HEAD(&f->vblank_sems);
    f->devices[0].in_use = true;
    f->devices[0].handle = 1;
    f->devices[0].num_disps = 2;
    f->devices[0].kms_dev = kdev;
}

static long enable_one(struct nv_rs_modeset_file *f, u32 disp, u64 offset, u32 *handle_out)
{
    struct enable_params req;
    struct nv_rs_kms_ioctl_params p;
    long rc;

    memset(&req, 0, sizeof(req));
    req.device_handle = 1;
    req.disp_handle = disp;
    req.surface_handle = 7;
    req.surface_offset = offset;
    p.cmd = NV_RS_KMS_CMD_ENABLE_VBLANK_SEM_CONTROL;
    p.size = 32;
    p.address = (u64)(uintptr_t)&req;
    rc = nv_rs_modeset_enable_vblank_sem_control(f, &p);
    if (handle_out)
        *handle_out = req.vblank_sem_control_handle;
    return rc;
}

static long disable_one(struct nv_rs_modeset_file *f, u32 disp, u32 handle)
{
    struct disable_params req;
    struct nv_rs_kms_ioctl_params p;

    memset(&req, 0, sizeof(req));
    req.device_handle = 1;
    req.disp_handle = disp;
    req.vblank_sem_control_handle = handle;
    p.cmd = NV_RS_KMS_CMD_DISABLE_VBLANK_SEM_CONTROL;
    p.size = 16;
    p.address = (u64)(uintptr_t)&req;
    return nv_rs_modeset_disable_vblank_sem_control(f, &p);
}

int main(void)
{
    struct nv_rs_kms_device kdev;
    struct nv_rs_modeset_file file_a, file_b;
    u32 h1 = 0, h2 = 0, h3 = 0, hb = 0, hd = 0;

    memset(&kdev, 0, sizeof(kdev));
    INIT_LIST_HEAD(&kdev.vblank_sem_list);
    kdev.num_heads = 2;
    backing_a.rm_filp = &fake_rm_filp;
    backing_a.size = 256;
    backing_b.rm_filp = &fake_rm_filp;
    backing_b.size = 256;
    init_file(&file_a, &kdev);
    init_file(&file_b, &kdev);
    backing_file_a = &file_a;
    backing_file_b = &file_b;

    /* Stock EnableVblankSemControlValidate: unaligned or short surfaces fail. */
    assert(enable_one(&file_a, 1, 4, &h1) == -EINVAL);
    backing_a.size = 95;
    assert(enable_one(&file_a, 1, 0, &h1) == -EINVAL);
    backing_a.size = 256;

    /* Enable returns a nonzero handle; a second enable on the same disp gets 2. */
    assert(enable_one(&file_a, 1, 0, &h1) == 0);
    assert(h1 == 1u);
    assert(enable_one(&file_a, 1, 8, &h2) == 0);
    assert(h2 == 2u);
    assert(atomic_read(&kdev.vblank_sem_count) == 2);

    /* Per-disp ownership: handle 1 of disp 1 is not visible on disp 2. */
    assert(disable_one(&file_a, 2, 1) == -EINVAL);
    assert(enable_one(&file_a, 2, 0, &hd) == 0);
    assert(hd == 1u);

    /* Per-file ownership: another fd cannot disable this handle. */
    assert(enable_one(&file_b, 1, 0, &hb) == 0);
    assert(hb == 1u);
    assert(disable_one(&file_b, 1, 2) == -EINVAL);
    assert(disable_one(&file_a, 1, 99) == -EINVAL);
    assert(disable_one(&file_a, 1, 0) == -EINVAL);

    /* Disable succeeds once; the same handle is then unknown. */
    assert(disable_one(&file_a, 1, 1) == 0);
    assert(disable_one(&file_a, 1, 1) == -EINVAL);

    /* Re-enable after disable reuses the lowest free handle. */
    assert(enable_one(&file_a, 1, 0, &h3) == 0);
    assert(h3 == 1u);

    assert(disable_one(&file_a, 1, 1) == 0);
    assert(disable_one(&file_a, 1, 2) == 0);
    assert(disable_one(&file_a, 2, 1) == 0);
    assert(disable_one(&file_b, 1, 1) == 0);
    assert(atomic_read(&kdev.vblank_sem_count) == 0);
    assert(live_allocs == 0);
    return 0;
}
"""
        )

        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "test_vblank_sem"
            subprocess.run(
                ["cc", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input=harness,
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)


if __name__ == "__main__":
    unittest.main()
