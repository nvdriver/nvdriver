#!/usr/bin/env python3
"""Host tests for HDMI Forum SCDS (HF-VSDB / HF-SCDB) parsing, NV0073
SET_HDMI_SINK_CAPS (0x00730293) emission, and scrambling/FRL-aware HDMI mode
validation (#1867)."""
from __future__ import annotations

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT / "tests/vm") not in sys.path:
    sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import KMS_DP_SLEEP_RESTORE_STUBS, cc_cmd, extract_block, run_probe  # noqa: E402
from hdmi_helper import hdmi_abi, hdmi_lib  # noqa: E402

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
/* HDMI ABI */

#define NV0073_CMD_SYSTEM_GET_CONNECT_STATE 0x00730108U
#define NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS 0x00730293U
#define BIT(i) (1U << (i))
#define READ_ONCE(v) (v)
#define WRITE_ONCE(v, x) ((v) = (x))
#define atomic_read(p) (*(p))
static u32 atomic_xchg(u32 *p, u32 v) { u32 old = *p; *p = v; return old; }

#define GFP_KERNEL 0
#define U32_MAX 0xffffffffU
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define is_power_of_2(x) ((x) != 0U && (((x) & ((x) - 1U)) == 0U))
#define __ffs(x) ((u32)__builtin_ctz(x))
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))
static unsigned int fail_alloc_at;
static void *mock_kzalloc(size_t sz) {
    if (fail_alloc_at && !--fail_alloc_at)
        return NULL;
    return calloc(1, sz);
}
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
static struct mutex nv_rs_kms_lock;
static const u8 nv_rs_virtual_edid[128];
struct nv0073_get_connect_state_params {
    u32 sub_device_instance, flags, display_mask, retry_time_ms;
};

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
    u32 hdmi_pending_disable_mask;
    bool rm_disp_ready, has_physical_connectors, dp_manual_enabled, dp_uhbr_capable;
    struct { bool is_gsp_rm; u32 core_channel_class, max_sors; } caps;
    struct nv_rs_kms_dp_sink dp_sink[32];
    struct nv_rs_hdmi_sinks hdmi;
    struct nv_rs_hdmi_link hdmi_link[32], hdmi_edid_link[32];
    u32 hdmi_changed, hdmi_drm_users;
    bool hdmi_drm, removing;
    struct mutex conn_probe_lock, dp_aux_lock[32];
};

static u32 fail_logs;
static inline u32 kms_fail_stub(u32 st, ...) { fail_logs++; return st; }
#define kms_fail(st, fmt, ...) kms_fail_stub((u32)(st), (fmt), ##__VA_ARGS__)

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
static struct nv_rs_kms_device *current_dev;
static u32 hpd_during, connected, edid_reads, closes;
static int open_rc;

static u32 kms_virtual_connector_count(const struct nv_rs_kms_device *d) {
    (void)d; assert(0); return 0;
}
static int kms_open_device(u32 gpu, struct nv_rs_kms_device **out) {
    assert(gpu == 0U);
    if (!open_rc) *out = current_dev;
    return open_rc;
}
static void kms_close_device(struct nv_rs_kms_device *dev) {
    assert(!dev->conn_probe_lock.held && !nv_rs_kms_lock.held);
    closes++;
}
static bool kms_dev_removing_locked(const struct nv_rs_kms_device *dev) {
    assert(nv_rs_kms_lock.held && dev->conn_probe_lock.held);
    return dev->removing;
}

static u32 kms_rm_control(u32 client, u32 object, u32 cmd, void *params, u32 size)
{
    u8 *p = (u8 *)params;
    assert(client != 0U && object == NV_KMS_H_DISP_COMMON);
    if (hpd_during == cmd) {
        current_dev->hdmi_changed |= 0x2000U;
        hpd_during = 0;
    }
    if (cmd == NV0073_CMD_SYSTEM_GET_CONNECT_STATE) {
        struct nv0073_get_connect_state_params *c = params;
        assert(current_dev->conn_probe_lock.held && size == sizeof(*c));
        c->display_mask &= connected;
        return 0U;
    }
    if (cmd == NV0073_CMD_SPECIFIC_GET_EDID_V2) {
        assert(current_dev->dp_aux_lock[13].held);
        edid_reads++;
        struct nv0073_specific_get_edid_v2_params *e = params;
        assert(size == sizeof(*e));
        if (mock_edid_rc != 0U)
            return mock_edid_rc;
        e->buffer_size = min_t(u32, e->buffer_size, mock_edid_len);
        memcpy(e->edid_buffer, mock_edid, e->buffer_size);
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
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS) {
        assert(current_dev->conn_probe_lock.held);
        return mock_caps_rc;
    }
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE && p[8])
        return mock_enable_rc;
    return 0U;
}

