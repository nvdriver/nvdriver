"""Exercise R580 SET_MODE target validation and reply copy with the real ioctl handler."""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT / "tests/vm") not in sys.path:
    sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402


def handler():
    src = (ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c").read_text()
    start = src.index("static long nv_rs_modeset_set_mode(")
    helper = src.rfind("static int nv_rs_modeset_set_mode_targets(", 0, start)
    return src[helper if helper >= 0 else start:src.index("\n}", start) + 2]


MOCK = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define __user
#define GFP_KERNEL 0
#define NV_RS_KMS_MAX_HEADS 4
#define NV_RS_KMS_MAX_CONNECTORS 16
struct nv_rs_kms_ioctl_params { u64 address; u32 size; };
struct nv_rs_modeset_file { int lock; };
struct nv_rs_kms_device { bool disp_bar0, hw_channels_ready; struct { bool cpu_va; } core_pb; };
struct nv_rs_kms_device_slot {
    u32 rm_device_id, num_disps, num_heads, num_conns;
    bool conns_valid;
    struct { u32 dpy_id; } conns[16];
    struct nv_rs_kms_device *kms_dev;
};
static struct nv_rs_kms_device hw = { true, true, {true} };
static struct nv_rs_kms_device_slot slot = {
    .num_disps = 1, .num_heads = 2, .num_conns = 2, .conns_valid = true,
    .conns = { {1}, {4} }, .kms_dev = &hw
};
static int nv_rs_modeset_owner_lock, nv_rs_kms_lock, locks, refs, allocations;
static bool owner = true, removed, fail_alloc, fail_read, fail_write;
static void mutex_lock(int *m) { assert(!*m); *m = 1; locks++; }
static void mutex_unlock(int *m) { assert(*m); *m = 0; locks--; }
#define nv_rs_nvkms_validate_set_mode(a, s, h, m) ((h) && (m) ? 0 : -EINVAL)
#define nv_rs_modeset_find_device_locked(f, h) ((h) == 1 ? &slot : NULL)
#define nv_rs_modeset_is_owner_locked(f, dev) owner
#define nv_rs_nvkms_perm_has(...) 0
static struct nv_rs_kms_device *kms_dev_get(struct nv_rs_kms_device *d) {
    if (removed || !d) return NULL;
    refs++;
    return d;
}
static void kms_close_device(struct nv_rs_kms_device *d) { assert(d && refs == 1); refs--; }
#define nv_rs_modeset_get_device_info(f,h,id,nd,nh,dev) \
    (*(nd) = slot.num_disps, (*(dev) = kms_dev_get(&hw)) != NULL)
static inline __attribute__((unused)) void *kvzalloc(size_t n, int flags) {
    assert(!locks && !refs);
    if (fail_alloc) return NULL;
    allocations++;
    return calloc(1, n);
}
static inline __attribute__((unused)) void kvfree(void *p) { if (p) allocations--; free(p); }
static u8 wire[171936];
static int reads, writes;
static int copy_from_user(void *p, const void *src, size_t n) {
    assert(!refs && !locks && src == wire && n <= 155992);
    reads++;
    if (fail_read && n > 12) return 1;
    memcpy(p, src, n);
    return 0;
}
static inline __attribute__((unused)) int copy_to_user(void *dst, const void *p, size_t n) {
    assert(!refs && !locks && dst == wire + 155992 && n == 15944);
    writes++;
    if (fail_write) return 1;
    memcpy(dst, p, n);
    return 0;
}
"""

CASES = r"""
static void put(u32 off, u32 v) { memcpy(wire + off, &v, 4); }
static u32 status(u32 off) { u32 v; memcpy(&v, wire + 155992 + off, 4); return v; }
static long submit(void) {
    struct nv_rs_modeset_file f = {0};
    struct nv_rs_kms_ioctl_params p = { (uintptr_t)wire, sizeof(wire) };
    memset(wire + 155992, 0xa5, 15944);
    reads = writes = 0;
    long rc = nv_rs_modeset_set_mode(&f, &p);
    assert(!refs && !locks && !allocations && reads <= 1 && writes <= 1);
    return rc;
}
int main(void) {
    put(0, 1); put(8, 1);
    put(16, 7); /* head 2 is absent */
    put(24, 5); put(24 + 4872, 8); /* head 1 names an unreported display */
    assert(submit() == -EINVAL);
    assert(writes == 1 && !status(0) && status(8) == 1 && !status(16) && status(512) == 2);
    put(16, 1);
    put(8, 0x101);
    assert(submit() == -EINVAL && status(0) == 1);
    put(8, 2);
    assert(submit() == -EINVAL && status(0) == 1);
    put(8, 1); put(16, 0x10);
    assert(submit() == -EINVAL && !status(0) && status(8) == 1);
    put(16, 3);
    assert(submit() == -EINVAL && !status(8) && status(512) == 2);
    put(16, 1);
    put(16 + 19496, 0xffffffffu); /* unrequested display and head are ignored */
    assert(submit() == 0 && reads == 1 && writes == 1);
    for (int i = 155992; i < 171936; i++) assert(!wire[i]);
    slot.conns_valid = false;
    assert(submit() == -ENODEV);
    put(24, 0); /* disable does not need a connector */
    assert(submit() == 0);
    slot.conns_valid = true;
    put(4, 1);
    assert(submit() == -ENODEV && !writes);
    put(4, 0);
    owner = false;
    assert(submit() == -EPERM && !writes);
    owner = true; removed = true;
    assert(submit() == -ENODEV && !writes);
    removed = false; hw.hw_channels_ready = false;
    assert(submit() == -ENODEV && !writes);
    hw.hw_channels_ready = true; fail_alloc = true;
    assert(submit() == -ENOMEM && !reads && !writes);
    fail_alloc = false; fail_read = true;
    assert(submit() == -EFAULT && !writes);
    fail_read = false; fail_write = true;
    assert(submit() == -EFAULT && writes == 1);
    return 0;
}
"""


class SetModeTargets(unittest.TestCase):
    def test_validate_selected_targets_and_return_status(self):
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "set-mode"
            subprocess.run([*cc_cmd(), "-Wall", "-Werror", "-x", "c", "-", "-o", str(probe)],
                           input=MOCK + handler() + CASES, text=True, check=True)
            run_probe(probe, "set-mode", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
