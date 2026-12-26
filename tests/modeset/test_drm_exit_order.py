#!/usr/bin/env python3
"""Host test: nvidia_rs_drm module exit must turn heads off before disconnecting KMS callbacks.

nv_rs_drm_exit() used to call nv_kms.set_drm_callbacks(NULL) first and only then
drm_dev_unplug() + drm_atomic_helper_shutdown() via nv_rs_drm_destroy_device(). The
shutdown commit (and the fbdev framebuffer removal done by drm_dev_unplug()) waits for
vblank/flip_done on every active CRTC, but nv_rs_drm_cb_vblank() is no longer called once
the callbacks are gone. On silicon (RTX 5070 Ti, GB203, two active heads) that cost a
drm_atomic_helper_wait_for_vblanks WARN plus "flip_done timed out" per CRTC and ~27 s per
rmmod; with heads shut down first, nvidia_rs_drm exit took 81 ms.
"""
import re
import sys
import unittest
from pathlib import Path

if str(Path(__file__).resolve().parents[2] / "tests/vm") not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests/vm"))
from cc_helper import cc_cmd  # noqa: E402

SRC = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-drm/nvidia_rs_drm.c"
MODESET = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"


def function_body(src, name):
    m = re.search(rf"\n(?:static )?(?:void|int) (?:__exit |__init )?{name}\(void\)\n\{{(.*?)\n\}}", src, re.S)
    return m.group(1) if m else None


class DrmExitOrder(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.body = function_body(SRC.read_text(), "nv_rs_drm_exit")

    def test_exit_found(self):
        self.assertIsNotNone(self.body)

    def test_heads_shut_down_before_callbacks_disconnect(self):
        body = self.body or ""
        shutdown = body.find("drm_atomic_helper_shutdown(")
        disconnect = body.find("set_drm_callbacks(NULL)")
        self.assertNotEqual(disconnect, -1, "set_drm_callbacks(NULL) not found")
        self.assertNotEqual(shutdown, -1, "no drm_atomic_helper_shutdown() in nv_rs_drm_exit")
        self.assertLess(shutdown, disconnect,
                        "heads must be shut down while the vblank callback is still connected")

    def test_shutdown_not_under_list_lock(self):
        # nv_rs_drm_cb_vblank() takes nv_rs_drm_list_lock to deliver the vblanks the shutdown
        # commit waits for, so the shutdown itself must run with that lock dropped.
        body = self.body or ""
        shutdown = body.find("drm_atomic_helper_shutdown(")
        before = body[:shutdown]
        self.assertEqual(before.count("mutex_lock(&nv_rs_drm_list_lock)"),
                         before.count("mutex_unlock(&nv_rs_drm_list_lock)"))

    def test_devices_pinned_across_shutdown(self):
        body = self.body or ""
        self.assertIn("drm_dev_get(", body)
        self.assertIn("drm_dev_put(", body)


class DrmTeardownRetention(unittest.TestCase):
    """A timed-out Window update and a failed teardown disable must keep the fbs pinned."""

    @classmethod
    def setUpClass(cls):
        cls.src = SRC.read_text()

    def test_timeout_pins_every_kicked_off_fb(self):
        src = self.src
        # Both the flush failure arm and the deferred retry arm pin the fbs on -ETIMEDOUT,
        # and the old "move pending -> single in-flight slot" hand-off (which a newer flush
        # could bypass) is gone.
        for fn in ("nv_rs_crtc_flip_retry_fn", "nv_rs_crtc_atomic_flush_kms"):
            held = re.findall(r"nv_rs_crtc_hold_inflight_locked\(\s*nv_crtc,([^;]*);", func(src, fn))
            self.assertEqual(len(held), 2, fn)
            self.assertRegex(held[0], r"pending_primary_fb|ps->fb", fn)
            self.assertRegex(held[1], r"pending_cursor_fb|cs->fb", fn)
        self.assertNotIn("inflight_primary_fb", src)

    def test_gpu_remove_never_defers_hw_retry_after_pci_removal(self):
        # PCI access is retired as soon as the remove callback returns: no retry worker may touch
        # display MMIO later. The quiesce is best effort and the KMS device is always detached
        # (GPU removal follows #2020), then the CRTC pins go.
        drop = func(self.src, "nv_rs_drm_drop_unplugged")
        self.assertNotIn("nv_rs_drm_quiesce_or_defer", drop)
        self.assertNotIn("quiesce", drop)
        unplug = func(self.src, "nv_rs_drm_unplug_locked")
        order = [unplug.index(x) for x in ("drm_dev_unplug(dev);", "drm_atomic_helper_shutdown(dev);",
                                           "nv_rs_drm_teardown_kms(found);", "list_del_init(&found->link);")]
        self.assertEqual(order, sorted(order))
        teardown = func(self.src, "nv_rs_drm_teardown_kms")
        order = [teardown.index(x) for x in ("nv_rs_drm_quiesce_crtcs(nv_dev);", "nv_rs_drm_detach_kms(nv_dev)",
                                             "nv_rs_drm_release_crtc_fbs(nv_dev);")]
        self.assertEqual(order, sorted(order))

    def test_inflight_nodes_reserved_before_kickoff(self):
        src = self.src
        # hold_inflight no longer allocates (no leak-on-ENOMEM path) and takes a spare.
        hold = re.search(r"\nstatic void nv_rs_crtc_hold_inflight_locked\(.*?\n\}", src, re.S)
        self.assertIsNotNone(hold)
        self.assertNotIn("kzalloc", hold.group(0))
        self.assertNotIn("pinning fb permanently", src)
        # every commit_head caller that can pin reserves first and only submits when it did.
        for fn in ("nv_rs_crtc_flip_retry_fn", "nv_rs_crtc_atomic_flush_kms"):
            body = re.search(rf"\nstatic void {fn}\(.*?\n\}}", src, re.S).group(0)
            reserve = body.find("nv_rs_inflight_reserve_locked(")
            commit = body.find("nv_rs_drm_light_head(")
            self.assertNotEqual(reserve, -1, fn)
            self.assertLess(reserve, commit, f"{fn}: reserve must precede kickoff")
            self.assertIn("nv_rs_inflight_unreserve(", body, fn)

    def test_every_post_reservation_failure_pins_not_only_etimedout(self):
        # A Core completion wait fails with -EBUSY AFTER the cursor was submitted.
        for fn in ("nv_rs_crtc_flip_retry_fn", "nv_rs_crtc_atomic_flush_kms"):
            body = re.search(rf"\nstatic void {fn}\(.*?\n\}}", self.src, re.S).group(0)
            self.assertNotRegex(
                body, r"if \(rc == -ETIMEDOUT\) \{\s*nv_rs_crtc_hold_inflight_locked", fn)
            self.assertRegex(body, r"if \(reserved\) \{\s*nv_rs_crtc_hold_inflight_locked", fn)

    def test_primary_without_scanout_source_rejected_in_atomic_check(self):
        src = self.src
        self.assertIn("static bool nv_rs_fb_has_scanout_source(", src)
        chk = re.search(r"\nstatic int nv_rs_plane_atomic_check\(.*?\n\}", src, re.S).group(0)
        self.assertRegex(chk, r"if \(!nv_rs_kms_enter\(nv_dev, &idx\)\)\s*ret = -ENODEV;\s*else if \(!nv_rs_fb_has_scanout_source\(")
        tail = chk[chk.index("nv_rs_fb_has_scanout_source("):]
        self.assertRegex(tail, r"ret = -EINVAL;\s*nv_rs_kms_exit\(idx\);\s*if \(ret\)\s*return ret;")

    def test_no_unreachable_deferred_teardown_machinery(self):
        # The retry worker could never be scheduled (exit has exiting=true, gpu_remove handles its
        # own device), so it is gone; a failed quiesce alone does not leak the device (#2020).
        for gone in ("nv_rs_drm_teardown_work", "nv_rs_drm_teardown_run",
                     "nv_rs_drm_quiesce_or_defer", "teardown_link", "leaking drm device",
                     "nv_rs_drm_retire_leaked_revokers", "nv_rs_gem_retire_bar1_revoker"):
            self.assertNotIn(gone, self.src)
        body = func(self.src, "nv_rs_drm_destroy_device")
        self.assertLess(body.index("nv_rs_drm_teardown_kms(nv_dev);"), body.index("drm_dev_put(nv_dev->dev);"))

    def test_kms_ops_handoff_is_size_checked(self):
        self.assertRegex(self.src, r"nv_rs_kms_get_ops_v2\(&nv_kms, NV_RS_KMS_ABI_VERSION,\s*sizeof\(nv_kms\),\s*sizeof\(struct nv_rs_kms_head_commit\)\);\s*if \(ret\)\s*return ret;")


QUIESCE_HARNESS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
typedef uint32_t u32;
#define NV_RS_KMS_MAX_HEADS 4U
static int locked;
/* The push buffers and hw_* state belong to dev->commit_lock. */
#define mutex_lock(l) (assert((l) == &dev->commit_lock), locked++)
#define mutex_unlock(l) (assert((l) == &dev->commit_lock), locked--)
struct nv_rs_kms_head_state { bool hw_active, hw_detach_pending, hw_scanout_live, hw_dsc_enabled; };
struct nv_rs_kms_device { u32 h_client; bool gpu_removed; int commit_lock; struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS]; };
static u32 detach_ok_mask, detach_calls, win_ok_mask = ~0U;
/* The core detach turns the window off first, and leaves hw_scanout_live set when it did not go off. */
static int kms_hw_detach_head_core(struct nv_rs_kms_device *d, u32 h) {
    assert(locked == 1); detach_calls |= 1U << h;
    if ((win_ok_mask >> h) & 1U) d->heads[h].hw_scanout_live = false;
    return (detach_ok_mask >> h) & 1U ? 0 : -16;
}
%s
int main(void) {
    struct nv_rs_kms_device d = { .h_client = 0x55 };
    d.heads[0].hw_active = true; d.heads[0].hw_dsc_enabled = true;
    d.heads[1].hw_detach_pending = true;
    d.heads[2].hw_scanout_live = true;
    /* Head 1 detach unconfirmed: -EBUSY, its state kept, others cleared, root untouched. */
    detach_ok_mask = 0x5U;
    assert(kms_quiesce_scanout(&d) == -16);
    assert(detach_calls == 0x7U && locked == 0);
    assert(!d.heads[0].hw_active && d.heads[0].hw_dsc_enabled);
    assert(d.heads[1].hw_detach_pending && !d.heads[0].hw_detach_pending);
    assert(!d.heads[2].hw_scanout_live);
    assert(d.h_client == 0x55);
    /* Retry confirms head 1 and does not touch heads already quiesced. */
    detach_calls = 0; detach_ok_mask = 0x2U;
    assert(kms_quiesce_scanout(&d) == 0 && detach_calls == 0x2U && !d.heads[1].hw_detach_pending);
    assert(d.h_client == 0x55);
    /* A window that does not go off keeps the head live, although Core was detached. */
    d.heads[3].hw_scanout_live = true;
    detach_calls = 0; detach_ok_mask = ~0U; win_ok_mask = ~0x8U;
    assert(kms_quiesce_scanout(&d) == -16 && detach_calls == 0x8U);
    assert(d.heads[3].hw_scanout_live && d.heads[3].hw_detach_pending); /* the next enable is a full modeset */
    win_ok_mask = ~0U; detach_calls = 0;
    assert(kms_quiesce_scanout(&d) == 0 && detach_calls == 0x8U && !d.heads[3].hw_scanout_live);
    /* A removed GPU's BAR is never touched. */
    d.heads[3].hw_scanout_live = true; d.gpu_removed = true;
    detach_calls = 0;
    assert(kms_quiesce_scanout(&d) == -19 && !detach_calls && locked == 0);
    return 0;
}
"""


class KmsQuiesceScanout(unittest.TestCase):
    """DRM's last-resort quiesce only retries the Window, then Core head detach; close keeps the ordered teardown."""

    @classmethod
    def setUpClass(cls):
        cls.src = MODESET.read_text()

    def test_modeset_core_timeout_records_latched_dsc(self):
        m = re.search(r"\nstatic int kms_hw_commit_head\(.*?\n\}", self.src, re.S)
        self.assertIsNotNone(m)
        arm = re.search(r"NVDISP_CORE_UPDATE, 0x1U\);\s*nvdisp_pb_kickoff\(core_ctrl, dev->core_put\);\s*"
                        r"if \(!nvdisp_pb_wait_idle\(core_ctrl, dev->core_put\) \|\|\s*"
                        r"!kms_wait_core_idle_gsp\(dev\)\) \{(.*?)return -EBUSY;", m.group(0), re.S)
        self.assertIsNotNone(arm)
        # Core may scan compressed pixels: the next disable must see prev_dsc.
        self.assertIn("hs->hw_dsc_enabled = (hs->pending_dsc_plan.dsc_enabled != 0U);", arm.group(1))
        self.assertIn("hs->hw_dsc_plan = hs->pending_dsc_plan;", arm.group(1))

    def test_open_has_no_retired_filter(self):
        m = re.search(r"\nstatic int kms_open_device\(.*?\n\}", self.src, re.S)
        self.assertIsNotNone(m)
        self.assertNotIn("->retired", m.group(0))

    def test_quiesce_detaches_heads_and_frees_nothing(self):
        import subprocess
        import tempfile

        m = re.search(r"\nstatic int kms_quiesce_scanout\(.*?\n\}", self.src, re.S)
        self.assertIsNotNone(m)
        body = m.group(0)
        self.assertNotIn("kms_rm_free_status", body)
        harness = QUIESCE_HARNESS.replace("%s", "#define EBUSY 16\n#define ENODEV 19\n" + body)
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "quiesce_probe"
            subprocess.run([*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                           input=harness, text=True, check=True)
            subprocess.run([str(exe)], check=True)

def func(src, name):
    m = re.search(rf"\nstatic (?:int|void|bool|u64|long) {name}\([^;{{]*\{{.*?\n\}}", src, re.S)
    assert m, name
    return m.group(0)


REMOVE_HARNESS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
typedef uint32_t u32;
#define NV_RS_KMS_MAX_HEADS 2
typedef struct { int v; } atomic_t;
#define atomic_set(a, x) ((a)->v = (x))
#define down_read(x) (assert((x) == &nv_rs_drm_lifecycle_rwsem), lifecycle++)
#define up_read(x) (assert((x) == &nv_rs_drm_lifecycle_rwsem), lifecycle--)
#define mutex_lock(x) (lock_log[lock_n++] = (x), locked++)
#define mutex_unlock(x) (locked--)
/* The session list is walked holding at least nv_rs_kms_open_lock (outer, spans a close). */
#define list_for_each_entry(pos, head, member) \
    for (u32 _i = 0; _i < 3U && ((pos) = &devs[_i], assert(locked >= 1), 1); _i++)
struct nv_rs_kms_head { atomic_t vblank_enabled; int vblank_irq_slot; bool vblank_irq_armed; };
struct nv_rs_kms_device { u32 gpu_id; bool gpu_removed; struct nv_rs_kms_head heads[NV_RS_KMS_MAX_HEADS];
                          int hotplug_irq_slot, hotplug_work; };
static struct nv_rs_kms_device devs[3] = {
    {1, false, {{{1}, 3, true}, {{1}, -1, true}}, 7, 0}, {2, false, {{{1}, 4, true}, {{0}, -1, false}}, 8, 0},
    {1, false, {{{0}, -1, false}, {{1}, 5, true}}, -1, 0}};
static int lifecycle, locked, lock_n, nv_rs_kms_lock, nv_rs_kms_open_lock, nv_rs_kms_devices, nv_rs_drm_lifecycle_rwsem, drm_removed;
static int *lock_log[16];
static u32 unreg[8], unreg_n, settled, dropped, revoked, removing, revoked_files;
/* #2020: the removal is announced before DRM, and NVKMS file references go after the BAR1 revoke. */
static void kms_set_gpu_removing(u32 id, bool on) { assert(id == 1 && on && locked == 0 && drm_removed == 0); removing++; }
static void nv_rs_modeset_revoke_gpu_devices(u32 id) { assert(id == 1 && locked == 0 && revoked == 1); revoked_files++; }
/* Unregistering waits for in-flight callbacks: only the outer open_lock may be held. */
static void nv_rs_modeset_unregister_irq_callback(u32 slot) { assert(locked == 1); unreg[unreg_n++] = slot; }
/* The hotplug callback queues the work, so it is cancelled only after every slot is gone. The work takes nv_rs_kms_lock. */
static void cancel_work_sync(int *work) { assert(locked == 1 && unreg_n == 3); ++*work; }
static struct { void (*gpu_remove)(u32); } nv_rs_drm_cbs;
static bool nv_rs_drm_cbs_set = true;
static void drm_remove(u32 id) {
    assert(id == 1 && lifecycle == 1 && locked == 0 && !devs[0].gpu_removed && !devs[2].gpu_removed);
    drm_removed++;
}
/* Pending display cleanup ends while the session may still reach RM: after DRM, before the mark. */
static void kms_settle_removed_dev(struct nv_rs_kms_device *d)
{ assert(d->gpu_id == 1 && locked == 1 && drm_removed == 1 && !d->gpu_removed); d->gpu_removed = true; settled++; }
static void kms_drop_retained_removed_locked(u32 id)
{ assert(id == 1 && locked == 2 && devs[0].gpu_removed && devs[2].gpu_removed); dropped++; }
/* BAR1 mappings go last: no new one can start once the mark is set, and the revoke may close a session. */
static void kms_revoke_bar1(u32 id, bool include_static)
{ assert(id == 1 && include_static && locked == 0 && devs[0].gpu_removed && devs[2].gpu_removed); revoked++; }
%s
int main(void) {
    nv_rs_drm_cbs.gpu_remove = drm_remove;
    nv_rs_ms_cb_remove(1);
    assert(drm_removed == 1 && settled == 2 && dropped == 1 && revoked == 1 && locked == 0 && lifecycle == 0);
    assert(removing == 1 && revoked_files == 1);
    assert(lock_log[0] == &nv_rs_kms_open_lock && lock_log[1] == &nv_rs_kms_lock);
    for (int i = 2; i < lock_n; i++)
        assert(lock_log[i] == &nv_rs_kms_lock);
    assert(devs[0].gpu_removed && !devs[1].gpu_removed && devs[2].gpu_removed);
    /* Removed sessions give back every slot; the other GPU keeps its slots and vblank state. */
    assert(unreg_n == 3 && unreg[0] == 3 && unreg[1] == 7 && unreg[2] == 5);
    for (int d = 0; d < 3; d += 2) {
        assert(devs[d].hotplug_irq_slot == -1);
        for (int h = 0; h < NV_RS_KMS_MAX_HEADS; h++)
            assert(devs[d].heads[h].vblank_irq_slot == -1 && devs[d].heads[h].vblank_enabled.v == 0 &&
                   !devs[d].heads[h].vblank_irq_armed);
    }
    assert(devs[0].hotplug_work == 1 && devs[1].hotplug_work == 0 && devs[2].hotplug_work == 1);
    assert(devs[1].heads[0].vblank_irq_armed);
    assert(devs[1].heads[0].vblank_irq_slot == 4 && devs[1].hotplug_irq_slot == 8 && devs[1].heads[0].vblank_enabled.v == 1);
    return 0;
}
"""


REMOVE_RACE_HARNESS = r"""
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <pthread.h>
#include <semaphore.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#include <unistd.h>
typedef uint32_t u32;
#define __iomem
#define NV_RS_KMS_MAX_HEADS 2
typedef struct { int v; } atomic_t;
#define atomic_set(a, x) ((a)->v = (x))
#define down_read(x) ((void)(x))
#define up_read(x) ((void)(x))
static sem_t entered, leave, blocked;
/* Error-checking mutexes: a recursive lock fails instead of hanging. A caller that has to wait says so. */
#define mutex_lock(m) do { if (pthread_mutex_trylock(m)) { sem_post(&blocked); assert(pthread_mutex_lock(m) == 0); } } while (0)
#define mutex_unlock(m) assert(pthread_mutex_unlock(m) == 0)
#define MUTEX PTHREAD_ERRORCHECK_MUTEX_INITIALIZER_NP
#define list_for_each_entry(pos, head, member) for (u32 _i = 0; _i < 2U && ((pos) = &devs[_i], 1); _i++)
struct nv_rs_kms_head_state { atomic_t vblank_enabled; int vblank_irq_slot; bool vblank_irq_armed;
    bool hw_dsc_enabled, hw_active, hw_scanout_live, hw_win_off, hw_win_off_unconfirmed, hw_detach_pending, active; u32 hw_dpy_id, dpy_id, mode, flip_seq; };
struct nv_rs_kms_device { u32 gpu_id, h_client, num_heads, win_put[NV_RS_KMS_MAX_HEADS]; bool gpu_removed; pthread_mutex_t commit_lock;
    u32 dsc_teardown_sink_mask, dsc_teardown_fec_mask, dsc_teardown_fec_ready_mask;
    int hotplug_irq_slot, hotplug_work; struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS]; };
