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
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef int spinlock_t;
struct delayed_work { int dummy; };
#define NV_RS_KMS_EDID_MAX_BYTES 256
#define NV_RS_KMS_HEAD_FEAT_VRR (1U << 1)
#define NV_RS_KMS_DP_MSA_FALSE   0U
#define NV_RS_KMS_DP_MSA_TRUE    1U
#define NV_RS_KMS_DP_MSA_UNKNOWN 2U
#define GFP_KERNEL 0
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define spin_lock_irqsave(l, f) do { (void)(l); (f) = 0; } while (0)
#define spin_unlock_irqrestore(l, f) do { (void)(l); (void)(f); } while (0)
static void *nv_rs_fence_wq = (void *)1;
static int vrr_reconcile_scheduled;
static int mod_delayed_work(void *wq, struct delayed_work *dw, unsigned long delay)
{
    (void)wq;
    (void)dw;
    (void)delay;
    vrr_reconcile_scheduled++;
    return 1;
}
struct nv_rs_drm_device {
    void *kms_dev;
    u32 num_heads;
    bool removing;
    u32 vrr_reconcile_retries;
    struct delayed_work vrr_reconcile_work;
};
struct drm_connector { struct nv_rs_drm_device *dev; int blob; int vrr_prop; };
struct drm_encoder { u32 possible_crtcs; };
struct nv_rs_drm_connector {
    struct drm_connector base;
    struct drm_encoder encoder;
    struct { u32 dpy_id; u32 type; u32 possible_heads; u8 dp_msa_timing_par_ignored; } info;
    spinlock_t vrr_lock;
    bool vrr_prop_attached;
    bool vrr_capable;
    u16 vrr_min_hz;
    u16 vrr_max_hz;
    bool dp_msa_last_read_unknown;
    bool edid_identity_valid;
    u8 edid_identity[10];
    bool edid_has_audio;
};
#define to_nv_conn(c) ((struct nv_rs_drm_connector *)(c))
#define to_nv_drm_dev(d) (d)

static int marker = 42, mode_count = 3, read_error, alloc_fails, preferred_fallback, mock_vrr = 1;
static u8 edid_serial_marker = 1;
static bool corrupt_edid_checksum = false;
static bool corrupt_edid_header = false;
static u8 last_dp_msa_arg = 0xffU;
static bool require_dp_msa_arg = false;
static u32 mock_head_feats = NV_RS_KMS_HEAD_FEAT_VRR;
enum {
    EDID_BLOCK_BYTES = 128,
    EDID_EXTENSION_COUNT = 0x7e,
    CTA_TAG = 0x02,
    CTA_FLAGS = EDID_BLOCK_BYTES + 3,
    CTA_BASIC_AUDIO = 1 << 6,
};
static bool audio_edid = true;
static u8 edid_unit_serial = 0x01;
static u32 length = 2 * EDID_BLOCK_BYTES;
#define kzalloc(n, flags) (alloc_fails ? NULL : calloc(1, (n)))
#define kfree free
static u8 nv_rs_drm_parse_edid_vrr(u32 conn_type, const u8 *edid, u32 edid_len,
                                   u8 dp_msa_timing_par_ignored,
                                   u16 *out_min, u16 *out_max)
{
    (void)conn_type;
    (void)edid;
    last_dp_msa_arg = dp_msa_timing_par_ignored;
    if (edid_len >= 128 && mock_vrr && (!require_dp_msa_arg || dp_msa_timing_par_ignored == 1U)) {
        if (out_min) *out_min = 48;
        if (out_max) *out_max = 144;
        return 1;
    }
    if (out_min) *out_min = 0;
    if (out_max) *out_max = 0;
    return 0;
}
#define drm_connector_set_vrr_capable_property(c, cap) ((c)->vrr_prop = (cap) ? 1 : 0)
static int get_edid(void *dev, u32 id, u8 *buf, u32 capacity, u32 *len)
{
    static const u8 hdr[8] = { 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00 };
    u32 i, sum = 0;

    (void)dev;
    (void)id;
    *len = length;
    if (capacity >= EDID_BLOCK_BYTES) {
        if (!corrupt_edid_header)
            memcpy(buf, hdr, sizeof(hdr));
        buf[8] = edid_serial_marker;
        buf[12] = edid_unit_serial;
        buf[18] = (u8)marker;
        buf[EDID_EXTENSION_COUNT] = 1;
        for (i = 0; i < EDID_BLOCK_BYTES - 1; i++)
            sum += buf[i];
        buf[EDID_BLOCK_BYTES - 1] = (u8)((0x100U - (sum & 0xffU)) & 0xffU);
        if (corrupt_edid_checksum)
            buf[EDID_BLOCK_BYTES - 1] ^= 0x01U;
    }
    if (capacity >= 2 * EDID_BLOCK_BYTES) {
        buf[EDID_BLOCK_BYTES] = CTA_TAG;
        buf[CTA_FLAGS] = audio_edid ? CTA_BASIC_AUDIO : 0;
    }
    return read_error;
}
static u32 get_head_features(void *dev, u32 head)
{
    (void)dev;
    (void)head;
    return mock_head_feats;
}
static struct {
    int (*get_edid)(void *, u32, u8 *, u32, u32 *);
    u32 (*get_head_features)(void *, u32);
} nv_kms = { get_edid, get_head_features };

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
#define drm_edid_connector_update(c, e) ((c)->blob = (e) ? ((const struct drm_edid *)(e))->bytes[18] : 0)
#define drm_edid_connector_add_modes(c) mode_count
#define drm_edid_free(e) ((void)(e))
#else
#define drm_connector_update_edid_property(c, e) ((c)->blob = (e) ? ((const struct edid *)(e))->bytes[18] : 0)
#define drm_add_edid_modes(c, e) mode_count
#endif
#define drm_add_modes_noedid(c, w, h) ((w) == 1920 && (h) == 1080 ? 2 : 0)
#define drm_set_preferred_mode(c, w, h) (preferred_fallback = (w) == 1920 && (h) == 1080)
"""

CASES = r"""
static void check(struct drm_connector *c, int modes, int blob, int fallback, int vrr, bool has_audio)
{
    preferred_fallback = 0;
    assert(nv_rs_conn_get_modes(c) == modes);
    assert(c->blob == blob);
    assert(preferred_fallback == fallback);
    assert(c->vrr_prop == vrr);
    assert(to_nv_conn(c)->edid_has_audio == has_audio);
}

