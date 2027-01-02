"""Every DisplayPort side-channel (AUX) sequence runs under its output's dp_aux_lock, and the hotplug callback, which
runs on the interrupt thread, never waits for that lock."""

from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from .cc_helper import cc_cmd, run_probe
    from .test_modeset_dp_dsc import MODESET_SOURCE, extract_function
else:
    from cc_helper import cc_cmd, run_probe
    from test_modeset_dp_dsc import MODESET_SOURCE, extract_function

HEADER = r"""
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

struct mutex { bool held; };
static void check_order(const struct mutex *m);
static void mutex_lock(struct mutex *m) { check_order(m); assert(!m->held); m->held = true; }
static void mutex_unlock(struct mutex *m) { assert(m->held); m->held = false; }
#define __ffs(x) ((u32)__builtin_ctz(x))
#define container_of(p, t, m) ((t *)((char *)(p) - offsetof(t, m)))
#define pr_info(...) ((void)0)
#define ktime_get_boottime_ns() 0ULL
#define GFP_KERNEL 0
#define kzalloc(n, flags) calloc(1, (n))
#define kfree free
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))
#define is_power_of_2(x) ((x) && !((x) & ((x) - 1U)))
#define BIT(n) (1U << (n))
#define NV_RS_KMS_EDID_MAX_BYTES 256U
#define NV_KMS_H_DISP_COMMON 0x00080003U
#define NV0073_CMD_SPECIFIC_GET_EDID_V2 0x00730245U

typedef int atomic_t;
static int atomic_read(const atomic_t *v) { return *v; }
static int atomic_xchg(atomic_t *v, int n) { int o = *v; *v = n; return o; }
static void atomic_or(int bits, atomic_t *v) { *v |= bits; }
static void atomic_inc(atomic_t *v) { (*v)++; }
struct work_struct { bool pending; };
/* A freezable queue holds its items while the system sleeps; any other queue keeps running them. */
struct workqueue_struct { bool freezable; };
static struct workqueue_struct queues[] = { { true }, { false } };
#define system_freezable_wq (&queues[0])
#define nv_rs_kms_wq (&queues[1])
static struct workqueue_struct *queued_on;
static bool queue_work(struct workqueue_struct *wq, struct work_struct *w) {
    bool queued = !w->pending;
    assert(wq);
    if (queued)
        queued_on = wq;
    w->pending = true;
    return queued;
}

struct nv_rs_kms_mode_timings;
struct nv_rs_dp_dsc_plan;
struct nv_rs_kms_dp_sink { u32 bw; bool connected; };
static struct mutex nv_rs_dp_sink_lock;
struct nv_rs_kms_device {
    u32 gpu_id, h_client, dp_dpy_mask, hdmi_dpy_mask;
    bool rm_disp_ready, has_physical_connectors, hdmi_drm;
    struct work_struct hotplug_work;
    atomic_t hotplug_dpy_mask, hdmi_changed;
    atomic_t dp_unplug_seq[32];
    u32 dp_link_down_mask;
    struct { bool is_gsp_rm; } caps;
    struct { u32 connected; } hdmi;
    struct mutex conn_probe_lock, dp_aux_lock[32];
    struct nv_rs_kms_dp_sink dp_sink[32];
    struct { u8 valid; } dp_caps_log[32];
    u32 dp_sink_gen[32];
};
struct nv0073_specific_get_edid_v2_params { u32 display_id, buffer_size; u8 edid_buffer[2048]; };
static const u8 nv_rs_virtual_edid[128];
static u32 kms_virtual_connector_count(const struct nv_rs_kms_device *dev) { (void)dev; return 0U; }

/* The sequence of `dpy` holds that output's lock and no other. */
static struct nv_rs_kms_device dev;
/* EDID reads and HDMI commits take dp_aux_lock under conn_probe_lock, never the reverse. */
static void check_order(const struct mutex *m) {
    for (u32 bit = 0; m == &dev.conn_probe_lock && bit < 32U; bit++)
        assert(!dev.dp_aux_lock[bit].held);
}
static int kms_dp_sink_index(u32 dpy) { return is_power_of_2(dpy) ? (int)__ffs(dpy) : -1; }
static u32 sequences, seen_mask;
static bool gpu_asleep;
static void in_sequence(u32 dpy, bool probe_locked) {
    assert(!gpu_asleep);
    for (u32 bit = 0; bit < 32U; bit++)
        assert(dev.dp_aux_lock[bit].held == (dpy == (1U << bit)));
    assert(dev.conn_probe_lock.held == probe_locked);
    sequences++;
    seen_mask |= dpy;
}
static void kms_dp_sink_record_edid_war(struct nv_rs_kms_device *d, u32 dpy,
                                        const u8 *edid, u32 len) {
    (void)d; (void)dpy; (void)edid; (void)len;
}
static u32 kms_rm_control(u32 client, u32 object, u32 cmd, void *params, u32 size) {
    struct nv0073_specific_get_edid_v2_params *edid = params;
    assert(client && object == NV_KMS_H_DISP_COMMON && cmd == NV0073_CMD_SPECIFIC_GET_EDID_V2);
    assert(size == sizeof(*edid));
    in_sequence(edid->display_id, dev.caps.is_gsp_rm);
    edid->buffer_size = 128U;
    return 0U;
}
static bool sequence_ok = true;
static bool kms_dp_teardown_dsc_locked_ex(struct nv_rs_kms_device *d, u32 dpy, bool restore_sleep) {
    (void)d; assert(restore_sleep); in_sequence(dpy, false); return sequence_ok;
}
static bool kms_dp_prepare_modeset_power_locked(struct nv_rs_kms_device *d, u32 dpy) {
    (void)d; (void)dpy;
    return false;
}
static void kms_dp_mark_sleep_restore(struct nv_rs_kms_device *d, u32 dpy, bool rearm) {
    (void)d; (void)dpy; (void)rearm;
}
static bool kms_train_dp_link_locked(struct nv_rs_kms_device *d, u32 dpy, u32 sor, u32 head, u32 proto,
                                     const struct nv_rs_kms_mode_timings *mode, u64 pclk, bool bpc10,
                                     bool prev_dsc, struct nv_rs_dp_dsc_plan *plan) {
    (void)d; (void)mode; (void)plan;
    assert(sor == 1U && head == 2U && proto == 8U && pclk == 5U && bpc10 && !prev_dsc);
    in_sequence(dpy, false);
    return sequence_ok;
}
static void kms_dp_refresh_sink_caps_locked(struct nv_rs_kms_device *d, u32 dpy, bool connected, u32 gen) {
    (void)d; assert(connected && gen == dpy + 1U); in_sequence(dpy, false);
}
static void kms_dp_refresh_sink_caps_gsp(struct nv_rs_kms_device *d, u32 dpy, bool connected, u32 gen);
static u32 hdmi_refresh_mask;
static void kms_recheck_hdmi_locked(struct nv_rs_kms_device *d, u32 mask) {
    assert(d->conn_probe_lock.held);
    hdmi_refresh_mask = mask;
}
static int kms_read_edid(struct nv_rs_kms_device *d, u32 dpy, u8 *buf, u32 len, u32 *out_len);
static int kms_observe_hdmi_edid_locked(struct nv_rs_kms_device *d, u32 dpy, u8 *buf, u32 len, u32 *out_len, bool refresh) {
    assert(!refresh && d->conn_probe_lock.held && (d->hdmi.connected & dpy));
    return kms_read_edid(d, dpy, buf, len, out_len);
}
static u32 kms_dp_sink_begin_obs(struct nv_rs_kms_device *d, u32 dpy) { (void)d; return dpy + 1U; }

static u32 broadcasts, drm_events, event_mask;
static void nv_rs_modeset_broadcast_hotplug_event(u32 gpu, u32 mask) { (void)gpu; broadcasts++; event_mask = mask; }
static int nv_rs_drm_cbs_rwsem;
static void down_read(int *s) { ++*s; }
static void up_read(int *s) { --*s; }
static bool nv_rs_drm_cbs_set = true;
static void drm_hotplug(u32 gpu, u32 mask) {
    /* The connector probe behind this callback takes the lock itself. */
    for (u32 bit = 0; bit < 32U; bit++)
        assert(!dev.dp_aux_lock[bit].held);
    assert(gpu == dev.gpu_id && mask == event_mask);
    drm_events++;
}
static struct { void (*hotplug)(u32, u32); } nv_rs_drm_cbs = { drm_hotplug };
"""