/* Stubs for DP-only paths inside kms_validate_mode_locked (never called for HDMI). */
static bool ca_use_rgb8(const struct nv_rs_kms_device *d, u32 dpy, u32 ct) {
    (void)d; (void)dpy; (void)ct; return false;
}
static u32 kms_query_or_protocol_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 ct, u32 frl_rate) {
    (void)d; (void)dpy; (void)ct; (void)frl_rate; assert(0); return 0U;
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
static void kms_dp_sink_record_edid_war(struct nv_rs_kms_device *dev, u32 dpy_id,
                                        const u8 *edid, u32 len) {
    assert(dev->dp_aux_lock[__ffs(dpy_id)].held && edid && len >= 128U);
}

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
                              u8 flags5, u8 flags6, bool with_dsc, u8 dsc_byte, bool dc_30)
{
    u8 pos = 4U;
    memset(ext, 0, 128U);
    ext[0] = 0x02U; /* CTA-861 */
    ext[1] = 0x03U; /* rev 3 */
    /* Place an HDMI 1.4 VSDB first so the parser must walk past earlier blocks. */
    ext[pos++] = (3U << 5) | (dc_30 ? 6U : 5U);
    ext[pos++] = 0x03U; ext[pos++] = 0x0cU; ext[pos++] = 0x00U;
    ext[pos++] = 0x10U; ext[pos++] = 0x00U;
    if (dc_30)
        ext[pos++] = 0x10U; /* DC_30bit */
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

/* Pass every parser vector through the C ABI used for a real display.
 * The effective link and the packed RM word need not coincide. */
static struct nv_rs_hdmi_link parse(u8 *edid, u32 len, u32 core, u32 caps, u32 mhz, u32 frl)
{
    struct nv_rs_hdmi_sinks sinks = { 0 };
    nv_rs_nvkms_hdmi_probe(&sinks, 1, 1, 1);
    assert(nv_rs_nvkms_hdmi_sink(&sinks, 1, edid, len, core, sinks.generation[0]));
    assert(sinks.sinks[0].caps == caps);
    struct nv_rs_hdmi_link link = nv_rs_nvkms_hdmi_finish(&sinks, 1, true);
    assert(link.max_tmds_mhz == mhz && link.max_frl_rate == frl);
    return link;
}

static u32 depth(struct nv_rs_hdmi_link link, u32 core, u32 pixel_khz)
{
    return nv_rs_nvkms_hdmi_mode_output_for_core(link, pixel_khz, 3840, 4400,
                                                 false, true, core).bpc;
}

static void parser_vectors(void)
{
    u8 edid[256];
    struct nv_rs_hdmi_link link;

    /* 1. No HF-VSDB. Clock inputs to the planner are in kHz. */
    init_base_edid(edid, 0U);
    link = parse(edid, 128, 0xc67d, 0, 340, 0);
    assert(depth(link, 0xc67d, 148500) == 8);
    assert(depth(link, 0xc67d, 340000) == 8);
    assert(!depth(link, 0xc67d, 340001));
    assert(!depth(link, 0xc67d, 594000));

    /* 2. SCDC, 600 MHz and no FRL on either generation. */
    init_base_edid(edid, 1U);
    write_cta_hf_vsdb(edid + 128, 1U, 120U, 0x80U, 0x00U, false, 0U, false);
    link = parse(edid, 256, 0xc57d, 0x05, 600, 0);
    assert(depth(link, 0xc57d, 594000) == 8);
    link = parse(edid, 256, 0xc67d, 0x05, 600, 0);
    assert(!depth(link, 0xc67d, 600001));

    /* 3. SCDC and LTE_340, limited to 450 MHz. */
    write_cta_hf_vsdb(edid + 128, 1U, 90U, 0x88U, 0x00U, false, 0U, false);
    link = parse(edid, 256, 0xc67d, 0x07, 450, 0);
    assert(depth(link, 0xc67d, 450000) == 8);
    assert(!depth(link, 0xc67d, 594000));

    /* 4. A TMDS character rate alone does not permit scrambling. */
    write_cta_hf_vsdb(edid + 128, 1U, 120U, 0x00U, 0x00U, false, 0U, false);
    link = parse(edid, 256, 0xc67d, 0x01, 340, 0);
    assert(!depth(link, 0xc67d, 594000));

    /* 5. Only C6 and later advertise the FRL and DSC bits. Use the
     * actual line geometry when assessing the capacity at rate 5. */
    write_cta_hf_vsdb(edid + 128, 1U, 120U, 0x80U, 0x50U, true, 0x80U, false);
    link = parse(edid, 256, 0xc57d, 0x05, 600, 0);
    assert(!depth(link, 0xc57d, 1188000));
    link = parse(edid, 256, 0xc67d, 0xed, 600, 5);
    assert(depth(link, 0xc67d, 1188000) == 8);
    assert(depth(link, 0xc67d, 1480000) == 8);
    assert(!depth(link, 0xc67d, 1800000));

    /* 6. HF-SCDB, missing reserved bytes, and a reserved rate. The
     * raw 3-bit code survives in RM but is never used for training. */
    write_cta_hf_scdb(edid + 128, 120U, 0x80U, 0x40U);
    parse(edid, 256, 0xc67d, 0x25, 600, 4);
    write_malformed_short_hf_scdb(edid + 128, 120U, 0x80U, 0x40U);
    parse(edid, 256, 0xc67d, 0, 340, 0);
    write_cta_hf_scdb(edid + 128, 120U, 0x80U, 0x70U);
    parse(edid, 256, 0xc67d, 0x3d, 600, 0);

    /* 7. Reject unsupported versions and broken checksums. */
    write_cta_hf_vsdb(edid + 128, 2U, 120U, 0x80U, 0x00U, false, 0U, false);
    parse(edid, 256, 0xc67d, 0, 340, 0);
    write_cta_hf_vsdb(edid + 128, 1U, 120U, 0x80U, 0x00U, false, 0U, false);
    edid[255] ^= 0x01U;
    parse(edid, 256, 0xc67d, 0, 340, 0);
    edid[127] ^= 0x01U;
    link = parse(edid, 256, 0xc67d, 0, 0, 0);
    assert(depth(link, 0xc67d, 340000) == 8);
    assert(!depth(link, 0xc67d, 340001));
}

static int validate(struct nv_rs_kms_device *dev, u32 clock, bool ten, bool confirmed)
{
    struct nv_rs_kms_mode_timings mode = {
        .pixel_clock_khz = clock, .hdisplay = 3840U, .htotal = 4400U, .vdisplay = 2160U
    };
    struct nv_rs_hdmi_output out = { 0 };
    int rc = kms_validate_output_bpc_locked(dev, 0x2000, NV_RS_KMS_CONN_HDMI, 0,
                                            &mode, ten ? NV_DRM_FMT_ABGR2101010 : NV_DRM_FMT_ARGB8888,
                                            NULL, confirmed, &out);
    return rc ? rc : (int)out.bpc;
}

static void check_caps(u32 caps)
{
    assert(rm_log_n == 1U && rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS);
    assert(rm_log[0].dpy_id == 0x2000U && rm_log[0].arg == caps && rm_log[0].size == 12U);
    rm_log_n = 0;
}

static void recheck(struct nv_rs_kms_device *dev, u32 plugs)
{
    mutex_lock(&dev->conn_probe_lock);
    kms_recheck_hdmi_locked(dev, plugs);
    mutex_unlock(&dev->conn_probe_lock);
}

/* #5330. A 148.5 MHz 1080p60 timing is below the display core's
 * 324 MHz cap. The sink still needs DC_30bit for deep RGB on the wire. */
static void check_1080p_depth(struct nv_rs_kms_device *dev, u32 id)
{
    static const u32 formats[] = { NV_DRM_FMT_ABGR2101010, NV_DRM_FMT_ABGR16161616F };
    struct nv_rs_kms_mode_timings mode = {
        .pixel_clock_khz = 148500, .hdisplay = 1920, .htotal = 2200,
        .vdisplay = 1080, .vtotal = 1125,
    };
    /* HDMI Licensing VSDB only. Vary just the DC_30bit flag and checksum. */
    u8 *ext = mock_edid + 128;
    const u8 cta[] = { 2, 3, 11, 0, 0x66, 3, 0x0c, 0, 0x10, 0, 0 };

    assert(NV_DRM_FMT_ABGR16161616F == 0x48344241U); /* AB4H */
    init_base_edid(mock_edid, 1);
    memcpy(ext, cta, sizeof(cta));
    mock_edid_len = 256;
    for (u32 dc30 = 0; dc30 <= 1; dc30++) {
        ext[10] = dc30 << 4;
        finalize_edid_block(ext);
        recheck(dev, id);
        check_caps(0);
        for (u32 i = 0; i < ARRAY_SIZE(formats); i++) {
            struct nv_rs_hdmi_output out = { 0 };
            assert(!kms_validate_output_bpc_locked(dev, id, NV_RS_KMS_CONN_HDMI, 0,
                                                    &mode, formats[i], NULL, true, &out));
            assert(out.source_10bpc && !out.frl_rate && out.bpc == (dc30 ? 10U : 8U));
        }
    }
}

/* #5036. Exercise the cap through validation, with both a synthetic deep-color
 * EDID and the selected transport. A high-rate FRL link can still carry 10 bpc. */
static void expect_link(struct nv_rs_kms_device *dev, u32 clock, u32 bpc, bool frl)
{
    struct nv_rs_kms_mode_timings mode = {
        .pixel_clock_khz = clock, .hdisplay = 2560U, .htotal = 2720U, .vdisplay = 1440U
    };
    struct nv_rs_hdmi_output out = { 0 };
    assert(!kms_validate_output_bpc_locked(dev, 0x2000U, NV_RS_KMS_CONN_HDMI, 0,
                                            &mode, NV_DRM_FMT_ABGR2101010, NULL, true, &out));
    assert(out.bpc == bpc && !!out.frl_rate == frl);
}

static void clock_vectors(void)
{
    static const u32 cores[] = {
        0xc37d, 0xc57d, 0xc67d, 0xc77d, 0xc97d, 0xca7d, 0xcb7d, 0xcc7d
    };
    const u32 id = 0x2000U;

    for (u32 i = 0; i < sizeof(cores) / sizeof(cores[0]); i++) {
        struct nv_rs_kms_device dev = { 0 };
        bool hdmi_10bpc = cores[i] >= 0xc67d;

        current_dev = &dev;
        dev.h_client = 0xc1d00000U;
        dev.rm_disp_ready = dev.has_physical_connectors = dev.caps.is_gsp_rm = true;
        dev.hdmi_dpy_mask = connected = id;
        dev.caps.core_channel_class = cores[i];
        dev.caps.max_sors = 4;
        assert(validate(&dev, 325000, true, true) == 8); /* unprobed */
        init_base_edid(mock_edid, 1);
        write_cta_hf_vsdb(mock_edid + 128, 1, 120, 0x80, 0, false, 0, true);
        mock_edid_len = 256;
        recheck(&dev, id);
        check_caps(0x05);
        /* R580 nvDpyIsHdmiDepth30Evo also requires supportsHDMI10BPC.
         * nvEvoC3 and nvEvoC5 lack it even if the sink sets DC_30bit. */
        expect_link(&dev, 324000, hdmi_10bpc ? 10 : 8, false);
        expect_link(&dev, 324001, 8, false);
        expect_link(&dev, 325000, 8, false);
        assert(validate(&dev, 325000, false, true) == 8);
        expect_link(&dev, 400000, 8, false);
        expect_link(&dev, 480000, 8, false);
        if (!hdmi_10bpc) {
            /* Isolate the clock rule from the preceding capability check.
             * The 324 MHz cap itself is absent on these two classes. */
            struct nv_rs_hdmi_link link = { .max_tmds_mhz = 600, .flags = NV_RS_HDMI_DC30 };
            assert(nv_rs_nvkms_hdmi_mode_output_for_core(link, 325000, 2560, 2720,
                                                         true, true, cores[i]).bpc == 10);
            assert(nv_rs_nvkms_hdmi_mode_output_for_core(link, 400000, 3440, 3600,
                                                         true, true, cores[i]).bpc == 10);
        } else {
            write_cta_hf_vsdb(mock_edid + 128, 1, 120, 0x80, 0x50, true, 0x80, true);
            recheck(&dev, id);
            check_caps(0xed);
            expect_link(&dev, 324000, 10, false);
            expect_link(&dev, 325000, 10, true);
            expect_link(&dev, 481000, 10, true);
            assert(validate(&dev, 594000, true, true) == 10);
            write_cta_hf_vsdb(mock_edid + 128, 1, 120, 0x80, 0x50, true, 0x80, false);
            recheck(&dev, id);
            check_caps(0xed); /* same RM word, different link depth */
            expect_link(&dev, 325000, 8, false);
            assert(validate(&dev, 594000, true, true) == 8);
        }
        current_dev = NULL;
    }
}

int main(void)
{
    const u32 id = 0x2000U;
    struct nv_rs_kms_device dev = { 0 }, *opened = NULL;
    u8 buf[NV_RS_KMS_EDID_MAX_BYTES], override[256];
    u32 len, reads;
    u64 generation;
    bool aux_held = false;

    parser_vectors();
    clock_vectors();
    current_dev = &dev;
    dev.h_client = 0xc1d00000U;
    dev.rm_disp_ready = dev.has_physical_connectors = dev.caps.is_gsp_rm = true;
    dev.hdmi_dpy_mask = connected = id;
    dev.caps.core_channel_class = 0xc67dU;
    dev.caps.max_sors = 4U;
    check_1080p_depth(&dev, id);
    init_base_edid(mock_edid, 1U);
    write_cta_hf_vsdb(mock_edid + 128, 1U, 120U, 0x80U, 0x00U, false, 0U, false);
    mock_edid_len = 256U;

    /* Standalone HDMI 2.0 discovery and 10-to-8 bpc fallback. */
    recheck(&dev, id);
    check_caps(0x05);
    assert(validate(&dev, 594000, false, true) == 8);
    assert(validate(&dev, 594000, true, true) == 8);
    assert(validate(&dev, 1188000, false, true) == -EINVAL);
    assert(!kms_get_edid(&dev, id, buf, sizeof(buf), &len) && len == 256);
    assert(!rm_log_n); /* unchanged sample skips the redundant SET */
    assert(!kms_enable_hdmi_gsp(&dev, id, true, &aux_held));
    assert(aux_held && kms_dp_aux_mutex(&dev, id)->held);
    kms_hdmi_unlock_aux(&dev, id);
    assert(!kms_enable_hdmi_gsp(&dev, id, false, NULL));
    assert(!kms_dp_aux_mutex(&dev, id)->held && rm_log_n == 2);
    assert(rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE && rm_log[0].arg == 1);
    assert(rm_log[1].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE && rm_log[1].arg == 0);

    /* A pending HPD vetoes enable. A short read cannot replace or retire
     * the previous observation. A stale generation cannot overwrite it. */
    rm_log_n = 0;
    generation = dev.hdmi.generation[13];
    dev.hdmi_changed = id;
    assert(kms_enable_hdmi_gsp(&dev, id, true, &aux_held) == -EBUSY);
    assert(!aux_held && !kms_dp_aux_mutex(&dev, id)->held);
    assert(!kms_get_edid(&dev, id, buf, 128, &len) && len == 128);
    assert(!rm_log_n && dev.hdmi.generation[13] == generation);
    recheck(&dev, id);
    check_caps(0x05);
    assert(!kms_set_hdmi_edid(&dev, id, NULL, 0, generation));
    assert(!rm_log_n);

    /* A refused SET leaves discovery intact, blocks high-rate programming
     * and still permits HDMI 1.4 operation. No enable is issued on retry. */
    mock_caps_rc = 0x56;
    dev.hdmi_changed = id;
    recheck(&dev, id);
    check_caps(0x05);
    assert(validate(&dev, 594000, false, false) == 8);
    assert(validate(&dev, 594000, false, true) == -EBUSY);
    assert(validate(&dev, 148500, false, true) == 8);
    assert(!rm_log_n);
    mock_caps_rc = 0;
    recheck(&dev, id);
    check_caps(0x05);
    assert(validate(&dev, 594000, false, true) == 8);
    mock_enable_rc = 0x56;
    assert(kms_enable_hdmi_gsp(&dev, id, true, &aux_held) == -EIO);
    assert(!aux_held && !kms_dp_aux_mutex(&dev, id)->held && fail_logs);
    assert(rm_log_n == 1 && rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE);
    mock_enable_rc = rm_log_n = 0;

    /* Both the standalone buffer and the RM request can fail. A same-ID
     * recheck without a pending IRQ must still retire the old link. */
    for (unsigned int attempt = 1; attempt <= 2; ++attempt) {
        reads = edid_reads;
        fail_alloc_at = attempt;
        recheck(&dev, id);
        assert(!fail_alloc_at && edid_reads == reads);
        check_caps(0);
        assert(validate(&dev, 594000, false, true) == -EBUSY);
        recheck(&dev, id);
        check_caps(0x05);
    }
    /* A direct GET without an RM request makes no new observation. */
    reads = edid_reads;
    fail_alloc_at = 1U;
    assert(kms_get_edid(&dev, id, buf, sizeof(buf), &len) == -ENOMEM);
    assert(!fail_alloc_at && edid_reads == reads && !rm_log_n);
    assert(validate(&dev, 594000, false, true) == 8);
    mock_edid_rc = 1;
    assert(kms_get_edid(&dev, id, buf, sizeof(buf), &len) == -ENODATA && !len);
    check_caps(0);
    mock_edid_rc = 0;
    assert(!kms_get_edid(&dev, id, buf, sizeof(buf), &len));
    check_caps(0x05);

    /* A delayed plug must not resurrect an unplugged ID, even when RM
     * can still return a cached EDID. A bare unplug also clears it. */
    reads = edid_reads;
    connected = 0;
    dev.hdmi_changed = id;
    recheck(&dev, 0);
    check_caps(0);
    recheck(&dev, id);
    assert(!rm_log_n && !dev.hdmi.connected && edid_reads == reads);
    assert(validate(&dev, 594000, false, true) == -EBUSY);
    assert(validate(&dev, 148500, false, true) == 8);
    assert(validate(&dev, 297000, true, true) == 8);
    connected = id;
    hpd_during = NV0073_CMD_SYSTEM_GET_CONNECT_STATE;
    recheck(&dev, id);
    assert(!dev.hdmi.connected && edid_reads == reads && !rm_log_n);
    hpd_during = NV0073_CMD_SPECIFIC_GET_EDID_V2;
    recheck(&dev, id);
    assert(kms_hdmi_hpd_pending(&dev, id) && !(dev.hdmi.confirmed & id));
    assert(!rm_log_n);
    recheck(&dev, id);
    check_caps(0x05);

    /* DRM ownership starts at its first probe. Another file's raw reads
     * cannot overwrite the selected override, even across a partial close. */
    open_rc = -ENODEV;
    assert(kms_drm_open_device(0, &opened) == -ENODEV && !dev.hdmi_drm_users);
    open_rc = 0;
    assert(!kms_drm_open_device(0, &opened) && opened == &dev);
    assert(!kms_drm_open_device(0, &opened) && dev.hdmi_drm_users == 2);
    assert(!dev.hdmi_drm);
    dev.hdmi_drm = true;
    init_base_edid(override, 1U);
    write_cta_hf_vsdb(override + 128, 1, 90, 0x88, 0, false, 0, false);
    assert(kms_set_hdmi_edid(&dev, id, override, 256, dev.hdmi.generation[13]));
    check_caps(0x07);
    kms_drm_close_device(opened);
    assert(dev.hdmi_drm && dev.hdmi_drm_users == 1);
    assert(!kms_get_edid(&dev, id, buf, sizeof(buf), &len) && len == 256);
    assert(!memcmp(buf, mock_edid, len));
    recheck(&dev, id);
    assert(dev.hdmi_link[13].max_tmds_mhz == 450 && !rm_log_n);
    generation = dev.hdmi.generation[13];
    kms_drm_close_device(opened);
    assert(!dev.hdmi_drm && !dev.hdmi_drm_users && closes == 2);
    assert(dev.hdmi.generation[13] != generation && !rm_log_n);
    assert(!kms_get_edid(&dev, id, buf, sizeof(buf), &len));
    check_caps(0x05);

    hpd_during = NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS;
    assert(!kms_set_hdmi_edid(&dev, id, override, 256, dev.hdmi.generation[13]));
    check_caps(0x07);
    assert(kms_enable_hdmi_gsp(&dev, id, true, &aux_held) == -EBUSY && !aux_held);
    assert(!rm_log_n);
    recheck(&dev, id);
    check_caps(0x05);
    assert(!kms_drm_open_device(0, &opened));
    dev.hdmi_drm = dev.removing = true;
    kms_drm_close_device(opened);
    reads = edid_reads;
    recheck(&dev, id);
    assert(edid_reads == reads && !rm_log_n && closes == 3);

    /* Pre-GSP enable needs neither a sink-capabilities control nor AUX. */
    dev.caps.is_gsp_rm = false;
    assert(!kms_enable_hdmi_gsp(&dev, id, true, &aux_held));
    assert(!aux_held && !kms_dp_aux_mutex(&dev, id)->held);
    assert(rm_log_n == 1U && rm_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE);
    return 0;
}
"""

COMMIT_HARNESS_HEADER = r"""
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
typedef int32_t s32;

/* HDMI ABI */
#include "dp_sink_caps.h"

#define __KERNEL__
#define READ_ONCE(v) (v)
#define WRITE_ONCE(v, val) ((v) = (val))
#define smp_load_acquire(p) (*(p))
#define atomic_read(p) (*(p))
static u32 atomic_xchg(u32 *p, u32 v) { u32 was = *p; *p = v; return was; }
#define GFP_KERNEL 0
#define U32_MAX 0xffffffffU
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define BIT(n) (1U << (n))
#define is_power_of_2(x) ((x) != 0U && (((x) & ((x) - 1U)) == 0U))
#define __ffs(x) ((u32)__builtin_ctz(x))
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))
#define __iomem
#define msleep(ms) do { (void)(ms); } while (0)
#define pr_info(...) do {} while (0)
#define pr_warn(...) do {} while (0)
#define pr_warn_ratelimited(...) do {} while (0)
static inline u64 div_u64(u64 n, u32 d) { return n / d; }
static inline u32 readl(const volatile void *addr) { return *(const volatile u32 *)addr; }

