// SPDX-License-Identifier: MIT
/* A DRM device for the Kepler GK104 display: one CRTC, one primary plane and a
 * DisplayPort connector at the monitor's preferred mode. Buffers are system
 * memory; what changed is copied to the scanout buffer in video memory by
 * nvidia_rs.ko, which also does every hardware access. The text console is the
 * DRM fbdev emulation, where the kernel has drm_client_setup. There is no vblank
 * and no page flip: events complete as soon as a commit has been applied. */
#include <linux/auxiliary_bus.h>
#include <linux/debugfs.h>
#include <linux/delay.h>
#include <linux/fs.h>
#include <linux/hrtimer.h>
#include <linux/pci.h>
#include <linux/uaccess.h>
#include <linux/ktime.h>
#include <linux/module.h>

#ifdef NV_RS_HAVE_LINUX_APERTURE_H
#include <linux/aperture.h>
#elif defined(NV_RS_HAVE_DRM_APERTURE_H)
#include <drm/drm_aperture.h>
#endif

#include <drm/drm_atomic.h>
#include <drm/drm_modes.h>
#include <drm/drm_atomic_helper.h>
#include <drm/drm_connector.h>
#include <drm/drm_crtc.h>
#include <drm/drm_damage_helper.h>
#include <drm/drm_drv.h>
#include <drm/drm_edid.h>
#include <drm/drm_encoder.h>
#include <drm/drm_fourcc.h>
#include <drm/drm_framebuffer.h>
#include <drm/drm_gem_atomic_helper.h>
#include <drm/drm_gem_framebuffer_helper.h>
#include <drm/drm_gem_shmem_helper.h>
#include <drm/drm_managed.h>
#include <drm/drm_modeset_helper.h>
#include <linux/pm.h>
#include <drm/drm_modeset_helper_vtables.h>
#include <drm/drm_plane.h>
#include <drm/drm_print.h>
#include <drm/drm_probe_helper.h>
#include <drm/drm_vblank.h>
#ifdef NV_RS_HAVE_DRM_VBLANK_HELPER_H
#include <drm/drm_vblank_helper.h>
#define NV_RS_KDRM_VBLANK
#endif

#include "../nvidia/kepler_display.h"

/* drm_client_setup under <drm/clients/> (6.13; probed in compat_probes.mk).
 * Older kernels get no console. */
#if defined(NV_RS_HAVE_DRM_CLIENTS_CLIENT_SETUP_H) && IS_REACHABLE(CONFIG_DRM_CLIENT_SETUP)
#include <drm/clients/drm_client_setup.h>
#include <drm/drm_fbdev_shmem.h>
#define NV_RS_KDRM_CONSOLE
#endif

static unsigned int output = NV_RS_KEPLER_OUTPUT_DP;
module_param(output, uint, 0444);
MODULE_PARM_DESC(output, "Output to drive: 0 DisplayPort (default), 1 DVI. One head, so one at a time");

static bool console = true;
module_param(console, bool, 0444);
MODULE_PARM_DESC(console, "Show the text console on the display (default 1)");

/* Rows copied per call. Each call holds both RM locks, which compute waits on:
 * about 15 ms at 1920 wide. */
#define NV_RS_KDRM_BAND 64u

/* Newer kernels renamed the state container (probed in compat_probes.mk). */
#ifdef NV_RS_HAVE_DRM_ATOMIC_COMMIT
typedef struct drm_atomic_commit nv_rs_kdrm_state_t;
#else
typedef struct drm_atomic_state nv_rs_kdrm_state_t;
#endif

struct nv_rs_kdrm {
    struct drm_device drm;
    struct drm_plane primary;
    struct drm_crtc crtc;
    struct drm_encoder encoder;
    struct drm_connector connector;
    u32 gpu_id;
    u32 kind; /* NV_RS_KEPLER_OUTPUT_* */
    int fast; /* path of the last copy: 1 BAR1, 0 window, -1 none yet */
    int buffers; /* framebuffers of the lit screen: 2 = hidden buffer flipped in at vblank */
    /* Written by detect/get_modes, under mode_config.mutex. */
    struct nv_rs_kepler_monitor monitor;
    struct drm_display_mode preferred;
    bool has_preferred;
#ifdef NV_RS_KDRM_VBLANK
    /* Vblank without an interrupt: a timer aimed at the start of the real vertical blank,
     * re-aimed from the beam position at every tick. */
    struct hrtimer vblank_timer;
    atomic_t vblank_on;
    /* Where the beam was at each tick (a check of the aim), reported when the CRTC goes off. */
    u32 tick_count, tick_in_blank, tick_missed;
    int tick_vpos_min, tick_vpos_max;
#endif
};

static struct nv_rs_kdrm *to_kdrm(struct drm_device *drm)
{
    return container_of(drm, struct nv_rs_kdrm, drm);
}

#ifdef NV_RS_KDRM_VBLANK
static bool copy_at_vblank = true;
module_param(copy_at_vblank, bool, 0444);
MODULE_PARM_DESC(copy_at_vblank,
                 "Start each screen copy at the beginning of vertical blank, which keeps the copy ahead of the beam (default 1)");

/* The vblank timer fires this many lines after the start of blanking: late enough that the beam is
 * certainly inside it, early enough to leave most of the blanking for the copy to start in. */