struct nv_rs_kms_head_commit { u32 head, enable, dpy_id, mode; };
static struct nv_rs_kms_device devs[2] = {
    { .gpu_id = 1, .h_client = 1, .num_heads = 1, .commit_lock = MUTEX, .hotplug_irq_slot = -1,
      .dsc_teardown_sink_mask = 2, .heads = {{ .vblank_irq_slot = -1 }, { .vblank_irq_slot = -1 }} },
    { .gpu_id = 2, .h_client = 1, .num_heads = 1, .commit_lock = MUTEX, .hotplug_irq_slot = -1 } };
static pthread_mutex_t nv_rs_kms_lock = MUTEX, nv_rs_kms_open_lock = MUTEX;
static int nv_rs_drm_lifecycle_rwsem, commits, revoked, dsc_teardowns;
static struct { void (*gpu_remove)(u32); } nv_rs_drm_cbs;
static bool nv_rs_drm_cbs_set;
static void nv_rs_modeset_unregister_irq_callback(u32 slot) { (void)slot; }
static void kms_revoke_bar1(u32 id, bool all) { (void)id; (void)all; revoked++; }
static void kms_drop_retained_removed_locked(u32 id) { (void)id; }
static void kms_set_gpu_removing(u32 id, bool on) { (void)id; (void)on; }
static void nv_rs_modeset_revoke_gpu_devices(u32 id) { (void)id; }
static void kms_virtual_set_period(struct nv_rs_kms_head_state *hs) { (void)hs; }
static void kms_dp_adopt_retained_cleanups_locked(struct nv_rs_kms_device *d) { (void)d; }
static void kms_dp_log_dropped_cleanup(u32 a, u32 b, u32 c, u32 d) { (void)a; assert(!b && !c && !d); } /* the teardown worked */
static void kms_vblank_sem_start(struct nv_rs_kms_head_state *hs) { (void)hs; }
static void cancel_work_sync(int *work) { (void)work; }
#define kms_fail(rc, ...) (rc)
/* The real helpers take nv_rs_kms_lock themselves. */
static void touch_kms(void) { mutex_lock(&nv_rs_kms_lock); mutex_unlock(&nv_rs_kms_lock); }
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c) { (void)d; (void)a; (void)b; (void)c; touch_kms(); }
static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *d) { touch_kms(); return d->dsc_teardown_sink_mask; }
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *d, u32 b)
{ assert(!d->gpu_removed && b == 2); touch_kms(); d->dsc_teardown_sink_mask &= ~b; dsc_teardowns++; return true; }
static bool kms_win_wait_drained(void *c, u32 p) { (void)c; (void)p; return true; }
static bool flip_during_wait; /* another commit uses the window while this one waits for it to go off */
static bool nvdisp_win_wait_off(struct nv_rs_kms_device *d, void *c)
{
    (void)c;
    mutex_lock(&d->commit_lock); /* the wait does not hold it */
    d->win_put[0] += flip_during_wait;
    mutex_unlock(&d->commit_lock);
    return true;
}
enum { WINDOW_OFF = 7 }; /* dpy_id of a commit that turns the window off */
static int kms_hw_commit_head(struct nv_rs_kms_device *d, const struct nv_rs_kms_head_commit *c, void **w, u32 *p)
{
    if (c->dpy_id == WINDOW_OFF) {
        d->heads[0].hw_win_off = true;
        *w = d;
        *p = ++d->win_put[0];
    }
    __atomic_add_fetch(&commits, 1, __ATOMIC_SEQ_CST);
    if (d->gpu_id == 1) {
        sem_post(&entered);
        sem_wait(&leave);
        assert(!__atomic_load_n(&d->gpu_removed, __ATOMIC_SEQ_CST)); /* not marked while it programs */
    }
    touch_kms();
    return 0;
}
%s
static struct nv_rs_kms_head_commit c = { .head = 0, .enable = 1 };
static void *commit_fn(void *a) { (void)a; assert(kms_commit_head(&devs[0], &c) == 0); return NULL; }
static void *remove_fn(void *a) { (void)a; nv_rs_ms_cb_remove(1); return NULL; }
int main(void) {
    pthread_t t, r;

    alarm(20);
    sem_init(&entered, 0, 0);
    sem_init(&leave, 0, 0);
    sem_init(&blocked, 0, 0);
    pthread_create(&t, NULL, commit_fn, NULL);
    sem_wait(&entered);
    pthread_create(&r, NULL, remove_fn, NULL);
    sem_wait(&blocked); /* the removal waits for the commit; alarm() ends a removal that does not */
    assert(!__atomic_load_n(&devs[0].gpu_removed, __ATOMIC_SEQ_CST) && !revoked);
    assert(kms_commit_head(&devs[1], &c) == 0 && commits == 2); /* the other GPU is not held up */
    sem_post(&leave);
    pthread_join(t, NULL);
    pthread_join(r, NULL);
    assert(devs[0].gpu_removed && !devs[1].gpu_removed && revoked == 1 && dsc_teardowns == 1);
    assert(kms_commit_head(&devs[0], &c) == -ENODEV && commits == 2);

    /* A finished window-off wait marks the scanout stopped, unless a later commit used the window meanwhile. */
    c.dpy_id = WINDOW_OFF;
    for (int later = 1; later >= 0; later--) {
        devs[1].heads[0].hw_scanout_live = true;
        flip_during_wait = later;
        assert(kms_commit_head(&devs[1], &c) == 0);
        assert(devs[1].heads[0].hw_scanout_live == later);
    }
    return 0;
}
"""


DETACH_KMS_HARNESS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#define WRITE_ONCE(x, v) ((x) = (v))
#define mutex_lock(m) assert(!(*(m))++)
#define mutex_unlock(m) assert(!--(*(m)))
#define wait_event(q, c) ((void)(q), assert(c))
#define list_for_each_entry_safe(p, n, h, m) \
    for (int _i = 0; (void)(n), _i < 3 && ((p) = (*(h))[_i], 1); _i++)
#define list_del_init(l) (*(l) = 0)
enum { NV_RS_GEM_NVKMS, NV_RS_GEM_PRIME_FENCE_CTX };
struct nv_rs_kms_device { int closed; bool freed; };
struct nv_rs_kms_memory { bool is_vidmem; void *pages; int disowned; };
struct nv_rs_gem_object { int base, dev_link, kind, zapped, wc_unmaps, fbdev_unmaps; bool tracked, kms_disowned, is_fbdev_client; struct nv_rs_kms_memory *kms_mem; };
struct nv_rs_drm_device { unsigned int gpu_id; bool mode_config_inited; int *dev; struct nv_rs_kms_device *kms_dev; int semsurf_cancels_wq, gem_lock, kms_detached;
                          struct nv_rs_gem_object *gem_list[3]; };
static int nv_rs_kms_srcu, frees;
static void synchronize_srcu(int *s) { (void)s; }
static void nv_rs_cancel_device_semsurf_fences(struct nv_rs_drm_device *d) { (void)d; }
static bool nv_rs_semsurf_cancels_idle(struct nv_rs_drm_device *d) { (void)d; return true; }
static void nv_rs_gem_zap_mappings(int *base) { ((struct nv_rs_gem_object *)base)->zapped++; }
static void nv_rs_gem_detach_bar1_revoker(struct nv_rs_gem_object *g) { (void)g; }
static void nv_rs_prime_fence_unmap_bar1(struct nv_rs_gem_object *g) { (void)g; }
static void nv_rs_fbdev_unmap_bar1(struct nv_rs_gem_object *g) { assert(g->kms_mem && !g->kms_mem->disowned); g->fbdev_unmaps++; }
static void nv_rs_gem_unmap_bar1_wc(struct nv_rs_gem_object *g) { assert(g->kms_mem); g->wc_unmaps++; }
static void complete_all(int *c) { ++*c; }
static void disown(struct nv_rs_kms_device *k, struct nv_rs_kms_memory *m) { assert(!k->closed); m->disowned++; }
static void give_free(struct nv_rs_kms_device *k, struct nv_rs_kms_memory *m) { (void)k; (void)m; frees++; }
static bool close_dev(struct nv_rs_kms_device *k) { k->closed++; return k->freed; }
static struct { void (*disown_memory)(struct nv_rs_kms_device *, struct nv_rs_kms_memory *);
                void (*free_memory)(struct nv_rs_kms_device *, struct nv_rs_kms_memory *);
                bool (*close_device)(struct nv_rs_kms_device *); } nv_kms = { disown, give_free, close_dev };
#define pr_err(...) ((void)0)
static bool off;
static int released, poll_finis;
static void drm_kms_helper_poll_fini(int *dev) { assert(dev); poll_finis++; }
static bool nv_rs_drm_quiesce_crtcs(struct nv_rs_drm_device *d) { assert(d->kms_dev || !off); return off; }
static void nv_rs_drm_release_crtc_fbs(struct nv_rs_drm_device *d) { assert(!d->kms_dev); released++; }
%s
int main(void) {
    struct nv_rs_kms_device kms = { 0 };
    struct nv_rs_kms_memory vram = { .is_vidmem = true }, sys = { .pages = &sys }, no_pages = { 0 };
    struct nv_rs_gem_object g[3] = { { .tracked = true, .is_fbdev_client = true, .kms_mem = &vram }, { .tracked = true, .kms_mem = &sys },
                                     { .tracked = true, .kms_mem = &no_pages } };
    struct nv_rs_drm_device dev = { .kms_dev = &kms, .gem_list = { &g[0], &g[1], &g[2] } };

    /* The display may still scan any of it out, so nothing is freed; only pages stay with their object. */
    nv_rs_drm_detach_kms(&dev);
    assert(!frees && vram.disowned == 1 && sys.disowned == 1 && no_pages.disowned == 1);
    assert(!g[0].kms_mem && g[1].kms_mem == &sys && !g[2].kms_mem);
    assert(!g[0].kms_disowned && g[1].kms_disowned && !g[2].kms_disowned);
    for (int i = 0; i < 3; i++)
        assert(g[i].zapped == 1 && g[i].wc_unmaps == (g[i].kms_mem == NULL) && !g[i].tracked);
    assert(g[0].fbdev_unmaps == 1 && !g[1].fbdev_unmaps && !g[2].fbdev_unmaps); /* before the memory goes */
    assert(!dev.kms_dev && dev.kms_detached == 1 && kms.closed == 1 && !dev.gem_lock);
    assert(!nv_rs_drm_detach_kms(&dev)); /* no KMS device any more, so no verdict */
    assert(kms.closed == 1);
    /* The CRTC framebuffers stay only if neither the heads nor the RM client are confirmed gone. */
    for (int i = 0; i < 4; i++) {
        off = i & 1; kms.freed = i & 2; released = poll_finis = 0; dev.kms_dev = &kms;
        dev.mode_config_inited = true; dev.dev = &released;
        for (int k = 0; k < 3; k++)
            g[k].kms_mem = NULL;
        nv_rs_drm_teardown_kms(&dev);
        assert(released == (i != 0) && poll_finis == (i == 0)); /* no work left behind on a kept device */
        off = false;
        nv_rs_drm_teardown_kms(&dev); /* a second teardown does not drop what the first one kept */
        assert(released == (i != 0));
    }
    return 0;
}
"""


# The CRTC holds the last reference of an imported and of an fbdev framebuffer; the put is the real one.
LAST_FB_REF_HARNESS = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdlib.h>
typedef unsigned int u32;
#define container_of(p, t, m) ((t *)((char *)(p) - offsetof(t, m)))
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define mutex_lock(m) assert(!(*(m))++)
#define mutex_unlock(m) assert(!--(*(m)))
#define mutex_destroy(m) ((void)(m))
#define spin_lock_irqsave(l, f) ((void)(l), (f) = 0)
#define spin_unlock_irqrestore(l, f) ((void)(l), (void)(f))
#define NV_RS_KMS_MAX_HEADS 8
#define DMA_TO_DEVICE 1
#define pr_err(...) (kept++)
struct list_head { struct list_head *next, *prev; };
#define list_for_each_entry_safe(p, n, h, m) \
    for (p = container_of((h)->next, typeof(*p), m), n = container_of(p->m.next, typeof(*p), m); \
         &p->m != (h); p = n, n = container_of(n->m.next, typeof(*n), m))
static void list_del(struct list_head *l) { l->next->prev = l->prev; l->prev->next = l->next; }
static void list_del_init(struct list_head *l) { list_del(l); l->next = l->prev = l; }
enum { NV_RS_GEM_DMABUF = 1, NV_RS_GEM_USERMEMORY, NV_RS_GEM_FENCE_CTX, NV_RS_GEM_PRIME_FENCE_CTX, NV_RS_GEM_FBDEV };
struct sg_table { int maps; };
struct device { int x; };
struct pci_dev { struct device dev; };
struct drm_device { int event_lock, refs; };
struct drm_gem_object { struct drm_device *dev; int refs; };
struct drm_framebuffer { int refs; struct drm_gem_object *obj[4]; };
struct nv_rs_drm_fb { struct drm_framebuffer base; };
struct dma_fence { int x; };
struct drm_pending_vblank_event { struct { struct dma_fence *fence; } base; };
struct nv_rs_inflight_fb { struct list_head link; struct drm_framebuffer *fb; };
struct nv_rs_kms_device { int x; };
struct nv_rs_kms_memory { int x; };
struct atomic { int x; };
struct mm { struct atomic pinned_vm; };
struct drm_crtc { struct drm_device *dev; };
struct nv_rs_drm_crtc { struct drm_crtc base; int pending_lock; struct drm_framebuffer *pending_primary_fb, *pending_cursor_fb;
    struct list_head inflight_fbs; struct drm_framebuffer *active_primary_fb, *active_cursor_fb;
    struct drm_pending_vblank_event *pending_event; bool has_pending_commit, win_update_in_flight; u32 pending_retries; };
struct nv_rs_drm_device { u32 gpu_id, num_heads; int gem_lock, kms_detached; bool mode_config_inited; struct drm_device *dev; struct pci_dev *pdev;
    struct nv_rs_drm_crtc *crtcs; };
struct nv_rs_gem_object { struct drm_gem_object base; int kind; struct nv_rs_drm_device *nv_dev; bool tracked, kms_disowned, is_fbdev_client;
    struct list_head dev_link; struct sg_table *import_sgt, *fbdev_sgt; struct nv_rs_kms_memory *kms_mem; void **user_pages;
    long user_pages_count; struct mm *pinned_mm; int fence_ctx_lifecycle_lock, fence_signal_mutex, fbdev_vmap_lock; void *semsurf; };
#define to_nv_gem(o) container_of(o, struct nv_rs_gem_object, base)
#define to_nv_fb(f) container_of(f, struct nv_rs_drm_fb, base)
static int kept, nv_rs_kms_srcu, import_unmaps, fbdev_unmaps, live;
static void kfree(void *p) { live--; free(p); }
static void kvfree(void *p) { free(p); }
static void *make(size_t n) { live++; return calloc(1, n); }
static void dma_fence_set_error(struct dma_fence *f, int e) { (void)f; (void)e; }
static void drm_crtc_send_vblank_event(struct drm_crtc *c, struct drm_pending_vblank_event *e) { (void)c; (void)e; }
static struct nv_rs_kms_device *nv_rs_kms_enter(struct nv_rs_drm_device *d, int *idx) { (void)d; *idx = 0; return NULL; }
static void nv_rs_kms_exit(int idx) { (void)idx; }
static void wait_for_completion(int *c) { assert(*c); }
static int srcu_read_lock(int *s) { (void)s; return 0; }
static void unpin_user_pages(void **p, long n) { (void)p; (void)n; }
static void atomic64_sub(long n, struct atomic *a) { (void)n; (void)a; }
static void mmdrop(struct mm *m) { (void)m; }
static void dma_unmap_sgtable(struct device *d, struct sg_table *t, int dir, int a)
{ (void)d; (void)dir; (void)a; assert(t->maps-- == 1); fbdev_unmaps++; }
static void sg_free_table(struct sg_table *t) { assert(!t->maps); }
static void drm_prime_gem_destroy(struct drm_gem_object *o, struct sg_table *t)
{ (void)o; assert(t->maps-- == 1); import_unmaps++; }
static void drm_gem_object_release(struct drm_gem_object *o) { (void)o; }
static void drm_dev_put(struct drm_device *d) { d->refs--; }
static void give_free(struct nv_rs_kms_device *k, struct nv_rs_kms_memory *m) { (void)k; (void)m; }
static void semsurf_destroy(struct nv_rs_kms_device *k, void *s) { (void)k; (void)s; }
static struct { void (*free_memory)(struct nv_rs_kms_device *, struct nv_rs_kms_memory *);
                void (*semsurf_destroy)(struct nv_rs_kms_device *, void *); } nv_kms = { give_free, semsurf_destroy };
