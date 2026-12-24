#!/usr/bin/env python3
"""Host tests for HDMI Forum SCDS (HF-VSDB / HF-SCDB) parsing, NV0073
SET_HDMI_SINK_CAPS (0x00730293) emission, and scrambling/FRL-aware HDMI mode
validation (#1867)."""
from __future__ import annotations

from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
MODESET_DIR = ROOT / "kernel-open/nvidia-modeset"
MODESET_SOURCE = MODESET_DIR / "nvidia_rs_modeset.c"


def extract_function(source: str, signature: str) -> str:
    pos = 0
    while True:
        start = source.index(signature, pos)
        semi = source.find(";", start)
        brace = source.find("{", start)
        if brace != -1 and (semi == -1 or brace < semi):
            break
        pos = start + len(signature)
    depth = 0
    in_body = False
    for idx in range(start, len(source)):
        ch = source[idx]
        if ch == "{":
            depth += 1
            in_body = True
        elif ch == "}":
            depth -= 1
            if in_body and depth == 0:
                return source[start : idx + 1]
    raise RuntimeError(f"unterminated function: {signature}")


HARNESS_HEADER = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;

#include "dp_sink_caps.h"
#include "hdmi_sink_caps.h"

#define GFP_KERNEL 0
#define U32_MAX 0xffffffffU
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define is_power_of_2(x) ((x) != 0U && (((x) & ((x) - 1U)) == 0U))
#define __ffs(x) ((u32)__builtin_ctz(x))
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))
static bool mock_alloc_fail;
static void *mock_kzalloc(size_t sz) { return mock_alloc_fail ? NULL : calloc(1, sz); }
#define kzalloc(sz, gfp) mock_kzalloc((sz))
#define kfree(p) free(p)
static inline u64 div_u64(u64 n, u32 d) { return n / d; }

#define NV_KMS_H_DISP_COMMON 0x00080003U
#define NV_RS_KMS_EDID_MAX_BYTES 2048U
#define NV_RS_KMS_CONN_DP   1U
#define NV_RS_KMS_CONN_HDMI 2U
#define NV_RS_KMS_CONN_EDP  3U
#define NV0073_CMD_SPECIFIC_GET_EDID_V2     0x00730245U
#define NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE 0x00730273U
#define NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG 0x0073029aU
#define NV0073_DP_GET_CAPS_SIZE_620 64U
#define NV_DPCD14_DSC_CAPS_LEN 16U
#define NVDISP_SOR_PROTO_DP_A 0x8U
#define NVDISP_SOR_PROTO_DP_B 0x9U

struct mutex { bool held; };
static void mutex_lock(struct mutex *m) { assert(!m->held); m->held = true; }
static void mutex_unlock(struct mutex *m) { assert(m->held); m->held = false; }
#define lockdep_assert_held(m) assert((m)->held)
static struct mutex nv_rs_dp_sink_lock;

struct nv0073_specific_get_edid_v2_params {
    u32 sub_device_instance;
    u32 display_id;
    u32 buffer_size;
    u32 flags;
    u8  edid_buffer[NV_RS_KMS_EDID_MAX_BYTES];
};
struct nv_rs_kms_mode_timings {
    u32 pixel_clock_khz, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags;
};
struct nv_rs_dp_dsc_mode {
    u64 pclk_hz;
    u32 core_class, hactive, htotal, vactive, bpc;
    u8 sink_fec_cap, sink_max_link_bw, sink_max_lanes;
};
struct nv_rs_dp_dsc_plan {
    u32 dsc_enabled, link_bw, lane_count;
};
struct nv_rs_kms_device {
    u32 h_client;
    u32 hdmi_dpy_mask;
    bool rm_disp_ready, has_physical_connectors, dp_manual_enabled, dp_uhbr_capable;
    struct { bool is_gsp_rm; u32 core_channel_class, max_sors; } caps;
    struct nv_rs_kms_dp_sink dp_sink[32];
    struct nv_rs_kms_hdmi_sink hdmi_sink[32];
    u32 dp_sink_gen[32];
    u32 hdmi_sink_gen[32];
    struct mutex conn_probe_lock, dp_aux_lock[32];
};