#define NV_RS_KDRM_TICK_LINES 8

/* Beam position of the lit head; no lock, usable in atomic context. */
static bool nv_rs_kdrm_beam(struct nv_rs_kdrm *kdrm, u32 s[6])
{
    return nv_rs_kepler_display_scanout(kdrm->gpu_id, s) == 0;
}

/* nouveau's calc(): lines counted from the first active line, negative inside vblank. */
static int nv_rs_kdrm_vpos(int blanks, int blanke, int total, int line)
{
    if (blanke >= blanks) {
        if (line >= blanks)
            line -= total;
    } else {
        if (line >= blanks)
            line -= total;
        line -= blanke + 1;
    }
    return line;
}

static bool nv_rs_kdrm_get_scanout_position(struct drm_crtc *crtc, bool in_vblank_irq,
                                            int *vpos, int *hpos, ktime_t *stime,
                                            ktime_t *etime, const struct drm_display_mode *mode)
{
    struct nv_rs_kdrm *kdrm = to_kdrm(crtc->dev);
    u32 s[6];
    bool ok;

    if (stime)
        *stime = ktime_get();
    ok = nv_rs_kdrm_beam(kdrm, s);
    if (etime)
        *etime = ktime_get();
    if (!ok)
        return false;
    *hpos = s[1];
    *vpos = nv_rs_kdrm_vpos(s[3], s[4], s[2], s[0]);
    return true;
}

/* Nanoseconds until the beam is NV_RS_KDRM_TICK_LINES lines into the next vertical blank. */
static u64 nv_rs_kdrm_ns_to_vblank(struct nv_rs_kdrm *kdrm)
{
    struct drm_vblank_crtc *vblank = drm_crtc_vblank_crtc(&kdrm->crtc);
    u64 frame = vblank->framedur_ns ? vblank->framedur_ns : NSEC_PER_SEC / 60;
    u32 s[6];
    s64 lines;

    if (!vblank->linedur_ns || !nv_rs_kdrm_beam(kdrm, s) || !s[2])
        return frame;
    lines = ((s64)s[3] + NV_RS_KDRM_TICK_LINES - (s64)s[0]) % (s64)s[2];
    if (lines < 0)
        lines += s[2];
    /* Just after a tick the target is a whole frame away; never aim at the present moment. */
    if (lines < 4)
        lines += s[2];
    return (u64)lines * vblank->linedur_ns;
}

static enum hrtimer_restart nv_rs_kdrm_vblank_tick(struct hrtimer *timer)
{
    struct nv_rs_kdrm *kdrm = container_of(timer, struct nv_rs_kdrm, vblank_timer);

    u32 s[6];

    if (!atomic_read(&kdrm->vblank_on))
        return HRTIMER_NORESTART;
    drm_crtc_handle_vblank(&kdrm->crtc);
    if (nv_rs_kdrm_beam(kdrm, s)) {
        int vpos = nv_rs_kdrm_vpos(s[3], s[4], s[2], s[0]);

        if (!kdrm->tick_count || vpos < kdrm->tick_vpos_min)
            kdrm->tick_vpos_min = vpos;
        if (!kdrm->tick_count || vpos > kdrm->tick_vpos_max)
            kdrm->tick_vpos_max = vpos;
        kdrm->tick_count++;
        if (vpos < 0)
            kdrm->tick_in_blank++;
        else
            kdrm->tick_missed++;
    }
    /* hrtimer_start takes the base lock, so it is safe if vblank was disabled and re-enabled
     * while this callback ran (it requeues the timer instead of changing a queued expiry). */
    hrtimer_start(timer, ns_to_ktime(nv_rs_kdrm_ns_to_vblank(kdrm)), HRTIMER_MODE_REL);
    return HRTIMER_NORESTART;
}

static int nv_rs_kdrm_enable_vblank(struct drm_crtc *crtc)
{
    struct nv_rs_kdrm *kdrm = to_kdrm(crtc->dev);

    atomic_set(&kdrm->vblank_on, 1);
    hrtimer_start(&kdrm->vblank_timer, ns_to_ktime(nv_rs_kdrm_ns_to_vblank(kdrm)),
                  HRTIMER_MODE_REL);
    return 0;
}

static void nv_rs_kdrm_disable_vblank(struct drm_crtc *crtc)
{
    struct nv_rs_kdrm *kdrm = to_kdrm(crtc->dev);

    /* Called with the vblank locks held: no synchronous cancel here (the CRTC disable and
     * the remove path cancel from process context). */
    atomic_set(&kdrm->vblank_on, 0);
    hrtimer_try_to_cancel(&kdrm->vblank_timer);
}
#endif

static enum drm_connector_status
nv_rs_kdrm_detect(struct drm_connector *connector, bool force)
{
    struct nv_rs_kdrm *kdrm = to_kdrm(connector->dev);

    if (nv_rs_kepler_display_detect(kdrm->gpu_id, kdrm->kind, &kdrm->monitor) != 0) {
        kdrm->has_preferred = false;
        return connector_status_disconnected;
    }
    return connector_status_connected;
}