#define NV_RS_KMS_MAX_HEADS 4U
#define NV_RS_KMS_ELD_MAX_BYTES 96U
#define NV_KMS_H_DISP_COMMON 0x00080003U
#define NV_RS_KMS_CONN_UNKNOWN 0U
#define NV_RS_KMS_CONN_DP   1U
#define NV_RS_KMS_CONN_HDMI 2U
#define NV_RS_KMS_CONN_EDP  3U
#define NV_RS_KMS_CONN_DVI  4U
#define NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE           0x00730273U
#define NV0073_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM 0x00730275U
#define NV0073_CMD_SPECIFIC_OR_GET_INFO               0x0073028bU
#define NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS        0x00730293U
#define NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG          0x0073029aU
#define NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS             0x00731144U
#define NV0073_CMD_DFP_SET_AUDIO_ENABLE               0x00731150U
#define NV0073_CMD_DP_SET_AUDIO_MUTESTREAM            0x00731359U
#define NV_KMS_AUDIO_CLEANUP_ELD        (1U << 0)
#define NV_KMS_AUDIO_CLEANUP_MUTE       (1U << 1)
#define NV_KMS_AUDIO_CLEANUP_DP_DISABLE (1U << 2)

#define NVDISP_SOR_NONE 0xffffffffU
#define NVDISP_SOR_PROTO_SINGLE_TMDS_A 0x1U
#define NVDISP_SOR_PROTO_SINGLE_TMDS_B 0x2U
#define NVDISP_SOR_PROTO_DUAL_TMDS 0x5U
#define NVDISP_SOR_PROTO_DP_A 0x8U
#define NVDISP_SOR_PROTO_DP_B 0x9U
#define NVDISP_SOR_PROTO_HDMI_FRL 0xcU
#define NVDISP_CORE_HEAD_BASE 0x2000U
#define NVDISP_CORE_HEAD_STRIDE 0x400U
#define NV_UDISP_CHANNEL_STRIDE 0x1000U
#define NVDISP_WIN_COMMIT_BYTES 256U
#define NVDISP_CORE_UPDATE 0x0200U
#define NVDISP_CORE_SOR_SET_CTRL_BASE 0x0300U
#define NVDISP_CORE_WIN_SET_CTRL_BASE 0x1000U
#define NVDISP_CORE_WIN_FMT_BOUNDS_OFF 0x04U
#define NVDISP_CORE_WIN_MAX_SCALE_OFF 0x08U
#define NVDISP_CORE_WIN_USAGE_BOUNDS_OFF 0x0cU
#define NVDISP_SCALE_FACTOR_1X_XY 0x00100010U
#define NVDISP_HEAD_SET_CONTROL 0x0000U
#define NVDISP_HEAD_SET_CONTROL_OR 0x0004U
#define NVDISP_HEAD_SET_OUTPUT_SCALER 0x0008U
#define NVDISP_HEAD_SET_PCLK_CFG 0x000cU
#define NVDISP_HEAD_SET_DISPLAY_ID0 0x0010U
#define NVDISP_HEAD_SET_PCLK_FREQ 0x0014U
#define NVDISP_HEAD_SET_PCLK_FREQ_HI 0x0018U
#define NVDISP_HEAD_SET_PCLK_MAX 0x001cU
#define NVDISP_HEAD_SET_PCLK_MAX_HI 0x0020U
#define NVDISP_HEAD_SET_MAX_OUT_SCALE 0x0024U
#define NVDISP_HEAD_SET_USAGE_BOUNDS 0x0028U
#define NVDISP_HEAD_SET_RASTER_SIZE 0x002cU
#define NVDISP_HEAD_SET_RASTER_SYNC 0x0030U
#define NVDISP_HEAD_SET_RASTER_BLK_END 0x0034U
#define NVDISP_HEAD_SET_RASTER_BLK_ST 0x0038U
#define NVDISP_HEAD_SET_MIN_FRAME_IDLE 0x003cU
#define NVDISP_HEAD_SET_HBLANK_DELAY 0x0040U
#define NVDISP_HEAD_SET_VP_POINT_IN 0x0044U
#define NVDISP_HEAD_SET_VP_SIZE_IN 0x0048U
#define NVDISP_HEAD_SET_VP_OUT_ADJUST 0x004cU
#define NVDISP_HEAD_SET_VP_SIZE_OUT 0x0050U
#define NVDISP_HEAD_SET_CTRL_CURSOR 0x0054U
#define NVDISP_WIN_SET_SIZE 0x0100U
#define NVDISP_WIN_SET_STORAGE 0x0104U
#define NVDISP_WIN_SET_PARAMS 0x0108U
#define NVDISP_WIN_SET_PLANAR_STRG0 0x010cU
#define NVDISP_WIN_SET_SURF_HI_ISO0 0x0110U
#define NVDISP_WIN_SET_SURF_LO_ISO0 0x0114U
#define NVDISP_WIN_SET_CTX_DMA_ISO0 0x0118U
#define NVDISP_WIN_SET_OFFSET_ISO0 0x011cU
#define NVDISP_WIN_SET_POINT_IN0 0x0120U
#define NVDISP_WIN_SET_CROPPED_SIZE_IN 0x0124U
#define NVDISP_WIN_SET_SIZE_OUT 0x0128U
#define NVDISP_WIN_SET_CONTROL 0x012cU
#define NVDISP_WIN_PRESENT_CTRL_IMMEDIATE 0x10U
#define NVDISP_WIN_PRESENT_CTRL_NON_TEARING 0x01U