static u32 fail_logs;
static inline u32 kms_fail_stub(u32 st) { fail_logs++; return st; }
#define kms_fail(st, fmt, ...) kms_fail_stub((u32)(st))

struct rm_call_rec {
    u32 cmd;
    u32 dpy_id;
    u32 arg;
    u32 size;
};
static struct rm_call_rec rm_log[32];
static u32 rm_log_n;
static u8 mock_edid[512];
static u32 mock_edid_len;
static u32 mock_edid_rc;
static u32 mock_caps_rc;
static u32 mock_enable_rc;
static u32 mock_frl_rc;
static struct nv_rs_kms_device *mock_bump_dev_on_enable;
static u32 mock_bump_dpy_on_enable;
static u32 kms_dp_sink_begin_obs(struct nv_rs_kms_device *dev, u32 dpy_id);

static u32 kms_rm_control(u32 client, u32 object, u32 cmd, void *params, u32 size)
{
    u8 *p = (u8 *)params;
    assert(client != 0U && object == NV_KMS_H_DISP_COMMON);
    if (cmd == NV0073_CMD_SPECIFIC_GET_EDID_V2) {
        struct nv0073_specific_get_edid_v2_params *e = params;
        assert(size == sizeof(*e));
        if (mock_edid_rc != 0U)
            return mock_edid_rc;
        assert(mock_edid_len <= e->buffer_size);
        memcpy(e->edid_buffer, mock_edid, mock_edid_len);
        e->buffer_size = mock_edid_len;
        return 0U;
    }
    assert(rm_log_n < ARRAY_SIZE(rm_log));
    rm_log[rm_log_n].cmd = cmd;
    memcpy(&rm_log[rm_log_n].dpy_id, p + 4, 4);
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE)
        rm_log[rm_log_n].arg = p[8];
    else
        memcpy(&rm_log[rm_log_n].arg, p + 8, 4);
    rm_log[rm_log_n].size = size;
    rm_log_n++;
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS)
        return mock_caps_rc;
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE) {
        if (mock_bump_dev_on_enable) {
            (void)kms_dp_sink_begin_obs(mock_bump_dev_on_enable, mock_bump_dpy_on_enable);
            mock_bump_dev_on_enable = NULL;
        }
        return mock_enable_rc;
    }
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG)
        return mock_frl_rc;
    return 0U;
}

/* Stubs for DP-only paths inside kms_validate_mode_locked (never called for HDMI). */
static bool nvdisp_fourcc_is_10bpc(u32 fmt) { return fmt == 0x30335241U; /* AR30 */ }
static bool ca_use_rgb8(const struct nv_rs_kms_device *d, u32 dpy, u32 ct) {
    (void)d; (void)dpy; (void)ct; return false;
}
static u32 kms_query_or_protocol_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 ct, u64 hz) {
    (void)d; (void)dpy; (void)ct; (void)hz; assert(0); return 0U;
}
static bool kms_query_dp_caps_gsp(struct nv_rs_kms_device *d, u32 s, u8 *c, u32 *l) {
    (void)d; (void)s; (void)c; (void)l; assert(0); return false;
}
static u64 kms_dp14_uncomp_cap_bps_margin(u32 bw, u32 l) { (void)bw; (void)l; assert(0); return 0ULL; }
static u64 kms_dp14_uncomp_cap_mbps(u32 bw, u32 l) { (void)bw; (void)l; assert(0); return 0ULL; }
static bool kms_dp_select_sst_rate(const u8 *a, u32 b, bool c, bool d, u32 e, u32 f,
                                   const struct nv_rs_kms_mode_timings *m, u64 p, u64 r, bool b10,
                                   u32 *x1, u32 *x2, u32 *x3, u32 *x4, u32 *x5, int *rc) {
    (void)a; (void)b; (void)c; (void)d; (void)e; (void)f; (void)m; (void)p; (void)r; (void)b10;
    (void)x1; (void)x2; (void)x3; (void)x4; (void)x5; (void)rc; assert(0); return false;
}
static bool kms_dp2x_uhbr_has_rate(u32 m, u32 l, u64 r) { (void)m; (void)l; (void)r; assert(0); return false; }
static int nv_rs_modeset_plan_dp_dsc(const u8 *a, u32 b, const u8 *c, u32 d,
                                     const struct nv_rs_dp_dsc_mode *m, struct nv_rs_dp_dsc_plan *p) {
    (void)a; (void)b; (void)c; (void)d; (void)m; (void)p; assert(0); return -EINVAL;
}
static void kms_dp_sink_load(struct nv_rs_kms_device *dev, u32 dpy_id, struct nv_rs_kms_dp_sink *out) {
    (void)dev; (void)dpy_id; memset(out, 0, sizeof(*out));
}