static int nv_rs_kdrm_get_modes(struct drm_connector *connector)
{
    struct nv_rs_kdrm *kdrm = to_kdrm(connector->dev);
    const struct drm_edid *edid;
    struct drm_display_mode *mode, *first = NULL, *pref = NULL;
    int count;

    kdrm->has_preferred = false;
    edid = drm_edid_alloc(kdrm->monitor.edid, sizeof(kdrm->monitor.edid));
    drm_edid_connector_update(connector, edid);
    count = drm_edid_connector_add_modes(connector);
    drm_edid_free(edid);
    list_for_each_entry(mode, &connector->probed_modes, head) {
        if (!first)
            first = mode;
        if (mode->type & DRM_MODE_TYPE_PREFERRED) {
            pref = mode;
            break;
        }
    }
    if (!pref)
        pref = first;
    if (pref) {
        drm_mode_copy(&kdrm->preferred, pref);
        kdrm->has_preferred = true;
    }
    return count;
}

static const struct drm_connector_helper_funcs nv_rs_kdrm_connector_helpers = {
    .get_modes = nv_rs_kdrm_get_modes,
};

static const struct drm_connector_funcs nv_rs_kdrm_connector_funcs = {
    .detect = nv_rs_kdrm_detect,
    .fill_modes = drm_helper_probe_single_connector_modes,
    .reset = drm_atomic_helper_connector_reset,
    .atomic_duplicate_state = drm_atomic_helper_connector_duplicate_state,
    .atomic_destroy_state = drm_atomic_helper_connector_destroy_state,
};

static int nv_rs_kdrm_plane_check(struct drm_plane *plane, nv_rs_kdrm_state_t *state)
{
    struct drm_plane_state *new = drm_atomic_get_new_plane_state(state, plane);
    struct drm_crtc_state *crtc_state = NULL;
    int rc;

    if (new->crtc)
        crtc_state = drm_atomic_get_new_crtc_state(state, new->crtc);
    rc = drm_atomic_helper_check_plane_state(new, crtc_state, DRM_PLANE_NO_SCALING,
                                             DRM_PLANE_NO_SCALING, false, false);
    if (rc || !new->visible)
        return rc;
    /* The copy works in whole pixels. */
    if ((new->src.x1 | new->src.y1) & 0xffff)
        return -EINVAL;
    return 0;
}

static void nv_rs_kdrm_plane_update(struct drm_plane *plane, nv_rs_kdrm_state_t *state)
{
    struct drm_plane_state *old = drm_atomic_get_old_plane_state(state, plane);
    struct drm_plane_state *new = drm_atomic_get_new_plane_state(state, plane);
    struct nv_rs_kdrm *kdrm = to_kdrm(plane->dev);
    struct drm_framebuffer *fb = new->fb;
    const u8 *source;
    struct drm_rect area;
    u32 src_x, src_y, x0, y, bottom, width, rows;
    size_t len;
    ktime_t start;
    bool full;
    bool fast = true;
    int rc, buffers;

    if (!fb || !new->visible)
        return;
    src_x = new->src.x1 >> 16;
    src_y = new->src.y1 >> 16;
    /* After a mode set the screen holds nothing, whatever the damage says. */
    full = drm_atomic_crtc_needs_modeset(drm_atomic_get_new_crtc_state(state, new->crtc));
    if (full) {
        area.x1 = src_x;
        area.y1 = src_y;
        area.x2 = src_x + drm_rect_width(&new->dst);
        area.y2 = src_y + drm_rect_height(&new->dst);
    } else if (!drm_atomic_helper_damage_merged(old, new, &area)) {
        return;
    }

    x0 = area.x1 - src_x;
    y = area.y1 - src_y;
    bottom = area.y2 - src_y;
    width = drm_rect_width(&area);
    buffers = nv_rs_kepler_display_buffers(kdrm->gpu_id);
    kdrm->buffers = buffers == 2 ? 2 : 1;
    if (buffers == 2) {
        /* Draw into the hidden buffer (what it lacks, one flip behind) and flip it in at vblank:
         * the screen never shows a half-drawn picture and no wait is needed. */
        u32 r[4];
        int tries;

        for (tries = 0; tries < 100; tries++) {
            rc = nv_rs_kepler_display_frame_begin(kdrm->gpu_id, x0, y, width, bottom - y, r);
            if (rc != -EAGAIN)
                break;
            /* Previous flip is still waiting for vblank latch (~16.7 ms at 60 Hz, up to
             * ~200 ms on slow modes); DisplayGuard is not held here, so retry without
             * discarding damage. */
            usleep_range(2000, 3000);
        }
        if (rc) {
            if (rc != -ENODEV)
                drm_err_ratelimited(&kdrm->drm, "picture start failed (%d)\n", rc);
            return;
        }
        x0 = r[0];
        y = r[1];
        width = r[2];
        bottom = r[1] + r[3];
    }
#ifdef NV_RS_KDRM_VBLANK
    else if (copy_at_vblank && !full) {
        /* One buffer: start the copy at the beginning of a vertical blank, where it outruns the
         * beam (about 480 rows/ms against 74) and stays ahead of it. */
        drm_crtc_wait_one_vblank(new->crtc);
    }
#endif
    /* The picture as scanned out: it starts at the plane's source offset. */
    source = to_drm_shadow_plane_state(new)->data[0].vaddr;
    source += (size_t)src_y * fb->pitches[0] + (size_t)src_x * 4;
    len = (size_t)(fb->height - src_y - 1) * fb->pitches[0] +
          (size_t)(fb->width - src_x) * 4;

    start = ktime_get();
    do {
        rows = min(bottom - y, NV_RS_KDRM_BAND);
        /* 1: through BAR1; 0: through the window, which is slower but always works;
         * 2: BAR1 faulted and the window drew it instead. */
        rc = nv_rs_kepler_display_blit(kdrm->gpu_id, source, len, fb->pitches[0],
                                       x0, y, width, rows);
        fast &= rc == 1;
        if (rc == 2)
            drm_err_ratelimited(&kdrm->drm,
                                 "BAR1 reported an MMU fault on a screen copy; drawn again through the window, which is used from now on\n");
        y += rows;
    } while (rc >= 0 && y < bottom);
    if (buffers == 2 && rc >= 0) {
        int flip = nv_rs_kepler_display_frame_end(kdrm->gpu_id);

        if (flip) {
            drm_err_ratelimited(&kdrm->drm, "flip failed (%d)\n", flip);
            rc = flip;
        }
    }
    /* -ENODEV: dark, because the enable failed and has said so. */
    if (rc < 0 && rc != -ENODEV)
        drm_err_ratelimited(&kdrm->drm, "copy to the screen failed (%d)\n", rc);
    else if (rc >= 0 && full)
        drm_info(&kdrm->drm, "full picture copied in %lld us via %s\n",
                 ktime_us_delta(ktime_get(), start), fast ? "BAR1" : "the window");
    /* Compute taking BAR1 (and giving it back) changes the path: say so. */
    if (rc >= 0 && kdrm->fast != (int)fast) {
        kdrm->fast = fast;
        drm_info(&kdrm->drm, "screen copies now go through %s\n",
                 fast ? "BAR1" : "the window");
    }
}