static void nv_rs_gem_release_kms(struct nv_rs_gem_object *g, struct nv_rs_kms_device *k,
                                  void (*f)(struct nv_rs_kms_device *, struct nv_rs_kms_memory *)) { (void)g; (void)k; (void)f; assert(0); }
static void nv_rs_fbdev_unmap_bar1(struct nv_rs_gem_object *g) { assert(!g->kms_mem); }
static void drm_framebuffer_cleanup(struct drm_framebuffer *f) { (void)f; }
static void nv_rs_gem_free_object(struct drm_gem_object *obj);
static void drm_gem_object_put(struct drm_gem_object *o) { if (!--o->refs) nv_rs_gem_free_object(o); }
static void nv_rs_fb_destroy(struct drm_framebuffer *fb);
static void drm_framebuffer_get(struct drm_framebuffer *f) { f->refs++; }
static void drm_framebuffer_put(struct drm_framebuffer *f) { if (!--f->refs) nv_rs_fb_destroy(f); }
static bool off, gone;
static void drm_kms_helper_poll_fini(struct drm_device *d) { (void)d; }
static bool nv_rs_drm_quiesce_crtcs(struct nv_rs_drm_device *d) { (void)d; return off; }
static bool nv_rs_drm_detach_kms(struct nv_rs_drm_device *d) { d->kms_detached = 1; return gone; }
%s
static struct drm_framebuffer *make_fb(struct nv_rs_drm_device *nv, struct sg_table *t, bool imported)
{
    struct nv_rs_drm_fb *fb = make(sizeof(*fb));
    struct nv_rs_gem_object *g = make(sizeof(*g));

    t->maps = 1; nv->dev->refs++;
    g->base.dev = nv->dev; g->base.refs = 1; g->nv_dev = nv;
    g->kind = imported ? NV_RS_GEM_DMABUF : NV_RS_GEM_FBDEV;
    *(imported ? &g->import_sgt : &g->fbdev_sgt) = t;
    fb->base.refs = 1; fb->base.obj[0] = &g->base;
    return &fb->base;
}
int main(void)
{
    for (int i = 0; i < 4; i++) /* neither confirmed, heads off, client gone, both */
        for (int pinned = 0; pinned < 2; pinned++) { /* active on the CRTC, or only pinned in flight */
            struct drm_device dev = { .refs = 1 };
            struct pci_dev pdev = { { 0 } };
            struct nv_rs_drm_crtc c = { .base = { &dev } };
            struct nv_rs_drm_device nv = { .num_heads = 1, .dev = &dev, .pdev = &pdev, .crtcs = &c, .mode_config_inited = true };
            struct sg_table *import = make(sizeof(*import)), *fbdev = make(sizeof(*fbdev));
            struct drm_framebuffer *a = make_fb(&nv, import, true), *b = make_fb(&nv, fbdev, false);

            c.inflight_fbs.next = c.inflight_fbs.prev = &c.inflight_fbs;
            if (pinned) {
                struct drm_framebuffer *fbs[2] = { a, b };
                for (int k = 0; k < 2; k++) {
                    struct nv_rs_inflight_fb *n = make(sizeof(*n));

                    n->fb = fbs[k];
                    n->link.next = &c.inflight_fbs; n->link.prev = c.inflight_fbs.prev;
                    n->link.prev->next = &n->link; c.inflight_fbs.prev = &n->link;
                }
            } else {
                c.active_primary_fb = a; c.active_cursor_fb = b;
            }
            off = i & 1; gone = i & 2; kept = import_unmaps = fbdev_unmaps = 0;
            nv_rs_drm_teardown_kms(&nv);
            assert(import_unmaps == (i != 0) && fbdev_unmaps == (i != 0) && kept == (i == 0));
            assert(dev.refs == (i ? 1 : 3) && import->maps == (i == 0));
            if (!i) { /* the kept mappings are intact: a later confirmed stop could still release them */
                assert(fbdev->maps == 1);
                nv_rs_drm_release_crtc_fbs(&nv);
                assert(import_unmaps == 1 && fbdev_unmaps == 1 && dev.refs == 1);
            }
            kfree(import);
        }
    assert(live == 0);
    return 0;
}
"""


DEAD_GPU_HARNESS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define __iomem
#define pr_info_ratelimited(...) ((void)0)
#define WRITE_ONCE(x, v) ((x) = (v))
#define NV_KMS_H_NVDISPLAY 1U
#define NVDISP_PB_PUT_LIMIT 4000U
#define NVDISP_PB_RING_BYTES 4096
#define NVDISP_PB_JUMP_0 0x20000000U
static u64 waited_us;
static u32 rm_calls;
#define udelay(us) (waited_us += (us))
#define usleep_range(lo, hi) (waited_us += (hi))
static u32 readl(const void *p) { (void)p; return 0xffffffffU; } /* the GPU is gone */
static void nvdisp_pb_kickoff(void *c, u32 p) { (void)c; (void)p; assert(0); }
struct nv_rs_modeset_dma_buf { void *cpu_va; };
struct nv_rs_kms_device { u32 h_client; struct { u32 core_channel_class, is_gsp_rm; } caps; };
static u32 kms_rm_control(u32 c, u32 o, u32 cmd, void *p, u32 n)
{ (void)c; (void)o; (void)cmd; (void)p; (void)n; rm_calls++; return 0x65U; /* NV_ERR_TIMEOUT */ }
%s
int main(void) {
    static u32 ring[1024];
    struct nv_rs_modeset_dma_buf pb = { ring };
    struct nv_rs_kms_device dev = { 1U, { 0xc77dU, 1U } };
    u32 put = 64U;

    assert(!nvdisp_pb_make_room(ring, &pb, &put, 64U) && put == 64U);
    put = 3990U; /* the wrap path */
    assert(!nvdisp_pb_make_room(ring, &pb, &put, 64U) && put == 3990U);
    assert(waited_us <= 2U * 20000U);
    waited_us = 0;
    assert(!nvdisp_pb_wait_idle(ring, 64U) && waited_us <= 100000U);
    waited_us = 0;
    assert(!kms_win_wait_drained(ring, 64U) && waited_us <= 306000U);
    assert(!kms_wait_core_idle_gsp(&dev) && rm_calls == 1U); /* the first RM failure ends it */
    return 0;
}
"""


REMOVED_IOCTL_HARNESS = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
typedef uint32_t u32;
typedef uint8_t u8;
#define __user
#define READ_ONCE(x) (x)
#define NV_KMS_H_DISP_COMMON 0x73U
#define NV0073_CMD_SPECIFIC_SET_MONITOR_POWER 0x00730295U
struct nv_rs_modeset_file { int unused; };
struct nv_rs_kms_ioctl_params { uint64_t address; u32 size; };
struct nv_rs_kms_device { bool gpu_removed, hw_channels_ready; char *disp_bar0; u32 h_client, dp_dpy_mask; };
#define pr_warn(...) ((void)0)
static struct nv_rs_kms_device dev;
static int locked, closes, reads, rm_calls, nv_rs_kms_lock;
static char bar0[16];
#define mutex_lock(m) ((void)(m), locked++)
#define mutex_unlock(m) ((void)(m), locked--)
static u32 readl(const char *a) { (void)a; reads++; return 0; }
static unsigned long copy_from_user(void *d, const void *s, unsigned long n) { memset(d, 0, n); (void)s; return 0; }
static unsigned long copy_to_user(void *d, const void *s, unsigned long n) { (void)d; (void)s; (void)n; return 0; }
static int nv_rs_nvkms_validate_check_lut_notifier(uint64_t a, u32 sz, u32 x, u32 y, u32 z) {
    (void)a; (void)sz; (void)x; (void)y; (void)z; return 0;
}
static bool nv_rs_modeset_has_disp_head(struct nv_rs_modeset_file *f, u32 a, u32 b, u32 c) {
    (void)f; (void)a; (void)b; (void)c; return true;
}
static bool nv_rs_modeset_get_device_info(struct nv_rs_modeset_file *f, u32 h, void *a, void *b, void *c,
                                          struct nv_rs_kms_device **out) {
    (void)f; (void)h; (void)a; (void)b; (void)c; *out = &dev; return true;
}
static void kms_close_device(struct nv_rs_kms_device *d) { assert(d == &dev && locked == 0); closes++; }
static u32 kms_rm_control(u32 c, u32 h, u32 cmd, void *p, u32 n) { (void)c; (void)h; (void)cmd; (void)p; (void)n; rm_calls++; return 0; }
%s
int main(void) {
    struct nv_rs_modeset_file f;
    struct nv_rs_kms_ioctl_params p = { .address = 0x1000, .size = 20 };
    dev = (struct nv_rs_kms_device){ .gpu_removed = true, .hw_channels_ready = true, .disp_bar0 = bar0, .h_client = 9 };
    assert(nv_rs_modeset_check_lut_notifier(&f, &p) == -ENODEV);
    assert(reads == 0 && closes == 1 && locked == 0);
    assert(kms_set_monitor_power_gsp(&dev, 1, false) == -ENODEV && rm_calls == 0);
    /* The same session before removal still reaches the hardware and RM. */
    dev.gpu_removed = false;
    assert(nv_rs_modeset_check_lut_notifier(&f, &p) == 0 && reads == 2 && closes == 2);
    assert(kms_set_monitor_power_gsp(&dev, 1, false) == 0 && rm_calls == 1);
    return 0;
}
"""


REMOVED_OPS_HARNESS = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
typedef uint32_t u32;
typedef uint64_t u64;
typedef uint8_t u8;
#define READ_ONCE(x) (x)
#define __iomem
#define __force
#define NV_KMS_H_DEVICE 1U
#define NV_KMS_H_SUBDEVICE 2U
struct page { int r; };
struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD(n) struct list_head n = { &n, &n }
#define spin_lock_irqsave(l, f) ((void)(l), (void)(f))
#define spin_unlock_irqrestore(l, f) ((void)(l), (void)(f))
#define list_splice_init(a, b) ((void)(a), (void)(b))
#define list_for_each_entry_safe(pos, n, head, member) for ((pos) = NULL, (n) = NULL; (pos) || (n); )
#define list_del_init(l) ((void)(l))
#define INIT_LIST_HEAD(l) ((void)(l))
static int parked;
#define list_add_tail(l, h) ((void)(l), (void)(h), parked++)
struct device { int r; };
struct sg_table { int r; };
#define DMA_TO_DEVICE 1
struct nv_rs_kms_memory { u32 page_count; u8 is_vidmem; u64 vram_token, bar1_phys, bar1_cookie;
                          u32 rm_mem_handle, rm_ctxdma_handle; u64 sysmem_pin_token; struct page **pages;
                          void *kmap_addr; int bar1_lock; };
struct nv_rs_kms_mem_entry { struct list_head link; struct nv_rs_kms_memory mem; u32 fb_slot, unconfirmed_ctxdma_handle;
                             struct sg_table *sysmem_dma_sgt; struct device *sysmem_dma_dev;
                             bool dma_unconfirmed, consumer_held, rm_pending; };
static int nv_rs_kms_disowned_lock __attribute__((unused));
struct nv_rs_kms_semsurf_waiter { struct list_head link; };
struct nv_rs_kms_semsurf { int lock; struct list_head waiters; u32 rm_client, rm_max_mem_handle, rm_sem_mem_handle,
                           rm_semsurf_handle; u64 *values; };
struct nv_rs_kms_mode_timings { u32 hdisplay; u32 pad; };
struct nv_rs_kms_head_commit { u32 head, dpy_id, connector_type, sor_index, fb_format; u64 sink_epoch;
                               struct nv_rs_kms_mode_timings mode; };
#define BUILD_BUG_ON(x) _Static_assert(!(x), #x)
static int warned;
#define nvdisp_fourcc_is_10bpc(f) ((f) == 1)
#define pr_warn(...) (warned++)
%ACCEPTED%
typedef struct { int v; } atomic_t;
typedef struct { long v; } atomic64_t;
#define atomic64_read(a) ((a)->v)
#define atomic_set(a, x) ((a)->v = (x))
#define atomic_xchg(a, x) ({ int _o = (a)->v; (a)->v = (x); _o; })
struct nv_rs_kms_device;
struct nv_rs_kms_head_state { struct nv_rs_kms_device *dev; atomic64_t hw_vblank_seq; u64 virt_vblank_seq; int vblank_work_lock, vblank_work; atomic_t hw_vblank_seen, vblank_enabled;
                              bool hw_active, hw_detach_pending; struct nv_rs_kms_accepted_mode accepted; bool accepted_10bpc, accepted_warned; };
static int rearms;
static bool kms_rearm_head_vblank_irq(struct nv_rs_kms_device *d, u32 h) { (void)d; (void)h; rearms++; return true; }
static int queued, nv_rs_kms_wq_obj, *nv_rs_kms_wq = &nv_rs_kms_wq_obj;
#define queue_delayed_work(wq, w, d) ((void)(wq), (void)(w), (void)(d), queued++)
#define kms_vblank_delay_jiffies(hs) ((void)(hs), 1)
#define kms_start_vblank_locked(hs) queue_delayed_work(nv_rs_kms_wq, &(hs)->vblank_work, kms_vblank_delay_jiffies(hs))
struct nv_rs_kms_device { u32 gpu_id, h_client, num_heads; bool gpu_removed, has_physical_connectors; int commit_lock, fb_slot_ida, retained_mem_lock, retained_mem_list; struct nv_rs_kms_head_state heads[1]; };
static int locked;
/* `accepted` belongs to dev->commit_lock. */
#define LOCK_WEIGHT(m) (strcmp(#m, "&dev->commit_lock") == 0 ? 1 : 100)
#define mutex_lock(m) ((void)(m), locked += LOCK_WEIGHT(m))
#define mutex_unlock(m) ((void)(m), locked -= LOCK_WEIGHT(m))
static int rm_frees, vram_frees, unmaps, zaps, iounmaps, vunmaps, puts, pin_releases, syncs, validated, validate_rc;
static bool validate_10bpc;
static void kms_zap_mem_bar1_revokers(struct nv_rs_kms_memory *m) { (void)m; zaps++; }
static void iounmap(void *p) { (void)p; iounmaps++; }
static void vunmap(void *p) { (void)p; vunmaps++; }
static void put_page(struct page *p) { (void)p; puts++; }
static void kvfree(const void *p) { free((void *)p); }
static void kfree(const void *p) { free((void *)p); }
static void nv_rs_rmapi_os_release_kms_pages(u64 t) { (void)t; pin_releases++; }
static void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *e) { (void)e; syncs++; }
static void nv_rs_modeset_bar1_unmap(u32 g, u64 c) { (void)g; (void)c; unmaps++; }
static void nv_rs_modeset_vram_free(u32 g, u64 t) { (void)g; (void)t; vram_frees++; }
static void kms_rm_free(u32 c, u32 p, u32 h) { (void)c; (void)p; (void)h; rm_frees++; }
static bool rm_refuses;
static bool kms_rm_free_confirmed(u32 c, u32 p, u32 h) { kms_rm_free(c, p, h); return !rm_refuses; }
static int dma_unmaps;
static void dma_unmap_sgtable(struct device *d, struct sg_table *t, int dir, int a) {
    (void)d; (void)dir; (void)a; assert(t && puts == 1); dma_unmaps++; /* before the pages go */
}
static void sg_free_table(struct sg_table *t) { (void)t; }
static void put_device(struct device *d) { (void)d; }
static void kms_semsurf_waiter_put(struct nv_rs_kms_semsurf_waiter *w) { (void)w; }
static int slots_freed;
#define ida_free(i, n) ((void)(i), (void)(n), slots_freed++)
static int kms_validate_output_bpc_locked(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c,
                                          const struct nv_rs_kms_mode_timings *m, u32 f, bool *out_10bpc) {
    (void)d; (void)a; (void)b; (void)c; (void)m; (void)f; assert(locked == 1); validated++;
    if (validate_rc == 0 && out_10bpc)
        *out_10bpc = validate_10bpc;
    return validate_rc;
}
%s
static struct nv_rs_kms_mem_entry *vid_entry(void) {
    struct nv_rs_kms_mem_entry *e = calloc(1, sizeof(*e));
    e->fb_slot = 1;
    e->mem = (struct nv_rs_kms_memory){ .is_vidmem = 1, .vram_token = 5, .bar1_cookie = 6, .bar1_phys = 7,
                                        .rm_mem_handle = 8, .rm_ctxdma_handle = 9, .kmap_addr = e };
    return e;
}
static struct nv_rs_kms_mem_entry *sys_entry(void) {
    struct nv_rs_kms_mem_entry *e = calloc(1, sizeof(*e));
    e->fb_slot = 1;
    e->mem = (struct nv_rs_kms_memory){ .page_count = 1, .pages = calloc(1, sizeof(struct page *)),
                                        .sysmem_pin_token = 3, .rm_mem_handle = 8, .rm_ctxdma_handle = 9 };
    e->mem.pages[0] = (struct page *)e;
    return e;
}
static struct nv_rs_kms_semsurf *semsurf(void) {
    struct nv_rs_kms_semsurf *ss = calloc(1, sizeof(*ss));
    ss->rm_client = 4; ss->rm_sem_mem_handle = 1; ss->rm_max_mem_handle = 2; ss->rm_semsurf_handle = 3;
    ss->values = calloc(1, 8);
    return ss;
}
int main(void) {
    struct nv_rs_kms_device dev = { .gpu_id = 1, .h_client = 4, .num_heads = 1, .gpu_removed = true };
    struct nv_rs_kms_mode_timings mode = { 0 };
    /* Removed: the removal closes every session while the GPU and RM are still present,
     * so teardown releases RM handles, VRAM and BAR1 cookies as for a live one. */
    kms_free_memory_entry(&dev, vid_entry());
    kms_free_memory_entry(&dev, sys_entry());
    kms_semsurf_destroy(&dev, semsurf());
    assert(rm_frees == 2 + 2 + 3 && vram_frees == 1 && unmaps == 1 && slots_freed == 2);
    assert(zaps == 1 && iounmaps == 1 && puts == 1 && pin_releases == 1 && syncs == 2);
    /* New work is still refused. */
    assert(kms_validate_mode(&dev, 1, 0, 0, &mode, 0) == -ENODEV && validated == 0 && locked == 0);
    assert(kms_enable_vblank(&dev, 0) == -ENODEV && queued == 0 && rearms == 0 && dev.heads[0].vblank_enabled.v == 0);
    rm_frees = vram_frees = unmaps = slots_freed = 0;
    /* Memory the GPU could reach by DMA, removed or not: refused, parked on the session;
     * confirmed, unmapped and then released. */
    struct nv_rs_kms_mem_entry *dma = sys_entry();
    dma->sysmem_dma_sgt = calloc(1, sizeof(struct sg_table));
    rm_refuses = true;
    kms_free_memory_entry(&dev, dma);
    assert(rm_frees == 2 && dma_unmaps == 0 && puts == 1 && parked == 1 && slots_freed == 0);
    rm_refuses = false;
    kms_free_memory_entry(&dev, dma);
    assert(rm_frees == 4 && dma_unmaps == 1 && puts == 2 && pin_releases == 2 && parked == 1 && slots_freed == 1);
    rm_frees = slots_freed = 0;
    vram_frees = unmaps = 0;
    dev.gpu_removed = false;
    /* Live: the same calls release everything. */
    kms_free_memory_entry(&dev, vid_entry());
    kms_free_memory_entry(&dev, sys_entry());
    kms_semsurf_destroy(&dev, semsurf());
    assert(rm_frees == 2 + 2 + 3 && vram_frees == 1 && unmaps == 1 && slots_freed == 2);
    assert(kms_validate_mode(&dev, 1, 0, 0, &mode, 0) == 0 && validated == 1 && locked == 0);
    assert(kms_enable_vblank(&dev, 0) == 0 && queued == 1 && rearms == 1 && dev.heads[0].vblank_enabled.v == 1);
    /* Only interrupts count, also before a probe finds the first display: DRM compares two readings. */
    dev.heads[0].dev = &dev; dev.heads[0].hw_vblank_seq.v = 5; dev.heads[0].virt_vblank_seq = 9;
    assert(kms_vblank_count(&dev, 0) == 5 && kms_vblank_count(&dev, 1) == 0);
    dev.has_physical_connectors = true;
    assert(kms_vblank_count(&dev, 0) == 5);
    /* A dark head keeps the configuration last accepted on it, and only that one; logged once. */
    const struct nv_rs_kms_head_commit c = { .dpy_id = 4, .sink_epoch = 9, .mode.hdisplay = 1920 };
    struct nv_rs_kms_head_state *hs = &dev.heads[0];
    struct nv_rs_kms_head_commit other;
    validate_rc = -EINVAL;
    assert(kms_validate_commit(&dev, &c) == -EINVAL && warned == 0); /* nothing accepted yet */
    validate_rc = 0;
    assert(kms_validate_commit(&dev, &c) == 0);
    validate_rc = -EINVAL;
    validated = 0;
    for (int state = 0; state < 4; state++) {
        bool lit = state == 1;
        hs->hw_active = state & 1;
        hs->hw_detach_pending = state & 2;
        for (int again = 0; again < 2; again++)
            assert(kms_validate_commit(&dev, &c) == (lit ? -EINVAL : 0));
        for (int key = 0; key < 7; key++) {
            other = c;
            *(key == 0 ? &other.dpy_id : key == 1 ? &other.connector_type : key == 2 ? &other.sor_index :
              key == 3 ? &other.fb_format : key == 4 ? &other.mode.hdisplay : key == 5 ? &other.mode.pad :
              (u32 *)&other.sink_epoch) += 1;
            assert(kms_validate_commit(&dev, &other) == -EINVAL);
        }
    }
    assert(validated == 4 * 9 && warned == 1);
    other = c;
    other.fb_format = 2; /* same depth: the same configuration to validation */
    assert(kms_validate_commit(&dev, &other) == 0 && warned == 1);
    other.sink_epoch++;
    validate_rc = 0;
    assert(kms_validate_commit(&dev, &other) == 0); /* replaces the accepted one, logs anew */
    validate_rc = -EINVAL;
    assert(kms_validate_commit(&dev, &c) == -EINVAL && warned == 1);
    assert(kms_validate_commit(&dev, &other) == 0 && warned == 2);
    other.head = 1;
    validated = 0;
    assert(kms_validate_commit(&dev, &other) == -EINVAL && validated == 0); /* no such head */
    /* A 10 bpc fb accepted only through the 10->8 fallback relights at 8 bpc, and a 10 bpc
     * acceptance relights at 10: the depth comes from the acceptance, not the framebuffer. */
    for (int depth = 0; depth < 2; depth++) {
        struct nv_rs_kms_head_commit c10 = c;
        bool got = depth == 0;

        c10.fb_format = 1;
        hs->hw_active = false;
        validate_rc = 0;
        validate_10bpc = depth == 1;
        locked = 1;
        assert(kms_validate_commit_locked(&dev, &c10, &got) == 0 && got == (depth == 1));
        validate_rc = -EINVAL;
        validate_10bpc = !validate_10bpc;
        got = depth == 0;
        assert(kms_validate_commit_locked(&dev, &c10, &got) == 0 && got == (depth == 1));
        locked = 0;
    }
    validated = 0;
    dev.gpu_removed = true;
    assert(kms_validate_commit(&dev, &c) == -ENODEV && validated == 0 && locked == 0);
    return 0;
}
"""