MAIN = r"""
static void run_work(void) {
    assert(dev.hotplug_work.pending);
    if (gpu_asleep && queued_on->freezable)
        return;
    dev.hotplug_work.pending = false;
    kms_hotplug_work_fn(&dev.hotplug_work);
}

int main(void) {
    u8 edid[256];
    u32 len = 0U;

    dev.gpu_id = 0x100U;
    dev.h_client = 1U;
    dev.rm_disp_ready = dev.has_physical_connectors = true;
    dev.dp_dpy_mask = 0x80002800U;

    for (int ok = 0; ok < 2; ok++) {
        sequence_ok = ok;
        assert(kms_dp_teardown_dsc_gsp(&dev, 0x2000U) == ok);
        assert(kms_train_dp_link_gsp(&dev, 0x80000000U, 1U, 2U, 8U, NULL, 5U, true, false, NULL) == ok);
    }
    assert(sequences == 4U);
    assert(kms_get_edid(&dev, 0x0800U, edid, sizeof(edid), &len) == 0 && len == 128U && sequences == 5U);

    /* An output is training: the callback returns without a sequence, and two plugs merge into one run. */
    sequences = seen_mask = 0U;
    mutex_lock(&dev.dp_aux_lock[13]);
    kms_hotplug_irq_trampoline((unsigned long)&dev, 0x2000U, 0U);
    kms_hotplug_irq_trampoline((unsigned long)&dev, 0x0801U, 0U);
    assert(sequences == 0U && broadcasts == 0U && drm_events == 0U);
    mutex_unlock(&dev.dp_aux_lock[13]);
    run_work();
    assert(sequences == 2U && seen_mask == 0x2800U); /* bit 0 is not DisplayPort */
    assert(broadcasts == 1U && drm_events == 1U && event_mask == 0x2801U);

    /* An unplug has an empty plug mask: bumps only that display's dp_unplug_seq, no refresh, both listeners hear of it. */
    assert(dev.dp_unplug_seq[13] == 0 && dev.dp_unplug_seq[11] == 0);
    kms_hotplug_irq_trampoline((unsigned long)&dev, 0U, 0x2000U);
    assert(dev.dp_unplug_seq[13] == 1 && dev.dp_unplug_seq[11] == 0);
    run_work();
    assert(sequences == 2U && broadcasts == 2U && drm_events == 2U && event_mask == 0U);

    /* Plugs around a system suspend wait for the GPU, and run once after it has resumed. */
    sequences = seen_mask = 0U;
    kms_hotplug_irq_trampoline((unsigned long)&dev, 0x2000U, 0U);
    gpu_asleep = true;
    run_work();
    kms_hotplug_irq_trampoline((unsigned long)&dev, 0x0800U, 0U);
    run_work();
    assert(dev.hotplug_work.pending && sequences == 0U && broadcasts == 2U && drm_events == 2U);
    gpu_asleep = false;
    run_work();
    assert(!dev.hotplug_work.pending && sequences == 2U && seen_mask == 0x2800U);
    assert(broadcasts == 3U && drm_events == 3U && event_mask == 0x2800U);

    dev.caps.is_gsp_rm = true;
    dev.hdmi_changed = 0;
    sequences = seen_mask = 0U;
    kms_hotplug_irq_trampoline((unsigned long)&dev, 0x0800U, 0x2000U);
    assert(dev.hdmi_changed == 0x2800U);
    assert(dev.dp_unplug_seq[13] == 2 && dev.dp_unplug_seq[11] == 0);
    run_work();
    assert(sequences == 1U && seen_mask == 0x0800U);
    assert(event_mask == 0x0800U && dev.hdmi_changed == 0x2800U);
    assert(broadcasts == 4U && drm_events == 4U);

    /* A classified HDMI output must skip DP AUX discovery even with no DP mask. */
    dev.dp_dpy_mask = 0;
    dev.hdmi_dpy_mask = 1U;
    sequences = seen_mask = 0U;
    kms_hotplug_irq_trampoline((unsigned long)&dev, 1U, 0U);
    assert(hdmi_refresh_mask == 0U);
    run_work();
    assert(event_mask == 1U && hdmi_refresh_mask == 1U);
    assert(sequences == 0U && seen_mask == 0U);
    dev.hdmi.connected = 1U;
    assert(kms_get_edid(&dev, 1U, edid, sizeof(edid), &len) == 0 && len == 128U);
    assert(sequences == 1U && seen_mask == 1U);

    /* A refresh publishes with its AUX lock held, and a newer sample supersedes it. */
    struct nv_rs_kms_dp_sink slot = { .bw = 30U, .connected = true };
    mutex_lock(&dev.conn_probe_lock);
    u32 gen = kms_dp_sink_bump_obs_locked(&dev, 13U);
    mutex_unlock(&dev.conn_probe_lock);
    mutex_lock(&dev.dp_aux_lock[13]);
    kms_dp_sink_store(&dev, 0x2000U, &slot, gen);
    assert(dev.dp_sink[13].bw == 30U);
    mutex_unlock(&dev.dp_aux_lock[13]);
    slot.bw = 20U;
    mutex_lock(&dev.conn_probe_lock);
    dev.dp_sink_gen[13] = 0xffffffffU;
    assert(kms_dp_sink_bump_obs_locked(&dev, 13U) == 1U); /* 0 means no observation */
    mutex_unlock(&dev.conn_probe_lock);
    mutex_lock(&dev.dp_aux_lock[13]);
    kms_dp_sink_store(&dev, 0x2000U, &slot, 0xffffffffU);
    assert(dev.dp_sink[13].bw == 30U);
    mutex_unlock(&dev.dp_aux_lock[13]);

    for (u32 bit = 0; bit < 32U; bit++)
        assert(!dev.dp_aux_lock[bit].held);
    assert(!nv_rs_drm_cbs_rwsem && !dev.conn_probe_lock.held);
    return 0;
}
"""