static const struct drm_plane_helper_funcs nv_rs_kdrm_plane_helpers = {
    DRM_GEM_SHADOW_PLANE_HELPER_FUNCS,
    .atomic_check = nv_rs_kdrm_plane_check,
    .atomic_update = nv_rs_kdrm_plane_update,
};

static const struct drm_plane_funcs nv_rs_kdrm_plane_funcs = {
    .update_plane = drm_atomic_helper_update_plane,
    .disable_plane = drm_atomic_helper_disable_plane,
    .destroy = drm_plane_cleanup,
    DRM_GEM_SHADOW_PLANE_FUNCS,
};

static int nv_rs_kdrm_crtc_check(struct drm_crtc *crtc, nv_rs_kdrm_state_t *state)
{
    struct drm_crtc_state *new = drm_atomic_get_new_crtc_state(state, crtc);

    if (new->enable && !(new->plane_mask & drm_plane_mask(crtc->primary)))
        return -EINVAL;
    return 0;
}

/* Only the preferred mode: the hardware code takes no other. On the CRTC so
 * that it also covers a mode userspace supplies itself. */
static enum drm_mode_status
nv_rs_kdrm_mode_valid(struct drm_crtc *crtc, const struct drm_display_mode *mode)
{
    const struct nv_rs_kdrm *kdrm = to_kdrm(crtc->dev);
    const struct nv_rs_kepler_monitor *monitor = &kdrm->monitor;

    if (kdrm->has_preferred) {
        if (!drm_mode_match(&kdrm->preferred, mode,
                            DRM_MODE_MATCH_TIMINGS | DRM_MODE_MATCH_CLOCK))
            return MODE_BAD;
        return MODE_OK;
    }
    if (mode->hdisplay != monitor->width || mode->vdisplay != monitor->height ||
        mode->clock != (int)monitor->pixel_khz)
        return MODE_BAD;
    return MODE_OK;
}

static void nv_rs_kdrm_crtc_enable(struct drm_crtc *crtc, nv_rs_kdrm_state_t *state)
{
    struct nv_rs_kdrm *kdrm = to_kdrm(crtc->dev);
    struct nv_rs_kepler_modeset_result r = { 0 };
    int rc = nv_rs_kepler_display_enable(kdrm->gpu_id, kdrm->kind, &r);

#ifdef NV_RS_KDRM_VBLANK
    /* Also when the enable failed: events must still complete. */
    drm_crtc_vblank_atomic_enable(crtc, state);
#endif
    if (rc) {
        drm_err(&kdrm->drm, "enable failed (%d) stage=%u status=0x%x channel=0x%x/0x%x/0x%x\n",
                rc, r.stage, r.status, r.channel_method, r.channel_data, r.channel_code);
        return;
    }
#ifdef NV_RS_KDRM_VBLANK
    {
        u32 s[6];

        if (nv_rs_kdrm_beam(kdrm, s))
            drm_info(&kdrm->drm, "beam: line %u of %u, blanking lines %u..%u, pixel %u of %u\n",
                     s[0], s[2], s[4], s[3], s[1], s[5]);
    }
#endif
    drm_info(&kdrm->drm,
             "enabled %ux%u at %u kHz (sor=%u link=%u aux=%u lanes=%u bw=0x%x): DPCD 0x202..4=0x%06x scanline %u then %u, core GET=0x%x PUT=0x%x\n",
             r.width, r.height, r.pixel_khz, r.sor, r.link, r.aux_port, r.lanes,
             r.link_bw, r.lane_status, r.line_first, r.line_second, r.core_get,
             r.core_put);
}