class GpuRemovalLeak(unittest.TestCase):
    """A session or DRM device leaked at GPU removal or module exit is never reused or called back."""

    @classmethod
    def setUpClass(cls):
        cls.src = MODESET.read_text()
        cls.drm = SRC.read_text()

    def test_remove_marks_every_session_of_the_gpu_after_drm(self):
        import subprocess
        import tempfile

        body = func(self.src, "nv_rs_ms_cb_remove")
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "remove_probe"
            subprocess.run([*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-Wno-unused-variable", "-x", "c", "-", "-o", str(exe)],
                           input=REMOVE_HARNESS.replace("%s", body), text=True, check=True)
            subprocess.run([str(exe)], check=True)

    def _run_c(self, harness, body, *flags):
        import subprocess
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "probe"
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", *flags, "-x", "c", "-", "-o", str(exe)],
                           input=harness.replace("%s", body), text=True, check=True)
            subprocess.run([str(exe)], check=True, timeout=60)

    def test_remove_waits_for_a_running_commit(self):
        self._run_c(REMOVE_RACE_HARNESS, "\n".join(
            func(self.src, fn) for fn in ("kms_settle_removed_dev", "kms_commit_head", "nv_rs_ms_cb_remove")), "-pthread")

    def test_kms_detach_disowns_memory_and_frees_none(self):
        self._run_c(DETACH_KMS_HARNESS, "\n".join(
            func(self.drm, fn) for fn in ("nv_rs_gem_release_kms", "nv_rs_drm_detach_kms", "nv_rs_drm_teardown_kms")))

    def test_last_framebuffer_reference_unmaps_only_after_a_confirmed_stop(self):
        self._run_c(LAST_FB_REF_HARNESS, "\n".join(func(self.drm, fn) for fn in (
            "nv_rs_free_fbdev_sgt",
            "nv_rs_gem_free_object", "nv_rs_fb_destroy", "nv_rs_crtc_clear_inflight_locked",
            "nv_rs_crtc_swap_active_fbs_locked", "nv_rs_crtc_clear_pending_locked", "nv_rs_drm_release_crtc_fbs",
            "nv_rs_drm_teardown_kms")))

    def test_waits_under_commit_lock_end_on_a_dead_gpu(self):
        self._run_c(DEAD_GPU_HARNESS, "\n".join(
            ["#define NVC370_CMD_GET_CHANNEL_INFO 1U"] +
            [func(self.src, fn) for fn in ("nvdisp_pb_make_room", "kms_wait_core_idle_gsp", "nvdisp_poll_eq", "nvdisp_pb_wait_idle",
                                           "kms_win_wait_drained")]))

    def test_every_unplug_path_unplugs_before_the_session_is_marked(self):
        # The mark follows the DRM callback (REMOVE_HARNESS). In it, and where a real GPU replaces a
        # placeholder, nothing quiesces or drops the device before drm_dev_unplug() returned.
        for fn, dev in (("nv_rs_drm_cb_gpu_remove", "found, dev"),
                        ("nv_rs_drm_register_gpu", "placeholder, placeholder_dev")):
            body = func(self.drm, fn)
            self.assertLess(body.index(f"nv_rs_drm_unplug_locked({dev});"),
                            body.index(f"nv_rs_drm_drop_unplugged({dev});"), fn)
        unplug = func(self.drm, "nv_rs_drm_unplug_locked")
        self.assertLess(unplug.index("drm_dev_unplug(dev);"), unplug.index("list_del_init(&found->link);"))
        destroy = func(self.drm, "nv_rs_drm_destroy_device")
        self.assertLess(destroy.index("drm_dev_unplug(nv_dev->dev);"), destroy.index("nv_rs_drm_teardown_kms(nv_dev)"))
        # No DRM device for the GPU: nothing to unplug, and the session is still marked.
        self.assertIn("if (!found) {\n\t\tmutex_unlock(&nv_rs_drm_reg_lock);\n\t\treturn;",
                      func(self.drm, "nv_rs_drm_cb_gpu_remove"))

    def test_removed_session_is_not_reused_or_programmed(self):
        opened = func(self.src, "kms_open_device")
        self.assertEqual(opened.count("existing->refcount > 0 && !existing->removing &&\n\t\t\t    !existing->gpu_removed"), 2)
        self.assertRegex(func(self.src, "kms_commit_head"),
                         r"if \(dev->gpu_removed\) \{\s*mutex_unlock\(&dev->commit_lock\);\s*return -ENODEV;")
        self.assertIn("!live->gpu_removed", self.src)

    def test_nvkms_ioctls_on_a_removed_session_touch_no_hardware(self):
        # Every NVKMS ioctl that reaches display BAR0 checks the flag under commit_lock or nv_rs_kms_lock first.
        self.assertEqual(self.src.count("kms_dev->gpu_removed || !kms_dev->disp_bar0 || "
                                        "!kms_dev->hw_channels_ready"), 6)
        # IDLE_BASE_CHANNEL answers "no display" with success, so it checks removal on its own, on every poll.
        idle = func(self.src, "nv_rs_modeset_idle_base_channel")
        poll = idle[idle.index("for (;;) {"):]
        order = [poll.index(x) for x in ("mutex_lock(&nv_rs_kms_lock);",
                                         "if (kms_dev->gpu_removed) {\n\t\t\tmutex_unlock(&nv_rs_kms_lock);\n"
                                         "\t\t\tkms_close_device(kms_dev);\n\t\t\treturn -ENODEV;",
                                         "if (!kms_dev->disp_bar0 ||", "kms_head_base_idle(")]
        self.assertEqual(order, sorted(order))
        self.assertEqual(self.src.count("if (!kms_dev->disp_bar0 ||"), 1)
        self.assertIn("if (!kms_dev->gpu_removed && kms_dev->disp_bar0 && kms_dev->cursor_ready[req.head] &&",
                      self.src)

    def test_removed_session_teardown_frees_and_new_work_is_refused(self):
        import subprocess
        import tempfile

        def fn(sig):
            start = self.src.index(sig)
            return self.src[start:self.src.index("\n}", start) + 2]

        body = "\n".join((fn("static long nv_rs_modeset_check_lut_notifier("),
                          fn("static int kms_set_monitor_power_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, bool on)\n{")))
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "removed_ioctl"
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                           input=REMOVED_IOCTL_HARNESS.replace("%s", body), text=True, check=True)
            subprocess.run([str(exe)], check=True)
        ops = "\n".join(fn(sig) for sig in ("static bool kms_release_entry_rm_handles(", "static void kms_release_sysmem_pages(",
                                             "static void kms_release_sysmem_dma(", "static void kms_unmap_mem_entry(", "static void kms_retain_mem_entry(", "static void kms_free_memory_entry(", "static void kms_semsurf_destroy(struct nv_rs_kms_device *dev,\n\t\t\t\tstruct nv_rs_kms_semsurf *ss)\n{",
                                             "static int kms_validate_commit_locked(",
                                             "static int kms_validate_commit(struct",
                                             "static int kms_validate_mode(struct", "static int kms_enable_vblank(",
                                             "static u64 kms_vblank_count("))
        accepted = fn("struct nv_rs_kms_accepted_mode {") + ";"
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "removed_ops"
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                           input=REMOVED_OPS_HARNESS.replace("%s", ops).replace("%ACCEPTED%", accepted), text=True, check=True)
            subprocess.run([str(exe)], check=True)
        # The remaining RM-reaching ops refuse a removed session before any RM call.
        for sig, guard in (("static struct nv_rs_kms_memory *kms_alloc_memory(", "READ_ONCE(dev->gpu_removed)"),
                           ("static struct nv_rs_kms_memory *kms_import_memory_fd_ex(", "READ_ONCE(dev->gpu_removed)"),
                           ("static int kms_prepare_scanout(", "READ_ONCE(dev->gpu_removed)"),
                           ("static int kms_export_memory_fd(", "READ_ONCE(dev->gpu_removed)"),
                           ("static int kms_export_dmabuf_sgt_fd(", "READ_ONCE(dev->gpu_removed)"),
                           ("static struct nv_rs_kms_semsurf *kms_semsurf_import(", "READ_ONCE(dev->gpu_removed)")):
            op = fn(sig)
            first_rm = min(i for i in (op.find("kms_rm_"), op.find("nv_rs_modeset_")) if i >= 0)
            self.assertLess(op.index(guard), first_rm, sig)
        # The read-only RM helpers refuse a removed session before their first RM call.
        for sig, first_rm in (("static int kms_query_connectors(", "kms_rm_control("),
                              ("static int kms_get_edid(", "kms_rm_control(")):
            helper = fn(sig)
            self.assertLess(helper.index("if (READ_ONCE(dev->gpu_removed))\n\t\treturn -ENODEV;"),
                            helper.index(first_rm), sig)
        self.assertIn("if (dev->gpu_removed || !dev->disp_bar0", fn("static int kms_get_crc32("))
        move = fn("static int kms_move_cursor(")
        self.assertLess(move.index("mutex_lock(&nv_rs_kms_lock);"),
                        move.index("if (dev->gpu_removed || !dev->disp_bar0"))
        # QUERY_DISP replays its connector cache only for a transient failure, not a removed GPU.
        self.assertIn("} else if (dev->conns_valid && qrc != -ENODEV) {", self.src)

    def test_close_of_a_removed_gpu_session_is_a_full_close(self):
        # #2020: the removal waits for every open, so the close of a removed session is the
        # ordinary teardown; the old "removed arm" that leaked the session is gone.
        self.assertNotIn("if (READ_ONCE(dev->gpu_removed)) {", func(self.src, "kms_put_device_locked"))


DRM_EXEC_HARNESS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
typedef uint32_t u32;
#define NV_RS_KMS_MAX_HEADS 4
static int locked, cancels, schedules;
#define WRITE_ONCE(x, v) ((x) = (v))
#define mutex_lock(m) (locked++)
#define mutex_unlock(m) (locked--)
#define drm_modeset_lock(l, c) (locked++, 0)
#define drm_modeset_unlock(l) (locked--)
#define cancel_delayed_work_sync(w) (assert(locked == 0), cancels++)
#define schedule_delayed_work(w, d) (assert(locked == 0 && (d) == 0), schedules++)
struct list_head { struct list_head *next, *prev; };
struct drm_framebuffer;
struct drm_device;
static unsigned long jiffies = 100;
#define msecs_to_jiffies(ms) (ms)
struct nv_rs_drm_crtc { int pending_lock, flip_retry_work; bool has_pending_commit; unsigned long pending_deadline;
                        struct drm_framebuffer *active_primary_fb, *active_cursor_fb, *pending_primary_fb,
                                               *pending_cursor_fb;
                        struct list_head inflight_fbs; };
struct nv_rs_drm_device { u32 num_heads; bool hw_suspended, mode_config_inited; struct nv_rs_drm_crtc crtcs[NV_RS_KMS_MAX_HEADS];
                          struct drm_device *dev; };
