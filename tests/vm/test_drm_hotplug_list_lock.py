"""A hotplug event can light a head and wait for its vblank, so the DRM callbacks must not hold nv_rs_drm_list_lock,
which the vblank callback takes, while they send one."""

import subprocess
import tempfile
import unittest
from pathlib import Path

from test_modeset_dp_dsc import DRM_SOURCE, extract_function

MOCK = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
typedef uint32_t u32;
typedef uint64_t u64;
struct mutex { bool held; };
static void mutex_lock(struct mutex *m) { assert(!m->held); m->held = true; }
static void mutex_unlock(struct mutex *m) { assert(m->held); m->held = false; }
struct drm_framebuffer { int refs; };
struct drm_device { int refs, sections; bool unplugged; struct { bool poll_enabled; } mode_config; };
struct drm_crtc { int vblanks; };
struct nv_rs_drm_crtc { struct drm_crtc base; };
typedef void nv_rs_drm_atomic_state_t;
struct nv_rs_drm_device {
    u32 gpu_id, num_heads;
    bool suspended, mode_config_inited, removing, evo_poll_valid, poll_torn_down, evo_rebuild_pending;
    struct { u32 disp_class; } caps;
    struct mutex evo_poll_lock, suspend_lock;
    int evo_resume_work, evo_hotplug_work;
    u32 evo_resume_retries, evo_rebuild_retries;
    u64 user_commit_gen;
    void *evo_suspend_task;
    u64 evo_suspend_gen;
    bool evo_suspend_gen_valid;
    nv_rs_drm_atomic_state_t *suspend_state;
    struct drm_device *dev;
    struct nv_rs_drm_crtc crtcs[2];
};
#define NV_RS_KMS_MAX_GPUS 8U
#define NV_RS_KMS_MAX_HEADS 2U
#define NV_RS_CRTC_MAX_RETIRING_FBS 4U
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define WRITE_ONCE(x, v) ((x) = (v))
#define READ_ONCE(x) (x)
#define IS_ERR(p) ((p) == NULL)
#define current ((void *)1)
static bool nv_rs_drm_exiting;
static bool drm_dev_is_unplugged(struct drm_device *d) { return d->unplugged; }
static void nv_rs_crtc_cancel_recovery(struct nv_rs_drm_crtc *c) { (void)c; }
static void nv_rs_crtc_collect_retiring_fbs(struct nv_rs_drm_crtc *c, struct drm_framebuffer **d, unsigned int *n, unsigned int m) { (void)c; (void)d; (void)n; (void)m; }
static void drm_framebuffer_put(struct drm_framebuffer *fb) { (void)fb; }
static void nv_rs_drm_try_restore_suspend_state(struct nv_rs_drm_device *d) { (void)d; }
static void cancel_delayed_work_sync(int *w) { (void)w; }
static void cancel_work_sync(int *w) { (void)w; }
static nv_rs_drm_atomic_state_t *drm_atomic_helper_suspend(struct drm_device *d) { (void)d; return NULL; }
static void nv_rs_drm_atomic_state_put(nv_rs_drm_atomic_state_t *s) { (void)s; }
static void drm_kms_helper_poll_disable(struct drm_device *d);
static void nv_rs_drm_stop_polling(struct drm_device *d) { drm_kms_helper_poll_disable(d); }
static struct drm_device drm[2] = { { .mode_config.poll_enabled = true }, { .mode_config.poll_enabled = true } };
static struct nv_rs_drm_device devices[2] = {
    { .gpu_id = 0x100, .num_heads = 2, .dev = &drm[0] }, { .gpu_id = 0x200, .num_heads = 2, .dev = &drm[1] } };
static int nv_rs_drm_devices;
#define list_for_each_entry(p, head, member) \
    for ((void)(head), p = devices; p < devices + 2; p++)
static struct mutex nv_rs_drm_list_lock;
static bool modeset = true;
static void drm_dev_get(struct drm_device *d) { d->refs++; }
static void drm_dev_put(struct drm_device *d) { assert(d->refs-- > 0); }
static bool drm_dev_enter(struct drm_device *d, int *idx) { *idx = d == &drm[1]; d->sections += !d->unplugged; return !d->unplugged; }
static void drm_dev_exit(int idx) { drm[idx].sections--; }
static void drm_crtc_handle_vblank(struct drm_crtc *c) { c->vblanks++; }
static int events, polls;
static void nv_rs_drm_cb_vblank(u32 gpu_id, u32 head);
/* a poll that is under way also sends the event, and disabling waits for it */
static void drm_kms_helper_poll_disable(struct drm_device *d) { assert(d->refs == 1); polls--; nv_rs_drm_cb_vblank(0x200, 1); }
static void drm_kms_helper_poll_enable(struct drm_device *d) { assert(d->refs == 1); polls++; }
static void drm_kms_helper_hotplug_event(struct drm_device *d) {
    assert(d->refs == 1 && d->sections == 1);
    nv_rs_drm_cb_vblank(0x200, 1); /* the head it lights completes */
    events++;
}
"""

MAIN = r"""
int main(void) {
    nv_rs_drm_cb_hotplug(0x200, 1);
    assert(events == 1 && devices[1].crtcs[1].base.vblanks == 1);
    nv_rs_drm_cb_gpu_suspend(0x200);
    nv_rs_drm_cb_gpu_resume(0x200);
    assert(events == 2 && polls == 0 && devices[1].crtcs[1].base.vblanks == 3);
    nv_rs_drm_cb_hotplug(0x300, 1); /* not ours */
    drm[1].unplugged = true;
    nv_rs_drm_cb_hotplug(0x200, 1);
    modeset = false;
    nv_rs_drm_cb_hotplug(0x100, 1);
    assert(events == 2 && !nv_rs_drm_list_lock.held);
    for (int i = 0; i < 2; i++)
        assert(drm[i].refs == 0 && drm[i].sections == 0);
    return 0;
}
"""


class DrmHotplugListLock(unittest.TestCase):
    def test_no_event_under_the_lock_the_vblank_callback_takes(self):
        source = DRM_SOURCE.read_text()
        funcs = [extract_function(source, f"static {name}(") for name in (
            "struct drm_device *nv_rs_drm_get_modeset_dev", "void nv_rs_drm_cb_gpu_suspend",
            "void nv_rs_drm_send_hotplug", "void nv_rs_drm_cb_gpu_resume", "void nv_rs_drm_cb_hotplug",
            "void nv_rs_drm_cb_vblank")]
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "hotplug"
            subprocess.run(["cc", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                           input="\n".join([MOCK, *funcs, MAIN]), text=True, check=True)
            subprocess.run([probe], check=True, timeout=15)


if __name__ == "__main__":
    unittest.main()