struct mutex { bool held; };
static void mutex_lock(struct mutex *m) { assert(!m->held); m->held = true; }
static void mutex_unlock(struct mutex *m) { assert(m->held); m->held = false; }
#define lockdep_assert_held(m) assert((m)->held)
struct nv_rs_modeset_dma_buf { void *cpu_va; };
struct nv_rs_kms_memory {
    u64 handle_id, size, vram_offset;
    u8 block_linear, is_vidmem, has_surface_params;
    bool no_scanout;
    void *pages;
    u32 surface_layout, log2_gobs_per_block_y, pitch_in_blocks, rm_ctxdma_handle, rm_mem_handle;
};
#include "nv_rs_surface_valid.h"
struct nv_rs_kms_mode_timings {
    u32 pixel_clock_khz, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags;
};
struct nv_rs_dp_dsc_plan { u32 dsc_enabled, link_bw, lane_count; };
struct nv_rs_kms_head_state {
    bool hw_active, hw_detach_pending, hw_disable_cleanup_pending, hw_win_off, hw_win_off_unconfirmed;
    bool hw_dsc_enabled, hw_10bpc, hw_audio_active;
    u32 hw_dpy_id, hw_sor, hw_sor_proto, hw_cursor_w;
    u64 hw_cursor_handle_id;
    struct nv_rs_kms_mode_timings hw_mode;
    struct nv_rs_hdmi_output hw_hdmi;
    struct nv_rs_dp_dsc_plan hw_dsc_plan, pending_dsc_plan;
    u32 hw_audio_dpy_id, hw_audio_conn_type;
    u8 hw_audio_eld[NV_RS_KMS_ELD_MAX_BYTES], hw_audio_eld_len, hw_audio_max_freq;
    u32 hw_audio_cleanup_mask, hw_audio_cleanup_dpy_id, hw_audio_cleanup_conn_type;
    u32 hw_pending_cleanup_dpy_mask;
};
struct nv_rs_kms_head_commit {
    u32 head, dpy_id, connector_type, sor_index;
    u8 enable, tearing, hdmi_modeset, primary_dma_valid;
    struct nv_rs_kms_mode_timings mode;
    struct nv_rs_kms_memory *primary_mem, *cursor_mem;
    u64 primary_dma_addr, fb_modifier;
    u32 fb_width, fb_height, fb_pitch, fb_format, fb_offset;
    u32 src_x, src_y, src_w, src_h;
    s32 cursor_x, cursor_y;
    u32 cursor_w, cursor_h;
    u8 audio_eld[NV_RS_KMS_ELD_MAX_BYTES], audio_eld_len, audio_max_freq;
};
struct nv_rs_kms_device {
    u32 h_client, num_heads, ca_boot_dpy, ca_boot_head, ca_boot_sor;
    u32 hdmi_pending_disable_mask;
    bool hw_channels_ready, core_ch_ready, rm_disp_ready, has_physical_connectors, connector_probe_ok;
    bool win_ready[NV_RS_KMS_MAX_HEADS], cursor_ready[NV_RS_KMS_MAX_HEADS];
    struct {
        bool is_gsp_rm;
        u32 core_channel_class, window_channel_class, cursor_channel_class, max_sors;
        u8 generic_page_kind, page_kind_generation, sector_layout;
        u32 core_user_offset, win_user_offset[NV_RS_KMS_MAX_HEADS];
        void *os_device_ptr;
    } caps;
    void *disp_bar0;
    struct nv_rs_modeset_dma_buf core_pb, win_pb[NV_RS_KMS_MAX_HEADS];
    u32 core_put, win_put[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_hdmi_sinks hdmi;
    struct nv_rs_hdmi_link hdmi_link[32], hdmi_edid_link[32];
    u32 hdmi_changed;
    struct mutex conn_probe_lock, dp_aux_lock[32];
};

static u32 fail_logs;
static inline u32 kms_fail_stub(u32 st, ...) { fail_logs++; return st; }
#define kms_fail(st, fmt, ...) kms_fail_stub((u32)(st), (fmt), ##__VA_ARGS__)

struct rm_ev { u32 cmd, dpy_id, arg; bool aux_held; };
static struct rm_ev ev_log[64];
static u32 ev_n;
static u32 mock_enable_rc, mock_disable_rc, mock_frl_rc;
static struct nv_rs_kms_device *g_dev;
static u32 g_watch_dpy;
static u32 hpd_on_enable, hpd_on_train, hpd_on_reserve;
static bool aux_held_at_kickoff, aux_held_at_core_idle, aux_held_at_packets, aux_held_at_audio_en;
static u32 kickoff_calls, core_idle_calls, packet_calls;
static u32 pb_room_fail_after;
static u32 pb_room_calls;
static struct mutex *kms_dp_aux_mutex(struct nv_rs_kms_device *dev, u32 dpy_id);

static u32 kms_rm_control(u32 client, u32 object, u32 cmd, void *params, u32 size)
{
    u8 *p = (u8 *)params;
    u32 dpy = 0U, arg = 0U;
    (void)client; (void)object; (void)size;
    if (size >= 8U)
        memcpy(&dpy, p + 4, 4);
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE ||
        cmd == NV0073_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM ||
        cmd == NV0073_CMD_DFP_SET_AUDIO_ENABLE)
        arg = p[8];
    else if (cmd == NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS)
        memcpy(&arg, p + 0x70, 4);
    else if (size >= 12U)
        memcpy(&arg, p + 8, 4);
    if (cmd == NV0073_CMD_SPECIFIC_OR_GET_INFO) {
        u32 sor_type = 2U, proto = NVDISP_SOR_PROTO_SINGLE_TMDS_A;
        memcpy(p + 0x0c, &sor_type, 4);
        memcpy(p + 0x10, &proto, 4);
        return 0U;
    }
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS)
        assert(g_dev->conn_probe_lock.held && size == 12U);
    assert(ev_n < ARRAY_SIZE(ev_log));
    ev_log[ev_n].cmd = cmd;
    ev_log[ev_n].dpy_id = dpy;
    ev_log[ev_n].arg = arg;
    ev_log[ev_n].aux_held = g_dev && g_watch_dpy ? kms_dp_aux_mutex(g_dev, g_watch_dpy)->held : false;
    ev_n++;
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE) {
        if (p[8] == 0U)
            return mock_disable_rc;
        g_dev->hdmi_changed |= hpd_on_enable;
        hpd_on_enable = 0U;
        return mock_enable_rc;
    }
    if (cmd == NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG) {
        g_dev->hdmi_changed |= hpd_on_train;
        hpd_on_train = 0;
        return mock_frl_rc;
    }
    return 0U;
}