static int events;
static void nv_rs_crtc_clear_pending_locked(struct nv_rs_drm_crtc *c, bool cancel_event)
{ assert(locked == 1 && cancel_event); events += c->has_pending_commit; c->has_pending_commit = false; }
%s
int main(void) {
    /* Teardown after a failed resume: the deferred flips of every head end, and later retries may run. */
    struct nv_rs_drm_device s = { .num_heads = 3, .hw_suspended = true };
    s.crtcs[0].has_pending_commit = s.crtcs[2].has_pending_commit = true;
    nv_rs_drm_cancel_pending_flips(&s);
    assert(events == 2 && locked == 0 && schedules == 0 && !s.hw_suspended &&
           !s.crtcs[0].has_pending_commit && !s.crtcs[2].has_pending_commit);

    struct nv_rs_drm_device d = { .num_heads = 3 };
    d.crtcs[1].has_pending_commit = true;
    nv_rs_drm_set_suspended(&d, true);
    assert(d.hw_suspended && cancels == 3 && schedules == 0 && locked == 0);
    nv_rs_drm_set_suspended(&d, false);
    assert(!d.hw_suspended && cancels == 3 && schedules == 1);
    return 0;
}
"""


class DrmExecutedLifecycleHelpers(unittest.TestCase):
    def test_suspend_flag_runs(self):
        import subprocess
        import tempfile

        drm = SRC.read_text()
        body = func(drm, "nv_rs_drm_cancel_pending_flips") + "\n" + func(drm, "nv_rs_drm_set_suspended")
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "drm_helpers"
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                           input=DRM_EXEC_HARNESS.replace("%s", body), text=True, check=True)
            subprocess.run([str(exe)], check=True)


class DrmSuspendStopsDeferredFlips(unittest.TestCase):
    def test_deferred_flips_end_before_the_first_teardown_commit(self):
        # drm_dev_unplug() removes the fbdev framebuffer, which is already a commit that waits for flips.
        drm = SRC.read_text()
        self.assertEqual(len(re.findall(r"\n\s*drm_atomic_helper_shutdown\(.*\);", drm)), 4)
        # The fourth is no teardown: a dropped master leaves the device up, so its deferred flips still run.
        self.assertIn("drm_atomic_helper_shutdown(dev);", func(drm, "nv_rs_drm_master_drop"))
        for body, dev, first in ((func(drm, "nv_rs_drm_unplug_locked"), "found", "drm_dev_unplug(dev);"),
                                 (func(drm, "nv_rs_drm_destroy_device"), "nv_dev", "drm_dev_unplug(nv_dev->dev);"),
                                 (function_body(drm, "nv_rs_drm_exit"), "to_nv_drm_dev(devs[i])",
                                  "drm_atomic_helper_shutdown(devs[i]);")):
            self.assertLess(body.index(f"nv_rs_drm_cancel_pending_flips({dev});"), body.index(first))
            self.assertLessEqual(body.index(first), body.index("drm_atomic_helper_shutdown(", body.index(first)))

    def test_retry_work_never_commits_while_suspended(self):
        drm = SRC.read_text()
        retry = func(drm, "nv_rs_crtc_flip_retry_fn")
        self.assertLess(retry.index("READ_ONCE(nv_dev->hw_suspended)"), retry.index("nv_rs_drm_light_head("))
        setter = func(drm, "nv_rs_drm_set_suspended")
        self.assertRegex(setter, r"mutex_lock\(&nv_crtc->pending_lock\);\s*WRITE_ONCE\(nv_dev->hw_suspended, suspended\);")
        self.assertRegex(setter, r"if \(suspended\)\s*cancel_delayed_work_sync\(&nv_crtc->flip_retry_work\);")
        self.assertRegex(setter, r"else if \(pending\)\s*schedule_delayed_work\(&nv_crtc->flip_retry_work, 0\);")
        self.assertIn("nv_rs_drm_set_suspended(to_nv_drm_dev(dev), true);", func(drm, "nv_rs_drm_cb_gpu_suspend"))
        self.assertIn("nv_rs_drm_set_suspended(to_nv_drm_dev(dev), false);", func(drm, "nv_rs_drm_cb_gpu_resume"))


class KmsCommitScanoutContract(unittest.TestCase):
    """rc 0 from kms_hw_commit_head must mean the old surface is no longer scanned."""

    @classmethod
    def setUpClass(cls):
        cls.src = MODESET.read_text()
        cls.commit = func(cls.src, "kms_hw_commit_head")

    def test_unscannable_blackwell_primary_rejected_before_any_submission(self):
        c = self.commit
        self.assertNotIn("out_cursor_imm", c)
        reject = c.find("if ((!pvid && commit->primary_dma_addr + commit->fb_offset == 0ULL) ||\n"
                        "\t\t    kms_scanout_vram_unresolved(commit->primary_mem)) {")
        self.assertNotEqual(reject, -1)
        self.assertRegex(c[reject:], r"^[^}]*return -EIO;\s*\}")
        self.assertLess(reject, c.find("nvdisp_pb_make_room(win_ctrl, &dev->win_pb[head], &dev->win_put[head], NVDISP_WIN_COMMIT_BYTES)"))
        self.assertLess(reject, c.find("/* 1. Full Core modeset"))

    def test_primary_without_ctxdma_rejected_before_c97e(self):
        c = self.commit
        reject = c.find("} else if (will_flip &&\n")
        self.assertNotEqual(reject, -1)
        self.assertRegex(c[reject:reject + 200],
                         r"\(!commit->primary_mem \|\| commit->primary_mem->rm_ctxdma_handle == 0U\)\) \{\s*return -EINVAL;")
        self.assertLess(reject, c.find("nvdisp_pb_make_room(win_ctrl, &dev->win_pb[head], &dev->win_put[head], NVDISP_WIN_COMMIT_BYTES)"))
        self.assertLess(reject, c.find("/* 1. Full Core modeset"))

    def test_disable_and_quiesce_share_the_window_detach(self):
        self.assertIn("kms_hw_detach_window(dev, head);", func(self.src, "kms_hw_detach_head_core"))
        self.assertIn("if (rc || hs->hw_scanout_live) {", self.commit)
        self.assertIn("if (kms_hw_detach_head_core(dev, i) != 0 || hs->hw_scanout_live) {", func(self.src, "kms_quiesce_scanout"))

    def test_active_crtc_without_primary_detaches_window(self):
        c = self.commit
        branch = c[c.index("} else if (win_off) {"):c.index("/* 3. Update CursorImm")]
        self.assertIn("kms_hw_push_window_off(dev, head);", branch)
        # An unconfirmed window-off is waited for again; this branch does not clear it, kms_commit_head() does, after the wait.
        self.assertIn("} else if (win_usable && hs->hw_win_off_unconfirmed) {", branch)
        self.assertNotIn("hw_scanout_live = false", branch)
        outer = func(self.src, "kms_commit_head")
        self.assertLess(outer.index("return kms_fail(-ETIMEDOUT,"), outer.index("hw_scanout_live = false"))

    def test_scanout_live_tracks_kickoff_and_disable(self):
        c = self.commit
        flip = c[c.index("NVDISP_WIN_SET_CONTROL"):]
        self.assertLess(flip.index("kms_hw_kick_window_update("), flip.index("kms_win_wait_drained(win_ctrl"))
        kick = func(self.src, "kms_hw_kick_window_update")
        self.assertLess(kick.index("nvdisp_pb_kickoff(win_ctrl"), kick.index("hw_scanout_live = true"))
        off = func(self.src, "kms_hw_detach_window")
        self.assertLess(off.index("nvdisp_win_wait_off("), off.index("hs->hw_scanout_live = false;"))

    def test_cursor_only_update_waits_for_core_idle_before_caching(self):
        c = self.commit
        fast = c[c.index("\t\tif (cursor_changed) {"):c.index("bool want_audio")]
        wait = fast.index("nvdisp_pb_wait_idle(core_ctrl")
        self.assertIn("kms_wait_core_idle_gsp(dev)", fast)
        self.assertIn("return -EBUSY", fast)
        self.assertLess(wait, fast.index("hs->hw_cursor_handle_id = cur_handle_id"))


class KmsCloseOrdering(unittest.TestCase):
    """Nothing the display channels can fetch from is released before the root FREE succeeds."""

    @classmethod
    def setUpClass(cls):
        cls.src = MODESET.read_text()

    def test_root_free_precedes_resource_release(self):
        close = func(self.src, "kms_put_device_locked")
        free = close.index("root_st = kms_rm_free_status(h_client, 0, h_client);")
        for later in ("kms_free_memory_entry(dev, entry)", "nv_rs_modeset_dma_free(&dev->core_pb)",
                      "nv_rs_modeset_close_gpu", "kfree(dev);"):
            self.assertLess(free, close.index(later), later)

    def test_failed_root_free_retains_what_channels_can_fetch(self):
        close = func(self.src, "kms_put_device_locked")
        self.assertRegex(close, r"if \(root_freed\) \{\s*LIST_HEAD\(retained_mem\);\s*unsigned long flags;\s*"
                                r"if \(dev->identity_lut_vram_token\) \{"
                                r"\s*nv_rs_modeset_vram_free\(dev->gpu_id, dev->identity_lut_vram_token\);"
                                r"\s*dev->identity_lut_vram_token = 0;\s*\}"
                                r"\s*if \(dev->core_pb\.os_handle\)\s*nv_rs_modeset_dma_free")
        # The LUT surface the Core/Window channels fetch is retained with the client, like the push buffers.
        self.assertIn("(dev->identity_lut_vram_token != 0U);", close)
        self.assertIn("ret->lut_vram_token = dev->identity_lut_vram_token;", close)
        release = func(self.src, "kms_retained_session_release")
        self.assertIn("nv_rs_modeset_vram_free(s->gpu_id, s->lut_vram_token);", release)
        self.assertIn("list_add_tail(&ret->link, &nv_rs_retained_session_list);", close)
        mem = close[close.index("mutex_lock(&nv_rs_kms_lock);\n\tif (client_freed) {"):]
        self.assertIn("kms_free_memory_entry(dev, entry)", mem)
        # Memory still on the device's list then goes to the retained session, not to nobody.
        kept = close[close.index("bool has_unconfirmed;"):close.index("has_unconfirmed = (unquiesced_mask")]
        order = [kept.index(c) for c in ("kms_unmap_mem_entry(dev, entry);", "kms_retain_mem_entry(dev, entry);",
                                         "list_splice_init(&dev->retained_mem_list, &retained_mem);")]
        self.assertEqual(order, sorted(order))
        self.assertNotIn("nv_rs_kms_pending_roots", self.src)


CORE_IDLE_HARNESS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
typedef uint32_t u32;
typedef uint8_t u8;
#define NV_KMS_H_NVDISPLAY 1U
#define NVC370_CMD_GET_CHANNEL_INFO 0xc3700104U
#define STATE_IDLE 1U
struct nv_rs_kms_device { u32 h_client; struct { u32 core_channel_class, is_gsp_rm; } caps; };
static u32 queries, sleeps, busy_for, busy_state, status;
static u32 kms_rm_control(u32 c, u32 o, u32 cmd, void *params, u32 size) {
    u32 *p = params; /* subDevice, channelClass, channelInstance, bIsChannelInDebugMode, channelState */
    (void)c; (void)o;
    assert(cmd == NVC370_CMD_GET_CHANNEL_INFO && size == 20U && p[1] == 0xc77dU);
    p[4] = queries++ < busy_for ? busy_state : STATE_IDLE;
    return status;
}
static void usleep_range(u32 a, u32 b) { (void)a; (void)b; sleeps++; }
%s
int main(void) {
    struct nv_rs_kms_device d = { 1U, { 0xc77dU, 1U } };
    static const u32 not_idle[] = { 0U, 2U, 3U, 4U }; /* 3: IDLE with another bit is not IDLE */
    for (u32 i = 0; i < 4U; i++) {
        busy_state = not_idle[i];
        /* Not idle yet: keeps asking, and is idle at the first query that says so. */
        queries = sleeps = 0; busy_for = 7U;
        assert(kms_wait_core_idle_gsp(&d) && queries == 8U && sleeps == 7U);
        /* Never idle: gives up after a bounded wait and does not report idle. */
        queries = sleeps = 0; busy_for = ~0U;
        assert(!kms_wait_core_idle_gsp(&d) && queries > 8U && sleeps == queries);
    }
    /* A failed query is not idle, whatever the state field holds. */
    queries = busy_for = 0; status = 0x56U;
    assert(!kms_wait_core_idle_gsp(&d) && queries == 1U);
    /* The native RM answers NOT_SUPPORTED: it is not asked, and the head is not refused. */
    queries = sleeps = 0; d.caps.is_gsp_rm = 0U;
    assert(kms_wait_core_idle_gsp(&d) && queries == 0U && sleeps == 0U);
    return 0;
}
"""


class KmsIdleQueryAndAbi(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.src = MODESET.read_text()
        cls.hdr = (MODESET.parent / "nv_rs_kms_abi.h").read_text()

    def test_every_core_idle_query_follows_a_ring_drain(self):
        # On the native RM the query is skipped, so GET == PUT is all that confirms the Core UPDATE.
        calls = len(re.findall(r"\bkms_wait_core_idle_gsp\((?!struct)", self.src))
        self.assertGreaterEqual(calls, 4)
        self.assertEqual(len(re.findall(
            r"nvdisp_pb_wait_idle\(core_ctrl, (\w+)->core_put\) (?:&&|\|\|)\s*!?kms_wait_core_idle_gsp\(\1\)",
            self.src)), calls)

    def test_channel_state_query_failure_is_not_idle_like_stock(self):
        # Stock 580 nvEvoIsChannelIdleC3: GET_CHANNEL_INFO failure -> not idle.
        idle = func(self.src, "kms_wait_core_idle_gsp")
        self.assertRegex(idle, r"params, sizeof\(params\)\) != 0\)\s*return false;")
        self.assertNotIn("0x56U", idle)
        self.assertIn("if (params[4] == 1U) /* STATE_IDLE */", idle)

    def test_core_is_idle_only_when_rm_says_so(self):
        import subprocess
        import tempfile

        idle = func(self.src, "kms_wait_core_idle_gsp")
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "idle"
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(probe)],
                           input=CORE_IDLE_HARNESS % idle, text=True, check=True)
            subprocess.run([str(probe)], check=True, timeout=10)

    def test_ops_struct_appends_quiesce_and_get_ops_checks_size(self):
        self.assertRegex(self.hdr, r"int \(\*quiesce_scanout\)\(struct nv_rs_kms_device \*dev\);\n[^;]*"
                                   r"int \(\*validate_commit\)\(struct nv_rs_kms_device \*dev,\s*"
                                   r"const struct nv_rs_kms_head_commit \*commit\);\n[^;]*"
                                   r"u64 \(\*vblank_count\)\(struct nv_rs_kms_device \*dev, u32 head\);\n\};")
        self.assertIn("int nv_rs_kms_get_ops_v2(struct nv_rs_kms_ops *out_ops, u32 abi_version,", self.hdr)
        self.assertRegex(self.src, r"ops_size != sizeof\(\*out_ops\)")

    def test_hdmi_packets_have_one_sender_after_core_idle(self):
        # The modeset fails before this point unless the Core is confirmed idle, so the route is live.
        c = func(self.src, "kms_hw_commit_head")
        self.assertEqual(self.src.count("kms_send_hdmi_packets_gsp(dev,"), 1)
        self.assertLess(c.index("!kms_wait_core_idle_gsp(dev)"), c.index("kms_send_hdmi_packets_gsp(dev,"))
        self.assertIn("HDMI packets failed", func(self.src, "kms_send_hdmi_packets_gsp"))

class KmsCommitCacheContract(unittest.TestCase):
    def test_unconfirmed_cursor_core_update_invalidates_the_cache(self):
        c = func(MODESET.read_text(), "kms_hw_commit_head")
        fast = c[c.index("\t\tif (cursor_changed) {"):]
        fail = fast[fast.index("kms_wait_core_idle_gsp(dev)"):fast.index("hs->hw_cursor_handle_id = cur_handle_id")]
        self.assertIn("hs->hw_cursor_handle_id = ~0ULL", fail)
        self.assertIn("hs->hw_cursor_w = ~0U", fail)
        self.assertIn("return -EBUSY", fail)

    def test_c37e_composition_matches_stock_opaque_layer0(self):
        # Stock 580 UpdateCompositionC3, OPAQUE/OPAQUE, key disabled, depth 8 - layer 0.
        c = func(MODESET.read_text(), "kms_hw_commit_head")
        arm = c[c.index("window_channel_class >= 0xc57eU && !lut_ready"):]
        arm = arm[arm.index("} else {"):arm.index("u32 fi;")]
        vals = re.findall(r"NVDISP_WIN_SET_COMP_(CTRL|ALPHA|FACTOR), (0x[0-9a-f]+)U", arm)
        self.assertEqual(vals, [("CTRL", "0x00000080"), ("ALPHA", "0x00000000"),
                                ("FACTOR", "0x00000011")])


TEARDOWN_COMMIT_HARNESS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#define ENODEV 19
struct drm_framebuffer { int unused; };
struct drm_plane { int unused; };
struct drm_plane_state { struct drm_framebuffer *fb; };
struct drm_device { bool unplugged; };
typedef struct { int n; struct drm_plane *p[2]; struct drm_plane_state *o[2], *s[2]; } nv_rs_drm_atomic_state_t;
#define for_each_oldnew_plane_in_state(st, plane, old, ps, i) \
    for ((i) = 0; (i) < (st)->n && ((plane) = (st)->p[i], (void)(plane), (old) = (st)->o[i], (ps) = (st)->s[i], 1); (i)++)
static int commits, depth;
static bool last_nb;
static bool drm_dev_enter(struct drm_device *d, int *idx) { *idx = 0; if (d->unplugged) return false; depth++; return true; }
static void drm_dev_exit(int idx) { (void)idx; depth--; }
__attribute__((unused)) static bool drm_dev_is_unplugged(struct drm_device *d) { int i; if (!drm_dev_enter(d, &i)) return true; drm_dev_exit(i); return false; }
/* The helper waits for fences: inside a section it would block drm_dev_unplug() of every DRM device. */
static int drm_atomic_helper_commit(struct drm_device *d, nv_rs_drm_atomic_state_t *s, bool nb)
{ (void)d; (void)s; assert(depth == 0); last_nb = nb; commits++; return 0; }
%s
int main(void) {
    struct drm_device d = { 0 };
    struct drm_framebuffer fb, fb2;
    struct drm_plane p0, p1;
    struct drm_plane_state off = { NULL }, on = { &fb }, other = { &fb2 };
    nv_rs_drm_atomic_state_t attach = { 2, { &p0, &p1 }, { &off, &off }, { &off, &on } },
                            detach = { 2, { &p0, &p1 }, { &on, &on }, { &off, &off } },
                            keep_cursor = { 2, { &p0, &p1 }, { &on, &on }, { &off, &on } },
                            replace = { 2, { &p0, &p1 }, { &on, &on }, { &other, &on } };
    assert(nv_rs_atomic_commit(&d, &attach, true) == 0 && commits == 1 && last_nb && depth == 0);
    assert(nv_rs_atomic_commit(&d, &attach, false) == 0 && commits == 2 && !last_nb && depth == 0);
    commits = 1;
    d.unplugged = true;
    /* Post-unplug: attaching an fb is refused; disable-only commits (shutdown, rmfb, fd close) pass. */
    assert(nv_rs_atomic_commit(&d, &attach, true) == -ENODEV && commits == 1);
    assert(nv_rs_atomic_commit(&d, &replace, false) == -ENODEV && commits == 1);
    assert(nv_rs_atomic_commit(&d, &detach, false) == 0 && commits == 2);
    /* A disable-only commit of a plane that had an fb, as drm_atomic_helper_shutdown() makes, blocking. */
    assert(!last_nb);
    /* rmfb's retry disables the CRTC and carries the cursor plane with its unchanged fb. */
    assert(nv_rs_atomic_commit(&d, &keep_cursor, false) == 0 && commits == 3 && depth == 0);
    return 0;
}
"""

CANCEL_EVENT_HARNESS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#define EIO 5
static int spin, sent, armed, fence_err;
#define spin_lock_irqsave(l, f) ((void)(f), spin++)
#define spin_unlock_irqrestore(l, f) ((void)(f), spin--)
struct dma_fence { int e; };
struct drm_pending_vblank_event { struct { struct dma_fence *fence; } base; };
struct drm_device { int event_lock; };
struct drm_crtc { struct drm_device *dev; };
struct drm_framebuffer { int puts; };
static struct drm_crtc *sent_crtc;
static struct drm_pending_vblank_event *sent_ev;
struct nv_rs_drm_crtc { struct drm_crtc base; struct drm_framebuffer *pending_primary_fb, *pending_cursor_fb;
                        bool has_pending_commit; int pending_retries; struct drm_pending_vblank_event *pending_event; };
static void dma_fence_set_error(struct dma_fence *f, int e) { f->e = e; fence_err++; }
static void drm_framebuffer_put(struct drm_framebuffer *fb) { fb->puts++; }
static void drm_crtc_send_vblank_event(struct drm_crtc *c, struct drm_pending_vblank_event *e)
{ assert(spin == 1); sent_crtc = c; sent_ev = e; sent++; }
static void drm_crtc_arm_vblank_event(struct drm_crtc *c, struct drm_pending_vblank_event *e)
{ (void)c; (void)e; armed++; }
__attribute__((unused)) static void nv_rs_crtc_complete_event(struct drm_crtc *c, struct drm_pending_vblank_event *e, bool tearing)
{ drm_crtc_arm_vblank_event(c, e); }
%s
int main(void) {
    struct drm_device d;
    struct dma_fence f = { 0 };
    struct drm_pending_vblank_event ev = { { &f } };
    struct drm_framebuffer fb = { 0 }, cur = { 0 };
    struct nv_rs_drm_crtc c = { .base = { &d }, .pending_primary_fb = &fb, .pending_cursor_fb = &cur, .has_pending_commit = true,
                                .pending_event = &ev };
    nv_rs_crtc_clear_pending_locked(&c, false);
    assert(c.pending_event == &ev && sent == 0 && !c.has_pending_commit);
    assert(!c.pending_primary_fb && !c.pending_cursor_fb && fb.puts == 1 && cur.puts == 1);
    nv_rs_crtc_clear_pending_locked(&c, true);
    assert(!c.pending_event && sent == 1 && armed == 0 && spin == 0 && f.e == -EIO);
    assert(sent_ev == &ev && sent_crtc == &c.base && fb.puts == 1 && cur.puts == 1);
    return 0;
}
"""


