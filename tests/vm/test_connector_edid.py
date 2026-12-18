"""Exercise the DRM connector's EDID reprobe callback with both kernel helper APIs."""

from pathlib import Path
import subprocess
import tempfile
import unittest


DRM_SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-drm/nvidia_rs_drm.c"
MOCK = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
#define NV_RS_KMS_EDID_MAX_BYTES 256
#define GFP_KERNEL 0
struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD(n) struct list_head n = { &(n), &(n) }
static inline void list_add_tail(struct list_head *e, struct list_head *h)
{
    e->prev = h->prev;
    e->next = h;
    h->prev->next = e;
    h->prev = e;
}
static inline void list_del(struct list_head *e)
{
    e->prev->next = e->next;
    e->next->prev = e->prev;
}
static inline void list_splice(const struct list_head *l, struct list_head *h)
{
    if (l->next != l) {
        l->next->prev = h;
        l->prev->next = h->next;
        h->next->prev = l->prev;
        h->next = l->next;
    }
}
static inline void list_splice_init(struct list_head *l, struct list_head *h)
{
    list_splice(l, h);
    l->next = l->prev = l;
}
#define list_entry(p, T, m) ((T *)((char *)(p) - offsetof(T, m)))
#define list_for_each_entry_safe(pos, n, h, m) \
    for (pos = list_entry((h)->next, __typeof__(*pos), m), \
         n = list_entry(pos->m.next, __typeof__(*pos), m); \
         &pos->m != (h); pos = n, n = list_entry(n->m.next, __typeof__(*n), m))

struct nv_rs_drm_device { void *kms_dev; };
/* eld stands for the first ELD byte: the EDID marker when the EDID has audio, else 0. */
struct drm_connector {
    struct nv_rs_drm_device *dev;
    int blob, eld;
    struct list_head probed_modes;
};
struct nv_rs_drm_connector {
    struct drm_connector base;
    struct { u32 dpy_id; } info;
    bool edid_has_audio;
};
#define to_nv_conn(c) ((struct nv_rs_drm_connector *)(c))
#define to_nv_drm_dev(d) (d)

static int marker = 42, mode_count = 3, read_error, alloc_fails, preferred_fallback;
enum {
    EDID_BLOCK_BYTES = 128,
    EDID_EXTENSION_COUNT = 0x7e,
    CTA_TAG = 0x02,
    CTA_FLAGS = EDID_BLOCK_BYTES + 3,
    CTA_BASIC_AUDIO = 1 << 6,
};
static bool audio_edid = true;
static u32 length = 2 * EDID_BLOCK_BYTES;
static u8 block0_sum; /* The base block's byte sum as read: a fixed-up count keeps it. */
#define kzalloc(n, flags) (alloc_fails ? NULL : calloc(1, (n)))
#define kfree free
static int get_edid(void *dev, u32 id, u8 *buf, u32 capacity, u32 *len)
{
    *len = length;
    buf[0] = marker;
    buf[EDID_EXTENSION_COUNT] = 1;
    buf[EDID_BLOCK_BYTES] = CTA_TAG;
    buf[CTA_FLAGS] = audio_edid ? CTA_BASIC_AUDIO : 0;
    block0_sum = 0;
    for (u32 i = 0; i < EDID_BLOCK_BYTES; i++)
        block0_sum += buf[i];
    return read_error;
}
struct nv_rs_kms_mode_timings {
    u32 pixel_clock_khz, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags;
};
static bool fixed_mode; /* A Pascal GOP DP output: only the GOP's own mode. */
static int get_fixed_mode(void *dev, u32 id, struct nv_rs_kms_mode_timings *t)
{
    if (!fixed_mode)
        return -ENOENT;
    *t = (struct nv_rs_kms_mode_timings){ .pixel_clock_khz = 533250, .hdisplay = 3840,
                                          .vdisplay = 2160 };
    return 0;
}
static struct {
    int (*get_edid)(void *, u32, u8 *, u32, u32 *);
    int (*get_fixed_mode)(void *, u32, struct nv_rs_kms_mode_timings *);
} nv_kms = { get_edid, get_fixed_mode };

struct drm_display_mode {
    u32 clock, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags, type;
    struct list_head head;
};
#define DRM_MODE_TYPE_DRIVER 1
#define DRM_MODE_TYPE_PREFERRED 2
enum { EDID_HDISPLAY = 1920, KEPT_HDISPLAY = 1280, FIXED_HDISPLAY = 3840 };
static int probed_fixed, listed_edid, listed_kept;
#define drm_mode_create(d) ((struct drm_display_mode *)calloc(1, sizeof(struct drm_display_mode)))
#define drm_mode_set_name(m) ((void)(m))
#define drm_mode_probed_add(c, m) list_add_tail(&(m)->head, &(c)->probed_modes)
#define drm_mode_destroy(d, m) free(m)
static void probe_mode(struct drm_connector *c, u32 hdisplay)
{
    struct drm_display_mode *mode = drm_mode_create(c->dev);

    mode->hdisplay = hdisplay;
    drm_mode_probed_add(c, mode);
}
/* The EDID mode helpers probe mode_count modes; the legacy one also fills the ELD. */
static int add_edid_modes(struct drm_connector *c, int eld)
{
    for (int i = 0; i < mode_count; i++)
        probe_mode(c, EDID_HDISPLAY);
    if (eld >= 0)
        c->eld = eld;
    return mode_count;
}

struct edid { u8 bytes[EDID_BLOCK_BYTES]; };
static bool drm_detect_monitor_audio(const struct edid *edid)
{
    const u8 *bytes = (const u8 *)edid;
    return bytes[EDID_EXTENSION_COUNT] > 0 && bytes[EDID_BLOCK_BYTES] == CTA_TAG &&
           (bytes[CTA_FLAGS] & CTA_BASIC_AUDIO) != 0;
}