static u32 kms_sor_protocol_for_conn(u32 ct) { (void)ct; return NVDISP_SOR_PROTO_SINGLE_TMDS_A; }
static bool nvdisp_core_is_c9_plus(const struct nv_rs_kms_device *d) { return d->caps.core_channel_class >= 0xc97dU; }
static u32 nvdisp_head_base(const struct nv_rs_kms_device *d, u32 head) { return 0x2000U + head * (nvdisp_core_is_c9_plus(d) ? 0x800U : 0x400U); }
static bool kms_audio_returns(const struct nv_rs_kms_head_state *hs, u32 dpy_id, bool audio_returns) {
    u32 cur_dpy = hs->hw_audio_active ? hs->hw_audio_dpy_id : hs->hw_audio_cleanup_dpy_id;
    return audio_returns && cur_dpy == dpy_id;
}
static u32 nvdisp_fourcc_to_hw_fmt(u32 c, u32 f) { (void)c; (void)f; return 0xcfU; }
static bool ca_use_rgb8(const struct nv_rs_kms_device *d, u32 dpy, u32 ct) { (void)d; (void)dpy; (void)ct; return false; }
static bool ca_check_route(const struct nv_rs_kms_device *d, u32 dpy, u32 h) { (void)d; (void)dpy; (void)h; return false; }
static bool ca_firmware_head(const struct nv_rs_kms_device *d, u32 h) { (void)d; (void)h; return false; }
static bool ca_dp_route_matches(u32 c, u32 h) { (void)c; (void)h; return false; }
static const bool ca_multi = false, ca_rgb8 = false;
struct ca_boot_state { u32 sor, window, display, cursor; };
static int ca_secondary_tile(void *c, u32 h, u32 w) { (void)c; (void)h; (void)w; return 0; }
static void ca_restore_boot(struct nv_rs_kms_device *d, u32 h, const struct ca_boot_state *b) { (void)d; (void)h; (void)b; }
static void ca_independent_core_update(struct nv_rs_kms_device *d, u32 h) { (void)d; (void)h; }
static int kms_hw_quiesce_heads_for_enable(struct nv_rs_kms_device *d, u32 h, u32 dpy, bool audio_returns) {
    (void)dpy; (void)audio_returns;
    d->heads[h].hw_active = false;
    d->heads[h].hw_detach_pending = false;
    return 0;
}
static void kms_dp_clear_disconnected(struct nv_rs_kms_device *d, u32 dpy) { (void)d; (void)dpy; }
__KMS_DP_SLEEP_RESTORE_STUBS__
static u32 kms_dp_pending_dsc_mask(struct nv_rs_kms_device *d) { (void)d; return 0U; }
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *d, u32 dpy) { (void)d; (void)dpy; return true; }
static void kms_dp_update_head_cleanup(struct nv_rs_kms_head_state *hs, u32 a, u32 c) { (void)hs; (void)a; (void)c; }
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c) { (void)d; (void)a; (void)b; (void)c; }
static bool kms_dp_drain_head_pending_mask(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, u32 dpy) { (void)d; (void)hs; (void)dpy; return true; }
static void kms_dp_record_rollback_cleanup(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, u32 dpy) { (void)d; (void)hs; (void)dpy; }
static int nvdisp_win_resolve_src_rect(const struct nv_rs_kms_head_commit *c, u32 *xy, u32 *wh) { (void)c; *xy = 0U; *wh = 0U; return 0; }
static bool kms_hw_window_usable(const struct nv_rs_kms_device *d, u32 h) { (void)d; (void)h; return false; }
static bool kms_scanout_vram_unresolved(const struct nv_rs_kms_memory *m) { (void)m; return false; }
static u32 kms_assign_sor_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 fb) { (void)d; (void)dpy; return fb; }
static bool kms_train_dp_link_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 s, u32 h, u32 p,
                                  const struct nv_rs_kms_mode_timings *m, u64 hz, bool b10,
                                  bool pdsc, struct nv_rs_dp_dsc_plan *out) {
    (void)d; (void)dpy; (void)s; (void)h; (void)p; (void)m; (void)hz; (void)b10; (void)pdsc; (void)out; return true;
}
static int kms_validate_hdmi_output_locked(struct nv_rs_kms_device *, u32,
    const struct nv_rs_kms_mode_timings *, bool, bool, struct nv_rs_hdmi_output *);