UNPLUG_LIGHT_HARNESS = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
typedef uint32_t u32; typedef uint64_t u64; typedef int32_t s32;
#define GFP_KERNEL 0
/* Only the in-flight nodes are allocated: nodes counts the live ones, alloc_fail_at fails one. */
static int nodes, alloc_fail_at;
static void *node_alloc(size_t n)
{
    if (alloc_fail_at > 0 && --alloc_fail_at == 0)
        return NULL;
    nodes++;
    return calloc(1, n);
}
static void node_free(void *p) { if (p) nodes--; free(p); }
#define kzalloc(n, f) node_alloc(n)
#define kfree node_free
#define container_of(p, t, m) ((t *)((char *)(p) - offsetof(t, m)))
#define WARN_ON_ONCE(x) (x)
#define pr_warn_ratelimited(...) ((void)0)
#define pr_err_ratelimited(...) ((void)0)
#define msecs_to_jiffies(x) (x)
#define usleep_range(a, b) ((void)0)
#define DRM_FORMAT_MOD_INVALID 0
/* Lock order: cursor_lock before pending_lock, neither taken twice. */
static int pending_held;
static void lock_named(int *m, const char *name)
{
    assert(*m == 0 && (!strstr(name, "cursor_lock") || pending_held == 0));
    pending_held += strstr(name, "pending_lock") != NULL;
    (*m)++;
}
static void unlock_named(int *m, const char *name)
{ assert(*m == 1); pending_held -= strstr(name, "pending_lock") != NULL; (*m)--; }
#define mutex_lock(m) lock_named(m, #m)
#define mutex_unlock(m) unlock_named(m, #m)
typedef struct { long v; } atomic64_t;
#define atomic64_read(a) ((a)->v)
#define atomic64_inc(a) ((a)->v++)
#define spin_lock_irqsave(l, f) ((void)(f), (*(l))++)
#define spin_unlock_irqrestore(l, f) ((void)(f), (*(l))--)
struct list_head { struct list_head *next, *prev; };
static void list_add_tail(struct list_head *n, struct list_head *h)
{ n->prev = h->prev; n->next = h; h->prev->next = n; h->prev = n; }
static void list_del(struct list_head *n) { n->prev->next = n->next; n->next->prev = n->prev; }
#define list_for_each_entry(p, h, m) \
    for (p = container_of((h)->next, __typeof__(*p), m); &p->m != (h); p = container_of(p->m.next, __typeof__(*p), m))
#define list_for_each_entry_safe(p, t, h, m) \
    for (p = container_of((h)->next, __typeof__(*p), m), t = container_of(p->m.next, __typeof__(*p), m); \
         &p->m != (h); p = t, t = container_of(t->m.next, __typeof__(*t), m))
struct work_struct { int unused; };
struct delayed_work { struct work_struct work; };
struct dma_fence { int e; };
struct drm_pending_vblank_event { struct { struct dma_fence *fence; } base; int done; };
struct drm_format_info { u32 format; };
struct drm_framebuffer { struct { u32 id; } base; int refs; u32 width, height, pitches[1], offsets[1]; u64 modifier;
                         struct drm_format_info *format; };
struct drm_plane_state { struct drm_framebuffer *fb; bool visible; int crtc_x, crtc_y, crtc_w, crtc_h;
                         int src_x, src_y, src_w, src_h, src, dst; struct drm_crtc *crtc; };
struct drm_plane { struct drm_plane_state *state; struct drm_device *dev; };
struct drm_device { bool unplugged; int event_lock; void *dev_private; };
struct drm_crtc { struct drm_device *dev; struct drm_plane *primary, *cursor;
                  struct drm_crtc_state *state; };
struct mode { int clock, hdisplay, hsync_start, hsync_end, htotal, vdisplay, vsync_start, vsync_end, vtotal;
              u32 flags; };
struct drm_crtc_state { bool active, async_flip; struct mode adjusted_mode; struct drm_pending_vblank_event *event; };
typedef struct { struct drm_crtc_state *cs; struct drm_plane_state *moved; } nv_rs_drm_atomic_state_t;
#define drm_atomic_get_new_plane_state(s, p) ((void)(p), (s)->moved)
#define drm_atomic_get_new_crtc_state(s, c) ((s)->cs)
struct sg { u64 a; }; struct sg_table { int nents; struct sg *sgl; };
#define sg_dma_address(s) ((s)->a)
enum { NV_RS_GEM_DMABUF = 1 };
#define dma_sync_sgtable_for_device(d, t, dir) ((void)(d), (void)(t))
struct nv_rs_kms_memory { uint8_t is_vidmem; u64 handle_id; };
#define nv_rs_trace_kms_flip(...) ((void)0)
struct nv_rs_gem_object { int kind; struct sg_table *import_sgt, *fbdev_sgt; struct nv_rs_kms_memory *kms_mem; };
struct nv_rs_drm_fb { struct drm_framebuffer base; struct nv_rs_gem_object *nv_gem; bool has_modifier; };
struct nv_rs_kms_head_commit { u32 head, dpy_id, connector_type, sor_index; uint8_t enable, tearing;
    u64 sink_epoch; struct nv_rs_kms_mode_timings { u32 pixel_clock_khz, hdisplay, hsync_start, hsync_end, htotal, vdisplay, vsync_start, vsync_end,
             vtotal, flags; } mode;
    struct nv_rs_kms_memory *primary_mem, *cursor_mem; u64 primary_dma_addr, fb_modifier;
    u32 src_x, src_y, src_w, src_h;
    u32 fb_width, fb_height, fb_pitch, fb_format, fb_offset, cursor_w, cursor_h; s32 cursor_x, cursor_y; };
struct drm_connector_state { struct drm_crtc *crtc; };
struct nv_rs_drm_connector { struct { struct drm_connector_state *state; u64 epoch_counter; } base;
                             struct { u32 dpy_id, type, sor_index; } info; atomic64_t hpd_gen; };
#define NV_RS_KMS_MAX_HEADS 4
struct nv_rs_drm_crtc;
#define READ_ONCE(x) (x)
struct nv_rs_drm_device { struct list_head link; struct drm_device *dev; struct { int dev; } *pdev; u32 gpu_id;
                          void *kms_dev; bool hw_suspended; u32 num_connectors, num_heads;
                          struct nv_rs_drm_crtc *crtcs;
                          struct nv_rs_drm_connector connectors[2]; };
struct nv_rs_inflight_fb { struct list_head link; struct drm_framebuffer *fb; };
/* The KMS head state the accepted-mode rule reads, with the real rule on top. */
%ACCEPTED_STRUCT%
struct nv_rs_kms_head_state { bool hw_active, hw_detach_pending, accepted_10bpc, accepted_warned; struct nv_rs_kms_accepted_mode accepted; };
struct nv_rs_kms_device { struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS]; };
#define BUILD_BUG_ON(x) _Static_assert(!(x), #x)
static int warned;
#define nvdisp_fourcc_is_10bpc(f) ((f) == 30)
#define pr_warn(...) (warned++)
struct nv_rs_drm_crtc { struct drm_crtc base; u32 head; struct delayed_work flip_retry_work; int pending_lock, cursor_lock;
    u32 hw_cursor_fb_id;
    struct nv_rs_kms_head_commit pending_commit; struct drm_framebuffer *pending_primary_fb, *pending_cursor_fb;
    struct list_head inflight_fbs; struct drm_framebuffer *active_primary_fb, *active_cursor_fb;
    struct drm_pending_vblank_event *pending_event; bool has_pending_commit, win_update_in_flight, vblank_on; u64 accepted_vblank, accepted_ns;
    u32 pending_retries; unsigned long pending_deadline; };
static unsigned long jiffies, try_ms; /* what one KMS call takes; msecs_to_jiffies() is 1:1 */
#define time_before(a, b) ((long)((a) - (b)) < 0)
#define to_nv_drm_dev(d) ((struct nv_rs_drm_device *)(d)->dev_private)
#define to_nv_crtc(c) container_of(c, struct nv_rs_drm_crtc, base)
#define to_nv_fb(f) container_of(f, struct nv_rs_drm_fb, base)
static int depth, commits, offs, off_rc, sent, armed, rearmed, commit_rc;
__attribute__((unused)) static bool drm_dev_enter(struct drm_device *d, int *idx)
{ *idx = 7; if (d->unplugged) return false; depth++; return true; }
__attribute__((unused)) static void drm_dev_exit(int idx) { assert(idx == 7 && depth == 1); depth--; }
/* The fb refcounts change only inside the section while plugged: unplug then waits for the pins. */
static bool plugged, teardown;
static int quiesces, quiesce_rc;
static void drm_framebuffer_get(struct drm_framebuffer *f) { assert(depth == 1); f->refs++; }
static void drm_framebuffer_put(struct drm_framebuffer *f) { f->refs--; }
static void dma_fence_set_error(struct dma_fence *f, int e) { f->e = e; }
static int vblank_refused, vblank_offs; /* armed events wait for a vblank that never comes */
static int drm_crtc_vblank_get(struct drm_crtc *c) { (void)c; return vblank_refused; }
static void drm_crtc_send_vblank_event(struct drm_crtc *c, struct drm_pending_vblank_event *e)
{ assert(e && c->dev->event_lock == 1); sent++; e->done++; }
static struct drm_pending_vblank_event *armed_ev[4];
static void drm_crtc_arm_vblank_event(struct drm_crtc *c, struct drm_pending_vblank_event *e)
{ assert(e && c->dev->event_lock == 1 && armed < 4); armed_ev[armed++] = e; }
/* The worker takes both mutexes, so waiting for it under either one deadlocks. */
#define cancel_delayed_work_sync(w) \
    assert(container_of(w, struct nv_rs_drm_crtc, flip_retry_work)->cursor_lock == 0 && pending_held == 0)
#define schedule_delayed_work(w, d) ((void)(w), assert(depth == 1 || (d) == 0), rearmed++)
static int validate_rc, validates;
static bool any_key;
static void (*in_kms)(void); /* runs during a validation, as another CPU would */
static void (*in_off)(void); /* runs during a disable */
static struct nv_rs_kms_device kms;
static struct nv_rs_drm_crtc c;
static int moves, move_rc;
static s32 hw_x, hw_y; /* where the hardware cursor is */
#define hw (kms.heads[1])
#define dark (!hw.hw_active || hw.hw_detach_pending)
static int kms_validate_output_bpc_locked(struct nv_rs_kms_device *k, u32 dpy_id, u32 type, u32 sor,
                                          const struct nv_rs_kms_mode_timings *m, u32 format, bool *out_10bpc)
{
    void (*event)(void) = in_kms;

    assert(k == &kms && (any_key || (dpy_id == 4 && type == 2 && sor == 1 && m->hdisplay == 1920 && format == 24)));
    validates++;
    in_kms = NULL;
    if (event)
        event();
    if (validate_rc == 0 && out_10bpc)
        *out_10bpc = false;
    return validate_rc;
}
%ACCEPTED%
static int validate_commit(void *k, const struct nv_rs_kms_head_commit *c)
{ assert(k == &kms && c->head == 1); return kms_validate_commit_locked(k, c, NULL); }
static bool c_cursor_locked(void);
/* Read once when an update is accepted and once at a later flush: the vblanks in between. */
/* Large start values: a flush that does not record them must not look recent. */
static u64 vblanks = 1000000, vblank_step, now_ns = 1000000000000ULL, ns_step;
#ifndef NSEC_PER_MSEC
#define NSEC_PER_MSEC 1000000L
#endif
static u64 ktime_get_ns(void) { return now_ns += ns_step; }
static u64 vblank_count(void *k, u32 head) { assert(k == &kms && head == 1); return vblanks += vblank_step; }
/* As KMS does it: an unconfirmed detach leaves the head pending, lighting a dark head validates. */
static int commit_head(void *k, const struct nv_rs_kms_head_commit *c)
{
    int rc;

    jiffies += try_ms;
    assert(k == &kms && plugged && c->head == 1 && (depth == 1 || (teardown && !c->enable)));
    if (!c->enable) {
        void (*event)(void) = in_off;

        offs++;
        in_off = NULL;
        if (event)
            event();
        hw.hw_detach_pending = off_rc != 0 && off_rc != -EINPROGRESS;
        hw.hw_active = hw.hw_active && hw.hw_detach_pending;
        return off_rc;
    }
    assert(c_cursor_locked()); /* no async move between the position snapshot and the programming */
    if (dark) {
        rc = validate_commit(k, c);
        if (rc)
            return rc;
        if (commit_rc == 0) {
            hw.hw_active = true;
            hw.hw_detach_pending = false;
        }
    }
    commits++;
    if (commit_rc == 0) {
        hw_x = c->cursor_x;
        hw_y = c->cursor_y;
    }
    return commit_rc;
}
static int move_cursor(void *k, u32 head, s32 x, s32 y)
{
    assert(k == &kms && head == 1 && c_cursor_locked());
    moves++;
    if (move_rc == 0) {
        hw_x = x;
        hw_y = y;
    }
    return move_rc;
}
static int quiesce_scanout(void *k) { (void)k; quiesces++; jiffies += try_ms; return quiesce_rc; }
#define nv_rs_fill_commit_audio_eld(conn, commit) ((void)(conn), (void)(commit))
static struct { int (*commit_head)(void *, const struct nv_rs_kms_head_commit *); int (*quiesce_scanout)(void *);
                int (*validate_commit)(void *, const struct nv_rs_kms_head_commit *);
                int (*move_cursor)(void *, u32, s32, s32); u64 (*vblank_count)(void *, u32); }
    nv_kms = { commit_head, quiesce_scanout, validate_commit, move_cursor, vblank_count };
static bool c_cursor_locked(void) { return c.cursor_lock == 1; }
static int hotplug_events;
static struct drm_device *nv_rs_drm_get_modeset_dev(u32 gpu_id);
#define drm_dev_put(d) ((void)(d))
#define nv_rs_drm_send_hotplug(d) ((void)(d), hotplug_events++)
#define usleep_range(a, b) ((void)0)
#define list_empty(h) ((h)->next == (h))
#define WRITE_ONCE(x, v) ((x) = (v))
#define xchg(p, v) __atomic_exchange_n(p, v, __ATOMIC_SEQ_CST)
static void drm_crtc_vblank_on(struct drm_crtc *c) { (void)c; vblank_refused = 0; }
/* Takes event_lock itself, and sends what is armed. */
static void drm_crtc_vblank_off(struct drm_crtc *c)
{ assert(c->dev->event_lock == 0); vblank_offs++; vblank_refused = -EINVAL; sent += armed;
  while (armed) armed_ev[--armed]->done++; }
/* master's SRCU section around every use of the KMS device (#2020) */
static int kms_sections;
static struct nv_rs_kms_device *nv_rs_kms_enter(struct nv_rs_drm_device *d, int *idx)
{ *idx = 5; kms_sections++; return d->kms_dev; }
static void nv_rs_kms_exit(int idx) { assert(idx == 5 && kms_sections > 0); kms_sections--; }
%s
static struct nv_rs_drm_device nd;
static struct drm_device dev;
static struct drm_device *nv_rs_drm_get_modeset_dev(u32 gpu_id) { return gpu_id == nd.gpu_id ? nd.dev : NULL; }
static struct nv_rs_drm_fb pfb, cfb, old_pfb, old_cfb;
static struct drm_plane_state ps, cs;
static struct drm_plane primary, cursor;
static struct nv_rs_kms_memory cursor_mem;
static struct nv_rs_gem_object cursor_gem = { .kms_mem = &cursor_mem };
static struct dma_fence fence;
static struct drm_pending_vblank_event ev;
static struct drm_crtc_state crtc_state;
static nv_rs_drm_atomic_state_t state = { .cs = &crtc_state };
static struct drm_connector_state lit_by_c = { &c.base };
static struct drm_format_info formats[2] = { { 24 }, { 30 } };
static struct nv_rs_drm_fb pool[40];