#ifdef NV_RS_HAVE_DRM_EDID_READ_CUSTOM
struct drm_edid { u8 bytes[EDID_BLOCK_BYTES]; };
static const struct drm_edid *drm_edid_read_custom(struct drm_connector *c,
        int (*read_block)(void *, u8 *, unsigned int, size_t), void *ctx)
{
    static struct drm_edid edid;
    return read_block(ctx, edid.bytes, 0, sizeof(edid.bytes)) ? NULL : &edid;
}
/* drm_edid_connector_update() fills the ELD; drm_edid_connector_add_modes() only adds modes. */
#define drm_edid_connector_update(c, e) \
    ((c)->blob = (e) ? ((const struct drm_edid *)(e))->bytes[0] : 0, \
     (c)->eld = (e) && audio_edid ? (c)->blob : 0)
#define drm_edid_connector_add_modes(c) add_edid_modes(c, -1)
#define drm_edid_free(e) ((void)(e))
#else
/* The legacy helpers read (1 + extension count) blocks: never more than were read. */
static const struct edid *whole_edid(const void *e)
{
    const u8 *bytes = e;
    u8 sum = 0;
    u32 i;

    if (!e)
        return NULL;
    assert((1U + bytes[EDID_EXTENSION_COUNT]) * EDID_BLOCK_BYTES <= length);
    for (i = 0; i < EDID_BLOCK_BYTES; i++)
        sum += bytes[i];
    assert(sum == block0_sum);
    return e;
}
#define drm_connector_update_edid_property(c, e) \
    ((c)->blob = whole_edid(e) ? ((const struct edid *)(e))->bytes[0] : 0)
/* drm_add_edid_modes() is the only legacy helper that fills the ELD. */
#define drm_add_edid_modes(c, e) \
    (whole_edid(e) ? add_edid_modes(c, audio_edid ? ((const struct edid *)(e))->bytes[0] : 0) : 0)
#endif
#define drm_add_modes_noedid(c, w, h) ((w) == 1920 && (h) == 1080 ? 2 : 0)
#define drm_set_preferred_mode(c, w, h) (preferred_fallback = (w) == 1920 && (h) == 1080)
"""

CASES = r"""
static void check(struct drm_connector *c, int modes, int blob, int fallback, bool has_audio)
{
    struct drm_display_mode *mode, *tmp;

    preferred_fallback = 0;
    assert(nv_rs_conn_get_modes(c) == modes);
    assert(c->blob == blob);
    assert(preferred_fallback == fallback);
    assert(to_nv_conn(c)->edid_has_audio == has_audio);
    if (has_audio)
        assert(c->eld == blob);
    listed_edid = listed_kept = 0;
    list_for_each_entry_safe(mode, tmp, &c->probed_modes, head) {
        probed_fixed += mode->hdisplay == FIXED_HDISPLAY;
        listed_edid += mode->hdisplay == EDID_HDISPLAY;
        listed_kept += mode->hdisplay == KEPT_HDISPLAY;
        list_del(&mode->head);
        free(mode);
    }
}

int main(void)
{
    struct nv_rs_drm_device dev = { .kms_dev = (void *)1 };
    struct nv_rs_drm_connector out = { .base.dev = &dev };
    struct drm_connector *c = &out.base;

    c->probed_modes = (struct list_head){ &c->probed_modes, &c->probed_modes };
    check(c, 3, 42, 0, true);
    assert(listed_edid == 3);
    audio_edid = false;
    marker = 43;
    check(c, 3, 43, 0, false);
    audio_edid = true;
    check(c, 3, 43, 0, true);
    read_error = -EIO;
    check(c, 2, 0, 1, false);
    read_error = 0;
    length = EDID_BLOCK_BYTES; /* The advertised CTA extension is outside the reported length. */
    check(c, 3, 43, 0, false);
    length = 64;
    check(c, 2, 0, 1, false);
    length = 2 * EDID_BLOCK_BYTES;
    mode_count = 0; /* A real EDID may have no usable modes. */
    check(c, 2, 43, 1, true);
    alloc_fails = 1;
    check(c, 2, 0, 1, false);
    alloc_fails = 0;
    mode_count = 3;
    check(c, 3, 43, 0, true);
    /* Fixed mode: only that mode is listed, but the EDID still updates the connector,
     * its ELD included, and a mode probed before get_modes is kept. */
    fixed_mode = true;
    marker = 44;
    probe_mode(c, KEPT_HDISPLAY);
    check(c, 1, 44, 0, true);
    assert(probed_fixed == 1 && listed_edid == 0 && listed_kept == 1);
    read_error = -EIO;
    check(c, 1, 0, 0, false);
    read_error = 0;
    fixed_mode = false;
    dev.kms_dev = NULL;
    check(c, 2, 0, 1, false);
    return 0;
}
"""


class ConnectorEdidTest(unittest.TestCase):
    def test_reprobe(self):
        source = DRM_SOURCE.read_text()
        start = source.index("#ifdef NV_RS_HAVE_DRM_EDID_READ_CUSTOM\nstruct nv_rs_edid_ctx")
        end = source.index("\n}\n", source.index("static int nv_rs_conn_get_modes(", start)) + 3
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "probe"
            for flags in ([], ["-DNV_RS_HAVE_DRM_EDID_READ_CUSTOM"]):
                with self.subTest(flags=flags):
                    subprocess.run(["cc", "-std=c11", "-Wall", "-Werror", *flags,
                                    "-x", "c", "-", "-o", str(probe)],
                                   input=MOCK + source[start:end] + CASES, text=True, check=True)
                    subprocess.run([probe], cwd=tmp, check=True)


if __name__ == "__main__":
    unittest.main()