static int kms_validate_output_bpc_locked(struct nv_rs_kms_device *d, u32 dpy, u32 ct, u32 s,
                                          const struct nv_rs_kms_mode_timings *m, u32 fmt, bool *b10,
                                          bool confirmed_only, struct nv_rs_hdmi_output *hdmi) {
    assert(ct == NV_RS_KMS_CONN_HDMI && confirmed_only && hdmi);
    return kms_validate_hdmi_output_locked(d, dpy, m, nvdisp_fourcc_is_10bpc(fmt), confirmed_only, hdmi);
}
static int kms_hw_detach_head_core(struct nv_rs_kms_device *d, u32 h, bool audio_returns) { (void)d; (void)h; (void)audio_returns; return 0; }
static bool kms_hw_head_off_needed(const struct nv_rs_kms_head_state *hs) { (void)hs; return false; }
static void kms_hw_disable_window_if_needed(struct nv_rs_kms_device *d, u32 h, void *w) { (void)d; (void)h; (void)w; }
static void kms_hw_push_dsc_core(struct nv_rs_kms_device *d, u32 hb, const struct nv_rs_dp_dsc_plan *p) { (void)d; (void)hb; (void)p; }
static void kms_hw_push_cursor_core(struct nv_rs_kms_device *d, u32 hb, const struct nv_rs_kms_head_commit *c) { (void)d; (void)hb; (void)c; }
static void kms_hw_push_window_off(struct nv_rs_kms_device *d, u32 h) { (void)d; (void)h; }
static void kms_hw_kick_window_update(struct nv_rs_kms_device *d, u32 h, void *w, bool off) { (void)d; (void)h; (void)w; (void)off; }
static void kms_hw_cursor_imm_move(struct nv_rs_kms_device *d, u32 h, s32 x, s32 y) { (void)d; (void)h; (void)x; (void)y; }
static void kms_rearm_head_vblank_irq(struct nv_rs_kms_device *d, u32 h) { (void)d; (void)h; }
static bool nvdisp_pb_wait_idle(void *c, u32 put) { (void)c; (void)put; return true; }
static bool nvdisp_win_wait_off(struct nv_rs_kms_device *d, void *c) { (void)d; (void)c; return true; }
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 d) { (void)pb; (void)m; (void)d; *put += 8U; }
static bool nvdisp_pb_make_room(void *c, struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 n) {
    (void)c; (void)pb; (void)put; (void)n;
    pb_room_calls++;
    if (pb_room_calls == 2U) {
        g_dev->hdmi_changed |= hpd_on_reserve;
        hpd_on_reserve = 0;
    }
    if (pb_room_fail_after != 0U && pb_room_calls >= pb_room_fail_after)
        return false;
    return true;
}
static void nvdisp_pb_kickoff(void *c, u32 put) {
    (void)c; (void)put;
    kickoff_calls++;
    aux_held_at_kickoff = g_dev && g_watch_dpy ? kms_dp_aux_mutex(g_dev, g_watch_dpy)->held : false;
}
static bool kms_wait_core_idle_gsp(struct nv_rs_kms_device *d) {
    (void)d;
    core_idle_calls++;
    aux_held_at_core_idle = g_dev && g_watch_dpy ? kms_dp_aux_mutex(g_dev, g_watch_dpy)->held : false;
    return true;
}
static void kms_send_hdmi_packets_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 h) {
    (void)d; (void)dpy; (void)h;
    packet_calls++;
    aux_held_at_packets = g_dev && g_watch_dpy ? kms_dp_aux_mutex(g_dev, g_watch_dpy)->held : false;
}
static void *kms_hda_sibling_get(struct nv_rs_kms_device *d) { (void)d; return NULL; }
struct device { int dummy; };
struct pci_dev { struct device dev; };
static int pm_runtime_resume_and_get(struct device *d) { (void)d; return 0; }
static void pm_runtime_put_autosuspend(struct device *d) { (void)d; }
static void pci_dev_put(struct pci_dev *p) { (void)p; }
static u32 kms_set_eld_audio_caps_gsp(struct nv_rs_kms_device *dev, u32 dpy_id,
                                      const u8 *eld, u32 eld_len, u32 max_freq,
                                      u32 ctrl, u32 device_entry) {
    u8 params[120];
    (void)eld; (void)eld_len; (void)max_freq; (void)device_entry;
    memset(params, 0, sizeof(params));
    memcpy(params + 0x04, &dpy_id, 4);
    memcpy(params + 0x70, &ctrl, 4);
    if (ctrl == 0x3U && g_dev && g_watch_dpy)
        aux_held_at_audio_en = kms_dp_aux_mutex(g_dev, g_watch_dpy)->held;
    return kms_rm_control(dev->h_client, NV_KMS_H_DISP_COMMON,
                          NV0073_CMD_DFP_SET_ELD_AUDIO_CAPS, params, sizeof(params));
}
"""

COMMIT_TEST_MAIN = r"""
static void check_rollback(const struct nv_rs_kms_device *dev)
{
    assert(!dev->dp_aux_lock[13].held && !kickoff_calls && !dev->heads[0].hw_active);
    assert(ev_n && ev_log[ev_n - 1U].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE);
    assert(ev_log[ev_n - 1U].dpy_id == 0x2000U && ev_log[ev_n - 1U].arg == 0U &&
           ev_log[ev_n - 1U].aux_held);
}