static void nv_rs_kdrm_crtc_disable(struct drm_crtc *crtc, nv_rs_kdrm_state_t *state)
{
    struct nv_rs_kdrm *kdrm = to_kdrm(crtc->dev);
    struct nv_rs_kepler_modeset_result r = { 0 };
    int rc;

#ifdef NV_RS_KDRM_VBLANK
    /* Vblank off while the head still runs (its timestamps read the beam), and the timer
     * gone before the head is. */
    drm_crtc_vblank_atomic_disable(crtc, state);
    hrtimer_cancel(&kdrm->vblank_timer);
#endif
    rc = nv_rs_kepler_display_disable(kdrm->gpu_id, &r);
#ifdef NV_RS_KDRM_VBLANK
    /* atomic_flush is not called for a CRTC being turned off, so a commit that
     * carries an event (a framebuffer removed under a lit screen) completes here. */
    if (crtc->state->event) {
        spin_lock_irq(&crtc->dev->event_lock);
        drm_crtc_send_vblank_event(crtc, crtc->state->event);
        crtc->state->event = NULL;
        spin_unlock_irq(&crtc->dev->event_lock);
    }
#endif
#ifdef NV_RS_KDRM_VBLANK
    if (kdrm->tick_count)
        drm_info(&kdrm->drm,
                 "vblank ticks: %u, in blanking %u, missed %u, beam at tick %d..%d lines from the first active line\n",
                 kdrm->tick_count, kdrm->tick_in_blank, kdrm->tick_missed, kdrm->tick_vpos_min,
                 kdrm->tick_vpos_max);
    kdrm->tick_count = kdrm->tick_in_blank = kdrm->tick_missed = 0;
#endif
    drm_info(&kdrm->drm, "disabled (%d) stage=%u status=0x%x\n", rc, r.off_stage,
             r.off_status);
}

#ifdef NV_RS_KDRM_VBLANK
/* A commit whose copy started at the beginning of a vblank is done at that vblank: the event
 * goes out now, stamped with it, instead of waiting for the next one (which would halve the
 * commit rate). Mode sets, and commits that did not wait, arm it for the next vblank. */
static void nv_rs_kdrm_crtc_flush(struct drm_crtc *crtc, nv_rs_kdrm_state_t *state)
{
    struct drm_crtc_state *new = drm_atomic_get_new_crtc_state(state, crtc);
    struct drm_pending_vblank_event *event;

    if (to_kdrm(crtc->dev)->buffers == 2 || !copy_at_vblank || !new->active ||
        drm_atomic_crtc_needs_modeset(new)) {
        drm_crtc_vblank_atomic_flush(crtc, state);
        return;
    }
    spin_lock_irq(&crtc->dev->event_lock);
    event = new->event;
    new->event = NULL;
    if (event) {
        if (drm_crtc_vblank_get(crtc) == 0) {
            drm_crtc_send_vblank_event(crtc, event);
            drm_crtc_vblank_put(crtc);
        } else {
            drm_crtc_send_vblank_event(crtc, event);
        }
    }
    spin_unlock_irq(&crtc->dev->event_lock);
}
#endif

static const struct drm_crtc_helper_funcs nv_rs_kdrm_crtc_helpers = {
    .mode_valid = nv_rs_kdrm_mode_valid,
    .atomic_check = nv_rs_kdrm_crtc_check,
    .atomic_enable = nv_rs_kdrm_crtc_enable,
    .atomic_disable = nv_rs_kdrm_crtc_disable,
#ifdef NV_RS_KDRM_VBLANK
    .atomic_flush = nv_rs_kdrm_crtc_flush,
    .get_scanout_position = nv_rs_kdrm_get_scanout_position,
#endif
};

static const struct drm_crtc_funcs nv_rs_kdrm_crtc_funcs = {
#ifdef NV_RS_HAVE_DRM_ATOMIC_CREATE_STATE
    .atomic_create_state = drm_atomic_helper_crtc_create_state,
#else
    .reset = drm_atomic_helper_crtc_reset,
#endif
    .set_config = drm_atomic_helper_set_config,
    .page_flip = drm_atomic_helper_page_flip,
#ifdef NV_RS_KDRM_VBLANK
    /* No display interrupt: a timer aimed at the real vertical blank from the beam position,
     * and timestamps from the beam position. */
    .enable_vblank = nv_rs_kdrm_enable_vblank,
    .disable_vblank = nv_rs_kdrm_disable_vblank,
    .get_vblank_timestamp = drm_crtc_vblank_helper_get_vblank_timestamp,
#endif
    .atomic_duplicate_state = drm_atomic_helper_crtc_duplicate_state,
    .atomic_destroy_state = drm_atomic_helper_crtc_destroy_state,
};

static const struct drm_mode_config_funcs nv_rs_kdrm_mode_funcs = {
    .fb_create = drm_gem_fb_create_with_dirty,
    .atomic_check = drm_atomic_helper_check,
    .atomic_commit = drm_atomic_helper_commit,
};