static void sink_changes(void) { nd.connectors[0].base.epoch_counter++; }
static void hpd(void) { nv_rs_drm_cb_hotplug(7, 4); }
static void fail_validation(void) { validate_rc = -EINVAL; }
static void sink_replaced(void) { sink_changes(); fail_validation(); }
static void hpd_then_fail(void) { hpd(); fail_validation(); }
static void event(int i)
{
    struct nv_rs_drm_connector *conn = &nd.connectors[0];

    switch (i) {
    /* another configuration, or a status change, EDID change or HPD of this display: refused when it fails */
    case 0: conn->info.dpy_id = 8; break;
    case 1: conn->info.type = 3; break;
    case 2: conn->info.sor_index = 2; break;
    case 3: crtc_state.adjusted_mode.clock++; break;
    case 4: crtc_state.adjusted_mode.hdisplay++; break;
    case 5: crtc_state.adjusted_mode.vtotal++; break;
    case 6: crtc_state.adjusted_mode.flags++; break;
    case 7: break; /* the next fb has another format */
    case 8: sink_changes(); break;
    case 9: hpd(); break;
    case 10: nv_rs_drm_cb_hotplug(7, 0); break; /* names no display, so it may be this one */
    /* the accepted one: the head is lit again whatever validation says */
    case 11: break; /* another head latched manual DP mode: only the validation fails */
    case 12: nv_rs_drm_cb_hotplug(7, 16); nv_rs_drm_cb_hotplug(8, 4); break; /* another display, another GPU */
    case 13: nd.connectors[1].base.epoch_counter++; break; /* EDID or status of another display */
    case 14: nv_rs_drm_set_suspended(&nd, true); nv_rs_drm_set_suspended(&nd, false); break;
    case 15: teardown = true; nv_rs_crtc_atomic_disable(&c.base, &state); teardown = false; break;
    case 16: crtc_state.async_flip = true; break;
    }
}
#define CHANGES 11
#define EVENTS 17

/* Head 0 lit with a primary and a cursor fb; the new commit carries an event. */
static void reset(bool is_plugged, int rc)
{
    plugged = is_plugged; commit_rc = rc;
    commits = offs = off_rc = sent = armed = rearmed = vblank_refused = vblank_offs = 0;
    vblank_step = 2; ns_step = 100 * NSEC_PER_MSEC;
    memset(&c, 0, sizeof(c));
    dev = (struct drm_device){ .unplugged = !plugged, .dev_private = &nd };
    nd.kms_dev = &kms;
    memset(&kms, 0, sizeof(kms));
    hw.hw_active = true;
    pfb.base.refs = cfb.base.refs = 2;
    ps = (struct drm_plane_state){ .fb = &pfb.base, .visible = true };
    cs = (struct drm_plane_state){ .fb = &cfb.base, .visible = true };
    cfb.base.base.id = 77;
    cfb.nv_gem = &cursor_gem;
    primary.state = &ps; cursor.state = &cs; cursor.dev = &dev;
    moves = move_rc = 0; hw_x = hw_y = -1;
    c.base = (struct drm_crtc){ .dev = &dev, .primary = &primary, .cursor = &cursor };
    c.head = 1;
    c.inflight_fbs.next = c.inflight_fbs.prev = &c.inflight_fbs;
    c.active_primary_fb = &pfb.base; c.active_cursor_fb = &cfb.base;
    fence.e = 0; ev.base.fence = &fence;
    crtc_state = (struct drm_crtc_state){ .active = true, .event = &ev };
}
/* The head scans other fbs than the ones the next commit submits. */
static void scan_old(void)
{
    c.active_primary_fb = &old_pfb.base; c.active_cursor_fb = &old_cfb.base;
    old_pfb.base.refs = old_cfb.base.refs = pfb.base.refs = cfb.base.refs = 1;
    nodes = 0;
}
static int in_flight(const struct drm_framebuffer *fb)
{
    struct nv_rs_inflight_fb *n;
    int hits = 0;

    list_for_each_entry(n, &c.inflight_fbs, link)
        hits += n->fb == fb;
    return hits;
}
/* Exactly the two submitted fbs are pinned and no spare node is left over. */
static void submitted_pinned(void)
{ assert(in_flight(&pfb.base) == 1 && in_flight(&cfb.base) == 1 && nodes == 2); }
static void refused(struct nv_rs_drm_fb *p, struct nv_rs_drm_fb *q, int refs)
{
    assert(commits == 0 && rearmed == 0);
    assert(sent == 1 && armed == 0 && fence.e == -EIO);
    assert(!crtc_state.event && !c.pending_event && !c.has_pending_commit);
    /* Quiesce still owns the pins of what the head scans. */
    assert(c.active_primary_fb == &p->base && c.active_cursor_fb == &q->base);
    assert(p->base.refs == refs && q->base.refs == refs);
    assert(!c.pending_primary_fb && !c.pending_cursor_fb);
    assert(depth == 0 && c.pending_lock == 0 && dev.event_lock == 0);
}
static void defer(void)
{
    nv_rs_crtc_atomic_flush(&c.base, &state);
    assert(commits == 3 && rearmed == 1 && c.has_pending_commit && c.pending_event == &ev && !sent && !armed);
    assert(depth == 0 && c.pending_lock == 0);
}
static void pin16(void)
{
    int i;

    for (i = 0; i < 16; i++) {
        struct nv_rs_inflight_fb *n = node_alloc(sizeof(*n));

        n->fb = &pool[i].base; n->fb->refs = 1;
        list_add_tail(&n->link, &c.inflight_fbs);
    }
    c.win_update_in_flight = true;
}
/* A lit head with 16 pinned fbs whose forced disable timed out after the mode was accepted. */
static void go_dark(void)
{
    int i;

    reset(true, 0);
    any_key = true; in_kms = NULL;
    nodes = validates = validate_rc = warned = 0;
    off_rc = -ETIMEDOUT; quiesce_rc = -EBUSY;
    memset(pool, 0, sizeof(pool));
    for (i = 0; i < 40; i++)
        pool[i].base.format = &formats[0];
    pin16();
    nd.gpu_id = 7; nd.dev = &dev; nd.num_heads = 1; nd.crtcs = &c; nd.hw_suspended = false;
    nd.num_connectors = 2;
    memset(nd.connectors, 0, sizeof(nd.connectors));
    nd.connectors[0].base.state = &lit_by_c;
    nd.connectors[0].info.dpy_id = 4; nd.connectors[0].info.type = 2; nd.connectors[0].info.sor_index = 1;
    nd.connectors[1].info.dpy_id = 16;
    crtc_state.adjusted_mode.hdisplay = 1920;
    ps.fb = &pool[20].base; cs.fb = NULL; cs.visible = false;
    nv_rs_crtc_atomic_flush(&c.base, &state);
    assert(validates == 1 && offs == 1 && commits == 0 && dark && c.has_pending_commit);
}
static void flip(int fb)
{
    ps.fb = &pool[fb].base;
    if (!crtc_state.event)
        crtc_state.event = &ev;
    nv_rs_crtc_atomic_flush(&c.base, &state);
}
int main(int argc, char **argv)
{
    assert(argc == 2);
    switch (atoi(argv[1])) {
    case 0: /* unplugged, CRTC active, unchanged fbs */
        reset(false, 0);
        nv_rs_crtc_atomic_flush(&c.base, &state);
        refused(&pfb, &cfb, 2);
        break;
    case 1: /* unplugged, CRTC active, cursor cleared */
        reset(false, 0);
        cs.fb = NULL; cs.visible = false;
        nv_rs_crtc_atomic_flush(&c.base, &state);
        refused(&pfb, &cfb, 2);
        break;
    case 2: /* deferred while plugged, device unplugged before the retry runs */
        reset(true, -EBUSY);
        scan_old();
        defer();
        dev.unplugged = true; plugged = false; commits = rearmed = 0;
        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
        refused(&old_pfb, &old_cfb, 1);
        submitted_pinned(); /* plane state + the in-flight pin that stays for quiesce */
        assert(pfb.base.refs == 2 && cfb.base.refs == 2);
        break;
    case 3: /* plugged: submission, pins and re-arm all inside the section, which is always left */
        reset(true, 0);
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(commits == 1 && armed == 1 && sent == 0 && rearmed == 0 && depth == 0 && !crtc_state.event);
        reset(true, -EBUSY);
        defer();
        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
        assert(commits == 4 && rearmed == 2 && depth == 0 && c.pending_lock == 0);
        commit_rc = 0;
        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
        assert(commits == 5 && armed == 1 && depth == 0 && c.pending_lock == 0 && !c.has_pending_commit);
        /* Each try waits 3 s: the event goes out before DRM gives up on it after 10 s. */
        reset(true, -ETIMEDOUT);
        jiffies = -4000UL; try_ms = 3000; /* wraps on the way */
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(commits == 1 && rearmed == 1);
        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
        assert(commits == 2 && rearmed == 2 && sent == 0);
        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
        assert(commits == 3 && rearmed == 2 && sent == 1 && fence.e == -EIO && !c.has_pending_commit);
        /* Time asleep does not count. */
        reset(true, -ETIMEDOUT);
        try_ms = 0;
        nv_rs_crtc_atomic_flush(&c.base, &state);
        nd.num_heads = 1; nd.crtcs = &c;
        nv_rs_drm_set_suspended(&nd, true);
        jiffies += 60000;
        nv_rs_drm_set_suspended(&nd, false);
        rearmed = 0;
        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
        assert(commits == 2 && rearmed == 1 && sent == 0);
        reset(true, -EBUSY);
        defer();
        commit_rc = -EINVAL;
        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
        assert(commits == 4 && rearmed == 1 && sent == 1 && fence.e == -EIO && depth == 0 && c.pending_lock == 0);
        break;
    case 4: /* unplugged, disabled CRTC (shutdown): the event is completed the normal way */
        reset(false, 0);
        crtc_state.active = false;
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(commits == 0 && armed + sent == 1 && fence.e == 0 && depth == 0);
        break;
    case 5: { /* updates that never confirm: pins stop at the bound until a disable is confirmed */
        static struct nv_rs_drm_fb many[40];
        static struct drm_format_info format = { 24 };
        struct drm_connector_state on_crtc = { &c.base };
        struct list_head *l;
        int held = 0, pinned = 0, i;

        reset(true, -ETIMEDOUT);
        crtc_state.adjusted_mode.hdisplay = 1920;
        nd.num_connectors = 1;
        nd.connectors[0].base.state = &on_crtc;
        nd.connectors[0].info.dpy_id = 4;
        nd.connectors[0].info.type = 2;
        nd.connectors[0].info.sor_index = 1;
        for (i = 0; i < 40; i++)
            many[i].base.format = &format;
        cs.fb = NULL; cs.visible = false;
        off_rc = -EBUSY;
        for (i = 0; i < 40; i++) {
            ps.fb = &many[i].base;
            crtc_state.event = &ev;
            nv_rs_crtc_atomic_flush(&c.base, &state);
        }
        for (l = c.inflight_fbs.next; l != &c.inflight_fbs; l = l->next)
            held++;
        assert(held == 16 && commits == 16 && offs == 24 && c.active_primary_fb == &pfb.base);
        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work); /* the retry of a refused fb is refused too */
        assert(commits == 16 && offs == 25 && c.has_pending_commit);
        ps.fb = &many[3].base; /* an fb that is already pinned needs no disable */
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(commits == 17 && offs == 25);
        /* The disable timed out, so the head may be dark: a failed validation must not stop its retry. */
        ps.fb = &many[29].base; crtc_state.event = &ev;
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(commits == 17 && offs == 26);
        validates = 0; validate_rc = -EINVAL;
        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
        assert(validates == 1 && commits == 17 && offs == 27 && c.has_pending_commit && nodes == 16);
        offs = 25;
        /* Nothing that can fail may follow the disable: the head stays on and every pin is kept. */
        off_rc = 0;
        for (i = 0; i < 6; i++) {
            bool worker = i & 1;

            alloc_fail_at = i < 4 ? 1 + i / 2 : 0;
            validate_rc = i < 4 ? 0 : -EINVAL;
            nd.connectors[0].base.epoch_counter++; /* another sink: its failed validation refuses */
            ps.fb = &many[30].base; crtc_state.event = &ev;
            if (worker)
                nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
            else
                nv_rs_crtc_atomic_flush(&c.base, &state);
            assert(commits == 17 && offs == 25 && nodes == 16 && alloc_fail_at == 0);
            assert(c.active_primary_fb == &pfb.base && pfb.base.refs == 2 && many[3].base.refs >= 1);
            assert(c.has_pending_commit == (i != 5) && c.pending_lock == 0 && depth == 0);
        }
        validate_rc = 0;
        off_rc = -EINPROGRESS; /* scanout off, link cleanup left: still recovers */
        ps.fb = &many[30].base; /* the disable is confirmed: only the new fb is pinned */
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(commits == 18 && offs == 26 && nodes == 1 && in_flight(&many[30].base) == 1);
        assert(!c.active_primary_fb && !c.active_cursor_fb && pfb.base.refs == 1 && cfb.base.refs == 1);
        commit_rc = 0; ps.fb = &many[31].base; /* and once updates confirm, new fbs keep flowing */
        nv_rs_crtc_atomic_flush(&c.base, &state);
        /* fb 30 stays pinned until the next flush: fb 31 may not be on screen yet */
        assert(commits == 19 && offs == 26 && nodes == 1 && c.active_primary_fb == &many[31].base);
        assert(in_flight(&many[30].base) == 1);
        ps.fb = &many[32].base;
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(commits == 20 && offs == 26 && nodes == 0 && c.active_primary_fb == &many[32].base);
        for (i = 0; i < 40; i++)
            pinned += many[i].base.refs;
        assert(pinned == 1 && c.pending_lock == 0);
        break;
    }
    case 6: /* no tracking node, no submission; -ETIMEDOUT pins both fbs; spares never leak */
        reset(true, 0);
        scan_old();
        alloc_fail_at = 2;
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(commits == 0 && nodes == 0 && rearmed == 1 && c.has_pending_commit);
        alloc_fail_at = 2;
        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
        assert(commits == 0 && nodes == 0 && rearmed == 2 && c.inflight_fbs.next == &c.inflight_fbs);
        commit_rc = -ETIMEDOUT;
        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
        assert(commits == 1);
        submitted_pinned();
        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work); /* both already pinned: both spares go back */
        assert(commits == 2);
        submitted_pinned();
        commit_rc = 0;
        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
        /* accepted, not latched: the fbs on screen lose the active reference but stay pinned */
        assert(commits == 3 && nodes == 4 && !c.has_pending_commit && c.active_primary_fb == &pfb.base);
        assert(in_flight(&old_pfb.base) == 1 && in_flight(&old_cfb.base) == 1);
        vblank_step = 0; /* only timer passes: DRM's flip is done, no hardware vblank came */
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(commits == 4 && nodes == 4 && in_flight(&old_pfb.base) == 1 && in_flight(&old_cfb.base) == 1);
        vblank_step = 1; /* that one may be older than the update; the flips since do not restart the count */
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(commits == 5 && nodes == 4);
        ns_step = 99 * NSEC_PER_MSEC; /* two interrupts handled late: both vblanks may be older */
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(commits == 6 && nodes == 4);
        ns_step = 1 * NSEC_PER_MSEC;
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(commits == 7 && nodes == 0 && old_pfb.base.refs == 0 && old_cfb.base.refs == 0);
        /* A failed disable leaves the old fbs on screen; the next flush lights others. */
        reset(true, 0);
        scan_old();
        off_rc = -EBUSY;
        teardown = true; nv_rs_crtc_atomic_disable(&c.base, &state); teardown = false;
        any_key = true; /* the failed disable makes KMS validate the mode again */
        nv_rs_crtc_atomic_flush(&c.base, &state);
        any_key = false;
        assert(commits == 1 && nodes == 2 && in_flight(&old_pfb.base) == 1 && in_flight(&old_cfb.base) == 1);
        /* No node, so nothing was submitted; a newer flush supersedes the retry. DRM's previous
         * state is not what the head scans, so only the pins keep that alive. */
        reset(true, 0);
        scan_old();
        alloc_fail_at = 1;
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(commits == 0 && nodes == 0 && c.has_pending_commit);
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(commits == 1 && nodes == 2 && in_flight(&old_pfb.base) == 1 && in_flight(&old_cfb.base) == 1);
        /* A plain flip pins nothing: DRM's previous state holds what the head scans. */
        reset(true, 0);
        scan_old();
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(commits == 1 && nodes == 0 && old_pfb.base.refs == 0);
        reset(true, -ETIMEDOUT);
        scan_old();
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(commits == 1);
        submitted_pinned();
        break;
    case 7: { /* both disable paths retry the cleanup; the disable drops the pins once scanout is off, the
               * teardown keeps them through the best-effort quiesce and decides after the KMS detach */
        static const struct { int rc, offs, kept; } t[] = {
            { 0, 1, 0 }, { -EINPROGRESS, 0, 0 }, { -EBUSY, 0, 1 }, { -EINVAL, 1, 1 } };
        unsigned int i, path;

        teardown = true;
        for (path = 0; path < 2; path++)
            for (i = 0; i < sizeof(t) / sizeof(t[0]); i++) {
                bool ok = true;

                reset(true, 0);
                off_rc = t[i].rc; quiesces = 0; quiesce_rc = -EBUSY;
                nd.num_heads = 1; nd.crtcs = &c;
                if (path) {
                    nv_rs_drm_quiesce_crtcs(&nd);
                    ok = !(quiesces && quiesce_rc);
                    assert(c.active_primary_fb && c.active_cursor_fb && pfb.base.refs == 2 && cfb.base.refs == 2);
                    nv_rs_drm_release_crtc_fbs(&nd);
                } else {
                    nv_rs_crtc_atomic_disable(&c.base, &state);
                }
                bool kept = !path && t[i].kept;
                assert(offs == (t[i].offs ? t[i].offs : path ? 20 : 3));
                assert(ok == !(path && t[i].kept) && quiesces == (path && t[i].kept ? 20 : 0));
                assert((c.active_primary_fb != NULL) == kept && (c.active_cursor_fb != NULL) == kept);
                assert(pfb.base.refs == 1 + kept && cfb.base.refs == 1 + kept && c.pending_lock == 0);
            }
        /* A detach that times out took 3 s: one more pass over the heads, not twenty. */
        reset(true, 0);
        nd.num_heads = 1; nd.crtcs = &c;
        off_rc = -ETIMEDOUT; quiesces = 0; quiesce_rc = -EBUSY; try_ms = 3000;
        assert(!nv_rs_drm_quiesce_crtcs(&nd) && offs == 1 && quiesces == 1);
        try_ms = 0;
        reset(true, 0); /* no KMS device left: nothing is sent, and nothing is confirmed off */
        nd.num_heads = 1; nd.crtcs = &c; nd.kms_dev = NULL; quiesces = offs = 0;
        assert(!nv_rs_drm_quiesce_crtcs(&nd) && offs == 0 && quiesces == 0);
        assert(pfb.base.refs == 2 && cfb.base.refs == 2);
        nv_rs_drm_release_crtc_fbs(&nd);
        assert(nv_rs_drm_quiesce_crtcs(&nd)); /* no framebuffer, nothing to stop */
        break;
    }
    case 8: { /* an armed event outlives a shutdown that never reached the CRTC, until quiesce */
        int shutdown_ok, retry, rc;

        teardown = true;
        for (shutdown_ok = 0; shutdown_ok < 2; shutdown_ok++)
            for (retry = 0; retry < 2; retry++)
                for (rc = 0; rc < 2; rc++) {
                    reset(true, retry ? -EBUSY : 0);
                    nd.num_heads = 1; nd.crtcs = &c; quiesce_rc = -EBUSY;
                    nv_rs_crtc_atomic_enable(&c.base, &state);
                    nv_rs_crtc_atomic_flush(&c.base, &state);
                    if (retry) {
                        commit_rc = 0;
                        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
                    }
                    assert(armed == 1 && sent == 0 && vblank_offs == 0); /* next-vblank delivery */
                    dev.unplugged = true;
                    off_rc = rc ? -EIO : 0; /* the event goes also when scanout never stops */
                    if (shutdown_ok)
                        nv_rs_crtc_atomic_disable(&c.base, &state);
                    assert(sent == shutdown_ok && vblank_offs == shutdown_ok);
                    quiesces = 0;
                    bool off = nv_rs_drm_quiesce_crtcs(&nd);
                    assert(off == !rc && off == !(quiesces && quiesce_rc));
                    assert(armed == 0 && sent == 1 && vblank_offs == 1 && fence.e == 0);
                    nv_rs_drm_quiesce_crtcs(&nd);
                    assert(vblank_offs == 1);
                    nv_rs_crtc_complete_event(&c.base, &ev, false); /* a late tail cannot arm again */
                    assert(armed == 0 && sent == 2 && c.pending_lock == 0 && dev.event_lock == 0);
                }
        reset(true, 0); /* a CRTC with no fb has nothing to quiesce, but still an event to send */
        ps.fb = cs.fb = NULL; cs.visible = false;
        nv_rs_crtc_atomic_enable(&c.base, &state);
        nv_rs_crtc_atomic_flush(&c.base, &state);
        assert(armed == 1 && !c.active_primary_fb && !c.active_cursor_fb);
        dev.unplugged = true;
        nv_rs_drm_quiesce_crtcs(&nd);
        assert(armed == 0 && sent == 1 && vblank_offs == 1 && offs == 0);
        break;
    }
    case 9: { /* the new fbs count before submission: 14/15/16 pinned, 0/1/2 of them new */
        static const struct { int p, q, added; } t[] = { /* fb index: below 14 is always pinned */
            { 0, 1, 0 }, { 3, 3, 0 }, { 20, 1, 1 }, { 0, 21, 1 }, { 20, 20, 1 }, { 20, -1, 1 }, { 20, 21, 2 } };
        static struct nv_rs_drm_fb many[22];
        static struct drm_format_info format = { 24 };
        struct drm_connector_state on_crtc = { &c.base };
        int held, worker, i;
        unsigned int k;

        for (held = 14; held <= 16; held++)
            for (worker = 0; worker < 2; worker++)
                for (k = 0; k < sizeof(t) / sizeof(t[0]); k++) {
                    bool off = t[k].added && held + t[k].added > 16;
                    struct drm_framebuffer *q = t[k].q < 0 ? NULL : &many[t[k].q].base;

                    reset(true, -ETIMEDOUT);
                    nodes = 0; validate_rc = 0;
                    memset(many, 0, sizeof(many));
                    for (i = 0; i < 22; i++)
                        many[i].base.format = &format;
                    for (i = 0; i < held; i++) {
                        struct nv_rs_inflight_fb *n = node_alloc(sizeof(*n));

                        n->fb = &many[i].base; n->fb->refs = 1;
                        list_add_tail(&n->link, &c.inflight_fbs);
                    }
                    c.win_update_in_flight = true;
                    crtc_state.adjusted_mode.hdisplay = 1920;
                    nd.num_connectors = 1;
                    nd.connectors[0].base.state = &on_crtc;
                    nd.connectors[0].info.dpy_id = 4;
                    nd.connectors[0].info.type = 2;
                    nd.connectors[0].info.sor_index = 1;
                    ps.fb = &many[t[k].p].base; cs.fb = q; cs.visible = q != NULL;
                    if (worker) {
                        c.pending_commit = (struct nv_rs_kms_head_commit){ .head = 1, .enable = 1, .dpy_id = 4,
                            .connector_type = 2, .sor_index = 1, .fb_format = 24, .mode = { .hdisplay = 1920 } };
                        c.pending_primary_fb = ps.fb; c.pending_cursor_fb = q; c.has_pending_commit = true;
                        ps.fb->refs++;
                        if (q)
                            q->refs++;
                        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
                    } else {
                        nv_rs_crtc_atomic_flush(&c.base, &state);
                    }
                    assert(commits == 1 && offs == off);
                    assert(nodes == (off ? 1 + (q && q != ps.fb) : held + t[k].added));
                    assert(nodes <= 16 && in_flight(ps.fb) == 1 && (!q || in_flight(q) == 1));
                    assert((c.active_primary_fb == NULL) == off && c.pending_lock == 0 && depth == 0);
                }
        break;
    }
    case 10: { /* a dark head is lit again although validation fails from now on */
        int reuse, i;

        for (reuse = 0; reuse < 2; reuse++) {
            go_dark();
            validate_rc = -EINVAL;
            for (i = 0; i < 21; i++)
                nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
            /* bounded, and never lit before the disable is confirmed */
            assert(!c.has_pending_commit && offs == 22 && commits == 0 && dark && nodes == 16);
            if (!reuse) {
                flip(21); /* the disable still times out: tried again, not refused */
                assert(offs == 23 && commits == 0 && c.has_pending_commit);
                off_rc = 0;
            }
            commit_rc = -EIO; /* link training has the last word */
            flip(reuse ? 3 : 22);
            assert(offs == (reuse ? 22 : 24) && commits == 1 && dark);
            commit_rc = 0;
            flip(reuse ? 3 : 22);
            assert(commits == 2 && !dark && !c.has_pending_commit && warned == 1);
            assert(c.active_primary_fb == &pool[reuse ? 3 : 22].base && c.pending_lock == 0);
            nv_rs_crtc_clear_inflight_locked(&c);
            assert(nodes == 0);
            /* Lit again: the same configuration at the pin limit is refused before the disable. */
            pin16();
            i = offs;
            flip(23);
            assert(offs == i && commits == 2 && !dark && nodes == 16 && warned == 1);
        }
        break;
    }
    case 11: { /* what the rule does and does not cover, from a flip and from the retry worker */
        int i, worker, ok;

        for (i = 0; i < EVENTS; i++)
            for (worker = 0; worker < 2; worker++)
                for (ok = 0; ok < 2; ok++) {
                    bool lit = ok || i >= CHANGES;
                    int before;

                    if (worker && (i < 8 || i > 14))
                        continue; /* the worker's commit is fixed, or the event cancels it */
                    go_dark();
                    event(i);
                    pool[21].base.format = &formats[i == 7];
                    validate_rc = ok ? 0 : -EINVAL;
                    off_rc = 0;
                    before = offs;
                    if (worker)
                        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
                    else
                        flip(21);
                    assert(offs == before + lit && commits == lit && dark == !lit && nodes == (lit ? 0 : 16));
                    assert(warned == (lit && !ok) && c.pending_lock == 0 && depth == 0);
                }
        break;
    }
    case 12: /* a sink change during a validation wins over the result it produced */
        go_dark();
        in_kms = sink_changes;
        flip(21);
        assert(!in_kms && validates == 2 && offs == 2 && dark);
        validate_rc = -EINVAL;
        flip(22);
        assert(offs == 2 && commits == 0 && warned == 0);
        break;
    case 13: /* accepted inside commit_head, which then failed: the retry is not refused */
        go_dark();
        sink_changes();
        commit_rc = -EBUSY;
        flip(3); /* already pinned: no disable, so only commit_head validates */
        assert(offs == 1 && commits == 3 && dark && c.has_pending_commit);
        validate_rc = -EINVAL;
        commit_rc = 0;
        nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
        assert(commits == 4 && !dark && !c.has_pending_commit && warned == 1);
        break;
    case 14: { /* the sink changes after the validation, while our own disable runs */
        static void (*const during[])(void) = { sink_replaced, hpd_then_fail, hpd, NULL };
        unsigned int i, worker;

        for (worker = 0; worker < 2; worker++)
            for (i = 0; i < 4; i++) {
                bool lit = i >= 2; /* a monitor that only pulses HPD, or stays quiet, comes back */

                go_dark();
                off_rc = 0;
                in_off = during[i];
                if (worker)
                    nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
                else
                    flip(21);
                assert(!in_off && offs == 2 && commits == lit && dark == !lit && warned == 0);
                if (!lit) {
                    nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
                    assert(commits == 0 && dark && !c.has_pending_commit && warned == 0);
                    validate_rc = 0; /* dark only until a flip validates */
                    flip(22);
                    assert(commits == 1 && !dark);
                }
                /* the refused fb stays pinned until the flush after the accepted flip */
                assert(nodes == !lit && in_flight(&pool[worker ? 20 : 21].base) == !lit);
                assert(c.pending_lock == 0 && c.cursor_lock == 0 && depth == 0);
            }
        break;
    }
    case 15: { /* a cursor move that passed its check before the flip was deferred */
        struct drm_plane_state moved;
        int i;

        for (i = 0; i < 2; i++) {
            reset(true, 0);
            cs.crtc_x = 10; cs.crtc_y = 20; cs.crtc = &c.base;
            nv_rs_crtc_atomic_flush(&c.base, &state);
            assert(hw_x == 10 && hw_y == 20 && c.hw_cursor_fb_id == 77);
            commit_rc = -EBUSY; commits = rearmed = armed = 0; crtc_state.event = &ev;
            defer();
            assert(c.hw_cursor_fb_id == 0); /* later moves take the full commit */
            moved = cs;
            moved.crtc_x = 30; moved.crtc_y = 40;
            state.moved = &moved;
            move_rc = i ? -EINVAL : 0;
            nv_rs_cursor_atomic_async_update(&cursor, &state);
            assert(moves == 1 && cs.crtc_x == 30 && c.hw_cursor_fb_id == 0 && c.cursor_lock == 0);
            commit_rc = 0;
            nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
            assert(hw_x == 30 && hw_y == 40 && c.hw_cursor_fb_id == 77 && !c.has_pending_commit);
            nv_rs_cursor_atomic_async_update(&cursor, &state);
            assert(moves == 2 && c.hw_cursor_fb_id == (i ? 0 : 77) && c.cursor_lock == 0);
        }
        break;
    }
    case 16: { /* every event completes once: at once for a tearing flip, also when it was deferred */
        struct drm_pending_vblank_event off_ev;
        int deferred;

        for (deferred = 0; deferred < 2; deferred++) {
            reset(true, deferred ? -EBUSY : 0);
            ev.done = 0; off_ev = (struct drm_pending_vblank_event){ .done = 0 };
            crtc_state.async_flip = true;
            nv_rs_crtc_atomic_flush(&c.base, &state);
            assert(!crtc_state.event && sent == !deferred && armed == 0);
            commit_rc = 0;
            if (deferred)
                nv_rs_crtc_flip_retry_fn(&c.flip_retry_work.work);
            assert(sent == 1 && armed == 0 && !c.pending_event);
            teardown = true; /* the CRTC goes off with its own event, then a late flush and a teardown */
            c.vblank_on = true; c.base.state = &crtc_state;
            crtc_state.active = crtc_state.async_flip = false; crtc_state.event = &off_ev;
            nv_rs_crtc_atomic_disable(&c.base, &state);
            assert(!crtc_state.event && sent == 2 && armed == 0 && c.hw_cursor_fb_id == 0);
            nv_rs_crtc_atomic_flush(&c.base, &state);
            nd.num_heads = 1; nd.crtcs = &c;
            nv_rs_drm_quiesce_crtcs(&nd);
            assert(sent == 2 && armed == 0 && dev.event_lock == 0);
            assert(ev.done == 1 && off_ev.done == 1);
            teardown = false;
        }
        break;
    }
    default:
        assert(0);
    }
    return 0;
}
"""


DROP_HARNESS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
struct drm_device { int refs; };
struct nv_rs_drm_device { unsigned gpu_id; struct drm_device *dev; };
static int destroyed;
static void drm_dev_put(struct drm_device *d) { d->refs--; }
static void nv_rs_drm_destroy_device(struct nv_rs_drm_device *d) { (void)d; destroyed++; }
%s
int main(void) {
    struct drm_device dev = { 2 };
    struct nv_rs_drm_device nv = { 1, &dev };
    /* nv_rs_drm_unplug_locked() already tore the KMS side down: both references go, whatever the quiesce did. */
    nv_rs_drm_drop_unplugged(&nv, &dev);
    assert(dev.refs == 0 && !destroyed);
    nv_rs_drm_drop_unplugged(&nv, NULL);
    assert(destroyed == 1);
    return 0;
}
"""