int main(void)
{
    static u8 dummy_bar0[0x11000];
    static u32 dummy_pb[64];
    struct nv_rs_kms_device dev;
    struct nv_rs_kms_head_commit c;
    /* HDMI Forum VSDB with SCDC, 600 MHz TMDS and Max_FRL_Rate 5. */
    u8 edid[256] = {
        0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0,
        [18] = 1, 4, [126] = 1,
        [128] = 2, 3, 12, 0, 0x67, 0xd8, 0x5d, 0xc4, 1, 120, 0x80, 0x50
    };
    for (u32 i = 0; i < 127; ++i) {
        edid[127] -= edid[i];
        edid[255] -= edid[128 + i];
    }

    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0xc1d00001U;
    dev.num_heads = 1U;
    dev.hw_channels_ready = true;
    dev.core_ch_ready = true;
    dev.rm_disp_ready = true;
    dev.has_physical_connectors = true;
    dev.caps.is_gsp_rm = true;
    dev.caps.core_channel_class = 0xc67dU;
    dev.caps.max_sors = 4U;
    dev.disp_bar0 = dummy_bar0;
    dev.core_pb.cpu_va = dummy_pb;
    g_dev = &dev;
    g_watch_dpy = 0x2000U;

    /* Publish the selected EDID once under conn_probe_lock. */
    nv_rs_nvkms_hdmi_probe(&dev.hdmi, 0x2000U, 0x2000U, 0x2000U);
    assert(kms_set_hdmi_edid(&dev, 0x2000U, edid, sizeof(edid), dev.hdmi.generation[13]));
    assert(ev_n == 1U && ev_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_SINK_CAPS);
    assert(ev_log[0].dpy_id == 0x2000U && ev_log[0].arg == (0x05U | (5U << 3)));
    assert(dev.hdmi_link[13].max_tmds_mhz == 600U && dev.hdmi_link[13].max_frl_rate == 5U);

    /* A. Full HDMI 4K60 commit: AUX mutex is held across
     * SET_HDMI_ENABLE(1) and Core nvdisp_pb_kickoff, then released BEFORE
     * kms_wait_core_idle_gsp, HDMI packets, and audio enable. */
    memset(&c, 0, sizeof(c));
    c.head = 0U;
    c.enable = 1U;
    c.hdmi_modeset = 1U;
    c.dpy_id = 0x2000U;
    c.connector_type = NV_RS_KMS_CONN_HDMI;
    c.mode.pixel_clock_khz = 594000U;
    c.mode.hdisplay = 3840U; c.mode.htotal = 4400U;
    c.mode.vdisplay = 2160U; c.mode.vtotal = 2250U;
    c.audio_eld[0] = 0x10U;
    c.audio_eld_len = 24U;
    c.audio_max_freq = 3U;

    mutex_lock(&dev.conn_probe_lock);
    kickoff_calls = 0U; core_idle_calls = 0U; packet_calls = 0U;
    aux_held_at_kickoff = false; aux_held_at_core_idle = true;
    aux_held_at_packets = true; aux_held_at_audio_en = true;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == 0);
    assert(!kms_dp_aux_mutex(&dev, 0x2000U)->held);
    assert(kickoff_calls == 1U && aux_held_at_kickoff);
    assert(core_idle_calls == 1U && !aux_held_at_core_idle);
    assert(packet_calls == 1U && !aux_held_at_packets);
    assert(!aux_held_at_audio_en);
    assert(dev.heads[0].hw_active && dev.heads[0].hw_audio_active);
    assert(dev.heads[0].hw_audio_dpy_id == 0x2000U && dev.heads[0].hw_audio_eld_len == 24U);
    /* Enable consumes the confirmed link without a second SET_HDMI_SINK_CAPS. */
    assert(dev.heads[0].hw_hdmi.bpc == 8U && !dev.heads[0].hw_hdmi.frl_rate);
    assert(ev_n == 4U); /* caps, enable, unmute, ELD */
    assert(ev_log[1].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE && ev_log[1].arg == 1U && ev_log[1].aux_held);

    assert(fail_logs == 0U);

    /* B. HPD during SET_HDMI_ENABLE returns -EBUSY (retryable
     * by DRM), unlocks AUX, rolls back via SET_HDMI_ENABLE(0); if rollback fails,
     * hdmi_pending_disable_mask retains the display until a disable retries and clears it. */
    dev.heads[0].hw_active = false;
    dev.heads[0].hw_dpy_id = 0U;
    ev_n = 0U; kickoff_calls = 0U;
    fail_logs = 0;
    mock_disable_rc = 0x56U;
    hpd_on_enable = c.dpy_id;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EBUSY);
    assert(dev.hdmi_changed == c.dpy_id);
    check_rollback(&dev);
    assert(dev.hdmi_pending_disable_mask == 0x2000U);
    /* Logged: the stale enable, the RM refusal and the failed rollback. */
    assert(fail_logs >= 3U);
    /* Pending HPD blocks another modeset before any RM controls. */
    ev_n = 0U;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EBUSY);
    assert(!ev_n && !kickoff_calls);
    mutex_unlock(&dev.conn_probe_lock);
    /* Head disable retries the pending rollback disable and returns -EBUSY while RM refuses. */
    {
        struct nv_rs_kms_head_commit off;
        memset(&off, 0, sizeof(off));
        off.head = 0U;
        off.enable = 0U;
        assert(kms_hw_commit_head(&dev, &off, NULL, NULL) == -EBUSY);
        check_rollback(&dev);
        assert(dev.hdmi_pending_disable_mask == 0x2000U);
        ev_n = 0U;
        mock_disable_rc = 0U;
        assert(kms_hw_commit_head(&dev, &off, NULL, NULL) == 0);
        check_rollback(&dev);
        assert(dev.hdmi_pending_disable_mask == 0U);
    }
    /* Consume the IRQ and publish a fresh sample for the reused display ID. */
    mutex_lock(&dev.conn_probe_lock);
    kms_expire_hdmi_locked(&dev);
    mutex_unlock(&dev.conn_probe_lock);
    assert(kms_set_hdmi_edid(&dev, c.dpy_id, edid, sizeof(edid), dev.hdmi.generation[13]));
    mutex_lock(&dev.conn_probe_lock);

    /* C. HDMI 2.1 FRL commit where FRL training fails after SET_HDMI_ENABLE(1):
     * rollback calls SET_HDMI_ENABLE(0) WHILE HOLDING AUX, unlocks AUX, clears hw_active,
     * and returns -EIO. */
    dev.heads[0].hw_active = false;
    dev.heads[0].hw_audio_active = false;
    dev.heads[0].hw_dpy_id = 0U;
    c.mode.pixel_clock_khz = 1188000U;
    c.mode.hdisplay = 3840U; c.mode.htotal = 4400U;
    c.mode.vdisplay = 2160U; c.mode.vtotal = 2250U;
    ev_n = 0U; kickoff_calls = 0U;
    mock_frl_rc = 0x56U;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EIO);
    mock_frl_rc = 0U;
    check_rollback(&dev);
    assert(!dev.hdmi_pending_disable_mask && ev_n == 3U);
    assert(ev_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE && ev_log[0].arg == 1U && ev_log[0].aux_held);
    assert(ev_log[1].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG && ev_log[1].aux_held);
    assert(ev_log[1].arg && ev_log[1].arg <= 5U);

    /* A hotplug during successful training must skip the final Core
     * reservation. One during that reservation must still veto kickoff. */
    for (u32 during_room = 0; during_room < 2; during_room++) {
        ev_n = kickoff_calls = pb_room_calls = 0U;
        hpd_on_train = during_room ? 0U : c.dpy_id;
        hpd_on_reserve = during_room ? c.dpy_id : 0U;
        assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EBUSY);
        check_rollback(&dev);
        assert(ev_n == 3 && ev_log[1].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_FRL_CFG);
        assert(pb_room_calls == 1U + during_room);
        kms_expire_hdmi_locked(&dev);
        mutex_unlock(&dev.conn_probe_lock);
        assert(kms_set_hdmi_edid(&dev, c.dpy_id, edid, sizeof(edid), dev.hdmi.generation[13]));
        mutex_lock(&dev.conn_probe_lock);
    }

    /* D. HDMI commit where Core pb_make_room fails after SET_HDMI_ENABLE(1):
     * rollback sends SET_HDMI_ENABLE(0) under AUX, unlocks AUX, returns -EBUSY. */
    c.mode.pixel_clock_khz = 594000U;
    ev_n = 0U; kickoff_calls = 0U; pb_room_calls = 0U; pb_room_fail_after = 2U;
    assert(kms_hw_commit_head(&dev, &c, NULL, NULL) == -EBUSY);
    pb_room_fail_after = 0U;
    check_rollback(&dev);
    assert(!dev.hdmi_pending_disable_mask && ev_n == 2U);
    assert(ev_log[0].cmd == NV0073_CMD_SPECIFIC_SET_HDMI_ENABLE && ev_log[0].arg == 1U && ev_log[0].aux_held);
    mutex_unlock(&dev.conn_probe_lock);

    return 0;
}
"""


def hdmi_header(template: str, source: str) -> str:
    formats = extract_block(source, "#define NV_FOURCC(", "\n\n")
    depth = extract_function(source, "static bool nvdisp_fourcc_is_10bpc(")
    return template.replace("/* HDMI ABI */", "\n".join([hdmi_abi(), formats, depth]))


class HdmiSinkCapsTests(unittest.TestCase):
    def test_hdmi_scds_parsing_packing_and_scrambling_mode_filter(self) -> None:
        source = MODESET_SOURCE.read_text()
        funcs = [
            extract_function(source, sig)
            for sig in (
                "static struct mutex *kms_dp_aux_mutex(",
                "static int kms_drm_open_device(",
                "static void kms_drm_close_device(",
                "static void kms_flush_hdmi_sinks_locked(",
                "static bool kms_hdmi_hpd_pending(",
                "static void kms_expire_hdmi_locked(",
                "static bool kms_set_hdmi_edid(",
                "static int kms_fetch_edid_rm_locked(",
                "static int kms_read_edid(",
                "static int kms_observe_hdmi_edid_locked(",
                "static void kms_refresh_standalone_hdmi_locked(",
                "static void kms_recheck_hdmi_locked(",
                "static int kms_get_edid(",
                "static int kms_set_hdmi_enable_rm(",
                "static void kms_hdmi_unlock_aux(",
                "static int kms_enable_hdmi_gsp(",
                "static bool kms_has_physical_link(",
                "static int kms_validate_mode_locked(",
                "static int kms_validate_hdmi_output_locked(",
                "static int kms_validate_output_bpc_locked(",
            )
        ]
        header = hdmi_header(HARNESS_HEADER, source)
        program = "\n\n".join([header, *funcs, TEST_MAIN])
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "hdmi_sink_caps_probe"
            subprocess.run(
                [
                    *cc_cmd(), "-std=gnu11", "-Wall", "-Wextra", "-Werror",
                    f"-I{MODESET_DIR}", "-pthread", "-x", "c", "-", "-x", "none",
                    hdmi_lib(tmp), "-ldl", "-lm", "-o", str(probe),
                ],
                input=program,
                text=True,
                check=True,
            )
            run_probe(probe, "hdmi_sink_caps_probe", cwd=tmp)

    def test_hdmi_commit_head_aux_lock_and_rollback(self) -> None:
        source = MODESET_SOURCE.read_text()
        funcs = [
            extract_function(source, sig)
            for sig in (
                "static struct mutex *kms_dp_aux_mutex(",
                "static void kms_flush_hdmi_sinks_locked(",
                "static bool kms_hdmi_hpd_pending(",
                "static void kms_expire_hdmi_locked(",
                "static bool kms_set_hdmi_edid(",
                "static bool kms_has_physical_link(",
                "static int kms_validate_hdmi_output_locked(",
                "static void __iomem *kms_hw_window_ctrl(",
                "static int kms_set_hdmi_enable_rm(",
                "static void kms_hdmi_unlock_aux(",
                "static void kms_hdmi_rollback_disable_locked(",
                "static int kms_enable_hdmi_gsp(",
                "static bool kms_hdmi_drain_pending_disable(",
                "static u32 kms_set_hdmi_audio_mute_gsp(",
                "static u32 kms_set_dp_audio_mute_gsp(",
                "static u32 kms_set_dfp_audio_enable_gsp(",
                "static void kms_audio_disable_head(",
                "static void kms_audio_enable_head(",
                "static u32 kms_query_or_protocol_gsp(",
                "static bool kms_train_hdmi_frl_gsp(",
                "static int kms_hw_commit_head(",
            )
        ]
        header = hdmi_header(COMMIT_HARNESS_HEADER, source)
        header = header.replace("__KMS_DP_SLEEP_RESTORE_STUBS__", KMS_DP_SLEEP_RESTORE_STUBS)
        program = "\n\n".join([header, *funcs, COMMIT_TEST_MAIN])
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "hdmi_commit_probe"
            subprocess.run(
                [
                    *cc_cmd(), "-std=gnu11", "-Wall", "-Wextra", "-Werror",
                    "-Wno-unused-function", "-Wno-unused-variable", "-Wno-unused-parameter",
                    f"-I{MODESET_DIR}", "-pthread", "-x", "c", "-", "-x", "none",
                    hdmi_lib(tmp), "-ldl", "-lm", "-o", str(probe),
                ],
                input=program,
                text=True,
                check=True,
            )
            run_probe(probe, "hdmi_commit_probe", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