/* The "rpm" order enables the CRTC before it updates the plane; the default order would copy
 * to a screen that is still dark. With vblank-aligned copies the wait for a vblank after the
 * planes (drm_atomic_helper_commit_tail_rpm) is replaced by a wait for the flip event, which
 * goes out at the vblank the copy started in. */
#ifdef NV_RS_KDRM_VBLANK
static void nv_rs_kdrm_commit_tail(nv_rs_kdrm_state_t *state)
{
    struct drm_device *dev = state->dev;

    drm_atomic_helper_commit_modeset_disables(dev, state);
    drm_atomic_helper_commit_modeset_enables(dev, state);
    drm_atomic_helper_commit_planes(dev, state, DRM_PLANE_COMMIT_ACTIVE_ONLY);
    drm_atomic_helper_fake_vblank(state);
    drm_atomic_helper_commit_hw_done(state);
    drm_atomic_helper_wait_for_flip_done(dev, state);
    drm_atomic_helper_cleanup_planes(dev, state);
}
#endif

static const struct drm_mode_config_helper_funcs nv_rs_kdrm_mode_helpers = {
#ifdef NV_RS_KDRM_VBLANK
    .atomic_commit_tail = nv_rs_kdrm_commit_tail,
#else
    .atomic_commit_tail = drm_atomic_helper_commit_tail_rpm,
#endif
};

DEFINE_DRM_GEM_FOPS(nv_rs_kdrm_fops);

#ifdef CONFIG_DEBUG_FS
/* Experiment, not a feature (plan/12-kepler_vblank_flip.md, step 0): "echo '<line> <kicks>' >
 * /sys/kernel/debug/dri/<n>/kepler_flip_probe" flips the lit screen between two buffers by
 * core-channel offset changes aimed at scanline <line>, and logs what the registers showed. The
 * screen is left black. */
static ssize_t nv_rs_kdrm_flip_probe_write(struct file *file, const char __user *ubuf,
                                           size_t len, loff_t *ppos)
{
    struct nv_rs_kdrm *kdrm = file->private_data;
    u32 line, kicks, gap = 0, crc = 0, deadline = U32_MAX, w[40];
    char buf[32];
    int rc;

    if (len == 0 || len >= sizeof(buf))
        return -EINVAL;
    if (copy_from_user(buf, ubuf, len))
        return -EFAULT;
    buf[len] = 0;
    if (sscanf(buf, "%u %u %u %u %u", &line, &kicks, &gap, &crc, &deadline) < 2)
        return -EINVAL;
    rc = nv_rs_kepler_display_flip_probe(kdrm->gpu_id, line, kicks, gap, crc, deadline, w);
    if (rc) {
        drm_err(&kdrm->drm, "flip probe failed (%d)\n", rc);
        return rc;
    }
    drm_info(&kdrm->drm,
             "flip probe: kicks=%u target=%u sweep=%u..%u before=%u..%u kick_lines=%u idle_polls=%u at_idle=%u..%u super=0x%x intr=0x%x errors=%u armed=0x%x,0x%x timeouts=%u armed_line=%u..%u armed_polls=%u armed_never=%u\n",
             w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7], w[8], w[9], w[10], w[11], w[12],
             w[13], w[14], w[15], w[16], w[17], w[18], w[19]);
    if (crc)
        drm_info(&kdrm->drm,
                 "flip probe crc: entries=%u distinct=%u top=%08x*%u %08x*%u %08x*%u %08x*%u first=%08x %08x %08x %08x %08x %08x %08x %08x\n",
                 w[20], w[21], w[22], w[23], w[24], w[25], w[26], w[27], w[28], w[29], w[30],
                 w[31], w[32], w[33], w[34], w[35], w[36], w[37]);
    return len;
}

/* "echo 1 > kepler_crc" starts a per-frame CRC capture of what the screen scans out, "echo 0" stops it
 * and logs how many distinct frames it saw (a torn frame would be a value of its own). */
static ssize_t nv_rs_kdrm_crc_write(struct file *file, const char __user *ubuf, size_t len,
                                    loff_t *ppos)
{
    struct nv_rs_kdrm *kdrm = file->private_data;
    char buf[8];
    u32 w[18];
    int rc;

    if (len == 0 || len >= sizeof(buf))
        return -EINVAL;
    if (copy_from_user(buf, ubuf, len))
        return -EFAULT;
    buf[len] = 0;
    if (buf[0] == '1') {
        rc = nv_rs_kepler_display_crc(kdrm->gpu_id, 1, NULL);
        if (rc)
            drm_err(&kdrm->drm, "crc start failed (%d)\n", rc);
        return rc ? rc : len;
    }
    rc = nv_rs_kepler_display_crc(kdrm->gpu_id, 0, w);
    if (rc) {
        drm_err(&kdrm->drm, "crc stop failed (%d)\n", rc);
        return rc;
    }
    drm_info(&kdrm->drm,
             "crc: entries=%u distinct=%u top=%08x*%u %08x*%u %08x*%u %08x*%u first=%08x %08x %08x %08x %08x %08x %08x %08x\n",
             w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7], w[8], w[9], w[10], w[11], w[12],
             w[13], w[14], w[15], w[16], w[17]);
    return len;
}