static void kms_hdmi_sink_load(struct nv_rs_kms_device *dev, u32 dpy_id,
                               struct nv_rs_kms_hdmi_sink *out);
static bool kms_hdmi_sink_load_current(struct nv_rs_kms_device *dev, u32 dpy_id,
                                       struct nv_rs_kms_hdmi_sink *out, u32 *out_gen);
static bool kms_hdmi_obs_gen_matches(struct nv_rs_kms_device *dev, u32 dpy_id,
                                     u32 expected_gen);
static bool kms_set_hdmi_sink_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
                                       const struct nv_rs_kms_hdmi_sink *sink);
"""

TEST_MAIN = r"""
static void finalize_edid_block(u8 *blk)
{
    u8 sum = 0U;
    for (u32 i = 0U; i < 127U; i++)
        sum = (u8)(sum + blk[i]);
    blk[127] = (u8)(0U - sum);
}

static void init_base_edid(u8 *edid, u8 ext_count)
{
    static const u8 magic[8] = { 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00 };
    memset(edid, 0, (1U + ext_count) * 128U);
    memcpy(edid, magic, sizeof(magic));
    edid[0x12] = 1U;
    edid[0x13] = 3U;
    edid[0x7e] = ext_count;
    finalize_edid_block(edid);
}

static void write_cta_hf_vsdb(u8 *ext, u8 version, u8 max_tmds_5mhz,
                              u8 flags5, u8 flags6, bool with_dsc, u8 dsc_byte)
{
    u8 pos = 4U;
    memset(ext, 0, 128U);
    ext[0] = 0x02U; /* CTA-861 */
    ext[1] = 0x03U; /* rev 3 */
    /* Place an HDMI 1.4 VSDB first so the parser must walk past earlier blocks. */
    ext[pos++] = (3U << 5) | 5U;
    ext[pos++] = 0x03U; ext[pos++] = 0x0cU; ext[pos++] = 0x00U;
    ext[pos++] = 0x10U; ext[pos++] = 0x00U;
    /* HF-VSDB (OUI 0xC45DD8). */
    u8 db_len = with_dsc ? 11U : 7U;
    ext[pos++] = (u8)((3U << 5) | db_len);
    ext[pos++] = 0xd8U; ext[pos++] = 0x5dU; ext[pos++] = 0xc4U;
    ext[pos++] = version;
    ext[pos++] = max_tmds_5mhz;
    ext[pos++] = flags5;
    ext[pos++] = flags6;
    if (with_dsc) {
        ext[pos++] = 0x00U; /* byte 8 */
        ext[pos++] = 0x00U; /* byte 9 */
        ext[pos++] = 0x00U; /* byte 10 */
        ext[pos++] = dsc_byte; /* byte 11: bit 7 = DSC_1p2 */
    }
    ext[2] = pos;
    finalize_edid_block(ext);
}

static void write_cta_hf_scdb(u8 *ext, u8 max_tmds_5mhz, u8 flags5, u8 flags6)
{
    u8 pos = 4U;
    memset(ext, 0, 128U);
    ext[0] = 0x02U;
    ext[1] = 0x03U;
    /* CTA-861-G extended tag 0x79 (HF-SCDB): ext tag + 2 reserved bytes + SCDS v1. */
    ext[pos++] = (7U << 5) | 7U;
    ext[pos++] = 0x79U;
    ext[pos++] = 0x00U; /* reserved */
    ext[pos++] = 0x00U; /* reserved */
    ext[pos++] = 0x01U; /* version 1 */
    ext[pos++] = max_tmds_5mhz;
    ext[pos++] = flags5;
    ext[pos++] = flags6;
    ext[2] = pos;
    finalize_edid_block(ext);
}