class DpAuxLockTests(unittest.TestCase):
    def test_sequences_hold_the_output_lock_and_hotplug_defers(self):
        source = MODESET_SOURCE.read_text()
        funcs = [extract_function(source, signature) for signature in (
            "static struct mutex *kms_dp_aux_mutex(",
            "static int kms_fetch_edid_rm_locked(",
            "static int kms_read_edid(",
            "static int kms_get_edid(",
            "static u32 kms_dp_sink_bump_obs_locked(",
            "static bool kms_dp_sink_store_checked(",
            "static void kms_dp_sink_store(",
            "static bool kms_dp_teardown_dsc_gsp(",
            "static bool kms_train_dp_link_gsp(",
            "static void kms_dp_refresh_sink_caps_gsp(",
            "static void kms_hotplug_work_fn(",
            "static void kms_hotplug_irq_trampoline(",
        )]
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "dp_aux_lock"
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                           input="\n\n".join([HEADER, *funcs, MAIN]), text=True, check=True)
            run_probe(probe, "modeset_dp_aux_lock")

    def test_close_cancels_the_hotplug_work_after_its_callback(self):
        close = extract_function(MODESET_SOURCE.read_text(), "static void kms_put_device_locked(")
        unregister = close.index("nv_rs_modeset_unregister_irq_callback((u32)dev->hotplug_irq_slot)")
        cancel = close.index("cancel_work_sync(&dev->hotplug_work)")
        self.assertLess(unregister, cancel)
        self.assertLess(cancel, close.index("kms_free_memory_entry("))


if __name__ == "__main__":
    unittest.main()