static const struct file_operations nv_rs_kdrm_crc_fops = {
    .owner = THIS_MODULE,
    .open = simple_open,
    .write = nv_rs_kdrm_crc_write,
    .llseek = noop_llseek,
};

static const struct file_operations nv_rs_kdrm_flip_probe_fops = {
    .owner = THIS_MODULE,
    .open = simple_open,
    .write = nv_rs_kdrm_flip_probe_write,
    .llseek = noop_llseek,
};

static void nv_rs_kdrm_debugfs_init(struct drm_minor *minor)
{
    debugfs_create_file("kepler_flip_probe", 0200, minor->debugfs_root, to_kdrm(minor->dev),
                        &nv_rs_kdrm_flip_probe_fops);
    debugfs_create_file("kepler_crc", 0200, minor->debugfs_root, to_kdrm(minor->dev),
                        &nv_rs_kdrm_crc_fops);
}
#endif

static const struct drm_driver nv_rs_kdrm_driver = {
    .driver_features = DRIVER_GEM | DRIVER_MODESET | DRIVER_ATOMIC,
    .fops = &nv_rs_kdrm_fops,
    /* No import of other drivers' buffers: the copy reads plain memory. */
    .dumb_create = drm_gem_shmem_dumb_create,
#ifdef NV_RS_KDRM_CONSOLE
    DRM_FBDEV_SHMEM_DRIVER_OPS,
#endif
    /* Not "nvidia...": NVIDIA userspace must not claim this device. */
    .name = "nvidia-rs-kepler",
    .desc = "nvdriver Kepler GK104 display",
#ifdef NV_RS_HAVE_DRM_DRIVER_DATE
    .date = "20261214",
#endif
    .major = 1,
    .minor = 0,
#ifdef CONFIG_DEBUG_FS
    .debugfs_init = nv_rs_kdrm_debugfs_init,
#endif
};

static int nv_rs_kdrm_objects(struct nv_rs_kdrm *kdrm)
{
    static const u32 formats[] = { DRM_FORMAT_XRGB8888 };
    struct drm_device *drm = &kdrm->drm;
    int rc;

    rc = drmm_mode_config_init(drm);
    if (rc)
        return rc;
    drm->mode_config.min_width = 0;
    drm->mode_config.min_height = 0;
    drm->mode_config.max_width = DRM_SHADOW_PLANE_MAX_WIDTH;
    drm->mode_config.max_height = DRM_SHADOW_PLANE_MAX_HEIGHT;
    drm->mode_config.preferred_depth = 24;
    drm->mode_config.funcs = &nv_rs_kdrm_mode_funcs;
    drm->mode_config.helper_private = &nv_rs_kdrm_mode_helpers;

    rc = drm_universal_plane_init(drm, &kdrm->primary, 0, &nv_rs_kdrm_plane_funcs,
                                  formats, ARRAY_SIZE(formats), NULL,
                                  DRM_PLANE_TYPE_PRIMARY, NULL);
    if (rc)
        return rc;
    drm_plane_helper_add(&kdrm->primary, &nv_rs_kdrm_plane_helpers);
    drm_plane_enable_fb_damage_clips(&kdrm->primary);

    rc = drmm_crtc_init_with_planes(drm, &kdrm->crtc, &kdrm->primary, NULL,
                                    &nv_rs_kdrm_crtc_funcs, NULL);
    if (rc)
        return rc;
    drm_crtc_helper_add(&kdrm->crtc, &nv_rs_kdrm_crtc_helpers);
#ifdef NV_RS_KDRM_VBLANK
    hrtimer_setup(&kdrm->vblank_timer, nv_rs_kdrm_vblank_tick, CLOCK_MONOTONIC,
                  HRTIMER_MODE_REL);
    atomic_set(&kdrm->vblank_on, 0);
    rc = drm_vblank_init(drm, 1);
    if (rc)
        return rc;
#endif

    rc = drmm_encoder_init(drm, &kdrm->encoder, NULL, DRM_MODE_ENCODER_TMDS, NULL);
    if (rc)
        return rc;
    kdrm->encoder.possible_crtcs = drm_crtc_mask(&kdrm->crtc);

    rc = drmm_connector_init(drm, &kdrm->connector, &nv_rs_kdrm_connector_funcs,
                             kdrm->kind == NV_RS_KEPLER_OUTPUT_DVI ?
                                 DRM_MODE_CONNECTOR_DVID : DRM_MODE_CONNECTOR_DisplayPort,
                             NULL);
    if (rc)
        return rc;
    drm_connector_helper_add(&kdrm->connector, &nv_rs_kdrm_connector_helpers);
    rc = drm_connector_attach_encoder(&kdrm->connector, &kdrm->encoder);
    if (rc)
        return rc;

    drm_mode_config_reset(drm);
    return 0;
}