class DrmTeardownBlocksLateCommits(unittest.TestCase):
    """No commit may attach a framebuffer to a GPU that is going away (CodeRabbit EJ8Hr)."""

    def _run(self, harness, body):
        import subprocess
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "h"
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-pthread", "-x", "c", "-", "-o", str(exe)],
                           input=harness.replace("%s", body), text=True, check=True)
            subprocess.run([str(exe)], check=True, timeout=60)

    def test_commit_wrapper_refuses_fb_attach_after_unplug(self):
        self._run(TEARDOWN_COMMIT_HARNESS, func(SRC.read_text(), "nv_rs_atomic_commit"))

    def test_wired_and_unplug_ordered(self):
        drm = SRC.read_text()
        self.assertIn(".atomic_commit = nv_rs_drm_atomic_commit,", drm)
        self.assertIn("return nv_rs_atomic_commit(dev, state, nonblock);", func(drm, "nv_rs_drm_atomic_commit"))
        self.assertEqual(drm.count("drm_atomic_helper_commit("), 1)
        self.assertNotIn(".atomic_commit = drm_atomic_helper_commit", drm)
        destroy = func(drm, "nv_rs_drm_destroy_device")
        self.assertLess(destroy.index("drm_dev_unplug("), destroy.index("nv_rs_drm_teardown_kms(nv_dev);"))
        # GPU removal and the placeholder replacement unplug first, then share one drop path.
        self.assertIn("drm_dev_unplug(dev);", func(drm, "nv_rs_drm_unplug_locked"))
        for name, dev in (("nv_rs_drm_cb_gpu_remove", "found, dev"),
                          ("nv_rs_drm_register_gpu", "placeholder, placeholder_dev")):
            body = func(drm, name)
            self.assertLess(body.index(f"nv_rs_drm_unplug_locked({dev});"),
                            body.index(f"nv_rs_drm_drop_unplugged({dev});"), name)
            self.assertNotIn("drm_dev_put(placeholder_dev)", body)

    def test_unplugged_device_drops_both_references(self):
        self._run(DROP_HARNESS, func(SRC.read_text(), "nv_rs_drm_drop_unplugged"))

    def test_cancelled_event_sent_now_not_armed(self):
        # CodeRabbit EKBi8: a cancelled flip must not wait for a vblank that may never come.
        self._run(CANCEL_EVENT_HARNESS, func(SRC.read_text(), "nv_rs_crtc_clear_pending_locked"))

    def test_active_crtc_is_never_lit_after_unplug(self):
        import subprocess
        import tempfile
        drm = SRC.read_text()
        body = "\n".join(re.findall(r"^#define NV_RS_(?:INFLIGHT_\w+ \d+|LATCH_NS .*)$", drm, re.M)) + "\n"
        body += "\n".join(func(drm, n) for n in (
            "nv_rs_crtc_atomic_enable", "nv_rs_crtc_vblank_off",
            "nv_rs_crtc_complete_event", "nv_rs_crtc_clear_inflight_locked",
            "nv_rs_inflight_unreserve", "nv_rs_crtc_hold_inflight_locked", "nv_rs_crtc_swap_active_fbs_locked",
            "nv_rs_crtc_update_accepted_locked", "nv_rs_crtc_release_latched_locked", "nv_rs_head_is_off", "nv_rs_drm_sink_epoch", "nv_rs_drm_light_head", "nv_rs_inflight_reserve_locked",
            "nv_rs_crtc_clear_pending_locked", "nv_rs_crtc_flip_retry_fn", "nv_rs_crtc_atomic_flush_kms",
            "nv_rs_crtc_atomic_flush", "nv_rs_crtc_atomic_disable_kms", "nv_rs_crtc_atomic_disable",
            "nv_rs_drm_quiesce_crtcs", "nv_rs_drm_release_crtc_fbs", "nv_rs_drm_set_suspended",
            "nv_rs_drm_cb_hotplug", "nv_rs_cursor_atomic_async_update"))
        kms = MODESET.read_text()
        accepted = re.search(r"^struct nv_rs_kms_accepted_mode \{.*?^\};", kms, re.M | re.S).group(0)
        harness = (UNPLUG_LIGHT_HARNESS.replace("%ACCEPTED_STRUCT%", accepted)
                   .replace("\n%ACCEPTED%\n", "\n" + func(kms, "kms_validate_commit_locked") + "\n"))
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "h"
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                           input=harness.replace("%s", body), text=True, check=True)
            for case, what in enumerate(("unchanged fb", "cursor cleared", "retry worker", "plugged", "disable",
                                         "pin bound", "reservation and timeout", "disable paths",
                                         "armed events", "pin bound counts new fbs", "dark head relit",
                                         "accepted configuration and events", "concurrent sink change",
                                         "accepted by the failed commit", "sink change during the disable",
                                         "cursor move on a deferred flip", "one completion per event")):
                with self.subTest(what):
                    run = subprocess.run([str(exe), str(case)], capture_output=True, text=True)
                    self.assertEqual(run.returncode, 0, run.stderr)


if __name__ == "__main__":
    unittest.main()
