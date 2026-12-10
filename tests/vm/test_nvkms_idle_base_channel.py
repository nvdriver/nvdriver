"""Exercise NVKMS_IOCTL_IDLE_BASE_CHANNEL: stock wire layout, inactive-head skip, 2 s timeout reporting."""

from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset"
MOCK = r'''
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
typedef uint32_t u32;
typedef uint8_t u8;
typedef uint64_t u64;
typedef long long ktime_t;
#define __user
#define __iomem
#define copy_from_user(d, s, n) (memcpy(d, s, n), 0)
#define copy_to_user copy_from_user
#define mutex_lock(l) ((void)(l))
#define mutex_unlock(l) ((void)(l))
#define NV_UDISP_CHANNEL_STRIDE 0x1000U
#define readl(a) (*(volatile u32 *)(a))
#define usleep_range(a, b) ((void)0)
static ktime_t now_us;
static ktime_t ktime_get(void) { return now_us += 700000; } /* each poll "takes" 0.7 s */
#define ktime_add_us(t, us) ((t) + (us))
#define ktime_after(a, b) ((a) > (b))
struct nv_rs_kms_head_state { bool active, hw_active; };
struct nv_rs_kms_device { void *disp_bar0; bool hw_channels_ready; u32 num_heads; struct nv_rs_kms_head_state heads[4]; };
struct nv_rs_kms_device_slot { u32 handle, rm_device_id; };
struct nv_rs_modeset_file { struct nv_rs_kms_device *dev; bool owner; bool sub_owner; int lock; struct nv_rs_kms_device_slot slot; };
static int nv_rs_modeset_owner_lock, nv_rs_kms_lock;
static struct nv_rs_kms_device_slot *nv_rs_modeset_find_device_locked(struct nv_rs_modeset_file *f, u32 h) { return h == 1 ? &f->slot : NULL; }
static bool nv_rs_modeset_is_owner_locked(const struct nv_rs_modeset_file *f, const struct nv_rs_kms_device_slot *d) { (void)d; return f->owner; }
static u8 nv_rs_nvkms_perm_has(u64 file, u32 id, u32 type) { (void)id; return type == 3u && ((struct nv_rs_modeset_file *)(uintptr_t)file)->sub_owner; }
struct nv_rs_kms_ioctl_params { uintptr_t address; u32 size; };
static int closes;
static void kms_close_device(struct nv_rs_kms_device *d) { (void)d; closes++; }
static bool nv_rs_modeset_get_device_info(struct nv_rs_modeset_file *f, u32 h, void *a, void *b, void *c,
					  struct nv_rs_kms_device **out)
{
	(void)a; (void)b; (void)c;
	if (h != 1) return false;
	*out = f->dev;
	return true;
}
static int nv_rs_nvkms_validate_idle_base_channel(u64 a, u32 size, u32 h) { (void)a; return (size == 36 && h) ? 0 : -EINVAL; }
'''
CASES = r'''
static u32 *ctrl(struct nv_rs_kms_device *d, u32 head) { return (u32 *)((u8 *)d->disp_bar0 + 0x10000U + head * 0x1000U); }
int main(void) {
    static u8 bar[0x10000 + 4 * 0x1000];
    struct nv_rs_kms_device dev = { .disp_bar0 = bar, .hw_channels_ready = true, .num_heads = 4 };
    struct nv_rs_modeset_file f = { &dev, true };
    u32 args[9];
    struct nv_rs_kms_ioctl_params p = { (uintptr_t)args, sizeof(args) };
    long rc;
    assert(sizeof(args) == 36);
#define RUN(h0, m0, m1) (memset(args, 0, sizeof(args)), args[0] = (h0), args[1] = (m0), args[2] = (m1), args[5] = args[6] = args[7] = args[8] = 0xaa, \
                         rc = nv_rs_modeset_idle_base_channel(&f, &p))
    /* inactive head with a busy channel: skipped, reported idle */
    ctrl(&dev, 0)[0] = 0; ctrl(&dev, 0)[1] = 5;
    now_us = 0; closes = 0;
    RUN(1, 1, 0); assert(rc == 0 && args[5] == 0 && args[6] == 0 && closes == 1);
    /* committed head, busy: succeeds at the timeout and reports it at +20 only */
    dev.heads[0].active = true;
    now_us = 0; RUN(1, 1, 0);
    assert(rc == 0 && args[5] == 1 && args[6] == 0 && args[7] == 0 && args[8] == 0 && args[1] == 1);
    assert(now_us >= 2000000LL);
    /* idle committed head */
    ctrl(&dev, 0)[1] = 0;
    now_us = 0; RUN(1, 1, 0); assert(rc == 0 && args[5] == 0 && now_us < 2000000LL);
    /* all-ones is never idle */
    ctrl(&dev, 0)[0] = ctrl(&dev, 0)[1] = ~0U;
    now_us = 0; RUN(1, 1, 0); assert(rc == 0 && args[5] == 1);
    ctrl(&dev, 0)[0] = ctrl(&dev, 0)[1] = 0;
    /* hw_active alone (failed replacement commit) still counts; request bit clear still skips */
    dev.heads[1].hw_active = true; ctrl(&dev, 1)[0] = 0; ctrl(&dev, 1)[1] = 9;
    now_us = 0; RUN(1, 0, 1); assert(rc == 0 && args[5] == 0 && args[6] == 1);
    now_us = 0; RUN(1, 0, 0); assert(rc == 0 && args[6] == 0);
    /* errors */
    RUN(2, 1, 0); assert(rc == -EPERM); /* stock: unknown device handle returns FALSE -> -EPERM */
    RUN(0, 1, 0); assert(rc == -EINVAL);
    f.owner = false; closes = 0; RUN(1, 1, 0); assert(rc == -EPERM && closes == 0 && args[5] == 0xaa);
    /* a committed SUB_OWNER grant is admitted (nvKmsOpenDevHasSubOwnerPermissionOrBetter) */
    f.sub_owner = true; RUN(1, 1, 0); assert(rc == 0 && closes == 1); f.sub_owner = false; f.owner = true;
    /* no display hardware to poll: stock succeeds with an empty reply */
    dev.hw_channels_ready = false; closes = 0;
    RUN(1, 1, 0); assert(rc == 0 && args[5] == 0 && args[6] == 0 && closes == 1);
    return 0;
}
'''


class IdleBaseChannelTests(unittest.TestCase):
    def test_idle_base_channel(self):
        code = (ROOT / 'nvidia_rs_modeset.c').read_text()
        start = code.index('static bool nv_rs_modeset_file_is_owner(')
        end = code.index('static long nv_rs_modeset_declare_dynamic_dpy_interest(')
        handler = code[start:end]
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / 'probe'
            subprocess.run(['cc', '-std=c11', '-Wall', '-Werror', '-x', 'c', '-', '-o', str(probe)],
                           input='\n'.join((MOCK, handler, CASES)), text=True, check=True)
            subprocess.run([probe], cwd=tmp, check=True)


if __name__ == '__main__':
    unittest.main()