static void write_malformed_short_hf_scdb(u8 *ext, u8 max_tmds_5mhz, u8 flags5, u8 flags6)
{
    u8 pos = 4U;
    memset(ext, 0, 128U);
    ext[0] = 0x02U;
    ext[1] = 0x03U;
    /* Invalid 5-byte HF-SCDB omitting the two reserved bytes after 0x79. */
    ext[pos++] = (7U << 5) | 5U;
    ext[pos++] = 0x79U;
    ext[pos++] = 0x01U;
    ext[pos++] = max_tmds_5mhz;
    ext[pos++] = flags5;
    ext[pos++] = flags6;
    ext[2] = pos;
    finalize_edid_block(ext);
}

int main(void)
{
    struct nv_rs_kms_hdmi_sink sink;
    struct nv_rs_kms_device dev;
    struct nv_rs_kms_mode_timings m_1080p = { .pixel_clock_khz = 148500U, .hdisplay = 1920U, .vdisplay = 1080U };
    struct nv_rs_kms_mode_timings m_4k30  = { .pixel_clock_khz = 297000U, .hdisplay = 3840U, .vdisplay = 2160U };
    struct nv_rs_kms_mode_timings m_4k60  = { .pixel_clock_khz = 594000U, .hdisplay = 3840U, .vdisplay = 2160U };
    struct nv_rs_kms_mode_timings m_4k120 = { .pixel_clock_khz = 1188000U, .hdisplay = 3840U, .vdisplay = 2160U };
    struct nv_rs_kms_mode_timings m_over  = { .pixel_clock_khz = 1800000U, .hdisplay = 7680U, .vdisplay = 4320U };
    u8 edid[256];
    bool out_10bpc = false;

    /* 1. HDMI 1.4 EDID (no HF-VSDB): caps == 0, <=340 MHz allowed, >340 MHz rejected. */
    init_base_edid(edid, 0U);
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 128U, &sink));
    assert(sink.probed && sink.edid_valid && !sink.scdc_present && sink.max_tmds_mhz == 0U);
    assert(kms_pack_hdmi_sink_caps(&sink, true) == 0U);
    assert(kms_hdmi_mode_allowed(&sink, 0xc67dU, 148500000ULL));
    assert(kms_hdmi_mode_allowed(&sink, 0xc67dU, 340000000ULL));
    assert(!kms_hdmi_mode_allowed(&sink, 0xc67dU, 340000001ULL));
    assert(!kms_hdmi_mode_allowed(&sink, 0xc67dU, 594000000ULL));

    /* 2. HDMI 2.0 HF-VSDB (600 MHz, SCDC_Present=1, LTE_340=0): caps == 0x05. */
    init_base_edid(edid, 1U);
    write_cta_hf_vsdb(edid + 128, 1U, 120U, 0x80U, 0x00U, false, 0U);
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(sink.edid_valid && sink.scdc_present && !sink.lte_340_scrambling);
    assert(sink.max_tmds_mhz == 600U && sink.max_frl_rate == 0U && !sink.dsc_1p2);
    assert(kms_pack_hdmi_sink_caps(&sink, false) == 0x05U);
    assert(kms_pack_hdmi_sink_caps(&sink, true) == 0x05U);
    assert(kms_hdmi_mode_allowed(&sink, 0xc57dU, 594000000ULL));
    assert(!kms_hdmi_mode_allowed(&sink, 0xc67dU, 600000001ULL));

    /* 3. HDMI 2.0 sink with Max_TMDS=450 MHz + SCDC + LTE_340: caps == 0x07, caps clock at 450 MHz. */
    write_cta_hf_vsdb(edid + 128, 1U, 90U, 0x88U, 0x00U, false, 0U);
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(kms_pack_hdmi_sink_caps(&sink, false) == 0x07U);
    assert(kms_hdmi_mode_allowed(&sink, 0xc67dU, 450000000ULL));
    assert(!kms_hdmi_mode_allowed(&sink, 0xc67dU, 594000000ULL));

    /* 4. Missing SCDC_Present rejects >340 MHz scrambling even if Max_TMDS_Character_Rate != 0. */
    write_cta_hf_vsdb(edid + 128, 1U, 120U, 0x00U, 0x00U, false, 0U);
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(kms_pack_hdmi_sink_caps(&sink, false) == 0x01U);
    assert(!kms_hdmi_mode_allowed(&sink, 0xc67dU, 594000000ULL));

    /* 5. HDMI 2.1 HF-VSDB (600 MHz, SCDC, Max_FRL_Rate=5 (40G), DSC_1p2=1):
     *    Turing (no FRL) strips FRL/DSC bits -> 0x05 and rejects >600 MHz;
     *    Ampere+ (FRL) packs 0x05 | (5<<3) | 0x40 | 0x80 = 0xed and allows 4K120 (1188 MHz). */
    write_cta_hf_vsdb(edid + 128, 1U, 120U, 0x80U, 0x50U, true, 0x80U);
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(sink.max_frl_rate == 5U && sink.dsc_1p2);
    assert(kms_pack_hdmi_sink_caps(&sink, false) == 0x05U);
    assert(kms_pack_hdmi_sink_caps(&sink, true) == (0x05U | (5U << 3) | 0x40U | 0x80U));
    assert(!kms_hdmi_mode_allowed(&sink, 0xc57dU, 1188000000ULL));
    assert(kms_hdmi_mode_allowed(&sink, 0xc67dU, 1188000000ULL));
    assert(kms_hdmi_mode_allowed(&sink, 0xc67dU, 1480000000ULL));
    assert(!kms_hdmi_mode_allowed(&sink, 0xc67dU, 1480000001ULL)); /* needs rate 6, sink max is 5 */

    /* 6. CTA-861-G HF-SCDB (extended tag 0x79 + 2 reserved bytes + SCDS v1) decodes
     *    identically, malformed 5-byte blocks omitting reserved bytes are ignored, and
     *    reserved FRL >= 7 clamps to 0. */
    write_cta_hf_scdb(edid + 128, 120U, 0x80U, 0x40U);
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(sink.scdc_present && sink.max_tmds_mhz == 600U && sink.max_frl_rate == 4U);
    write_malformed_short_hf_scdb(edid + 128, 120U, 0x80U, 0x40U);
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(sink.edid_valid && !sink.scdc_present && sink.max_tmds_mhz == 0U && sink.max_frl_rate == 0U);
    write_cta_hf_scdb(edid + 128, 120U, 0x80U, 0x70U); /* reserved rate 7 */
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(sink.max_frl_rate == 0U);

    /* 7. Bad base checksum, bad extension checksum, and wrong HF-VSDB version are handled safely. */
    write_cta_hf_vsdb(edid + 128, 2U, 120U, 0x80U, 0x00U, false, 0U); /* version 2 != 1 */
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(sink.edid_valid && !sink.scdc_present && sink.max_tmds_mhz == 0U);
    write_cta_hf_vsdb(edid + 128, 1U, 120U, 0x80U, 0x00U, false, 0U);
    edid[255] ^= 0x01U; /* corrupt ext checksum */
    assert(kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(sink.edid_valid && !sink.scdc_present);
    edid[127] ^= 0x01U; /* corrupt base checksum */
    assert(!kms_parse_hdmi_sink_caps_from_edid(edid, 256U, &sink));
    assert(sink.probed && !sink.edid_valid);
    assert(kms_hdmi_mode_allowed(&sink, 0xc67dU, 340000000ULL));
    assert(!kms_hdmi_mode_allowed(&sink, 0xc67dU, 340000001ULL));

    /* 8. End-to-end device probe, stale generation rejection, 10bpc->8bpc downgrade,
     *    SET_HDMI_SINK_CAPS before SET_HDMI_ENABLE, and disconnect reset to caps=0. */
    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0xc1d00000U;
    dev.rm_disp_ready = true;
    dev.has_physical_connectors = true;
    dev.hdmi_dpy_mask = 0x2000U;
    dev.caps.is_gsp_rm = true;
    dev.caps.core_channel_class = 0xc67dU;
    dev.caps.max_sors = 4U;

    /* Probe HDMI 2.0 600 MHz sink on dpy 0x2000. */
    init_base_edid(mock_edid, 1U);
    write_cta_hf_vsdb(mock_edid + 128, 1U, 120U, 0x80U, 0x00U, false, 0U);
    mock_edid_len = 256U;
    mock_edid_rc = 0U;
    rm_log_n = 0U;
    u32 gen1 = kms_dp_sink_begin_obs(&dev, 0x2000U);
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, true, gen1);
    assert(rm_log_n == 1U);
    assert(rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS);
    assert(rm_log[0].dpy_id == 0x2000U && rm_log[0].arg == 0x05U && rm_log[0].size == 12U);

    /* Stale observation (gen1 after a newer gen2 bump) is dropped without sending RM control. */
    u32 gen2 = kms_dp_sink_begin_obs(&dev, 0x2000U);
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, false, gen1);
    assert(rm_log_n == 1U);

    /* While gen2 is still pending (dp_sink_gen != hdmi_sink_gen), precheck returns -EBUSY
     * (so DRM retries without muting audio) and kms_enable_hdmi_gsp rejects before RM calls. */
    rm_log_n = 0U;
    assert(kms_hdmi_precheck_gsp(&dev, 0x2000U, 594000000ULL) == -EBUSY);
    assert(!kms_enable_hdmi_gsp(&dev, 0x2000U, true, 594000000ULL));
    assert(rm_log_n == 0U);
    /* Complete gen2 refresh so hdmi_sink_gen catches up to dp_sink_gen. */
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, true, gen2);
    assert(rm_log_n == 1U && rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS && rm_log[0].arg == 0x05U);

    /* Validate modes against the HDMI 2.0 sink:
     * - 4K60 8bpc (594 MHz) passes.
     * - 4K60 10bpc (AR30 -> 742.5 MHz > 600 MHz, no FRL) downgrades cleanly to 8bpc!
     * - 4K120 8bpc (1188 MHz) fails. */
    out_10bpc = true;
    assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                          &m_4k60, 0x34325241U /* AR24 */, &out_10bpc) == 0);
    assert(!out_10bpc);
    out_10bpc = true;
    assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                          &m_4k60, 0x30335241U /* AR30 */, &out_10bpc) == 0);
    assert(!out_10bpc); /* downgraded from 10bpc to 8bpc */
    assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                          &m_4k120, 0x34325241U, &out_10bpc) == -EINVAL);

    /* kms_enable_hdmi_gsp(..., true, tmds_hz) revalidates against the current sink snapshot,
     * re-sends SET_HDMI_SINK_CAPS before SET_HDMI_ENABLE, and propagates failures cleanly;
     * kms_enable_hdmi_gsp(..., false, 0) sends only SET_HDMI_ENABLE(0). */
    rm_log_n = 0U;
    assert(kms_enable_hdmi_gsp(&dev, 0x2000U, true, 594000000ULL));
    assert(rm_log_n == 2U);
    assert(rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS && rm_log[0].arg == 0x05U);
    assert(rm_log[1].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE && rm_log[1].arg == 1U);
    assert(kms_enable_hdmi_gsp(&dev, 0x2000U, false, 0ULL));
    assert(rm_log_n == 3U);
    assert(rm_log[2].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE && rm_log[2].arg == 0U);

    /* If SET_HDMI_SINK_CAPS fails in RM for >340 MHz scrambling/FRL, precheck returns -EIO
     * before audio teardown and kms_enable_hdmi_gsp returns false without SET_HDMI_ENABLE.
     * For <=340 MHz HDMI 1.4 modes (no scrambling needed), refusal logs and does not veto. */
    rm_log_n = 0U;
    mock_caps_rc = 0x56U;
    assert(kms_hdmi_precheck_gsp(&dev, 0x2000U, 594000000ULL) == -EIO);
    assert(rm_log_n == 1U && rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS);
    rm_log_n = 0U;
    assert(!kms_enable_hdmi_gsp(&dev, 0x2000U, true, 594000000ULL));
    assert(rm_log_n == 1U && rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS);
    rm_log_n = 0U;
    assert(kms_hdmi_precheck_gsp(&dev, 0x2000U, 148500000ULL) == 0);
    assert(kms_enable_hdmi_gsp(&dev, 0x2000U, true, 148500000ULL));
    assert(rm_log_n == 3U && rm_log[2].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE);
    mock_caps_rc = 0U;

    /* If a hotplug bumps dp_sink_gen DURING SET_HDMI_ENABLE, kms_enable_hdmi_gsp aborts so
     * Core modeset is never programmed with a stale sink observation. */
    rm_log_n = 0U;
    mock_bump_dev_on_enable = &dev;
    mock_bump_dpy_on_enable = 0x2000U;
    assert(!kms_enable_hdmi_gsp(&dev, 0x2000U, true, 594000000ULL));
    assert(rm_log_n == 2U && rm_log[1].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE);
    /* Complete the hotplug refresh that arrived during enable so subsequent tests have a settled gen. */
    u32 settled_gen = kms_dp_sink_begin_obs(&dev, 0x2000U);
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, true, settled_gen);

    /* If SET_HDMI_ENABLE fails in RM, kms_enable_hdmi_gsp returns false. */
    rm_log_n = 0U;
    mock_enable_rc = 0x56U;
    assert(!kms_enable_hdmi_gsp(&dev, 0x2000U, true, 594000000ULL));
    assert(rm_log_n == 2U && rm_log[1].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE);
    mock_enable_rc = 0U;

    /* Short-buffer EDID read (req_len=128 < 2048) returns gen=0 without advancing dp_sink_gen,
     * so it neither overwrites cached caps nor invalidates a pending full refresh. */
    rm_log_n = 0U;
    u32 pending_full_gen = kms_dp_sink_begin_obs(&dev, 0x2000U);
    mutex_lock(kms_dp_aux_mutex(&dev, 0x2000U));
    u32 short_gen = kms_hdmi_begin_edid_obs_locked(&dev, 0x2000U, 128U);
    assert(short_gen == 0U);
    kms_hdmi_note_edid_locked(&dev, 0x2000U, mock_edid, 128U, 128U, short_gen);
    mutex_unlock(kms_dp_aux_mutex(&dev, 0x2000U));
    assert(rm_log_n == 0U);
    /* Pending full refresh started before the short read still matches dp_sink_gen and publishes. */
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, true, pending_full_gen);
    assert(rm_log_n == 1U && rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS && rm_log[0].arg == 0x05U);

    /* Full EDID observation sampled before a disconnect is rejected as stale after disconnect bump. */
    rm_log_n = 0U;
    mutex_lock(kms_dp_aux_mutex(&dev, 0x2000U));
    u32 full_gen = kms_hdmi_begin_edid_obs_locked(&dev, 0x2000U, 2048U);
    assert(full_gen != 0U);
    mutex_unlock(kms_dp_aux_mutex(&dev, 0x2000U));
    gen2 = kms_dp_sink_begin_obs(&dev, 0x2000U);
    mutex_lock(kms_dp_aux_mutex(&dev, 0x2000U));
    kms_hdmi_note_edid_locked(&dev, 0x2000U, mock_edid, 256U, 2048U, full_gen);
    mutex_unlock(kms_dp_aux_mutex(&dev, 0x2000U));
    assert(rm_log_n == 0U);

    /* EDID allocation failure during refresh clears previous HDMI 2.0 caps and publishes caps=0. */
    rm_log_n = 0U;
    mock_alloc_fail = true;
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, true, gen2);
    mock_alloc_fail = false;
    assert(rm_log_n == 1U);
    assert(rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS && rm_log[0].arg == 0U);
    assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                          &m_4k60, 0x34325241U, &out_10bpc) == -EINVAL);
    /* Enabling a previously accepted 594 MHz mode after caps dropped to 0 is rejected before RM enable. */
    rm_log_n = 0U;
    assert(!kms_enable_hdmi_gsp(&dev, 0x2000U, true, 594000000ULL));
    assert(rm_log_n == 0U);

    /* Re-probe HDMI 2.0 sink, then disconnect clears cached caps and sends SET_HDMI_SINK_CAPS(0). */
    u32 gen3 = kms_dp_sink_begin_obs(&dev, 0x2000U);
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, true, gen3);
    assert(rm_log_n == 1U && rm_log[0].arg == 0x05U);
    rm_log_n = 0U;
    u32 gen4 = kms_dp_sink_begin_obs(&dev, 0x2000U);
    kms_hdmi_refresh_sink_caps_gsp(&dev, 0x2000U, false, gen4);
    assert(rm_log_n == 1U);
    assert(rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS && rm_log[0].arg == 0U);
    assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                          &m_4k60, 0x34325241U, &out_10bpc) == -EINVAL);
    assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                          &m_1080p, 0x34325241U, &out_10bpc) == 0);
    /* 4K30 10bpc (371.25 MHz > 340 MHz) downgrades to 8bpc (297 MHz <= 340 MHz). */
    out_10bpc = true;
    assert(kms_validate_output_bpc_locked(&dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0U,
                                          &m_4k30, 0x30335241U, &out_10bpc) == 0);
    assert(!out_10bpc);

    /* FRL training refuses clocks exceeding 48 Gbps (>1780 MHz) instead of clamping. */
    rm_log_n = 0U;
    assert(!kms_train_hdmi_frl_gsp(&dev, 0x2000U, (u64)m_over.pixel_clock_khz * 1000ULL));
    assert(rm_log_n == 0U);
    assert(kms_train_hdmi_frl_gsp(&dev, 0x2000U, (u64)m_4k120.pixel_clock_khz * 1000ULL));
    assert(rm_log_n == 1U && rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG && rm_log[0].arg == 5U);

    /* Pre-GSP (is_gsp_rm == false) never emits SET_HDMI_SINK_CAPS. */
    dev.caps.is_gsp_rm = false;
    rm_log_n = 0U;
    assert(kms_enable_hdmi_gsp(&dev, 0x2000U, true, 148500000ULL));
    assert(rm_log_n == 1U && rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE);

    return 0;
}
"""


class HdmiSinkCapsTests(unittest.TestCase):
    def test_hdmi_scds_parsing_packing_and_scrambling_mode_filter(self) -> None:
        source = MODESET_SOURCE.read_text()
        funcs = [
            extract_function(source, sig)
            for sig in (
                "static struct mutex *kms_dp_aux_mutex(",
                "static int kms_dp_sink_index(",
                "static u32 kms_dp_sink_bump_obs_locked(",
                "static u32 kms_dp_sink_begin_obs(",
                "static bool kms_set_hdmi_sink_caps_gsp(",
                "static int kms_hdmi_validate_and_publish_locked(",
                "static int kms_hdmi_precheck_gsp(",
                "static bool kms_enable_hdmi_gsp(",
                "static bool kms_train_hdmi_frl_gsp(",
                "static bool kms_hdmi_sink_store(",
                "static void kms_hdmi_sink_load(",
                "static bool kms_hdmi_sink_load_current(",
                "static bool kms_hdmi_obs_gen_matches(",
                "static void kms_hdmi_refresh_sink_caps_locked(",
                "static void kms_hdmi_refresh_sink_caps_gsp(",
                "static u32 kms_hdmi_begin_edid_obs_locked(",
                "static void kms_hdmi_note_edid_locked(",
                "static int kms_validate_mode_locked(",
                "static int kms_validate_output_bpc_locked(",
            )
        ]
        program = "\n\n".join([HARNESS_HEADER, *funcs, TEST_MAIN])
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "hdmi_sink_caps_probe"
            subprocess.run(
                [
                    "cc", "-std=gnu11", "-Wall", "-Wextra", "-Werror",
                    f"-I{MODESET_DIR}", "-x", "c", "-", "-o", str(probe),
                ],
                input=program,
                text=True,
                check=True,
            )
            try:
                subprocess.run([str(probe)], cwd=tmp, check=True, timeout=15)
            except subprocess.TimeoutExpired as exc:
                raise self.failureException("hdmi_sink_caps_probe timed out after 15s") from exc


if __name__ == "__main__":
    unittest.main()