int main(void)
{
    struct nv_rs_drm_device dev = { .kms_dev = (void *)1, .num_heads = 1 };
    struct nv_rs_drm_connector out = {
        .base.dev = &dev,
        .info.possible_heads = 1U,
        .encoder.possible_crtcs = 1U,
        .vrr_prop_attached = true,
    };
    struct drm_connector *c = &out.base;

    check(c, 3, 42, 0, 1, true);
    assert(vrr_reconcile_scheduled == 0);
    audio_edid = false;
    marker = 43;
    check(c, 3, 43, 0, 1, false);
    audio_edid = true;
    check(c, 3, 43, 0, 1, true);
    read_error = -EIO;
    check(c, 2, 0, 1, 0, false);
    assert(vrr_reconcile_scheduled == 1);
    read_error = 0;
    length = EDID_BLOCK_BYTES; /* The advertised CTA extension is outside the reported length. */
    check(c, 3, 43, 0, 1, false);
    length = 64;
    check(c, 2, 0, 1, 0, false);
    length = 2 * EDID_BLOCK_BYTES;
    mode_count = 0; /* A real EDID may have no usable modes. */
    check(c, 2, 43, 1, 1, true);
    alloc_fails = 1;
    check(c, 2, 0, 1, 0, false);
    alloc_fails = 0;
    mode_count = 3;
    mock_vrr = 0;
    check(c, 3, 43, 0, 0, true);
    mock_vrr = 1;
    mock_head_feats = 0; /* Backend without HW VRR never advertises vrr_capable=1. */
    check(c, 3, 43, 0, 0, true);
    mock_head_feats = NV_RS_KMS_HEAD_FEAT_VRR;
    check(c, 3, 43, 0, 1, true);

    /* DP VRR capability gating with tri-state DPCD MSA_TIMING_PAR_IGNORED:
     * 1) UNKNOWN (2) with no prior confirmed value leaves VRR unadvertised (passes 0).
     * 2) Confirmed TRUE (1) with transient unknown flag & SAME EDID identity preserves VRR.
     * 3) Confirmed TRUE (1) with transient unknown flag & CHANGED EDID identity (sink swap)
     *    resets dp_msa_timing_par_ignored to UNKNOWN and drops VRR! */
    require_dp_msa_arg = true;
    out.info.dp_msa_timing_par_ignored = NV_RS_KMS_DP_MSA_UNKNOWN;
    out.dp_msa_last_read_unknown = true;
    check(c, 3, 43, 0, 0, true);
    assert(last_dp_msa_arg == 0U);

    out.info.dp_msa_timing_par_ignored = NV_RS_KMS_DP_MSA_TRUE;
    out.dp_msa_last_read_unknown = false;
    edid_serial_marker = 10;
    check(c, 3, 43, 0, 1, true);
    assert(last_dp_msa_arg == 1U);

    /* Transient read failure on same sink (same EDID identity) keeps VRR advertised. */
    out.dp_msa_last_read_unknown = true;
    check(c, 3, 43, 0, 1, true);
    assert(last_dp_msa_arg == 1U && out.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_TRUE);

    /* Silent sink swap (EDID identity bytes 8..17 changed) while DPCD read is unknown clears VRR. */
    edid_serial_marker = 20;
    check(c, 3, 43, 0, 0, true);
    assert(last_dp_msa_arg == 0U && out.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_UNKNOWN);

    /* PRRT_kwDOV-kH5s7E8oEz: Sink A (confirmed MSA=1) -> transient missing EDID -> Sink B with
     * UNKNOWN AUX must preserve Sink A's cached EDID identity across the failed EDID probe so
     * Sink B trips the identity mismatch check and does NOT inherit Sink A's MSA support. */
    out.info.dp_msa_timing_par_ignored = NV_RS_KMS_DP_MSA_TRUE;
    out.dp_msa_last_read_unknown = false;
    edid_serial_marker = 30;
    check(c, 3, 43, 0, 1, true);
    assert(last_dp_msa_arg == 1U && out.edid_identity_valid);

    read_error = -EIO;
    check(c, 2, 0, 1, 0, false);
    assert(out.edid_identity_valid);
    read_error = 0;

    /* Same Sink A recovers with UNKNOWN AUX -> still keeps confirmed MSA=1. */
    out.dp_msa_last_read_unknown = true;
    check(c, 3, 43, 0, 1, true);
    assert(last_dp_msa_arg == 1U && out.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_TRUE);

    /* Another transient EDID miss followed by Sink B (new EDID serial) + UNKNOWN AUX -> drops VRR! */
    read_error = -EIO;
    check(c, 2, 0, 1, 0, false);
    read_error = 0;
    out.dp_msa_last_read_unknown = true;
    edid_serial_marker = 40;
    check(c, 3, 43, 0, 0, true);
    assert(last_dp_msa_arg == 0U && out.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_UNKNOWN);
    /* PRRT_kwDOV-kH5s7GW0u3: A corrupt EDID base block (bad checksum or bad/zero header)
     * must NOT overwrite stored edid_identity or falsely trigger the sink-swap MSA reset,
     * while a subsequent valid EDID from the same sink keeps confirmed MSA=1 and a valid
     * EDID from a different sink still trips the sink-swap reset. */
    out.info.dp_msa_timing_par_ignored = NV_RS_KMS_DP_MSA_TRUE;
    out.dp_msa_last_read_unknown = false;
    edid_serial_marker = 60;
    check(c, 3, 43, 0, 1, true);
    assert(out.edid_identity_valid && out.edid_identity[0] == 60);

    /* Corrupt checksum with different identity byte while DPCD is known: must NOT replace identity! */
    corrupt_edid_checksum = true;
    edid_serial_marker = 99;
    check(c, 3, 43, 0, 0, true);
    assert(out.edid_identity_valid && out.edid_identity[0] == 60);
    assert(out.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_TRUE);

    /* Corrupt checksum while DPCD is UNKNOWN: must NOT reset dp_msa_timing_par_ignored or clobber identity! */
    out.dp_msa_last_read_unknown = true;
    check(c, 3, 43, 0, 0, true);
    assert(out.edid_identity_valid && out.edid_identity[0] == 60);
    assert(out.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_TRUE);
    corrupt_edid_checksum = false;

    /* Bad/zero EDID header (even with valid mod-256 sum) also must NOT clobber identity or reset MSA! */
    corrupt_edid_header = true;
    edid_serial_marker = 88;
    check(c, 3, 43, 0, 0, true);
    assert(out.edid_identity_valid && out.edid_identity[0] == 60);
    assert(out.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_TRUE);
    corrupt_edid_header = false;

    /* Next intact EDID from the SAME sink (serial 60) with UNKNOWN AUX preserves confirmed MSA=1 & VRR! */
    edid_serial_marker = 60;
    check(c, 3, 43, 0, 1, true);
    assert(last_dp_msa_arg == 1U && out.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_TRUE);

    /* Valid EDID from a replacement unit of the SAME model (bytes 8..11 unchanged, only
     * serial bytes 12..15 changed) with UNKNOWN AUX must ALSO trip the sink-swap reset! */
    edid_unit_serial = 0x02;
    check(c, 3, 43, 0, 0, true);
    assert(last_dp_msa_arg == 0U && out.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_UNKNOWN);
    assert(out.edid_identity_valid && out.edid_identity[0] == 60 && out.edid_identity[4] == 0x02);

    /* Restore confirmed MSA on this unit, then verify Sink B (byte 8 changed) still resets too. */
    out.info.dp_msa_timing_par_ignored = NV_RS_KMS_DP_MSA_TRUE;
    edid_serial_marker = 70;
    check(c, 3, 43, 0, 0, true);
    assert(last_dp_msa_arg == 0U && out.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_UNKNOWN);
    assert(out.edid_identity_valid && out.edid_identity[0] == 70);

    /* Prime a VRR-capable probe before clearing dev.kms_dev so the no-KMS fallback
     * proves it actively clears vrr_prop rather than inheriting 0 from the prior swap. */
    out.info.dp_msa_timing_par_ignored = NV_RS_KMS_DP_MSA_TRUE;
    out.dp_msa_last_read_unknown = false;
    edid_serial_marker = 50;
    check(c, 3, 43, 0, 1, true);
    assert(c->vrr_prop == 1);
    require_dp_msa_arg = false;

    dev.kms_dev = NULL;
    check(c, 2, 0, 1, 0, false);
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