static int nv_rs_kdrm_probe(struct auxiliary_device *adev,
                            const struct auxiliary_device_id *id)
{
    struct nv_rs_kepler_aux *aux = container_of(adev, struct nv_rs_kepler_aux, adev);
    struct nv_rs_kdrm *kdrm;
    int rc;

    kdrm = devm_drm_dev_alloc(&adev->dev, &nv_rs_kdrm_driver, struct nv_rs_kdrm, drm);
    if (IS_ERR(kdrm))
        return PTR_ERR(kdrm);
    if (output > NV_RS_KEPLER_OUTPUT_DVI)
        return -EINVAL;
    kdrm->gpu_id = aux->gpu_id;
    kdrm->kind = output;
    kdrm->fast = -1;
    rc = nv_rs_kdrm_objects(kdrm);
    if (rc)
        return rc;
    /* Hand off simpledrm/efifb/vesafb only after KMS object setup succeeds and before
     * drm_dev_register so a failed setup leaves the firmware framebuffer intact. */
    if (adev->dev.parent && dev_is_pci(adev->dev.parent)) {
        struct pci_dev *pdev = to_pci_dev(adev->dev.parent);
#ifdef NV_RS_HAVE_LINUX_APERTURE_H
        rc = aperture_remove_conflicting_pci_devices(pdev, nv_rs_kdrm_driver.name);
        if (rc)
            return rc;
#elif defined(NV_RS_HAVE_DRM_APERTURE_H)
        rc = drm_aperture_remove_conflicting_pci_framebuffers(pdev, &nv_rs_kdrm_driver);
        if (rc)
            return rc;
#endif
    }
    drm_info(&kdrm->drm, "driving the %s output\n",
             kdrm->kind == NV_RS_KEPLER_OUTPUT_DVI ? "DVI" : "DisplayPort");
    auxiliary_set_drvdata(adev, kdrm);
    /*
     * No display interrupt is wired up, so a monitor coming or going is found by polling
     * detect. The core then sends the hotplug event; the console client turns the output
     * off for a missing monitor and lights it, retraining the link, when one returns.
     */
    kdrm->connector.polled = DRM_CONNECTOR_POLL_CONNECT | DRM_CONNECTOR_POLL_DISCONNECT;
#ifdef NV_RS_HAVE_DRMM_POLL_INIT
    drmm_kms_helper_poll_init(&kdrm->drm);
#else
    drm_kms_helper_poll_init(&kdrm->drm);
#endif
    rc = drm_dev_register(&kdrm->drm, 0);
    if (rc) {
#ifndef NV_RS_HAVE_DRMM_POLL_INIT
        drm_kms_helper_poll_fini(&kdrm->drm);
#endif
        return rc;
    }
#ifdef NV_RS_KDRM_CONSOLE
    /* Lights the monitor at once; unplugging the device removes it again. */
    if (console)
        drm_client_setup(&kdrm->drm, NULL);
#endif
    return 0;
}

static void nv_rs_kdrm_remove(struct auxiliary_device *adev)
{
    struct nv_rs_kdrm *kdrm = auxiliary_get_drvdata(adev);

    /* No poll may reach the hardware once the device is going away. */
    drm_kms_helper_poll_disable(&kdrm->drm);
#ifndef NV_RS_HAVE_DRMM_POLL_INIT
    drm_kms_helper_poll_fini(&kdrm->drm);
#endif
    drm_dev_unplug(&kdrm->drm);
    /* The hardware is still there: nvidia_rs.ko withdraws the device first. */
    drm_atomic_helper_shutdown(&kdrm->drm);
}

static void nv_rs_kdrm_shutdown(struct auxiliary_device *adev)
{
    struct nv_rs_kdrm *kdrm = auxiliary_get_drvdata(adev);

    if (kdrm)
        drm_atomic_helper_shutdown(&kdrm->drm);
}

/* System sleep: the aux device is a child of the GPU's PCI device, so it suspends first
 * (while the card still answers) and resumes last. The helpers stop polling and the console
 * client, save the atomic state and turn the screen off; resume replays that state, which is
 * a fresh enable with link training and a redraw. */
static int nv_rs_kdrm_pm_suspend(struct device *dev)
{
    struct nv_rs_kdrm *kdrm = dev_get_drvdata(dev);

    return kdrm ? drm_mode_config_helper_suspend(&kdrm->drm) : 0;
}

static int nv_rs_kdrm_pm_resume(struct device *dev)
{
    struct nv_rs_kdrm *kdrm = dev_get_drvdata(dev);

    return kdrm ? drm_mode_config_helper_resume(&kdrm->drm) : 0;
}

static DEFINE_SIMPLE_DEV_PM_OPS(nv_rs_kdrm_pm_ops, nv_rs_kdrm_pm_suspend, nv_rs_kdrm_pm_resume);

static const struct auxiliary_device_id nv_rs_kdrm_ids[] = {
    { .name = "nvidia_rs." NV_RS_KEPLER_AUX_NAME },
    {}
};
MODULE_DEVICE_TABLE(auxiliary, nv_rs_kdrm_ids);

static struct auxiliary_driver nv_rs_kdrm_aux_driver = {
    .probe = nv_rs_kdrm_probe,
    .remove = nv_rs_kdrm_remove,
    .shutdown = nv_rs_kdrm_shutdown,
    .driver.pm = pm_sleep_ptr(&nv_rs_kdrm_pm_ops),
    .id_table = nv_rs_kdrm_ids,
};
module_auxiliary_driver(nv_rs_kdrm_aux_driver);

MODULE_DESCRIPTION("nvdriver DRM device for the Kepler GK104 display");
MODULE_LICENSE("Dual MIT/GPL");
